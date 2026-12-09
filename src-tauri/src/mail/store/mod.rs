//! SQLite 持久层。
//!
//! 设计要点：
//! - **一次映射**：所有查询都用同一套列清单（[`MESSAGE_COLUMNS`]）和同一个行映射函数，
//!   避免旧实现里 6 段几乎相同、却各自带 bug 的解析代码；
//! - **批量写走事务**：同步一页邮件时逐条 `INSERT` 自动提交，每条一次 fsync；
//! - **密码加密**：AES-256-GCM + 每次随机 nonce，密文格式 `aes:<base64(nonce||ciphertext)>`；
//! - **密钥绑定本机**：随机密钥由 Windows DPAPI 保护后存进 `app_meta`，
//!   旧版编译期密钥写下的 `aes:` / `enc:` 数据在打开数据库时自动迁移。

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::mail::crypto::{self, CryptoError, PasswordCipher, ENCRYPTED_PREFIX, LEGACY_PREFIX};
use crate::mail::model::{
    AccountType, Attachment, AuthType, Contact, FolderMapping, MailAccount, MailAddress,
    MailFolder, MailMessage, MailRule, RuleAction, RuleField, RuleOperator, SpecialUse,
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
                               has_attachments, preview, body_text, body_html, folder_name, attachments, account_id";

const ACCOUNT_COLUMNS: &str =
    "id, display_name, email_address, account_type, imap_host, imap_port, \
                               smtp_host, smtp_port, username, password, use_ssl, created_at, \
                               auth_type, refresh_token";

const RULE_COLUMNS: &str = "id, account_id, field, operator, value, action, action_value, enabled";

fn json_or_default<T: serde::de::DeserializeOwned + Default>(raw: &str) -> T {
    serde_json::from_str(raw).unwrap_or_default()
}

fn parse_account_type(stored: &str) -> AccountType {
    match stored {
        // 新写入值见 `AccountType::key()`，旧库里是 `{:?}` 形式
        "QQ" | "qq" => AccountType::QQ,
        "NetEase163" | "163" => AccountType::NetEase163,
        "NetEase126" | "126" => AccountType::NetEase126,
        "Gmail" | "gmail" => AccountType::Gmail,
        "Outlook" | "outlook" => AccountType::Outlook,
        _ => AccountType::Imap,
    }
}

fn account_from_row(row: &Row<'_>, cipher: &PasswordCipher) -> rusqlite::Result<MailAccount> {
    let account_type: String = row.get(3)?;
    let use_ssl: i32 = row.get(10)?;
    let created_at: String = row.get(11)?;
    let password: String = row.get(9)?;
    let auth_type: String = row.get(12)?;
    let refresh_token: String = row.get(13)?;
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
            Some(cipher.decrypt_or_plain(&refresh_token))
        },
    })
}

fn message_from_row(row: &Row<'_>) -> rusqlite::Result<MailMessage> {
    let sender: String = row.get(3)?;
    let recipients: String = row.get(4)?;
    let date: Option<String> = row.get(5)?;
    let attachments: String = row.get(13)?;
    Ok(MailMessage {
        id: row.get(0)?,
        account_id: row.get(14)?,
        uid: row.get(1)?,
        subject: row.get(2)?,
        from: json_or_default(&sender),
        to: json_or_default(&recipients),
        cc: Vec::new(),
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
    })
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
    let action: String = row.get(5)?;
    Ok(MailRule {
        id: row.get(0)?,
        account_id: row.get(1)?,
        field: RuleField::from_key(&field).unwrap_or(RuleField::Subject),
        operator: RuleOperator::from_key(&operator).unwrap_or(RuleOperator::Contains),
        value: row.get(4)?,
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
                FOREIGN KEY (account_id) REFERENCES accounts(id)
            );
            CREATE INDEX IF NOT EXISTS idx_messages_folder ON messages(account_id, folder_name);
            CREATE INDEX IF NOT EXISTS idx_messages_uid ON messages(account_id, folder_name, uid);
            CREATE TABLE IF NOT EXISTS rules (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                field TEXT NOT NULL,
                operator TEXT NOT NULL,
                value TEXT NOT NULL,
                action TEXT NOT NULL,
                action_value TEXT NOT NULL DEFAULT '',
                enabled INTEGER NOT NULL DEFAULT 1,
                FOREIGN KEY (account_id) REFERENCES accounts(id)
            );",
        )?;

        // 老库补列：先确认列不存在再 ALTER，避免把「列已存在」的真实错误吞掉。
        self.add_column_if_missing(
            "messages",
            "attachments",
            "ALTER TABLE messages ADD COLUMN attachments TEXT NOT NULL DEFAULT '[]'",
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
                "INSERT INTO accounts (id, display_name, email_address, account_type, imap_host, imap_port, smtp_host, smtp_port, username, password, use_ssl, created_at, folder_mapping, auth_type, refresh_token)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, '{}', ?13, ?14)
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
                    refresh_token = excluded.refresh_token",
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
                    self.cipher
                        .encrypt(account.refresh_token.as_deref().unwrap_or("")),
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
                    self.cipher
                        .encrypt(account.refresh_token.as_deref().unwrap_or("")),
                    account.id,
                ],
            )
            ?;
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
    pub fn clear_folder_messages(&self, account_id: &str, folder_name: &str) -> StoreResult<usize> {
        let removed = self.conn.execute(
            "DELETE FROM messages WHERE account_id = ?1 AND folder_name = ?2",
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
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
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
        Ok(self
            .conn
            .query_row(&sql, params![message_id], message_from_row)
            .optional()?)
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

    pub fn delete_message(&self, message_id: &str) -> StoreResult<()> {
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
        // 转义 `%` / `_`：否则搜索 "100%" 会退化成通配符，用户也搜不到字面量百分号。
        let pattern = format!("%{}%", escape_like(query));
        let sql = format!(
            "SELECT {} FROM messages \
             WHERE account_id = ?1 \
             AND (subject LIKE ?2 ESCAPE '\\' OR sender LIKE ?2 ESCAPE '\\' OR recipients LIKE ?2 ESCAPE '\\') \
             ORDER BY date DESC LIMIT ?3",
            MESSAGE_COLUMNS
        );
        self.query_messages(&sql, params![account_id, pattern, limit])
    }

    /// 跨账户全局搜索：不限定 account_id，命中所有账户已缓存的邮件。
    ///
    /// 与 [`Self::search_messages`] 共用同一套转义与列清单，避免两处 LIKE 规则漂移。
    pub fn search_all_messages(&self, query: &str, limit: u32) -> StoreResult<Vec<MailMessage>> {
        let pattern = format!("%{}%", escape_like(query));
        let sql = format!(
            "SELECT {} FROM messages \
             WHERE (subject LIKE ?1 ESCAPE '\\' OR sender LIKE ?1 ESCAPE '\\' OR recipients LIKE ?1 ESCAPE '\\') \
             ORDER BY date DESC LIMIT ?2",
            MESSAGE_COLUMNS
        );
        self.query_messages(&sql, params![pattern, limit])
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
        let columns = MESSAGE_COLUMNS
            .split(',')
            .map(|column| format!("m.{}", column.trim()))
            .collect::<Vec<_>>()
            .join(", ");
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
        let columns = MESSAGE_COLUMNS
            .split(',')
            .map(|column| format!("m.{}", column.trim()))
            .collect::<Vec<_>>()
            .join(", ");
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
        body_text: Option<&str>,
        body_html: Option<&str>,
        draft_id: Option<&str>,
    ) -> StoreResult<String> {
        let preview = body_text
            .map(|text| build_preview(text, PREVIEW_MAX_CHARS))
            .unwrap_or_default();
        let now = Utc::now().to_rfc3339();

        if let Some(id) = draft_id {
            let updated = self.conn.execute(
                "UPDATE messages SET subject = ?1, sender = ?2, recipients = ?3, date = ?4, preview = ?5, body_text = ?6, body_html = ?7
                 WHERE id = ?8 AND account_id = ?9",
                params![subject, sender, recipients, now, preview, body_text, body_html, id, account_id],
            )?;
            if updated > 0 {
                return Ok(id.to_string());
            }
        }

        let id = uuid::Uuid::new_v4().to_string();
        self.conn
            .execute(
                "INSERT INTO messages (id, account_id, folder_name, uid, subject, sender, recipients, date, is_read, is_flagged, has_attachments, preview, body_text, body_html, attachments)
                 VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, ?7, 1, 0, 0, ?8, ?9, ?10, '[]')",
                params![
                    id,
                    account_id,
                    folder_name,
                    subject,
                    sender,
                    recipients,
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
        self.conn
            .execute(
                "INSERT OR REPLACE INTO rules (id, account_id, field, operator, value, action, action_value, enabled)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    rule.id,
                    rule.account_id,
                    rule.field.key(),
                    rule.operator.key(),
                    rule.value,
                    rule.action.key(),
                    rule.action_value,
                    rule.enabled as i32,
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
            date: Some(Utc.with_ymd_and_hms(2026, 1, day, 9, 0, 0).unwrap()),
            flags: Vec::new(),
            is_read: false,
            is_flagged: false,
            has_attachments: false,
            preview: "预览".to_string(),
            body_text: None,
            body_html: None,
            attachments: Vec::new(),
        }
    }

    fn seed_account(store: &MailStore) -> MailAccount {
        let account = sample_account("acc-1");
        store.save_account(&account).expect("保存账户");
        account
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
        assert!(store.column_exists("accounts", "folder_mapping").unwrap());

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
            field: RuleField::From,
            operator: RuleOperator::EndsWith,
            value: "@example.com".to_string(),
            action: RuleAction::MoveTo,
            action_value: "Archive".to_string(),
            enabled: true,
        };
        store.save_rule(&rule).unwrap();

        let loaded = store.list_rules("acc-1").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].field, RuleField::From);
        assert_eq!(loaded[0].operator, RuleOperator::EndsWith);
        assert_eq!(loaded[0].action, RuleAction::MoveTo);
        assert_eq!(loaded[0].action_value, "Archive");
    }

    #[test]
    fn applicable_rules_skip_disabled_ones() {
        let store = store();
        seed_account(&store);
        for (id, enabled) in [("r-1", true), ("r-2", false)] {
            store
                .save_rule(&MailRule {
                    id: id.to_string(),
                    account_id: "acc-1".to_string(),
                    field: RuleField::Subject,
                    operator: RuleOperator::Contains,
                    value: "账单".to_string(),
                    action: RuleAction::MarkRead,
                    action_value: String::new(),
                    enabled,
                })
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
                .save_rule(&MailRule {
                    id: id.to_string(),
                    account_id: "acc-1".to_string(),
                    field: RuleField::Subject,
                    operator: RuleOperator::Contains,
                    value: "x".to_string(),
                    action: RuleAction::Delete,
                    action_value: String::new(),
                    enabled: true,
                })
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
            .save_rule(&MailRule {
                id: "r-1".to_string(),
                account_id: "acc-1".to_string(),
                field: RuleField::Subject,
                operator: RuleOperator::Contains,
                value: "x".to_string(),
                action: RuleAction::Delete,
                action_value: String::new(),
                enabled: true,
            })
            .unwrap();

        store.delete_account("acc-1").unwrap();

        assert!(store.list_accounts().unwrap().is_empty());
        assert!(store.list_folders("acc-1").unwrap().is_empty());
        assert!(store
            .list_messages("acc-1", "INBOX", 10, 0)
            .unwrap()
            .is_empty());
        assert!(store.list_rules("acc-1").unwrap().is_empty());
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