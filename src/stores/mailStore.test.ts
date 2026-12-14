import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { useMailStore, sortFolders, buildFolderTree, flattenFolderTree, MailAccount, MailFolder, MailMessage, MailLabel } from "./mailStore";
import { useSettingsStore } from "./settingsStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const invokeMock = vi.mocked(invoke);

function account(id: string, email: string): MailAccount {
  return {
    id,
    display_name: id,
    email_address: email,
    account_type: "custom",
    imap_host: "imap.example.com",
    imap_port: 993,
    smtp_host: "smtp.example.com",
    smtp_port: 465,
    username: email,
    password: "secret",
    use_ssl: true,
  };
}

function message(id: string, accountId: string, date: string, subject: string): MailMessage {
  return {
    id,
    account_id: accountId,
    folder: "INBOX",
    uid: 1,
    subject,
    from: [{ name: null, address: "sender@example.com" }],
    to: [{ name: null, address: "me@example.com" }],
    cc: [],
    bcc: [],
    date,
    is_read: false,
    is_flagged: false,
    has_attachments: false,
    preview: subject,
    body_text: null,
    body_html: null,
    attachments: [],
    snoozed_until: null,
    labels: [],
    list_unsubscribe: null,
    list_unsubscribe_post: null,
    calendar_invite: null,
    calendar_reply: "",
  };
}

const accountA = account("acc-a", "a@example.com");
const accountB = account("acc-b", "b@example.com");

function folder(name: string, specialUse: string | null, unread: number): MailFolder {
  return {
    name,
    display_name: name,
    delimiter: "/",
    attributes: [],
    unread_count: unread,
    total_count: unread,
    special_use: specialUse,
    subscribed: true,
  };
}

beforeEach(() => {
  invokeMock.mockReset();
  useMailStore.setState({
    accounts: [],
    folders: [],
    messages: [],
    selectedAccountId: null,
    selectedFolder: null,
    selectedMail: null,
    isUnifiedInbox: false,
    labels: [],
    selectedLabelId: null,
    virtualFolders: [],
    remoteImageSenders: [],
    selectedVirtualFolderId: null,
    tasks: [],
    showTasks: false,
    loading: false,
    syncing: false,
    sending: false,
    searching: false,
    searchQuery: "",
    threadMessages: [],
    threadLoading: false,
    error: null,
    storeInitialized: false,
    autoSyncTimer: null,
    toasts: [],
    hasMoreMessages: false,
    hasMoreOnServer: false,
    loadingOlder: false,
    unifiedUnread: 0,
    totalUnread: 0,
    selectedIds: new Set<string>(),
  });
});

// 用例中途断言失败会跳过自身的 useRealTimers，若不在这里兜底，
// 后续用例会继续跑在假时钟上并因超时连锁失败
afterEach(() => {
  vi.useRealTimers();
});

describe("统一收件箱", () => {
  it("并行拉取每个账户的收件箱并按日期倒序合并", async () => {
    useMailStore.setState({ accounts: [accountA, accountB] });
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      const accountId = (args as { accountId?: string } | undefined)?.accountId;
      if (command === "list_all_inbox_messages") {
        return accountId === accountA.id
          ? [message("a-1", accountA.id, "2026-10-20T10:00:00Z", "A1")]
          : [message("b-1", accountB.id, "2026-10-22T10:00:00Z", "B1")];
      }
      return undefined;
    });

    const { result } = renderHook(() => useMailStore());
    await act(async () => {
      await result.current.loadUnifiedInbox();
    });

    expect(invokeMock).toHaveBeenCalledTimes(2);
    expect(invokeMock).toHaveBeenCalledWith("list_all_inbox_messages", {
      accountId: accountA.id,
      limit: 50,
    });
    expect(result.current.messages.map((m) => m.id)).toEqual(["b-1", "a-1"]);
    expect(result.current.isUnifiedInbox).toBe(false);
  });

  it("静默刷新统一收件箱时按「已加载 + 本轮新增」取数，窗口只增不减", async () => {
    const loaded = Array.from({ length: 50 }, (_, index) =>
      message(`a-${index}`, accountA.id, "2026-10-20T10:00:00Z", `A${index}`)
    );
    useMailStore.setState({ accounts: [accountA], messages: loaded });
    const limits: number[] = [];
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      if (command === "list_all_inbox_messages") {
        limits.push((args as { limit: number }).limit);
        return loaded;
      }
      return undefined;
    });

    await useMailStore.getState().loadUnifiedInbox(true, { [accountA.id]: 1 });

    // 已加载 50 封 + 本轮新增 1 封，否则最旧的一封会被挤出列表，会话分组在页边界处被拆开
    expect(limits).toEqual([51]);
  });

  it("统一收件箱里按邮件自带的 account_id 反查账户执行已读操作", async () => {
    const mail = message("a-1", accountA.id, "2026-10-20T10:00:00Z", "A1");
    useMailStore.setState({
      accounts: [accountA, accountB],
      // 统一收件箱状态：当前没有选中账户
      selectedAccountId: null,
      selectedMail: mail,
      messages: [mail],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().toggleRead(mail.id, true);

    const toggleCall = invokeMock.mock.calls.find(([command]) => command === "toggle_message_read");
    expect(toggleCall).toBeDefined();
    expect((toggleCall?.[1] as { account: MailAccount }).account.id).toBe(accountA.id);
    expect(useMailStore.getState().messages[0].is_read).toBe(true);
  });

  it("消息不在列表里时回退到当前选中的账户", async () => {
    useMailStore.setState({ accounts: [accountA, accountB], selectedAccountId: accountB.id });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().toggleFlagged("not-in-list", true);

    const toggleCall = invokeMock.mock.calls.find(([command]) => command === "toggle_message_flagged");
    expect((toggleCall?.[1] as { account: MailAccount }).account.id).toBe(accountB.id);
  });
});

describe("稍后提醒", () => {
  it("设置提醒后调用后端命令并同步本地列表状态", async () => {
    const mail = message("m-snooze", accountA.id, "2026-10-20T10:00:00Z", "稍后提醒");
    useMailStore.setState({ accounts: [accountA], messages: [mail], selectedMail: mail });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().snoozeMessage(mail.id, "2026-10-22T13:00:00.000Z");

    const call = invokeMock.mock.calls.find(([command]) => command === "snooze_message");
    expect(call).toBeDefined();
    // 参数必须是 camelCase，snake_case 会被 Tauri 反序列化成 null
    expect(call?.[1]).toEqual({ messageId: mail.id, until: "2026-10-22T13:00:00.000Z" });
    expect(useMailStore.getState().messages[0].snoozed_until).toBe("2026-10-22T13:00:00.000Z");
    expect(useMailStore.getState().selectedMail?.snoozed_until).toBe("2026-10-22T13:00:00.000Z");
  });

  it("取消提醒时把 null 传给后端并清空本地状态", async () => {
    const mail = message("m-snooze", accountA.id, "2026-10-20T10:00:00Z", "取消提醒");
    useMailStore.setState({
      accounts: [accountA],
      messages: [{ ...mail, snoozed_until: "2026-10-22T13:00:00.000Z" }],
      selectedMail: { ...mail, snoozed_until: "2026-10-22T13:00:00.000Z" },
    });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().snoozeMessage(mail.id, null);

    const call = invokeMock.mock.calls.find(([command]) => command === "snooze_message");
    expect(call?.[1]).toEqual({ messageId: mail.id, until: null });
    expect(useMailStore.getState().messages[0].snoozed_until).toBeNull();
  });
});

describe("写信模板", () => {
  const template = {
    id: "t-1",
    name: "报价回复",
    subject: "关于报价",
    body_text: "感谢咨询",
    body_html: "",
  };

  it("读取模板返回后端结果", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_templates") return [template];
      return undefined;
    });

    const list = await useMailStore.getState().loadTemplates();
    expect(invokeMock).toHaveBeenCalledWith("list_templates");
    expect(list).toEqual([template]);
  });

  it("保存模板把完整对象传给后端并返回成功", async () => {
    invokeMock.mockImplementation(async () => undefined);

    const ok = await useMailStore.getState().saveTemplate(template);

    const call = invokeMock.mock.calls.find(([command]) => command === "save_template");
    expect(call?.[1]).toEqual({ template });
    expect(ok).toBe(true);
  });

  it("保存失败时返回 false 并提示，调用方据此保留输入", async () => {
    useMailStore.setState({ toasts: [] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "save_template") throw new Error("模板名称不能为空");
      return undefined;
    });

    const ok = await useMailStore.getState().saveTemplate(template);

    expect(ok).toBe(false);
    const toasts = useMailStore.getState().toasts;
    expect(toasts).toHaveLength(1);
    expect(toasts[0].message).toContain("模板名称不能为空");
  });

  it("删除模板按 camelCase 传参", async () => {
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().deleteTemplate("t-1");

    const call = invokeMock.mock.calls.find(([command]) => command === "delete_template");
    expect(call?.[1]).toEqual({ templateId: "t-1" });
  });
});

describe("分类标签", () => {
  const labelA: MailLabel = { id: "l-1", name: "工作", color: "#4a90d9" };
  const labelB: MailLabel = { id: "l-2", name: "账单", color: "" };

  it("读取标签后写入全局标签列表", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_labels") return [labelA, labelB];
      return undefined;
    });

    await useMailStore.getState().loadLabels();

    expect(invokeMock).toHaveBeenCalledWith("list_labels");
    expect(useMailStore.getState().labels).toEqual([labelA, labelB]);
  });

  it("进入标签视图时清空账户/文件夹/统一收件箱并拉取该标签的邮件", async () => {
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      selectedFolder: "INBOX",
      isUnifiedInbox: true,
      messages: [message("old", accountA.id, "2026-10-20T10:00:00Z", "旧邮件")],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_messages_by_label") {
        return [message("m-1", accountA.id, "2026-10-21T10:00:00Z", "带标签的邮件")];
      }
      return undefined;
    });

    await useMailStore.getState().selectLabel(labelA.id);

    const call = invokeMock.mock.calls.find(([command]) => command === "list_messages_by_label");
    expect(call?.[1]).toEqual({ labelId: labelA.id, limit: 200 });
    const state = useMailStore.getState();
    expect(state.selectedLabelId).toBe(labelA.id);
    expect(state.selectedAccountId).toBeNull();
    expect(state.selectedFolder).toBeNull();
    expect(state.isUnifiedInbox).toBe(false);
    expect(state.messages.map((m) => m.id)).toEqual(["m-1"]);
  });

  it("迟到的标签查询结果不会覆盖后切换的标签", async () => {
    const deferred: Array<(value: MailMessage[]) => void> = [];
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_messages_by_label") {
        return await new Promise<MailMessage[]>((resolve) => deferred.push(resolve));
      }
      return undefined;
    });

    const first = useMailStore.getState().selectLabel(labelA.id);
    const second = useMailStore.getState().selectLabel(labelB.id);
    // 先切到 B，再让 A 的请求迟到返回：结果必须被丢弃
    deferred[0]([message("a-1", accountA.id, "2026-10-20T10:00:00Z", "A")]);
    deferred[1]([message("b-1", accountA.id, "2026-10-21T10:00:00Z", "B")]);
    await Promise.all([first, second]);

    const state = useMailStore.getState();
    expect(state.selectedLabelId).toBe(labelB.id);
    expect(state.messages.map((m) => m.id)).toEqual(["b-1"]);
  });

  it("给邮件打标签后列表与当前选中邮件同步带上标签", async () => {
    const mail = message("m-1", accountA.id, "2026-10-21T10:00:00Z", "邮件");
    useMailStore.setState({ messages: [mail], selectedMail: mail });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().setMessageLabel(mail.id, labelA.id, true);

    const call = invokeMock.mock.calls.find(([command]) => command === "set_message_label");
    expect(call?.[1]).toEqual({ messageId: mail.id, labelId: labelA.id, assigned: true });
    const state = useMailStore.getState();
    expect(state.messages[0].labels).toEqual([labelA.id]);
    expect(state.selectedMail?.labels).toEqual([labelA.id]);
  });

  it("正在浏览某标签时摘掉该标签，邮件立即从列表移出", async () => {
    const mail = message("m-1", accountA.id, "2026-10-21T10:00:00Z", "邮件");
    useMailStore.setState({
      selectedLabelId: labelA.id,
      messages: [{ ...mail, labels: [labelA.id] }],
      selectedMail: { ...mail, labels: [labelA.id] },
    });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().setMessageLabel(mail.id, labelA.id, false);

    const state = useMailStore.getState();
    expect(state.messages).toHaveLength(0);
    expect(state.selectedMail).toBeNull();
  });

  it("批量打标签只处理勾选的邮件并清空勾选", async () => {
    const mailA = message("m-a", accountA.id, "2026-10-21T10:00:00Z", "A");
    const mailB = message("m-b", accountA.id, "2026-10-22T10:00:00Z", "B");
    useMailStore.setState({
      messages: [mailA, mailB],
      selectedIds: new Set([mailA.id]),
    });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().batchSetMessageLabel(labelA.id, true);

    expect(invokeMock).toHaveBeenCalledTimes(1);
    const state = useMailStore.getState();
    expect(state.messages.find((m) => m.id === mailA.id)?.labels).toEqual([labelA.id]);
    expect(state.messages.find((m) => m.id === mailB.id)?.labels).toEqual([]);
    expect(state.selectedIds.size).toBe(0);
  });

  it("删除标签时清掉邮件上的关联，正在浏览该标签则退出标签视图", async () => {
    const mail = message("m-1", accountA.id, "2026-10-21T10:00:00Z", "邮件");
    useMailStore.setState({
      labels: [labelA, labelB],
      selectedLabelId: labelA.id,
      messages: [{ ...mail, labels: [labelA.id, labelB.id] }],
    });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().deleteLabel(labelA.id);

    const state = useMailStore.getState();
    expect(state.labels.map((l) => l.id)).toEqual([labelB.id]);
    expect(state.selectedLabelId).toBeNull();
    expect(state.messages).toHaveLength(0);
  });
});

describe("虚拟文件夹", () => {
  const labelA: MailLabel = { id: "l-1", name: "工作", color: "#4a90d9" };
  const virtualFolder = {
    id: "vf-a",
    name: "未读附件",
    account_id: null,
    inbox_only: true,
    unread_only: true,
    flagged_only: false,
    has_attachments_only: true,
    label_id: null,
    keyword: "",
  };

  it("读取虚拟文件夹后写入全局列表", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_virtual_folders") return [virtualFolder];
      return undefined;
    });

    await useMailStore.getState().loadVirtualFolders();

    expect(invokeMock).toHaveBeenCalledWith("list_virtual_folders");
    expect(useMailStore.getState().virtualFolders).toEqual([virtualFolder]);
  });

  it("进入虚拟文件夹视图时清空账户/文件夹/统一收件箱/标签并拉取条件查询结果", async () => {
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      selectedFolder: "INBOX",
      isUnifiedInbox: true,
      selectedLabelId: "l-old",
      messages: [message("old", accountA.id, "2026-10-20T10:00:00Z", "旧邮件")],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_messages_by_virtual_folder") {
        return [message("vf-1", accountA.id, "2026-10-21T10:00:00Z", "命中条件的邮件")];
      }
      return undefined;
    });

    await useMailStore.getState().selectVirtualFolder(virtualFolder.id);

    const call = invokeMock.mock.calls.find(([command]) => command === "list_messages_by_virtual_folder");
    expect(call?.[1]).toEqual({ folderId: virtualFolder.id, limit: 200 });
    const state = useMailStore.getState();
    expect(state.selectedVirtualFolderId).toBe(virtualFolder.id);
    expect(state.selectedAccountId).toBeNull();
    expect(state.selectedFolder).toBeNull();
    expect(state.isUnifiedInbox).toBe(false);
    expect(state.selectedLabelId).toBeNull();
    expect(state.messages.map((m) => m.id)).toEqual(["vf-1"]);
  });

  it("迟到的虚拟文件夹查询结果不会覆盖后切换的视图", async () => {
    const deferred: Array<(value: MailMessage[]) => void> = [];
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_messages_by_virtual_folder") {
        return await new Promise<MailMessage[]>((resolve) => deferred.push(resolve));
      }
      return undefined;
    });

    const first = useMailStore.getState().selectVirtualFolder("vf-a");
    const second = useMailStore.getState().selectVirtualFolder("vf-b");
    // 先切到 b，再让 a 的请求迟到返回：结果必须被丢弃
    deferred[0]([message("a-1", accountA.id, "2026-10-20T10:00:00Z", "A")]);
    deferred[1]([message("b-1", accountA.id, "2026-10-21T10:00:00Z", "B")]);
    await Promise.all([first, second]);

    const state = useMailStore.getState();
    expect(state.selectedVirtualFolderId).toBe("vf-b");
    expect(state.messages.map((m) => m.id)).toEqual(["b-1"]);
  });

  it("删除虚拟文件夹时从列表移除，正在浏览它则退出该视图", async () => {
    useMailStore.setState({
      virtualFolders: [virtualFolder, { ...virtualFolder, id: "vf-b", name: "另一个" }],
      selectedVirtualFolderId: virtualFolder.id,
      messages: [message("vf-1", accountA.id, "2026-10-21T10:00:00Z", "命中")],
      selectedMail: message("vf-1", accountA.id, "2026-10-21T10:00:00Z", "命中"),
    });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().deleteVirtualFolder(virtualFolder.id);

    expect(invokeMock).toHaveBeenCalledWith("delete_virtual_folder", { folderId: virtualFolder.id });
    const state = useMailStore.getState();
    expect(state.virtualFolders.map((f) => f.id)).toEqual(["vf-b"]);
    expect(state.selectedVirtualFolderId).toBeNull();
    expect(state.messages).toHaveLength(0);
    expect(state.selectedMail).toBeNull();
  });

  it("删除标签时把引用该标签的虚拟文件夹的 label_id 置空，视图本身保留", async () => {
    useMailStore.setState({
      labels: [labelA],
      virtualFolders: [{ ...virtualFolder, label_id: labelA.id }],
    });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().deleteLabel(labelA.id);

    const state = useMailStore.getState();
    expect(state.virtualFolders).toHaveLength(1);
    expect(state.virtualFolders[0].label_id).toBeNull();
  });

  it("在虚拟文件夹视图里改已读状态后按条件重查，不满足条件的邮件立即移出", async () => {
    const mail = message("vf-1", accountA.id, "2026-10-21T10:00:00Z", "命中");
    useMailStore.setState({
      accounts: [accountA],
      selectedVirtualFolderId: virtualFolder.id,
      messages: [mail],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") return [];
      // 标为已读后条件「仅未读」不再满足，重查返回空列表
      if (command === "list_messages_by_virtual_folder") return [];
      return undefined;
    });

    await useMailStore.getState().toggleRead(mail.id, true);

    await vi.waitFor(() => expect(useMailStore.getState().messages).toHaveLength(0));
    expect(invokeMock).toHaveBeenCalledWith("list_messages_by_virtual_folder", {
      folderId: virtualFolder.id,
      limit: 200,
    });
  });

  it("移动邮件后按条件重查，换文件夹但仍满足条件的邮件留在视图里", async () => {
    const mail = message("vf-1", accountA.id, "2026-10-21T10:00:00Z", "命中");
    useMailStore.setState({
      accounts: [accountA],
      selectedVirtualFolderId: virtualFolder.id,
      messages: [mail],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") return [];
      // 视图不限定收件箱，邮件移到别的文件夹后仍然命中，重查应把它带回来
      if (command === "list_messages_by_virtual_folder") return [{ ...mail, folder: "Archive" }];
      return undefined;
    });

    await useMailStore.getState().moveMessage(mail.id, "Archive");

    await vi.waitFor(() =>
      expect(useMailStore.getState().messages.map((m) => m.folder)).toEqual(["Archive"])
    );
    expect(invokeMock).toHaveBeenCalledWith("list_messages_by_virtual_folder", {
      folderId: virtualFolder.id,
      limit: 200,
    });
  });

  it("删除账户后重查跨账户视图，列表不再挂着已删账户的邮件", async () => {
    useMailStore.setState({
      accounts: [accountA, accountB],
      virtualFolders: [virtualFolder],
      selectedVirtualFolderId: virtualFolder.id,
      messages: [message("a-1", accountA.id, "2026-10-21T10:00:00Z", "A")],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") return [];
      if (command === "list_messages_by_virtual_folder") {
        return [message("b-1", accountB.id, "2026-10-22T10:00:00Z", "B")];
      }
      return undefined;
    });

    await useMailStore.getState().deleteAccount(accountA.id);

    await vi.waitFor(() =>
      expect(useMailStore.getState().messages.map((m) => m.id)).toEqual(["b-1"])
    );
    expect(invokeMock).toHaveBeenCalledWith("list_messages_by_virtual_folder", {
      folderId: virtualFolder.id,
      limit: 200,
    });
  });
});

describe("本地待办", () => {
  const task = {
    id: "t-1",
    title: "回复报价单",
    note: "",
    due_at: null as string | null,
    completed: false,
    message_id: "m-1",
    message_subject: "关于报价",
    created_at: "2026-12-01T08:00:00.000Z",
  };

  it("读取待办后写入全局列表", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_tasks") return [task];
      return undefined;
    });

    await useMailStore.getState().loadTasks();

    expect(invokeMock).toHaveBeenCalledWith("list_tasks");
    expect(useMailStore.getState().tasks).toEqual([task]);
  });

  it("进入待办视图时清空账户/文件夹/标签/虚拟文件夹，并保留当前邮件供对照", async () => {
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      selectedFolder: "INBOX",
      isUnifiedInbox: true,
      selectedLabelId: "l-old",
      selectedVirtualFolderId: "vf-old",
      selectedMail: message("m-1", accountA.id, "2026-10-20T10:00:00Z", "当前邮件"),
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_tasks") return [task];
      return undefined;
    });

    await useMailStore.getState().openTasks();

    const state = useMailStore.getState();
    expect(state.showTasks).toBe(true);
    expect(state.selectedAccountId).toBeNull();
    expect(state.selectedFolder).toBeNull();
    expect(state.isUnifiedInbox).toBe(false);
    expect(state.selectedLabelId).toBeNull();
    expect(state.selectedVirtualFolderId).toBeNull();
    expect(state.tasks.map((t) => t.id)).toEqual(["t-1"]);
    expect(state.selectedMail?.id).toBe("m-1");
  });

  it("切回文件夹或标签视图时自动退出待办视图", async () => {
    useMailStore.setState({ showTasks: true, selectedLabelId: "l-1" });

    useMailStore.getState().setSelectedFolder("INBOX");
    expect(useMailStore.getState().showTasks).toBe(false);

    useMailStore.setState({ showTasks: true });
    useMailStore.getState().setSelectedAccount(accountA.id);
    expect(useMailStore.getState().showTasks).toBe(false);
  });

  it("保存待办失败时返回 false 且不改列表", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "save_task") throw new Error("标题不能为空");
      return undefined;
    });

    const ok = await useMailStore.getState().saveTask(task);

    expect(ok).toBe(false);
    expect(useMailStore.getState().tasks).toEqual([]);
  });

  it("跳回关联邮件时本地没有该邮件则提示并返回 false", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "get_message") return null;
      return undefined;
    });

    const opened = await useMailStore.getState().openTaskMessage("m-missing");

    expect(opened).toBe(false);
    expect(useMailStore.getState().selectedMail).toBeNull();
  });

  it("跳回关联邮件命中时设为当前选中邮件", async () => {
    const mail = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "关于报价");
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "get_message") return mail;
      return undefined;
    });

    const opened = await useMailStore.getState().openTaskMessage("m-1");

    expect(opened).toBe(true);
    expect(useMailStore.getState().selectedMail?.id).toBe("m-1");
  });
});

describe("发件人级远程图片记忆", () => {
  it("读取后写入全局列表", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_remote_image_senders") {
        return [{ address: "tracker@example.com", policy: "block" }];
      }
      return undefined;
    });

    await useMailStore.getState().loadRemoteImageSenders();

    expect(invokeMock).toHaveBeenCalledWith("list_remote_image_senders");
    expect(useMailStore.getState().remoteImageSenders).toEqual([
      { address: "tracker@example.com", policy: "block" },
    ]);
  });

  it("保存时地址归一化为小写，同一发件人只留一条记忆", async () => {
    useMailStore.setState({
      remoteImageSenders: [{ address: "friend@example.com", policy: "allow" }],
    });

    const ok = await useMailStore.getState().setRemoteImageSender(
      "  Tracker@Example.COM ",
      "block"
    );

    expect(ok).toBe(true);
    expect(invokeMock).toHaveBeenCalledWith("set_remote_image_sender", {
      address: "  Tracker@Example.COM ",
      policy: "block",
    });
    const senders = useMailStore.getState().remoteImageSenders;
    expect(senders).toHaveLength(2);
    expect(senders.find((s) => s.address === "tracker@example.com")?.policy).toBe("block");
    expect(senders.find((s) => s.address === "friend@example.com")?.policy).toBe("allow");

    // 同一地址改档位是覆盖，不新增第二条
    await useMailStore.getState().setRemoteImageSender("TRACKER@example.com", "allow");
    expect(useMailStore.getState().remoteImageSenders).toHaveLength(2);
    expect(
      useMailStore.getState().remoteImageSenders.find(
        (s) => s.address === "tracker@example.com"
      )?.policy
    ).toBe("allow");
  });

  it("保存失败时不改本地状态并返回 false", async () => {
    invokeMock.mockRejectedValueOnce(new Error("db down"));

    const ok = await useMailStore.getState().setRemoteImageSender(
      "tracker@example.com",
      "allow"
    );

    expect(ok).toBe(false);
    expect(useMailStore.getState().remoteImageSenders).toEqual([]);
  });

  it("删除记忆后该发件人回到跟随全局", async () => {
    useMailStore.setState({
      remoteImageSenders: [
        { address: "tracker@example.com", policy: "block" },
        { address: "friend@example.com", policy: "allow" },
      ],
    });

    await useMailStore.getState().clearRemoteImageSender("Tracker@Example.com");

    expect(invokeMock).toHaveBeenCalledWith("clear_remote_image_sender", {
      address: "Tracker@Example.com",
    });
    expect(useMailStore.getState().remoteImageSenders).toEqual([
      { address: "friend@example.com", policy: "allow" },
    ]);
  });
});

describe("未读计数", () => {
  it("多账户时只汇总各账户收件箱未读，草稿等文件夹不计入", async () => {
    useMailStore.setState({ accounts: [accountA, accountB] });
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      const accountId = (args as { accountId: string }).accountId;
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") {
        return accountId === accountA.id
          ? [folder("INBOX", "Inbox", 3), folder("Drafts", "Drafts", 5)]
          : [folder("INBOX", "Inbox", 2), folder("Sent", "Sent", 7)];
      }
      return undefined;
    });

    await useMailStore.getState().refreshAllUnreadCounts();

    expect(invokeMock).toHaveBeenCalledWith("refresh_unread_counts", { accountId: accountA.id });
    expect(invokeMock).toHaveBeenCalledWith("refresh_unread_counts", { accountId: accountB.id });
    expect(useMailStore.getState().unifiedUnread).toBe(5);
  });

  it("单账户时侧边栏徽标保持 0，任务栏角标仍汇总收件箱未读", async () => {
    useMailStore.setState({ accounts: [accountA], unifiedUnread: 9 });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") {
        return [folder("INBOX", "Inbox", 3), folder("Drafts", "Drafts", 5)];
      }
      return undefined;
    });

    await useMailStore.getState().refreshAllUnreadCounts();

    expect(useMailStore.getState().unifiedUnread).toBe(0);
    expect(useMailStore.getState().totalUnread).toBe(3);
    expect(invokeMock).toHaveBeenCalledWith("update_unread_badge", { count: 3 });
  });

  it("切换已读后重新汇总统一收件箱未读", async () => {
    const mail = message("a-1", accountA.id, "2026-10-20T10:00:00Z", "A1");
    useMailStore.setState({ accounts: [accountA, accountB], messages: [mail] });
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      const accountId = (args as { accountId?: string }).accountId;
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") {
        return [folder("INBOX", "Inbox", accountId === accountA.id ? 0 : 2)];
      }
      return undefined;
    });

    await useMailStore.getState().toggleRead(mail.id, true);
    await vi.waitFor(() => expect(useMailStore.getState().unifiedUnread).toBe(2));
  });

  it("服务器 STATUS 只上调未读徽标，不会把首次同步的未读清零", async () => {
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      folders: [folder("INBOX", "Inbox", 7), folder("Sent", "Sent", 1)],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "sync_unread_from_server") {
        return [["INBOX", 2], ["Sent", 0]];
      }
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") return [folder("INBOX", "Inbox", 2)];
      return undefined;
    });

    await useMailStore.getState().syncUnreadFromServer(accountA);

    expect(invokeMock).toHaveBeenCalledWith("sync_unread_from_server", { account: accountA });
    // 服务器值比本地小（首次同步把历史邮件按未读入库，服务器 UNSEEN 常为 0）时保留本地计数
    expect(useMailStore.getState().folders.map((f) => [f.name, f.unread_count])).toEqual([
      ["INBOX", 7],
      ["Sent", 1],
    ]);
  });

  it("服务器 STATUS 比本地大时上调未读徽标", async () => {
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      folders: [folder("INBOX", "Inbox", 1)],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "sync_unread_from_server") return [["INBOX", 5]];
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") return [folder("INBOX", "Inbox", 5)];
      return undefined;
    });

    await useMailStore.getState().syncUnreadFromServer(accountA);

    expect(useMailStore.getState().folders.map((f) => [f.name, f.unread_count])).toEqual([
      ["INBOX", 5],
    ]);
  });

  it("服务器 STATUS 失败时保留本地实时计数", async () => {
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      folders: [folder("INBOX", "Inbox", 7)],
    });
    invokeMock.mockImplementation(async () => {
      throw new Error("网络中断");
    });

    await useMailStore.getState().syncUnreadFromServer(accountA);

    expect(useMailStore.getState().folders[0].unread_count).toBe(7);
  });
});

describe("账户删除", () => {
  const mockUnreadCommands = async (command: string) => {
    if (command === "refresh_unread_counts") return [];
    if (command === "list_folders_from_db") return [folder("INBOX", "Inbox", 0)];
    return undefined;
  };

  it("删除当前选中账户后清空该账户的列表、选中态与统一收件箱", async () => {
    const mail = message("a-1", accountA.id, "2026-10-20T10:00:00Z", "A1");
    useMailStore.setState({
      accounts: [accountA, accountB],
      selectedAccountId: accountA.id,
      folders: [folder("INBOX", "Inbox", 3)],
      messages: [mail],
      selectedMail: mail,
      selectedFolder: "INBOX",
      isUnifiedInbox: true,
      selectedIds: new Set([mail.id]),
    });
    invokeMock.mockImplementation(mockUnreadCommands);

    await useMailStore.getState().deleteAccount(accountA.id);

    expect(invokeMock).toHaveBeenCalledWith("delete_account_from_db", { accountId: accountA.id });
    const state = useMailStore.getState();
    expect(state.accounts.map((a) => a.id)).toEqual([accountB.id]);
    expect(state.selectedAccountId).toBeNull();
    expect(state.folders).toEqual([]);
    expect(state.messages).toEqual([]);
    expect(state.selectedMail).toBeNull();
    expect(state.selectedFolder).toBeNull();
    expect(state.isUnifiedInbox).toBe(false);
    expect(state.selectedIds.size).toBe(0);
  });

  it("删除非当前选中账户时保留当前账户的列表内容", async () => {
    const mail = message("a-1", accountA.id, "2026-10-20T10:00:00Z", "A1");
    useMailStore.setState({
      accounts: [accountA, accountB],
      selectedAccountId: accountA.id,
      folders: [folder("INBOX", "Inbox", 3)],
      messages: [mail],
      selectedMail: mail,
      selectedFolder: "INBOX",
    });
    invokeMock.mockImplementation(mockUnreadCommands);

    await useMailStore.getState().deleteAccount(accountB.id);

    const state = useMailStore.getState();
    expect(state.accounts.map((a) => a.id)).toEqual([accountA.id]);
    expect(state.selectedAccountId).toBe(accountA.id);
    expect(state.messages.map((m) => m.id)).toEqual([mail.id]);
    expect(state.selectedMail?.id).toBe(mail.id);
  });

  it("删除最后一个账户后把任务栏未读角标清零", async () => {
    useMailStore.setState({ accounts: [accountA], totalUnread: 5, unifiedUnread: 0 });
    invokeMock.mockImplementation(mockUnreadCommands);

    await useMailStore.getState().deleteAccount(accountA.id);

    expect(useMailStore.getState().accounts).toEqual([]);
    expect(useMailStore.getState().totalUnread).toBe(0);
    // 角标由 Rust 侧维护，必须显式下发一次 0 才能从系统上消失
    expect(invokeMock).toHaveBeenCalledWith("update_unread_badge", { count: 0 });
  });
});

describe("草稿", () => {
  it("续写草稿时把 draftId 透传给后端，返回原草稿 id", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "save_draft") return "draft-1";
      return undefined;
    });

    const id = await useMailStore
      .getState()
      .saveDraft("acc-a", "改过的主题", "[]", "[]", "[]", "正文", null, "draft-1");

    expect(id).toBe("draft-1");
    const saveCall = invokeMock.mock.calls.find(([command]) => command === "save_draft");
    expect(saveCall?.[1]).toMatchObject({
      accountId: "acc-a",
      subject: "改过的主题",
      bcc: "[]",
      bodyText: "正文",
      bodyHtml: null,
      draftId: "draft-1",
    });
  });

  it("新建草稿时 draftId 传 null，不覆盖其他草稿", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "save_draft") return "draft-new";
      return undefined;
    });

    await useMailStore.getState().saveDraft("acc-a", "新草稿", "[]", "[]", "[]", "正文", null);

    const saveCall = invokeMock.mock.calls.find(([command]) => command === "save_draft");
    expect((saveCall?.[1] as { draftId: string | null }).draftId).toBeNull();
  });

  it("静默模式落库不弹提示，普通模式弹一次", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "save_draft") return "draft-1";
      return undefined;
    });
    useMailStore.setState({ toasts: [] });

    await useMailStore
      .getState()
      .saveDraft("acc-a", "自动保存", "[]", "[]", "[]", "正文", null, null, true);
    // 自动保存每 3 秒可能落一次库，弹提示会盖住正在写的内容
    expect(useMailStore.getState().toasts).toHaveLength(0);

    await useMailStore
      .getState()
      .saveDraft("acc-a", "手动保存", "[]", "[]", "[]", "正文", null, null);
    expect(useMailStore.getState().toasts).toHaveLength(1);
  });

  it("手动保存后同步服务器草稿：带草稿 id，失败只提示不抛给调用方", async () => {
    useMailStore.setState({ toasts: [] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "sync_draft_to_server") throw new Error("网络断了");
      return undefined;
    });

    // 本地保存已成功，同步失败不能抛异常，否则调用方会以为草稿没存上
    await expect(useMailStore.getState().syncDraftToServer("draft-1")).resolves.toBeUndefined();
    expect(invokeMock).toHaveBeenCalledWith("sync_draft_to_server", { draftId: "draft-1" });
    expect(useMailStore.getState().toasts).toHaveLength(1);
    expect(useMailStore.getState().toasts[0].message).toContain("网络断了");
  });

  it("删除草稿后同时清掉列表与当前选中项", async () => {
    const draft: MailMessage = {
      ...message("draft-1", accountA.id, "2026-10-20T10:00:00Z", "草稿"),
      uid: 0,
      folder: "Drafts",
    };
    useMailStore.setState({ messages: [draft], selectedMail: draft });
    invokeMock.mockImplementation(async () => undefined);

    await useMailStore.getState().deleteDraft("draft-1");

    expect(invokeMock).toHaveBeenCalledWith("delete_draft", { draftId: "draft-1" });
    expect(useMailStore.getState().messages).toHaveLength(0);
    expect(useMailStore.getState().selectedMail).toBeNull();
  });
});

describe("同步分页", () => {
  it("加载更早邮件后把旧邮件追加到列表末尾，不整表重载（避免滚动条跳回顶部）", async () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    const second = message("m-2", accountA.id, "2026-10-19T10:00:00Z", "M2");
    useMailStore.setState({ accounts: [accountA], messages: [first, second] });
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      if (command === "load_older_messages") {
        return { folder: "INBOX", total_fetched: 50, new_saved: 50, has_more: false };
      }
      if (command === "list_messages_from_db") {
        // 追加模式：从当前条数之后取，且只多取一条用于判断是否还有下一页
        const params = args as { limit: number; offset: number };
        expect(params.offset).toBe(2);
        expect(params.limit).toBe(51);
        return Array.from({ length: 50 }, (_, index) =>
          message(`m-old-${index}`, accountA.id, "2026-10-18T10:00:00Z", `M${index}`)
        );
      }
      return undefined;
    });

    await useMailStore.getState().loadOlderMessages(accountA, "INBOX");

    expect(invokeMock).toHaveBeenCalledWith("load_older_messages", {
      account: accountA,
      folderName: "INBOX",
      limit: 50,
    });
    expect(useMailStore.getState().hasMoreOnServer).toBe(false);
    const messages = useMailStore.getState().messages;
    expect(messages).toHaveLength(52);
    // 原有两封仍在最前面，旧的追加在后面
    expect(messages[0].id).toBe("m-1");
    expect(messages[1].id).toBe("m-2");
    expect(messages[51].id).toBe("m-old-49");
  });

  it("增量同步返回 has_more=false 时不会清掉已发现的更早邮件状态", async () => {
    useMailStore.setState({ accounts: [accountA], hasMoreOnServer: true });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "sync_folder_messages") {
        return { folder: "INBOX", total_fetched: 0, new_saved: 0, has_more: false };
      }
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().syncFolder(accountA, "INBOX");

    expect(useMailStore.getState().hasMoreOnServer).toBe(true);
  });

  it("首次同步发现更早邮件时打开「加载更早」入口", async () => {
    useMailStore.setState({ accounts: [accountA], hasMoreOnServer: false });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "sync_folder_messages") {
        return { folder: "INBOX", total_fetched: 50, new_saved: 50, has_more: true };
      }
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().syncFolder(accountA, "INBOX");

    expect(useMailStore.getState().hasMoreOnServer).toBe(true);
  });

  it("加载更早邮件后重算未读计数，侧边栏徽标不再停在旧值", async () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    useMailStore.setState({
      accounts: [accountA],
      folders: [folder("INBOX", "Inbox", 1)],
      messages: [first],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "load_older_messages") {
        return { folder: "INBOX", total_fetched: 50, new_saved: 50, has_more: false };
      }
      if (command === "list_messages_from_db") {
        return [message("m-old-0", accountA.id, "2026-10-18T10:00:00Z", "MOLD")];
      }
      // 历史邮件按未读入库后，库里重算出的未读数是 51
      if (command === "refresh_unread_counts") return [["INBOX", 51]];
      if (command === "list_folders_from_db") return [folder("INBOX", "Inbox", 51)];
      return undefined;
    });

    await useMailStore.getState().loadOlderMessages(accountA, "INBOX");

    expect(invokeMock).toHaveBeenCalledWith("refresh_unread_counts", { accountId: accountA.id });
    expect(useMailStore.getState().folders[0].unread_count).toBe(51);
    // 角标汇总是异步触发的，等它落定再断言
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("update_unread_badge", { count: 51 })
    );
  });

  it("加载更早邮件拉到本地没有的邮件时给应用内提示和系统通知", async () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    useMailStore.setState({ accounts: [accountA], messages: [first], toasts: [] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "load_older_messages") {
        return { folder: "INBOX", total_fetched: 12, new_saved: 12, has_more: false };
      }
      if (command === "list_messages_from_db") return [first];
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().loadOlderMessages(accountA, "INBOX");

    const toasts = useMailStore.getState().toasts;
    expect(toasts).toHaveLength(1);
    expect(toasts[0].message).toContain("12");
    expect(invokeMock).toHaveBeenCalledWith(
      "show_new_mail_notification",
      expect.objectContaining({ body: expect.stringContaining("12") })
    );
  });

  it("没有更早邮件时只提示没有更多，不弹新邮件通知", async () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    useMailStore.setState({ accounts: [accountA], messages: [first], toasts: [] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "load_older_messages") {
        return { folder: "INBOX", total_fetched: 0, new_saved: 0, has_more: false };
      }
      if (command === "list_messages_from_db") return [first];
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().loadOlderMessages(accountA, "INBOX");

    expect(useMailStore.getState().toasts).toHaveLength(1);
    expect(invokeMock).not.toHaveBeenCalledWith("show_new_mail_notification", expect.anything());
  });

  it("轮询静默刷新按「已加载 + 本轮新增」取数，不会把最旧的邮件挤出窗口", async () => {
    vi.useFakeTimers();
    const loaded = Array.from({ length: 50 }, (_, index) =>
      message(`m-${index}`, accountA.id, "2026-10-20T10:00:00Z", `M${index}`)
    );
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      selectedFolder: "INBOX",
      messages: loaded,
    });
    let listLimit = 0;
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      if (command === "list_folders_from_db") return [folder("INBOX", "Inbox", 0)];
      if (command === "sync_folder_messages") {
        return { folder: "INBOX", total_fetched: 1, new_saved: 1, has_more: false };
      }
      if (command === "refresh_unread_counts") return [];
      if (command === "list_messages_from_db") {
        listLimit = (args as { limit: number }).limit;
        return loaded;
      }
      return undefined;
    });

    useMailStore.getState().startAutoSync(60000);
    await vi.advanceTimersByTimeAsync(60000);
    useMailStore.getState().stopAutoSync();
    vi.useRealTimers();

    // 50 封已加载 + 本轮新增 1 封，再多取 1 条用于判断是否还有下一页
    expect(listLimit).toBe(52);
  });

  it("静默同步不切 syncing 态，轮询时不会反复闪 spinner", async () => {
    useMailStore.setState({ accounts: [accountA], syncing: false });
    const syncingStates: boolean[] = [];
    const unsubscribe = useMailStore.subscribe((state) => syncingStates.push(state.syncing));
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "sync_folder_messages") {
        return { folder: "INBOX", total_fetched: 0, new_saved: 0, has_more: false };
      }
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") return [folder("INBOX", "Inbox", 0)];
      return undefined;
    });

    await useMailStore.getState().syncFolder(accountA, "INBOX", true);
    unsubscribe();

    expect(syncingStates.every((value) => value === false)).toBe(true);
    expect(invokeMock).toHaveBeenCalledWith("sync_folder_messages", {
      account: accountA,
      folderName: "INBOX",
    });
  });

  it("静默刷新不切 loading 态，避免自动同步时列表被「加载中」整块替换", async () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    useMailStore.setState({ loading: false, messages: [first], selectedIds: new Set([first.id]) });
    const loadingStates: boolean[] = [];
    const unsubscribe = useMailStore.subscribe((state) => loadingStates.push(state.loading));
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_messages_from_db") {
        return [first, message("m-2", accountA.id, "2026-10-19T10:00:00Z", "M2")];
      }
      return undefined;
    });

    await useMailStore.getState().loadMessages(accountA.id, "INBOX", 50, 0, false, true);
    unsubscribe();

    expect(loadingStates.every((value) => value === false)).toBe(true);
    expect(useMailStore.getState().messages).toHaveLength(2);
    // 静默刷新不清空勾选：轮询一来用户的多选不应该被清掉
    expect([...useMailStore.getState().selectedIds]).toEqual([first.id]);
  });

  it("非静默整表加载仍进入 loading 态（切文件夹时需要占位）", async () => {
    useMailStore.setState({ loading: false });
    const loadingStates: boolean[] = [];
    const unsubscribe = useMailStore.subscribe((state) => loadingStates.push(state.loading));
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_messages_from_db") {
        return [message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1")];
      }
      return undefined;
    });

    await useMailStore.getState().loadMessages(accountA.id, "INBOX");
    unsubscribe();

    expect(loadingStates).toContain(true);
    expect(useMailStore.getState().loading).toBe(false);
  });

  it("同一文件夹的静默同步并发时只拉取一次，不会重复弹通知", async () => {
    useMailStore.setState({ accounts: [accountA], folders: [folder("INBOX", "Inbox", 0)] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "sync_folder_messages") {
        // 让首次调用停在网络中，第二个调用应当被在途标记挡掉
        await new Promise((resolve) => setTimeout(resolve, 5));
        return { folder: "INBOX", total_fetched: 1, new_saved: 1, has_more: false };
      }
      if (command === "refresh_unread_counts") return [];
      if (command === "list_folders_from_db") return [folder("INBOX", "Inbox", 0)];
      return undefined;
    });

    await Promise.all([
      useMailStore.getState().syncFolder(accountA, "INBOX", true),
      useMailStore.getState().syncFolder(accountA, "INBOX", true),
    ]);

    expect(
      invokeMock.mock.calls.filter(([command]) => command === "sync_folder_messages")
    ).toHaveLength(1);
    expect(
      invokeMock.mock.calls.filter(([command]) => command === "show_new_mail_notification")
    ).toHaveLength(1);
  });

  it("翻页时发现 UIDVALIDITY 变化，改为整表重载第一页，不按旧 offset 追加", async () => {
    const stale = [
      message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1"),
      message("m-2", accountA.id, "2026-10-19T10:00:00Z", "M2"),
    ];
    useMailStore.setState({
      accounts: [accountA],
      messages: stale,
      selectedAccountId: accountA.id,
      selectedFolder: "INBOX",
    });
    const listCalls: Array<{ limit: number; offset: number }> = [];
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      if (command === "load_older_messages") {
        return { folder: "INBOX", total_fetched: 50, new_saved: 50, has_more: true, uid_reset: true };
      }
      if (command === "list_messages_from_db") {
        const params = args as { limit: number; offset: number };
        listCalls.push({ limit: params.limit, offset: params.offset });
        return [message("m-fresh", accountA.id, "2026-10-25T10:00:00Z", "FRESH")];
      }
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().loadOlderMessages(accountA, "INBOX");

    // UID 空间重置后旧列表已失效：只允许一次整表重载（offset=0），不能带旧条数做追加
    expect(listCalls).toEqual([{ limit: 51, offset: 0 }]);
    expect(useMailStore.getState().messages.map((m) => m.id)).toEqual(["m-fresh"]);
  });

  it("同步返回 uid_reset 且当前正打开该文件夹时重载列表，避免界面上挂着已被清空的旧邮件", async () => {
    const stale = [message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1")];
    useMailStore.setState({
      accounts: [accountA],
      folders: [folder("INBOX", "Inbox", 1)],
      messages: stale,
      selectedAccountId: accountA.id,
      selectedFolder: "INBOX",
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "sync_folder_messages") {
        return { folder: "INBOX", total_fetched: 3, new_saved: 3, has_more: false, uid_reset: true };
      }
      if (command === "refresh_unread_counts") return [];
      if (command === "list_messages_from_db") {
        return [message("m-fresh", accountA.id, "2026-10-25T10:00:00Z", "FRESH")];
      }
      return undefined;
    });

    await useMailStore.getState().syncFolder(accountA, "INBOX");

    expect(useMailStore.getState().messages.map((m) => m.id)).toEqual(["m-fresh"]);
  });
});

describe("通知策略", () => {
  // 用例会改设置 store，跑完复位，避免影响其他 describe
  beforeEach(() => {
    useSettingsStore.setState({
      notificationsEnabled: true,
      notificationScope: "all",
      mutedAccountIds: [],
    });
  });

  function mockSync(newSaved: number, extra: (command: string) => unknown = () => undefined) {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "sync_folder_messages") {
        return { folder: "INBOX", total_fetched: newSaved, new_saved: newSaved, has_more: false };
      }
      if (command === "refresh_unread_counts") return [];
      // 后台同步非当前账户时会补查文件夹列表，默认返回空列表（查不到就不误判成收件箱）
      if (command === "list_folders_from_db") return extra(command) ?? [];
      return extra(command);
    });
  }

  it("默认策略下收件箱有新邮件会弹系统通知", async () => {
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      folders: [folder("INBOX", "Inbox", 0)],
    });
    mockSync(3);

    await useMailStore.getState().syncFolder(accountA, "INBOX", true);

    expect(invokeMock).toHaveBeenCalledWith(
      "show_new_mail_notification",
      expect.objectContaining({ body: expect.stringContaining("3") })
    );
  });

  it("总开关关闭后不弹系统通知，但应用内提示照常", async () => {
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      folders: [folder("INBOX", "Inbox", 0)],
    });
    useSettingsStore.setState({ notificationsEnabled: false });
    mockSync(2);

    await useMailStore.getState().syncFolder(accountA, "INBOX", true);

    expect(useMailStore.getState().toasts).toHaveLength(1);
    expect(invokeMock).not.toHaveBeenCalledWith("show_new_mail_notification", expect.anything());
  });

  it("静音账户不弹系统通知，其他账户不受影响", async () => {
    useMailStore.setState({
      accounts: [accountA, accountB],
      selectedAccountId: accountA.id,
      folders: [folder("INBOX", "Inbox", 0)],
    });
    useSettingsStore.setState({ mutedAccountIds: [accountA.id] });
    mockSync(1);

    await useMailStore.getState().syncFolder(accountA, "INBOX", true);
    expect(invokeMock).not.toHaveBeenCalledWith("show_new_mail_notification", expect.anything());

    invokeMock.mockClear();
    await useMailStore.getState().syncFolder(accountB, "INBOX", true);
    expect(invokeMock).toHaveBeenCalledWith(
      "show_new_mail_notification",
      expect.anything()
    );
  });

  it("「仅收件箱」范围下非收件箱文件夹的新邮件不弹通知", async () => {
    useMailStore.setState({
      accounts: [accountA],
      selectedAccountId: accountA.id,
      folders: [folder("INBOX", "Inbox", 0), folder("Sent", "Sent", 0)],
    });
    useSettingsStore.setState({ notificationScope: "inbox" });
    mockSync(2);

    await useMailStore.getState().syncFolder(accountA, "Sent", true);

    expect(useMailStore.getState().toasts).toHaveLength(1);
    expect(invokeMock).not.toHaveBeenCalledWith("show_new_mail_notification", expect.anything());
  });

  it("「仅收件箱」范围下后台同步非当前账户时补查文件夹列表，仍能正确通知", async () => {
    // folders 只存当前账户的文件夹，后台同步 accountB 时不能拿 accountA 的同名文件夹冒充，
    // 必须按账户补查一次 list_folders_from_db 才能拿到正确的 special_use
    useMailStore.setState({
      accounts: [accountA, accountB],
      selectedAccountId: accountA.id,
      folders: [folder("Sent", "Sent", 0)],
    });
    useSettingsStore.setState({ notificationScope: "inbox" });
    mockSync(1, (command) => {
      if (command === "list_folders_from_db") return [folder("INBOX", "Inbox", 0)];
      return undefined;
    });

    await useMailStore.getState().syncFolder(accountB, "INBOX", true);

    expect(invokeMock).toHaveBeenCalledWith("list_folders_from_db", { accountId: accountB.id });
    expect(invokeMock).toHaveBeenCalledWith(
      "show_new_mail_notification",
      expect.anything()
    );
  });

  it("加载更早拉到新邮件时同样受静音策略约束", async () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    useMailStore.setState({ accounts: [accountA], messages: [first], folders: [folder("INBOX", "Inbox", 0)] });
    useSettingsStore.setState({ mutedAccountIds: [accountA.id] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "load_older_messages") {
        return { folder: "INBOX", total_fetched: 5, new_saved: 5, has_more: false };
      }
      if (command === "list_messages_from_db") return [first];
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().loadOlderMessages(accountA, "INBOX");

    expect(useMailStore.getState().toasts).toHaveLength(1);
    expect(invokeMock).not.toHaveBeenCalledWith("show_new_mail_notification", expect.anything());
  });
});

describe("文件夹订阅", () => {
  it("切换订阅状态时调用后端命令并更新本地文件夹", async () => {
    useMailStore.setState({ folders: [folder("INBOX", "Inbox", 0), folder("Newsletters", null, 0)] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "set_folder_subscribed") return undefined;
      return undefined;
    });

    await useMailStore.getState().setFolderSubscribed(accountA, "Newsletters", false);

    expect(invokeMock).toHaveBeenCalledWith("set_folder_subscribed", {
      account: accountA,
      folderName: "Newsletters",
      subscribed: false,
    });
    expect(
      useMailStore.getState().folders.find((f) => f.name === "Newsletters")?.subscribed
    ).toBe(false);
  });

  it("后端拒绝订阅时提示错误并抛出，不改动本地状态", async () => {
    useMailStore.setState({
      folders: [folder("Newsletters", null, 0)],
      toasts: [],
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "set_folder_subscribed") throw new Error("SUBSCRIBE failed");
      return undefined;
    });

    await expect(
      useMailStore.getState().setFolderSubscribed(accountA, "Newsletters", false)
    ).rejects.toThrow();

    const toasts = useMailStore.getState().toasts;
    expect(toasts).toHaveLength(1);
    expect(toasts[0].type).toBe("error");
    expect(useMailStore.getState().folders[0].subscribed).toBe(true);
  });
});

describe("会话线程", () => {
  it("连续打开不同邮件时只显示最后一次请求的会话，迟到的响应不会覆盖", async () => {
    const pending = new Map<string, (rows: MailMessage[]) => void>();
    invokeMock.mockImplementation((command: string, args?: unknown) => {
      if (command === "get_thread_messages") {
        const subject = (args as { subject: string }).subject;
        return new Promise<MailMessage[]>((resolve) => pending.set(subject, resolve));
      }
      return Promise.resolve(undefined);
    });

    const firstRequest = useMailStore.getState().loadThread(accountA.id, "A");
    const secondRequest = useMailStore.getState().loadThread(accountA.id, "B");
    pending.get("B")!([
      message("m-b", accountA.id, "2026-10-20T10:00:00Z", "B"),
      message("m-b2", accountA.id, "2026-10-19T10:00:00Z", "B"),
    ]);
    await secondRequest;
    pending.get("A")!([message("m-a", accountA.id, "2026-10-18T10:00:00Z", "A")]);
    await firstRequest;

    expect(useMailStore.getState().threadMessages.map((m) => m.id)).toEqual(["m-b", "m-b2"]);
    expect(useMailStore.getState().threadLoading).toBe(false);
  });

  it("清空会话后迟到的响应不会把会话塞回列表", async () => {
    const pending = new Map<string, (rows: MailMessage[]) => void>();
    invokeMock.mockImplementation((command: string, args?: unknown) => {
      if (command === "get_thread_messages") {
        const subject = (args as { subject: string }).subject;
        return new Promise<MailMessage[]>((resolve) => pending.set(subject, resolve));
      }
      return Promise.resolve(undefined);
    });

    const request = useMailStore.getState().loadThread(accountA.id, "A");
    useMailStore.getState().clearThread();
    pending.get("A")!([message("m-a", accountA.id, "2026-10-18T10:00:00Z", "A")]);
    await request;

    expect(useMailStore.getState().threadMessages).toEqual([]);
  });
});

describe("批量操作", () => {
  it("全选传入选定 id 时只勾这些邮件，不传则勾全部已加载邮件", () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    const second = message("m-2", accountA.id, "2026-10-19T10:00:00Z", "M2");
    const third = message("m-3", accountA.id, "2026-10-18T10:00:00Z", "M3");
    useMailStore.setState({ messages: [first, second, third], selectedIds: new Set() });

    // 列表带筛选时只勾可见的邮件，否则筛选掉的邮件会被一并批量删除
    useMailStore.getState().selectAllMessages([first.id, second.id]);
    expect([...useMailStore.getState().selectedIds]).toEqual([first.id, second.id]);

    useMailStore.getState().selectAllMessages();
    expect([...useMailStore.getState().selectedIds]).toEqual([first.id, second.id, third.id]);
  });

  it("批量标记已读只处理勾选的邮件并清空勾选", async () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    const second = message("m-2", accountA.id, "2026-10-19T10:00:00Z", "M2");
    useMailStore.setState({
      accounts: [accountA],
      messages: [first, second],
      selectedIds: new Set([first.id]),
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().batchMarkRead(true);

    expect(invokeMock).toHaveBeenCalledWith("toggle_message_read", {
      account: accountA,
      messageId: first.id,
      isRead: true,
    });
    expect(invokeMock).not.toHaveBeenCalledWith("toggle_message_read", {
      account: accountA,
      messageId: second.id,
      isRead: true,
    });
    const state = useMailStore.getState();
    expect(state.messages.find((m) => m.id === first.id)?.is_read).toBe(true);
    expect(state.messages.find((m) => m.id === second.id)?.is_read).toBe(false);
    expect(state.selectedIds.size).toBe(0);
  });

  it("文件夹全部标记已读只改动该账户该文件夹的邮件", async () => {
    const inboxMail = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    const draftsMail = { ...message("m-2", accountA.id, "2026-10-19T10:00:00Z", "M2"), folder: "Drafts" };
    const otherAccountMail = message("m-3", accountB.id, "2026-10-18T10:00:00Z", "M3");
    useMailStore.setState({
      accounts: [accountA, accountB],
      messages: [inboxMail, draftsMail, otherAccountMail],
      selectedMail: inboxMail,
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "mark_folder_read") return 1;
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().markFolderRead(accountA, "INBOX");

    expect(invokeMock).toHaveBeenCalledWith("mark_folder_read", {
      account: accountA,
      folder: "INBOX",
    });
    const state = useMailStore.getState();
    expect(state.messages.find((m) => m.id === "m-1")?.is_read).toBe(true);
    expect(state.messages.find((m) => m.id === "m-2")?.is_read).toBe(false);
    expect(state.messages.find((m) => m.id === "m-3")?.is_read).toBe(false);
    expect(state.selectedMail?.is_read).toBe(true);
  });

  it("批量删除后撤销把邮件放回原位置，且不会调用后端删除", async () => {
    vi.useFakeTimers();
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    const second = message("m-2", accountA.id, "2026-10-19T10:00:00Z", "M2");
    useMailStore.setState({
      accounts: [accountA],
      messages: [first, second],
      selectedIds: new Set([first.id]),
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().batchDelete();
    expect(useMailStore.getState().messages.map((m) => m.id)).toEqual([second.id]);
    expect(useMailStore.getState().selectedIds.size).toBe(0);

    useMailStore.getState().undoDelete();
    expect(useMailStore.getState().messages.map((m) => m.id)).toEqual([first.id, second.id]);
    expect(invokeMock).not.toHaveBeenCalledWith("delete_message", expect.anything());
    vi.useRealTimers();
  });

  it("撤销窗口结束后才真正提交后端删除", async () => {
    vi.useFakeTimers();
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    useMailStore.setState({
      accounts: [accountA],
      messages: [first],
      selectedIds: new Set([first.id]),
    });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().batchDelete();
    expect(invokeMock).not.toHaveBeenCalledWith("delete_message", expect.anything());

    await vi.advanceTimersByTimeAsync(5000);
    expect(invokeMock).toHaveBeenCalledWith("delete_message", {
      account: accountA,
      messageId: first.id,
    });
    vi.useRealTimers();
  });

  it("连续删除时前一批立即提交，撤销只作用于最后一批", async () => {
    vi.useFakeTimers();
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    const second = message("m-2", accountA.id, "2026-10-19T10:00:00Z", "M2");
    useMailStore.setState({ accounts: [accountA], messages: [first, second] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "refresh_unread_counts") return [];
      return undefined;
    });

    await useMailStore.getState().deleteMessage(first.id);
    await useMailStore.getState().deleteMessage(second.id);
    expect(invokeMock).toHaveBeenCalledWith("delete_message", {
      account: accountA,
      messageId: first.id,
    });

    useMailStore.getState().undoDelete();
    expect(useMailStore.getState().messages.map((m) => m.id)).toEqual([second.id]);
    vi.useRealTimers();
  });

  it("发送先登记，撤销窗口内不调用后端 SMTP", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation(async () => undefined);
    const from = { name: null, address: accountA.email_address };
    const to = [{ name: null, address: "b@example.com" }];

    await useMailStore.getState().sendMail(accountA, from, to, [], [], "主题", "正文", null, []);
    // 差 1 毫秒到点也必须仍未发送，否则延迟窗口等于没生效
    await vi.advanceTimersByTimeAsync(4999);
    expect(invokeMock).not.toHaveBeenCalledWith("send_mail", expect.anything());

    await vi.advanceTimersByTimeAsync(1);
    expect(invokeMock).toHaveBeenCalledWith("send_mail", expect.objectContaining({ subject: "主题" }));
    vi.useRealTimers();
  });

  it("勾选已读回执时透传 requestReadReceipt 给后端", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation(async () => undefined);
    const from = { name: null, address: accountA.email_address };
    const to = [{ name: null, address: "b@example.com" }];

    await useMailStore.getState().sendMail(accountA, from, to, [], [], "主题", "正文", null, [], null, true);
    await vi.advanceTimersByTimeAsync(5000);
    expect(invokeMock).toHaveBeenCalledWith(
      "send_mail",
      expect.objectContaining({ subject: "主题", requestReadReceipt: true })
    );
    vi.useRealTimers();
  });

  it("未勾选已读回执时发送请求头开关为 false", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation(async () => undefined);
    const from = { name: null, address: accountA.email_address };
    const to = [{ name: null, address: "b@example.com" }];

    await useMailStore.getState().sendMail(accountA, from, to, [], [], "主题", "正文", null, []);
    await vi.advanceTimersByTimeAsync(5000);
    expect(invokeMock).toHaveBeenCalledWith(
      "send_mail",
      expect.objectContaining({ subject: "主题", requestReadReceipt: false })
    );
    vi.useRealTimers();
  });

  it("撤销发送不调用后端 SMTP，并把内容落回草稿", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "save_draft") return "draft-undone";
      return undefined;
    });
    const from = { name: null, address: accountA.email_address };
    const to = [{ name: null, address: "b@example.com" }];

    await useMailStore.getState().sendMail(accountA, from, to, [], [], "主题", "正文", null, []);
    await vi.advanceTimersByTimeAsync(4999);
    expect(invokeMock).not.toHaveBeenCalledWith("send_mail", expect.anything());

    useMailStore.getState().undoSend();
    // 撤销后即使远超窗口时长也不能再发出
    await vi.advanceTimersByTimeAsync(10000);
    expect(invokeMock).not.toHaveBeenCalledWith("send_mail", expect.anything());
    expect(invokeMock).toHaveBeenCalledWith(
      "save_draft",
      expect.objectContaining({ subject: "主题", draftId: null })
    );
    vi.useRealTimers();
  });

  it("连续发送时前一批立即提交，撤销只作用于最后一封", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "save_draft") return "draft-x";
      return undefined;
    });
    const from = { name: null, address: accountA.email_address };
    const to = [{ name: null, address: "b@example.com" }];

    await useMailStore.getState().sendMail(accountA, from, to, [], [], "第一封", "正文", null, []);
    await useMailStore.getState().sendMail(accountA, from, to, [], [], "第二封", "正文", null, []);
    expect(invokeMock).toHaveBeenCalledWith("send_mail", expect.objectContaining({ subject: "第一封" }));

    await vi.advanceTimersByTimeAsync(4999);
    useMailStore.getState().undoSend();
    await vi.advanceTimersByTimeAsync(10000);
    expect(invokeMock).not.toHaveBeenCalledWith("send_mail", expect.objectContaining({ subject: "第二封" }));
    vi.useRealTimers();
  });

  it("一键退订成功后提示已提交，不改动本地邮件状态", async () => {
    invokeMock.mockResolvedValue(undefined);
    const target = message("m-1", "acc-a", "2025-01-01T00:00:00Z", "促销");
    useMailStore.setState({ messages: [target], selectedMail: target, toasts: [] });

    await useMailStore.getState().sendOneClickUnsubscribe("https://example.com/unsub");

    expect(invokeMock).toHaveBeenCalledWith("send_one_click_unsubscribe", {
      url: "https://example.com/unsub",
    });
    const toasts = useMailStore.getState().toasts;
    expect(toasts).toHaveLength(1);
    expect(toasts[0].type).toBe("success");
    // 退订是否生效取决于对方服务器，本地不能把邮件标成已退订
    expect(useMailStore.getState().selectedMail).toBe(target);
    expect(useMailStore.getState().messages).toEqual([target]);
  });

  it("一键退订失败时弹错误提示并带出后端原因", async () => {
    invokeMock.mockRejectedValue("退订请求被拒绝，服务器返回状态码 400");
    useMailStore.setState({ toasts: [] });

    await useMailStore.getState().sendOneClickUnsubscribe("https://example.com/unsub");

    const toasts = useMailStore.getState().toasts;
    expect(toasts).toHaveLength(1);
    expect(toasts[0].type).toBe("error");
    expect(toasts[0].message).toContain("400");
  });

  it("会议回复成功后标记本地状态并提示已发送", async () => {
    invokeMock.mockResolvedValue(undefined);
    const target = message("m-1", "acc-a", "2025-01-01T00:00:00Z", "会议邀请");
    useMailStore.setState({ messages: [target], selectedMail: target, toasts: [] });

    await useMailStore.getState().sendCalendarRsvp(accountA, "m-1", "accept");

    expect(invokeMock).toHaveBeenCalledWith("send_calendar_rsvp", {
      account: accountA,
      messageId: "m-1",
      reply: "accept",
    });
    const toasts = useMailStore.getState().toasts;
    expect(toasts).toHaveLength(1);
    expect(toasts[0].type).toBe("success");
    // 回复已发出，本地要标记已回复，否则按钮会一直留在阅读器上
    expect(useMailStore.getState().selectedMail?.calendar_reply).toBe("accept");
    expect(useMailStore.getState().messages[0].calendar_reply).toBe("accept");
  });

  it("会议回复失败时弹错误提示且不改本地回复状态", async () => {
    invokeMock.mockRejectedValue("该邮件没有会议邀请");
    const target = message("m-1", "acc-a", "2025-01-01T00:00:00Z", "会议邀请");
    useMailStore.setState({ messages: [target], selectedMail: target, toasts: [] });

    await useMailStore.getState().sendCalendarRsvp(accountA, "m-1", "decline");

    const toasts = useMailStore.getState().toasts;
    expect(toasts).toHaveLength(1);
    expect(toasts[0].type).toBe("error");
    expect(toasts[0].message).toContain("没有会议邀请");
    expect(useMailStore.getState().selectedMail?.calendar_reply).toBe("");
  });

  it("撤销窗口结束后真正发送，并删除原草稿", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation(async () => undefined);
    const from = { name: null, address: accountA.email_address };
    const to = [{ name: null, address: "b@example.com" }];

    await useMailStore.getState().sendMail(accountA, from, to, [], [], "主题", "正文", null, [], "draft-1");
    await vi.advanceTimersByTimeAsync(4999);
    expect(invokeMock).not.toHaveBeenCalledWith("send_mail", expect.anything());

    await vi.advanceTimersByTimeAsync(1);
    expect(invokeMock).toHaveBeenCalledWith("send_mail", expect.objectContaining({ subject: "主题" }));
    expect(invokeMock).toHaveBeenCalledWith("delete_draft", { draftId: "draft-1" });
    vi.useRealTimers();
  });

  it("整表重新加载时清空勾选，追加加载时保留勾选", async () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    useMailStore.setState({ accounts: [accountA], selectedIds: new Set([first.id]) });
    invokeMock.mockImplementation(async () => [first]);

    await useMailStore.getState().loadMessages(accountA.id, "INBOX");
    expect(useMailStore.getState().selectedIds.size).toBe(0);

    useMailStore.setState({ selectedIds: new Set([first.id]) });
    await useMailStore.getState().loadMessages(accountA.id, "INBOX", 50, 0, true);
    expect(useMailStore.getState().selectedIds.size).toBe(1);
  });
});

describe("联系人补全", () => {
  it("不指定账户时按跨账户聚合查询联系人", async () => {
    const contacts = [
      { name: "张三", address: "zhangsan@example.com", count: 3 },
      { name: null, address: "lisi@example.com", count: 1 },
    ];
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_contacts") return contacts;
      return undefined;
    });

    const result = await useMailStore.getState().loadContacts(null);

    expect(invokeMock).toHaveBeenCalledWith("list_contacts", { accountId: null, limit: 50 });
    expect(result).toHaveLength(2);
    expect(result[0].address).toBe("zhangsan@example.com");
  });

  it("查询失败时返回空列表且不弹错误提示", async () => {
    invokeMock.mockRejectedValue(new Error("数据库未初始化"));

    const result = await useMailStore.getState().loadContacts(accountA.id);

    expect(result).toEqual([]);
    expect(useMailStore.getState().toasts).toHaveLength(0);
  });
});

describe("跨账户搜索", () => {
  it("没有选中账户时走全局搜索命令", async () => {
    const hits = [
      message("a-1", accountA.id, "2026-10-20T10:00:00Z", "报表 A"),
      message("b-1", accountB.id, "2026-10-22T10:00:00Z", "报表 B"),
    ];
    useMailStore.setState({ accounts: [accountA, accountB] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "search_all_messages") return hits;
      return undefined;
    });

    await useMailStore.getState().searchMessages(null, "报表");

    expect(invokeMock).toHaveBeenCalledWith("search_all_messages", { query: "报表" });
    expect(invokeMock).not.toHaveBeenCalledWith("search_messages", expect.anything());
    expect(useMailStore.getState().messages.map((m) => m.id)).toEqual(["a-1", "b-1"]);
  });

  it("选中账户时只在当前账户内搜索", async () => {
    invokeMock.mockImplementation(async () => [
      message("a-1", accountA.id, "2026-10-20T10:00:00Z", "报表"),
    ]);

    await useMailStore.getState().searchMessages(accountA.id, "报表");

    expect(invokeMock).toHaveBeenCalledWith("search_messages", {
      accountId: accountA.id,
      query: "报表",
    });
    expect(invokeMock).not.toHaveBeenCalledWith("search_all_messages", expect.anything());
  });

  it("搜索时重置分页状态并清空勾选", async () => {
    const first = message("m-1", accountA.id, "2026-10-20T10:00:00Z", "M1");
    useMailStore.setState({
      hasMoreMessages: true,
      hasMoreOnServer: true,
      selectedIds: new Set([first.id]),
    });
    invokeMock.mockImplementation(async () => [first]);

    await useMailStore.getState().searchMessages(null, "M");

    const state = useMailStore.getState();
    expect(state.hasMoreMessages).toBe(false);
    expect(state.hasMoreOnServer).toBe(false);
    expect(state.selectedIds.size).toBe(0);
  });
});

describe("文件夹排序", () => {
  it("按收件箱、已发送等习惯顺序排列，无用途的自定义文件夹排最后", () => {
    const sorted = sortFolders([
      folder("Projects", null, 0),
      folder("Trash", "Trash", 0),
      folder("INBOX", "Inbox", 0),
      folder("Sent", "Sent", 0),
      folder("Archive", "Archive", 0),
      folder("Drafts", "Drafts", 0),
      folder("Junk", "Junk", 0),
    ]);

    expect(sorted.map((f) => f.special_use ?? f.name)).toEqual([
      "Inbox",
      "Sent",
      "Drafts",
      "Archive",
      "Junk",
      "Trash",
      "Projects",
    ]);
  });

  it("不改动传入的数组", () => {
    const input = [folder("Trash", "Trash", 0), folder("INBOX", "Inbox", 0)];
    sortFolders(input);
    expect(input.map((f) => f.special_use)).toEqual(["Trash", "Inbox"]);
  });
});

describe("文件夹树", () => {
  it("按分隔符把子目录挂到父目录下并标记深度", () => {
    const tree = buildFolderTree([
      folder("INBOX", "Inbox", 0),
      folder("其他文件夹", null, 0),
      folder("其他文件夹/信用卡账单", null, 0),
      folder("其他文件夹/QQ邮件订阅", null, 0),
    ]);

    expect(tree.map((n) => n.folder.name)).toEqual(["INBOX", "其他文件夹"]);
    const parent = tree[1];
    expect(parent.depth).toBe(0);
    expect(parent.children.map((n) => n.folder.name)).toEqual([
      "其他文件夹/信用卡账单",
      "其他文件夹/QQ邮件订阅",
    ]);
    expect(parent.children.every((n) => n.depth === 1)).toBe(true);
  });

  it("子目录只显示路径最后一段，父目录不重复路径", () => {
    const tree = buildFolderTree([
      folder("其他文件夹", null, 0),
      folder("其他文件夹/信用卡账单", null, 0),
    ]);

    expect(tree[0].label).toBe("其他文件夹");
    expect(tree[0].children[0].label).toBe("信用卡账单");
  });

  it("带特殊用途的文件夹即使有父目录也留在顶层", () => {
    const tree = buildFolderTree([
      folder("[Gmail]", null, 0),
      folder("[Gmail]/Sent Mail", "Sent", 0),
      folder("[Gmail]/Drafts", "Drafts", 0),
    ]);

    expect(tree.map((n) => n.folder.name)).toEqual(["[Gmail]", "[Gmail]/Sent Mail", "[Gmail]/Drafts"]);
    expect(tree[0].children).toHaveLength(0);
  });

  it("父目录缺失时子目录退化为顶级目录，不会整棵丢失", () => {
    const tree = buildFolderTree([folder("未注册父目录/子目录", null, 0)]);
    expect(tree.map((n) => n.folder.name)).toEqual(["未注册父目录/子目录"]);
    expect(tree[0].depth).toBe(0);
  });

  it("折叠父目录时隐藏其子目录", () => {
    const tree = buildFolderTree([
      folder("其他文件夹", null, 0),
      folder("其他文件夹/信用卡账单", null, 0),
    ]);
    const collapsed = new Set(["其他文件夹"]);
    expect(flattenFolderTree(tree).map((n) => n.folder.name)).toEqual([
      "其他文件夹",
      "其他文件夹/信用卡账单",
    ]);
    expect(flattenFolderTree(tree, collapsed).map((n) => n.folder.name)).toEqual([
      "其他文件夹",
    ]);
  });
});

describe("默认收件箱", () => {
  it("单账户启动时自动打开收件箱并加载邮件", async () => {
    useMailStore.setState({ accounts: [accountA] });
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_folders_from_db") {
        return [
          folder("Archive", "Archive", 0),
          folder("INBOX", "Inbox", 2),
          folder("Sent", "Sent", 0),
        ];
      }
      if (command === "list_messages_from_db") {
        return [message("m-1", accountA.id, "2026-10-20T10:00:00Z", "欢迎")];
      }
      return undefined;
    });

    await useMailStore.getState().openDefaultMailbox();

    const state = useMailStore.getState();
    expect(state.selectedAccountId).toBe(accountA.id);
    expect(state.selectedFolder).toBe("INBOX");
    expect(state.messages.map((m) => m.id)).toEqual(["m-1"]);
    expect(invokeMock).toHaveBeenCalledWith(
      "list_messages_from_db",
      expect.objectContaining({ accountId: accountA.id, folderName: "INBOX" })
    );
  });

  it("多账户启动时进入统一收件箱", async () => {
    useMailStore.setState({ accounts: [accountA, accountB] });
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      const accountId = (args as { accountId?: string } | undefined)?.accountId;
      if (command === "list_all_inbox_messages") {
        return accountId === accountA.id
          ? [message("a-1", accountA.id, "2026-10-20T10:00:00Z", "A1")]
          : [message("b-1", accountB.id, "2026-10-22T10:00:00Z", "B1")];
      }
      return undefined;
    });

    await useMailStore.getState().openDefaultMailbox();

    const state = useMailStore.getState();
    expect(state.isUnifiedInbox).toBe(true);
    expect(state.selectedAccountId).toBeNull();
    expect(state.messages.map((m) => m.id)).toEqual(["b-1", "a-1"]);
  });

  it("多账户启动时后台补同步各账户收件箱，再刷新统一收件箱列表", async () => {
    useMailStore.setState({ accounts: [accountA, accountB] });
    const inboxFolders = [folder("INBOX", "Inbox", 1)];
    let syncedCount = 0;
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      const params = args as { accountId?: string } | undefined;
      if (command === "list_folders_from_db") return inboxFolders;
      if (command === "sync_folder_messages") {
        syncedCount += 1;
        return { folder: "INBOX", total_fetched: 1, new_saved: 0, has_more: false };
      }
      if (command === "refresh_unread_counts") return [];
      if (command === "list_all_inbox_messages") {
        return params?.accountId === accountA.id
          ? [message("a-1", accountA.id, "2026-10-20T10:00:00Z", "A1")]
          : [message("b-1", accountB.id, "2026-10-22T10:00:00Z", "B1")];
      }
      return undefined;
    });

    await useMailStore.getState().openDefaultMailbox();
    // 后台任务是 fire-and-forget，多轮让出事件循环确保「同步 → 刷新」整条链路跑完
    for (let i = 0; i < 6; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));

    expect(syncedCount).toBe(2);
    expect(invokeMock).toHaveBeenCalledWith("sync_folder_messages", {
      account: accountA,
      folderName: "INBOX",
    });
    expect(invokeMock).toHaveBeenCalledWith("sync_folder_messages", {
      account: accountB,
      folderName: "INBOX",
    });
    expect(useMailStore.getState().messages.map((m) => m.id)).toEqual(["b-1", "a-1"]);
  });
});