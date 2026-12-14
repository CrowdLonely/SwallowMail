import { useState, useRef, useEffect, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { LuX, LuPaperclip, LuMinus, LuMaximize2, LuMinimize2, LuTrash2, LuClock } from "react-icons/lu";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import {
  useMailStore,
  MailAccount,
  MailAddress,
  ComposeAttachment,
  Contact,
  MailTemplate,
  ScheduledMail,
  formatScheduledTime,
} from "../../stores/mailStore";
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

/** 纯文本转 HTML：先转义再换行变 <br>，用于把纯文本模板放进富文本编辑器。 */
export function plainTextToHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/\r\n|\r|\n/g, "<br>");
}

/**
 * 富文本转纯文本：用 DOM 解析而不是正则剥标签，
 * 块级元素结尾补换行，保证段落之间不会挤成一行。
 */
export function htmlToPlainText(html: string): string {
  const doc = new DOMParser().parseFromString(html, "text/html");
  const body = doc.body;
  body.querySelectorAll("br").forEach((br) => br.replaceWith("\n"));
  body.querySelectorAll("p, div").forEach((block) => block.append("\n"));
  return (body.textContent ?? "").replace(/\n{3,}/g, "\n\n").trim();
}

/**
 * 解析本次发件的 From 地址。
 *
 * 只有用户选中的地址确实属于当前账户的别名列表才采用，否则回落账户主地址。
 * 用「按当前账户重算」而不是「切换账户时清状态」：账户下拉切换后旧选择自动失效，
 * 不会出现把 A 账户的别名带进 B 账户报文的串账问题。
 */
export function resolveFromAddress(
  account: Pick<MailAccount, "email_address" | "aliases"> | undefined,
  selected: string | null
): string {
  if (!account) return "";
  if (selected && (account.aliases ?? []).includes(selected)) return selected;
  return account.email_address;
}

/**
 * `datetime-local` 输入框的值没有时区信息，按浏览器本地时区解释后转成 UTC ISO 串。
 * 解析失败返回 null，由调用方给出「时间无效」提示，不把 NaN 传给后端。
 */
export function localInputToIso(value: string): string | null {
  if (!value) return null;
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? null : date.toISOString();
}

/** 把本地时间格式化成 `datetime-local` 需要的 `YYYY-MM-DDTHH:mm`。 */
export function toDatetimeLocal(date: Date): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

/**
 * 把收件人输入框里的文本解析成地址列表。
 * 支持 `张三 <zhangsan@example.com>` 与裸地址两种写法，逗号或分号分隔。
 */
function parseAddresses(text: string): MailAddress[] {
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
}

/** 自动保存的静默窗口：最后一次编辑后等这么久再落库，避免每次按键都写一次库。 */
export const DRAFT_AUTOSAVE_DELAY_MS = 3000;

/** 参与草稿落库的字段，与 `save_draft` 命令的参数一一对应。 */
export interface DraftFields {
  subject: string;
  to: string;
  cc: string;
  bcc: string;
  body: string;
  bodyHtml: string;
  htmlMode: boolean;
}

/**
 * 判定当前内容是否值得落成草稿。
 *
 * 空窗口不落库，否则草稿箱会被「打开写信又关掉」产生的空记录塞满。
 * 附件不参与判定：`save_draft` 不存附件，只有附件的窗口落库后仍是空草稿。
 */
export function hasDraftContent(fields: DraftFields): boolean {
  const body = fields.htmlMode ? fields.bodyHtml : fields.body;
  return [fields.subject, fields.to, fields.cc, fields.bcc, body].some(
    (value) => value.trim().length > 0
  );
}

/**
 * 内容指纹，只覆盖真正落库的字段。
 *
 * 纯文本模式下 `bodyHtml` 不落库，改它不该触发保存；富文本模式下 `body` 仍会作为
 * 纯文本兜底落库，所以两种模式都带上 `body`。
 */
export function draftFingerprint(fields: DraftFields): string {
  return JSON.stringify([
    fields.subject,
    fields.to,
    fields.cc,
    fields.bcc,
    fields.body,
    fields.htmlMode ? fields.bodyHtml : "",
  ]);
}

export interface DraftAutoSaver {
  /** 记录当前内容并重置计时；内容为空或与上次已落库内容一致时不安排保存。 */
  schedule(fields: DraftFields): void;
  /** 立即落库待保存的编辑，用于窗口关闭前兜底；没有待保存内容时直接返回。返回是否真的写了库。 */
  flush(fields: DraftFields): Promise<boolean>;
  /** 放弃待执行的保存，用于发送、定时发送与丢弃。 */
  cancel(): void;
  /** 标记内容已由手动保存落库，避免随后的自动保存重复写一次。 */
  markSaved(fields: DraftFields): void;
}

/**
 * 草稿自动保存调度器。
 *
 * 抽成不依赖 React 的对象，是为了能用假计时器直接验证「防抖、判空、去重」三条规则，
 * 而不必渲染整个写信窗口。保存失败时不抛错也不重试，等下一次编辑再存。
 */
export function createDraftAutoSaver(
  save: (fields: DraftFields) => Promise<void>,
  delayMs = DRAFT_AUTOSAVE_DELAY_MS
): DraftAutoSaver {
  let timer: ReturnType<typeof setTimeout> | null = null;
  let lastSaved: string | null = null;

  const clearTimer = () => {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  };

  /** 真正落库一次：成功后记录指纹，失败时保留旧指纹，下次编辑仍会重新保存。 */
  const persist = (fields: DraftFields, fingerprint: string) =>
    save(fields).then(() => {
      lastSaved = fingerprint;
    });

  return {
    schedule(fields) {
      clearTimer();
      if (!hasDraftContent(fields)) return;
      const fingerprint = draftFingerprint(fields);
      if (fingerprint === lastSaved) return;
      timer = setTimeout(() => {
        timer = null;
        // 自动保存失败既不提示也不重试，等用户下次编辑再落库
        void persist(fields, fingerprint).catch(() => {});
      }, delayMs);
    },
    flush(fields) {
      // 只有计时器还挂着才算「有待保存的编辑」；已经落库的内容不必再写一遍
      const pending = timer !== null;
      clearTimer();
      if (!pending || !hasDraftContent(fields)) return Promise.resolve(false);
      const fingerprint = draftFingerprint(fields);
      if (fingerprint === lastSaved) return Promise.resolve(false);
      // 返回值供关窗路径判断「这次关窗是否真的存了新内容」，从而决定要不要同步服务器草稿
      return persist(fields, fingerprint).then(() => true);
    },
    cancel() {
      clearTimer();
    },
    markSaved(fields) {
      clearTimer();
      lastSaved = draftFingerprint(fields);
    },
  };
}

export interface AppliedTemplate {
  subject: string;
  body: string;
  bodyHtml: string;
  htmlMode: boolean;
}

/**
 * 套用模板：优先用模板保存时同一形态的正文，另一种形态做一次转换兜底。
 * 富文本模板必然切到富文本模式；纯文本模板沿用当前模式，避免用户模式被无故切换。
 * 返回 null 表示模板正文为空（主题有值但正文空时也算不可套用，否则会清空用户已写内容）。
 */
export function applyTemplate(
  template: MailTemplate,
  currentHtmlMode: boolean
): AppliedTemplate | null {
  const hasHtml = template.body_html.trim().length > 0;
  const hasText = template.body_text.trim().length > 0;
  if (!hasHtml && !hasText) return null;
  return {
    subject: template.subject,
    htmlMode: hasHtml || currentHtmlMode,
    bodyHtml: hasHtml ? template.body_html : plainTextToHtml(template.body_text),
    body: hasText ? template.body_text : htmlToPlainText(template.body_html),
  };
}

export interface ComposeInitialData {
  to: string;
  cc: string;
  /** 密送地址，草稿续写时回填；普通写信默认为空。 */
  bcc?: string;
  subject: string;
  body: string;
  bodyHtml?: string;
  /** 续写已有草稿时带上，保存时覆盖原记录而不是新建一条。 */
  draftId?: string | null;
  /** 从草稿恢复时指定发件账户；统一收件箱下没有 selectedAccountId。 */
  accountId?: string | null;
  /**
   * 草稿里记录的发件地址。续写用别名发出的草稿时必须回填，
   * 否则用户明明用别名保存过，再打开就变回主地址发出去。
   */
  fromAddress?: string | null;
}

export function ComposeWindow({
  onClose,
  initialData,
}: {
  onClose: () => void;
  initialData?: ComposeInitialData | null;
}) {
  const { t } = useTranslation();
  const {
    accounts,
    selectedAccountId,
    sendMail,
    sending,
    saveDraft,
    syncDraftToServer,
    loadContacts,
    loadTemplates,
    saveTemplate,
    deleteTemplate,
    scheduleMail,
    listScheduledMails,
    cancelScheduledMail,
    retryScheduledMail,
    showToast,
  } = useMailStore();
  const { getSignature, defaultHtmlMode } = useSettingsStore();
  const [accountId, setAccountId] = useState<string | null>(
    initialData?.accountId ?? selectedAccountId ?? null
  );
  const account =
    accounts.find((a) => a.id === accountId) ?? accounts[0];
  /** 用户选中的发送别名；实际取值每次都按当前账户重算，切换账户不会串账 */
  const [selectedFromAddress, setSelectedFromAddress] = useState<string | null>(
    initialData?.fromAddress ?? null
  );
  const senderAddress = resolveFromAddress(account, selectedFromAddress);
  const accountAliases = account?.aliases ?? [];
  const signature = account ? getSignature(account.id) : "";
  const [to, setTo] = useState(initialData?.to || "");
  const [cc, setCc] = useState(initialData?.cc || "");
  const [bcc, setBcc] = useState(initialData?.bcc || "");
  const [subject, setSubject] = useState(initialData?.subject || "");
  const [body, setBody] = useState(initialData?.body || "");
  const [bodyHtml, setBodyHtml] = useState(initialData?.bodyHtml || "");
  const [htmlMode, setHtmlMode] = useState(initialData?.bodyHtml ? true : defaultHtmlMode);
  const [error, setError] = useState<string | null>(null);
  const [attachments, setAttachments] = useState<ComposeAttachment[]>([]);
  const [draftId, setDraftId] = useState<string | null>(initialData?.draftId ?? null);
  /** 自动保存回调在防抖计时器里执行，拿不到最新 state，草稿 id 与账户一律走 ref */
  const draftIdRef = useRef<string | null>(initialData?.draftId ?? null);
  const accountRef = useRef(account);
  /** 发送与定时发送期间暂停自动保存：避免在投递过程中再写出一条草稿 */
  const autoSavePausedRef = useRef(false);
  /** 草稿是否由自动保存新建：决定「丢弃」时要不要连草稿一起删 */
  const autoCreatedDraftRef = useRef(false);
  const [templates, setTemplates] = useState<MailTemplate[]>([]);
  const [selectedTemplateId, setSelectedTemplateId] = useState("");
  /** null 表示收起「存为模板」的名称输入框，字符串表示展开后的输入内容 */
  const [templateName, setTemplateName] = useState<string | null>(null);
  /** 定时发送面板是否展开；展开时才读取待发送列表，避免每次开写信窗口都查库 */
  const [showSchedule, setShowSchedule] = useState(false);
  const [scheduleAt, setScheduleAt] = useState(() => toDatetimeLocal(new Date(Date.now() + 60 * 60 * 1000)));
  const [scheduledMails, setScheduledMails] = useState<ScheduledMail[]>([]);
  const [scheduling, setScheduling] = useState(false);
  /** 本次内容已成功安排发送：窗口里还留着同一份正文，再点「发送」就会重复投递一封 */
  const [scheduledOk, setScheduledOk] = useState(false);
  /** 是否请求已读回执：只在本次发送时加请求头，不随草稿保存 */
  const [requestReceipt, setRequestReceipt] = useState(false);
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

  // 账户可能被删除或切换，自动保存回调从 ref 读最新值，避免防抖回调闭包里拿到旧账户。
  useEffect(() => {
    accountRef.current = account;
  }, [account]);

  // 发件地址同理走 ref：防抖回调在计时器里执行，读不到最新的选择状态
  const senderAddressRef = useRef(senderAddress);
  useEffect(() => {
    senderAddressRef.current = senderAddress;
  }, [senderAddress]);

  const autoSaver = useMemo(
    () =>
      createDraftAutoSaver(async (fields) => {
        const acc = accountRef.current;
        if (!acc) return;
        const sender = JSON.stringify([
          { name: acc.display_name || null, address: senderAddressRef.current || acc.email_address },
        ]);
        const id = await saveDraft(
          acc.id,
          fields.subject,
          sender,
          JSON.stringify(parseAddresses(fields.to)),
          JSON.stringify(parseAddresses(fields.bcc)),
          fields.body,
          fields.htmlMode ? fields.bodyHtml : null,
          draftIdRef.current,
          true
        );
        // 首次自动保存会新建草稿，后续保存与发送必须沿用同一个 id，否则会越存越多条
        if (draftIdRef.current === null) autoCreatedDraftRef.current = true;
        draftIdRef.current = id;
        setDraftId(id);
      }),
    [saveDraft]
  );

  // 打开窗口不算一次编辑：把初始内容登记为「已落库」，用户没动过的回复/转发窗口不会凭空生成草稿。
  useEffect(() => {
    autoSaver.markSaved({ subject, to, cc, bcc, body, bodyHtml, htmlMode });
  }, [autoSaver]);

  // 每次编辑重排计时；空窗口、已定时发送、正在发送三种情况都不排自动保存。
  useEffect(() => {
    if (!account || scheduledOk || autoSavePausedRef.current) {
      autoSaver.cancel();
      return;
    }
    autoSaver.schedule({ subject, to, cc, bcc, body, bodyHtml, htmlMode });
  }, [autoSaver, account, scheduledOk, subject, to, cc, bcc, body, bodyHtml, htmlMode]);

  // 窗口关闭时放弃未执行的保存：此刻内容要么已发送、要么已手动存草稿、要么用户选择丢弃。
  useEffect(() => () => autoSaver.cancel(), [autoSaver]);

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

  // 模板与账户无关，窗口打开时取一次即可；取失败只意味着少了快捷入口。
  useEffect(() => {
    let cancelled = false;
    void loadTemplates().then((list) => {
      if (!cancelled) setTemplates(list);
    });
    return () => {
      cancelled = true;
    };
  }, [loadTemplates]);

  const handleApplyTemplate = (templateId: string) => {
    setSelectedTemplateId(templateId);
    const template = templates.find((item) => item.id === templateId);
    if (!template) return;
    const applied = applyTemplate(template, htmlMode);
    if (!applied) {
      showToast(t("toast.templateEmpty"), "error");
      return;
    }
    setSubject(applied.subject);
    setBody(applied.body);
    setBodyHtml(applied.bodyHtml);
    setHtmlMode(applied.htmlMode);
  };

  const handleSaveTemplate = async () => {
    const name = (templateName ?? "").trim();
    if (name.length === 0) {
      setError(t("compose.templateNameRequired"));
      return;
    }
    setError(null);
    const saved = await saveTemplate({
      id: crypto.randomUUID(),
      name,
      subject,
      // 只存当前模式下的正文，另一种形态在套用时转换，避免存两份可能不一致的内容
      body_text: htmlMode ? "" : body,
      body_html: htmlMode ? bodyHtml : "",
    });
    if (!saved) return;
    setTemplateName(null);
    setSelectedTemplateId("");
    setTemplates(await loadTemplates());
    showToast(t("toast.templateSaved"), "success");
  };

  const handleDeleteTemplate = async () => {
    if (selectedTemplateId.length === 0) return;
    await deleteTemplate(selectedTemplateId);
    setSelectedTemplateId("");
    setTemplates(await loadTemplates());
  };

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

  /**
   * 签名拼接只做一次：立即发送与定时发送必须产出完全一致的正文，
   * 两处各写一份迟早会漏改其中一处。
   */
  const buildBodies = () => {
    const finalBody = signature ? `${body}\n\n-- \n${signature}` : body;
    const finalHtml = htmlMode
      ? (signature ? `${bodyHtml}<br><br><div style="color:#666;border-top:1px solid #ccc;padding-top:4px">${signature.replace(/\n/g, "<br>")}</div>` : bodyHtml)
      : null;
    return { finalBody, finalHtml };
  };

  const handleSend = async () => {
    setError(null);
    if (scheduledOk) {
      setError(t("compose.scheduleAlreadyQueued"));
      return;
    }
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
    const bccAddrs = parseAddresses(bcc);
    const fromAddr: MailAddress = {
      name: account.display_name || null,
      address: senderAddress,
    };

    // 投递期间暂停自动保存：此刻再落一条草稿就成了已发内容的残留副本
    autoSavePausedRef.current = true;
    try {
      const { finalBody, finalHtml } = buildBodies();
      await sendMail(account, fromAddr, toAddrs, ccAddrs, bccAddrs, subject, finalBody, finalHtml, attachments, draftIdRef.current, requestReceipt);
      onClose();
    } catch (e) {
      autoSavePausedRef.current = false;
      setError(String(e));
    }
  };

  /** 登记定时发送任务。成功后留在窗口里展示待发送列表，方便用户立刻核对时间。 */
  const handleSchedule = async () => {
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
    const iso = localInputToIso(scheduleAt);
    if (!iso) {
      setError(t("compose.scheduleInvalidTime"));
      return;
    }
    // 前端先拦一次过期时间：后端也会校验，但等一轮 IPC 再报错体验差
    if (new Date(iso).getTime() <= Date.now()) {
      setError(t("compose.schedulePastTime"));
      return;
    }

    const ccAddrs = parseAddresses(cc);
    const bccAddrs = parseAddresses(bcc);
    const fromAddr: MailAddress = {
      name: account.display_name || null,
      address: senderAddress,
    };

    // 定时发送成功后内容已转存待发送表，这段时间同样不该再写草稿
    autoSavePausedRef.current = true;
    setScheduling(true);
    try {
      const { finalBody, finalHtml } = buildBodies();
      await scheduleMail(account.id, fromAddr, toAddrs, ccAddrs, bccAddrs, subject, finalBody, finalHtml, attachments, iso);
      // 内容已经完整存进待发送表，原草稿再留着就是重复内容
      if (draftId) {
        void useMailStore.getState().deleteDraft(draftId).catch(() => {});
        setDraftId(null);
        draftIdRef.current = null;
      }
      setScheduledOk(true);
      setScheduledMails(await listScheduledMails());
    } catch (e) {
      autoSavePausedRef.current = false;
      setError(String(e));
    } finally {
      setScheduling(false);
    }
  };

  const handleCancelScheduled = async (id: string) => {
    if (await cancelScheduledMail(id)) {
      setScheduledMails(await listScheduledMails());
    }
  };

  const handleRetryScheduled = async (id: string) => {
    if (await retryScheduledMail(id)) {
      setScheduledMails(await listScheduledMails());
    }
  };

  // 面板展开时才读取待发送列表，并订阅后台发送完成事件：
  // 定时任务由后端线程发出，不刷新列表会让用户一直看到已经发出去的任务。
  useEffect(() => {
    if (!showSchedule) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const refresh = () => {
      void listScheduledMails().then((items) => {
        if (!disposed) setScheduledMails(items);
      });
    };
    refresh();
    listen("scheduled-mail-updated", refresh)
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [showSchedule, listScheduledMails]);

  const handleSaveDraft = async () => {
    setError(null);
    if (!account) {
      setError(t("compose.noAccount"));
      return;
    }

    const sender = JSON.stringify([{ name: account.display_name || null, address: senderAddress }]);
    const recipients = JSON.stringify(parseAddresses(to));
    const bccRecipients = JSON.stringify(parseAddresses(bcc));

    try {
      const htmlContent = htmlMode ? bodyHtml : null;
      const id = await saveDraft(account.id, subject, sender, recipients, bccRecipients, body, htmlContent, draftIdRef.current);
      setDraftId(id);
      draftIdRef.current = id;
      // 内容刚落库，同步指纹，避免 3 秒计时器到点后再写一遍
      autoSaver.markSaved({ subject, to, cc, bcc, body, bodyHtml, htmlMode });
      // 手动保存才推服务器草稿箱；不等待它完成，网络慢不该卡住关窗
      void syncDraftToServer(id);
      onClose();
    } catch (e) {
      setError(String(e));
    }
  };

  /**
   * 关闭窗口：先把 3 秒防抖窗口里还没落库的编辑立即存一次。
   * 否则用户打完最后一句就点 ×，这段内容会凭空丢失。
   * 这次兜底落库等同于一次手动保存，落库成功才推服务器草稿箱；
   * 没有待保存内容时不再重复 APPEND，避免每次关窗都白跑一趟网络。
   */
  const handleClose = () => {
    void autoSaver
      .flush({ subject, to, cc, bcc, body, bodyHtml, htmlMode })
      .then((saved) => {
        if (saved && draftIdRef.current) void syncDraftToServer(draftIdRef.current);
      })
      .catch(() => {});
    onClose();
  };

  /**
   * 丢弃这封邮件：自动保存新建过的草稿一并删掉，否则草稿箱会留下用户明确放弃的内容。
   * 打开时就有 draftId 的既有草稿保持原行为，只关闭窗口不动它。
   */
  const handleDiscard = () => {
    autoSaver.cancel();
    if (autoCreatedDraftRef.current && draftIdRef.current) {
      void useMailStore.getState().deleteDraft(draftIdRef.current).catch(() => {});
    }
    onClose();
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
          <button onClick={handleClose} title={t("compose.close")}><LuX size={15} /></button>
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
        {accountAliases.length > 0 && (
          <select
            className="compose-account-select"
            title={t("compose.fromAddress")}
            value={senderAddress}
            onChange={(e) => setSelectedFromAddress(e.target.value)}
            disabled={sending}
          >
            <option value={account?.email_address ?? ""}>{account?.email_address}</option>
            {accountAliases.map((alias) => (
              <option key={alias} value={alias}>
                {alias}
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
        <input placeholder={t("compose.bccPlaceholder")} value={bcc} onChange={(e) => setBcc(e.target.value)} disabled={sending} />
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
            <div className="compose-template-tools">
              <select
                className="compose-template-select"
                value={selectedTemplateId}
                onChange={(e) => handleApplyTemplate(e.target.value)}
                disabled={sending || templates.length === 0}
                title={t("compose.templatePick")}
              >
                <option value="">
                  {templates.length === 0
                    ? t("compose.templateEmptyHint")
                    : t("compose.templatePick")}
                </option>
                {templates.map((tpl) => (
                  <option key={tpl.id} value={tpl.id}>
                    {tpl.name}
                  </option>
                ))}
              </select>
              {selectedTemplateId.length > 0 && (
                <button
                  className="mode-btn"
                  onClick={() => void handleDeleteTemplate()}
                  type="button"
                  title={t("compose.templateDelete")}
                >
                  <LuTrash2 size={13} />
                </button>
              )}
              {templateName === null ? (
                <button
                  className="mode-btn"
                  onClick={() => {
                    setError(null);
                    setTemplateName("");
                  }}
                  type="button"
                >
                  {t("compose.templateSave")}
                </button>
              ) : (
                <>
                  <input
                    className="compose-template-name"
                    placeholder={t("compose.templateNamePlaceholder")}
                    value={templateName}
                    onChange={(e) => setTemplateName(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") {
                        e.preventDefault();
                        void handleSaveTemplate();
                      } else if (e.key === "Escape") {
                        setTemplateName(null);
                      }
                    }}
                    autoFocus
                    disabled={sending}
                  />
                  <button
                    className="mode-btn"
                    onClick={() => void handleSaveTemplate()}
                    type="button"
                    disabled={sending}
                  >
                    {t("compose.templateSaveConfirm")}
                  </button>
                  <button className="mode-btn" onClick={() => setTemplateName(null)} type="button">
                    {t("compose.templateCancel")}
                  </button>
                </>
              )}
            </div>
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
      {showSchedule && (
        <div className="compose-schedule-panel">
          <div className="compose-schedule-row">
            <label className="compose-schedule-label">{t("compose.scheduleAt")}</label>
            <input
              type="datetime-local"
              className="compose-schedule-input"
              value={scheduleAt}
              min={toDatetimeLocal(new Date())}
              onChange={(e) => setScheduleAt(e.target.value)}
              disabled={scheduling || sending || scheduledOk}
            />
            <button
              className="mode-btn"
              type="button"
              onClick={() => void handleSchedule()}
              disabled={scheduling || sending || !to || scheduledOk}
            >
              {scheduling ? t("app.loading") : t("compose.scheduleConfirm")}
            </button>
            <button className="mode-btn" type="button" onClick={() => setShowSchedule(false)}>
              {t("compose.scheduleClose")}
            </button>
          </div>
          <p className="compose-schedule-hint">{t("compose.scheduleHint")}</p>
          {scheduledOk && <p className="compose-schedule-hint">{t("compose.scheduleQueuedHint")}</p>}
          {scheduledMails.length > 0 && (
            <ul className="compose-schedule-list">
              {scheduledMails.map((item) => (
                <li key={item.id} className={item.status === "failed" ? "failed" : ""}>
                  <span className="schedule-time">{formatScheduledTime(item.scheduled_at)}</span>
                  <span className="schedule-subject">{item.subject || t("mail.noSubject")}</span>
                  <span className="schedule-status">
                    {item.status === "failed"
                      ? t("compose.scheduleFailed", { error: item.last_error })
                      : t("compose.schedulePending")}
                  </span>
                  {item.status === "failed" && (
                    <button className="mode-btn" type="button" onClick={() => void handleRetryScheduled(item.id)}>
                      {t("compose.scheduleRetry")}
                    </button>
                  )}
                  <button
                    className="mode-btn"
                    type="button"
                    title={t("compose.scheduleCancel")}
                    onClick={() => void handleCancelScheduled(item.id)}
                  >
                    <LuX size={11} />
                  </button>
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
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
        <button className="send-btn" onClick={handleSend} disabled={sending || !to || scheduledOk}>
          {sending ? t("app.loading") : t("compose.send")}
        </button>
        <button className="draft-btn" onClick={handleSaveDraft} disabled={scheduledOk}>{t("compose.saveDraft")}</button>
        <button className="attach-btn" onClick={() => fileInputRef.current?.click()} title={t("compose.addAttachment")}><LuPaperclip size={15} /></button>
        <button
          className={`attach-btn ${showSchedule ? "active" : ""}`}
          onClick={() => setShowSchedule((open) => !open)}
          title={t("compose.scheduleSend")}
        >
          <LuClock size={15} />
        </button>
        <button className="discard-btn" onClick={handleDiscard}>{t("compose.discard")}</button>
        <label className="receipt-toggle" title={t("compose.requestReceiptHint")}>
          <input
            type="checkbox"
            checked={requestReceipt}
            onChange={(e) => setRequestReceipt(e.target.checked)}
          />
          {t("compose.requestReceipt")}
        </label>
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