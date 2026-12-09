import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { useMailStore, sortFolders, buildFolderTree, flattenFolderTree, MailAccount, MailFolder, MailMessage } from "./mailStore";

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
    date,
    is_read: false,
    is_flagged: false,
    has_attachments: false,
    preview: subject,
    body_text: null,
    body_html: null,
    attachments: [],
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
      .saveDraft("acc-a", "改过的主题", "[]", "[]", "正文", null, "draft-1");

    expect(id).toBe("draft-1");
    const saveCall = invokeMock.mock.calls.find(([command]) => command === "save_draft");
    expect(saveCall?.[1]).toMatchObject({
      accountId: "acc-a",
      subject: "改过的主题",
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

    await useMailStore.getState().saveDraft("acc-a", "新草稿", "[]", "[]", "正文", null);

    const saveCall = invokeMock.mock.calls.find(([command]) => command === "save_draft");
    expect((saveCall?.[1] as { draftId: string | null }).draftId).toBeNull();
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