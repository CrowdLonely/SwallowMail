//! 休假自动回复（RFC 3834）。
//!
//! 只做纯函数：判定「这封邮件该不该回」、生成主题、从原始头里挑出防环需要的三个头。
//! 真正的取头、发信、落库在 `commands.rs` 编排，本模块不依赖 Tauri / 数据库 / 网络。

use chrono::{DateTime, Utc};

use crate::mail::model::{AutoReplyConfig, MailMessage};

/// 同一发件人的回复间隔。
///
/// 只回一次不够：对方连发多封、或邮件列表里每个地址都发一封，都要被压住。
/// 7 天是常见邮件客户端的默认口径，够长到覆盖一次休假，又不至于永久封死。
pub const DEDUPE_WINDOW_DAYS: i64 = 7;

/// 判定阶段拿不到、只能从报文头里读的信息。
///
/// 同步阶段只取 envelope，这三个头都在邮件头里，所以要单独一次 `BODY.PEEK[HEADER]`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IncomingHeaders {
    /// RFC 3834 `Auto-Submitted`。值为 `no` 表示人工撰写；其余值（auto-generated /
    /// auto-replied / auto-notified）都是自动产生，不能再自动回复。
    pub auto_submitted: Option<String>,
    /// RFC 2076 `Precedence`。`bulk` / `list` / `junk` 属于群发或列表邮件。
    pub precedence: Option<String>,
    /// RFC 2919 `List-Id`。存在即说明来自邮件列表，回过去只会打扰整个列表。
    pub list_id: Option<String>,
}

impl IncomingHeaders {
    /// 从原始头字节解析。
    ///
    /// 只按行扫，不引 MIME 解析器：头折行（以空格/制表符开头的续行）在这里展开即可，
    /// 头值里的编码字（RFC 2047）对这三个字段没有意义，不需要解码。
    pub fn from_raw_headers(raw: &[u8]) -> Self {
        let text = String::from_utf8_lossy(raw);
        let mut headers = Self::default();
        let mut current: Option<(String, String)> = None;

        for line in text.lines() {
            if let Some(rest) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
                if let Some((_, value)) = current.as_mut() {
                    value.push(' ');
                    value.push_str(rest.trim());
                }
                continue;
            }
            if let Some((name, value)) = current.take() {
                headers.assign(&name, &value);
            }
            if line.is_empty() {
                // 头区结束，正文里再出现「名字: 值」也不是邮件头
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                current = Some((name.trim().to_string(), value.trim().to_string()));
            }
        }
        if let Some((name, value)) = current.take() {
            headers.assign(&name, &value);
        }

        headers
    }

    fn assign(&mut self, name: &str, value: &str) {
        // 折行展开后值前面会多一个空格，这里统一去掉，避免 `Precedence: bulk` 匹配不上
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        if name.eq_ignore_ascii_case("Auto-Submitted") {
            self.auto_submitted = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("Precedence") {
            self.precedence = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("List-Id") {
            self.list_id = Some(value.to_string());
        }
    }
}

/// 不该回复的原因。命中任何一条就不发，不做静默兜底。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// 账户未启用自动回复
    Disabled,
    /// 回复内容为空（启用但没有正文，发出去就是空邮件）
    EmptyBody,
    /// 不在收件箱
    NotInbox,
    /// 当前时间不在配置的时间窗内
    OutsideWindow,
    /// 没有发件人地址
    NoSender,
    /// 发件人就是自己（含账户别名）
    SelfSender,
    /// 对方邮件本身就是自动产生的（RFC 3834）
    AutoSubmitted,
    /// 群发 / 邮件列表 / 垃圾邮件优先级
    BulkMail,
    /// 该发件人在去重窗口内已经回过一次
    RecentReply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoReplyDecision {
    Reply,
    Skip(SkipReason),
}

/// 判定一封邮件是否该自动回复。
///
/// 判定顺序有讲究：先按账户级开关与时间窗做最便宜的过滤，再看发件人，
/// 最后才用「已经回过的记录」。这样调用方可以只对「走到最后一步」的邮件去查库。
pub fn decide(
    config: &AutoReplyConfig,
    message: &MailMessage,
    headers: &IncomingHeaders,
    own_addresses: &[String],
    is_inbox: bool,
    last_replied_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> AutoReplyDecision {
    if !config.enabled {
        return AutoReplyDecision::Skip(SkipReason::Disabled);
    }
    if config.body.trim().is_empty() {
        return AutoReplyDecision::Skip(SkipReason::EmptyBody);
    }
    if !is_inbox {
        return AutoReplyDecision::Skip(SkipReason::NotInbox);
    }
    if let Some(start) = config.start_at {
        if now < start {
            return AutoReplyDecision::Skip(SkipReason::OutsideWindow);
        }
    }
    if let Some(end) = config.end_at {
        if now > end {
            return AutoReplyDecision::Skip(SkipReason::OutsideWindow);
        }
    }

    let Some(sender) = message.from.first() else {
        return AutoReplyDecision::Skip(SkipReason::NoSender);
    };
    if sender.address.trim().is_empty() {
        return AutoReplyDecision::Skip(SkipReason::NoSender);
    }
    if is_own_address(own_addresses, &sender.address) {
        return AutoReplyDecision::Skip(SkipReason::SelfSender);
    }

    // RFC 3834：只有 `Auto-Submitted: no` 是人工撰写，其余取值一律不再自动回复，
    // 这是防止两个休假机器人互相回下去的唯一可靠手段。
    if let Some(value) = &headers.auto_submitted {
        if !value.trim().eq_ignore_ascii_case("no") {
            return AutoReplyDecision::Skip(SkipReason::AutoSubmitted);
        }
    }
    if headers.list_id.is_some() {
        return AutoReplyDecision::Skip(SkipReason::BulkMail);
    }
    if let Some(value) = &headers.precedence {
        let normalized = value.trim().to_ascii_lowercase();
        if matches!(normalized.as_str(), "bulk" | "list" | "junk") {
            return AutoReplyDecision::Skip(SkipReason::BulkMail);
        }
    }

    if let Some(last) = last_replied_at {
        if now.signed_duration_since(last).num_days() < DEDUPE_WINDOW_DAYS {
            return AutoReplyDecision::Skip(SkipReason::RecentReply);
        }
    }

    AutoReplyDecision::Reply
}

/// 发件人是否落在账户自身地址（含别名）里。
///
/// 邮件地址大小写不敏感，按整串比较而不是域名或前缀，避免把 `a@x` 与 `ab@x` 判成同一个。
pub fn is_own_address(own_addresses: &[String], sender: &str) -> bool {
    let sender = sender.trim();
    own_addresses
        .iter()
        .any(|own| own.trim().eq_ignore_ascii_case(sender))
}

/// 生成回复主题。
///
/// 模板里出现 `{subject}` 就替换成原主题；没写占位符则整体当作固定主题（不再叠加前缀，
/// 否则用户写「我在休假」会被拼成「Auto: 我在休假」）。模板为空时用 `Auto: 原主题`。
pub fn reply_subject(template: &str, original: &str) -> String {
    let template = template.trim();
    let original = original.trim();
    if template.is_empty() {
        return if original.is_empty() {
            "Auto reply".to_string()
        } else {
            format!("Auto: {}", original)
        };
    }
    if template.contains("{subject}") {
        template.replace("{subject}", original)
    } else {
        template.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::model::MailAddress;

    fn message(from: &[&str]) -> MailMessage {
        MailMessage {
            id: "m1".to_string(),
            account_id: "a1".to_string(),
            folder: "INBOX".to_string(),
            uid: 7,
            subject: "季度总结".to_string(),
            from: from
                .iter()
                .map(|address| MailAddress {
                    name: None,
                    address: address.to_string(),
                })
                .collect(),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            date: None,
            flags: Vec::new(),
            is_read: false,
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

    fn enabled_config() -> AutoReplyConfig {
        AutoReplyConfig {
            account_id: "a1".to_string(),
            enabled: true,
            subject: String::new(),
            body: "我在休假，下周回复。".to_string(),
            start_at: None,
            end_at: None,
        }
    }

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    #[test]
    fn replies_to_plain_incoming_mail() {
        let decision = decide(
            &enabled_config(),
            &message(&["boss@example.com"]),
            &IncomingHeaders::default(),
            &["me@example.com".to_string()],
            true,
            None,
            now(),
        );
        assert_eq!(decision, AutoReplyDecision::Reply);
    }

    #[test]
    fn disabled_or_empty_body_never_replies() {
        let mut config = enabled_config();
        config.enabled = false;
        assert_eq!(
            decide(
                &config,
                &message(&["boss@example.com"]),
                &IncomingHeaders::default(),
                &[],
                true,
                None,
                now()
            ),
            AutoReplyDecision::Skip(SkipReason::Disabled)
        );

        let mut config = enabled_config();
        config.body = "   ".to_string();
        assert_eq!(
            decide(
                &config,
                &message(&["boss@example.com"]),
                &IncomingHeaders::default(),
                &[],
                true,
                None,
                now()
            ),
            AutoReplyDecision::Skip(SkipReason::EmptyBody)
        );
    }

    #[test]
    fn window_bounds_are_inclusive() {
        let mut config = enabled_config();
        let anchor = now();
        config.start_at = Some(anchor);
        config.end_at = Some(anchor);
        assert_eq!(
            decide(
                &config,
                &message(&["boss@example.com"]),
                &IncomingHeaders::default(),
                &[],
                true,
                None,
                anchor
            ),
            AutoReplyDecision::Reply
        );

        config.start_at = Some(anchor + chrono::Duration::seconds(1));
        assert_eq!(
            decide(
                &config,
                &message(&["boss@example.com"]),
                &IncomingHeaders::default(),
                &[],
                true,
                None,
                anchor
            ),
            AutoReplyDecision::Skip(SkipReason::OutsideWindow)
        );

        config.start_at = None;
        config.end_at = Some(anchor - chrono::Duration::seconds(1));
        assert_eq!(
            decide(
                &config,
                &message(&["boss@example.com"]),
                &IncomingHeaders::default(),
                &[],
                true,
                None,
                anchor
            ),
            AutoReplyDecision::Skip(SkipReason::OutsideWindow)
        );
    }

    #[test]
    fn skips_non_inbox_self_and_empty_sender() {
        assert_eq!(
            decide(
                &enabled_config(),
                &message(&["boss@example.com"]),
                &IncomingHeaders::default(),
                &[],
                false,
                None,
                now()
            ),
            AutoReplyDecision::Skip(SkipReason::NotInbox)
        );
        assert_eq!(
            decide(
                &enabled_config(),
                &message(&["Boss@Example.com"]),
                &IncomingHeaders::default(),
                &["boss@example.com".to_string()],
                true,
                None,
                now()
            ),
            AutoReplyDecision::Skip(SkipReason::SelfSender)
        );
        assert_eq!(
            decide(
                &enabled_config(),
                &message(&[]),
                &IncomingHeaders::default(),
                &[],
                true,
                None,
                now()
            ),
            AutoReplyDecision::Skip(SkipReason::NoSender)
        );
    }

    #[test]
    fn auto_submitted_and_bulk_headers_block_reply() {
        let auto_replied = IncomingHeaders {
            auto_submitted: Some("auto-replied".to_string()),
            ..Default::default()
        };
        assert_eq!(
            decide(
                &enabled_config(),
                &message(&["bot@example.com"]),
                &auto_replied,
                &[],
                true,
                None,
                now()
            ),
            AutoReplyDecision::Skip(SkipReason::AutoSubmitted)
        );

        // `Auto-Submitted: no` 是人工撰写，仍然要回
        let manual = IncomingHeaders {
            auto_submitted: Some("no".to_string()),
            ..Default::default()
        };
        assert_eq!(
            decide(
                &enabled_config(),
                &message(&["human@example.com"]),
                &manual,
                &[],
                true,
                None,
                now()
            ),
            AutoReplyDecision::Reply
        );

        for headers in [
            IncomingHeaders {
                precedence: Some("Bulk".to_string()),
                ..Default::default()
            },
            IncomingHeaders {
                list_id: Some("<list.example.com>".to_string()),
                ..Default::default()
            },
        ] {
            assert_eq!(
                decide(
                    &enabled_config(),
                    &message(&["list@example.com"]),
                    &headers,
                    &[],
                    true,
                    None,
                    now()
                ),
                AutoReplyDecision::Skip(SkipReason::BulkMail)
            );
        }
    }

    #[test]
    fn dedupe_window_blocks_recent_replies() {
        let anchor = now();
        assert_eq!(
            decide(
                &enabled_config(),
                &message(&["boss@example.com"]),
                &IncomingHeaders::default(),
                &[],
                true,
                Some(anchor - chrono::Duration::days(DEDUPE_WINDOW_DAYS - 1)),
                anchor
            ),
            AutoReplyDecision::Skip(SkipReason::RecentReply)
        );
        assert_eq!(
            decide(
                &enabled_config(),
                &message(&["boss@example.com"]),
                &IncomingHeaders::default(),
                &[],
                true,
                Some(anchor - chrono::Duration::days(DEDUPE_WINDOW_DAYS)),
                anchor
            ),
            AutoReplyDecision::Reply
        );
    }

    #[test]
    fn raw_headers_parse_case_insensitive_and_unfold() {
        let raw = b"Return-Path: <x@example.com>\r\nAuto-Submitted: auto-generated\r\nPrecedence:\r\n\tbulk\r\nList-Id: <a.example.com>\r\n\r\nbody: not a header\r\n";
        let headers = IncomingHeaders::from_raw_headers(raw);
        assert_eq!(headers.auto_submitted.as_deref(), Some("auto-generated"));
        assert_eq!(headers.precedence.as_deref(), Some("bulk"));
        assert_eq!(headers.list_id.as_deref(), Some("<a.example.com>"));

        let absent = IncomingHeaders::from_raw_headers(b"Subject: hi\r\n\r\n");
        assert_eq!(absent, IncomingHeaders::default());
    }

    #[test]
    fn subject_template_substitutes_and_falls_back() {
        assert_eq!(reply_subject("", "季度总结"), "Auto: 季度总结");
        assert_eq!(reply_subject("", ""), "Auto reply");
        assert_eq!(
            reply_subject("已收到：{subject}", "季度总结"),
            "已收到：季度总结"
        );
        assert_eq!(reply_subject("我在休假", "季度总结"), "我在休假");
    }
}