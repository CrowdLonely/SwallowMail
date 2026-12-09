import { useState, useEffect, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { LuX, LuArrowLeft, LuCircleCheck, LuCircleX } from "react-icons/lu";
import { invoke } from "@tauri-apps/api/core";
import { useMailStore, MailAccount } from "../../stores/mailStore";

interface ProviderPreset {
  name: string;
  account_type: string;
  imap_host: string;
  imap_port: number;
  smtp_host: string;
  smtp_port: number;
}

/** 后端 test_account_connection 的返回结构：IMAP 与 SMTP 分项报告，便于用户判断收不了还是发不了 */
interface ConnectionTestResult {
  imap_ok: boolean;
  imap_error: string | null;
  folder_count: number;
  smtp_ok: boolean;
  smtp_error: string | null;
}

export function AddAccountDialog({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const { addAccount, connectAndLoadFolders } = useMailStore();
  const [step, setStep] = useState<"provider" | "credentials" | "connecting">("provider");
  const [selectedProvider, setSelectedProvider] = useState<string>("");
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [displayName, setDisplayName] = useState("");
  const [imapHost, setImapHost] = useState("");
  const [imapPort, setImapPort] = useState("993");
  const [smtpHost, setSmtpHost] = useState("");
  const [smtpPort, setSmtpPort] = useState("465");
  const [useSsl, setUseSsl] = useState(true);
  const [loading, setLoading] = useState(false);
  const [testing, setTesting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [presets, setPresets] = useState<ProviderPreset[]>([]);
  const [testResult, setTestResult] = useState<ConnectionTestResult | null>(null);
  /** 测试通过后构造出的账户，保存时直接复用，避免再拼一次参数 */
  const [testedAccount, setTestedAccount] = useState<MailAccount | null>(null);
  /** 测试通过时的表单指纹：之后改了任一字段就必须重新测试，防止拿旧凭据的测试结果去保存 */
  const [testedKey, setTestedKey] = useState<string | null>(null);

  const loadPresets = async () => {
    try {
      const result = await invoke<ProviderPreset[]>("get_provider_presets");
      setPresets(result);
    } catch (e) {
      setError(String(e));
    }
  };

  useEffect(() => {
    loadPresets();
  }, []);

  const isCustom = selectedProvider === "custom";
  const customValid = !isCustom || (!!imapHost.trim() && !!smtpHost.trim());

  const formKey = useMemo(
    () =>
      [
        selectedProvider,
        email,
        password,
        displayName,
        imapHost.trim(),
        imapPort,
        smtpHost.trim(),
        smtpPort,
        useSsl ? "1" : "0",
      ].join("\u0000"),
    [
      selectedProvider,
      email,
      password,
      displayName,
      imapHost,
      imapPort,
      smtpHost,
      smtpPort,
      useSsl,
    ]
  );

  /** 用后端 add_xxx_account 命令构造账户对象：它只拼参数不落库，正好拿来喂给连接测试 */
  const buildAccount = async (): Promise<MailAccount> => {
    const cmd = `add_${selectedProvider}_account`;
    return isCustom
      ? await invoke<MailAccount>(cmd, {
          email,
          password,
          displayName: displayName || email,
          imapHost: imapHost.trim(),
          imapPort: Number(imapPort) || 993,
          smtpHost: smtpHost.trim(),
          smtpPort: Number(smtpPort) || 465,
          useSsl,
        })
      : await invoke<MailAccount>(cmd, {
          email,
          password,
          displayName: displayName || email,
        });
  };

  const handleTest = async () => {
    setTesting(true);
    setError(null);
    setTestResult(null);
    setTestedAccount(null);
    setTestedKey(null);
    try {
      const account = await buildAccount();
      const result = await invoke<ConnectionTestResult>("test_account_connection", { account });
      setTestResult(result);
      if (result.imap_ok && result.smtp_ok) {
        setTestedAccount(account);
        setTestedKey(formKey);
      }
    } catch (e) {
      setError(String(e));
    } finally {
      setTesting(false);
    }
  };

  const handleSave = async () => {
    // 双重保险：只有「测试通过且表单没被改过」才允许保存
    if (!testedAccount || testedKey !== formKey) return;
    setLoading(true);
    setError(null);
    setStep("connecting");
    try {
      await addAccount(testedAccount);
      try {
        await connectAndLoadFolders(testedAccount);
      } catch (folderErr) {
        console.warn("Failed to fetch folders; the account was saved:", folderErr);
      }
      onClose();
    } catch (e) {
      setError(String(e));
      setStep("credentials");
    } finally {
      setLoading(false);
    }
  };

  const testPassed = !!testedAccount && testedKey === formKey;

  return (
    <div className="dialog-overlay">
      <div className="dialog" onClick={(e) => e.stopPropagation()}>
        <div className="dialog-header-bar">
          <h2>{t("account.add")}</h2>
          <button className="dialog-close-btn" onClick={onClose}><LuX size={15} /></button>
        </div>

        {step === "provider" && (
          <div className="provider-list">
            <p>{t("account.selectProvider")}</p>
            {presets.map((p) => (
              <button
                key={p.account_type}
                className={`provider-btn ${selectedProvider === p.account_type ? "active" : ""}`}
                onClick={() => { setSelectedProvider(p.account_type); setStep("credentials"); }}
              >
                {p.name}
              </button>
            ))}
            <button className="provider-btn custom" onClick={() => { setSelectedProvider("custom"); setStep("credentials"); }}>
              {t("account.custom")}
            </button>
          </div>
        )}

        {(step === "credentials" || step === "connecting") && (
          <div className="credentials-form">
            {step === "connecting" && (
              <p className="connecting-hint">{t("account.connecting")}</p>
            )}
            {selectedProvider === "qq" && (
              <p className="hint">{t("account.qqAuthCodeHint")}</p>
            )}
            {(selectedProvider === "163" || selectedProvider === "126") && (
              <p className="hint">{t("account.neteaseAuthCodeHint")}</p>
            )}
            {selectedProvider === "gmail" && (
              <p className="hint">{t("account.gmailAuthCodeHint")}</p>
            )}
            {selectedProvider === "outlook" && (
              <p className="hint">{t("account.outlookOauthHint")}</p>
            )}
            <label>
              {t("account.email")}
              <input type="email" value={email} onChange={(e) => setEmail(e.target.value)} placeholder="name@example.com" disabled={loading} />
            </label>
            <label>
              {t("account.password")}
              <input type="password" value={password} onChange={(e) => setPassword(e.target.value)} disabled={loading} />
            </label>
            <label>
              {t("account.displayName")}
              <input type="text" value={displayName} onChange={(e) => setDisplayName(e.target.value)} disabled={loading} />
            </label>
            {isCustom && (
              <>
                <label>
                  {t("account.imapHost")}
                  <input type="text" value={imapHost} onChange={(e) => setImapHost(e.target.value)} placeholder="imap.example.com" disabled={loading} />
                </label>
                <label>
                  {t("account.imapPort")}
                  <input type="number" value={imapPort} onChange={(e) => setImapPort(e.target.value)} disabled={loading} />
                </label>
                <label>
                  {t("account.smtpHost")}
                  <input type="text" value={smtpHost} onChange={(e) => setSmtpHost(e.target.value)} placeholder="smtp.example.com" disabled={loading} />
                </label>
                <label>
                  {t("account.smtpPort")}
                  <input type="number" value={smtpPort} onChange={(e) => setSmtpPort(e.target.value)} disabled={loading} />
                </label>
                <label className="checkbox-label">
                  <input type="checkbox" checked={useSsl} onChange={(e) => setUseSsl(e.target.checked)} disabled={loading} />
                  {t("account.useSsl")}
                </label>
              </>
            )}

            {testResult && (
              <div className="connection-test-result">
                <div className={`test-row ${testResult.imap_ok ? "ok" : "fail"}`}>
                  {testResult.imap_ok
                    ? <LuCircleCheck size={14} />
                    : <LuCircleX size={14} />}
                  <span className="test-label">IMAP</span>
                  <span className="test-detail">
                    {testResult.imap_ok
                      ? t("account.testFolderCount", { count: testResult.folder_count })
                      : testResult.imap_error || t("account.testFailed")}
                  </span>
                </div>
                <div className={`test-row ${testResult.smtp_ok ? "ok" : "fail"}`}>
                  {testResult.smtp_ok
                    ? <LuCircleCheck size={14} />
                    : <LuCircleX size={14} />}
                  <span className="test-label">SMTP</span>
                  <span className="test-detail">
                    {testResult.smtp_ok
                      ? t("account.testOk")
                      : testResult.smtp_error || t("account.testFailed")}
                  </span>
                </div>
              </div>
            )}
            {!testPassed && !testResult && (
              <p className="hint">{t("account.testHint")}</p>
            )}
            {!testPassed && testedKey !== null && (
              <p className="hint">{t("account.retestRequired")}</p>
            )}
            {error && <p className="error">{error}</p>}

            <div className="form-actions">
              <button onClick={() => setStep("provider")} disabled={loading || testing}><LuArrowLeft size={13} /> {t("account.cancel")}</button>
              <button
                onClick={handleTest}
                disabled={loading || testing || !email || !password || !customValid}
              >
                {testing ? t("account.testing") : t("account.testConnection")}
              </button>
              <button
                onClick={handleSave}
                disabled={loading || testing || !testPassed}
                title={testPassed ? undefined : t("account.testFirst")}
              >
                {loading ? t("app.loading") : t("account.save")}
              </button>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}