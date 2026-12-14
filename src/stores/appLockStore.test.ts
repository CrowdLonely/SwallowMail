import { describe, it, expect, vi, beforeEach } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { useAppLockStore } from "./appLockStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const invokeMock = vi.mocked(invoke);

function resetStore() {
  useAppLockStore.setState({ status: "checking", enabled: false, busy: false, error: null });
}

beforeEach(() => {
  invokeMock.mockReset();
  resetStore();
});

describe("应用锁 store 异常分支", () => {
  it("读状态失败时按未开启放行，不留错误", async () => {
    invokeMock.mockRejectedValueOnce(new Error("database not ready"));
    await useAppLockStore.getState().refresh();
    const state = useAppLockStore.getState();
    // 数据库没初始化时本来也没有邮件可看；锁死会让一次故障变成永久进不去
    expect(state.status).toBe("unlocked");
    expect(state.enabled).toBe(false);
    expect(state.error).toBeNull();
  });

  it("校验命令抛错时给通用错误并保持锁定", async () => {
    useAppLockStore.setState({ status: "locked" });
    invokeMock.mockRejectedValueOnce(new Error("boom"));
    const ok = await useAppLockStore.getState().unlock("1234");
    const state = useAppLockStore.getState();
    expect(ok).toBe(false);
    expect(state.status).toBe("locked");
    expect(state.error).toBe("appLock.errorGeneric");
    expect(state.busy).toBe(false);
  });

  it("关闭时按机器码区分 PIN 错与其它失败", async () => {
    useAppLockStore.setState({ enabled: true });
    invokeMock.mockRejectedValueOnce(new Error("app_lock_pin_incorrect"));
    const wrongPin = await useAppLockStore.getState().disable("1234");
    expect(wrongPin).toBe(false);
    expect(useAppLockStore.getState().error).toBe("appLock.wrongPin");
    // 失败不应把开关状态改掉，否则用户会以为锁已经摘了
    expect(useAppLockStore.getState().enabled).toBe(true);

    invokeMock.mockRejectedValueOnce(new Error("database locked"));
    await useAppLockStore.getState().disable("1234");
    expect(useAppLockStore.getState().error).toBe("appLock.errorGeneric");
    expect(useAppLockStore.getState().enabled).toBe(true);
  });

  it("开启时被拒（已有锁）按机器码提示先关闭", async () => {
    invokeMock.mockRejectedValueOnce(new Error("app_lock_already_enabled"));
    const ok = await useAppLockStore.getState().enable("1234");
    expect(ok).toBe(false);
    expect(useAppLockStore.getState().error).toBe("appLock.alreadyEnabled");
    expect(useAppLockStore.getState().enabled).toBe(false);
  });

  it("开启成功后标记已开启且不清空状态", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    const ok = await useAppLockStore.getState().enable("1234");
    expect(ok).toBe(true);
    expect(useAppLockStore.getState().enabled).toBe(true);
    // 开启当下不该立刻锁屏，否则用户刚设完 PIN 就被自己关在外面
    expect(useAppLockStore.getState().status).toBe("checking");
  });
});