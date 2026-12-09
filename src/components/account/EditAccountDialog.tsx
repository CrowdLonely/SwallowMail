import { useState } from "react";
import { useTranslation } from "react-i18next";
import { LuX } from "react-icons/lu";
import { useMailStore, MailAccount } from "../../stores/mailStore";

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
  const [error, setError] = useState<string | null>(null);

  if (!existing) return null;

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
            {t("account.imapHost")}
            <input type="text" value={imapHost} onChange={(e) => setImapHost(e.target.value)} />
          </label>
          <label>
            {t("account.imapPort")}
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
            <input type="text" value={username} onChange={(e) => setUsername(e.target.value)} />
          </label>
          <label>
            {t("account.password")}
            <input type="password" value={password} onChange={(e) => setPassword(e.target.value)} />
          </label>
          <label className="checkbox-label">
            <input type="checkbox" checked={useSsl} onChange={(e) => setUseSsl(e.target.checked)} />
            {t("account.useSsl")}
          </label>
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