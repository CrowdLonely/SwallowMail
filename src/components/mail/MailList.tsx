import { useState, useMemo, useRef, useCallback, useEffect } from "react";
import { useTranslation } from "react-i18next";
import {
  LuSearch, LuX, LuStar, LuFolderInput, LuTrash2, LuRows3, LuRows4,
  LuPaperclip, LuChevronRight, LuChevronDown, LuArrowUp, LuArrowDown, LuTag, LuCheck,
} from "react-icons/lu";
import { useMailStore, MailMessage, MailLabel } from "../../stores/mailStore";
import { useSettingsStore } from "../../stores/settingsStore";
import { printMail } from "../../utils/printMail";

/** 与后端 text::normalize_subject 保持同一口径，否则列表会话分组与阅读器线程列表会对不上。 */
const SUBJECT_PREFIXES = [
  "re:", "re：", "fw:", "fw：", "fwd:", "fwd：", "aw:", "aw：",
  "回复:", "回复：", "答复:", "答复：", "转发:", "转发：",
];

function normalizeSubject(subject: string): string {
  let current = subject.trim();
  let matched = true;
  while (matched) {
    matched = false;
    const lower = current.toLowerCase();
    for (const prefix of SUBJECT_PREFIXES) {
      if (lower.startsWith(prefix)) {
        current = current.slice(prefix.length).trimStart();
        matched = true;
        break;
      }
    }
  }
  return current;
}

/** 会话分组结果：一个分组代表列表里连续展示的一个会话。 */
export interface ThreadGroup {
  key: string;
  subject: string;
  messages: MailMessage[];
  latest: MailMessage;
  count: number;
}

/**
 * 按「账户 + 归一化主题」把邮件分成会话组。
 *
 * 分组键只用归一化后的主题（空主题也照用，不再退回原始主题）：
 * 退回原始串会让 `Re:` 与 `Re: Re:` 这种归一化后同为空的主题各成一堆。
 * 统一收件箱会把多个账户的邮件混在一起，键里必须带 account_id，
 * 否则不同账户里同名主题的邮件会被并成同一个会话。
 */
export function groupMessagesByThread(messages: MailMessage[]): ThreadGroup[] {
  const groups = new Map<string, { subject: string; messages: MailMessage[] }>();
  for (const msg of messages) {
    const subject = normalizeSubject(msg.subject);
    const key = `${msg.account_id}\u0000${subject}`;
    const existing = groups.get(key);
    if (existing) {
      existing.messages.push(msg);
    } else {
      groups.set(key, { subject, messages: [msg] });
    }
  }
  return Array.from(groups.entries()).map(([key, group]) => ({
    key,
    subject: group.subject,
    messages: group.messages,
    latest: group.messages.reduce((a, b) =>
      (a.date && b.date && new Date(a.date) >= new Date(b.date)) ? a : b
    ),
    count: group.messages.length,
  }));
}

function formatSender(from: { name: string | null; address: string }[]): string {
  if (from.length === 0) return "";
  const sender = from[0];
  return sender.name || sender.address.split("@")[0];
}

export type MailFilterMode = "all" | "unread" | "flagged" | "attachments" | "snoozed";
/** 排序由「类别」与「方向」两个下拉组合而成，避免单个选项文案过长被截断 */
export type MailSortMode = "date-desc" | "date-asc" | "sender" | "sender-desc";

/**
 * 列表筛选与排序的纯逻辑。
 * 后端按日期分页，这里只重排已加载的这批邮件，不影响「加载更早」的分页边界。
 * 星标邮件始终置顶：加星标如果只换个图标颜色，用户在长列表里根本找不到重点邮件。
 */
export function filterAndSortMessages(
  messages: MailMessage[],
  filterMode: MailFilterMode,
  sortMode: MailSortMode,
  now: number = Date.now()
): MailMessage[] {
  // 稍后提醒中的邮件从列表隐藏，到点（`snoozed_until <= now`）自动恢复。
  // 放在这里而不是 SQL 里：统一收件箱与分页天然复用同一套过滤，回归面最小。
  // 「提醒中」筛选是唯一的例外：它专门列出未到点的邮件，供用户取消或改期。
  let list = messages;
  if (filterMode === "snoozed") {
    list = list.filter(
      (m) => m.snoozed_until && new Date(m.snoozed_until).getTime() > now
    );
  } else {
    list = list.filter(
      (m) => !m.snoozed_until || new Date(m.snoozed_until).getTime() <= now
    );
    if (filterMode === "unread") list = list.filter((m) => !m.is_read);
    else if (filterMode === "flagged") list = list.filter((m) => m.is_flagged);
    else if (filterMode === "attachments") list = list.filter((m) => m.has_attachments);
  }
  const compare = (a: MailMessage, b: MailMessage): number => {
    if (sortMode === "sender" || sortMode === "sender-desc") {
      const cmp = formatSender(a.from).localeCompare(formatSender(b.from));
      return sortMode === "sender-desc" ? -cmp : cmp;
    }
    if (sortMode === "date-asc") {
      return (a.date ?? "").localeCompare(b.date ?? "");
    }
    // date-desc 直接沿用后端「新→旧」的返回顺序，不重排
    return 0;
  };
  // 分区后再排序，保证星标邮件整体排在前面，同时每个分区内部保持所选排序
  const flagged = list.filter((m) => m.is_flagged);
  const rest = list.filter((m) => !m.is_flagged);
  if (sortMode === "date-desc") return [...flagged, ...rest];
  return [...flagged].sort(compare).concat([...rest].sort(compare));
}

export function MailList() {
  const { t, i18n } = useTranslation();
  const {
    accounts, messages, selectedMail, setSelectedMail, selectedFolder,
    selectedAccountId, loading, searching, searchQuery, isUnifiedInbox,
    searchMessages, clearSearch, toggleFlagged,
    toggleRead, deleteMessage, moveMessage, fetchBody,
    loadMessages, hasMoreMessages, hasMoreOnServer, loadingOlder,
    loadOlderMessages, folders, snoozeMessage, showToast,
    selectedIds, toggleSelection, selectAllMessages, clearSelection,
    batchMarkRead, batchMarkFlagged, batchDelete, batchMove,
    labels, selectedLabelId, setMessageLabel, batchSetMessageLabel,
    virtualFolders, selectedVirtualFolderId,
  } = useMailStore();
  const { listDensity, setListDensity, threadView } = useSettingsStore();
  /** 标签 ID → 标签对象。标签被删后邮件上的残留 ID 查不到，徽章直接跳过。 */
  const labelById = useMemo(() => {
    const map = new Map<string, MailLabel>();
    for (const label of labels) map.set(label.id, label);
    return map;
  }, [labels]);
  const [searchInput, setSearchInput] = useState("");
  const [batchDest, setBatchDest] = useState("");
  const [batchLabelId, setBatchLabelId] = useState("");
  const [filterMode, setFilterMode] = useState<MailFilterMode>("all");
  const [sortMode, setSortMode] = useState<MailSortMode>("date-desc");
  const listRef = useRef<HTMLDivElement>(null);
  const [contextMenu, setContextMenu] = useState<{ x: number; y: number; message: MailMessage } | null>(null);
  const [contextMenuMove, setContextMenuMove] = useState(false);
  const [contextMenuSnooze, setContextMenuSnooze] = useState(false);
  const [contextMenuLabel, setContextMenuLabel] = useState(false);
  // 会话视图下被手动展开的会话键，展开后在分组行下方缩进列出该会话的其余邮件
  const [expandedThreads, setExpandedThreads] = useState<Set<string>>(new Set());
  // 复选框默认不显示，避免列表里满是勾选框；Shift 点某一行才进入多选模式
  const [selectionMode, setSelectionMode] = useState(false);
  // Shift 连选的锚点行：Shift 点击时从锚点选到当前行，而不是逐行取反
  const anchorIdRef = useRef<string | null>(null);
  // 取消选择后自动退出多选模式，否则勾选框会一直留在列表上
  useEffect(() => {
    if (selectedIds.size === 0) setSelectionMode(false);
  }, [selectedIds.size]);

  const toggleThreadExpanded = (key: string) => {
    setExpandedThreads((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  // 菜单是绝对定位的浮层，点空白、滚动列表或按 Esc 都要收起，否则会一直挂在屏幕上。
  useEffect(() => {
    if (!contextMenu) return;
    const close = () => {
      setContextMenu(null);
      setContextMenuMove(false);
      setContextMenuSnooze(false);
      setContextMenuLabel(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") close();
    };
    // 菜单内部（如「移动到」子菜单）自己滚动时不该被当成列表滚动而收起
    const onScroll = (e: Event) => {
      const target = e.target as HTMLElement | null;
      if (target?.closest?.(".context-menu")) return;
      close();
    };
    window.addEventListener("click", close);
    window.addEventListener("scroll", onScroll, true);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("click", close);
      window.removeEventListener("scroll", onScroll, true);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [contextMenu]);

  // 靠近窗口右/下边缘时翻转菜单位置，避免被裁掉
  const openContextMenu = (e: React.MouseEvent, message: MailMessage) => {
    e.preventDefault();
    e.stopPropagation();
    const menuWidth = 180;
    const menuHeight = 190;
    const x = Math.min(e.clientX, Math.max(8, window.innerWidth - menuWidth - 8));
    const y = e.clientY + menuHeight > window.innerHeight
      ? Math.max(8, e.clientY - menuHeight)
      : e.clientY;
    setContextMenuMove(false);
    setContextMenuSnooze(false);
    setContextMenuLabel(false);
    setContextMenu({ x, y, message });
  };

  const runContextAction = (action: () => void) => {
    action();
    setContextMenu(null);
    setContextMenuMove(false);
    setContextMenuSnooze(false);
    setContextMenuLabel(false);
  };

  /**
   * 稍后提醒：到点前从列表隐藏，到点自动回来。
   * `untilMs` 为 null 表示取消提醒；失败要给提示，否则用户以为设置成功但邮件还在。
   */
  const handleSnooze = async (messageId: string, untilMs: number | null) => {
    try {
      await snoozeMessage(messageId, untilMs === null ? null : new Date(untilMs).toISOString());
      if (untilMs !== null) {
        showToast(
          t("toast.snoozedUntil", { time: new Date(untilMs).toLocaleString(i18n.language) }),
          "success"
        );
      }
    } catch (e) {
      showToast(t("toast.snoozeFailed", { error: String(e) }), "error");
    }
  };

  /**
   * 列表里的邮件通常只加载了摘要，正文要单独拉一次才能打印完整内容。
   * 拉取失败就退回摘要打印，不弹错误提示——打印本身是只读操作，失败不值得打断用户。
   */
  const handlePrintMessage = async (message: MailMessage) => {
    const fresh = messages.find((m) => m.id === message.id) ?? message;
    let printable = fresh;
    if (!fresh.body_html && !fresh.body_text) {
      const account = accounts.find((a) => a.id === fresh.account_id);
      if (account) {
        try {
          printable = await fetchBody(account, fresh.id, fresh.folder, fresh.uid);
        } catch {
          printable = fresh;
        }
      }
    }
    const addrList = (addrs: { name: string | null; address: string }[]) =>
      addrs.map((a) => (a.name ? `${a.name} <${a.address}>` : a.address)).join(", ");
    printMail({
      subject: printable.subject,
      from: addrList(printable.from),
      to: addrList(printable.to),
      cc: addrList(printable.cc),
      date: printable.date ? new Date(printable.date).toLocaleString(i18n.language) : "",
      bodyHtml: printable.body_html,
      bodyText: printable.body_text || printable.preview,
      labels: {
        subject: t("mail.subject"),
        from: t("mail.from"),
        to: t("mail.to"),
        cc: t("mail.cc"),
        date: t("mail.date"),
        noSubject: t("mail.noSubject"),
      },
    });
  };

  const handleScroll = useCallback(() => {
    const el = listRef.current;
    if (!el || !hasMoreMessages || loading) return;
    if (el.scrollHeight - el.scrollTop - el.clientHeight < 100) {
      if (selectedAccountId && selectedFolder) {
        loadMessages(selectedAccountId, selectedFolder, 50, messages.length, true);
      }
    }
  }, [hasMoreMessages, loading, selectedAccountId, selectedFolder, messages.length, loadMessages]);

  /**
   * 列表里还有「稍后提醒」未到点的邮件时，定时重算一次当前时间，
   * 让到点的邮件自动回到列表；没有待提醒邮件就不开定时器，避免空转。
   */
  const [snoozeNow, setSnoozeNow] = useState(() => Date.now());
  // 列表一变就把「当前时间」对齐一次：否则沿用旧时间戳会让早已到点的邮件继续隐藏
  useEffect(() => {
    setSnoozeNow(Date.now());
  }, [messages]);
  // 是否还有未到点的提醒：到点后时间戳一变就变 false，定时器随之停掉，不会空转
  const hasPendingSnooze = useMemo(
    () =>
      messages.some(
        (m) => m.snoozed_until && new Date(m.snoozed_until).getTime() > snoozeNow
      ),
    [messages, snoozeNow]
  );
  useEffect(() => {
    if (!hasPendingSnooze) return;
    const timer = setInterval(() => setSnoozeNow(Date.now()), 15_000);
    return () => clearInterval(timer);
  }, [hasPendingSnooze]);

  /** 筛选与排序都在前端做，后端仍按日期分页，因此「加载更早」不会因筛选而漏页。 */
  const displayMessages = useMemo(
    () => filterAndSortMessages(messages, filterMode, sortMode, snoozeNow),
    [messages, filterMode, sortMode, snoozeNow]
  );

  /** 当前筛选结果是否已全部勾选，供工具栏的全选复选框回显 */
  const allVisibleSelected =
    displayMessages.length > 0 && displayMessages.every((m) => selectedIds.has(m.id));

  const threadGroups = useMemo(
    () => (threadView ? groupMessagesByThread(displayMessages) : null),
    [displayMessages, threadView]
  );

  const formatDate = (dateStr: string | null): string => {
    if (!dateStr) return "";
    const date = new Date(dateStr);
    const now = new Date();
    const isToday = date.toDateString() === now.toDateString();
    if (isToday) {
      return date.toLocaleTimeString(i18n.language, { hour: "2-digit", minute: "2-digit" });
    }
    return date.toLocaleDateString(i18n.language, { month: "short", day: "numeric" });
  };

  const handleSearch = () => {
    // 统一收件箱下 selectedAccountId 为 null，此时按跨账户全局搜索处理，
    // 旧实现直接 return，导致在统一收件箱里搜不了邮件。
    if (searchInput.trim()) {
      searchMessages(selectedAccountId, searchInput.trim());
    } else {
      clearSearch();
    }
  };

  const handleClearSearch = () => {
    setSearchInput("");
    clearSearch();
  };

  const handleToggleFlag = (e: React.MouseEvent, messageId: string, currentFlagged: boolean) => {
    e.stopPropagation();
    toggleFlagged(messageId, !currentFlagged);
  };

  const handleToggleGroupSelection = (
    e: React.MouseEvent,
    group: { messages: MailMessage[]; latest: MailMessage }
  ) => {
    e.stopPropagation();
    // 勾选框同样要记锚点，否则随后 Shift 点击找不到连选起点
    anchorIdRef.current = group.latest.id;
    toggleGroupSelection(group.messages);
  };

  /** 会话行整组勾选：整组已选则取消整组，否则整组补齐 */
  const toggleGroupSelection = (groupMessages: MailMessage[]) => {
    const allSelected = groupMessages.every((m) => selectedIds.has(m.id));
    for (const msg of groupMessages) {
      if (allSelected === selectedIds.has(msg.id)) toggleSelection(msg.id);
    }
  };

  /**
   * 多选模式下点行是勾选，普通模式下点行是打开邮件。
   * Shift 点击从锚点行连选到当前行：Shift 连选是「选中这一段」，
   * 旧实现逐行取反，点两行时第一行反而被取消。
   * 锚点在每次交互时都会更新（含勾选框），否则第一次 Shift 点击找不到起点，
   * 只会选中当前这一封，用户看到的现象就是「第一封没被选中」。
   */
  const handleRowClick = (e: React.MouseEvent, message: MailMessage) => {
    if (e.shiftKey) {
      setSelectionMode(true);
      const ids = displayMessages.map((m) => m.id);
      const anchorId = anchorIdRef.current;
      const anchorIdx = anchorId ? ids.indexOf(anchorId) : -1;
      const currentIdx = ids.indexOf(message.id);
      if (anchorIdx >= 0 && currentIdx >= 0) {
        const from = Math.min(anchorIdx, currentIdx);
        const to = Math.max(anchorIdx, currentIdx);
        selectAllMessages(Array.from(new Set([...selectedIds, ...ids.slice(from, to + 1)])));
      } else {
        // 锚点不在当前列表（切换了文件夹或筛选）时，至少要把当前行选上
        selectAllMessages(Array.from(new Set([...selectedIds, message.id])));
        anchorIdRef.current = message.id;
      }
      return;
    }
    anchorIdRef.current = message.id;
    if (selectionMode) {
      toggleSelection(message.id);
      return;
    }
    setSelectedMail(message);
  };

  const handleGroupRowClick = (e: React.MouseEvent, group: { messages: MailMessage[]; latest: MailMessage }) => {
    if (e.shiftKey) {
      setSelectionMode(true);
      // 会话视图下按分组行连选：从锚点所在会话一直选到当前会话
      const ids = displayMessages.map((m) => m.id);
      const anchorId = anchorIdRef.current;
      const anchorIdx = anchorId ? ids.indexOf(anchorId) : -1;
      const currentIdx = ids.indexOf(group.latest.id);
      if (anchorIdx >= 0 && currentIdx >= 0) {
        const from = Math.min(anchorIdx, currentIdx);
        const to = Math.max(anchorIdx, currentIdx);
        selectAllMessages(Array.from(new Set([...selectedIds, ...ids.slice(from, to + 1)])));
      } else {
        toggleGroupSelection(group.messages);
        anchorIdRef.current = group.latest.id;
      }
      return;
    }
    anchorIdRef.current = group.latest.id;
    if (selectionMode) {
      toggleGroupSelection(group.messages);
      return;
    }
    setSelectedMail(group.latest);
  };

  /** 全选只勾当前筛选后可见的邮件，避免把筛选掉的邮件也一并删除 */
  const handleSelectAllToggle = (checked: boolean) => {
    if (!checked) {
      clearSelection();
      return;
    }
    setSelectionMode(true);
    selectAllMessages(displayMessages.map((m) => m.id));
  };

  const handleBatchDelete = () => {
    if (!window.confirm(t("mail.confirmBatchDelete", { count: selectedIds.size }))) return;
    void batchDelete();
  };

  // 跨账户搜索结果必须标出来源账户，否则用户看不出这封邮件属于哪个邮箱。
  const accountLabelFor = (msg: MailMessage): string | null => {
    if (!searchQuery || selectedAccountId) return null;
    const acc = accounts.find((a) => a.id === msg.account_id);
    return acc?.display_name || acc?.email_address || null;
  };

  /**
   * 列表行内的标签徽章。标签是纯本地分类，点徽章不触发任何动作，
   * 只用来一眼看出这封邮件被归到哪些类别；标签多时按顺序平铺，超出宽度换行。
   */
  const renderLabelBadges = (msg: MailMessage) => {
    if (msg.labels.length === 0) return null;
    const shown = msg.labels
      .map((id) => labelById.get(id))
      .filter((label): label is MailLabel => Boolean(label));
    if (shown.length === 0) return null;
    return (
      <div className="mail-item-labels">
        {shown.map((label) => (
          <span
            key={label.id}
            className="mail-label-badge"
            style={label.color ? { borderColor: label.color, color: label.color } : undefined}
          >
            {label.name}
          </span>
        ))}
      </div>
    );
  };

  if (loading) {
    return <div className="mail-list-loading">{t("app.loading")}</div>;
  }

  return (
    <div className={`mail-list ${listDensity === "compact" ? "compact" : ""} ${selectionMode ? "selecting" : ""}`}>
      <div className="mail-list-header">
        <h2>
          {searchQuery
            ? `${selectedAccountId ? t("mail.searchResults") : t("mail.searchResultsGlobal")} "${searchQuery}"`
            : selectedLabelId
              ? labelById.get(selectedLabelId)?.name || t("sidebar.labels")
              : selectedVirtualFolderId
              ? virtualFolders.find((f) => f.id === selectedVirtualFolderId)?.name || t("sidebar.virtualFolders")
              : isUnifiedInbox
              ? t("sidebar.unifiedInbox")
              : selectedFolder
                ? folders.find((f) => f.name === selectedFolder)?.display_name || selectedFolder
                : t("folder.inbox")}
        </h2>
      </div>

      <div className="mail-list-search">
        <input
          type="text"
          placeholder={t("mail.searchPlaceholder")}
          value={searchInput}
          onChange={(e) => setSearchInput(e.target.value)}
          onKeyDown={(e) => e.key === "Enter" && handleSearch()}
          disabled={searching}
        />
        {searchInput && (
          <button className="search-clear-btn" onClick={handleClearSearch}><LuX size={13} /></button>
        )}
        <button className="search-btn" onClick={handleSearch} disabled={searching || !searchInput.trim()}>
          <LuSearch size={14} />
        </button>
      </div>

      <div className="mail-list-toolbar">
        {selectedIds.size > 0 ? (
          <>
            <label className="select-all-checkbox">
              <input
                type="checkbox"
                checked={allVisibleSelected}
                onChange={(e) => handleSelectAllToggle(e.target.checked)}
              />
              <span>{t("mail.selectAll")}</span>
            </label>
            <span className="batch-count">{t("mail.selectedCount", { count: selectedIds.size })}</span>
            <button className="thread-toggle-btn" onClick={clearSelection}>{t("mail.clearSelection")}</button>
            <button className="thread-toggle-btn" onClick={() => void batchMarkRead(true)}>
              {t("mail.markRead")}
            </button>
            <button className="thread-toggle-btn" onClick={() => void batchMarkRead(false)}>
              {t("mail.markUnread")}
            </button>
            <button className="thread-toggle-btn" onClick={() => void batchMarkFlagged(true)}>
              <LuStar size={13} /> {t("mail.star")}
            </button>
            {!isUnifiedInbox && folders.length > 0 && (
              <>
                <select
                  className="batch-move-select"
                  value={batchDest}
                  onChange={(e) => setBatchDest(e.target.value)}
                >
                  <option value="">{t("mail.moveTo")}</option>
                  {folders.map((f) => (
                    <option key={f.name} value={f.name}>{f.display_name}</option>
                  ))}
                </select>
                <button
                  className="thread-toggle-btn"
                  disabled={!batchDest}
                  onClick={() => void batchMove(batchDest)}
                >
                  <LuFolderInput size={13} />
                </button>
              </>
            )}
            <button className="thread-toggle-btn batch-delete-btn" onClick={handleBatchDelete}>
              <LuTrash2 size={13} /> {t("mail.delete")}
            </button>
            {labels.length > 0 && (
              <>
                <select
                  className="batch-move-select"
                  value={batchLabelId}
                  onChange={(e) => setBatchLabelId(e.target.value)}
                >
                  <option value="">{t("mail.batchLabelPlaceholder")}</option>
                  {labels.map((label) => (
                    <option key={label.id} value={label.id}>{label.name}</option>
                  ))}
                </select>
                <button
                  className="thread-toggle-btn"
                  disabled={!batchLabelId}
                  title={t("mail.addLabel")}
                  onClick={() => void batchSetMessageLabel(batchLabelId, true)}
                >
                  <LuTag size={13} />
                </button>
                <button
                  className="thread-toggle-btn"
                  disabled={!batchLabelId}
                  title={t("mail.removeLabel")}
                  onClick={() => void batchSetMessageLabel(batchLabelId, false)}
                >
                  <LuTag size={13} className="label-remove-icon" />
                </button>
              </>
            )}
          </>
        ) : (
          <>
            <select
              className="list-filter-select"
              value={filterMode}
              onChange={(e) => setFilterMode(e.target.value as typeof filterMode)}
            >
              <option value="all">{t("mail.filterAll")}</option>
              <option value="unread">{t("mail.filterUnread")}</option>
              <option value="flagged">{t("mail.filterFlagged")}</option>
              <option value="attachments">{t("mail.filterAttachments")}</option>
              <option value="snoozed">{t("mail.filterSnoozed")}</option>
            </select>
            <select
              className="list-filter-select"
              value={sortMode.startsWith("date") ? "date" : "sender"}
              onChange={(e) => {
                const descending = sortMode.endsWith("desc");
                setSortMode(
                  e.target.value === "date"
                    ? descending ? "date-desc" : "date-asc"
                    : descending ? "sender-desc" : "sender"
                );
              }}
            >
              <option value="date">{t("mail.sortByDate")}</option>
              <option value="sender">{t("mail.sortBySender")}</option>
            </select>
            {/* 升降序用单个箭头按钮切换，比下拉省一档宽度，鼠标悬停时提示当前排序状态 */}
            <button
              className="sort-direction-btn"
              onClick={() => {
                const descending = sortMode.endsWith("desc");
                setSortMode(
                  sortMode.startsWith("date")
                    ? descending ? "date-asc" : "date-desc"
                    : descending ? "sender" : "sender-desc"
                );
              }}
              title={t(sortMode.endsWith("desc") ? "mail.sortStateDesc" : "mail.sortStateAsc", {
                category: t(sortMode.startsWith("date") ? "mail.sortCategoryDate" : "mail.sortCategorySender"),
              })}
            >
              {sortMode.endsWith("desc") ? <LuArrowDown size={14} /> : <LuArrowUp size={14} />}
            </button>
            {/* 按钮直接显示当前密度文案，只有图标时用户分不清自己处在哪一档 */}
            <button
              className="density-toggle-btn"
              onClick={() => setListDensity(listDensity === "compact" ? "comfortable" : "compact")}
              title={listDensity === "compact" ? t("settings.comfortable") : t("settings.compact")}
            >
              {listDensity === "compact" ? <LuRows3 size={14} /> : <LuRows4 size={14} />}
              <span>{listDensity === "compact" ? t("settings.compact") : t("settings.comfortable")}</span>
            </button>
          </>
        )}
      </div>

      <div className="mail-list-items" ref={listRef} onScroll={handleScroll}>
        {displayMessages.length === 0 ? (
          <div className="mail-list-empty">
            <p>{searching ? t("app.loading") : (searchQuery ? t("mail.noSearchResults") : filterMode !== "all" ? t("mail.noFilteredResults") : t("mail.noMessages"))}</p>
          </div>
        ) : threadView && threadGroups ? (
          threadGroups.map((group) => (
            <div key={group.key} className="thread-group-block">
              <div
                className={`mail-item thread-group ${!group.latest.is_read ? "unread" : ""} ${selectedMail?.id === group.latest.id ? "selected" : ""}`}
                onClick={(e) => handleGroupRowClick(e, group)}
                onContextMenu={(e) => openContextMenu(e, group.latest)}
              >
                <div
                  className="mail-item-checkbox"
                  onClick={(e) => handleToggleGroupSelection(e, group)}
                >
                  <input
                    type="checkbox"
                    checked={group.messages.every((m) => selectedIds.has(m.id))}
                    onChange={() => {}}
                  />
                </div>
                {/* 折叠箭头与星标共用左侧同一栏：各占一栏会把主题行整体右推，箭头也会跟列表视图的星标错位 */}
                {group.count > 1 ? (
                  <button
                    className="thread-expand-btn"
                    title={expandedThreads.has(group.key) ? t("mail.collapseThread") : t("mail.expandThread")}
                    onClick={(e) => {
                      e.stopPropagation();
                      toggleThreadExpanded(group.key);
                    }}
                  >
                    {expandedThreads.has(group.key) ? <LuChevronDown size={13} /> : <LuChevronRight size={13} />}
                  </button>
                ) : (
                  <div className="mail-item-star" onClick={(e) => handleToggleFlag(e, group.latest.id, group.latest.is_flagged)}>
                    <span className={group.latest.is_flagged ? "star-icon active" : "star-icon"}><LuStar size={13} /></span>
                  </div>
                )}
                <div className="mail-item-content">
                  <div className="mail-item-header">
                    <span className="mail-item-from">{formatSender(group.latest.from)}</span>
                    {accountLabelFor(group.latest) && (
                      <span className="mail-item-account">{accountLabelFor(group.latest)}</span>
                    )}
                    <span className="mail-item-date">{formatDate(group.latest.date)}</span>
                  </div>
                  <div className="mail-item-subject">
                    {group.subject || t("mail.noSubject")}
                    {/* 多封会话的左侧一栏让给折叠箭头，星标移到主题行尾，仍可点击切换 */}
                    {group.count > 1 && (
                      <span
                        className={group.latest.is_flagged ? "star-icon active thread-inline-star" : "star-icon thread-inline-star"}
                        title={group.latest.is_flagged ? t("mail.unflag") : t("mail.flag")}
                        onClick={(e) => handleToggleFlag(e, group.latest.id, group.latest.is_flagged)}
                      >
                        <LuStar size={12} />
                      </span>
                    )}
                    {group.count > 1 && (
                      <span className="thread-count">{t("mail.threadBadge", { count: group.count })}</span>
                    )}
                  </div>
                  <div className="mail-item-preview">{group.latest.preview}</div>
                  {renderLabelBadges(group.latest)}
                </div>
                {group.latest.has_attachments && <span className="attachment-icon"><LuPaperclip size={12} /></span>}
              </div>
              {expandedThreads.has(group.key) &&
                group.messages
                  .filter((m) => m.id !== group.latest.id)
                  .map((msg) => (
                    <div
                      key={msg.id}
                      className={`mail-item thread-child ${!msg.is_read ? "unread" : ""} ${selectedMail?.id === msg.id ? "selected" : ""}`}
                      onClick={() => setSelectedMail(msg)}
                      onContextMenu={(e) => openContextMenu(e, msg)}
                    >
                      <div className="mail-item-content">
                        <div className="mail-item-header">
                          <span className="mail-item-from">{formatSender(msg.from)}</span>
                          <span className="mail-item-date">{formatDate(msg.date)}</span>
                        </div>
                        <div className="mail-item-preview">{msg.preview}</div>
                        {renderLabelBadges(msg)}
                      </div>
                    </div>
                  ))}
            </div>
          ))
        ) : (
          displayMessages.map((msg) => (
            <div
              key={msg.id}
              className={`mail-item ${!msg.is_read ? "unread" : ""} ${selectedMail?.id === msg.id ? "selected" : ""}`}
              onClick={(e) => handleRowClick(e, msg)}
              onContextMenu={(e) => openContextMenu(e, msg)}
            >
              <div className="mail-item-checkbox" onClick={(e) => { e.stopPropagation(); anchorIdRef.current = msg.id; toggleSelection(msg.id); }}>
                <input type="checkbox" checked={selectedIds.has(msg.id)} onChange={() => {}} />
              </div>
              <div className="mail-item-star" onClick={(e) => handleToggleFlag(e, msg.id, msg.is_flagged)}>
                <span className={msg.is_flagged ? "star-icon active" : "star-icon"}><LuStar size={13} /></span>
              </div>
              <div className="mail-item-content">
                <div className="mail-item-header">
                  <span className="mail-item-from">{formatSender(msg.from)}</span>
                  {accountLabelFor(msg) && (
                    <span className="mail-item-account">{accountLabelFor(msg)}</span>
                  )}
                  <span className="mail-item-date">{formatDate(msg.date)}</span>
                </div>
                <div className="mail-item-subject">
                  {msg.subject || t("mail.noSubject")}
                </div>
                <div className="mail-item-preview">{msg.preview}</div>
                {renderLabelBadges(msg)}
              </div>
              {msg.has_attachments && <span className="attachment-icon"><LuPaperclip size={12} /></span>}
            </div>
          ))
        )}
        {hasMoreMessages && (
          <div className="mail-list-load-more">{t("app.loading")}</div>
        )}
        {hasMoreOnServer && !hasMoreMessages && !isUnifiedInbox && selectedAccountId && selectedFolder && (
          <button
            className="mail-list-load-older"
            disabled={loadingOlder}
            onClick={() => {
              const account = accounts.find((a) => a.id === selectedAccountId);
              if (account) {
                void loadOlderMessages(account, selectedFolder);
              }
            }}
          >
            {loadingOlder ? t("app.loading") : t("mail.loadOlder")}
          </button>
        )}
      </div>

      {contextMenu && (
        <div
          className="context-menu"
          style={{ left: contextMenu.x, top: contextMenu.y }}
          onClick={(e) => e.stopPropagation()}
          onContextMenu={(e) => e.preventDefault()}
        >
          <button
            className="context-menu-item"
            onClick={() =>
              runContextAction(() => toggleRead(contextMenu.message.id, !contextMenu.message.is_read))
            }
          >
            {contextMenu.message.is_read ? t("mail.markUnread") : t("mail.markRead")}
          </button>
          <button
            className="context-menu-item"
            onClick={() =>
              runContextAction(() => toggleFlagged(contextMenu.message.id, !contextMenu.message.is_flagged))
            }
          >
            {contextMenu.message.is_flagged ? t("mail.unflag") : t("mail.flag")}
          </button>
          {folders.length > 0 && (
            <>
              <button
                className="context-menu-item"
                onClick={() => setContextMenuMove((prev) => !prev)}
              >
                {t("mail.moveTo")} <LuChevronRight size={12} />
              </button>
              {contextMenuMove && (
                <div className="context-menu-submenu">
                  {folders
                    .filter((f) => f.name !== contextMenu.message.folder)
                    .map((f) => (
                      <button
                        key={f.name}
                        className="context-menu-item"
                        onClick={() =>
                          runContextAction(() => moveMessage(contextMenu.message.id, f.name))
                        }
                      >
                        {f.display_name || f.name}
                      </button>
                    ))}
                </div>
              )}
            </>
          )}
          <button
            className="context-menu-item"
            onClick={() => setContextMenuSnooze((prev) => !prev)}
          >
            {t("mail.snooze")} <LuChevronRight size={12} />
          </button>
          {contextMenuSnooze && (
            <div className="context-menu-submenu">
              <button
                className="context-menu-item"
                onClick={() =>
                  runContextAction(() => { void handleSnooze(contextMenu.message.id, Date.now() + 30 * 60_000); })
                }
              >
                {t("mail.snooze30m")}
              </button>
              <button
                className="context-menu-item"
                onClick={() =>
                  runContextAction(() => { void handleSnooze(contextMenu.message.id, Date.now() + 60 * 60_000); })
                }
              >
                {t("mail.snooze1h")}
              </button>
              <button
                className="context-menu-item"
                onClick={() =>
                  runContextAction(() => {
                    // 明天早上 8 点按本地时区算，用户想的是「上班再看」而不是 24 小时后
                    const tomorrow = new Date();
                    tomorrow.setDate(tomorrow.getDate() + 1);
                    tomorrow.setHours(8, 0, 0, 0);
                    void handleSnooze(contextMenu.message.id, tomorrow.getTime());
                  })
                }
              >
                {t("mail.snoozeTomorrow")}
              </button>
              {contextMenu.message.snoozed_until && (
                <button
                  className="context-menu-item"
                  onClick={() =>
                    runContextAction(() => { void handleSnooze(contextMenu.message.id, null); })
                  }
                >
                  {t("mail.snoozeCancel")}
                </button>
              )}
            </div>
          )}
          {labels.length > 0 && (
            <>
              <button
                className="context-menu-item"
                onClick={() => setContextMenuLabel((prev) => !prev)}
              >
                {t("mail.labels")} <LuChevronRight size={12} />
              </button>
              {contextMenuLabel && (
                <div className="context-menu-submenu">
                  {labels.map((label) => {
                    const assigned = contextMenu.message.labels.includes(label.id);
                    return (
                      <button
                        key={label.id}
                        className="context-menu-item label-menu-item"
                        onClick={() =>
                          runContextAction(() => {
                            void setMessageLabel(contextMenu.message.id, label.id, !assigned);
                          })
                        }
                      >
                        <span
                          className="label-dot"
                          style={label.color ? { background: label.color } : undefined}
                        />
                        <span className="context-menu-label-name">{label.name}</span>
                        {/* 已打的标签显示勾选，用户可据此点一下即摘掉 */}
                        {assigned ? <LuCheck size={12} className="context-menu-check" /> : null}
                      </button>
                    )
                  })}
                </div>
              )}
            </>
          )}
          <button
            className="context-menu-item"
            onClick={() => runContextAction(() => { void handlePrintMessage(contextMenu.message); })}
          >
            {t("mail.print")}
          </button>
          <button
            className="context-menu-item danger"
            onClick={() => runContextAction(() => deleteMessage(contextMenu.message.id))}
          >
            {t("mail.delete")}
          </button>
        </div>
      )}
    </div>
  );
}