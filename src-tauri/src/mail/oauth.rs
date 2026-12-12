//! 微软与 Google 的 OAuth2（设备码流程）支持。
//!
//! 两家服务商对 IMAP / SMTP 都要求 XOAUTH2，授权流程同为设备码：用户在自己浏览器
//! 里输入一串码即可完成授权，不需要本地回环端口，也不需要 client secret。两家之间
//! 的差异只有端点、scope 与 client_id 的存储键，因此把这些差异收敛到
//! [`OAuthProvider`]，授权与刷新流程只保留一份实现。
//!
//! 模块负责三件事：
//! 1. **设备码授权**：拿到 user_code 与验证地址，前端展示给用户；
//! 2. **token 刷新**：refresh token 换 access token，access token 只在内存缓存，
//!    按账户 ID 分开存，提前 2 分钟过期，避免每次连 IMAP 都走一次网络；
//! 3. **XOAUTH2 响应串**：IMAP 的 `AUTHENTICATE XOAUTH2` 与 SMTP 的 `AUTH XOAUTH2`
//!    都基于同一个字符串格式。
//!
//! client_id 不硬编码：每个客户端必须有自己的应用身份，由用户在设置里填写，
//! 存进 `app_meta`（键名见 [`OAuthProvider::client_id_meta_key`]）后通过
//! [`set_client_id`] 同步到进程内静态变量。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::Serialize;

use crate::mail::model::{preset_for, AccountType};

/// 微软的 scope：离线访问（拿 refresh token）+ IMAP / SMTP 两个权限，缺一不可；
/// `openid profile email` 用来从 id_token 里取回邮箱地址，省掉用户手填。
const MICROSOFT_SCOPE: &str = "openid profile email offline_access \
                               https://outlook.office.com/IMAP.AccessAsUser.All \
                               https://outlook.office.com/SMTP.Send";

/// Google 的 scope：`https://mail.google.com/` 是 IMAP / SMTP 的完整权限，
/// 其余三项用来从 id_token 取回邮箱地址与显示名。
const GOOGLE_SCOPE: &str = "openid email profile https://mail.google.com/";

/// 支持的 OAuth2 身份提供方。
///
/// 新增服务商只需在枚举里加一项并补齐下面几个取常量的方法，授权流程、token 缓存与
/// 认证链路都不用改。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OAuthProvider {
    Microsoft,
    Google,
}

impl OAuthProvider {
    /// 稳定标识：前端传参、`app_meta` 键名与日志都用它，不要依赖 `Debug` 输出。
    pub fn key(self) -> &'static str {
        match self {
            OAuthProvider::Microsoft => "microsoft",
            OAuthProvider::Google => "google",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "microsoft" => Some(OAuthProvider::Microsoft),
            "google" => Some(OAuthProvider::Google),
            _ => None,
        }
    }

    /// 展示给用户的服务商名称，用于「尚未配置 client_id」这类提示。
    pub fn display_name(self) -> &'static str {
        match self {
            OAuthProvider::Microsoft => "Microsoft",
            OAuthProvider::Google => "Google",
        }
    }

    /// 设备码授权发起端点。
    fn device_code_url(self) -> &'static str {
        match self {
            OAuthProvider::Microsoft => {
                "https://login.microsoftonline.com/common/oauth2/v2.0/devicecode"
            }
            OAuthProvider::Google => "https://oauth2.googleapis.com/device/code",
        }
    }

    /// token 端点：轮询授权结果与刷新 access token 共用同一个地址。
    fn token_url(self) -> &'static str {
        match self {
            OAuthProvider::Microsoft => "https://login.microsoftonline.com/common/oauth2/v2.0/token",
            OAuthProvider::Google => "https://oauth2.googleapis.com/token",
        }
    }

    /// 申请的权限范围。
    fn scope(self) -> &'static str {
        match self {
            OAuthProvider::Microsoft => MICROSOFT_SCOPE,
            OAuthProvider::Google => GOOGLE_SCOPE,
        }
    }

    /// client_id 在 `app_meta` 里的键名。两家分开存，互不覆盖。
    pub fn client_id_meta_key(self) -> &'static str {
        match self {
            OAuthProvider::Microsoft => "microsoft_client_id",
            OAuthProvider::Google => "google_client_id",
        }
    }

    /// 授权响应缺少验证地址时的兜底。
    fn default_verification_uri(self) -> &'static str {
        match self {
            OAuthProvider::Microsoft => "https://microsoft.com/devicelogin",
            OAuthProvider::Google => "https://www.google.com/device",
        }
    }
}

/// 账户类型对应的 OAuth2 服务商，唯一来源是预设表的 `oauth_provider` 字段。
pub fn provider_for_account_type(account_type: AccountType) -> Option<OAuthProvider> {
    preset_for(account_type)
        .and_then(|preset| preset.oauth_provider)
        .and_then(OAuthProvider::from_key)
}

/// 全部服务商，供启动时逐个把 `app_meta` 里的 client_id 读进内存。
pub const ALL_PROVIDERS: [OAuthProvider; 2] = [OAuthProvider::Microsoft, OAuthProvider::Google];

/// access token 提前失效的余量，避免临界时刻拿着刚过期的 token 去连服务器。
const EXPIRY_MARGIN: Duration = Duration::from_secs(120);

#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("尚未配置 {0} 应用 client_id，请先在设置中填写")]
    MissingClientId(&'static str),
    #[error("网络请求失败: {0}")]
    Network(String),
    #[error("授权失败: {0}")]
    Auth(String),
    #[error("授权已失效，请重新登录: {0}")]
    Denied(String),
}

/// 设备码授权第一步返回给前端的信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeviceCodeInfo {
    /// 后端轮询用的长串，不要展示给用户。
    pub device_code: String,
    /// 用户在浏览器里输入的 8 位码。
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    /// 建议轮询间隔（秒），微软会要求至少 5 秒。
    pub interval: u64,
    /// 微软给的本地化提示文案，可选。
    pub message: Option<String>,
}

/// 设备码轮询的单次结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum DeviceCodePoll {
    /// 用户还没完成授权，前端继续按间隔轮询。
    Pending,
    /// 轮询太频繁，前端应把间隔加长。
    SlowDown,
    /// 授权完成，拿到长期凭据。
    Success {
        refresh_token: String,
        access_token: String,
        expires_in: u64,
        /// 从 id_token 解析出的邮箱地址，可能为空。
        email: Option<String>,
        /// 从 id_token 解析出的显示名，可能为空。
        display_name: Option<String>,
    },
}

/// 一次 token 端点返回的凭据集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSet {
    pub access_token: String,
    /// 微软会在刷新时轮换 refresh token，拿到新的必须替换旧的。
    pub refresh_token: Option<String>,
    pub expires_in: u64,
}

#[derive(Debug, Clone)]
struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

static CLIENT_IDS: OnceLock<Mutex<HashMap<&'static str, String>>> = OnceLock::new();
static TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedToken>>> = OnceLock::new();

/// refresh token 轮换后的回写钩子。
///
/// oauth 模块本身不读写数据库，所以轮换出来的新 refresh token 不在这里落库，而是
/// 交给命令层启动时注入的回调。这样 IMAP 与 SMTP 两条认证链路都能自动带上最新凭据，
/// 调用方不需要各自实现一遍回写。
///
/// 钩子在刷新时同步调用，必须保证调用点没有持有数据库锁，否则会自锁。
type RotationHook = dyn Fn(&str, &str) + Send + Sync + 'static;

static ROTATION_HOOK: OnceLock<Mutex<Option<Arc<RotationHook>>>> = OnceLock::new();

fn rotation_hook() -> &'static Mutex<Option<Arc<RotationHook>>> {
    ROTATION_HOOK.get_or_init(|| Mutex::new(None))
}

/// 注册（或传 `None` 清除）refresh token 轮换的回写钩子。
pub fn set_rotation_hook(hook: Option<Arc<RotationHook>>) {
    if let Ok(mut guard) = rotation_hook().lock() {
        *guard = hook;
    }
}

/// 把轮换后的 refresh token 交给钩子；没有新值或没有钩子时静默跳过。
fn persist_rotated_refresh_token(account_id: &str, set: &TokenSet) {
    let Some(rotated) = set.refresh_token.as_deref() else {
        return;
    };
    // 先取出钩子再释放锁：钩子内部可能回调本模块，持锁调用会自锁。
    let hook = rotation_hook().lock().ok().and_then(|guard| guard.clone());
    if let Some(hook) = hook {
        hook(account_id, rotated);
    }
}

fn client_ids() -> &'static Mutex<HashMap<&'static str, String>> {
    CLIENT_IDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn token_cache() -> &'static Mutex<HashMap<String, CachedToken>> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 设置某个服务商的 client_id；传 `None` 表示清空（用户在设置里删掉了）。
pub fn set_client_id(provider: OAuthProvider, id: Option<String>) {
    let normalized = id.map(|value| value.trim().to_string());
    let normalized = normalized.filter(|value| !value.is_empty());
    if let Ok(mut guard) = client_ids().lock() {
        match normalized {
            Some(value) => {
                guard.insert(provider.key(), value);
            }
            None => {
                guard.remove(provider.key());
            }
        }
    }
}

/// 读取某个服务商的 client_id。
pub fn client_id(provider: OAuthProvider) -> Result<String, OAuthError> {
    client_ids()
        .lock()
        .ok()
        .and_then(|guard| guard.get(provider.key()).cloned())
        .ok_or(OAuthError::MissingClientId(provider.display_name()))
}

/// 该账户是否已有未过期的 access token。
pub fn cached_access_token(account_id: &str) -> Option<String> {
    let guard = token_cache().lock().ok()?;
    let entry = guard.get(account_id)?;
    if entry.expires_at > Instant::now() {
        Some(entry.access_token.clone())
    } else {
        None
    }
}

fn cache_access_token(account_id: &str, access_token: &str, expires_in: u64) {
    let ttl = Duration::from_secs(expires_in).saturating_sub(EXPIRY_MARGIN);
    let expires_at = Instant::now() + ttl;
    if let Ok(mut guard) = token_cache().lock() {
        guard.insert(
            account_id.to_string(),
            CachedToken {
                access_token: access_token.to_string(),
                expires_at,
            },
        );
    }
}

/// 主动丢弃某个账户的缓存（认证失败时调用，强制下次走刷新）。
pub fn invalidate_access_token(account_id: &str) {
    if let Ok(mut guard) = token_cache().lock() {
        guard.remove(account_id);
    }
}

/// 发起设备码授权，返回给用户看的码与提示。
pub fn start_device_code(provider: OAuthProvider) -> Result<DeviceCodeInfo, OAuthError> {
    let client_id = client_id(provider)?;
    let body = post_form(
        provider.device_code_url(),
        &[("client_id", client_id.as_str()), ("scope", provider.scope())],
    )?;
    parse_device_code_response(&body, provider)
}

/// 轮询一次授权结果。前端按 `interval` 秒重复调用，直到拿到 `Success` 或报错。
pub fn poll_device_code(
    provider: OAuthProvider,
    device_code: &str,
) -> Result<DeviceCodePoll, OAuthError> {
    let client_id = client_id(provider)?;
    let body = post_form(
        provider.token_url(),
        &[
            ("client_id", client_id.as_str()),
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:device_code",
            ),
            ("device_code", device_code),
        ],
    )?;
    parse_token_response(&body)
}

/// 用 refresh token 换新的 access token。
///
/// 两家服务商在「是否返回新 refresh token」上不同：微软会轮换并返回新的，
/// Google 只返回 access token。这里把 refresh token 当可选字段，缺失时由调用方
/// 沿用旧的，不能因为字段缺失就判定刷新失败。
pub fn refresh_access_token(
    provider: OAuthProvider,
    refresh_token: &str,
) -> Result<TokenSet, OAuthError> {
    let client_id = client_id(provider)?;
    let body = post_form(
        provider.token_url(),
        &[
            ("client_id", client_id.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("scope", provider.scope()),
        ],
    )?;
    parse_refresh_response(&body)
}

/// refresh token 的最新值来源。
///
/// 账户对象在内存与前端都只是快照：轮换落库后，快照里的旧值仍是旧值。刷新前统一向
/// 库要一次最新值，才能保证「落库」这一步真的被用上。取不到时回落到调用方传入的值。
///
/// 钩子内部会读库，因此调用 [`access_token_for`] 的地方不得持有存储锁，否则自锁。
type RefreshTokenLookup = dyn Fn(&str) -> Option<String> + Send + Sync + 'static;

static REFRESH_TOKEN_LOOKUP: OnceLock<Mutex<Option<Arc<RefreshTokenLookup>>>> = OnceLock::new();

fn refresh_token_lookup() -> &'static Mutex<Option<Arc<RefreshTokenLookup>>> {
    REFRESH_TOKEN_LOOKUP.get_or_init(|| Mutex::new(None))
}

/// 注册（或传 `None` 清除）refresh token 的最新值来源。
pub fn set_refresh_token_lookup(lookup: Option<Arc<RefreshTokenLookup>>) {
    if let Ok(mut guard) = refresh_token_lookup().lock() {
        *guard = lookup;
    }
}

/// 优先用库里的最新值；钩子缺失、返回空或读取失败时回落到调用方传入的旧值。
fn latest_refresh_token(account_id: &str, fallback: &str) -> String {
    // 同 persist_rotated_refresh_token：先取钩子再释放锁，钩子内部会再次进入本模块。
    let lookup = refresh_token_lookup().lock().ok().and_then(|guard| guard.clone());
    match lookup.and_then(|lookup| lookup(account_id)) {
        Some(token) if !token.trim().is_empty() => token,
        _ => fallback.to_string(),
    }
}

/// 取某个账户可用的 access token：命中缓存直接用，否则用 refresh token 刷新。
pub fn access_token_for(
    provider: OAuthProvider,
    account_id: &str,
    refresh_token: &str,
) -> Result<String, OAuthError> {
    if let Some(token) = cached_access_token(account_id) {
        return Ok(token);
    }
    let refresh_token = latest_refresh_token(account_id, refresh_token);
    if refresh_token.trim().is_empty() {
        return Err(OAuthError::Denied("缺少 refresh token".into()));
    }
    let set = refresh_access_token(provider, &refresh_token)?;
    // 微软刷新时会轮换 refresh token，新值必须立刻交给钩子落库：
    // 只留在内存里，进程重启后仍读旧值，旧值失效后用户会被迫重新授权。
    persist_rotated_refresh_token(account_id, &set);
    cache_access_token(account_id, &set.access_token, set.expires_in);
    Ok(set.access_token)
}

/// XOAUTH2 的认证响应串。IMAP 的 `AUTHENTICATE XOAUTH2` 与 SMTP 的 `AUTH XOAUTH2`
/// 共用这一格式，`\x01` 是分隔符，末尾连续两个分隔符是协议要求。
pub fn xoauth2_response(user: &str, access_token: &str) -> String {
    format!("user={}\x01auth=Bearer {}\x01\x01", user, access_token)
}

/// 向微软 token 端点发一次表单 POST，返回响应体。
///
/// 非 2xx 也返回响应体：OAuth2 的错误码（`authorization_pending` 等）就在里面。
fn post_form(url: &str, form: &[(&str, &str)]) -> Result<String, OAuthError> {
    let request = ureq::post(url).timeout(Duration::from_secs(30));
    match request.send_form(form) {
        Ok(response) => response
            .into_string()
            .map_err(|e| OAuthError::Network(e.to_string())),
        Err(ureq::Error::Status(_, response)) => Ok(response.into_string().unwrap_or_default()),
        Err(ureq::Error::Transport(transport)) => Err(OAuthError::Network(transport.to_string())),
    }
}

fn parse_device_code_response(
    body: &str,
    provider: OAuthProvider,
) -> Result<DeviceCodeInfo, OAuthError> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| OAuthError::Auth(format!("解析授权响应失败: {}", e)))?;

    if let Some(error) = value.get("error").and_then(|v| v.as_str()) {
        let description = value
            .get("error_description")
            .and_then(|v| v.as_str())
            .unwrap_or(error);
        return Err(OAuthError::Auth(description.to_string()));
    }

    let field = |name: &str| -> Result<String, OAuthError> {
        value
            .get(name)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| OAuthError::Auth(format!("授权响应缺少字段 {}", name)))
    };

    Ok(DeviceCodeInfo {
        device_code: field("device_code")?,
        user_code: field("user_code")?,
        verification_uri: field("verification_uri")
            .or_else(|_| field("verification_url"))
            .unwrap_or_else(|_| provider.default_verification_uri().to_string()),
        expires_in: value
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .unwrap_or(900),
        interval: value
            .get("interval")
            .and_then(|v| v.as_u64())
            .unwrap_or(5),
        message: value
            .get("message")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    })
}

fn parse_token_response(body: &str) -> Result<DeviceCodePoll, OAuthError> {
    let value = parse_token_json(body)?;
    if let Some(result) = token_error(&value) {
        return result;
    }

    let access_token = value
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OAuthError::Auth("授权响应缺少 access_token".into()))?;
    let refresh_token = value
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            OAuthError::Auth("授权响应缺少 refresh_token（scope 需含 offline_access）".into())
        })?;
    let (email, display_name) = value
        .get("id_token")
        .and_then(|v| v.as_str())
        .map(decode_id_token_claims)
        .unwrap_or((None, None));

    Ok(DeviceCodePoll::Success {
        refresh_token: refresh_token.to_string(),
        access_token: access_token.to_string(),
        expires_in: value
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .unwrap_or(3600),
        email,
        display_name,
    })
}

/// 解析刷新 token 的响应。
///
/// 与设备码轮询的差别有两点：refresh token 是可选字段（Google 刷新不返回新的），
/// 且 `authorization_pending` / `slow_down` 在刷新场景不可能出现，出现即视为异常。
fn parse_refresh_response(body: &str) -> Result<TokenSet, OAuthError> {
    let value = parse_token_json(body)?;
    if let Some(result) = token_error(&value) {
        return match result {
            Ok(_) => Err(OAuthError::Auth(
                "刷新 token 时服务端返回了未预期的状态".into(),
            )),
            Err(error) => Err(error),
        };
    }

    let access_token = value
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| OAuthError::Auth("刷新 token 时响应缺少 access_token".into()))?;

    Ok(TokenSet {
        access_token: access_token.to_string(),
        refresh_token: value
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string()),
        expires_in: value
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .unwrap_or(3600),
    })
}

/// 把 token 端点的响应体解析成 JSON；非 JSON 响应说明服务端返回了意料之外的内容。
fn parse_token_json(body: &str) -> Result<serde_json::Value, OAuthError> {
    serde_json::from_str(body).map_err(|e| OAuthError::Auth(format!("解析授权响应失败: {}", e)))
}

/// token 端点的错误码 → 语义化结果；响应里没有 `error` 字段时返回 `None`。
///
/// `invalid_grant` 表示 refresh token 已失效（被撤销或过期），必须提示用户重新授权，
/// 混进一般的「授权失败」会让用户不知道该做什么。
fn token_error(value: &serde_json::Value) -> Option<Result<DeviceCodePoll, OAuthError>> {
    let error = value.get("error").and_then(|v| v.as_str())?;
    let description = value
        .get("error_description")
        .and_then(|v| v.as_str())
        .unwrap_or(error)
        .to_string();
    Some(match error {
        "authorization_pending" => Ok(DeviceCodePoll::Pending),
        "slow_down" => Ok(DeviceCodePoll::SlowDown),
        "expired_token" | "code_expired" | "authorization_declined" | "access_denied"
        | "invalid_grant" => Err(OAuthError::Denied(description)),
        _ => Err(OAuthError::Auth(description)),
    })
}

/// 从 id_token（JWT）中间段解析邮箱与显示名。
///
/// 这里只读展示用的字段，不校验签名：token 是我们自己直连微软 token 端点拿到的，
/// 不存在被中间人伪造的场景。
fn decode_id_token_claims(id_token: &str) -> (Option<String>, Option<String>) {
    let payload = match id_token.split('.').nth(1) {
        Some(segment) => segment,
        None => return (None, None),
    };
    let decoded = match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) {
        Ok(bytes) => bytes,
        Err(_) => return (None, None),
    };
    let value: serde_json::Value = match serde_json::from_slice(&decoded) {
        Ok(value) => value,
        Err(_) => return (None, None),
    };

    let email = ["preferred_username", "email", "upn"]
        .iter()
        .find_map(|key| value.get(*key).and_then(|v| v.as_str()))
        .map(|s| s.to_string());
    let display_name = value
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    (email, display_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xoauth2_response_uses_control_char_separators() {
        let response = xoauth2_response("me@hotmail.com", "ya29.token");
        assert_eq!(response, "user=me@hotmail.com\u{1}auth=Bearer ya29.token\u{1}\u{1}");
    }

    /// client_id 存在进程级静态表里，并行跑的单测会互相覆盖，涉及它的用例必须串行。
    static CLIENT_ID_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn client_id_test_guard() -> std::sync::MutexGuard<'static, ()> {
        CLIENT_ID_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn parses_device_code_success() {
        let body = r#"{
            "user_code": "ABCD-1234",
            "device_code": "long-device-code",
            "verification_uri": "https://microsoft.com/devicelogin",
            "expires_in": 900,
            "interval": 5,
            "message": "请打开网页输入代码"
        }"#;
        let info = parse_device_code_response(body, OAuthProvider::Microsoft).expect("应能解析");
        assert_eq!(info.user_code, "ABCD-1234");
        assert_eq!(info.device_code, "long-device-code");
        assert_eq!(info.interval, 5);
        assert_eq!(info.message.as_deref(), Some("请打开网页输入代码"));
    }

    #[test]
    fn google_device_code_falls_back_to_google_verification_uri() {
        // Google 返回的是 verification_url，且缺少时兜底地址必须是 Google 的页面
        let body = r#"{
            "user_code": "ABCD-EFGH",
            "device_code": "google-device-code",
            "verification_url": "https://www.google.com/device",
            "expires_in": 1800,
            "interval": 5
        }"#;
        let info = parse_device_code_response(body, OAuthProvider::Google).expect("应能解析");
        assert_eq!(info.verification_uri, "https://www.google.com/device");

        let without_url = r#"{
            "user_code": "ABCD-EFGH",
            "device_code": "google-device-code",
            "expires_in": 1800,
            "interval": 5
        }"#;
        let info = parse_device_code_response(without_url, OAuthProvider::Google).expect("应能解析");
        assert_eq!(info.verification_uri, "https://www.google.com/device");
    }

    #[test]
    fn provider_maps_from_account_type() {
        assert_eq!(
            provider_for_account_type(AccountType::Gmail),
            Some(OAuthProvider::Google)
        );
        assert_eq!(
            provider_for_account_type(AccountType::Outlook),
            Some(OAuthProvider::Microsoft)
        );
        assert_eq!(
            provider_for_account_type(AccountType::Exchange),
            Some(OAuthProvider::Microsoft)
        );
        // 密码账户没有 OAuth2 服务商，调用方据此拒绝走 XOAUTH2
        assert_eq!(provider_for_account_type(AccountType::QQ), None);
        assert_eq!(provider_for_account_type(AccountType::Imap), None);
    }

    #[test]
    fn client_ids_are_isolated_per_provider() {
        let _guard = client_id_test_guard();
        set_client_id(OAuthProvider::Microsoft, Some("ms-id".into()));
        set_client_id(OAuthProvider::Google, Some("google-id".into()));
        assert_eq!(client_id(OAuthProvider::Microsoft).unwrap(), "ms-id");
        assert_eq!(client_id(OAuthProvider::Google).unwrap(), "google-id");

        // 清空一家不能影响另一家
        set_client_id(OAuthProvider::Microsoft, None);
        assert!(client_id(OAuthProvider::Microsoft).is_err());
        assert_eq!(client_id(OAuthProvider::Google).unwrap(), "google-id");

        // client_id 的落库键两家不同，避免互相覆盖
        assert_eq!(
            OAuthProvider::Microsoft.client_id_meta_key(),
            "microsoft_client_id"
        );
        assert_eq!(OAuthProvider::Google.client_id_meta_key(), "google_client_id");

        set_client_id(OAuthProvider::Google, None);
        assert!(client_id(OAuthProvider::Google).is_err());
    }

    #[test]
    fn device_code_error_is_reported() {
        let body = r#"{"error":"invalid_client","error_description":"应用不存在"}"#;
        let err = parse_device_code_response(body, OAuthProvider::Microsoft).expect_err("应报错");
        assert!(err.to_string().contains("应用不存在"));
    }

    #[test]
    fn pending_and_slow_down_are_not_errors() {
        let pending = r#"{"error":"authorization_pending","error_description":"等待用户"}"#;
        assert_eq!(
            parse_token_response(pending).expect("待授权不是错误"),
            DeviceCodePoll::Pending
        );

        let slow = r#"{"error":"slow_down","error_description":"轮询太快"}"#;
        assert_eq!(
            parse_token_response(slow).expect("降速不是错误"),
            DeviceCodePoll::SlowDown
        );
    }

    #[test]
    fn expired_device_code_is_denied() {
        let body = r#"{"error":"expired_token","error_description":"代码已过期"}"#;
        let err = parse_token_response(body).expect_err("应报错");
        assert!(matches!(err, OAuthError::Denied(_)));
    }

    #[test]
    fn parses_token_success_with_refresh_token() {
        let body = r#"{
            "access_token": "access-abc",
            "refresh_token": "refresh-xyz",
            "expires_in": 3600,
            "token_type": "Bearer"
        }"#;
        match parse_token_response(body).expect("应能解析") {
            DeviceCodePoll::Success {
                refresh_token,
                access_token,
                expires_in,
                ..
            } => {
                assert_eq!(refresh_token, "refresh-xyz");
                assert_eq!(access_token, "access-abc");
                assert_eq!(expires_in, 3600);
            }
            other => panic!("应返回成功，实际为 {:?}", other),
        }
    }

    #[test]
    fn extracts_email_and_name_from_id_token() {
        // {"preferred_username":"me@hotmail.com","name":"张三"}
        let payload = "eyJwcmVmZXJyZWRfdXNlcm5hbWUiOiJtZUBob3RtYWlsLmNvbSIsIm5hbWUiOiLlvKDkuIkifQ";
        let token = format!("header.{}.signature", payload);
        let (email, name) = decode_id_token_claims(&token);
        assert_eq!(email.as_deref(), Some("me@hotmail.com"));
        assert_eq!(name.as_deref(), Some("张三"));
    }

    #[test]
    fn broken_id_token_yields_no_claims() {
        assert_eq!(decode_id_token_claims("not-a-jwt"), (None, None));
        assert_eq!(decode_id_token_claims("a.!!!.c"), (None, None));
    }

    #[test]
    fn token_without_refresh_token_is_rejected() {
        let body = r#"{"access_token":"access-abc","expires_in":3600}"#;
        let err = parse_token_response(body).expect_err("缺 refresh_token 应报错");
        assert!(matches!(err, OAuthError::Auth(_)));
    }

    #[test]
    fn refresh_response_without_new_refresh_token_is_accepted() {
        // Google 刷新只返回 access token，没有新的 refresh token 不能算失败
        let body = r#"{
            "access_token": "ya29.new",
            "expires_in": 3599,
            "scope": "openid email profile https://mail.google.com/",
            "token_type": "Bearer"
        }"#;
        let set = parse_refresh_response(body).expect("应能解析");
        assert_eq!(set.access_token, "ya29.new");
        assert_eq!(set.expires_in, 3599);
        assert_eq!(set.refresh_token, None, "缺失时交给调用方沿用旧值");
    }

    #[test]
    fn refresh_response_with_rotated_refresh_token_is_returned() {
        // 微软会轮换 refresh token，新的必须带回给调用方
        let body = r#"{
            "access_token": "access-new",
            "refresh_token": "refresh-new",
            "expires_in": 3600
        }"#;
        let set = parse_refresh_response(body).expect("应能解析");
        assert_eq!(set.refresh_token.as_deref(), Some("refresh-new"));
    }

    #[test]
    fn refresh_invalid_grant_is_denied() {
        let body = r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#;
        let err = parse_refresh_response(body).expect_err("应报错");
        assert!(
            matches!(err, OAuthError::Denied(_)),
            "refresh token 失效必须提示重新授权，实际为 {:?}",
            err
        );
    }

    #[test]
    fn refresh_without_access_token_is_rejected() {
        let body = r#"{"expires_in":3600}"#;
        let err = parse_refresh_response(body).expect_err("缺 access_token 应报错");
        assert!(matches!(err, OAuthError::Auth(_)));
    }

    #[test]
    fn missing_client_id_is_reported() {
        let _guard = client_id_test_guard();
        set_client_id(OAuthProvider::Microsoft, None);
        let err = client_id(OAuthProvider::Microsoft).expect_err("未配置时应报错");
        assert!(matches!(err, OAuthError::MissingClientId(_)));
        assert!(err.to_string().contains("Microsoft"));

        set_client_id(OAuthProvider::Microsoft, Some("   ".into()));
        assert!(client_id(OAuthProvider::Microsoft).is_err(), "空白字符串等同于未配置");

        set_client_id(OAuthProvider::Microsoft, Some("abc".into()));
        assert_eq!(client_id(OAuthProvider::Microsoft).expect("已配置"), "abc");
        set_client_id(OAuthProvider::Microsoft, None);
    }

    #[test]
    fn access_token_cache_respects_expiry() {
        let account = "cache-test-account";
        assert!(cached_access_token(account).is_none());

        // expires_in 小于安全余量时应当视为立即过期，不会留下可用缓存
        cache_access_token(account, "short-lived", 60);
        assert!(cached_access_token(account).is_none());

        cache_access_token(account, "long-lived", 3600);
        assert_eq!(cached_access_token(account).as_deref(), Some("long-lived"));

        invalidate_access_token(account);
        assert!(cached_access_token(account).is_none());
    }

    #[test]
    fn lookup_prefers_latest_stored_refresh_token() {
        // 内存里的账户对象是旧快照，刷新前必须以库里的最新值为准
        let _guard = client_id_test_guard();
        set_refresh_token_lookup(Some(Arc::new(|account_id: &str| {
            if account_id == "acc-lookup" {
                Some("refresh-db".to_string())
            } else {
                None
            }
        })));

        assert_eq!(
            latest_refresh_token("acc-lookup", "refresh-stale"),
            "refresh-db"
        );
        assert_eq!(
            latest_refresh_token("acc-unknown", "refresh-stale"),
            "refresh-stale",
            "库里取不到时必须回落到调用方传入的值"
        );

        set_refresh_token_lookup(None);
        assert_eq!(
            latest_refresh_token("acc-lookup", "refresh-stale"),
            "refresh-stale",
            "未注册钩子时保持原行为"
        );
    }

    #[test]
    fn rotated_refresh_token_is_handed_to_hook() {
        // 钩子是进程级静态变量，与 client_id 一样必须串行，否则并行用例互相覆盖
        let _guard = client_id_test_guard();
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        set_rotation_hook(Some(Arc::new(move |account_id: &str, token: &str| {
            if let Ok(mut guard) = sink.lock() {
                guard.push((account_id.to_string(), token.to_string()));
            }
        })));

        let set = TokenSet {
            access_token: "access-new".into(),
            refresh_token: Some("refresh-new".into()),
            expires_in: 3600,
        };
        persist_rotated_refresh_token("acc-rotated", &set);
        set_rotation_hook(None);

        let calls = seen.lock().expect("取结果").clone();
        assert_eq!(
            calls,
            vec![("acc-rotated".to_string(), "refresh-new".to_string())]
        );
    }

    #[test]
    fn missing_rotated_refresh_token_does_not_call_hook() {
        // Google 刷新不返回新 refresh token，此时不应触发回写（否则会覆盖成空值）
        let _guard = client_id_test_guard();
        let seen: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let sink = seen.clone();
        set_rotation_hook(Some(Arc::new(move |_: &str, _: &str| {
            if let Ok(mut guard) = sink.lock() {
                *guard += 1;
            }
        })));

        let set = TokenSet {
            access_token: "ya29.new".into(),
            refresh_token: None,
            expires_in: 3599,
        };
        persist_rotated_refresh_token("acc-google", &set);
        set_rotation_hook(None);

        assert_eq!(*seen.lock().expect("取结果"), 0);
    }
}