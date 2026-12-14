import type { MailAddress } from "../stores/mailStore";

/**
 * 小组件里的时间显示：今天只给时分，其余给月日。
 *
 * 与邮件列表同一套口径，但小组件宽度只有 300px，放不下完整日期；
 * `now` 参数是为了让单测不依赖真实时钟。
 */
export function formatWidgetTime(
  dateStr: string | null,
  locale: string,
  now: Date = new Date()
): string {
  if (!dateStr) return "";
  const date = new Date(dateStr);
  if (Number.isNaN(date.getTime())) return "";
  if (date.toDateString() === now.toDateString()) {
    return date.toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit" });
  }
  return date.toLocaleDateString(locale, { month: "short", day: "numeric" });
}

/**
 * 发件人显示名：有名字用名字，没有就用地址。
 *
 * 名字可能是全空白的（部分客户端会发 `=?UTF-8?B?` 解出空串），
 * 直接 trim 判断，避免小组件里出现一片空白。
 */
export function senderLabel(from: MailAddress[]): string {
  const first = from[0];
  if (!first) return "";
  const name = first.name?.trim();
  return name ? name : first.address;
}