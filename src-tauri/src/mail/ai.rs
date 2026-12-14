//! AI 助手：邮件摘要与翻译。
//!
//! 只做纯函数：拼请求地址、拼对话消息、解析响应、截断正文。
//! 真正的 HTTP 请求在 `commands.rs` 编排——`mail/` 下除 `oauth.rs` 外不碰网络，
//! 这样才能在没有凭据、没有网络的单测里覆盖全部解析分支。

use serde_json::{json, Value};

use crate::mail::model::MailMessage;
use crate::mail::text;

/// 送给模型的正文上限（按字符计）。
///
/// 邮件正文动辄几万字，整段塞进去既超上下文也烧钱；摘要与翻译只需要正文主干。
/// 6000 字符大致相当于 3 到 4 千个 token，够覆盖一封长邮件，又在常见模型窗口内。
pub const MAX_INPUT_CHARS: usize = 6000;

/// 翻译目标语言。前端只传 `zh` / `en`，其余值在命令层拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslateTarget {
    Chinese,
    English,
}

impl TranslateTarget {
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "zh" => Some(Self::Chinese),
            "en" => Some(Self::English),
            _ => None,
        }
    }

    /// 写进提示词的语言名，用该语言自己的写法，模型据此理解更稳。
    pub fn label(self) -> &'static str {
        match self {
            Self::Chinese => "简体中文",
            Self::English => "English",
        }
    }
}

/// 一次 AI 任务的类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiTask {
    Summary,
    Translate(TranslateTarget),
}

/// AI 链路错误。与 `CalendarError` 同层：命令层用 `#[from]` 直接转换。
#[derive(Debug, thiserror::Error)]
pub enum AiError {
    #[error("AI 助手未启用，请先在设置中配置并开启")]
    NotConfigured,
    #[error("AI 请求失败: {0}")]
    Network(String),
    #[error("AI 服务返回错误: {0}")]
    Api(String),
    #[error("AI 响应解析失败: {0}")]
    Parse(String),
}

const SUMMARY_SYSTEM: &str = "你是一个邮件摘要助手。请用简体中文把邮件压缩成 3 到 5 条要点，\
每条一行、以「- 」开头。只写原文里有的信息，不要复述签名、免责声明与页脚。";

/// 把用户填的 `base_url` 补成完整的 chat completions 地址。
///
/// 用户可能填三种形态：`https://api.openai.com`、`https://api.openai.com/v1`、
/// `https://api.openai.com/v1/chat/completions`。三种都要能用，否则用户填错一次
/// 看到的就是 404，排查成本全落在用户身上。
pub fn chat_completions_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return String::new();
    }
    if base.ends_with("/chat/completions") {
        return base.to_string();
    }
    if base.ends_with("/v1") {
        return format!("{}/chat/completions", base);
    }
    format!("{}/v1/chat/completions", base)
}

/// OpenAI 兼容的请求体。`stream` 固定 false：摘要与翻译是一次性结果，
/// 流式要额外开事件通道，收益不抵复杂度。
pub fn build_request_body(model: &str, system: &str, user: &str) -> Value {
    json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ],
        "temperature": 0.3,
        "stream": false
    })
}

/// 解析 `/chat/completions` 的响应，取出第一条候选的正文。
///
/// 兼容两种 `content` 形态：字符串（OpenAI 及多数兼容实现）与
/// 分段数组（部分实现在多模态或新版接口里返回 `[{"type":"text","text":"..."}]`）。
pub fn parse_chat_response(raw: &str) -> Result<String, AiError> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|e| AiError::Parse(format!("响应不是合法 JSON: {}", e)))?;

    // 出错时多数服务把信息放在 `error.message`，也有放在顶层 `message` 的
    if let Some(message) = value
        .pointer("/error/message")
        .or_else(|| value.get("message"))
        .and_then(|v| v.as_str())
    {
        return Err(AiError::Api(message.to_string()));
    }

    let content = value
        .pointer("/choices/0/message/content")
        .and_then(|v| match v {
            Value::String(text) => Some(text.clone()),
            Value::Array(parts) => Some(
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .unwrap_or_default();

    let content = content.trim().to_string();
    if content.is_empty() {
        return Err(AiError::Parse("响应中没有正文内容".to_string()));
    }
    Ok(content)
}

/// 按字符截断正文，超长时补一行说明。
///
/// 不能用字节截断：中文邮件的字符数与字节数差三倍，按字节切会得到乱码或半截句子。
pub fn truncate_for_ai(text: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(MAX_INPUT_CHARS).collect();
    if chars.next().is_some() {
        format!("{}\n……（正文过长，已截断）", head)
    } else {
        head
    }
}

/// 把正文规整成适合送模型的样子：去掉行尾空白，连续空行压成一个。
///
/// 邮件正文里常有一长串空行（HTML 转换产物），直接送会白白占掉截断额度。
fn normalize_body(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_lines = 0usize;
    for line in text.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank_lines += 1;
            if blank_lines > 1 {
                continue;
            }
        } else {
            blank_lines = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

/// 从邮件里取出要送给模型的正文。
///
/// 优先 `body_text`；只有 HTML 时先剥标签；两者都没有时退回预览。
/// 预览很短，摘要质量会下降，但比直接报「正文为空」更符合用户预期。
pub fn message_body(message: &MailMessage) -> String {
    let raw = match message
        .body_text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        Some(text) => text.to_string(),
        None => message
            .body_html
            .as_deref()
            .filter(|html| !html.trim().is_empty())
            .map(text::strip_html)
            .unwrap_or_else(|| message.preview.clone()),
    };
    normalize_body(&raw)
}

/// 按任务拼出 `(system, user)` 两条消息。
pub fn build_prompts(task: AiTask, subject: &str, body: &str) -> (String, String) {
    let body = truncate_for_ai(&normalize_body(body));
    match task {
        AiTask::Summary => (
            SUMMARY_SYSTEM.to_string(),
            format!("主题：{}\n\n正文：\n{}", subject.trim(), body),
        ),
        AiTask::Translate(target) => (
            format!(
                "你是专业的邮件翻译。把下面的邮件正文翻译成{}，保留段落与列表结构，\
                 只输出译文，不要解释、不要添加原文没有的内容。",
                target.label()
            ),
            body,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::model::MailAddress;

    fn message(body_text: Option<&str>, body_html: Option<&str>) -> MailMessage {
        MailMessage {
            id: "m1".to_string(),
            account_id: "acc".to_string(),
            folder: "INBOX".to_string(),
            uid: 1,
            subject: "季度汇报".to_string(),
            from: vec![MailAddress {
                name: Some("张三".to_string()),
                address: "zhangsan@example.com".to_string(),
            }],
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            date: None,
            flags: Vec::new(),
            is_read: false,
            is_flagged: false,
            has_attachments: false,
            preview: "预览内容".to_string(),
            body_text: body_text.map(str::to_string),
            body_html: body_html.map(str::to_string),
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
    fn chat_url_accepts_three_base_shapes() {
        assert_eq!(
            chat_completions_url("https://api.openai.com"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(chat_completions_url("   "), "");
    }

    #[test]
    fn parse_response_reads_first_choice() {
        let raw = r#"{"choices":[{"message":{"role":"assistant","content":"- 要点一\n- 要点二"}}]}"#;
        assert_eq!(parse_chat_response(raw).unwrap(), "- 要点一\n- 要点二");
    }

    #[test]
    fn parse_response_joins_array_content() {
        let raw = r#"{"choices":[{"message":{"content":[{"type":"text","text":"第一段"},{"type":"text","text":"第二段"}]}}]}"#;
        assert_eq!(parse_chat_response(raw).unwrap(), "第一段第二段");
    }

    #[test]
    fn parse_response_surfaces_api_error() {
        let raw = r#"{"error":{"message":"Invalid API key"}}"#;
        let err = parse_chat_response(raw).unwrap_err();
        assert!(matches!(err, AiError::Api(ref text) if text.contains("Invalid API key")));
    }

    #[test]
    fn parse_response_rejects_empty_and_malformed() {
        assert!(matches!(
            parse_chat_response(r#"{"choices":[]}"#).unwrap_err(),
            AiError::Parse(_)
        ));
        assert!(matches!(
            parse_chat_response("not json").unwrap_err(),
            AiError::Parse(_)
        ));
    }

    #[test]
    fn truncation_counts_chars_and_marks_cut() {
        let text = "中".repeat(MAX_INPUT_CHARS + 10);
        let out = truncate_for_ai(&text);
        assert!(out.starts_with(&"中".repeat(MAX_INPUT_CHARS)));
        assert!(out.contains("已截断"));
        // 未超限时不能凭空加说明
        let short = "短正文";
        assert_eq!(truncate_for_ai(short), short);
    }

    #[test]
    fn normalize_collapses_blank_line_runs() {
        assert_eq!(normalize_body("第一段\n\n\n\n第二段\n\n"), "第一段\n\n第二段");
    }

    #[test]
    fn message_body_prefers_text_then_strips_html() {
        let with_text = message(Some("纯文本正文"), Some("<p>HTML 正文</p>"));
        assert_eq!(message_body(&with_text), "纯文本正文");

        let html_only = message(None, Some("<p>只有 <b>HTML</b></p>"));
        assert_eq!(message_body(&html_only), "只有 HTML");

        let empty = message(Some("   "), None);
        assert_eq!(message_body(&empty), "预览内容");
    }

    #[test]
    fn summary_prompt_carries_subject_and_body() {
        let (system, user) = build_prompts(AiTask::Summary, "季度汇报", "本周完成三件事");
        assert!(system.contains("邮件摘要助手"));
        assert!(user.contains("季度汇报"));
        assert!(user.contains("本周完成三件事"));
    }

    #[test]
    fn translate_prompt_names_target_language() {
        let (system, _) = build_prompts(
            AiTask::Translate(TranslateTarget::English),
            "主题",
            "正文",
        );
        assert!(system.contains("English"));
        assert!(!system.contains("简体中文"));

        let (system, _) = build_prompts(
            AiTask::Translate(TranslateTarget::Chinese),
            "主题",
            "正文",
        );
        assert!(system.contains("简体中文"));
    }

    #[test]
    fn translate_target_keys_match_frontend() {
        assert_eq!(TranslateTarget::from_key("zh"), Some(TranslateTarget::Chinese));
        assert_eq!(TranslateTarget::from_key("en"), Some(TranslateTarget::English));
        assert_eq!(TranslateTarget::from_key("fr"), None);
    }

    #[test]
    fn request_body_shape_is_openai_compatible() {
        let body = build_request_body("gpt-4o-mini", "sys", "usr");
        assert_eq!(body["model"], "gpt-4o-mini");
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["content"], "usr");
    }
}