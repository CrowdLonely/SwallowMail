import { describe, it, expect, vi, beforeEach } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import type { MailMessage } from "./mailStore";
import { useWidgetStore, type WidgetSummary } from "./widgetStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const invokeMock = vi.mocked(invoke);

function message(overrides: Partial<MailMessage> = {}): MailMessage {
  return {
    id: "msg-1",
    account_id: "acc-1",
    folder: "INBOX",
    uid: 12,
    subject: "季度总结",
    from: [{ name: "张三", address: "zhangsan@example.com" }],
    to: [],
    cc: [],
    bcc: [],
    date: "2026-12-14T08:00:00.000Z",
    is_read: false,
    is_flagged: false,
    has_attachments: false,
    preview: "",
    body_text: null,
    body_html: null,
    attachments: [],
    snoozed_until: null,
    labels: [],
    list_unsubscribe: null,
    list_unsubscribe_post: null,
    calendar_invite: null,
    calendar_reply: "",
    ...overrides,
  };
}

function summary(overrides: Partial<WidgetSummary> = {}): WidgetSummary {
  return { unread_total: 0, messages: [], ...overrides };
}

function resetStore() {
  useWidgetStore.setState({
    summary: summary(),
    loading: false,
    error: "",
    actionError: "",
  });
}

beforeEach(() => {
  invokeMock.mockReset();
  resetStore();
});

describe("小组件 store 拉取", () => {
  it("拉取成功时替换快照并清空错误", async () => {
    useWidgetStore.setState({ error: "上一次失败" });
    invokeMock.mockResolvedValueOnce(summary({ unread_total: 3, messages: [message()] }));

    await useWidgetStore.getState().loadSummary();

    const state = useWidgetStore.getState();
    expect(invokeMock).toHaveBeenCalledWith("get_widget_summary");
    expect(state.summary.unread_total).toBe(3);
    expect(state.summary.messages).toHaveLength(1);
    expect(state.error).toBe("");
    expect(state.loading).toBe(false);
  });

  it("拉取失败时保留上一次数据，只记错误", async () => {
    const previous = summary({ unread_total: 5, messages: [message()] });
    useWidgetStore.setState({ summary: previous });
    invokeMock.mockRejectedValueOnce(new Error("database is locked"));

    await useWidgetStore.getState().loadSummary();

    const state = useWidgetStore.getState();
    // 偶发失败不该把小组件整块清空，否则用户会以为邮件被读完了
    expect(state.summary).toBe(previous);
    expect(state.error).toContain("database is locked");
    expect(state.loading).toBe(false);
  });

  it("拉取开始时置 loading，供刷新按钮禁用", async () => {
    let release: (value: WidgetSummary) => void = () => {};
    invokeMock.mockReturnValueOnce(
      new Promise<WidgetSummary>((resolve) => {
        release = resolve;
      })
    );

    const pending = useWidgetStore.getState().loadSummary();
    expect(useWidgetStore.getState().loading).toBe(true);

    release(summary());
    await pending;
    expect(useWidgetStore.getState().loading).toBe(false);
  });
});

describe("小组件 store 操作异常", () => {
  it("点邮件成功后清空上一次的操作错误", async () => {
    useWidgetStore.setState({ actionError: "上次失败" });
    invokeMock.mockResolvedValueOnce(undefined);

    await useWidgetStore.getState().openMail("msg-9");

    expect(invokeMock).toHaveBeenCalledWith("open_mail_from_widget", { messageId: "msg-9" });
    expect(useWidgetStore.getState().actionError).toBe("");
  });

  it("点邮件失败时不抛出，只记录可见错误", async () => {
    invokeMock.mockRejectedValueOnce(new Error("main window missing"));

    await expect(useWidgetStore.getState().openMail("msg-9")).resolves.toBeUndefined();

    expect(useWidgetStore.getState().actionError).toContain("main window missing");
  });

  it("关闭小组件失败时不抛出，只记录可见错误", async () => {
    invokeMock.mockRejectedValueOnce(new Error("window not found"));

    await expect(useWidgetStore.getState().hideWidget()).resolves.toBeUndefined();

    expect(invokeMock).toHaveBeenCalledWith("set_widget_visible", { visible: false });
    // 关不掉时窗口仍在桌面上，必须让用户看到提示而不是以为已关闭
    expect(useWidgetStore.getState().actionError).toContain("window not found");
  });

  it("关闭小组件成功后清空上一次的操作错误", async () => {
    useWidgetStore.setState({ actionError: "上次失败" });
    invokeMock.mockResolvedValueOnce(undefined);

    await useWidgetStore.getState().hideWidget();

    expect(useWidgetStore.getState().actionError).toBe("");
  });
});