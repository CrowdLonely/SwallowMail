/**
 * 打印邮件：把邮件组装成一份独立 HTML 文档，交给隐藏 iframe 打印。
 *
 * 直接调 `window.print()` 会把整个应用界面（侧边栏、列表、工具栏）一起打印出去，
 * 所以这里另建一个 0 尺寸 iframe，只把邮件内容写进去，打印完再移除。
 */

export interface PrintMailLabels {
  subject: string;
  from: string;
  to: string;
  cc: string;
  date: string;
  noSubject: string;
}

export interface PrintMailInput {
  subject: string;
  from: string;
  to: string;
  cc: string;
  date: string;
  bodyHtml: string | null;
  bodyText: string | null;
  labels: PrintMailLabels;
}

export function escapeHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

/**
 * 生成打印文档。
 *
 * `bodyHtml` 是后端 ammonia 清洗过的正文，可以直接嵌入；
 * `bodyText` 必须先转义再放进 `<pre>`，否则正文里的 `<div>` 会被当成标签。
 */
export function buildPrintHtml(input: PrintMailInput): string {
  const { labels } = input;
  const subject = input.subject.trim() || labels.noSubject;
  const metaRows = [
    `${escapeHtml(labels.from)}: ${escapeHtml(input.from)}`,
    `${escapeHtml(labels.to)}: ${escapeHtml(input.to)}`,
  ];
  if (input.cc.trim()) {
    metaRows.push(`${escapeHtml(labels.cc)}: ${escapeHtml(input.cc)}`);
  }
  if (input.date.trim()) {
    metaRows.push(`${escapeHtml(labels.date)}: ${escapeHtml(input.date)}`);
  }

  const body = input.bodyHtml
    ? input.bodyHtml
    : `<pre>${escapeHtml(input.bodyText || "")}</pre>`;

  return `<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8" />
<title>${escapeHtml(subject)}</title>
<style>
  @page { margin: 16mm; }
  body { margin: 0; font-family: "Segoe UI", "Microsoft YaHei", Arial, sans-serif; font-size: 13px; color: #222; line-height: 1.6; }
  .print-header { border-bottom: 1px solid #ddd; padding-bottom: 10px; margin-bottom: 16px; }
  .print-subject { font-size: 18px; font-weight: 600; margin: 0 0 8px; word-break: break-word; }
  .print-meta { font-size: 12px; color: #555; }
  .print-meta div { margin-bottom: 2px; word-break: break-word; }
  .print-body pre { white-space: pre-wrap; word-break: break-word; font-family: inherit; margin: 0; }
  .print-body img { max-width: 100%; }
</style>
</head>
<body>
<div class="print-header">
  <h1 class="print-subject">${escapeHtml(subject)}</h1>
  <div class="print-meta">${metaRows.map((row) => `<div>${row}</div>`).join("")}</div>
</div>
<div class="print-body">${body}</div>
</body>
</html>`;
}

/**
 * 打印一封邮件。
 *
 * 打印对话框是异步的，所以用 `afterprint` 回收 iframe，并加一个超时兜底：
 * 用户取消打印时 `afterprint` 不一定触发，没有兜底 iframe 会一直留在 DOM 里。
 */
export function printMail(input: PrintMailInput): void {
  const frame = document.createElement("iframe");
  frame.setAttribute("aria-hidden", "true");
  frame.style.cssText = "position:fixed;right:0;bottom:0;width:0;height:0;border:0;";
  document.body.appendChild(frame);

  let cleaned = false;
  const cleanup = () => {
    if (cleaned) return;
    cleaned = true;
    frame.remove();
  };

  frame.onload = () => {
    const win = frame.contentWindow;
    if (!win) {
      cleanup();
      return;
    }
    win.addEventListener("afterprint", cleanup);
    window.setTimeout(cleanup, 60000);
    win.focus();
    win.print();
  };
  frame.srcdoc = buildPrintHtml(input);
}