/**
 * 应用锁的 PIN 形态校验（纯函数）。
 *
 * 真正的哈希与比对在后端（`src-tauri/src/mail/app_lock.rs`）：前端只负责
 * 「用户输入的东西能不能拿去校验」，不做任何持久化，避免明文 PIN 进 localStorage。
 */

/** 与后端 `PIN_MIN_LEN` / `PIN_MAX_LEN` 保持一致，改一处必须同步另一处。 */
export const PIN_MIN_LENGTH = 4;
export const PIN_MAX_LENGTH = 8;

/** PIN 不合法时的原因，UI 据此挑对应文案。 */
export type PinIssue = "empty" | "tooShort" | "tooLong" | "notNumeric";

/**
 * 清理输入：只留数字并截断到上限。
 *
 * 输入框本身会限制，但粘贴、输入法回填都可能带进空格或连字符，
 * 统一在入口收敛，后续所有判断都基于清理后的值。
 */
export function sanitizePin(input: string): string {
  return input.replace(/[^0-9]/g, "").slice(0, PIN_MAX_LENGTH);
}

/** 判断 PIN 是否可用；返回 null 表示通过。 */
export function checkPin(pin: string): PinIssue | null {
  if (pin.length === 0) return "empty";
  if (!/^[0-9]+$/.test(pin)) return "notNumeric";
  if (pin.length < PIN_MIN_LENGTH) return "tooShort";
  if (pin.length > PIN_MAX_LENGTH) return "tooLong";
  return null;
}