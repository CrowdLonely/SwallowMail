//! POP3 同步：把服务器邮箱里「本地没见过」的邮件落成 `MailMessage`。
//!
//! 与 IMAP 的三点差别决定了这里必须独立成模块：
//! 1. 没有 UID，去重键是 UIDL 字符串，本地自增 `uid` 只用于本地排序与定位；
//! 2. 没有已读/星标标志位，同步下来的邮件一律按未读落库，已读状态只存在本机；
//! 3. `TOP` 可以只取头部，但本项目统一走 `RETR` 取全文，因为正文与附件要在打开邮件时
//!    立即可用，否则「点开一封 POP3 邮件」会再触发一次网络请求。

use std::collections::HashSet;

use chrono::DateTime;
use mail_parser::MimeHeaders;

use crate::mail::imap::sync::extract_body;
use crate::mail::model::{MailAddress, MailMessage};
use crate::mail::pop3::client::Pop3Connection;
use crate::mail::pop3::Pop3Error;

/// 一封 POP3 邮件连同它的 UIDL。
///
/// UIDL 必须一起返回：调用方要靠它写进 `pop3_messages` 表，下次同步据此跳过已收过的邮件。
pub struct Pop3Message {
    pub uidl: String,
    pub message: MailMessage,
}

/// 一次 POP3 同步的结果。
pub struct Pop3Page {
    pub messages: Vec<Pop3Message>,
    /// 服务器上还有本次未取完的邮件，前端据此展示「继续收取」。
    pub has_more: bool,
}

/// 收取本地未见过的邮件。
///
/// - `seen_uidls`：本地已记录过的 UIDL 集合，命中的邮件直接跳过；
/// - `next_uid`：本地 UID 的分配起点，逐封递增；
/// - `page_size`：本次最多取多少封，避免一次拉取几百封大附件。
///
/// 单封 `RETR` 失败直接返回错误：这基本只有网络中断或服务器限流两种原因，
/// 继续拉下一封只会重复失败。单封**解析**失败则跳过并继续，
/// 那属于邮件内容畸形，不该拖垮整批同步。
pub fn fetch_new_messages(
    conn: &mut Pop3Connection,
    account_id: &str,
    folder: &str,
    seen_uidls: &HashSet<String>,
    next_uid: u32,
    page_size: usize,
) -> Result<Pop3Page, Pop3Error> {
    conn.stat()?;
    let listing = conn.uidl()?;

    let mut candidates: Vec<(u32, String)> = listing
        .into_iter()
        .filter(|(_, uidl)| !seen_uidls.contains(uidl))
        .collect();
    let has_more = candidates.len() > page_size;
    candidates.truncate(page_size);

    let mut messages: Vec<Pop3Message> = Vec::with_capacity(candidates.len());
    let mut uid = next_uid;
    for (sequence, uidl) in candidates {
        let raw = conn.retr(sequence)?;
        match parse_raw_message(&raw, account_id, folder, uid) {
            Some(message) => {
                messages.push(Pop3Message {
                    uidl,
                    message,
                });
                uid = uid.saturating_add(1);
            }
            None => log::warn!("POP3 邮件解析失败，本次跳过: 序号 {}", sequence),
        }
    }

    Ok(Pop3Page { messages, has_more })
}

/// 由原始报文构造本地邮件记录。解析失败返回 `None`。
pub fn parse_raw_message(
    raw: &[u8],
    account_id: &str,
    folder: &str,
    uid: u32,
) -> Option<MailMessage> {
    let parsed = mail_parser::MessageParser::default().parse(raw)?;
    let body = extract_body(&parsed);

    Some(MailMessage {
        id: uuid::Uuid::new_v4().to_string(),
        account_id: account_id.to_string(),
        folder: folder.to_string(),
        uid,
        subject: parsed.subject().unwrap_or_default().to_string(),
        from: to_mail_addresses(parsed.from()),
        to: to_mail_addresses(parsed.to()),
        cc: to_mail_addresses(parsed.cc()),
        // 与 IMAP 一致：投递时服务器剥掉了 Bcc 头，收下来的邮件不可能带密送地址
        bcc: Vec::new(),
        date: parsed
            .date()
            .and_then(|date| DateTime::from_timestamp(date.to_timestamp(), 0)),
        flags: Vec::new(),
        // POP3 没有标志位，一律按未读落库；本地已读状态只改本机记录
        is_read: false,
        is_flagged: false,
        has_attachments: body.has_attachments,
        preview: body.preview,
        body_text: body.body_text,
        body_html: body.body_html,
        attachments: body.attachments,
        snoozed_until: None,
        labels: Vec::new(),
        // POP3 拿到的是完整报文，退订头在这里就能一起落库，不必等取正文
        list_unsubscribe: body.list_unsubscribe,
        list_unsubscribe_post: body.list_unsubscribe_post,
        // 邀请同样来自完整报文，与 IMAP 走同一个抽取函数
        calendar_invite: body.calendar_invite,
        calendar_reply: String::new(),
    })
}

/// 按 UIDL 取回整封邮件原文。
///
/// `RETR` 只认会话内序号，而本地记录的是 UIDL；POP3 的序号在会话内稳定，
/// 所以先拉一次 UIDL 列表把 UIDL 换回序号。邮件已被别的客户端从服务器删掉时返回 `None`，
/// 由调用方给出「附件已不存在」的提示，而不是把协议错误抛给用户。
pub fn retr_by_uidl(
    conn: &mut Pop3Connection,
    uidl: &str,
) -> Result<Option<Vec<u8>>, Pop3Error> {
    let listing = conn.uidl()?;
    let sequence = listing
        .iter()
        .find(|(_, candidate)| candidate == uidl)
        .map(|(sequence, _)| *sequence);
    match sequence {
        Some(sequence) => conn.retr(sequence).map(Some),
        None => Ok(None),
    }
}

/// 在原始报文里按文件名查找附件内容。
///
/// 与 IMAP 侧 `find_attachment` 同名同义：附件正文不落库（只存元数据），
/// 下载时必须回到服务器取原文，所以两条链路各自实现一次取字节的入口。
pub fn find_attachment_data(raw: &[u8], filename: &str) -> Result<Vec<u8>, Pop3Error> {
    let parsed = mail_parser::MessageParser::default()
        .parse(raw)
        .ok_or_else(|| Pop3Error::ProtocolError("邮件原文解析失败".to_string()))?;
    parsed
        .attachments()
        .find(|attachment| attachment.attachment_name().unwrap_or("unnamed") == filename)
        .map(|attachment| attachment.contents().to_vec())
        .ok_or_else(|| Pop3Error::ProtocolError(format!("未找到附件: {}", filename)))
}

/// 把 mail-parser 的地址结构转成本地模型。
///
/// 需要同时处理 `List` 与 `Group` 两种形态：群组地址（`Group: a@x, b@y;`）若只认 `List`，
/// 整组收件人会全部丢失。
fn to_mail_addresses(address: Option<&mail_parser::Address<'_>>) -> Vec<MailAddress> {
    match address {
        Some(mail_parser::Address::List(list)) => list.iter().map(to_mail_address).collect(),
        Some(mail_parser::Address::Group(groups)) => groups
            .iter()
            .flat_map(|group| group.addresses.iter())
            .map(to_mail_address)
            .collect(),
        None => Vec::new(),
    }
}

fn to_mail_address(addr: &mail_parser::Addr<'_>) -> MailAddress {
    MailAddress {
        name: addr.name.as_ref().map(|name| name.to_string()),
        address: addr
            .address
            .as_ref()
            .map(|address| address.to_string())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN_MESSAGE: &str = concat!(
        "From: =?UTF-8?B?5byg5LiJ?= <zhangsan@example.com>\r\n",
        "To: lisi@example.com\r\n",
        "Cc: wangwu@example.com\r\n",
        "Subject: 测试主题\r\n",
        "Date: Mon, 1 Dec 2025 10:00:00 +0800\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "这是一段正文内容。\r\n",
    );

    const MULTIPART_MESSAGE: &str = concat!(
        "From: sender@example.com\r\n",
        "To: receiver@example.com\r\n",
        "Subject: 带附件\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"BOUND\"\r\n",
        "\r\n",
        "--BOUND\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "正文\r\n",
        "--BOUND\r\n",
        "Content-Type: text/plain; name=\"note.txt\"\r\n",
        "Content-Disposition: attachment; filename=\"note.txt\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "aGVsbG8=\r\n",
        "--BOUND--\r\n",
    );

    #[test]
    fn parse_raw_message_reads_envelope_and_body() {
        let message = parse_raw_message(PLAIN_MESSAGE.as_bytes(), "acc-1", "INBOX", 7).unwrap();

        assert_eq!(message.uid, 7);
        assert_eq!(message.folder, "INBOX");
        assert_eq!(message.subject, "测试主题", "RFC 2047 编码的主题必须解码");
        assert_eq!(message.from.len(), 1);
        assert_eq!(message.from[0].address, "zhangsan@example.com");
        assert_eq!(message.from[0].name.as_deref(), Some("张三"));
        assert_eq!(message.to[0].address, "lisi@example.com");
        assert_eq!(message.cc[0].address, "wangwu@example.com");
        assert_eq!(
            message.date,
            DateTime::from_timestamp(1_764_554_400, 0),
            "+0800 时区必须换算成 UTC，不能直接丢掉偏移"
        );
        assert_eq!(message.body_text.as_deref(), Some("这是一段正文内容。\r\n"));
        assert!(!message.preview.is_empty());
        assert!(!message.has_attachments);
        assert!(
            !message.is_read && !message.is_flagged,
            "POP3 没有标志位，同步下来的邮件必须按未读落库"
        );
    }

    #[test]
    fn parse_raw_message_detects_attachments() {
        let message =
            parse_raw_message(MULTIPART_MESSAGE.as_bytes(), "acc-1", "INBOX", 8).unwrap();

        assert!(message.has_attachments);
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].filename, "note.txt");
        assert_eq!(message.attachments[0].content_type, "text/plain");
    }

    #[test]
    fn parse_raw_message_tolerates_missing_headers() {
        let raw = b"Content-Type: text/plain\r\n\r\nno headers here\r\n";
        let message = parse_raw_message(raw, "acc-1", "INBOX", 9).unwrap();

        assert_eq!(message.subject, "", "缺 Subject 时用空串，不能让前端显示 undefined");
        assert!(message.from.is_empty());
        assert!(message.date.is_none());
    }

    #[test]
    fn parse_raw_message_returns_none_for_garbage() {
        assert!(
            parse_raw_message(b"", "acc-1", "INBOX", 10).is_none(),
            "空报文无法解析时必须返回 None，由调用方跳过而不是插入空邮件"
        );
    }
}