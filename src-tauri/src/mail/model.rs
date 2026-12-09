use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailAccount {
    pub id: String,
    pub display_name: String,
    pub email_address: String,
    pub account_type: AccountType,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub username: String,
    pub password: String,
    pub use_ssl: bool,
    pub created_at: DateTime<Utc>,
    /// 认证方式。微软消费级邮箱（Outlook / Hotmail / Live）已停用密码认证，只能走 OAuth2。
    /// 缺省为密码登录，保证老数据库与老前端请求都能正常反序列化。
    #[serde(default)]
    pub auth_type: AuthType,
    /// OAuth2 的 refresh token，只在 `auth_type` 为 `OAuth2` 时使用；密码账户为 `None`。
    #[serde(default)]
    pub refresh_token: Option<String>,
}

/// 账户认证方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AuthType {
    /// 用户名 + 密码 / 应用专用密码（IMAP LOGIN、SMTP AUTH PLAIN/LOGIN）
    #[default]
    Password,
    /// OAuth2（IMAP/SMTP 都走 XOAUTH2，凭据是 access token）
    OAuth2,
}

impl AuthType {
    pub fn key(self) -> &'static str {
        match self {
            AuthType::Password => "password",
            AuthType::OAuth2 => "oauth2",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "password" => Some(AuthType::Password),
            "oauth2" => Some(AuthType::OAuth2),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountType {
    Imap,
    Gmail,
    Outlook,
    QQ,
    NetEase163,
    NetEase126,
}

fn default_subscribed() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailFolder {
    pub name: String,
    pub display_name: String,
    pub delimiter: String,
    pub attributes: Vec<String>,
    pub unread_count: u32,
    pub total_count: u32,
    pub special_use: Option<SpecialUse>,
    /// 是否订阅该文件夹（对应 IMAP 的 SUBSCRIBE 状态）。
    ///
    /// 未订阅的文件夹不进侧边栏，但仍然参与同步，避免隐藏文件夹里的未读数凭空消失。
    /// 缺省为 true：老版本数据库升级上来时不能把用户已有文件夹全部藏起来。
    #[serde(default = "default_subscribed")]
    pub subscribed: bool,
}

/// 序列化口径必须是 PascalCase：前端 `sortFolders` 的排序表、`special_use === "Inbox"`
/// 判断，以及数据库 `folders.special_use` 列（存 `{:?}`）都按 PascalCase 取值。
/// 旧实现用 kebab-case，前端拿到 `"drafts"` 全部落到默认权重，排序退化成按名称排。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum SpecialUse {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
    Flagged,
    Important,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailMessage {
    pub id: String,
    /// 所属账户 ID。统一收件箱把多个账户的邮件混在一起展示，前端要靠它找回账户。
    pub account_id: String,
    pub folder: String,
    pub uid: u32,
    pub subject: String,
    pub from: Vec<MailAddress>,
    pub to: Vec<MailAddress>,
    pub cc: Vec<MailAddress>,
    pub date: Option<DateTime<Utc>>,
    pub flags: Vec<String>,
    pub is_read: bool,
    pub is_flagged: bool,
    pub has_attachments: bool,
    pub preview: String,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailAddress {
    pub name: Option<String>,
    pub address: String,
}

/// 收件人自动补全用的联系人条目：从历史邮件的发件人与收件人里聚合出的地址。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub name: Option<String>,
    pub address: String,
    /// 该地址在扫描范围内出现的邮件数，用于把常用联系人排在前面。
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailRule {
    pub id: String,
    pub account_id: String,
    pub field: RuleField,
    pub operator: RuleOperator,
    pub value: String,
    pub action: RuleAction,
    pub action_value: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleField {
    Subject,
    From,
    To,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleOperator {
    Contains,
    Equals,
    StartsWith,
    EndsWith,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuleAction {
    MoveTo,
    MarkRead,
    MarkFlagged,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderMapping {
    pub sent: Option<String>,
    pub drafts: Option<String>,
    pub trash: Option<String>,
    pub junk: Option<String>,
}

impl Default for FolderMapping {
    fn default() -> Self {
        FolderMapping {
            sent: None,
            drafts: None,
            trash: None,
            junk: None,
        }
    }
}

impl AccountType {
    /// 前端使用的服务商标识，同时决定 `add_{key}_account` 命令名。
    pub fn key(self) -> &'static str {
        match self {
            AccountType::QQ => "qq",
            AccountType::NetEase163 => "163",
            AccountType::NetEase126 => "126",
            AccountType::Gmail => "gmail",
            AccountType::Outlook => "outlook",
            AccountType::Imap => "custom",
        }
    }
}

/// 服务商预设：IMAP / SMTP 参数与账户类型的**唯一来源**。
///
/// 旧实现把同一张表抄了两份（`account::create_*` 与 `commands::get_provider_presets`），
/// 改端口得改两处，且没有任何测试能发现两处不一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    pub name: &'static str,
    pub account_type: AccountType,
    pub imap_host: &'static str,
    pub imap_port: u16,
    pub smtp_host: &'static str,
    pub smtp_port: u16,
    /// 该服务商要求的认证方式，前端据此决定展示密码表单还是「Microsoft 登录」按钮。
    pub auth_type: AuthType,
}

impl serde::Serialize for ProviderPreset {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ProviderPreset", 7)?;
        state.serialize_field("name", self.name)?;
        // 保持前端契约：account_type 是命令后缀（qq / 163 / 126 / gmail / outlook）
        state.serialize_field("account_type", self.account_type.key())?;
        state.serialize_field("imap_host", self.imap_host)?;
        state.serialize_field("imap_port", &self.imap_port)?;
        state.serialize_field("smtp_host", self.smtp_host)?;
        state.serialize_field("smtp_port", &self.smtp_port)?;
        state.serialize_field("auth_type", self.auth_type.key())?;
        state.end()
    }
}

/// 内置服务商预设表。
pub const PROVIDER_PRESETS: [ProviderPreset; 5] = [
    ProviderPreset {
        name: "QQ邮箱",
        account_type: AccountType::QQ,
        imap_host: "imap.qq.com",
        imap_port: 993,
        smtp_host: "smtp.qq.com",
        smtp_port: 465,
        auth_type: AuthType::Password,
    },
    ProviderPreset {
        name: "网易163",
        account_type: AccountType::NetEase163,
        imap_host: "imap.163.com",
        imap_port: 993,
        smtp_host: "smtp.163.com",
        smtp_port: 465,
        auth_type: AuthType::Password,
    },
    ProviderPreset {
        name: "网易126",
        account_type: AccountType::NetEase126,
        imap_host: "imap.126.com",
        imap_port: 993,
        smtp_host: "smtp.126.com",
        smtp_port: 465,
        auth_type: AuthType::Password,
    },
    ProviderPreset {
        name: "Gmail",
        account_type: AccountType::Gmail,
        imap_host: "imap.gmail.com",
        imap_port: 993,
        smtp_host: "smtp.gmail.com",
        smtp_port: 465,
        auth_type: AuthType::Password,
    },
    ProviderPreset {
        name: "Outlook / Hotmail",
        account_type: AccountType::Outlook,
        imap_host: "outlook.office365.com",
        imap_port: 993,
        smtp_host: "smtp.office365.com",
        smtp_port: 587,
        // 微软自 2024-09 起对消费级邮箱关闭密码认证，只能走 OAuth2（XOAUTH2）
        auth_type: AuthType::OAuth2,
    },
];

/// 全部内置预设，供 `get_provider_presets` 命令直接返回。
pub fn provider_presets() -> &'static [ProviderPreset] {
    &PROVIDER_PRESETS
}

/// 按账户类型查找预设。
pub fn preset_for(account_type: AccountType) -> Option<&'static ProviderPreset> {
    PROVIDER_PRESETS
        .iter()
        .find(|preset| preset.account_type == account_type)
}

impl RuleField {
    /// 数据库里保存的稳定标识（不随 `Debug` 输出变化）。
    pub fn key(self) -> &'static str {
        match self {
            RuleField::Subject => "subject",
            RuleField::From => "from",
            RuleField::To => "to",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "subject" => Some(RuleField::Subject),
            "from" => Some(RuleField::From),
            "to" => Some(RuleField::To),
            _ => None,
        }
    }
}

impl RuleOperator {
    pub fn key(self) -> &'static str {
        match self {
            RuleOperator::Contains => "contains",
            RuleOperator::Equals => "equals",
            RuleOperator::StartsWith => "startswith",
            RuleOperator::EndsWith => "endswith",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "contains" => Some(RuleOperator::Contains),
            "equals" => Some(RuleOperator::Equals),
            "startswith" => Some(RuleOperator::StartsWith),
            "endswith" => Some(RuleOperator::EndsWith),
            _ => None,
        }
    }
}

impl RuleAction {
    pub fn key(self) -> &'static str {
        match self {
            RuleAction::MoveTo => "move-to",
            RuleAction::MarkRead => "mark-read",
            RuleAction::MarkFlagged => "mark-flagged",
            RuleAction::Delete => "delete",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "move-to" => Some(RuleAction::MoveTo),
            "mark-read" => Some(RuleAction::MarkRead),
            "mark-flagged" => Some(RuleAction::MarkFlagged),
            "delete" => Some(RuleAction::Delete),
            // 旧版本用 `{:?}` 小写写入，落库值是 "moveto"
            "moveto" => Some(RuleAction::MoveTo),
            "markread" => Some(RuleAction::MarkRead),
            "markflagged" => Some(RuleAction::MarkFlagged),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_type_keys_match_frontend_commands() {
        assert_eq!(AccountType::QQ.key(), "qq");
        assert_eq!(AccountType::NetEase163.key(), "163");
        assert_eq!(AccountType::NetEase126.key(), "126");
        assert_eq!(AccountType::Gmail.key(), "gmail");
        assert_eq!(AccountType::Outlook.key(), "outlook");
        assert_eq!(AccountType::Imap.key(), "custom");
    }

    #[test]
    fn presets_cover_every_provider_once() {
        assert_eq!(provider_presets().len(), 5);
        let mut kinds: Vec<AccountType> =
            provider_presets().iter().map(|p| p.account_type).collect();
        kinds.sort_by_key(|k| k.key());
        kinds.dedup();
        assert_eq!(kinds.len(), 5, "预设里的账户类型不应重复");
    }

    #[test]
    fn presets_use_expected_ports() {
        let qq = preset_for(AccountType::QQ).expect("QQ 预设存在");
        assert_eq!(qq.imap_host, "imap.qq.com");
        assert_eq!(qq.imap_port, 993);
        assert_eq!(qq.smtp_host, "smtp.qq.com");
        assert_eq!(qq.smtp_port, 465);

        let outlook = preset_for(AccountType::Outlook).expect("Outlook 预设存在");
        assert_eq!(outlook.imap_host, "outlook.office365.com");
        assert_eq!(outlook.smtp_port, 587, "Outlook 的 SMTP 走 587 端口");

        for preset in provider_presets() {
            assert_eq!(
                preset.imap_port, 993,
                "{} 的 IMAP 应使用 SSL 端口 993",
                preset.name
            );
        }
    }

    #[test]
    fn preset_serializes_account_type_as_command_key() {
        let json = serde_json::to_value(preset_for(AccountType::NetEase163).unwrap()).unwrap();
        assert_eq!(json["account_type"], "163");
        assert_eq!(json["imap_host"], "imap.163.com");
        assert_eq!(json["smtp_port"], 465);
    }

    #[test]
    fn special_use_serializes_pascal_case() {
        // 前端按 "Inbox" / "Drafts" 取值，序列化口径必须与之一致
        for (value, expected) in [
            (SpecialUse::Inbox, "\"Inbox\""),
            (SpecialUse::Drafts, "\"Drafts\""),
            (SpecialUse::Trash, "\"Trash\""),
        ] {
            assert_eq!(serde_json::to_string(&value).unwrap(), expected);
            assert_eq!(
                serde_json::from_str::<SpecialUse>(expected).unwrap(),
                value
            );
        }
    }

    #[test]
    fn custom_account_type_has_no_preset() {
        assert!(preset_for(AccountType::Imap).is_none());
    }

    #[test]
    fn rule_enum_keys_roundtrip() {
        for field in [RuleField::Subject, RuleField::From, RuleField::To] {
            assert_eq!(RuleField::from_key(field.key()), Some(field));
        }
        for operator in [
            RuleOperator::Contains,
            RuleOperator::Equals,
            RuleOperator::StartsWith,
            RuleOperator::EndsWith,
        ] {
            assert_eq!(RuleOperator::from_key(operator.key()), Some(operator));
        }
        for action in [
            RuleAction::MoveTo,
            RuleAction::MarkRead,
            RuleAction::MarkFlagged,
            RuleAction::Delete,
        ] {
            assert_eq!(RuleAction::from_key(action.key()), Some(action));
        }
    }

    #[test]
    fn rule_enum_keys_accept_legacy_values() {
        assert_eq!(RuleAction::from_key("moveto"), Some(RuleAction::MoveTo));
        assert_eq!(RuleAction::from_key("markread"), Some(RuleAction::MarkRead));
        assert_eq!(RuleField::from_key("unknown"), None);
    }
}