//! SQLite 持久层。
//!
//! 设计要点：
//! - **一次映射**：所有查询都用同一套列清单（[`MESSAGE_COLUMNS`]）和同一个行映射函数，
//!   避免旧实现里 6 段几乎相同、却各自带 bug 的解析代码；
//! - **批量写走事务**：同步一页邮件时逐条 `INSERT` 自动提交，每条一次 fsync；
//! - **密码加密**：AES-256-GCM + 每次随机 nonce，密文格式 `aes:<base64(nonce||ciphertext)>`；
//! - **密钥绑定本机**：随机密钥由 Windows DPAPI 保护后存进 `app_meta`，
//!   旧版编译期密钥写下的 `aes:` / `enc:` 数据在打开数据库时自动迁移。

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::mail::crypto::{self, CryptoError, PasswordCipher, ENCRYPTED_PREFIX, LEGACY_PREFIX};
use crate::mail::model::{
    AccountType, AiConfig, Attachment, AuthType, AutoReplyConfig, CalendarEvent, CalendarInvite,
    CalendarReminder, CardDavConfig, CardDavContact, Contact, FolderMapping, MailAccount,
    MailAddress, MailLabel, MailFolder, MailMessage, MailRule, MailTask, MailTemplate,
    RemoteImagePolicy, RemoteImageSender, RuleAction, RuleCondition, RuleField, RuleOperator,
    ScheduledAttachment, ScheduledMail, ScheduledMailRecord, SpecialUse, VirtualFolder,
    WidgetSummary,
};
use crate::mail::text::{build_preview, escape_like, normalize_subject, PREVIEW_MAX_CHARS};

/// 持久层错误：用枚举区分数据库、JSON、密钥与业务错误，
/// 命令层可以直接 `#[from]` 转换，不再靠字符串拼接丢失错误来源。
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("数据库错误: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("序列化错误: {0}")]
    Json(#[from] serde_json::Error),
    #[error("密码密钥错误: {0}")]
    Crypto(#[from] CryptoError),
    #[error("{0}")]
    Message(String),
}

impl StoreError {
    pub fn message(message: impl Into<String>) -> Self {
        StoreError::Message(message.into())
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

/// 所有邮件查询共用的列顺序，必须与 [`message_from_row`] 的下标一一对应。
const MESSAGE_COLUMNS: &str = "id, uid, subject, sender, recipients, date, is_read, is_flagged, \
                               has_attachments, preview, body_text, body_html, folder_name, attachments, account_id, bcc, snoozed_until, \
                               list_unsubscribe, list_unsubscribe_post, calendar_invite, calendar_reply";

/// 带 `m.` 前缀的邮件列清单，供需要 JOIN `folders` 的查询使用（`messages` 必须起别名 `m`）。
///
/// 抽成函数是因为「逐列加前缀」这段逻辑在会话、统一收件箱、标签视图、虚拟文件夹四处重复，
/// 漏改一处就会让列顺序与 [`message_from_row`] 的下标错位，而且错位是静默的。
fn qualified_message_columns() -> String {
    MESSAGE_COLUMNS
        .split(',')
        .map(|column| format!("m.{}", column.trim()))
        .collect::<Vec<_>>()
        .join(", ")
}

const ACCOUNT_COLUMNS: &str =
    "id, display_name, email_address, account_type, imap_host, imap_port, \
                               smtp_host, smtp_port, username, password, use_ssl, created_at, \
                               auth_type, refresh_token, aliases";

/// 规则表的列顺序，必须与 [`rule_from_row`] 的下标一一对应。
///
/// `field` / `operator` / `value` 三列是旧版单条件规则的落库位置，保留不删（Schema 只加不删），
/// 新版把多条件写进 `conditions` JSON；读取时 `conditions` 为空才回落到旧三列。
const RULE_COLUMNS: &str =
    "id, account_id, field, operator, value, action, action_value, enabled, conditions";

/// 虚拟文件夹的列顺序，必须与 [`virtual_folder_from_row`] 的下标一一对应。
const VIRTUAL_FOLDER_COLUMNS: &str = "id, name, account_id, inbox_only, unread_only, \
                                      flagged_only, has_attachments_only, label_id, keyword";

fn json_or_default<T: serde::de::DeserializeOwned + Default>(raw: &str) -> T {
    serde_json::from_str(raw).unwrap_or_default()
}

/// FTS5 trigram 分词器按三字符切分，短于此长度的查询在索引里没有词元可匹配，
/// 必须回落到 LIKE，否则用户搜两个字会得到空结果。
const FTS_MIN_QUERY_CHARS: usize = 3;

/// 把用户输入包装成 FTS5 短语，内部双引号加倍转义。
///
/// 必须用短语而不是裸查询串：裸串里的 `-`、`*`、`OR` 会被当成查询语法，
/// 用户搜「2024-01」「a OR b」这类内容会搜错甚至直接抛语法错误。
fn fts_phrase(query: &str) -> String {
    format!("\"{}\"", query.replace('"', "\"\""))
}

/// 全文索引的建表与触发器 DDL。
///
/// 必须集中成一份常量：FTS5 虚拟表不支持 ALTER，老库升级时要整块删掉重建，
/// 若建表语句在初始化批次与升级路径各写一份，很容易出现「新库四列、升级库三列」。
/// `attachments` 列存的是附件元数据 JSON，索引它的目的是让附件文件名也能被搜到；
/// `attachment_text` 存从 PDF / DOCX 抽出来的正文，索引它才能搜到附件里的内容。
const MESSAGE_FTS_SCHEMA: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    subject, sender, recipients, attachments, attachment_text,
    content='messages', content_rowid='rowid',
    tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS messages_fts_insert AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts (rowid, subject, sender, recipients, attachments, attachment_text)
    VALUES (new.rowid, new.subject, new.sender, new.recipients, new.attachments, new.attachment_text);
END;
CREATE TRIGGER IF NOT EXISTS messages_fts_delete AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts (messages_fts, rowid, subject, sender, recipients, attachments, attachment_text)
    VALUES ('delete', old.rowid, old.subject, old.sender, old.recipients, old.attachments, old.attachment_text);
END;
CREATE TRIGGER IF NOT EXISTS messages_fts_update AFTER UPDATE OF subject, sender, recipients, attachments, attachment_text ON messages BEGIN
    INSERT INTO messages_fts (messages_fts, rowid, subject, sender, recipients, attachments, attachment_text)
    VALUES ('delete', old.rowid, old.subject, old.sender, old.recipients, old.attachments, old.attachment_text);
    INSERT INTO messages_fts (rowid, subject, sender, recipients, attachments, attachment_text)
    VALUES (new.rowid, new.subject, new.sender, new.recipients, new.attachments, new.attachment_text);
END;
";

fn virtual_folder_from_row(row: &Row<'_>) -> rusqlite::Result<VirtualFolder> {
    Ok(VirtualFolder {
        id: row.get(0)?,
        name: row.get(1)?,
        account_id: row.get(2)?,
        inbox_only: row.get::<_, i32>(3)? != 0,
        unread_only: row.get::<_, i32>(4)? != 0,
        flagged_only: row.get::<_, i32>(5)? != 0,
        has_attachments_only: row.get::<_, i32>(6)? != 0,
        label_id: row.get(7)?,
        keyword: row.get(8)?,
    })
}

/// 待办事项的列顺序，必须与 [`task_from_row`] 的下标一一对应。
const TASK_COLUMNS: &str = "id, title, note, due_at, completed, message_id, message_subject, \
                            created_at";

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<MailTask> {
    let due_at: Option<String> = row.get(3)?;
    let created_at: String = row.get(7)?;
    Ok(MailTask {
        id: row.get(0)?,
        title: row.get(1)?,
        note: row.get(2)?,
        due_at: due_at.and_then(|value| value.parse().ok()),
        completed: row.get::<_, i32>(4)? != 0,
        message_id: row.get(5)?,
        message_subject: row.get(6)?,
        created_at: created_at.parse().unwrap_or_else(|_| Utc::now()),
    })
}

/// 日历事件的列顺序，必须与 [`event_from_row`] 的下标一一对应。
const EVENT_COLUMNS: &str = "id, title, description, location, start_at, end_at, all_day, uid, \
                             rrule, reminder_minutes, source, created_at, updated_at";

fn event_from_row(row: &Row<'_>) -> rusqlite::Result<CalendarEvent> {
    let start_at: String = row.get(4)?;
    let end_at: String = row.get(5)?;
    let created_at: String = row.get(11)?;
    let updated_at: String = row.get(12)?;
    Ok(CalendarEvent {
        id: row.get(0)?,
        title: row.get(1)?,
        description: row.get(2)?,
        location: row.get(3)?,
        // 时间列损坏时退回当前时间而不是整表读取失败：一条脏数据不该让日历打不开
        start_at: start_at.parse().unwrap_or_else(|_| Utc::now()),
        end_at: end_at.parse().unwrap_or_else(|_| Utc::now()),
        all_day: row.get::<_, i32>(6)? != 0,
        uid: row.get(7)?,
        rrule: row.get(8)?,
        reminder_minutes: row.get(9)?,
        source: row.get(10)?,
        created_at: created_at.parse().unwrap_or_else(|_| Utc::now()),
        updated_at: updated_at.parse().unwrap_or_else(|_| Utc::now()),
    })
}

/// 定时发送任务的列顺序，必须与 [`scheduled_mail_from_row`] 的下标一一对应。
const SCHEDULED_COLUMNS: &str = "id, account_id, from_addr, to_addrs, cc_addrs, bcc_addrs, \
                                subject, body_text, body_html, attachments, scheduled_at, \
                                created_at, status, last_error";

/// 定时时间统一存成「秒级 + Z 结尾」的 RFC 3339。
///
/// 长度固定，到期判断可以直接用 SQL 字符串比较；`to_rfc3339` 的纳秒部分变长，
/// 会让「同一秒内」的比较结果取决于小数位数而不是时间本身。
fn scheduled_timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_account_type(stored: &str) -> AccountType {
    match stored {
        // 新写入值见 `AccountType::key()`，旧库里是 `{:?}` 形式
        "QQ" | "qq" => AccountType::QQ,
        "NetEase163" | "163" => AccountType::NetEase163,
        "NetEase126" | "126" => AccountType::NetEase126,
        "Gmail" | "gmail" => AccountType::Gmail,
        "Outlook" | "outlook" => AccountType::Outlook,
        "Exchange" | "exchange" => AccountType::Exchange,
        "Pop3" | "pop3" => AccountType::Pop3,
        _ => AccountType::Imap,
    }
}

/// 可选的敏感字段（目前是 refresh token）落库时的统一写法。
///
/// 空值必须保持空串：`PasswordCipher::encrypt("")` 会产出 `aes:...` 密文，
/// 读取时 `is_empty()` 判空失效，会把「没有 token」误判成「有 token」。
fn encrypt_optional_secret(cipher: &PasswordCipher, value: Option<&str>) -> String {
    match value {
        Some(secret) if !secret.is_empty() => cipher.encrypt(secret),
        _ => String::new(),
    }
}

fn account_from_row(row: &Row<'_>, cipher: &PasswordCipher) -> rusqlite::Result<MailAccount> {
    let account_type: String = row.get(3)?;
    let use_ssl: i32 = row.get(10)?;
    let created_at: String = row.get(11)?;
    let password: String = row.get(9)?;
    let auth_type: String = row.get(12)?;
    let refresh_token: String = row.get(13)?;
    let aliases: String = row.get(14)?;
    Ok(MailAccount {
        id: row.get(0)?,
        display_name: row.get(1)?,
        email_address: row.get(2)?,
        account_type: parse_account_type(&account_type),
        imap_host: row.get(4)?,
        imap_port: row.get(5)?,
        smtp_host: row.get(6)?,
        smtp_port: row.get(7)?,
        username: row.get(8)?,
        password: cipher.decrypt_or_plain(&password),
        use_ssl: use_ssl != 0,
        created_at: created_at.parse().unwrap_or_else(|_| Utc::now()),
        auth_type: AuthType::from_key(&auth_type).unwrap_or_default(),
        refresh_token: if refresh_token.is_empty() {
            None
        } else {
            // 兼容历史库：空 token 曾被加密成 `aes:...`，解密后为空串也应视为「没有 token」。
            let plain = cipher.decrypt_or_plain(&refresh_token);
            if plain.is_empty() {
                None
            } else {
                Some(plain)
            }
        },
        aliases: json_or_default(&aliases),
    })
}

/// CardDAV 配置的行映射。密码与账户密码同一套加解密入口，禁止明文落库。
fn carddav_config_from_row(
    row: &Row<'_>,
    cipher: &PasswordCipher,
) -> rusqlite::Result<CardDavConfig> {
    let password: String = row.get(4)?;
    let enabled: i32 = row.get(5)?;
    let last_sync: Option<String> = row.get(6)?;
    Ok(CardDavConfig {
        account_id: row.get(0)?,
        base_url: row.get(1)?,
        book_url: row.get(2)?,
        username: row.get(3)?,
        password: cipher.decrypt_or_plain(&password),
        enabled: enabled != 0,
        last_sync: last_sync.and_then(|value| value.parse().ok()),
    })
}

fn message_from_row(row: &Row<'_>) -> rusqlite::Result<MailMessage> {
    let sender: String = row.get(3)?;
    let recipients: String = row.get(4)?;
    let date: Option<String> = row.get(5)?;
    let attachments: String = row.get(13)?;
    let bcc: String = row.get(15)?;
    let snoozed_until: Option<String> = row.get(16)?;
    let list_unsubscribe: Option<String> = row.get(17)?;
    let list_unsubscribe_post: Option<String> = row.get(18)?;
    let calendar_invite: Option<String> = row.get(19)?;
    let calendar_reply: Option<String> = row.get(20)?;
    Ok(MailMessage {
        id: row.get(0)?,
        account_id: row.get(14)?,
        uid: row.get(1)?,
        subject: row.get(2)?,
        from: json_or_default(&sender),
        to: json_or_default(&recipients),
        cc: Vec::new(),
        bcc: json_or_default(&bcc),
        date: date.and_then(|value| value.parse().ok()),
        flags: Vec::new(),
        is_read: row.get::<_, i32>(6)? != 0,
        is_flagged: row.get::<_, i32>(7)? != 0,
        has_attachments: row.get::<_, i32>(8)? != 0,
        preview: row.get(9)?,
        body_text: row.get(10)?,
        body_html: row.get(11)?,
        folder: row.get(12)?,
        attachments: json_or_default(&attachments),
        snoozed_until: snoozed_until.and_then(|value| value.parse().ok()),
        // 标签不在列清单里，查询结束后由 attach_labels 统一补齐
        labels: Vec::new(),
        list_unsubscribe,
        list_unsubscribe_post,
        // 落库时按 JSON 存邀请；解析失败只当没有邀请，不让一条脏数据拖垮整封邮件
        calendar_invite: calendar_invite.and_then(|value| serde_json::from_str(&value).ok()),
        calendar_reply: calendar_reply.unwrap_or_default(),
    })
}

/// 定时发送任务的行映射。第二个返回值是完整附件（含 base64 正文），
/// 列表接口只用第一个返回值里的元数据，调度线程才需要正文。
fn scheduled_mail_from_row(
    row: &Row<'_>,
) -> rusqlite::Result<(ScheduledMail, Vec<ScheduledAttachment>)> {
    let from: String = row.get(2)?;
    let to: String = row.get(3)?;
    let cc: String = row.get(4)?;
    let bcc: String = row.get(5)?;
    let attachments_json: String = row.get(9)?;
    let scheduled_at: String = row.get(10)?;
    let created_at: String = row.get(11)?;
    let attachments: Vec<ScheduledAttachment> = json_or_default(&attachments_json);
    Ok((
        ScheduledMail {
            id: row.get(0)?,
            account_id: row.get(1)?,
            from: serde_json::from_str(&from).unwrap_or(MailAddress {
                name: None,
                address: String::new(),
            }),
            to: json_or_default(&to),
            cc: json_or_default(&cc),
            bcc: json_or_default(&bcc),
            subject: row.get(6)?,
            body_text: row.get(7)?,
            body_html: row.get(8)?,
            attachments: attachments.iter().map(ScheduledAttachment::metadata).collect(),
            scheduled_at: scheduled_at.parse().unwrap_or_else(|_| Utc::now()),
            created_at: created_at.parse().unwrap_or_else(|_| Utc::now()),
            status: row.get(12)?,
            last_error: row.get(13)?,
        },
        attachments,
    ))
}

fn folder_from_row(row: &Row<'_>) -> rusqlite::Result<MailFolder> {
    let special_use: Option<String> = row.get(3)?;
    Ok(MailFolder {
        name: row.get(0)?,
        display_name: row.get(1)?,
        delimiter: row.get(2)?,
        attributes: Vec::new(),
        unread_count: row.get::<_, i64>(4)? as u32,
        total_count: row.get::<_, i64>(5)? as u32,
        special_use: special_use.and_then(|value| match value.as_str() {
            "Inbox" => Some(SpecialUse::Inbox),
            "Sent" => Some(SpecialUse::Sent),
            "Drafts" => Some(SpecialUse::Drafts),
            "Trash" => Some(SpecialUse::Trash),
            "Junk" => Some(SpecialUse::Junk),
            "Archive" => Some(SpecialUse::Archive),
            "Flagged" => Some(SpecialUse::Flagged),
            "Important" => Some(SpecialUse::Important),
            _ => None,
        }),
        subscribed: row.get::<_, i64>(6)? != 0,
    })
}

fn rule_from_row(row: &Row<'_>) -> rusqlite::Result<MailRule> {
    let field: String = row.get(2)?;
    let operator: String = row.get(3)?;
    let value: String = row.get(4)?;
    let action: String = row.get(5)?;
    // 新版多条件写在 conditions JSON；老库这一列是空串，回落到旧的三列单条件
    let raw_conditions: String = row.get(8)?;
    let conditions: Vec<RuleCondition> = json_or_default(&raw_conditions);
    let conditions = if conditions.is_empty() {
        vec![RuleCondition {
            field: RuleField::from_key(&field).unwrap_or(RuleField::Subject),
            operator: RuleOperator::from_key(&operator).unwrap_or(RuleOperator::Contains),
            value,
        }]
    } else {
        conditions
    };
    Ok(MailRule {
        id: row.get(0)?,
        account_id: row.get(1)?,
        conditions,
        action: RuleAction::from_key(&action).unwrap_or(RuleAction::MoveTo),
        action_value: row.get(6)?,
        enabled: row.get::<_, i32>(7)? != 0,
    })
}

/// 本地草稿的快照，供「同步到服务器草稿箱」使用。
///
/// 一次查询取齐构造报文所需的字段，命令层不必为了拼一封草稿反复回库。
pub struct DraftSnapshot {
    pub account_id: String,
    pub folder_name: String,
    pub subject: String,
    /// 发件人，JSON 数组
    pub sender: String,
    /// 收件人，JSON 数组
    pub recipients: String,
    /// 密送，JSON 数组
    pub bcc: String,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    /// 上一次同步到服务器时服务器分配的 UID，0 表示还没同步过
    pub remote_uid: u32,
}

/// 自动回复配置在 `app_meta` 里的键名。按账户分键，互不覆盖。
fn auto_reply_config_key(account_id: &str) -> String {
    format!("auto_reply_config:{}", account_id)
}

/// 自动回复去重记录（发件人 → 上次回复时间）在 `app_meta` 里的键名。
fn auto_reply_log_key(account_id: &str) -> String {
    format!("auto_reply_log:{}", account_id)
}

/// AI 助手配置在 `app_meta` 里的键名。全局一份：同一把 key 给所有账户用，
/// 按账户分份只会让用户把同一个 key 重复填多次。
const AI_CONFIG_KEY: &str = "ai_config";

pub struct MailStore {
    conn: Connection,
    cipher: PasswordCipher,
}

impl MailStore {
    pub fn new(db_path: &str) -> StoreResult<Self> {
        Self::from_connection(Connection::open(db_path)?)
    }

    fn from_connection(conn: Connection) -> StoreResult<Self> {
        let mut store = MailStore {
            conn,
            // 占位密钥，init_tables 后会从数据库里取出真正的 DPAPI 密钥
            cipher: PasswordCipher::generate()?,
        };
        store.init_tables()?;
        store.cipher = store.load_or_create_cipher()?;
        store.migrate_passwords()?;
        Ok(store)
    }

    /// 仅测试使用：内存数据库，无需文件、无副作用。
    #[cfg(test)]
    pub fn in_memory() -> StoreResult<Self> {
        let store = MailStore {
            conn: Connection::open_in_memory()?,
            cipher: PasswordCipher::generate()?,
        };
        store.init_tables()?;
        store.migrate_passwords()?;
        Ok(store)
    }

    /// 从 `app_meta` 取出 DPAPI 保护过的密钥；首次运行时生成并落库。
    ///
    /// 如果密钥无法解保护（典型情况：数据库被复制到了另一台电脑/另一个 Windows 用户），
    /// 只有当所有密码仍能用旧版编译期密钥解开时，才重新生成密钥并自动迁移；
    /// 否则直接报错，绝不静默覆盖用户数据。
    fn load_or_create_cipher(&self) -> StoreResult<PasswordCipher> {
        let stored: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT value FROM app_meta WHERE key = 'password_key'",
                [],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(blob) = stored {
            return match PasswordCipher::from_protected(&blob) {
                Ok(cipher) => Ok(cipher),
                Err(error) if self.all_passwords_are_legacy()? => {
                    log::warn!(
                        "数据库中的密码密钥无法由当前 Windows 用户解密（{}），检测到旧版数据，重新生成密钥并迁移",
                        error
                    );
                    self.create_and_store_cipher()
                }
                Err(error) => Err(StoreError::Crypto(error)),
            };
        }

        self.create_and_store_cipher()
    }

    fn create_and_store_cipher(&self) -> StoreResult<PasswordCipher> {
        let cipher = PasswordCipher::generate()?;
        let protected = cipher.to_protected()?;
        self.conn.execute(
            "INSERT OR REPLACE INTO app_meta (key, value) VALUES ('password_key', ?1)",
            params![protected],
        )?;
        Ok(cipher)
    }

    /// 数据库中是否还存在「旧密钥能解开、新密钥解不开」的密码。
    fn all_passwords_are_legacy(&self) -> StoreResult<bool> {
        let mut stmt = self.conn.prepare("SELECT password FROM accounts")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            let stored = row?;
            if self.cipher.decrypt(&stored).is_some() {
                continue;
            }
            if crypto::decrypt_legacy(&stored).is_some() {
                continue;
            }
            if !stored.starts_with(ENCRYPTED_PREFIX) && !stored.starts_with(LEGACY_PREFIX) {
                // 历史明文密码同样可以安全迁移
                continue;
            }
            return Ok(false);
        }
        Ok(true)
    }

    /// 把旧版 `aes:` / `enc:` / 明文密码统一改写为当前密钥的 `aes:` 密文。
    fn migrate_passwords(&self) -> StoreResult<()> {
        let mut stmt = self.conn.prepare("SELECT id, password FROM accounts")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let accounts: Vec<(String, String)> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        for (id, stored) in accounts {
            if self.cipher.decrypt(&stored).is_some() {
                continue;
            }
            let plain = match crypto::decrypt_legacy(&stored) {
                Some(plain) => plain,
                None if !stored.starts_with(ENCRYPTED_PREFIX)
                    && !stored.starts_with(LEGACY_PREFIX) =>
                {
                    stored.clone()
                }
                None => continue,
            };
            let encrypted = self.cipher.encrypt(&plain);
            self.conn.execute(
                "UPDATE accounts SET password = ?1 WHERE id = ?2",
                params![encrypted, id],
            )?;
        }
        Ok(())
    }

    fn init_tables(&self) -> StoreResult<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS app_meta (
                key TEXT PRIMARY KEY,
                value BLOB NOT NULL
            );
            CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY,
                display_name TEXT NOT NULL,
                email_address TEXT NOT NULL,
                account_type TEXT NOT NULL,
                imap_host TEXT NOT NULL,
                imap_port INTEGER NOT NULL,
                smtp_host TEXT NOT NULL,
                smtp_port INTEGER NOT NULL,
                username TEXT NOT NULL,
                password TEXT NOT NULL,
                use_ssl INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL,
                folder_mapping TEXT NOT NULL DEFAULT '{}'
            );
            CREATE TABLE IF NOT EXISTS folders (
                account_id TEXT NOT NULL,
                name TEXT NOT NULL,
                display_name TEXT NOT NULL,
                delimiter TEXT NOT NULL,
                special_use TEXT,
                unread_count INTEGER NOT NULL DEFAULT 0,
                total_count INTEGER NOT NULL DEFAULT 0,
                subscribed INTEGER NOT NULL DEFAULT 1,
                uid_validity INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (account_id, name),
                FOREIGN KEY (account_id) REFERENCES accounts(id)
            );
            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_name TEXT NOT NULL,
                uid INTEGER NOT NULL,
                subject TEXT NOT NULL,
                sender TEXT NOT NULL,
                recipients TEXT NOT NULL,
                date TEXT,
                is_read INTEGER NOT NULL DEFAULT 0,
                is_flagged INTEGER NOT NULL DEFAULT 0,
                has_attachments INTEGER NOT NULL DEFAULT 0,
                preview TEXT NOT NULL DEFAULT '',
                body_text TEXT,
                body_html TEXT,
                attachments TEXT NOT NULL DEFAULT '[]',
                bcc TEXT NOT NULL DEFAULT '[]',
                snoozed_until TEXT DEFAULT NULL,
                attachment_text TEXT NOT NULL DEFAULT '',
                remote_uid INTEGER NOT NULL DEFAULT 0,
                list_unsubscribe TEXT DEFAULT NULL,
                list_unsubscribe_post TEXT DEFAULT NULL,
                calendar_invite TEXT DEFAULT NULL,
                calendar_reply TEXT DEFAULT NULL,
                FOREIGN KEY (account_id) REFERENCES accounts(id)
            );
            CREATE INDEX IF NOT EXISTS idx_messages_folder ON messages(account_id, folder_name);
            CREATE INDEX IF NOT EXISTS idx_messages_uid ON messages(account_id, folder_name, uid);
            -- 全文索引不在这里建：它的触发器引用 attachments 列，而老库的 messages
            -- 要先补列才能建触发器，统一放到补列之后的 ensure_message_index 里处理。
            CREATE TABLE IF NOT EXISTS rules (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                field TEXT NOT NULL,
                operator TEXT NOT NULL,
                value TEXT NOT NULL,
                action TEXT NOT NULL,
                action_value TEXT NOT NULL DEFAULT '',
                enabled INTEGER NOT NULL DEFAULT 1,
                conditions TEXT NOT NULL DEFAULT '[]',
                FOREIGN KEY (account_id) REFERENCES accounts(id)
            );
            CREATE TABLE IF NOT EXISTS mail_templates (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                subject TEXT NOT NULL DEFAULT '',
                body_text TEXT NOT NULL DEFAULT '',
                body_html TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS scheduled_mails (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                from_addr TEXT NOT NULL,
                to_addrs TEXT NOT NULL,
                cc_addrs TEXT NOT NULL DEFAULT '[]',
                bcc_addrs TEXT NOT NULL DEFAULT '[]',
                subject TEXT NOT NULL DEFAULT '',
                body_text TEXT NOT NULL DEFAULT '',
                body_html TEXT,
                attachments TEXT NOT NULL DEFAULT '[]',
                scheduled_at TEXT NOT NULL,
                created_at TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                last_error TEXT NOT NULL DEFAULT '',
                FOREIGN KEY (account_id) REFERENCES accounts(id)
            );
            CREATE INDEX IF NOT EXISTS idx_scheduled_mails_status_time
                ON scheduled_mails(status, scheduled_at);
            CREATE TABLE IF NOT EXISTS labels (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                color TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS message_labels (
                message_id TEXT NOT NULL,
                label_id TEXT NOT NULL,
                PRIMARY KEY (message_id, label_id)
            );
            CREATE INDEX IF NOT EXISTS idx_message_labels_label
                ON message_labels(label_id);
            CREATE TABLE IF NOT EXISTS virtual_folders (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                account_id TEXT DEFAULT NULL,
                inbox_only INTEGER NOT NULL DEFAULT 0,
                unread_only INTEGER NOT NULL DEFAULT 0,
                flagged_only INTEGER NOT NULL DEFAULT 0,
                has_attachments_only INTEGER NOT NULL DEFAULT 0,
                label_id TEXT DEFAULT NULL,
                keyword TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS remote_image_senders (
                address TEXT PRIMARY KEY,
                policy TEXT NOT NULL DEFAULT 'allow'
            );
            CREATE TABLE IF NOT EXISTS mail_tasks (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                note TEXT NOT NULL DEFAULT '',
                due_at TEXT DEFAULT NULL,
                completed INTEGER NOT NULL DEFAULT 0,
                message_id TEXT DEFAULT NULL,
                message_subject TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_mail_tasks_completed_due
                ON mail_tasks(completed, due_at);
            CREATE TABLE IF NOT EXISTS pending_draft_deletes (
                account_id TEXT NOT NULL,
                folder_name TEXT NOT NULL,
                remote_uid INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                PRIMARY KEY (account_id, folder_name, remote_uid)
            );
            -- POP3 没有 UID，只有 UIDL 字符串；本地 uid 是自己分配的排序/定位键。
            -- 这张表就是「本地见过哪些服务器邮件」的唯一依据：
            -- ignored = 1 表示这封邮件在本地被删过，同步时必须继续跳过，
            -- 否则 POP3 会把服务器上的原邮件当成新邮件重新拉下来。
            CREATE TABLE IF NOT EXISTS pop3_messages (
                account_id TEXT NOT NULL,
                uidl TEXT NOT NULL,
                local_uid INTEGER NOT NULL,
                ignored INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                PRIMARY KEY (account_id, uidl)
            );
            CREATE INDEX IF NOT EXISTS idx_pop3_messages_uid
                ON pop3_messages(account_id, local_uid);
            -- CardDAV 地址簿配置：与 accounts 分开存，凭据可以完全不同。
            -- password 与账户密码走同一套 PasswordCipher 加密，绝不落明文。
            CREATE TABLE IF NOT EXISTS carddav_accounts (
                account_id TEXT PRIMARY KEY,
                base_url TEXT NOT NULL,
                book_url TEXT NOT NULL DEFAULT '',
                username TEXT NOT NULL,
                password TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                last_sync TEXT DEFAULT NULL
            );
            -- 地址簿联系人缓存。href 是服务器给的资源地址，跨会话稳定，
            -- 用它而不是 UID 做主键的一部分：少数服务端不下发 UID。
            CREATE TABLE IF NOT EXISTS carddav_contacts (
                account_id TEXT NOT NULL,
                href TEXT NOT NULL,
                uid TEXT NOT NULL DEFAULT '',
                name TEXT NOT NULL DEFAULT '',
                address TEXT NOT NULL,
                etag TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL,
                PRIMARY KEY (account_id, href)
            );
            CREATE INDEX IF NOT EXISTS idx_carddav_contacts_address
                ON carddav_contacts(account_id, address);
            -- 本地日历事件：纯本地，导入导出走 .ics，不做 CalDAV 同步。
            -- uid 是 iCalendar UID，导入时按它去重；本地新建时由 id 派生。
            CREATE TABLE IF NOT EXISTS calendar_events (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                location TEXT NOT NULL DEFAULT '',
                start_at TEXT NOT NULL,
                end_at TEXT NOT NULL,
                all_day INTEGER NOT NULL DEFAULT 0,
                uid TEXT NOT NULL DEFAULT '',
                rrule TEXT NOT NULL DEFAULT '',
                reminder_minutes INTEGER DEFAULT NULL,
                source TEXT NOT NULL DEFAULT 'local',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_calendar_events_start
                ON calendar_events(start_at);
            -- 提醒排期：fire_at 是「应该弹通知的时刻」，由开始时间减去提前分钟数得出。
            -- last_notified_at 非空即视为已提醒，是去重的唯一依据；
            -- 稍后提醒会把它清空并把 fire_at 推后，于是还能再命中一次。
            CREATE TABLE IF NOT EXISTS calendar_reminders (
                event_id TEXT PRIMARY KEY,
                fire_at TEXT NOT NULL,
                last_notified_at TEXT DEFAULT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_calendar_reminders_due
                ON calendar_reminders(last_notified_at, fire_at);",
        )?;

        // 老库补列：先确认列不存在再 ALTER，避免把「列已存在」的真实错误吞掉。
        self.add_column_if_missing(
            "messages",
            "attachments",
            "ALTER TABLE messages ADD COLUMN attachments TEXT NOT NULL DEFAULT '[]'",
        )?;
        self.add_column_if_missing(
            "messages",
            "bcc",
            "ALTER TABLE messages ADD COLUMN bcc TEXT NOT NULL DEFAULT '[]'",
        )?;
        self.add_column_if_missing(
            "messages",
            "snoozed_until",
            "ALTER TABLE messages ADD COLUMN snoozed_until TEXT DEFAULT NULL",
        )?;
        self.add_column_if_missing(
            "messages",
            "attachment_text",
            "ALTER TABLE messages ADD COLUMN attachment_text TEXT NOT NULL DEFAULT ''",
        )?;
        // 本地草稿（uid = 0）同步到服务器草稿箱后，服务器分配的真实 UID 存在这里；
        // 同步、删除都靠它认出「服务器上的那一份就是本机这条草稿」。
        self.add_column_if_missing(
            "messages",
            "remote_uid",
            "ALTER TABLE messages ADD COLUMN remote_uid INTEGER NOT NULL DEFAULT 0",
        )?;
        // 退订头只有取正文时才拿得到，老库里的旧邮件补列后保持 NULL（无退订入口），
        // 重新取一次正文即可补上，不需要回填历史数据。
        self.add_column_if_missing(
            "messages",
            "list_unsubscribe",
            "ALTER TABLE messages ADD COLUMN list_unsubscribe TEXT DEFAULT NULL",
        )?;
        self.add_column_if_missing(
            "messages",
            "list_unsubscribe_post",
            "ALTER TABLE messages ADD COLUMN list_unsubscribe_post TEXT DEFAULT NULL",
        )?;
        // 会议邀请与退订头同源：都只在取正文时解析得到，老库补列后为 NULL，
        // 重新取一次正文即可补上，不回填历史数据。
        self.add_column_if_missing(
            "messages",
            "calendar_invite",
            "ALTER TABLE messages ADD COLUMN calendar_invite TEXT DEFAULT NULL",
        )?;
        // 回复状态是本地记录：服务器侧以已发送文件夹里的回复邮件为准，
        // 这里只用来在阅读器上标出「已接受 / 已拒绝」。
        self.add_column_if_missing(
            "messages",
            "calendar_reply",
            "ALTER TABLE messages ADD COLUMN calendar_reply TEXT DEFAULT NULL",
        )?;
        self.add_column_if_missing(
            "accounts",
            "folder_mapping",
            "ALTER TABLE accounts ADD COLUMN folder_mapping TEXT NOT NULL DEFAULT '{}'",
        )?;
        self.add_column_if_missing(
            "folders",
            "subscribed",
            "ALTER TABLE folders ADD COLUMN subscribed INTEGER NOT NULL DEFAULT 1",
        )?;
        self.add_column_if_missing(
            "folders",
            "uid_validity",
            "ALTER TABLE folders ADD COLUMN uid_validity INTEGER NOT NULL DEFAULT 0",
        )?;
        self.add_column_if_missing(
            "accounts",
            "auth_type",
            "ALTER TABLE accounts ADD COLUMN auth_type TEXT NOT NULL DEFAULT 'password'",
        )?;
        self.add_column_if_missing(
            "accounts",
            "refresh_token",
            "ALTER TABLE accounts ADD COLUMN refresh_token TEXT NOT NULL DEFAULT ''",
        )?;
        self.add_column_if_missing(
            "accounts",
            "aliases",
            "ALTER TABLE accounts ADD COLUMN aliases TEXT NOT NULL DEFAULT '[]'",
        )?;
        self.add_column_if_missing(
            "rules",
            "conditions",
            "ALTER TABLE rules ADD COLUMN conditions TEXT NOT NULL DEFAULT '[]'",
        )?;

        // 老库升级：FTS 虚拟表第一次建出来时索引是空的，必须回填一次，
        // 否则老用户的搜索会从「有结果」突然变成「什么都搜不到」。
        self.ensure_message_index()?;

        Ok(())
    }

    /// 建立或升级全文索引，并在需要时把已有邮件回填进去。
    ///
    /// 三种情形共用一份 DDL：
    /// 1. 新库：索引表不存在，建表后回填；
    /// 2. 老库（三列 / 四列索引，附件正文搜不到）：FTS5 不支持 ALTER，只能整块删表重建再回填；
    /// 3. 已升级但索引为空：靠 `app_meta` 标记只回填一次。
    ///
    /// 不能靠「FTS 表行数为 0」判断：external content 表的行数来自 `messages`，
    /// 索引空了照样能读出全部行，判不出索引是否已建。
    fn ensure_message_index(&self) -> StoreResult<()> {
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages_fts'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        // 老库的索引只覆盖 subject/sender/recipients，必须按建表语句里有没有最新的
        // attachment_text 列来判断，光看 meta 标记会把没升级的库当成已建好。
        let needs_recreate = match existing.as_deref() {
            None => true,
            Some(sql) => !sql.contains("attachment_text"),
        };
        if needs_recreate {
            // 先清掉「已建好」标记：老库的标记本来就是 1，若重建途中进程被杀，
            // 下次启动会看到「新表 + 标记已建」而跳过回填，索引永远空着、搜索全空。
            // 标记后置的写法保证崩溃后一定重新回填。
            self.conn
                .execute("DELETE FROM app_meta WHERE key = 'messages_fts_built'", [])?;
            // 触发器是独立对象，删表不会带走它们，必须一并删掉再按新列重建
            self.conn.execute_batch(
                "DROP TRIGGER IF EXISTS messages_fts_insert;
                 DROP TRIGGER IF EXISTS messages_fts_delete;
                 DROP TRIGGER IF EXISTS messages_fts_update;
                 DROP TABLE IF EXISTS messages_fts;",
            )?;
            self.conn.execute_batch(MESSAGE_FTS_SCHEMA)?;
            self.conn
                .execute("INSERT INTO messages_fts (messages_fts) VALUES ('rebuild')", [])?;
            self.set_meta_string("messages_fts_built", "1")?;
            return Ok(());
        }
        if self.get_meta_string("messages_fts_built")?.is_some() {
            return Ok(());
        }
        self.conn
            .execute("INSERT INTO messages_fts (messages_fts) VALUES ('rebuild')", [])?;
        self.set_meta_string("messages_fts_built", "1")?;
        Ok(())
    }

    fn add_column_if_missing(
        &self,
        table: &str,
        column: &str,
        ddl: &str,
    ) -> Result<(), rusqlite::Error> {
        if self.column_exists(table, column)? {
            return Ok(());
        }
        self.conn.execute_batch(ddl)
    }

    fn column_exists(&self, table: &str, column: &str) -> Result<bool, rusqlite::Error> {
        let mut stmt = self
            .conn
            .prepare(&format!("PRAGMA table_info({})", table))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if name == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn save_account(&self, account: &MailAccount) -> StoreResult<()> {
        // 用 UPSERT 而不是 INSERT OR REPLACE：后者会先删后插，丢掉 created_at / folder_mapping 等
        // 本次没有传入的列。
        self.conn
            .execute(
                "INSERT INTO accounts (id, display_name, email_address, account_type, imap_host, imap_port, smtp_host, smtp_port, username, password, use_ssl, created_at, folder_mapping, auth_type, refresh_token, aliases)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, '{}', ?13, ?14, ?15)
                 ON CONFLICT(id) DO UPDATE SET
                    display_name = excluded.display_name,
                    email_address = excluded.email_address,
                    account_type = excluded.account_type,
                    imap_host = excluded.imap_host,
                    imap_port = excluded.imap_port,
                    smtp_host = excluded.smtp_host,
                    smtp_port = excluded.smtp_port,
                    username = excluded.username,
                    password = excluded.password,
                    use_ssl = excluded.use_ssl,
                    auth_type = excluded.auth_type,
                    refresh_token = excluded.refresh_token,
                    aliases = excluded.aliases",
                params![
                    account.id,
                    account.display_name,
                    account.email_address,
                    format!("{:?}", account.account_type),
                    account.imap_host,
                    account.imap_port,
                    account.smtp_host,
                    account.smtp_port,
                    account.username,
                    self.cipher.encrypt(&account.password),
                    account.use_ssl as i32,
                    account.created_at.to_rfc3339(),
                    account.auth_type.key(),
                    encrypt_optional_secret(&self.cipher, account.refresh_token.as_deref()),
                    serde_json::to_string(&account.aliases)?,
                ],
            )
            ?;
        Ok(())
    }

    pub fn list_accounts(&self) -> StoreResult<Vec<MailAccount>> {
        self.query_accounts(&format!("SELECT {} FROM accounts", ACCOUNT_COLUMNS), [])
    }

    fn query_accounts(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> StoreResult<Vec<MailAccount>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params, |row| account_from_row(row, &self.cipher))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn update_account(&self, account: &MailAccount) -> StoreResult<()> {
        self.conn
            .execute(
                "UPDATE accounts SET display_name = ?1, email_address = ?2, account_type = ?3, imap_host = ?4, imap_port = ?5, smtp_host = ?6, smtp_port = ?7, username = ?8, password = ?9, use_ssl = ?10, auth_type = ?11, refresh_token = ?12 WHERE id = ?13",
                params![
                    account.display_name,
                    account.email_address,
                    format!("{:?}", account.account_type),
                    account.imap_host,
                    account.imap_port,
                    account.smtp_host,
                    account.smtp_port,
                    account.username,
                    self.cipher.encrypt(&account.password),
                    account.use_ssl as i32,
                    account.auth_type.key(),
                    encrypt_optional_secret(&self.cipher, account.refresh_token.as_deref()),
                    account.id,
                ],
            )
            ?;
        Ok(())
    }

    /// 只更新 OAuth2 轮换后的 refresh token，其余字段一律不动。
    ///
    /// 微软刷新 access token 时会轮换 refresh token，旧值迟早失效；不回写库的话
    /// 进程重启后仍读旧值，最终表现为「突然认证失败、只能重新授权」。
    pub fn set_account_refresh_token(
        &self,
        account_id: &str,
        refresh_token: &str,
    ) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE accounts SET refresh_token = ?1 WHERE id = ?2",
            params![
                encrypt_optional_secret(&self.cipher, Some(refresh_token)),
                account_id,
            ],
        )?;
        Ok(())
    }

    /// 读取 `app_meta` 里的字符串配置（如 Microsoft 应用 client_id），不存在时返回 `None`。
    pub fn get_meta_string(&self, key: &str) -> StoreResult<Option<String>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM app_meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw)
    }

    /// 写入（或覆盖）`app_meta` 里的字符串配置；传空串等同于删除该键。
    pub fn set_meta_string(&self, key: &str, value: &str) -> StoreResult<()> {
        if value.trim().is_empty() {
            self.conn
                .execute("DELETE FROM app_meta WHERE key = ?1", params![key])?;
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO app_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// 读取某账户的休假自动回复配置；从未配置过时返回关闭状态的默认值。
    ///
    /// 配置存 `app_meta` 而不是新建表：一个账户一份 JSON，读写都走已有的键值接口，
    /// 老库升级不需要任何 DDL。
    pub fn get_auto_reply_config(&self, account_id: &str) -> StoreResult<AutoReplyConfig> {
        let key = auto_reply_config_key(account_id);
        match self.get_meta_string(&key)? {
            Some(raw) => Ok(serde_json::from_str(&raw)?),
            None => Ok(AutoReplyConfig::new(account_id)),
        }
    }

    pub fn save_auto_reply_config(&self, config: &AutoReplyConfig) -> StoreResult<()> {
        let key = auto_reply_config_key(&config.account_id);
        let raw = serde_json::to_string(config)?;
        self.set_meta_string(&key, &raw)
    }

    /// 查询某个发件人上次被自动回复的时间。
    pub fn auto_reply_last(&self, account_id: &str, sender: &str) -> StoreResult<Option<DateTime<Utc>>> {
        let log = self.auto_reply_log(account_id)?;
        Ok(log.get(&sender.to_ascii_lowercase()).copied())
    }

    /// 记录一次已回复，并把超出窗口的记录清掉。
    ///
    /// 只增不删会让 `app_meta` 里的键值无限膨胀；超出窗口的发件人不会再有判定价值，
    /// 顺手剪掉即可，也避免长期运行后 JSON 越来越大。
    pub fn mark_auto_replied(
        &self,
        account_id: &str,
        sender: &str,
        now: DateTime<Utc>,
    ) -> StoreResult<()> {
        let mut log = self.auto_reply_log(account_id)?;
        let cutoff = now - Duration::days(crate::mail::auto_reply::DEDUPE_WINDOW_DAYS);
        log.retain(|_, at| *at >= cutoff);
        log.insert(sender.to_ascii_lowercase(), now);
        let key = auto_reply_log_key(account_id);
        let raw = serde_json::to_string(&log)?;
        self.set_meta_string(&key, &raw)
    }

    fn auto_reply_log(&self, account_id: &str) -> StoreResult<HashMap<String, DateTime<Utc>>> {
        let key = auto_reply_log_key(account_id);
        match self.get_meta_string(&key)? {
            Some(raw) => Ok(serde_json::from_str(&raw)?),
            None => Ok(HashMap::new()),
        }
    }

    /// 读取 AI 助手配置；从未配置过时返回关闭且全空的默认值。
    ///
    /// `api_key` 与账户密码同一套加密入口：落库是密文，读出才解密。
    /// 空串必须保持空串，否则前端会把「没填 key」显示成一串密文。
    pub fn get_ai_config(&self) -> StoreResult<AiConfig> {
        let Some(raw) = self.get_meta_string(AI_CONFIG_KEY)? else {
            return Ok(AiConfig::default());
        };
        let mut config: AiConfig = serde_json::from_str(&raw)?;
        config.api_key = if config.api_key.is_empty() {
            String::new()
        } else {
            self.cipher.decrypt_or_plain(&config.api_key)
        };
        Ok(config)
    }

    pub fn save_ai_config(&self, config: &AiConfig) -> StoreResult<()> {
        let mut stored = config.clone();
        stored.api_key = encrypt_optional_secret(&self.cipher, Some(config.api_key.as_str()));
        let raw = serde_json::to_string(&stored)?;
        self.set_meta_string(AI_CONFIG_KEY, &raw)
    }

    pub fn delete_account(&self, account_id: &str) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        // 邮件删除前先清掉它的标签关联，否则关联会指向已不存在的邮件。
        // 标签本身是用户自建的全局数据，不随账户删除。
        tx.execute(
            "DELETE FROM message_labels WHERE message_id IN (\
                SELECT id FROM messages WHERE account_id = ?1\
             )",
            params![account_id],
        )?;
        tx.execute(
            "DELETE FROM messages WHERE account_id = ?1",
            params![account_id],
        )?;
        tx.execute(
            "DELETE FROM folders WHERE account_id = ?1",
            params![account_id],
        )?;
        tx.execute(
            "DELETE FROM rules WHERE account_id = ?1",
            params![account_id],
        )?;
        tx.execute(
            "DELETE FROM scheduled_mails WHERE account_id = ?1",
            params![account_id],
        )?;
        // 限定该账户的虚拟文件夹跟着删：账户没了，这条视图永远只会是空列表。
        // 不限定账户的（`account_id IS NULL`）是跨账户视图，必须保留。
        tx.execute(
            "DELETE FROM virtual_folders WHERE account_id = ?1",
            params![account_id],
        )?;
        tx.execute("DELETE FROM accounts WHERE id = ?1", params![account_id])?;
        // 自动回复配置与去重记录都在 app_meta 里，账户删掉后这些键不会再被读到
        tx.execute(
            "DELETE FROM app_meta WHERE key = ?1 OR key = ?2",
            params![auto_reply_config_key(account_id), auto_reply_log_key(account_id)],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn save_folders(&self, account_id: &str, folders: &[MailFolder]) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            // 用 UPSERT 而不是 INSERT OR REPLACE：后者会先删后插，
            // 把 `uid_validity` 这类本函数不负责的列一并清零，下次同步就会被误判为「服务器重置了 UID」。
            let mut stmt = tx
                .prepare(
                    "INSERT INTO folders (account_id, name, display_name, delimiter, special_use, unread_count, total_count, subscribed)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(account_id, name) DO UPDATE SET
                        display_name = excluded.display_name,
                        delimiter = excluded.delimiter,
                        special_use = excluded.special_use,
                        unread_count = excluded.unread_count,
                        total_count = excluded.total_count,
                        subscribed = excluded.subscribed",
                )
                ?;
            for folder in folders {
                stmt.execute(params![
                    account_id,
                    folder.name,
                    folder.display_name,
                    folder.delimiter,
                    folder.special_use.map(|su| format!("{:?}", su)),
                    folder.unread_count,
                    folder.total_count,
                    folder.subscribed as i32,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 只更新订阅状态：避免为了切一个复选框就重写整行文件夹记录。
    pub fn set_folder_subscribed(
        &self,
        account_id: &str,
        folder_name: &str,
        subscribed: bool,
    ) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE folders SET subscribed = ?1 WHERE account_id = ?2 AND name = ?3",
            params![subscribed as i32, account_id, folder_name],
        )?;
        Ok(())
    }

    /// 读取本地记录的 `UIDVALIDITY`；0 表示尚未记录过。
    pub fn get_folder_uid_validity(
        &self,
        account_id: &str,
        folder_name: &str,
    ) -> StoreResult<u32> {
        let mut stmt = self.conn.prepare(
            "SELECT uid_validity FROM folders WHERE account_id = ?1 AND name = ?2",
        )?;
        let mut rows = stmt.query(params![account_id, folder_name])?;
        match rows.next()? {
            Some(row) => Ok(row.get::<_, i64>(0)? as u32),
            None => Ok(0),
        }
    }

    pub fn set_folder_uid_validity(
        &self,
        account_id: &str,
        folder_name: &str,
        uid_validity: u32,
    ) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE folders SET uid_validity = ?1 WHERE account_id = ?2 AND name = ?3",
            params![uid_validity as i64, account_id, folder_name],
        )?;
        Ok(())
    }

    /// 清空某文件夹的本地邮件缓存。
    ///
    /// 服务器重置 `UIDVALIDITY` 后，旧 UID 全部失效：继续沿用本地最大 UID 做增量同步
    /// 会漏掉新 UID 空间里的邮件，或把新旧 UID 混成重复数据。此时必须整目录重拉。
    /// 只清服务器邮件，`uid = 0` 的本地草稿没有服务器副本，必须保留，
    /// 否则草稿箱重置时用户未发送的草稿会一并丢失且无法恢复。
    pub fn clear_folder_messages(&self, account_id: &str, folder_name: &str) -> StoreResult<usize> {
        // 关联表没有外键级联（库未开启 foreign_keys），必须显式清理，否则标签关联会指向已删邮件。
        // 条件与下面的 DELETE 完全一致，`uid = 0` 的本地草稿及其标签关联都要保留。
        self.conn.execute(
            "DELETE FROM message_labels WHERE message_id IN (\
                SELECT id FROM messages WHERE account_id = ?1 AND folder_name = ?2 AND uid <> 0\
             )",
            params![account_id, folder_name],
        )?;
        let removed = self.conn.execute(
            "DELETE FROM messages WHERE account_id = ?1 AND folder_name = ?2 AND uid <> 0",
            params![account_id, folder_name],
        )?;
        // UID 空间已随 UIDVALIDITY 重置，保留下来的本地草稿原先记下的服务器 UID 全部作废；
        // 不清零的话下次保存会拿旧 UID 去删一封已经不存在的邮件。
        self.conn.execute(
            "UPDATE messages SET remote_uid = 0 WHERE account_id = ?1 AND folder_name = ?2",
            params![account_id, folder_name],
        )?;
        Ok(removed)
    }

    pub fn list_folders(&self, account_id: &str) -> StoreResult<Vec<MailFolder>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, display_name, delimiter, special_use, unread_count, total_count, subscribed FROM folders WHERE account_id = ?1")
            ?;
        let rows = stmt.query_map(params![account_id], folder_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn save_messages(
        &self,
        account_id: &str,
        folder_name: &str,
        messages: &[MailMessage],
    ) -> StoreResult<usize> {
        if messages.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.unchecked_transaction()?;
        let saved = self.insert_messages_tx(&tx, account_id, folder_name, messages)?;
        tx.commit()?;
        Ok(saved)
    }

    /// 把一批 POP3 邮件与它们的 UIDL 记录写进同一个事务。
    ///
    /// 两者必须原子：只写邮件不记 UIDL，下次同步会把同一封邮件再拉一遍；
    /// 只记 UIDL 不写邮件，那封邮件就永远不会出现在列表里。
    pub fn save_pop3_messages(
        &self,
        account_id: &str,
        folder_name: &str,
        messages: &[(String, MailMessage)],
    ) -> StoreResult<usize> {
        if messages.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.unchecked_transaction()?;
        let owned: Vec<MailMessage> = messages.iter().map(|(_, m)| m.clone()).collect();
        let saved = self.insert_messages_tx(&tx, account_id, folder_name, &owned)?;
        let created_at = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare(
                "INSERT INTO pop3_messages (account_id, uidl, local_uid, ignored, created_at) \
                 VALUES (?1, ?2, ?3, 0, ?4) \
                 ON CONFLICT(account_id, uidl) DO UPDATE SET \
                 local_uid = excluded.local_uid, created_at = excluded.created_at",
            )?;
            for (uidl, message) in messages {
                stmt.execute(params![account_id, uidl, message.uid, created_at])?;
            }
        }
        tx.commit()?;
        Ok(saved)
    }

    /// 邮件行的统一写入逻辑，供 IMAP 与 POP3 两条同步链路共用。
    fn insert_messages_tx(
        &self,
        tx: &Connection,
        account_id: &str,
        folder_name: &str,
        messages: &[MailMessage],
    ) -> StoreResult<usize> {
        let mut saved = 0usize;
        // 服务器草稿箱里的副本和本机草稿是同一条内容：本机草稿（`uid = 0`）在同步时
        // 记下了自己 APPEND 出去的服务器 UID，这里跳过这些 UID，否则每同步一次就多一条重复草稿。
        let claimed_uids: std::collections::HashSet<u32> = {
            let mut stmt = tx.prepare(
                "SELECT remote_uid FROM messages WHERE account_id = ?1 AND folder_name = ?2 AND remote_uid > 0",
            )?;
            let rows = stmt.query_map(params![account_id, folder_name], |row| row.get::<_, u32>(0))?;
            rows.collect::<rusqlite::Result<std::collections::HashSet<u32>>>()?
        };
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO messages (id, account_id, folder_name, uid, subject, sender, recipients, date, is_read, is_flagged, has_attachments, preview, body_text, body_html, list_unsubscribe, list_unsubscribe_post, calendar_invite)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                )
                ?;
            for message in messages {
                if claimed_uids.contains(&message.uid) {
                    continue;
                }
                let sender = serde_json::to_string(&message.from).unwrap_or_default();
                let recipients = serde_json::to_string(&message.to).unwrap_or_default();
                let date = message.date.map(|value| value.to_rfc3339());
                // 邀请是结构化数据，按 JSON 落库；`None` 直接写 NULL，与「没有邀请」同义
                let calendar_invite = message
                    .calendar_invite
                    .as_ref()
                    .and_then(|invite| serde_json::to_string(invite).ok());
                let changed = stmt.execute(params![
                    message.id,
                    account_id,
                    folder_name,
                    message.uid,
                    message.subject,
                    sender,
                    recipients,
                    date,
                    message.is_read as i32,
                    message.is_flagged as i32,
                    message.has_attachments as i32,
                    message.preview,
                    message.body_text,
                    message.body_html,
                    message.list_unsubscribe,
                    message.list_unsubscribe_post,
                    calendar_invite,
                ])?;
                if changed > 0 {
                    saved += 1;
                }
            }
        }
        Ok(saved)
    }

    fn query_messages(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> StoreResult<Vec<MailMessage>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params, message_from_row)?;
        let mut messages = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        // 标签是纯本地关联表，统一在这里补齐：所有走本函数的查询（列表/搜索/会话/统一收件箱）
        // 都会带上标签，前端不必为每种列表各发一次标签请求。
        self.attach_labels(&mut messages)?;
        Ok(messages)
    }

    /// 给一批邮件挂上各自的标签 ID。
    ///
    /// 用一条 `IN` 查询取全部关联，避免逐封邮件查一次（N+1）。
    fn attach_labels(&self, messages: &mut [MailMessage]) -> StoreResult<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let placeholders = (1..=messages.len())
            .map(|index| format!("?{}", index))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT message_id, label_id FROM message_labels WHERE message_id IN ({})",
            placeholders
        );
        let ids: Vec<&str> = messages.iter().map(|message| message.id.as_str()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(ids), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut grouped: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for row in rows {
            let (message_id, label_id) = row?;
            grouped.entry(message_id).or_default().push(label_id);
        }
        for message in messages.iter_mut() {
            if let Some(labels) = grouped.remove(&message.id) {
                message.labels = labels;
            }
        }
        Ok(())
    }

    pub fn list_messages(
        &self,
        account_id: &str,
        folder_name: &str,
        limit: u32,
        offset: u32,
    ) -> StoreResult<Vec<MailMessage>> {
        let sql = format!(
            "SELECT {} FROM messages WHERE account_id = ?1 AND folder_name = ?2 ORDER BY date DESC LIMIT ?3 OFFSET ?4",
            MESSAGE_COLUMNS
        );
        self.query_messages(&sql, params![account_id, folder_name, limit, offset])
    }

    pub fn get_last_uid(&self, account_id: &str, folder_name: &str) -> StoreResult<u32> {
        let max_uid: Option<u32> = self.conn.query_row(
            "SELECT MAX(uid) FROM messages WHERE account_id = ?1 AND folder_name = ?2",
            params![account_id, folder_name],
            |row| row.get(0),
        )?;
        Ok(max_uid.unwrap_or(0))
    }

    /// 本地已缓存邮件的最小 UID；没有任何邮件时返回 `None`。
    ///
    /// 「加载更早邮件」用它作为上界，只向服务器请求严格更小的 UID。
    pub fn get_min_uid(&self, account_id: &str, folder_name: &str) -> StoreResult<Option<u32>> {
        let min_uid: Option<u32> = self.conn.query_row(
            "SELECT MIN(uid) FROM messages WHERE account_id = ?1 AND folder_name = ?2",
            params![account_id, folder_name],
            |row| row.get(0),
        )?;
        Ok(min_uid)
    }

    pub fn get_message(&self, message_id: &str) -> StoreResult<Option<MailMessage>> {
        let sql = format!("SELECT {} FROM messages WHERE id = ?1", MESSAGE_COLUMNS);
        let mut message = self
            .conn
            .query_row(&sql, params![message_id], message_from_row)
            .optional()?;
        if let Some(message) = message.as_mut() {
            // 单封查询也走同一套标签补齐，否则详情页与列表的标签不一致
            self.attach_labels(std::slice::from_mut(message))?;
        }
        Ok(message)
    }

    pub fn get_message_uid_and_folder(
        &self,
        message_id: &str,
    ) -> StoreResult<Option<(u32, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT uid, folder_name FROM messages WHERE id = ?1",
                params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub fn update_message_body(
        &self,
        message_id: &str,
        body_text: Option<&str>,
        body_html: Option<&str>,
        preview: &str,
        has_attachments: bool,
        attachments: &[Attachment],
        attachment_text: &str,
        list_unsubscribe: Option<&str>,
        list_unsubscribe_post: Option<&str>,
        calendar_invite: Option<&CalendarInvite>,
    ) -> StoreResult<()> {
        let attachments_json =
            serde_json::to_string(attachments).unwrap_or_else(|_| "[]".to_string());
        let calendar_invite_json = calendar_invite
            .and_then(|invite| serde_json::to_string(invite).ok());
        self.conn
            .execute(
                "UPDATE messages SET body_text = ?1, body_html = ?2, preview = ?3, has_attachments = ?4, attachments = ?5, attachment_text = ?6, list_unsubscribe = ?7, list_unsubscribe_post = ?8, calendar_invite = ?9 WHERE id = ?10",
                params![body_text, body_html, preview, has_attachments as i32, attachments_json, attachment_text, list_unsubscribe, list_unsubscribe_post, calendar_invite_json, message_id],
            )
            ?;
        Ok(())
    }

    /// 记录用户对会议邀请的回复结果（`accept` / `tentative` / `decline`）。
    ///
    /// 只写本地状态：回复邮件本身已经通过 SMTP 发出并归档到已发送，
    /// 这里标记只为让阅读器不必重复展示「尚未回复」的按钮。
    pub fn set_calendar_reply(&self, message_id: &str, reply: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE messages SET calendar_reply = ?1 WHERE id = ?2",
            params![reply, message_id],
        )?;
        Ok(())
    }

    pub fn toggle_message_read(&self, message_id: &str, is_read: bool) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE messages SET is_read = ?1 WHERE id = ?2",
            params![is_read as i32, message_id],
        )?;
        Ok(())
    }

    /// 把某个文件夹下所有未读邮件一次性置为已读，返回实际影响的行数。
    pub fn mark_folder_messages_read(
        &self,
        account_id: &str,
        folder_name: &str,
    ) -> StoreResult<u32> {
        let changed = self.conn.execute(
            "UPDATE messages SET is_read = 1 WHERE account_id = ?1 AND folder_name = ?2 AND is_read = 0",
            params![account_id, folder_name],
        )?;
        Ok(changed as u32)
    }

    pub fn toggle_message_flagged(&self, message_id: &str, is_flagged: bool) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE messages SET is_flagged = ?1 WHERE id = ?2",
            params![is_flagged as i32, message_id],
        )?;
        Ok(())
    }

    /// 设置或清除稍后提醒时间（`None` 表示取消提醒）。
    ///
    /// 纯本地视图状态，不回写服务器：服务器没有 snooze 概念，
    /// 下次同步也不会覆盖该列（`INSERT OR IGNORE` 不更新已有行）。
    pub fn set_message_snoozed(
        &self,
        message_id: &str,
        until: Option<&str>,
    ) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE messages SET snoozed_until = ?1 WHERE id = ?2",
            params![until, message_id],
        )?;
        Ok(())
    }

    pub fn delete_message(&self, message_id: &str) -> StoreResult<()> {
        // 先清标签关联再删邮件：没有外键级联，顺序反了会留下指向空邮件的孤儿关联
        self.conn.execute(
            "DELETE FROM message_labels WHERE message_id = ?1",
            params![message_id],
        )?;
        self.conn
            .execute("DELETE FROM messages WHERE id = ?1", params![message_id])?;
        Ok(())
    }

    pub fn move_message_to_folder(&self, message_id: &str, dest_folder: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE messages SET folder_name = ?1 WHERE id = ?2",
            params![dest_folder, message_id],
        )?;
        Ok(())
    }

    pub fn search_messages(
        &self,
        account_id: &str,
        query: &str,
        limit: u32,
    ) -> StoreResult<Vec<MailMessage>> {
        self.search_messages_scoped(Some(account_id), query, limit)
    }

    /// 跨账户全局搜索：不限定 account_id，命中所有账户已缓存的邮件。
    pub fn search_all_messages(&self, query: &str, limit: u32) -> StoreResult<Vec<MailMessage>> {
        self.search_messages_scoped(None, query, limit)
    }

    /// 搜索的唯一入口：按查询长度决定走 FTS5 还是回落 LIKE，两条路径共用列清单与行映射。
    fn search_messages_scoped(
        &self,
        account_id: Option<&str>,
        query: &str,
        limit: u32,
    ) -> StoreResult<Vec<MailMessage>> {
        if query.chars().count() >= FTS_MIN_QUERY_CHARS {
            return self.search_messages_by_fts(account_id, query, limit);
        }
        // 一两个字（如「报表」）在 trigram 索引里没有对应词元，走 FTS 必然空结果
        self.search_messages_by_like(account_id, query, limit)
    }

    fn search_messages_by_fts(
        &self,
        account_id: Option<&str>,
        query: &str,
        limit: u32,
    ) -> StoreResult<Vec<MailMessage>> {
        // FTS5 的 MATCH 左侧必须是表名本身，不接受 JOIN 别名，所以用子查询取命中 rowid。
        let sql = format!(
            "SELECT {} FROM messages m \
             WHERE (?1 IS NULL OR m.account_id = ?1) \
             AND m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?2) \
             ORDER BY m.date DESC LIMIT ?3",
            qualified_message_columns()
        );
        self.query_messages(&sql, params![account_id, fts_phrase(query), limit])
    }

    fn search_messages_by_like(
        &self,
        account_id: Option<&str>,
        query: &str,
        limit: u32,
    ) -> StoreResult<Vec<MailMessage>> {
        // 转义 `%` / `_`：否则搜索 "100%" 会退化成通配符，用户也搜不到字面量百分号。
        let pattern = format!("%{}%", escape_like(query));
        // 一两个字的查询在 trigram 索引里没有词元，只能扫表；附件元数据 JSON 与抽取出来的
        // 附件正文一起扫，否则「搜两字附件名 / 两字附件内容」在短查询路径上永远搜不到。
        let sql = format!(
            "SELECT {} FROM messages \
             WHERE (?1 IS NULL OR account_id = ?1) \
             AND (subject LIKE ?2 ESCAPE '\\' OR sender LIKE ?2 ESCAPE '\\' OR recipients LIKE ?2 ESCAPE '\\' \
                  OR attachments LIKE ?2 ESCAPE '\\' OR attachment_text LIKE ?2 ESCAPE '\\') \
             ORDER BY date DESC LIMIT ?3",
            MESSAGE_COLUMNS
        );
        self.query_messages(&sql, params![account_id, pattern, limit])
    }

    /// 从历史邮件的发件人与收件人里聚合联系人，供写信时的收件人自动补全使用。
    ///
    /// `account_id` 为 `None` 时扫描全部账户；扫描范围按日期倒序截断到 `SCAN_LIMIT` 封，
    /// 避免邮箱里有几万封邮件时每次补全都全表扫一遍。
    ///
    /// 已配置 CardDAV 地址簿的账户会额外并入地址簿里的联系人，并让它们排在前面：
    /// 用户亲手存进地址簿的人比「只通过一次信」的地址更该出现在补全里，
    /// 否则默认 `limit` 一截断，地址簿里没通过信的人就永远补不出来。
    pub fn list_contacts(&self, account_id: Option<&str>, limit: u32) -> StoreResult<Vec<Contact>> {
        const SCAN_LIMIT: u32 = 2000;
        let mut stmt = self.conn.prepare(
            "SELECT sender, recipients FROM messages \
             WHERE (?1 IS NULL OR account_id = ?1) \
             ORDER BY date DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![account_id, SCAN_LIMIT], |row| {
            let sender: String = row.get(0)?;
            let recipients: String = row.get(1)?;
            Ok((sender, recipients))
        })?;

        let mut contacts: std::collections::HashMap<String, Contact> =
            std::collections::HashMap::new();
        for row in rows {
            let (sender, recipients) = row?;
            let addresses: Vec<MailAddress> = json_or_default::<Vec<MailAddress>>(&sender)
                .into_iter()
                .chain(json_or_default::<Vec<MailAddress>>(&recipients))
                .collect();
            for addr in addresses {
                // 地址大小写不敏感地归并，但保留首次出现时的原始写法作为展示值
                let key = addr.address.trim().to_lowercase();
                if key.is_empty() {
                    continue;
                }
                let entry = contacts.entry(key).or_insert_with(|| Contact {
                    name: None,
                    address: addr.address.trim().to_string(),
                    count: 0,
                });
                entry.count += 1;
                if entry.name.is_none() {
                    if let Some(name) = addr.name {
                        let name = name.trim().to_string();
                        if !name.is_empty() {
                            entry.name = Some(name);
                        }
                    }
                }
            }
        }

        let mut list: Vec<Contact> = contacts.into_values().collect();
        // 地址簿联系人的「权重」取历史邮件聚合出的最大计数 +1：
        // 既保证它们排在纯邮件联系人前面，又不用引入一个凭空的巨大常数
        // （常数太大会让地址簿内部失去按信件往来排序的意义）。
        let address_book_weight = list.iter().map(|c| c.count).max().unwrap_or(0) + 1;
        let book_contacts = self.carddav_contacts_as_contacts(account_id)?;
        for (key, mut contact) in book_contacts {
            contact.count = address_book_weight;
            // 地址簿是用户显式维护的数据，与历史聚合结果冲突时以地址簿的名字为准
            match list.iter_mut().find(|existing| existing.address.to_lowercase() == key) {
                Some(existing) => {
                    existing.count = existing.count.max(address_book_weight);
                    if contact.name.is_some() {
                        existing.name = contact.name;
                    }
                }
                None => list.push(contact),
            }
        }
        list.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.address.cmp(&b.address)));
        list.truncate(limit as usize);
        Ok(list)
    }

    /// 把地址簿缓存转成补全用的联系人，按小写地址为键。
    ///
    /// `account_id` 为 `None` 时跨账户取全部：跨账户写信时补全不该只认识当前账户的地址簿。
    fn carddav_contacts_as_contacts(
        &self,
        account_id: Option<&str>,
    ) -> StoreResult<std::collections::HashMap<String, Contact>> {
        let mut stmt = self.conn.prepare(
            "SELECT name, address FROM carddav_contacts \
             WHERE (?1 IS NULL OR account_id = ?1)",
        )?;
        let rows = stmt.query_map(params![account_id], |row| {
            let name: String = row.get(0)?;
            let address: String = row.get(1)?;
            Ok((name, address))
        })?;
        let mut map: std::collections::HashMap<String, Contact> = std::collections::HashMap::new();
        for row in rows {
            let (name, address) = row?;
            let trimmed = address.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_lowercase();
            let display_name = {
                let name = name.trim();
                if name.is_empty() {
                    None
                } else {
                    Some(name.to_string())
                }
            };
            map.entry(key).or_insert_with(|| Contact {
                name: display_name,
                address: trimmed.to_string(),
                count: 0,
            });
        }
        Ok(map)
    }

    pub fn get_thread_messages(
        &self,
        account_id: &str,
        subject: &str,
    ) -> StoreResult<Vec<MailMessage>> {
        let clean_subject = normalize_subject(subject);
        // SQL 里只能做粗糙的 LIKE 预筛，真正的「同一会话」判断放在 Rust 里做归一化比较，
        // 这样 "Re: Re: Fwd: x" 和 "x" 才能归到同一个线程。
        let pattern = format!("%{}%", escape_like(&clean_subject));
        let columns = qualified_message_columns();
        // 草稿、废纸篓、垃圾邮件里的同主题邮件不属于用户想看的会话，
        // 混进来会让会话视图出现未发送的草稿和被删除的邮件。
        let sql = format!(
            "SELECT {} FROM messages m \
             INNER JOIN folders f ON m.account_id = f.account_id AND m.folder_name = f.name \
             WHERE m.account_id = ?1 AND m.subject LIKE ?2 ESCAPE '\\' \
             AND (f.special_use IS NULL OR f.special_use NOT IN ('Drafts', 'Trash', 'Junk')) \
             ORDER BY m.date ASC",
            columns
        );
        let messages = self.query_messages(&sql, params![account_id, pattern])?;
        Ok(messages
            .into_iter()
            .filter(|message| normalize_subject(&message.subject) == clean_subject)
            .collect())
    }

    pub fn list_all_inbox_messages(
        &self,
        account_id: &str,
        limit: u32,
    ) -> StoreResult<Vec<MailMessage>> {
        let columns = qualified_message_columns();
        let sql = format!(
            "SELECT {} FROM messages m \
             INNER JOIN folders f ON m.account_id = f.account_id AND m.folder_name = f.name \
             WHERE m.account_id = ?1 AND f.special_use = 'Inbox' \
             ORDER BY m.date DESC LIMIT ?2",
            columns
        );
        self.query_messages(&sql, params![account_id, limit])
    }

    /// 保存草稿：`draft_id` 为 `Some` 且记录存在时覆盖原草稿，否则新建一条。
    ///
    /// 草稿是纯本地记录（`uid = 0`），文件夹名用账户实际的草稿箱原始名，
    /// 这样在 Gmail 这类草稿箱叫 `[Gmail]/Drafts` 的账户里也能在草稿箱列表里看到。
    pub fn save_draft(
        &self,
        account_id: &str,
        folder_name: &str,
        subject: &str,
        sender: &str,
        recipients: &str,
        bcc: Option<&str>,
        body_text: Option<&str>,
        body_html: Option<&str>,
        draft_id: Option<&str>,
    ) -> StoreResult<String> {
        let preview = body_text
            .map(|text| build_preview(text, PREVIEW_MAX_CHARS))
            .unwrap_or_default();
        let now = Utc::now().to_rfc3339();
        // 密送地址与收件人一样按 JSON 数组落库；未填时存空数组，读取端无需判空
        let bcc_json = bcc.unwrap_or("[]");

        if let Some(id) = draft_id {
            let updated = self.conn.execute(
                "UPDATE messages SET subject = ?1, sender = ?2, recipients = ?3, bcc = ?4, date = ?5, preview = ?6, body_text = ?7, body_html = ?8
                 WHERE id = ?9 AND account_id = ?10",
                params![subject, sender, recipients, bcc_json, now, preview, body_text, body_html, id, account_id],
            )?;
            if updated > 0 {
                return Ok(id.to_string());
            }
        }

        let id = uuid::Uuid::new_v4().to_string();
        self.conn
            .execute(
                "INSERT INTO messages (id, account_id, folder_name, uid, subject, sender, recipients, bcc, date, is_read, is_flagged, has_attachments, preview, body_text, body_html, attachments)
                 VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, ?7, ?8, 1, 0, 0, ?9, ?10, ?11, '[]')",
                params![
                    id,
                    account_id,
                    folder_name,
                    subject,
                    sender,
                    recipients,
                    bcc_json,
                    now,
                    preview,
                    body_text,
                    body_html
                ],
            )
            ?;
        Ok(id)
    }

    /// 取草稿快照，供同步到服务器草稿箱使用；只认 `uid = 0` 的本地草稿。
    pub fn get_draft_snapshot(&self, draft_id: &str) -> StoreResult<Option<DraftSnapshot>> {
        Ok(self
            .conn
            .query_row(
                "SELECT account_id, folder_name, subject, sender, recipients, bcc, body_text, body_html, remote_uid \
                 FROM messages WHERE id = ?1 AND uid = 0",
                params![draft_id],
                |row| {
                    Ok(DraftSnapshot {
                        account_id: row.get(0)?,
                        folder_name: row.get(1)?,
                        subject: row.get(2)?,
                        sender: row.get(3)?,
                        recipients: row.get(4)?,
                        bcc: row.get(5)?,
                        body_text: row.get(6)?,
                        body_html: row.get(7)?,
                        remote_uid: row.get(8)?,
                    })
                },
            )
            .optional()?)
    }

    /// 记录本机草稿在服务器草稿箱里对应的 UID；传 `0` 表示清除。
    pub fn set_draft_remote_uid(&self, draft_id: &str, remote_uid: u32) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE messages SET remote_uid = ?1 WHERE id = ?2 AND uid = 0",
            params![remote_uid, draft_id],
        )?;
        Ok(())
    }

    /// 记下「服务器上还有一份草稿没能删掉」，等下次同步该文件夹时重试。
    ///
    /// 丢弃草稿时本地记录已经删除，服务器副本的 UID 只存在这里；不记的话那份副本
    /// 会在下次同步时以「新邮件」身份重新出现。主键含 UID，重复失败不会累积多条。
    pub fn add_pending_draft_delete(
        &self,
        account_id: &str,
        folder_name: &str,
        remote_uid: u32,
    ) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO pending_draft_deletes (account_id, folder_name, remote_uid, created_at) \
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account_id, folder_name, remote_uid) DO UPDATE SET created_at = excluded.created_at",
            params![account_id, folder_name, remote_uid, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// 取出该账户待清理的服务器草稿 UID，按文件夹分组使用。
    pub fn list_pending_draft_deletes(&self, account_id: &str) -> StoreResult<Vec<(String, u32)>> {
        let mut stmt = self.conn.prepare(
            "SELECT folder_name, remote_uid FROM pending_draft_deletes WHERE account_id = ?1",
        )?;
        let rows = stmt.query_map(params![account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 服务器副本删除成功后清掉待清理记录。
    pub fn remove_pending_draft_delete(
        &self,
        account_id: &str,
        folder_name: &str,
        remote_uid: u32,
    ) -> StoreResult<()> {
        self.conn.execute(
            "DELETE FROM pending_draft_deletes \
             WHERE account_id = ?1 AND folder_name = ?2 AND remote_uid = ?3",
            params![account_id, folder_name, remote_uid],
        )?;
        Ok(())
    }

    /// 按服务器 UID 删除本地缓存的那封邮件。
    ///
    /// 只用于「丢弃的草稿在断网期间被同步复活」的收尾：服务器副本删掉后，
    /// 本地那条 uid > 0 的记录也要一并消失，否则用户仍能在列表里看到它。
    pub fn delete_message_by_uid(
        &self,
        account_id: &str,
        folder_name: &str,
        uid: u32,
    ) -> StoreResult<()> {
        let id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM messages WHERE account_id = ?1 AND folder_name = ?2 AND uid = ?3",
                params![account_id, folder_name, uid],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            self.delete_message(&id)?;
        }
        Ok(())
    }

    /// 该账户「本地已见过」的全部服务器 UIDL，作为 POP3 同步的跳过集合。
    ///
    /// 包含 `ignored = 1` 的记录：本地删过的邮件服务器上仍然存在，
    /// 不跳过就会在下次同步时被当成新邮件重新拉回来。
    pub fn seen_pop3_uidls(&self, account_id: &str) -> StoreResult<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT uidl FROM pop3_messages WHERE account_id = ?1")?;
        let rows = stmt.query_map(params![account_id], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<Result<HashSet<_>, _>>()?)
    }

    /// 记录一封已下载的 POP3 邮件。主键含 UIDL，重复记录只刷新不产生多行。
    ///
    /// 只供单测使用：生产路径一律走 `save_pop3_messages`，邮件与 UIDL 必须同事务落库。
    #[cfg(test)]
    pub fn record_pop3_message(
        &self,
        account_id: &str,
        uidl: &str,
        local_uid: u32,
    ) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO pop3_messages (account_id, uidl, local_uid, ignored, created_at) \
             VALUES (?1, ?2, ?3, 0, ?4) \
             ON CONFLICT(account_id, uidl) DO UPDATE SET \
             local_uid = excluded.local_uid, created_at = excluded.created_at",
            params![account_id, uidl, local_uid, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// 本地删除 POP3 邮件后标记对应 UIDL，阻止下次同步把服务器原邮件重新拉回。
    ///
    /// 按 `local_uid` 定位：删除入口只拿得到本地邮件 ID，而 `messages` 表里
    /// POP3 邮件的 `uid` 就是这里的 `local_uid`。
    pub fn mark_pop3_message_ignored(&self, account_id: &str, local_uid: u32) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE pop3_messages SET ignored = 1 WHERE account_id = ?1 AND local_uid = ?2",
            params![account_id, local_uid],
        )?;
        Ok(())
    }

    /// 下一个可用的本地 UID。0 保留给本地草稿，因此空表从 1 开始。
    pub fn next_pop3_uid(&self, account_id: &str) -> StoreResult<u32> {
        let max: Option<i64> = self.conn.query_row(
            "SELECT MAX(local_uid) FROM pop3_messages WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )?;
        Ok(max.unwrap_or(0).saturating_add(1) as u32)
    }

    /// 按本地 UID 找回服务器 UIDL。
    ///
    /// 取附件正文时要用它把本地邮件定位回服务器上的那一封：
    /// POP3 没有 UID，`RETR` 只认会话内的序号，必须先由 UIDL 换出序号。
    pub fn pop3_uidl_for_local_uid(
        &self,
        account_id: &str,
        local_uid: u32,
    ) -> StoreResult<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT uidl FROM pop3_messages WHERE account_id = ?1 AND local_uid = ?2",
                params![account_id, local_uid],
                |row| row.get::<_, String>(0),
            )
            .optional()?)
    }

    /// 保存地址簿配置。同一账户重复保存即整份覆盖，密码重新加密落库。
    pub fn save_carddav_config(&self, config: &CardDavConfig) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO carddav_accounts \
             (account_id, base_url, book_url, username, password, enabled, last_sync) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(account_id) DO UPDATE SET \
                base_url = excluded.base_url, book_url = excluded.book_url, \
                username = excluded.username, password = excluded.password, \
                enabled = excluded.enabled, last_sync = excluded.last_sync",
            params![
                config.account_id,
                config.base_url,
                config.book_url,
                config.username,
                self.cipher.encrypt(&config.password),
                config.enabled as i32,
                config.last_sync.map(|value| value.to_rfc3339()),
            ],
        )?;
        Ok(())
    }

    pub fn get_carddav_config(&self, account_id: &str) -> StoreResult<Option<CardDavConfig>> {
        Ok(self
            .conn
            .query_row(
                "SELECT account_id, base_url, book_url, username, password, enabled, last_sync \
                 FROM carddav_accounts WHERE account_id = ?1",
                params![account_id],
                |row| carddav_config_from_row(row, &self.cipher),
            )
            .optional()?)
    }

    pub fn list_carddav_configs(&self) -> StoreResult<Vec<CardDavConfig>> {
        let mut stmt = self.conn.prepare(
            "SELECT account_id, base_url, book_url, username, password, enabled, last_sync \
             FROM carddav_accounts ORDER BY account_id",
        )?;
        let rows = stmt.query_map([], |row| carddav_config_from_row(row, &self.cipher))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 删除配置连同它的联系人缓存：留着孤儿联系人只会让补全出现已解绑的地址。
    pub fn delete_carddav_config(&self, account_id: &str) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM carddav_contacts WHERE account_id = ?1",
            params![account_id],
        )?;
        tx.execute(
            "DELETE FROM carddav_accounts WHERE account_id = ?1",
            params![account_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_carddav_last_sync(&self, account_id: &str, when: DateTime<Utc>) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE carddav_accounts SET last_sync = ?1 WHERE account_id = ?2",
            params![when.to_rfc3339(), account_id],
        )?;
        Ok(())
    }

    pub fn set_carddav_book_url(&self, account_id: &str, book_url: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE carddav_accounts SET book_url = ?1 WHERE account_id = ?2",
            params![book_url, account_id],
        )?;
        Ok(())
    }

    /// 用服务器上的全量结果替换本地缓存，同事务完成。
    ///
    /// 用「整份替换」而不是「增量合并」：地址簿是服务器说了算的数据源，
    /// 服务器上删掉的联系人必须在本地一起消失，否则补全会推荐已经不存在的人。
    ///
    /// 例外是 `local:/` 开头的纯本地联系人：它们从没进过服务器，
    /// 一旦随整份替换一起删掉，用户先前手动加的人会在开启同步后凭空消失。
    pub fn replace_carddav_contacts(
        &self,
        account_id: &str,
        contacts: &[CardDavContact],
    ) -> StoreResult<usize> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM carddav_contacts WHERE account_id = ?1 AND href NOT LIKE 'local:/%'",
            params![account_id],
        )?;
        let mut written = 0usize;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO carddav_contacts \
                 (account_id, href, uid, name, address, etag, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT(account_id, href) DO UPDATE SET \
                    uid = excluded.uid, name = excluded.name, address = excluded.address, \
                    etag = excluded.etag, updated_at = excluded.updated_at",
            )?;
            for contact in contacts {
                stmt.execute(params![
                    account_id,
                    contact.href,
                    contact.uid,
                    contact.name,
                    contact.address,
                    contact.etag,
                    contact.updated_at.to_rfc3339(),
                ])?;
                written += 1;
            }
        }
        tx.commit()?;
        Ok(written)
    }

    pub fn upsert_carddav_contact(&self, contact: &CardDavContact) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO carddav_contacts \
             (account_id, href, uid, name, address, etag, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(account_id, href) DO UPDATE SET \
                uid = excluded.uid, name = excluded.name, address = excluded.address, \
                etag = excluded.etag, updated_at = excluded.updated_at",
            params![
                contact.account_id,
                contact.href,
                contact.uid,
                contact.name,
                contact.address,
                contact.etag,
                contact.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn delete_carddav_contact(&self, account_id: &str, href: &str) -> StoreResult<()> {
        self.conn.execute(
            "DELETE FROM carddav_contacts WHERE account_id = ?1 AND href = ?2",
            params![account_id, href],
        )?;
        Ok(())
    }

    /// 列出地址簿联系人；`account_id` 为 `None` 时跨账户。
    pub fn list_carddav_contacts(&self, account_id: Option<&str>) -> StoreResult<Vec<CardDavContact>> {
        let mut stmt = self.conn.prepare(
            "SELECT account_id, href, uid, name, address, etag, updated_at \
             FROM carddav_contacts WHERE (?1 IS NULL OR account_id = ?1) \
             ORDER BY name COLLATE NOCASE, address",
        )?;
        let rows = stmt.query_map(params![account_id], |row| {
            let updated_at: String = row.get(6)?;
            Ok(CardDavContact {
                account_id: row.get(0)?,
                href: row.get(1)?,
                uid: row.get(2)?,
                name: row.get(3)?,
                address: row.get(4)?,
                etag: row.get(5)?,
                updated_at: updated_at.parse().unwrap_or_else(|_| Utc::now()),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_unread_count(&self, account_id: &str, folder_name: &str) -> StoreResult<u32> {
        Ok(self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND folder_name = ?2 AND is_read = 0",
                params![account_id, folder_name],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count as u32)?)
    }

    pub fn update_folder_unread_count(
        &self,
        account_id: &str,
        folder_name: &str,
    ) -> StoreResult<u32> {
        let count = self.get_unread_count(account_id, folder_name)?;
        self.conn.execute(
            "UPDATE folders SET unread_count = ?1 WHERE account_id = ?2 AND name = ?3",
            params![count, account_id, folder_name],
        )?;
        Ok(count)
    }

    /// 一次性刷新该账户所有文件夹的未读数并返回 `(文件夹名, 未读数)`。
    ///
    /// 旧实现由命令层逐个文件夹调用 `update_folder_unread_count`，每个文件夹一次 COUNT、
    /// 一次 UPDATE，文件夹多时是典型的 N+1。这里用一条相关子查询的 UPDATE 全部搞定。
    pub fn refresh_folder_unread_counts(
        &self,
        account_id: &str,
    ) -> StoreResult<Vec<(String, u32)>> {
        self.conn.execute(
            "UPDATE folders SET unread_count = (
                SELECT COUNT(*) FROM messages m
                WHERE m.account_id = folders.account_id
                  AND m.folder_name = folders.name
                  AND m.is_read = 0
             )
             WHERE account_id = ?1",
            params![account_id],
        )?;
        let mut stmt = self
            .conn
            .prepare("SELECT name, unread_count FROM folders WHERE account_id = ?1")?;
        let rows = stmt.query_map(params![account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u32))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 用服务器 STATUS 的 UNSEEN 校准未读计数。
    ///
    /// 本地未读数只在同步和已读操作时更新，其他客户端把邮件读掉后本地会一直偏高，
    /// 这里用 IMAP STATUS 的结果做兜底；服务器上不存在的文件夹名直接跳过，不做无谓更新。
    /// 只上调不下调：首次同步把历史邮件按未读入库，服务器 UNSEEN 通常是 0，
    /// 直接覆盖会让徽标和列表里的未读样式对不上；本地 is_read 不跟服务器 FLAGS 同步，
    /// 下调徽标也只会让两者更不一致。
    pub fn set_folder_unread_counts(
        &self,
        account_id: &str,
        counts: &[(String, u32)],
    ) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE folders SET unread_count = MAX(unread_count, ?1) \
                 WHERE account_id = ?2 AND name = ?3",
            )?;
            for (name, count) in counts {
                stmt.execute(params![count, account_id, name])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 桌面小组件的数据源：收件箱未读总数 + 最近 `limit` 封未读邮件。
    ///
    /// 口径与列表页一致——只认 `folders.special_use = 'Inbox'`，草稿、已发送、垃圾箱
    /// 里的 `is_read = 0` 不计入（草稿恒为未读，算进去角标会一直挂着）。
    /// 计数与列表用同一条 JOIN 条件，避免出现「角标 5、列表只有 2 封」的对不上。
    pub fn widget_summary(&self, limit: u32) -> StoreResult<WidgetSummary> {
        let unread_total = self.conn.query_row(
            "SELECT COUNT(*) FROM messages m \
             JOIN folders f ON f.account_id = m.account_id AND f.name = m.folder_name \
             WHERE f.special_use = 'Inbox' AND m.is_read = 0",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        let sql = format!(
            "SELECT {} FROM messages m \
             JOIN folders f ON f.account_id = m.account_id AND f.name = m.folder_name \
             WHERE f.special_use = 'Inbox' AND m.is_read = 0 \
             ORDER BY m.date DESC LIMIT ?1",
            qualified_message_columns()
        );
        let messages = self.query_messages(&sql, params![limit])?;
        Ok(WidgetSummary {
            unread_total: unread_total as u32,
            messages,
        })
    }

    pub fn save_rule(&self, rule: &MailRule) -> StoreResult<()> {
        // 多条件写进 conditions；旧的三列同步写第一条条件，让老版本读库时仍有可用值
        let conditions = serde_json::to_string(&rule.conditions)?;
        let first = rule.conditions.first();
        self.conn
            .execute(
                "INSERT OR REPLACE INTO rules (id, account_id, field, operator, value, action, action_value, enabled, conditions)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    rule.id,
                    rule.account_id,
                    first.map(|c| c.field.key()).unwrap_or("subject"),
                    first.map(|c| c.operator.key()).unwrap_or("contains"),
                    first.map(|c| c.value.as_str()).unwrap_or(""),
                    rule.action.key(),
                    rule.action_value,
                    rule.enabled as i32,
                    conditions,
                ],
            )
            ?;
        Ok(())
    }

    pub fn list_rules(&self, account_id: &str) -> StoreResult<Vec<MailRule>> {
        let sql = format!("SELECT {} FROM rules WHERE account_id = ?1", RULE_COLUMNS);
        self.query_rules(&sql, params![account_id])
    }

    /// 只返回启用中的规则，避免每次同步都把全部规则读出来再过滤。
    pub fn get_applicable_rules(&self, account_id: &str) -> StoreResult<Vec<MailRule>> {
        let sql = format!(
            "SELECT {} FROM rules WHERE account_id = ?1 AND enabled = 1",
            RULE_COLUMNS
        );
        self.query_rules(&sql, params![account_id])
    }

    fn query_rules(&self, sql: &str, params: impl rusqlite::Params) -> StoreResult<Vec<MailRule>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params, rule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn delete_rule(&self, rule_id: &str) -> StoreResult<()> {
        self.conn
            .execute("DELETE FROM rules WHERE id = ?1", params![rule_id])?;
        Ok(())
    }

    /// 保存模板：同一 id 再保存即覆盖，供「存为模板」反复改名复用。
    ///
    /// 名称是用户在写信窗口里唯一能看到的标识，空名称会让模板无法被选到，
    /// 因此在落库前拦掉，而不是留一条没有标签的记录。
    pub fn save_template(&self, template: &MailTemplate) -> StoreResult<()> {
        if template.name.trim().is_empty() {
            return Err(StoreError::message("模板名称不能为空"));
        }
        self.conn.execute(
            "INSERT INTO mail_templates (id, name, subject, body_text, body_html)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                subject = excluded.subject,
                body_text = excluded.body_text,
                body_html = excluded.body_html",
            params![
                template.id,
                template.name.trim(),
                template.subject,
                template.body_text,
                template.body_html,
            ],
        )?;
        Ok(())
    }

    pub fn list_templates(&self) -> StoreResult<Vec<MailTemplate>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, subject, body_text, body_html FROM mail_templates ORDER BY name",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(MailTemplate {
                id: row.get(0)?,
                name: row.get(1)?,
                subject: row.get(2)?,
                body_text: row.get(3)?,
                body_html: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn delete_template(&self, template_id: &str) -> StoreResult<()> {
        self.conn
            .execute("DELETE FROM mail_templates WHERE id = ?1", params![template_id])?;
        Ok(())
    }

    /// 新建或更新标签。名称是唯一有意义的字段，空名称没有意义，直接拒绝。
    pub fn save_label(&self, label: &MailLabel) -> StoreResult<()> {
        let name = label.name.trim();
        if name.is_empty() {
            return Err(StoreError::message("标签名称不能为空"));
        }
        self.conn.execute(
            "INSERT INTO labels (id, name, color) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                color = excluded.color",
            params![label.id, name, label.color.trim()],
        )?;
        Ok(())
    }

    pub fn list_labels(&self) -> StoreResult<Vec<MailLabel>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, color FROM labels ORDER BY name")?;
        let rows = stmt.query_map([], |row| {
            Ok(MailLabel {
                id: row.get(0)?,
                name: row.get(1)?,
                color: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 删除标签，连带清掉它在所有邮件上的关联。
    pub fn delete_label(&self, label_id: &str) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM message_labels WHERE label_id = ?1",
            params![label_id],
        )?;
        // 引用了该标签的虚拟文件夹不跟着删：文件夹是用户自己搭的视图，删一个标签
        // 只应让「按标签筛选」这一条条件失效，退回「不限标签」，视图本身保留。
        tx.execute(
            "UPDATE virtual_folders SET label_id = NULL WHERE label_id = ?1",
            params![label_id],
        )?;
        tx.execute("DELETE FROM labels WHERE id = ?1", params![label_id])?;
        tx.commit()?;
        Ok(())
    }

    /// 给邮件挂上或摘掉某个标签。
    ///
    /// 只有「邮件存在且标签存在」时才写入关联，避免前端传错 ID 时留下孤儿数据；
    /// 摘除不需要校验，多删一次空关联无害。
    pub fn set_message_label(
        &self,
        message_id: &str,
        label_id: &str,
        assigned: bool,
    ) -> StoreResult<()> {
        if assigned {
            self.conn.execute(
                "INSERT OR IGNORE INTO message_labels (message_id, label_id)
                 SELECT ?1, ?2
                 WHERE EXISTS (SELECT 1 FROM messages WHERE id = ?1)
                   AND EXISTS (SELECT 1 FROM labels WHERE id = ?2)",
                params![message_id, label_id],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM message_labels WHERE message_id = ?1 AND label_id = ?2",
                params![message_id, label_id],
            )?;
        }
        Ok(())
    }

    /// 按标签列出邮件，跨账户、跨文件夹。
    ///
    /// 标签筛选是「找全部打过这个标签的邮件」，不能只过滤当前已加载的一页，
    /// 所以走独立查询而不是前端过滤。
    pub fn list_messages_by_label(
        &self,
        label_id: &str,
        limit: u32,
    ) -> StoreResult<Vec<MailMessage>> {
        let sql = format!(
            "SELECT {} FROM messages m \
             INNER JOIN message_labels l ON m.id = l.message_id \
             WHERE l.label_id = ?1 \
             ORDER BY m.date DESC LIMIT ?2",
            qualified_message_columns()
        );
        self.query_messages(&sql, params![label_id, limit])
    }

    /// 列出全部虚拟文件夹，按名称排序，供侧边栏展示。
    pub fn list_virtual_folders(&self) -> StoreResult<Vec<VirtualFolder>> {
        let sql = format!(
            "SELECT {} FROM virtual_folders ORDER BY name",
            VIRTUAL_FOLDER_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], virtual_folder_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 新建或覆盖一条虚拟文件夹配置。名称为空直接拒绝：空名称在侧边栏里点不到。
    pub fn save_virtual_folder(&self, folder: &VirtualFolder) -> StoreResult<()> {
        let name = folder.name.trim();
        if name.is_empty() {
            return Err(StoreError::message("虚拟文件夹名称不能为空"));
        }
        self.conn.execute(
            "INSERT INTO virtual_folders (id, name, account_id, inbox_only, unread_only, \
             flagged_only, has_attachments_only, label_id, keyword) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, account_id = excluded.account_id, \
             inbox_only = excluded.inbox_only, unread_only = excluded.unread_only, \
             flagged_only = excluded.flagged_only, \
             has_attachments_only = excluded.has_attachments_only, \
             label_id = excluded.label_id, keyword = excluded.keyword",
            params![
                folder.id,
                name,
                folder.account_id.as_deref(),
                folder.inbox_only as i32,
                folder.unread_only as i32,
                folder.flagged_only as i32,
                folder.has_attachments_only as i32,
                folder.label_id.as_deref(),
                folder.keyword.trim(),
            ],
        )?;
        Ok(())
    }

    pub fn delete_virtual_folder(&self, folder_id: &str) -> StoreResult<()> {
        self.conn.execute(
            "DELETE FROM virtual_folders WHERE id = ?1",
            params![folder_id],
        )?;
        Ok(())
    }

    /// 列出全部待办事项。
    ///
    /// 排序口径：未完成在前，其次「有到期时间」在前，再按到期时间升序，
    /// 最后用创建时间兜底保证顺序稳定。SQLite 里 `NULL` 参与排序时默认排在最前，
    /// 必须显式写 `due_at IS NULL` 才能把不限期任务排到有期限任务之后。
    pub fn list_tasks(&self) -> StoreResult<Vec<MailTask>> {
        let sql = format!(
            "SELECT {} FROM mail_tasks \
             ORDER BY completed ASC, due_at IS NULL ASC, due_at ASC, created_at ASC",
            TASK_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], task_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 新建或覆盖一条待办事项。
    ///
    /// 标题去首尾空白后为空直接拒绝：列表里会出现点不中的空行。
    /// 覆盖时保留原有 `created_at`，否则每次编辑都会把任务挪到列表末尾。
    pub fn save_task(&self, task: &MailTask) -> StoreResult<()> {
        let title = task.title.trim();
        if title.is_empty() {
            return Err(StoreError::message("待办标题不能为空"));
        }
        let due_at = task.due_at.map(scheduled_timestamp);
        let message_id = task
            .message_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        self.conn.execute(
            "INSERT INTO mail_tasks (id, title, note, due_at, completed, message_id, \
             message_subject, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(id) DO UPDATE SET title = excluded.title, note = excluded.note, \
             due_at = excluded.due_at, completed = excluded.completed, \
             message_id = excluded.message_id, message_subject = excluded.message_subject",
            params![
                task.id,
                title,
                task.note.trim(),
                due_at,
                task.completed as i32,
                message_id,
                task.message_subject.trim(),
                scheduled_timestamp(task.created_at),
            ],
        )?;
        Ok(())
    }

    /// 切换完成状态。只改一列，避免前端为了打个勾回传整条记录。
    pub fn set_task_completed(&self, task_id: &str, completed: bool) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE mail_tasks SET completed = ?1 WHERE id = ?2",
            params![completed as i32, task_id],
        )?;
        Ok(())
    }

    pub fn delete_task(&self, task_id: &str) -> StoreResult<()> {
        self.conn.execute("DELETE FROM mail_tasks WHERE id = ?1", params![task_id])?;
        Ok(())
    }

    /// 列出全部日历事件，按开始时间升序——议程列表直接按这个顺序渲染。
    pub fn list_calendar_events(&self) -> StoreResult<Vec<CalendarEvent>> {
        let sql = format!(
            "SELECT {} FROM calendar_events ORDER BY start_at ASC, id ASC",
            EVENT_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], event_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 按 iCalendar UID 查找事件，导入时用来去重。
    pub fn find_calendar_event_by_uid(&self, uid: &str) -> StoreResult<Option<CalendarEvent>> {
        let sql = format!(
            "SELECT {} FROM calendar_events WHERE uid = ?1 LIMIT 1",
            EVENT_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let event = stmt.query_row(params![uid], event_from_row).optional()?;
        Ok(event)
    }

    /// 新建或覆盖一条日历事件，并在同一个事务里维护提醒排期。
    ///
    /// 事件与排期必须一起提交：只写事件会「设了提醒却不弹」，
    /// 只写排期会让提醒指向不存在的事件。
    pub fn save_calendar_event(&self, event: &CalendarEvent) -> StoreResult<()> {
        let title = event.title.trim();
        if title.is_empty() {
            return Err(StoreError::message("日历事件标题不能为空"));
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO calendar_events (id, title, description, location, start_at, end_at, \
             all_day, uid, rrule, reminder_minutes, source, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
             ON CONFLICT(id) DO UPDATE SET title = excluded.title, \
             description = excluded.description, location = excluded.location, \
             start_at = excluded.start_at, end_at = excluded.end_at, \
             all_day = excluded.all_day, uid = excluded.uid, rrule = excluded.rrule, \
             reminder_minutes = excluded.reminder_minutes, source = excluded.source, \
             updated_at = excluded.updated_at",
            params![
                event.id,
                title,
                event.description.trim(),
                event.location.trim(),
                scheduled_timestamp(event.start_at),
                scheduled_timestamp(event.end_at),
                event.all_day as i32,
                event.uid.trim(),
                event.rrule.trim(),
                event.reminder_minutes,
                event.source.trim(),
                scheduled_timestamp(event.created_at),
                scheduled_timestamp(event.updated_at),
            ],
        )?;
        match event.reminder_minutes {
            Some(minutes) => {
                let fire_at = event.start_at - Duration::minutes(minutes.max(0));
                // 时间没变就保留已提醒状态，否则每次编辑都会把提醒重新弹一遍；
                // 时间变了才清空状态，让新时刻能正常提醒。
                tx.execute(
                    "INSERT INTO calendar_reminders (event_id, fire_at, last_notified_at) \
                     VALUES (?1, ?2, NULL) \
                     ON CONFLICT(event_id) DO UPDATE SET fire_at = excluded.fire_at, \
                     last_notified_at = NULL \
                     WHERE calendar_reminders.fire_at <> excluded.fire_at",
                    params![event.id, scheduled_timestamp(fire_at)],
                )?;
            }
            None => {
                tx.execute(
                    "DELETE FROM calendar_reminders WHERE event_id = ?1",
                    params![event.id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 删除事件并连带删除提醒排期，避免留下指向不存在事件的提醒。
    pub fn delete_calendar_event(&self, event_id: &str) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM calendar_events WHERE id = ?1",
            params![event_id],
        )?;
        tx.execute(
            "DELETE FROM calendar_reminders WHERE event_id = ?1",
            params![event_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 取出到点且尚未提醒的排期，按触发时间升序。
    ///
    /// 用 `last_notified_at IS NULL` 而不是比对时间窗口：时间窗口在应用重启、
    /// 机器休眠后容易漏提醒，而「提醒过就打标记」不受这些影响。
    pub fn list_due_calendar_reminders(
        &self,
        now: DateTime<Utc>,
    ) -> StoreResult<Vec<CalendarReminder>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.event_id, e.title, e.start_at, r.fire_at \
             FROM calendar_reminders r JOIN calendar_events e ON e.id = r.event_id \
             WHERE r.last_notified_at IS NULL AND r.fire_at <= ?1 \
             ORDER BY r.fire_at ASC",
        )?;
        let rows = stmt.query_map(params![scheduled_timestamp(now)], |row| {
            let start_at: String = row.get(2)?;
            let fire_at: String = row.get(3)?;
            Ok(CalendarReminder {
                event_id: row.get(0)?,
                title: row.get(1)?,
                start_at: start_at.parse().unwrap_or_else(|_| Utc::now()),
                fire_at: fire_at.parse().unwrap_or_else(|_| Utc::now()),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 标记已提醒；同一个 `fire_at` 从此不再命中，这就是提醒去重的落点。
    pub fn mark_calendar_reminder_notified(
        &self,
        event_id: &str,
        now: DateTime<Utc>,
    ) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE calendar_reminders SET last_notified_at = ?1 WHERE event_id = ?2",
            params![scheduled_timestamp(now), event_id],
        )?;
        Ok(())
    }

    /// 稍后提醒：推后触发时刻并清空提醒状态，下一轮检查会再次命中。
    pub fn snooze_calendar_reminder(
        &self,
        event_id: &str,
        minutes: i64,
        now: DateTime<Utc>,
    ) -> StoreResult<()> {
        let fire_at = now + Duration::minutes(minutes.max(0));
        self.conn.execute(
            "UPDATE calendar_reminders SET fire_at = ?1, last_notified_at = NULL \
             WHERE event_id = ?2",
            params![scheduled_timestamp(fire_at), event_id],
        )?;
        Ok(())
    }

    /// 列出全部发件人级远程图片记忆，按地址排序。
    ///
    /// 表里出现无法识别的策略值时跳过该行：一条脏数据不应该让整个列表读取失败，
    /// 跳过后该发件人退回「跟随全局」，行为仍然安全。
    pub fn list_remote_image_senders(&self) -> StoreResult<Vec<RemoteImageSender>> {
        let mut stmt = self
            .conn
            .prepare("SELECT address, policy FROM remote_image_senders ORDER BY address")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut senders = Vec::new();
        for row in rows {
            let (address, policy) = row?;
            if let Some(policy) = RemoteImagePolicy::from_key(&policy) {
                senders.push(RemoteImageSender { address, policy });
            }
        }
        Ok(senders)
    }

    /// 写入或覆盖某个发件人的远程图片策略。
    ///
    /// 地址统一转小写并去空白：邮件头里的地址大小写不固定，不归一化会出现
    /// 「同一个发件人存了两条记忆、只有一条生效」。
    pub fn set_remote_image_sender(
        &self,
        address: &str,
        policy: RemoteImagePolicy,
    ) -> StoreResult<()> {
        let address = address.trim().to_lowercase();
        if address.is_empty() {
            return Err(StoreError::message("发件人地址不能为空"));
        }
        self.conn.execute(
            "INSERT INTO remote_image_senders (address, policy) VALUES (?1, ?2)
             ON CONFLICT(address) DO UPDATE SET policy = excluded.policy",
            params![address, policy.key()],
        )?;
        Ok(())
    }

    /// 删除某个发件人的记忆，使其回到「跟随全局」。
    pub fn clear_remote_image_sender(&self, address: &str) -> StoreResult<()> {
        let address = address.trim().to_lowercase();
        self.conn.execute(
            "DELETE FROM remote_image_senders WHERE address = ?1",
            params![address],
        )?;
        Ok(())
    }

    /// 按虚拟文件夹的条件列出邮件，跨账户、跨文件夹，实时求值。
    ///
    /// 条件全空时等价于「全部邮件」：用户没勾任何条件也应当看到结果，而不是空列表。
    pub fn list_messages_by_virtual_folder(
        &self,
        folder_id: &str,
        limit: u32,
    ) -> StoreResult<Vec<MailMessage>> {
        let folder = match self
            .conn
            .query_row(
                &format!(
                    "SELECT {} FROM virtual_folders WHERE id = ?1",
                    VIRTUAL_FOLDER_COLUMNS
                ),
                params![folder_id],
                virtual_folder_from_row,
            )
            .optional()?
        {
            Some(folder) => folder,
            // 视图已被删掉（例如另一个窗口刚删）：返回空列表，前端照常渲染空态。
            None => return Ok(Vec::new()),
        };

        let mut conditions: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(account_id) = folder.account_id.as_deref() {
            conditions.push("m.account_id = ?".to_string());
            values.push(account_id.to_string().into());
        }
        if folder.inbox_only {
            conditions.push("f.special_use = 'Inbox'".to_string());
        }
        if folder.unread_only {
            conditions.push("m.is_read = 0".to_string());
        }
        if folder.flagged_only {
            conditions.push("m.is_flagged = 1".to_string());
        }
        if folder.has_attachments_only {
            conditions.push("m.has_attachments = 1".to_string());
        }
        if let Some(label_id) = folder.label_id.as_deref() {
            conditions.push(
                "EXISTS (SELECT 1 FROM message_labels vl \
                 WHERE vl.message_id = m.id AND vl.label_id = ?)"
                    .to_string(),
            );
            values.push(label_id.to_string().into());
        }
        let keyword = folder.keyword.trim();
        if !keyword.is_empty() {
            // 与列表搜索同一套转义：用户搜 "100%" 时不能退化成通配符。
            conditions.push(
                "(m.subject LIKE ? ESCAPE '\\' OR m.sender LIKE ? ESCAPE '\\' \
                 OR m.recipients LIKE ? ESCAPE '\\')"
                    .to_string(),
            );
            let pattern = format!("%{}%", escape_like(keyword));
            values.push(pattern.clone().into());
            values.push(pattern.clone().into());
            values.push(pattern.into());
        }

        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };
        values.push(i64::from(limit).into());
        // 用 LEFT JOIN 而不是 INNER JOIN：虚拟文件夹是聚合视图，不能因为 `folders`
        // 表里暂时缺一行就把邮件静默漏掉（`special_use` 为 NULL 时条件自然不成立）。
        let sql = format!(
            "SELECT {} FROM messages m \
             LEFT JOIN folders f ON m.account_id = f.account_id AND m.folder_name = f.name \
             {} ORDER BY m.date DESC LIMIT ?",
            qualified_message_columns(),
            where_clause
        );
        self.query_messages(&sql, rusqlite::params_from_iter(values))
    }

    pub fn save_folder_mapping(
        &self,
        account_id: &str,
        mapping: &FolderMapping,
    ) -> StoreResult<()> {
        let json = serde_json::to_string(mapping)?;
        self.conn.execute(
            "UPDATE accounts SET folder_mapping = ?1 WHERE id = ?2",
            params![json, account_id],
        )?;
        Ok(())
    }

    pub fn get_folder_mapping(&self, account_id: &str) -> StoreResult<FolderMapping> {
        let json: String = self.conn.query_row(
            "SELECT folder_mapping FROM accounts WHERE id = ?1",
            params![account_id],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_str(&json)?)
    }

    /// 读取单个账户。定时发送的调度线程需要重新取账户（含解密后的密码 / refresh token），
    /// 因此任务表里只存账户 ID，发送前再查一次。
    pub fn get_account(&self, account_id: &str) -> StoreResult<Option<MailAccount>> {
        Ok(self
            .query_accounts(
                &format!("SELECT {} FROM accounts WHERE id = ?1", ACCOUNT_COLUMNS),
                params![account_id],
            )?
            .into_iter()
            .next())
    }

    /// 写入一条定时发送任务。
    ///
    /// `id` 由命令层生成；同一 id 重复写入直接报唯一约束冲突，
    /// 避免「同一封信被安排两次」这类静默覆盖。
    pub fn insert_scheduled_mail(&self, record: &ScheduledMailRecord) -> StoreResult<()> {
        let attachments = serde_json::to_string(&record.attachments)?;
        self.conn.execute(
            "INSERT INTO scheduled_mails (id, account_id, from_addr, to_addrs, cc_addrs, bcc_addrs, \
             subject, body_text, body_html, attachments, scheduled_at, created_at, status, last_error) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'pending', '')",
            params![
                record.mail.id,
                record.mail.account_id,
                serde_json::to_string(&record.mail.from)?,
                serde_json::to_string(&record.mail.to)?,
                serde_json::to_string(&record.mail.cc)?,
                serde_json::to_string(&record.mail.bcc)?,
                record.mail.subject,
                record.mail.body_text,
                record.mail.body_html,
                attachments,
                scheduled_timestamp(record.mail.scheduled_at),
                scheduled_timestamp(record.mail.created_at),
            ],
        )?;
        Ok(())
    }

    pub fn list_scheduled_mails(&self) -> StoreResult<Vec<ScheduledMail>> {
        let sql = format!(
            "SELECT {} FROM scheduled_mails ORDER BY scheduled_at",
            SCHEDULED_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| scheduled_mail_from_row(row).map(|(mail, _)| mail))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 取出所有到期且待发送的任务（含附件正文），供调度线程发送。
    pub fn due_scheduled_mails(&self) -> StoreResult<Vec<ScheduledMailRecord>> {
        let sql = format!(
            "SELECT {} FROM scheduled_mails WHERE status = 'pending' AND scheduled_at <= ?1 \
             ORDER BY scheduled_at",
            SCHEDULED_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![scheduled_timestamp(Utc::now())], |row| {
            scheduled_mail_from_row(row)
        })?;
        Ok(rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(mail, attachments)| ScheduledMailRecord { mail, attachments })
            .collect())
    }

    /// 发送前把任务标成 `sending`。进程若在发送途中崩溃，启动时由
    /// [`Self::reset_sending_scheduled_mails`] 归回 `pending`，不会卡死。
    pub fn mark_scheduled_sending(&self, id: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE scheduled_mails SET status = 'sending' WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// 发送成功：删除记录。先删后发会在失败时丢内容，因此只能在发送成功之后调用。
    pub fn delete_scheduled_mail(&self, id: &str) -> StoreResult<()> {
        self.conn
            .execute("DELETE FROM scheduled_mails WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// 用户主动取消：只允许删除还没开始发送的任务。
    ///
    /// 与 [`Self::delete_scheduled_mail`] 分开是必须的：调度线程在发送成功后才删，
    /// 那时状态正是 `sending`；用户取消若也能删 `sending`，会出现「点了取消但邮件已发出」
    /// 的静默不一致，用户会以为邮件没发。
    pub fn cancel_scheduled_mail(&self, id: &str) -> StoreResult<()> {
        let deleted = self.conn.execute(
            "DELETE FROM scheduled_mails WHERE id = ?1 AND status <> 'sending'",
            params![id],
        )?;
        if deleted == 0 {
            return Err(StoreError::message("该定时邮件正在发送中，无法取消"));
        }
        Ok(())
    }

    /// 发送失败：保留记录并写清原因，用户可在待发送列表里看到并手动处理。
    pub fn mark_scheduled_failed(&self, id: &str, error: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE scheduled_mails SET status = 'failed', last_error = ?1 WHERE id = ?2",
            params![error, id],
        )?;
        Ok(())
    }

    /// 把失败任务改回待发送并立即重试（`scheduled_at` 设为 `at`）。
    ///
    /// 只接受 `failed` 状态：对 `pending` 调用会让用户以为「立即发送」生效，
    /// 实际只是把时间改到当前，语义含糊。
    pub fn retry_scheduled_mail(&self, id: &str, at: DateTime<Utc>) -> StoreResult<()> {
        let updated = self.conn.execute(
            "UPDATE scheduled_mails SET status = 'pending', last_error = '', scheduled_at = ?1 \
             WHERE id = ?2 AND status = 'failed'",
            params![scheduled_timestamp(at), id],
        )?;
        if updated == 0 {
            return Err(StoreError::message("只有发送失败的任务可以重试"));
        }
        Ok(())
    }

    /// 把上次异常退出残留的 `sending` 记录归回 `pending`。
    ///
    /// 只能在启动时调用一次：轮询过程中调用会把正在发送的任务重置成待发送，导致重复发送。
    pub fn reset_sending_scheduled_mails(&self) -> StoreResult<usize> {
        Ok(self.conn.execute(
            "UPDATE scheduled_mails SET status = 'pending' WHERE status = 'sending'",
            [],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::model::MailAddress;
    use chrono::TimeZone;

    fn store() -> MailStore {
        MailStore::in_memory().expect("内存数据库应能初始化")
    }

    fn sample_account(id: &str) -> MailAccount {
        MailAccount {
            id: id.to_string(),
            display_name: "测试账户".to_string(),
            email_address: "test@example.com".to_string(),
            account_type: AccountType::QQ,
            imap_host: "imap.qq.com".to_string(),
            imap_port: 993,
            smtp_host: "smtp.qq.com".to_string(),
            smtp_port: 465,
            username: "test@example.com".to_string(),
            password: "超级机密 authCode".to_string(),
            use_ssl: true,
            created_at: Utc::now(),
            auth_type: AuthType::Password,
            refresh_token: None,
            aliases: Vec::new(),
        }
    }

    fn sample_message(id: &str, uid: u32, subject: &str, day: u32) -> MailMessage {
        MailMessage {
            id: id.to_string(),
            account_id: "acc-1".to_string(),
            folder: "INBOX".to_string(),
            uid,
            subject: subject.to_string(),
            from: vec![MailAddress {
                name: Some("张三".to_string()),
                address: "zhangsan@example.com".to_string(),
            }],
            to: vec![MailAddress {
                name: None,
                address: "me@example.com".to_string(),
            }],
            cc: Vec::new(),
            bcc: Vec::new(),
            date: Some(Utc.with_ymd_and_hms(2026, 1, day, 9, 0, 0).unwrap()),
            flags: Vec::new(),
            is_read: false,
            is_flagged: false,
            has_attachments: false,
            preview: "预览".to_string(),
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

    fn seed_account(store: &MailStore) -> MailAccount {
        let account = sample_account("acc-1");
        store.save_account(&account).expect("保存账户");
        account
    }

    /// 单条件规则的测试构造器，避免每个用例都手写整个结构体。
    fn rule(
        id: &str,
        field: RuleField,
        operator: RuleOperator,
        value: &str,
        action: RuleAction,
        enabled: bool,
    ) -> MailRule {
        MailRule {
            id: id.to_string(),
            account_id: "acc-1".to_string(),
            conditions: vec![RuleCondition {
                field,
                operator,
                value: value.to_string(),
            }],
            action,
            action_value: String::new(),
            enabled,
        }
    }

    fn seed_folder(store: &MailStore, name: &str, special_use: Option<SpecialUse>) {
        store
            .save_folders(
                "acc-1",
                &[MailFolder {
                    name: name.to_string(),
                    display_name: name.to_string(),
                    delimiter: "/".to_string(),
                    attributes: Vec::new(),
                    unread_count: 0,
                    total_count: 0,
                    special_use,
                    subscribed: true,
                }],
            )
            .expect("保存文件夹");
    }

    #[test]
    fn account_roundtrip_keeps_fields() {
        let store = store();
        let account = seed_account(&store);
        let accounts = store.list_accounts().expect("列出账户");
        assert_eq!(accounts.len(), 1);
        let loaded = &accounts[0];
        assert_eq!(loaded.id, account.id);
        assert_eq!(loaded.display_name, "测试账户");
        assert_eq!(loaded.account_type, AccountType::QQ);
        assert_eq!(loaded.imap_port, 993);
        assert_eq!(loaded.smtp_port, 465);
        assert!(loaded.use_ssl);
        assert_eq!(
            loaded.password, "超级机密 authCode",
            "读出来的密码必须是明文"
        );
    }

    #[test]
    fn oauth_account_roundtrip_keeps_refresh_token_encrypted() {
        let store = store();
        let mut account = sample_account("acc-oauth");
        account.account_type = AccountType::Outlook;
        account.auth_type = AuthType::OAuth2;
        account.password = String::new();
        account.refresh_token = Some("refresh-xyz".to_string());
        store.save_account(&account).expect("保存");

        let loaded = &store.list_accounts().expect("列出账户")[0];
        assert_eq!(loaded.auth_type, AuthType::OAuth2);
        assert_eq!(loaded.refresh_token.as_deref(), Some("refresh-xyz"));

        let stored: String = store
            .conn
            .query_row(
                "SELECT refresh_token FROM accounts WHERE id = 'acc-oauth'",
                [],
                |row| row.get(0),
            )
            .expect("读取原始 token 列");
        assert!(stored.starts_with(ENCRYPTED_PREFIX), "refresh token 必须加密落库");
        assert!(!stored.contains("refresh-xyz"));
    }

    #[test]
    fn password_account_roundtrip_has_no_refresh_token() {
        let store = store();
        let account = seed_account(&store);
        let loaded = &store.list_accounts().expect("列出账户")[0];
        assert_eq!(loaded.auth_type, AuthType::Password);
        assert!(loaded.refresh_token.is_none());
        assert_eq!(loaded.id, account.id);

        let stored: String = store
            .conn
            .query_row(
                "SELECT refresh_token FROM accounts WHERE id = 'acc-1'",
                [],
                |row| row.get(0),
            )
            .expect("读取原始 token 列");
        assert!(
            stored.is_empty(),
            "没有 token 时必须存空串，不能把空串加密成密文"
        );
    }

    #[test]
    fn legacy_encrypted_empty_refresh_token_reads_as_none() {
        let store = store();
        seed_account(&store);
        // 模拟旧版本落库：空 token 也被加密成 `aes:...`
        store
            .conn
            .execute(
                "UPDATE accounts SET refresh_token = ?1 WHERE id = 'acc-1'",
                params![store.cipher.encrypt("")],
            )
            .expect("写入旧密文");

        let loaded = &store.list_accounts().expect("列出账户")[0];
        assert!(
            loaded.refresh_token.is_none(),
            "历史库里的加密空串也必须读成 None"
        );
    }

    #[test]
    fn set_account_refresh_token_only_touches_token() {
        // 服务商轮换 refresh token 后只回写这一列，不能顺手覆盖密码、显示名等字段
        let store = store();
        let mut account = sample_account("acc-oauth");
        account.account_type = AccountType::Outlook;
        account.auth_type = AuthType::OAuth2;
        account.password = String::new();
        account.refresh_token = Some("refresh-old".to_string());
        store.save_account(&account).expect("保存");

        store
            .set_account_refresh_token("acc-oauth", "refresh-new")
            .expect("回写");

        let loaded = &store.list_accounts().expect("列出账户")[0];
        assert_eq!(loaded.refresh_token.as_deref(), Some("refresh-new"));
        assert_eq!(loaded.display_name, account.display_name);
        assert_eq!(loaded.username, account.username);
        assert_eq!(loaded.imap_host, account.imap_host);

        let stored: String = store
            .conn
            .query_row(
                "SELECT refresh_token FROM accounts WHERE id = 'acc-oauth'",
                [],
                |row| row.get(0),
            )
            .expect("读取原始 token 列");
        assert!(stored.starts_with(ENCRYPTED_PREFIX), "轮换后的 token 也必须加密落库");
        assert!(!stored.contains("refresh-new"));
    }

    #[test]
    fn meta_string_roundtrip_and_clear() {
        let store = store();
        assert!(store.get_meta_string("microsoft_client_id").expect("读取").is_none());

        store
            .set_meta_string("microsoft_client_id", "client-abc")
            .expect("写入");
        assert_eq!(
            store
                .get_meta_string("microsoft_client_id")
                .expect("读取")
                .as_deref(),
            Some("client-abc")
        );

        store.set_meta_string("microsoft_client_id", "").expect("清空");
        assert!(store.get_meta_string("microsoft_client_id").expect("读取").is_none());
    }

    #[test]
    fn password_is_encrypted_at_rest() {
        let store = store();
        seed_account(&store);
        let stored: String = store
            .conn
            .query_row(
                "SELECT password FROM accounts WHERE id = 'acc-1'",
                [],
                |row| row.get(0),
            )
            .expect("读取原始密码列");
        assert!(
            stored.starts_with(ENCRYPTED_PREFIX),
            "密文应带 aes: 前缀，实际: {}",
            stored
        );
        assert!(!stored.contains("超级机密"), "落库内容不能包含明文");
    }

    #[test]
    fn password_encryption_uses_random_nonce() {
        // 同一个明文加密两次必须得到不同密文（旧实现用明文哈希当 nonce，是确定性的）
        let cipher = PasswordCipher::generate().unwrap();
        let first = cipher.encrypt("same-password");
        let second = cipher.encrypt("same-password");
        assert_ne!(first, second);
        assert_eq!(cipher.decrypt(&first).as_deref(), Some("same-password"));
        assert_eq!(cipher.decrypt(&second).as_deref(), Some("same-password"));
    }

    #[test]
    fn decrypt_password_is_backward_compatible() {
        let cipher = PasswordCipher::generate().unwrap();
        assert_eq!(cipher.decrypt_or_plain("plain-text"), "plain-text");
        assert_eq!(
            crypto::decrypt_legacy(&crypto::encode_legacy_hex("旧格式密码")).as_deref(),
            Some("旧格式密码")
        );

        // 截断/损坏的密文不应 panic，也不应丢成空串
        assert_eq!(
            cipher.decrypt_or_plain("aes:not-base64!!"),
            "aes:not-base64!!"
        );
        assert_eq!(cipher.decrypt_or_plain("aes:"), "aes:");
    }

    #[test]
    fn decrypt_legacy_handles_odd_length_without_panicking() {
        assert_eq!(crypto::decrypt_legacy("enc:abc"), None);
        assert_eq!(crypto::decrypt_legacy("enc:zz"), None);
    }

    #[test]
    fn opening_store_migrates_legacy_passwords_to_local_key() {
        let store = store();
        let account = seed_account(&store);
        let legacy = crypto::encrypt_with_legacy_key("历史密码");
        store
            .conn
            .execute(
                "UPDATE accounts SET password = ?1 WHERE id = ?2",
                params![legacy, account.id],
            )
            .expect("写入旧密文");

        store.migrate_passwords().expect("迁移旧密码");

        let loaded = store.list_accounts().expect("列出账户").remove(0);
        assert_eq!(loaded.password, "历史密码");

        let stored: String = store
            .conn
            .query_row(
                "SELECT password FROM accounts WHERE id = 'acc-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.starts_with(ENCRYPTED_PREFIX));
        assert_eq!(
            store.cipher.decrypt(&stored).as_deref(),
            Some("历史密码"),
            "迁移后必须能用当前本机密钥解开"
        );
        assert_ne!(stored, legacy, "迁移后密文应已更换");
    }

    #[test]
    fn schema_migration_adds_missing_columns_to_legacy_database() {
        // 模拟旧版本建的库：messages 没有 attachments，accounts 没有 folder_mapping
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY, display_name TEXT NOT NULL, email_address TEXT NOT NULL,
                account_type TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL,
                smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, username TEXT NOT NULL,
                password TEXT NOT NULL, use_ssl INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_name TEXT NOT NULL,
                uid INTEGER NOT NULL, subject TEXT NOT NULL, sender TEXT NOT NULL,
                recipients TEXT NOT NULL, date TEXT, is_read INTEGER NOT NULL DEFAULT 0,
                is_flagged INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
                preview TEXT NOT NULL DEFAULT '', body_text TEXT, body_html TEXT
            );",
        )
        .unwrap();

        let store = MailStore::from_connection(conn).expect("迁移应成功");
        assert!(store.column_exists("messages", "attachments").unwrap());
        assert!(store.column_exists("messages", "bcc").unwrap());
        assert!(store.column_exists("messages", "snoozed_until").unwrap());
        assert!(store.column_exists("accounts", "folder_mapping").unwrap());
        assert!(store.column_exists("accounts", "aliases").unwrap());

        // 新增的表靠 CREATE TABLE IF NOT EXISTS 补出，老库升级后必须同样可用
        let template_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM mail_templates", [], |row| row.get(0))
            .unwrap();
        assert_eq!(template_count, 0);
        let task_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM mail_tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(task_count, 0);

        // 迁移后老表可正常读写
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "迁移后", 1)])
            .expect("写入邮件");
        assert_eq!(
            store.list_messages("acc-1", "INBOX", 10, 0).unwrap().len(),
            1
        );
    }

    #[test]
    fn schema_init_is_idempotent() {
        let path =
            std::env::temp_dir().join(format!("swallowmail-test-{}.db", uuid::Uuid::new_v4()));
        let path_str = path.to_str().unwrap().to_string();
        {
            let first = MailStore::new(&path_str).expect("第一次创建");
            seed_account(&first);
        }
        {
            let second = MailStore::new(&path_str).expect("第二次打开不应报错");
            let accounts = second.list_accounts().unwrap();
            assert_eq!(accounts.len(), 1);
            // 重新打开后仍能用数据库中 DPAPI 保护的本机密钥解出密码
            assert_eq!(accounts[0].password, "超级机密 authCode");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reopening_file_store_migrates_compile_time_key_ciphertext() {
        let path =
            std::env::temp_dir().join(format!("swallowmail-migrate-{}.db", uuid::Uuid::new_v4()));
        let path_str = path.to_str().unwrap().to_string();
        {
            let store = MailStore::new(&path_str).expect("第一次创建");
            let account = sample_account("acc-legacy");
            store.save_account(&account).expect("保存账户");
            let legacy = crypto::encrypt_with_legacy_key("旧密钥密码");
            store
                .conn
                .execute(
                    "UPDATE accounts SET password = ?1 WHERE id = ?2",
                    params![legacy, account.id],
                )
                .unwrap();
        }

        let reopened = MailStore::new(&path_str).expect("重新打开并迁移");
        let accounts = reopened.list_accounts().unwrap();
        assert_eq!(accounts[0].password, "旧密钥密码");
        let raw: String = reopened
            .conn
            .query_row(
                "SELECT password FROM accounts WHERE id = 'acc-legacy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(raw.starts_with(ENCRYPTED_PREFIX));
        assert_eq!(
            reopened.cipher.decrypt(&raw).as_deref(),
            Some("旧密钥密码"),
            "迁移后必须使用本机 DPAPI 密钥"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_messages_ignores_duplicates_and_counts_new_rows() {
        let store = store();
        seed_account(&store);
        let messages = vec![
            sample_message("m-1", 1, "第一封", 1),
            sample_message("m-2", 2, "第二封", 2),
        ];
        assert_eq!(store.save_messages("acc-1", "INBOX", &messages).unwrap(), 2);
        assert_eq!(
            store.save_messages("acc-1", "INBOX", &messages).unwrap(),
            0,
            "重复写入不应重复计数"
        );
        assert_eq!(
            store.list_messages("acc-1", "INBOX", 50, 0).unwrap().len(),
            2
        );
    }

    #[test]
    fn save_messages_handles_empty_slice() {
        let store = store();
        assert_eq!(store.save_messages("acc-1", "INBOX", &[]).unwrap(), 0);
    }

    #[test]
    fn save_draft_creates_then_overwrites_same_row() {
        let store = store();
        seed_account(&store);
        let id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "初稿",
                "[]",
                "[]",
                None,
                Some("第一版正文"),
                None,
                None,
            )
            .unwrap();

        let drafts = store.list_messages("acc-1", "Drafts", 10, 0).unwrap();
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].uid, 0, "本地草稿没有服务器 UID");
        assert_eq!(drafts[0].subject, "初稿");

        let same_id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "改过的主题",
                "[]",
                "[]",
                None,
                Some("第二版正文"),
                Some("<p>第二版正文</p>"),
                Some(&id),
            )
            .unwrap();
        assert_eq!(same_id, id, "覆盖保存必须返回原草稿 id");

        let drafts = store.list_messages("acc-1", "Drafts", 10, 0).unwrap();
        assert_eq!(drafts.len(), 1, "覆盖保存不应新增行");
        assert_eq!(drafts[0].subject, "改过的主题");
        assert_eq!(drafts[0].body_text.as_deref(), Some("第二版正文"));
        assert_eq!(drafts[0].body_html.as_deref(), Some("<p>第二版正文</p>"));
    }

    #[test]
    fn save_draft_persists_bcc_and_reads_it_back() {
        let store = store();
        seed_account(&store);
        let bcc = r#"[{"name":null,"address":"secret@example.com"}]"#;
        let id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "密送草稿",
                "[]",
                "[]",
                Some(bcc),
                Some("正文"),
                None,
                None,
            )
            .unwrap();

        let draft = store.get_message(&id).unwrap().expect("草稿应写入");
        assert_eq!(draft.bcc.len(), 1, "密送地址应随草稿落库并回读");
        assert_eq!(draft.bcc[0].address, "secret@example.com");
    }

    #[test]
    fn save_draft_with_stale_id_inserts_new_row() {
        let store = store();
        seed_account(&store);
        let id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "草稿",
                "[]",
                "[]",
                None,
                Some("正文"),
                None,
                Some("不存在的草稿 id"),
            )
            .unwrap();
        assert_ne!(id, "不存在的草稿 id");
        assert_eq!(store.list_messages("acc-1", "Drafts", 10, 0).unwrap().len(), 1);
    }

    #[test]
    fn draft_snapshot_carries_every_field_needed_to_build_a_message() {
        let store = store();
        seed_account(&store);
        let bcc = r#"[{"name":null,"address":"secret@example.com"}]"#;
        let recipients = r#"[{"name":"李四","address":"lisi@example.com"}]"#;
        let id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "同步草稿",
                recipients,
                recipients,
                Some(bcc),
                Some("纯文本正文"),
                Some("<p>富文本正文</p>"),
                None,
            )
            .unwrap();

        let snapshot = store.get_draft_snapshot(&id).unwrap().expect("本地草稿应能取到快照");
        assert_eq!(snapshot.account_id, "acc-1");
        assert_eq!(snapshot.folder_name, "Drafts");
        assert_eq!(snapshot.subject, "同步草稿");
        assert_eq!(snapshot.recipients, recipients);
        assert_eq!(snapshot.bcc, bcc);
        assert_eq!(snapshot.body_text.as_deref(), Some("纯文本正文"));
        assert_eq!(snapshot.body_html.as_deref(), Some("<p>富文本正文</p>"));
        assert_eq!(snapshot.remote_uid, 0, "还没同步过时服务器 UID 为 0");

        store.set_draft_remote_uid(&id, 42).unwrap();
        let snapshot = store.get_draft_snapshot(&id).unwrap().expect("改过 UID 仍应取到快照");
        assert_eq!(snapshot.remote_uid, 42, "APPEND 成功后要记下服务器 UID");
    }

    #[test]
    fn save_messages_skips_uids_claimed_by_local_draft() {
        let store = store();
        seed_account(&store);
        let id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "本机草稿",
                "[]",
                "[]",
                None,
                Some("正文"),
                None,
                None,
            )
            .unwrap();
        store.set_draft_remote_uid(&id, 7).unwrap();

        let mut claimed = sample_message("server-7", 7, "服务器上的同一份草稿", 3);
        claimed.account_id = "acc-1".to_string();
        let mut other = sample_message("server-8", 8, "另一封草稿", 3);
        other.account_id = "acc-1".to_string();

        let saved = store
            .save_messages("acc-1", "Drafts", &[claimed, other])
            .unwrap();
        assert_eq!(saved, 1, "被本机草稿认领的 UID 要跳过，只落另一封");
        assert!(store.get_message("server-7").unwrap().is_none(), "同一份草稿不应重复落库");
        assert!(store.get_message("server-8").unwrap().is_some());
        assert_eq!(
            store.list_messages("acc-1", "Drafts", 10, 0).unwrap().len(),
            2,
            "草稿箱里应只有本机草稿 + 另一封"
        );
    }

    #[test]
    fn clear_folder_messages_resets_remote_uid_but_keeps_local_draft() {
        let store = store();
        seed_account(&store);
        let id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "UIDVALIDITY 重置前的草稿",
                "[]",
                "[]",
                None,
                Some("正文"),
                None,
                None,
            )
            .unwrap();
        store.set_draft_remote_uid(&id, 9).unwrap();

        let removed = store.clear_folder_messages("acc-1", "Drafts").unwrap();
        assert_eq!(removed, 0, "只有本地草稿时没有服务器记录可清");

        let snapshot = store.get_draft_snapshot(&id).unwrap().expect("本地草稿必须保留");
        assert_eq!(snapshot.remote_uid, 0, "UID 空间已重置，旧服务器 UID 必须作废");
    }

    #[test]
    fn pending_draft_delete_is_deduplicated_and_removable() {
        let store = store();
        seed_account(&store);

        store.add_pending_draft_delete("acc-1", "Drafts", 15).unwrap();
        store.add_pending_draft_delete("acc-1", "Drafts", 15).unwrap();
        store.add_pending_draft_delete("acc-1", "Drafts", 16).unwrap();
        assert_eq!(
            store.list_pending_draft_deletes("acc-1").unwrap(),
            vec![
                ("Drafts".to_string(), 15),
                ("Drafts".to_string(), 16)
            ],
            "同一个 UID 重复记录失败也只留一条"
        );

        store.remove_pending_draft_delete("acc-1", "Drafts", 15).unwrap();
        assert_eq!(
            store.list_pending_draft_deletes("acc-1").unwrap(),
            vec![("Drafts".to_string(), 16)],
            "删成功后要清掉对应记录"
        );
    }

    #[test]
    fn pending_draft_deletes_are_scoped_per_account() {
        let store = store();
        seed_account(&store);
        store.add_pending_draft_delete("acc-1", "Drafts", 20).unwrap();
        store.add_pending_draft_delete("acc-2", "Drafts", 21).unwrap();

        assert_eq!(
            store.list_pending_draft_deletes("acc-1").unwrap(),
            vec![("Drafts".to_string(), 20)],
            "只取本账户的待清理记录，不能跨账户误删"
        );
    }

    #[test]
    fn pop3_uidls_are_recorded_and_deduplicated() {
        let store = store();
        seed_account(&store);

        assert_eq!(
            store.next_pop3_uid("acc-1").unwrap(),
            1,
            "空表从 1 开始，0 要留给本地草稿"
        );

        store.record_pop3_message("acc-1", "uidl-a", 1).unwrap();
        assert_eq!(store.next_pop3_uid("acc-1").unwrap(), 2);

        store.record_pop3_message("acc-1", "uidl-a", 1).unwrap();
        assert_eq!(
            store.seen_pop3_uidls("acc-1").unwrap().len(),
            1,
            "同一 UIDL 重复记录只能留一行，否则同步集合会无限膨胀"
        );

        store.record_pop3_message("acc-1", "uidl-b", 2).unwrap();
        let seen = store.seen_pop3_uidls("acc-1").unwrap();
        assert!(seen.contains("uidl-a") && seen.contains("uidl-b"));
        assert_eq!(store.next_pop3_uid("acc-1").unwrap(), 3);
    }

    #[test]
    fn pop3_locally_deleted_message_is_still_skipped() {
        let store = store();
        seed_account(&store);
        store.record_pop3_message("acc-1", "uidl-gone", 5).unwrap();

        store.mark_pop3_message_ignored("acc-1", 5).unwrap();

        assert!(
            store.seen_pop3_uidls("acc-1").unwrap().contains("uidl-gone"),
            "本地删掉的邮件服务器上还在，必须继续算「已见过」，否则会被重新拉回来"
        );
    }

    #[test]
    fn pop3_uidls_are_scoped_per_account() {
        let store = store();
        seed_account(&store);
        store.record_pop3_message("acc-1", "uidl-1", 1).unwrap();
        store.record_pop3_message("acc-2", "uidl-2", 1).unwrap();

        let seen = store.seen_pop3_uidls("acc-1").unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen.contains("uidl-1"));
        assert!(!seen.contains("uidl-2"), "跳过集合不能跨账户混用");
    }

    #[test]
    fn delete_message_by_uid_removes_only_matching_server_message() {
        let store = store();
        seed_account(&store);
        let draft_id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "本机草稿",
                "[]",
                "[]",
                None,
                Some("正文"),
                None,
                None,
            )
            .unwrap();

        let mut revived = sample_message("server-31", 31, "被复活的草稿", 3);
        revived.account_id = "acc-1".to_string();
        revived.folder = "Drafts".to_string();
        store.save_messages("acc-1", "Drafts", &[revived]).unwrap();

        store.delete_message_by_uid("acc-1", "Drafts", 31).unwrap();
        assert!(
            store.get_message("server-31").unwrap().is_none(),
            "服务器副本删掉后本地缓存也要消失"
        );
        assert!(
            store.get_draft_snapshot(&draft_id).unwrap().is_some(),
            "uid = 0 的本机草稿不能被按 UID 的删除误伤"
        );
    }

    #[test]
    fn list_messages_orders_by_date_desc_and_paginates() {
        let store = store();
        seed_account(&store);
        let messages = vec![
            sample_message("m-1", 1, "最早", 1),
            sample_message("m-2", 2, "中间", 2),
            sample_message("m-3", 3, "最新", 3),
        ];
        store.save_messages("acc-1", "INBOX", &messages).unwrap();

        let page = store.list_messages("acc-1", "INBOX", 2, 0).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].subject, "最新");
        assert_eq!(page[1].subject, "中间");

        let next = store.list_messages("acc-1", "INBOX", 2, 2).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].subject, "最早");
    }

    #[test]
    fn list_messages_rehydrates_sender_and_folder() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "邮件", 1)])
            .unwrap();
        let message = &store.list_messages("acc-1", "INBOX", 10, 0).unwrap()[0];
        assert_eq!(
            message.account_id, "acc-1",
            "统一收件箱需要账户 ID 找回账户"
        );
        assert_eq!(message.folder, "INBOX");
        assert_eq!(message.from.len(), 1);
        assert_eq!(message.from[0].address, "zhangsan@example.com");
        assert_eq!(message.from[0].name.as_deref(), Some("张三"));
        assert_eq!(message.to[0].address, "me@example.com");
        assert!(message.date.is_some());
        assert!(!message.is_read);
    }

    #[test]
    fn get_last_uid_returns_max_uid_per_folder() {
        let store = store();
        seed_account(&store);
        assert_eq!(store.get_last_uid("acc-1", "INBOX").unwrap(), 0);
        assert_eq!(store.get_min_uid("acc-1", "INBOX").unwrap(), None);
        store
            .save_messages(
                "acc-1",
                "INBOX",
                &[
                    sample_message("m-1", 7, "a", 1),
                    sample_message("m-2", 42, "b", 2),
                ],
            )
            .unwrap();
        assert_eq!(store.get_last_uid("acc-1", "INBOX").unwrap(), 42);
        assert_eq!(store.get_min_uid("acc-1", "INBOX").unwrap(), Some(7));
        assert_eq!(store.get_last_uid("acc-1", "Sent").unwrap(), 0);
    }

    #[test]
    fn get_message_and_uid_lookup() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 9, "查找我", 1)])
            .unwrap();
        let message = store.get_message("m-1").unwrap().expect("应找到邮件");
        assert_eq!(message.subject, "查找我");
        assert!(store.get_message("missing").unwrap().is_none());
        assert_eq!(
            store.get_message_uid_and_folder("m-1").unwrap(),
            Some((9, "INBOX".to_string()))
        );
        assert_eq!(store.get_message_uid_and_folder("missing").unwrap(), None);
    }

    #[test]
    fn update_message_body_persists_attachments() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "附件", 1)])
            .unwrap();
        let attachments = vec![Attachment {
            filename: "报表.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            size: 1024,
        }];
        store
            .update_message_body(
                "m-1",
                Some("正文"),
                Some("<p>正文</p>"),
                "正文",
                true,
                &attachments,
                "",
                None,
                None, None
            )
            .unwrap();

        let message = store.get_message("m-1").unwrap().unwrap();
        assert_eq!(message.body_text.as_deref(), Some("正文"));
        assert_eq!(message.body_html.as_deref(), Some("<p>正文</p>"));
        assert!(message.has_attachments);
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].filename, "报表.pdf");
    }

    #[test]
    fn update_message_body_persists_unsubscribe_headers() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "促销", 1)])
            .unwrap();

        // 未取正文前两列为 NULL，前端不应出现退订入口
        let before = store.get_message("m-1").unwrap().unwrap();
        assert!(before.list_unsubscribe.is_none());
        assert!(before.list_unsubscribe_post.is_none());

        store
            .update_message_body(
                "m-1",
                Some("正文"),
                None,
                "正文",
                false,
                &[],
                "",
                Some("<https://example.com/u?id=1>, <mailto:u@example.com>"),
                Some("List-Unsubscribe=One-Click"), None
            )
            .unwrap();

        let message = store.get_message("m-1").unwrap().unwrap();
        assert_eq!(
            message.list_unsubscribe.as_deref(),
            Some("<https://example.com/u?id=1>, <mailto:u@example.com>")
        );
        assert_eq!(
            message.list_unsubscribe_post.as_deref(),
            Some("List-Unsubscribe=One-Click")
        );
    }

    #[test]
    fn update_message_body_persists_calendar_invite() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "会议", 1)])
            .unwrap();

        // 未取正文前没有邀请，阅读器不应出现回复按钮
        let before = store.get_message("m-1").unwrap().unwrap();
        assert!(before.calendar_invite.is_none());
        assert!(before.calendar_reply.is_empty());

        let invite = CalendarInvite {
            uid: "evt-1@example.com".to_string(),
            method: "REQUEST".to_string(),
            summary: "季度评审".to_string(),
            description: "议程".to_string(),
            location: "会议室 A".to_string(),
            organizer_name: "李四".to_string(),
            organizer_email: "lisi@example.com".to_string(),
            start_at: Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap(),
            end_at: Utc.with_ymd_and_hms(2026, 3, 1, 11, 0, 0).unwrap(),
            all_day: false,
            sequence: 2,
        };

        store
            .update_message_body("m-1", None, None, "", false, &[], "", None, None, Some(&invite))
            .unwrap();

        let message = store.get_message("m-1").unwrap().unwrap();
        let stored = message.calendar_invite.expect("邀请应落库");
        assert_eq!(stored.uid, "evt-1@example.com");
        assert_eq!(stored.organizer_email, "lisi@example.com");
        assert_eq!(stored.sequence, 2);
        assert!(!stored.all_day);
    }

    #[test]
    fn set_calendar_reply_updates_only_target_row() {
        let store = store();
        seed_account(&store);
        store
            .save_messages(
                "acc-1",
                "INBOX",
                &[
                    sample_message("m-1", 1, "会议", 1),
                    sample_message("m-2", 2, "其它", 2),
                ],
            )
            .unwrap();

        store.set_calendar_reply("m-1", "accept").unwrap();

        let first = store.get_message("m-1").unwrap().unwrap();
        assert_eq!(first.calendar_reply, "accept");
        let second = store.get_message("m-2").unwrap().unwrap();
        assert!(second.calendar_reply.is_empty());
    }

    #[test]
    fn auto_reply_config_roundtrip_and_default() {
        let store = store();
        let default = store.get_auto_reply_config("acc-1").unwrap();
        assert!(!default.enabled);
        assert_eq!(default.account_id, "acc-1");
        assert_eq!(default.body, "");

        let config = AutoReplyConfig {
            account_id: "acc-1".to_string(),
            enabled: true,
            subject: "已收到：{subject}".to_string(),
            body: "我在休假，下周回复。".to_string(),
            start_at: Some(Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap()),
            end_at: Some(Utc.with_ymd_and_hms(2026, 2, 10, 0, 0, 0).unwrap()),
        };
        store.save_auto_reply_config(&config).unwrap();

        let stored = store.get_auto_reply_config("acc-1").unwrap();
        assert_eq!(stored, config);
        // 按账户分键，另一个账户读到的仍是默认值
        let other = store.get_auto_reply_config("acc-2").unwrap();
        assert!(!other.enabled);
        assert_eq!(other.account_id, "acc-2");
    }

    #[test]
    fn auto_reply_log_dedupes_and_prunes_expired() {
        let store = store();
        let now = Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap();
        assert!(store.auto_reply_last("acc-1", "a@example.com").unwrap().is_none());

        store.mark_auto_replied("acc-1", "A@Example.com", now).unwrap();
        // 地址大小写不敏感：换一种写法仍能命中去重记录
        let last = store.auto_reply_last("acc-1", "a@example.com").unwrap();
        assert_eq!(last, Some(now));

        // 超出窗口的记录在下次写入时被剪掉，避免 app_meta 无限增长
        store
            .mark_auto_replied(
                "acc-1",
                "old@example.com",
                now - Duration::days(crate::mail::auto_reply::DEDUPE_WINDOW_DAYS + 1),
            )
            .unwrap();
        store.mark_auto_replied("acc-1", "new@example.com", now).unwrap();
        assert!(store.auto_reply_last("acc-1", "old@example.com").unwrap().is_none());
        assert_eq!(store.auto_reply_last("acc-1", "new@example.com").unwrap(), Some(now));
        // 第一条记录仍在窗口内，不应被连带剪掉
        assert_eq!(store.auto_reply_last("acc-1", "a@example.com").unwrap(), Some(now));
    }

    #[test]
    fn ai_config_roundtrips_and_encrypts_api_key() {
        let store = store();
        let default = store.get_ai_config().unwrap();
        assert_eq!(default, AiConfig::default());
        assert!(!default.enabled);

        let config = AiConfig {
            enabled: true,
            base_url: "https://api.deepseek.com".to_string(),
            model: "deepseek-chat".to_string(),
            api_key: "sk-plain-secret".to_string(),
        };
        store.save_ai_config(&config).unwrap();

        let stored = store.get_ai_config().unwrap();
        assert_eq!(stored, config);

        // 落库必须是密文：明文 key 不允许出现在 app_meta 里
        let raw = store.get_meta_string("ai_config").unwrap().unwrap();
        assert!(!raw.contains("sk-plain-secret"), "api_key 不能明文落库");
        assert!(raw.contains(crate::mail::crypto::ENCRYPTED_PREFIX));
    }

    #[test]
    fn ai_config_keeps_empty_api_key_empty() {
        let store = store();
        let config = AiConfig {
            enabled: false,
            base_url: "http://localhost:11434".to_string(),
            model: "qwen2.5".to_string(),
            api_key: String::new(),
        };
        store.save_ai_config(&config).unwrap();
        // 本地模型不需要 key；空串不能被加密成 `aes:...` 导致前端显示密文
        assert_eq!(store.get_ai_config().unwrap().api_key, "");
    }

    #[test]
    fn search_escapes_like_wildcards() {
        let store = store();
        seed_account(&store);
        let messages = vec![
            sample_message("m-1", 1, "折扣 100% 完成", 1),
            sample_message("m-2", 2, "普通通知", 2),
            sample_message("m-3", 3, "带下划线_a_的标题", 3),
        ];
        store.save_messages("acc-1", "INBOX", &messages).unwrap();

        let percent = store.search_messages("acc-1", "100%", 50).unwrap();
        assert_eq!(percent.len(), 1, "百分号应按字面量匹配");
        assert_eq!(percent[0].id, "m-1");

        let wildcard = store.search_messages("acc-1", "%", 50).unwrap();
        assert_eq!(wildcard.len(), 1, "通配符不应退化成全表匹配");

        let underscore = store.search_messages("acc-1", "_a_", 50).unwrap();
        assert_eq!(underscore.len(), 1);
        assert_eq!(underscore[0].id, "m-3");
    }

    /// 直接查 FTS 索引而不是查 messages：external content 表的行数来自 messages，
    /// 索引空了照样读得出全部行，只有 MATCH 才能证明词元真的写进了索引。
    fn fts_hits(store: &MailStore, query: &str) -> i64 {
        store
            .conn
            .query_row(
                "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH ?1",
                params![fts_phrase(query)],
                |row| row.get(0),
            )
            .expect("查询 FTS 索引")
    }

    #[test]
    fn fts_index_tracks_insert_update_and_delete() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "季度汇报", 1)])
            .unwrap();
        assert_eq!(fts_hits(&store, "季度汇"), 1, "写入后索引应含该子串");

        // 改主题（草稿覆盖走的就是这条 UPDATE 路径）：旧词元必须删掉，新词元必须写入
        store
            .conn
            .execute(
                "UPDATE messages SET subject = '年度总结' WHERE id = 'm-1'",
                [],
            )
            .unwrap();
        assert_eq!(fts_hits(&store, "季度汇"), 0, "旧主题的词元应已移除");
        assert_eq!(fts_hits(&store, "年度总"), 1, "新主题的词元应已写入");

        store.delete_message("m-1").unwrap();
        assert_eq!(fts_hits(&store, "年度总"), 0, "删除后索引条目应一并移除");
    }

    #[test]
    fn search_matches_attachment_filenames() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "月度汇总", 1)])
            .unwrap();
        store
            .update_message_body(
                "m-1",
                None,
                None,
                "",
                true,
                &[Attachment {
                    filename: "季度报表.pdf".to_string(),
                    content_type: "application/pdf".to_string(),
                    size: 1024,
                }],
                "",
                None,
                None, None
            )
            .unwrap();

        // 四字查询走 trigram 索引
        assert_eq!(
            store.search_messages("acc-1", "季度报表", 10).unwrap().len(),
            1,
            "附件名应能被长查询命中"
        );
        // 两字查询在 trigram 里没有词元，走 LIKE 也必须命中附件名
        assert_eq!(
            store.search_messages("acc-1", "报表", 10).unwrap().len(),
            1,
            "附件名应能被短查询命中"
        );
        assert!(
            store.search_messages("acc-1", "合同", 10).unwrap().is_empty(),
            "不相关的附件名不应命中"
        );
    }

    #[test]
    fn search_matches_attachment_text() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "月度汇总", 1)])
            .unwrap();
        store
            .update_message_body(
                "m-1",
                None,
                None,
                "",
                true,
                &[],
                "合同金额为三十万元 付款条款按季度结算",
                None,
                None, None
            )
            .unwrap();

        // 四字查询走 trigram 索引
        assert_eq!(
            store.search_messages("acc-1", "付款条款", 10).unwrap().len(),
            1,
            "附件正文应能被长查询命中"
        );
        // 两字查询走 LIKE，也必须命中附件正文
        assert_eq!(
            store.search_messages("acc-1", "三十", 10).unwrap().len(),
            1,
            "附件正文应能被短查询命中"
        );
        assert!(
            store
                .search_messages("acc-1", "报销流程", 10)
                .unwrap()
                .is_empty(),
            "附件正文里没有的内容不应命中"
        );
    }

    #[test]
    fn ensure_message_index_rebuilds_index_without_attachment_text() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "月度汇总", 1)])
            .unwrap();
        store
            .update_message_body("m-1", None, None, "", true, &[], "付款条款按季度结算", None, None, None)
            .unwrap();

        // 还原成「四列但缺附件正文」的中间版本：附件名能搜到、附件正文搜不到
        store
            .conn
            .execute_batch(
                "DROP TRIGGER IF EXISTS messages_fts_insert;
                 DROP TRIGGER IF EXISTS messages_fts_delete;
                 DROP TRIGGER IF EXISTS messages_fts_update;
                 DROP TABLE IF EXISTS messages_fts;
                 CREATE VIRTUAL TABLE messages_fts USING fts5(
                     subject, sender, recipients, attachments,
                     content='messages', content_rowid='rowid',
                     tokenize='trigram'
                 );
                 INSERT INTO messages_fts (messages_fts) VALUES ('rebuild');",
            )
            .unwrap();
        store.set_meta_string("messages_fts_built", "1").unwrap();
        assert_eq!(fts_hits(&store, "付款条款"), 0, "四列索引搜不到附件正文");

        store.ensure_message_index().unwrap();
        assert_eq!(fts_hits(&store, "付款条款"), 1, "升级后应回填附件正文词元");
    }

    #[test]
    fn fts_index_tracks_attachment_changes() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "月度汇总", 1)])
            .unwrap();
        assert_eq!(fts_hits(&store, "季度报表"), 0, "尚未解析正文时不应有附件词元");

        store
            .update_message_body(
                "m-1",
                None,
                None,
                "",
                true,
                &[Attachment {
                    filename: "季度报表.pdf".to_string(),
                    content_type: "application/pdf".to_string(),
                    size: 1024,
                }],
                "",
                None,
                None, None
            )
            .unwrap();
        assert_eq!(fts_hits(&store, "季度报表"), 1, "解析出附件后应写入词元");

        // 附件列被覆盖时触发器必须换词元，否则改名后仍能搜到旧文件名
        store
            .update_message_body(
                "m-1",
                None,
                None,
                "",
                true,
                &[Attachment {
                    filename: "年度总结.pdf".to_string(),
                    content_type: "application/pdf".to_string(),
                    size: 1024,
                }],
                "",
                None,
                None, None
            )
            .unwrap();
        assert_eq!(fts_hits(&store, "季度报表"), 0, "旧附件名的词元应已移除");
        assert_eq!(fts_hits(&store, "年度总结"), 1, "新附件名的词元应已写入");
    }

    #[test]
    fn ensure_message_index_rebuilds_three_column_index() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "月度汇总", 1)])
            .unwrap();
        store
            .update_message_body(
                "m-1",
                None,
                None,
                "",
                true,
                &[Attachment {
                    filename: "季度报表.pdf".to_string(),
                    content_type: "application/pdf".to_string(),
                    size: 1024,
                }],
                "",
                None,
                None, None
            )
            .unwrap();

        // 还原成老版本的三列索引：只有主题/发件人/收件人，且 meta 已标记建过
        store
            .conn
            .execute_batch(
                "DROP TRIGGER IF EXISTS messages_fts_insert;
                 DROP TRIGGER IF EXISTS messages_fts_delete;
                 DROP TRIGGER IF EXISTS messages_fts_update;
                 DROP TABLE IF EXISTS messages_fts;
                 CREATE VIRTUAL TABLE messages_fts USING fts5(
                     subject, sender, recipients,
                     content='messages', content_rowid='rowid',
                     tokenize='trigram'
                 );
                 CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages BEGIN
                     INSERT INTO messages_fts (rowid, subject, sender, recipients)
                     VALUES (new.rowid, new.subject, new.sender, new.recipients);
                 END;
                 CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages BEGIN
                     INSERT INTO messages_fts (messages_fts, rowid, subject, sender, recipients)
                     VALUES ('delete', old.rowid, old.subject, old.sender, old.recipients);
                 END;
                 INSERT INTO messages_fts (messages_fts) VALUES ('rebuild');",
            )
            .unwrap();
        store.set_meta_string("messages_fts_built", "1").unwrap();
        assert_eq!(fts_hits(&store, "季度报表"), 0, "老索引搜不到附件名");

        store.ensure_message_index().unwrap();
        assert_eq!(fts_hits(&store, "季度报表"), 1, "升级后应重建索引并回填附件名");
        assert_eq!(
            store.search_messages("acc-1", "季度报表", 10).unwrap().len(),
            1
        );
        // 标记必须在回填之后重新打上：重建前先清掉它，崩溃后下次启动才会重新回填
        assert_eq!(
            store.get_meta_string("messages_fts_built").unwrap().as_deref(),
            Some("1"),
            "重建成功后应重新打上已建标记"
        );
    }

    #[test]
    fn search_uses_fts_for_long_queries_and_like_for_short_ones() {
        let store = store();
        seed_account(&store);
        store
            .save_messages(
                "acc-1",
                "INBOX",
                &[
                    sample_message("m-1", 1, "项目进度汇报", 1),
                    sample_message("m-2", 2, "季度总结", 2),
                ],
            )
            .unwrap();

        // 三字子串走 trigram 索引
        assert_eq!(store.search_messages("acc-1", "进度汇", 10).unwrap().len(), 1);
        // 两字、一字在 trigram 里没有词元，必须回落 LIKE 才搜得到
        assert_eq!(store.search_messages("acc-1", "进度", 10).unwrap().len(), 1);
        assert_eq!(store.search_messages("acc-1", "汇", 10).unwrap().len(), 1);
        assert!(store.search_messages("acc-1", "不相关", 10).unwrap().is_empty());
    }

    #[test]
    fn search_treats_fts_operators_as_literal_text() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "发布 2024-01 版本", 1)])
            .unwrap();

        // 裸查询串里 `-` 是 NOT 语法，包成短语后按字面量子串匹配
        let hits = store.search_messages("acc-1", "2024-01", 10).unwrap();
        assert_eq!(hits.len(), 1);

        // 输入里的双引号不能把查询串截断成另一条语句
        assert!(store
            .search_messages("acc-1", "2024\" OR \"01", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn ensure_message_index_backfills_once_after_upgrade() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "历史邮件", 1)])
            .unwrap();

        // 模拟「虚拟表刚建出来、索引还是空的」升级场景
        store
            .conn
            .execute("INSERT INTO messages_fts (messages_fts) VALUES ('delete-all')", [])
            .unwrap();
        store
            .conn
            .execute("DELETE FROM app_meta WHERE key = 'messages_fts_built'", [])
            .unwrap();
        assert_eq!(fts_hits(&store, "历史邮"), 0, "清空索引后应搜不到");

        store.ensure_message_index().unwrap();
        assert_eq!(fts_hits(&store, "历史邮"), 1, "回填后应能搜到");

        // 已标记过就不再重复回填：再次清空索引，调用后仍为空
        store
            .conn
            .execute("INSERT INTO messages_fts (messages_fts) VALUES ('delete-all')", [])
            .unwrap();
        store.ensure_message_index().unwrap();
        assert_eq!(fts_hits(&store, "历史邮"), 0, "已建过索引时不应无条件重建");
    }

    #[test]
    fn search_matches_sender_and_is_case_insensitive_for_ascii() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "Hello", 1)])
            .unwrap();
        // SQLite 的 LIKE 默认不区分 ASCII 大小写
        assert_eq!(
            store
                .search_messages("acc-1", "zhangsan", 50)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store.search_messages("acc-1", "hello", 50).unwrap().len(),
            1
        );
        assert_eq!(
            store.search_messages("acc-1", "不存在", 50).unwrap().len(),
            0
        );
    }

    #[test]
    fn thread_groups_subject_variants() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        let messages = vec![
            sample_message("m-1", 1, "项目周报", 1),
            sample_message("m-2", 2, "Re: 项目周报", 2),
            sample_message("m-3", 3, "RE: Re: Fwd: 项目周报", 3),
            sample_message("m-4", 4, "另一个话题", 4),
        ];
        store.save_messages("acc-1", "INBOX", &messages).unwrap();

        let thread = store.get_thread_messages("acc-1", "Re: 项目周报").unwrap();
        assert_eq!(thread.len(), 3, "三种写法应归入同一线程");
        // 按时间升序
        assert_eq!(
            thread.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["m-1", "m-2", "m-3"]
        );
    }

    #[test]
    fn thread_excludes_drafts_trash_and_junk() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        seed_folder(&store, "Drafts", Some(SpecialUse::Drafts));
        seed_folder(&store, "Trash", Some(SpecialUse::Trash));
        seed_folder(&store, "Junk", Some(SpecialUse::Junk));
        seed_folder(&store, "Sent", Some(SpecialUse::Sent));

        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-inbox", 1, "话题", 1)])
            .unwrap();
        store
            .save_messages("acc-1", "Sent", &[sample_message("m-sent", 2, "Re: 话题", 2)])
            .unwrap();
        store
            .save_messages("acc-1", "Drafts", &[sample_message("m-draft", 3, "话题", 3)])
            .unwrap();
        store
            .save_messages("acc-1", "Trash", &[sample_message("m-trash", 4, "Re: 话题", 4)])
            .unwrap();
        store
            .save_messages("acc-1", "Junk", &[sample_message("m-junk", 5, "话题", 5)])
            .unwrap();

        let thread = store.get_thread_messages("acc-1", "话题").unwrap();
        let ids: Vec<&str> = thread.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["m-inbox", "m-sent"],
            "收件箱与已发送保留，草稿/废纸篓/垃圾邮件必须排除"
        );
    }

    #[test]
    fn unread_count_tracks_read_state_and_folder_row() {
        let store = store();
        seed_account(&store);
        store
            .save_folders(
                "acc-1",
                &[MailFolder {
                    name: "INBOX".to_string(),
                    display_name: "收件箱".to_string(),
                    delimiter: "/".to_string(),
                    attributes: Vec::new(),
                    unread_count: 0,
                    total_count: 0,
                    special_use: Some(SpecialUse::Inbox),
                    subscribed: true,
                }],
            )
            .unwrap();

        let messages = vec![
            sample_message("m-1", 1, "未读一", 1),
            sample_message("m-2", 2, "未读二", 2),
        ];
        store.save_messages("acc-1", "INBOX", &messages).unwrap();
        assert_eq!(store.get_unread_count("acc-1", "INBOX").unwrap(), 2);
        assert_eq!(
            store.update_folder_unread_count("acc-1", "INBOX").unwrap(),
            2
        );

        let folders = store.list_folders("acc-1").unwrap();
        assert_eq!(folders[0].unread_count, 2);
        assert_eq!(folders[0].special_use, Some(SpecialUse::Inbox));

        store.toggle_message_read("m-1", true).unwrap();
        assert_eq!(
            store.update_folder_unread_count("acc-1", "INBOX").unwrap(),
            1
        );
        assert_eq!(store.list_folders("acc-1").unwrap()[0].unread_count, 1);
    }

    #[test]
    fn refresh_folder_unread_counts_updates_all_folders_at_once() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        seed_folder(&store, "Sent", Some(SpecialUse::Sent));
        seed_folder(&store, "Junk", Some(SpecialUse::Junk));

        store
            .save_messages(
                "acc-1",
                "INBOX",
                &[
                    sample_message("m-1", 1, "未读一", 1),
                    sample_message("m-2", 2, "未读二", 2),
                ],
            )
            .unwrap();
        store
            .save_messages("acc-1", "Sent", &[sample_message("m-3", 3, "已发送", 3)])
            .unwrap();

        let counts = store.refresh_folder_unread_counts("acc-1").unwrap();
        let lookup = |name: &str| {
            counts
                .iter()
                .find(|(folder, _)| folder == name)
                .map(|(_, count)| *count)
                .unwrap_or(999)
        };
        assert_eq!(lookup("INBOX"), 2);
        assert_eq!(lookup("Sent"), 1);
        assert_eq!(lookup("Junk"), 0, "没有邮件的文件夹未读必须是 0");

        store.toggle_message_read("m-1", true).unwrap();
        let counts = store.refresh_folder_unread_counts("acc-1").unwrap();
        assert_eq!(
            counts.iter().find(|(f, _)| f == "INBOX").unwrap().1,
            1
        );
        // folders 表本身也要被更新，否则前端 list_folders 拿到的是旧值
        let folders = store.list_folders("acc-1").unwrap();
        assert_eq!(
            folders.iter().find(|f| f.name == "INBOX").unwrap().unread_count,
            1
        );
    }

    #[test]
    fn widget_summary_counts_only_inbox_unread_and_sorts_by_date() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        seed_folder(&store, "Drafts", Some(SpecialUse::Drafts));

        let mut read = sample_message("m-read", 3, "已读邮件", 3);
        read.is_read = true;
        store
            .save_messages(
                "acc-1",
                "INBOX",
                &[
                    sample_message("m-1", 1, "未读一", 1),
                    sample_message("m-2", 2, "未读二", 2),
                    read,
                ],
            )
            .unwrap();
        // 草稿恒为未读，若计入会让角标一直挂着
        store
            .save_messages("acc-1", "Drafts", &[sample_message("m-4", 0, "草稿", 4)])
            .unwrap();

        let summary = store.widget_summary(5).unwrap();
        assert_eq!(summary.unread_total, 2, "只统计收件箱未读");
        assert_eq!(summary.messages.len(), 2);
        assert_eq!(summary.messages[0].id, "m-2", "按日期倒序，最近的在前");
        assert_eq!(summary.messages[1].id, "m-1");
    }

    #[test]
    fn widget_summary_limit_truncates_list_but_not_total() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        store
            .save_messages(
                "acc-1",
                "INBOX",
                &[
                    sample_message("m-1", 1, "未读一", 1),
                    sample_message("m-2", 2, "未读二", 2),
                    sample_message("m-3", 3, "未读三", 3),
                ],
            )
            .unwrap();

        let summary = store.widget_summary(1).unwrap();
        assert_eq!(summary.unread_total, 3, "总数不受列表条数限制");
        assert_eq!(summary.messages.len(), 1);
        assert_eq!(summary.messages[0].id, "m-3");
    }

    #[test]
    fn set_folder_unread_counts_overwrites_only_named_folders() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        seed_folder(&store, "Sent", Some(SpecialUse::Sent));

        store
            .set_folder_unread_counts(
                "acc-1",
                &[("INBOX".to_string(), 5), ("不存在".to_string(), 9)],
            )
            .unwrap();

        let folders = store.list_folders("acc-1").unwrap();
        assert_eq!(
            folders.iter().find(|f| f.name == "INBOX").unwrap().unread_count,
            5
        );
        // 未被点名的文件夹保持原值，服务器上不存在的名字不会凭空建出记录
        assert_eq!(
            folders.iter().find(|f| f.name == "Sent").unwrap().unread_count,
            0
        );
        assert_eq!(folders.len(), 2);
    }

    #[test]
    fn clear_folder_messages_keeps_local_drafts() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "Drafts", Some(SpecialUse::Drafts));
        store
            .save_messages(
                "acc-1",
                "Drafts",
                &[sample_message("m-server", 7, "服务器上的草稿", 1)],
            )
            .unwrap();
        let draft_id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "本地草稿",
                "[]",
                "[]",
                None,
                Some("正文"),
                None,
                None,
            )
            .unwrap();

        let removed = store.clear_folder_messages("acc-1", "Drafts").unwrap();

        assert_eq!(removed, 1, "只应清掉服务器上的那条邮件");
        assert!(store.get_message("m-server").unwrap().is_none());
        let drafts = store.list_messages("acc-1", "Drafts", 10, 0).unwrap();
        assert_eq!(drafts.len(), 1, "本地草稿必须保留");
        assert_eq!(drafts[0].id, draft_id);
        assert_eq!(drafts[0].uid, 0, "草稿是纯本地记录");
    }

    #[test]
    fn toggle_flag_and_delete_message() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "星标", 1)])
            .unwrap();

        store.toggle_message_flagged("m-1", true).unwrap();
        assert!(store.get_message("m-1").unwrap().unwrap().is_flagged);

        store.delete_message("m-1").unwrap();
        assert!(store.get_message("m-1").unwrap().is_none());
    }

    #[test]
    fn snooze_message_persists_until_and_clears_it() {
        let store = store();
        seed_account(&store);
        store
            .save_messages(
                "acc-1",
                "INBOX",
                &[
                    sample_message("m-1", 1, "稍后提醒", 1),
                    sample_message("m-2", 2, "不受影响", 1),
                ],
            )
            .unwrap();

        // 新邮件默认没有提醒时间，不能凭空出现一个非 None 值
        assert!(store
            .get_message("m-1")
            .unwrap()
            .unwrap()
            .snoozed_until
            .is_none());

        store
            .set_message_snoozed("m-1", Some("2026-12-11T09:00:00+00:00"))
            .unwrap();
        let snoozed = store.get_message("m-1").unwrap().unwrap().snoozed_until;
        assert!(snoozed.is_some());
        assert_eq!(
            snoozed.unwrap().to_rfc3339(),
            "2026-12-11T09:00:00+00:00",
            "提醒时间应按原样回读，不能被时区或格式改写"
        );
        // 只影响目标邮件，其余邮件保持未提醒
        assert!(store
            .get_message("m-2")
            .unwrap()
            .unwrap()
            .snoozed_until
            .is_none());

        store.set_message_snoozed("m-1", None).unwrap();
        assert!(store
            .get_message("m-1")
            .unwrap()
            .unwrap()
            .snoozed_until
            .is_none());
    }

    #[test]
    fn snooze_survives_duplicate_save_from_sync() {
        // 同步是 INSERT OR IGNORE，重复写入同一封邮件不应覆盖本地提醒时间，
        // 否则每次刷新收件箱都会把「稍后提醒」清空。
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "稍后提醒", 1)])
            .unwrap();
        store
            .set_message_snoozed("m-1", Some("2026-12-11T09:00:00+00:00"))
            .unwrap();

        let saved = store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "稍后提醒", 1)])
            .unwrap();
        assert_eq!(saved, 0, "重复邮件不应新增行");
        assert!(store
            .get_message("m-1")
            .unwrap()
            .unwrap()
            .snoozed_until
            .is_some());
    }

    #[test]
    fn move_message_updates_folder_and_counts() {
        let store = store();
        seed_account(&store);
        let folders = vec![
            MailFolder {
                name: "INBOX".to_string(),
                display_name: "收件箱".to_string(),
                delimiter: "/".to_string(),
                attributes: Vec::new(),
                unread_count: 0,
                total_count: 0,
                special_use: Some(SpecialUse::Inbox),
                subscribed: true,
            },
            MailFolder {
                name: "Archive".to_string(),
                display_name: "归档".to_string(),
                delimiter: "/".to_string(),
                attributes: Vec::new(),
                unread_count: 0,
                total_count: 0,
                special_use: Some(SpecialUse::Archive),
                subscribed: true,
            },
        ];
        store.save_folders("acc-1", &folders).unwrap();
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "待归档", 1)])
            .unwrap();
        store.update_folder_unread_count("acc-1", "INBOX").unwrap();

        store.move_message_to_folder("m-1", "Archive").unwrap();

        assert_eq!(
            store.list_messages("acc-1", "INBOX", 10, 0).unwrap().len(),
            0
        );
        assert_eq!(
            store
                .list_messages("acc-1", "Archive", 10, 0)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(store.get_message("m-1").unwrap().unwrap().folder, "Archive");
        assert_eq!(
            store.update_folder_unread_count("acc-1", "INBOX").unwrap(),
            0
        );
        assert_eq!(
            store
                .update_folder_unread_count("acc-1", "Archive")
                .unwrap(),
            1
        );
    }

    #[test]
    fn list_all_inbox_messages_only_returns_inbox_of_special_use() {
        let store = store();
        seed_account(&store);
        store
            .save_folders(
                "acc-1",
                &[MailFolder {
                    name: "INBOX".to_string(),
                    display_name: "收件箱".to_string(),
                    delimiter: "/".to_string(),
                    attributes: Vec::new(),
                    unread_count: 0,
                    total_count: 0,
                    special_use: Some(SpecialUse::Inbox),
                    subscribed: true,
                }],
            )
            .unwrap();
        let mut inbox_message = sample_message("m-1", 1, "收件", 1);
        inbox_message.folder = "INBOX".to_string();
        let mut other = sample_message("m-2", 2, "别的文件夹", 2);
        other.folder = "Archive".to_string();
        store
            .save_messages("acc-1", "INBOX", &[inbox_message])
            .unwrap();
        store.save_messages("acc-1", "Archive", &[other]).unwrap();

        let messages = store.list_all_inbox_messages("acc-1", 10).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, "m-1");
    }

    #[test]
    fn rules_roundtrip_preserves_enums() {
        let store = store();
        seed_account(&store);
        let rule = MailRule {
            id: "rule-1".to_string(),
            account_id: "acc-1".to_string(),
            conditions: vec![
                RuleCondition {
                    field: RuleField::From,
                    operator: RuleOperator::EndsWith,
                    value: "@example.com".to_string(),
                },
                RuleCondition {
                    field: RuleField::Subject,
                    operator: RuleOperator::Contains,
                    value: "账单".to_string(),
                },
            ],
            action: RuleAction::MoveTo,
            action_value: "Archive".to_string(),
            enabled: true,
        };
        store.save_rule(&rule).unwrap();

        let loaded = store.list_rules("acc-1").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].conditions.len(), 2);
        assert_eq!(loaded[0].conditions[0].field, RuleField::From);
        assert_eq!(loaded[0].conditions[0].operator, RuleOperator::EndsWith);
        assert_eq!(loaded[0].conditions[1].field, RuleField::Subject);
        assert_eq!(loaded[0].action, RuleAction::MoveTo);
        assert_eq!(loaded[0].action_value, "Archive");
    }

    #[test]
    fn legacy_single_condition_rows_fall_back_to_legacy_columns() {
        let store = store();
        seed_account(&store);
        // 模拟老库：conditions 列是空串，只有旧的三列
        store
            .conn
            .execute(
                "INSERT INTO rules (id, account_id, field, operator, value, action, action_value, enabled, conditions)
                 VALUES ('legacy', 'acc-1', 'from', 'equals', 'a@b.c', 'mark-read', '', 1, '')",
                [],
            )
            .unwrap();

        let loaded = store.list_rules("acc-1").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].conditions.len(), 1);
        assert_eq!(loaded[0].conditions[0].field, RuleField::From);
        assert_eq!(loaded[0].conditions[0].operator, RuleOperator::Equals);
        assert_eq!(loaded[0].conditions[0].value, "a@b.c");
        assert_eq!(loaded[0].action, RuleAction::MarkRead);
    }

    #[test]
    fn applicable_rules_skip_disabled_ones() {
        let store = store();
        seed_account(&store);
        for (id, enabled) in [("r-1", true), ("r-2", false)] {
            store
                .save_rule(&rule(
                    id,
                    RuleField::Subject,
                    RuleOperator::Contains,
                    "账单",
                    RuleAction::MarkRead,
                    enabled,
                ))
                .unwrap();
        }
        let applicable = store.get_applicable_rules("acc-1").unwrap();
        assert_eq!(applicable.len(), 1);
        assert_eq!(applicable[0].id, "r-1");
        assert_eq!(store.list_rules("acc-1").unwrap().len(), 2);
    }

    #[test]
    fn delete_rule_removes_only_target() {
        let store = store();
        seed_account(&store);
        for id in ["r-1", "r-2"] {
            store
                .save_rule(&rule(
                    id,
                    RuleField::Subject,
                    RuleOperator::Contains,
                    "x",
                    RuleAction::Delete,
                    true,
                ))
                .unwrap();
        }
        store.delete_rule("r-1").unwrap();
        let remaining = store.list_rules("acc-1").unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "r-2");
    }

    #[test]
    fn folder_mapping_roundtrip() {
        let store = store();
        seed_account(&store);
        let mapping = FolderMapping {
            sent: Some("Sent Messages".to_string()),
            drafts: Some("Drafts".to_string()),
            trash: None,
            junk: Some("Junk".to_string()),
        };
        store.save_folder_mapping("acc-1", &mapping).unwrap();
        let loaded = store.get_folder_mapping("acc-1").unwrap();
        assert_eq!(loaded.sent.as_deref(), Some("Sent Messages"));
        assert_eq!(loaded.trash, None);
        assert_eq!(loaded.junk.as_deref(), Some("Junk"));
    }

    #[test]
    fn template_roundtrip_and_overwrite_by_same_id() {
        let store = store();
        let template = MailTemplate {
            id: "t-1".to_string(),
            name: "  报价回复  ".to_string(),
            subject: "关于报价".to_string(),
            body_text: "感谢咨询".to_string(),
            body_html: String::new(),
        };
        store.save_template(&template).unwrap();

        let loaded = store.list_templates().unwrap();
        assert_eq!(loaded.len(), 1);
        // 名称首尾空白在落库前被去掉，否则列表里会出现看不见的空隙
        assert_eq!(loaded[0].name, "报价回复");
        assert_eq!(loaded[0].subject, "关于报价");
        assert_eq!(loaded[0].body_text, "感谢咨询");

        // 同一 id 再存必须覆盖而不是产生第二条
        store
            .save_template(&MailTemplate {
                id: "t-1".to_string(),
                name: "报价回复（新版）".to_string(),
                subject: "更新后的主题".to_string(),
                body_text: String::new(),
                body_html: "<p>富文本正文</p>".to_string(),
            })
            .unwrap();
        let loaded = store.list_templates().unwrap();
        assert_eq!(loaded.len(), 1, "同 id 保存不应新增记录");
        assert_eq!(loaded[0].name, "报价回复（新版）");
        assert_eq!(loaded[0].body_text, "", "覆盖后旧纯文本正文必须清空");
        assert_eq!(loaded[0].body_html, "<p>富文本正文</p>");
    }

    #[test]
    fn template_with_blank_name_is_rejected() {
        let store = store();
        let err = store
            .save_template(&MailTemplate {
                id: "t-blank".to_string(),
                name: "   ".to_string(),
                subject: "主题".to_string(),
                body_text: "正文".to_string(),
                body_html: String::new(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("模板名称不能为空"));
        assert!(store.list_templates().unwrap().is_empty());
    }

    #[test]
    fn delete_template_removes_only_target() {
        let store = store();
        for (id, name) in [("t-1", "甲"), ("t-2", "乙")] {
            store
                .save_template(&MailTemplate {
                    id: id.to_string(),
                    name: name.to_string(),
                    subject: String::new(),
                    body_text: String::new(),
                    body_html: String::new(),
                })
                .unwrap();
        }
        store.delete_template("t-1").unwrap();
        let remaining = store.list_templates().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "t-2");
    }

    #[test]
    fn label_roundtrip_and_assign_shows_on_message() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "带标签的邮件", 1)])
            .unwrap();

        store
            .save_label(&MailLabel {
                id: "l-1".to_string(),
                name: "  重要客户  ".to_string(),
                color: " #ff0000 ".to_string(),
            })
            .unwrap();
        // 名称与颜色都在落库前 trim，否则列表里会出现看不见的空白差异
        let labels = store.list_labels().unwrap();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].name, "重要客户");
        assert_eq!(labels[0].color, "#ff0000");

        store.set_message_label("m-1", "l-1", true).unwrap();
        let message = store.get_message("m-1").unwrap().unwrap();
        assert_eq!(message.labels, vec!["l-1".to_string()], "列表查询要带上标签");

        // 标签筛选是跨账户独立查询，不依赖当前已加载的一页
        let by_label = store.list_messages_by_label("l-1", 10).unwrap();
        assert_eq!(by_label.len(), 1);
        assert_eq!(by_label[0].id, "m-1");

        // 重复绑定是幂等的，不会产生第二条关联
        store.set_message_label("m-1", "l-1", true).unwrap();
        assert_eq!(store.list_messages_by_label("l-1", 10).unwrap().len(), 1);

        store.set_message_label("m-1", "l-1", false).unwrap();
        assert!(store.get_message("m-1").unwrap().unwrap().labels.is_empty());
        assert!(store.list_messages_by_label("l-1", 10).unwrap().is_empty());
    }

    fn sample_virtual_folder(id: &str) -> VirtualFolder {
        VirtualFolder {
            id: id.to_string(),
            name: "重要未读".to_string(),
            account_id: None,
            inbox_only: false,
            unread_only: false,
            flagged_only: false,
            has_attachments_only: false,
            label_id: None,
            keyword: String::new(),
        }
    }

    #[test]
    fn virtual_folder_roundtrip_keeps_conditions() {
        let store = store();
        let mut folder = sample_virtual_folder("vf-1");
        folder.name = "  客户未读  ".to_string();
        folder.account_id = Some("acc-1".to_string());
        folder.inbox_only = true;
        folder.unread_only = true;
        folder.flagged_only = true;
        folder.has_attachments_only = true;
        folder.label_id = Some("l-1".to_string());
        folder.keyword = "  发票  ".to_string();
        store.save_virtual_folder(&folder).unwrap();

        let loaded = store.list_virtual_folders().unwrap();
        assert_eq!(loaded.len(), 1);
        // 名称与关键词落库前 trim：否则侧边栏显示与关键词匹配都会带上看不见的空白
        assert_eq!(loaded[0].name, "客户未读");
        assert_eq!(loaded[0].keyword, "发票");
        assert_eq!(loaded[0].account_id.as_deref(), Some("acc-1"));
        assert!(loaded[0].inbox_only);
        assert!(loaded[0].has_attachments_only);

        // 同一 ID 再存一次是覆盖而不是插入第二条
        let mut same = loaded[0].clone();
        same.unread_only = false;
        store.save_virtual_folder(&same).unwrap();
        let reloaded = store.list_virtual_folders().unwrap();
        assert_eq!(reloaded.len(), 1);
        assert!(!reloaded[0].unread_only);

        store.delete_virtual_folder("vf-1").unwrap();
        assert!(store.list_virtual_folders().unwrap().is_empty());
        // 视图被删后再查它的邮件不应报错，返回空列表让前端渲染空态
        assert!(store
            .list_messages_by_virtual_folder("vf-1", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn virtual_folder_without_conditions_lists_every_message() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        seed_folder(&store, "Sent", Some(SpecialUse::Sent));
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "收件箱邮件", 1)])
            .unwrap();
        store
            .save_messages("acc-1", "Sent", &[sample_message("m-2", 2, "已发送邮件", 2)])
            .unwrap();
        store
            .save_virtual_folder(&sample_virtual_folder("vf-all"))
            .unwrap();

        // 条件全空 = 全部邮件，跨文件夹；不是空列表
        let messages = store
            .list_messages_by_virtual_folder("vf-all", 10)
            .unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, "m-2", "按日期倒序");
    }

    #[test]
    fn virtual_folder_combines_conditions_and_escapes_keyword() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        seed_folder(&store, "Sent", Some(SpecialUse::Sent));
        store
            .save_label(&MailLabel {
                id: "l-1".to_string(),
                name: "客户".to_string(),
                color: String::new(),
            })
            .unwrap();

        let mut unread_with_attachment = sample_message("m-1", 1, "进度 100% 完成", 1);
        unread_with_attachment.has_attachments = true;
        let mut read_message = sample_message("m-2", 2, "进度 100% 完成", 2);
        read_message.is_read = true;
        let mut sent_message = sample_message("m-3", 3, "已发送", 3);
        sent_message.folder = "Sent".to_string();
        store
            .save_messages("acc-1", "INBOX", &[unread_with_attachment, read_message])
            .unwrap();
        store.save_messages("acc-1", "Sent", &[sent_message]).unwrap();
        store.set_message_label("m-2", "l-1", true).unwrap();

        let mut inbox_unread = sample_virtual_folder("vf-1");
        inbox_unread.inbox_only = true;
        inbox_unread.unread_only = true;
        store.save_virtual_folder(&inbox_unread).unwrap();
        let messages = store.list_messages_by_virtual_folder("vf-1", 10).unwrap();
        // 只看收件箱 + 只看未读：已发送与已读都被排除
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, "m-1");

        let mut attachment_only = sample_virtual_folder("vf-2");
        attachment_only.has_attachments_only = true;
        store.save_virtual_folder(&attachment_only).unwrap();
        let messages = store.list_messages_by_virtual_folder("vf-2", 10).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, "m-1");

        let mut by_label = sample_virtual_folder("vf-3");
        by_label.label_id = Some("l-1".to_string());
        store.save_virtual_folder(&by_label).unwrap();
        let messages = store.list_messages_by_virtual_folder("vf-3", 10).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, "m-2");

        let mut by_keyword = sample_virtual_folder("vf-4");
        by_keyword.keyword = "100%".to_string();
        store.save_virtual_folder(&by_keyword).unwrap();
        let messages = store.list_messages_by_virtual_folder("vf-4", 10).unwrap();
        // `%` 必须被转义成字面量：否则 "100%" 会退化成通配符，连 "已发送" 也命中
        assert_eq!(messages.len(), 2);
        assert!(messages.iter().all(|message| message.id != "m-3"));

        let mut other_account = sample_virtual_folder("vf-5");
        other_account.account_id = Some("acc-missing".to_string());
        store.save_virtual_folder(&other_account).unwrap();
        assert!(store
            .list_messages_by_virtual_folder("vf-5", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn delete_label_detaches_virtual_folder_instead_of_removing_it() {
        let store = store();
        let mut folder = sample_virtual_folder("vf-1");
        folder.label_id = Some("l-1".to_string());
        store.save_virtual_folder(&folder).unwrap();
        store
            .save_label(&MailLabel {
                id: "l-1".to_string(),
                name: "客户".to_string(),
                color: String::new(),
            })
            .unwrap();

        store.delete_label("l-1").unwrap();
        // 视图是用户自己搭的，删标签只让这一条条件失效，不该把整个视图删掉
        let folders = store.list_virtual_folders().unwrap();
        assert_eq!(folders.len(), 1);
        assert!(folders[0].label_id.is_none());
    }

    #[test]
    fn label_with_blank_name_is_rejected() {
        let store = store();
        let err = store
            .save_label(&MailLabel {
                id: "l-blank".to_string(),
                name: "   ".to_string(),
                color: String::new(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("标签名称不能为空"));
        assert!(store.list_labels().unwrap().is_empty());
    }

    #[test]
    fn remote_image_sender_roundtrip_and_overwrites_policy() {
        let store = store();
        // 地址大小写与空白都要归一化：邮件头里同一个发件人可能写成不同大小写，
        // 不归一化就会存成两条记忆，其中一条永远不生效
        store
            .set_remote_image_sender("  Tracker@Example.COM ", RemoteImagePolicy::Allow)
            .unwrap();
        let senders = store.list_remote_image_senders().unwrap();
        assert_eq!(senders.len(), 1);
        assert_eq!(senders[0].address, "tracker@example.com");
        assert_eq!(senders[0].policy, RemoteImagePolicy::Allow);

        // 同一地址再写一次是覆盖而不是插入第二条
        store
            .set_remote_image_sender("tracker@example.com", RemoteImagePolicy::Block)
            .unwrap();
        let senders = store.list_remote_image_senders().unwrap();
        assert_eq!(senders.len(), 1);
        assert_eq!(senders[0].policy, RemoteImagePolicy::Block);

        // 删除记忆 = 回到「跟随全局」，不影响其他发件人
        store
            .set_remote_image_sender("friend@example.com", RemoteImagePolicy::Allow)
            .unwrap();
        store.clear_remote_image_sender("TRACKER@example.com").unwrap();
        let senders = store.list_remote_image_senders().unwrap();
        assert_eq!(senders.len(), 1);
        assert_eq!(senders[0].address, "friend@example.com");
    }

    #[test]
    fn remote_image_sender_rejects_blank_address() {
        let store = store();
        let err = store
            .set_remote_image_sender("   ", RemoteImagePolicy::Allow)
            .unwrap_err();
        assert!(err.to_string().contains("发件人地址不能为空"));
        assert!(store.list_remote_image_senders().unwrap().is_empty());
    }

    #[test]
    fn remote_image_sender_skips_unknown_policy_rows() {
        let store = store();
        // 脏数据（未知策略值）跳过该行而不是整表报错，该发件人退回跟随全局
        store
            .conn
            .execute(
                "INSERT INTO remote_image_senders (address, policy) VALUES ('bad@example.com', 'weird')",
                [],
            )
            .unwrap();
        store
            .set_remote_image_sender("ok@example.com", RemoteImagePolicy::Block)
            .unwrap();
        let senders = store.list_remote_image_senders().unwrap();
        assert_eq!(senders.len(), 1);
        assert_eq!(senders[0].address, "ok@example.com");
    }

    #[test]
    fn set_message_label_ignores_unknown_ids() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "邮件", 1)])
            .unwrap();
        store
            .save_label(&MailLabel {
                id: "l-1".to_string(),
                name: "标签".to_string(),
                color: String::new(),
            })
            .unwrap();

        // 邮件或标签任一不存在时不写关联，避免前端传错 ID 留下孤儿数据
        store.set_message_label("m-missing", "l-1", true).unwrap();
        store.set_message_label("m-1", "l-missing", true).unwrap();
        assert!(store.list_messages_by_label("l-1", 10).unwrap().is_empty());
        assert!(store.get_message("m-1").unwrap().unwrap().labels.is_empty());
    }

    #[test]
    fn delete_label_clears_its_associations() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "邮件", 1)])
            .unwrap();
        store
            .save_label(&MailLabel {
                id: "l-1".to_string(),
                name: "标签".to_string(),
                color: String::new(),
            })
            .unwrap();
        store.set_message_label("m-1", "l-1", true).unwrap();

        store.delete_label("l-1").unwrap();
        assert!(store.list_labels().unwrap().is_empty());
        assert!(
            store.get_message("m-1").unwrap().unwrap().labels.is_empty(),
            "删标签必须连带清掉邮件上的关联"
        );
        // 邮件本身不受影响
        assert!(store.get_message("m-1").unwrap().is_some());
    }

    #[test]
    fn deleting_messages_clears_their_label_links() {
        let store = store();
        seed_account(&store);
        seed_folder(&store, "INBOX", Some(SpecialUse::Inbox));
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "邮件", 1)])
            .unwrap();
        store
            .save_label(&MailLabel {
                id: "l-1".to_string(),
                name: "标签".to_string(),
                color: String::new(),
            })
            .unwrap();
        store.set_message_label("m-1", "l-1", true).unwrap();

        store.delete_message("m-1").unwrap();
        // 关联表没有外键级联，删邮件时必须显式清理，否则标签下会残留指向空邮件的记录
        assert!(store.list_messages_by_label("l-1", 10).unwrap().is_empty());
        assert_eq!(store.list_labels().unwrap().len(), 1, "标签本身保留");
    }

    fn sample_task(id: &str, title: &str, due_at: Option<DateTime<Utc>>) -> MailTask {
        MailTask {
            id: id.to_string(),
            title: title.to_string(),
            note: String::new(),
            due_at,
            completed: false,
            message_id: None,
            message_subject: String::new(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn task_roundtrip_trims_title_and_keeps_message_link() {
        let store = store();
        let mut task = sample_task("task-1", "  回复报价单  ", None);
        task.note = "  附上最新价目表  ".to_string();
        task.message_id = Some("m-1".to_string());
        task.message_subject = "关于报价".to_string();
        store.save_task(&task).unwrap();

        let loaded = store.list_tasks().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "回复报价单", "标题首尾空白必须去掉");
        assert_eq!(loaded[0].note, "附上最新价目表");
        assert_eq!(loaded[0].message_id.as_deref(), Some("m-1"));
        assert_eq!(loaded[0].message_subject, "关于报价");
        assert!(loaded[0].due_at.is_none());
        assert!(!loaded[0].completed);
    }

    #[test]
    fn task_with_blank_title_is_rejected() {
        let store = store();
        let err = store
            .save_task(&sample_task("task-blank", "   ", None))
            .unwrap_err();
        assert!(err.to_string().contains("待办标题不能为空"));
        assert!(store.list_tasks().unwrap().is_empty());
    }

    #[test]
    fn task_list_orders_unfinished_first_then_by_due() {
        let store = store();
        let base = Utc::now();
        // 三种典型形态：已完成、未完成无期限、未完成有期限（早/晚）
        store
            .save_task(&MailTask {
                completed: true,
                ..sample_task("t-done", "已完成的任务", None)
            })
            .unwrap();
        store
            .save_task(&sample_task("t-nodue", "不限期任务", None))
            .unwrap();
        store
            .save_task(&sample_task(
                "t-late",
                "晚到期任务",
                Some(base + chrono::Duration::days(3)),
            ))
            .unwrap();
        store
            .save_task(&sample_task(
                "t-early",
                "早到期任务",
                Some(base + chrono::Duration::days(1)),
            ))
            .unwrap();

        let order: Vec<String> = store
            .list_tasks()
            .unwrap()
            .into_iter()
            .map(|task| task.id)
            .collect();
        assert_eq!(
            order,
            vec!["t-early", "t-late", "t-nodue", "t-done"],
            "未完成在前、有到期时间在前、到期升序，不限期与已完成排最后"
        );
    }

    #[test]
    fn task_overwrite_keeps_created_at_and_toggle_updates_one_row() {
        let store = store();
        let created = Utc::now() - chrono::Duration::days(10);
        let mut task = sample_task("task-1", "原始标题", None);
        task.created_at = created;
        store.save_task(&task).unwrap();

        // 覆盖时即使前端传了新的 created_at，也必须保留库里的原值，否则编辑会把任务挪到列表末尾
        let mut edited = sample_task("task-1", "改过的标题", None);
        edited.created_at = Utc::now();
        store.save_task(&edited).unwrap();
        let loaded = store.list_tasks().unwrap();
        assert_eq!(loaded.len(), 1, "同 id 保存不应新增记录");
        assert_eq!(loaded[0].title, "改过的标题");
        assert_eq!(
            loaded[0].created_at.timestamp(),
            created.timestamp(),
            "覆盖保存必须保留原有创建时间"
        );

        store.set_task_completed("task-1", true).unwrap();
        assert!(store.list_tasks().unwrap()[0].completed);

        store.delete_task("task-1").unwrap();
        assert!(store.list_tasks().unwrap().is_empty());
    }

    #[test]
    fn task_blank_message_id_is_stored_as_none() {
        let store = store();
        let mut task = sample_task("task-1", "独立任务", None);
        task.message_id = Some("   ".to_string());
        store.save_task(&task).unwrap();
        // 空白 ID 会变成指向不存在邮件的悬空引用，必须在落库前归一成 None
        assert!(store.list_tasks().unwrap()[0].message_id.is_none());
    }

    fn sample_event(id: &str, start_at: DateTime<Utc>, reminder_minutes: Option<i64>) -> CalendarEvent {
        CalendarEvent {
            id: id.to_string(),
            title: "团队周会".to_string(),
            description: String::new(),
            location: String::new(),
            start_at,
            end_at: start_at + chrono::Duration::hours(1),
            all_day: false,
            uid: format!("{}@swallowmail", id),
            rrule: String::new(),
            reminder_minutes,
            source: "local".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn calendar_event_roundtrip_keeps_fields_and_orders_by_start() {
        let store = store();
        let later = Utc.with_ymd_and_hms(2026, 12, 14, 10, 0, 0).unwrap();
        let earlier = Utc.with_ymd_and_hms(2026, 12, 14, 8, 0, 0).unwrap();
        let mut late_event = sample_event("evt-late", later, None);
        late_event.description = "  议程  ".to_string();
        late_event.location = "  3F  ".to_string();
        late_event.all_day = true;
        late_event.rrule = "FREQ=WEEKLY".to_string();
        store.save_calendar_event(&late_event).unwrap();
        store
            .save_calendar_event(&sample_event("evt-early", earlier, None))
            .unwrap();

        let loaded = store.list_calendar_events().unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, "evt-early", "列表必须按开始时间升序");
        assert_eq!(loaded[1].id, "evt-late");
        assert_eq!(loaded[1].description, "议程");
        assert_eq!(loaded[1].location, "3F");
        assert!(loaded[1].all_day);
        assert_eq!(loaded[1].rrule, "FREQ=WEEKLY");
        assert_eq!(loaded[1].start_at, later);
    }

    #[test]
    fn calendar_event_blank_title_is_rejected() {
        let store = store();
        let mut event = sample_event("evt-1", Utc::now(), None);
        event.title = "   ".to_string();
        // 空标题会在议程列表里留下点不中的空行
        assert!(store.save_calendar_event(&event).is_err());
    }

    #[test]
    fn calendar_reminder_fires_once_then_snooze_fires_again() {
        let store = store();
        let start = Utc::now() + chrono::Duration::minutes(10);
        store
            .save_calendar_event(&sample_event("evt-1", start, Some(15)))
            .unwrap();

        // 提醒时刻已过（开始前 15 分钟），第一轮必须命中
        let now = Utc::now();
        let due = store.list_due_calendar_reminders(now).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].event_id, "evt-1");
        assert_eq!(due[0].title, "团队周会");

        store.mark_calendar_reminder_notified("evt-1", now).unwrap();
        assert!(
            store.list_due_calendar_reminders(now).unwrap().is_empty(),
            "标记已提醒后不能再命中，否则每次轮询都会重复弹窗"
        );

        // 稍后 5 分钟：触发时刻被推到未来，当下不应命中
        store.snooze_calendar_reminder("evt-1", 5, now).unwrap();
        assert!(store.list_due_calendar_reminders(now).unwrap().is_empty());
        // 推到之后再查必须重新命中
        let later = now + chrono::Duration::minutes(6);
        let due = store.list_due_calendar_reminders(later).unwrap();
        assert_eq!(due.len(), 1, "稍后提醒到点后必须再次命中");
    }

    #[test]
    fn calendar_reminder_resets_only_when_start_time_changes() {
        let store = store();
        let start = Utc::now() + chrono::Duration::minutes(10);
        let mut event = sample_event("evt-1", start, Some(15));
        store.save_calendar_event(&event).unwrap();
        let now = Utc::now();
        store.mark_calendar_reminder_notified("evt-1", now).unwrap();

        // 时间没动，只改标题：已提醒状态必须保留，否则每次编辑都会重弹
        event.title = "改过标题".to_string();
        event.updated_at = Utc::now();
        store.save_calendar_event(&event).unwrap();
        assert!(store.list_due_calendar_reminders(now).unwrap().is_empty());

        // 时间改了：排期跟着走，状态清空，新时刻能正常提醒
        event.start_at = start + chrono::Duration::hours(2);
        event.end_at = event.start_at + chrono::Duration::hours(1);
        store.save_calendar_event(&event).unwrap();
        let later = event.start_at - chrono::Duration::minutes(15);
        let due = store.list_due_calendar_reminders(later).unwrap();
        assert_eq!(due.len(), 1);
        // 库里时间按秒截断，按秒比较即可确认排期跟着新开始时间走
        assert_eq!(due[0].fire_at.timestamp(), later.timestamp());
    }

    #[test]
    fn calendar_reminder_removed_when_reminder_cleared_or_event_deleted() {
        let store = store();
        let start = Utc::now() + chrono::Duration::minutes(10);
        let mut event = sample_event("evt-1", start, Some(15));
        store.save_calendar_event(&event).unwrap();
        let now = Utc::now() + chrono::Duration::minutes(1);
        assert_eq!(store.list_due_calendar_reminders(now).unwrap().len(), 1);

        // 关掉提醒：排期必须一起删掉，否则还会弹一次已经取消的提醒
        event.reminder_minutes = None;
        store.save_calendar_event(&event).unwrap();
        assert!(store.list_due_calendar_reminders(now).unwrap().is_empty());

        event.reminder_minutes = Some(15);
        store.save_calendar_event(&event).unwrap();
        assert_eq!(store.list_due_calendar_reminders(now).unwrap().len(), 1);
        // 删事件必须连带删排期，避免提醒指向不存在的事件
        store.delete_calendar_event("evt-1").unwrap();
        assert!(store.list_due_calendar_reminders(now).unwrap().is_empty());
        assert!(store.list_calendar_events().unwrap().is_empty());
    }

    #[test]
    fn calendar_find_by_uid_is_used_for_import_dedup() {
        let store = store();
        let start = Utc.with_ymd_and_hms(2026, 12, 14, 2, 0, 0).unwrap();
        store
            .save_calendar_event(&sample_event("evt-1", start, None))
            .unwrap();

        let found = store.find_calendar_event_by_uid("evt-1@swallowmail").unwrap();
        assert_eq!(found.map(|event| event.id), Some("evt-1".to_string()));
        assert!(
            store.find_calendar_event_by_uid("missing@x").unwrap().is_none(),
            "不存在的 UID 必须返回 None，导入时据此判定为新建"
        );
    }

    fn sample_scheduled(id: &str, scheduled_at: DateTime<Utc>) -> ScheduledMailRecord {
        ScheduledMailRecord {
            mail: ScheduledMail {
                id: id.to_string(),
                account_id: "acc-1".to_string(),
                from: MailAddress {
                    name: Some("我".to_string()),
                    address: "test@example.com".to_string(),
                },
                to: vec![MailAddress {
                    name: Some("张三".to_string()),
                    address: "zhangsan@example.com".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "定时主题".to_string(),
                body_text: "定时正文".to_string(),
                body_html: Some("<p>定时正文</p>".to_string()),
                attachments: Vec::new(),
                scheduled_at,
                created_at: Utc::now(),
                status: "pending".to_string(),
                last_error: String::new(),
            },
            attachments: Vec::new(),
        }
    }

    #[test]
    fn scheduled_mail_roundtrip_keeps_fields_and_attachment_body() {
        let store = store();
        seed_account(&store);
        let at = Utc.with_ymd_and_hms(2026, 3, 1, 9, 30, 0).unwrap();
        let mut record = sample_scheduled("s-1", at);
        record.attachments = vec![ScheduledAttachment {
            filename: "报价.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            size: 3,
            data_base64: "YWJj".to_string(),
        }];
        store.insert_scheduled_mail(&record).unwrap();

        let listed = store.list_scheduled_mails().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "s-1");
        assert_eq!(listed[0].from.address, "test@example.com");
        assert_eq!(listed[0].to[0].address, "zhangsan@example.com");
        assert_eq!(listed[0].subject, "定时主题");
        assert_eq!(listed[0].status, "pending");
        // 列表只带附件元数据，不带正文
        assert_eq!(listed[0].attachments.len(), 1);
        assert_eq!(listed[0].attachments[0].size, 3);

        // 调度线程要的是完整附件正文，必须能读回来
        let due = store.due_scheduled_mails().unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].attachments[0].data_base64, "YWJj");
    }

    #[test]
    fn due_scheduled_mails_only_returns_due_pending() {
        let store = store();
        seed_account(&store);
        let past = Utc::now() - chrono::Duration::minutes(1);
        let future = Utc::now() + chrono::Duration::hours(1);
        store
            .insert_scheduled_mail(&sample_scheduled("s-past", past))
            .unwrap();
        store
            .insert_scheduled_mail(&sample_scheduled("s-future", future))
            .unwrap();

        let due = store.due_scheduled_mails().unwrap();
        assert_eq!(due.len(), 1, "只应返回已到期任务");
        assert_eq!(due[0].mail.id, "s-past");

        // 失败的记录不再参与调度，避免反复重试同一封失败邮件
        store.mark_scheduled_failed("s-past", "SMTP 拒绝").unwrap();
        assert!(store.due_scheduled_mails().unwrap().is_empty());
        assert_eq!(store.list_scheduled_mails().unwrap().len(), 2, "失败记录仍保留");
    }

    #[test]
    fn sending_status_is_reset_to_pending_on_startup() {
        let store = store();
        seed_account(&store);
        let past = Utc::now() - chrono::Duration::minutes(1);
        store
            .insert_scheduled_mail(&sample_scheduled("s-1", past))
            .unwrap();
        store.mark_scheduled_sending("s-1").unwrap();
        assert!(
            store.due_scheduled_mails().unwrap().is_empty(),
            "发送中的任务不能被再次取出，否则会重复发送"
        );

        assert_eq!(store.reset_sending_scheduled_mails().unwrap(), 1);
        assert_eq!(store.due_scheduled_mails().unwrap().len(), 1);
    }

    #[test]
    fn delete_scheduled_mail_removes_only_target() {
        let store = store();
        seed_account(&store);
        let past = Utc::now() - chrono::Duration::minutes(1);
        for id in ["s-1", "s-2"] {
            store
                .insert_scheduled_mail(&sample_scheduled(id, past))
                .unwrap();
        }
        store.delete_scheduled_mail("s-1").unwrap();
        let remaining = store.list_scheduled_mails().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "s-2");
    }

    #[test]
    fn cancel_scheduled_mail_refuses_sending_task() {
        let store = store();
        seed_account(&store);
        let past = Utc::now() - chrono::Duration::minutes(1);
        store
            .insert_scheduled_mail(&sample_scheduled("s-1", past))
            .unwrap();
        store
            .insert_scheduled_mail(&sample_scheduled("s-2", past))
            .unwrap();

        store.cancel_scheduled_mail("s-1").unwrap();
        assert_eq!(store.list_scheduled_mails().unwrap().len(), 1);

        // 发送中的任务已交给调度线程，此时允许删除会让用户误以为已取消
        store.mark_scheduled_sending("s-2").unwrap();
        assert!(store.cancel_scheduled_mail("s-2").is_err());
        assert_eq!(store.list_scheduled_mails().unwrap().len(), 1);
    }

    #[test]
    fn duplicate_scheduled_id_is_rejected() {
        let store = store();
        seed_account(&store);
        let past = Utc::now() - chrono::Duration::minutes(1);
        let record = sample_scheduled("s-dup", past);
        store.insert_scheduled_mail(&record).unwrap();
        assert!(
            store.insert_scheduled_mail(&record).is_err(),
            "同一 id 重复安排必须报错，不能静默覆盖"
        );
    }

    #[test]
    fn get_account_returns_decrypted_password() {
        let store = store();
        seed_account(&store);
        let loaded = store.get_account("acc-1").unwrap().expect("账户应存在");
        assert_eq!(loaded.password, "超级机密 authCode");
        assert!(store.get_account("不存在").unwrap().is_none());
    }

    #[test]
    fn retry_only_applies_to_failed_task_and_schedules_immediately() {
        let store = store();
        seed_account(&store);
        let future = Utc::now() + chrono::Duration::hours(2);
        store
            .insert_scheduled_mail(&sample_scheduled("s-1", future))
            .unwrap();
        // 待发送任务不允许「重试」，否则会把定时时间提前到当前
        assert!(store.retry_scheduled_mail("s-1", Utc::now()).is_err());

        store.mark_scheduled_failed("s-1", "SMTP 拒绝").unwrap();
        store.retry_scheduled_mail("s-1", Utc::now()).unwrap();
        let listed = store.list_scheduled_mails().unwrap();
        assert_eq!(listed[0].status, "pending");
        assert_eq!(listed[0].last_error, "", "重试后必须清空旧错误");
        assert!(
            !store.due_scheduled_mails().unwrap().is_empty(),
            "重试后应立即可被调度"
        );
    }

    #[test]
    fn save_account_keeps_existing_folder_mapping() {
        let store = store();
        seed_account(&store);
        let mapping = FolderMapping {
            sent: Some("Sent".to_string()),
            ..Default::default()
        };
        store.save_folder_mapping("acc-1", &mapping).unwrap();

        let mut account = sample_account("acc-1");
        account.display_name = "改名后".to_string();
        store.save_account(&account).unwrap();

        assert_eq!(
            store.get_folder_mapping("acc-1").unwrap().sent.as_deref(),
            Some("Sent"),
            "重新保存账户不应清空文件夹映射"
        );
        assert_eq!(store.list_accounts().unwrap()[0].display_name, "改名后");
    }

    #[test]
    fn account_aliases_roundtrip_through_db() {
        let store = store();
        let mut account = sample_account("acc-1");
        account.aliases = vec!["alias1@example.com".to_string(), "alias2@example.com".to_string()];
        store.save_account(&account).unwrap();

        let loaded = store.list_accounts().unwrap();
        assert_eq!(
            loaded[0].aliases,
            vec!["alias1@example.com".to_string(), "alias2@example.com".to_string()],
            "发送别名必须原样存取，不能丢项或串项"
        );

        // 清空别名后重新保存，库里也应回到空列表而不是保留旧值
        account.aliases.clear();
        store.save_account(&account).unwrap();
        assert!(store.list_accounts().unwrap()[0].aliases.is_empty());
    }

    #[test]
    fn delete_account_removes_children() {
        let store = store();
        seed_account(&store);
        store
            .save_folders(
                "acc-1",
                &[MailFolder {
                    name: "INBOX".to_string(),
                    display_name: "收件箱".to_string(),
                    delimiter: "/".to_string(),
                    attributes: Vec::new(),
                    unread_count: 0,
                    total_count: 0,
                    special_use: Some(SpecialUse::Inbox),
                    subscribed: true,
                }],
            )
            .unwrap();
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "删我", 1)])
            .unwrap();
        store
            .save_rule(&rule(
                "r-1",
                RuleField::Subject,
                RuleOperator::Contains,
                "x",
                RuleAction::Delete,
                true,
            ))
            .unwrap();
        store
            .insert_scheduled_mail(&sample_scheduled(
                "s-1",
                Utc.with_ymd_and_hms(2026, 3, 1, 9, 30, 0).unwrap(),
            ))
            .unwrap();
        store
            .save_label(&MailLabel {
                id: "l-1".to_string(),
                name: "工作".to_string(),
                color: String::new(),
            })
            .unwrap();
        store.set_message_label("m-1", "l-1", true).unwrap();
        let mut scoped_view = sample_virtual_folder("vf-acc");
        scoped_view.account_id = Some("acc-1".to_string());
        store.save_virtual_folder(&scoped_view).unwrap();
        // 不限定账户的跨账户视图必须活下来
        store
            .save_virtual_folder(&sample_virtual_folder("vf-global"))
            .unwrap();

        store.delete_account("acc-1").unwrap();

        assert!(store.list_accounts().unwrap().is_empty());
        assert!(store.list_folders("acc-1").unwrap().is_empty());
        assert!(store
            .list_messages("acc-1", "INBOX", 10, 0)
            .unwrap()
            .is_empty());
        assert!(store.list_rules("acc-1").unwrap().is_empty());
        assert!(store.list_scheduled_mails().unwrap().is_empty());
        // 标签是全局数据不随账户删除，但该账户邮件上的关联必须一并清掉。
        // 这里直接数关联表行数：邮件已删后按标签查邮件本就为空，只有直查才能验证没有孤儿关联。
        assert_eq!(store.list_labels().unwrap().len(), 1);
        let orphan_links: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM message_labels WHERE label_id = 'l-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphan_links, 0, "账户删除必须清掉该账户邮件上的标签关联");
        // 限定被删账户的视图跟着删，跨账户视图保留
        let remaining_views = store.list_virtual_folders().unwrap();
        assert_eq!(remaining_views.len(), 1);
        assert_eq!(remaining_views[0].id, "vf-global");
    }

    #[test]
    fn save_draft_creates_drafts_entry_with_preview() {
        let store = store();
        seed_account(&store);
        let long_body = "草稿正文".repeat(100);
        let id = store
            .save_draft(
                "acc-1",
                "Drafts",
                "未完成",
                "me@example.com",
                "to@example.com",
                None,
                Some(&long_body),
                None,
                None,
            )
            .unwrap();

        let draft = store.get_message(&id).unwrap().expect("草稿应写入");
        assert_eq!(draft.folder, "Drafts");
        assert_eq!(draft.subject, "未完成");
        assert!(draft.is_read);
        assert!(draft.preview.chars().count() <= PREVIEW_MAX_CHARS + 1);
        assert!(draft.preview.ends_with('…'));
    }

    #[test]
    fn update_account_reencrypts_password() {
        let store = store();
        let mut account = seed_account(&store);
        account.password = "new-secret".to_string();
        store.update_account(&account).unwrap();

        let loaded = &store.list_accounts().unwrap()[0];
        assert_eq!(loaded.password, "new-secret");

        let raw: String = store
            .conn
            .query_row(
                "SELECT password FROM accounts WHERE id = 'acc-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(raw.starts_with(ENCRYPTED_PREFIX));
        assert!(!raw.contains("new-secret"));
    }

    #[test]
    fn legacy_account_type_values_are_still_parsed() {
        let store = store();
        seed_account(&store);
        store
            .conn
            .execute(
                "UPDATE accounts SET account_type = 'NetEase163' WHERE id = 'acc-1'",
                [],
            )
            .unwrap();
        assert_eq!(
            store.list_accounts().unwrap()[0].account_type,
            AccountType::NetEase163
        );

        store
            .conn
            .execute(
                "UPDATE accounts SET account_type = '163' WHERE id = 'acc-1'",
                [],
            )
            .unwrap();
        assert_eq!(
            store.list_accounts().unwrap()[0].account_type,
            AccountType::NetEase163
        );
    }

    #[test]
    fn exchange_account_type_roundtrips_through_db() {
        let store = store();
        seed_account(&store);
        let mut account = store.list_accounts().unwrap()[0].clone();
        account.account_type = AccountType::Exchange;
        store.save_account(&account).unwrap();
        assert_eq!(
            store.list_accounts().unwrap()[0].account_type,
            AccountType::Exchange
        );
    }

    #[test]
    fn list_contacts_aggregates_senders_and_recipients() {
        let store = store();
        seed_account(&store);
        let mut first = sample_message("m-1", 1, "第一封", 1);
        first.to = vec![MailAddress {
            name: Some("李四".to_string()),
            address: "lisi@example.com".to_string(),
        }];
        let mut second = sample_message("m-2", 2, "第二封", 2);
        second.to = vec![MailAddress {
            name: None,
            address: "LISI@example.com".to_string(),
        }];
        store
            .save_messages("acc-1", "INBOX", &[first, second])
            .unwrap();

        let contacts = store.list_contacts(Some("acc-1"), 10).unwrap();
        let lisi = contacts
            .iter()
            .find(|c| c.address.eq_ignore_ascii_case("lisi@example.com"))
            .expect("李四应被聚合出来");
        assert_eq!(
            lisi.count, 2,
            "同一地址大小写不同也要合并计数，实际: {:?}",
            contacts
        );
        assert_eq!(lisi.name.as_deref(), Some("李四"), "应保留首次出现的显示名");
        assert!(
            contacts[0].count >= lisi.count,
            "常用联系人应排在前列，实际: {:?}",
            contacts
        );
        assert_eq!(contacts.len(), 2, "只应包含发件人与收件人地址");
    }

    #[test]
    fn list_contacts_respects_account_scope_and_limit() {
        let store = store();
        seed_account(&store);
        store.save_account(&sample_account("acc-2")).unwrap();
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "账户一", 1)])
            .unwrap();
        let mut other = sample_message("m-2", 2, "账户二", 2);
        other.account_id = "acc-2".to_string();
        other.from = vec![MailAddress {
            name: Some("王五".to_string()),
            address: "wangwu@example.com".to_string(),
        }];
        store.save_messages("acc-2", "INBOX", &[other]).unwrap();

        let scoped = store.list_contacts(Some("acc-2"), 10).unwrap();
        assert!(
            scoped.iter().all(|c| c.address != "zhangsan@example.com"),
            "按账户过滤时不应混入其他账户的联系人: {:?}",
            scoped
        );

        let global = store.list_contacts(None, 1).unwrap();
        assert_eq!(global.len(), 1, "limit 应限制返回条数");
    }

    fn sample_carddav_config(account_id: &str) -> CardDavConfig {
        CardDavConfig {
            account_id: account_id.to_string(),
            base_url: "https://dav.example.com/addressbooks/user".to_string(),
            book_url: String::new(),
            username: "dav-user".to_string(),
            password: "地址簿口令".to_string(),
            enabled: true,
            last_sync: None,
        }
    }

    fn sample_carddav_contact(account_id: &str, href: &str, name: &str, address: &str) -> CardDavContact {
        CardDavContact {
            account_id: account_id.to_string(),
            href: href.to_string(),
            uid: format!("uid-{}", href),
            name: name.to_string(),
            address: address.to_string(),
            etag: "\"etag-1\"".to_string(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn save_carddav_config_encrypts_password() {
        let store = store();
        seed_account(&store);
        store
            .save_carddav_config(&sample_carddav_config("acc-1"))
            .unwrap();

        let loaded = store
            .get_carddav_config("acc-1")
            .unwrap()
            .expect("配置应能读回");
        assert_eq!(loaded.password, "地址簿口令");

        let raw: String = store
            .conn
            .query_row(
                "SELECT password FROM carddav_accounts WHERE account_id = 'acc-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            raw.starts_with(ENCRYPTED_PREFIX),
            "地址簿密码必须加密落库，实际: {}",
            raw
        );
        assert!(!raw.contains("地址簿口令"), "落库内容不能包含明文");
    }

    #[test]
    fn save_carddav_config_is_idempotent_upsert() {
        let store = store();
        seed_account(&store);
        let mut config = sample_carddav_config("acc-1");
        store.save_carddav_config(&config).unwrap();

        config.username = "new-user".to_string();
        config.password = "新口令".to_string();
        config.book_url = "https://dav.example.com/addressbooks/user/contacts/".to_string();
        store.save_carddav_config(&config).unwrap();

        let loaded = store.get_carddav_config("acc-1").unwrap().unwrap();
        assert_eq!(loaded.username, "new-user");
        assert_eq!(loaded.password, "新口令");
        assert_eq!(
            loaded.book_url,
            "https://dav.example.com/addressbooks/user/contacts/"
        );
        assert_eq!(
            store.list_carddav_configs().unwrap().len(),
            1,
            "重复保存只能有一行配置，否则每轮同步会建多条连接"
        );
    }

    #[test]
    fn replace_carddav_contacts_drops_removed_entries() {
        let store = store();
        seed_account(&store);
        store
            .replace_carddav_contacts(
                "acc-1",
                &[
                    sample_carddav_contact("acc-1", "/a.vcf", "甲", "a@example.com"),
                    sample_carddav_contact("acc-1", "/b.vcf", "乙", "b@example.com"),
                ],
            )
            .unwrap();
        assert_eq!(store.list_carddav_contacts(Some("acc-1")).unwrap().len(), 2);

        store
            .replace_carddav_contacts(
                "acc-1",
                &[sample_carddav_contact("acc-1", "/a.vcf", "甲改", "a@example.com")],
            )
            .unwrap();

        let contacts = store.list_carddav_contacts(Some("acc-1")).unwrap();
        assert_eq!(
            contacts.len(),
            1,
            "整份替换后，服务器上已删除的联系人必须一起消失: {:?}",
            contacts
        );
        assert_eq!(contacts[0].name, "甲改");
    }

    #[test]
    fn replace_carddav_contacts_keeps_local_only_contacts() {
        let store = store();
        seed_account(&store);
        store
            .upsert_carddav_contact(&sample_carddav_contact(
                "acc-1",
                "local:/uid-local.vcf",
                "本地联系人",
                "local@example.com",
            ))
            .unwrap();

        store
            .replace_carddav_contacts(
                "acc-1",
                &[sample_carddav_contact("acc-1", "/a.vcf", "甲", "a@example.com")],
            )
            .unwrap();

        let contacts = store.list_carddav_contacts(Some("acc-1")).unwrap();
        assert_eq!(
            contacts.len(),
            2,
            "整份替换只该清服务器来源的联系人，纯本地联系人不该跟着消失: {:?}",
            contacts
        );
        assert!(
            contacts
                .iter()
                .any(|contact| contact.address == "local@example.com"),
            "纯本地联系人被同步抹掉了"
        );
    }

    #[test]
    fn carddav_contacts_scope_by_account_and_survive_delete() {
        let store = store();
        seed_account(&store);
        store.save_account(&sample_account("acc-2")).unwrap();
        store
            .upsert_carddav_contact(&sample_carddav_contact("acc-1", "/a.vcf", "甲", "a@example.com"))
            .unwrap();
        store
            .upsert_carddav_contact(&sample_carddav_contact("acc-2", "/b.vcf", "乙", "b@example.com"))
            .unwrap();

        let scoped = store.list_carddav_contacts(Some("acc-1")).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].address, "a@example.com");

        let global = store.list_carddav_contacts(None).unwrap();
        assert_eq!(global.len(), 2, "跨账户时应取全部地址簿联系人");
        let mut addresses: Vec<&str> = global.iter().map(|c| c.address.as_str()).collect();
        addresses.sort_unstable();
        assert_eq!(
            addresses,
            vec!["a@example.com", "b@example.com"],
            "跨账户结果必须同时包含两个账户的联系人"
        );
    }

    #[test]
    fn delete_carddav_config_removes_cached_contacts() {
        let store = store();
        seed_account(&store);
        store
            .save_carddav_config(&sample_carddav_config("acc-1"))
            .unwrap();
        store
            .upsert_carddav_contact(&sample_carddav_contact("acc-1", "/a.vcf", "甲", "a@example.com"))
            .unwrap();

        store.delete_carddav_config("acc-1").unwrap();

        assert!(store.get_carddav_config("acc-1").unwrap().is_none());
        assert!(
            store.list_carddav_contacts(Some("acc-1")).unwrap().is_empty(),
            "解绑地址簿后必须清掉联系人缓存，否则补全会推荐已解绑的地址"
        );
    }

    #[test]
    fn set_carddav_book_url_and_last_sync_persist() {
        let store = store();
        seed_account(&store);
        store
            .save_carddav_config(&sample_carddav_config("acc-1"))
            .unwrap();

        store
            .set_carddav_book_url("acc-1", "https://dav.example.com/addressbooks/user/contacts/")
            .unwrap();
        let when = Utc.with_ymd_and_hms(2026, 3, 4, 5, 6, 7).unwrap();
        store.set_carddav_last_sync("acc-1", when).unwrap();

        let loaded = store.get_carddav_config("acc-1").unwrap().unwrap();
        assert_eq!(
            loaded.book_url,
            "https://dav.example.com/addressbooks/user/contacts/"
        );
        assert_eq!(loaded.last_sync, Some(when));
    }

    #[test]
    fn delete_carddav_contact_removes_single_entry() {
        let store = store();
        seed_account(&store);
        store
            .upsert_carddav_contact(&sample_carddav_contact("acc-1", "/a.vcf", "甲", "a@example.com"))
            .unwrap();
        store
            .upsert_carddav_contact(&sample_carddav_contact("acc-1", "/b.vcf", "乙", "b@example.com"))
            .unwrap();

        store.delete_carddav_contact("acc-1", "/a.vcf").unwrap();
        let contacts = store.list_carddav_contacts(Some("acc-1")).unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].href, "/b.vcf");
    }

    #[test]
    fn list_contacts_merges_address_book_entries_first() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "一封", 1)])
            .unwrap();
        store
            .upsert_carddav_contact(&sample_carddav_contact("acc-1", "/a.vcf", "赵六", "zhaoliu@example.com"))
            .unwrap();

        let contacts = store.list_contacts(Some("acc-1"), 10).unwrap();
        assert!(
            contacts.iter().any(|c| c.address == "zhaoliu@example.com"),
            "地址簿联系人必须并入补全结果，实际: {:?}",
            contacts
        );
        assert_eq!(
            contacts[0].address, "zhaoliu@example.com",
            "地址簿联系人应排在只通过一次信的人前面，实际: {:?}",
            contacts
        );
        assert_eq!(contacts[0].name.as_deref(), Some("赵六"));
    }

    #[test]
    fn list_contacts_prefers_address_book_name_on_conflict() {
        let store = store();
        seed_account(&store);
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "一封", 1)])
            .unwrap();
        store
            .upsert_carddav_contact(&sample_carddav_contact(
                "acc-1",
                "/z.vcf",
                "张三（地址簿）",
                "ZHANGSAN@example.com",
            ))
            .unwrap();

        let contacts = store.list_contacts(Some("acc-1"), 10).unwrap();
        let zhangsan = contacts
            .iter()
            .find(|c| c.address.eq_ignore_ascii_case("zhangsan@example.com"))
            .expect("地址簿与历史邮件的同一地址必须合并成一条");
        assert_eq!(
            zhangsan.name.as_deref(),
            Some("张三（地址簿）"),
            "地址簿是用户显式维护的数据，冲突时以它的名字为准"
        );
    }

    #[test]
    fn list_contacts_ignores_address_book_of_other_accounts_when_scoped() {
        let store = store();
        seed_account(&store);
        store.save_account(&sample_account("acc-2")).unwrap();
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "一封", 1)])
            .unwrap();
        store
            .upsert_carddav_contact(&sample_carddav_contact("acc-2", "/b.vcf", "乙", "b@example.com"))
            .unwrap();

        let scoped = store.list_contacts(Some("acc-1"), 10).unwrap();
        assert!(
            scoped.iter().all(|c| c.address != "b@example.com"),
            "按账户过滤时不应混入其他账户地址簿的人: {:?}",
            scoped
        );

        let global = store.list_contacts(None, 10).unwrap();
        assert!(
            global.iter().any(|c| c.address == "b@example.com"),
            "跨账户时应包含各账户地址簿的人: {:?}",
            global
        );
    }

    #[test]
    fn search_all_messages_hits_every_account() {
        let store = store();
        seed_account(&store);
        store.save_account(&sample_account("acc-2")).unwrap();
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-1", 1, "季度报表", 1)])
            .unwrap();
        let mut other = sample_message("m-2", 2, "季度报表", 2);
        other.account_id = "acc-2".to_string();
        store.save_messages("acc-2", "INBOX", &[other]).unwrap();
        store
            .save_messages("acc-1", "INBOX", &[sample_message("m-3", 3, "无关邮件", 3)])
            .unwrap();

        let hits = store.search_all_messages("报表", 100).unwrap();
        assert_eq!(hits.len(), 2, "两个账户的匹配邮件都要命中");
        assert_eq!(hits[0].account_id, "acc-2", "按日期倒序，较新的账户二在前");
        assert!(hits.iter().all(|m| m.subject.contains("报表")));
    }

    #[test]
    fn search_all_messages_escapes_like_wildcards_and_respects_limit() {
        let store = store();
        seed_account(&store);
        store
            .save_messages(
                "acc-1",
                "INBOX",
                &[
                    sample_message("m-1", 1, "进度 100%", 1),
                    sample_message("m-2", 2, "进度 1000", 2),
                    sample_message("m-3", 3, "进度 100", 3),
                ],
            )
            .unwrap();

        let hits = store.search_all_messages("100%", 100).unwrap();
        assert_eq!(hits.len(), 1, "百分号必须按字面量匹配");
        assert_eq!(hits[0].subject, "进度 100%");

        let limited = store.search_all_messages("进度", 2).unwrap();
        assert_eq!(limited.len(), 2, "limit 应限制返回条数");
    }
}