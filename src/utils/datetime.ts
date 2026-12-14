/**
 * `datetime-local` 输入框与本机时间/UTC 之间的互转。
 *
 * 输入框给的是「本地墙钟时间、无时区」的字符串，后端存的是 UTC ISO 串；
 * 直接用 `toISOString()` 互转会按 UTC 平移时区，因此两边都要手工按本地时区拼装。
 */

/** UTC ISO 串 → `datetime-local` 的本地输入串；空值与非法值返回空串。 */
export function toLocalInput(iso: string | null): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  const pad = (value: number) => String(value).padStart(2, "0");
  return (
    `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}` +
    `T${pad(date.getHours())}:${pad(date.getMinutes())}`
  );
}

/** `datetime-local` 本地输入串 → UTC ISO 串；空值与非法值返回 `null`。 */
export function fromLocalInput(value: string): string | null {
  if (!value) return null;
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return null;
  return date.toISOString();
}