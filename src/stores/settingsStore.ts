import { create } from "zustand";
import { persist } from "zustand/middleware";
import {
  DEFAULT_SHORTCUTS,
  ShortcutAction,
  normalizeShortcuts,
  parseBinding,
} from "../utils/shortcuts";
import {
  NotificationScope,
  normalizeNotificationPolicy,
} from "../utils/notifications";
import {
  RemoteImagesPolicy,
  normalizeRemoteImagesPolicy,
} from "../utils/remoteImages";
import {
  CustomTheme,
  MAX_CUSTOM_THEMES,
  createThemeId,
  normalizeCustomThemes,
} from "../utils/theme";
import { DEFAULT_LANGUAGE, normalizeLanguage } from "../i18n/languages";

export interface Signature {
  accountId: string;
  content: string;
}

/**
 * 同步间隔挡位。0 表示「手动」：不轮询，只靠 IMAP IDLE 推送和手动收取。
 * 挡位间隔拉大到分钟级，避免 30s/1min/2min 这种相邻挡位几乎没区别。
 */
export const SYNC_INTERVAL_OPTIONS = [30000, 300000, 900000, 1800000, 0] as const;

/** 旧版本持久化过 60s/120s 等已下线的挡位，落到最近的有效挡位（默认 5 分钟）上。 */
export function normalizeSyncInterval(ms: number): number {
  return (SYNC_INTERVAL_OPTIONS as readonly number[]).includes(ms) ? ms : 300000;
}

interface SettingsState {
  locale: string;
  theme: "light" | "dark" | "system";
  sidebarWidth: number;
  mailListWidth: number;
  showPreview: boolean;
  signatures: Signature[];
  syncIntervalMs: number;
  defaultHtmlMode: boolean;
  listDensity: "compact" | "comfortable";
  /** 邮件列表按会话分组显示；放在设置里持久化，切文件夹后不会被重置。 */
  threadView: boolean;
  /** 关闭窗口时最小化到托盘而不是退出。 */
  closeToTray: boolean;
  /** 快捷键绑定：动作 → 绑定字符串（如 `ctrl+shift+n`），解析与匹配见 utils/shortcuts。 */
  shortcuts: Record<ShortcutAction, string>;
  /** 新邮件系统通知总开关。 */
  notificationsEnabled: boolean;
  /** 通知范围：all 全部文件夹 / inbox 仅收件箱。 */
  notificationScope: NotificationScope;
  /** 静音账户 id 列表：命中则不弹系统通知，应用内 toast 不受影响。 */
  mutedAccountIds: string[];
  /** 远程图片全局三档策略；发件人级记忆在 mailStore，命中时覆盖此档。 */
  remoteImagesPolicy: RemoteImagesPolicy;
  /** 导入的自定义主题；配色与校验见 utils/theme，只存在本机持久化里。 */
  customThemes: CustomTheme[];
  /** 当前启用的自定义主题 id；非空时覆盖 theme（内置明/暗/跟随系统）。 */
  activeCustomThemeId: string | null;
  setLocale: (locale: string) => void;
  setTheme: (theme: "light" | "dark" | "system") => void;
  setSidebarWidth: (width: number) => void;
  setMailListWidth: (width: number) => void;
  togglePreview: () => void;
  setSignature: (accountId: string, content: string) => void;
  removeSignature: (accountId: string) => void;
  getSignature: (accountId: string) => string;
  setSyncInterval: (ms: number) => void;
  setDefaultHtmlMode: (enabled: boolean) => void;
  setListDensity: (density: "compact" | "comfortable") => void;
  setThreadView: (enabled: boolean) => void;
  setCloseToTray: (enabled: boolean) => void;
  setShortcut: (action: ShortcutAction, binding: string) => void;
  resetShortcuts: () => void;
  setNotificationsEnabled: (enabled: boolean) => void;
  setNotificationScope: (scope: NotificationScope) => void;
  toggleAccountMuted: (accountId: string) => void;
  setRemoteImagesPolicy: (policy: RemoteImagesPolicy) => void;
  /** 追加一套自定义主题并立即启用；超出上限返回 null（UI 据此提示）。 */
  addCustomTheme: (theme: Omit<CustomTheme, "id">) => string | null;
  removeCustomTheme: (id: string) => void;
  setActiveCustomTheme: (id: string | null) => void;
}

export const useSettingsStore = create<SettingsState>()(
  persist(
    (set, get) => ({
      locale: DEFAULT_LANGUAGE,
      theme: "system",
      sidebarWidth: 220,
      mailListWidth: 360,
      showPreview: true,
      signatures: [],
      syncIntervalMs: 300000,
      defaultHtmlMode: false,
      listDensity: "comfortable" as const,
      threadView: false,
      closeToTray: true,
      shortcuts: { ...DEFAULT_SHORTCUTS },
      notificationsEnabled: true,
      notificationScope: "all" as const,
      mutedAccountIds: [],
      remoteImagesPolicy: "banner" as const,
      customThemes: [] as CustomTheme[],
      activeCustomThemeId: null,
      setLocale: (locale) => set({ locale: normalizeLanguage(locale) }),
      setTheme: (theme) => set({ theme }),
      setSidebarWidth: (width) => set({ sidebarWidth: width }),
      setMailListWidth: (width) => set({ mailListWidth: width }),
      togglePreview: () => set((s) => ({ showPreview: !s.showPreview })),
      setSignature: (accountId, content) =>
        set((s) => {
          const filtered = s.signatures.filter((sig) => sig.accountId !== accountId);
          return { signatures: [...filtered, { accountId, content }] };
        }),
      removeSignature: (accountId) =>
        set((s) => ({ signatures: s.signatures.filter((sig) => sig.accountId !== accountId) })),
      getSignature: (accountId) => {
        const sig = get().signatures.find((s) => s.accountId === accountId);
        return sig?.content || "";
      },
      setSyncInterval: (ms) => set({ syncIntervalMs: ms }),
      setDefaultHtmlMode: (enabled) => set({ defaultHtmlMode: enabled }),
      setListDensity: (density) => set({ listDensity: density }),
      setThreadView: (enabled) => set({ threadView: enabled }),
      setCloseToTray: (enabled) => set({ closeToTray: enabled }),
      // 非法绑定不收，回落该动作默认值：UI 已拦一道，这里再兜一层，
      // 防止别处直接调用 store 时把不可解析的字符串写进持久化
      setShortcut: (action, binding) =>
        set((s) => ({
          shortcuts: {
            ...s.shortcuts,
            [action]: parseBinding(binding) ? binding : DEFAULT_SHORTCUTS[action],
          },
        })),
      resetShortcuts: () => set({ shortcuts: { ...DEFAULT_SHORTCUTS } }),
      setNotificationsEnabled: (enabled) => set({ notificationsEnabled: enabled }),
      setNotificationScope: (scope) => set({ notificationScope: scope }),
      toggleAccountMuted: (accountId) =>
        set((s) => ({
          mutedAccountIds: s.mutedAccountIds.includes(accountId)
            ? s.mutedAccountIds.filter((id) => id !== accountId)
            : [...s.mutedAccountIds, accountId],
        })),
      setRemoteImagesPolicy: (policy) => set({ remoteImagesPolicy: policy }),
      addCustomTheme: (theme) => {
        const current = get().customThemes;
        if (current.length >= MAX_CUSTOM_THEMES) return null;
        const id = createThemeId();
        // 导入即启用：用户刚选完文件就想看到效果，不必再回下拉框点一次
        set({ customThemes: [...current, { ...theme, id }], activeCustomThemeId: id });
        return id;
      },
      removeCustomTheme: (id) =>
        set((s) => ({
          customThemes: s.customThemes.filter((theme) => theme.id !== id),
          // 删掉的正好是当前主题时回落到内置主题，否则 :root 上会残留已不存在的配色
          activeCustomThemeId: s.activeCustomThemeId === id ? null : s.activeCustomThemeId,
        })),
      setActiveCustomTheme: (id) => set({ activeCustomThemeId: id }),
    }),
    { name: "swallow-settings",
      // 旧版本可能存着已下线的挡位（60s/120s），这里统一归一到有效挡位，
      // 否则下拉框会因为 value 匹配不到任何 option 而显示空白。
      merge: (persisted, current) => {
        const p = (persisted ?? {}) as Partial<SettingsState>;
        const policy = normalizeNotificationPolicy({
          enabled: p.notificationsEnabled,
          scope: p.notificationScope,
          mutedAccountIds: p.mutedAccountIds,
        });
        // 主题文件来自外部导入，持久化里可能被手改或残留旧结构，统一洗一遍
        const customThemes = normalizeCustomThemes(p.customThemes);
        const activeCustomThemeId =
          p.activeCustomThemeId && customThemes.some((theme) => theme.id === p.activeCustomThemeId)
            ? p.activeCustomThemeId
            : null;
        return {
          ...current,
          ...p,
          // 已下线的语言码（或手改的乱码）回落默认语言，否则界面整片显示 key
          locale: normalizeLanguage(p.locale ?? current.locale),
          syncIntervalMs: normalizeSyncInterval(p.syncIntervalMs ?? current.syncIntervalMs),
          // 老版本没有 shortcuts 字段，缺项回落默认，否则快捷键会整体失效且面板显示空白
          shortcuts: normalizeShortcuts(p.shortcuts),
          // 老版本没有通知策略字段，缺项回落默认（开、全部文件夹、无静音账户）
          notificationsEnabled: policy.enabled,
          notificationScope: policy.scope,
          mutedAccountIds: policy.mutedAccountIds,
          // 老版本没有远程图片策略，缺项回落 banner（与旧行为一致）
          remoteImagesPolicy: normalizeRemoteImagesPolicy(p.remoteImagesPolicy),
          customThemes,
          activeCustomThemeId,
        };
      },
    }
  )
);