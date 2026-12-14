import { useState, useEffect } from "react";
import { useTranslation } from "react-i18next";
import { LuX } from "react-icons/lu";
import { invoke } from "@tauri-apps/api/core";
import {
  useMailStore, MailAccount, MailRule, MailLabel, FolderMapping, VirtualFolder,
  AutoReplyConfig, RuleActionKey, RuleCondition, RuleField, RuleOperator, AiConfig,
} from "../../stores/mailStore";
import { useSettingsStore, SYNC_INTERVAL_OPTIONS } from "../../stores/settingsStore";
import { useAppLockStore } from "../../stores/appLockStore";
import { PIN_MAX_LENGTH, checkPin, sanitizePin } from "../../utils/appLock";
import { NotificationScope } from "../../utils/notifications";
import { normalizeRemoteImagesPolicy } from "../../utils/remoteImages";
import { MAX_CUSTOM_THEMES, parseThemeFile } from "../../utils/theme";
import { open } from "@tauri-apps/plugin-dialog";
import { SUPPORTED_LANGUAGES } from "../../i18n/languages";
import {
  SHORTCUT_ACTIONS,
  ShortcutAction,
  bindingFromEvent,
  findConflict,
  formatBinding,
} from "../../utils/shortcuts";

/** 选项卡定义。内容太长时平铺会让用户一路滚，分类后每屏只看一类。 */
const SETTINGS_TABS = [
  { id: "appearance", label: "settings.appearance" },
  { id: "general", label: "settings.general" },
  { id: "notifications", label: "settings.notifications" },
  { id: "remoteImages", label: "settings.remoteImages" },
  { id: "shortcuts", label: "settings.shortcuts" },
  { id: "appLock", label: "settings.appLock" },
  { id: "microsoft", label: "settings.microsoftAuth" },
  { id: "google", label: "settings.googleAuth" },
  { id: "signature", label: "settings.signature" },
  { id: "rules", label: "settings.rules" },
  { id: "labels", label: "settings.labels" },
  { id: "virtualFolders", label: "settings.virtualFolders" },
  { id: "folderMapping", label: "settings.folderMapping" },
  { id: "autoReply", label: "settings.autoReplyTab" },
  { id: "ai", label: "settings.aiTab" },
] as const;

type SettingsTabId = (typeof SETTINGS_TABS)[number]["id"];

/** 同步间隔挡位与文案的映射，顺序即下拉框顺序 */
const SYNC_INTERVAL_LABELS: Record<number, string> = {
  30000: "settings.syncIntervalOptions.realtime",
  300000: "settings.syncIntervalOptions.m5",
  900000: "settings.syncIntervalOptions.m15",
  1800000: "settings.syncIntervalOptions.m30",
  0: "settings.syncIntervalOptions.manual",
};

export function SettingsDialog({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const {
    accounts, listRules, saveRule, deleteRule, getFolderMapping, saveFolderMapping, folders,
    getAutoReplyConfig, saveAutoReplyConfig,
    getAiConfig, saveAiConfig,
    labels, loadLabels, saveLabel, deleteLabel,
    virtualFolders, loadVirtualFolders, saveVirtualFolder, deleteVirtualFolder,
  } = useMailStore();
  const {
    locale, theme, signatures, syncIntervalMs, defaultHtmlMode, closeToTray,
    threadView, listDensity,
    customThemes, activeCustomThemeId,
    setLocale, setTheme, setSignature, removeSignature,
    setSyncInterval, setDefaultHtmlMode, setCloseToTray,
    setThreadView, setListDensity,
    addCustomTheme, removeCustomTheme, setActiveCustomTheme,
  } = useSettingsStore();
  const [activeTab, setActiveTab] = useState<SettingsTabId>("appearance");
  const [selectedAccountId, setSelectedAccountId] = useState<string>(
    accounts.length > 0 ? accounts[0].id : ""
  );
  const [sigContent, setSigContent] = useState<string>(() => {
    if (accounts.length === 0) return "";
    const existing = signatures.find((s) => s.accountId === accounts[0].id);
    return existing?.content || "";
  });
  const [themeNotice, setThemeNotice] = useState<{ ok: boolean; text: string } | null>(null);
  /**
   * 桌面小组件的开关状态。
   *
   * 权威状态在后端（窗口是否真的开着），这里只做回填与展示：
   * 托盘菜单也能改它，若只存前端就会和托盘勾选态打架。
   */
  const [widgetVisible, setWidgetVisible] = useState(false);

  useEffect(() => {
    void invoke<boolean>("get_widget_visible")
      .then(setWidgetVisible)
      .catch(() => {});
  }, []);

  const handleWidgetVisible = async (visible: boolean) => {
    // 先动开关再发命令：失败时回滚，避免界面与窗口状态长时间不一致
    setWidgetVisible(visible);
    try {
      await invoke("set_widget_visible", { visible });
    } catch (error) {
      setWidgetVisible(!visible);
      useMailStore
        .getState()
        .showToast(t("toast.widgetToggleFailed", { error: String(error) }), "error");
    }
  };

  /**
   * 导入主题文件：选文件 → 后端读文本 → 前端纯函数解析 → 落 store 并启用。
   *
   * 解析失败要区分具体原因（JSON 语法 / 缺字段 / 颜色写错），否则用户只知道「导入失败」，
   * 手里那份文件改哪儿全靠猜。
   */
  const handleImportTheme = async () => {
    const picked = await open({
      multiple: false,
      directory: false,
      filters: [{ name: "JSON", extensions: ["json"] }],
    }).catch(() => null);
    if (typeof picked !== "string") return;
    let raw: string;
    try {
      raw = await invoke<string>("read_theme_file", { path: picked });
    } catch (err) {
      const message = String(err);
      setThemeNotice({
        ok: false,
        text: message.includes("theme_file_too_large")
          ? t("settings.themeFileTooLarge")
          : message.includes("theme_file_not_found")
            ? t("settings.themeFileNotFound")
            : t("settings.themeFileUnreadable"),
      });
      return;
    }
    const result = parseThemeFile(raw);
    if (!result.ok) {
      setThemeNotice({ ok: false, text: t(`settings.themeIssue.${result.issue}`) });
      return;
    }
    const id = addCustomTheme(result.theme);
    if (!id) {
      setThemeNotice({ ok: false, text: t("settings.themeLimit", { max: MAX_CUSTOM_THEMES }) });
      return;
    }
    setThemeNotice({ ok: true, text: t("settings.themeImported", { name: result.theme.name }) });
  };

  const handleAccountChange = (accountId: string) => {
    setSelectedAccountId(accountId);
    const existing = signatures.find((s) => s.accountId === accountId);
    setSigContent(existing?.content || "");
  };

  const handleSaveSignature = () => {
    if (!selectedAccountId) return;
    if (sigContent.trim()) {
      setSignature(selectedAccountId, sigContent.trim());
    } else {
      removeSignature(selectedAccountId);
    }
  };

  return (
    <div className="dialog-overlay" onClick={onClose}>
      <div className="dialog-content settings-dialog" onClick={(e) => e.stopPropagation()}>
        <div className="dialog-header">
          <h3>{t("settings.title")}</h3>
          <button onClick={onClose}><LuX size={15} /></button>
        </div>
        <div className="settings-layout">
          <nav className="settings-tabs">
            {SETTINGS_TABS.map((tab) => (
              <button
                key={tab.id}
                className={`settings-tab${activeTab === tab.id ? " active" : ""}`}
                onClick={() => setActiveTab(tab.id)}
              >
                {t(tab.label)}
              </button>
            ))}
          </nav>
          <div className="settings-panel">
            {activeTab === "appearance" && (
              <section className="settings-section">
                <div className="settings-row">
                  <label>{t("settings.language")}</label>
                  <select value={locale} onChange={(e) => setLocale(e.target.value)}>
                    {SUPPORTED_LANGUAGES.map((language) => (
                      <option key={language.code} value={language.code}>
                        {language.label}
                      </option>
                    ))}
                  </select>
                </div>
                <div className="settings-row">
                  <label>{t("settings.theme")}</label>
                  <select
                    value={theme}
                    onChange={(e) => {
                      // 选内置主题即退出自定义主题，否则下拉框点了没反应
                      setTheme(e.target.value as "light" | "dark" | "system");
                      setActiveCustomTheme(null);
                    }}
                  >
                    <option value="system">{t("settings.system")}</option>
                    <option value="light">{t("settings.light")}</option>
                    <option value="dark">{t("settings.dark")}</option>
                  </select>
                </div>
                <div className="settings-row">
                  <label>{t("settings.customTheme")}</label>
                  <select
                    value={activeCustomThemeId ?? ""}
                    onChange={(e) => setActiveCustomTheme(e.target.value || null)}
                  >
                    <option value="">{t("settings.customThemeNone")}</option>
                    {customThemes.map((item) => (
                      <option key={item.id} value={item.id}>{item.name}</option>
                    ))}
                  </select>
                </div>
                <div className="settings-row">
                  <label>{t("settings.themeFile")}</label>
                  <div className="settings-actions">
                    <button
                      type="button"
                      className="settings-action-btn"
                      onClick={() => void handleImportTheme()}
                    >
                      {t("settings.importTheme")}
                    </button>
                    {activeCustomThemeId && (
                      <button
                        type="button"
                        className="settings-action-btn"
                        onClick={() => {
                          removeCustomTheme(activeCustomThemeId);
                          setThemeNotice(null);
                        }}
                      >
                        {t("settings.removeTheme")}
                      </button>
                    )}
                  </div>
                </div>
                {themeNotice && (
                  <p className={themeNotice.ok ? "settings-hint" : "settings-hint-error"}>
                    {themeNotice.text}
                  </p>
                )}
                <div className="settings-row">
                  <label>{t("settings.viewMode")}</label>
                  <select
                    value={threadView ? "thread" : "list"}
                    onChange={(e) => setThreadView(e.target.value === "thread")}
                  >
                    <option value="thread">{t("mail.threadView")}</option>
                    <option value="list">{t("mail.listView")}</option>
                  </select>
                </div>
                <div className="settings-row">
                  <label>{t("settings.listDensity")}</label>
                  <select
                    value={listDensity}
                    onChange={(e) => setListDensity(e.target.value as "compact" | "comfortable")}
                  >
                    <option value="compact">{t("settings.compact")}</option>
                    <option value="comfortable">{t("settings.comfortable")}</option>
                  </select>
                </div>
              </section>
            )}

            {activeTab === "general" && (
              <section className="settings-section">
                <div className="settings-row">
                  <label>{t("settings.syncInterval")}</label>
                  <select
                    value={syncIntervalMs}
                    onChange={(e) => setSyncInterval(Number(e.target.value))}
                  >
                    {SYNC_INTERVAL_OPTIONS.map((ms) => (
                      <option key={ms} value={ms}>{t(SYNC_INTERVAL_LABELS[ms])}</option>
                    ))}
                  </select>
                </div>
                <div className="settings-row">
                  <label>{t("settings.defaultEditor")}</label>
                  <select
                    value={defaultHtmlMode ? "html" : "plain"}
                    onChange={(e) => setDefaultHtmlMode(e.target.value === "html")}
                  >
                    <option value="plain">{t("compose.plainText")}</option>
                    <option value="html">{t("compose.richText")}</option>
                  </select>
                </div>
                <div className="settings-row">
                  <label>{t("settings.closeToTray")}</label>
                  <input
                    type="checkbox"
                    checked={closeToTray}
                    onChange={(e) => setCloseToTray(e.target.checked)}
                  />
                </div>
                <div className="settings-row">
                  <label>{t("settings.desktopWidget")}</label>
                  <input
                    type="checkbox"
                    checked={widgetVisible}
                    onChange={(e) => void handleWidgetVisible(e.target.checked)}
                  />
                </div>
              </section>
            )}

            {activeTab === "remoteImages" && (
              <section className="settings-section">
                <RemoteImagesSection />
              </section>
            )}

            {activeTab === "notifications" && (
              <section className="settings-section">
                <NotificationsSection accounts={accounts} />
              </section>
            )}

            {activeTab === "shortcuts" && (
              <section className="settings-section">
                <ShortcutsSection />
              </section>
            )}

            {activeTab === "appLock" && (
              <section className="settings-section">
                <AppLockSection />
              </section>
            )}

            {activeTab === "microsoft" && (
              <section className="settings-section">
                <OAuthAuthSection t={t} provider="microsoft" />
              </section>
            )}

            {activeTab === "google" && (
              <section className="settings-section">
                <OAuthAuthSection t={t} provider="google" />
              </section>
            )}

            {activeTab === "signature" && (
              <section className="settings-section">
                {accounts.length > 0 ? (
                  <>
                    <div className="settings-row">
                      <label>{t("account.selectProvider")}</label>
                      <select
                        value={selectedAccountId}
                        onChange={(e) => handleAccountChange(e.target.value)}
                      >
                        {accounts.map((acc) => (
                          <option key={acc.id} value={acc.id}>
                            {acc.display_name || acc.email_address}
                          </option>
                        ))}
                      </select>
                    </div>
                    <textarea
                      className="signature-editor"
                      value={sigContent}
                      onChange={(e) => setSigContent(e.target.value)}
                      placeholder={t("settings.signaturePlaceholder")}
                      rows={8}
                    />
                    <button className="save-sig-btn" onClick={handleSaveSignature}>
                      {t("settings.saveSignature")}
                    </button>
                  </>
                ) : (
                  <p className="settings-hint">{t("sidebar.addAccount")}</p>
                )}
              </section>
            )}

            {activeTab === "rules" && (
              <section className="settings-section">
                {accounts.length > 0 ? (
                  <RulesManager
                    accounts={accounts}
                    folders={folders}
                    labels={labels}
                    listRules={listRules}
                    saveRule={saveRule}
                    deleteRule={deleteRule}
                    t={t}
                  />
                ) : (
                  <p className="settings-hint">{t("sidebar.addAccount")}</p>
                )}
              </section>
            )}

            {activeTab === "labels" && (
              <section className="settings-section">
                <LabelsManager
                  labels={labels}
                  loadLabels={loadLabels}
                  saveLabel={saveLabel}
                  deleteLabel={deleteLabel}
                  t={t}
                />
              </section>
            )}

            {activeTab === "virtualFolders" && (
              <section className="settings-section">
                <VirtualFolderManager
                  accounts={accounts}
                  labels={labels}
                  virtualFolders={virtualFolders}
                  loadVirtualFolders={loadVirtualFolders}
                  saveVirtualFolder={saveVirtualFolder}
                  deleteVirtualFolder={deleteVirtualFolder}
                  t={t}
                />
              </section>
            )}

            {activeTab === "folderMapping" && (
              <section className="settings-section">
                {accounts.length > 0 ? (
                  <FolderMappingManager
                    accounts={accounts}
                    folders={folders}
                    getFolderMapping={getFolderMapping}
                    saveFolderMapping={saveFolderMapping}
                    t={t}
                  />
                ) : (
                  <p className="settings-hint">{t("sidebar.addAccount")}</p>
                )}
              </section>
            )}

            {activeTab === "autoReply" && (
              <section className="settings-section">
                {accounts.length > 0 ? (
                  <AutoReplyManager
                    accounts={accounts}
                    getAutoReplyConfig={getAutoReplyConfig}
                    saveAutoReplyConfig={saveAutoReplyConfig}
                    t={t}
                  />
                ) : (
                  <p className="settings-hint">{t("sidebar.addAccount")}</p>
                )}
              </section>
            )}
            {activeTab === "ai" && (
              <section className="settings-section">
                <AiSettingsManager
                  getAiConfig={getAiConfig}
                  saveAiConfig={saveAiConfig}
                  t={t}
                />
              </section>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}

/**
 * 标签管理：全局标签，不按账户隔离。
 *
 * 标签是纯本地分类，增删只影响本地关联；删除标签会连带清掉所有邮件上的该标签，
 * 因此删除按钮不弹二次确认以外的额外提示——列表里立刻消失就是最直接的反馈。
 */
function LabelsManager({ labels, loadLabels, saveLabel, deleteLabel, t }: {
  labels: MailLabel[];
  loadLabels: () => Promise<void>;
  saveLabel: (label: MailLabel) => Promise<boolean>;
  deleteLabel: (labelId: string) => Promise<void>;
  t: (key: string) => string;
}) {
  const [newName, setNewName] = useState("");
  // 默认色与侧边栏徽章的主色一致，用户不改颜色时也能和其他标签区分开
  const [newColor, setNewColor] = useState("#4a90d9");
  const [busy, setBusy] = useState(false);

  // 打开设置时刷新一次，避免在其他窗口改了标签后这里显示旧数据
  useEffect(() => {
    void loadLabels();
  }, [loadLabels]);

  const handleAdd = async () => {
    const name = newName.trim();
    if (!name) return;
    setBusy(true);
    const ok = await saveLabel({ id: crypto.randomUUID(), name, color: newColor });
    setBusy(false);
    if (ok) setNewName("");
  };

  return (
    <div className="labels-manager">
      <p className="settings-hint">{t("settings.labelsHint")}</p>
      {labels.length === 0 ? (
        <p className="settings-hint">{t("settings.labelsEmpty")}</p>
      ) : (
        <div className="settings-label-list">
          {labels.map((label) => (
            <div key={label.id} className="settings-label-item">
              <input
                type="color"
                className="label-color-input"
                value={label.color || "#4a90d9"}
                title={t("settings.labelColor")}
                onChange={(e) => void saveLabel({ ...label, color: e.target.value })}
              />
              <input
                className="settings-label-name"
                defaultValue={label.name}
                title={t("settings.labelNamePlaceholder")}
                onBlur={(e) => {
                  const next = e.target.value.trim();
                  // 清空或未改动时回落到原名，避免把标签改成空名称被后端拒绝
                  if (!next || next === label.name) {
                    e.target.value = label.name;
                    return;
                  }
                  void saveLabel({ ...label, name: next });
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter") e.currentTarget.blur();
                }}
              />
              <button
                className="settings-label-delete"
                title={t("settings.labelDelete")}
                onClick={() => void deleteLabel(label.id)}
              >
                <LuX size={12} />
              </button>
            </div>
          ))}
        </div>
      )}
      <div className="label-add-form">
        <input
          type="color"
          className="label-color-input"
          value={newColor}
          title={t("settings.labelColor")}
          onChange={(e) => setNewColor(e.target.value)}
        />
        <input
          type="text"
          value={newName}
          onChange={(e) => setNewName(e.target.value)}
          placeholder={t("settings.labelNamePlaceholder")}
          onKeyDown={(e) => {
            if (e.key === "Enter") void handleAdd();
          }}
        />
        <button onClick={() => void handleAdd()} disabled={!newName.trim() || busy}>+</button>
      </div>
    </div>
  );
}

/**
 * 虚拟文件夹管理：只存筛选条件，不存邮件 ID，查询时实时求值。
 *
 * 新建与编辑共用同一份草稿，避免列表里塞满一堆输入框；条件之间是「且」的关系，
 * 全不勾时等价于「全部邮件」，界面上要把这一点写清楚，否则用户会以为视图坏了。
 */
function VirtualFolderManager({
  accounts, labels, virtualFolders, loadVirtualFolders, saveVirtualFolder, deleteVirtualFolder, t,
}: {
  accounts: MailAccount[];
  labels: MailLabel[];
  virtualFolders: VirtualFolder[];
  loadVirtualFolders: () => Promise<void>;
  saveVirtualFolder: (folder: VirtualFolder) => Promise<boolean>;
  deleteVirtualFolder: (folderId: string) => Promise<void>;
  t: (key: string) => string;
}) {
  /** 新建时的默认草稿：全不勾即「全部账户 · 全部邮件」。 */
  const blankDraft = (): VirtualFolder => ({
    id: "",
    name: "",
    account_id: null,
    inbox_only: false,
    unread_only: false,
    flagged_only: false,
    has_attachments_only: false,
    label_id: null,
    keyword: "",
  });
  const [draft, setDraft] = useState<VirtualFolder | null>(null);
  const [busy, setBusy] = useState(false);

  // 打开设置时刷新一次，避免在其他窗口改了视图后这里显示旧数据
  useEffect(() => {
    void loadVirtualFolders();
  }, [loadVirtualFolders]);

  const patch = (next: Partial<VirtualFolder>) =>
    setDraft((d) => (d ? { ...d, ...next } : d));

  const handleSave = async () => {
    if (!draft) return;
    const name = draft.name.trim();
    if (!name) return;
    setBusy(true);
    const ok = await saveVirtualFolder({
      ...draft,
      // 新建时生成 id；编辑时沿用原 id，后端按 id 覆盖
      id: draft.id || crypto.randomUUID(),
      name,
      keyword: draft.keyword.trim(),
    });
    setBusy(false);
    if (ok) setDraft(null);
  };

  return (
    <div className="virtual-folder-manager">
      <p className="settings-hint">{t("settings.virtualFoldersHint")}</p>

      {virtualFolders.length === 0 && !draft && (
        <p className="settings-hint">{t("settings.virtualFoldersEmpty")}</p>
      )}

      {virtualFolders.length > 0 && (
        <div className="settings-label-list">
          {virtualFolders.map((folder) => (
            <div key={folder.id} className="settings-label-item">
              <span className="virtual-folder-name">{folder.name}</span>
              <span className="virtual-folder-summary">{virtualFolderSummary(folder, accounts, labels, t)}</span>
              <button
                className="virtual-folder-edit"
                onClick={() => setDraft({ ...folder })}
              >
                {t("settings.virtualFolderEdit")}
              </button>
              <button
                className="settings-label-delete"
                title={t("settings.virtualFolderDelete")}
                onClick={() => void deleteVirtualFolder(folder.id)}
              >
                <LuX size={12} />
              </button>
            </div>
          ))}
        </div>
      )}

      {draft ? (
        <div className="virtual-folder-form">
          <input
            type="text"
            value={draft.name}
            onChange={(e) => patch({ name: e.target.value })}
            placeholder={t("settings.virtualFolderNamePlaceholder")}
          />
          <label className="virtual-folder-field">
            <span>{t("settings.virtualFolderAccount")}</span>
            <select
              value={draft.account_id ?? ""}
              onChange={(e) => patch({ account_id: e.target.value || null })}
            >
              <option value="">{t("settings.virtualFolderAccountAll")}</option>
              {accounts.map((account) => (
                <option key={account.id} value={account.id}>
                  {account.display_name || account.email_address}
                </option>
              ))}
            </select>
          </label>
          <label className="virtual-folder-field">
            <span>{t("settings.virtualFolderLabel")}</span>
            <select
              value={draft.label_id ?? ""}
              onChange={(e) => patch({ label_id: e.target.value || null })}
            >
              <option value="">{t("settings.virtualFolderLabelNone")}</option>
              {labels.map((label) => (
                <option key={label.id} value={label.id}>
                  {label.name}
                </option>
              ))}
            </select>
          </label>
          <div className="virtual-folder-checks">
            <label>
              <input
                type="checkbox"
                checked={draft.inbox_only}
                onChange={(e) => patch({ inbox_only: e.target.checked })}
              />
              {t("settings.virtualFolderInboxOnly")}
            </label>
            <label>
              <input
                type="checkbox"
                checked={draft.unread_only}
                onChange={(e) => patch({ unread_only: e.target.checked })}
              />
              {t("settings.virtualFolderUnreadOnly")}
            </label>
            <label>
              <input
                type="checkbox"
                checked={draft.flagged_only}
                onChange={(e) => patch({ flagged_only: e.target.checked })}
              />
              {t("settings.virtualFolderFlaggedOnly")}
            </label>
            <label>
              <input
                type="checkbox"
                checked={draft.has_attachments_only}
                onChange={(e) => patch({ has_attachments_only: e.target.checked })}
              />
              {t("settings.virtualFolderAttachmentsOnly")}
            </label>
          </div>
          <input
            type="text"
            value={draft.keyword}
            onChange={(e) => patch({ keyword: e.target.value })}
            placeholder={t("settings.virtualFolderKeywordPlaceholder")}
            onKeyDown={(e) => {
              if (e.key === "Enter") void handleSave();
            }}
          />
          <div className="virtual-folder-actions">
            <button onClick={() => void handleSave()} disabled={!draft.name.trim() || busy}>
              {t("settings.virtualFolderSave")}
            </button>
            <button onClick={() => setDraft(null)} disabled={busy}>
              {t("settings.virtualFolderCancel")}
            </button>
          </div>
        </div>
      ) : (
        <div className="label-add-form">
          <button onClick={() => setDraft(blankDraft())}>+ {t("settings.virtualFolderNew")}</button>
        </div>
      )}
    </div>
  );
}

/** 把虚拟文件夹的条件压成一行摘要，列表里不用展开就能看出筛了什么。 */
function virtualFolderSummary(
  folder: VirtualFolder,
  accounts: MailAccount[],
  labels: MailLabel[],
  t: (key: string) => string,
): string {
  const parts: string[] = [];
  const account = folder.account_id ? accounts.find((a) => a.id === folder.account_id) : null;
  parts.push(account ? account.display_name || account.email_address : t("settings.virtualFolderAccountAll"));
  if (folder.inbox_only) parts.push(t("settings.virtualFolderInboxOnly"));
  if (folder.unread_only) parts.push(t("settings.virtualFolderUnreadOnly"));
  if (folder.flagged_only) parts.push(t("settings.virtualFolderFlaggedOnly"));
  if (folder.has_attachments_only) parts.push(t("settings.virtualFolderAttachmentsOnly"));
  if (folder.label_id) {
    const label = labels.find((l) => l.id === folder.label_id);
    if (label) parts.push(label.name);
  }
  if (folder.keyword.trim()) parts.push(folder.keyword.trim());
  return parts.join(" · ");
}

function RulesManager({ accounts, folders, labels, listRules, saveRule, deleteRule, t }: {
  accounts: { id: string; display_name: string; email_address: string }[];
  folders: { name: string; display_name: string }[];
  labels: MailLabel[];
  listRules: (accountId: string) => Promise<MailRule[]>;
  saveRule: (rule: MailRule) => Promise<void>;
  deleteRule: (ruleId: string) => Promise<void>;
  t: (key: string) => string;
}) {
  const [ruleAccountId, setRuleAccountId] = useState(accounts[0]?.id || "");
  const [rules, setRules] = useState<MailRule[]>([]);
  const [newConditions, setNewConditions] = useState<RuleCondition[]>([{ field: "subject", operator: "contains", value: "" }]);
  const [newAction, setNewAction] = useState<RuleActionKey>("mark-read");
  const [newActionValue, setNewActionValue] = useState("");

  useEffect(() => {
    if (ruleAccountId) listRules(ruleAccountId).then(setRules);
  }, [ruleAccountId]);

  const updateCondition = (index: number, patch: Partial<RuleCondition>) => {
    setNewConditions((prev) => prev.map((c, i) => (i === index ? { ...c, ...patch } : c)));
  };

  // 所有条件都必须有值：空条件会被后端判定为「不命中」，留着只会让用户以为规则生效了
  const conditionsReady = newConditions.length > 0 && newConditions.every((c) => c.value.trim() !== "");

  const handleAddRule = async () => {
    if (!conditionsReady) return;
    const rule: MailRule = {
      id: crypto.randomUUID(),
      account_id: ruleAccountId,
      conditions: newConditions.map((c) => ({ ...c, value: c.value.trim() })),
      action: newAction,
      action_value: newActionValue,
      enabled: true,
    };
    await saveRule(rule);
    setRules(await listRules(ruleAccountId));
    setNewConditions([{ field: "subject", operator: "contains", value: "" }]);
    setNewActionValue("");
  };

  const ruleSummary = (r: MailRule) => {
    const conditions = r.conditions
      .map((c) => `${t(`settings.ruleField.${c.field}`)} ${t(`settings.ruleOp.${c.operator}`)} "${c.value}"`)
      .join(` ${t("settings.ruleConditionsAnd")} `);
    const label = labels.find((l) => l.id === r.action_value);
    const actionText = `${t(`settings.ruleAction.${r.action}`)}${r.action === "move-to" ? ` ${r.action_value}` : ""}${r.action === "add-label" && label ? ` ${label.name}` : ""}`;
    return `${conditions} → ${actionText}`;
  };

  return (
    <div className="rules-manager">
      <select value={ruleAccountId} onChange={(e) => setRuleAccountId(e.target.value)}>
        {accounts.map((a) => <option key={a.id} value={a.id}>{a.display_name || a.email_address}</option>)}
      </select>
      <div className="rule-list">
        {rules.map((r) => (
          <div key={r.id} className="rule-item">
            <span>{ruleSummary(r)}</span>
            <button onClick={async () => { await deleteRule(r.id); setRules(await listRules(ruleAccountId)); }}><LuX size={12} /></button>
          </div>
        ))}
      </div>
      <div className="rule-add-form">
        {newConditions.map((condition, index) => (
          <div key={index} className="rule-condition-row">
            {index > 0 && <span className="rule-condition-join">{t("settings.ruleConditionsAnd")}</span>}
            <select value={condition.field} onChange={(e) => updateCondition(index, { field: e.target.value as RuleField })}>
              <option value="subject">{t("settings.ruleField.subject")}</option>
              <option value="from">{t("settings.ruleField.from")}</option>
              <option value="to">{t("settings.ruleField.to")}</option>
            </select>
            <select value={condition.operator} onChange={(e) => updateCondition(index, { operator: e.target.value as RuleOperator })}>
              <option value="contains">{t("settings.ruleOp.contains")}</option>
              <option value="equals">{t("settings.ruleOp.equals")}</option>
              <option value="startswith">{t("settings.ruleOp.startswith")}</option>
              <option value="endswith">{t("settings.ruleOp.endswith")}</option>
            </select>
            <input value={condition.value} onChange={(e) => updateCondition(index, { value: e.target.value })} placeholder={t("settings.ruleValuePlaceholder")} />
            <button
              onClick={() => setNewConditions((prev) => prev.filter((_, i) => i !== index))}
              disabled={newConditions.length <= 1}
              title={t("settings.ruleConditionRemove")}
            >
              <LuX size={12} />
            </button>
          </div>
        ))}
        <button onClick={() => setNewConditions((prev) => [...prev, { field: "subject", operator: "contains", value: "" }])}>
          + {t("settings.ruleConditionAdd")}
        </button>
        <select value={newAction} onChange={(e) => { setNewAction(e.target.value as RuleActionKey); setNewActionValue(""); }}>
          <option value="mark-read">{t("settings.ruleAction.mark-read")}</option>
          <option value="mark-flagged">{t("settings.ruleAction.mark-flagged")}</option>
          <option value="move-to">{t("settings.ruleAction.move-to")}</option>
          <option value="delete">{t("settings.ruleAction.delete")}</option>
          <option value="add-label">{t("settings.ruleAction.add-label")}</option>
        </select>
        {newAction === "move-to" && (
          <select value={newActionValue} onChange={(e) => setNewActionValue(e.target.value)}>
            <option value="">--</option>
            {folders.map((f) => <option key={f.name} value={f.name}>{f.display_name}</option>)}
          </select>
        )}
        {newAction === "add-label" && (
          <select value={newActionValue} onChange={(e) => setNewActionValue(e.target.value)}>
            <option value="">{t("settings.ruleLabelPlaceholder")}</option>
            {labels.map((l) => <option key={l.id} value={l.id}>{l.name}</option>)}
          </select>
        )}
        <button onClick={handleAddRule} disabled={!conditionsReady}>+</button>
      </div>
    </div>
  );
}

/**
 * 远程图片策略：全局三档 + 发件人级记忆列表。
 *
 * 记忆列表提供唯一的「撤销」入口——被设为始终拦截的发件人在邮件里
 * 不再显示横幅，只能从这里删除记忆回到跟随全局。
 */
function RemoteImagesSection() {
  const { t } = useTranslation();
  const { remoteImagesPolicy, setRemoteImagesPolicy } = useSettingsStore();
  const { remoteImageSenders, clearRemoteImageSender } = useMailStore();

  return (
    <>
      <div className="settings-row">
        <label>{t("settings.remoteImages")}</label>
        <select
          value={remoteImagesPolicy}
          onChange={(e) => setRemoteImagesPolicy(normalizeRemoteImagesPolicy(e.target.value))}
        >
          <option value="always">{t("settings.remoteImagesAlways")}</option>
          <option value="banner">{t("settings.remoteImagesBanner")}</option>
          <option value="block">{t("settings.remoteImagesBlock")}</option>
        </select>
      </div>
      <p className="settings-hint">{t("settings.remoteImagesHint")}</p>

      <h4>{t("settings.remoteImagesRemembered")}</h4>
      {remoteImageSenders.length === 0 ? (
        <p className="settings-hint">{t("settings.remoteImagesEmpty")}</p>
      ) : (
        <div className="settings-label-list">
          {remoteImageSenders.map((sender) => (
            <div key={sender.address} className="settings-label-item">
              <span className="virtual-folder-name">{sender.address}</span>
              <span className="virtual-folder-summary">
                {t(sender.policy === "allow" ? "settings.remoteImagesAllow" : "settings.remoteImagesBlocked")}
              </span>
              <button
                className="settings-label-delete"
                title={t("settings.remoteImagesForget")}
                onClick={() => void clearRemoteImageSender(sender.address)}
              >
                <LuX size={12} />
              </button>
            </div>
          ))}
        </div>
      )}
    </>
  );
}

/**
 * 应用锁：开启 / 关闭 PIN 锁。
 *
 * 开关状态只认后端读回来的数据库记录（见 stores/appLockStore），这里不持久化任何东西；
 * 关闭必须先验证当前 PIN，避免别人打开设置页就能把锁摘掉。
 * 想改 PIN 就先关闭再重新开启，比额外维护一套「旧 PIN + 新 PIN + 确认」表单更少出错。
 */
function AppLockSection() {
  const { t } = useTranslation();
  const { enabled, busy, error, enable, disable, clearError } = useAppLockStore();
  const [pin, setPin] = useState("");
  const [confirmPin, setConfirmPin] = useState("");

  const issue = checkPin(pin);
  const mismatch = confirmPin.length > 0 && confirmPin !== pin;
  const issueText = issue
    ? t(`appLock.issue.${issue}`)
    : mismatch
      ? t("appLock.issue.mismatch")
      : null;

  const handlePinChange = (value: string) => {
    setPin(sanitizePin(value));
    if (error) clearError();
  };

  const handleEnable = async () => {
    if (busy || issue !== null || pin !== confirmPin) return;
    const ok = await enable(pin);
    if (ok) {
      setPin("");
      setConfirmPin("");
    }
  };

  const handleDisable = async () => {
    if (busy || issue !== null) return;
    const ok = await disable(pin);
    if (ok) setPin("");
  };

  return (
    <>
      {enabled ? (
        <>
          <p className="settings-hint">{t("appLock.enabledHint")}</p>
          <div className="settings-row">
            <label>{t("appLock.currentPin")}</label>
            <input
              type="password"
              inputMode="numeric"
              autoComplete="off"
              maxLength={PIN_MAX_LENGTH}
              value={pin}
              placeholder={t("appLock.pinPlaceholder")}
              onChange={(e) => handlePinChange(e.target.value)}
            />
          </div>
          <button className="save-sig-btn" disabled={busy || issue !== null} onClick={() => void handleDisable()}>
            {t("appLock.disable")}
          </button>
        </>
      ) : (
        <>
          <p className="settings-hint">{t("appLock.setupHint")}</p>
          <div className="settings-row">
            <label>{t("appLock.newPin")}</label>
            <input
              type="password"
              inputMode="numeric"
              autoComplete="off"
              maxLength={PIN_MAX_LENGTH}
              value={pin}
              placeholder={t("appLock.pinPlaceholder")}
              onChange={(e) => handlePinChange(e.target.value)}
            />
          </div>
          <div className="settings-row">
            <label>{t("appLock.confirmPin")}</label>
            <input
              type="password"
              inputMode="numeric"
              autoComplete="off"
              maxLength={PIN_MAX_LENGTH}
              value={confirmPin}
              placeholder={t("appLock.pinPlaceholder")}
              onChange={(e) => setConfirmPin(sanitizePin(e.target.value))}
            />
          </div>
          <button
            className="save-sig-btn"
            disabled={busy || issue !== null || confirmPin !== pin}
            onClick={() => void handleEnable()}
          >
            {t("appLock.enable")}
          </button>
        </>
      )}
      {issueText && <p className="settings-hint">{issueText}</p>}
      {error && <p className="error">{t(error)}</p>}
    </>
  );
}

/**
 * 通知策略：总开关 + 范围 + 按账户静音。
 *
 * 只控制系统通知（桌面角标弹窗）；应用内 toast 不受影响，否则静音账户来了邮件
 * 用户切过去时完全看不到提示。判定逻辑见 utils/notifications。
 */
function NotificationsSection({ accounts }: { accounts: MailAccount[] }) {
  const { t } = useTranslation();
  const {
    notificationsEnabled,
    notificationScope,
    mutedAccountIds,
    setNotificationsEnabled,
    setNotificationScope,
    toggleAccountMuted,
  } = useSettingsStore();

  return (
    <>
      <div className="settings-row">
        <label>{t("settings.notificationEnabled")}</label>
        <input
          type="checkbox"
          checked={notificationsEnabled}
          onChange={(e) => setNotificationsEnabled(e.target.checked)}
        />
      </div>
      <div className="settings-row">
        <label>{t("settings.notificationScope")}</label>
        <select
          value={notificationScope}
          onChange={(e) => setNotificationScope(e.target.value as NotificationScope)}
          disabled={!notificationsEnabled}
        >
          <option value="all">{t("settings.notificationScopeAll")}</option>
          <option value="inbox">{t("settings.notificationScopeInbox")}</option>
        </select>
      </div>
      <p className="settings-hint">{t("settings.notificationHint")}</p>
      <h4>{t("settings.mutedAccounts")}</h4>
      {accounts.length === 0 ? (
        <p className="settings-hint">{t("sidebar.addAccount")}</p>
      ) : (
        accounts.map((acc) => (
          <div className="settings-row" key={acc.id}>
            <label>{acc.display_name || acc.email_address}</label>
            <input
              type="checkbox"
              checked={mutedAccountIds.includes(acc.id)}
              onChange={() => toggleAccountMuted(acc.id)}
              disabled={!notificationsEnabled}
            />
          </div>
        ))
      )}
    </>
  );
}

/**
 * 快捷键设置：点某个动作的按钮进入捕获态，按下目标组合键即保存。
 *
 * 捕获监听挂在 window 的捕获阶段并阻止冒泡，否则 App 的全局快捷键会先响应，
 * 用户「想改成 j」时反而会先触发一次「下一封」。
 */
function ShortcutsSection() {
  // 需要插值（冲突提示里要带占用方名称），所以自己取一份带插值的 t，
  // 不沿用父组件传下来的窄签名 `(key: string) => string`
  const { t } = useTranslation();
  const { shortcuts, setShortcut, resetShortcuts } = useSettingsStore();
  const [capturing, setCapturing] = useState<ShortcutAction | null>(null);
  const [conflict, setConflict] = useState<string | null>(null);

  useEffect(() => {
    if (!capturing) return;
    const handleCapture = (e: KeyboardEvent) => {
      e.preventDefault();
      e.stopPropagation();
      // Esc 固定用于退出捕获，因此不能被绑定成某个动作
      if (e.key === "Escape") {
        setCapturing(null);
        setConflict(null);
        return;
      }
      const binding = bindingFromEvent(e);
      // 只按下 Ctrl/Shift 这类修饰键时还没按到真正的键，继续等
      if (!binding) return;
      const taken = findConflict(shortcuts, binding, capturing);
      if (taken) {
        setConflict(t("settings.shortcutConflict", { action: t(`settings.shortcutAction.${taken}`) }));
        return;
      }
      setShortcut(capturing, binding);
      setCapturing(null);
      setConflict(null);
    };
    window.addEventListener("keydown", handleCapture, true);
    return () => window.removeEventListener("keydown", handleCapture, true);
  }, [capturing, shortcuts, setShortcut, t]);

  return (
    <>
      <p className="settings-hint">{t("settings.shortcutsHint")}</p>
      {SHORTCUT_ACTIONS.map((action) => (
        <div className="settings-row" key={action}>
          <label>{t(`settings.shortcutAction.${action}`)}</label>
          <button
            className={`shortcut-key${capturing === action ? " capturing" : ""}`}
            onClick={() => {
              setCapturing(capturing === action ? null : action);
              setConflict(null);
            }}
          >
            {capturing === action ? t("settings.shortcutPress") : formatBinding(shortcuts[action])}
          </button>
        </div>
      ))}
      {conflict && <p className="error">{conflict}</p>}
      <div className="settings-row">
        <label />
        <button className="shortcut-reset" onClick={resetShortcuts}>
          {t("settings.shortcutReset")}
        </button>
      </div>
    </>
  );
}

/** OAuth2 配置：client_id 存在 `app_meta` 里，按服务商分开存，后端启动时读入内存，改完立即生效。 */
function OAuthAuthSection({ t, provider }: { t: (key: string) => string; provider: "microsoft" | "google" }) {
  const [clientId, setClientId] = useState<string | null>(null);
  const [draft, setDraft] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);

  useEffect(() => {
    invoke<string | null>("get_oauth_client_id", { provider })
      .then((value) => {
        // 存库前已 trim，回填也 trim，避免输入框里出现看不见的首尾空格
        const normalized = value?.trim() ?? "";
        setClientId(normalized || null);
        setDraft(normalized);
      })
      .catch((e) => setError(String(e)));
  }, [provider]);

  const handleSave = async () => {
    setBusy(true);
    setError(null);
    setSaved(false);
    try {
      // 传空串等价于清空配置，后端会把 app_meta 里的键删掉
      await invoke("set_oauth_client_id", { provider, clientId: draft.trim() });
      setClientId(draft.trim() || null);
      setDraft(draft.trim());
      setSaved(true);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="microsoft-auth-section">
      <p className="settings-hint">{t(`settings.${provider}AuthHint`)}</p>
      <div className="settings-row">
        <label>{t(`settings.${provider}ClientId`)}</label>
        <input
          type="text"
          className="settings-input"
          value={draft}
          onChange={(e) => { setDraft(e.target.value); setSaved(false); }}
          placeholder="00000000-0000-0000-0000-000000000000"
          disabled={busy}
        />
      </div>
      {clientId === null && <p className="settings-hint">{t(`settings.${provider}ClientIdUnset`)}</p>}
      {saved && <p className="settings-hint">{t(`settings.${provider}ClientIdSaved`)}</p>}
      {error && <p className="error">{error}</p>}
      <button className="save-sig-btn" onClick={handleSave} disabled={busy}>
        {t(`settings.${provider}ClientIdSave`)}
      </button>
    </div>
  );
}

function FolderMappingManager({ accounts, folders, getFolderMapping, saveFolderMapping, t }: {
  accounts: { id: string; display_name: string; email_address: string }[];
  folders: { name: string; display_name: string }[];
  getFolderMapping: (accountId: string) => Promise<FolderMapping>;
  saveFolderMapping: (accountId: string, mapping: FolderMapping) => Promise<void>;
  t: (key: string) => string;
}) {
  const [mappingAccountId, setMappingAccountId] = useState(accounts[0]?.id || "");
  const [mapping, setMapping] = useState<FolderMapping>({ sent: null, drafts: null, trash: null, junk: null });

  useEffect(() => {
    if (mappingAccountId) getFolderMapping(mappingAccountId).then(setMapping);
  }, [mappingAccountId]);

  const handleSave = () => {
    saveFolderMapping(mappingAccountId, mapping);
  };

  const accountFolders = folders;

  return (
    <div className="folder-mapping-manager">
      <select value={mappingAccountId} onChange={(e) => setMappingAccountId(e.target.value)}>
        {accounts.map((a) => <option key={a.id} value={a.id}>{a.display_name || a.email_address}</option>)}
      </select>
      {(["sent", "drafts", "trash", "junk"] as const).map((key) => (
        <div key={key} className="settings-row">
          <label>{t(`settings.folderMap.${key}`)}</label>
          <select
            value={mapping[key] || ""}
            onChange={(e) => setMapping((m) => ({ ...m, [key]: e.target.value || null }))}
          >
            <option value="">({t("settings.auto")})</option>
            {accountFolders.map((f) => <option key={f.name} value={f.name}>{f.display_name}</option>)}
          </select>
        </div>
      ))}
      <button className="save-sig-btn" onClick={handleSave}>{t("settings.saveFolderMapping")}</button>
    </div>
  );
}

/** RFC3339 → `datetime-local` 需要的本地时间串；空值或非法值给空串 */
function toLocalDateTime(iso: string | null): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

/** `datetime-local` 的本地时间串 → UTC ISO 串；清空表示不限制该端 */
function fromLocalDateTime(value: string): string | null {
  if (!value) return null;
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return null;
  return date.toISOString();
}

/**
 * 休假自动回复：按账户配置开关、时间窗、主题与正文。
 *
 * 真正的判定与发信在后端增量同步时执行，这里只负责读写配置。
 * 开关与正文的合法性由后端兜底校验（同步线程直接读配置，不能只靠界面拦截）。
 */
function AutoReplyManager({ accounts, getAutoReplyConfig, saveAutoReplyConfig, t }: {
  accounts: { id: string; display_name: string; email_address: string }[];
  getAutoReplyConfig: (accountId: string) => Promise<AutoReplyConfig>;
  saveAutoReplyConfig: (config: AutoReplyConfig) => Promise<boolean>;
  t: (key: string) => string;
}) {
  const [accountId, setAccountId] = useState(accounts[0]?.id || "");
  const [config, setConfig] = useState<AutoReplyConfig>({
    account_id: accounts[0]?.id || "",
    enabled: false,
    subject: "",
    body: "",
    start_at: null,
    end_at: null,
  });

  useEffect(() => {
    if (!accountId) return;
    let cancelled = false;
    getAutoReplyConfig(accountId).then((loaded) => {
      // 快速切账户时后到的响应不能覆盖当前账户的配置
      if (!cancelled) setConfig(loaded);
    });
    return () => { cancelled = true; };
  }, [accountId]);

  const handleSave = () => saveAutoReplyConfig({ ...config, account_id: accountId });

  return (
    <div className="auto-reply-manager">
      <select value={accountId} onChange={(e) => setAccountId(e.target.value)}>
        {accounts.map((a) => <option key={a.id} value={a.id}>{a.display_name || a.email_address}</option>)}
      </select>
      <div className="settings-row">
        <label>{t("settings.autoReply.enabled")}</label>
        <input
          type="checkbox"
          checked={config.enabled}
          onChange={(e) => setConfig((c) => ({ ...c, enabled: e.target.checked }))}
        />
      </div>
      <div className="settings-row">
        <label>{t("settings.autoReply.startAt")}</label>
        <input
          className="settings-input"
          type="datetime-local"
          value={toLocalDateTime(config.start_at)}
          onChange={(e) => setConfig((c) => ({ ...c, start_at: fromLocalDateTime(e.target.value) }))}
        />
      </div>
      <div className="settings-row">
        <label>{t("settings.autoReply.endAt")}</label>
        <input
          className="settings-input"
          type="datetime-local"
          value={toLocalDateTime(config.end_at)}
          onChange={(e) => setConfig((c) => ({ ...c, end_at: fromLocalDateTime(e.target.value) }))}
        />
      </div>
      <div className="settings-row">
        <label>{t("settings.autoReply.subject")}</label>
        <input
          className="settings-input"
          type="text"
          value={config.subject}
          placeholder={t("settings.autoReply.subjectPlaceholder")}
          onChange={(e) => setConfig((c) => ({ ...c, subject: e.target.value }))}
        />
      </div>
      <label className="auto-reply-body-label">{t("settings.autoReply.body")}</label>
      <textarea
        className="signature-editor"
        value={config.body}
        placeholder={t("settings.autoReply.bodyPlaceholder")}
        onChange={(e) => setConfig((c) => ({ ...c, body: e.target.value }))}
      />
      <p className="settings-hint">{t("settings.autoReply.hint")}</p>
      <button className="save-sig-btn" onClick={handleSave}>{t("settings.autoReply.save")}</button>
    </div>
  );
}

/**
 * AI 助手设置：只暴露 OpenAI 兼容协议的三要素，不做厂商下拉。
 *
 * 加厂商下拉意味着要为每家维护地址与模型清单，模型名一变就得发版；
 * 直接让用户填地址与模型，OpenAI、DeepSeek、Kimi、Ollama 都能用同一套配置。
 * 合法性由后端兜底校验（启用时地址与模型都不能为空）。
 */
function AiSettingsManager({ getAiConfig, saveAiConfig, t }: {
  getAiConfig: () => Promise<AiConfig>;
  saveAiConfig: (config: AiConfig) => Promise<boolean>;
  t: (key: string) => string;
}) {
  const [config, setConfig] = useState<AiConfig>({
    enabled: false, base_url: "", model: "", api_key: "",
  });
  const [loaded, setLoaded] = useState(false);

  useEffect(() => {
    let cancelled = false;
    getAiConfig().then((value) => {
      if (cancelled) return;
      setConfig(value);
      setLoaded(true);
    });
    return () => { cancelled = true; };
  }, [getAiConfig]);

  return (
    <div className="ai-settings-manager">
      <div className="settings-row">
        <label>{t("settings.ai.enabled")}</label>
        <input
          type="checkbox"
          checked={config.enabled}
          onChange={(e) => setConfig((c) => ({ ...c, enabled: e.target.checked }))}
        />
      </div>
      <div className="settings-row">
        <label>{t("settings.ai.baseUrl")}</label>
        <input
          className="settings-input"
          type="text"
          value={config.base_url}
          placeholder={t("settings.ai.baseUrlPlaceholder")}
          onChange={(e) => setConfig((c) => ({ ...c, base_url: e.target.value }))}
        />
      </div>
      <div className="settings-row">
        <label>{t("settings.ai.model")}</label>
        <input
          className="settings-input"
          type="text"
          value={config.model}
          placeholder={t("settings.ai.modelPlaceholder")}
          onChange={(e) => setConfig((c) => ({ ...c, model: e.target.value }))}
        />
      </div>
      <div className="settings-row">
        <label>{t("settings.ai.apiKey")}</label>
        <input
          className="settings-input"
          type="password"
          value={config.api_key}
          placeholder={t("settings.ai.apiKeyPlaceholder")}
          onChange={(e) => setConfig((c) => ({ ...c, api_key: e.target.value }))}
        />
      </div>
      <p className="settings-hint">{t("settings.ai.hint")}</p>
      <button
        className="save-sig-btn"
        disabled={!loaded}
        onClick={() => saveAiConfig(config)}
      >
        {t("settings.ai.save")}
      </button>
    </div>
  );
}