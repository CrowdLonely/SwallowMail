//! iCalendar（RFC 5545）解析与生成，只覆盖本应用用到的子集。
//!
//! 事件读写支持的属性：`UID` / `SUMMARY` / `DESCRIPTION` / `LOCATION` / `DTSTART` /
//! `DTEND` / `DURATION` / `RRULE`；会议邀请额外读 `METHOD` / `ORGANIZER` / `SEQUENCE`，
//! 回复时写 `ATTENDEE;PARTSTAT`。其余属性（`VALARM`、`EXDATE` 等）一律忽略，
//! 不影响事件本身的读写。
//!
//! 时间口径：带 `Z` 后缀按 UTC 解析；不带后缀或带 `TZID` 参数一律按本机时区解释。
//! 真正的 `TZID` 换算需要引入时区数据库，本模块刻意不做——错一天比错一小时更难发现，
//! 宁可统一按本地时区，并在导出时一律写 UTC，保证往返一致。

use chrono::offset::LocalResult;
use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};

use super::{CalendarError, CalendarResult};
use crate::mail::model::{CalendarEvent, CalendarInvite};

/// 从 `.ics` 文本解析出的事件，尚未落库（没有本地 id 与时间戳）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEvent {
    pub uid: String,
    pub title: String,
    pub description: String,
    pub location: String,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub all_day: bool,
    pub rrule: String,
}

/// 解析 `.ics` 文本，返回其中全部事件；一个事件都没有时报错而不是返回空表。
///
/// 返回空表会让「导入成功 0 条」看起来像正常结果，实际是文件没被认出来。
pub fn parse_ics(text: &str) -> CalendarResult<Vec<ParsedEvent>> {
    let lines = unfold_lines(text);
    let mut events = Vec::new();
    let mut builder: Option<EventBuilder> = None;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let upper = trimmed.to_uppercase();
        if upper == "BEGIN:VEVENT" {
            builder = Some(EventBuilder::default());
            continue;
        }
        if upper == "END:VEVENT" {
            if let Some(event) = builder.take().and_then(EventBuilder::build) {
                events.push(event);
            }
            continue;
        }
        let Some(current) = builder.as_mut() else {
            continue;
        };
        let Some((name, value)) = split_property(trimmed) else {
            continue;
        };
        match name.as_str() {
            "UID" => current.uid = unescape_text(value),
            "SUMMARY" => current.summary = unescape_text(value),
            "DESCRIPTION" => current.description = unescape_text(value),
            "LOCATION" => current.location = unescape_text(value),
            "RRULE" => current.rrule = value.to_string(),
            "DTSTART" => current.start = parse_datetime(value),
            "DTEND" => current.end = parse_datetime(value),
            "DURATION" => current.duration = parse_duration(value),
            _ => {}
        }
    }

    if events.is_empty() {
        return Err(CalendarError::Empty);
    }
    Ok(events)
}

/// 把本地事件生成完整的 `VCALENDAR` 文本（CRLF 换行，按 RFC 折行）。
pub fn format_ics(events: &[CalendarEvent]) -> String {
    let mut out = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//SwallowMail//Calendar//EN\r\n\
         CALSCALE:GREGORIAN\r\n",
    );
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    for event in events {
        out.push_str("BEGIN:VEVENT\r\n");
        push_property(&mut out, "UID", &event.uid);
        push_property(&mut out, "DTSTAMP", &stamp);
        push_property(&mut out, "DTSTART", &format_datetime(event.start_at, event.all_day));
        push_property(&mut out, "DTEND", &format_datetime(event.end_at, event.all_day));
        push_property(&mut out, "SUMMARY", &event.title);
        if !event.description.is_empty() {
            push_property(&mut out, "DESCRIPTION", &event.description);
        }
        if !event.location.is_empty() {
            push_property(&mut out, "LOCATION", &event.location);
        }
        if !event.rrule.is_empty() {
            push_property(&mut out, "RRULE", &event.rrule);
        }
        out.push_str("END:VEVENT\r\n");
    }
    out.push_str("END:VCALENDAR\r\n");
    out
}

/// 解析邮件里的 `text/calendar` 部件，得到回复会议邀请所需的信息。
///
/// 与 [`parse_ics`] 分开实现：导入 `.ics` 只关心事件本身，而回复邀请还要
/// `METHOD` / `ORGANIZER` / `SEQUENCE` 三个字段，塞进 [`ParsedEvent`] 会让导入路径
/// 也跟着长出用不到的字段。参数列表（`;CN=...`、`;TZID=...`）按需解析，其余照旧忽略。
pub fn parse_invite(text: &str) -> CalendarResult<CalendarInvite> {
    let lines = unfold_lines(text);
    let mut method = String::new();
    let mut uid = String::new();
    let mut summary = String::new();
    let mut description = String::new();
    let mut location = String::new();
    let mut organizer_name = String::new();
    let mut organizer_email = String::new();
    let mut sequence: i64 = 0;
    let mut start: Option<(DateTime<Utc>, bool)> = None;
    let mut end: Option<(DateTime<Utc>, bool)> = None;
    let mut duration: Option<Duration> = None;
    let mut in_event = false;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let upper = trimmed.to_uppercase();
        if upper == "BEGIN:VEVENT" {
            in_event = true;
            continue;
        }
        if upper == "END:VEVENT" {
            in_event = false;
            continue;
        }
        let Some((name, params, value)) = split_property_full(trimmed) else {
            continue;
        };
        // `METHOD` 在 VCALENDAR 层级，`UID` 等在 VEVENT 层级；两者都收，
        // 不靠层级严格校验——个别客户端会把属性写到意料之外的位置。
        match name.as_str() {
            "METHOD" => method = value.trim().to_uppercase(),
            "UID" => uid = unescape_text(value),
            "SUMMARY" => summary = unescape_text(value),
            "DESCRIPTION" => description = unescape_text(value),
            "LOCATION" => location = unescape_text(value),
            "SEQUENCE" => sequence = value.trim().parse().unwrap_or(0),
            "DTSTART" => start = parse_datetime(value),
            "DTEND" => end = parse_datetime(value),
            "DURATION" => duration = parse_duration(value),
            "ORGANIZER" => {
                organizer_email = strip_mailto(value);
                organizer_name = params
                    .iter()
                    .find(|(key, _)| key == "CN")
                    .map(|(_, val)| val.clone())
                    .unwrap_or_default();
            }
            _ => {}
        }
    }

    // 没有任何事件段时说明这根本不是邀请（例如只含 VTODO 的报文）
    if !in_event && start.is_none() {
        return Err(CalendarError::Empty);
    }
    let (start_at, all_day) = start.ok_or(CalendarError::Empty)?;
    let end_at = resolve_end(start_at, all_day, end, duration);
    Ok(CalendarInvite {
        uid,
        method,
        summary,
        description,
        location,
        organizer_name,
        organizer_email,
        start_at,
        end_at,
        all_day,
        sequence,
    })
}

/// 生成 iTIP 回复报文（`METHOD:REPLY`），供 SMTP 链路作为 `text/calendar` 部件发送。
///
/// 只回带组织者客户端定位事件与记录出席状态所需的字段：`UID` + `SEQUENCE` 找到原事件，
/// `ATTENDEE;PARTSTAT` 表达回复结果。缺 UID 或组织者地址时直接报错——
/// 这样的回复挂不到任何事件上，发出去只会变成一封无人能处理的邮件。
pub fn build_invite_reply(
    invite: &CalendarInvite,
    attendee_name: &str,
    attendee_email: &str,
    partstat: &str,
    now: DateTime<Utc>,
) -> CalendarResult<String> {
    if invite.uid.trim().is_empty() || invite.organizer_email.trim().is_empty() {
        return Err(CalendarError::MissingOrganizer);
    }
    let mut out = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//SwallowMail//Calendar//EN\r\n\
         METHOD:REPLY\r\nBEGIN:VEVENT\r\n",
    );
    push_property(&mut out, "UID", invite.uid.trim());
    push_property(&mut out, "SEQUENCE", &invite.sequence.to_string());
    push_property(&mut out, "DTSTAMP", &now.format("%Y%m%dT%H%M%SZ").to_string());
    push_property(
        &mut out,
        "DTSTART",
        &format_datetime(invite.start_at, invite.all_day),
    );
    push_property(
        &mut out,
        "DTEND",
        &format_datetime(invite.end_at, invite.all_day),
    );
    if !invite.summary.trim().is_empty() {
        push_property(&mut out, "SUMMARY", invite.summary.trim());
    }
    push_property_params(
        &mut out,
        "ORGANIZER",
        &[],
        &format!("mailto:{}", invite.organizer_email.trim()),
    );
    push_property_params(
        &mut out,
        "ATTENDEE",
        &[
            ("PARTSTAT", partstat.to_uppercase()),
            ("CN", attendee_name.to_string()),
        ],
        &format!("mailto:{}", attendee_email.trim()),
    );
    out.push_str("END:VEVENT\r\nEND:VCALENDAR\r\n");
    Ok(out)
}

/// 汇总解析过程中用到的中间状态；`DTSTART` 与 `DTEND` 谁在前都不影响结果。
#[derive(Default)]
struct EventBuilder {
    uid: String,
    summary: String,
    description: String,
    location: String,
    start: Option<(DateTime<Utc>, bool)>,
    end: Option<(DateTime<Utc>, bool)>,
    duration: Option<Duration>,
    rrule: String,
}

impl EventBuilder {
    fn build(self) -> Option<ParsedEvent> {
        let (start_at, all_day) = self.start?;
        let end_at = resolve_end(start_at, all_day, self.end, self.duration);
        let title = if self.summary.trim().is_empty() {
            "(无标题)".to_string()
        } else {
            self.summary
        };
        Some(ParsedEvent {
            uid: self.uid,
            title,
            description: self.description,
            location: self.location,
            start_at,
            end_at,
            all_day,
            rrule: self.rrule,
        })
    }
}

/// 定出事件的结束时间：优先 `DTEND`，其次 `DURATION`，都没有时按默认时长兜底。
///
/// 结束不晚于开始时也按默认时长兜底：畸形报文不该在列表里留下负时长事件。
/// 事件导入与邀请解析共用这一套口径，避免两处算出不同的结束时间。
fn resolve_end(
    start_at: DateTime<Utc>,
    all_day: bool,
    end: Option<(DateTime<Utc>, bool)>,
    duration: Option<Duration>,
) -> DateTime<Utc> {
    let fallback = if all_day {
        Duration::days(1)
    } else {
        Duration::hours(1)
    };
    let end_at = match end {
        Some((end, _)) => end,
        None => match duration {
            Some(duration) => start_at + duration,
            None => start_at + fallback,
        },
    };
    if end_at <= start_at {
        start_at + fallback
    } else {
        end_at
    }
}

/// 去掉 `mailto:` 前缀（大小写不敏感），得到裸邮箱地址。
///
/// 只认 `mailto:`：其余 URI 方案（如 `urn:uuid:`）不是邮箱，原样保留由上层判断是否可用。
fn strip_mailto(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(head) = trimmed.get(..7) {
        if head.eq_ignore_ascii_case("mailto:") {
            return trimmed[7..].trim().to_string();
        }
    }
    trimmed.to_string()
}

/// 还原 RFC 5545 的折行：以空格或制表符开头的行是上一行的续行。
///
/// 中文名字在 75 字节处被折成两行是常态，不还原就会把「张」和「三」拆到两个属性里，
/// 表现为标题只剩前半截、后半截变成一条无法识别的属性。
fn unfold_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for (index, raw) in text.split('\n').enumerate() {
        let raw = raw.trim_end_matches('\r');
        // 首行可能带 UTF-8 BOM，不去掉会让 BEGIN:VCALENDAR 无法识别
        let raw = if index == 0 {
            raw.trim_start_matches('\u{feff}')
        } else {
            raw
        };
        if raw.starts_with(' ') || raw.starts_with('\t') {
            if let Some(last) = lines.last_mut() {
                last.push_str(&raw[1..]);
                continue;
            }
        }
        lines.push(raw.to_string());
    }
    lines
}

/// 拆出「属性名」与「属性值」，中间的分号参数（如 `;TZID=Asia/Shanghai`）直接丢弃。
///
/// 冒号可能出现在带引号的参数值里，因此不能简单按第一个冒号切。
fn split_property(line: &str) -> Option<(String, &str)> {
    let (name, _, value) = split_property_full(line)?;
    Some((name, value))
}

/// 拆出「属性名 / 参数列表 / 属性值」，参数名统一转大写、参数值去掉引号。
///
/// 会议邀请要从参数里取 `ORGANIZER;CN=张三` 的显示名，所以不能像 [`split_property`]
/// 那样把参数整段丢掉；参数名大小写不敏感（RFC 5545 明确要求按不敏感处理）。
fn split_property_full(line: &str) -> Option<(String, Vec<(String, String)>, &str)> {
    let mut in_quotes = false;
    let mut colon = None;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon = Some(index);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let head = &line[..colon];
    let value = &line[colon + 1..];
    let mut parts = head.split(';');
    let name = parts.next()?.trim().to_uppercase();
    let params = parts
        .filter_map(|part| {
            let (key, val) = part.split_once('=')?;
            Some((key.trim().to_uppercase(), val.trim().trim_matches('"').to_string()))
        })
        .collect();
    Some((name, params, value))
}

/// 解析 `DTSTART` / `DTEND` 的值，返回 `(UTC 时间, 是否全天)`。
fn parse_datetime(value: &str) -> Option<(DateTime<Utc>, bool)> {
    let value = value.trim();
    if value.len() == 8 && !value.contains('T') {
        let date = NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
        let naive = date.and_hms_opt(0, 0, 0)?;
        return Some((local_to_utc(naive)?, true));
    }
    let utc = value.ends_with('Z');
    let core = value.trim_end_matches('Z');
    let naive = if core.contains('T') {
        if core.len() == 15 {
            NaiveDateTime::parse_from_str(core, "%Y%m%dT%H%M%S").ok()?
        } else if core.len() == 13 {
            NaiveDateTime::parse_from_str(core, "%Y%m%dT%H%M").ok()?
        } else {
            return None;
        }
    } else {
        return None;
    };
    let at = if utc {
        Utc.from_utc_datetime(&naive)
    } else {
        local_to_utc(naive)?
    };
    Some((at, false))
}

/// 解析 `DURATION`（ISO 8601 时长，如 `PT1H30M`、`P1D`）。
fn parse_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    let rest = value.strip_prefix('P')?;
    let mut total = Duration::zero();
    let mut number = String::new();
    let mut in_time = false;
    for ch in rest.chars() {
        match ch {
            'T' => in_time = true,
            '0'..='9' => number.push(ch),
            unit => {
                let amount: i64 = number.parse().ok()?;
                number.clear();
                let duration = match (unit, in_time) {
                    ('D', _) => Duration::days(amount),
                    ('H', true) => Duration::hours(amount),
                    ('M', true) => Duration::minutes(amount),
                    ('S', true) => Duration::seconds(amount),
                    _ => return None,
                };
                total = total + duration;
            }
        }
    }
    if number.is_empty() {
        Some(total)
    } else {
        None
    }
}

/// 本机时区下的「墙上时间」转 UTC；夏令时重叠区间取较早的一次。
fn local_to_utc(naive: NaiveDateTime) -> Option<DateTime<Utc>> {
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(at) => Some(at.with_timezone(&Utc)),
        LocalResult::Ambiguous(earliest, _) => Some(earliest.with_timezone(&Utc)),
        LocalResult::None => None,
    }
}

/// 导出时的时间格式：全天只写日期，其余一律写 UTC（带 `Z`），保证往返无歧义。
fn format_datetime(at: DateTime<Utc>, all_day: bool) -> String {
    if all_day {
        at.with_timezone(&Local).format("%Y%m%d").to_string()
    } else {
        at.format("%Y%m%dT%H%M%SZ").to_string()
    }
}

/// 按 RFC 5545 转义属性值：反斜杠、分号、逗号与换行都有特殊含义。
fn escape_text(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace('\n', "\\n")
}

/// 还原属性值里的转义序列。
fn unescape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') | Some('N') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// 写一行属性：先转义，再按 73 字节折行（续行前导空格占 1 字节，总长不超过 75）。
fn push_property(out: &mut String, name: &str, value: &str) {
    let line = format!("{}:{}", name, escape_text(value));
    out.push_str(&fold_line(&line));
    out.push_str("\r\n");
}

/// 写一行带参数的属性，如 `ATTENDEE;PARTSTAT=ACCEPTED;CN=张三:mailto:z@x`。
///
/// 属性值不转义（这里只用于 `mailto:` 地址），参数值里的分隔符会被剔除：
/// 分号、冒号、逗号在参数位置上会直接把整行结构拆坏。空参数值整段省略，
/// 避免写出 `CN=` 这种让解析器当成空名字的写法。
fn push_property_params(out: &mut String, name: &str, params: &[(&str, String)], value: &str) {
    let mut line = String::from(name);
    for (key, val) in params {
        let cleaned: String = val
            .chars()
            .filter(|ch| !matches!(ch, ';' | ':' | ',' | '\r' | '\n'))
            .collect();
        if cleaned.trim().is_empty() {
            continue;
        }
        line.push(';');
        line.push_str(key);
        line.push('=');
        line.push_str(cleaned.trim());
    }
    line.push(':');
    line.push_str(value);
    out.push_str(&fold_line(&line));
    out.push_str("\r\n");
}

/// 按 UTF-8 字节数折行，切点必须落在字符边界，否则中文会被切出乱码。
fn fold_line(line: &str) -> String {
    const LIMIT: usize = 73;
    if line.len() <= LIMIT {
        return line.to_string();
    }
    let mut result = String::new();
    let mut current = String::new();
    let mut current_len = 0usize;
    for ch in line.chars() {
        let width = ch.len_utf8();
        if current_len + width > LIMIT {
            result.push_str(&current);
            result.push_str("\r\n ");
            current.clear();
            current_len = 0;
        }
        current.push(ch);
        current_len += width;
    }
    result.push_str(&current);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().with_timezone(&Utc)
    }

    fn sample_ics() -> String {
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         BEGIN:VEVENT\r\n\
         UID:abc-123@example.com\r\n\
         DTSTART:20261214T020000Z\r\n\
         DTEND:20261214T030000Z\r\n\
         SUMMARY:项目评审\r\n\
         DESCRIPTION:第一行\\n第二行\r\n\
         LOCATION:会议室 A\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n"
            .to_string()
    }

    #[test]
    fn parse_basic_event() {
        let events = parse_ics(&sample_ics()).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.uid, "abc-123@example.com");
        assert_eq!(event.title, "项目评审");
        assert_eq!(event.description, "第一行\n第二行");
        assert_eq!(event.location, "会议室 A");
        assert_eq!(event.start_at, utc("2026-12-14T02:00:00Z"));
        assert_eq!(event.end_at, utc("2026-12-14T03:00:00Z"));
        assert!(!event.all_day);
    }

    #[test]
    fn parse_all_day_event() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:day-1\r\n\
                    DTSTART;VALUE=DATE:20261214\r\nDTEND;VALUE=DATE:20261215\r\n\
                    SUMMARY:全天\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = parse_ics(text).unwrap();
        assert!(events[0].all_day);
        // 全天事件的起止都在本机时区的零点，换算成 UTC 后仍相差整整一天
        assert_eq!(
            events[0].end_at - events[0].start_at,
            Duration::days(1),
            "全天事件必须正好覆盖一天"
        );
    }

    #[test]
    fn parse_folded_line_keeps_full_chinese_title() {
        // 折行发生在「张」与「三」之间，还原后标题必须是完整的三个字
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:fold-1\r\n\
                    DTSTART:20261214T010000Z\r\nDTEND:20261214T020000Z\r\n\
                    SUMMARY:张\r\n 三\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = parse_ics(text).unwrap();
        assert_eq!(events[0].title, "张三");
    }

    #[test]
    fn parse_duration_is_used_when_dtend_missing() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:dur-1\r\n\
                    DTSTART:20261214T010000Z\r\nDURATION:PT1H30M\r\n\
                    SUMMARY:带时长\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = parse_ics(text).unwrap();
        assert_eq!(events[0].end_at - events[0].start_at, Duration::minutes(90));
    }

    #[test]
    fn parse_negative_duration_falls_back_to_default() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:bad-1\r\n\
                    DTSTART:20261214T010000Z\r\nDTEND:20261214T000000Z\r\n\
                    SUMMARY:时间倒挂\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = parse_ics(text).unwrap();
        assert_eq!(events[0].end_at - events[0].start_at, Duration::hours(1));
    }

    #[test]
    fn parse_rejects_file_without_event() {
        let text = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nEND:VCALENDAR\r\n";
        assert!(matches!(parse_ics(text), Err(CalendarError::Empty)));
    }

    #[test]
    fn parse_unescapes_commas_and_backslashes() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:esc-1\r\n\
                    DTSTART:20261214T010000Z\r\nDTEND:20261214T020000Z\r\n\
                    SUMMARY:甲\\, 乙\\; 丙\r\nLOCATION:C\\\\Users\r\n\
                    END:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = parse_ics(text).unwrap();
        assert_eq!(events[0].title, "甲, 乙; 丙");
        assert_eq!(events[0].location, "C\\Users");
    }

    #[test]
    fn format_round_trips_through_parser() {
        let event = CalendarEvent {
            id: "evt-1".to_string(),
            title: "周会".to_string(),
            description: "同步进度".to_string(),
            location: "3F".to_string(),
            start_at: utc("2026-12-14T02:00:00Z"),
            end_at: utc("2026-12-14T03:00:00Z"),
            all_day: false,
            uid: "evt-1@swallowmail".to_string(),
            rrule: "FREQ=WEEKLY".to_string(),
            reminder_minutes: Some(15),
            source: "local".to_string(),
            created_at: utc("2026-12-01T00:00:00Z"),
            updated_at: utc("2026-12-01T00:00:00Z"),
        };
        let text = format_ics(&[event]);
        let parsed = parse_ics(&text).unwrap();
        assert_eq!(parsed[0].uid, "evt-1@swallowmail");
        assert_eq!(parsed[0].title, "周会");
        assert_eq!(parsed[0].start_at, utc("2026-12-14T02:00:00Z"));
        assert_eq!(parsed[0].end_at, utc("2026-12-14T03:00:00Z"));
        assert_eq!(parsed[0].rrule, "FREQ=WEEKLY");
    }

    #[test]
    fn format_folds_long_line_within_75_octets() {
        let long_title = "很长的标题".repeat(20);
        let event = CalendarEvent {
            id: "evt-2".to_string(),
            title: long_title.clone(),
            description: String::new(),
            location: String::new(),
            start_at: utc("2026-12-14T02:00:00Z"),
            end_at: utc("2026-12-14T03:00:00Z"),
            all_day: false,
            uid: "evt-2@swallowmail".to_string(),
            rrule: String::new(),
            reminder_minutes: None,
            source: "local".to_string(),
            created_at: utc("2026-12-01T00:00:00Z"),
            updated_at: utc("2026-12-01T00:00:00Z"),
        };
        let text = format_ics(&[event]);
        for line in text.split("\r\n") {
            assert!(line.len() <= 75, "折行后单行超过 75 字节: {}", line.len());
        }
        let parsed = parse_ics(&text).unwrap();
        assert_eq!(parsed[0].title, long_title, "折行后必须能完整还原标题");
    }

    #[test]
    fn format_all_day_writes_date_only() {
        let event = CalendarEvent {
            id: "evt-3".to_string(),
            title: "休假".to_string(),
            description: String::new(),
            location: String::new(),
            start_at: utc("2026-12-14T00:00:00Z"),
            end_at: utc("2026-12-15T00:00:00Z"),
            all_day: true,
            uid: "evt-3@swallowmail".to_string(),
            rrule: String::new(),
            reminder_minutes: None,
            source: "local".to_string(),
            created_at: utc("2026-12-01T00:00:00Z"),
            updated_at: utc("2026-12-01T00:00:00Z"),
        };
        let text = format_ics(&[event]);
        assert!(text.contains("DTSTART:2026"), "全天事件应只写日期");
        assert!(!text.contains("DTSTART:20261214T"), "全天事件不该带时分");
    }

    fn sample_invite() -> String {
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         PRODID:-//Example Corp.//CalDAV Client//EN\r\n\
         METHOD:REQUEST\r\n\
         BEGIN:VEVENT\r\n\
         UID:invite-1@example.com\r\n\
         SEQUENCE:3\r\n\
         DTSTART:20261214T020000Z\r\n\
         DTEND:20261214T030000Z\r\n\
         SUMMARY:季度评审\r\n\
         DESCRIPTION:带上季度数据\r\n\
         LOCATION:会议室 B\r\n\
         ORGANIZER;CN=李四:mailto:lisi@example.com\r\n\
         ATTENDEE;PARTSTAT=NEEDS-ACTION;CN=张三:mailto:zhangsan@example.com\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n"
            .to_string()
    }

    #[test]
    fn parse_invite_keeps_reply_fields() {
        let invite = parse_invite(&sample_invite()).unwrap();
        assert_eq!(invite.uid, "invite-1@example.com");
        assert_eq!(invite.method, "REQUEST");
        assert_eq!(invite.sequence, 3);
        assert_eq!(invite.summary, "季度评审");
        assert_eq!(invite.organizer_email, "lisi@example.com");
        assert_eq!(invite.organizer_name, "李四");
        assert_eq!(invite.start_at, utc("2026-12-14T02:00:00Z"));
        assert_eq!(invite.end_at, utc("2026-12-14T03:00:00Z"));
        assert!(!invite.all_day);
    }

    #[test]
    fn parse_invite_rejects_calendar_without_event() {
        let text = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:PUBLISH\r\nEND:VCALENDAR\r\n";
        assert!(matches!(parse_invite(text), Err(CalendarError::Empty)));
    }

    #[test]
    fn build_reply_carries_uid_sequence_and_partstat() {
        let invite = parse_invite(&sample_invite()).unwrap();
        let reply = build_invite_reply(
            &invite,
            "张三",
            "zhangsan@example.com",
            "accepted",
            utc("2026-12-13T00:00:00Z"),
        )
        .unwrap();
        assert!(reply.contains("METHOD:REPLY"), "回复必须声明 iTIP 方法");
        assert!(reply.contains("UID:invite-1@example.com"));
        assert!(reply.contains("SEQUENCE:3"));
        assert!(reply.contains("PARTSTAT=ACCEPTED"), "出席状态要写成大写");
        assert!(reply.contains("mailto:lisi@example.com"), "收件人应为组织者");
        assert!(reply.contains("CN=张三"));
        assert!(reply.ends_with("END:VCALENDAR\r\n"), "报文必须以 END 收尾");
    }

    #[test]
    fn build_reply_requires_organizer_and_uid() {
        let mut invite = parse_invite(&sample_invite()).unwrap();
        invite.organizer_email.clear();
        assert!(matches!(
            build_invite_reply(&invite, "", "a@b.c", "declined", utc("2026-12-13T00:00:00Z")),
            Err(CalendarError::MissingOrganizer)
        ));
    }

    #[test]
    fn build_reply_round_trips_through_invite_parser() {
        // 回复报文必须能被同一套解析器读回，否则邮件里的邀请与回复口径会漂移
        let invite = parse_invite(&sample_invite()).unwrap();
        let reply = build_invite_reply(
            &invite,
            "张三",
            "zhangsan@example.com",
            "tentative",
            utc("2026-12-13T00:00:00Z"),
        )
        .unwrap();
        let parsed = parse_invite(&reply).unwrap();
        assert_eq!(parsed.uid, invite.uid);
        assert_eq!(parsed.sequence, invite.sequence);
        assert_eq!(parsed.start_at, invite.start_at);
        assert_eq!(parsed.organizer_email, invite.organizer_email);
    }
}