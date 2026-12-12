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
    /// 该账户可用的发送别名（额外发件地址）。
    ///
    /// 只记录用户声明的地址，不校验服务器是否放行：能否以别名发信由服务商决定
    /// （Gmail 的「以其他地址发送」、Exchange 的代理发信各有前置配置）。
    /// 写信页把选中的别名直接作为 SMTP 报文的 From。
    #[serde(default)]
    pub aliases: Vec<String>,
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
    /// Microsoft 365 / Exchange Online 邮箱。主机与端口和 Outlook 消费级账户相同，
    /// 单独成项只为让用户在添加账户时认得出 Exchange，并把类型如实记进库里。
    /// 本地部署的 Exchange Server 主机各不相同，走自定义 IMAP 入口。
    Exchange,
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
    /// 密送地址。服务器投递时会剥掉 Bcc 头，所以同步下来的邮件恒为空；
    /// 只有本地草稿（`uid = 0`）会带值，用于草稿重开后回填。
    #[serde(default)]
    pub bcc: Vec<MailAddress>,
    pub date: Option<DateTime<Utc>>,
    pub flags: Vec<String>,
    pub is_read: bool,
    pub is_flagged: bool,
    pub has_attachments: bool,
    pub preview: String,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub attachments: Vec<Attachment>,
    /// 稍后提醒的到期时间。为 `None` 时正常显示；大于当前时间时前端从列表隐藏，
    /// 到点自动重新出现。纯本地视图字段，不回写服务器。
    #[serde(default)]
    pub snoozed_until: Option<DateTime<Utc>>,
    /// 邮件所属分类标签的 ID 列表。纯本地多对多关联（`message_labels` 表），
    /// 由 store 的查询统一填充，不回写服务器 IMAP 关键字。
    #[serde(default)]
    pub labels: Vec<String>,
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
    /// 多条件「且」匹配；空列表表示该规则不命中任何邮件。
    pub conditions: Vec<RuleCondition>,
    pub action: RuleAction,
    pub action_value: String,
    pub enabled: bool,
}

/// 用户自建写信模板。
///
/// 不做账户隔离：模板是用户自己写的固定文案，同一份文案在任何账户下都能用；
/// 按账户拆分只会让用户重复保存多份完全相同的模板。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailTemplate {
    pub id: String,
    pub name: String,
    pub subject: String,
    /// 纯文本正文；富文本模式下保存的模板此字段为空。
    pub body_text: String,
    /// 富文本正文；纯文本模式下保存的模板此字段为空。
    pub body_html: String,
}

/// 用户自建分类标签。
///
/// 纯本地能力：只维护「邮件 ↔ 标签」的本地多对多关联，不回写服务器 IMAP 关键字。
/// 不按账户隔离，和模板一样，同一份标签在所有账户下通用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailLabel {
    pub id: String,
    pub name: String,
    /// 十六进制颜色（如 `#3b82f6`）；空串表示由前端回落到默认配色。
    #[serde(default)]
    pub color: String,
}

/// 用户自建的虚拟文件夹（智能文件夹）：按条件聚合跨账户、跨文件夹的邮件。
///
/// 只存筛选条件，不存邮件 ID：查询时实时求值，新到达的邮件自动落进符合条件的视图，
/// 不必在每次同步后维护一张成员表（成员表还要处理邮件删除、移动、标记变更后的失效）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualFolder {
    pub id: String,
    pub name: String,
    /// 限定账户；`None` 表示全部账户。
    #[serde(default)]
    pub account_id: Option<String>,
    /// 只看收件箱（`folders.special_use = 'Inbox'`），排除已发送、草稿、垃圾等文件夹。
    #[serde(default)]
    pub inbox_only: bool,
    #[serde(default)]
    pub unread_only: bool,
    #[serde(default)]
    pub flagged_only: bool,
    #[serde(default)]
    pub has_attachments_only: bool,
    /// 限定某个标签；`None` 表示不限标签。
    #[serde(default)]
    pub label_id: Option<String>,
    /// 关键词，匹配主题/发件人/收件人；空串表示不按关键词过滤。
    #[serde(default)]
    pub keyword: String,
}

/// 定时发送任务的附件：正文以 base64 落库，避免在 SQLite 的 TEXT 列里塞字节数组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledAttachment {
    pub filename: String,
    pub content_type: String,
    /// 原始字节长度，列表展示用；不依赖 base64 长度反推（padding 会让换算不准）。
    pub size: u64,
    pub data_base64: String,
}

impl ScheduledAttachment {
    /// 转成只含元数据的 [`Attachment`]。
    ///
    /// 命令层与 store 行映射都要做这件事，各自写一遍迟早漏改一处字段。
    pub fn metadata(&self) -> Attachment {
        Attachment {
            filename: self.filename.clone(),
            content_type: self.content_type.clone(),
            size: self.size,
        }
    }
}

/// 定时发送任务（本地表 `scheduled_mails`）。
///
/// 定时是纯本地能力：到点由后台调度线程用账户凭据走一次普通 SMTP 发送，成功后删除记录。
/// 应用未运行时不发送，这是与「服务器端定时发送」的本质区别，界面上必须说明。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledMail {
    pub id: String,
    pub account_id: String,
    pub from: MailAddress,
    pub to: Vec<MailAddress>,
    pub cc: Vec<MailAddress>,
    pub bcc: Vec<MailAddress>,
    pub subject: String,
    pub body_text: String,
    pub body_html: Option<String>,
    /// 列表展示只需要元数据（文件名/类型/大小），附件正文只在调度发送时从库里读。
    pub attachments: Vec<Attachment>,
    pub scheduled_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    /// `pending` 待发送、`failed` 发送失败待用户处理。
    pub status: String,
    /// 失败原因；待发送或已成功时为空串。
    pub last_error: String,
}

/// 调度线程内部使用的完整任务：比 [`ScheduledMail`] 多带附件正文。
#[derive(Debug, Clone)]
pub struct ScheduledMailRecord {
    pub mail: ScheduledMail,
    pub attachments: Vec<ScheduledAttachment>,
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
    /// 给邮件打上标签，`action_value` 存标签 ID。
    AddLabel,
}

/// 规则的一条匹配条件。
///
/// 一条规则可以有多条条件，条件之间是「且」关系（全部命中才算命中）；
/// 没有条件的规则不命中任何邮件，避免「空规则」把全部邮件都按规则处理掉。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleCondition {
    pub field: RuleField,
    pub operator: RuleOperator,
    pub value: String,
}

/// 发件人级别的远程图片策略。
///
/// 精确到邮箱地址而不按域名：同一域名下的不同地址往往分属不同的发送系统，
/// 按地址记忆才能挡住「同域换地址」的追踪；代价是同一发件人换地址后需要重新选择一次。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteImagePolicy {
    /// 始终显示该发件人的远程图片。
    Allow,
    /// 始终拦截该发件人的远程图片，且不给「显示图片」入口。
    Block,
}

impl RemoteImagePolicy {
    /// 落库与前端使用的稳定字符串标识。
    pub fn key(self) -> &'static str {
        match self {
            RemoteImagePolicy::Allow => "allow",
            RemoteImagePolicy::Block => "block",
        }
    }

    /// 从库里读回策略；未知值返回 `None`，由调用方跳过该行，
    /// 避免脏数据把一条错误配置放大成整张表读取失败。
    pub fn from_key(raw: &str) -> Option<Self> {
        match raw {
            "allow" => Some(RemoteImagePolicy::Allow),
            "block" => Some(RemoteImagePolicy::Block),
            _ => None,
        }
    }
}

/// 一条发件人级远程图片记忆（本地表 `remote_image_senders`）。
///
/// 只覆盖该发件人：没有记录时跟随全局策略，删除记录即回到「跟随全局」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteImageSender {
    pub address: String,
    pub policy: RemoteImagePolicy,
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
            AccountType::Exchange => "exchange",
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
    /// 该服务商要求的认证方式，前端据此决定展示密码表单还是设备码授权页。
    pub auth_type: AuthType,
    /// OAuth2 服务商标识（`microsoft` / `google`），密码账户为 `None`。
    ///
    /// 只存稳定字符串不引 `oauth::OAuthProvider`，避免 model 反向依赖 oauth 模块；
    /// 取值合法性由 `oauth::OAuthProvider::from_key` 判定。
    pub oauth_provider: Option<&'static str>,
}

impl serde::Serialize for ProviderPreset {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ProviderPreset", 8)?;
        state.serialize_field("name", self.name)?;
        // 保持前端契约：account_type 是命令后缀（qq / 163 / 126 / gmail / outlook）
        state.serialize_field("account_type", self.account_type.key())?;
        state.serialize_field("imap_host", self.imap_host)?;
        state.serialize_field("imap_port", &self.imap_port)?;
        state.serialize_field("smtp_host", self.smtp_host)?;
        state.serialize_field("smtp_port", &self.smtp_port)?;
        state.serialize_field("auth_type", self.auth_type.key())?;
        state.serialize_field("oauth_provider", &self.oauth_provider)?;
        state.end()
    }
}

/// 内置服务商预设表。
pub const PROVIDER_PRESETS: [ProviderPreset; 6] = [
    ProviderPreset {
        name: "QQ邮箱",
        account_type: AccountType::QQ,
        imap_host: "imap.qq.com",
        imap_port: 993,
        smtp_host: "smtp.qq.com",
        smtp_port: 465,
        auth_type: AuthType::Password,
        oauth_provider: None,
    },
    ProviderPreset {
        name: "网易163",
        account_type: AccountType::NetEase163,
        imap_host: "imap.163.com",
        imap_port: 993,
        smtp_host: "smtp.163.com",
        smtp_port: 465,
        auth_type: AuthType::Password,
        oauth_provider: None,
    },
    ProviderPreset {
        name: "网易126",
        account_type: AccountType::NetEase126,
        imap_host: "imap.126.com",
        imap_port: 993,
        smtp_host: "smtp.126.com",
        smtp_port: 465,
        auth_type: AuthType::Password,
        oauth_provider: None,
    },
    ProviderPreset {
        name: "Gmail",
        account_type: AccountType::Gmail,
        imap_host: "imap.gmail.com",
        imap_port: 993,
        smtp_host: "smtp.gmail.com",
        smtp_port: 465,
        // Google 对第三方客户端走 OAuth2（XOAUTH2），开启「两步验证 + 应用专用密码」
        // 的旧路径已逐步下线，这里统一改为设备码授权
        auth_type: AuthType::OAuth2,
        oauth_provider: Some("google"),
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
        oauth_provider: Some("microsoft"),
    },
    ProviderPreset {
        name: "Exchange / Microsoft 365",
        account_type: AccountType::Exchange,
        imap_host: "outlook.office365.com",
        imap_port: 993,
        smtp_host: "smtp.office365.com",
        smtp_port: 587,
        // Exchange Online 与 Outlook 消费级账户同属微软账号体系，同样只接受 OAuth2
        auth_type: AuthType::OAuth2,
        oauth_provider: Some("microsoft"),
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
            RuleAction::AddLabel => "add-label",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "move-to" => Some(RuleAction::MoveTo),
            "mark-read" => Some(RuleAction::MarkRead),
            "mark-flagged" => Some(RuleAction::MarkFlagged),
            "delete" => Some(RuleAction::Delete),
            "add-label" => Some(RuleAction::AddLabel),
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
        assert_eq!(AccountType::Exchange.key(), "exchange");
        assert_eq!(AccountType::Imap.key(), "custom");
    }

    #[test]
    fn presets_cover_every_provider_once() {
        assert_eq!(provider_presets().len(), 6);
        let mut kinds: Vec<AccountType> =
            provider_presets().iter().map(|p| p.account_type).collect();
        kinds.sort_by_key(|k| k.key());
        kinds.dedup();
        assert_eq!(kinds.len(), 6, "预设里的账户类型不应重复");
    }

    #[test]
    fn presets_use_expected_ports() {
        let qq = preset_for(AccountType::QQ).expect("QQ 预设存在");
        assert_eq!(qq.imap_host, "imap.qq.com");
        assert_eq!(qq.imap_port, 993);
        assert_eq!(qq.smtp_host, "smtp.qq.com");
        assert_eq!(qq.smtp_port, 465);

        let exchange = preset_for(AccountType::Exchange).expect("Exchange 预设存在");
        assert_eq!(exchange.imap_host, "outlook.office365.com");
        assert_eq!(exchange.smtp_port, 587, "Exchange Online 走 587");
        assert_eq!(exchange.auth_type, AuthType::OAuth2);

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
    fn oauth_presets_declare_matching_provider() {
        let gmail = preset_for(AccountType::Gmail).expect("Gmail 预设存在");
        assert_eq!(gmail.auth_type, AuthType::OAuth2, "Gmail 已停用密码登录");
        assert_eq!(gmail.oauth_provider, Some("google"));

        for kind in [AccountType::Outlook, AccountType::Exchange] {
            let preset = preset_for(kind).expect("微软预设存在");
            assert_eq!(preset.auth_type, AuthType::OAuth2);
            assert_eq!(preset.oauth_provider, Some("microsoft"));
        }

        // 密码账户不该声明 OAuth2 服务商，否则前端会误走设备码授权
        for kind in [
            AccountType::QQ,
            AccountType::NetEase163,
            AccountType::NetEase126,
        ] {
            let preset = preset_for(kind).expect("密码预设存在");
            assert_eq!(preset.auth_type, AuthType::Password);
            assert_eq!(preset.oauth_provider, None);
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