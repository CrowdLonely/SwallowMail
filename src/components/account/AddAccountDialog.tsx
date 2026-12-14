import { useState, useEffect, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { LuX, LuArrowLeft, LuCircleCheck, LuCircleX } from "react-icons/lu";
import { invoke } from "@tauri-apps/api/core";
import { openUrl } from "@tauri-apps/plugin-opener";
import { useMailStore, MailAccount } from "../../stores/mailStore";

interface ProviderPreset {
  name: string;
  account_type: string;
  imap_host: string;
  imap_port: number;
  smtp_host: string;
  smtp_port: number;
  /** password：用户名 + 密码/授权码；oauth2：设备码授权，不展示密码表单 */
  auth_type: string;
  /** OAuth2 服务商标识（microsoft / google），密码账户为 null */
  oauth_provider: string | null;
}

/** 后端 test_account_connection 的返回结构：IMAP 与 SMTP 分项报告，便于用户判断收不了还是发不了 */
interface ConnectionTestResult {
  imap_ok: boolean;
  imap_error: string | null;
  folder_count: number;
  smtp_ok: boolean;
  smtp_error: string | null;
}

/** 后端 oauth_device_code_start 的返回结构（DeviceCodeInfo） */
interface DeviceCodeInfo {
  /** 后端轮询用的长串，不展示给用户 */
  device_code: string;
  /** 用户在浏览器里输入的 8 位码 */
  user_code: string;
  verification_uri: string;
  expires_in: number;
  interval: number;
  message: string | null;
}

/** 后端 oauth_device_code_poll 的返回结构（DeviceCodePoll，按 status 区分） */
type DeviceCodePoll =
  | { status: "pending" }
  | { status: "slowdown" }
  | {
      status: "success";
      refresh_token: string;
      access_token: string;
      expires_in: number;
      email: string | null;
      display_name: string | null;
    };

/** 设备码轮询过程中的界面状态，决定提示文案 */
type PollStatus = "idle" | "waiting" | "slow" | "saving";

/** IMAP/SMTP 分项测试结果，密码流程与设备码流程共用同一套展示 */
function TestResultRows({ result, receivingLabel }: { result: ConnectionTestResult; receivingLabel: string }) {
  const { t } = useTranslation();
  return (
    <div className="connection-test-result">
      <div className={`test-row ${result.imap_ok ? "ok" : "fail"}`}>
        {result.imap_ok
          ? <LuCircleCheck size={14} />
          : <LuCircleX size={14} />}
        <span className="test-label">{receivingLabel}</span>
        <span className="test-detail">
          {result.imap_ok
            ? t("account.testFolderCount", { count: result.folder_count })
            : result.imap_error || t("account.testFailed")}
        </span>
      </div>
      <div className={`test-row ${result.smtp_ok ? "ok" : "fail"}`}>
        {result.smtp_ok
          ? <LuCircleCheck size={14} />
          : <LuCircleX size={14} />}
        <span className="test-label">SMTP</span>
        <span className="test-detail">
          {result.smtp_ok
            ? t("account.testOk")
            : result.smtp_error || t("account.testFailed")}
        </span>
      </div>
    </div>
  );
}

export function AddAccountDialog({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const { addAccount, connectAndLoadFolders } = useMailStore();
  const [step, setStep] = useState<"provider" | "credentials" | "oauth" | "connecting">("provider");
  const [selectedProvider, setSelectedProvider] = useState<string>("");
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [displayName, setDisplayName] = useState("");
  /** 登录用户名：留空即与邮箱地址相同；共享邮箱场景填主账户登录名 */
  const [username, setUsername] = useState("");
  const [imapHost, setImapHost] = useState("");
  const [imapPort, setImapPort] = useState("993");
  /** POP3 收信服务器：与 IMAP 字段各存一份，切换服务商时不会互相覆盖 */
  const [pop3Host, setPop3Host] = useState("");
  const [pop3Port, setPop3Port] = useState("995");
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
  /** 当前服务商的 client_id，null 表示尚未配置；配置后设备码授权才能发起 */
  const [clientId, setClientId] = useState<string | null>(null);
  const [clientIdDraft, setClientIdDraft] = useState("");
  /** 设备码授权进行中（发起授权、轮询、保存账户任一环节），用于禁用按钮 */
  const [oauthBusy, setOauthBusy] = useState(false);
  const [deviceInfo, setDeviceInfo] = useState<DeviceCodeInfo | null>(null);
  const [pollStatus, setPollStatus] = useState<PollStatus>("idle");
  /** 授权成功但连接测试没通过时暂存账户，供用户重试验证后再保存 */
  const [pendingAccount, setPendingAccount] = useState<MailAccount | null>(null);
  /** 共享邮箱地址：授权登录身份来自 token，这里只填要访问的共享地址，留空即本人邮箱 */
  const [sharedAddress, setSharedAddress] = useState("");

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
  const isPop3 = selectedProvider === "pop3";
  const customValid =
    (!isCustom && !isPop3) ||
    (isCustom && !!imapHost.trim() && !!smtpHost.trim()) ||
    (isPop3 && !!pop3Host.trim() && !!smtpHost.trim());
  /** 当前预设对应的 OAuth2 服务商；自定义账户与密码账户为 null */
  const oauthProvider =
    presets.find((p) => p.account_type === selectedProvider)?.oauth_provider ?? null;

  const formKey = useMemo(
    () =>
      [
        selectedProvider,
        email,
        password,
        displayName,
        username,
        imapHost.trim(),
        imapPort,
        pop3Host.trim(),
        pop3Port,
        smtpHost.trim(),
        smtpPort,
        useSsl ? "1" : "0",
      ].join("\u0000"),
    [
      selectedProvider,
      email,
      password,
      displayName,
      username,
      imapHost,
      imapPort,
      pop3Host,
      pop3Port,
      smtpHost,
      smtpPort,
      useSsl,
    ]
  );

  /** 用后端 add_xxx_account 命令构造账户对象：它只拼参数不落库，正好拿来喂给连接测试 */
  const buildAccount = async (): Promise<MailAccount> => {
    const cmd = `add_${selectedProvider}_account`;
    // POP3 账户的收信与发信是两套协议：POP3 主机端口单独传，SMTP 与 IMAP 账户共用同一组参数
    if (isPop3) {
      return await invoke<MailAccount>(cmd, {
        email,
        password,
        displayName: displayName || email,
        pop3Host: pop3Host.trim(),
        pop3Port: Number(pop3Port) || 995,
        smtpHost: smtpHost.trim(),
        smtpPort: Number(smtpPort) || 465,
        useSsl,
        username: username.trim() || null,
      });
    }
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
          username: username.trim() || null,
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

  /** 账户已验证通过后的落库动作：保存 + 拉取文件夹，两者都走 store 现成方法 */
  const saveVerifiedAccount = async (account: MailAccount) => {
    await addAccount(account);
    try {
      await connectAndLoadFolders(account);
    } catch (folderErr) {
      console.warn("Failed to fetch folders; the account was saved:", folderErr);
    }
    onClose();
  };

  /** 先测收发再落库：测试失败时把账户留到 pendingAccount，让用户能重试而不必重新授权 */
  const verifyAndSave = async (account: MailAccount) => {
    const result = await invoke<ConnectionTestResult>("test_account_connection", { account });
    setTestResult(result);
    if (!result.imap_ok || !result.smtp_ok) {
      setPendingAccount(account);
      setError(t("account.oauthTestFailed"));
      return;
    }
    await saveVerifiedAccount(account);
  };

  const handleSave = async () => {
    // 双重保险：只有「测试通过且表单没被改过」才允许保存
    if (!testedAccount || testedKey !== formKey) return;
    setLoading(true);
    setError(null);
    setStep("connecting");
    try {
      await saveVerifiedAccount(testedAccount);
    } catch (e) {
      setError(String(e));
      setStep("credentials");
    } finally {
      setLoading(false);
    }
  };

  const resetOauth = () => {
    setDeviceInfo(null);
    setPollStatus("idle");
    setPendingAccount(null);
    setTestResult(null);
    setError(null);
    setSharedAddress("");
    // 换服务商时必须清掉上一家的 client_id，否则重新读取完成前会显示旧值、
    // 让用户拿错误的 client_id 发起授权
    setClientId(null);
    setClientIdDraft("");
  };

  /** 进入 OAuth2 授权步骤时读取当前服务商已配置的 client_id，没配就先让用户填 */
  useEffect(() => {
    if (step !== "oauth" || !oauthProvider) return;
    invoke<string | null>("get_oauth_client_id", { provider: oauthProvider })
      .then(setClientId)
      .catch((e) => setError(String(e)));
  }, [step, oauthProvider]);

  const handleSaveClientId = async () => {
    const value = clientIdDraft.trim();
    if (!value || !oauthProvider) return;
    setOauthBusy(true);
    setError(null);
    try {
      await invoke("set_oauth_client_id", { provider: oauthProvider, clientId: value });
      setClientId(value);
      setClientIdDraft("");
    } catch (e) {
      setError(String(e));
    } finally {
      setOauthBusy(false);
    }
  };

  const handleStartDeviceCode = async () => {
    if (!oauthProvider) return;
    setOauthBusy(true);
    setError(null);
    setTestResult(null);
    setPendingAccount(null);
    try {
      const info = await invoke<DeviceCodeInfo>("oauth_device_code_start", {
        provider: oauthProvider,
      });
      setDeviceInfo(info);
      setPollStatus("waiting");
    } catch (e) {
      setError(String(e));
    } finally {
      setOauthBusy(false);
    }
  };

  /** 授权成功：用 token 里带回的邮箱构造账户，验证收发后落库 */
  const completeAuthorization = async (poll: Extract<DeviceCodePoll, { status: "success" }>) => {
    // 先清掉设备码，轮询副作用随之停止，避免成功后再次进入本函数
    setDeviceInfo(null);
    const address = poll.email?.trim();
    if (!address) {
      setPollStatus("idle");
      setError(t("account.oauthMissingEmail"));
      return;
    }
    setPollStatus("saving");
    setOauthBusy(true);
    try {
      // 服务商决定落库时的账户类型：微软按 Outlook / Exchange 分，Google 走 Gmail
      const accountCommand =
        oauthProvider === "google"
          ? "add_gmail_oauth_account"
          : selectedProvider === "exchange"
            ? "add_exchange_account"
            : "add_microsoft_account";
      // 共享邮箱：token 里的邮箱是登录身份，填了共享地址才把地址与身份拆开；
      // 没填则两个参数一致，落库结果与老行为完全相同。
      const shared = sharedAddress.trim();
      const account = await invoke<MailAccount>(accountCommand, {
        email: shared || address,
        refreshToken: poll.refresh_token,
        displayName: poll.display_name?.trim() || shared || address,
        username: shared ? address : null,
      });
      await verifyAndSave(account);
    } catch (e) {
      setError(String(e));
    } finally {
      setOauthBusy(false);
      setPollStatus("idle");
    }
  };

  /**
   * 设备码轮询：按后端给的 interval 拉取授权结果，pending 继续、slowdown 拉长间隔、success 收尾。
   * 用 cancelled 标记保证退出该步骤后不再回调，避免在已关闭的对话框上改状态。
   */
  useEffect(() => {
    if (step !== "oauth" || !deviceInfo || !oauthProvider) return;
    let cancelled = false;
    let delay = Math.max(deviceInfo.interval || 5, 1);

    const poll = async (): Promise<void> => {
      await new Promise((resolve) => setTimeout(resolve, delay * 1000));
      if (cancelled) return;
      try {
        const result = await invoke<DeviceCodePoll>("oauth_device_code_poll", {
          provider: oauthProvider,
          deviceCode: deviceInfo.device_code,
        });
        if (cancelled) return;
        if (result.status === "pending") {
          await poll();
          return;
        }
        if (result.status === "slowdown") {
          delay += 5;
          setPollStatus("slow");
          await poll();
          return;
        }
        await completeAuthorization(result);
      } catch (e) {
        if (cancelled) return;
        setDeviceInfo(null);
        setPollStatus("idle");
        setError(String(e));
      }
    };

    void poll();
    return () => {
      cancelled = true;
    };
    // 只按 step/deviceInfo 重启轮询：completeAuthorization 每次渲染都是新函数，不能进依赖
  }, [step, deviceInfo]);

  const handleOpenVerification = () => {
    if (!deviceInfo) return;
    openUrl(deviceInfo.verification_uri).catch(() => {
      window.open(deviceInfo.verification_uri, "_blank");
    });
  };

  const handleRetrySave = async () => {
    if (!pendingAccount) return;
    setOauthBusy(true);
    setError(null);
    try {
      await verifyAndSave(pendingAccount);
    } catch (e) {
      setError(String(e));
    } finally {
      setOauthBusy(false);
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
                onClick={() => {
                  setSelectedProvider(p.account_type);
                  resetOauth();
                  // OAuth2 服务商没有密码可填，直接进设备码授权步骤
                  setStep(p.auth_type === "oauth2" ? "oauth" : "credentials");
                }}
              >
                {p.name}
              </button>
            ))}
            <button className="provider-btn custom" onClick={() => { setSelectedProvider("custom"); resetOauth(); setStep("credentials"); }}>
              {t("account.custom")}
            </button>
            <button className="provider-btn custom" onClick={() => { setSelectedProvider("pop3"); resetOauth(); setStep("credentials"); }}>
              {t("account.pop3")}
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
            {(isCustom || isPop3) && (
              <>
                <label>
                  {t("account.loginUsername")}
                  <input
                    type="text"
                    value={username}
                    onChange={(e) => setUsername(e.target.value)}
                    placeholder={email || "name@example.com"}
                    disabled={loading}
                  />
                </label>
                <p className="hint">{t("account.loginUsernameHint")}</p>
              </>
            )}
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
              </>
            )}
            {isPop3 && (
              <>
                <label>
                  {t("account.pop3Host")}
                  <input type="text" value={pop3Host} onChange={(e) => setPop3Host(e.target.value)} placeholder="pop3.example.com" disabled={loading} />
                </label>
                <label>
                  {t("account.pop3Port")}
                  <input type="number" value={pop3Port} onChange={(e) => setPop3Port(e.target.value)} disabled={loading} />
                </label>
                <p className="hint">{t("account.pop3Hint")}</p>
              </>
            )}
            {(isCustom || isPop3) && (
              <>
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

            {testResult && <TestResultRows result={testResult} receivingLabel={isPop3 ? "POP3" : "IMAP"} />}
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

        {step === "oauth" && (
          <div className="credentials-form">
            <p className="hint">
              {t(
                selectedProvider === "exchange"
                  ? "account.oauthTitleExchange"
                  : oauthProvider === "google"
                    ? "account.oauthTitleGmail"
                    : "account.oauthTitle"
              )}
            </p>
            {selectedProvider === "exchange" && (
              <p className="hint">{t("account.exchangeOnPremHint")}</p>
            )}

            <label>
              {t("account.sharedAddress")}
              <input
                type="email"
                value={sharedAddress}
                onChange={(e) => setSharedAddress(e.target.value)}
                placeholder="shared@company.com"
                disabled={oauthBusy || !!deviceInfo}
              />
            </label>
            <p className="hint">{t("account.sharedAddressHint")}</p>

            {clientId === null && (
              <>
                <p className="hint">
                  {t(oauthProvider === "google" ? "account.oauthClientIdHintGoogle" : "account.oauthClientIdHint")}
                </p>
                <label>
                  {t(oauthProvider === "google" ? "account.oauthClientIdGoogle" : "account.oauthClientId")}
                  <input
                    type="text"
                    value={clientIdDraft}
                    onChange={(e) => setClientIdDraft(e.target.value)}
                    placeholder="00000000-0000-0000-0000-000000000000"
                    disabled={oauthBusy}
                  />
                </label>
              </>
            )}

            {deviceInfo && (
              <>
                <p className="hint">{t("account.oauthUserCodeHint")}</p>
                <div className="oauth-code">{deviceInfo.user_code}</div>
                <p className="hint">
                  {t("account.oauthExpiresIn", { minutes: Math.round(deviceInfo.expires_in / 60) })}
                </p>
              </>
            )}

            {pollStatus === "waiting" && <p className="hint">{t("account.oauthWaiting")}</p>}
            {pollStatus === "slow" && <p className="hint">{t("account.oauthSlowDown")}</p>}
            {pollStatus === "saving" && <p className="hint">{t("account.oauthSuccess")}</p>}

            {testResult && <TestResultRows result={testResult} receivingLabel="IMAP" />}
            {error && <p className="error">{error}</p>}

            <div className="form-actions">
              <button onClick={() => setStep("provider")} disabled={oauthBusy}>
                <LuArrowLeft size={13} /> {t("account.cancel")}
              </button>
              {clientId === null && (
                <button onClick={handleSaveClientId} disabled={oauthBusy || !clientIdDraft.trim()}>
                  {t("account.oauthClientIdSave")}
                </button>
              )}
              {clientId !== null && !deviceInfo && !pendingAccount && (
                <button onClick={handleStartDeviceCode} disabled={oauthBusy}>
                  {oauthBusy
                    ? t("app.loading")
                    : t(oauthProvider === "google" ? "account.oauthStartGoogle" : "account.oauthStart")}
                </button>
              )}
              {deviceInfo && (
                <>
                  <button onClick={handleStartDeviceCode} disabled={oauthBusy}>
                    {t("account.oauthRestart")}
                  </button>
                  <button onClick={handleOpenVerification}>
                    {t("account.oauthOpenBrowser")}
                  </button>
                </>
              )}
              {pendingAccount && (
                <button onClick={handleRetrySave} disabled={oauthBusy}>
                  {t("account.oauthRetryTest")}
                </button>
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}