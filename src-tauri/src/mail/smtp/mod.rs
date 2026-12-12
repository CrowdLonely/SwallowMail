use crate::mail::model::{AuthType, MailAccount};
use crate::mail::model::MailAddress;
use crate::mail::oauth;
use lettre::message::Message;
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::{message::header::ContentType, SmtpTransport, Transport};

pub struct FileAttachment {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum SmtpError {
    #[error("构建邮件失败: {0}")]
    BuildFailed(String),
    #[error("发送失败: {0}")]
    SendFailed(String),
}

/// SMTP 的安全模式。
///
/// 465 与 587 语义不同：465 是「连上即握手」的隐式 TLS，587 是「先明文再升级」的 STARTTLS。
/// 旧实现只看 `use_ssl` 一律走隐式 TLS，用 587 的服务器（Outlook、部分自建服务器）必然握手失败。
#[derive(Debug, PartialEq, Eq)]
pub enum SmtpSecurityMode {
    /// 明文连接（自建服务器且明确关闭加密）
    Plain,
    /// STARTTLS 升级
    StartTls,
    /// 隐式 TLS
    ImplicitTls,
}

/// 按端口与加密开关决定安全模式。
pub fn smtp_security_mode(use_ssl: bool, port: u16) -> SmtpSecurityMode {
    if !use_ssl {
        SmtpSecurityMode::Plain
    } else if port == 587 {
        SmtpSecurityMode::StartTls
    } else {
        SmtpSecurityMode::ImplicitTls
    }
}

pub fn create_transport(account: &MailAccount) -> Result<SmtpTransport, SmtpError> {
    let builder = match smtp_security_mode(account.use_ssl, account.smtp_port) {
        SmtpSecurityMode::Plain => SmtpTransport::builder_dangerous(&account.smtp_host),
        SmtpSecurityMode::StartTls => SmtpTransport::starttls_relay(&account.smtp_host)
            .map_err(|e| SmtpError::BuildFailed(e.to_string()))?,
        SmtpSecurityMode::ImplicitTls => SmtpTransport::relay(&account.smtp_host)
            .map_err(|e| SmtpError::BuildFailed(e.to_string()))?,
    };

    // 微软与 Google 只接受 XOAUTH2：凭据是短期 access token，用户名是登录身份。
    let (credentials, mechanisms) = match account.auth_type {
        AuthType::OAuth2 => {
            let provider = oauth::provider_for_account_type(account.account_type)
                .ok_or_else(|| SmtpError::BuildFailed("该账户类型不支持 OAuth2".into()))?;
            let access_token = oauth::access_token_for(
                provider,
                &account.id,
                account.refresh_token.as_deref().unwrap_or(""),
            )
            .map_err(|e| SmtpError::BuildFailed(e.to_string()))?;
            (
                Credentials::new(account.username.clone(), access_token),
                vec![Mechanism::Xoauth2],
            )
        }
        AuthType::Password => (
            Credentials::new(account.username.clone(), account.password.clone()),
            vec![Mechanism::Plain, Mechanism::Login],
        ),
    };

    let transport = builder
        .port(account.smtp_port)
        .credentials(credentials)
        .authentication(mechanisms)
        .build();
    Ok(transport)
}

pub struct ComposeMail {
    pub from: MailAddress,
    pub to: Vec<MailAddress>,
    pub cc: Vec<MailAddress>,
    pub bcc: Vec<MailAddress>,
    pub subject: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub attachments: Vec<FileAttachment>,
}

/// 构建完整的 MIME 报文。
///
/// 发送与「追加到已发送文件夹」共用同一份字节：旧实现只在 SMTP 里拼报文，
/// 服务器上的已发送副本只能靠服务器自己记录，客户端 APPEND 时无法复用。
fn build_message(compose: &ComposeMail) -> Result<Message, SmtpError> {
    let from_addr = format_address(&compose.from);
    let to_addrs: Vec<String> = compose.to.iter().map(format_address).collect();
    let cc_addrs: Vec<String> = compose.cc.iter().map(format_address).collect();
    let bcc_addrs: Vec<String> = compose.bcc.iter().map(format_address).collect();

    let mut builder = Message::builder()
        .from(
            from_addr
                .parse::<lettre::message::Mailbox>()
                .map_err(|e| SmtpError::BuildFailed(e.to_string()))?,
        )
        .subject(&compose.subject);

    for addr in &to_addrs {
        builder = builder.to(addr
            .parse::<lettre::message::Mailbox>()
            .map_err(|e| SmtpError::BuildFailed(e.to_string()))?);
    }
    for addr in &cc_addrs {
        builder = builder.cc(addr
            .parse::<lettre::message::Mailbox>()
            .map_err(|e| SmtpError::BuildFailed(e.to_string()))?);
    }
    for addr in &bcc_addrs {
        builder = builder.bcc(addr
            .parse::<lettre::message::Mailbox>()
            .map_err(|e| SmtpError::BuildFailed(e.to_string()))?);
    }

    let has_attachments = !compose.attachments.is_empty();

    let message = if has_attachments {
        let mut multipart = lettre::message::MultiPart::mixed().build();

        if let Some(html) = &compose.body_html {
            multipart = multipart.multipart(
                lettre::message::MultiPart::alternative()
                    .build()
                    .singlepart(
                        lettre::message::SinglePart::builder()
                            .header(ContentType::TEXT_PLAIN)
                            .body(compose.body_text.clone()),
                    )
                    .singlepart(
                        lettre::message::SinglePart::builder()
                            .header(ContentType::TEXT_HTML)
                            .body(html.clone()),
                    ),
            );
        } else {
            multipart = multipart.singlepart(
                lettre::message::SinglePart::builder()
                    .header(ContentType::TEXT_PLAIN)
                    .body(compose.body_text.clone()),
            );
        }

        for att in &compose.attachments {
            let content_type: ContentType = att
                .content_type
                .parse()
                .unwrap_or_else(|_| ContentType::parse("application/octet-stream").unwrap());
            multipart = multipart.singlepart(
                lettre::message::SinglePart::builder()
                    .header(content_type)
                    .header(lettre::message::header::ContentDisposition::attachment(
                        &att.filename,
                    ))
                    .body(att.data.clone()),
            );
        }

        builder.multipart(multipart)
    } else if let Some(html) = &compose.body_html {
        builder.multipart(
            lettre::message::MultiPart::alternative()
                .build()
                .singlepart(
                    lettre::message::SinglePart::builder()
                        .header(ContentType::TEXT_PLAIN)
                        .body(compose.body_text.clone()),
                )
                .singlepart(
                    lettre::message::SinglePart::builder()
                        .header(ContentType::TEXT_HTML)
                        .body(html.clone()),
                ),
        )
    } else {
        builder.body(compose.body_text.clone())
    }
    .map_err(|e| SmtpError::BuildFailed(e.to_string()))?;

    Ok(message)
}

/// 发送邮件，返回实际发出的 RFC 5322 原始报文。
///
/// 返回原始字节是为了让命令层能把同一份内容 APPEND 到服务器的已发送文件夹，
/// 保证「本地看到的已发送」与「对方收到的」完全一致。
pub fn send_mail(account: &MailAccount, compose: &ComposeMail) -> Result<Vec<u8>, SmtpError> {
    let message = build_message(compose)?;
    let raw = message.formatted();
    let transport = create_transport(account)?;
    transport
        .send(&message)
        .map_err(|e| SmtpError::SendFailed(e.to_string()))?;

    Ok(raw)
}

fn format_address(addr: &MailAddress) -> String {
    match &addr.name {
        Some(name) if !name.trim().is_empty() => format!("{} <{}>", name, addr.address),
        _ => addr.address.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(name: Option<&str>, address: &str) -> MailAddress {
        MailAddress {
            name: name.map(|value| value.to_string()),
            address: address.to_string(),
        }
    }

    #[test]
    fn formats_address_with_display_name() {
        assert_eq!(
            format_address(&address(Some("张三"), "zhangsan@example.com")),
            "张三 <zhangsan@example.com>"
        );
    }

    #[test]
    fn formats_bare_address_without_display_name() {
        assert_eq!(
            format_address(&address(None, "a@example.com")),
            "a@example.com"
        );
        // 空白显示名不应产出 " <a@example.com>"
        assert_eq!(
            format_address(&address(Some("   "), "a@example.com")),
            "a@example.com"
        );
    }

    #[test]
    fn formats_non_ascii_display_name_unchanged() {
        let formatted = format_address(&address(Some("Ünïcode 测试"), "u@example.com"));
        assert!(formatted.starts_with("Ünïcode 测试 <"));
    }

    #[test]
    fn picks_implicit_tls_for_465() {
        // 465 是隐式 TLS：旧实现与 587 混用同一模式，导致 587 服务器握手失败
        assert_eq!(smtp_security_mode(true, 465), SmtpSecurityMode::ImplicitTls);
    }

    #[test]
    fn picks_starttls_for_587() {
        assert_eq!(smtp_security_mode(true, 587), SmtpSecurityMode::StartTls);
    }

    #[test]
    fn picks_plain_when_encryption_disabled() {
        assert_eq!(smtp_security_mode(false, 587), SmtpSecurityMode::Plain);
        assert_eq!(smtp_security_mode(false, 465), SmtpSecurityMode::Plain);
    }

    fn compose() -> ComposeMail {
        ComposeMail {
            from: address(Some("张三"), "zhangsan@example.com"),
            to: vec![address(None, "a@example.com")],
            cc: vec![address(None, "c@example.com")],
            bcc: vec![address(None, "b@example.com")],
            subject: "测试主题".to_string(),
            body_text: "正文内容".to_string(),
            body_html: Some("<p>正文内容</p>".to_string()),
            attachments: vec![],
        }
    }

    #[test]
    fn builds_message_with_recipients() {
        let message = build_message(&compose()).expect("构建报文");
        let raw = message.formatted();
        let text = String::from_utf8(raw).expect("报文应为 UTF-8");
        assert!(text.contains("To: a@example.com"), "报文应包含收件人");
        assert!(text.contains("Cc: c@example.com"), "报文应包含抄送");
        // 密送地址只能出现在 SMTP 信封里：lettre 默认在设置信封后剥掉 Bcc 头，
        // 报文字节里查 Bcc 一定是空的，必须查 envelope 才算验证到投递对象
        assert!(
            !text.contains("Bcc:"),
            "报文头里不应残留 Bcc，否则收件人能互相看到密送对象"
        );
        assert!(
            message
                .envelope()
                .to()
                .iter()
                .any(|a| a.to_string() == "b@example.com"),
            "信封必须包含密送地址，否则服务器不会投递给密送人"
        );
        assert!(text.contains("multipart/alternative"), "同时有 HTML 时应为多段报文");
    }

    #[test]
    fn builds_message_fails_without_recipients() {
        let mut compose = compose();
        compose.to.clear();
        compose.cc.clear();
        compose.bcc.clear();
        assert!(
            build_message(&compose).is_err(),
            "没有收件人时 lettre 应报错，不能静默构建"
        );
    }
}