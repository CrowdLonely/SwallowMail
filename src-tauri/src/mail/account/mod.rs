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
        aliases: Vec::new(),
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

/// 登录用户名留空时退回邮箱地址。
///
/// 共享邮箱场景下两者必须分开：`username` 是服务商认可的主账户登录身份，
/// `email_address` 是共享地址（发件 From 与文件夹归属按它走）。留空即维持
/// 「用户名与邮箱地址相同」的老行为，所以老调用方不传也不会变语义。
fn effective_username(username: &str, email: &str) -> String {
    let trimmed = username.trim();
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

/// 用 OAuth2 授权结果构造账户的公共实现。
///
/// OAuth2 账户不保存密码，真正的凭据是 refresh token；每次连 IMAP / SMTP 时由
/// `mail::oauth` 换出短期 access token。
///
/// `email` 是账户对外展示与发件使用的地址，`login_email` 是授权时登录的身份。
/// 访问共享邮箱时二者不同：登录身份仍是主账户，共享地址只作发件地址。
fn create_oauth2_account(
    account_type: AccountType,
    email: &str,
    login_email: &str,
    refresh_token: &str,
    display_name: &str,
) -> MailAccount {
    let mut account = create_provider_account(account_type, email, "", display_name)
        .unwrap_or_else(|| panic!("{} 预设必须存在", account_type.key()));
    account.auth_type = AuthType::OAuth2;
    account.refresh_token = Some(refresh_token.to_string());
    account.username = effective_username(login_email, email);
    account
}

/// 用 OAuth2 授权结果构造微软账户（Outlook / Exchange）。
pub fn create_microsoft_account(
    account_type: AccountType,
    email: &str,
    login_email: &str,
    refresh_token: &str,
    display_name: &str,
) -> MailAccount {
    // 调用方保证只传微软体系下的类型（Outlook / Exchange），其它类型没有对应预设
    create_oauth2_account(account_type, email, login_email, refresh_token, display_name)
}

/// 用 OAuth2 授权结果构造 Gmail 账户。
///
/// 与 `create_gmail_account` 的区别只在认证方式：后者是密码账户的构造入口，
/// 保留它是为了不动老的密码路径；Gmail 预设已改为 OAuth2，新流程走这里。
pub fn create_gmail_oauth_account(
    email: &str,
    login_email: &str,
    refresh_token: &str,
    display_name: &str,
) -> MailAccount {
    create_oauth2_account(AccountType::Gmail, email, login_email, refresh_token, display_name)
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
    username: &str,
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
        username: effective_username(username, email),
        password: password.to_string(),
        use_ssl,
        created_at: Utc::now(),
        auth_type: AuthType::Password,
        refresh_token: None,
        aliases: Vec::new(),
    }
}

/// 构造 POP3 收信账户。
///
/// POP3 只有收信协议，发信仍走 SMTP，因此两类参数都要填。为不改 `accounts` 表结构，
/// POP3 的主机与端口写进 `imap_host` / `imap_port`，收信链路按 `account_type` 分支走 POP3。
pub fn create_pop3_account(
    email: &str,
    password: &str,
    display_name: &str,
    pop3_host: &str,
    pop3_port: u16,
    smtp_host: &str,
    smtp_port: u16,
    use_ssl: bool,
    username: &str,
) -> MailAccount {
    MailAccount {
        id: uuid::Uuid::new_v4().to_string(),
        display_name: effective_display_name(display_name, email),
        email_address: email.to_string(),
        account_type: AccountType::Pop3,
        imap_host: pop3_host.to_string(),
        imap_port: pop3_port,
        smtp_host: smtp_host.to_string(),
        smtp_port,
        username: effective_username(username, email),
        password: password.to_string(),
        use_ssl,
        created_at: Utc::now(),
        auth_type: AuthType::Password,
        refresh_token: None,
        aliases: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pop3_account_keeps_pop3_and_smtp_endpoints() {
        let account = create_pop3_account(
            "me@example.com",
            "secret",
            "我的 POP3",
            "pop3.example.com",
            995,
            "smtp.example.com",
            465,
            true,
            "",
        );
        assert_eq!(account.account_type, AccountType::Pop3);
        assert_eq!(account.imap_host, "pop3.example.com", "POP3 主机复用 imap_host 列");
        assert_eq!(account.imap_port, 995);
        assert_eq!(account.smtp_host, "smtp.example.com");
        assert_eq!(account.username, "me@example.com", "用户名留空时退回邮箱地址");
        assert!(account.use_ssl);
    }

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
            "",
        );
        assert_eq!(account.account_type, AccountType::Imap);
        assert_eq!(account.imap_host, "mail.company.com");
        assert_eq!(account.imap_port, 143);
        assert_eq!(account.smtp_port, 25);
        assert!(!account.use_ssl);
        assert_eq!(account.display_name, "公司邮箱");
        assert_eq!(account.username, "me@company.com", "用户名留空时退回邮箱地址");
    }

    #[test]
    fn custom_account_separates_login_name_from_shared_address() {
        let account = create_custom_account(
            "shared@company.com",
            "pwd",
            "共享邮箱",
            "mail.company.com",
            993,
            "mail.company.com",
            465,
            true,
            "  me@company.com  ",
        );
        assert_eq!(account.email_address, "shared@company.com", "共享地址记作邮箱地址");
        assert_eq!(account.username, "me@company.com", "登录用户名去空白后保留主账户");
    }

    #[test]
    fn microsoft_account_defaults_login_name_to_address() {
        let account = create_microsoft_account(
            AccountType::Outlook,
            "me@hotmail.com",
            "",
            "refresh-xyz",
            "我的邮箱",
        );
        assert_eq!(account.username, "me@hotmail.com");
    }

    #[test]
    fn microsoft_shared_mailbox_keeps_login_name() {
        let account = create_microsoft_account(
            AccountType::Exchange,
            "shared@contoso.com",
            "me@contoso.com",
            "refresh-xyz",
            "共享邮箱",
        );
        assert_eq!(account.email_address, "shared@contoso.com");
        assert_eq!(account.username, "me@contoso.com", "XOAUTH2 仍以主账户身份认证");
        assert_eq!(account.auth_type, AuthType::OAuth2);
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
        let account = create_microsoft_account(AccountType::Outlook, "me@hotmail.com", "", "refresh-xyz", "我的邮箱");
        assert_eq!(account.account_type, AccountType::Outlook);
        assert_eq!(account.auth_type, AuthType::OAuth2);
        assert_eq!(account.refresh_token.as_deref(), Some("refresh-xyz"));
        assert!(account.password.is_empty(), "OAuth2 账户不应保存密码");
        assert_eq!(account.imap_host, "outlook.office365.com");
        assert_eq!(account.smtp_port, 587);
        assert_eq!(account.display_name, "我的邮箱");
    }

    #[test]
    fn exchange_account_reuses_microsoft_oauth2_preset() {
        let account = create_microsoft_account(AccountType::Exchange, "me@contoso.com", "", "refresh-xyz", "");
        assert_eq!(account.account_type, AccountType::Exchange);
        assert_eq!(account.auth_type, AuthType::OAuth2);
        assert_eq!(account.imap_host, "outlook.office365.com");
        assert_eq!(account.smtp_host, "smtp.office365.com");
        assert_eq!(account.display_name, "me@contoso.com", "显示名留空时退回邮箱地址");
    }

    #[test]
    fn gmail_oauth_account_uses_google_preset() {
        let account = create_gmail_oauth_account("me@gmail.com", "", "refresh-google", "");
        assert_eq!(account.account_type, AccountType::Gmail);
        assert_eq!(account.auth_type, AuthType::OAuth2);
        assert_eq!(account.refresh_token.as_deref(), Some("refresh-google"));
        assert!(account.password.is_empty(), "OAuth2 账户不应保存密码");
        assert_eq!(account.imap_host, "imap.gmail.com");
        assert_eq!(account.smtp_host, "smtp.gmail.com");
        assert_eq!(account.smtp_port, 465);
        assert_eq!(account.username, "me@gmail.com", "登录身份留空时退回邮箱地址");
        assert_eq!(account.display_name, "me@gmail.com", "显示名留空时退回邮箱地址");
    }

    #[test]
    fn gmail_shared_mailbox_keeps_login_name() {
        let account = create_gmail_oauth_account("shared@gmail.com", "me@gmail.com", "refresh-google", "共享");
        assert_eq!(account.email_address, "shared@gmail.com");
        assert_eq!(account.username, "me@gmail.com");
    }

    #[test]
    fn password_factory_still_returns_password_account() {
        // 预设表已把 Outlook 标成 OAuth2，但密码构造入口保持不变，老调用方语义不变
        let outlook = create_outlook_account("me@outlook.com", "pwd", "");
        assert_eq!(outlook.auth_type, AuthType::Password);
        assert!(outlook.refresh_token.is_none());
    }
}