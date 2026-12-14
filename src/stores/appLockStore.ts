import { create } from "zustand";
import { invoke } from "@tauri-apps/api/core";

/**
 * 应用锁状态机。
 *
 * `checking` 是启动后、还没问出「有没有锁」的瞬间：此时界面既不该显示主界面
 * （锁着却闪一下邮件列表等于没锁），也不该显示锁屏（没锁时闪一下锁屏很吓人），
 * 所以渲染层对这三个状态分别处理。
 *
 * 开关是否生效只认后端（`get_app_lock_state` 读数据库里的哈希），
 * 本 store 不持久化任何东西，明文 PIN 也不会进 localStorage。
 */
export type AppLockStatus = "checking" | "locked" | "unlocked";

interface AppLockState {
  status: AppLockStatus;
  /** 后端是否存着 PIN 哈希；设置页据此显示「已开启 / 未开启」。 */
  enabled: boolean;
  /** 校验或写入进行中，期间禁用重复提交。 */
  busy: boolean;
  /** i18n key，UI 直接 `t(error)`；null 表示无错误。 */
  error: string | null;
  refresh: () => Promise<void>;
  unlock: (pin: string) => Promise<boolean>;
  enable: (pin: string) => Promise<boolean>;
  disable: (pin: string) => Promise<boolean>;
  clearError: () => void;
}

export const useAppLockStore = create<AppLockState>()((set, get) => ({
  status: "checking",
  enabled: false,
  busy: false,
  error: null,

  refresh: async () => {
    try {
      const enabled = await invoke<boolean>("get_app_lock_state");
      set({ enabled, status: enabled ? "locked" : "unlocked", error: null });
    } catch {
      // 读不到状态时按「未开启」放行：此时数据库还没初始化，本来也没有邮件可看；
      // 若反过来锁死，用户会因为一次数据库故障永久进不去应用。
      set({ enabled: false, status: "unlocked", error: null });
    }
  },

  unlock: async (pin) => {
    if (get().busy) return false;
    set({ busy: true, error: null });
    try {
      const ok = await invoke<boolean>("verify_app_lock_pin", { pin });
      if (ok) {
        set({ status: "unlocked", busy: false, error: null });
        return true;
      }
      set({ busy: false, error: "appLock.wrongPin" });
      return false;
    } catch {
      set({ busy: false, error: "appLock.errorGeneric" });
      return false;
    }
  },

  enable: async (pin) => {
    if (get().busy) return false;
    set({ busy: true, error: null });
    try {
      await invoke("enable_app_lock", { pin });
      // 开启后用户本来就在应用里，不需要立刻锁屏，下次启动才生效
      set({ enabled: true, busy: false, error: null });
      return true;
    } catch (err) {
      // 后端拒绝覆盖已有锁时返回固定机器码，单独提示「先关闭再重新开启」
      const message = String(err);
      set({
        busy: false,
        error: message.includes("app_lock_already_enabled")
          ? "appLock.alreadyEnabled"
          : "appLock.errorGeneric",
      });
      return false;
    }
  },

  disable: async (pin) => {
    if (get().busy) return false;
    set({ busy: true, error: null });
    try {
      await invoke("disable_app_lock", { pin });
      set({ enabled: false, busy: false, error: null });
      return true;
    } catch (err) {
      // 后端只对「PIN 不匹配」返回固定机器码，其余失败一律按通用错误提示，
      // 避免把内部错误细节暴露给用户
      const message = String(err);
      set({
        busy: false,
        error: message.includes("app_lock_pin_incorrect") ? "appLock.wrongPin" : "appLock.errorGeneric",
      });
      return false;
    }
  },

  clearError: () => set({ error: null }),
}));