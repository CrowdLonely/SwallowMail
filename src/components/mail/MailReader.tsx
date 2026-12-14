import { useEffect, useState, useRef } from "react";
import { useTranslation } from "react-i18next";
import {
  LuReply, LuReplyAll, LuForward, LuTrash2, LuMailOpen, LuMail,
  LuStar, LuFolderInput, LuPrinter, LuPaperclip, LuSearch, LuDownload, LuMailX, LuCalendar,
  LuSparkles, LuLanguages, LuX,
} from "react-icons/lu";
import { openUrl } from "@tauri-apps/plugin-opener";
import { useMailStore, MailMessage, Attachment, CalendarInvite, CalendarReply } from "../../stores/mailStore";
import { useSettingsStore } from "../../stores/settingsStore";
import {
  remoteImageDecision,
  remoteImageSenderKey,
  resolveRemoteImagePolicy,
  shouldStripRemoteImages,
} from "../../utils/remoteImages";
import { ComposeInitialData } from "../compose/ComposeWindow";
import { printMail } from "../../utils/printMail";
import { parseUnsubscribe, planUnsubscribeAction } from "../../utils/unsubscribe";

/**
 * 订阅根节点 `.dark` 类的变化，用来判断当前是否深色模式。
 *
 * 主题既可能来自设置（light/dark），也可能是「跟随系统」，最终都由 App 统一折算成
 * 根节点上的 `.dark` 类，所以读类名比再算一遍主题逻辑更可靠。
 */
function useIsDarkMode(): boolean {
  const [isDark, setIsDark] = useState(() =>
    document.documentElement.classList.contains("dark")
  );
  useEffect(() => {
    const root = document.documentElement;
    const observer = new MutationObserver(() => {
      setIsDark(root.classList.contains("dark"));
    });
    observer.observe(root, { attributes: true, attributeFilter: ["class"] });
    return () => observer.disconnect();
  }, []);
  return isDark;
}

/**
 * 把清洗后的 HTML 片段包成完整文档再交给 iframe。
 *
 * 深色模式不再用整篇 invert(1)：那会把白底压成纯黑、黑字提成纯白，对比度太高很刺眼。
 * 改用半量反色 invert(0.88)，输出区间是 [0.12, 0.88]——白底落在 #1f1f1f，正好等于深灰
 * 主题的背景色；黑字落在 #e0e0e0，接近界面正文色，观感与全局色调一致。
 * 图片需要精确抵消：父级映射为 y = 0.88 - 0.76c，用 invert(1) + contrast(1.316) 能还原
 * 回 c，否则照片会变成负片或被冲淡。
 */
export function buildMailSrcDoc(html: string, isDark: boolean): string {
  const darkRules = isDark
    ? `
      html { filter: invert(0.88) hue-rotate(180deg); background: #ffffff; }
      img, video, canvas, svg, iframe, [style*="background-image"] {
        filter: invert(1) hue-rotate(180deg) contrast(1.316);
      }
      /* 透明底的深色 logo 补偿后仍是深色，会糊在深灰底上；垫白底让它的背景一起被反色。
         不透明照片的像素会被自身覆盖，不受影响 */
      img { background-color: #ffffff; }
    `
    : "";
  return `<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<base target="_blank">
<style>
  /* 始终按浅色渲染邮件，深色由外层 invert 统一生成。
     若这里跟随深色声明 color-scheme: dark，带深色适配的邮件会切到自己的深色配色，
     再被 invert 翻成浅色块——这正是「正文出现浅色背景」的成因 */
  :root { color-scheme: light; }
  html, body {
    margin: 0;
    padding: 0;
    /* 深色模式靠反色得到深灰背景，所以底色固定写白；浅色模式本来就是白 */
    background: #ffffff;
    color: #1a1a1a;
    font-family: "Microsoft YaHei", "Segoe UI", system-ui, -apple-system, sans-serif;
    font-size: 14px;
    line-height: 1.6;
    word-break: break-word;
    /* 不让 iframe 内部出滚动条，高度由外层按内容测量后撑开 */
    overflow: hidden;
  }
  /* 左右留白由外层 .mail-reader-body 统一提供，避免两层 padding 叠加 */
  body { padding: 0; }
  a { color: #2563eb; }
  ${darkRules}
</style>
</head>
<body>${html}</body>
</html>`;
}

/**
 * 正文 iframe：按内容真实高度自适应，滚动交给外层容器。
 *
 * 这样做的好处是阅读器和邮件列表共用同一套滚动条样式（iframe 内部滚动条是浏览器
 * 默认样式，改不动）；同时在这里统一接管链接点击，邮件里的链接要用系统浏览器打开。
 */
function MailHtmlFrame({ html, isDark, title }: { html: string; isDark: boolean; title: string }) {
  const frameRef = useRef<HTMLIFrameElement>(null);

  useEffect(() => {
    const frame = frameRef.current;
    if (!frame) return;
    let observer: ResizeObserver | null = null;

    const syncHeight = () => {
      const doc = frame.contentDocument;
      if (!doc) return;
      const height = Math.max(
        doc.documentElement?.scrollHeight ?? 0,
        doc.body?.scrollHeight ?? 0
      );
      // 高度没变化就跳过，否则「改高度 → 触发观察 → 再改高度」会自激
      if (height <= 0 || Math.abs(height - frame.clientHeight) < 1) return;
      frame.style.height = `${height}px`;
    };

    const onClick = (e: MouseEvent) => {
      const target = e.target as HTMLElement;
      const anchor = target.closest("a") as HTMLAnchorElement | null;
      if (anchor?.href) {
        e.preventDefault();
        e.stopPropagation();
        openUrl(anchor.href).catch(() => { window.open(anchor.href, "_blank"); });
      }
    };

    const bind = () => {
      const doc = frame.contentDocument;
      if (!doc) return;
      doc.removeEventListener("click", onClick, true);
      doc.addEventListener("click", onClick, true);
      observer?.disconnect();
      // 观察 body 而不是 html：html 高度就是 iframe 高度，会造成自激循环
      observer = new ResizeObserver(syncHeight);
      observer.observe(doc.body);
      syncHeight();
    };

    frame.addEventListener("load", bind);
    bind();
    return () => {
      frame.removeEventListener("load", bind);
      observer?.disconnect();
      frame.contentDocument?.removeEventListener("click", onClick, true);
    };
  }, [html, isDark]);

  return (
    <iframe
      ref={frameRef}
      srcDoc={buildMailSrcDoc(html, isDark)}
      className="mail-html-frame"
      sandbox="allow-same-origin"
      title={title}
    />
  );
}

/**
 * 屏蔽正文里的远程图片，返回处理后的 HTML 与被拦截的数量。
 *
 * 邮件里的外链图片是最常见的「已读回执」手段：只要加载，发件人就知道你何时、在哪看过。
 * `cid:` 内嵌图片跟着邮件本体走，不会泄露任何请求，所以保留；http(s) 与协议相对路径一律拦掉。
 * 被拦的图片保留原始地址到 `data-blocked-src`，用户点「显示图片」时直接渲染原文即可。
 */
export function stripRemoteImages(html: string): { html: string; blocked: number } {
  if (!html.trim()) return { html, blocked: 0 };
  const doc = new DOMParser().parseFromString(html, "text/html");
  let blocked = 0;
  for (const img of Array.from(doc.querySelectorAll("img"))) {
    const src = (img.getAttribute("src") ?? "").trim();
    // 没有地址、或是内嵌 cid 图片，都不产生网络请求
    if (!src || /^cid:/i.test(src)) continue;
    // 相对路径会以邮件正文的 base 解析，同样指向远端
    const isRemote = /^(https?:)?\/\//i.test(src) || /^[a-z]+:/i.test(src);
    if (!isRemote) continue;
    img.setAttribute("data-blocked-src", src);
    img.removeAttribute("src");
    img.removeAttribute("srcset");
    // 隐藏占位，避免浏览器渲染出破图图标，让正文排版错位
    img.setAttribute("style", `${img.getAttribute("style") ?? ""};display:none`);
    blocked += 1;
  }
  return { html: doc.body.innerHTML, blocked };
}

/**
 * 把邀请的起止时间格式成一行展示文本。
 *
 * 全天事件只显示日期：iCalendar 对全天事件用纯日期值，后端按本地零点落库，
 * 所以取本地日期即可，补时分反而会让用户以为会议从零点开始。
 * 结束按「最后一天」口径：ICS 的 DTEND 是排他上界（次日零点），
 * 不回退一天会把一天会议显示成跨两天。
 */
function formatInviteRange(invite: CalendarInvite, locale: string, allDayLabel: string): string {
  const start = new Date(invite.start_at);
  const end = new Date(invite.end_at);
  if (Number.isNaN(start.getTime()) || Number.isNaN(end.getTime())) return "";
  if (invite.all_day) {
    const lastDay = new Date(end.getTime() - 24 * 60 * 60 * 1000);
    const startText = start.toLocaleDateString(locale);
    if (lastDay <= start) return `${startText} ${allDayLabel}`;
    return `${startText} - ${lastDay.toLocaleDateString(locale)}`;
  }
  return `${start.toLocaleString(locale)} - ${end.toLocaleString(locale)}`;
}

export function MailReader({ onCompose }: { onCompose: (data?: ComposeInitialData | null) => void }) {
  const { t, i18n } = useTranslation();
  const {
    selectedMail, selectedAccountId, accounts, folders,
    fetchBody, loading, toggleRead, toggleFlagged, deleteMessage,
    threadMessages, threadLoading, loadThread, clearThread, saveAttachment, openAttachment,
    moveMessage, remoteImageSenders, setRemoteImageSender, clearRemoteImageSender,
    sendOneClickUnsubscribe, sendCalendarRsvp, aiSummarize, aiTranslate,
  } = useMailStore();
  const remoteImagesPolicy = useSettingsStore((s) => s.remoteImagesPolicy);
  const [showMoveMenu, setShowMoveMenu] = useState(false);
  const [showImages, setShowImages] = useState(false);
  const [rsvpPending, setRsvpPending] = useState<CalendarReply | null>(null);
  // AI 结果文本；`null` 表示还没有结果，标题由 `aiKind` 决定
  const [aiPanel, setAiPanel] = useState<string | null>(null);
  const [aiPending, setAiPending] = useState(false);
  const [aiError, setAiError] = useState<string | null>(null);
  // 最近一次 AI 动作的类型：面板标题、失败提示都据此显示「摘要」还是「译文」
  const [aiKind, setAiKind] = useState<"summary" | "translate">("summary");
  // 翻译目标默认取界面语言的「另一种」：中文界面默认译成英文，反之译成中文
  const [translateTarget, setTranslateTarget] = useState<"zh" | "en">(() =>
    (i18n.language || "zh").toLowerCase().startsWith("zh") ? "en" : "zh"
  );
  const isDark = useIsDarkMode();
  const prevSelectedIdRef = useRef<string | null>(null);
  // 当前展示的邮件 id；异步 AI 请求返回时用它判断结果是否已过期
  const currentMailIdRef = useRef<string | null>(null);

  // 统一收件箱里 selectedAccountId 为 null，必须用邮件自带的 account_id 反查账户，
  // 否则正文不会加载、附件也无法保存。
  const accountOf = (mail: MailMessage | null) =>
    (mail ? accounts.find((a) => a.id === mail.account_id) : undefined) ??
    accounts.find((a) => a.id === selectedAccountId) ??
    null;

  useEffect(() => {
    if (!selectedMail) return;
    if (selectedMail.body_text || selectedMail.body_html) return;

    const account = accountOf(selectedMail);
    if (!account) return;

    fetchBody(account, selectedMail.id, selectedMail.folder, selectedMail.uid).catch(() => {});
  }, [selectedMail?.id]);

  // 打开邮件即视为已读：只在「切换到另一封邮件」时触发一次。
  // 用 id 变化判断而不是直接看 is_read，否则用户手动标记未读会被立刻又标回已读。
  useEffect(() => {
    if (!selectedMail) return;
    currentMailIdRef.current = selectedMail.id;
    const switched = prevSelectedIdRef.current !== selectedMail.id;
    prevSelectedIdRef.current = selectedMail.id;
    // 换到另一封邮件时必须重新屏蔽图片，否则「显示图片」的选择会跨邮件继承
    if (switched) setShowImages(false);
    // AI 结果属于上一封邮件，换邮件后必须清掉，否则会把旧摘要挂到新邮件上
    if (switched) {
      setAiPanel(null);
      setAiError(null);
    }
    if (switched && !selectedMail.is_read) {
      void toggleRead(selectedMail.id, true);
    }
  }, [selectedMail?.id, selectedMail?.is_read]);

  useEffect(() => {
    const account = accountOf(selectedMail);
    if (!selectedMail || !account) {
      clearThread();
      return;
    }
    loadThread(account.id, selectedMail.subject);
  }, [selectedMail?.id]);

  if (!selectedMail) return null;

  const formatAddressList = (addrs: { name: string | null; address: string }[]): string => {
    return addrs.map((a) => a.name ? `${a.name} <${a.address}>` : a.address).join(", ");
  };

  const addressToString = (addr: { name: string | null; address: string }): string => {
    return addr.name ? `${addr.name} <${addr.address}>` : addr.address;
  };

  const showLoading = loading || (!selectedMail.body_text && !selectedMail.body_html);

  const handleToggleRead = () => {
    toggleRead(selectedMail.id, !selectedMail.is_read);
  };

  const handleToggleFlag = () => {
    toggleFlagged(selectedMail.id, !selectedMail.is_flagged);
  };

  const handleDelete = () => {
    deleteMessage(selectedMail.id);
  };

  const unsubscribeTarget = parseUnsubscribe(
    selectedMail.list_unsubscribe,
    selectedMail.list_unsubscribe_post
  );
  // 头里没带 subject 时用当前语言填一个，避免发出空主题的退订邮件
  const unsubscribeAction = planUnsubscribeAction(unsubscribeTarget, t("mail.unsubscribe"));

  /**
   * 三种退订方式的分发：
   * - One-Click：后端发一次 POST，用户不用去网页
   * - 普通链接：交给系统浏览器，用户在网页上完成
   * - mailto：打开写信窗口发退订邮件，主题取头里的 subject
   */
  const handleUnsubscribe = () => {
    if (!unsubscribeAction) return;
    if (unsubscribeAction.type === "post") {
      void sendOneClickUnsubscribe(unsubscribeAction.url);
      return;
    }
    if (unsubscribeAction.type === "open") {
      openUrl(unsubscribeAction.url).catch(() => {
        window.open(unsubscribeAction.url, "_blank");
      });
      return;
    }
    onCompose({
      to: unsubscribeAction.to,
      cc: "",
      subject: unsubscribeAction.subject,
      body: "",
    });
  };

  /**
   * 回复会议邀请：只传语义值，iTIP 报文与收件人由后端决定。
   * 请求期间禁用三个按钮，避免连点发出多封重复回复。
   */
  const handleRsvp = async (reply: CalendarReply) => {
    const account = accountOf(selectedMail);
    if (!account) return;
    setRsvpPending(reply);
    try {
      await sendCalendarRsvp(account, selectedMail.id, reply);
    } finally {
      setRsvpPending(null);
    }
  };

  const handleReply = () => {
    const toStr = selectedMail.from.map(addressToString).join(", ");
    const subjectStr = selectedMail.subject.startsWith("Re:")
      ? selectedMail.subject
      : `Re: ${selectedMail.subject}`;
    const quotedBody = selectedMail.body_text || selectedMail.preview || "";
    const bodyStr = `\n\n${t("mail.originalMessage")}\n${quotedBody}`;
    const bodyHtmlStr = selectedMail.body_html
      ? `<br><br><blockquote style="border-left:2px solid #ccc;padding-left:8px;margin-left:4px;color:#666">${selectedMail.body_html}</blockquote>`
      : undefined;
    onCompose({ to: toStr, cc: "", subject: subjectStr, body: bodyStr, bodyHtml: bodyHtmlStr });
  };

  const handleReplyAll = () => {
    // 统一收件箱里 selectedAccountId 为 null，必须用邮件自带的 account_id 反查
    const account = accountOf(selectedMail);
    const myEmail = account?.email_address.toLowerCase() || "";
    const fromAddrs = selectedMail.from.map(addressToString);
    const toAddrs = selectedMail.to
      .filter((a) => a.address.toLowerCase() !== myEmail)
      .map(addressToString);
    const allTo = [...fromAddrs, ...toAddrs].join(", ");
    const ccAddrs = selectedMail.cc
      .filter((a) => a.address.toLowerCase() !== myEmail)
      .map(addressToString)
      .join(", ");
    const subjectStr = selectedMail.subject.startsWith("Re:")
      ? selectedMail.subject
      : `Re: ${selectedMail.subject}`;
    const quotedBody = selectedMail.body_text || selectedMail.preview || "";
    const bodyStr = `\n\n${t("mail.originalMessage")}\n${quotedBody}`;
    const bodyHtmlStr = selectedMail.body_html
      ? `<br><br><blockquote style="border-left:2px solid #ccc;padding-left:8px;margin-left:4px;color:#666">${selectedMail.body_html}</blockquote>`
      : undefined;
    onCompose({ to: allTo, cc: ccAddrs, subject: subjectStr, body: bodyStr, bodyHtml: bodyHtmlStr });
  };

  const handleForward = () => {
    const subjectStr = selectedMail.subject.startsWith("Fwd:")
      ? selectedMail.subject
      : `Fwd: ${selectedMail.subject}`;
    const fromStr = formatAddressList(selectedMail.from);
    const toStr = formatAddressList(selectedMail.to);
    const dateStr = selectedMail.date ? new Date(selectedMail.date).toLocaleString(i18n.language) : "";
    const quotedBody = selectedMail.body_text || selectedMail.preview || "";
    const fromLabel = `${t("mail.from")}: ${fromStr}`;
    const toLabel = `${t("mail.to")}: ${toStr}`;
    const dateLabel = `${t("mail.date")}: ${dateStr}`;
    const subjectLabel = `${t("mail.subject")}: ${selectedMail.subject}`;
    const forwardTitle = t("mail.forwardedMessage");
    const bodyStr = `\n\n${forwardTitle}\n${fromLabel}\n${toLabel}\n${dateLabel}\n${subjectLabel}\n\n${quotedBody}`;
    const fwdHeader = `<div style="color:#666;font-size:0.9em">${escapeHtml(forwardTitle)}<br>${escapeHtml(fromLabel)}<br>${escapeHtml(toLabel)}<br>${escapeHtml(dateLabel)}<br>${escapeHtml(subjectLabel)}</div>`;
    const bodyHtmlStr = selectedMail.body_html
      ? `<br><br>${fwdHeader}<br><br>${selectedMail.body_html}`
      : undefined;
    onCompose({ to: "", cc: "", subject: subjectStr, body: bodyStr, bodyHtml: bodyHtmlStr });
  };

  // 打印只取当前选中的这一封，不打印整条会话，避免一次几十页
  const handlePrint = () => {
    printMail({
      subject: selectedMail.subject,
      from: formatAddressList(selectedMail.from),
      to: formatAddressList(selectedMail.to),
      cc: formatAddressList(selectedMail.cc),
      date: selectedMail.date ? new Date(selectedMail.date).toLocaleString(i18n.language) : "",
      bodyHtml: selectedMail.body_html,
      bodyText: selectedMail.body_text || selectedMail.preview,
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

  const showThread = threadMessages.length > 1;

  /**
   * 摘要与翻译共用一个请求状态：两者都走同一条 AI 链路，同时点只会互相覆盖结果。
   * 失败信息放进面板而不是 Toast：错误文本（如 HTTP 401 的原因）通常较长，
   * 需要用户能停下来读完再决定去设置里改什么。
   */
  const runAiTask = async (kind: "summary" | "translate") => {
    if (aiPending) return;
    const targetId = selectedMail.id;
    setAiPending(true);
    setAiKind(kind);
    setAiError(null);
    setAiPanel(null);
    try {
      const text = kind === "summary"
        ? await aiSummarize(targetId)
        : await aiTranslate(targetId, translateTarget);
      // 请求期间用户可能已切到别的邮件：旧结果必须丢弃，否则会挂到新邮件上
      if (currentMailIdRef.current !== targetId) return;
      setAiPanel(text);
    } catch (e) {
      if (currentMailIdRef.current !== targetId) return;
      setAiError(String(e));
    } finally {
      setAiPending(false);
    }
  };
  // 决策链：发件人记忆 > 全局档。always 直接放行，block 拦截且不给入口，
  // banner（默认）拦截并给「显示图片」按钮。
  const senderAddress = remoteImageSenderKey(selectedMail.from);
  const senderPolicy = remoteImageSenders.find((item) => item.address === senderAddress)?.policy;
  const effectivePolicy = resolveRemoteImagePolicy(remoteImagesPolicy, senderPolicy);
  const imageDecision = remoteImageDecision(effectivePolicy);
  const stripImages = shouldStripRemoteImages(effectivePolicy, showImages);
  const guardedHtml = selectedMail.body_html && stripImages
    ? stripRemoteImages(selectedMail.body_html)
    : { html: selectedMail.body_html ?? "", blocked: 0 };

  return (
    <div className="mail-reader">
      <div className="mail-reader-toolbar">
        <button title={t("mail.reply")} onClick={handleReply}><LuReply size={14} /> {t("mail.reply")}</button>
        <button title={t("mail.replyAll")} onClick={handleReplyAll}><LuReplyAll size={14} /> {t("mail.replyAll")}</button>
        <button title={t("mail.forward")} onClick={handleForward}><LuForward size={14} /> {t("mail.forward")}</button>
        <button title={t("mail.delete")} onClick={handleDelete}><LuTrash2 size={14} /> {t("mail.delete")}</button>
        <button
          title={selectedMail.is_read ? t("mail.markUnread") : t("mail.markRead")}
          onClick={handleToggleRead}
        >
          {selectedMail.is_read ? <LuMailOpen size={14} /> : <LuMail size={14} />}
          {" "}{selectedMail.is_read ? t("mail.markUnread") : t("mail.markRead")}
        </button>
        <button
          title={selectedMail.is_flagged ? t("mail.unflag") : t("mail.flag")}
          onClick={handleToggleFlag}
        >
          <LuStar size={14} className={selectedMail.is_flagged ? "icon-star-active" : undefined} />
          {" "}{selectedMail.is_flagged ? t("mail.unflag") : t("mail.flag")}
        </button>
        <div className="move-menu-wrapper">
          <button title={t("mail.moveTo")} onClick={() => setShowMoveMenu(!showMoveMenu)}>
            <LuFolderInput size={14} /> {t("mail.moveTo")}
          </button>
          {showMoveMenu && (
            <div className="move-menu">
              {folders
                .filter((f) => f.name !== selectedMail.folder)
                .map((f) => (
                  <button
                    key={f.name}
                    className="move-menu-item"
                    onClick={() => {
                      moveMessage(selectedMail.id, f.name);
                      setShowMoveMenu(false);
                    }}
                  >
                    {f.display_name || f.name}
                  </button>
                ))}
            </div>
          )}
        </div>
        <button title={t("mail.print")} onClick={handlePrint}><LuPrinter size={14} /> {t("mail.print")}</button>
        <button
          title={t("mail.aiSummary")}
          disabled={aiPending}
          onClick={() => void runAiTask("summary")}
        >
          <LuSparkles size={14} /> {t("mail.aiSummary")}
        </button>
        <button
          title={t("mail.aiTranslate")}
          disabled={aiPending}
          onClick={() => void runAiTask("translate")}
        >
          <LuLanguages size={14} /> {t("mail.aiTranslate")}
        </button>
        <select
          className="ai-translate-target"
          title={t("mail.aiTranslateTarget")}
          value={translateTarget}
          onChange={(e) => setTranslateTarget(e.target.value as "zh" | "en")}
        >
          <option value="zh">简体中文</option>
          <option value="en">English</option>
        </select>
        {unsubscribeTarget && (
          <button title={t("mail.unsubscribeHint")} onClick={handleUnsubscribe}>
            <LuMailX size={14} /> {t("mail.unsubscribe")}
          </button>
        )}
      </div>

      {(aiPending || aiError !== null || aiPanel !== null) && (
        <div className="ai-result-panel">
          <div className="ai-result-head">
            <span className="ai-result-title">
              {aiKind === "summary" ? t("mail.aiResultSummary") : t("mail.aiResultTranslate")}
            </span>
            <button
              className="ai-result-close"
              title={t("mail.aiClose")}
              disabled={aiPending}
              onClick={() => {
                setAiPanel(null);
                setAiError(null);
              }}
            >
              <LuX size={13} />
            </button>
          </div>
          {aiPending ? (
            <div className="ai-result-body ai-result-pending">{t("mail.aiPending")}</div>
          ) : aiError !== null ? (
            <div className="ai-result-body ai-result-error">
              {t("mail.aiFailed", { error: aiError })}
            </div>
          ) : (
            <div className="ai-result-body">{aiPanel}</div>
          )}
        </div>
      )}

      {showThread && (
        <div className="mail-thread-header">
          <span className="thread-count">{t("mail.threadCount", { count: threadMessages.length })}</span>
        </div>
      )}

      <div className="mail-reader-content">
        {showThread ? (
          <div className="mail-thread">
            {threadLoading ? (
              <div className="mail-body-loading">{t("app.loading")}</div>
            ) : (
              threadMessages.map((msg) => (
                <ThreadMessage
                  key={msg.id}
                  message={msg}
                  isCurrent={msg.id === selectedMail.id}
                />
              ))
            )}
          </div>
        ) : (
          <>
            <div className="mail-reader-header">
              <h1 className="mail-subject">{selectedMail.subject || t("mail.noSubject")}</h1>
              <div className="mail-meta">
                <div className="mail-from">
                  <span className="label">{t("mail.from")}:</span>
                  <span>{formatAddressList(selectedMail.from)}</span>
                </div>
                <div className="mail-to">
                  <span className="label">{t("mail.to")}:</span>
                  <span>{formatAddressList(selectedMail.to)}</span>
                </div>
                {selectedMail.cc.length > 0 && (
                  <div className="mail-cc">
                    <span className="label">{t("mail.cc")}:</span>
                    <span>{formatAddressList(selectedMail.cc)}</span>
                  </div>
                )}
                <div className="mail-date">
                  <span className="label">{t("mail.date")}:</span>
                  <span>{selectedMail.date ? new Date(selectedMail.date).toLocaleString(i18n.language) : ""}</span>
                </div>
              </div>
            </div>

            {selectedMail.attachments.length > 0 && (
              <div className="mail-attachments">
                <span className="attachments-label"><LuPaperclip size={13} /> {t("mail.attachments")}</span>
                <div className="attachment-list">
                  {selectedMail.attachments.map((att) => (
                    <AttachmentItem
                      key={att.filename}
                      attachment={att}
                      onOpen={() => {
                        const account = accountOf(selectedMail);
                        if (account) {
                          openAttachment(account, selectedMail.folder, selectedMail.uid, att.filename)
                            .catch(() => {});
                        }
                      }}
                      onSave={() => {
                        const account = accountOf(selectedMail);
                        if (account) {
                          saveAttachment(account, selectedMail.folder, selectedMail.uid, att.filename);
                        }
                      }}
                    />
                  ))}
                </div>
              </div>
            )}

            {selectedMail.calendar_invite && (
              <div className="calendar-invite">
                <div className="calendar-invite-head">
                  <LuCalendar size={13} /> {t("mail.calendarInvite")}
                </div>
                {selectedMail.calendar_invite.summary && (
                  <div className="calendar-invite-summary">{selectedMail.calendar_invite.summary}</div>
                )}
                <div className="calendar-invite-time">
                  {formatInviteRange(selectedMail.calendar_invite, i18n.language, t("calendar.allDay"))}
                </div>
                {selectedMail.calendar_invite.location && (
                  <div className="calendar-invite-meta">
                    {t("mail.calendarLocation")}: {selectedMail.calendar_invite.location}
                  </div>
                )}
                {selectedMail.calendar_invite.organizer_email && (
                  <div className="calendar-invite-meta">
                    {t("mail.calendarOrganizer")}: {selectedMail.calendar_invite.organizer_name || selectedMail.calendar_invite.organizer_email}
                  </div>
                )}
                {!selectedMail.calendar_invite.organizer_email ? (
                  <div className="calendar-invite-state">{t("mail.calendarNoOrganizer")}</div>
                ) : selectedMail.calendar_reply ? (
                  <div className="calendar-invite-state">
                    {t("mail.calendarReplied", {
                      reply: t(`mail.calendarReply_${selectedMail.calendar_reply}`),
                    })}
                  </div>
                ) : (
                  <div className="calendar-invite-actions">
                    <button disabled={rsvpPending !== null} onClick={() => void handleRsvp("accept")}>
                      {t("mail.calendarAccept")}
                    </button>
                    <button disabled={rsvpPending !== null} onClick={() => void handleRsvp("tentative")}>
                      {t("mail.calendarTentative")}
                    </button>
                    <button disabled={rsvpPending !== null} onClick={() => void handleRsvp("decline")}>
                      {t("mail.calendarDecline")}
                    </button>
                  </div>
                )}
              </div>
            )}

            {/* 只有「拦截但给入口」这一档才显示横幅：始终拦截档按用户要求
                静默拦截，不弹提示也不给任何按钮 */}
            {imageDecision.showable && guardedHtml.blocked > 0 && (
              <div className="remote-image-banner">
                <span>{t("mail.remoteImagesBlocked", { count: guardedHtml.blocked })}</span>
                <div className="remote-image-actions">
                  <button onClick={() => setShowImages(true)}>{t("mail.showImages")}</button>
                  {senderAddress && (
                    <>
                      <button onClick={() => void setRemoteImageSender(senderAddress, "allow")}>
                        {t("mail.alwaysShowImagesFromSender")}
                      </button>
                      <button onClick={() => void setRemoteImageSender(senderAddress, "block")}>
                        {t("mail.neverShowImagesFromSender")}
                      </button>
                    </>
                  )}
                  {senderPolicy && (
                    <button onClick={() => void clearRemoteImageSender(senderAddress)}>
                      {t("mail.followGlobalImagePolicy")}
                    </button>
                  )}
                </div>
              </div>
            )}

            <div className={`mail-reader-body ${selectedMail.body_html ? "html-mode" : ""}`}>
              {showLoading ? (
                <div className="mail-body-loading">{t("app.loading")}</div>
              ) : selectedMail.body_html ? (
                <MailHtmlFrame html={guardedHtml.html} isDark={isDark} title={t("mail.content")} />
              ) : (
                <pre className="mail-text-body">{selectedMail.body_text || selectedMail.preview}</pre>
              )}
            </div>
          </>
        )}
      </div>
    </div>
  );
}

function ThreadMessage({ message, isCurrent }: { message: MailMessage; isCurrent: boolean }) {
  const { t, i18n } = useTranslation();
  const isDark = useIsDarkMode();
  const formatSender = (from: { name: string | null; address: string }[]): string => {
    if (from.length === 0) return "";
    return from[0].name || from[0].address;
  };

  return (
    <div className={`thread-message ${isCurrent ? "current" : ""}`}>
      <div className="thread-message-header">
        <span className="thread-sender">{formatSender(message.from)}</span>
        <span className="thread-date">
          {message.date ? new Date(message.date).toLocaleString(i18n.language, {
            month: "short", day: "numeric", hour: "2-digit", minute: "2-digit",
          }) : ""}
        </span>
      </div>
      <div className="thread-message-body">
        {message.body_html ? (
          <MailHtmlFrame html={message.body_html} isDark={isDark} title={t("mail.content")} />
        ) : (
          <pre className="mail-text-body">{message.body_text || message.preview}</pre>
        )}
      </div>
      {message.attachments.length > 0 && (
        <div className="thread-attachments">
          {message.attachments.map((att) => (
            <span key={att.filename} className="thread-attachment-badge">
              <LuPaperclip size={12} /> {att.filename} ({formatFileSize(att.size)})
            </span>
          ))}
        </div>
      )}
    </div>
  );
}

function AttachmentItem({
  attachment,
  onOpen,
  onSave,
}: {
  attachment: Attachment;
  onOpen: () => void;
  onSave: () => void;
}) {
  const { t } = useTranslation();
  return (
    <div className="attachment-item">
      <span className="attachment-icon"><LuPaperclip size={13} /></span>
      <span className="attachment-filename">{attachment.filename}</span>
      <span className="attachment-size">({formatFileSize(attachment.size)})</span>
      <button className="attachment-save-btn" onClick={onOpen} title={t("mail.openAttachment")}>
        <LuSearch size={13} />
      </button>
      <button className="attachment-save-btn" onClick={onSave} title={t("mail.saveAttachment")}>
        <LuDownload size={13} />
      </button>
    </div>
  );
}

function escapeHtml(value: string): string {
  return value
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GB`;
}