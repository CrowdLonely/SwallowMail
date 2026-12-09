pub mod localize;

use crate::mail::folder::localize::FolderLocalizer;
use crate::mail::model::{FolderMapping, MailFolder, SpecialUse};

/// 把 IMAP 服务器返回的原始文件夹信息转换成前端使用的模型。
pub fn build_display_folder(
    raw_name: &str,
    decoded_name: &str,
    delimiter: &str,
    attributes: &[String],
    server_host: &str,
) -> MailFolder {
    let special_use = detect_special_use(attributes, raw_name);
    // 复用缓存的语言包：旧实现每处理一个文件夹就新建一整套映射表
    let localizer = FolderLocalizer::shared("zh-CN");
    let display_name = localizer.localize(decoded_name, server_host, special_use);

    MailFolder {
        name: raw_name.to_string(),
        display_name,
        delimiter: delimiter.to_string(),
        attributes: attributes.to_vec(),
        unread_count: 0,
        total_count: 0,
        special_use,
        subscribed: true,
    }
}

/// 依据 IMAP 的 SPECIAL-USE 属性（RFC 6154）判断文件夹用途。
///
/// `\All` 不再被误判为收件箱：Gmail 的「所有邮件」带 `\All` 属性，旧逻辑会把它显示成
/// 「收件箱」，用户点开看到的却是全部邮件。现在交给服务商映射处理。
///
/// 不少服务器（163、QQ、自建域名）根本不下发 SPECIAL-USE 属性，只能按常见英文名兜底，
/// 否则「已发送/草稿箱/已删除」会被当成普通文件夹，排序与归档映射全部失效。
pub(crate) fn detect_special_use(attributes: &[String], name: &str) -> Option<SpecialUse> {
    for attr in attributes {
        match attr.as_str() {
            "\\Inbox" => return Some(SpecialUse::Inbox),
            "\\Sent" => return Some(SpecialUse::Sent),
            "\\Drafts" => return Some(SpecialUse::Drafts),
            "\\Trash" => return Some(SpecialUse::Trash),
            "\\Junk" | "\\Spam" => return Some(SpecialUse::Junk),
            "\\Archive" => return Some(SpecialUse::Archive),
            "\\Flagged" | "\\Starred" => return Some(SpecialUse::Flagged),
            "\\Important" => return Some(SpecialUse::Important),
            _ => {}
        }
    }
    if name.eq_ignore_ascii_case("INBOX") {
        return Some(SpecialUse::Inbox);
    }
    match name.trim().to_ascii_lowercase().as_str() {
        "sent" | "sent items" | "sent messages" | "sent mail" => Some(SpecialUse::Sent),
        "drafts" | "draft" => Some(SpecialUse::Drafts),
        "archive" | "archives" => Some(SpecialUse::Archive),
        "junk" | "junk email" | "junk mail" | "spam" | "bulk mail" => Some(SpecialUse::Junk),
        "trash" | "deleted" | "deleted items" | "deleted messages" => Some(SpecialUse::Trash),
        _ => None,
    }
}

/// 解析某类特殊文件夹的服务器原始名，供 IMAP 操作（APPEND / COPY / SELECT）使用。
///
/// 优先级：用户手动映射 > RFC 6154 `special_use` 属性。映射值必须在当前文件夹列表里存在，
/// 否则视为失效配置，避免把邮件 APPEND 到服务器上并不存在的文件夹。
/// 返回值一定是 `MailFolder.name`（服务器原始名），不是本地化展示名。
pub fn resolve_special_folder(
    mapping: &FolderMapping,
    folders: &[MailFolder],
    kind: SpecialUse,
) -> Option<String> {
    let mapped = match kind {
        SpecialUse::Sent => mapping.sent.as_deref(),
        SpecialUse::Drafts => mapping.drafts.as_deref(),
        SpecialUse::Trash => mapping.trash.as_deref(),
        SpecialUse::Junk => mapping.junk.as_deref(),
        _ => None,
    };
    if let Some(name) = mapped {
        if folders.iter().any(|folder| folder.name == name) {
            return Some(name.to_string());
        }
    }
    folders
        .iter()
        .find(|folder| folder.special_use == Some(kind))
        .map(|folder| folder.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str, special_use: Option<SpecialUse>) -> MailFolder {
        MailFolder {
            name: name.to_string(),
            display_name: name.to_string(),
            delimiter: "/".to_string(),
            attributes: Vec::new(),
            unread_count: 0,
            total_count: 0,
            special_use,
            subscribed: true,
        }
    }

    fn attrs(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn detects_standard_special_use_attributes() {
        assert_eq!(
            detect_special_use(&attrs(&["\\Inbox"]), "INBOX"),
            Some(SpecialUse::Inbox)
        );
        assert_eq!(
            detect_special_use(&attrs(&["\\Sent"]), "Sent"),
            Some(SpecialUse::Sent)
        );
        assert_eq!(
            detect_special_use(&attrs(&["\\Drafts"]), "Drafts"),
            Some(SpecialUse::Drafts)
        );
        assert_eq!(
            detect_special_use(&attrs(&["\\Trash"]), "Trash"),
            Some(SpecialUse::Trash)
        );
        assert_eq!(
            detect_special_use(&attrs(&["\\Junk"]), "Junk"),
            Some(SpecialUse::Junk)
        );
        assert_eq!(
            detect_special_use(&attrs(&["\\Spam"]), "Spam"),
            Some(SpecialUse::Junk)
        );
        assert_eq!(
            detect_special_use(&attrs(&["\\Archive"]), "Archive"),
            Some(SpecialUse::Archive)
        );
        assert_eq!(
            detect_special_use(&attrs(&["\\Flagged"]), "Flagged"),
            Some(SpecialUse::Flagged)
        );
        assert_eq!(
            detect_special_use(&attrs(&["\\Starred"]), "Starred"),
            Some(SpecialUse::Flagged)
        );
        assert_eq!(
            detect_special_use(&attrs(&["\\Important"]), "Important"),
            Some(SpecialUse::Important)
        );
    }

    #[test]
    fn all_attribute_is_not_treated_as_inbox() {
        assert_eq!(
            detect_special_use(&attrs(&["\\All"]), "[Gmail]/All Mail"),
            None
        );
    }

    #[test]
    fn inbox_name_fallback_is_case_insensitive() {
        assert_eq!(detect_special_use(&[], "INBOX"), Some(SpecialUse::Inbox));
        assert_eq!(detect_special_use(&[], "inbox"), Some(SpecialUse::Inbox));
        assert_eq!(detect_special_use(&[], "Inbox"), Some(SpecialUse::Inbox));
        assert_eq!(detect_special_use(&[], "收件箱"), None);
    }

    #[test]
    fn unknown_attributes_do_not_match() {
        assert_eq!(
            detect_special_use(&attrs(&["\\Noselect", "\\HasChildren"]), "自定义"),
            None
        );
    }

    #[test]
    fn builds_display_folder_with_localized_names() {
        let folders = build_display_folder(
            "&V4NXPpCuTvY-",
            "已发送",
            "/",
            &["\\Sent".to_string()],
            "imap.qq.com",
        );
        assert_eq!(
            folders.name, "&V4NXPpCuTvY-",
            "name 必须是服务器上的原始名称"
        );
        assert_eq!(folders.display_name, "已发送");
        assert_eq!(folders.special_use, Some(SpecialUse::Sent));
        assert_eq!(folders.delimiter, "/");
        assert_eq!(folders.unread_count, 0);
    }

    #[test]
    fn provider_folder_names_are_localized_without_special_use() {
        let folder = build_display_folder(
            "Sent Items",
            "Sent Items",
            "/",
            &[],
            "outlook.office365.com",
        );
        assert_eq!(folder.display_name, "已发送");
        // 服务器没下发 \Sent 属性时，按常见英文名兜底识别为已发送
        assert_eq!(folder.special_use, Some(SpecialUse::Sent));
    }

    #[test]
    fn common_folder_names_fall_back_to_special_use() {
        assert_eq!(detect_special_use(&[], "Sent Messages"), Some(SpecialUse::Sent));
        assert_eq!(detect_special_use(&[], "Deleted Messages"), Some(SpecialUse::Trash));
        assert_eq!(detect_special_use(&[], "Junk"), Some(SpecialUse::Junk));
        assert_eq!(detect_special_use(&[], "Drafts"), Some(SpecialUse::Drafts));
        assert_eq!(detect_special_use(&[], "Archive"), Some(SpecialUse::Archive));
        // 子文件夹的完整路径不应被误判
        assert_eq!(detect_special_use(&[], "其他文件夹/信用卡账单"), None);
    }

    #[test]
    fn resolves_special_folder_by_attribute() {
        let folders = vec![
            folder("INBOX", Some(SpecialUse::Inbox)),
            folder("[Gmail]/Sent Mail", Some(SpecialUse::Sent)),
            folder("[Gmail]/Trash", Some(SpecialUse::Trash)),
        ];
        let mapping = FolderMapping::default();
        assert_eq!(
            resolve_special_folder(&mapping, &folders, SpecialUse::Sent),
            Some("[Gmail]/Sent Mail".to_string())
        );
        assert_eq!(
            resolve_special_folder(&mapping, &folders, SpecialUse::Trash),
            Some("[Gmail]/Trash".to_string())
        );
        assert_eq!(
            resolve_special_folder(&mapping, &folders, SpecialUse::Drafts),
            None,
            "服务器没有草稿箱时应返回 None"
        );
    }

    #[test]
    fn resolves_special_folder_prefers_user_mapping() {
        let folders = vec![
            folder("Sent", Some(SpecialUse::Sent)),
            folder("已发送备份", None),
        ];
        let mapping = FolderMapping {
            sent: Some("已发送备份".to_string()),
            ..FolderMapping::default()
        };
        assert_eq!(
            resolve_special_folder(&mapping, &folders, SpecialUse::Sent),
            Some("已发送备份".to_string()),
            "手动映射应覆盖 special_use 推断"
        );
    }

    #[test]
    fn resolves_special_folder_ignores_stale_mapping() {
        let folders = vec![folder("Sent", Some(SpecialUse::Sent))];
        let mapping = FolderMapping {
            sent: Some("已删除的文件夹".to_string()),
            ..FolderMapping::default()
        };
        assert_eq!(
            resolve_special_folder(&mapping, &folders, SpecialUse::Sent),
            Some("Sent".to_string()),
            "映射指向不存在的文件夹时应回退到 special_use"
        );
    }
}