use chrono::Utc;

use crate::mail::model::{preset_for, AccountType, AuthType, MailAccount, ProviderPreset};

/// 用预设构造账户。预设表见 [`crate::mail::model::PROVIDER_PRESETS`]，服务商参数只维护一份。
fn account_from_preset(
    preset: &ProviderPreset,
    email: &str,
    password: &str,
    display_name: &str,
) -> MailAccount {
    MailAccount {
        id: uuid::Uuid::new_v4().to_string(),
        display_name: effective_display_name(display_name, email),
        email_address: email.to_string(),
        account_type: preset.account_type,
        imap_host: preset.imap_host.to_string(),
        imap_port: preset.imap_port,
        smtp_host: preset.smtp_host.to_string(),
        smtp_port: preset.smtp_port,
        username: email.to_string(),
        password: password.to_string(),
        use_ssl: true,
        created_at: Utc::now(),
        // 预设计算出的 `auth_type` 只作前端提示；OAuth2 账户必须走设备码授权拿到
        // refresh token 才能用，所以这里一律按密码账户构造。
        auth_type: AuthType::Password,
        refresh_token: None,
    }
}

/// 显示名留空时退回邮箱地址，避免侧边栏出现空白项。
fn effective_display_name(display_name: &str, email: &str) -> String {
    let trimmed = display_name.trim();
    if trimmed.is_empty() {
        email.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 按账户类型创建内置服务商账户；未知类型返回 `None`。
pub fn create_provider_account(
    account_type: AccountType,
    email: &str,
    password: &str,
    display_name: &str,
) -> Option<MailAccount> {
    preset_for(account_type)
        .map(|preset| account_from_preset(preset, email, password, display_name))
}

pub fn create_qq_account(email: &str, password: &str, display_name: &str) -> MailAccount {
    create_provider_account(AccountType::QQ, email, password, display_name)
        .expect("QQ 预设必须存在")
}

pub fn create_163_account(email: &str, password: &str, display_name: &str) -> MailAccount {
    create_provider_account(AccountType::NetEase163, email, password, display_name)
        .expect("163 预设必须存在")
}

pub fn create_126_account(email: &str, password: &str, display_name: &str) -> MailAccount {
    create_provider_account(AccountType::NetEase126, email, password, display_name)
        .expect("126 预设必须存在")
}

pub fn create_gmail_account(email: &str, password: &str, display_name: &str) -> MailAccount {
    create_provider_account(AccountType::Gmail, email, password, display_name)
        .expect("Gmail 预设必须存在")
}

pub fn create_outlook_account(email: &str, password: &str, display_name: &str) -> MailAccount {
    create_provider_account(AccountType::Outlook, email, password, display_name)
        .expect("Outlook 预设必须存在")
}

/// 用 OAuth2 授权结果构造微软账户。
///
/// 微软消费级邮箱已停用密码认证，`password` 留空，真正的凭据是 refresh token；
/// 每次连 IMAP / SMTP 时由 `mail::oauth` 换出短期 access token。
pub fn create_microsoft_account(
    email: &str,
    refresh_token: &str,
    display_name: &str,
) -> MailAccount {
    let mut account = create_provider_account(AccountType::Outlook, email, "", display_name)
        .expect("Outlook 预设必须存在");
    account.auth_type = AuthType::OAuth2;
    account.refresh_token = Some(refresh_token.to_string());
    account
}

pub fn create_custom_account(
    email: &str,
    password: &str,
    display_name: &str,
    imap_host: &str,
    imap_port: u16,
    smtp_host: &str,
    smtp_port: u16,
    use_ssl: bool,
) -> MailAccount {
    MailAccount {
        id: uuid::Uuid::new_v4().to_string(),
        display_name: effective_display_name(display_name, email),
        email_address: email.to_string(),
        account_type: AccountType::Imap,
        imap_host: imap_host.to_string(),
        imap_port,
        smtp_host: smtp_host.to_string(),
        smtp_port,
        username: email.to_string(),
        password: password.to_string(),
        use_ssl,
        created_at: Utc::now(),
        auth_type: AuthType::Password,
        refresh_token: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qq_account_uses_preset_servers() {
        let account = create_qq_account("me@qq.com", "auth-code", "我的 QQ");
        assert_eq!(account.account_type, AccountType::QQ);
        assert_eq!(account.imap_host, "imap.qq.com");
        assert_eq!(account.imap_port, 993);
        assert_eq!(account.smtp_host, "smtp.qq.com");
        assert_eq!(account.smtp_port, 465);
        assert_eq!(account.username, "me@qq.com");
        assert_eq!(account.password, "auth-code");
        assert_eq!(account.display_name, "我的 QQ");
        assert!(account.use_ssl);
        assert!(!account.id.is_empty());
    }

    #[test]
    fn all_provider_constructors_match_preset_table() {
        let cases: [(AccountType, fn(&str, &str, &str) -> MailAccount); 5] = [
            (AccountType::QQ, create_qq_account),
            (AccountType::NetEase163, create_163_account),
            (AccountType::NetEase126, create_126_account),
            (AccountType::Gmail, create_gmail_account),
            (AccountType::Outlook, create_outlook_account),
        ];
        for (expected_type, build) in cases {
            let account = build("user@example.com", "secret", "显示名");
            let preset = preset_for(expected_type).expect("预设存在");
            assert_eq!(account.account_type, expected_type);
            assert_eq!(account.imap_host, preset.imap_host);
            assert_eq!(account.imap_port, preset.imap_port);
            assert_eq!(account.smtp_host, preset.smtp_host);
            assert_eq!(account.smtp_port, preset.smtp_port);
        }
    }

    #[test]
    fn empty_display_name_falls_back_to_email() {
        let account = create_163_account("me@163.com", "pwd", "   ");
        assert_eq!(account.display_name, "me@163.com");
    }

    #[test]
    fn custom_account_keeps_user_supplied_settings() {
        let account = create_custom_account(
            "me@company.com",
            "pwd",
            "公司邮箱",
            "mail.company.com",
            143,
            "mail.company.com",
            25,
            false,
        );
        assert_eq!(account.account_type, AccountType::Imap);
        assert_eq!(account.imap_host, "mail.company.com");
        assert_eq!(account.imap_port, 143);
        assert_eq!(account.smtp_port, 25);
        assert!(!account.use_ssl);
        assert_eq!(account.display_name, "公司邮箱");
    }

    #[test]
    fn unknown_provider_returns_none() {
        assert!(create_provider_account(AccountType::Imap, "a@b.c", "pwd", "x").is_none());
    }

    #[test]
    fn each_account_gets_a_unique_id() {
        let first = create_gmail_account("a@gmail.com", "pwd", "");
        let second = create_gmail_account("a@gmail.com", "pwd", "");
        assert_ne!(first.id, second.id);
    }

    #[test]
    fn microsoft_account_uses_oauth2_and_empty_password() {
        let account = create_microsoft_account("me@hotmail.com", "refresh-xyz", "我的邮箱");
        assert_eq!(account.account_type, AccountType::Outlook);
        assert_eq!(account.auth_type, AuthType::OAuth2);
        assert_eq!(account.refresh_token.as_deref(), Some("refresh-xyz"));
        assert!(account.password.is_empty(), "OAuth2 账户不应保存密码");
        assert_eq!(account.imap_host, "outlook.office365.com");
        assert_eq!(account.smtp_port, 587);
        assert_eq!(account.display_name, "我的邮箱");
    }

    #[test]
    fn password_providers_never_get_oauth2_auth_type() {
        let outlook = create_outlook_account("me@outlook.com", "pwd", "");
        assert_eq!(outlook.auth_type, AuthType::Password);
        assert!(outlook.refresh_token.is_none());
    }
}