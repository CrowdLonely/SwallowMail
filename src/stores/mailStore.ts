import { create } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../i18n";
import { useSettingsStore } from "./settingsStore";

export interface Toast {
  id: string;
  message: string;
  type: "info" | "success" | "error";
  createdAt: number;
  /** 可选的行动按钮（如删除后的「撤销」），点击后执行并关闭 Toast。 */
  action?: { label: string; onClick: () => void };
}

export interface MailAddress {
  name: string | null;
  address: string;
}

export interface MailAccount {
  id: string;
  display_name: string;
  email_address: string;
  account_type: string;
  imap_host: string;
  imap_port: number;
  smtp_host: string;
  smtp_port: number;
  username: string;
  /** 后端返回的是解密后的明文密码（本地 SQLite 里以 AES-256-GCM 加密存储）。 */
  password: string;
  use_ssl: boolean;
}

export interface MailFolder {
  name: string;
  display_name: string;
  delimiter: string;
  attributes: string[];
  unread_count: number;
  total_count: number;
  special_use: string | null;
  /** 是否订阅（对应 IMAP SUBSCRIBE 状态）。未订阅的文件夹默认不进侧边栏，但仍参与同步。 */
  subscribed: boolean;
}

export interface Attachment {
  filename: string;
  content_type: string;
  size: number;
}

export interface MailMessage {
  id: string;
  account_id: string;
  folder: string;
  uid: number;
  subject: string;
  from: MailAddress[];
  to: MailAddress[];
  cc: MailAddress[];
  date: string | null;
  is_read: boolean;
  is_flagged: boolean;
  has_attachments: boolean;
  preview: string;
  body_text: string | null;
  body_html: string | null;
  attachments: Attachment[];
}

export interface ComposeAttachment {
  filename: string;
  content_type: string;
  data: number[];
}

export interface MailRule {
  id: string;
  account_id: string;
  field: "subject" | "from" | "to";
  operator: "contains" | "equals" | "startswith" | "endswith";
  value: string;
  action: "move-to" | "mark-read" | "mark-flagged" | "delete";
  action_value: string;
  enabled: boolean;
}

export interface FolderMapping {
  sent: string | null;
  drafts: string | null;
  trash: string | null;
  junk: string | null;
}

/** 收件人自动补全用的联系人：从本地历史邮件的发件人与收件人聚合而来。 */
export interface Contact {
  name: string | null;
  address: string;
  /** 出现过的邮件数，越大越靠前。 */
  count: number;
}

/**
 * 文件夹展示顺序：收件箱 → 已发送 → 草稿箱 → 已归档 → 垃圾邮件 → 已删除，
 * 星标/重要这类虚拟文件夹排在其后，没有用途属性的自定义文件夹排在最后并按显示名排序。
 * 后端 SQL 没有 ORDER BY，顺序完全取决于插入顺序，所以统一在这里排一次。
 */
const SPECIAL_USE_RANK: Record<string, number> = {
  Inbox: 0,
  Sent: 1,
  Drafts: 2,
  Archive: 3,
  Junk: 4,
  Trash: 5,
  Flagged: 6,
  Important: 7,
};

export function sortFolders(folders: MailFolder[]): MailFolder[] {
  const rankOf = (folder: MailFolder) =>
    folder.special_use ? SPECIAL_USE_RANK[folder.special_use] ?? 8 : 8;
  return [...folders].sort((a, b) => {
    const rankDiff = rankOf(a) - rankOf(b);
    if (rankDiff !== 0) return rankDiff;
    return a.display_name.localeCompare(b.display_name, "zh-CN");
  });
}

/** 侧边栏的文件夹树节点：`depth` 用于缩进，`children` 是同一父目录下的子文件夹。 */
export interface FolderTreeNode {
  folder: MailFolder;
  /** 树里展示的名字：子目录只取路径最后一段，父目录已经显示过前面的路径 */
  label: string;
  depth: number;
  children: FolderTreeNode[];
}

/** 取显示名的最后一段；分隔符缺失时按 `/` 兜底，避免整段路径重复显示 */
function leafLabel(folder: MailFolder): string {
  const delimiter = folder.delimiter || "/";
  const parts = folder.display_name.split(delimiter);
  return parts[parts.length - 1] || folder.display_name;
}

/**
 * 按 IMAP 分隔符把扁平的文件夹列表还原成目录树。
 *
 * 服务器返回的 `name` 是完整路径（如 `其他文件夹/信用卡账单`），直接平铺会让子目录
 * 看起来和一级目录同级。父目录不在列表里时按顶级目录处理，避免子目录整棵丢失。
 * 带 `special_use` 的文件夹一律留在顶层：收件箱/已发送/草稿箱要按固定顺序排在最前，
 * 挂到 `[Gmail]` 这类父目录下会打乱用户要求的顺序。
 */
export function buildFolderTree(folders: MailFolder[]): FolderTreeNode[] {
  const nodes = new Map<string, FolderTreeNode>();
  for (const folder of folders) {
    nodes.set(folder.name, { folder, label: folder.display_name, depth: 0, children: [] });
  }

  const roots: FolderTreeNode[] = [];
  for (const folder of folders) {
    const node = nodes.get(folder.name)!;
    const delimiter = folder.delimiter;
    const parentName =
      !folder.special_use && delimiter && folder.name.includes(delimiter)
        ? folder.name.slice(0, folder.name.lastIndexOf(delimiter))
        : null;
    const parent = parentName ? nodes.get(parentName) : undefined;
    if (parent && parent !== node) {
      parent.children.push(node);
    } else {
      roots.push(node);
    }
  }

  const assignDepth = (list: FolderTreeNode[], depth: number) => {
    for (const node of list) {
      node.depth = depth;
      node.label = depth > 0 ? leafLabel(node.folder) : node.folder.display_name;
      assignDepth(node.children, depth + 1);
    }
  };
  assignDepth(roots, 0);
  return roots;
}

/** 按树的先序展开成可渲染的一维列表；`collapsed` 里的目录跳过其子节点。 */
export function flattenFolderTree(
  nodes: FolderTreeNode[],
  collapsed: Set<string> = new Set()
): FolderTreeNode[] {
  const flat: FolderTreeNode[] = [];
  const walk = (list: FolderTreeNode[]) => {
    for (const node of list) {
      flat.push(node);
      if (!collapsed.has(node.folder.name)) walk(node.children);
    }
  };
  walk(nodes);
  return flat;
}

export interface SyncResult {
  folder: string;
  total_fetched: number;
  new_saved: number;
  has_more: boolean;
  /** 服务器 UIDVALIDITY 已变化（本地缓存被整目录清空并重拉），列表需丢弃旧数据重新加载。 */
  uid_reset: boolean;
}

/**
 * 静默同步的在途标记（accountId + folder）。
 *
 * 静默同步不再置 `syncing`，原本靠它挡并发的效果随之消失；IDLE 连续推送或轮询与 IDLE 撞车时
 * 会对同一文件夹重复拉取并弹两遍通知，这里用一个模块级 Set 兜住。
 */
const silentSyncInFlight = new Set<string>();

/**
 * 会话线程请求的序号。
 *
 * 连续点开不同邮件时，先发的请求可能后到，会把上一封邮件的会话盖到当前这封上，
 * 表现为「会话有时合并、有时不合并」；只接受最后一次请求的结果。
 */
let threadRequestSeq = 0;

interface MailState {
  accounts: MailAccount[];
  folders: MailFolder[];
  messages: MailMessage[];
  selectedAccountId: string | null;
  selectedFolder: string | null;
  selectedMail: MailMessage | null;
  isUnifiedInbox: boolean;
  loading: boolean;
  syncing: boolean;
  sending: boolean;
  searching: boolean;
  searchQuery: string;
  threadMessages: MailMessage[];
  threadLoading: boolean;
  error: string | null;
  storeInitialized: boolean;
  autoSyncTimer: ReturnType<typeof setInterval> | null;
  toasts: Toast[];
  hasMoreMessages: boolean;
  /** 服务器上是否还有更早的邮件可以继续拉取。 */
  hasMoreOnServer: boolean;
  loadingOlder: boolean;
  /** 各账户收件箱未读数之和，供侧边栏「统一收件箱」徽标使用。 */
  unifiedUnread: number;
  /** 所有账户收件箱未读总数，用于任务栏标题与托盘提示的角标。 */
  totalUnread: number;
  /** 批量操作勾选的邮件 id；切换文件夹或重新加载列表时清空。 */
  selectedIds: Set<string>;

  initStore: () => Promise<void>;
  setSelectedAccount: (id: string) => void;
  setSelectedFolder: (name: string) => void;
  setSelectedMail: (mail: MailMessage | null) => void;
  setUnifiedInbox: (enabled: boolean) => void;
  addAccount: (account: MailAccount) => Promise<void>;
  loadAccounts: () => Promise<void>;
  /**
   * 启动后的默认落脚点：单账户直接打开该账户的收件箱，多账户打开统一收件箱。
   * 旧实现只加载账户列表，什么都不选中，用户进来看到的是一片空白。
   */
  openDefaultMailbox: () => Promise<void>;
  deleteAccount: (accountId: string) => Promise<void>;
  connectAndLoadFolders: (account: MailAccount) => Promise<MailFolder[]>;
  loadFolders: (accountId: string) => Promise<void>;
  /** 从服务器重新拉取文件夹列表（服务器端新增/删除文件夹后本地才能看到）。 */
  refreshFolders: (accountId: string) => Promise<void>;
  /**
   * 切换文件夹订阅状态：先改服务器再改本地，失败时抛出并提示。
   * 未订阅的文件夹仍参与同步，只是不在侧边栏展示。
   */
  setFolderSubscribed: (
    account: MailAccount,
    folderName: string,
    subscribed: boolean
  ) => Promise<void>;
  /** 立即收取：刷新文件夹列表并增量同步所有文件夹。 */
  fetchNow: () => Promise<void>;
  syncFolder: (account: MailAccount, folderName: string, silent?: boolean) => Promise<SyncResult>;
  loadOlderMessages: (account: MailAccount, folderName: string) => Promise<void>;
  loadMessages: (accountId: string, folder: string, limit?: number, offset?: number, append?: boolean, silent?: boolean) => Promise<void>;
  loadUnifiedInbox: (silent?: boolean, extraByAccount?: Record<string, number>) => Promise<void>;
  fetchBody: (account: MailAccount, messageId: string, folderName: string, uid: number) => Promise<MailMessage>;
  sendMail: (account: MailAccount, from: MailAddress, to: MailAddress[], cc: MailAddress[], subject: string, bodyText: string, bodyHtml: string | null, attachments?: ComposeAttachment[]) => Promise<void>;
  toggleRead: (messageId: string, isRead: boolean) => Promise<void>;
  toggleFlagged: (messageId: string, isFlagged: boolean) => Promise<void>;
  deleteMessage: (messageId: string) => Promise<void>;
  searchMessages: (accountId: string | null, query: string) => Promise<void>;
  clearSearch: () => void;
  loadThread: (accountId: string, subject: string) => Promise<void>;
  clearThread: () => void;
  saveAttachment: (account: MailAccount, folderName: string, uid: number, filename: string) => Promise<void>;
  openAttachment: (account: MailAccount, folderName: string, uid: number, filename: string) => Promise<void>;
  saveDraft: (accountId: string, subject: string, sender: string, recipients: string, bodyText: string | null, bodyHtml: string | null, draftId?: string | null) => Promise<string>;
  deleteDraft: (draftId: string) => Promise<void>;
  updateAccount: (account: MailAccount) => Promise<void>;
  startAutoSync: (intervalMs?: number) => void;
  stopAutoSync: () => void;
  refreshUnreadCounts: (accountId: string) => Promise<void>;
  syncUnreadFromServer: (account: MailAccount) => Promise<void>;
  refreshAllUnreadCounts: () => Promise<void>;
  recomputeUnifiedUnread: () => Promise<void>;
  showToast: (
    message: string,
    type?: "info" | "success" | "error",
    action?: Toast["action"],
    durationMs?: number
  ) => string;
  dismissToast: (id: string) => void;
  moveMessage: (messageId: string, destFolder: string) => Promise<void>;
  toggleSelection: (messageId: string) => void;
  /** 传入 ids 时只勾这些邮件（列表筛选后的可见项），不传则勾全部已加载邮件 */
  selectAllMessages: (ids?: string[]) => void;
  clearSelection: () => void;
  batchMarkRead: (isRead: boolean) => Promise<void>;
  /** 把某个文件夹下的所有邮件标记为已读（右键菜单「全部标记已读」）。 */
  markFolderRead: (account: MailAccount, folderName: string) => Promise<void>;
  batchMarkFlagged: (isFlagged: boolean) => Promise<void>;
  batchDelete: () => Promise<void>;
  batchMove: (destFolder: string) => Promise<void>;
  undoDelete: () => void;
  saveRule: (rule: MailRule) => Promise<void>;
  listRules: (accountId: string) => Promise<MailRule[]>;
  loadContacts: (accountId?: string | null) => Promise<Contact[]>;
  deleteRule: (ruleId: string) => Promise<void>;
  saveFolderMapping: (accountId: string, mapping: FolderMapping) => Promise<void>;
  getFolderMapping: (accountId: string) => Promise<FolderMapping>;
}

export const useMailStore = create<MailState>((set, get) => {
  /**
   * 找到消息所属账户。
   * 统一收件箱里 selectedAccountId 是 null，旧实现因此直接跳过所有操作（已读/星标/删除点了没反应），
   * 只能靠消息自带的 account_id 反查。
   */
  const findAccountForMessage = (messageId: string) => {
    const state = get();
    const message =
      state.messages.find((m) => m.id === messageId) ??
      (state.selectedMail?.id === messageId ? state.selectedMail : null);
    return (
      state.accounts.find((a) => a.id === message?.account_id) ??
      state.accounts.find((a) => a.id === state.selectedAccountId) ??
      null
    );
  };

  /**
   * 批量操作公共流程：逐条串行调用后端命令（串行避免瞬间打满 IMAP 连接池），
   * 返回成功 id、失败条数与涉及的账户，由调用方决定本地列表如何更新。
   */
  const invokeForSelectedMessages = async (
    ids: Set<string>,
    messages: MailMessage[],
    command: string,
    extraArgs: Record<string, unknown> = {}
  ) => {
    const succeeded = new Set<string>();
    const accountIds = new Set<string>();
    let failed = 0;
    for (const msg of messages) {
      if (!ids.has(msg.id)) continue;
      const account = findAccountForMessage(msg.id);
      if (!account) {
        failed += 1;
        continue;
      }
      try {
        await invoke(command, { account, messageId: msg.id, ...extraArgs });
        succeeded.add(msg.id);
        accountIds.add(account.id);
      } catch {
        failed += 1;
      }
    }
    return { succeeded, failed, accountIds: [...accountIds] };
  };

  /**
   * 删除采用「延迟提交」：本地立刻从列表移除，5 秒内可撤销，
   * 窗口结束才真正调用后端（后端会把邮件移到服务器废纸篓）。
   * 撤销因此不需要反向 MOVE，也不会遇到服务器重新分配 UID 的问题。
   */
  const UNDO_DELETE_WINDOW_MS = 5000;
  interface PendingDeleteBatch {
    timer: ReturnType<typeof setTimeout>;
    toastId: string;
    commit: () => Promise<void>;
    restore: () => void;
  }
  let pendingDelete: PendingDeleteBatch | null = null;

  /** 立即提交上一次尚未到点的删除，避免连续删除时前一批被撤销记录覆盖。 */
  const commitPendingDelete = () => {
    if (!pendingDelete) return;
    const batch = pendingDelete;
    pendingDelete = null;
    clearTimeout(batch.timer);
    // 旧 Toast 还留着「撤销」按钮，但撤销记录已被新一批接管，必须一起关掉
    get().dismissToast(batch.toastId);
    void batch.commit();
  };

  /**
   * 登记一批待删除邮件：移除本地行 + 弹出带「撤销」的 Toast，窗口结束再执行 commit。
   */
  const scheduleDeferredDelete = (
    targets: { message: MailMessage; index: number }[],
    commit: () => Promise<void>,
    toastMessage: string
  ) => {
    if (targets.length === 0) return;
    commitPendingDelete();
    const ids = new Set(targets.map((t) => t.message.id));
    set((s) => ({
      messages: s.messages.filter((m) => !ids.has(m.id)),
      selectedMail: s.selectedMail && ids.has(s.selectedMail.id) ? null : s.selectedMail,
    }));

    const restore = () => {
      set((s) => {
        const existing = new Set(s.messages.map((m) => m.id));
        const restored = [...s.messages];
        for (const target of targets) {
          if (existing.has(target.message.id)) continue;
          restored.splice(Math.min(target.index, restored.length), 0, target.message);
        }
        return { messages: restored };
      });
    };

    const timer = setTimeout(() => {
      if (pendingDelete?.timer === timer) pendingDelete = null;
      void commit();
    }, UNDO_DELETE_WINDOW_MS);

    const toastId = get().showToast(toastMessage, "info", { label: i18n.t("toast.undo"), onClick: () => get().undoDelete() }, UNDO_DELETE_WINDOW_MS + 500);
    pendingDelete = { timer, toastId, commit, restore };
  };

  /**
   * 单账户最多同时挂几条 IDLE 连接，与后端 `IDLE_MAX_FOLDERS_PER_ACCOUNT` 保持一致。
   * 服务器对同账户并发连接有上限，全文件夹都挂会被限流或互踢。
   */
  const IDLE_MAX_FOLDERS = 4;
  /** 收件箱优先，其次草稿/垃圾箱，再到其它特殊文件夹，最后是自定义文件夹。 */
  const idleFolderWeight = (folder: MailFolder): number => {
    if (folder.special_use === "Inbox") return 0;
    if (folder.special_use === "Drafts" || folder.special_use === "Junk") return 1;
    if (folder.special_use) return 2;
    return 3;
  };

  /**
   * 为账户的重点文件夹启动 IMAP IDLE；失败时静默回退到定时轮询。
   * 后端对同一文件夹的监听是幂等的，重复调用不会重复登录。
   */
  const startIdleWatchers = (accountId: string, folders: MailFolder[]) => {
    const account = get().accounts.find((a) => a.id === accountId);
    if (!account) return;
    const targets = [...folders]
      .sort((a, b) => idleFolderWeight(a) - idleFolderWeight(b))
      .slice(0, IDLE_MAX_FOLDERS);
    for (const folder of targets) {
      invoke("start_idle_watch", { account, folderName: folder.name }).catch(() => {});
    }
  };

  return {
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

  initStore: async () => {
    try {
      await invoke("init_store");
      set({ storeInitialized: true });
    } catch (e) {
      set({ error: String(e) });
    }
  },

  setSelectedAccount: (id) => set({ selectedAccountId: id, selectedFolder: null, selectedMail: null, folders: [], messages: [], searchQuery: "", isUnifiedInbox: false, hasMoreMessages: false, hasMoreOnServer: false }),
  setSelectedFolder: (name) => set({ selectedFolder: name, selectedMail: null, messages: [], searchQuery: "", isUnifiedInbox: false, hasMoreMessages: false, hasMoreOnServer: false }),
  setSelectedMail: (mail) => set({ selectedMail: mail }),
  setUnifiedInbox: (enabled) => set({ isUnifiedInbox: enabled, selectedAccountId: null, selectedFolder: null, selectedMail: null, messages: [], searchQuery: "", hasMoreMessages: false, hasMoreOnServer: false }),

  loadUnifiedInbox: async (silent = false, extraByAccount = {}) => {
    if (!silent) set({ loading: true, error: null });
    try {
      // 各账户并行拉取：旧实现串行 await，账户越多等待越久
      const current = get().messages;
      const results = await Promise.all(
        get().accounts.map((account) => {
          // 每个账户的窗口取「已加载 + 本轮新增」，窗口只增不减：
          // 固定取 50 封时新邮件一到就把最旧的一封挤出列表，跨页边界的会话会突然散成两个分组
          const loaded = silent ? current.filter((m) => m.account_id === account.id).length : 0;
          const limit = Math.max(loaded + (extraByAccount[account.id] ?? 0), 50);
          return invoke<MailMessage[]>("list_all_inbox_messages", { accountId: account.id, limit });
        })
      );
      const allMessages = results.flat().sort((a, b) => {
        const da = a.date ? new Date(a.date).getTime() : 0;
        const db = b.date ? new Date(b.date).getTime() : 0;
        return db - da;
      });
      set({ messages: allMessages, loading: false, hasMoreMessages: false });
    } catch (e) {
      set({ loading: false, error: String(e) });
    }
  },

  addAccount: async (account) => {
    try {
      await invoke("save_account_to_db", { account });
      set((state) => ({ accounts: [...state.accounts, account] }));
    } catch (e) {
      set({ error: String(e) });
    }
  },

  loadAccounts: async () => {
    set({ loading: true, error: null });
    try {
      const accounts = await invoke<MailAccount[]>("list_accounts_from_db");
      set({ accounts, loading: false });
      // 启动后即为每个账户的重点文件夹挂上 IDLE，不必等用户点开账户
      for (const account of accounts) {
        void invoke<MailFolder[]>("list_folders_from_db", { accountId: account.id })
          .then((folders) => startIdleWatchers(account.id, folders))
          .catch(() => {});
      }
      void get().refreshAllUnreadCounts();
      // 启动时用服务器口径纠正一次未读数，避免其他客户端已读的邮件在本地一直显示未读
      for (const account of accounts) {
        void get().syncUnreadFromServer(account);
      }
    } catch (e) {
      set({ loading: false, error: String(e) });
    }
  },

  openDefaultMailbox: async () => {
    const state = get();
    // 用户已经手动选过账户/统一收件箱时不要抢走他的视图
    if (state.accounts.length === 0 || state.selectedAccountId || state.isUnifiedInbox) return;

    if (state.accounts.length > 1) {
      set({ isUnifiedInbox: true, selectedAccountId: null, selectedFolder: null });
      await get().loadUnifiedInbox();
      // 统一收件箱只读本地缓存；首次启动或新账户时缓存为空，后台补一次各账户收件箱同步再刷新列表
      for (const account of state.accounts) {
        void invoke<MailFolder[]>("list_folders_from_db", { accountId: account.id })
          .then((folders) => {
            if (!Array.isArray(folders)) return;
            const inbox = folders.find((f) => f.special_use === "Inbox");
            if (inbox) return get().syncFolder(account, inbox.name);
          })
          .then(() => {
            if (get().isUnifiedInbox) void get().loadUnifiedInbox();
          })
          .catch(() => {});
      }
      return;
    }

    const account = state.accounts[0];
    await get().loadFolders(account.id);
    // 本地还没有文件夹记录（比如刚升级或数据库被清空）时，先连服务器拉一次
    if (get().folders.length === 0) {
      try {
        await get().connectAndLoadFolders(account);
      } catch {
        return;
      }
    }
    const folders = get().folders;
    // 后端已把 \Inbox 属性识别出来；实在没有就用列表第一个，避免进来一片空白
    const inbox = folders.find((f) => f.special_use === "Inbox") ?? folders[0];
    set({ selectedAccountId: account.id, isUnifiedInbox: false });
    if (!inbox) return;

    set({ selectedFolder: inbox.name });
    await get().loadMessages(account.id, inbox.name);

    // 先展示本地缓存，再在后台补一次增量同步，新邮件到达时列表会自动刷新
    void get()
      .syncFolder(account, inbox.name)
      .then(() => {
        const latest = get();
        if (latest.selectedAccountId === account.id && latest.selectedFolder === inbox.name) {
          void latest.loadMessages(account.id, inbox.name);
        }
      })
      .catch(() => {});
  },

  deleteAccount: async (accountId) => {
    try {
      await invoke("delete_account_from_db", { accountId });
      // 后端已删掉该账户的邮件/文件夹/规则，前端必须同步清空，否则会继续展示已不存在的邮件
      set((state) => {
        const removedSelected = state.selectedAccountId === accountId;
        return {
          accounts: state.accounts.filter((a) => a.id !== accountId),
          selectedAccountId: removedSelected ? null : state.selectedAccountId,
          folders: removedSelected ? [] : state.folders,
          messages: removedSelected ? [] : state.messages,
          selectedMail: removedSelected ? null : state.selectedMail,
          selectedFolder: removedSelected ? null : state.selectedFolder,
          isUnifiedInbox: removedSelected ? false : state.isUnifiedInbox,
          selectedIds: removedSelected ? new Set<string>() : state.selectedIds,
        };
      });
      useSettingsStore.getState().removeSignature(accountId);
      void get().refreshAllUnreadCounts();
      get().showToast(i18n.t("toast.accountDeleted"), "success");
    } catch (e) {
      set({ error: String(e) });
      get().showToast(i18n.t("toast.deleteFailed", { error: String(e) }), "error");
    }
  },

  connectAndLoadFolders: async (account) => {
    set({ loading: true, error: null });
    try {
      const folders = sortFolders(
        await invoke<MailFolder[]>("connect_and_fetch_folders", { account })
      );
      await invoke("save_folders_to_db", { accountId: account.id, folders });
      set({ folders, loading: false });
      startIdleWatchers(account.id, folders);
      return folders;
    } catch (e) {
      set({ loading: false, error: String(e) });
      throw e;
    }
  },

  loadFolders: async (accountId) => {
    set({ loading: true, error: null });
    try {
      const folders = sortFolders(
        await invoke<MailFolder[]>("list_folders_from_db", { accountId })
      );
      set({ folders, loading: false });
      startIdleWatchers(accountId, folders);
    } catch (e) {
      set({ loading: false, error: String(e) });
    }
  },

  /**
   * 从服务器重新拉取文件夹列表。
   * 旧实现只在连接账户时刷新一次，服务器端新建的文件夹永远看不到。
   */
  refreshFolders: async (accountId) => {
    const account = get().accounts.find((a) => a.id === accountId);
    if (!account) return;
    try {
      const folders = sortFolders(
        await invoke<MailFolder[]>("connect_and_fetch_folders", { account })
      );
      await invoke("save_folders_to_db", { accountId, folders });
      set({ folders });
      startIdleWatchers(accountId, folders);
    } catch (e) {
      get().showToast(i18n.t("toast.folderRefreshFailed", { error: String(e) }), "error");
    }
  },

  setFolderSubscribed: async (account, folderName, subscribed) => {
    try {
      await invoke("set_folder_subscribed", { account, folderName, subscribed });
      set((state) => ({
        folders: state.folders.map((f) =>
          f.name === folderName ? { ...f, subscribed } : f
        ),
      }));
    } catch (e) {
      get().showToast(i18n.t("toast.subscribeFailed", { error: String(e) }), "error");
      throw e;
    }
  },

  /**
   * 立即收取：刷新各账户文件夹列表，再逐文件夹增量同步。
   *
   * 直接调 `sync_folder_messages` 而不是 `syncFolder`，避免每个文件夹弹一条 Toast；
   * 全部结束后只汇总一条结果。账户之间并行，账户内文件夹串行，避免瞬间打满连接池。
   */
  fetchNow: async () => {
    const state = get();
    if (state.syncing || state.accounts.length === 0) return;
    set({ syncing: true, error: null });
    let newSaved = 0;
    let failedAccounts = 0;

    await Promise.all(
      state.accounts.map(async (account) => {
        try {
          const folders = sortFolders(
            await invoke<MailFolder[]>("connect_and_fetch_folders", { account })
          );
          await invoke("save_folders_to_db", { accountId: account.id, folders });
          if (get().selectedAccountId === account.id) set({ folders });
          startIdleWatchers(account.id, folders);
          for (const folder of folders) {
            const result = await invoke<SyncResult>("sync_folder_messages", {
              account,
              folderName: folder.name,
            });
            newSaved += result.new_saved;
          }
          await get().refreshUnreadCounts(account.id);
        } catch {
          failedAccounts += 1;
        }
      })
    );

    set({ syncing: false });
    await get().refreshAllUnreadCounts();

    const latest = get();
    if (latest.isUnifiedInbox) {
      void latest.loadUnifiedInbox();
    } else if (latest.selectedAccountId && latest.selectedFolder) {
      const account = latest.accounts.find((a) => a.id === latest.selectedAccountId);
      if (account) void latest.loadMessages(account.id, latest.selectedFolder);
    }

    if (failedAccounts > 0) {
      get().showToast(i18n.t("toast.fetchPartialFailed", { count: failedAccounts }), "error");
    } else {
      get().showToast(i18n.t("toast.fetchDone", { count: newSaved }), "success");
    }
  },

  syncFolder: async (account, folderName, silent = false) => {
    const flightKey = `${account.id}|${folderName}`;
    if (silent) {
      // 同一文件夹已有静默同步在跑时直接跳过，避免重复拉取与重复通知
      if (silentSyncInFlight.has(flightKey)) {
        return {
          folder: folderName,
          total_fetched: 0,
          new_saved: 0,
          has_more: false,
          uid_reset: false,
        };
      }
      silentSyncInFlight.add(flightKey);
    } else {
      set({ syncing: true, error: null });
    }
    try {
      const result = await invoke<SyncResult>("sync_folder_messages", { account, folderName });
      if (!silent) set({ syncing: false });
      set((state) => ({
        // 增量同步的 has_more 只表示「首次同步发现更早邮件」，不能把已加载完的状态重置掉
        hasMoreOnServer: state.hasMoreOnServer || result.has_more,
      }));
      await get().refreshUnreadCounts(account.id);
      void get().refreshAllUnreadCounts();
      if (result.uid_reset) {
        // 服务器 UIDVALIDITY 变了，本地缓存已被整目录清空重拉；
        // 不重新加载列表的话界面上还挂着已经不存在于数据库的旧邮件
        const state = get();
        if (state.selectedAccountId === account.id && state.selectedFolder === folderName) {
          void state.loadMessages(account.id, folderName, 50, 0, false, true);
        }
        void state.recomputeUnifiedUnread();
      }
      if (result.new_saved > 0) {
        // 文案里只放本地化显示名：IMAP 原始文件夹名是 Modified UTF-7，直接拼进去会中英混编、乱码
        const folderLabel = get().folders.find((f) => f.name === folderName)?.display_name;
        const body = folderLabel
          ? i18n.t("toast.newMailInFolder", { folder: folderLabel, count: result.new_saved })
          : i18n.t("toast.newMail", { count: result.new_saved });
        get().showToast(body, "success");
        try {
          // 走自建命令而不是插件：插件在 dev 模式下不设 AUMID，Windows 会把通知归到 PowerShell
          await invoke("show_new_mail_notification", { title: i18n.t("app.name"), body });
        } catch {}
      }
      return result;
    } catch (e) {
      if (!silent) set({ syncing: false, error: String(e) });
      get().showToast(i18n.t("toast.syncFailed", { error: String(e) }), "error");
      throw e;
    } finally {
      if (silent) silentSyncInFlight.delete(flightKey);
    }
  },

  loadOlderMessages: async (account, folderName) => {
    if (get().loadingOlder) return;
    const currentCount = get().messages.length;
    set({ loadingOlder: true });
    try {
      const result = await invoke<SyncResult>("load_older_messages", { account, folderName, limit: 50 });
      if (result.uid_reset) {
        // 翻页时发现 UIDVALIDITY 变了，后端已清空目录并按首次同步重拉最新一页；
        // 此时再按 offset 追加会与已被清掉的旧列表错位，改为整表重载第一页
        await get().loadMessages(account.id, folderName, 50, 0, false, true);
      } else {
        // 只把新拉到的旧邮件追加到列表末尾：
        // 旧实现用 loadMessages(limit=总数) 整表重载，会触发 loading 态并把滚动位置顶回顶部。
        await get().loadMessages(
          account.id,
          folderName,
          Math.max(result.new_saved, 50),
          currentCount,
          true
        );
      }
      set({ loadingOlder: false, hasMoreOnServer: result.has_more });
      // 历史邮件按未读入库，库里未读数变了但 folders 里的计数还是旧值，必须重算一次徽标
      await get().refreshUnreadCounts(account.id);
      void get().recomputeUnifiedUnread();
      if (result.total_fetched === 0) {
        get().showToast(i18n.t("toast.noOlder"), "info");
      } else if (result.new_saved > 0) {
        // 「加载更早」拉到的邮件本地从没出现过，和增量同步一样要给应用内提示与系统通知，
        // 否则列表里突然多出一批未读邮件，用户完全不知道它们是什么时候进来的
        const body = i18n.t("toast.loadedOlder", { count: result.new_saved });
        get().showToast(body, "success");
        try {
          await invoke("show_new_mail_notification", { title: i18n.t("app.name"), body });
        } catch {}
      }
    } catch (e) {
      set({ loadingOlder: false });
      get().showToast(i18n.t("toast.loadOlderFailed", { error: String(e) }), "error");
    }
  },

  loadMessages: async (accountId, folder, limit = 50, offset = 0, append = false, silent = false) => {
    if (!append && !silent) set({ loading: true, error: null });
    try {
      // 多取一条判断是否还有下一页，避免「正好 50 封」时一直显示加载中
      const rows = await invoke<MailMessage[]>("list_messages_from_db", {
        accountId,
        folderName: folder,
        limit: limit + 1,
        offset,
      });
      const hasMore = rows.length > limit;
      const messages = hasMore ? rows.slice(0, limit) : rows;
      set((state) => ({
        messages: append ? [...state.messages, ...messages] : messages,
        hasMoreMessages: hasMore,
        loading: false,
        // 整表重载（切文件夹/搜索）时旧的勾选已经不在列表里，继续保留会误操作到看不见的邮件；
        // 后台静默刷新仍保留当前列表里的勾选，否则轮询一来用户的多选就被清空
        selectedIds: append
          ? state.selectedIds
          : silent
            ? new Set([...state.selectedIds].filter((id) => messages.some((m) => m.id === id)))
            : new Set<string>(),
      }));
    } catch (e) {
      set({ loading: false, error: String(e) });
    }
  },

  fetchBody: async (account, messageId, folderName, uid) => {
    const msg = await invoke<MailMessage>("fetch_message_body", { account, messageId, folderName, uid });
    set((state) => ({
      selectedMail: state.selectedMail?.id === messageId ? msg : state.selectedMail,
      messages: state.messages.map((m) => m.id === messageId ? msg : m),
    }));
    return msg;
  },

  sendMail: async (account, from, to, cc, subject, bodyText, bodyHtml, attachments) => {
    set({ sending: true, error: null });
    try {
      await invoke("send_mail", { account, from, to, cc, subject, bodyText, bodyHtml, attachments: attachments || [] });
      set({ sending: false });
      get().showToast(i18n.t("toast.mailSent"), "success");
    } catch (e) {
      set({ sending: false, error: String(e) });
      get().showToast(i18n.t("toast.sendFailed", { error: String(e) }), "error");
      throw e;
    }
  },

  toggleRead: async (messageId, isRead) => {
    const account = findAccountForMessage(messageId);
    if (account) {
      await invoke("toggle_message_read", { account, messageId, isRead });
      void get().refreshUnreadCounts(account.id);
      void get().recomputeUnifiedUnread();
    }
    set((s) => ({
      messages: s.messages.map((m) => m.id === messageId ? { ...m, is_read: isRead } : m),
      selectedMail: s.selectedMail?.id === messageId ? { ...s.selectedMail, is_read: isRead } : s.selectedMail,
    }));
  },

  toggleFlagged: async (messageId, isFlagged) => {
    const account = findAccountForMessage(messageId);
    if (account) {
      await invoke("toggle_message_flagged", { account, messageId, isFlagged });
    }
    set((s) => ({
      messages: s.messages.map((m) => m.id === messageId ? { ...m, is_flagged: isFlagged } : m),
      selectedMail: s.selectedMail?.id === messageId ? { ...s.selectedMail, is_flagged: isFlagged } : s.selectedMail,
    }));
  },

  deleteMessage: async (messageId) => {
    const account = findAccountForMessage(messageId);
    const index = get().messages.findIndex((m) => m.id === messageId);
    const message =
      index >= 0 ? get().messages[index] : get().selectedMail?.id === messageId ? get().selectedMail : null;
    if (!account || !message) {
      set((s) => ({
        messages: s.messages.filter((m) => m.id !== messageId),
        selectedMail: s.selectedMail?.id === messageId ? null : s.selectedMail,
      }));
      return;
    }
    scheduleDeferredDelete(
      [{ message, index: Math.max(index, 0) }],
      async () => {
        try {
          await invoke("delete_message", { account, messageId });
        } catch (e) {
          get().showToast(i18n.t("toast.deleteFailed", { error: String(e) }), "error");
        }
        await get().refreshUnreadCounts(account.id);
        void get().recomputeUnifiedUnread();
      },
      i18n.t("toast.deletePending", { count: 1 })
    );
  },

  undoDelete: () => {
    if (!pendingDelete) return;
    const batch = pendingDelete;
    pendingDelete = null;
    clearTimeout(batch.timer);
    batch.restore();
    get().dismissToast(batch.toastId);
    get().showToast(i18n.t("toast.deleteUndone"), "success");
  },

  searchMessages: async (accountId, query) => {
    if (!query.trim()) {
      get().clearSearch();
      return;
    }
    set({ searching: true, searchQuery: query, error: null });
    try {
      // 没有选中账户（统一收件箱）时走跨账户全局搜索，否则只在当前账户内搜。
      const messages = accountId
        ? await invoke<MailMessage[]>("search_messages", { accountId, query })
        : await invoke<MailMessage[]>("search_all_messages", { query });
      // 搜索结果是一个独立视图，不能继承原文件夹的分页状态，否则滚动会往结果里追加旧邮件。
      set({
        messages,
        searching: false,
        selectedIds: new Set<string>(),
        hasMoreMessages: false,
        hasMoreOnServer: false,
      });
    } catch (e) {
      set({ searching: false, error: String(e) });
    }
  },

  clearSearch: () => set({ searchQuery: "", searching: false, selectedIds: new Set<string>() }),

  loadThread: async (accountId, subject) => {
    const requestSeq = ++threadRequestSeq;
    set({ threadLoading: true, error: null });
    try {
      const threadMessages = await invoke<MailMessage[]>("get_thread_messages", { accountId, subject });
      // 只认最后一次请求：先发的请求后到时会把别的邮件的会话盖到当前邮件上
      if (requestSeq !== threadRequestSeq) return;
      set({ threadMessages, threadLoading: false });
    } catch (e) {
      if (requestSeq !== threadRequestSeq) return;
      set({ threadLoading: false, error: String(e) });
    }
  },

  clearThread: () => {
    // 作废在途请求，否则清空后迟到的响应还会把会话塞回来
    threadRequestSeq++;
    set({ threadMessages: [], threadLoading: false });
  },

  saveAttachment: async (account, folderName, uid, filename) => {
    try {
      await invoke("save_attachment", { account, folderName, uid, filename });
    } catch (e) {
      set({ error: String(e) });
      throw e;
    }
  },

  openAttachment: async (account, folderName, uid, filename) => {
    try {
      await invoke("open_attachment", { account, folderName, uid, filename });
    } catch (e) {
      set({ error: String(e) });
      get().showToast(String(e), "error");
      throw e;
    }
  },

  saveDraft: async (accountId, subject, sender, recipients, bodyText, bodyHtml, draftId) => {
    try {
      const id = await invoke<string>("save_draft", {
        accountId,
        subject,
        sender,
        recipients,
        bodyText,
        bodyHtml,
        draftId: draftId ?? null,
      });
      get().showToast(i18n.t("toast.draftSaved"), "success");
      return id;
    } catch (e) {
      set({ error: String(e) });
      throw e;
    }
  },

  deleteDraft: async (draftId) => {
    await invoke("delete_draft", { draftId });
    set((s) => ({
      messages: s.messages.filter((m) => m.id !== draftId),
      selectedMail: s.selectedMail?.id === draftId ? null : s.selectedMail,
    }));
  },

  updateAccount: async (account) => {
    try {
      await invoke("update_account_in_db", { account });
      set((state) => ({
        accounts: state.accounts.map((a) => a.id === account.id ? account : a),
      }));
      startIdleWatchers(account.id, get().folders);
      get().showToast(i18n.t("toast.accountUpdated"), "success");
    } catch (e) {
      set({ error: String(e) });
      get().showToast(i18n.t("toast.updateFailed", { error: String(e) }), "error");
    }
  },

  startAutoSync: (intervalMs = 300000) => {
    // 「手动」挡位用 0 表示：不建定时器，只靠 IDLE 推送与手动收取
    if (intervalMs <= 0) return;
    const state = get();
    if (state.autoSyncTimer) return;

    const timer = setInterval(async () => {
      const s = get();
      if (s.syncing) return;

      // 当前正在看的文件夹这一轮新增了多少封邮件：静默刷新要按「已加载 + 新增」取数，
      // 否则新邮件一到就把列表最旧的那封挤出窗口，跨页边界的会话会被拆成两个分组
      let newSavedInView = 0;
      // 统一收件箱模式下按账户累计收件箱新增，同样用于避免窗口收缩
      const inboxNewSaved: Record<string, number> = {};

      await Promise.all(s.accounts.map(async (account) => {
        try {
          const folders = await invoke<MailFolder[]>("list_folders_from_db", { accountId: account.id });
          // 轮询兜底：IDLE 覆盖的重点文件夹 + 当前正在看的文件夹，其余靠手动「立即收取」
          const targets = [...folders]
            .sort((a, b) => idleFolderWeight(a) - idleFolderWeight(b))
            .slice(0, IDLE_MAX_FOLDERS);
          const current = folders.find((f) => f.name === s.selectedFolder);
          if (current && !targets.some((f) => f.name === current.name)) targets.push(current);
          for (const folder of targets) {
            const result = await get().syncFolder(account, folder.name, true);
            if (folder.special_use === "Inbox") {
              inboxNewSaved[account.id] = (inboxNewSaved[account.id] ?? 0) + result.new_saved;
            }
            if (account.id === s.selectedAccountId && folder.name === s.selectedFolder) {
              newSavedInView += result.new_saved;
            }
          }
          await get().refreshUnreadCounts(account.id);
        } catch {}
      }));
      void get().refreshAllUnreadCounts();

      const s2 = get();
      if (s2.isUnifiedInbox) {
        await get().loadUnifiedInbox(true, inboxNewSaved);
      } else if (s2.selectedAccountId && s2.selectedFolder) {
        const acc = s2.accounts.find((a) => a.id === s2.selectedAccountId);
        // 静默刷新：不切 loading 态，避免每次轮询列表被「加载中」整块替换造成闪动；
        // 条数取「已加载 + 本轮新增」，否则用户「加载更早」翻出来的邮件会被轮询截断回第一页
        if (acc) {
          await get().loadMessages(
            acc.id,
            s2.selectedFolder,
            Math.max(s2.messages.length + newSavedInView, 50),
            0,
            false,
            true
          );
        }
      }
    }, intervalMs);

    set({ autoSyncTimer: timer });
  },

  stopAutoSync: () => {
    const timer = get().autoSyncTimer;
    if (timer) {
      clearInterval(timer);
      set({ autoSyncTimer: null });
    }
  },

  refreshUnreadCounts: async (accountId) => {
    try {
      const counts = await invoke<[string, number][]>("refresh_unread_counts", { accountId });
      set((state) => ({
        folders: state.folders.map((f) => {
          const entry = counts.find(([name]) => name === f.name);
          return entry ? { ...f, unread_count: entry[1] } : f;
        }),
      }));
    } catch {}
  },

  /**
   * 用服务器 `STATUS (UNSEEN)` 的结果纠正本地未读数。
   *
   * 本地计数只在同步与已读操作时变化，其他客户端把邮件读掉后本地会一直偏高；
   * 后端成功时会整体覆盖 `folders.unread_count`，这里把返回值合并进当前文件夹列表。
   * 只取较大值：首次同步会把历史邮件按未读入库，服务器 UNSEEN 往往是 0，
   * 直接覆盖会把徽标清零，和列表里满屏的未读样式对不上。失败静默忽略，不影响本地计数。
   */
  syncUnreadFromServer: async (account) => {
    try {
      const counts = await invoke<[string, number][]>("sync_unread_from_server", { account });
      if (counts.length === 0) return;
      set((state) => ({
        folders: state.selectedAccountId === account.id
          ? state.folders.map((f) => {
              const entry = counts.find(([name]) => name === f.name);
              return entry ? { ...f, unread_count: Math.max(f.unread_count, entry[1]) } : f;
            })
          : state.folders,
      }));
      void get().recomputeUnifiedUnread();
    } catch {}
  },

  /**
   * 从各账户收件箱的本地未读数重新汇总徽标（只读，不重算库里的计数）。
   *
   * 统一收件箱下 folders 只保存单个账户的文件夹，无法直接求和，所以逐账户读一次文件夹，
   * 只取 `special_use === "Inbox"` 的未读数，避免把已发送/草稿的未读也算进来。
   * 汇总结果同时驱动侧边栏徽标与任务栏标题/托盘提示的未读角标。
   */
  recomputeUnifiedUnread: async () => {
    const accounts = get().accounts;
    if (accounts.length === 0) {
      set({ unifiedUnread: 0, totalUnread: 0 });
      void invoke("update_unread_badge", { count: 0 }).catch(() => {});
      return;
    }
    const totals = await Promise.all(
      accounts.map(async (account) => {
        try {
          const folders = await invoke<MailFolder[]>("list_folders_from_db", { accountId: account.id });
          return folders
            .filter((f) => f.special_use === "Inbox")
            .reduce((sum, f) => sum + f.unread_count, 0);
        } catch {
          return 0;
        }
      })
    );
    const total = totals.reduce((sum, count) => sum + count, 0);
    // 单账户时侧边栏不显示统一收件箱，徽标为 0，但任务栏角标仍需显示总数
    set({ unifiedUnread: accounts.length > 1 ? total : 0, totalUnread: total });
    void invoke("update_unread_badge", { count: total }).catch(() => {});
  },

  /**
   * 重算各账户的本地未读计数，再刷新统一收件箱徽标。
   * 只在启动、同步等低频时机调用；日常已读/删除只需 `recomputeUnifiedUnread`，
   * 避免每次都全量扫描所有账户的邮件表。
   */
  refreshAllUnreadCounts: async () => {
    const accounts = get().accounts;
    if (accounts.length === 0) {
      // 账户全删光时也要把任务栏/托盘角标归零，只改内存里的计数清不掉系统角标
      set({ unifiedUnread: 0, totalUnread: 0 });
      void invoke("update_unread_badge", { count: 0 }).catch(() => {});
      return;
    }
    await Promise.all(
      accounts.map(async (account) => {
        try {
          await invoke<[string, number][]>("refresh_unread_counts", { accountId: account.id });
        } catch {}
      })
    );
    await get().recomputeUnifiedUnread();
  },

  showToast: (message, type = "info", action, durationMs = 4000) => {
    const id = Date.now().toString(36) + Math.random().toString(36).slice(2);
    const toast: Toast = { id, message, type, createdAt: Date.now(), action };
    set((state) => ({ toasts: [...state.toasts, toast] }));
    setTimeout(() => get().dismissToast(id), durationMs);
    return id;
  },

  dismissToast: (id) => {
    set((state) => ({ toasts: state.toasts.filter((t) => t.id !== id) }));
  },

  moveMessage: async (messageId, destFolder) => {
    const account = findAccountForMessage(messageId);
    if (!account) return;
    try {
      await invoke("move_message", { account, messageId, destFolder });
      set((s) => ({
        messages: s.messages.filter((m) => m.id !== messageId),
        selectedMail: s.selectedMail?.id === messageId ? null : s.selectedMail,
      }));
      await get().refreshUnreadCounts(account.id);
      void get().recomputeUnifiedUnread();
      get().showToast(i18n.t("toast.movedTo", { folder: destFolder }), "success");
    } catch (e) {
      get().showToast(i18n.t("toast.moveFailed", { error: String(e) }), "error");
    }
  },

  toggleSelection: (messageId) => {
    set((s) => {
      const next = new Set(s.selectedIds);
      if (next.has(messageId)) next.delete(messageId);
      else next.add(messageId);
      return { selectedIds: next };
    });
  },

  selectAllMessages: (ids) =>
    set((s) => ({ selectedIds: new Set(ids ?? s.messages.map((m) => m.id)) })),

  clearSelection: () => set({ selectedIds: new Set<string>() }),

  batchMarkRead: async (isRead) => {
    const ids = get().selectedIds;
    if (ids.size === 0) return;
    const { succeeded, failed, accountIds } = await invokeForSelectedMessages(
      ids,
      get().messages,
      "toggle_message_read",
      { isRead }
    );
    set((s) => ({
      messages: s.messages.map((m) => (succeeded.has(m.id) ? { ...m, is_read: isRead } : m)),
      selectedMail: s.selectedMail && succeeded.has(s.selectedMail.id)
        ? { ...s.selectedMail, is_read: isRead }
        : s.selectedMail,
      selectedIds: new Set<string>(),
    }));
    for (const accountId of accountIds) {
      await get().refreshUnreadCounts(accountId);
    }
    void get().recomputeUnifiedUnread();
    if (failed > 0) {
      get().showToast(i18n.t("toast.batchPartialFailed", { count: failed }), "error");
    } else {
      get().showToast(i18n.t("toast.batchDone", { count: succeeded.size }), "success");
    }
  },

  markFolderRead: async (account, folderName) => {
    try {
      const marked = await invoke<number>("mark_folder_read", { account, folder: folderName });
      // 本地列表与阅读器同步置位，避免等下次刷新才变色
      set((s) => ({
        messages: s.messages.map((m) =>
          m.folder === folderName && m.account_id === account.id ? { ...m, is_read: true } : m
        ),
        selectedMail:
          s.selectedMail && s.selectedMail.folder === folderName && s.selectedMail.account_id === account.id
            ? { ...s.selectedMail, is_read: true }
            : s.selectedMail,
      }));
      await get().refreshUnreadCounts(account.id);
      void get().recomputeUnifiedUnread();
      get().showToast(i18n.t("toast.folderReadDone", { count: marked }), "success");
    } catch (e) {
      get().showToast(i18n.t("toast.folderReadFailed", { error: String(e) }), "error");
      throw e;
    }
  },

  batchMarkFlagged: async (isFlagged) => {
    const ids = get().selectedIds;
    if (ids.size === 0) return;
    const { succeeded, failed } = await invokeForSelectedMessages(
      ids,
      get().messages,
      "toggle_message_flagged",
      { isFlagged }
    );
    set((s) => ({
      messages: s.messages.map((m) => (succeeded.has(m.id) ? { ...m, is_flagged: isFlagged } : m)),
      selectedMail: s.selectedMail && succeeded.has(s.selectedMail.id)
        ? { ...s.selectedMail, is_flagged: isFlagged }
        : s.selectedMail,
      selectedIds: new Set<string>(),
    }));
    if (failed > 0) {
      get().showToast(i18n.t("toast.batchPartialFailed", { count: failed }), "error");
    } else {
      get().showToast(i18n.t("toast.batchDone", { count: succeeded.size }), "success");
    }
  },

  batchDelete: async () => {
    const ids = get().selectedIds;
    if (ids.size === 0) return;
    const state = get();
    const targets = state.messages
      .map((message, index) => ({ message, index }))
      .filter((t) => ids.has(t.message.id));
    // 账户必须在本地移除之前解析：移除后 findAccountForMessage 在统一收件箱里找不到归属
    const accounts = new Map(targets.map((t) => [t.message.id, findAccountForMessage(t.message.id)]));
    set({ selectedIds: new Set<string>() });
    scheduleDeferredDelete(
      targets,
      async () => {
        const accountIds = new Set<string>();
        let failed = 0;
        for (const target of targets) {
          const account = accounts.get(target.message.id);
          if (!account) {
            failed += 1;
            continue;
          }
          try {
            await invoke("delete_message", { account, messageId: target.message.id });
            accountIds.add(account.id);
          } catch {
            failed += 1;
          }
        }
        for (const accountId of accountIds) {
          await get().refreshUnreadCounts(accountId);
        }
        void get().recomputeUnifiedUnread();
        if (failed > 0) {
          get().showToast(i18n.t("toast.batchPartialFailed", { count: failed }), "error");
        }
      },
      i18n.t("toast.deletePending", { count: targets.length })
    );
  },

  batchMove: async (destFolder) => {
    const ids = get().selectedIds;
    if (ids.size === 0) return;
    const { succeeded, failed, accountIds } = await invokeForSelectedMessages(
      ids,
      get().messages,
      "move_message",
      { destFolder }
    );
    set((s) => ({
      messages: s.messages.filter((m) => !succeeded.has(m.id)),
      selectedMail: s.selectedMail && succeeded.has(s.selectedMail.id) ? null : s.selectedMail,
      selectedIds: new Set<string>(),
    }));
    for (const accountId of accountIds) {
      await get().refreshUnreadCounts(accountId);
    }
    void get().recomputeUnifiedUnread();
    if (failed > 0) {
      get().showToast(i18n.t("toast.batchPartialFailed", { count: failed }), "error");
    } else {
      get().showToast(i18n.t("toast.movedTo", { folder: destFolder }), "success");
    }
  },

  saveRule: async (rule) => {
    try {
      await invoke("save_rule", { rule });
    } catch (e) {
      get().showToast(i18n.t("toast.ruleSaveFailed", { error: String(e) }), "error");
    }
  },

  listRules: async (accountId) => {
    try {
      return await invoke<MailRule[]>("list_rules", { accountId });
    } catch (e) {
      get().showToast(i18n.t("toast.rulesLoadFailed", { error: String(e) }), "error");
      return [];
    }
  },

  // 收件人自动补全：补全失败只是少了下拉提示，不打断写信流程，因此静默返回空列表。
  loadContacts: async (accountId) => {
    try {
      return await invoke<Contact[]>("list_contacts", {
        accountId: accountId ?? null,
        limit: 50,
      });
    } catch {
      return [];
    }
  },

  deleteRule: async (ruleId) => {
    try {
      await invoke("delete_rule", { ruleId });
    } catch (e) {
      get().showToast(i18n.t("toast.ruleDeleteFailed", { error: String(e) }), "error");
    }
  },

  saveFolderMapping: async (accountId, mapping) => {
    try {
      await invoke("save_folder_mapping", { accountId, mapping });
      get().showToast(i18n.t("toast.folderMappingSaved"), "success");
    } catch (e) {
      get().showToast(i18n.t("toast.folderMappingSaveFailed", { error: String(e) }), "error");
    }
  },

  getFolderMapping: async (accountId) => {
    try {
      return await invoke<FolderMapping>("get_folder_mapping", { accountId });
    } catch {
      return { sent: null, drafts: null, trash: null, junk: null };
    }
  },
  };
});