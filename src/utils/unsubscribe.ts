/**
 * `List-Unsubscribe` / `List-Unsubscribe-Post` 头的解析。
 *
 * 退订按钮显示与否是纯 UI 决策，所以在渲染层直接解析头原文，不额外向后端发命令。
 * 后端只在真正执行「一键退订」POST 时做地址校验（见 `mail/unsubscribe.rs`）。
 */

export type UnsubscribeTarget =
  /** RFC 8058：一次 POST 即完成退订，无需用户去网页确认 */
  | { kind: "one-click"; url: string }
  /** 只能打开网页，用户还需要在页面上再操作一次 */
  | { kind: "link"; url: string }
  /** 只能发退订邮件；`subject` 来自 mailto 的查询参数，缺失时由调用方兜底 */
  | { kind: "mailto"; address: string; subject: string | null };

/** 把 `<a>, <b>` 形式的头值拆成 URI 列表，忽略空项。 */
export function splitUnsubscribeUris(header: string): string[] {
  const uris: string[] = [];
  for (const match of header.matchAll(/<([^>]+)>/g)) {
    const uri = match[1].trim();
    if (uri) uris.push(uri);
  }
  // 没有尖括号的裸地址（部分发送方不规范）也认，整串当一项
  if (uris.length === 0 && header.trim()) {
    uris.push(header.trim());
  }
  return uris;
}

/** 头值里是否声明了 RFC 8058 的 One-Click 能力（大小写不敏感）。 */
export function isOneClickPost(postHeader?: string | null): boolean {
  if (!postHeader) return false;
  return postHeader.toLowerCase().includes("list-unsubscribe=one-click");
}

/**
 * 从两个头原文算出本次可用的退订方式。
 *
 * 优先级：一键退订 > 网页链接 > mailto。同一头里既有 https 又有 mailto 时
 * 选前者：网页退订能让用户看到「已退订」的结果，mailto 只能等对方处理。
 */
export function parseUnsubscribe(
  header?: string | null,
  postHeader?: string | null
): UnsubscribeTarget | null {
  if (!header) return null;
  const uris = splitUnsubscribeUris(header);
  const https = uris.find((uri) => /^https?:\/\//i.test(uri));
  const mailto = uris.find((uri) => /^mailto:/i.test(uri));

  if (https) {
    return isOneClickPost(postHeader)
      ? { kind: "one-click", url: https }
      : { kind: "link", url: https };
  }
  if (mailto) {
    const rest = mailto.slice("mailto:".length);
    const [address, query] = rest.split("?", 2);
    if (!address) return null;
    const subject = new URLSearchParams(query ?? "").get("subject");
    return { kind: "mailto", address, subject: subject || null };
  }
  return null;
}

/** 退订目标对应的实际动作：提交 POST、打开网页、或打开写信窗口。 */
export type UnsubscribeAction =
  | { type: "post"; url: string }
  | { type: "open"; url: string }
  | { type: "compose"; to: string; subject: string };

/**
 * 把退订目标映射成要执行的动作。
 *
 * 单独抽成纯函数是为了让三条分支能在组件外单测：组件里的执行部分只负责
 * 调后端、调系统浏览器或打开写信窗口，没有可断言的判断逻辑。
 */
export function planUnsubscribeAction(
  target: UnsubscribeTarget | null,
  fallbackSubject = "unsubscribe"
): UnsubscribeAction | null {
  if (!target) return null;
  if (target.kind === "one-click") return { type: "post", url: target.url };
  if (target.kind === "link") return { type: "open", url: target.url };
  return {
    type: "compose",
    to: target.address,
    subject: target.subject ?? fallbackSubject,
  };
}