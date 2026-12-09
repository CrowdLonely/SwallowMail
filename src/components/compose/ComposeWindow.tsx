import { useState, useRef, useEffect, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { LuX, LuPaperclip, LuMinus, LuMaximize2, LuMinimize2 } from "react-icons/lu";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { useMailStore, MailAddress, ComposeAttachment, Contact } from "../../stores/mailStore";
import { useSettingsStore } from "../../stores/settingsStore";

/** 写信窗口默认尺寸（CSS 像素）。居中定位与拖动边界都按它计算，需与 CSS 基础宽高保持一致。 */
const COMPOSE_WIDTH = Math.min(900, Math.max(620, Math.round(window.innerWidth * 0.68)));
const COMPOSE_HEIGHT = Math.min(720, Math.max(560, Math.round(window.innerHeight * 0.78)));

/**
 * 拖放坐标是物理像素，先按缩放比换算成 CSS 像素，再判断是否落在矩形内。
 * 抽成纯函数是为了能脱离 WebView 单测命中判断。
 */
export function isPointInsideRect(
  position: { x: number; y: number },
  rect: { left: number; top: number; right: number; bottom: number },
  scale = 1
): boolean {
  const x = position.x / scale;
  const y = position.y / scale;
  return x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom;
}

/** 取收件人输入框里最后一个逗号/分号之后的片段，作为补全查询词。 */
export function lastRecipientToken(text: string): string {
  const parts = text.split(/[,;]/);
  return (parts[parts.length - 1] ?? "").trim();
}

/** 已经填进输入框的地址（小写），补全时要把它们从候选里剔掉，避免重复添加。 */
export function existingRecipientAddresses(text: string): string[] {
  return text
    .split(/[,;]/)
    .map((part) => part.trim())
    .filter((part) => part.length > 0)
    .map((part) => {
      const angle = part.match(/<(.+?)>/);
      return (angle ? angle[1] : part).trim().toLowerCase();
    });
}

/**
 * 联系人补全匹配：按名称或地址做不区分大小写的子串匹配。
 * 排序规则是「前缀命中优先，其次按出现次数」，这样输入 "zh" 时 zhangsan 会排在 alice 前面。
 */
export function matchContacts(
  contacts: Contact[],
  query: string,
  excludeAddresses: string[],
  limit = 6
): Contact[] {
  const q = query.trim().toLowerCase();
  if (q.length === 0) return [];
  const excluded = new Set(excludeAddresses.map((a) => a.toLowerCase()));
  const scored: Array<{ contact: Contact; prefix: boolean }> = [];
  for (const contact of contacts) {
    const address = contact.address.toLowerCase();
    if (excluded.has(address)) continue;
    const name = (contact.name ?? "").toLowerCase();
    if (!address.includes(q) && !name.includes(q)) continue;
    scored.push({ contact, prefix: address.startsWith(q) || name.startsWith(q) });
  }
  scored.sort(
    (a, b) =>
      Number(b.prefix) - Number(a.prefix) ||
      b.contact.count - a.contact.count ||
      a.contact.address.localeCompare(b.contact.address)
  );
  return scored.slice(0, limit).map((item) => item.contact);
}

/** 把选中的联系人追加到收件人文本末尾，已有内容时用 ", " 分隔。 */
export function appendContact(text: string, contact: Contact): string {
  const label = contact.name ? `${contact.name} <${contact.address}>` : contact.address;
  const trimmed = text.replace(/[,;\s]+$/, "");
  return trimmed.length > 0 ? `${trimmed}, ${label}` : label;
}

export interface ComposeInitialData {
  to: string;
  cc: string;
  subject: string;
  body: string;
  bodyHtml?: string;
  /** 续写已有草稿时带上，保存时覆盖原记录而不是新建一条。 */
  draftId?: string | null;
  /** 从草稿恢复时指定发件账户；统一收件箱下没有 selectedAccountId。 */
  accountId?: string | null;
}

export function ComposeWindow({
  onClose,
  initialData,
}: {
  onClose: () => void;
  initialData?: ComposeInitialData | null;
}) {
  const { t } = useTranslation();
  const { accounts, selectedAccountId, sendMail, sending, saveDraft, deleteDraft, loadContacts } =
    useMailStore();
  const { getSignature, defaultHtmlMode } = useSettingsStore();
  const [accountId, setAccountId] = useState<string | null>(
    initialData?.accountId ?? selectedAccountId ?? null
  );
  const account =
    accounts.find((a) => a.id === accountId) ?? accounts[0];
  const signature = account ? getSignature(account.id) : "";
  const [to, setTo] = useState(initialData?.to || "");
  const [cc, setCc] = useState(initialData?.cc || "");
  const [subject, setSubject] = useState(initialData?.subject || "");
  const [body, setBody] = useState(initialData?.body || "");
  const [bodyHtml, setBodyHtml] = useState(initialData?.bodyHtml || "");
  const [htmlMode, setHtmlMode] = useState(initialData?.bodyHtml ? true : defaultHtmlMode);
  const [error, setError] = useState<string | null>(null);
  const [attachments, setAttachments] = useState<ComposeAttachment[]>([]);
  const [draftId, setDraftId] = useState<string | null>(initialData?.draftId ?? null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  const composeRef = useRef<HTMLDivElement>(null);
  const [contacts, setContacts] = useState<Contact[]>([]);
  const [showSuggestions, setShowSuggestions] = useState(false);
  const [highlightedSuggestion, setHighlightedSuggestion] = useState(0);
  const [isDragging, setIsDragging] = useState(false);
  /** normal=居中浮层可拖动；maximized=铺满主窗口；minimized=只剩标题栏贴右下角 */
  const [windowMode, setWindowMode] = useState<"normal" | "maximized" | "minimized">("normal");
  const [position, setPosition] = useState(() => ({
    x: Math.max(0, (window.innerWidth - COMPOSE_WIDTH) / 2),
    y: Math.max(0, (window.innerHeight - COMPOSE_HEIGHT) / 2),
  }));
  /** 按下标题栏时记录的指针相对窗口左上角的偏移，拖动时用它反推新位置 */
  const dragOffsetRef = useRef<{ dx: number; dy: number } | null>(null);

  /** 把浏览器 File 对象读成附件，文件选择框与 HTML5 拖放共用同一套逻辑。 */
  const readBrowserFiles = async (files: FileList | File[]) => {
    const newAtts: ComposeAttachment[] = [];
    for (const file of Array.from(files)) {
      const buffer = await file.arrayBuffer();
      newAtts.push({
        filename: file.name,
        content_type: file.type || "application/octet-stream",
        data: Array.from(new Uint8Array(buffer)),
      });
    }
    if (newAtts.length > 0) setAttachments((prev) => [...prev, ...newAtts]);
  };

  /**
   * Tauri 的窗口级拖放事件只给文件路径，WebView2 下 HTML5 drop 拿不到 File 对象，
   * 所以字节必须交给后端读；单个文件失败不影响其它文件，失败原因直接展示。
   */
  const readDroppedPaths = async (paths: string[]) => {
    if (paths.length === 0) return;
    const results = await Promise.allSettled(
      paths.map((path) => invoke<ComposeAttachment>("read_attachment_file", { path }))
    );
    const added = results
      .filter((r): r is PromiseFulfilledResult<ComposeAttachment> => r.status === "fulfilled")
      .map((r) => r.value);
    if (added.length > 0) setAttachments((prev) => [...prev, ...added]);
    const failure = results.find((r): r is PromiseRejectedResult => r.status === "rejected");
    if (failure) setError(String(failure.reason));
  };

  /** 拖放坐标是物理像素，换算成 CSS 像素后再与写信窗口矩形比较。 */
  const isInsideCompose = (position: { x: number; y: number }) => {
    const rect = composeRef.current?.getBoundingClientRect();
    if (!rect) return false;
    return isPointInsideRect(position, rect, window.devicePixelRatio || 1);
  };

  // 拖放事件是窗口级的，只有落在写信窗口矩形内才算数，
  // 否则用户在邮件列表上拖文件也会被加进附件，属于误操作。
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    getCurrentWebview()
      .onDragDropEvent((event) => {
        const payload = event.payload;
        if (payload.type === "leave") {
          setIsDragging(false);
          return;
        }
        const inside = isInsideCompose(payload.position);
        if (payload.type === "drop") {
          setIsDragging(false);
          if (inside) void readDroppedPaths(payload.paths);
          return;
        }
        setIsDragging(inside);
      })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const handleDrop = async (e: React.DragEvent) => {
    e.preventDefault();
    setIsDragging(false);
    if (e.dataTransfer.files.length > 0) {
      await readBrowserFiles(e.dataTransfer.files);
    }
  };

  const handleDragLeave = (e: React.DragEvent) => {
    // 指针在子元素之间移动也会触发 dragleave，只有真正离开窗口才收起提示
    if (e.currentTarget.contains(e.relatedTarget as Node | null)) return;
    setIsDragging(false);
  };

  // 联系人从本地历史邮件聚合，切发件账户时按该账户重新取；失败只意味着没有下拉提示。
  useEffect(() => {
    let cancelled = false;
    void loadContacts(accountId).then((list) => {
      if (!cancelled) setContacts(list);
    });
    return () => {
      cancelled = true;
    };
  }, [accountId, loadContacts]);

  const suggestions = useMemo(() => {
    if (!showSuggestions) return [];
    return matchContacts(contacts, lastRecipientToken(to), existingRecipientAddresses(to));
  }, [contacts, showSuggestions, to]);

  // 查询词变化后高亮项要回到第一项，否则会停在上一轮列表的越界下标上。
  useEffect(() => {
    setHighlightedSuggestion(0);
  }, [to]);

  const pickSuggestion = (contact: Contact) => {
    setTo((prev) => appendContact(prev, contact));
    setShowSuggestions(false);
  };

  const handleToKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (suggestions.length === 0) return;
    if (e.key === "ArrowDown") {
      e.preventDefault();
      setHighlightedSuggestion((prev) => (prev + 1) % suggestions.length);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setHighlightedSuggestion((prev) => (prev - 1 + suggestions.length) % suggestions.length);
    } else if (e.key === "Enter" || e.key === "Tab") {
      e.preventDefault();
      pickSuggestion(suggestions[Math.min(highlightedSuggestion, suggestions.length - 1)]);
    } else if (e.key === "Escape") {
      setShowSuggestions(false);
    }
  };

  // 统一收件箱（selectedAccountId 为 null）下必须让用户自己挑发件账户，
  // 旧实现直接报「请先选择一个账户」，导致在统一收件箱里根本发不出邮件。
  const showAccountPicker = !selectedAccountId && accounts.length > 1;

  const parseAddresses = (text: string): MailAddress[] => {
    return text
      .split(/[,;]/)
      .map((s) => s.trim())
      .filter((s) => s.length > 0)
      .map((s) => {
        const match = s.match(/^(.+?)\s*<(.+?)>$/);
        if (match) {
          return { name: match[1].trim(), address: match[2].trim() };
        }
        return { name: null, address: s };
      });
  };

  const handleSend = async () => {
    setError(null);
    if (!account) {
      setError(t("compose.noAccount"));
      return;
    }

    const toAddrs = parseAddresses(to);
    if (toAddrs.length === 0) {
      setError(t("compose.noRecipients"));
      return;
    }

    const ccAddrs = parseAddresses(cc);
    const fromAddr: MailAddress = {
      name: account.display_name || null,
      address: account.email_address,
    };

    try {
      const finalBody = signature ? `${body}\n\n-- \n${signature}` : body;
      const finalHtml = htmlMode
        ? (signature ? `${bodyHtml}<br><br><div style="color:#666;border-top:1px solid #ccc;padding-top:4px">${signature.replace(/\n/g, "<br>")}</div>` : bodyHtml)
        : null;
      await sendMail(account, fromAddr, toAddrs, ccAddrs, subject, finalBody, finalHtml, attachments);
      // 发出后原草稿已经没有意义，删掉避免草稿箱里留一条「已发送」的残稿
      if (draftId) {
        void deleteDraft(draftId).catch(() => {});
      }
      onClose();
    } catch (e) {
      setError(String(e));
    }
  };

  const handleSaveDraft = async () => {
    setError(null);
    if (!account) {
      setError(t("compose.noAccount"));
      return;
    }

    const sender = JSON.stringify([{ name: account.display_name || null, address: account.email_address }]);
    const recipients = JSON.stringify(parseAddresses(to));

    try {
      const htmlContent = htmlMode ? bodyHtml : null;
      const id = await saveDraft(account.id, subject, sender, recipients, body, htmlContent, draftId);
      setDraftId(id);
      onClose();
    } catch (e) {
      setError(String(e));
    }
  };

  /**
   * 拖动标题栏移动窗口。
   *
   * 用 pointer capture 而不是挂 window 上的 mousemove：指针拖到窗口外时事件仍然回到
   * 标题栏元素上，不会因为越过边缘而丢事件、导致窗口「粘住鼠标」。
   * 最大化与最小化状态没有自由位置（分别铺满和贴边），不参与拖动。
   */
  const handleHeaderPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    // 点在按钮上不算拖动起点，否则点最小化会把窗口一起拖走
    if ((e.target as HTMLElement).closest("button")) return;
    if (windowMode !== "normal") return;
    dragOffsetRef.current = { dx: e.clientX - position.x, dy: e.clientY - position.y };
    e.currentTarget.setPointerCapture(e.pointerId);
  };

  const handleHeaderPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const offset = dragOffsetRef.current;
    if (!offset) return;
    // 夹在视口内，避免把标题栏拖出屏幕后再也抓不回来
    const x = Math.min(Math.max(0, e.clientX - offset.dx), Math.max(0, window.innerWidth - COMPOSE_WIDTH));
    const y = Math.min(Math.max(0, e.clientY - offset.dy), Math.max(0, window.innerHeight - COMPOSE_HEIGHT));
    setPosition({ x, y });
  };

  const endHeaderDrag = (e: React.PointerEvent<HTMLDivElement>) => {
    if (!dragOffsetRef.current) return;
    dragOffsetRef.current = null;
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
  };

  const handleHeaderDoubleClick = (e: React.MouseEvent<HTMLDivElement>) => {
    // 双击按钮不切换窗口状态，否则连点两次最小化会顺带把窗口最大化
    if ((e.target as HTMLElement).closest("button")) return;
    setWindowMode((mode) => (mode === "maximized" ? "normal" : "maximized"));
  };

  const toggleMinimize = () => {
    setWindowMode((mode) => (mode === "minimized" ? "normal" : "minimized"));
  };

  const toggleMaximize = () => {
    setWindowMode((mode) => (mode === "maximized" ? "normal" : "maximized"));
  };

  // 只有普通态用绝对位置；最大化/最小化由 CSS 决定尺寸和贴边位置
  const floatingStyle: React.CSSProperties | undefined =
    windowMode === "normal"
      ? { left: position.x, top: position.y, width: COMPOSE_WIDTH, height: COMPOSE_HEIGHT }
      : undefined;

  return (
    <div
      ref={composeRef}
      className={`compose-window ${windowMode} ${isDragging ? "dragging" : ""}`}
      style={floatingStyle}
      onDragOver={(e) => {
        e.preventDefault();
        setIsDragging(true);
      }}
      onDragLeave={handleDragLeave}
      onDrop={handleDrop}
    >
      {isDragging && (
        <div className="compose-drop-hint">{t("compose.dropAttachments")}</div>
      )}
      <div
        className="compose-header"
        onPointerDown={handleHeaderPointerDown}
        onPointerMove={handleHeaderPointerMove}
        onPointerUp={endHeaderDrag}
        onPointerCancel={endHeaderDrag}
        onDoubleClick={handleHeaderDoubleClick}
      >
        <h3>{t("compose.title")}</h3>
        <div className="compose-header-actions">
          <button
            onClick={toggleMinimize}
            title={windowMode === "minimized" ? t("compose.restore") : t("compose.minimize")}
          >
            <LuMinus size={15} />
          </button>
          <button
            onClick={toggleMaximize}
            title={windowMode === "maximized" ? t("compose.restore") : t("compose.maximize")}
          >
            {windowMode === "maximized" ? <LuMinimize2 size={14} /> : <LuMaximize2 size={14} />}
          </button>
          <button onClick={onClose} title={t("compose.close")}><LuX size={15} /></button>
        </div>
      </div>
      <div className="compose-form">
        {showAccountPicker && (
          <select
            className="compose-account-select"
            title={t("compose.fromAccount")}
            value={account?.id ?? ""}
            onChange={(e) => setAccountId(e.target.value)}
            disabled={sending}
          >
            {accounts.map((a) => (
              <option key={a.id} value={a.id}>
                {a.display_name || a.email_address}
              </option>
            ))}
          </select>
        )}
        <div className="compose-recipient-field">
          <input
            placeholder={t("compose.toPlaceholder")}
            value={to}
            onChange={(e) => {
              setTo(e.target.value);
              setShowSuggestions(true);
            }}
            onKeyDown={handleToKeyDown}
            onBlur={() => setShowSuggestions(false)}
            disabled={sending}
          />
          {suggestions.length > 0 && (
            <ul className="contact-suggestions">
              {suggestions.map((contact, idx) => (
                <li
                  key={contact.address}
                  className={`contact-suggestion ${idx === highlightedSuggestion ? "active" : ""}`}
                  // mousedown 先于 input 的 blur 触发，阻止默认行为才能让点击落到 li 上
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => pickSuggestion(contact)}
                >
                  <span className="contact-suggestion-name">{contact.name || contact.address}</span>
                  {contact.name && (
                    <span className="contact-suggestion-address">{contact.address}</span>
                  )}
                </li>
              ))}
            </ul>
          )}
        </div>
        <input placeholder={t("compose.ccPlaceholder")} value={cc} onChange={(e) => setCc(e.target.value)} disabled={sending} />
        <input placeholder={t("compose.subjectPlaceholder")} value={subject} onChange={(e) => setSubject(e.target.value)} disabled={sending} />
        <div className="compose-body-wrapper">
          <div className="compose-body-toolbar">
            <button
              className={`mode-btn ${!htmlMode ? "active" : ""}`}
              onClick={() => setHtmlMode(false)}
              type="button"
            >
              {t("compose.plainText")}
            </button>
            <button
              className={`mode-btn ${htmlMode ? "active" : ""}`}
              onClick={() => setHtmlMode(true)}
              type="button"
            >
              {t("compose.richText")}
            </button>
          </div>
          {htmlMode ? (
            <div
              className="compose-html-editor"
              contentEditable
              suppressContentEditableWarning
              onInput={(e) => setBodyHtml(e.currentTarget.innerHTML)}
              dangerouslySetInnerHTML={{ __html: bodyHtml }}
            />
          ) : (
            <textarea placeholder={t("compose.bodyPlaceholder")} value={body} onChange={(e) => setBody(e.target.value)} rows={12} disabled={sending} />
          )}
        </div>
      </div>
      {error && <p className="compose-error">{error}</p>}
      {attachments.length > 0 && (
        <div className="compose-attachments">
          {attachments.map((att, idx) => (
            <span key={idx} className="compose-attachment-badge">
              <LuPaperclip size={12} /> {att.filename}
              <button className="remove-att-btn" onClick={() => setAttachments((prev) => prev.filter((_, i) => i !== idx))}><LuX size={11} /></button>
            </span>
          ))}
        </div>
      )}
      <div className="compose-actions">
        <button className="send-btn" onClick={handleSend} disabled={sending || !to}>
          {sending ? t("app.loading") : t("compose.send")}
        </button>
        <button className="draft-btn" onClick={handleSaveDraft}>{t("compose.saveDraft")}</button>
        <button className="attach-btn" onClick={() => fileInputRef.current?.click()} title={t("compose.addAttachment")}><LuPaperclip size={15} /></button>
        <button className="discard-btn" onClick={onClose}>{t("compose.discard")}</button>
        <input
          ref={fileInputRef}
          type="file"
          multiple
          style={{ display: "none" }}
          onChange={async (e) => {
            const files = e.target.files;
            if (!files) return;
            await readBrowserFiles(files);
            e.target.value = "";
          }}
        />
      </div>
    </div>
  );
}