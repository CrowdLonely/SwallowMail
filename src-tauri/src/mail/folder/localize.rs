//! 文件夹名称本地化。
//!
//! 旧实现每构建一个文件夹都会新建一个 [`FolderLocalizer`]（内含 7 张 HashMap、几十次
//! `String` 分配）；一个账户几十个文件夹就是几千次分配。现在按语言缓存单例，且映射表改用
//! `&'static str`，查询零分配。

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::mail::model::SpecialUse;

/// 是否为中文语言环境。
fn is_chinese(locale: &str) -> bool {
    let locale = locale.trim();
    locale.eq_ignore_ascii_case("zh") || locale.to_ascii_lowercase().starts_with("zh-")
}

/// 特殊文件夹在各语言下的显示名。
pub fn special_use_label(special_use: SpecialUse, chinese: bool) -> &'static str {
    match (special_use, chinese) {
        (SpecialUse::Inbox, true) => "收件箱",
        (SpecialUse::Sent, true) => "已发送",
        (SpecialUse::Drafts, true) => "草稿箱",
        (SpecialUse::Trash, true) => "已删除",
        (SpecialUse::Junk, true) => "垃圾邮件",
        (SpecialUse::Archive, true) => "已归档",
        (SpecialUse::Flagged, true) => "星标邮件",
        (SpecialUse::Important, true) => "重要邮件",
        (SpecialUse::Inbox, false) => "Inbox",
        (SpecialUse::Sent, false) => "Sent",
        (SpecialUse::Drafts, false) => "Drafts",
        (SpecialUse::Trash, false) => "Trash",
        (SpecialUse::Junk, false) => "Junk",
        (SpecialUse::Archive, false) => "Archive",
        (SpecialUse::Flagged, false) => "Flagged",
        (SpecialUse::Important, false) => "Important",
    }
}

/// 与具体服务商无关的通用文件夹名映射。
///
/// 各家邮箱对「归档/已发送/已删除」的叫法不同，而且不少服务器（163、QQ、部分自建域名）
/// 根本不下发 RFC 6154 的 SPECIAL-USE 属性，只靠服务商表覆盖不全。这里按常见英文名兜底，
/// 让不带属性的 `Archive` / `Archives` 也能显示成「归档」。键统一小写，查询时同样转小写。
const GENERIC_NAMES: &[(&str, &str)] = &[
    ("archive", "已归档"),
    ("archives", "已归档"),
    ("sent", "已发送"),
    ("sent items", "已发送"),
    ("sent messages", "已发送"),
    ("sent mail", "已发送"),
    ("drafts", "草稿箱"),
    ("draft", "草稿箱"),
    ("trash", "已删除"),
    ("deleted", "已删除"),
    ("deleted items", "已删除"),
    ("deleted messages", "已删除"),
    ("junk", "垃圾邮件"),
    ("junk email", "垃圾邮件"),
    ("junk mail", "垃圾邮件"),
    ("spam", "垃圾邮件"),
    ("bulk mail", "垃圾邮件"),
    ("starred", "星标邮件"),
    ("flagged", "星标邮件"),
    ("important", "重要邮件"),
];

pub struct FolderLocalizer {
    chinese: bool,
    /// 服务商特有的文件夹名 -> 显示名。英文环境直接展示服务器原名，故为空表。
    provider_maps: HashMap<&'static str, HashMap<&'static str, &'static str>>,
    /// 通用文件夹名（小写）-> 显示名。英文环境同样为空表。
    generic_names: HashMap<&'static str, &'static str>,
}

impl FolderLocalizer {
    pub fn new(locale: &str) -> Self {
        let chinese = is_chinese(locale);
        let mut provider_maps = HashMap::new();

        if chinese {
            provider_maps.insert(
                "imap.qq.com",
                pairs(&[
                    ("INBOX", "收件箱"),
                    ("Sent Messages", "已发送"),
                    ("Drafts", "草稿箱"),
                    ("Deleted Messages", "已删除"),
                    ("Junk", "垃圾邮件"),
                ]),
            );
            provider_maps.insert(
                "imap.foxmail.com",
                pairs(&[
                    ("INBOX", "收件箱"),
                    ("Sent Messages", "已发送"),
                    ("Drafts", "草稿箱"),
                    ("Deleted Messages", "已删除"),
                    ("Junk", "垃圾邮件"),
                ]),
            );
            for host in ["imap.163.com", "imap.126.com", "imap.yeah.net"] {
                provider_maps.insert(
                    host,
                    pairs(&[
                        ("INBOX", "收件箱"),
                        ("Sent", "已发送"),
                        ("Drafts", "草稿箱"),
                        ("Deleted", "已删除"),
                        ("Junk", "垃圾邮件"),
                    ]),
                );
            }
            provider_maps.insert(
                "imap.sina.com",
                pairs(&[
                    ("INBOX", "收件箱"),
                    ("Sent Items", "已发送"),
                    ("Drafts", "草稿箱"),
                    ("Trash", "已删除"),
                    ("Spam", "垃圾邮件"),
                ]),
            );
            provider_maps.insert(
                "imap.gmail.com",
                pairs(&[
                    ("[Gmail]/已发邮件", "已发送"),
                    ("[Gmail]/草稿", "草稿箱"),
                    ("[Gmail]/已删除邮件", "已删除"),
                    ("[Gmail]/垃圾邮件", "垃圾邮件"),
                    ("[Gmail]/星标", "星标邮件"),
                    ("[Gmail]/重要", "重要邮件"),
                    ("[Gmail]/所有邮件", "所有邮件"),
                    ("[Gmail]/已加星标", "星标邮件"),
                    ("[Gmail]/Spam", "垃圾邮件"),
                    ("[Gmail]/Trash", "已删除"),
                    ("[Gmail]/Drafts", "草稿箱"),
                    ("[Gmail]/Sent Mail", "已发送"),
                    ("[Gmail]/All Mail", "所有邮件"),
                    ("[Gmail]/Starred", "星标邮件"),
                    ("[Gmail]/Important", "重要邮件"),
                ]),
            );
            for host in ["outlook.office365.com", "imap-mail.outlook.com"] {
                provider_maps.insert(
                    host,
                    pairs(&[
                        ("Inbox", "收件箱"),
                        ("Sent Items", "已发送"),
                        ("Drafts", "草稿箱"),
                        ("Deleted Items", "已删除"),
                        ("Junk Email", "垃圾邮件"),
                        ("Archive", "已归档"),
                    ]),
                );
            }
        }

        FolderLocalizer {
            chinese,
            provider_maps,
            generic_names: if chinese {
                pairs(GENERIC_NAMES)
            } else {
                HashMap::new()
            },
        }
    }

    /// 取（并缓存）某个语言的本地化器，避免每个文件夹重建一张映射表。
    pub fn shared(locale: &str) -> &'static FolderLocalizer {
        static ZH: OnceLock<FolderLocalizer> = OnceLock::new();
        static EN: OnceLock<FolderLocalizer> = OnceLock::new();
        if is_chinese(locale) {
            ZH.get_or_init(|| FolderLocalizer::new("zh-CN"))
        } else {
            EN.get_or_init(|| FolderLocalizer::new("en"))
        }
    }

    /// 计算文件夹显示名：特殊文件夹优先，其次服务商映射，最后回退服务器原名。
    pub fn localize(
        &self,
        raw_name: &str,
        server_host: &str,
        special_use: Option<SpecialUse>,
    ) -> String {
        if let Some(special_use) = special_use {
            return special_use_label(special_use, self.chinese).to_string();
        }

        if let Some(display) = self
            .provider_maps
            .get(server_host)
            .and_then(|map| map.get(raw_name))
        {
            return (*display).to_string();
        }

        // 服务商表未覆盖时，按通用英文名兜底（大小写不敏感）
        if !self.generic_names.is_empty() {
            let key = raw_name.trim().to_ascii_lowercase();
            if let Some(display) = self.generic_names.get(key.as_str()) {
                return (*display).to_string();
            }
        }

        raw_name.to_string()
    }
}

fn pairs(items: &[(&'static str, &'static str)]) -> HashMap<&'static str, &'static str> {
    items.iter().copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_special_use_is_localized() {
        let localizer = FolderLocalizer::new("zh-CN");
        assert_eq!(
            localizer.localize("INBOX", "imap.qq.com", Some(SpecialUse::Inbox)),
            "收件箱"
        );
        assert_eq!(
            localizer.localize("Sent Messages", "imap.qq.com", Some(SpecialUse::Sent)),
            "已发送"
        );
        assert_eq!(
            localizer.localize("Deleted Messages", "imap.qq.com", Some(SpecialUse::Trash)),
            "已删除"
        );
    }

    #[test]
    fn english_locale_uses_english_labels() {
        let localizer = FolderLocalizer::new("en");
        assert_eq!(
            localizer.localize("INBOX", "imap.qq.com", Some(SpecialUse::Inbox)),
            "Inbox"
        );
        // 英文环境不做服务商改名，保留服务器原名
        assert_eq!(
            localizer.localize("Sent Messages", "imap.qq.com", None),
            "Sent Messages"
        );
    }

    #[test]
    fn provider_specific_names_are_localized() {
        let localizer = FolderLocalizer::new("zh-CN");
        assert_eq!(
            localizer.localize("Sent Items", "outlook.office365.com", None),
            "已发送"
        );
        assert_eq!(
            localizer.localize("[Gmail]/Sent Mail", "imap.gmail.com", None),
            "已发送"
        );
        assert_eq!(
            localizer.localize("[Gmail]/Starred", "imap.gmail.com", None),
            "星标邮件"
        );
        assert_eq!(localizer.localize("Sent", "imap.163.com", None), "已发送");
        assert_eq!(localizer.localize("Sent", "imap.126.com", None), "已发送");
        assert_eq!(localizer.localize("Sent", "imap.yeah.net", None), "已发送");
    }

    #[test]
    fn unknown_folder_falls_back_to_raw_name() {
        let localizer = FolderLocalizer::new("zh-CN");
        assert_eq!(
            localizer.localize("我的自定义文件夹", "imap.qq.com", None),
            "我的自定义文件夹"
        );
    }

    #[test]
    fn generic_archive_names_are_localized_without_special_use() {
        let localizer = FolderLocalizer::new("zh-CN");
        // 不带 \Archive 属性、服务商表也没覆盖时，仍应显示成「已归档」
        assert_eq!(
            localizer.localize("Archive", "unknown.host", None),
            "已归档"
        );
        assert_eq!(
            localizer.localize("Archives", "imap.qq.com", None),
            "已归档"
        );
        assert_eq!(
            localizer.localize("ARCHIVE", "imap.163.com", None),
            "已归档"
        );
    }

    #[test]
    fn generic_names_cover_common_folders_case_insensitively() {
        let localizer = FolderLocalizer::new("zh-CN");
        assert_eq!(localizer.localize("SENT", "unknown.host", None), "已发送");
        assert_eq!(localizer.localize("spam", "unknown.host", None), "垃圾邮件");
        assert_eq!(localizer.localize("Junk Email", "unknown.host", None), "垃圾邮件");
    }

    #[test]
    fn english_locale_keeps_generic_names_untranslated() {
        let localizer = FolderLocalizer::new("en");
        assert_eq!(
            localizer.localize("Archive", "unknown.host", None),
            "Archive"
        );
    }

    #[test]
    fn special_use_wins_over_provider_mapping() {
        let localizer = FolderLocalizer::new("zh-CN");
        // 即使服务商映射里 "Sent" 对应「已发送」，特殊文件夹优先级更高
        assert_eq!(
            localizer.localize("Sent", "imap.163.com", Some(SpecialUse::Drafts)),
            "草稿箱"
        );
    }

    #[test]
    fn shared_localizers_are_cached_per_language() {
        let first = FolderLocalizer::shared("zh-CN");
        let second = FolderLocalizer::shared("zh-TW");
        assert!(std::ptr::eq(first, second), "同一语言应复用同一个本地化器");

        let english = FolderLocalizer::shared("en-US");
        assert!(!std::ptr::eq(first, english));
    }

    #[test]
    fn every_special_use_has_distinct_labels() {
        let all = [
            SpecialUse::Inbox,
            SpecialUse::Sent,
            SpecialUse::Drafts,
            SpecialUse::Trash,
            SpecialUse::Junk,
            SpecialUse::Archive,
            SpecialUse::Flagged,
            SpecialUse::Important,
        ];
        for chinese in [true, false] {
            let mut labels: Vec<&str> = all
                .iter()
                .map(|special_use| special_use_label(*special_use, chinese))
                .collect();
            assert!(labels.iter().all(|label| !label.is_empty()));
            labels.sort_unstable();
            labels.dedup();
            assert_eq!(labels.len(), all.len(), "特殊文件夹的显示名不应重复");
        }
    }

    #[test]
    fn locale_detection_handles_variants() {
        assert!(is_chinese("zh-CN"));
        assert!(is_chinese("zh-TW"));
        assert!(is_chinese("zh"));
        assert!(is_chinese("ZH-hans"));
        assert!(!is_chinese("en"));
        assert!(!is_chinese("en-US"));
        assert!(!is_chinese(""));
    }
}