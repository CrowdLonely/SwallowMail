import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  useMailStore,
  CardDavConfig,
  CardDavContact,
} from "../../stores/mailStore";

/**
 * 账户的地址簿面板：配置 CardDAV 服务器、立即同步、维护联系人。
 *
 * 三个动作的语义差别要在界面上说清楚，否则用户会以为「保存配置」等于「同步」：
 * - 测试连接：只验证地址与口令能连上、能发现地址簿，不落库；
 * - 保存配置：只把地址与口令加密存到本地，不发网络请求；
 * - 立即同步：拉取服务器全部卡片整份替换本地缓存，服务器上删掉的人会一起消失。
 */
export function CardDavPanel({ accountId }: { accountId: string }) {
  const { t } = useTranslation();
  const {
    loadCardDavConfig,
    saveCardDavConfig,
    deleteCardDavConfig,
    testCardDavConnection,
    syncCardDav,
    listCardDavContacts,
    saveCardDavContact,
    deleteCardDavContact,
  } = useMailStore();

  const [config, setConfig] = useState<CardDavConfig | null>(null);
  const [baseUrl, setBaseUrl] = useState("");
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [enabled, setEnabled] = useState(true);
  const [contacts, setContacts] = useState<CardDavContact[]>([]);
  const [newName, setNewName] = useState("");
  const [newAddress, setNewAddress] = useState("");
  const [busy, setBusy] = useState(false);
  const [hint, setHint] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const loaded = await loadCardDavConfig(accountId);
      if (cancelled) return;
      setConfig(loaded);
      setBaseUrl(loaded?.base_url ?? "");
      setUsername(loaded?.username ?? "");
      setPassword(loaded?.password ?? "");
      setEnabled(loaded?.enabled ?? true);
      const cached = await listCardDavContacts(accountId);
      if (!cancelled) setContacts(cached);
    })();
    return () => {
      cancelled = true;
    };
  }, [accountId, loadCardDavConfig, listCardDavContacts]);

  const handleTest = async () => {
    setBusy(true);
    setHint(null);
    const books = await testCardDavConnection(baseUrl, username, password);
    setBusy(false);
    setHint(
      books.length > 0
        ? t("carddav.testOk", { count: books.length })
        : t("carddav.testFailed")
    );
  };

  const handleSave = async () => {
    setBusy(true);
    const saved = await saveCardDavConfig({
      account_id: accountId,
      base_url: baseUrl,
      // 集合地址由后端在首次同步后回填，用户改了根地址就必须清空，否则会继续用旧集合
      book_url: config && config.base_url === baseUrl ? config.book_url : "",
      username,
      password,
      enabled,
      last_sync: config?.last_sync ?? null,
    });
    setBusy(false);
    if (saved) {
      setConfig({
        account_id: accountId,
        base_url: baseUrl,
        book_url: config && config.base_url === baseUrl ? config.book_url : "",
        username,
        password,
        enabled,
        last_sync: config?.last_sync ?? null,
      });
      setHint(t("carddav.saved"));
    }
  };

  const handleUnbind = async () => {
    if (!window.confirm(t("carddav.confirmUnbind"))) return;
    setBusy(true);
    const removed = await deleteCardDavConfig(accountId);
    setBusy(false);
    if (!removed) return;
    setConfig(null);
    setBaseUrl("");
    setUsername("");
    setPassword("");
    setContacts([]);
    setHint(t("carddav.unbound"));
  };

  const handleSync = async () => {
    setBusy(true);
    const summary = await syncCardDav(accountId);
    if (summary) {
      setContacts(await listCardDavContacts(accountId));
      setConfig(await loadCardDavConfig(accountId));
    }
    setBusy(false);
  };

  const handleAddContact = async () => {
    if (!newAddress.trim()) return;
    setBusy(true);
    const saved = await saveCardDavContact(accountId, newName.trim(), newAddress.trim());
    setBusy(false);
    if (!saved) return;
    setContacts((current) => [...current.filter((c) => c.href !== saved.href), saved]);
    setNewName("");
    setNewAddress("");
  };

  const handleDeleteContact = async (contact: CardDavContact) => {
    setBusy(true);
    const removed = await deleteCardDavContact(accountId, contact.href);
    setBusy(false);
    if (!removed) return;
    setContacts((current) => current.filter((c) => c.href !== contact.href));
  };

  return (
    <section className="carddav-panel">
      <h4>{t("carddav.title")}</h4>
      <p className="hint">{t("carddav.hint")}</p>
      <label>
        {t("carddav.serverUrl")}
        <input
          type="text"
          value={baseUrl}
          onChange={(e) => setBaseUrl(e.target.value)}
          placeholder={t("carddav.serverUrlPlaceholder")}
        />
      </label>
      <label>
        {t("carddav.username")}
        <input type="text" value={username} onChange={(e) => setUsername(e.target.value)} />
      </label>
      <label>
        {t("carddav.password")}
        <input type="password" value={password} onChange={(e) => setPassword(e.target.value)} />
      </label>
      <label className="checkbox-label">
        <input type="checkbox" checked={enabled} onChange={(e) => setEnabled(e.target.checked)} />
        {t("carddav.enabled")}
      </label>
      {hint && <p className="hint">{hint}</p>}
      {config?.last_sync && (
        <p className="hint">{t("carddav.lastSync", { time: config.last_sync })}</p>
      )}
      <div className="form-actions">
        {config && (
          <button className="danger-btn" onClick={handleUnbind} disabled={busy}>
            {t("carddav.unbind")}
          </button>
        )}
        <button onClick={handleTest} disabled={busy || !baseUrl.trim()}>
          {t("carddav.test")}
        </button>
        <button onClick={handleSave} disabled={busy || !baseUrl.trim()}>
          {t("carddav.save")}
        </button>
        {config && (
          <button onClick={handleSync} disabled={busy}>
            {t("carddav.syncNow")}
          </button>
        )}
      </div>

      {config && (
        <>
          <h4>{t("carddav.contacts")}</h4>
          <div className="carddav-contact-form">
            <input
              type="text"
              value={newName}
              onChange={(e) => setNewName(e.target.value)}
              placeholder={t("carddav.contactName")}
            />
            <input
              type="text"
              value={newAddress}
              onChange={(e) => setNewAddress(e.target.value)}
              placeholder={t("carddav.contactAddress")}
            />
            <button onClick={handleAddContact} disabled={busy || !newAddress.trim()}>
              {t("carddav.addContact")}
            </button>
          </div>
          {contacts.length === 0 ? (
            <p className="hint">{t("carddav.contactsEmpty")}</p>
          ) : (
            <ul className="carddav-contact-list">
              {contacts.map((contact) => (
                <li key={contact.href}>
                  <span>{contact.name || contact.address}</span>
                  <span className="hint">{contact.address}</span>
                  <button onClick={() => handleDeleteContact(contact)} disabled={busy}>
                    {t("carddav.deleteContact")}
                  </button>
                </li>
              ))}
            </ul>
          )}
        </>
      )}
    </section>
  );
}