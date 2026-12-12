//! Tauri 命令层。
//!
//! 这一层只做三件事：参数校验、数据库访问编排、IMAP/SMTP 调用。
//! 业务规则（规则匹配、主题归一化、HTML 清洗）都在 `mail` 模块里以纯函数实现并有单元测试。

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::{Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};

use crate::mail::account;
use crate::mail::folder;
use crate::mail::imap;
use crate::mail::imap::client;
use crate::mail::imap::pool::LruPool;
use crate::mail::imap::sync;
use crate::mail::model::{
    self, AccountType, Attachment, AuthType, Contact, FolderMapping, MailAccount, MailAddress,
    MailFolder, MailLabel, MailMessage, MailRule, MailTemplate, ProviderPreset,
    RemoteImagePolicy, RemoteImageSender, RuleAction, ScheduledAttachment, ScheduledMail,
    ScheduledMailRecord, SpecialUse, VirtualFolder,
};
use crate::mail::oauth;
use crate::mail::rules;
use crate::mail::smtp;
use crate::mail::store::{MailStore, StoreError};

/// 命令层错误：区分「数据库未初始化 / 锁中毒 / 存储 / IMAP / SMTP / 其它」，
/// 通过 `Serialize` 以字符串形式返回给前端，保持 Tauri 命令签名简洁。
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("数据库未初始化，请先调用 init_store")]
    StoreNotInitialized,
    #[error("获取存储锁失败: {0}")]
    StoreLock(String),
    #[error("获取会话锁失败: {0}")]
    SessionLock(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Imap(#[from] imap::ImapError),
    #[error(transparent)]
    Smtp(#[from] smtp::SmtpError),
    #[error("{0}")]
    Message(String),
}

impl CommandError {
    pub fn message(message: impl Into<String>) -> Self {
        CommandError::Message(message.into())
    }
}

impl From<String> for CommandError {
    fn from(value: String) -> Self {
        CommandError::Message(value)
    }
}

impl Serialize for CommandError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

pub type CommandResult<T> = Result<T, CommandError>;

pub struct AppState {
    pub store: Mutex<Option<MailStore>>,
    pub imap_sessions: Mutex<LruPool<client::TlsSession>>,
    /// IDLE 监听线程的停止标志，键为「账户 ID + NUL + 文件夹名」。
    /// 一个账户可同时监听多个文件夹，停止时按账户前缀批量清理。
    pub idle_watchers:
        Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>>,
    /// 关闭窗口时是否隐藏到托盘而不是退出（默认开启，用户可在设置里关掉）。
    pub close_to_tray: AtomicBool,
}

impl AppState {
    pub fn new() -> Self {
        AppState {
            store: Mutex::new(None),
            imap_sessions: Mutex::new(LruPool::new(IMAP_POOL_MAX)),
            idle_watchers: Mutex::new(std::collections::HashMap::new()),
            close_to_tray: AtomicBool::new(true),
        }
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// 在已初始化的数据库上执行操作。
///
/// 原来每个命令都要写三行样板，全文件重复了 30 多次；现在锁与初始化检查只在这里出现一次。
fn with_store<T>(
    state: &AppState,
    action: impl FnOnce(&MailStore) -> Result<T, StoreError>,
) -> CommandResult<T> {
    let guard = state
        .store
        .lock()
        .map_err(|e| CommandError::StoreLock(e.to_string()))?;
    let store = guard.as_ref().ok_or(CommandError::StoreNotInitialized)?;
    action(store).map_err(CommandError::from)
}

/// IMAP 连接池上限。
const IMAP_POOL_MAX: usize = 10;

/// 从连接池取连接；池中连接先 `NOOP` 探活，失败则重新登录。
fn get_imap_session(state: &AppState, account: &MailAccount) -> CommandResult<client::TlsSession> {
    // 只在取连接时短暂持锁；NOOP 和重新登录都是网络操作，不能占着连接池锁。
    let cached = {
        let mut sessions = state
            .imap_sessions
            .lock()
            .map_err(|e| CommandError::SessionLock(e.to_string()))?;
        sessions.take(&account.id)
    };
    if let Some(mut session) = cached {
        if session.noop().is_ok() {
            return Ok(session);
        }
    }
    client::connect(account)
        .map_err(|e| CommandError::message(format!("连接IMAP服务器失败: {}", e)))
}

/// 归还连接；池满时按最久未使用顺序淘汰。
fn return_imap_session(state: &AppState, account_id: &str, session: client::TlsSession) {
    if let Ok(mut sessions) = state.imap_sessions.lock() {
        sessions.put(account_id, session);
    }
}

/// 校验文件夹的 `UIDVALIDITY`，必要时把本地缓存整目录清空。
///
/// 返回 `true` 表示服务器 UID 空间已重置，本次同步必须按「首次同步」重来。
/// 服务器不下发 `UIDVALIDITY`（返回 0）时不做判断，退回原有的增量逻辑。
fn ensure_uid_validity(
    state: &AppState,
    account_id: &str,
    folder_name: &str,
    session: &mut client::TlsSession,
) -> CommandResult<bool> {
    let server_uid_validity =
        sync::folder_uid_validity(session, folder_name).map_err(CommandError::message)?;
    if server_uid_validity == 0 {
        return Ok(false);
    }

    let stored = with_store(state, |store| {
        store.get_folder_uid_validity(account_id, folder_name)
    })?;

    if stored == server_uid_validity {
        return Ok(false);
    }

    with_store(state, |store| {
        store.set_folder_uid_validity(account_id, folder_name, server_uid_validity)
    })?;

    // 首次同步时本地还没有记录值，不算重置
    if stored == 0 {
        return Ok(false);
    }

    with_store(state, |store| {
        store.clear_folder_messages(account_id, folder_name)
    })?;
    Ok(true)
}

/// 解析账户某类特殊文件夹（已发送 / 草稿 / 废纸篓 / 垃圾邮件）的服务器原始名。
///
/// 结果直接用于 IMAP 操作，所以必须是 `MailFolder.name`，不能用本地化展示名。
fn resolve_account_folder(
    state: &AppState,
    account_id: &str,
    kind: SpecialUse,
) -> CommandResult<Option<String>> {
    let mapping = with_store(state, |store| store.get_folder_mapping(account_id))?;
    let folders = with_store(state, |store| store.list_folders(account_id))?;
    Ok(folder::resolve_special_folder(&mapping, &folders, kind))
}

/// 对新同步下来的邮件应用规则。
///
/// 旧实现会再去数据库里查「最近 50 封」，而且那条 SQL 引用了根本不存在的 `cc` / `flags` 列，
/// 查询直接报错、错误又被 `let _ =` 丢掉——规则其实从来没生效过。现在直接用刚同步的邮件，
/// 不查库、不吞错。
///
/// 返回「需要到服务器上删除的邮件」（文件夹原始名 + UID）：本地行先删掉，
/// 服务器侧由调用方用一次会话批量移到废纸篓，否则下次同步又会把邮件拉回来，规则形同虚设。
fn apply_rules_for_new_messages(
    state: &AppState,
    account: &MailAccount,
    folder_name: &str,
    messages: &[MailMessage],
) -> CommandResult<Vec<(String, u32)>> {
    let rules = with_store(state, |store| store.get_applicable_rules(&account.id))?;
    if rules.is_empty() {
        return Ok(Vec::new());
    }

    let mut affected_folders: BTreeSet<String> = BTreeSet::new();
    affected_folders.insert(folder_name.to_string());
    let mut to_delete_on_server: Vec<(String, u32)> = Vec::new();

    for message in messages {
        let Some(rule) = rules::first_match(&rules, message) else {
            continue;
        };
        match rule.action {
            RuleAction::MarkRead => {
                with_store(state, |store| store.toggle_message_read(&message.id, true))?;
            }
            RuleAction::MarkFlagged => {
                with_store(state, |store| {
                    store.toggle_message_flagged(&message.id, true)
                })?;
            }
            RuleAction::Delete => {
                with_store(state, |store| store.delete_message(&message.id))?;
                if message.uid > 0 {
                    to_delete_on_server.push((message.folder.clone(), message.uid));
                }
            }
            RuleAction::MoveTo if !rule.action_value.is_empty() => {
                with_store(state, |store| {
                    store.move_message_to_folder(&message.id, &rule.action_value)
                })?;
                affected_folders.insert(rule.action_value.clone());
            }
            RuleAction::MoveTo => {}
            RuleAction::AddLabel if !rule.action_value.is_empty() => {
                // 标签不存在时 store 会静默跳过，不把一条规则配置错误放大成同步失败
                with_store(state, |store| {
                    store.set_message_label(&message.id, &rule.action_value, true)
                })?;
            }
            RuleAction::AddLabel => {}
        }
    }

    for folder in affected_folders {
        with_store(state, |store| {
            store
                .update_folder_unread_count(&account.id, &folder)
                .map(|_| ())
        })?;
    }

    Ok(to_delete_on_server)
}

/// 规则里的「删除」落到服务器：有废纸篓就移过去，否则永久删除，与手动删除语义一致。
fn delete_ruled_messages_on_server(
    state: &AppState,
    account: &MailAccount,
    items: &[(String, u32)],
) -> CommandResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let trash = resolve_account_folder(state, &account.id, SpecialUse::Trash)?;
    let mut session = get_imap_session(state, account)?;
    let mut failed = false;
    for (folder, uid) in items {
        let result = match trash.as_deref().filter(|name| name != folder) {
            Some(dest) => sync::move_message(&mut session, folder, *uid, dest),
            None => sync::delete_message_from_server(&mut session, folder, *uid),
        };
        if result.is_err() {
            failed = true;
            break;
        }
    }
    if !failed {
        return_imap_session(state, &account.id, session);
    }
    Ok(())
}

#[tauri::command]
pub fn init_store(state: State<'_, AppState>, app: tauri::AppHandle) -> CommandResult<()> {
    let db_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| CommandError::message(format!("获取数据目录失败: {}", e)))?;
    std::fs::create_dir_all(&db_dir)
        .map_err(|e| CommandError::message(format!("创建数据目录失败: {}", e)))?;
    let db_path = db_dir.join("swallowmail.db");
    let path = db_path
        .to_str()
        .ok_or_else(|| CommandError::message("数据库路径无效"))?;
    let store = MailStore::new(path)?;
    // 各服务商的 client_id 存在数据库里，进程内按 provider 各保留一份，互不覆盖。
    for provider in oauth::ALL_PROVIDERS {
        let id = store.get_meta_string(provider.client_id_meta_key())?;
        oauth::set_client_id(provider, id);
    }
    let mut guard = state
        .store
        .lock()
        .map_err(|e| CommandError::StoreLock(e.to_string()))?;
    *guard = Some(store);
    drop(guard);

    // 服务商刷新 access token 时可能轮换 refresh token，oauth 模块不碰数据库，
    // 这里注入回写钩子：新 token 立刻加密落库，IMAP / SMTP 两条链路自动生效。
    let app_for_rotation = app.clone();
    oauth::set_rotation_hook(Some(Arc::new(move |account_id: &str, token: &str| {
        let state_for_rotation = app_for_rotation.state::<AppState>();
        if let Err(error) =
            with_store(&state_for_rotation, |store| {
                store.set_account_refresh_token(account_id, token)
            })
        {
            log::warn!("回写 OAuth2 refresh token 失败: {}", error);
        }
    })));

    // 只写不读等于没修：命令层收到的账户对象是前端快照，轮换后的新值不在里面。
    // 刷新前统一向库要最新值，落库这一步才真正生效。
    let app_for_lookup = app.clone();
    oauth::set_refresh_token_lookup(Some(Arc::new(move |account_id: &str| {
        let state_for_lookup = app_for_lookup.state::<AppState>();
        with_store(&state_for_lookup, |store| store.get_account(account_id))
            .ok()
            .flatten()
            .and_then(|account| account.refresh_token)
    })));
    Ok(())
}

#[tauri::command]
pub fn add_qq_account(
    email: String,
    password: String,
    display_name: String,
) -> CommandResult<MailAccount> {
    Ok(account::create_qq_account(&email, &password, &display_name))
}

#[tauri::command]
pub fn add_163_account(
    email: String,
    password: String,
    display_name: String,
) -> CommandResult<MailAccount> {
    Ok(account::create_163_account(
        &email,
        &password,
        &display_name,
    ))
}

#[tauri::command]
pub fn add_126_account(
    email: String,
    password: String,
    display_name: String,
) -> CommandResult<MailAccount> {
    Ok(account::create_126_account(
        &email,
        &password,
        &display_name,
    ))
}

#[tauri::command]
pub fn add_gmail_account(
    email: String,
    password: String,
    display_name: String,
) -> CommandResult<MailAccount> {
    Ok(account::create_gmail_account(
        &email,
        &password,
        &display_name,
    ))
}

#[tauri::command]
pub fn add_outlook_account(
    email: String,
    password: String,
    display_name: String,
) -> CommandResult<MailAccount> {
    Ok(account::create_outlook_account(
        &email,
        &password,
        &display_name,
    ))
}

/// 把前端传来的 provider 字符串解析成枚举，未知取值直接报错，不做静默兜底。
fn parse_oauth_provider(provider: &str) -> CommandResult<oauth::OAuthProvider> {
    oauth::OAuthProvider::from_key(provider)
        .ok_or_else(|| CommandError::message(format!("未知的授权服务商: {}", provider)))
}

/// 读取某个服务商已保存的 client_id，供设置页与授权页回显。
#[tauri::command]
pub fn get_oauth_client_id(
    state: State<'_, AppState>,
    provider: String,
) -> CommandResult<Option<String>> {
    let provider = parse_oauth_provider(&provider)?;
    with_store(&state, |store| {
        store.get_meta_string(provider.client_id_meta_key())
    })
}

/// 保存 client_id：先落库再同步进程内缓存，OAuth 模块下一次调用立即生效。
#[tauri::command]
pub fn set_oauth_client_id(
    state: State<'_, AppState>,
    provider: String,
    client_id: String,
) -> CommandResult<()> {
    let provider = parse_oauth_provider(&provider)?;
    with_store(&state, |store| {
        store.set_meta_string(provider.client_id_meta_key(), &client_id)
    })?;
    oauth::set_client_id(provider, Some(client_id));
    Ok(())
}

/// 设备码授权第一步：拿到 user_code 与验证地址，由前端展示给用户。
#[tauri::command]
pub async fn oauth_device_code_start(provider: String) -> CommandResult<oauth::DeviceCodeInfo> {
    let provider = parse_oauth_provider(&provider)?;
    tauri::async_runtime::spawn_blocking(move || oauth::start_device_code(provider))
        .await
        .map_err(|e| CommandError::message(format!("任务执行失败: {}", e)))?
        .map_err(|e| CommandError::message(e.to_string()))
}

/// 设备码轮询：前端按 interval 反复调用，待授权与降速都按正常返回处理。
#[tauri::command]
pub async fn oauth_device_code_poll(
    provider: String,
    device_code: String,
) -> CommandResult<oauth::DeviceCodePoll> {
    let provider = parse_oauth_provider(&provider)?;
    tauri::async_runtime::spawn_blocking(move || oauth::poll_device_code(provider, &device_code))
        .await
        .map_err(|e| CommandError::message(format!("任务执行失败: {}", e)))?
        .map_err(|e| CommandError::message(e.to_string()))
}

/// 用授权结果构造账户对象（不落库，前端确认后再走保存流程）。
///
/// `username` 是登录身份，留空即用 `email`。访问共享邮箱时传主账户登录名，
/// `email` 传共享地址，此时发件 From 用共享地址、认证仍用主账户。
#[tauri::command]
pub fn add_microsoft_account(
    email: String,
    refresh_token: String,
    display_name: String,
    username: Option<String>,
) -> CommandResult<MailAccount> {
    Ok(account::create_microsoft_account(
        AccountType::Outlook,
        &email,
        username.as_deref().unwrap_or(""),
        &refresh_token,
        &display_name,
    ))
}

/// 用授权结果构造 Exchange / Microsoft 365 账户对象（不落库）。
///
/// 与 add_microsoft_account 只差账户类型：Exchange Online 与 Outlook 消费级账户
/// 共用 outlook.office365.com / smtp.office365.com 与同一套 OAuth2 流程，
/// 单独成命令是为了把类型如实记进库，前端账户列表据此区分企业邮箱。
#[tauri::command]
pub fn add_exchange_account(
    email: String,
    refresh_token: String,
    display_name: String,
    username: Option<String>,
) -> CommandResult<MailAccount> {
    Ok(account::create_microsoft_account(
        AccountType::Exchange,
        &email,
        username.as_deref().unwrap_or(""),
        &refresh_token,
        &display_name,
    ))
}

/// 用 Google 授权结果构造 Gmail 账户对象（不落库）。
///
/// 语义与 add_microsoft_account 一致：`email` 是对外地址，`username` 是登录身份，
/// 留空即用 `email`。
#[tauri::command]
pub fn add_gmail_oauth_account(
    email: String,
    refresh_token: String,
    display_name: String,
    username: Option<String>,
) -> CommandResult<MailAccount> {
    Ok(account::create_gmail_oauth_account(
        &email,
        username.as_deref().unwrap_or(""),
        &refresh_token,
        &display_name,
    ))
}

#[tauri::command]
pub fn add_custom_account(
    email: String,
    password: String,
    display_name: String,
    imap_host: String,
    imap_port: u16,
    smtp_host: String,
    smtp_port: u16,
    use_ssl: bool,
    username: Option<String>,
) -> CommandResult<MailAccount> {
    Ok(account::create_custom_account(
        &email,
        &password,
        &display_name,
        &imap_host,
        imap_port,
        &smtp_host,
        smtp_port,
        use_ssl,
        username.as_deref().unwrap_or(""),
    ))
}

#[tauri::command]
pub fn save_account_to_db(state: State<'_, AppState>, account: MailAccount) -> CommandResult<()> {
    with_store(&state, |store| store.save_account(&account))
}

#[tauri::command]
pub fn list_accounts_from_db(state: State<'_, AppState>) -> CommandResult<Vec<MailAccount>> {
    with_store(&state, |store| store.list_accounts())
}

#[tauri::command]
pub fn delete_account_from_db(state: State<'_, AppState>, account_id: String) -> CommandResult<()> {
    stop_idle_watch_inner(&state, &account_id);
    with_store(&state, |store| store.delete_account(&account_id))
}

#[tauri::command]
pub fn update_account_in_db(state: State<'_, AppState>, account: MailAccount) -> CommandResult<()> {
    // 服务器或密码可能已变，旧 IDLE 连接必须重建
    stop_idle_watch_inner(&state, &account.id);
    let mut account = account;
    with_store(&state, |store| {
        // refresh token 只能由授权流程与轮换回写产生，前端持有的是旧快照；
        // 以库内值为准，避免「编辑账户」把轮换后的新值覆盖回旧值。
        if account.auth_type == AuthType::OAuth2 {
            if let Some(stored) = store.get_account(&account.id)? {
                if stored.refresh_token.is_some() {
                    account.refresh_token = stored.refresh_token;
                }
            }
        }
        store.update_account(&account)
    })
}

#[tauri::command]
pub async fn connect_and_fetch_folders(
    app_handle: tauri::AppHandle,
    account: MailAccount,
) -> CommandResult<Vec<MailFolder>> {
    let account_id = account.id.clone();
    let imap_host = account.imap_host.clone();

    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        let mut session = get_imap_session(&state, &account)?;

        let raw_folders = client::fetch_folder_list(&mut session)
            .map_err(|e| format!("获取文件夹列表失败: {}", e))?;
        let subscribed = client::fetch_subscribed_folders(&mut session).ok().flatten();

        let folders =
            imap::ImapSession::new(&imap_host).list_folders(&raw_folders, subscribed.as_ref());

        return_imap_session(&state, &account_id, session);

        Ok(folders)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

#[tauri::command]
pub fn save_folders_to_db(
    state: State<'_, AppState>,
    account_id: String,
    folders: Vec<MailFolder>,
) -> CommandResult<()> {
    with_store(&state, |store| store.save_folders(&account_id, &folders))
}

#[tauri::command]
pub fn list_folders_from_db(
    state: State<'_, AppState>,
    account_id: String,
) -> CommandResult<Vec<MailFolder>> {
    with_store(&state, |store| store.list_folders(&account_id))
}

/// 连接测试结果：IMAP 与 SMTP 分开报告，便于用户判断到底是收不了还是发不了。
#[derive(Debug, Serialize)]
pub struct ConnectionTestResult {
    pub imap_ok: bool,
    pub imap_error: Option<String>,
    /// IMAP 登录成功后拉到的文件夹数量，能间接证明账号真的可用。
    pub folder_count: u32,
    pub smtp_ok: bool,
    pub smtp_error: Option<String>,
}

/// 只验证凭据与服务端配置，不落库、不占用连接池。
///
/// 旧流程必须先把账户写进数据库再靠「同步」间接发现错误，出错时用户拿不到具体原因；
/// 现在添加账户前就能拿到分项结果。
#[tauri::command]
pub async fn test_account_connection(account: MailAccount) -> CommandResult<ConnectionTestResult> {
    tauri::async_runtime::spawn_blocking(move || {
        let (imap_ok, imap_error, folder_count) = match client::connect(&account) {
            Ok(mut session) => match client::fetch_folder_list(&mut session) {
                Ok(raw_folders) => (true, None, raw_folders.len() as u32),
                Err(e) => (false, Some(format!("获取文件夹列表失败: {}", e)), 0),
            },
            Err(e) => (false, Some(e.to_string()), 0),
        };

        let (smtp_ok, smtp_error) = match smtp::create_transport(&account) {
            Ok(transport) => match transport.test_connection() {
                Ok(_) => (true, None),
                Err(e) => (false, Some(format!("SMTP 握手或认证失败: {}", e))),
            },
            Err(e) => (false, Some(e.to_string())),
        };

        Ok(ConnectionTestResult {
            imap_ok,
            imap_error,
            folder_count,
            smtp_ok,
            smtp_error,
        })
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

/// 切换文件夹订阅状态。
///
/// 先改服务器（`SUBSCRIBE` / `UNSUBSCRIBE`）再改本地：反过来会出现本地已隐藏、
/// 服务器仍订阅的分歧，下次刷新文件夹列表又被打回原状。
#[tauri::command]
pub async fn set_folder_subscribed(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    folder_name: String,
    subscribed: bool,
) -> CommandResult<()> {
    let account_id = account.id.clone();
    let folder_name_clone = folder_name.clone();

    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        let mut session = get_imap_session(&state, &account)?;

        let result = if subscribed {
            session.subscribe(&folder_name_clone)
        } else {
            session.unsubscribe(&folder_name_clone)
        };
        return_imap_session(&state, &account_id, session);

        result.map_err(|e| {
            CommandError::message(format!(
                "{}失败: {}",
                if subscribed { "订阅文件夹" } else { "取消订阅" },
                e
            ))
        })?;

        with_store(&state, |store| {
            store.set_folder_subscribed(&account_id, &folder_name, subscribed)
        })
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

#[tauri::command]
pub async fn sync_folder_messages(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    folder_name: String,
    limit: Option<u32>,
) -> CommandResult<SyncResult> {
    let page_size = sync::clamp_page_size(limit);
    let account_id = account.id.clone();
    let account_clone = account.clone();
    let folder_name_clone = folder_name.clone();
    let app_handle_clone = app_handle.clone();

    let (messages, synced_count, has_more, since_uid, uid_reset) =
        tauri::async_runtime::spawn_blocking(move || {
            let state = app_handle_clone.state::<AppState>();

            let mut session = get_imap_session(&state, &account_clone)?;
            // 先校验 UIDVALIDITY：服务器重建过邮箱时本地 UID 全部作废，必须整目录重拉
            let uid_reset = ensure_uid_validity(&state, &account_id, &folder_name_clone, &mut session)?;

            let (since_uid, min_uid) = with_store(&state, |store| {
                Ok((
                    store.get_last_uid(&account_id, &folder_name_clone)?,
                    store.get_min_uid(&account_id, &folder_name_clone)?,
                ))
            })?;
            let since_uid = if uid_reset { 0 } else { since_uid };

            let page = sync::sync_new_messages(
                &mut session,
                &account_id,
                &folder_name_clone,
                since_uid,
                page_size,
            )?;
            return_imap_session(&state, &account_id, session);

            let synced_count = with_store(&state, |store| {
                let saved = store.save_messages(&account_id, &folder_name_clone, &page.messages)?;
                store.update_folder_unread_count(&account_id, &folder_name_clone)?;
                Ok(saved)
            })?;

            // 增量同步时，本地最小 UID 大于 1 说明服务器上很可能还有更早的邮件；
            // 这让旧版本数据库（只同步过最早 50 封）升级后也能看到「加载更早」入口。
            let min_uid = if uid_reset { None } else { min_uid };
            let has_more = page.has_more || (since_uid > 0 && matches!(min_uid, Some(uid) if uid > 1));

            Ok::<(Vec<MailMessage>, usize, bool, u32, bool), CommandError>((
                page.messages,
                synced_count,
                has_more,
                since_uid,
                uid_reset,
            ))
        })
        .await
        .map_err(|e| format!("任务执行失败: {}", e))??;

    // 首次同步拉到的是「最新一页历史邮件」，不是新到的邮件：
    // 此时跑规则会把用户几个月前的旧邮件突然移动/删除，所以只在增量同步时应用。
    if !messages.is_empty() && since_uid > 0 {
        let state = app_handle.state::<AppState>();
        let to_delete = apply_rules_for_new_messages(&state, &account, &folder_name, &messages)?;
        if !to_delete.is_empty() {
            let account_clone = account.clone();
            let app_handle_clone = app_handle.clone();
            let _ = tauri::async_runtime::spawn_blocking(move || {
                let state = app_handle_clone.state::<AppState>();
                delete_ruled_messages_on_server(&state, &account_clone, &to_delete)
            })
            .await;
        }
    }

    Ok(SyncResult {
        folder: folder_name,
        total_fetched: messages.len() as u32,
        new_saved: synced_count as u32,
        has_more,
        uid_reset,
    })
}

/// 「加载更早邮件」：以本地最小 UID 为上界，向服务器再拉一页历史邮件。
#[tauri::command]
pub async fn load_older_messages(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    folder_name: String,
    limit: Option<u32>,
) -> CommandResult<SyncResult> {
    let page_size = sync::clamp_page_size(limit);
    let account_id = account.id.clone();
    let account_clone = account.clone();
    let folder_name_clone = folder_name.clone();
    let app_handle_clone = app_handle.clone();

    let (messages, synced_count, has_more, uid_reset) =
        tauri::async_runtime::spawn_blocking(move || {
            let state = app_handle_clone.state::<AppState>();

            let mut session = get_imap_session(&state, &account_clone)?;
            // 翻页同样必须先校验 UIDVALIDITY：服务器重建过邮箱时本地 UID 全部作废，
            // 继续拿旧的本地最小 UID 当上界会拉到一批与本地 UID 错位的邮件
            let uid_reset =
                ensure_uid_validity(&state, &account_id, &folder_name_clone, &mut session)?;

            if uid_reset {
                // 本地缓存刚被清空，翻页已失去意义，退回「首次同步」重新拉最新一页
                let page = sync::sync_new_messages(
                    &mut session,
                    &account_id,
                    &folder_name_clone,
                    0,
                    page_size,
                )?;
                return_imap_session(&state, &account_id, session);

                let synced_count = with_store(&state, |store| {
                    let saved =
                        store.save_messages(&account_id, &folder_name_clone, &page.messages)?;
                    store.update_folder_unread_count(&account_id, &folder_name_clone)?;
                    Ok(saved)
                })?;

                return Ok::<(Vec<MailMessage>, usize, bool, bool), CommandError>((
                    page.messages,
                    synced_count,
                    page.has_more,
                    true,
                ));
            }

            let Some(before_uid) = with_store(&state, |store| {
                store.get_min_uid(&account_id, &folder_name_clone)
            })?
            else {
                return_imap_session(&state, &account_id, session);
                return Ok::<(Vec<MailMessage>, usize, bool, bool), CommandError>((
                    Vec::new(),
                    0,
                    false,
                    false,
                ));
            };

            let page = sync::sync_older_messages(
                &mut session,
                &account_id,
                &folder_name_clone,
                before_uid,
                page_size,
            )?;
            return_imap_session(&state, &account_id, session);

            let synced_count = with_store(&state, |store| {
                let saved = store.save_messages(&account_id, &folder_name_clone, &page.messages)?;
                store.update_folder_unread_count(&account_id, &folder_name_clone)?;
                Ok(saved)
            })?;

            Ok::<(Vec<MailMessage>, usize, bool, bool), CommandError>((
                page.messages,
                synced_count,
                page.has_more,
                false,
            ))
        })
        .await
        .map_err(|e| format!("任务执行失败: {}", e))??;

    // 历史邮件不重新跑规则：用户主动翻旧邮件时不应被突然移动/删除。
    Ok(SyncResult {
        folder: folder_name,
        total_fetched: messages.len() as u32,
        new_saved: synced_count as u32,
        has_more,
        uid_reset,
    })
}

#[tauri::command]
pub fn list_messages_from_db(
    state: State<'_, AppState>,
    account_id: String,
    folder_name: String,
    limit: u32,
    offset: u32,
) -> CommandResult<Vec<MailMessage>> {
    with_store(&state, |store| {
        store.list_messages(&account_id, &folder_name, limit, offset)
    })
}

#[tauri::command]
pub async fn fetch_message_body(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    message_id: String,
    folder_name: String,
    uid: u32,
) -> CommandResult<MailMessage> {
    // 已经缓存过正文就直接返回，省一次 IMAP 往返
    if let Some(cached) = with_store(&app_handle.state::<AppState>(), |store| {
        store.get_message(&message_id)
    })? {
        if cached.body_text.is_some() || cached.body_html.is_some() {
            return Ok(cached);
        }
    }

    let account_id = account.id.clone();
    let account_clone = account.clone();
    let folder_name_clone = folder_name.clone();
    let app_handle_clone = app_handle.clone();

    let body = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        let mut session = get_imap_session(&state, &account_clone)?;
        let body = sync::fetch_message_body(&mut session, &folder_name_clone, uid)?;
        return_imap_session(&state, &account_id, session);
        Ok::<sync::MessageBody, CommandError>(body)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))??;

    with_store(&app_handle.state::<AppState>(), |store| {
        store.update_message_body(
            &message_id,
            body.body_text.as_deref(),
            body.body_html.as_deref(),
            &body.preview,
            body.has_attachments,
            &body.attachments,
        )?;
        store
            .get_message(&message_id)?
            .ok_or_else(|| StoreError::message("更新后未找到邮件"))
    })
}

/// 附件同时要作为 `send_mail` 的入参和拖拽读取的返回值，所以两个方向都要序列化。
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct ComposeAttachment {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

#[tauri::command]
pub async fn send_mail(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    from: MailAddress,
    to: Vec<MailAddress>,
    cc: Vec<MailAddress>,
    bcc: Vec<MailAddress>,
    subject: String,
    body_text: String,
    body_html: Option<String>,
    attachments: Vec<ComposeAttachment>,
) -> CommandResult<()> {
    let account_for_archive = account.clone();
    let app_handle_clone = app_handle.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let file_attachments: Vec<smtp::FileAttachment> = attachments
            .into_iter()
            .map(|a| smtp::FileAttachment {
                filename: a.filename,
                content_type: a.content_type,
                data: a.data,
            })
            .collect();
        let compose = smtp::ComposeMail {
            from,
            to,
            cc,
            bcc,
            subject,
            body_text,
            body_html,
            attachments: file_attachments,
        };
        let raw = smtp::send_mail(&account, &compose)
            .map_err(|e| CommandError::message(format!("发送邮件失败: {}", e)))?;

        // 邮件已经发出，归档失败只记日志，不回滚发送结果
        archive_to_sent(&app_handle_clone.state::<AppState>(), &account_for_archive, &raw);
        Ok::<(), CommandError>(())
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))??;

    Ok(())
}

/// 把刚发出的邮件 APPEND 到服务器的已发送文件夹。
///
/// 这是「尽力而为」的归档：SMTP 已经成功，APPEND 失败（服务器不支持、连接池拿不到连接）
/// 都不应该让前端收到「发送失败」，否则用户会重复发送。
fn archive_to_sent(state: &AppState, account: &MailAccount, raw: &[u8]) {
    let sent_folder = match resolve_account_folder(state, &account.id, SpecialUse::Sent) {
        Ok(Some(name)) => name,
        Ok(None) => {
            log::debug!("账户 {} 没有可用的已发送文件夹，跳过归档", account.id);
            return;
        }
        Err(e) => {
            log::warn!("解析已发送文件夹失败: {}", e);
            return;
        }
    };

    let mut session = match get_imap_session(state, account) {
        Ok(session) => session,
        Err(e) => {
            log::warn!("归档到已发送失败（连接 IMAP）: {}", e);
            return;
        }
    };

    match sync::append_message(&mut session, &sent_folder, raw) {
        Ok(()) => return_imap_session(state, &account.id, session),
        // APPEND 报错时不归还连接，避免把状态可疑的会话放回池子
        Err(e) => log::warn!("归档到已发送失败: {}", e),
    }
}

/// 定时发送的轮询间隔（秒）。
///
/// 用固定轮询而不是「按最近任务精确 sleep」：任务可随时新增或取消，
/// 定时器必须能感知数据变化；30 秒的误差对定时发送场景可接受。
const SCHEDULED_POLL_SECS: u64 = 30;

/// 写信窗口的附件转成可落库的 base64 附件。
fn encode_scheduled_attachments(attachments: Vec<ComposeAttachment>) -> Vec<ScheduledAttachment> {
    attachments
        .into_iter()
        .map(|a| ScheduledAttachment {
            filename: a.filename,
            content_type: a.content_type,
            // 先取长度再移动 data，避免 base64 长度反推字节数（padding 会算错）
            size: a.data.len() as u64,
            data_base64: BASE64.encode(&a.data),
        })
        .collect()
}

/// 列表展示只需要附件元数据，正文不必回传给前端。
fn attachment_metadata(attachments: &[ScheduledAttachment]) -> Vec<Attachment> {
    attachments.iter().map(ScheduledAttachment::metadata).collect()
}

#[tauri::command]
pub async fn schedule_mail(
    app_handle: tauri::AppHandle,
    account_id: String,
    from: MailAddress,
    to: Vec<MailAddress>,
    cc: Vec<MailAddress>,
    bcc: Vec<MailAddress>,
    subject: String,
    body_text: String,
    body_html: Option<String>,
    attachments: Vec<ComposeAttachment>,
    scheduled_at: chrono::DateTime<chrono::Utc>,
) -> CommandResult<ScheduledMail> {
    let now = chrono::Utc::now();
    if scheduled_at <= now {
        return Err(CommandError::message("定时发送时间必须晚于当前时间"));
    }
    // 账户可能在到点前被删除；提前校验让用户在写信窗口立刻看到错误，而不是等到发送时
    with_store(&app_handle.state::<AppState>(), |store| {
        store.get_account(&account_id)
    })?
    .ok_or_else(|| CommandError::message("账户不存在，无法定时发送"))?;

    let attachments = encode_scheduled_attachments(attachments);
    let record = ScheduledMailRecord {
        mail: ScheduledMail {
            id: uuid::Uuid::new_v4().to_string(),
            account_id,
            from,
            to,
            cc,
            bcc,
            subject,
            body_text,
            body_html,
            attachments: attachment_metadata(&attachments),
            scheduled_at,
            created_at: now,
            status: "pending".to_string(),
            last_error: String::new(),
        },
        attachments,
    };

    let app_handle_clone = app_handle.clone();
    tauri::async_runtime::spawn_blocking(move || {
        with_store(&app_handle_clone.state::<AppState>(), |store| {
            store.insert_scheduled_mail(&record)
        })?;
        Ok::<ScheduledMail, CommandError>(record.mail)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

#[tauri::command]
pub fn list_scheduled_mails(app_handle: tauri::AppHandle) -> CommandResult<Vec<ScheduledMail>> {
    with_store(&app_handle.state::<AppState>(), |store| {
        store.list_scheduled_mails()
    })
}

/// 取消定时发送：只删本地记录，服务器上没有留下任何痕迹（邮件还没发出去）。
#[tauri::command]
pub fn cancel_scheduled_mail(app_handle: tauri::AppHandle, id: String) -> CommandResult<()> {
    with_store(&app_handle.state::<AppState>(), |store| {
        store.cancel_scheduled_mail(&id)
    })
}

/// 失败任务重试：改回待发送并把时间设为当前，下一次轮询就会发送。
#[tauri::command]
pub fn retry_scheduled_mail(app_handle: tauri::AppHandle, id: String) -> CommandResult<()> {
    with_store(&app_handle.state::<AppState>(), |store| {
        store.retry_scheduled_mail(&id, chrono::Utc::now())
    })
}

/// 启动后台调度线程。应用运行期间每 [`SCHEDULED_POLL_SECS`] 秒检查一次到期任务。
///
/// 定时是纯本地能力：应用没运行时不发送，界面上已说明这一点。
pub fn start_scheduled_mail_worker(app_handle: tauri::AppHandle) {
    std::thread::spawn(move || {
        // 数据库由前端启动后调用 `init_store` 才就绪，因此首次重置放在第一轮轮询里做，
        // 失败（库还没打开）就留到下一轮再试，而不是启动瞬间直接放弃。
        let mut reset_done = false;
        loop {
            std::thread::sleep(Duration::from_secs(SCHEDULED_POLL_SECS));
            if !reset_done {
                match with_store(&app_handle.state::<AppState>(), |store| {
                    store.reset_sending_scheduled_mails()
                }) {
                    Ok(_) => reset_done = true,
                    Err(e) => log::debug!("暂未重置定时发送任务状态: {}", e),
                }
            }
            let due = match with_store(&app_handle.state::<AppState>(), |store| {
                store.due_scheduled_mails()
            }) {
                Ok(due) => due,
                Err(e) => {
                    log::warn!("读取定时发送任务失败: {}", e);
                    continue;
                }
            };
            for record in due {
                dispatch_scheduled_mail(&app_handle, record);
            }
        }
    });
}

/// 发送一条到期任务：状态机 `pending` → `sending` → 成功删除 / 失败 `failed`。
///
/// 先标记 `sending` 再发送，避免下一轮轮询把同一封邮件重复取出。
fn dispatch_scheduled_mail(app_handle: &tauri::AppHandle, record: ScheduledMailRecord) {
    let state = app_handle.state::<AppState>();
    let id = record.mail.id.clone();
    if let Err(e) = with_store(&state, |store| store.mark_scheduled_sending(&id)) {
        log::warn!("标记定时发送任务 {} 失败: {}", id, e);
        return;
    }

    let account = match with_store(&state, |store| store.get_account(&record.mail.account_id)) {
        Ok(Some(account)) => account,
        Ok(None) => {
            mark_scheduled_failed(app_handle, &id, "账户已被删除，定时发送取消");
            return;
        }
        Err(e) => {
            mark_scheduled_failed(app_handle, &id, &format!("读取账户失败: {}", e));
            return;
        }
    };

    let mut attachments = Vec::with_capacity(record.attachments.len());
    for attachment in &record.attachments {
        match BASE64.decode(&attachment.data_base64) {
            Ok(data) => attachments.push(smtp::FileAttachment {
                filename: attachment.filename.clone(),
                content_type: attachment.content_type.clone(),
                data,
            }),
            Err(e) => {
                mark_scheduled_failed(
                    app_handle,
                    &id,
                    &format!("附件 {} 解码失败: {}", attachment.filename, e),
                );
                return;
            }
        }
    }

    let compose = smtp::ComposeMail {
        from: record.mail.from.clone(),
        to: record.mail.to.clone(),
        cc: record.mail.cc.clone(),
        bcc: record.mail.bcc.clone(),
        subject: record.mail.subject.clone(),
        body_text: record.mail.body_text.clone(),
        body_html: record.mail.body_html.clone(),
        attachments,
    };

    let raw = match smtp::send_mail(&account, &compose) {
        Ok(raw) => raw,
        Err(e) => {
            mark_scheduled_failed(app_handle, &id, &format!("发送失败: {}", e));
            return;
        }
    };

    // 发送成功：归档是尽力而为，失败不影响删除记录（否则会被反复重发）
    archive_to_sent(&state, &account, &raw);
    match with_store(&state, |store| store.delete_scheduled_mail(&id)) {
        Ok(()) => {
            log::info!("定时邮件 {} 已发送", id);
            let _ = app_handle.emit("scheduled-mail-updated", record.mail.id.clone());
        }
        Err(e) => log::warn!("邮件已发送但删除定时任务 {} 失败: {}", id, e),
    }
}

fn mark_scheduled_failed(app_handle: &tauri::AppHandle, id: &str, reason: &str) {
    log::warn!("定时发送任务 {} 失败: {}", id, reason);
    if let Err(e) = with_store(&app_handle.state::<AppState>(), |store| {
        store.mark_scheduled_failed(id, reason)
    }) {
        log::warn!("写入定时发送失败原因 {} 失败: {}", id, e);
    }
    // 失败后状态变为 failed，通知前端刷新，否则面板里会一直显示「等待发送」
    let _ = app_handle.emit("scheduled-mail-updated", id.to_string());
}

#[tauri::command]
pub async fn toggle_message_read(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    message_id: String,
    is_read: bool,
) -> CommandResult<()> {
    let account_id = account.id.clone();
    let (uid, folder) = with_store(&app_handle.state::<AppState>(), |store| {
        store.toggle_message_read(&message_id, is_read)?;
        store
            .get_message_uid_and_folder(&message_id)?
            .ok_or_else(|| StoreError::message("邮件不存在或无 UID"))
    })?;

    // 先本地落库、再尝试同步服务器：服务器离线时 UI 依然保持一致
    let account_clone = account.clone();
    let account_id_for_session = account_id.clone();
    let folder_clone = folder.clone();
    let app_handle_clone = app_handle.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        if let Ok(mut session) = get_imap_session(&state, &account_clone) {
            if sync::set_flags_seen(&mut session, &folder_clone, uid, is_read).is_ok() {
                return_imap_session(&state, &account_id_for_session, session);
            }
        }
    })
    .await;

    with_store(&app_handle.state::<AppState>(), |store| {
        store
            .update_folder_unread_count(&account_id, &folder)
            .map(|_| ())
    })
}

/// 把整个文件夹标记为已读：先本地批量置位，再尝试同步服务器。
///
/// 服务器同步失败不影响本地结果（离线时 UI 仍一致），失败时下次同步会以服务器状态为准。
#[tauri::command]
pub async fn mark_folder_read(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    folder: String,
) -> CommandResult<u32> {
    let account_id = account.id.clone();
    let marked = with_store(&app_handle.state::<AppState>(), |store| {
        store.mark_folder_messages_read(&account_id, &folder)
    })?;

    let account_clone = account.clone();
    let account_id_for_session = account_id.clone();
    let folder_clone = folder.clone();
    let app_handle_clone = app_handle.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        if let Ok(mut session) = get_imap_session(&state, &account_clone) {
            if sync::mark_folder_seen(&mut session, &folder_clone).is_ok() {
                return_imap_session(&state, &account_id_for_session, session);
            }
        }
    })
    .await;

    with_store(&app_handle.state::<AppState>(), |store| {
        store
            .update_folder_unread_count(&account_id, &folder)
            .map(|_| ())
    })?;

    Ok(marked)
}

#[tauri::command]
pub fn snooze_message(
    state: State<'_, AppState>,
    message_id: String,
    until: Option<String>,
) -> CommandResult<()> {
    // 纯本地视图状态，不需要 IMAP 往返：服务器没有 snooze 概念，
    // 只在本机把邮件从列表隐藏到指定时间，到点前端自动恢复。
    let normalized = match until {
        Some(raw) if !raw.is_empty() => {
            let parsed = chrono::DateTime::parse_from_rfc3339(&raw)
                .map_err(|_| CommandError::message("稍后提醒时间格式无效"))?
                .with_timezone(&chrono::Utc);
            Some(parsed.to_rfc3339())
        }
        _ => None,
    };
    with_store(&state, |store| {
        store.set_message_snoozed(&message_id, normalized.as_deref())
    })?;
    Ok(())
}

#[tauri::command]
pub async fn toggle_message_flagged(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    message_id: String,
    is_flagged: bool,
) -> CommandResult<()> {
    let account_id = account.id.clone();
    let (uid, folder) = with_store(&app_handle.state::<AppState>(), |store| {
        store.toggle_message_flagged(&message_id, is_flagged)?;
        store
            .get_message_uid_and_folder(&message_id)?
            .ok_or_else(|| StoreError::message("邮件不存在或无 UID"))
    })?;

    let account_clone = account.clone();
    let app_handle_clone = app_handle.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        if let Ok(mut session) = get_imap_session(&state, &account_clone) {
            if sync::set_flags_flagged(&mut session, &folder, uid, is_flagged).is_ok() {
                return_imap_session(&state, &account_id, session);
            }
        }
    })
    .await;

    Ok(())
}

#[tauri::command]
pub async fn delete_message(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    message_id: String,
) -> CommandResult<()> {
    let state = app_handle.state::<AppState>();
    let (uid, folder) = with_store(&state, |store| {
        store
            .get_message_uid_and_folder(&message_id)?
            .ok_or_else(|| StoreError::message("邮件不存在或无 UID"))
    })?;

    // 本地草稿（uid = 0）只存在本地，没有服务器副本可删
    if uid == 0 {
        with_store(&state, |store| store.delete_message(&message_id))?;
        return Ok(());
    }

    // 不在废纸篓的邮件先移过去，只有在废纸篓里再删才是永久删除
    let trash_folder = resolve_account_folder(&state, &account.id, SpecialUse::Trash)?;
    let target_folder = trash_folder.filter(|name| name != &folder);

    // 本地直接删行、不把行搬到废纸篓：服务器的 COPY/MOVE 会给邮件分配新的 UID，
    // 本地若沿用旧 UID 会与下次同步下来的同一封邮件撞成两条记录。
    with_store(&state, |store| store.delete_message(&message_id))?;

    let account_clone = account.clone();
    let account_id = account.id.clone();
    let folder_clone = folder.clone();
    let target_clone = target_folder.clone();
    let app_handle_clone = app_handle.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        if let Ok(mut session) = get_imap_session(&state, &account_clone) {
            let result = match &target_clone {
                Some(dest) => sync::move_message(&mut session, &folder_clone, uid, dest),
                None => sync::delete_message_from_server(&mut session, &folder_clone, uid),
            };
            if result.is_ok() {
                return_imap_session(&state, &account_id, session);
            }
        }
    })
    .await;

    with_store(&state, |store| {
        store.update_folder_unread_count(&account.id, &folder)?;
        Ok(())
    })
}

#[tauri::command]
pub fn search_messages(
    state: State<'_, AppState>,
    account_id: String,
    query: String,
) -> CommandResult<Vec<MailMessage>> {
    with_store(&state, |store| {
        store.search_messages(&account_id, &query, 100)
    })
}

/// 跨账户全局搜索：统一收件箱或未选中账户时使用，命中所有账户的本地缓存。
#[tauri::command]
pub fn search_all_messages(
    state: State<'_, AppState>,
    query: String,
) -> CommandResult<Vec<MailMessage>> {
    with_store(&state, |store| store.search_all_messages(&query, 200))
}

#[tauri::command]
pub fn get_thread_messages(
    state: State<'_, AppState>,
    account_id: String,
    subject: String,
) -> CommandResult<Vec<MailMessage>> {
    with_store(&state, |store| {
        store.get_thread_messages(&account_id, &subject)
    })
}

/// 收件人自动补全：从本地历史邮件里聚合联系人，`account_id` 为空时跨账户聚合。
#[tauri::command]
pub fn list_contacts(
    state: State<'_, AppState>,
    account_id: Option<String>,
    limit: Option<u32>,
) -> CommandResult<Vec<Contact>> {
    with_store(&state, |store| {
        store.list_contacts(account_id.as_deref(), limit.unwrap_or(20))
    })
}

#[tauri::command]
pub fn localize_folder_name(
    raw_name: String,
    server_host: String,
    attributes: Vec<String>,
) -> CommandResult<MailFolder> {
    let decoded_name = client::decode_modified_utf7(&raw_name);
    let session = imap::ImapSession::new(&server_host);
    session
        .list_folders(
            &[(raw_name, decoded_name, "/".to_string(), attributes)],
            None,
        )
        .into_iter()
        .next()
        .ok_or_else(|| CommandError::message("无法本地化文件夹名"))
}

#[tauri::command]
pub fn get_provider_presets() -> Vec<ProviderPreset> {
    model::provider_presets().to_vec()
}

#[derive(Debug, serde::Serialize)]
pub struct SyncResult {
    pub folder: String,
    pub total_fetched: u32,
    pub new_saved: u32,
    /// 服务器上是否还有更早的邮件可继续加载。
    pub has_more: bool,
    /// 服务器 UIDVALIDITY 已变化（本地缓存被整目录清空并重拉）。
    /// 前端据此丢弃列表里的旧数据重新加载，避免展示与服务器错位的邮件。
    pub uid_reset: bool,
}

/// 单个拖入附件的体积上限，避免一次 IPC 搬运过大的内容。
const MAX_DROPPED_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// 读取拖拽进写信窗口的本地文件，转成可直接发送的附件。
///
/// Tauri 的窗口级拖放事件只给文件路径（`onDragDropEvent` 的 `paths`），
/// WebView2 下 HTML5 drop 拿不到 `File` 对象，所以字节必须由后端读。
#[tauri::command]
pub async fn read_attachment_file(path: String) -> CommandResult<ComposeAttachment> {
    tauri::async_runtime::spawn_blocking(move || {
        let metadata =
            std::fs::metadata(&path).map_err(|e| CommandError::message(format!("读取附件失败: {}", e)))?;
        if !metadata.is_file() {
            return Err(CommandError::message("只能拖入文件，不能拖入文件夹"));
        }
        if metadata.len() > MAX_DROPPED_ATTACHMENT_BYTES {
            return Err(CommandError::message("附件超过 25MB，无法添加"));
        }
        let data = std::fs::read(&path)
            .map_err(|e| CommandError::message(format!("读取附件失败: {}", e)))?;
        // 只取文件名部分，路径里的目录结构不该出现在邮件里。
        let filename = std::path::Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.to_string())
            .ok_or_else(|| CommandError::message("无法识别附件文件名"))?;
        Ok(ComposeAttachment {
            content_type: crate::mail::text::guess_content_type(&filename),
            filename,
            data,
        })
    })
    .await
    .map_err(|e| CommandError::message(format!("任务执行失败: {}", e)))?
}

#[tauri::command]
pub async fn save_attachment(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    folder_name: String,
    uid: u32,
    filename: String,
) -> CommandResult<()> {
    let account_id = account.id.clone();
    let account_clone = account.clone();
    let folder_name_clone = folder_name.clone();
    let filename_clone = filename.clone();
    let app_handle_clone = app_handle.clone();

    let data = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        let mut session = get_imap_session(&state, &account_clone)?;
        let data =
            sync::fetch_attachment_data(&mut session, &folder_name_clone, uid, &filename_clone)?;
        return_imap_session(&state, &account_id, session);
        Ok::<Vec<u8>, CommandError>(data)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))??;

    // 文件对话框是阻塞调用，放到阻塞线程池里，别堵住异步运行时
    let file_path = tauri::async_runtime::spawn_blocking(move || {
        app_handle
            .dialog()
            .file()
            .set_file_name(&filename)
            .blocking_save_file()
    })
    .await
    .map_err(|e| format!("打开保存对话框失败: {}", e))?;

    if let Some(path) = file_path.and_then(|p| p.as_path().map(|p| p.to_path_buf())) {
        std::fs::write(&path, &data).map_err(|e| format!("写入文件失败: {}", e))?;
    }

    Ok(())
}

#[tauri::command]
pub async fn open_attachment(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    folder_name: String,
    uid: u32,
    filename: String,
) -> CommandResult<()> {
    let account_id = account.id.clone();
    let account_clone = account.clone();
    let folder_name_clone = folder_name.clone();
    let filename_clone = filename.clone();
    let app_handle_clone = app_handle.clone();

    let data = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        let mut session = get_imap_session(&state, &account_clone)?;
        let data =
            sync::fetch_attachment_data(&mut session, &folder_name_clone, uid, &filename_clone)?;
        return_imap_session(&state, &account_id, session);
        Ok::<Vec<u8>, CommandError>(data)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))??;

    // 预览不经过保存对话框：写到临时目录后交给系统默认程序，
    // 文件名必须先清洗，否则远端传来的 `../x` 会写到临时目录之外。
    let path = tauri::async_runtime::spawn_blocking(move || {
        let dir = std::env::temp_dir().join("swallowmail-attachments");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败: {}", e))?;
        let path = dir.join(crate::mail::text::sanitize_filename(&filename));
        std::fs::write(&path, &data).map_err(|e| format!("写入临时文件失败: {}", e))?;
        Ok::<std::path::PathBuf, CommandError>(path)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))??;

    tauri_plugin_opener::open_path(&path, None::<&str>)
        .map_err(|e| format!("打开附件失败: {}", e))?;
    Ok(())
}

#[tauri::command]
pub fn save_draft(
    state: State<'_, AppState>,
    account_id: String,
    subject: String,
    sender: String,
    recipients: String,
    bcc: Option<String>,
    body_text: Option<String>,
    body_html: Option<String>,
    draft_id: Option<String>,
) -> CommandResult<String> {
    // 草稿落到账户实际的草稿箱原始名，避免 Gmail 这类 `[Gmail]/Drafts` 账户在本地草稿箱看不到
    let folder_name = resolve_account_folder(&state, &account_id, SpecialUse::Drafts)?
        .unwrap_or_else(|| "Drafts".to_string());
    with_store(&state, |store| {
        store.save_draft(
            &account_id,
            &folder_name,
            &subject,
            &sender,
            &recipients,
            bcc.as_deref(),
            body_text.as_deref(),
            body_html.as_deref(),
            draft_id.as_deref(),
        )
    })
}

#[tauri::command]
pub fn delete_draft(state: State<'_, AppState>, draft_id: String) -> CommandResult<()> {
    with_store(&state, |store| store.delete_message(&draft_id))
}

#[tauri::command]
pub fn disconnect_imap(state: State<'_, AppState>, account_id: String) -> CommandResult<()> {
    stop_idle_watch_inner(&state, &account_id);
    let mut sessions = state
        .imap_sessions
        .lock()
        .map_err(|e| CommandError::SessionLock(e.to_string()))?;
    sessions.remove(&account_id);
    Ok(())
}

/// IDLE 事件载荷；前端据此判断哪个账户的哪个文件夹有新变化。
#[derive(Debug, Clone, Serialize)]
pub struct IdleEvent {
    pub account_id: String,
    pub folder: String,
}

const IDLE_COALESCE_WINDOW: Duration = Duration::from_secs(60);
/// 单账户最多同时挂几条 IDLE 连接。每家服务器对同账户的并发连接都有上限（常见 5~10），
/// 全文件夹都挂会被限流或互踢，因此按「收件箱 > 特殊文件夹 > 其它」优先取前几条。
pub const IDLE_MAX_FOLDERS_PER_ACCOUNT: usize = 4;

/// IDLE 监听表键：账户 ID 与文件夹名用 NUL 分隔，便于按账户前缀批量清理。
fn idle_key(account_id: &str, folder_name: &str) -> String {
    format!("{}\u{0}{}", account_id, folder_name)
}

fn idle_account_prefix(account_id: &str) -> String {
    format!("{}\u{0}", account_id)
}

/// 停止某账户全部文件夹的 IDLE 监听（切换账户、改密码、删除账户时调用）。
fn stop_idle_watch_inner(state: &AppState, account_id: &str) {
    if let Ok(mut watchers) = state.idle_watchers.lock() {
        let prefix = idle_account_prefix(account_id);
        let keys: Vec<String> = watchers
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in keys {
            if let Some(stop) = watchers.remove(&key) {
                stop.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// 为某个账户的某个文件夹启动 IMAP IDLE 监听。
///
/// 每个文件夹使用一条独立连接（不进连接池），服务器推送 `EXISTS` 等变化时
/// 通过 `imap-idle` 事件通知前端立即同步；轮询仍然保留作为兜底。
/// 服务器不支持 IDLE 时线程安静退出，前端继续按同步间隔轮询。
#[tauri::command]
pub fn start_idle_watch(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    folder_name: String,
) -> CommandResult<()> {
    let account_id = account.id.clone();
    let key = idle_key(&account_id, &folder_name);
    let stop = Arc::new(AtomicBool::new(false));
    {
        let state = app_handle.state::<AppState>();
        let mut watchers = state
            .idle_watchers
            .lock()
            .map_err(|e| CommandError::SessionLock(e.to_string()))?;
        let already_watched = watchers.contains_key(&key);
        if already_watched {
            // 已在该文件夹上监听：直接复用，避免每次切换账户都重新登录一遍
            return Ok(());
        }
        let prefix = idle_account_prefix(&account_id);
        let active = watchers.keys().filter(|k| k.starts_with(&prefix)).count();
        if active >= IDLE_MAX_FOLDERS_PER_ACCOUNT {
            return Err(CommandError::message(format!(
                "该账户 IDLE 监听已达上限 {} 个文件夹",
                IDLE_MAX_FOLDERS_PER_ACCOUNT
            )));
        }
        watchers.insert(key.clone(), stop.clone());
    }

    let thread_account = account.clone();
    let thread_folder = folder_name.clone();
    let thread_app = app_handle.clone();
    std::thread::Builder::new()
        .name(format!("imap-idle-{}", account_id))
        .spawn(move || {
            let connect_and_select = || -> Option<client::TlsSession> {
                // 长驻线程持有的是启动时的账户快照，OAuth2 refresh token 可能已被
                // 轮换落库；重连前重新取一次，避免拿过期凭据认证被拒。
                let account = with_store(&thread_app.state::<AppState>(), |store| {
                    store.get_account(&thread_account.id)
                })
                .ok()
                .flatten()
                .unwrap_or_else(|| thread_account.clone());
                match client::connect(&account) {
                    Ok(mut session) => match session.select(&thread_folder) {
                        Ok(_) => Some(session),
                        Err(error) => {
                            log::debug!("IDLE 选择文件夹 {} 失败: {}", thread_folder, error);
                            None
                        }
                    },
                    Err(error) => {
                        log::debug!("IDLE 连接 {} 失败: {}", account.id, error);
                        None
                    }
                }
            };

            let mut session = match connect_and_select() {
                Some(session) => session,
                None => return,
            };

            while !stop.load(Ordering::Relaxed) {
                // imap 3.x 的 IDLE 是 `session.idle()` 返回 Handle，由 Handle 自己负责
                // 发起 IDLE 与结束时的 DONE；`keepalive(false)` 让每次等待到一个窗口就返回
                // `TimedOut`，线程才能定期检查停止标志并重新发起 IDLE。
                let outcome = {
                    let mut handle = session.idle();
                    handle.timeout(IDLE_COALESCE_WINDOW).keepalive(false);
                    handle.wait_while(::imap::extensions::idle::stop_on_any)
                };
                match outcome {
                    Ok(::imap::extensions::idle::WaitOutcome::MailboxChanged) => {
                        let _ = thread_app.emit(
                            "imap-idle",
                            IdleEvent {
                                account_id: thread_account.id.clone(),
                                folder: thread_folder.clone(),
                            },
                        );
                        // 一次变化可能带来多行 unsolicited 响应；重新连接把缓冲区清空，
                        // 避免残留响应被下一次 IDLE 的 `+` 握手误读。
                        drop(session);
                        session = match connect_and_select() {
                            Some(session) => session,
                            None => return,
                        };
                    }
                    Ok(::imap::extensions::idle::WaitOutcome::TimedOut) => {}
                    Err(error) => {
                        log::debug!("IDLE 不可用，回退到轮询: {}", error);
                        return;
                    }
                }
            }
        })
        .map_err(|e| CommandError::message(format!("启动 IDLE 线程失败: {}", e)))?;

    Ok(())
}

/// 停止某个账户的 IDLE 监听（切换账户或删除账户时调用）。
#[tauri::command]
pub fn stop_idle_watch(state: State<'_, AppState>, account_id: String) -> CommandResult<()> {
    stop_idle_watch_inner(&state, &account_id);
    Ok(())
}

/// 同步「关闭窗口时最小化到托盘」偏好，供窗口关闭事件读取。
#[tauri::command]
pub fn set_close_to_tray(state: State<'_, AppState>, enabled: bool) -> CommandResult<()> {
    state.close_to_tray.store(enabled, Ordering::Relaxed);
    Ok(())
}

/// 更新任务栏标题与托盘提示里的未读数。
///
/// 前端在未读计数变化后调用；标题形如 `SwallowMail - 未读邮件3封`，托盘提示同步显示未读数。
/// 未读放在应用名右侧而非前置括号：任务栏按钮空间不足时标题会从右向左截断，
/// 前置的 `(3)` 最先消失，用户反而看不到未读数。
#[tauri::command]
pub fn update_unread_badge(app: tauri::AppHandle, count: u32) -> CommandResult<()> {
    if let Some(window) = app.get_webview_window("main") {
        let title = if count > 0 {
            format!("SwallowMail - 未读邮件{}封", count)
        } else {
            "SwallowMail".to_string()
        };
        let _ = window.set_title(&title);
    }
    if let Some(tray) = app.tray_by_id("main") {
        let tooltip = if count > 0 {
            format!("SwallowMail — {} 封未读", count)
        } else {
            "SwallowMail".to_string()
        };
        let _ = tray.set_tooltip(Some(tooltip));
    }
    Ok(())
}

/// 弹出「收到新邮件」系统通知。
///
/// 不走 `tauri-plugin-notification`：该插件在 dev 模式（exe 位于 `target/debug`）下会跳过
/// `AppUserModelID`，Windows 找不到 AUMID 就把通知标题退化成「Windows PowerShell」。
/// 这里显式带上启动时已注册的 AUMID，安装版与 dev 模式都能显示应用名。
#[tauri::command]
pub fn show_new_mail_notification(title: String, body: String) -> CommandResult<()> {
    #[cfg(windows)]
    {
        notify_rust::Notification::new()
            .app_id(crate::APP_USER_MODEL_ID)
            .summary(&title)
            .body(&body)
            .show()
            .map_err(|e| CommandError::message(format!("发送系统通知失败: {}", e)))?;
    }
    #[cfg(not(windows))]
    {
        // 非 Windows 平台暂不支持自绘通知，保持静默避免阻塞同步流程
        let _ = (title, body);
    }
    Ok(())
}

#[tauri::command]
pub fn refresh_unread_counts(
    state: State<'_, AppState>,
    account_id: String,
) -> CommandResult<Vec<(String, u32)>> {
    with_store(&state, |store| {
        store.refresh_folder_unread_counts(&account_id)
    })
}

/// 用服务器 `STATUS` 的未读数纠正本地计数。
///
/// 本地计数只在同步和已读操作时变化，其他客户端把邮件读掉后本地会一直偏高；
/// 这里逐个文件夹查一次 `STATUS (UNSEEN)`，把成功拿到的结果整体覆盖本地 `folders.unread_count`。
///
/// 单个文件夹失败（服务器已删除该文件夹、名称编码不被支持等）只跳过它，不影响其他文件夹：
/// 拿到的每个值都是服务器真值，写进本地不会造成前后端不一致。全部失败时返回空列表，
/// 前端据此不做任何覆盖，保留本地实时计数。
#[tauri::command]
pub async fn sync_unread_from_server(
    app_handle: tauri::AppHandle,
    account: MailAccount,
) -> CommandResult<Vec<(String, u32)>> {
    let account_id = account.id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        let folders = with_store(&state, |store| store.list_folders(&account_id))?;
        if folders.is_empty() {
            return Ok(Vec::new());
        }

        let mut session = get_imap_session(&state, &account)?;
        let mut counts = Vec::with_capacity(folders.len());
        for folder in &folders {
            if let Ok(unseen) = sync::folder_unseen_count(&mut session, &folder.name) {
                counts.push((folder.name.clone(), unseen));
            }
        }
        // 会话已连续执行多次 STATUS，状态干净，放回池中复用
        return_imap_session(&state, &account_id, session);

        if !counts.is_empty() {
            with_store(&state, |store| {
                store.set_folder_unread_counts(&account_id, &counts)
            })?;
        }
        Ok::<Vec<(String, u32)>, CommandError>(counts)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

#[tauri::command]
pub async fn move_message(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    message_id: String,
    dest_folder: String,
) -> CommandResult<()> {
    let (uid, source_folder) = with_store(&app_handle.state::<AppState>(), |store| {
        let (uid, folder) = store
            .get_message_uid_and_folder(&message_id)?
            .ok_or_else(|| StoreError::message("邮件不存在或无 UID"))?;
        store.move_message_to_folder(&message_id, &dest_folder)?;
        Ok((uid, folder))
    })?;

    let account_id = account.id.clone();
    let account_clone = account.clone();
    let app_handle_clone = app_handle.clone();
    let source_folder_clone = source_folder.clone();
    let dest_folder_clone = dest_folder.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        if let Ok(mut session) = get_imap_session(&state, &account_clone) {
            if sync::move_message(&mut session, &source_folder_clone, uid, &dest_folder_clone)
                .is_ok()
            {
                return_imap_session(&state, &account_id, session);
            }
        }
    })
    .await;

    with_store(&app_handle.state::<AppState>(), |store| {
        store.update_folder_unread_count(&account.id, &source_folder)?;
        store.update_folder_unread_count(&account.id, &dest_folder)?;
        Ok(())
    })
}

#[tauri::command]
pub fn list_all_inbox_messages(
    state: State<'_, AppState>,
    account_id: String,
    limit: u32,
) -> CommandResult<Vec<MailMessage>> {
    with_store(&state, |store| {
        store.list_all_inbox_messages(&account_id, limit)
    })
}

#[tauri::command]
pub fn save_rule(state: State<'_, AppState>, rule: MailRule) -> CommandResult<()> {
    with_store(&state, |store| store.save_rule(&rule))
}

#[tauri::command]
pub fn list_rules(state: State<'_, AppState>, account_id: String) -> CommandResult<Vec<MailRule>> {
    with_store(&state, |store| store.list_rules(&account_id))
}

#[tauri::command]
pub fn delete_rule(state: State<'_, AppState>, rule_id: String) -> CommandResult<()> {
    with_store(&state, |store| store.delete_rule(&rule_id))
}

#[tauri::command]
pub fn list_templates(state: State<'_, AppState>) -> CommandResult<Vec<MailTemplate>> {
    with_store(&state, |store| store.list_templates())
}

#[tauri::command]
pub fn save_template(state: State<'_, AppState>, template: MailTemplate) -> CommandResult<()> {
    with_store(&state, |store| store.save_template(&template))
}

#[tauri::command]
pub fn delete_template(state: State<'_, AppState>, template_id: String) -> CommandResult<()> {
    with_store(&state, |store| store.delete_template(&template_id))
}

#[tauri::command]
pub fn list_labels(state: State<'_, AppState>) -> CommandResult<Vec<MailLabel>> {
    with_store(&state, |store| store.list_labels())
}

#[tauri::command]
pub fn save_label(state: State<'_, AppState>, label: MailLabel) -> CommandResult<()> {
    with_store(&state, |store| store.save_label(&label))
}

#[tauri::command]
pub fn delete_label(state: State<'_, AppState>, label_id: String) -> CommandResult<()> {
    with_store(&state, |store| store.delete_label(&label_id))
}

#[tauri::command]
pub fn set_message_label(
    state: State<'_, AppState>,
    message_id: String,
    label_id: String,
    assigned: bool,
) -> CommandResult<()> {
    with_store(&state, |store| {
        store.set_message_label(&message_id, &label_id, assigned)
    })
}

#[tauri::command]
pub fn list_messages_by_label(
    state: State<'_, AppState>,
    label_id: String,
    limit: Option<u32>,
) -> CommandResult<Vec<MailMessage>> {
    with_store(&state, |store| {
        store.list_messages_by_label(&label_id, limit.unwrap_or(200))
    })
}

#[tauri::command]
pub fn list_virtual_folders(state: State<'_, AppState>) -> CommandResult<Vec<VirtualFolder>> {
    with_store(&state, |store| store.list_virtual_folders())
}

#[tauri::command]
pub fn save_virtual_folder(
    state: State<'_, AppState>,
    folder: VirtualFolder,
) -> CommandResult<()> {
    with_store(&state, |store| store.save_virtual_folder(&folder))
}

#[tauri::command]
pub fn delete_virtual_folder(
    state: State<'_, AppState>,
    folder_id: String,
) -> CommandResult<()> {
    with_store(&state, |store| store.delete_virtual_folder(&folder_id))
}

#[tauri::command]
pub fn list_remote_image_senders(
    state: State<'_, AppState>,
) -> CommandResult<Vec<RemoteImageSender>> {
    with_store(&state, |store| store.list_remote_image_senders())
}

#[tauri::command]
pub fn set_remote_image_sender(
    state: State<'_, AppState>,
    address: String,
    policy: RemoteImagePolicy,
) -> CommandResult<()> {
    with_store(&state, |store| {
        store.set_remote_image_sender(&address, policy)
    })
}

#[tauri::command]
pub fn clear_remote_image_sender(
    state: State<'_, AppState>,
    address: String,
) -> CommandResult<()> {
    with_store(&state, |store| store.clear_remote_image_sender(&address))
}

#[tauri::command]
pub fn list_messages_by_virtual_folder(
    state: State<'_, AppState>,
    folder_id: String,
    limit: Option<u32>,
) -> CommandResult<Vec<MailMessage>> {
    with_store(&state, |store| {
        store.list_messages_by_virtual_folder(&folder_id, limit.unwrap_or(200))
    })
}

#[tauri::command]
pub fn save_folder_mapping(
    state: State<'_, AppState>,
    account_id: String,
    mapping: FolderMapping,
) -> CommandResult<()> {
    with_store(&state, |store| {
        store.save_folder_mapping(&account_id, &mapping)
    })
}

#[tauri::command]
pub fn get_folder_mapping(
    state: State<'_, AppState>,
    account_id: String,
) -> CommandResult<FolderMapping> {
    with_store(&state, |store| store.get_folder_mapping(&account_id))
}