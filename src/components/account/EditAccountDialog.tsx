import { useState } from "react";
import { useTranslation } from "react-i18next";
import { LuX } from "react-icons/lu";
import { useMailStore, MailAccount } from "../../stores/mailStore";
import { CardDavPanel } from "./CardDavPanel";

/**
 * 别名输入框按逗号分隔录入，保存时去掉空白与重复项。
 * 不做邮箱格式校验：服务商对别名的限制各不相同，前端拦一道反而会误伤（如带显示名的地址）。
 */
export function parseAliases(text: string): string[] {
  const unique = new Set<string>();
  for (const part of text.split(",")) {
    const trimmed = part.trim();
    if (trimmed.length > 0) unique.add(trimmed);
  }
  return [...unique];
}

export function EditAccountDialog({ accountId, onClose }: { accountId: string; onClose: () => void }) {
  const { t } = useTranslation();
  const { accounts, updateAccount, deleteAccount } = useMailStore();
  const existing = accounts.find((a) => a.id === accountId);
  const [displayName, setDisplayName] = useState(existing?.display_name || "");
  const [imapHost, setImapHost] = useState(existing?.imap_host || "");
  const [imapPort, setImapPort] = useState(existing?.imap_port || 993);
  const [smtpHost, setSmtpHost] = useState(existing?.smtp_host || "");
  const [smtpPort, setSmtpPort] = useState(existing?.smtp_port || 465);
  const [username, setUsername] = useState(existing?.username || "");
  const [password, setPassword] = useState(existing?.password || "");
  const [useSsl, setUseSsl] = useState(existing?.use_ssl ?? true);
  const [aliases, setAliases] = useState((existing?.aliases ?? []).join(", "));
  const [error, setError] = useState<string | null>(null);

  if (!existing) return null;

  /** 微软消费级邮箱只能走 OAuth2，密码字段对它没有意义，也不该让用户误改 */
  const isOAuth2 = existing.auth_type === "oauth2";
  /** POP3 账户的主机端口存在 imap_host / imap_port 两列里，标签要按类型显示 */
  const isPop3 = existing.account_type === "pop3";

  const handleSave = async () => {
    setError(null);
    const updated: MailAccount = {
      ...existing,
      display_name: displayName,
      imap_host: imapHost,
      imap_port: imapPort,
      smtp_host: smtpHost,
      smtp_port: smtpPort,
      username,
      password,
      use_ssl: useSsl,
      aliases: parseAliases(aliases),
    };
    try {
      await updateAccount(updated);
      onClose();
    } catch (e) {
      setError(String(e));
    }
  };

  const handleDelete = async () => {
    const name = existing.display_name || existing.email_address;
    if (!window.confirm(t("account.confirmDelete", { name }))) return;
    setError(null);
    await deleteAccount(accountId);
    // 删除失败时 store 只写 error 与 Toast、不抛错，用账户是否还在判断，避免失败也把对话框关掉
    if (!useMailStore.getState().accounts.some((a) => a.id === accountId)) onClose();
  };

  return (
    <div className="dialog-overlay" onClick={onClose}>
      <div className="dialog-content" onClick={(e) => e.stopPropagation()}>
        <div className="dialog-header">
          <h3>{t("account.edit")}</h3>
          <button onClick={onClose}><LuX size={15} /></button>
        </div>
        <div className="credentials-form">
          <label>
            {t("account.displayName")}
            <input type="text" value={displayName} onChange={(e) => setDisplayName(e.target.value)} />
          </label>
          <label>
            {isPop3 ? t("account.pop3Host") : t("account.imapHost")}
            <input type="text" value={imapHost} onChange={(e) => setImapHost(e.target.value)} />
          </label>
          <label>
            {isPop3 ? t("account.pop3Port") : t("account.imapPort")}
            <input type="number" value={imapPort} onChange={(e) => setImapPort(Number(e.target.value))} />
          </label>
          <label>
            {t("account.smtpHost")}
            <input type="text" value={smtpHost} onChange={(e) => setSmtpHost(e.target.value)} />
          </label>
          <label>
            {t("account.smtpPort")}
            <input type="number" value={smtpPort} onChange={(e) => setSmtpPort(Number(e.target.value))} />
          </label>
          <label>
            {t("account.username")}
            {/* XOAUTH2 的用户身份就是 username，OAuth2 账户改错会直接认证失败，故锁死 */}
            <input type="text" value={username} onChange={(e) => setUsername(e.target.value)} disabled={isOAuth2} />
          </label>
          {isOAuth2 ? (
            <p className="hint">{t("account.oauthAccountHint")}</p>
          ) : (
            <label>
              {t("account.password")}
              <input type="password" value={password} onChange={(e) => setPassword(e.target.value)} />
            </label>
          )}
          <label className="checkbox-label">
            <input type="checkbox" checked={useSsl} onChange={(e) => setUseSsl(e.target.checked)} />
            {t("account.useSsl")}
          </label>
          <label>
            {t("account.aliases")}
            <input
              type="text"
              value={aliases}
              onChange={(e) => setAliases(e.target.value)}
              placeholder={t("account.aliasesPlaceholder")}
            />
          </label>
          <p className="hint">{t("account.aliasesHint")}</p>
          {/* 地址簿配置与账户凭据相互独立：改了账户密码不会连带清空地址簿口令，所以单独成块 */}
          <CardDavPanel accountId={accountId} />
          {error && <p className="error">{error}</p>}
          <div className="form-actions">
            <button className="danger-btn" onClick={handleDelete}>{t("account.delete")}</button>
            <button onClick={onClose}>{t("account.cancel")}</button>
            <button onClick={handleSave}>{t("account.save")}</button>
          </div>
        </div>
      </div>
    </div>
  );
}