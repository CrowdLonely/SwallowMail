//! 附件正文抽取：把 PDF / DOCX 里的文字取出来，供全文检索命中附件内容。
//!
//! 纯函数模块，不读写数据库、不发网络请求、不依赖 Tauri 运行时；
//! 输入是已经拿到的附件字节，输出是压缩空白后的一段可检索文本。

use crate::mail::text::collapse_whitespace;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::io::{Cursor, Read};

/// 单个附件参与检索的文本上限，防止几百页的 PDF 把数据库撑大。
const MAX_CHARS_PER_ATTACHMENT: usize = 20_000;
/// 一封邮件的附件文本总上限。
const MAX_CHARS_PER_MESSAGE: usize = 60_000;
/// 超过该大小的附件直接跳过：解析耗时与内存都会失控。
const MAX_BYTES_PER_ATTACHMENT: usize = 10 * 1024 * 1024;
/// DOCX 里 `word/document.xml` 解压后的上限：zip 的压缩比可以极高，
/// 不设上限时一个几十 KB 的压缩包能解出 GB 级文本，直接把内存打满。
const MAX_DOCX_XML_BYTES: u64 = 20 * 1024 * 1024;

/// 可抽取正文的附件类型。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum ExtractKind {
    Pdf,
    Docx,
}

/// 按 MIME 类型优先、扩展名兜底判定可抽取类型。
///
/// 两个都要看：邮件里存在 `application/octet-stream` 的附件（服务商没给出准确类型），
/// 也有类型正确但文件名缺扩展名的情况，只看一个会漏掉另一半。
fn detect_kind(filename: &str, content_type: &str) -> Option<ExtractKind> {
    let lower_name = filename.to_ascii_lowercase();
    let lower_type = content_type.to_ascii_lowercase();
    if lower_type.starts_with("application/pdf") || lower_name.ends_with(".pdf") {
        return Some(ExtractKind::Pdf);
    }
    if lower_type.starts_with(
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ) || lower_name.ends_with(".docx")
    {
        return Some(ExtractKind::Docx);
    }
    None
}

/// 抽取单个附件的可检索文本。
///
/// 格式不支持、抽取失败、内容为空或体积超限时一律返回 `None`：
/// 抽取是检索的增强项，失败不能让正文解析连带失败。
pub fn extract_text(filename: &str, content_type: &str, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES_PER_ATTACHMENT {
        return None;
    }
    let raw = match detect_kind(filename, content_type)? {
        ExtractKind::Pdf => pdf_text(bytes)?,
        ExtractKind::Docx => docx_text(bytes)?,
    };
    let normalized = collapse_whitespace(&raw);
    if normalized.is_empty() {
        return None;
    }
    Some(normalized.chars().take(MAX_CHARS_PER_ATTACHMENT).collect())
}

/// 把一封邮件里所有附件的文本拼成一列可检索内容，总量超限时截断。
pub fn join_texts(texts: &[String]) -> String {
    let joined = texts
        .iter()
        .filter(|text| !text.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    joined.chars().take(MAX_CHARS_PER_MESSAGE).collect()
}

/// pdf-extract 内部大量 unwrap，遇到畸形 PDF 会 panic。
///
/// 必须隔离：一个坏附件不该让整条正文解析链路崩掉，同步线程更不能被打死。
fn pdf_text(bytes: &[u8]) -> Option<String> {
    std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(bytes))
        .ok()?
        .ok()
}

/// DOCX 是 zip 包，正文在 `word/document.xml`。
fn docx_text(bytes: &[u8]) -> Option<String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let entry = archive.by_name("word/document.xml").ok()?;
    if entry.size() > MAX_DOCX_XML_BYTES {
        return None;
    }
    let mut xml = String::new();
    // 压缩包头部声明的大小可以被伪造，读取时按同一上限再硬截断一次。
    entry.take(MAX_DOCX_XML_BYTES).read_to_string(&mut xml).ok()?;
    Some(document_xml_to_text(&xml))
}

/// 从 `word/document.xml` 里抽 `<w:t>` 的文字，段落与制表符折成空格。
///
/// 只认元素本地名（`local_name`）而不匹配 `w:` 前缀：前缀由命名空间声明决定，
/// 不同生成器写出来的前缀并不固定。
fn document_xml_to_text(xml: &str) -> String {
    let mut reader = Reader::from_str(xml);
    let mut out = String::with_capacity(xml.len() / 4);
    let mut in_text = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                if event.local_name().as_ref() == "t" {
                    in_text = true;
                }
            }
            Ok(Event::End(event)) => {
                let name = event.local_name();
                if name.as_ref() == "t" {
                    in_text = false;
                } else if name.as_ref() == "p" {
                    out.push(' ');
                }
            }
            Ok(Event::Empty(event)) => match event.local_name().as_ref() {
                "tab" | "br" | "cr" => out.push(' '),
                _ => {}
            },
            Ok(Event::Text(event)) => {
                if in_text {
                    // 必须先把内容绑定到局部变量再解引用：xml10_content 可能返回新分配的
                    // Cow，直接对临时值取 as_ref() 会借用已析构的内存，编译期即报错。
                    let content = event.xml10_content();
                    if let Ok(text) = quick_xml::escape::unescape(content.as_ref()) {
                        out.push_str(&text);
                    }
                }
            }
            Ok(Event::GeneralRef(event)) => {
                if in_text {
                    // 字符引用（&#65;）走 resolve_char_ref，命名实体只认 XML 预定义的五个；
                    // 自定义 DTD 实体在 DOCX 里不该出现，丢弃比猜更安全。
                    let name = event.xml10_content();
                    let ch = event
                        .resolve_char_ref()
                        .ok()
                        .flatten()
                        .or_else(|| predefined_entity(name.as_ref()));
                    if let Some(ch) = ch {
                        out.push(ch);
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// 还原 XML 预定义实体；其他实体（如自定义 DTD 实体）直接丢弃。
fn predefined_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn detect_kind_prefers_content_type_then_extension() {
        assert_eq!(
            detect_kind("报告.pdf", "application/pdf"),
            Some(ExtractKind::Pdf)
        );
        assert_eq!(
            detect_kind("报告.pdf", "application/octet-stream"),
            Some(ExtractKind::Pdf)
        );
        assert_eq!(
            detect_kind(
                "合同.docx",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            ),
            Some(ExtractKind::Docx)
        );
        // .doc 是老式二进制格式，与 .docx 的 zip 结构完全不同，不能当成 DOCX 处理
        assert_eq!(detect_kind("合同.doc", "application/msword"), None);
        assert_eq!(detect_kind("图片.png", "image/png"), None);
    }

    #[test]
    fn document_xml_to_text_extracts_run_text_and_breaks_paragraphs() {
        let xml = r#"<?xml version="1.0"?>
            <w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
              <w:body>
                <w:p><w:r><w:t>季度报表</w:t></w:r><w:r><w:t>说明</w:t></w:r></w:p>
                <w:p><w:r><w:t>金额 &amp; 明细</w:t></w:r></w:p>
              </w:body>
            </w:document>"#;
        let text = document_xml_to_text(xml);
        assert!(text.contains("季度报表说明"), "同一段落内的多个 run 要拼起来");
        assert!(text.contains("金额 & 明细"), "预定义实体要还原成字符");
    }

    #[test]
    fn docx_text_reads_document_xml_from_zip() {
        let mut buffer = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(Cursor::new(&mut buffer));
            writer
                .start_file(
                    "word/document.xml",
                    SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
                )
                .unwrap();
            writer
                .write_all(
                    r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>项目预算</w:t></w:r></w:p></w:body></w:document>"#
                        .as_bytes(),
                )
                .unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(docx_text(&buffer).as_deref().map(str::trim), Some("项目预算"));
    }

    #[test]
    fn extract_text_skips_unsupported_and_oversized_attachments() {
        assert_eq!(
            extract_text("图片.png", "image/png", &[1, 2, 3]),
            None,
            "不支持的格式不该产出文本"
        );
        assert_eq!(extract_text("a.pdf", "application/pdf", &[]), None, "空文件跳过");
        let oversized = vec![0u8; MAX_BYTES_PER_ATTACHMENT + 1];
        assert_eq!(
            extract_text("a.pdf", "application/pdf", &oversized),
            None,
            "超过体积上限的附件跳过抽取"
        );
    }

    #[test]
    fn extract_text_does_not_panic_on_corrupt_pdf() {
        // pdf-extract 面对畸形字节会 panic，这条用例保证异常被隔离成 None
        assert_eq!(
            extract_text("坏文件.pdf", "application/pdf", b"%PDF-1.4 garbage"),
            None
        );
    }

    #[test]
    fn extract_text_skips_docx_with_oversized_document_xml() {
        // 解压后超过上限的 document.xml 必须整体跳过：否则压缩包能撑爆内存
        let body = "字".repeat((MAX_DOCX_XML_BYTES as usize) / 3 + 1);
        let xml = format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>{}</w:t></w:r></w:p></w:body></w:document>"#,
            body
        );
        let mut buffer = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(Cursor::new(&mut buffer));
            writer
                .start_file(
                    "word/document.xml",
                    SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
                )
                .unwrap();
            writer.write_all(xml.as_bytes()).unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(
            extract_text("大文件.docx", "application/octet-stream", &buffer),
            None,
            "解压后超限的 docx 应跳过抽取"
        );
    }

    #[test]
    fn join_texts_caps_total_length_and_skips_empty() {
        let texts = vec!["甲".repeat(40_000), String::new(), "乙".repeat(40_000)];
        let joined = join_texts(&texts);
        assert_eq!(joined.chars().count(), MAX_CHARS_PER_MESSAGE);
        assert!(joined.starts_with('甲'));
    }
}