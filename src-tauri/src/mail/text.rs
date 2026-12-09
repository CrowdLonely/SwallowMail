//! 纯文本处理工具。
//!
//! 这里的函数不依赖数据库、网络或 Tauri 运行时，属于「输入字符串 -> 输出字符串」的纯函数，
//! 因此可以完整地做单元测试：主题归一化、预览截断、HTML 清洗与 LIKE 转义。

use std::sync::OnceLock;

use regex::Regex;

/// 邮件列表预览的最大字符数（按 Unicode 字符计数，不是字节数）。
pub const PREVIEW_MAX_CHARS: usize = 200;

/// 主题里可能出现的回复/转发前缀，比较时忽略大小写。
///
/// 英文前缀同时列出半角与全角冒号：中文输入法打出的 `Re：` 用全角冒号，
/// 只认半角时同一会话的回复会归不进同一线程，表现为「有时合并、有时不合并」。
/// 前端 `MailList.tsx` 的 `SUBJECT_PREFIXES` 必须与这里逐项一致。
const SUBJECT_PREFIXES: [&str; 14] = [
    "re:",
    "re：",
    "fw:",
    "fw：",
    "fwd:",
    "fwd：",
    "aw:",
    "aw：",
    "回复:",
    "回复：",
    "答复:",
    "答复：",
    "转发:",
    "转发：",
];

/// 按字符比较前缀并忽略 ASCII 大小写，返回剩余部分。
fn strip_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let mut rest_start = 0usize;
    let mut cursor = input.char_indices();
    for prefix_char in prefix.chars() {
        let (idx, ch) = cursor.next()?;
        if !ch.eq_ignore_ascii_case(&prefix_char) {
            return None;
        }
        rest_start = idx + ch.len_utf8();
    }
    Some(&input[rest_start..])
}

/// 归一化邮件主题：去掉重复出现的 `Re:` / `Fwd:` / `回复:` / `转发:` 前缀。
///
/// 旧实现只 `trim_start_matches` 一次且大小写敏感，`Re: Re: Fwd: 你好` 会残留 `Re: 你好`，
/// 导致会话线程被拆散。这里改为循环剥离、忽略大小写，并同时支持中英文冒号。
pub fn normalize_subject(subject: &str) -> String {
    let mut current = subject.trim();
    'outer: loop {
        for prefix in SUBJECT_PREFIXES {
            if let Some(rest) = strip_prefix_ignore_case(current, prefix) {
                current = rest.trim_start();
                continue 'outer;
            }
        }
        return current.to_string();
    }
}

/// 截断预览文本，超长时追加省略号。
///
/// 旧实现用 `chars().take(200)` 截取却用 `text.len() > 200`（字节数）判断是否省略，
/// 中文邮件 60 多个字就可能只剩 3 个字节的余量判断错误，出现「字数没超却加了省略号」。
pub fn truncate_preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// 合并连续空白并去掉首尾空白，用于生成单行预览。
pub fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_was_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch);
            last_was_space = false;
        }
    }
    out.trim().to_string()
}

/// 把附件名清理成可安全落盘的文件名。
///
/// 附件名来自远端邮件，可能带路径分隔符或 `..`，直接拼进临时目录会被写到目录外；
/// 同时 Windows 文件名不允许 `: * ? " < > |` 这些字符。
pub fn sanitize_filename(filename: &str) -> String {
    let base = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|ch| match ch {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').trim().to_string();
    if cleaned.is_empty() {
        "attachment".to_string()
    } else {
        cleaned
    }
}

fn regex(pattern: &'static str) -> &'static Regex {
    // 每个 pattern 只编译一次：旧实现每次调用都 `Regex::new`，同步 50 封邮件会编译上百次。
    static CACHE: OnceLock<
        std::sync::Mutex<std::collections::HashMap<&'static str, &'static Regex>>,
    > = OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(re) = guard.get(pattern) {
        return re;
    }
    let compiled: &'static Regex =
        Box::leak(Box::new(Regex::new(pattern).expect("内置正则必须合法")));
    guard.insert(pattern, compiled);
    compiled
}

fn re_script() -> &'static Regex {
    regex(r"(?is)<script[^>]*>.*?</script>")
}

fn re_style() -> &'static Regex {
    regex(r"(?is)<style[^>]*>.*?</style>")
}

fn re_comment() -> &'static Regex {
    regex(r"(?s)<!--.*?-->")
}

fn re_break() -> &'static Regex {
    regex(r"(?i)<\s*(br|/p|/div|/tr|/li|/h[1-6])\s*/?\s*>")
}

fn re_tag() -> &'static Regex {
    regex(r"(?s)<[^>]*>")
}

fn re_entity() -> &'static Regex {
    regex(r"&(?:#(\d+)|#[xX]([0-9a-fA-F]+)|([a-zA-Z][a-zA-Z0-9]*));")
}

/// 从纯文本生成预览：清洗 HTML、合并空白、按字符截断。
pub fn build_preview(text: &str, max_chars: usize) -> String {
    truncate_preview(&collapse_whitespace(text), max_chars)
}

/// 解码常见的 HTML 实体（具名、十进制、十六进制）。
pub fn decode_html_entities(input: &str) -> String {
    re_entity()
        .replace_all(input, |caps: &regex::Captures<'_>| {
            if let Some(dec) = caps.get(1) {
                return u32::from_str_radix(dec.as_str(), 10)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| caps[0].to_string());
            }
            if let Some(hex) = caps.get(2) {
                return u32::from_str_radix(hex.as_str(), 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| caps[0].to_string());
            }
            let name = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let decoded = match name {
                "amp" => "&",
                "lt" => "<",
                "gt" => ">",
                "quot" => "\"",
                "apos" => "'",
                "nbsp" => " ",
                "copy" => "©",
                "reg" => "®",
                "hellip" => "…",
                "mdash" => "—",
                "ndash" => "–",
                "lsquo" => "‘",
                "rsquo" => "’",
                "ldquo" => "“",
                "rdquo" => "”",
                _ => return caps[0].to_string(),
            };
            decoded.to_string()
        })
        .into_owned()
}

/// 把 HTML 转成可读纯文本：丢弃脚本/样式/注释，块级标签补空格，解码实体。
pub fn strip_html(html: &str) -> String {
    let without_comments = re_comment().replace_all(html, " ");
    let without_script = re_script().replace_all(&without_comments, " ");
    let without_style = re_style().replace_all(&without_script, " ");
    let with_breaks = re_break().replace_all(&without_style, " ");
    let without_tags = re_tag().replace_all(&with_breaks, " ");
    collapse_whitespace(&decode_html_entities(&without_tags))
}

/// 邮件 HTML 白名单清洗器。
///
/// 旧实现是「黑名单正则」：删 `<script>`、`on*`、`javascript:`。
/// 正则做 HTML 解析天然脆弱（大小写、实体、畸形标签都能绕过），
/// 现在改用 `ammonia` 按 HTML5 解析后只保留白名单标签/属性，属于纵深防御。
fn html_sanitizer() -> &'static ammonia::Builder<'static> {
    static SANITIZER: OnceLock<ammonia::Builder<'static>> = OnceLock::new();
    SANITIZER.get_or_init(|| {
        let mut builder = ammonia::Builder::default();
        builder
            // 邮件排版几乎全靠内联样式与表格属性；iframe 已经隔离了脚本执行。
            .add_generic_attributes(&[
                "style",
                "width",
                "height",
                "align",
                "valign",
                "bgcolor",
                "border",
                "cellpadding",
                "cellspacing",
                "colspan",
                "rowspan",
                "face",
                "color",
                "size",
            ])
            // 允许 cid: 内嵌图片；data: 不放行，避免钓鱼链接。
            .url_schemes(
                ["http", "https", "mailto", "ftp", "tel", "cid"]
                    .into_iter()
                    .collect(),
            )
            .link_rel(Some("noopener noreferrer nofollow"));
        builder
    })
}

/// 清洗邮件 HTML：只保留白名单标签/属性，移除脚本、事件属性、伪协议与 meta refresh。
///
/// 前端虽然用 sandbox iframe 渲染，这里仍然做一次服务端兜底，避免清洗逻辑只存在于客户端。
pub fn sanitize_html(html: &str) -> String {
    html_sanitizer().clean(html).to_string()
}

/// 转义 SQL `LIKE` 中的通配符，配合 `ESCAPE '\'` 使用。
///
/// 旧实现直接 `format!("%{}%", query)`，用户搜索 `%` 或 `_` 时会退回全表匹配。
pub fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// 按扩展名推断附件的 MIME 类型。
///
/// 拖拽进来的本地文件没有浏览器给的 `File.type`，只能靠扩展名猜；
/// 猜不到就退回 `application/octet-stream`，让收件端按二进制处理，而不是瞎猜成文本。
pub fn guess_content_type(filename: &str) -> String {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = match ext.as_str() {
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "zip" => "application/zip",
        "rar" => "application/vnd.rar",
        "7z" => "application/x-7z-compressed",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    };
    mime.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guess_content_type_maps_common_extensions() {
        assert_eq!(guess_content_type("报告.pdf"), "application/pdf");
        assert_eq!(guess_content_type("数据.CSV"), "text/csv");
        assert_eq!(guess_content_type("照片.jpeg"), "image/jpeg");
        assert_eq!(guess_content_type("表格.xlsx"),
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet");
    }

    #[test]
    fn guess_content_type_falls_back_to_binary() {
        assert_eq!(guess_content_type("未知格式.qqq"), "application/octet-stream");
        assert_eq!(guess_content_type("没有扩展名"), "application/octet-stream");
        // 点号在目录名里不算扩展名，只有最后一段点号才算
        assert_eq!(guess_content_type("a.b/c"), "application/octet-stream");
    }

    #[test]
    fn normalize_subject_strips_single_prefix() {
        assert_eq!(normalize_subject("Re: 项目周报"), "项目周报");
        assert_eq!(normalize_subject("Fwd: 项目周报"), "项目周报");
    }

    #[test]
    fn normalize_subject_strips_repeated_and_mixed_prefixes() {
        assert_eq!(normalize_subject("Re: Re: Fwd: 项目周报"), "项目周报");
        assert_eq!(normalize_subject("RE: FW: RE: 项目周报"), "项目周报");
        assert_eq!(normalize_subject("回复: 转发: 项目周报"), "项目周报");
        assert_eq!(normalize_subject("回复：转发：项目周报"), "项目周报");
        assert_eq!(normalize_subject("  Re:   项目周报  "), "项目周报");
    }

    #[test]
    fn normalize_subject_keeps_plain_subject() {
        assert_eq!(normalize_subject("项目周报"), "项目周报");
        assert_eq!(normalize_subject(""), "");
        // 不是前缀的 "Re" 不能误删
        assert_eq!(normalize_subject("Read: 说明"), "Read: 说明");
    }

    #[test]
    fn normalize_subject_strips_fullwidth_colon_prefixes() {
        // 中文输入法打出的全角冒号前缀必须和半角一样被剥离，否则同一会话会被拆成多个线程
        assert_eq!(normalize_subject("Re：项目周报"), "项目周报");
        assert_eq!(normalize_subject("RE：项目周报"), "项目周报");
        assert_eq!(normalize_subject("Fwd：项目周报"), "项目周报");
        assert_eq!(normalize_subject("答复：项目周报"), "项目周报");
        assert_eq!(normalize_subject("Re：答复：项目周报"), "项目周报");
    }

    #[test]
    fn sanitize_filename_strips_path_and_illegal_chars() {
        assert_eq!(sanitize_filename("报告.pdf"), "报告.pdf");
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename(r"C:\Windows\a.txt"), "a.txt");
        assert_eq!(sanitize_filename("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize_filename(".."), "attachment");
        assert_eq!(sanitize_filename("   "), "attachment");
        assert_eq!(sanitize_filename(""), "attachment");
    }

    #[test]
    fn truncate_preview_counts_characters_not_bytes() {
        let cjk = "中".repeat(300);
        let truncated = truncate_preview(&cjk, 200);
        assert_eq!(truncated.chars().count(), 201); // 200 个字符 + 省略号
        assert!(truncated.ends_with('…'));

        let short_cjk = "中".repeat(200);
        assert_eq!(truncate_preview(&short_cjk, 200), short_cjk);
        assert!(!truncate_preview(&short_cjk, 200).ends_with('…'));
    }

    #[test]
    fn truncate_preview_handles_empty_and_exact_boundary() {
        assert_eq!(truncate_preview("", 10), "");
        assert_eq!(truncate_preview("abc", 10), "abc");
        assert_eq!(truncate_preview("abcd", 4), "abcd");
        assert_eq!(truncate_preview("abcde", 4), "abcd…");
    }

    #[test]
    fn collapse_whitespace_trims_and_merges() {
        assert_eq!(collapse_whitespace("  a \r\n\t b  "), "a b");
        assert_eq!(collapse_whitespace("\n\n"), "");
    }

    #[test]
    fn build_preview_uses_cleaned_single_line_text() {
        assert_eq!(build_preview("  第一行\n\n第二行  ", 100), "第一行 第二行");
        let long = "字".repeat(300);
        assert!(build_preview(&long, 200).ends_with('…'));
    }

    #[test]
    fn strip_html_removes_tags_scripts_and_decodes_entities() {
        let html = "<html><head><style>p{color:red}</style></head><body>\
                    <p>你好 <b>世界</b></p><script>alert(1)</script><div>a &amp; b&nbsp;c</div></body></html>";
        let text = strip_html(html);
        assert!(text.contains("你好 世界"), "实际输出: {}", text);
        assert!(text.contains("a & b c"), "实际输出: {}", text);
        assert!(!text.contains("alert"), "脚本内容不应出现在预览里");
        assert!(!text.contains("color:red"));
        assert!(!text.contains('<'));
    }

    #[test]
    fn strip_html_keeps_unknown_entity_untouched() {
        assert_eq!(strip_html("&unknown;"), "&unknown;");
    }

    #[test]
    fn decode_html_entities_supports_named_decimal_and_hex() {
        assert_eq!(decode_html_entities("a &amp; b &lt;c&gt;"), "a & b <c>");
        assert_eq!(decode_html_entities("&#65;&#x4E2D;"), "A中");
        assert_eq!(decode_html_entities("&nbsp;"), " ");
        assert_eq!(decode_html_entities("&bogus;"), "&bogus;");
    }

    #[test]
    fn sanitize_html_strips_scripts_and_event_handlers() {
        let dirty = r#"<div onclick="steal()" onmouseover='x()'>hi</div>
                       <script>alert(1)</script>
                       <a href="javascript:alert(2)">link</a>
                       <img src=x onerror=alert(3)>"#;
        let clean = sanitize_html(dirty);
        assert!(
            !clean.to_lowercase().contains("script"),
            "实际输出: {}",
            clean
        );
        assert!(!clean.contains("onclick"), "实际输出: {}", clean);
        assert!(!clean.contains("onmouseover"), "实际输出: {}", clean);
        assert!(!clean.contains("onerror"), "实际输出: {}", clean);
        assert!(
            !clean.to_lowercase().contains("javascript:"),
            "实际输出: {}",
            clean
        );
        assert!(clean.contains("hi"));
        assert!(clean.contains("link"));
    }

    #[test]
    fn sanitize_html_drops_meta_refresh() {
        let clean =
            sanitize_html(r#"<meta http-equiv="refresh" content="0;url=http://x"><p>ok</p>"#);
        assert!(!clean.to_lowercase().contains("meta"));
        assert!(clean.contains("<p>ok</p>"));
    }

    #[test]
    fn escape_like_escapes_wildcards_and_backslash() {
        assert_eq!(escape_like("100%"), "100\\%");
        assert_eq!(escape_like("a_b"), "a\\_b");
        assert_eq!(escape_like("c:\\path"), "c:\\\\path");
        assert_eq!(escape_like("普通查询"), "普通查询");
    }
}