import { create } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../i18n";
import { useSettingsStore } from "./settingsStore";
import {
  NotificationPolicy,
  shouldNotifyNewMail,
} from "../utils/notifications";
import {
  RemoteImageSender,
  RemoteImageSenderPolicy,
} from "../utils/remoteImages";

/** 取当前通知策略快照。两处通知点共用，避免各自从设置 store 里拼字段。 */
function currentNotificationPolicy(): NotificationPolicy {
  const s = useSettingsStore.getState();
  return {
    enabled: s.notificationsEnabled,
    scope: s.notificationScope,
    mutedAccountIds: s.mutedAccountIds,
  };
}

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
  /** 认证方式：password 为密码/授权码登录，oauth2 为微软设备码授权（Outlook / Hotmail 只能走这条） */
  auth_type?: "password" | "oauth2";
  /** OAuth2 的 refresh token，仅 auth_type 为 oauth2 时存在 */
  refresh_token?: string | null;
  /** 该账户可用的发送别名（额外发件地址），写信页可从中选发件人 */
  aliases?: string[];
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

/** 用户对会议邀请的回复语义，与后端 `send_calendar_rsvp` 的入参取值一一对应。 */
export type CalendarReply = "accept" | "tentative" | "decline";

/**
 * 从 `text/calendar` 部件解析出的会议邀请。
 *
 * 只在取过正文的邮件上才有值：同步阶段只拿 envelope，看不到 MIME 部件。
 * 字段与后端 `CalendarInvite` 一一对应，`start_at` / `end_at` 是 RFC3339 字符串。
 */
export interface CalendarInvite {
  uid: string;
  method: string;
  summary: string;
  description: string;
  location: string;
  organizer_name: string;
  organizer_email: string;
  start_at: string;
  end_at: string;
  all_day: boolean;
  sequence: number;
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
  bcc: MailAddress[];
  date: string | null;
  is_read: boolean;
  is_flagged: boolean;
  has_attachments: boolean;
  preview: string;
  body_text: string | null;
  body_html: string | null;
  attachments: Attachment[];
  // 稍后提醒到期时间（ISO 字符串）。为 null 表示正常显示，
  // 大于当前时间时列表隐藏该邮件，到点自动重新出现。纯本地视图状态。
  snoozed_until: string | null;
  /** 已打的分类标签 ID 列表。纯本地多对多关联，后端查询时统一补齐。 */
  labels: string[];
  /**
   * `List-Unsubscribe` 头原文。只有取过正文的邮件才有值（envelope 同步拿不到任意头），
   * 所以刚同步进来的邮件要先打开一次才会出现退订入口。
   */
  list_unsubscribe: string | null;
  /** `List-Unsubscribe-Post` 头原文，声明 One-Click 能力时才有值。 */
  list_unsubscribe_post: string | null;
  /** 邮件携带的会议邀请；为 null 表示没有 `text/calendar` 部件。 */
  calendar_invite: CalendarInvite | null;
  /** 用户对该邀请的回复：`accept` / `tentative` / `decline`，空串表示还没回复。 */
  calendar_reply: string;
}

export interface ComposeAttachment {
  filename: string;
  content_type: string;
  data: number[];
}

export type RuleField = "subject" | "from" | "to";
export type RuleOperator = "contains" | "equals" | "startswith" | "endswith";
export type RuleActionKey = "move-to" | "mark-read" | "mark-flagged" | "delete" | "add-label";

/**
 * 规则的一条匹配条件。同一条规则的多个条件是「且」关系：全部命中才算规则命中；
 * 没有条件的规则不命中任何邮件（后端同口径），避免空规则把全部新邮件都处理掉。
 */
export interface RuleCondition {
  field: RuleField;
  operator: RuleOperator;
  value: string;
}

export interface MailRule {
  id: string;
  account_id: string;
  conditions: RuleCondition[];
  action: RuleActionKey;
  action_value: string;
  enabled: boolean;
}

/**
 * 用户自建写信模板。不做账户隔离：同一份固定文案在任何账户下都能用。
 * 正文分纯文本与富文本两份，套用时按当前编辑模式取对应的一份，避免有损转换。
 */
export interface MailTemplate {
  id: string;
  name: string;
  subject: string;
  body_text: string;
  body_html: string;
}

/**
 * 用户自建分类标签。纯本地能力：只维护「邮件 ↔ 标签」的本地关联，不回写服务器 IMAP 关键字。
 * 与模板一样不按账户隔离，同一份标签在任何账户下通用。
 */
export interface MailLabel {
  id: string;
  name: string;
  /** 十六进制颜色（如 `#3b82f6`）；空串表示由界面回落到默认配色。 */
  color: string;
}

/**
 * 用户自建的虚拟文件夹（智能文件夹）：按条件聚合跨账户、跨文件夹的邮件。
 *
 * 只存筛选条件，不存邮件 ID——查询时实时求值，新到达的邮件自动落进符合条件的视图。
 */
export interface VirtualFolder {
  id: string;
  name: string;
  /** 限定账户；null 表示全部账户。 */
  account_id: string | null;
  /** 只看收件箱，排除已发送、草稿、垃圾等文件夹。 */
  inbox_only: boolean;
  unread_only: boolean;
  flagged_only: boolean;
  has_attachments_only: boolean;
  /** 限定某个标签；null 表示不限标签。 */
  label_id: string | null;
  /** 关键词，匹配主题/发件人/收件人；空串表示不按关键词过滤。 */
  keyword: string;
}

export interface FolderMapping {
  sent: string | null;
  drafts: string | null;
  trash: string | null;
  junk: string | null;
}

/**
 * 按账户配置的休假自动回复。
 *
 * 只在收件箱的新邮件上生效，且必须落在时间窗内；时间窗两端为空表示不限。
 * `subject` 里写 `{subject}` 会替换成原邮件主题，留空则用 `Auto: 原主题`。
 * 后端会追加 `Auto-Submitted: auto-replied` 头（RFC 3834），并做 7 天同发件人去重。
 */
export interface AutoReplyConfig {
  account_id: string;
  enabled: boolean;
  subject: string;
  body: string;
  /** RFC3339 时间串；为空表示不设起点 */
  start_at: string | null;
  /** RFC3339 时间串；为空表示不设终点 */
  end_at: string | null;
}

/**
 * AI 助手配置：全局一份，所有账户共用。
 *
 * 只认 OpenAI 兼容协议，因此三个字符串就能覆盖 OpenAI、DeepSeek、Kimi、
 * Ollama 本地模型等实现；`api_key` 落库前由后端 `PasswordCipher` 加密，
 * 本地模型不需要 key 时可留空。
 */
export interface AiConfig {
  enabled: boolean;
  /** 服务地址，可填 `https://api.openai.com`、`.../v1` 或完整 `.../chat/completions` */
  base_url: string;
  model: string;
  api_key: string;
}

/**
 * 用户自建的待办事项。纯本地能力：不回写服务器，也不产生任何 IMAP/SMTP 交互。
 * 可关联一封邮件用于跳回原邮件；`message_subject` 是主题快照，
 * 邮件被删除或移出本地缓存后，待办仍要能说明「这是哪封邮件的事」。
 */
export interface MailTask {
  id: string;
  title: string;
  note: string;
  /** 到期时间（ISO 字符串）；null 表示不限期。 */
  due_at: string | null;
  completed: boolean;
  /** 关联邮件的本地 ID；null 表示独立任务。 */
  message_id: string | null;
  /** 关联邮件主题快照，仅用于展示；空串表示没有关联邮件。 */
  message_subject: string;
  created_at: string;
}

/**
 * 本地日历事件。与待办同属纯本地能力：不回写服务器，也不产生任何 IMAP/SMTP 交互。
 * 时间字段一律是 UTC 的 ISO 字符串，展示时再按本机时区换算。
 */
export interface CalendarEvent {
  id: string;
  title: string;
  description: string;
  location: string;
  start_at: string;
  end_at: string;
  /** 全天事件：列表里只显示日期，不显示时分。 */
  all_day: boolean;
  /** iCalendar UID，导入导出时用它去重；本地新建时由 id 派生。 */
  uid: string;
  /** 原始 RRULE 文本，原样保留不展开；空串表示不重复。 */
  rrule: string;
  /** 提前多少分钟提醒；null 表示不提醒。 */
  reminder_minutes: number | null;
  /** 来源：local 手动新建 / ics 从文件导入。 */
  source: string;
  created_at: string;
  updated_at: string;
}

/**
 * 定时发送任务。定时是纯本地能力：应用运行期间由后端每 30 秒检查一次到期任务，
 * 应用未运行时不发送，因此界面上要明确提示这一点。
 */
export interface ScheduledMail {
  id: string;
  account_id: string;
  from: MailAddress;
  to: MailAddress[];
  cc: MailAddress[];
  bcc: MailAddress[];
  subject: string;
  body_text: string;
  body_html: string | null;
  /** 只带附件元数据，正文由后端在发送时读取 */
  attachments: Attachment[];
  scheduled_at: string;
  created_at: string;
  /** pending=待发送，sending=正在发送，failed=发送失败待处理 */
  status: "pending" | "sending" | "failed";
  last_error: string;
}

/** 收件人自动补全用的联系人：从本地历史邮件的发件人与收件人聚合而来。 */
export interface Contact {
  name: string | null;
  address: string;
  /** 出现过的邮件数，越大越靠前。 */
  count: number;
}

/** 某个账户的 CardDAV 地址簿配置；一个账户至多一份。 */
export interface CardDavConfig {
  account_id: string;
  /** 用户填的地址簿根地址，通常是服务器给出的 `.../addressbooks/<用户名>`。 */
  base_url: string;
  /** 已发现到的地址簿集合地址，首次同步后由后端回填，前端不用填。 */
  book_url: string;
  username: string;
  password: string;
  enabled: boolean;
  /** 上次同步时间（RFC3339），从未同步过为 null。 */
  last_sync: string | null;
}

/** 地址簿里的一条联系人缓存。`href` 是服务器内的资源路径，编辑与删除都靠它定位。 */
export interface CardDavContact {
  account_id: string;
  href: string;
  uid: string;
  name: string;
  address: string;
  etag: string;
  updated_at: string;
}

/** 一次地址簿同步的结果。 */
export interface CardDavSyncSummary {
  book_url: string;
  contacts: number;
  skipped: number;
  last_sync: string;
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
  /** 全部标签（全局，不按账户隔离）。 */
  labels: MailLabel[];
  /**
   * 当前正在按标签筛选的标签 ID。非空时列表内容来自标签的跨账户查询，
   * 与 `selectedAccountId` / `selectedFolder` / `isUnifiedInbox` 互斥。
   */
  selectedLabelId: string | null;
  /** 全部虚拟文件夹（全局，不按账户隔离）。 */
  virtualFolders: VirtualFolder[];
  /** 发件人级远程图片记忆（全局，不按账户隔离）；命中时覆盖设置里的全局档。 */
  remoteImageSenders: RemoteImageSender[];
  /**
   * 当前正在浏览的虚拟文件夹 ID。非空时列表内容来自条件查询，
   * 与账户 / 文件夹 / 统一收件箱 / 标签视图四者互斥。
   */
  selectedVirtualFolderId: string | null;
  /** 全部待办事项（全局，不按账户隔离）。 */
  tasks: MailTask[];
  /**
   * 是否处于待办视图。为 true 时左栏换成待办面板，与账户 / 文件夹 /
   * 统一收件箱 / 标签 / 虚拟文件夹五者互斥；右栏仍显示选中的邮件。
   */
  showTasks: boolean;
  /** 全部日历事件（全局，不按账户隔离），按开始时间升序。 */
  calendarEvents: CalendarEvent[];
  /**
   * 是否处于日历视图。为 true 时左栏换成日历面板，与账户 / 文件夹 /
   * 统一收件箱 / 标签 / 虚拟文件夹 / 待办六者互斥；右栏仍显示选中的邮件。
   */
  showCalendar: boolean;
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
  sendMail: (account: MailAccount, from: MailAddress, to: MailAddress[], cc: MailAddress[], bcc: MailAddress[], subject: string, bodyText: string, bodyHtml: string | null, attachments?: ComposeAttachment[], draftId?: string | null, requestReadReceipt?: boolean) => Promise<void>;
  /** 撤销尚未到点的发送：取消 SMTP 提交并把内容落回草稿箱。 */
  undoSend: () => void;
  /** 登记一条定时发送任务，返回落库后的任务（含 id 与状态）。 */
  scheduleMail: (
    accountId: string,
    from: MailAddress,
    to: MailAddress[],
    cc: MailAddress[],
    bcc: MailAddress[],
    subject: string,
    bodyText: string,
    bodyHtml: string | null,
    attachments: ComposeAttachment[],
    scheduledAt: string
  ) => Promise<ScheduledMail>;
  listScheduledMails: () => Promise<ScheduledMail[]>;
  /** 取消待发送任务：只删本地记录，服务器上没有任何痕迹。 */
  cancelScheduledMail: (id: string) => Promise<boolean>;
  /** 失败任务重试：改回待发送，下一次轮询立即发送。 */
  retryScheduledMail: (id: string) => Promise<boolean>;
  toggleRead: (messageId: string, isRead: boolean) => Promise<void>;
  toggleFlagged: (messageId: string, isFlagged: boolean) => Promise<void>;
  snoozeMessage: (messageId: string, until: string | null) => Promise<void>;
  /**
   * 提交 RFC 8058 一键退订请求。
   * 只负责发请求与提示结果，不改本地邮件状态：退订是否生效取决于对方服务器，
   * 本地无从得知，改状态反而会给出「已退订」的错误印象。
   */
  sendOneClickUnsubscribe: (url: string) => Promise<void>;
  /**
   * 回复会议邀请。后端按 reply 构造 iTIP REPLY 附件走普通发信链路，
   * 成功后本地标记回复状态，阅读器据此收起三个按钮。
   */
  sendCalendarRsvp: (account: MailAccount, messageId: string, reply: CalendarReply) => Promise<void>;
  deleteMessage: (messageId: string) => Promise<void>;
  searchMessages: (accountId: string | null, query: string) => Promise<void>;
  clearSearch: () => void;
  loadThread: (accountId: string, subject: string) => Promise<void>;
  clearThread: () => void;
  saveAttachment: (account: MailAccount, folderName: string, uid: number, filename: string) => Promise<void>;
  openAttachment: (account: MailAccount, folderName: string, uid: number, filename: string) => Promise<void>;
  saveDraft: (accountId: string, subject: string, sender: string, recipients: string, bcc: string, bodyText: string | null, bodyHtml: string | null, draftId?: string | null, silent?: boolean) => Promise<string>;
  syncDraftToServer: (draftId: string) => Promise<void>;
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
  /** 读某个账户的地址簿配置；未配置返回 null。 */
  loadCardDavConfig: (accountId: string) => Promise<CardDavConfig | null>;
  /** 保存地址簿配置；密码由后端加密落库。 */
  saveCardDavConfig: (config: CardDavConfig) => Promise<boolean>;
  /** 解绑地址簿，连带清掉该账户的联系人缓存。 */
  deleteCardDavConfig: (accountId: string) => Promise<boolean>;
  /** 探测地址簿服务器，返回发现到的地址簿集合地址列表。 */
  testCardDavConnection: (url: string, username: string, password: string) => Promise<string[]>;
  /** 立即同步某个账户的地址簿，返回同步结果。 */
  syncCardDav: (accountId: string) => Promise<CardDavSyncSummary | null>;
  /** 启动时把所有已启用的地址簿同步一遍；单个失败只记日志，不打扰用户。 */
  syncAllCardDav: () => Promise<void>;
  /** 读地址簿联系人缓存；`accountId` 为空时跨账户。 */
  listCardDavContacts: (accountId?: string | null) => Promise<CardDavContact[]>;
  /** 新建或更新联系人：先写服务器再落本地，失败时不落库。 */
  saveCardDavContact: (accountId: string, name: string, address: string, href?: string | null, uid?: string | null) => Promise<CardDavContact | null>;
  /** 删除联系人：先删服务器再删本地。 */
  deleteCardDavContact: (accountId: string, href: string) => Promise<boolean>;
  deleteRule: (ruleId: string) => Promise<void>;
  /** 读全部写信模板，失败返回空列表（没有模板只是少了快捷入口）。 */
  loadTemplates: () => Promise<MailTemplate[]>;
  /** 保存模板，返回是否成功；失败时已弹 Toast，调用方可据此决定是否清空输入。 */
  saveTemplate: (template: MailTemplate) => Promise<boolean>;
  deleteTemplate: (templateId: string) => Promise<void>;
  /** 读全部标签到 `labels`；失败只弹提示，不影响邮件浏览。 */
  loadLabels: () => Promise<void>;
  /** 新建或重命名标签，返回是否成功。 */
  saveLabel: (label: MailLabel) => Promise<boolean>;
  /** 删除标签（连带清掉所有邮件上的关联）。 */
  deleteLabel: (labelId: string) => Promise<void>;
  /** 给单封邮件打上或摘掉某个标签。 */
  setMessageLabel: (messageId: string, labelId: string, assigned: boolean) => Promise<void>;
  /** 批量打标签/摘标签，作用于当前勾选的邮件。 */
  batchSetMessageLabel: (labelId: string, assigned: boolean) => Promise<void>;
  /**
   * 切换到标签视图；传 null 退出标签视图（只清状态，由调用方选择落回哪个账户/文件夹）。
   * 标签是跨账户的，进入时清空账户与文件夹选择；`silent` 用于后台轮询刷新，
   * 不切 loading 态也不清勾选，避免列表闪动与多选被清空。
   */
  selectLabel: (labelId: string | null, silent?: boolean) => Promise<void>;
  /** 读全部虚拟文件夹到 `virtualFolders`；失败只弹提示，不影响邮件浏览。 */
  loadVirtualFolders: () => Promise<void>;
  /** 新建或修改虚拟文件夹，返回是否成功。 */
  saveVirtualFolder: (folder: VirtualFolder) => Promise<boolean>;
  /** 删除虚拟文件夹；正在浏览它时退出该视图。 */
  deleteVirtualFolder: (folderId: string) => Promise<void>;
  /**
   * 切换到虚拟文件夹视图；传 null 退出。虚拟文件夹是跨账户的，进入时清空
   * 账户 / 文件夹 / 统一收件箱 / 标签四类状态；`silent` 用于后台轮询刷新。
   */
  selectVirtualFolder: (folderId: string | null, silent?: boolean) => Promise<void>;
  /** 读全部待办事项到 `tasks`；失败只弹提示，不影响邮件浏览。 */
  loadTasks: () => Promise<void>;
  /**
   * 进入待办视图并加载列表。进入时清空账户 / 文件夹 / 标签 / 虚拟文件夹选择，
   * 与它们互斥；右栏保留已选邮件，便于对照。
   */
  openTasks: () => Promise<void>;
  /** 新建或修改待办，返回是否成功；失败时已弹 Toast。 */
  saveTask: (task: MailTask) => Promise<boolean>;
  /** 切换完成状态（只改一列），失败弹提示。 */
  setTaskCompleted: (taskId: string, completed: boolean) => Promise<void>;
  deleteTask: (taskId: string) => Promise<void>;
  /**
   * 从待办跳回关联邮件：只读本地缓存，不触发同步。
   * 本地没有该邮件时提示「已不在本地缓存」并返回 false。
   */
  openTaskMessage: (messageId: string) => Promise<boolean>;
  /** 读全部日历事件到 `calendarEvents`；失败只弹提示，不影响邮件浏览。 */
  loadCalendarEvents: () => Promise<void>;
  /**
   * 进入日历视图并加载列表。与待办一样是全局视图，
   * 进入时清空账户 / 文件夹 / 标签 / 虚拟文件夹 / 待办选择。
   */
  openCalendar: () => Promise<void>;
  /** 新建或修改日历事件，返回是否成功；失败时已弹 Toast。 */
  saveCalendarEvent: (event: CalendarEvent) => Promise<boolean>;
  deleteCalendarEvent: (eventId: string) => Promise<void>;
  /** 稍后提醒：把提醒推后若干分钟，下一轮提醒检查会再次弹出。 */
  snoozeCalendarReminder: (eventId: string, minutes?: number) => Promise<void>;
  /** 从 `.ics` 文件导入事件；用户取消时静默返回。 */
  importCalendarIcs: () => Promise<void>;
  /** 导出全部事件到 `.ics` 文件；用户取消时静默返回。 */
  exportCalendarIcs: () => Promise<void>;
  /** 读全部发件人级远程图片记忆；失败只弹提示，不影响邮件浏览。 */
  loadRemoteImageSenders: () => Promise<void>;
  /** 写入某个发件人的图片策略（allow / block），返回是否成功。 */
  setRemoteImageSender: (address: string, policy: RemoteImageSenderPolicy) => Promise<boolean>;
  /** 删除某个发件人的记忆，回到「跟随全局」。 */
  clearRemoteImageSender: (address: string) => Promise<void>;
  saveFolderMapping: (accountId: string, mapping: FolderMapping) => Promise<void>;
  getFolderMapping: (accountId: string) => Promise<FolderMapping>;
  /** 读某账户的休假自动回复配置；未配置返回关闭状态的默认值。 */
  getAutoReplyConfig: (accountId: string) => Promise<AutoReplyConfig>;
  /** 保存休假自动回复配置，返回是否成功；失败时已弹 Toast。 */
  saveAutoReplyConfig: (config: AutoReplyConfig) => Promise<boolean>;
  /** 读 AI 助手配置；未配置返回关闭且全空的默认值。 */
  getAiConfig: () => Promise<AiConfig>;
  /** 保存 AI 助手配置，返回是否成功；失败时已弹 Toast。 */
  saveAiConfig: (config: AiConfig) => Promise<boolean>;
  /** 让 AI 生成邮件摘要，返回要点文本；失败抛错由调用方展示。 */
  aiSummarize: (messageId: string) => Promise<string>;
  /** 把邮件正文翻译成 `zh` / `en`，返回译文。 */
  aiTranslate: (messageId: string, target: "zh" | "en") => Promise<string>;
}

/**
 * 定时时间用本地时区展示：后端存的是 UTC ISO 串，直接展示会让用户看到
 * 与本地时钟差几小时的时间，误以为任务排错了。
 */
export function formatScheduledTime(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return date.toLocaleString(i18n.language || undefined, {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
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
   * 发送同样采用「延迟提交」：点发送后先登记，撤销窗口内不碰 SMTP，
   * 窗口结束才真正发出。SMTP 没有撤回机制，延迟是唯一可行的撤销手段。
   */
  const UNDO_SEND_WINDOW_MS = 5000;
  interface PendingSend {
    timer: ReturnType<typeof setTimeout>;
    toastId: string;
    commit: () => Promise<void>;
    /** 撤销时把内容落回草稿，避免用户刚写的内容随窗口关闭一起丢失。 */
    undo: () => Promise<void>;
  }
  let pendingSend: PendingSend | null = null;

  /** 立即提交上一次尚未到点的发送，避免连续发送时前一批被撤销登记覆盖。 */
  const commitPendingSend = () => {
    if (!pendingSend) return;
    const batch = pendingSend;
    pendingSend = null;
    clearTimeout(batch.timer);
    get().dismissToast(batch.toastId);
    void batch.commit();
  };

  /** 草稿落库的唯一入口，saveDraft 与撤销发送共用，避免两处各写一份 invoke 参数。 */
  const invokeSaveDraft = (
    accountId: string,
    subject: string,
    sender: string,
    recipients: string,
    bcc: string,
    bodyText: string | null,
    bodyHtml: string | null,
    draftId?: string | null
  ) =>
    invoke<string>("save_draft", {
      accountId,
      subject,
      sender,
      recipients,
      bcc,
      bodyText,
      bodyHtml,
      draftId: draftId ?? null,
    });

  /**
   * 单账户最多同时挂几条 IDLE 连接，与后端 `IDLE_MAX_FOLDERS_PER_ACCOUNT` 保持一致。
   * 服务器对同账户并发连接有上限，全文件夹都挂会被限流或互踢。
   */
  const IDLE_MAX_FOLDERS = 4;
  /**
   * 标签视图一次最多取多少封邮件。
   *
   * 标签查询是跨账户全库扫描，不做分页续拉（用户点标签是想「看看这类邮件」），
   * 上限取大一些，避免常用标签的旧邮件被截掉。
   */
  const LABEL_VIEW_LIMIT = 200;
  /**
   * 虚拟文件夹视图一次最多取多少封邮件。
   *
   * 与标签视图同一口径：条件查询是跨账户全库扫描，不做分页续拉，
   * 用户点智能文件夹是想「快速扫一眼符合条件的邮件」。
   */
  const VIRTUAL_FOLDER_VIEW_LIMIT = 200;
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

  /**
   * 虚拟文件夹按条件实时求值：改变已读 / 星标 / 标签的操作可能让列表里的邮件
   * 不再满足条件（例如在「只看未读」视图里把邮件标为已读）。操作后静默重查一次，
   * 让视图立即自洽，而不是等下一轮轮询才消失。
   */
  const refreshVirtualFolderIfActive = () => {
    const folderId = get().selectedVirtualFolderId;
    if (folderId) void get().selectVirtualFolder(folderId, true);
  };

  return {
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
  calendarEvents: [],
  showCalendar: false,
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

  setSelectedAccount: (id) => set({ selectedAccountId: id, selectedFolder: null, selectedMail: null, folders: [], messages: [], searchQuery: "", isUnifiedInbox: false, selectedLabelId: null, selectedVirtualFolderId: null, showTasks: false, showCalendar: false, hasMoreMessages: false, hasMoreOnServer: false }),
  setSelectedFolder: (name) => set({ selectedFolder: name, selectedMail: null, messages: [], searchQuery: "", isUnifiedInbox: false, selectedLabelId: null, selectedVirtualFolderId: null, showTasks: false, showCalendar: false, hasMoreMessages: false, hasMoreOnServer: false }),
  setSelectedMail: (mail) => set({ selectedMail: mail }),
  setUnifiedInbox: (enabled) => set({ isUnifiedInbox: enabled, selectedAccountId: null, selectedFolder: null, selectedMail: null, messages: [], searchQuery: "", selectedLabelId: null, selectedVirtualFolderId: null, showTasks: false, showCalendar: false, hasMoreMessages: false, hasMoreOnServer: false }),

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
      // 标签与虚拟文件夹都是全局数据，与账户无关；启动时读一次即可
      void get().loadLabels();
      void get().loadVirtualFolders();
      void get().loadRemoteImageSenders();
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
        // 后端已删掉限定该账户的虚拟文件夹，跨账户视图保留；前端状态同步跟上
        const keptVirtualFolders = state.virtualFolders.filter((f) => f.account_id !== accountId);
        const viewingRemovedFolder =
          state.selectedVirtualFolderId !== null &&
          !keptVirtualFolders.some((f) => f.id === state.selectedVirtualFolderId);
        return {
          accounts: state.accounts.filter((a) => a.id !== accountId),
          selectedAccountId: removedSelected ? null : state.selectedAccountId,
          folders: removedSelected ? [] : state.folders,
          messages: viewingRemovedFolder ? [] : removedSelected ? [] : state.messages,
          selectedMail: viewingRemovedFolder ? null : removedSelected ? null : state.selectedMail,
          selectedFolder: removedSelected ? null : state.selectedFolder,
          isUnifiedInbox: removedSelected ? false : state.isUnifiedInbox,
          selectedIds: removedSelected ? new Set<string>() : state.selectedIds,
          virtualFolders: keptVirtualFolders,
          selectedVirtualFolderId: viewingRemovedFolder ? null : state.selectedVirtualFolderId,
        };
      });
      useSettingsStore.getState().removeSignature(accountId);
      void get().refreshAllUnreadCounts();
      // 跨账户虚拟文件夹不会随账户删除而消失，但它里面的邮件已被后端清空，
      // 不重查的话列表会继续挂着已不存在账户的邮件，直到下一轮轮询
      refreshVirtualFolderIfActive();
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
    } else if (latest.selectedLabelId) {
      void latest.selectLabel(latest.selectedLabelId, true);
    } else if (latest.selectedVirtualFolderId) {
      // 虚拟文件夹按条件实时求值，同步后必须重查，否则新邮件不会出现在视图里
      void latest.selectVirtualFolder(latest.selectedVirtualFolderId, true);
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
        const policy = currentNotificationPolicy();
        // `folders` 只装当前账户的文件夹：后台同步其他账户时同名文件夹会撞名，
        // 显示名与 special_use 都可能取错，必须按账户补查一次
        const isCurrentAccount = get().selectedAccountId === account.id;
        let folder = isCurrentAccount
          ? get().folders.find((f) => f.name === folderName)
          : undefined;
        if (!folder) {
          const list =
            (await invoke<MailFolder[]>("list_folders_from_db", {
              accountId: account.id,
            }).catch(() => [] as MailFolder[])) ?? [];
          folder = list.find((f) => f.name === folderName);
        }
        // 文案里只放本地化显示名：IMAP 原始文件夹名是 Modified UTF-7，直接拼进去会中英混编、乱码
        const body = folder?.display_name
          ? i18n.t("toast.newMailInFolder", { folder: folder.display_name, count: result.new_saved })
          : i18n.t("toast.newMail", { count: result.new_saved });
        // 应用内 toast 不受通知策略影响：静音只针对系统通知，用户切到该账户仍要看到提示
        get().showToast(body, "success");
        if (shouldNotifyNewMail(policy, account.id, folder?.special_use)) {
          try {
            // 走自建命令而不是插件：插件在 dev 模式下不设 AUMID，Windows 会把通知归到 PowerShell
            await invoke("show_new_mail_notification", { title: i18n.t("app.name"), body });
          } catch {}
        }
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
        // 加载更早只发生在当前选中文件夹上，folders 里一定能查到 special_use
        const folder = get().folders.find((f) => f.name === folderName);
        if (shouldNotifyNewMail(currentNotificationPolicy(), account.id, folder?.special_use)) {
          try {
            await invoke("show_new_mail_notification", { title: i18n.t("app.name"), body });
          } catch {}
        }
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

  sendMail: async (account, from, to, cc, bcc, subject, bodyText, bodyHtml, attachments, draftId, requestReadReceipt) => {
    set({ error: null });
    // 连续发送时前一批立即提交，撤销只作用于最后一封
    commitPendingSend();

    const accountId = account.id;
    const sender = JSON.stringify([from]);
    const recipients = JSON.stringify(to);
    const bccJson = JSON.stringify(bcc);
    const attachmentList = attachments || [];

    const commit = async () => {
      try {
        await invoke("send_mail", { account, from, to, cc, bcc, subject, bodyText, bodyHtml, attachments: attachmentList, requestReadReceipt: requestReadReceipt ?? false });
        // 真正发出后原草稿已经没有意义，删掉避免草稿箱里留一条「已发送」的残稿
        if (draftId) {
          void get().deleteDraft(draftId).catch(() => {});
        }
        get().showToast(i18n.t("toast.mailSent"), "success");
      } catch (e) {
        set({ error: String(e) });
        // 延迟发送期间写信窗口已关闭，失败必须把内容落回草稿，否则用户无从找回
        try {
          await invokeSaveDraft(accountId, subject, sender, recipients, bccJson, bodyText, bodyHtml, draftId);
          get().showToast(i18n.t("toast.sendFailedSavedDraft", { error: String(e) }), "error");
        } catch {
          get().showToast(i18n.t("toast.sendFailed", { error: String(e) }), "error");
        }
      }
    };

    const undo = async () => {
      try {
        await invokeSaveDraft(accountId, subject, sender, recipients, bccJson, bodyText, bodyHtml, draftId);
        get().showToast(i18n.t("toast.sendUndone"), "success");
      } catch {
        get().showToast(i18n.t("toast.sendUndoneFailed"), "error");
      }
    };

    const timer = setTimeout(() => {
      if (pendingSend?.timer === timer) pendingSend = null;
      void commit();
    }, UNDO_SEND_WINDOW_MS);
    const toastId = get().showToast(
      i18n.t("toast.sendPending", { seconds: UNDO_SEND_WINDOW_MS / 1000 }),
      "info",
      { label: i18n.t("toast.undo"), onClick: () => get().undoSend() },
      UNDO_SEND_WINDOW_MS + 500
    );
    pendingSend = { timer, toastId, commit, undo };
  },

  undoSend: () => {
    const pending = pendingSend;
    if (!pending) return;
    pendingSend = null;
    clearTimeout(pending.timer);
    get().dismissToast(pending.toastId);
    void pending.undo();
  },

  scheduleMail: async (accountId, from, to, cc, bcc, subject, bodyText, bodyHtml, attachments, scheduledAt) => {
    // 定时发送不经过撤销发送的 5 秒延迟，直接落库；失败直接抛给写信窗口展示
    const created = await invoke<ScheduledMail>("schedule_mail", {
      accountId,
      from,
      to,
      cc,
      bcc,
      subject,
      bodyText,
      bodyHtml,
      attachments,
      scheduledAt,
    });
    get().showToast(i18n.t("toast.mailScheduled", { time: formatScheduledTime(created.scheduled_at) }), "success");
    return created;
  },

  listScheduledMails: async () => {
    try {
      return await invoke<ScheduledMail[]>("list_scheduled_mails");
    } catch (e) {
      get().showToast(i18n.t("toast.scheduledListFailed", { error: String(e) }), "error");
      return [];
    }
  },

  cancelScheduledMail: async (id) => {
    try {
      await invoke("cancel_scheduled_mail", { id });
      get().showToast(i18n.t("toast.scheduledCancelled"), "success");
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.scheduledCancelFailed", { error: String(e) }), "error");
      return false;
    }
  },

  retryScheduledMail: async (id) => {
    try {
      await invoke("retry_scheduled_mail", { id });
      get().showToast(i18n.t("toast.scheduledRetried"), "success");
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.scheduledRetryFailed", { error: String(e) }), "error");
      return false;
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
    refreshVirtualFolderIfActive();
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
    refreshVirtualFolderIfActive();
  },

  /**
   * 稍后提醒：只改本地视图状态，不碰服务器。
   * 服务器没有 snooze 概念，隐藏与恢复都靠前端按 `snoozed_until` 过滤，
   * 因此这里失败也不影响邮件的其他能力。
   */
  snoozeMessage: async (messageId, until) => {
    await invoke("snooze_message", { messageId, until });
    set((s) => ({
      messages: s.messages.map((m) => m.id === messageId ? { ...m, snoozed_until: until } : m),
      selectedMail: s.selectedMail?.id === messageId ? { ...s.selectedMail, snoozed_until: until } : s.selectedMail,
    }));
  },

  sendOneClickUnsubscribe: async (url) => {
    try {
      await invoke("send_one_click_unsubscribe", { url });
      get().showToast(i18n.t("toast.unsubscribeSent"), "success");
    } catch (e) {
      // 退订端点常见 400（链接过期）与网络失败，两者都要让用户看见原因
      get().showToast(i18n.t("toast.unsubscribeFailed", { error: String(e) }), "error");
    }
  },

  sendCalendarRsvp: async (account, messageId, reply) => {
    try {
      await invoke("send_calendar_rsvp", { account, messageId, reply });
      set((s) => ({
        messages: s.messages.map((m) => (m.id === messageId ? { ...m, calendar_reply: reply } : m)),
        selectedMail: s.selectedMail?.id === messageId ? { ...s.selectedMail, calendar_reply: reply } : s.selectedMail,
      }));
      get().showToast(i18n.t("toast.calendarReplySent"), "success");
    } catch (e) {
      // 与退订同口径：失败原因（无组织者、SMTP 拒绝）必须让用户看见
      get().showToast(i18n.t("toast.calendarReplyFailed", { error: String(e) }), "error");
    }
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

  saveDraft: async (accountId, subject, sender, recipients, bcc, bodyText, bodyHtml, draftId, silent) => {
    try {
      const id = await invokeSaveDraft(accountId, subject, sender, recipients, bcc, bodyText, bodyHtml, draftId);
      // 自动保存每 3 秒就可能落一次库，弹 toast 会盖住写信内容，所以静默模式下不提示
      if (!silent) get().showToast(i18n.t("toast.draftSaved"), "success");
      return id;
    } catch (e) {
      set({ error: String(e) });
      throw e;
    }
  },

  /**
   * 把已落库的草稿同步到服务器草稿箱，只由手动保存与关窗保存调用。
   * 本地保存已成功，同步失败不回滚也不抛出，仅提示用户「服务器那份没存上」。
   */
  syncDraftToServer: async (draftId) => {
    try {
      await invoke("sync_draft_to_server", { draftId });
    } catch (e) {
      get().showToast(i18n.t("compose.draftSyncFailed", { error: String(e) }), "error");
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
      } else if (s2.selectedLabelId) {
        // 标签视图也跟随轮询刷新，否则打完标签的邮件在列表里一直不出现
        await get().selectLabel(s2.selectedLabelId, true);
      } else if (s2.selectedVirtualFolderId) {
        // 虚拟文件夹按条件实时求值，轮询后重查才能让新到的符合条件的邮件出现
        await get().selectVirtualFolder(s2.selectedVirtualFolderId, true);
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
      // 移动只改了文件夹：不限定收件箱的虚拟文件夹里，邮件换个文件夹仍然满足条件，
      // 本地直接移出列表会让视图与条件脱节，必须按条件重查一次
      refreshVirtualFolderIfActive();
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
    refreshVirtualFolderIfActive();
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
    refreshVirtualFolderIfActive();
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
    // 批量移动同样只改文件夹，非「仅收件箱」的虚拟文件夹需要按条件重查
    refreshVirtualFolderIfActive();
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

  // 地址簿配置读失败等同于「没配过」：联系人面板显示成未配置状态即可，不弹 Toast 打扰。
  loadCardDavConfig: async (accountId) => {
    try {
      return await invoke<CardDavConfig | null>("get_carddav_config", { accountId });
    } catch {
      return null;
    }
  },

  saveCardDavConfig: async (config) => {
    try {
      await invoke("save_carddav_config", { config });
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.carddavSaveFailed", { error: String(e) }), "error");
      return false;
    }
  },

  deleteCardDavConfig: async (accountId) => {
    try {
      await invoke("delete_carddav_config", { accountId });
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.carddavDeleteFailed", { error: String(e) }), "error");
      return false;
    }
  },

  // 探测是显式的用户动作，失败必须让用户看到原因（多半是地址或口令填错）。
  testCardDavConnection: async (url, username, password) => {
    try {
      return await invoke<string[]>("test_carddav_connection", { url, username, password });
    } catch (e) {
      get().showToast(i18n.t("toast.carddavTestFailed", { error: String(e) }), "error");
      return [];
    }
  },

  syncCardDav: async (accountId) => {
    try {
      const summary = await invoke<CardDavSyncSummary>("sync_carddav", { accountId });
      get().showToast(i18n.t("toast.carddavSynced", { count: summary.contacts }), "success");
      return summary;
    } catch (e) {
      get().showToast(i18n.t("toast.carddavSyncFailed", { error: String(e) }), "error");
      return null;
    }
  },

  // 启动同步是后台动作：失败只记日志，不弹 Toast，否则没配好地址簿的用户每次启动都被打扰。
  syncAllCardDav: async () => {
    try {
      await invoke("sync_all_carddav");
    } catch (e) {
      console.warn("地址簿启动同步失败", e);
    }
  },

  listCardDavContacts: async (accountId) => {
    try {
      return await invoke<CardDavContact[]>("list_carddav_contacts", {
        accountId: accountId ?? null,
      });
    } catch {
      return [];
    }
  },

  saveCardDavContact: async (accountId, name, address, href, uid) => {
    try {
      return await invoke<CardDavContact>("save_carddav_contact", {
        accountId,
        href: href ?? null,
        uid: uid ?? null,
        name,
        address,
      });
    } catch (e) {
      get().showToast(i18n.t("toast.carddavContactSaveFailed", { error: String(e) }), "error");
      return null;
    }
  },

  deleteCardDavContact: async (accountId, href) => {
    try {
      await invoke("delete_carddav_contact", { accountId, href });
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.carddavContactDeleteFailed", { error: String(e) }), "error");
      return false;
    }
  },

  deleteRule: async (ruleId) => {
    try {
      await invoke("delete_rule", { ruleId });
    } catch (e) {
      get().showToast(i18n.t("toast.ruleDeleteFailed", { error: String(e) }), "error");
    }
  },

  loadTemplates: async () => {
    try {
      return await invoke<MailTemplate[]>("list_templates");
    } catch (e) {
      get().showToast(i18n.t("toast.templateLoadFailed", { error: String(e) }), "error");
      return [];
    }
  },

  saveTemplate: async (template) => {
    try {
      await invoke("save_template", { template });
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.templateSaveFailed", { error: String(e) }), "error");
      return false;
    }
  },

  deleteTemplate: async (templateId) => {
    try {
      await invoke("delete_template", { templateId });
    } catch (e) {
      get().showToast(i18n.t("toast.templateDeleteFailed", { error: String(e) }), "error");
    }
  },

  loadLabels: async () => {
    try {
      const labels = await invoke<MailLabel[]>("list_labels");
      set({ labels });
    } catch (e) {
      get().showToast(i18n.t("toast.labelLoadFailed", { error: String(e) }), "error");
    }
  },

  saveLabel: async (label) => {
    try {
      await invoke("save_label", { label });
      await get().loadLabels();
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.labelSaveFailed", { error: String(e) }), "error");
      return false;
    }
  },

  deleteLabel: async (labelId) => {
    try {
      await invoke("delete_label", { labelId });
    } catch (e) {
      get().showToast(i18n.t("toast.labelDeleteFailed", { error: String(e) }), "error");
      return;
    }
    set((s) => {
      const viewingDeletedLabel = s.selectedLabelId === labelId;
      const strip = (m: MailMessage): MailMessage =>
        m.labels.includes(labelId)
          ? { ...m, labels: m.labels.filter((id) => id !== labelId) }
          : m;
      return {
        labels: s.labels.filter((l) => l.id !== labelId),
        // 后端已把引用该标签的虚拟文件夹的 label_id 置空，前端状态同步跟上，
        // 否则侧边栏提示与编辑面板仍显示已删标签
        virtualFolders: s.virtualFolders.map((f) =>
          f.label_id === labelId ? { ...f, label_id: null } : f
        ),
        // 正在浏览被删标签时列表已失去意义，直接退出标签视图
        messages: viewingDeletedLabel ? [] : s.messages.map(strip),
        selectedMail: viewingDeletedLabel ? null : s.selectedMail ? strip(s.selectedMail) : null,
        selectedLabelId: viewingDeletedLabel ? null : s.selectedLabelId,
      };
    });
    // 若正停留在依赖该标签的虚拟文件夹，条件已变，需要重查
    refreshVirtualFolderIfActive();
  },

  setMessageLabel: async (messageId, labelId, assigned) => {
    try {
      await invoke("set_message_label", { messageId, labelId, assigned });
    } catch (e) {
      get().showToast(i18n.t("toast.labelAssignFailed", { error: String(e) }), "error");
      return;
    }
    const apply = (m: MailMessage): MailMessage => {
      const has = m.labels.includes(labelId);
      if (assigned && !has) return { ...m, labels: [...m.labels, labelId] };
      if (!assigned && has) return { ...m, labels: m.labels.filter((id) => id !== labelId) };
      return m;
    };
    set((s) => ({
      messages: s.messages.map((m) => (m.id === messageId ? apply(m) : m)),
      selectedMail: s.selectedMail?.id === messageId ? apply(s.selectedMail) : s.selectedMail,
    }));
    // 正在看这个标签的列表时摘掉标签，这封邮件已不满足筛选条件，必须从列表移出
    const state = get();
    if (state.selectedLabelId === labelId && !assigned) {
      set({
        messages: state.messages.filter((m) => m.id !== messageId),
        selectedMail: state.selectedMail?.id === messageId ? null : state.selectedMail,
      });
    }
    // 虚拟文件夹可能以「标签」为条件，摘掉标签后同样需要重查
    refreshVirtualFolderIfActive();
  },

  batchSetMessageLabel: async (labelId, assigned) => {
    const ids = get().selectedIds;
    if (ids.size === 0) return;
    let failed = 0;
    for (const messageId of ids) {
      try {
        await invoke("set_message_label", { messageId, labelId, assigned });
      } catch {
        failed += 1;
      }
    }
    const apply = (m: MailMessage): MailMessage => {
      const has = m.labels.includes(labelId);
      if (assigned && !has) return { ...m, labels: [...m.labels, labelId] };
      if (!assigned && has) return { ...m, labels: m.labels.filter((id) => id !== labelId) };
      return m;
    };
    set((s) => ({
      messages: s.messages.map((m) => (ids.has(m.id) ? apply(m) : m)),
      selectedMail: s.selectedMail && ids.has(s.selectedMail.id) ? apply(s.selectedMail) : s.selectedMail,
      selectedIds: new Set<string>(),
    }));
    const state = get();
    if (state.selectedLabelId === labelId && !assigned) {
      set({
        messages: state.messages.filter((m) => !ids.has(m.id)),
        selectedMail: state.selectedMail && ids.has(state.selectedMail.id) ? null : state.selectedMail,
      });
    }
    // 虚拟文件夹可能以「标签」为条件，批量摘标签后同样需要重查
    refreshVirtualFolderIfActive();
    if (failed > 0) {
      get().showToast(i18n.t("toast.batchPartialFailed", { count: failed }), "error");
    } else {
      get().showToast(i18n.t("toast.batchDone", { count: ids.size }), "success");
    }
  },

  selectLabel: async (labelId, silent = false) => {
    if (!labelId) {
      set({ selectedLabelId: null });
      return;
    }
    // 标签视图是跨账户的，与账户/文件夹/统一收件箱/虚拟文件夹四者互斥
    set((s) => ({
      selectedLabelId: labelId,
      selectedAccountId: null,
      selectedFolder: null,
      isUnifiedInbox: false,
      selectedVirtualFolderId: null,
      showTasks: false,
      showCalendar: false,
      selectedMail: silent ? s.selectedMail : null,
      messages: silent ? s.messages : [],
      searchQuery: silent ? s.searchQuery : "",
      selectedIds: silent ? s.selectedIds : new Set<string>(),
      hasMoreMessages: false,
      hasMoreOnServer: false,
      loading: silent ? s.loading : true,
      error: null,
    }));
    try {
      const messages = await invoke<MailMessage[]>("list_messages_by_label", {
        labelId,
        limit: LABEL_VIEW_LIMIT,
      });
      // 连续快速切换标签时，先发的请求可能后到；只接受当前标签的结果
      if (get().selectedLabelId === labelId) {
        set((s) => ({
          messages,
          loading: false,
          // 静默刷新保留仍存在的勾选，避免轮询一来用户的多选就被清空
          selectedIds: silent
            ? new Set([...s.selectedIds].filter((id) => messages.some((m) => m.id === id)))
            : s.selectedIds,
          selectedMail:
            silent && s.selectedMail
              ? messages.find((m) => m.id === s.selectedMail!.id) ?? s.selectedMail
              : s.selectedMail,
        }));
      }
    } catch (e) {
      if (get().selectedLabelId === labelId) {
        set({ loading: false, error: String(e) });
      }
    }
  },

  loadVirtualFolders: async () => {
    try {
      const virtualFolders = await invoke<VirtualFolder[]>("list_virtual_folders");
      set({ virtualFolders });
    } catch (e) {
      get().showToast(i18n.t("toast.virtualFolderLoadFailed", { error: String(e) }), "error");
    }
  },

  loadRemoteImageSenders: async () => {
    try {
      const remoteImageSenders = await invoke<RemoteImageSender[]>("list_remote_image_senders");
      set({ remoteImageSenders });
    } catch (e) {
      get().showToast(i18n.t("toast.remoteImageLoadFailed", { error: String(e) }), "error");
    }
  },

  setRemoteImageSender: async (address, policy) => {
    try {
      await invoke("set_remote_image_sender", { address, policy });
    } catch (e) {
      get().showToast(i18n.t("toast.remoteImageSaveFailed", { error: String(e) }), "error");
      return false;
    }
    // 后端会统一小写去空白，本地也按同样规则归一化，避免同一发件人出现两条记忆
    const key = address.trim().toLowerCase();
    set((s) => ({
      remoteImageSenders: [
        ...s.remoteImageSenders.filter((item) => item.address !== key),
        { address: key, policy },
      ],
    }));
    return true;
  },

  clearRemoteImageSender: async (address) => {
    try {
      await invoke("clear_remote_image_sender", { address });
    } catch (e) {
      get().showToast(i18n.t("toast.remoteImageSaveFailed", { error: String(e) }), "error");
      return;
    }
    const key = address.trim().toLowerCase();
    set((s) => ({
      remoteImageSenders: s.remoteImageSenders.filter((item) => item.address !== key),
    }));
  },

  saveVirtualFolder: async (folder) => {
    try {
      await invoke("save_virtual_folder", { folder });
      await get().loadVirtualFolders();
      // 正在浏览的视图条件被改了，列表还是旧条件下的结果，需要按新条件重查
      if (get().selectedVirtualFolderId === folder.id) refreshVirtualFolderIfActive();
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.virtualFolderSaveFailed", { error: String(e) }), "error");
      return false;
    }
  },

  deleteVirtualFolder: async (folderId) => {
    try {
      await invoke("delete_virtual_folder", { folderId });
    } catch (e) {
      get().showToast(i18n.t("toast.virtualFolderDeleteFailed", { error: String(e) }), "error");
      return;
    }
    set((s) => {
      const viewingDeletedFolder = s.selectedVirtualFolderId === folderId;
      return {
        virtualFolders: s.virtualFolders.filter((f) => f.id !== folderId),
        // 正在浏览被删的视图时列表已失去意义，直接退出该视图
        messages: viewingDeletedFolder ? [] : s.messages,
        selectedMail: viewingDeletedFolder ? null : s.selectedMail,
        selectedVirtualFolderId: viewingDeletedFolder ? null : s.selectedVirtualFolderId,
      };
    });
  },

  selectVirtualFolder: async (folderId, silent = false) => {
    if (!folderId) {
      set({ selectedVirtualFolderId: null });
      return;
    }
    // 虚拟文件夹是跨账户聚合视图，与账户/文件夹/统一收件箱/标签四者互斥
    set((s) => ({
      selectedVirtualFolderId: folderId,
      selectedAccountId: null,
      selectedFolder: null,
      isUnifiedInbox: false,
      selectedLabelId: null,
      showTasks: false,
      showCalendar: false,
      selectedMail: silent ? s.selectedMail : null,
      messages: silent ? s.messages : [],
      searchQuery: silent ? s.searchQuery : "",
      selectedIds: silent ? s.selectedIds : new Set<string>(),
      hasMoreMessages: false,
      hasMoreOnServer: false,
      loading: silent ? s.loading : true,
      error: null,
    }));
    try {
      const messages = await invoke<MailMessage[]>("list_messages_by_virtual_folder", {
        folderId,
        limit: VIRTUAL_FOLDER_VIEW_LIMIT,
      });
      // 连续快速切换视图时，先发的请求可能后到；只接受当前视图的结果
      if (get().selectedVirtualFolderId === folderId) {
        set((s) => ({
          messages,
          loading: false,
          // 静默刷新保留仍存在的勾选，避免轮询一来用户的多选就被清空
          selectedIds: silent
            ? new Set([...s.selectedIds].filter((id) => messages.some((m) => m.id === id)))
            : s.selectedIds,
          selectedMail:
            silent && s.selectedMail
              ? messages.find((m) => m.id === s.selectedMail!.id) ?? s.selectedMail
              : s.selectedMail,
        }));
      }
    } catch (e) {
      if (get().selectedVirtualFolderId === folderId) {
        set({ loading: false, error: String(e) });
      }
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

  getAutoReplyConfig: async (accountId) => {
    try {
      return await invoke<AutoReplyConfig>("get_auto_reply_config", { accountId });
    } catch {
      return { account_id: accountId, enabled: false, subject: "", body: "", start_at: null, end_at: null };
    }
  },

  saveAutoReplyConfig: async (config) => {
    try {
      await invoke("save_auto_reply_config", { config });
      get().showToast(i18n.t("toast.autoReplySaved"), "success");
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.autoReplySaveFailed", { error: String(e) }), "error");
      return false;
    }
  },

  getAiConfig: async () => {
    try {
      return await invoke<AiConfig>("get_ai_config");
    } catch {
      return { enabled: false, base_url: "", model: "", api_key: "" };
    }
  },

  saveAiConfig: async (config) => {
    try {
      await invoke("save_ai_config", { config });
      get().showToast(i18n.t("toast.aiConfigSaved"), "success");
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.aiConfigSaveFailed", { error: String(e) }), "error");
      return false;
    }
  },

  aiSummarize: async (messageId) => invoke<string>("ai_summarize", { messageId }),

  aiTranslate: async (messageId, target) =>
    invoke<string>("ai_translate", { messageId, target }),

  loadTasks: async () => {
    try {
      const tasks = await invoke<MailTask[]>("list_tasks");
      set({ tasks });
    } catch (e) {
      get().showToast(i18n.t("toast.tasksLoadFailed", { error: String(e) }), "error");
    }
  },

  openTasks: async () => {
    // 待办是全局视图，与账户 / 文件夹 / 统一收件箱 / 标签 / 虚拟文件夹 / 日历互斥；
    // 保留 selectedMail，让右栏继续显示当前邮件，便于对照任务与邮件内容
    set((s) => ({
      showTasks: true,
      showCalendar: false,
      selectedAccountId: null,
      selectedFolder: null,
      isUnifiedInbox: false,
      selectedLabelId: null,
      selectedVirtualFolderId: null,
      messages: [],
      searchQuery: "",
      selectedIds: new Set<string>(),
      hasMoreMessages: false,
      hasMoreOnServer: false,
      error: null,
      selectedMail: s.selectedMail,
    }));
    await get().loadTasks();
  },

  saveTask: async (task) => {
    try {
      await invoke("save_task", { task });
      await get().loadTasks();
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.taskSaveFailed", { error: String(e) }), "error");
      return false;
    }
  },

  setTaskCompleted: async (taskId, completed) => {
    try {
      await invoke("set_task_completed", { taskId, completed });
      // 完成后排序会变（已完成沉底），直接重读保证顺序与后端一致
      await get().loadTasks();
    } catch (e) {
      get().showToast(i18n.t("toast.taskSaveFailed", { error: String(e) }), "error");
    }
  },

  deleteTask: async (taskId) => {
    try {
      await invoke("delete_task", { taskId });
      await get().loadTasks();
    } catch (e) {
      get().showToast(i18n.t("toast.taskDeleteFailed", { error: String(e) }), "error");
    }
  },

  openTaskMessage: async (messageId) => {
    try {
      const mail = await invoke<MailMessage | null>("get_message", { messageId });
      if (!mail) {
        get().showToast(i18n.t("toast.taskMessageMissing"), "info");
        return false;
      }
      set({ selectedMail: mail });
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.taskMessageMissing"), "error");
      return false;
    }
  },

  loadCalendarEvents: async () => {
    try {
      const calendarEvents = await invoke<CalendarEvent[]>("list_calendar_events");
      set({ calendarEvents });
    } catch (e) {
      get().showToast(i18n.t("toast.calendarLoadFailed", { error: String(e) }), "error");
    }
  },

  openCalendar: async () => {
    // 日历与待办同属全局视图，互斥范围一致；右栏保留当前邮件，便于对照日程与邮件内容
    set((s) => ({
      showCalendar: true,
      showTasks: false,
      selectedAccountId: null,
      selectedFolder: null,
      isUnifiedInbox: false,
      selectedLabelId: null,
      selectedVirtualFolderId: null,
      messages: [],
      searchQuery: "",
      selectedIds: new Set<string>(),
      hasMoreMessages: false,
      hasMoreOnServer: false,
      error: null,
      selectedMail: s.selectedMail,
    }));
    await get().loadCalendarEvents();
  },

  saveCalendarEvent: async (event) => {
    try {
      await invoke("save_calendar_event", { event });
      await get().loadCalendarEvents();
      return true;
    } catch (e) {
      get().showToast(i18n.t("toast.calendarSaveFailed", { error: String(e) }), "error");
      return false;
    }
  },

  deleteCalendarEvent: async (eventId) => {
    try {
      await invoke("delete_calendar_event", { eventId });
      await get().loadCalendarEvents();
    } catch (e) {
      get().showToast(i18n.t("toast.calendarDeleteFailed", { error: String(e) }), "error");
    }
  },

  snoozeCalendarReminder: async (eventId, minutes) => {
    try {
      await invoke("snooze_calendar_reminder", { eventId, minutes: minutes ?? null });
      get().showToast(
        i18n.t("toast.calendarSnoozed", { minutes: minutes ?? 5 }),
        "success"
      );
    } catch (e) {
      get().showToast(i18n.t("toast.calendarSnoozeFailed", { error: String(e) }), "error");
    }
  },

  importCalendarIcs: async () => {
    try {
      // 用户取消时后端返回 null：既没导入也不该弹「导入了 0 条」的提示
      const summary = await invoke<{ total: number; imported: number; updated: number } | null>(
        "import_calendar_ics"
      );
      if (!summary) return;
      await get().loadCalendarEvents();
      get().showToast(
        i18n.t("toast.calendarImported", {
          imported: summary.imported,
          updated: summary.updated,
        }),
        "success"
      );
    } catch (e) {
      get().showToast(i18n.t("toast.calendarImportFailed", { error: String(e) }), "error");
    }
  },

  exportCalendarIcs: async () => {
    try {
      const count = await invoke<number | null>("export_calendar_ics");
      if (count === null) return;
      get().showToast(i18n.t("toast.calendarExported", { count }), "success");
    } catch (e) {
      get().showToast(i18n.t("toast.calendarExportFailed", { error: String(e) }), "error");
    }
  },
  };
});