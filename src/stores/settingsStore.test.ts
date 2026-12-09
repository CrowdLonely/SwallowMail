import { describe, it, expect, beforeEach } from "vitest";
import {
  useSettingsStore,
  normalizeSyncInterval,
  SYNC_INTERVAL_OPTIONS,
} from "./settingsStore";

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