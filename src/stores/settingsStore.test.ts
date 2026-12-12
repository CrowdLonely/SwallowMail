import { describe, it, expect, beforeEach } from "vitest";
import {
  useSettingsStore,
  normalizeSyncInterval,
  SYNC_INTERVAL_OPTIONS,
} from "./settingsStore";
import { DEFAULT_SHORTCUTS } from "../utils/shortcuts";

describe("同步间隔挡位归一", () => {
  it("有效挡位原样返回", () => {
    for (const ms of SYNC_INTERVAL_OPTIONS) {
      expect(normalizeSyncInterval(ms)).toBe(ms);
    }
  });

  it("旧版本已下线的挡位（60s/120s）归一到 5 分钟", () => {
    expect(normalizeSyncInterval(60000)).toBe(300000);
    expect(normalizeSyncInterval(120000)).toBe(300000);
  });

  it("非法值归一到 5 分钟", () => {
    expect(normalizeSyncInterval(-1)).toBe(300000);
    expect(normalizeSyncInterval(12345)).toBe(300000);
  });
});

describe("持久化数据恢复", () => {
  beforeEach(() => {
    localStorage.clear();
    useSettingsStore.setState({ syncIntervalMs: 300000 });
  });

  it("从旧的持久化数据恢复时，下线挡位被改成有效挡位", async () => {
    localStorage.setItem(
      "swallow-settings",
      JSON.stringify({ state: { syncIntervalMs: 60000 }, version: 0 })
    );
    await useSettingsStore.persist.rehydrate();
    expect(useSettingsStore.getState().syncIntervalMs).toBe(300000);
  });

  it("从新的持久化数据恢复时，有效挡位保持不变", async () => {
    localStorage.setItem(
      "swallow-settings",
      JSON.stringify({ state: { syncIntervalMs: 900000 }, version: 0 })
    );
    await useSettingsStore.persist.rehydrate();
    expect(useSettingsStore.getState().syncIntervalMs).toBe(900000);
  });
});

describe("快捷键设置", () => {
  beforeEach(() => {
    localStorage.clear();
    useSettingsStore.getState().resetShortcuts();
  });

  it("改键只影响目标动作，其余保持默认", () => {
    useSettingsStore.getState().setShortcut("reply", "ctrl+r");
    const shortcuts = useSettingsStore.getState().shortcuts;
    expect(shortcuts.reply).toBe("ctrl+r");
    expect(shortcuts.compose).toBe("n");
    expect(shortcuts.delete).toBe("Delete");
  });

  it("恢复默认会清掉所有自定义绑定", () => {
    useSettingsStore.getState().setShortcut("reply", "ctrl+r");
    useSettingsStore.getState().setShortcut("compose", "c");
    useSettingsStore.getState().resetShortcuts();
    expect(useSettingsStore.getState().shortcuts).toEqual(DEFAULT_SHORTCUTS);
  });

  it("写入无法解析的绑定时回落该动作默认值，不污染持久化", () => {
    useSettingsStore.getState().setShortcut("compose", "foo+n");
    expect(useSettingsStore.getState().shortcuts.compose).toBe(DEFAULT_SHORTCUTS.compose);
  });

  it("老版本持久化数据里没有 shortcuts 字段时，恢复后补齐默认值", async () => {
    localStorage.setItem(
      "swallow-settings",
      JSON.stringify({ state: { syncIntervalMs: 300000 }, version: 0 })
    );
    await useSettingsStore.persist.rehydrate();
    expect(useSettingsStore.getState().shortcuts).toEqual(DEFAULT_SHORTCUTS);
  });

  it("持久化里存在非法绑定项时，该项回落默认而其余保留", async () => {
    localStorage.setItem(
      "swallow-settings",
      JSON.stringify({
        state: { syncIntervalMs: 300000, shortcuts: { reply: "ctrl+r", compose: "foo+n" } },
        version: 0,
      })
    );
    await useSettingsStore.persist.rehydrate();
    const shortcuts = useSettingsStore.getState().shortcuts;
    expect(shortcuts.reply).toBe("ctrl+r");
    expect(shortcuts.compose).toBe(DEFAULT_SHORTCUTS.compose);
  });
});

describe("通知策略设置", () => {
  beforeEach(() => {
    localStorage.clear();
    useSettingsStore.setState({
      notificationsEnabled: true,
      notificationScope: "all",
      mutedAccountIds: [],
    });
  });

  it("切换账户静音是开关语义，再切一次恢复", () => {
    useSettingsStore.getState().toggleAccountMuted("acc-1");
    expect(useSettingsStore.getState().mutedAccountIds).toEqual(["acc-1"]);
    useSettingsStore.getState().toggleAccountMuted("acc-1");
    expect(useSettingsStore.getState().mutedAccountIds).toEqual([]);
  });

  it("静音一个账户不会影响其他账户", () => {
    useSettingsStore.getState().toggleAccountMuted("acc-1");
    useSettingsStore.getState().toggleAccountMuted("acc-2");
    useSettingsStore.getState().toggleAccountMuted("acc-1");
    expect(useSettingsStore.getState().mutedAccountIds).toEqual(["acc-2"]);
  });

  it("总开关与范围可以独立设置", () => {
    useSettingsStore.getState().setNotificationsEnabled(false);
    useSettingsStore.getState().setNotificationScope("inbox");
    const s = useSettingsStore.getState();
    expect(s.notificationsEnabled).toBe(false);
    expect(s.notificationScope).toBe("inbox");
  });

  it("老版本持久化数据里没有通知策略字段时，恢复后为默认值", async () => {
    localStorage.setItem(
      "swallow-settings",
      JSON.stringify({ state: { syncIntervalMs: 300000 }, version: 0 })
    );
    await useSettingsStore.persist.rehydrate();
    const s = useSettingsStore.getState();
    expect(s.notificationsEnabled).toBe(true);
    expect(s.notificationScope).toBe("all");
    expect(s.mutedAccountIds).toEqual([]);
  });

  it("持久化里的非法 scope 恢复后回落 all，静音列表剔除脏数据", async () => {
    localStorage.setItem(
      "swallow-settings",
      JSON.stringify({
        state: {
          syncIntervalMs: 300000,
          notificationsEnabled: false,
          notificationScope: "sent",
          mutedAccountIds: ["acc-1", "", 7],
        },
        version: 0,
      })
    );
    await useSettingsStore.persist.rehydrate();
    const s = useSettingsStore.getState();
    expect(s.notificationsEnabled).toBe(false);
    expect(s.notificationScope).toBe("all");
    expect(s.mutedAccountIds).toEqual(["acc-1"]);
  });
});

describe("远程图片策略设置", () => {
  beforeEach(() => {
    localStorage.clear();
    useSettingsStore.setState({ remoteImagesPolicy: "banner" });
  });

  it("三档都能设置", () => {
    useSettingsStore.getState().setRemoteImagesPolicy("always");
    expect(useSettingsStore.getState().remoteImagesPolicy).toBe("always");
    useSettingsStore.getState().setRemoteImagesPolicy("block");
    expect(useSettingsStore.getState().remoteImagesPolicy).toBe("block");
    useSettingsStore.getState().setRemoteImagesPolicy("banner");
    expect(useSettingsStore.getState().remoteImagesPolicy).toBe("banner");
  });

  it("老版本持久化数据里没有该字段时恢复为 banner（与旧行为一致）", async () => {
    localStorage.setItem(
      "swallow-settings",
      JSON.stringify({ state: { syncIntervalMs: 300000 }, version: 0 })
    );
    await useSettingsStore.persist.rehydrate();
    expect(useSettingsStore.getState().remoteImagesPolicy).toBe("banner");
  });

  it("持久化里的非法值恢复后回落 banner", async () => {
    localStorage.setItem(
      "swallow-settings",
      JSON.stringify({ state: { remoteImagesPolicy: "off" }, version: 0 })
    );
    await useSettingsStore.persist.rehydrate();
    expect(useSettingsStore.getState().remoteImagesPolicy).toBe("banner");
  });
});