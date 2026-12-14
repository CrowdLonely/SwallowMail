use mail_parser::MimeHeaders;
use std::collections::HashMap;
use std::sync::OnceLock;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use chrono::{DateTime, NaiveDateTime, Utc};
use imap::types::Flag;
use regex::Regex;

use crate::mail::attachment_text;
use crate::mail::calendar::ics;
use crate::mail::imap::client::TlsSession;
use crate::mail::model::{Attachment, CalendarInvite, MailAddress, MailMessage};
use crate::mail::text::{build_preview, sanitize_html, strip_html, PREVIEW_MAX_CHARS};

/// 单页默认拉取的邮件数；「加载更早邮件」按同一页大小继续向前翻。
pub const DEFAULT_PAGE_SIZE: usize = 50;
/// 前端传入的分页大小上限，避免一次请求拖垮服务器或界面。
pub const MAX_PAGE_SIZE: usize = 200;

/// 一次同步的结果：本页邮件 + 服务器上是否还有更早的邮件。
pub struct SyncPage {
    pub messages: Vec<MailMessage>,
    pub has_more: bool,
}

fn rfc2047_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // 正则只编译一次：旧实现每解析一个主题/地址就 `Regex::new` 一次。
    RE.get_or_init(|| {
        Regex::new(r"=\?([^?]+)\?([BbQq])\?([^?]+)\?=").expect("RFC 2047 正则必须合法")
    })
}

/// 按字符集把字节解码成字符串。
///
/// 旧实现直接 `String::from_utf8_lossy`，GBK/Big5/Shift_JIS 编码的中文、日文主题会变成乱码
/// （QQ 邮箱、部分企业邮件服务器仍在用 GBK）。
fn decode_bytes_with_charset(bytes: &[u8], charset: &str) -> String {
    let label = charset.trim().trim_matches('"');
    let encoding = encoding_rs::Encoding::for_label(label.as_bytes())
        // 未知字符集：中文邮件最可能是 GB18030，先试 UTF-8，失败再按 GB18030 兜底
        .unwrap_or(encoding_rs::GB18030);
    let (decoded, _, had_errors) = encoding.decode(bytes);
    if had_errors {
        // 声明与实际编码不符时，退化为有损 UTF-8，至少不丢内容
        return String::from_utf8_lossy(bytes).into_owned();
    }
    decoded.into_owned()
}

fn decode_quoted_printable(input: &str) -> Option<Vec<u8>> {
    let mut result = Vec::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '_' {
            result.push(b' ');
        } else if ch == '=' {
            let hex: String = chars.by_ref().take(2).collect();
            match u8::from_str_radix(&hex, 16) {
                Ok(byte) if hex.len() == 2 => result.push(byte),
                _ => {
                    result.push(b'=');
                    result.extend_from_slice(hex.as_bytes());
                }
            }
        } else {
            // 非 ASCII 字符按 UTF-8 展开，旧实现 `ch as u8` 会把它们截断成单个字节
            let mut buf = [0u8; 4];
            result.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
    }
    Some(result)
}

/// 解码 RFC 2047 编码字（`=?charset?B?base64?=` / `=?charset?Q?quoted-printable?=`）。
pub fn decode_rfc2047(input: &str) -> String {
    let mut result = input.to_string();
    for caps in rfc2047_regex().captures_iter(input) {
        let charset = caps.get(1).map(|m| m.as_str()).unwrap_or("UTF-8");
        let encoding = caps.get(2).map(|m| m.as_str()).unwrap_or("B");
        let encoded_text = caps.get(3).map(|m| m.as_str()).unwrap_or("");
        let decoded = match encoding.to_uppercase().as_str() {
            "B" => BASE64.decode(encoded_text).ok(),
            "Q" => decode_quoted_printable(encoded_text),
            _ => None,
        };
        if let Some(bytes) = decoded {
            let text = decode_bytes_with_charset(&bytes, charset);
            result = result.replace(&caps[0], &text);
        }
    }
    result
}

fn decode_mime_header(raw: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(raw);
    decode_rfc2047(&lossy)
}

pub fn set_flags_seen(
    session: &mut TlsSession,
    folder: &str,
    uid: u32,
    seen: bool,
) -> Result<(), String> {
    session
        .select(folder)
        .map_err(|e| format!("选择文件夹失败: {}", e))?;

    let flag_op = if seen {
        "+FLAGS (\\Seen)"
    } else {
        "-FLAGS (\\Seen)"
    };
    let error_message = if seen {
        "设置已读标记失败"
    } else {
        "取消已读标记失败"
    };
    session
        .uid_store(format!("{}", uid), flag_op)
        .map_err(|e| format!("{}: {}", error_message, e))?;
    Ok(())
}

pub fn set_flags_flagged(
    session: &mut TlsSession,
    folder: &str,
    uid: u32,
    flagged: bool,
) -> Result<(), String> {
    session
        .select(folder)
        .map_err(|e| format!("选择文件夹失败: {}", e))?;

    let flag_op = if flagged {
        "+FLAGS (\\Flagged)"
    } else {
        "-FLAGS (\\Flagged)"
    };
    let error_message = if flagged {
        "设置星标失败"
    } else {
        "取消星标失败"
    };
    session
        .uid_store(format!("{}", uid), flag_op)
        .map_err(|e| format!("{}: {}", error_message, e))?;
    Ok(())
}

/// 把整个文件夹的邮件一次性标记为已读（右键「全部标记已读」用）。
///
/// 一次 `STORE 1:* +FLAGS (\Seen)` 完成，避免前端按 UID 逐封发命令。
pub fn mark_folder_seen(session: &mut TlsSession, folder: &str) -> Result<(), String> {
    session
        .select(folder)
        .map_err(|e| format!("选择文件夹失败: {}", e))?;

    session
        .uid_store("1:*", "+FLAGS (\\Seen)")
        .map_err(|e| format!("标记全部已读失败: {}", e))?;

    Ok(())
}

pub fn delete_message_from_server(
    session: &mut TlsSession,
    folder: &str,
    uid: u32,
) -> Result<(), String> {
    session
        .select(folder)
        .map_err(|e| format!("选择文件夹失败: {}", e))?;

    session
        .uid_store(format!("{}", uid), "+FLAGS (\\Deleted)")
        .map_err(|e| format!("标记删除失败: {}", e))?;

    session
        .expunge()
        .map_err(|e| format!("永久删除失败: {}", e))?;

    Ok(())
}

/// 把原始报文追加到指定文件夹（RFC 3501 `APPEND`）。
///
/// 发送成功后用它把邮件归档到服务器的已发送文件夹；`\Seen` 标记避免刚发出的邮件
/// 在已发送列表里还显示成未读。
pub fn append_message(session: &mut TlsSession, folder: &str, raw: &[u8]) -> Result<(), String> {
    let mut append = session.append(folder, raw);
    append
        .flags([Flag::Seen])
        .finish()
        .map(|_| ())
        .map_err(|e| format!("追加邮件到 {} 失败: {}", folder, e))
}

/// 把草稿追加到服务器草稿箱，返回服务器分配的 UID。
///
/// 与 [`append_message`] 的差别有两点：一是打上 `\Draft` 标记，草稿箱里才显示成草稿；
/// 二是把 APPEND 返回的新 UID 交给调用方，下次更新草稿时靠它删掉服务器上的旧副本。
/// 只有服务器支持 `UIDPLUS` 才会返回值，此时调用方按「服务器没给 UID」降级处理。
pub fn append_draft_message(
    session: &mut TlsSession,
    folder: &str,
    raw: &[u8],
) -> Result<Option<u32>, String> {
    let mut append = session.append(folder, raw);
    append.flags([Flag::Seen, Flag::Draft]);
    let appended = append
        .finish()
        .map_err(|e| format!("保存草稿到 {} 失败: {}", folder, e))?;
    Ok(appended.uids.and_then(|uids| {
        uids.into_iter().next().map(|member| match member {
            imap_proto::UidSetMember::Uid(uid) => uid,
            imap_proto::UidSetMember::UidRange(range) => *range.start(),
        })
    }))
}

pub fn move_message(
    session: &mut TlsSession,
    source_folder: &str,
    uid: u32,
    dest_folder: &str,
) -> Result<(), String> {
    session
        .select(source_folder)
        .map_err(|e| format!("选择源文件夹失败: {}", e))?;

    let uid_str = format!("{}", uid);
    if session.uid_copy(&uid_str, dest_folder).is_ok() {
        session
            .uid_store(&uid_str, "+FLAGS (\\Deleted)")
            .map_err(|e| format!("标记源邮件删除失败: {}", e))?;
        session
            .expunge()
            .map_err(|e| format!("永久删除失败: {}", e))?;
        return Ok(());
    }

    Err("移动邮件失败: COPY 命令不被支持".to_string())
}

/// 拉取原始邮件并解析，供「附件下载」和「正文加载」复用。
/// 拉取原始邮件、解析后交给回调，避免把借用了本地 FETCH 缓冲区的解析结果返回出去。
fn with_parsed_message<T>(
    session: &mut TlsSession,
    folder: &str,
    uid: u32,
    error_context: &str,
    f: impl FnOnce(&mail_parser::Message<'_>) -> T,
) -> Result<T, String> {
    session
        .select(folder)
        .map_err(|e| format!("选择文件夹失败: {}", e))?;

    let fetched = session
        .uid_fetch(format!("{}", uid), "BODY.PEEK[]")
        .map_err(|e| format!("{}: {}", error_context, e))?;

    let msg = fetched
        .iter()
        .next()
        .ok_or_else(|| "未找到指定UID的邮件".to_string())?;

    let raw_body = msg.body().ok_or_else(|| "邮件无正文数据".to_string())?;

    let parsed = mail_parser::MessageParser::default()
        .parse(raw_body)
        .ok_or_else(|| "解析邮件失败".to_string())?;

    Ok(f(&parsed))
}

pub fn fetch_attachment_data(
    session: &mut TlsSession,
    folder: &str,
    uid: u32,
    filename: &str,
) -> Result<Vec<u8>, String> {
    with_parsed_message(
        session,
        folder,
        uid,
        "获取邮件原始数据失败",
        |parsed| find_attachment(parsed, filename),
    )?
}

/// 在解析后的邮件里按文件名查找附件内容。
fn find_attachment(parsed: &mail_parser::Message<'_>, filename: &str) -> Result<Vec<u8>, String> {
    parsed
        .attachments()
        .find(|attachment| attachment.attachment_name().unwrap_or("unnamed") == filename)
        .map(|attachment| attachment.contents().to_vec())
        .ok_or_else(|| format!("未找到附件: {}", filename))
}

/// 把前端传入的 `limit` 约束到安全区间。
pub fn clamp_page_size(limit: Option<u32>) -> usize {
    (limit.unwrap_or(DEFAULT_PAGE_SIZE as u32) as usize).clamp(1, MAX_PAGE_SIZE)
}

/// 用 IMAP `STATUS` 查询文件夹在服务器上的未读数。
///
/// `STATUS` 不需要 `SELECT` 文件夹，可以在同一会话里连续查多个文件夹，
/// 用来纠正「其他客户端已读、本地仍计为未读」的偏差。
pub fn folder_unseen_count(session: &mut TlsSession, folder: &str) -> Result<u32, String> {
    let mailbox = session
        .status(folder, "(UNSEEN)")
        .map_err(|e| format!("查询文件夹状态失败: {}", e))?;
    Ok(mailbox.unseen.unwrap_or(0))
}

/// 读取文件夹当前的 `UIDVALIDITY`（RFC 3501 §6.3.1）。
///
/// 服务器一旦重建邮箱就会换一个新的 `UIDVALIDITY`，此前所有 UID 全部作废。
/// 不校验它，增量同步会拿旧的最大 UID 去搜新 UID 空间，结果是重复邮件或整段遗漏。
pub fn folder_uid_validity(session: &mut TlsSession, folder: &str) -> Result<u32, String> {
    let mailbox = session
        .select(folder)
        .map_err(|e| format!("选择文件夹失败: {}", e))?;
    Ok(mailbox.uid_validity.unwrap_or(0))
}

/// 同步「新邮件」。
///
/// - 首次同步（`since_uid == 0`）：取**最新**一页，符合用户先看最近邮件的预期；
/// - 增量同步：取最早的一页未读 UID，避免一次积压过多时跳过中间的邮件。
pub fn sync_new_messages(
    session: &mut TlsSession,
    account_id: &str,
    folder: &str,
    since_uid: u32,
    page_size: usize,
) -> Result<SyncPage, String> {
    session
        .select(folder)
        .map_err(|e| format!("选择文件夹失败: {}", e))?;

    // since_uid 为 0 表示首次同步；否则只取比它大的 UID（`n:*` 会包含 n 本身，所以 +1）
    let search_criteria = if since_uid == 0 {
        "ALL".to_string()
    } else {
        format!("UID {}:*", since_uid.saturating_add(1))
    };

    let mut uids: Vec<u32> = session
        .uid_search(search_criteria)
        .map_err(|e| format!("搜索邮件失败: {}", e))?
        .into_iter()
        .collect();
    uids.sort_unstable();

    let selected: Vec<u32> = if since_uid == 0 {
        uids.iter().rev().take(page_size).rev().copied().collect()
    } else {
        uids.iter().take(page_size).copied().collect()
    };
    let has_more = since_uid == 0 && uids.len() > selected.len();
    let mut messages = fetch_envelopes(session, &selected, account_id, folder)?;
    if since_uid == 0 {
        // 首次同步（新账户或新文件夹）把历史邮件一律按未读入库。
        // 否则删掉账户再加回来时，会继承服务器上早就标记好的 \Seen，列表一进来全是已读。
        force_unread(&mut messages);
    }

    Ok(SyncPage { messages, has_more })
}

/// 本地从未同步过的邮件一律按未读入库。
///
/// 服务器上的 `\Seen` 是历史状态：首次同步（新账户/新文件夹）和向前翻页拿到的邮件
/// 本地从没出现过，直接沿用服务器标记会让「删掉账户再加回来」的用户看到满屏已读，
/// 也会让同一文件夹里「最新一页未读、往前翻全是已读」，读没读过完全取决于翻到第几页。
fn force_unread(messages: &mut [MailMessage]) {
    for message in messages {
        message.is_read = false;
    }
}

/// 向前翻一页更早的邮件。
///
/// `before_uid` 是本地已缓存的最小 UID；只取严格小于它的 UID，
/// 因此不会重复拉取已有邮件，也不会在分页过程中遗漏。
pub fn sync_older_messages(
    session: &mut TlsSession,
    account_id: &str,
    folder: &str,
    before_uid: u32,
    page_size: usize,
) -> Result<SyncPage, String> {
    if before_uid <= 1 {
        return Ok(SyncPage {
            messages: Vec::new(),
            has_more: false,
        });
    }

    session
        .select(folder)
        .map_err(|e| format!("选择文件夹失败: {}", e))?;

    let mut uids: Vec<u32> = session
        .uid_search(format!("UID 1:{}", before_uid - 1))
        .map_err(|e| format!("搜索邮件失败: {}", e))?
        .into_iter()
        .collect();
    uids.sort_unstable();

    let selected: Vec<u32> = uids.iter().rev().take(page_size).rev().copied().collect();
    let has_more = uids.len() > selected.len();
    let mut messages = fetch_envelopes(session, &selected, account_id, folder)?;
    // 与首次同步保持同一口径：本地从没见过的历史邮件一律按未读入库，
    // 否则同一文件夹里「最新一页未读、往前翻全是已读」，读没读过完全取决于翻到第几页。
    force_unread(&mut messages);

    Ok(SyncPage { messages, has_more })
}

/// 一次 FETCH 取回多封邮件的完整头（不含正文）。
///
/// 自动回复判定只需要 `Auto-Submitted` / `Precedence` / `List-Id` 三个头，但 `HEADER.FIELDS`
/// 的部分段在不同服务器的段路径写法不一致，取整段头更稳；头本身很小，代价可以接受。
/// 返回按 UID 索引的原始头字节，取不到的 UID 不出现在结果里。
pub fn fetch_message_headers(
    session: &mut TlsSession,
    folder: &str,
    uids: &[u32],
) -> Result<HashMap<u32, Vec<u8>>, String> {
    if uids.is_empty() {
        return Ok(HashMap::new());
    }

    session
        .select(folder)
        .map_err(|e| format!("选择文件夹失败: {}", e))?;

    let uid_set = uids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // 用 PEEK 而不是 BODY[]：判定只是读头，不能顺手把邮件标成已读
    let fetched = session
        .uid_fetch(&uid_set, "(UID BODY.PEEK[HEADER])")
        .map_err(|e| format!("获取邮件头失败: {}", e))?;

    let mut headers = HashMap::with_capacity(uids.len());
    for msg in fetched.iter() {
        if let (Some(uid), Some(header)) = (msg.uid, msg.header()) {
            headers.insert(uid, header.to_vec());
        }
    }
    Ok(headers)
}

/// 一条 IMAP FETCH 拉取整页邮件的 envelope，避免为每封邮件单独往返一次。
fn fetch_envelopes(
    session: &mut TlsSession,
    uids: &[u32],
    account_id: &str,
    folder: &str,
) -> Result<Vec<MailMessage>, String> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }

    let uid_set = uids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let fetched = session
        .uid_fetch(&uid_set, "(UID ENVELOPE FLAGS)")
        .map_err(|e| format!("获取邮件失败: {}", e))?;

    let mut by_uid = HashMap::with_capacity(uids.len());
    for msg in fetched.iter() {
        if let Some(uid) = msg.uid {
            by_uid.insert(
                uid,
                build_message_from_envelope(msg, account_id, folder, uid),
            );
        }
    }

    Ok(uids.iter().filter_map(|uid| by_uid.remove(uid)).collect())
}

/// 由 IMAP ENVELOPE / FLAGS 构造本地邮件记录。
fn build_message_from_envelope(
    msg: &imap::types::Fetch,
    account_id: &str,
    folder: &str,
    uid: u32,
) -> MailMessage {
    let envelope = msg.envelope();

    let addresses = |list: Option<&Vec<imap_proto::types::Address>>| -> Vec<MailAddress> {
        list.map(|addrs| addrs.iter().map(parse_address).collect())
            .unwrap_or_default()
    };

    let subject = envelope
        .and_then(|e| e.subject.as_ref())
        .map(|s| decode_mime_header(s))
        .unwrap_or_default();

    let from = addresses(envelope.and_then(|e| e.from.as_ref()));
    let to = addresses(envelope.and_then(|e| e.to.as_ref()));
    let cc = addresses(envelope.and_then(|e| e.cc.as_ref()));

    let date = envelope
        .and_then(|e| e.date.as_ref())
        .and_then(|d| parse_date(d));

    let is_read = msg.flags().iter().any(|f| matches!(f, Flag::Seen));
    let is_flagged = msg.flags().iter().any(|f| matches!(f, Flag::Flagged));

    MailMessage {
        id: uuid::Uuid::new_v4().to_string(),
        account_id: account_id.to_string(),
        folder: folder.to_string(),
        uid,
        subject,
        from,
        to,
        cc,
        // 服务器投递时会剥掉 Bcc 头，同步下来的邮件不可能带密送地址
        bcc: Vec::new(),
        date,
        flags: Vec::new(),
        is_read,
        is_flagged,
        has_attachments: false,
        preview: String::new(),
        body_text: None,
        body_html: None,
        attachments: Vec::new(),
        snoozed_until: None,
        labels: Vec::new(),
        // envelope 同步取不到任意头，退订信息要等取正文时才知道
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        calendar_invite: None,
        calendar_reply: String::new(),
    }
}

fn parse_address(addr: &imap_proto::types::Address) -> MailAddress {
    let name = addr.name.as_ref().map(|n| decode_mime_header(n));
    let user = addr
        .mailbox
        .as_ref()
        .map(|m| String::from_utf8_lossy(m).into_owned());
    let domain = addr
        .host
        .as_ref()
        .map(|h| String::from_utf8_lossy(h).into_owned());
    let address = match (user, domain) {
        (Some(u), Some(d)) if !u.is_empty() && !d.is_empty() => format!("{}@{}", u, d),
        (Some(u), _) => u,
        _ => String::new(),
    };
    MailAddress { name, address }
}

/// 解析 IMAP ENVELOPE 里的日期。
///
/// 旧实现先拿带 `%z` 的格式去调 `NaiveDateTime::parse_from_str`（必然失败），
/// 再退到无时区格式，于是 "+0800" 这类时区信息被直接丢掉，邮件时间整体偏移。
pub fn parse_date(date_bytes: &[u8]) -> Option<DateTime<Utc>> {
    let raw = String::from_utf8_lossy(date_bytes);
    let trimmed = raw.trim();
    // 去掉尾部注释，例如 "Sun, 25 Oct 2026 10:30:00 +0800 (CST)"
    let candidate = match trimmed.rfind('(') {
        Some(idx) => trimmed[..idx].trim(),
        None => trimmed,
    };

    let with_offset = [
        "%d %b %Y %H:%M:%S %z",
        "%a, %d %b %Y %H:%M:%S %z",
        "%a, %d %b %Y %H:%M %z",
        "%d-%b-%Y %H:%M:%S %z",
    ];
    for format in with_offset {
        if let Ok(dt) = DateTime::parse_from_str(candidate, format) {
            return Some(dt.with_timezone(&Utc));
        }
    }

    for text in [candidate, trimmed] {
        if let Ok(dt) = DateTime::parse_from_rfc2822(text) {
            return Some(dt.with_timezone(&Utc));
        }
    }

    // 完全没有时区信息时按 UTC 处理，避免依赖本机时区导致结果不稳定
    let naive_formats = [
        "%d %b %Y %H:%M:%S",
        "%a, %d %b %Y %H:%M:%S",
        "%d-%b-%Y %H:%M:%S",
    ];
    for format in naive_formats {
        if let Ok(dt) = NaiveDateTime::parse_from_str(candidate, format) {
            return Some(dt.and_utc());
        }
    }

    None
}

pub struct MessageBody {
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub preview: String,
    pub has_attachments: bool,
    pub attachments: Vec<Attachment>,
    /// 从 PDF / DOCX 附件抽出来的正文，供全文检索命中附件内容；抽不到时为空串。
    pub attachment_text: String,
    /// `List-Unsubscribe` 头原文，没有该头时为 `None`。
    pub list_unsubscribe: Option<String>,
    /// `List-Unsubscribe-Post` 头原文，没有该头时为 `None`。
    pub list_unsubscribe_post: Option<String>,
    /// 邮件里的会议邀请（`text/calendar` 部件），没有或解析失败时为 `None`。
    pub calendar_invite: Option<CalendarInvite>,
}

pub fn fetch_message_body(
    session: &mut TlsSession,
    folder: &str,
    uid: u32,
) -> Result<MessageBody, String> {
    with_parsed_message(session, folder, uid, "获取邮件正文失败", |parsed| {
        extract_body(parsed)
    })
}

/// 从解析后的邮件里提取正文、预览与附件元数据。
///
/// 提到 `pub(crate)` 是为了让 POP3 复用同一套正文/附件抽取：POP3 拿到的是完整报文，
/// 但正文与附件的判定口径必须和 IMAP 完全一致，否则同一封邮件在两条链路上显示不同。
pub(crate) fn extract_body(parsed: &mail_parser::Message<'_>) -> MessageBody {
    // text_bodies() 同时包含 text/plain 与 text/html，旧实现直接取第一个，
    // 于是一封纯 HTML 邮件会被当成「纯文本正文」，HTML 源码还会进到预览里。
    let body_text = parsed
        .text_bodies()
        .find(|part| !part.is_text_html())
        .and_then(|part| part.text_contents())
        .map(|text| text.to_string());

    let body_html = parsed
        .html_bodies()
        .next()
        .and_then(|part| part.text_contents())
        .map(sanitize_html);

    let mut attachments: Vec<Attachment> = Vec::new();
    let mut attachment_texts: Vec<String> = Vec::new();
    for attachment in parsed.attachments() {
        let filename = attachment
            .attachment_name()
            .unwrap_or("unnamed")
            .to_string();
        // ctype() 只返回 "application"，必须拼上 subtype 才是完整的 MIME 类型
        let content_type = match attachment.content_type() {
            Some(content_type) => format!(
                "{}/{}",
                content_type.ctype(),
                content_type.subtype().unwrap_or("octet-stream")
            ),
            None => "application/octet-stream".to_string(),
        };
        let contents = attachment.contents();
        if let Some(text) = attachment_text::extract_text(&filename, &content_type, contents) {
            attachment_texts.push(text);
        }
        attachments.push(Attachment {
            filename,
            content_type,
            size: contents.len() as u64,
        });
    }

    let preview = match &body_text {
        Some(text) if !text.trim().is_empty() => build_preview(text, PREVIEW_MAX_CHARS),
        _ => match &body_html {
            Some(html) => build_preview(&strip_html(html), PREVIEW_MAX_CHARS),
            None => String::new(),
        },
    };

    MessageBody {
        body_text,
        body_html,
        preview,
        has_attachments: !attachments.is_empty(),
        attachments,
        attachment_text: attachment_text::join_texts(&attachment_texts),
        list_unsubscribe: unsubscribe_header(parsed, "List-Unsubscribe"),
        list_unsubscribe_post: unsubscribe_header(parsed, "List-Unsubscribe-Post"),
        calendar_invite: calendar_invite(parsed),
    }
}

/// 找出邮件里的会议邀请部件并解析成回复所需的信息。
///
/// 邀请既可能作为附件（`text/calendar; method=REQUEST`，Outlook / Google 都是这种），
/// 也可能作为正文的替代段（`multipart/alternative` 的第二个分支），两种都按 MIME 段
/// 一视同仁地找：只认类型不认位置，避免漏掉只用正文段携带邀请的客户端。
/// 一封邮件带多份日历时只取第一份，`parse_invite` 解析失败则视为没有邀请，
/// 不因为一个坏部件影响整封邮件的正文展示。
fn calendar_invite(parsed: &mail_parser::Message<'_>) -> Option<CalendarInvite> {
    parsed
        .parts
        .iter()
        .find(|part| part.is_content_type("text", "calendar"))
        .and_then(|part| part.text_contents())
        .and_then(|text| ics::parse_invite(text).ok())
}

/// 取指定头的原始值，同名头只认第一个非空值。
///
/// 用 `headers_raw` 而不是结构化取值：`List-Unsubscribe` 里是 URI 列表，
/// 交给结构化解析会被当成地址簿字段，原样保留才能让前端按需拆出 mailto 与链接。
fn unsubscribe_header(parsed: &mail_parser::Message<'_>, name: &str) -> Option<String> {
    parsed
        .headers_raw()
        .find(|(header_name, value)| {
            header_name.eq_ignore_ascii_case(name) && !value.trim().is_empty()
        })
        .map(|(_, value)| value.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_message(uid: u32, is_read: bool) -> MailMessage {
        MailMessage {
            id: format!("m-{}", uid),
            account_id: "acc-1".to_string(),
            folder: "INBOX".to_string(),
            uid,
            subject: format!("主题 {}", uid),
            from: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            date: None,
            flags: Vec::new(),
            is_read,
            is_flagged: false,
            has_attachments: false,
            preview: String::new(),
            body_text: None,
            body_html: None,
            attachments: Vec::new(),
            snoozed_until: None,
            labels: Vec::new(),
            list_unsubscribe: None,
            list_unsubscribe_post: None,
            calendar_invite: None,
            calendar_reply: String::new(),
        }
    }

    #[test]
    fn force_unread_clears_seen_flag_from_server() {
        // 服务器历史邮件带 \Seen 时，首次同步入库必须是未读
        let mut messages = vec![sample_message(1, true), sample_message(2, false)];
        force_unread(&mut messages);
        assert_eq!(messages.iter().filter(|m| m.is_read).count(), 0);
        assert!(messages.iter().all(|m| !m.is_read));
    }

    #[test]
    fn force_unread_keeps_flagged_and_other_fields() {
        let mut message = sample_message(7, true);
        message.is_flagged = true;
        message.subject = "账单".to_string();
        let mut messages = vec![message];
        force_unread(&mut messages);
        assert!(!messages[0].is_read);
        assert!(messages[0].is_flagged);
        assert_eq!(messages[0].subject, "账单");
        assert_eq!(messages[0].uid, 7);
    }

    #[test]
    fn force_unread_handles_empty_page() {
        let mut messages: Vec<MailMessage> = Vec::new();
        force_unread(&mut messages);
        assert!(messages.is_empty());
    }

    #[test]
    fn decodes_base64_encoded_word() {
        assert_eq!(decode_rfc2047("=?UTF-8?B?5L2g5aW9?="), "你好");
    }

    #[test]
    fn decodes_quoted_printable_encoded_word() {
        assert_eq!(decode_rfc2047("=?UTF-8?Q?Hello_World?="), "Hello World");
        assert_eq!(decode_rfc2047("=?UTF-8?Q?=E4=BD=A0=E5=A5=BD?="), "你好");
        // 小写 q 编码同样要支持
        assert_eq!(decode_rfc2047("=?utf-8?q?Hi_there?="), "Hi there");
    }

    #[test]
    fn decodes_gbk_encoded_word() {
        // "你好" 的 GBK 字节 C4 E3 BA C3
        assert_eq!(decode_rfc2047("=?GBK?B?xOO6ww==?="), "你好");
        assert_eq!(decode_rfc2047("=?gb2312?B?xOO6ww==?="), "你好");
    }

    #[test]
    fn decodes_mixed_subject_with_prefix() {
        assert_eq!(
            decode_rfc2047("Re: =?UTF-8?B?5L2g5aW9?= =?UTF-8?B?5LiW55WM?="),
            "Re: 你好 世界"
        );
    }

    #[test]
    fn leaves_plain_text_untouched() {
        assert_eq!(decode_rfc2047("普通主题"), "普通主题");
        assert_eq!(decode_rfc2047("Plain subject"), "Plain subject");
        assert_eq!(decode_rfc2047(""), "");
    }

    #[test]
    fn quoted_printable_handles_invalid_escapes() {
        assert_eq!(decode_quoted_printable("a=ZZb").unwrap(), b"a=ZZb".to_vec());
        assert_eq!(decode_quoted_printable("a_b").unwrap(), b"a b".to_vec());
        assert_eq!(
            decode_quoted_printable("=E4=BD=A0").unwrap(),
            "你".as_bytes().to_vec()
        );
    }

    #[test]
    fn parse_date_keeps_timezone_offset() {
        let dt = parse_date(b"Sun, 25 Oct 2026 10:30:00 +0800").expect("应能解析");
        assert_eq!(dt.format("%Y-%m-%d %H:%M").to_string(), "2026-10-25 02:30");
    }

    #[test]
    fn parse_date_accepts_missing_weekday() {
        let dt = parse_date(b"25 Oct 2026 10:30:00 +0800").expect("应能解析");
        assert_eq!(dt.format("%Y-%m-%d %H:%M").to_string(), "2026-10-25 02:30");
    }

    #[test]
    fn parse_date_accepts_dash_format() {
        let dt = parse_date(b"25-Oct-2026 10:30:00 +0800").expect("应能解析");
        assert_eq!(dt.format("%Y-%m-%d %H:%M").to_string(), "2026-10-25 02:30");
    }

    #[test]
    fn parse_date_treats_missing_timezone_as_utc() {
        let dt = parse_date(b"25 Oct 2026 10:30:00").expect("应能解析");
        assert_eq!(dt.format("%Y-%m-%d %H:%M").to_string(), "2026-10-25 10:30");
    }

    #[test]
    fn parse_date_ignores_trailing_comment() {
        let dt = parse_date(b"Sun, 25 Oct 2026 10:30:00 +0800 (CST)").expect("应能解析");
        assert_eq!(dt.format("%Y-%m-%d %H:%M").to_string(), "2026-10-25 02:30");
    }

    #[test]
    fn parse_date_rejects_garbage() {
        assert!(parse_date(b"not a date").is_none());
        assert!(parse_date(b"").is_none());
    }

    #[test]
    fn page_size_is_clamped_to_safe_range() {
        assert_eq!(clamp_page_size(None), DEFAULT_PAGE_SIZE);
        assert_eq!(clamp_page_size(Some(0)), 1);
        assert_eq!(clamp_page_size(Some(500)), MAX_PAGE_SIZE);
        assert_eq!(clamp_page_size(Some(25)), 25);
    }

    fn address(
        name: Option<&'static [u8]>,
        mailbox: Option<&'static [u8]>,
        host: Option<&'static [u8]>,
    ) -> imap_proto::types::Address<'static> {
        // imap-proto 0.16 起 ENVELOPE 里的字符串是 Cow，测试辅助函数统一借用传入
        imap_proto::types::Address {
            name: name.map(std::borrow::Cow::Borrowed),
            adl: None,
            mailbox: mailbox.map(std::borrow::Cow::Borrowed),
            host: host.map(std::borrow::Cow::Borrowed),
        }
    }

    #[test]
    fn parse_address_builds_user_at_host() {
        let parsed = parse_address(&address(
            Some(b"Zhang San"),
            Some(b"zhangsan"),
            Some(b"example.com"),
        ));
        assert_eq!(parsed.name.as_deref(), Some("Zhang San"));
        assert_eq!(parsed.address, "zhangsan@example.com");
    }

    #[test]
    fn parse_address_decodes_rfc2047_display_name() {
        // "=?UTF-8?B?5byg5LiJ?=" = 张三
        let parsed = parse_address(&address(
            Some(b"=?UTF-8?B?5byg5LiJ?="),
            Some(b"zhangsan"),
            Some(b"example.com"),
        ));
        assert_eq!(parsed.name.as_deref(), Some("张三"));
    }

    #[test]
    fn parse_address_tolerates_missing_host() {
        let parsed = parse_address(&address(None, Some(b"local-user"), None));
        assert_eq!(parsed.name, None);
        assert_eq!(parsed.address, "local-user");

        let empty = parse_address(&address(None, None, None));
        assert_eq!(empty.address, "");
    }

    const SAMPLE_MIME: &[u8] = b"From: sender@example.com\r\n\
To: me@example.com\r\n\
Subject: =?UTF-8?B?5L2g5aW9?=\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"BOUND\"\r\n\
\r\n\
--BOUND\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Hello world\r\n\
--BOUND\r\n\
Content-Type: application/pdf; name=\"report.pdf\"\r\n\
Content-Disposition: attachment; filename=\"report.pdf\"\r\n\
\r\n\
PDFDATA\r\n\
--BOUND--\r\n";

    #[test]
    fn extract_body_collects_text_preview_and_attachments() {
        let parsed = mail_parser::MessageParser::default()
            .parse(SAMPLE_MIME)
            .expect("示例邮件应能解析");
        let body = extract_body(&parsed);

        assert_eq!(body.body_text.as_deref(), Some("Hello world"));
        assert_eq!(body.preview, "Hello world");
        assert!(body.has_attachments);
        assert_eq!(body.attachments.len(), 1);
        assert_eq!(body.attachments[0].filename, "report.pdf");
        assert_eq!(body.attachments[0].content_type, "application/pdf");
        assert!(body.attachments[0].size > 0);
    }

    #[test]
    fn extract_body_falls_back_to_html_preview() {
        let raw: &[u8] = b"From: a@example.com\r\n\
To: b@example.com\r\n\
Subject: html only\r\n\
MIME-Version: 1.0\r\n\
Content-Type: text/html; charset=utf-8\r\n\
\r\n\
<html><body><p>Hello <b>HTML</b></p><script>alert(1)</script></body></html>\r\n";
        let parsed = mail_parser::MessageParser::default()
            .parse(raw)
            .expect("应能解析");
        let body = extract_body(&parsed);

        assert!(body.body_text.is_none());
        let html = body.body_html.expect("应有 HTML 正文");
        assert!(html.contains("Hello"), "实际 HTML: {}", html);
        assert!(!html.to_lowercase().contains("script"), "脚本必须被清洗掉");
        assert_eq!(body.preview, "Hello HTML");
        assert!(!body.has_attachments);
    }

    #[test]
    fn extract_body_keeps_unsubscribe_headers_raw() {
        let raw: &[u8] = b"From: a@example.com\r\n\
To: b@example.com\r\n\
Subject: newsletter\r\n\
List-Unsubscribe: <https://example.com/u?id=1>, <mailto:unsub@example.com?subject=unsubscribe>\r\n\
List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
MIME-Version: 1.0\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
body\r\n";
        let parsed = mail_parser::MessageParser::default()
            .parse(raw)
            .expect("应能解析");
        let body = extract_body(&parsed);

        // 原样保留两个地址：拆解留给前端，后端只负责落库
        let header = body.list_unsubscribe.expect("应取到 List-Unsubscribe 头");
        assert!(header.contains("https://example.com/u?id=1"), "实际: {}", header);
        assert!(header.contains("mailto:unsub@example.com"), "实际: {}", header);
        assert_eq!(
            body.list_unsubscribe_post.as_deref(),
            Some("List-Unsubscribe=One-Click")
        );
    }

    #[test]
    fn extract_body_without_unsubscribe_headers_keeps_none() {
        let parsed = mail_parser::MessageParser::default()
            .parse(SAMPLE_MIME)
            .expect("示例邮件应能解析");
        let body = extract_body(&parsed);
        assert!(body.list_unsubscribe.is_none());
        assert!(body.list_unsubscribe_post.is_none());
    }

    #[test]
    fn unsubscribe_header_matches_case_insensitively() {
        let raw: &[u8] = b"From: a@example.com\r\n\
LIST-UNSUBSCRIBE: <https://example.com/u>\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
body\r\n";
        let parsed = mail_parser::MessageParser::default()
            .parse(raw)
            .expect("应能解析");
        // 邮件头字段名大小写不敏感，全大写写法也必须识别
        assert_eq!(
            extract_body(&parsed).list_unsubscribe.as_deref(),
            Some("<https://example.com/u>")
        );
    }
}