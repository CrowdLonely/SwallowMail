//! SQLite 持久层。
//!
//! 设计要点：
//! - **一次映射**：所有查询都用同一套列清单（[`MESSAGE_COLUMNS`]）和同一个行映射函数，
//!   避免旧实现里 6 段几乎相同、却各自带 bug 的解析代码；
//! - **批量写走事务**：同步一页邮件时逐条 `INSERT` 自动提交，每条一次 fsync；
//! - **密码加密**：AES-256-GCM + 每次随机 nonce，密文格式 `aes:<base64(nonce||ciphertext)>`；
//! - **密钥绑定本机**：随机密钥由 Windows DPAPI 保护后存进 `app_meta`，
//!   旧版编译期密钥写下的 `aes:` / `enc:` 数据在打开数据库时自动迁移。

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::mail::crypto::{self, CryptoError, PasswordCipher, ENCRYPTED_PREFIX, LEGACY_PREFIX};
use crate::mail::model::{
    AccountType, Attachment, AuthType, Contact, FolderMapping, MailAccount, MailAddress, MailLabel,
    MailFolder, MailMessage, MailRule, MailTemplate, RemoteImagePolicy, RemoteImageSender,
    RuleAction, RuleCondition, RuleField, RuleOperator, ScheduledAttachment, ScheduledMail,
    ScheduledMailRecord, SpecialUse, VirtualFolder,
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
                               has_attachments, preview, body_text, body_html, folder_name, attachments, account_id, bcc, snoozed_until";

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

fn message_from_row(row: &Row<'_>) -> rusqlite::Result<MailMessage> {
    let sender: String = row.get(3)?;
    let recipients: String = row.get(4)?;
    let date: Option<String> = row.get(5)?;
    let attachments: String = row.get(13)?;
    let bcc: String = row.get(15)?;
    let snoozed_until: Option<String> = row.get(16)?;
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
                FOREIGN KEY (account_id) REFERENCES accounts(id)
            );
            CREATE INDEX IF NOT EXISTS idx_messages_folder ON messages(account_id, folder_name);
            CREATE INDEX IF NOT EXISTS idx_messages_uid ON messages(account_id, folder_name, uid);
            -- 全文索引：external content 表，索引数据仍留在 messages 里，只额外存词元表。
            -- trigram 分词器支持中文子串匹配（unicode61 会把一整段中文当一个词元，搜不到子串）。
            CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                subject, sender, recipients,
                content='messages', content_rowid='rowid',
                tokenize='trigram'
            );
            CREATE TRIGGER IF NOT EXISTS messages_fts_insert AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts (rowid, subject, sender, recipients)
                VALUES (new.rowid, new.subject, new.sender, new.recipients);
            END;
            CREATE TRIGGER IF NOT EXISTS messages_fts_delete AFTER DELETE ON messages BEGIN
                INSERT INTO messages_fts (messages_fts, rowid, subject, sender, recipients)
                VALUES ('delete', old.rowid, old.subject, old.sender, old.recipients);
            END;
            -- 只监听被索引的三列：已读/星标这类高频更新不该触发重新索引
            CREATE TRIGGER IF NOT EXISTS messages_fts_update AFTER UPDATE OF subject, sender, recipients ON messages BEGIN
                INSERT INTO messages_fts (messages_fts, rowid, subject, sender, recipients)
                VALUES ('delete', old.rowid, old.subject, old.sender, old.recipients);
                INSERT INTO messages_fts (rowid, subject, sender, recipients)
                VALUES (new.rowid, new.subject, new.sender, new.recipients);
            END;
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
            );",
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

    /// 首次创建全文索引时把已有邮件回填进去，之后靠 `app_meta` 标记跳过。
    ///
    /// 不能靠「FTS 表行数为 0」判断：external content 表的行数来自 `messages`，
    /// 索引空了照样能读出全部行，判不出索引是否已建。
    fn ensure_message_index(&self) -> StoreResult<()> {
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
        let mut saved = 0usize;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO messages (id, account_id, folder_name, uid, subject, sender, recipients, date, is_read, is_flagged, has_attachments, preview, body_text, body_html)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                )
                ?;
            for message in messages {
                let sender = serde_json::to_string(&message.from).unwrap_or_default();
                let recipients = serde_json::to_string(&message.to).unwrap_or_default();
                let date = message.date.map(|value| value.to_rfc3339());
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
                ])?;
                if changed > 0 {
                    saved += 1;
                }
            }
        }
        tx.commit()?;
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
    ) -> StoreResult<()> {
        let attachments_json =
            serde_json::to_string(attachments).unwrap_or_else(|_| "[]".to_string());
        self.conn
            .execute(
                "UPDATE messages SET body_text = ?1, body_html = ?2, preview = ?3, has_attachments = ?4, attachments = ?5 WHERE id = ?6",
                params![body_text, body_html, preview, has_attachments as i32, attachments_json, message_id],
            )
            ?;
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
        let sql = format!(
            "SELECT {} FROM messages \
             WHERE (?1 IS NULL OR account_id = ?1) \
             AND (subject LIKE ?2 ESCAPE '\\' OR sender LIKE ?2 ESCAPE '\\' OR recipients LIKE ?2 ESCAPE '\\') \
             ORDER BY date DESC LIMIT ?3",
            MESSAGE_COLUMNS
        );
        self.query_messages(&sql, params![account_id, pattern, limit])
    }

    /// 从历史邮件的发件人与收件人里聚合联系人，供写信时的收件人自动补全使用。
    ///
    /// `account_id` 为 `None` 时扫描全部账户；扫描范围按日期倒序截断到 `SCAN_LIMIT` 封，
    /// 避免邮箱里有几万封邮件时每次补全都全表扫一遍。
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
        list.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.address.cmp(&b.address)));
        list.truncate(limit as usize);
        Ok(list)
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