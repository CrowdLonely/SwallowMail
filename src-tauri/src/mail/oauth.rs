//! 微软 OAuth2（设备码流程）支持。
//!
//! 微软自 2024 年 9 月起对 @outlook / @hotmail / @live 等消费级邮箱关闭了 IMAP / SMTP
//! 的密码认证，只接受 OAuth2（XOAUTH2）。旧实现只有 `login(user, password)`，
//! 这类账户必然认证失败。本模块封装三件事：
//! 1. **设备码授权**：用户在自己浏览器输入 8 位码即可完成授权，不需要本地回环端口，
//!    也不需要 client secret（Azure 应用勾「允许公共客户端流」即可）；
//! 2. **token 刷新**：refresh token 换 access token，access token 只在内存缓存，
//!    按账户 ID 分开存，提前 2 分钟过期，避免每次连 IMAP 都走一次网络；
//! 3. **XOAUTH2 响应串**：IMAP 的 `AUTHENTICATE XOAUTH2` 与 SMTP 的 `AUTH XOAUTH2`
//!    都基于同一个字符串格式。
//!
//! client_id 不硬编码：每个客户端必须有自己的 Azure 应用身份，由用户在设置里填写，
//! 存进 `app_meta` 后通过 [`set_client_id`] 同步到进程内静态变量。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

/// 微软账号体系共用的租户端点，`common` 同时支持个人账号与工作/学校账号。
const AUTHORITY: &str = "https://login.microsoftonline.com/common/oauth2/v2.0";

/// 离线访问（拿 refresh token）+ IMAP / SMTP 两个 scope，缺一不可；
/// `openid profile email` 用来从 id_token 里取回邮箱地址，省掉用户手填。
const SCOPE: &str = "openid profile email offline_access \
                     https://outlook.office.com/IMAP.AccessAsUser.All \
                     https://outlook.office.com/SMTP.Send";

/// client_id 在 `app_meta` 里的键名。
pub const CLIENT_ID_META_KEY: &str = "microsoft_client_id";

/// access token 提前失效的余量，避免临界时刻拿着刚过期的 token 去连服务器。
const EXPIRY_MARGIN: Duration = Duration::from_secs(120);

#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("尚未配置 Microsoft 应用 client_id，请先在设置中填写")]
    MissingClientId,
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

static CLIENT_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedToken>>> = OnceLock::new();

fn client_id_cell() -> &'static Mutex<Option<String>> {
    CLIENT_ID.get_or_init(|| Mutex::new(None))
}

fn token_cache() -> &'static Mutex<HashMap<String, CachedToken>> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 设置进程内的 client_id；传 `None` 表示清空（用户在设置里删掉了）。
pub fn set_client_id(id: Option<String>) {
    let normalized = id.map(|value| value.trim().to_string());
    let normalized = normalized.filter(|value| !value.is_empty());
    if let Ok(mut guard) = client_id_cell().lock() {
        *guard = normalized;
    }
}

/// 读取进程内的 client_id。
pub fn client_id() -> Result<String, OAuthError> {
    client_id_cell()
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .ok_or(OAuthError::MissingClientId)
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
pub fn start_device_code() -> Result<DeviceCodeInfo, OAuthError> {
    let client_id = client_id()?;
    let body = post_form(
        &format!("{}/devicecode", AUTHORITY),
        &[("client_id", client_id.as_str()), ("scope", SCOPE)],
    )?;
    parse_device_code_response(&body)
}

/// 轮询一次授权结果。前端按 `interval` 秒重复调用，直到拿到 `Success` 或报错。
pub fn poll_device_code(device_code: &str) -> Result<DeviceCodePoll, OAuthError> {
    let client_id = client_id()?;
    let body = post_form(
        &format!("{}/token", AUTHORITY),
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
pub fn refresh_access_token(refresh_token: &str) -> Result<TokenSet, OAuthError> {
    let client_id = client_id()?;
    let body = post_form(
        &format!("{}/token", AUTHORITY),
        &[
            ("client_id", client_id.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("scope", SCOPE),
        ],
    )?;
    match parse_token_response(&body)? {
        DeviceCodePoll::Success {
            refresh_token,
            access_token,
            expires_in,
            ..
        } => Ok(TokenSet {
            access_token,
            refresh_token: Some(refresh_token),
            expires_in,
        }),
        _ => Err(OAuthError::Auth("刷新 token 时未拿到访问凭据".into())),
    }
}

/// 取某个账户可用的 access token：命中缓存直接用，否则用 refresh token 刷新。
pub fn access_token_for(account_id: &str, refresh_token: &str) -> Result<String, OAuthError> {
    if let Some(token) = cached_access_token(account_id) {
        return Ok(token);
    }
    if refresh_token.trim().is_empty() {
        return Err(OAuthError::Denied("缺少 refresh token".into()));
    }
    let set = refresh_access_token(refresh_token)?;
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

fn parse_device_code_response(body: &str) -> Result<DeviceCodeInfo, OAuthError> {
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
            .unwrap_or_else(|_| "https://microsoft.com/devicelogin".to_string()),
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
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| OAuthError::Auth(format!("解析授权响应失败: {}", e)))?;

    if let Some(error) = value.get("error").and_then(|v| v.as_str()) {
        let description = value
            .get("error_description")
            .and_then(|v| v.as_str())
            .unwrap_or(error);
        return match error {
            "authorization_pending" => Ok(DeviceCodePoll::Pending),
            "slow_down" => Ok(DeviceCodePoll::SlowDown),
            "expired_token" | "code_expired" => Err(OAuthError::Denied(description.to_string())),
            "authorization_declined" | "access_denied" => {
                Err(OAuthError::Denied(description.to_string()))
            }
            _ => Err(OAuthError::Auth(description.to_string())),
        };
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
        let info = parse_device_code_response(body).expect("应能解析");
        assert_eq!(info.user_code, "ABCD-1234");
        assert_eq!(info.device_code, "long-device-code");
        assert_eq!(info.interval, 5);
        assert_eq!(info.message.as_deref(), Some("请打开网页输入代码"));
    }

    #[test]
    fn device_code_error_is_reported() {
        let body = r#"{"error":"invalid_client","error_description":"应用不存在"}"#;
        let err = parse_device_code_response(body).expect_err("应报错");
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
    fn missing_client_id_is_reported() {
        set_client_id(None);
        let err = client_id().expect_err("未配置时应报错");
        assert!(matches!(err, OAuthError::MissingClientId));
        set_client_id(Some("   ".into()));
        assert!(client_id().is_err(), "空白字符串等同于未配置");
        set_client_id(Some("abc".into()));
        assert_eq!(client_id().expect("已配置"), "abc");
        set_client_id(None);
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
}