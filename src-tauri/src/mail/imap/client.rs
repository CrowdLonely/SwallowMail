use crate::mail::imap::ImapError;
use crate::mail::model::{AuthType, MailAccount};
use crate::mail::oauth;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use imap::Session;

/// imap 3.x 的连接类型统一为 `Box<dyn ImapConnection>`，
/// 因此隐式 TLS / STARTTLS 走同一种 `Session` 类型，调用方无需区分。
pub type TlsSession = Session<imap::Connection>;

/// RFC 2971 的 `ID` 命令。
///
/// 网易（163 / 126）要求客户端登录后先发 `ID`，否则后续 `LIST` / `SELECT`
/// 一律返回 `Unsafe Login`，表现为「只有 QQ 能加，163 / 126 一定失败」。
/// 不支持该扩展的服务器会回 `BAD`，这里只尽力而为，失败不影响登录结果。
const CLIENT_ID_COMMAND: &str =
    "ID (\"name\" \"SwallowMail\" \"version\" \"0.1.0\" \"vendor\" \"SwallowMail\")";

/// 登录后向服务器声明客户端身份，让要求 `ID` 的服务器放行后续命令。
fn announce_client_id(session: &mut TlsSession) {
    let _ = session.run_command_and_check_ok(CLIENT_ID_COMMAND);
}

/// 该端口是否使用 STARTTLS 而不是「连上即握手」的隐式 TLS。
///
/// 993 是隐式 TLS，143 是明文端口再升级。旧实现一律走隐式 TLS，
/// 所以任何使用 143 的自定义账户都连不上。
pub fn uses_starttls(port: u16) -> bool {
    port == 143
}

/// OAuth2 的 IMAP 认证器：imap 3.x 只要求把 `AUTHENTICATE XOAUTH2` 的响应串吐出来。
struct XOAuth2Authenticator {
    user: String,
    access_token: String,
}

impl imap::Authenticator for XOAuth2Authenticator {
    type Response = String;

    fn process(&self, _challenge: &[u8]) -> Self::Response {
        oauth::xoauth2_response(&self.user, &self.access_token)
    }
}

pub fn connect(account: &MailAccount) -> Result<TlsSession, ImapError> {
    // 993 是连上即握手的隐式 TLS，143 需要先明文再 STARTTLS 升级
    let mode = if uses_starttls(account.imap_port) {
        imap::ConnectionMode::StartTls
    } else {
        imap::ConnectionMode::Tls
    };

    let client = imap::ClientBuilder::new(account.imap_host.as_str(), account.imap_port)
        .mode(mode)
        .connect()
        .map_err(|e| ImapError::ConnectionFailed(e.to_string()))?;

    let mut session = match account.auth_type {
        AuthType::OAuth2 => {
            let refresh_token = account.refresh_token.as_deref().unwrap_or("");
            let provider = oauth::provider_for_account_type(account.account_type)
                .ok_or_else(|| ImapError::AuthFailed("该账户类型不支持 OAuth2".into()))?;
            let access_token = oauth::access_token_for(provider, &account.id, refresh_token)
                .map_err(|e| ImapError::AuthFailed(e.to_string()))?;
            let authenticator = XOAuth2Authenticator {
                user: account.username.clone(),
                access_token,
            };
            client.authenticate("XOAUTH2", &authenticator).map_err(|(e, _)| {
                // 失败时丢掉缓存的 access token，下次连接强制重新刷新，
                // 避免一个刚失效的 token 让用户反复认证失败。
                oauth::invalidate_access_token(&account.id);
                ImapError::AuthFailed(e.to_string())
            })?
        }
        AuthType::Password => client
            .login(account.username.as_str(), account.password.as_str())
            .map_err(|e| ImapError::AuthFailed(e.0.to_string()))?,
    };

    announce_client_id(&mut session);

    Ok(session)
}

/// 解码 IMAP 的 Modified UTF-7（RFC 3501 §5.1.3）文件夹名。
///
/// 旧实现有三处错误，导致中文/日文文件夹名基本无法还原：
/// 1. 把标准 base64 的 `+` 换成 `/`（`+` 本来就是合法字符，不该替换）；
/// 2. 把 `,` 换成 `=`（`,` 实际代表 `/`，`=` 是填充符）；
/// 3. 忽略了 Modified UTF-7 会省略末尾 `=` 填充，标准解码器因此直接报错并回退原文。
pub fn decode_modified_utf7(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '&' {
            out.push(ch);
            continue;
        }

        // '&' 之后到 '-' 之间是一段 UTF-16BE 的 base64；"&-" 表示字面量 '&'。
        let mut segment = String::new();
        let mut terminated = false;
        while let Some(&next) = chars.peek() {
            chars.next();
            if next == '-' {
                terminated = true;
                break;
            }
            segment.push(next);
        }

        if segment.is_empty() {
            // "&-" 或输入以 '&' 结尾：都按字面量 '&' 处理
            out.push('&');
            continue;
        }

        if !terminated {
            // 缺少结束符，按原样保留，避免吞掉后续内容
            out.push('&');
            out.push_str(&segment);
            continue;
        }

        match decode_utf16be_segment(&segment) {
            Some(decoded) => out.push_str(&decoded),
            None => {
                out.push('&');
                out.push_str(&segment);
                out.push('-');
            }
        }
    }

    out
}

/// 解码一段 Modified UTF-7 的 base64 数据为 UTF-8 字符串。
fn decode_utf16be_segment(segment: &str) -> Option<String> {
    let mut standard: String = segment
        .chars()
        .map(|c| if c == ',' { '/' } else { c })
        .collect();

    // Modified UTF-7 省略了 '=' 填充，这里补回来再交给标准 base64 解码。
    while standard.len() % 4 != 0 {
        standard.push('=');
    }

    let bytes = BASE64.decode(standard.as_bytes()).ok()?;
    if bytes.len() % 2 != 0 {
        return None;
    }

    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();

    String::from_utf16(&units).ok()
}

pub fn fetch_folder_list(
    session: &mut TlsSession,
) -> Result<Vec<(String, String, String, Vec<String>)>, ImapError> {
    let mailboxes = session
        .list(Some(""), Some("*"))
        .map_err(|e| ImapError::ProtocolError(e.to_string()))?;

    let mut folders = Vec::new();
    for mb in mailboxes.iter() {
        let raw_name = mb.name().to_string();
        let decoded_name = decode_modified_utf7(&raw_name);
        let delimiter = mb.delimiter().unwrap_or("/").to_string();
        let attributes: Vec<String> = mb
            .attributes()
            .iter()
            .map(|a| match a {
                // imap 3.x 不再从 `imap::types` 转出 NameAttribute，直接引用 imap-proto 的类型；
                // 自定义属性由 `Custom` 更名为 `Extension`
                imap_proto::types::NameAttribute::NoInferiors => "\\Noinferiors".to_string(),
                imap_proto::types::NameAttribute::NoSelect => "\\Noselect".to_string(),
                imap_proto::types::NameAttribute::Marked => "\\Marked".to_string(),
                imap_proto::types::NameAttribute::Unmarked => "\\Unmarked".to_string(),
                // RFC 6154 的 SPECIAL-USE 属性在 0.16 里升级为独立变体，
                // 必须还原成 `\Xxx` 形式，否则 detect_special_use 认不出来
                imap_proto::types::NameAttribute::All => "\\All".to_string(),
                imap_proto::types::NameAttribute::Archive => "\\Archive".to_string(),
                imap_proto::types::NameAttribute::Drafts => "\\Drafts".to_string(),
                imap_proto::types::NameAttribute::Flagged => "\\Flagged".to_string(),
                imap_proto::types::NameAttribute::Junk => "\\Junk".to_string(),
                imap_proto::types::NameAttribute::Sent => "\\Sent".to_string(),
                imap_proto::types::NameAttribute::Trash => "\\Trash".to_string(),
                imap_proto::types::NameAttribute::Extension(s) => s.to_string(),
                // 枚举标了 non_exhaustive，为将来新增的属性留出口
                _ => String::new(),
            })
            .filter(|a| !a.is_empty())
            .collect();
        folders.push((raw_name, decoded_name, delimiter, attributes));
    }
    Ok(folders)
}

/// 拉取服务器上「已订阅」的文件夹原始名（RFC 3501 的 `LSUB`）。
///
/// 返回 `None` 表示服务器不支持或查询失败：此时调用方必须按「全部订阅」处理，
/// 否则一次失败的 `LSUB` 就会让侧边栏所有文件夹消失。
pub fn fetch_subscribed_folders(
    session: &mut TlsSession,
) -> Result<Option<std::collections::HashSet<String>>, ImapError> {
    let mailboxes = match session.lsub(Some(""), Some("*")) {
        Ok(list) => list,
        Err(_) => return Ok(None),
    };
    if mailboxes.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        mailboxes.iter().map(|mb| mb.name().to_string()).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::decode_modified_utf7;

    #[test]
    fn keeps_plain_ascii_untouched() {
        assert_eq!(decode_modified_utf7("INBOX"), "INBOX");
        assert_eq!(decode_modified_utf7("Sent Messages"), "Sent Messages");
        assert_eq!(decode_modified_utf7(""), "");
    }

    #[test]
    fn decodes_literal_ampersand() {
        assert_eq!(decode_modified_utf7("Tom &- Jerry"), "Tom & Jerry");
        assert_eq!(decode_modified_utf7("&-"), "&");
    }

    #[test]
    fn decodes_chinese_folder_name() {
        // "&ZeVnLIqe-" 是 IMAP 服务器上的「日本語」
        assert_eq!(decode_modified_utf7("&ZeVnLIqe-"), "日本語");
    }

    #[test]
    fn decodes_mixed_path_with_comma_and_padding_omitted() {
        // RFC 3501 的经典示例：~peter/mail/&U,BTFw-/&ZeVnLIqe-
        assert_eq!(
            decode_modified_utf7("~peter/mail/&U,BTFw-/&ZeVnLIqe-"),
            "~peter/mail/台北/日本語"
        );
    }

    #[test]
    fn decodes_qq_style_chinese_folder() {
        // "已发送" 的 Modified UTF-7 编码（无填充）
        let encoded = "&XfJT0ZAB-";
        assert_eq!(decode_modified_utf7(encoded), "已发送");
    }

    #[test]
    fn keeps_malformed_input_unchanged() {
        assert_eq!(
            decode_modified_utf7("&abc"),
            "&abc",
            "缺少结束符应按原文保留"
        );
        assert_eq!(
            decode_modified_utf7("&!!-"),
            "&!!-",
            "非法 base64 应按原文保留"
        );
        assert_eq!(decode_modified_utf7("&Ze-"), "&Ze-", "奇数字节应按原文保留");
    }

    #[test]
    fn client_id_command_is_well_formed() {
        // 网易服务器靠这条命令放行后续操作，格式错误会直接被拒
        let cmd = super::CLIENT_ID_COMMAND;
        assert!(cmd.starts_with("ID ("), "必须以 ID ( 开头: {cmd}");
        assert!(cmd.ends_with(')'), "括号必须闭合: {cmd}");
        assert_eq!(cmd.matches('"').count() % 2, 0, "引号必须成对: {cmd}");

        // 去掉前缀与结尾括号后按引号切分，键值必须成对出现
        let inner = &cmd[4..cmd.len() - 1];
        let parts: Vec<&str> = inner
            .split('"')
            .filter(|s| !s.trim().is_empty())
            .collect();
        assert_eq!(parts.len() % 2, 0, "ID 命令的键值必须成对: {cmd}");
    }

    #[test]
    fn selects_starttls_only_for_port_143() {
        assert!(super::uses_starttls(143), "143 需要 STARTTLS 升级");
        assert!(!super::uses_starttls(993), "993 是隐式 TLS");
        assert!(!super::uses_starttls(0), "未知端口按隐式 TLS 处理");
    }

    #[test]
    fn parses_netease_id_response_without_tag_desync() {
        // 网易 163/126 对 ID 命令的真实响应。修复前这一行解析失败，
        // imap 的 read_response_onto 直接按 BYE 返回错误，后面那行带 tag 的完成响应
        // 留在 socket 里没人读；下一条命令读到它时 tag 已递增，触发
        // `assert_eq!(tag, match_tag)` panic（left: "a2" right: "a3"）。
        let untagged = b"* ID (\"name\" \"Coremail\" \"version\" \"XT5.0\")\r\n";
        let parsed = imap_proto::parser::parse_response(untagged);
        assert!(
            matches!(parsed, Ok((_, imap_proto::Response::Id(_)))),
            "ID 响应必须被识别为 ID 而不是解析失败: {parsed:?}"
        );

        // 紧接着的完成响应必须仍能被正确归属到同一条命令，tag 才不会错位
        let tagged = b"a2 OK ID completed\r\n";
        let parsed = imap_proto::parser::parse_response(tagged);
        match parsed {
            Ok((_, imap_proto::Response::Done { tag, .. })) => {
                assert_eq!(tag.as_bytes(), b"a2")
            }
            other => panic!("ID 命令的完成响应解析异常: {other:?}"),
        }
    }

    #[test]
    fn still_parses_known_untagged_response() {
        let line = b"* 12 EXISTS\r\n";
        let parsed = imap_proto::parser::parse_response(line);
        assert!(
            matches!(
                parsed,
                Ok((
                    _,
                    imap_proto::Response::MailboxData(imap_proto::MailboxDatum::Exists(12))
                ))
            ),
            "已知 untagged 响应解析被破坏: {parsed:?}"
        );
    }
}