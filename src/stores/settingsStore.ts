import { create } from "zustand";
import { persist } from "zustand/middleware";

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
}

export const useSettingsStore = create<SettingsState>()(
  persist(
    (set, get) => ({
      locale: "zh-CN",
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
      setLocale: (locale) => set({ locale }),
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
    }),
    { name: "swallow-settings",
      // 旧版本可能存着已下线的挡位（60s/120s），这里统一归一到有效挡位，
      // 否则下拉框会因为 value 匹配不到任何 option 而显示空白。
      merge: (persisted, current) => {
        const p = (persisted ?? {}) as Partial<SettingsState>;
        return {
          ...current,
          ...p,
          syncIntervalMs: normalizeSyncInterval(p.syncIntervalMs ?? current.syncIntervalMs),
        };
      },
    }
  )
);