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
use crate::mail::ai;
use crate::mail::app_lock;
use crate::mail::auto_reply;
use crate::mail::calendar::{ics, CalendarError};
use crate::mail::carddav;
use crate::mail::carddav::client::CardDavSession;
use crate::mail::folder;
use crate::mail::imap;
use crate::mail::imap::client;
use crate::mail::imap::pool::LruPool;
use crate::mail::imap::sync;
use crate::mail::model::{
    self, AccountType, AiConfig, Attachment, AuthType, AutoReplyConfig, CalendarEvent,
    CalendarReminder, CardDavConfig, CardDavContact, Contact, FolderMapping, MailAccount,
    MailAddress, MailFolder, MailLabel, MailMessage, MailRule, MailTask, MailTemplate,
    ProviderPreset, RemoteImagePolicy, RemoteImageSender, RuleAction, ScheduledAttachment,
    ScheduledMail, ScheduledMailRecord, SpecialUse, VirtualFolder, WidgetSummary,
};
use crate::mail::oauth;
use crate::mail::pop3;
use crate::mail::rules;
use crate::mail::smtp;
use crate::mail::store::{DraftSnapshot, MailStore, StoreError};
use crate::mail::unsubscribe;
use chrono::Utc;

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
    #[error(transparent)]
    Calendar(#[from] CalendarError),
    #[error(transparent)]
    Ai(#[from] ai::AiError),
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
    /// 正在执行自动回复的账户 ID。
    ///
    /// 手动同步与轮询可能同时命中同一个收件箱，两轮都读到「这个发件人还没回过」
    /// 就会给对方发两封。这里按账户串行化，后到的一轮直接跳过。
    pub auto_reply_in_flight: Mutex<std::collections::HashSet<String>>,
    /// 桌面小组件窗口当前是否可见。
    ///
    /// 托盘勾选项、设置页开关、小组件窗口本身三处都以它为准；窗口真实状态由
    /// [`apply_widget_visibility`] 维护，其他位置不要直接 `show` / `hide`。
    pub widget_visible: AtomicBool,
    /// 应用锁当前是否拦在前面。
    ///
    /// 只表示「设了 PIN 且这次启动还没验证过」，不表示主窗口此刻一定停在锁屏上。
    /// 由 `get_app_lock_state` 写入、`verify_app_lock_pin` 通过后清掉；
    /// 小组件据此拒绝在锁屏期间展示邮件标题，否则托盘菜单能绕过锁屏看到收件箱。
    pub app_locked: AtomicBool,
}

impl AppState {
    pub fn new() -> Self {
        AppState {
            store: Mutex::new(None),
            imap_sessions: Mutex::new(LruPool::new(IMAP_POOL_MAX)),
            idle_watchers: Mutex::new(std::collections::HashMap::new()),
            close_to_tray: AtomicBool::new(true),
            auto_reply_in_flight: Mutex::new(std::collections::HashSet::new()),
            widget_visible: AtomicBool::new(false),
            // 默认不拦：没设 PIN 是常态，读库失败时也要按「放行」处理，
            // 否则一次数据库故障会让小组件永远打不开
            app_locked: AtomicBool::new(false),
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

/// POP3 账户的收信链路与 IMAP 完全不同，所有「服务器侧」动作都要按它分流。
///
/// 判断只认 `account_type`：POP3 的主机复用 `imap_host` 列，端口号也可能与 IMAP 重合，
/// 靠端口或主机名猜协议一定会误判。
fn is_pop3(account: &MailAccount) -> bool {
    account.account_type == AccountType::Pop3
}

/// 建立一条 POP3 连接并登录。
///
/// POP3 没有连接池：协议是串行的，一条连接上取完一批就该 `QUIT`，
/// 复用价值远低于「连接状态被服务器重置」的风险。
fn connect_pop3_session(account: &MailAccount) -> CommandResult<pop3::client::Pop3Connection> {
    let mut conn = pop3::client::Pop3Connection::connect(&account.imap_host, account.imap_port)
        .map_err(|e| CommandError::message(format!("连接POP3服务器失败: {}", e)))?;
    conn.login(&account.username, &account.password)
        .map_err(|e| CommandError::message(format!("POP3登录失败: {}", e)))?;
    Ok(conn)
}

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

/// 账户自身可用于判定「这封是不是我发的」的地址集合：主地址 + 发送别名。
fn own_addresses(account: &MailAccount) -> Vec<String> {
    let mut addresses = vec![account.email_address.clone()];
    addresses.extend(account.aliases.iter().cloned());
    addresses
}

/// 自动回复进行中标记的 RAII 守卫。
///
/// 正常返回与 panic 展开都会把账户移出标记集合；否则一次异常就会留下永久标记，
/// 该账户之后的自动回复全被当成「上一轮还在跑」而静默跳过。
struct AutoReplyInFlightGuard<'a> {
    state: &'a AppState,
    account_id: String,
}

impl Drop for AutoReplyInFlightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut in_flight) = self.state.auto_reply_in_flight.lock() {
            in_flight.remove(&self.account_id);
        }
    }
}

/// 对刚同步下来的新邮件执行休假自动回复，返回实际回复的封数。
///
/// 同一账户同一时刻只跑一轮：手动同步与轮询可能同时命中收件箱，两轮都读到
/// 「这个发件人还没回过」就会发两封。锁只在进出标记时短暂持有，网络 IO 全在锁外。
fn auto_reply_for_new_messages(
    state: &AppState,
    account: &MailAccount,
    folder_name: &str,
    messages: &[MailMessage],
) -> CommandResult<u32> {
    {
        let mut in_flight = state
            .auto_reply_in_flight
            .lock()
            .map_err(|e| CommandError::message(format!("获取自动回复标记锁失败: {}", e)))?;
        if !in_flight.insert(account.id.clone()) {
            log::debug!("账户 {} 已有一轮自动回复在执行，本轮跳过", account.id);
            return Ok(0);
        }
    }

    let _guard = AutoReplyInFlightGuard {
        state,
        account_id: account.id.clone(),
    };

    auto_reply_for_new_messages_inner(state, account, folder_name, messages)
}

/// 自动回复的实际执行体，标记的获取与释放由外层负责。
///
/// 判定分两段：先用 envelope 已有信息做便宜过滤（开关、时间窗、收件箱、发件人），
/// 再一次性取回候选邮件的头，用 RFC 3834 头与去重记录做最终判定。
/// 单封失败只记日志、继续下一封——自动回复是附加能力，不能把同步结果拖挂。
///
/// 去重记录与配置都在 `app_meta`，判定过程中的数据库访问都是短锁，网络 IO 在锁外。
fn auto_reply_for_new_messages_inner(
    state: &AppState,
    account: &MailAccount,
    folder_name: &str,
    messages: &[MailMessage],
) -> CommandResult<u32> {
    let config = with_store(state, |store| store.get_auto_reply_config(&account.id))?;
    if !config.enabled || messages.is_empty() {
        return Ok(0);
    }

    // 自动回复只在收件箱生效：其他文件夹里的邮件要么是自己发的，要么是规则归档的
    let is_inbox = match resolve_account_folder(state, &account.id, SpecialUse::Inbox)? {
        Some(name) => name == folder_name,
        None => folder_name.eq_ignore_ascii_case("INBOX"),
    };
    if !is_inbox {
        return Ok(0);
    }

    let addresses = own_addresses(account);
    let now = Utc::now();

    // 第一轮不带 RFC 3834 头，先把「开关/时间窗/发件人」不通过的邮件筛掉，
    // 避免为注定不回复的邮件白白取一次头。UID 为 0 的是本地草稿一类，没有服务器身份，不参与。
    let candidates: Vec<&MailMessage> = messages
        .iter()
        .filter(|message| {
            message.uid > 0
                && matches!(
                    auto_reply::decide(
                        &config,
                        message,
                        &auto_reply::IncomingHeaders::default(),
                        &addresses,
                        true,
                        None,
                        now
                    ),
                    auto_reply::AutoReplyDecision::Reply
                )
        })
        .collect();
    if candidates.is_empty() {
        return Ok(0);
    }

    let uids: Vec<u32> = candidates.iter().map(|message| message.uid).collect();

    let headers = match get_imap_session(state, account) {
        Ok(mut session) => match sync::fetch_message_headers(&mut session, folder_name, &uids) {
            Ok(headers) => {
                return_imap_session(state, &account.id, session);
                headers
            }
            Err(e) => {
                // 取头失败说明会话状态可疑，直接丢弃不归还，本轮放弃自动回复
                log::warn!("自动回复取邮件头失败，本轮跳过: {}", e);
                return Ok(0);
            }
        },
        Err(e) => {
            log::warn!("自动回复连接 IMAP 失败，本轮跳过: {}", e);
            return Ok(0);
        }
    };

    let mut replied = 0u32;
    for message in candidates {
        let Some(sender) = message.from.first() else {
            continue;
        };
        let Some(raw) = headers.get(&message.uid) else {
            // 取不到这封的头就无法确认它是不是自动产生的；RFC 3834 防环要求宁可这次不回
            log::debug!("自动回复取不到 UID {} 的邮件头，跳过", message.uid);
            continue;
        };
        let raw_headers = auto_reply::IncomingHeaders::from_raw_headers(raw);
        let last_replied_at =
            with_store(state, |store| store.auto_reply_last(&account.id, &sender.address))?;
        if !matches!(
            auto_reply::decide(
                &config,
                message,
                &raw_headers,
                &addresses,
                true,
                last_replied_at,
                now
            ),
            auto_reply::AutoReplyDecision::Reply
        ) {
            continue;
        }

        let compose = smtp::ComposeMail {
            from: MailAddress {
                name: Some(account.display_name.clone()).filter(|name| !name.trim().is_empty()),
                address: account.email_address.clone(),
            },
            to: vec![sender.clone()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: auto_reply::reply_subject(&config.subject, &message.subject),
            body_text: config.body.clone(),
            body_html: None,
            attachments: Vec::new(),
            // 自动回复请求已读回执会让对方也回执，容易形成噪声
            request_receipt: false,
            auto_replied: true,
        };

        match smtp::send_mail(account, &compose) {
            Ok(raw_message) => {
                // 与普通发信同口径：邮件已发出，归档失败只记日志
                archive_to_sent(state, account, &raw_message);
                // 已发出但记录失败只记日志：重试会让对方收到重复回复
                if let Err(e) = with_store(state, |store| {
                    store.mark_auto_replied(&account.id, &sender.address, now)
                }) {
                    log::warn!("自动回复已发出但记录去重失败: {}", e);
                }
                replied += 1;
            }
            Err(e) => log::warn!("自动回复 {} 失败: {}", sender.address, e),
        }
    }

    Ok(replied)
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
pub fn add_pop3_account(
    email: String,
    password: String,
    display_name: String,
    pop3_host: String,
    pop3_port: u16,
    smtp_host: String,
    smtp_port: u16,
    use_ssl: bool,
    username: Option<String>,
) -> CommandResult<MailAccount> {
    Ok(account::create_pop3_account(
        &email,
        &password,
        &display_name,
        &pop3_host,
        pop3_port,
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

    // POP3 只有一个收件箱，没有文件夹概念：直接按 STAT 的邮件数造一条 INBOX 记录。
    // 走 IMAP 分支会把 POP3 端口当 IMAP 端口连，必然失败。
    if is_pop3(&account) {
        return tauri::async_runtime::spawn_blocking(move || {
            let mut conn = connect_pop3_session(&account)?;
            let (total, _) = conn
                .stat()
                .map_err(|e| CommandError::message(format!("查询POP3邮件数量失败: {}", e)))?;
            let _ = conn.quit();
            let mut inbox = folder::build_display_folder("INBOX", "INBOX", "", &[], &imap_host);
            inbox.total_count = total;
            Ok(vec![inbox])
        })
        .await
        .map_err(|e| format!("任务执行失败: {}", e))?;
    }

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
        // POP3 账户没有 IMAP 可测：用 POP3 登录 + STAT 代替，
        // 结果仍填进 imap_ok / imap_error 两个字段，前端展示口径不变。
        let (imap_ok, imap_error, folder_count) = if is_pop3(&account) {
            match connect_pop3_session(&account) {
                Ok(mut conn) => match conn.stat() {
                    Ok(_) => {
                        let _ = conn.quit();
                        (true, None, 1)
                    }
                    Err(e) => (false, Some(format!("查询邮件数量失败: {}", e)), 0),
                },
                Err(e) => (false, Some(e.to_string()), 0),
            }
        } else {
            match client::connect(&account) {
                Ok(mut session) => match client::fetch_folder_list(&mut session) {
                    Ok(raw_folders) => (true, None, raw_folders.len() as u32),
                    Err(e) => (false, Some(format!("获取文件夹列表失败: {}", e)), 0),
                },
                Err(e) => (false, Some(e.to_string()), 0),
            }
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

/// POP3 同步的共用实现。
///
/// `sync_folder_messages` 与 `load_older_messages` 对 POP3 是同一个动作：POP3 没有
/// 「更早一页」的概念，所谓继续加载就是继续收本地还没收过的邮件，因此两处合并到这一份实现。
fn sync_pop3_folder(
    state: &AppState,
    account: &MailAccount,
    folder_name: &str,
    page_size: usize,
) -> CommandResult<SyncResult> {
    let account_id = account.id.clone();
    let (seen, next_uid) = with_store(state, |store| {
        Ok((
            store.seen_pop3_uidls(&account_id)?,
            store.next_pop3_uid(&account_id)?,
        ))
    })?;

    let mut conn = connect_pop3_session(account)?;
    let page = pop3::sync::fetch_new_messages(
        &mut conn,
        &account_id,
        folder_name,
        &seen,
        next_uid,
        page_size,
    )
    .map_err(|e| CommandError::message(format!("POP3同步失败: {}", e)))?;
    let _ = conn.quit();

    let has_more = page.has_more;
    let pairs: Vec<(String, MailMessage)> = page
        .messages
        .into_iter()
        .map(|item| (item.uidl, item.message))
        .collect();
    let total = pairs.len() as u32;
    // 邮件与 UIDL 必须同一事务落库，否则会出现「收下了却没记 UIDL」而反复重收。
    let saved = with_store(state, |store| {
        let saved = store.save_pop3_messages(&account_id, folder_name, &pairs)?;
        store.update_folder_unread_count(&account_id, folder_name)?;
        Ok(saved)
    })?;

    Ok(SyncResult {
        folder: folder_name.to_string(),
        total_fetched: total,
        new_saved: saved as u32,
        has_more,
        uid_reset: false,
    })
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

    // POP3 分支：单文件夹、无 UIDVALIDITY、去重键是 UIDL，整条链路与 IMAP 无交集。
    // 规则不在这里跑：POP3 没有文件夹，规则里的移动动作在服务器侧无法落地。
    if is_pop3(&account) {
        let account_clone = account.clone();
        let folder_name_clone = folder_name.clone();
        let app_handle_clone = app_handle.clone();
        return tauri::async_runtime::spawn_blocking(move || {
            let state = app_handle_clone.state::<AppState>();
            sync_pop3_folder(&state, &account_clone, &folder_name_clone, page_size)
        })
        .await
        .map_err(|e| format!("任务执行失败: {}", e))?;
    }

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
            // 丢弃草稿时没删成功的服务器副本在这里补删。本轮拉到的同一批邮件里
            // 可能就包含那条副本，必须一并剔除，否则它会被落库、等于复活了已放弃的草稿。
            let purged = retry_pending_draft_deletes(
                &state,
                &account_id,
                &folder_name_clone,
                &mut session,
            );
            let has_more_raw = page.has_more;
            let messages: Vec<MailMessage> = page
                .messages
                .into_iter()
                .filter(|m| !purged.contains(&m.uid))
                .collect();
            return_imap_session(&state, &account_id, session);

            let synced_count = with_store(&state, |store| {
                let saved = store.save_messages(&account_id, &folder_name_clone, &messages)?;
                store.update_folder_unread_count(&account_id, &folder_name_clone)?;
                Ok(saved)
            })?;

            // 增量同步时，本地最小 UID 大于 1 说明服务器上很可能还有更早的邮件；
            // 这让旧版本数据库（只同步过最早 50 封）升级后也能看到「加载更早」入口。
            let min_uid = if uid_reset { None } else { min_uid };
            let has_more = has_more_raw || (since_uid > 0 && matches!(min_uid, Some(uid) if uid > 1));

            Ok::<(Vec<MailMessage>, usize, bool, u32, bool), CommandError>((
                messages,
                synced_count,
                has_more,
                since_uid,
                uid_reset,
            ))
        })
        .await
        .map_err(|e| format!("任务执行失败: {}", e))??;

    // 休假自动回复放在规则之前：规则可能把新邮件移走或删掉，之后就不再属于「收件箱新邮件」，
    // 用户开着自动回复却对刚到的邮件不回复。首次同步同样跳过——那是几个月前的历史邮件。
    // POP3 没有文件夹概念，收件箱口径无法判定，暂不参与自动回复。
    if !messages.is_empty() && since_uid > 0 && !is_pop3(&account) {
        let account_clone = account.clone();
        let folder_name_clone = folder_name.clone();
        let messages_clone = messages.clone();
        let app_handle_clone = app_handle.clone();
        // 不等待：自动回复要走 SMTP 往返，每封可能要几秒，等它会把「同步」按钮拖成假死。
        // 重复触发由 auto_reply_in_flight 按账户串行化挡住。
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let state = app_handle_clone.state::<AppState>();
            match auto_reply_for_new_messages(
                &state,
                &account_clone,
                &folder_name_clone,
                &messages_clone,
            ) {
                Ok(count) if count > 0 => {
                    log::info!("账户 {} 已自动回复 {} 封新邮件", account_clone.id, count)
                }
                Ok(_) => {}
                Err(e) => log::warn!("自动回复执行失败: {}", e),
            }
        });
    }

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

    // POP3 没有「更早一页」：服务器上的邮件全部在同一个平铺列表里，
    // 继续加载等价于继续收本地未收过的邮件，直接复用同步实现。
    if is_pop3(&account) {
        let account_clone = account.clone();
        let folder_name_clone = folder_name.clone();
        let app_handle_clone = app_handle.clone();
        return tauri::async_runtime::spawn_blocking(move || {
            let state = app_handle_clone.state::<AppState>();
            sync_pop3_folder(&state, &account_clone, &folder_name_clone, page_size)
        })
        .await
        .map_err(|e| format!("任务执行失败: {}", e))?;
    }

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
                // 这条分支拉的同样是「最新一页」，可能包含丢弃失败后残留的服务器草稿，
                // 与主同步一致地先补删再落库，避免翻页把已放弃的草稿复活
                let purged = retry_pending_draft_deletes(
                    &state,
                    &account_id,
                    &folder_name_clone,
                    &mut session,
                );
                let has_more_raw = page.has_more;
                let messages: Vec<MailMessage> = page
                    .messages
                    .into_iter()
                    .filter(|m| !purged.contains(&m.uid))
                    .collect();
                return_imap_session(&state, &account_id, session);

                let synced_count = with_store(&state, |store| {
                    let saved = store.save_messages(&account_id, &folder_name_clone, &messages)?;
                    store.update_folder_unread_count(&account_id, &folder_name_clone)?;
                    Ok(saved)
                })?;

                return Ok::<(Vec<MailMessage>, usize, bool, bool), CommandError>((
                    messages,
                    synced_count,
                    has_more_raw,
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

    // POP3 同步时已用 RETR 取全文落库，正文不会缺失；这里只是兜底：
    // 真出现空正文（例如单封解析失败被跳过）就直接返回缓存，避免拿 POP3 端口去连 IMAP。
    if is_pop3(&account) {
        return with_store(&app_handle.state::<AppState>(), |store| {
            store
                .get_message(&message_id)?
                .ok_or_else(|| StoreError::message("邮件不存在"))
        });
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
            &body.attachment_text,
            body.list_unsubscribe.as_deref(),
            body.list_unsubscribe_post.as_deref(),
            body.calendar_invite.as_ref(),
        )?;
        store
            .get_message(&message_id)?
            .ok_or_else(|| StoreError::message("更新后未找到邮件"))
    })
}

/// 回复会议邀请（iTIP REPLY）。
///
/// 用户在阅读器里点「接受 / 暂定 / 拒绝」后，把选择构造成 `text/calendar` 附件发回组织者：
/// 与普通发信共用同一条 SMTP 链路，收件人与正文由后端决定，前端无法伪造。
/// 回复状态同时写回本地记录，避免阅读器反复提示「尚未回复」。
#[tauri::command]
pub async fn send_calendar_rsvp(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    message_id: String,
    reply: String,
) -> CommandResult<()> {
    // 前端只传语义值，映射到 iTIP 的 PARTSTAT 取值；未知值直接拒绝，不做默认兜底
    let partstat = match reply.as_str() {
        "accept" => "ACCEPTED",
        "tentative" => "TENTATIVE",
        "decline" => "DECLINED",
        other => {
            return Err(CommandError::message(format!(
                "不支持的会议回复类型: {}",
                other
            )))
        }
    };

    let (invite, subject) = with_store(&app_handle.state::<AppState>(), |store| {
        let message = store
            .get_message(&message_id)?
            .ok_or_else(|| StoreError::message("邮件不存在"))?;
        let invite = message
            .calendar_invite
            .ok_or_else(|| StoreError::message("该邮件没有会议邀请"))?;
        Ok((invite, message.subject))
    })?;

    let ics_text = ics::build_invite_reply(
        &invite,
        &account.display_name,
        &account.email_address,
        partstat,
        Utc::now(),
    )?;

    let subject = if subject.starts_with("Re:") {
        subject
    } else {
        format!("Re: {}", subject)
    };
    let body_text = match partstat {
        "ACCEPTED" => "我已接受该会议邀请。",
        "TENTATIVE" => "我暂定参加该会议。",
        _ => "我无法参加该会议。",
    };

    let account_for_archive = account.clone();
    let app_handle_clone = app_handle.clone();
    let message_id_for_state = message_id.clone();
    let reply_for_state = reply.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let compose = smtp::ComposeMail {
            from: MailAddress {
                name: Some(account.display_name.clone()),
                address: account.email_address.clone(),
            },
            to: vec![MailAddress {
                name: (!invite.organizer_name.is_empty()).then(|| invite.organizer_name.clone()),
                address: invite.organizer_email.clone(),
            }],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject,
            body_text: body_text.to_string(),
            body_html: None,
            attachments: vec![smtp::FileAttachment {
                filename: "invite.ics".to_string(),
                content_type: "text/calendar; method=REPLY; charset=utf-8".to_string(),
                data: ics_text.into_bytes(),
            }],
            request_receipt: false,
            auto_replied: false,
        };
        let raw = smtp::send_mail(&account, &compose)
            .map_err(|e| CommandError::message(format!("发送会议回复失败: {}", e)))?;

        // 与普通发信同口径：邮件已发出，归档失败只记日志
        archive_to_sent(
            &app_handle_clone.state::<AppState>(),
            &account_for_archive,
            &raw,
        );
        // 邮件已经发出，本地标记失败不能报成发送失败，否则用户会重复发送；
        // 只记日志，阅读器下次取正文时会重新读到服务器上的真实状态
        if let Err(e) = with_store(&app_handle_clone.state::<AppState>(), |store| {
            store.set_calendar_reply(&message_id_for_state, &reply_for_state)
        }) {
            log::warn!("会议回复已发送，但本地标记失败: {}", e);
        }
        Ok::<(), CommandError>(())
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))??;

    Ok(())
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
    request_read_receipt: Option<bool>,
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
            request_receipt: request_read_receipt.unwrap_or(false),
            auto_replied: false,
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

/// 按 RFC 8058 发一次「一键退订」POST。
///
/// 只有报文同时带 `List-Unsubscribe` 的 https 地址与 `List-Unsubscribe-Post` 的
/// `One-Click` 声明时才走这里；其余情形（普通链接、mailto）由前端直接打开或转写信，
/// 不经过后端。网络请求必须在阻塞线程里做，否则会卡住 Tauri 运行时。
#[tauri::command]
pub async fn send_one_click_unsubscribe(url: String) -> CommandResult<()> {
    let target = unsubscribe::validate_unsubscribe_url(&url).map_err(CommandError::message)?;
    tauri::async_runtime::spawn_blocking(move || {
        let request = ureq::post(&target)
            .timeout(Duration::from_secs(20))
            .set("Content-Type", "application/x-www-form-urlencoded");
        match request.send_string("List-Unsubscribe=One-Click") {
            Ok(response) => {
                log::info!("一键退订已提交，状态码 {}", response.status());
                Ok::<(), CommandError>(())
            }
            // 非 2xx 也把状态码原样报给用户：退订端点常见 400（链接已失效）
            Err(ureq::Error::Status(code, _)) => Err(CommandError::message(format!(
                "退订请求被拒绝，服务器返回状态码 {}",
                code
            ))),
            Err(ureq::Error::Transport(transport)) => Err(CommandError::message(format!(
                "退订请求失败: {}",
                transport
            ))),
        }
    })
    .await
    .map_err(|e| CommandError::message(format!("任务执行失败: {}", e)))?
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

/// 日历提醒的轮询间隔。与定时发送同口径：固定轮询才能感知运行期间新增或改期的提醒。
const CALENDAR_REMINDER_POLL_SECS: u64 = 30;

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
        // 定时发送暂不支持回执请求：任务表没有对应列，登记为差距
        request_receipt: false,
        auto_replied: false,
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
    // POP3 没有标志位命令（唯一的写操作是 DELE 永久删除），已读状态只存在本机，跳过服务器往返。
    if !is_pop3(&account) {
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
    }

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

    // POP3 无标志位，全部标记已读只影响本机缓存。
    if !is_pop3(&account) {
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
    }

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

    // POP3 无星标标志位，星标只存在本机。
    if !is_pop3(&account) {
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
    }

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

    // POP3 只有一条 DELE 路径，且是永久删除、对同账户的其他客户端同样生效，
    // 所以这里不碰服务器：只删本地缓存并把 UIDL 记为 ignored，
    // 否则下次同步会把这封「已删掉」的邮件当成新邮件重新拉回来。
    if is_pop3(&account) {
        with_store(&state, |store| {
            store.mark_pop3_message_ignored(&account.id, uid)?;
            store.delete_message(&message_id)?;
            Ok(())
        })?;
        with_store(&state, |store| {
            store.update_folder_unread_count(&account.id, &folder)?;
            Ok(())
        })?;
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

#[derive(Debug, Serialize)]
pub struct CardDavSyncSummary {
    pub book_url: String,
    /// 本轮写入本地的联系人数。
    pub contacts: u32,
    /// 因取件失败或内容畸形被跳过的卡片数。
    pub skipped: u32,
    pub last_sync: String,
}

#[tauri::command]
pub fn get_carddav_config(
    state: State<'_, AppState>,
    account_id: String,
) -> CommandResult<Option<CardDavConfig>> {
    with_store(&state, |store| store.get_carddav_config(&account_id))
}

#[tauri::command]
pub fn save_carddav_config(
    state: State<'_, AppState>,
    config: CardDavConfig,
) -> CommandResult<()> {
    with_store(&state, |store| store.save_carddav_config(&config))
}

#[tauri::command]
pub fn delete_carddav_config(
    state: State<'_, AppState>,
    account_id: String,
) -> CommandResult<()> {
    with_store(&state, |store| store.delete_carddav_config(&account_id))
}

/// 配置阶段先验证地址簿服务器：返回发现到的地址簿集合地址，前端据此确认「连得上、有地址簿」。
///
/// 不发数据库访问，纯网络探测，因此不需要 `State`。
#[tauri::command]
pub async fn test_carddav_connection(
    url: String,
    username: String,
    password: String,
) -> CommandResult<Vec<String>> {
    tauri::async_runtime::spawn_blocking(move || {
        let session = CardDavSession::connect(&url, &username, &password)
            .map_err(|e| CommandError::message(format!("地址簿地址无效: {}", e)))?;
        session
            .discover_addressbooks()
            .map_err(|e| CommandError::message(format!("连接地址簿服务器失败: {}", e)))
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

/// 全量同步地址簿：拉取服务器全部卡片并整份替换本地缓存。
///
/// 用「整份替换」而不是增量合并：地址簿是服务器说了算的数据源，
/// 服务器上删掉的人在本地必须一起消失，否则写信补全会推荐已经不存在的人。
#[tauri::command]
pub async fn sync_carddav(
    app_handle: tauri::AppHandle,
    account_id: String,
) -> CommandResult<CardDavSyncSummary> {
    let account_id_clone = account_id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        let config = with_store(&state, |store| store.get_carddav_config(&account_id_clone))?
            .ok_or_else(|| CommandError::message("该账户尚未配置地址簿"))?;
        sync_carddav_config(&state, &config)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

/// 启动时把所有已启用的地址簿同步一遍。
///
/// 单个账户失败只记日志继续：地址簿不可用不该挡住整个应用的启动，
/// 也不该让其他账户的地址簿一起同步不了。
#[tauri::command]
pub async fn sync_all_carddav(app_handle: tauri::AppHandle) -> CommandResult<u32> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        let configs = with_store(&state, |store| store.list_carddav_configs())?;
        let mut synced = 0u32;
        for config in configs.into_iter().filter(|config| config.enabled) {
            match sync_carddav_config(&state, &config) {
                Ok(_) => synced += 1,
                Err(error) => log::warn!("地址簿同步失败（账户 {}）: {}", config.account_id, error),
            }
        }
        Ok(synced)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

/// 按一份配置跑一次全量同步：联网取卡片 → 整份替换本地缓存 → 记录集合地址与同步时间。
fn sync_carddav_config(
    state: &AppState,
    config: &CardDavConfig,
) -> CommandResult<CardDavSyncSummary> {
    // `enabled` 只表示「启动时自动同步」，由 sync_all_carddav 侧过滤；
    // 手动点「立即同步」时不该因为关了自动同步而被拒。
    let session = CardDavSession::connect(&config.base_url, &config.username, &config.password)
        .map_err(|e| CommandError::message(format!("地址簿地址无效: {}", e)))?;
    let book_url = carddav::sync::resolve_book_url(&session, &config.book_url)
        .map_err(|e| CommandError::message(format!("查找地址簿失败: {}", e)))?;
    let result = carddav::sync::fetch_all_contacts(&session, &book_url, &config.account_id)
        .map_err(|e| CommandError::message(format!("地址簿同步失败: {}", e)))?;

    let now = chrono::Utc::now();
    let book_url_written = result.book_url.clone();
    let total = result.contacts.len() as u32;
    let skipped = result.skipped as u32;
    with_store(state, |store| {
        store.replace_carddav_contacts(&config.account_id, &result.contacts)?;
        store.set_carddav_book_url(&config.account_id, &book_url_written)?;
        store.set_carddav_last_sync(&config.account_id, now)?;
        Ok(())
    })?;

    Ok(CardDavSyncSummary {
        book_url: book_url_written,
        contacts: total,
        skipped,
        last_sync: now.to_rfc3339(),
    })
}

#[tauri::command]
pub fn list_carddav_contacts(
    state: State<'_, AppState>,
    account_id: Option<String>,
) -> CommandResult<Vec<CardDavContact>> {
    with_store(&state, |store| {
        store.list_carddav_contacts(account_id.as_deref())
    })
}

/// 新建或更新一条联系人：先写服务器再落本地。
///
/// 顺序不能反：先落本地再推送，推送失败会留下一条「本地有、服务器没有」的孤儿记录，
/// 下次全量同步时被整份替换抹掉，用户会以为「刚存的人怎么没了」。
#[tauri::command]
pub async fn save_carddav_contact(
    app_handle: tauri::AppHandle,
    account_id: String,
    href: Option<String>,
    uid: Option<String>,
    name: String,
    address: String,
) -> CommandResult<CardDavContact> {
    let account_id_clone = account_id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        let address = carddav::vcard::normalize_address(&address)
            .ok_or_else(|| CommandError::message("邮箱地址格式不正确"))?;
        let trimmed_name = name.trim().to_string();
        let uid = match uid.map(|value| value.trim().to_string()) {
            Some(value) if !value.is_empty() => value,
            _ => carddav::vcard::derive_uid(&address),
        };
        let existing = match href.as_deref() {
            Some(value) => with_store(&state, |store| {
                Ok(store
                    .list_carddav_contacts(Some(&account_id_clone))?
                    .into_iter()
                    .find(|contact| contact.href == value))
            })?,
            None => None,
        };
        let config = with_store(&state, |store| {
            Ok(store.get_carddav_config(&account_id_clone)?)
        })?;
        let now = chrono::Utc::now();

        let mut contact = CardDavContact {
            account_id: account_id_clone.clone(),
            href: href.clone().unwrap_or_default(),
            uid,
            name: trimmed_name,
            address,
            etag: existing.as_ref().map(|item| item.etag.clone()).unwrap_or_default(),
            updated_at: now,
        };

        // 未配置地址簿或同步关闭时只写本地：把联系人当成纯本地通讯录，不发网络请求。
        if let Some(config) = config.filter(|config| config.enabled) {
            let session =
                CardDavSession::connect(&config.base_url, &config.username, &config.password)
                    .map_err(|e| CommandError::message(format!("地址簿地址无效: {}", e)))?;
            // 空 href 与 `local:/` 伪地址在服务器上都没有对应资源，一律按新建处理；
            // 后者若原样拿去 PUT，相对地址会被当成非法 URL 直接报错。
            let is_new_card = contact.href.is_empty() || contact.href.starts_with("local:/");
            if is_new_card {
                let book_url = carddav::sync::resolve_book_url(&session, &config.book_url)
                    .map_err(|e| CommandError::message(format!("查找地址簿失败: {}", e)))?;
                contact.href = carddav::sync::new_card_href(&book_url, &contact.uid);
                with_store(&state, |store| {
                    store.set_carddav_book_url(&account_id_clone, &book_url)?;
                    Ok(())
                })?;
            }
            let existing_etag = if is_new_card {
                None
            } else {
                existing.as_ref().map(|item| item.etag.as_str())
            };
            let etag = carddav::sync::push_contact(&session, &contact.href, &contact, existing_etag)
                .map_err(carddav_command_error)?;
            contact.etag = etag;
        } else if contact.href.is_empty() {
            // 纯本地联系人也要有稳定 href：用 uid 拼一个本地伪地址，保证二次编辑能定位到同一条
            contact.href = carddav::sync::new_card_href("local:", &contact.uid);
        }

        let stored = contact.clone();
        with_store(&state, |store| {
            store.upsert_carddav_contact(&stored)?;
            Ok(())
        })?;
        Ok(contact)
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

/// 删除联系人：先删服务器再删本地，顺序理由同保存。
#[tauri::command]
pub async fn delete_carddav_contact(
    app_handle: tauri::AppHandle,
    account_id: String,
    href: String,
) -> CommandResult<()> {
    let account_id_clone = account_id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        let existing = with_store(&state, |store| {
            Ok(store
                .list_carddav_contacts(Some(&account_id_clone))?
                .into_iter()
                .find(|contact| contact.href == href))
        })?;
        let config = with_store(&state, |store| {
            Ok(store.get_carddav_config(&account_id_clone)?)
        })?;

        // 本地伪地址（`local:/`）与未配置地址簿的账户都只删本地，不发网络请求。
        let remote_target = match (&config, &existing) {
            (Some(config), Some(contact)) if config.enabled && !contact.href.starts_with("local:/") => {
                Some((config.clone(), contact.etag.clone()))
            }
            _ => None,
        };
        if let Some((config, etag)) = remote_target {
            let session =
                CardDavSession::connect(&config.base_url, &config.username, &config.password)
                    .map_err(|e| CommandError::message(format!("地址簿地址无效: {}", e)))?;
            let etag = if etag.is_empty() { None } else { Some(etag.as_str()) };
            carddav::sync::remove_contact(&session, &href, etag).map_err(carddav_command_error)?;
        }

        with_store(&state, |store| store.delete_carddav_contact(&account_id_clone, &href))
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

/// 把地址簿错误翻成用户能照着行动的中文提示。
fn carddav_command_error(error: carddav::CardDavError) -> CommandError {
    match error {
        carddav::CardDavError::Conflict => CommandError::message(
            "这条联系人已在服务器上被其他客户端修改，请先同步再重试",
        ),
        other => CommandError::message(format!("地址簿操作失败: {}", other)),
    }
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

/// 取附件字节：IMAP 走 `SELECT` + `FETCH`，POP3 走 UIDL → `RETR`。
///
/// 附件正文从不落库（只存元数据），所以两条链路都必须回到服务器取原文；
/// 放在一处实现，避免保存与预览两个入口各写一套分支而行为不一致。
fn fetch_attachment_bytes(
    state: &AppState,
    account: &MailAccount,
    folder_name: &str,
    uid: u32,
    filename: &str,
) -> CommandResult<Vec<u8>> {
    if is_pop3(account) {
        let uidl = with_store(state, |store| {
            store.pop3_uidl_for_local_uid(&account.id, uid)
        })?
        .ok_or_else(|| CommandError::message("该邮件没有对应的POP3标识，无法下载附件"))?;
        let mut conn = connect_pop3_session(account)?;
        let raw = pop3::sync::retr_by_uidl(&mut conn, &uidl)
            .map_err(|e| CommandError::message(format!("POP3取邮件失败: {}", e)))?;
        let _ = conn.quit();
        let raw =
            raw.ok_or_else(|| CommandError::message("服务器上已不存在该邮件，附件无法下载"))?;
        return pop3::sync::find_attachment_data(&raw, filename)
            .map_err(|e| CommandError::message(format!("读取附件失败: {}", e)));
    }

    let mut session = get_imap_session(state, account)?;
    let data = sync::fetch_attachment_data(&mut session, folder_name, uid, filename)?;
    return_imap_session(state, &account.id, session);
    Ok(data)
}

#[tauri::command]
pub async fn save_attachment(
    app_handle: tauri::AppHandle,
    account: MailAccount,
    folder_name: String,
    uid: u32,
    filename: String,
) -> CommandResult<()> {
    let account_clone = account.clone();
    let folder_name_clone = folder_name.clone();
    let filename_clone = filename.clone();
    let app_handle_clone = app_handle.clone();

    let data = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        fetch_attachment_bytes(
            &state,
            &account_clone,
            &folder_name_clone,
            uid,
            &filename_clone,
        )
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
    let account_clone = account.clone();
    let folder_name_clone = folder_name.clone();
    let filename_clone = filename.clone();
    let app_handle_clone = app_handle.clone();

    let data = tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle_clone.state::<AppState>();
        fetch_attachment_bytes(
            &state,
            &account_clone,
            &folder_name_clone,
            uid,
            &filename_clone,
        )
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

/// 把本地草稿同步到服务器草稿箱，只由手动保存（Ctrl+S / 关窗保存）触发。
///
/// 自动保存每 3 秒一次，每次都 APPEND 会把草稿箱塞满，因此仍只落本地。
/// 流程是先 APPEND 新草稿、成功后再删服务器上的旧副本：顺序反过来时断网会把草稿弄丢，
/// 宁可短暂留两条草稿也不丢内容。APPEND 失败不回滚本地保存，与已发送归档同为「尽力而为」。
#[tauri::command]
pub async fn sync_draft_to_server(
    app_handle: tauri::AppHandle,
    draft_id: String,
) -> CommandResult<()> {
    tauri::async_runtime::spawn_blocking(move || -> CommandResult<()> {
        let state = app_handle.state::<AppState>();
        let snapshot = with_store(&state, |store| store.get_draft_snapshot(&draft_id))?
            .ok_or_else(|| CommandError::message("草稿不存在，无法同步到服务器"))?;
        let account = with_store(&state, |store| store.get_account(&snapshot.account_id))?
            .ok_or_else(|| CommandError::message("账户不存在，无法同步草稿"))?;

        // POP3 只收不发，没有草稿箱文件夹，APPEND 无处可去：草稿留在本机即可，
        // 这里返回成功而不是报错，避免每次保存都弹一条无意义的失败提示。
        if is_pop3(&account) {
            log::debug!("POP3 账户无服务器草稿箱，草稿仅保存在本地");
            return Ok(());
        }

        let compose = draft_compose(&snapshot, &account)?;
        let raw = smtp::build_draft_raw(&compose)?;

        let mut session = get_imap_session(&state, &account)?;
        // APPEND 报错时不归还连接，避免把状态可疑的会话放回池子
        let new_uid = sync::append_draft_message(&mut session, &snapshot.folder_name, &raw)
            .map_err(CommandError::message)?;

        // 服务器给了 UID 就记下来：下次保存靠它删旧副本，增量同步也靠它跳过服务器上的这一份
        if let Some(uid) = new_uid {
            if let Err(e) = with_store(&state, |store| store.set_draft_remote_uid(&draft_id, uid))
            {
                return_imap_session(&state, &account.id, session);
                return Err(e);
            }
        }

        // 不支持 UIDPLUS 的服务器拿不到新草稿 UID：本次 APPEND 成功但删不掉旧副本，
        // 草稿箱会随保存次数累积同名草稿，留一条日志便于排查。
        if new_uid.is_none() {
            log::debug!("服务器未返回草稿 UID（可能不支持 UIDPLUS），本次跳过删除旧副本");
        }

        // 旧副本删除失败不阻塞保存，但要记进待清理队列：否则草稿箱会一直留着这份旧内容
        if snapshot.remote_uid > 0 && new_uid != Some(snapshot.remote_uid) {
            if let Err(e) = sync::delete_message_from_server(
                &mut session,
                &snapshot.folder_name,
                snapshot.remote_uid,
            ) {
                log::warn!("删除服务器旧草稿失败，已记入待清理队列: {}", e);
                if let Err(e) = with_store(&state, |store| {
                    store.add_pending_draft_delete(
                        &account.id,
                        &snapshot.folder_name,
                        snapshot.remote_uid,
                    )
                }) {
                    log::warn!("记录待清理草稿失败: {}", e);
                }
            }
        }

        return_imap_session(&state, &account.id, session);
        Ok(())
    })
    .await
    .map_err(|e| format!("任务执行失败: {}", e))?
}

/// 删除草稿：本地记录必删，服务器副本在同步过的情况下顺带删除。
///
/// 服务器副本必须先取快照：本地记录一删，就再没有 `remote_uid` 能指向它，
/// 那份副本会在下次同步草稿箱时以「新邮件」的身份重新出现在列表里。
/// 服务器删除放到后台任务：IMAP 连不上时不该让「丢弃草稿」把窗口卡住。
#[tauri::command]
pub fn delete_draft(app_handle: tauri::AppHandle, draft_id: String) -> CommandResult<()> {
    let state = app_handle.state::<AppState>();
    let snapshot = with_store(&state, |store| store.get_draft_snapshot(&draft_id))?;
    with_store(&state, |store| store.delete_message(&draft_id))?;
    if let Some(snapshot) = snapshot.filter(|s| s.remote_uid > 0) {
        tauri::async_runtime::spawn_blocking(move || {
            delete_server_draft(&app_handle.state::<AppState>(), &snapshot);
        });
    }
    Ok(())
}

/// 尽力而为地删除服务器上的草稿副本，失败只记日志，不阻塞本地删除。
fn delete_server_draft(state: &AppState, snapshot: &DraftSnapshot) {
    let account = match with_store(state, |store| store.get_account(&snapshot.account_id)) {
        Ok(Some(account)) => account,
        Ok(None) => {
            log::warn!("跳过删除服务器草稿：账户 {} 已不存在", snapshot.account_id);
            return;
        }
        Err(e) => {
            log::warn!("跳过删除服务器草稿（读取账户失败）: {}", e);
            return;
        }
    };
    let mut session = match get_imap_session(state, &account) {
        Ok(session) => session,
        Err(e) => {
            log::warn!("删除服务器草稿失败（连接 IMAP），已记入待清理队列: {}", e);
            queue_pending_draft_delete(state, snapshot);
            return;
        }
    };
    match sync::delete_message_from_server(&mut session, &snapshot.folder_name, snapshot.remote_uid)
    {
        Ok(()) => return_imap_session(state, &account.id, session),
        // 删除报错时不归还连接，避免把状态可疑的会话放回池子；
        // 服务器副本还在，记进待清理队列等下次同步该文件夹时重试
        Err(e) => {
            log::warn!("删除服务器草稿失败，已记入待清理队列: {}", e);
            queue_pending_draft_delete(state, snapshot);
        }
    }
}

/// 把删不掉的服务器草稿 UID 记进待清理队列。
///
/// 本地草稿记录此时已经删除，这份 UID 不记下来就再没有地方能指向服务器副本，
/// 它会在下次同步时以「新邮件」身份重新出现在草稿列表里。
fn queue_pending_draft_delete(state: &AppState, snapshot: &DraftSnapshot) {
    if let Err(e) = with_store(state, |store| {
        store.add_pending_draft_delete(
            &snapshot.account_id,
            &snapshot.folder_name,
            snapshot.remote_uid,
        )
    }) {
        log::warn!("记录待清理草稿失败: {}", e);
    }
}

/// 重试清理之前没删成功的服务器草稿，返回本次成功删掉的 UID。
///
/// 只处理正在同步的这个文件夹：其它文件夹的残留等同步到它时再清，
/// 避免一次同步在无关文件夹上反复 SELECT。
fn retry_pending_draft_deletes(
    state: &AppState,
    account_id: &str,
    folder_name: &str,
    session: &mut client::TlsSession,
) -> Vec<u32> {
    let pending = match with_store(state, |store| store.list_pending_draft_deletes(account_id)) {
        Ok(list) => list,
        Err(e) => {
            log::warn!("读取待清理草稿失败: {}", e);
            return Vec::new();
        }
    };
    let mut purged = Vec::new();
    for (folder, uid) in pending {
        if folder != folder_name {
            continue;
        }
        match sync::delete_message_from_server(session, folder_name, uid) {
            Ok(()) => {
                purged.push(uid);
                if let Err(e) = with_store(state, |store| {
                    store.remove_pending_draft_delete(account_id, folder_name, uid)?;
                    store.delete_message_by_uid(account_id, folder_name, uid)
                }) {
                    log::warn!("清理待删除草稿记录失败: {}", e);
                }
            }
            // 同一会话连续失败多半是网络或权限问题，保留记录下次再试
            Err(e) => {
                log::warn!("重试删除服务器草稿失败，保留记录下次重试: {}", e);
                break;
            }
        }
    }
    purged
}

/// 把草稿快照还原成可构造报文的写信结构。
///
/// 发件人/收件人/密送都按 JSON 数组落库，这里统一解析；发件人解析不到时回落到账户自身邮箱，
/// 否则空 `From` 会让 lettre 直接报 `MissingFrom`。本地草稿不保存抄送，`cc` 恒为空。
fn draft_compose(
    snapshot: &DraftSnapshot,
    account: &MailAccount,
) -> CommandResult<smtp::ComposeMail> {
    let sender = parse_draft_addresses(&snapshot.sender, "发件人")?;
    let from = sender.first().cloned().unwrap_or_else(|| MailAddress {
        name: Some(account.display_name.clone()).filter(|name| !name.trim().is_empty()),
        address: account.email_address.clone(),
    });
    Ok(smtp::ComposeMail {
        from,
        to: parse_draft_addresses(&snapshot.recipients, "收件人")?,
        cc: Vec::new(),
        bcc: parse_draft_addresses(&snapshot.bcc, "密送")?,
        subject: snapshot.subject.clone(),
        body_text: snapshot.body_text.clone().unwrap_or_default(),
        body_html: snapshot.body_html.clone(),
        attachments: Vec::new(),
        // 草稿不记回执勾选状态，同步到服务器时按不请求回执处理
        request_receipt: false,
        auto_replied: false,
    })
}

fn parse_draft_addresses(raw: &str, field: &str) -> CommandResult<Vec<MailAddress>> {
    serde_json::from_str::<Vec<MailAddress>>(raw)
        .map_err(|e| CommandError::message(format!("草稿{}地址解析失败: {}", field, e)))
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

/// 应用锁是否已开启。
///
/// 以数据库里的哈希为准，而不是前端的持久化开关：把 localStorage 里的开关改掉
/// 也绕不过锁屏，绕过者至少得去动数据库文件。
#[tauri::command]
pub fn get_app_lock_state(state: State<'_, AppState>) -> CommandResult<bool> {
    let enabled = with_store(&state, |store| {
        let hash = store.get_meta_string(app_lock::HASH_META_KEY)?;
        Ok(hash.map(|value| !value.trim().is_empty()).unwrap_or(false))
    })?;
    // 设了 PIN 就拦，没设就放行；小组件的可见性判断与摘要读取都读这个标志
    state.app_locked.store(enabled, Ordering::Relaxed);
    Ok(enabled)
}

/// 开启应用锁：校验 PIN 形态后落「盐 + 哈希」，PIN 明文不出命令层。
///
/// 已开启时直接拒绝而不是覆盖：设置页正常只展示「关闭」表单，但前端任意代码
/// 都能直接 invoke，允许覆盖就等于「不知道旧 PIN 也能换 PIN」。
#[tauri::command]
pub fn enable_app_lock(state: State<'_, AppState>, pin: String) -> CommandResult<()> {
    app_lock::validate_pin(&pin).map_err(CommandError::message)?;
    let existing = with_store(&state, |store| Ok(store.get_meta_string(app_lock::HASH_META_KEY)?))?;
    if existing.map(|value| !value.trim().is_empty()).unwrap_or(false) {
        return Err(CommandError::message("app_lock_already_enabled"));
    }
    let salt = app_lock::new_salt();
    let hash = app_lock::hash_pin(&pin, &salt);
    with_store(&state, |store| {
        store.set_meta_string(app_lock::SALT_META_KEY, &salt)?;
        store.set_meta_string(app_lock::HASH_META_KEY, &hash)
    })
}

/// 关闭应用锁：必须先验证当前 PIN，否则任何人都能在设置里把锁摘掉。
#[tauri::command]
pub fn disable_app_lock(state: State<'_, AppState>, pin: String) -> CommandResult<()> {
    let (salt, hash) = with_store(&state, |store| {
        Ok((
            store.get_meta_string(app_lock::SALT_META_KEY)?,
            store.get_meta_string(app_lock::HASH_META_KEY)?,
        ))
    })?;
    let (Some(salt), Some(hash)) = (salt, hash) else {
        // 本来就没开：当成已关闭处理，避免前端因「重复关闭」报错
        return Ok(());
    };
    if !app_lock::verify_pin(&pin, &salt, &hash) {
        // 用固定机器码而不是中文文案：前端要按这个错误区分「PIN 错」与「其它失败」，
        // 文案一旦随 UI 语言调整就会把契约打断。
        return Err(CommandError::message("app_lock_pin_incorrect"));
    }
    with_store(&state, |store| {
        store.set_meta_string(app_lock::SALT_META_KEY, "")?;
        store.set_meta_string(app_lock::HASH_META_KEY, "")
    })
}

/// 校验 PIN，供启动锁屏使用；未开启时直接放行（没有锁就没有验证对象）。
#[tauri::command]
pub fn verify_app_lock_pin(state: State<'_, AppState>, pin: String) -> CommandResult<bool> {
    let (salt, hash) = with_store(&state, |store| {
        Ok((
            store.get_meta_string(app_lock::SALT_META_KEY)?,
            store.get_meta_string(app_lock::HASH_META_KEY)?,
        ))
    })?;
    let verified = match (salt, hash) {
        (Some(salt), Some(hash)) => app_lock::verify_pin(&pin, &salt, &hash),
        _ => true,
    };
    if verified {
        // 只有真正过了 PIN 才算解锁：失败时保持锁着，小组件继续不展示邮件
        state.app_locked.store(false, Ordering::Relaxed);
    }
    Ok(verified)
}

/// 读取用户选择的主题文件内容。
///
/// 只做「读文件 + 大小上限」，解析与配色校验全在前端纯函数 `utils/theme` 里：
/// 主题文件是外部输入，后端不该替前端决定什么是合法主题，也不该为了它引入 JSON 依赖。
/// 路径来自系统文件选择框，用户已明确选中该文件，因此不做目录白名单限制。
#[tauri::command]
pub fn read_theme_file(path: String) -> CommandResult<String> {
    const MAX_THEME_FILE_BYTES: u64 = 256 * 1024;
    let meta = std::fs::metadata(&path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => CommandError::message("theme_file_not_found"),
        // 权限不足、被占用等一律算「读不了」，与「文件不存在」分开报，否则用户会去检查路径
        _ => CommandError::message("theme_file_unreadable"),
    })?;
    if !meta.is_file() {
        return Err(CommandError::message("theme_file_not_found"));
    }
    if meta.len() > MAX_THEME_FILE_BYTES {
        // 正常主题文件不到 2 KB；超过 256 KB 多半是选错了文件，先拦住避免读大文件卡界面
        return Err(CommandError::message("theme_file_too_large"));
    }
    std::fs::read_to_string(&path).map_err(|_| CommandError::message("theme_file_unreadable"))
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
        // POP3 没有 UNSEEN 概念，已读状态只存在本机：返回空列表让前端保留本地计数。
        if is_pop3(&account) {
            return Ok(Vec::new());
        }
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
    // POP3 服务器上只有收件箱，没有可搬动的目标文件夹，移动只在本机生效。
    if !is_pop3(&account) {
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
    }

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
pub fn list_tasks(state: State<'_, AppState>) -> CommandResult<Vec<MailTask>> {
    with_store(&state, |store| store.list_tasks())
}

#[tauri::command]
pub fn save_task(state: State<'_, AppState>, task: MailTask) -> CommandResult<()> {
    with_store(&state, |store| store.save_task(&task))
}

#[tauri::command]
pub fn set_task_completed(
    state: State<'_, AppState>,
    task_id: String,
    completed: bool,
) -> CommandResult<()> {
    with_store(&state, |store| store.set_task_completed(&task_id, completed))
}

#[tauri::command]
pub fn delete_task(state: State<'_, AppState>, task_id: String) -> CommandResult<()> {
    with_store(&state, |store| store.delete_task(&task_id))
}

/// 日历导入结果：把「解析出多少条」与「新建/覆盖多少条」分开，
/// 用户能一眼看出这次导入是新增还是覆盖了已有事件。
#[derive(Debug, Serialize)]
pub struct CalendarImportSummary {
    pub total: u32,
    pub imported: u32,
    pub updated: u32,
}

#[tauri::command]
pub fn list_calendar_events(state: State<'_, AppState>) -> CommandResult<Vec<CalendarEvent>> {
    with_store(&state, |store| store.list_calendar_events())
}

#[tauri::command]
pub fn save_calendar_event(state: State<'_, AppState>, event: CalendarEvent) -> CommandResult<()> {
    with_store(&state, |store| store.save_calendar_event(&event))
}

#[tauri::command]
pub fn delete_calendar_event(state: State<'_, AppState>, event_id: String) -> CommandResult<()> {
    with_store(&state, |store| store.delete_calendar_event(&event_id))
}

/// 稍后提醒：推后触发时刻，下一轮提醒检查会再次命中。
///
/// 系统通知没有操作按钮，「稍后提醒」只能由应用内面板触发，所以单列一条命令。
#[tauri::command]
pub fn snooze_calendar_reminder(
    state: State<'_, AppState>,
    event_id: String,
    minutes: Option<i64>,
) -> CommandResult<()> {
    with_store(&state, |store| {
        store.snooze_calendar_reminder(&event_id, minutes.unwrap_or(5), chrono::Utc::now())
    })
}

/// 从 `.ics` 文件导入日历事件，按 iCalendar UID 去重。
///
/// 用户取消选择时返回 `None`，前端据此区分「没导」和「导了 0 条」。
#[tauri::command]
pub async fn import_calendar_ics(
    app_handle: tauri::AppHandle,
) -> CommandResult<Option<CalendarImportSummary>> {
    let dialog_handle = app_handle.clone();
    // 文件对话框是阻塞调用，放到阻塞线程池里，别堵住异步运行时
    let picked = tauri::async_runtime::spawn_blocking(move || {
        dialog_handle
            .dialog()
            .file()
            .add_filter("iCalendar", &["ics"])
            .blocking_pick_file()
    })
    .await
    .map_err(|e| CommandError::message(format!("打开导入对话框失败: {}", e)))?;
    let Some(path) = picked.and_then(|p| p.as_path().map(|p| p.to_path_buf())) else {
        return Ok(None);
    };

    let raw =
        std::fs::read(&path).map_err(|e| CommandError::message(format!("读取日历文件失败: {}", e)))?;
    // 用 lossy 解码而不是直接报错：部分导出工具写的是带 BOM 的 UTF-8 或 GBK，
    // 宁可少量字符替换也不要让整个文件导不进来
    let text = String::from_utf8_lossy(&raw);
    let parsed = ics::parse_ics(&text)?;

    let now = chrono::Utc::now();
    let summary = with_store(&app_handle.state::<AppState>(), |store| {
        let mut summary = CalendarImportSummary {
            total: parsed.len() as u32,
            imported: 0,
            updated: 0,
        };
        for item in parsed {
            let existing = if item.uid.is_empty() {
                None
            } else {
                store.find_calendar_event_by_uid(&item.uid)?
            };
            let (id, created_at, reminder_minutes) = match existing {
                // 同一 UID 视为同一事件：覆盖内容，但保留本地 id、创建时间与用户已设的提醒，
                // 否则每次重新导入都会把提醒设置清空
                Some(existing) => {
                    summary.updated += 1;
                    (existing.id, existing.created_at, existing.reminder_minutes)
                }
                None => {
                    summary.imported += 1;
                    (uuid::Uuid::new_v4().to_string(), now, None)
                }
            };
            let uid = if item.uid.is_empty() {
                format!("{}@swallowmail", id)
            } else {
                item.uid
            };
            let event = CalendarEvent {
                id,
                title: item.title,
                description: item.description,
                location: item.location,
                start_at: item.start_at,
                end_at: item.end_at,
                all_day: item.all_day,
                uid,
                rrule: item.rrule,
                reminder_minutes,
                source: "ics".to_string(),
                created_at,
                updated_at: now,
            };
            store.save_calendar_event(&event)?;
        }
        Ok(summary)
    })?;
    Ok(Some(summary))
}

/// 把本地全部日历事件导出为 `.ics` 文件。
///
/// 用户取消保存时返回 `None`；本地没有事件时直接报错——
/// 写一个空日历文件会让用户以为导出成功了。
#[tauri::command]
pub async fn export_calendar_ics(app_handle: tauri::AppHandle) -> CommandResult<Option<u32>> {
    let dialog_handle = app_handle.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        dialog_handle
            .dialog()
            .file()
            .set_file_name("swallowmail-calendar.ics")
            .add_filter("iCalendar", &["ics"])
            .blocking_save_file()
    })
    .await
    .map_err(|e| CommandError::message(format!("打开导出对话框失败: {}", e)))?;
    let Some(path) = picked.and_then(|p| p.as_path().map(|p| p.to_path_buf())) else {
        return Ok(None);
    };

    let events = with_store(&app_handle.state::<AppState>(), |store| {
        store.list_calendar_events()
    })?;
    if events.is_empty() {
        return Err(CommandError::message("本地还没有任何日历事件，无法导出"));
    }
    let text = ics::format_ics(&events);
    std::fs::write(&path, text)
        .map_err(|e| CommandError::message(format!("写入日历文件失败: {}", e)))?;
    Ok(Some(events.len() as u32))
}

/// 启动日历提醒线程。应用运行期间每 [`CALENDAR_REMINDER_POLL_SECS`] 秒检查一次到期提醒。
///
/// 提醒是纯本地能力：应用没运行时不弹，这与定时发送的口径一致。
pub fn start_calendar_reminder_worker(app_handle: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(CALENDAR_REMINDER_POLL_SECS));
        let state = app_handle.state::<AppState>();
        let now = chrono::Utc::now();
        let due = match with_store(&state, |store| store.list_due_calendar_reminders(now)) {
            Ok(due) => due,
            // 库还没由前端 `init_store` 打开时会一直失败，降级为 debug 日志避免刷屏
            Err(e) => {
                log::debug!("暂不可读取日历提醒: {}", e);
                continue;
            }
        };
        for reminder in due {
            // 推送失败就不打标记：宁可下一轮重弹一次，也不要让这条提醒永远消失
            if !notify_calendar_reminder(&app_handle, &reminder) {
                continue;
            }
            if let Err(e) = with_store(&state, |store| {
                store.mark_calendar_reminder_notified(&reminder.event_id, now)
            }) {
                log::warn!("标记日历提醒 {} 已通知失败: {}", reminder.event_id, e);
            }
        }
    });
}

/// 把到期的提醒推给前端。
///
/// 系统通知由前端弹出：通知文案要跟随界面语言，而这条线程里拿不到语言设置；
/// 前端收到事件后统一走 `show_new_mail_notification`，与「收到新邮件」同一套 AUMID 逻辑。
fn notify_calendar_reminder(app_handle: &tauri::AppHandle, reminder: &CalendarReminder) -> bool {
    let payload = serde_json::json!({
        "event_id": reminder.event_id,
        "title": reminder.title,
        "start_at": reminder.start_at.to_rfc3339(),
    });
    match app_handle.emit("calendar-reminder", payload) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("推送日历提醒事件失败: {}", e);
            false
        }
    }
}

/// 按本地 ID 取一封邮件，供待办跳回关联邮件。
///
/// 只读本地缓存，不触发同步：待办可能关联的是几个月前的邮件，
/// 为了一次跳转去拉整页服务器数据不值得；本地没有时返回 `None`，
/// 由前端提示「邮件已不在本地缓存」。
#[tauri::command]
pub fn get_message(
    state: State<'_, AppState>,
    message_id: String,
) -> CommandResult<Option<MailMessage>> {
    with_store(&state, |store| store.get_message(&message_id))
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

/// 读取账户的休假自动回复配置；从未配置过时返回关闭状态的默认值。
#[tauri::command]
pub fn get_auto_reply_config(
    state: State<'_, AppState>,
    account_id: String,
) -> CommandResult<AutoReplyConfig> {
    with_store(&state, |store| store.get_auto_reply_config(&account_id))
}

/// 保存休假自动回复配置。
///
/// 校验放在这里而不是只在界面上做：配置会被同步线程直接读取，一条「启用但正文为空」
/// 或「终点早于起点」的配置在后台只会静默失效，用户看到的是「开了却不回复」。
#[tauri::command]
pub fn save_auto_reply_config(
    state: State<'_, AppState>,
    config: AutoReplyConfig,
) -> CommandResult<()> {
    if config.enabled && config.body.trim().is_empty() {
        return Err(CommandError::message("启用自动回复时必须填写回复正文"));
    }
    if let (Some(start), Some(end)) = (config.start_at, config.end_at) {
        if start > end {
            return Err(CommandError::message("自动回复的结束时间不能早于开始时间"));
        }
    }
    with_store(&state, |store| store.save_auto_reply_config(&config))
}

// ---------------------------------------------------------------------------
// AI 助手（摘要与翻译）
// ---------------------------------------------------------------------------

/// 读取 AI 助手配置。`api_key` 在存储层已解密。
#[tauri::command]
pub fn get_ai_config(state: State<'_, AppState>) -> CommandResult<AiConfig> {
    with_store(&state, |store| store.get_ai_config())
}

/// 保存 AI 助手配置。
///
/// 启用前三件套必须齐全：缺一项请求发出去只会得到 401 或 404，
/// 用户看到的是「点了没反应」，不如保存时就拒绝并说清缺哪项。
#[tauri::command]
pub fn save_ai_config(state: State<'_, AppState>, config: AiConfig) -> CommandResult<()> {
    if config.enabled {
        if config.base_url.trim().is_empty() {
            return Err(CommandError::message("启用 AI 助手前必须填写服务地址"));
        }
        if config.model.trim().is_empty() {
            return Err(CommandError::message("启用 AI 助手前必须填写模型名称"));
        }
    }
    with_store(&state, |store| store.save_ai_config(&config))
}

/// 生成邮件摘要。
#[tauri::command]
pub async fn ai_summarize(
    app_handle: tauri::AppHandle,
    message_id: String,
) -> CommandResult<String> {
    run_ai_task(app_handle, message_id, ai::AiTask::Summary).await
}

/// 翻译邮件正文。`target` 只接受 `zh` / `en`。
#[tauri::command]
pub async fn ai_translate(
    app_handle: tauri::AppHandle,
    message_id: String,
    target: String,
) -> CommandResult<String> {
    let target = ai::TranslateTarget::from_key(&target)
        .ok_or_else(|| CommandError::message("不支持的翻译目标语言"))?;
    run_ai_task(app_handle, message_id, ai::AiTask::Translate(target)).await
}

/// 摘要与翻译共用的执行链：读配置与邮件 → 拼提示词 → 发请求 → 解析。
///
/// 正文只从本地缓存读，不额外走一次 IMAP：阅读器打开邮件时正文已经落库，
/// 再取一遍既慢，又会和正在进行的取正文争用同一个连接池。
async fn run_ai_task(
    app_handle: tauri::AppHandle,
    message_id: String,
    task: ai::AiTask,
) -> CommandResult<String> {
    let result = tauri::async_runtime::spawn_blocking(move || -> CommandResult<String> {
        let state = app_handle.state::<AppState>();
        let (config, message) = with_store(&state, |store| {
            let config = store.get_ai_config()?;
            let message = store
                .get_message(&message_id)?
                .ok_or_else(|| StoreError::message("邮件不存在或已被删除"))?;
            Ok((config, message))
        })?;
        if !config.enabled {
            return Err(ai::AiError::NotConfigured.into());
        }
        let body = ai::message_body(&message);
        if body.trim().is_empty() {
            return Err(CommandError::message("这封邮件没有可用于摘要的正文"));
        }
        let (system, user) = ai::build_prompts(task, &message.subject, &body);
        let payload = ai::build_request_body(&config.model, &system, &user);
        let raw = post_chat_completion(&config, &payload)?;
        ai::parse_chat_response(&raw).map_err(CommandError::from)
    })
    .await
    .map_err(|e| CommandError::message(format!("AI 任务执行失败: {}", e)))?;
    result
}

/// 向 OpenAI 兼容端点发一次对话请求，返回原始响应体。
///
/// 非 2xx 也把响应体读回来：key 无效、模型不存在、限流的具体原因都在里面，
/// 只报一个 HTTP 状态码用户无法自救。
fn post_chat_completion(config: &AiConfig, payload: &serde_json::Value) -> CommandResult<String> {
    let url = ai::chat_completions_url(&config.base_url);
    if url.is_empty() {
        return Err(ai::AiError::NotConfigured.into());
    }
    let mut request = ureq::post(&url).timeout(Duration::from_secs(60));
    // 本地模型（Ollama 等）不需要 key；此时不能发空的 Bearer，部分网关会直接 401
    let key = config.api_key.trim();
    if !key.is_empty() {
        request = request.set("Authorization", &format!("Bearer {}", key));
    }
    match request
        .set("Content-Type", "application/json")
        .send_string(&payload.to_string())
    {
        Ok(response) => response
            .into_string()
            .map_err(|e| CommandError::from(ai::AiError::Network(e.to_string()))),
        Err(ureq::Error::Status(code, response)) => {
            let text = response.into_string().unwrap_or_default();
            // 先按正常响应解析：个别网关把错误信息也塞进 choices 里
            match ai::parse_chat_response(&text) {
                Ok(content) => Ok(content),
                Err(ai::AiError::Api(message)) => Err(ai::AiError::Api(message).into()),
                Err(_) => {
                    let brief: String = text.trim().chars().take(200).collect();
                    Err(ai::AiError::Api(format!("HTTP {} {}", code, brief)).into())
                }
            }
        }
        Err(ureq::Error::Transport(transport)) => {
            Err(ai::AiError::Network(transport.to_string()).into())
        }
    }
}

// ---------------------------------------------------------------------------
// 桌面小组件
// ---------------------------------------------------------------------------

/// 小组件窗口的 label，`capabilities/widget.json` 与前端分流都按它识别。
pub const WIDGET_LABEL: &str = "widget";
/// 小组件列表最多展示几封：再多也装不下，看全部还是回主窗口。
const WIDGET_MESSAGE_LIMIT: u32 = 5;
/// 窗口逻辑尺寸，固定不可缩放。
const WIDGET_WIDTH: f64 = 300.0;
const WIDGET_HEIGHT: f64 = 400.0;
/// 首次出现时与屏幕边缘的间距（逻辑像素）。
const WIDGET_MARGIN: f64 = 24.0;
/// 上次是否开着小组件，存 `app_meta`；重启后按它决定是否自动出现。
const WIDGET_ENABLED_KEY: &str = "widget_enabled";
/// 小组件最后一次的位置，形如 `x,y`（逻辑像素），存 `app_meta`。
const WIDGET_POSITION_KEY: &str = "widget_window_pos";

/// 小组件数据：收件箱未读总数 + 最近 5 封未读。
///
/// 锁屏期间返回空快照：小组件窗口可能停在桌面上，此时把主题和发件人摆出来
/// 等于让锁屏形同虚设。
#[tauri::command]
pub fn get_widget_summary(state: State<'_, AppState>) -> CommandResult<WidgetSummary> {
    if state.app_locked.load(Ordering::Relaxed) {
        return Ok(WidgetSummary {
            unread_total: 0,
            messages: Vec::new(),
        });
    }
    with_store(&state, |store| store.widget_summary(WIDGET_MESSAGE_LIMIT))
}

/// 查询小组件是否可见，供设置页回填开关状态。
#[tauri::command]
pub fn get_widget_visible(state: State<'_, AppState>) -> bool {
    state.widget_visible.load(Ordering::Relaxed)
}

/// 显示或隐藏小组件。托盘勾选项与设置页开关共用这一条入口。
#[tauri::command]
pub fn set_widget_visible(app_handle: tauri::AppHandle, visible: bool) -> CommandResult<()> {
    apply_widget_visibility(&app_handle, visible)
}

/// 从小组件点开一封邮件：拉起主窗口并让它选中该邮件。
///
/// 小组件是独立 WebView，拿不到主窗口的 store，所以只能发事件让主窗口自己处理。
#[tauri::command]
pub fn open_mail_from_widget(
    app_handle: tauri::AppHandle,
    message_id: String,
) -> CommandResult<()> {
    crate::show_main_window(&app_handle);
    app_handle
        .emit("widget-open-mail", message_id)
        .map_err(|e| CommandError::message(format!("通知主窗口失败: {}", e)))
}

/// 应用小组件可见性：建窗/显示/隐藏 + 落偏好 + 同步托盘勾选。
///
/// 三个入口（托盘、设置页、启动恢复）都走这里，避免「设置页关了但托盘还勾着」这类不一致。
/// 锁屏期间拒绝显示：托盘菜单不经过锁屏，放行就等于给了一条绕过锁屏看邮件的通道。
pub fn apply_widget_visibility(app_handle: &tauri::AppHandle, visible: bool) -> CommandResult<()> {
    let state = app_handle.state::<AppState>();
    if visible && state.app_locked.load(Ordering::Relaxed) {
        // 保持可见性为 false，托盘勾选也就维持未勾选
        if state.widget_visible.load(Ordering::Relaxed) {
            hide_widget_window(app_handle);
            state.widget_visible.store(false, Ordering::Relaxed);
            if let Err(error) = crate::rebuild_tray_menu(app_handle, false) {
                log::warn!("更新托盘菜单失败: {}", error);
            }
        }
        return Err(CommandError::message("app_locked"));
    }
    if visible {
        show_widget_window(app_handle)?;
    } else {
        hide_widget_window(app_handle);
    }
    state.widget_visible.store(visible, Ordering::Relaxed);
    // 偏好与托盘勾选失败只影响下次启动的默认状态与菜单显示，不该让本次开关报错
    if let Err(error) = with_store(&state, |store| {
        store.set_meta_string(WIDGET_ENABLED_KEY, if visible { "1" } else { "0" })
    }) {
        log::warn!("保存小组件开关失败: {}", error);
    }
    if let Err(error) = crate::rebuild_tray_menu(app_handle, visible) {
        log::warn!("更新托盘菜单失败: {}", error);
    }
    Ok(())
}

/// 启动时按上次的偏好恢复小组件。
///
/// 由前端在 `init_store` 成功后调用一次：`setup` 阶段数据库还没打开，读不到偏好。
#[tauri::command]
pub fn restore_widget_visibility(app_handle: tauri::AppHandle) {
    let state = app_handle.state::<AppState>();
    let enabled = with_store(&state, |store| store.get_meta_string(WIDGET_ENABLED_KEY))
        .ok()
        .flatten()
        .map(|value| value == "1")
        .unwrap_or(false);
    if enabled {
        if let Err(error) = apply_widget_visibility(&app_handle, true) {
            log::warn!("恢复小组件失败: {}", error);
        }
    }
}

fn show_widget_window(app_handle: &tauri::AppHandle) -> CommandResult<()> {
    if let Some(window) = app_handle.get_webview_window(WIDGET_LABEL) {
        let _ = window.show();
        let _ = window.set_focus();
        return Ok(());
    }
    let (x, y) = widget_position(app_handle);
    tauri::WebviewWindowBuilder::new(
        app_handle,
        WIDGET_LABEL,
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title("SwallowMail 小组件")
    .inner_size(WIDGET_WIDTH, WIDGET_HEIGHT)
    .position(x, y)
    .decorations(false)
    .resizable(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .build()
    .map_err(|e| CommandError::message(format!("创建小组件窗口失败: {}", e)))?;
    Ok(())
}

/// 隐藏并记下位置。
///
/// 位置必须在隐藏前读：窗口隐藏后部分平台返回的是最后一次有效坐标，
/// 但先读后藏能避免平台差异。读取或保存失败都不影响隐藏本身。
fn hide_widget_window(app_handle: &tauri::AppHandle) {
    let Some(window) = app_handle.get_webview_window(WIDGET_LABEL) else {
        return;
    };
    if let (Ok(position), Ok(scale)) = (window.outer_position(), window.scale_factor()) {
        let raw = format!(
            "{:.0},{:.0}",
            position.x as f64 / scale,
            position.y as f64 / scale
        );
        let state = app_handle.state::<AppState>();
        if let Err(error) = with_store(&state, |store| {
            store.set_meta_string(WIDGET_POSITION_KEY, &raw)
        }) {
            log::warn!("保存小组件位置失败: {}", error);
        }
    }
    let _ = window.hide();
}

/// 小组件出现位置：优先用上次的位置，没有就落主屏右下角。
fn widget_position(app_handle: &tauri::AppHandle) -> (f64, f64) {
    let state = app_handle.state::<AppState>();
    if let Ok(Some(raw)) = with_store(&state, |store| store.get_meta_string(WIDGET_POSITION_KEY)) {
        if let Some(position) = parse_widget_position(&raw) {
            // 副屏拔掉后旧坐标会落到不存在的区域，窗口建出来既看不见也拖不回来
            if position_visible_on_monitors(
                position.0,
                position.1,
                &logical_monitor_rects(app_handle),
            ) {
                return position;
            }
        }
    }
    if let Some(monitor) = app_handle.primary_monitor().ok().flatten() {
        let scale = monitor.scale_factor();
        let size = monitor.size();
        return (
            size.width as f64 / scale - WIDGET_WIDTH - WIDGET_MARGIN,
            size.height as f64 / scale - WIDGET_HEIGHT - WIDGET_MARGIN * 3.0,
        );
    }
    (WIDGET_MARGIN, WIDGET_MARGIN)
}

/// 把各显示器换算成逻辑坐标的矩形，顺序与系统枚举一致。
fn logical_monitor_rects(app_handle: &tauri::AppHandle) -> Vec<(f64, f64, f64, f64)> {
    match app_handle.available_monitors() {
        Ok(monitors) => monitors
            .iter()
            .map(|monitor| {
                let scale = monitor.scale_factor();
                let position = monitor.position();
                let size = monitor.size();
                (
                    position.x as f64 / scale,
                    position.y as f64 / scale,
                    (position.x as f64 + size.width as f64) / scale,
                    (position.y as f64 + size.height as f64) / scale,
                )
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// 位置是否与某块显示器有交集。
///
/// 查不到显示器信息时按「可见」处理：宁可保留旧位置，也不要在查询失败时把窗口挪走。
fn position_visible_on_monitors(
    x: f64,
    y: f64,
    monitors: &[(f64, f64, f64, f64)],
) -> bool {
    if monitors.is_empty() {
        return true;
    }
    monitors.iter().any(|&(left, top, right, bottom)| {
        x + WIDGET_WIDTH > left && x < right && y + WIDGET_HEIGHT > top && y < bottom
    })
}

/// 解析 `app_meta` 里存的 `x,y`。格式不对就当作没存过，回落右下角。
fn parse_widget_position(raw: &str) -> Option<(f64, f64)> {
    let mut parts = raw.split(',');
    let x = parts.next()?.trim().parse::<f64>().ok()?;
    let y = parts.next()?.trim().parse::<f64>().ok()?;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some((x, y))
}

#[cfg(test)]
mod tests {
    use super::{parse_widget_position, position_visible_on_monitors};

    #[test]
    fn widget_position_parses_stored_pair() {
        assert_eq!(parse_widget_position("100,-200"), Some((100.0, -200.0)));
        assert_eq!(parse_widget_position(" 12 , 34 "), Some((12.0, 34.0)));
    }

    #[test]
    fn widget_position_rejects_garbage() {
        assert_eq!(parse_widget_position(""), None);
        assert_eq!(parse_widget_position("100"), None);
        assert_eq!(parse_widget_position("a,b"), None);
        assert_eq!(parse_widget_position("NaN,10"), None);
    }

    #[test]
    fn widget_position_accepts_position_inside_monitor() {
        // 主屏 1920x1080，小组件 300x400 落在右下角
        assert!(position_visible_on_monitors(1600.0, 650.0, &[(0.0, 0.0, 1920.0, 1080.0)]));
        // 副屏在主屏右侧，负坐标副屏也要认
        assert!(position_visible_on_monitors(-400.0, 100.0, &[(-500.0, 0.0, 0.0, 1080.0)]));
    }

    #[test]
    fn widget_position_rejects_position_outside_all_monitors() {
        // 拔掉副屏后残留的坐标
        assert!(!position_visible_on_monitors(2000.0, 100.0, &[(0.0, 0.0, 1920.0, 1080.0)]));
        // 整体滑到屏幕左上角之外（右边缘与下边缘都够不到屏幕）
        assert!(!position_visible_on_monitors(-350.0, -450.0, &[(0.0, 0.0, 1920.0, 1080.0)]));
    }

    #[test]
    fn widget_position_keeps_stored_when_monitor_list_unknown() {
        // 查询显示器失败时不该把旧位置判成不可见
        assert!(position_visible_on_monitors(9999.0, 9999.0, &[]));
    }
}