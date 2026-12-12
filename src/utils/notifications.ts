/**
 * 新邮件系统通知的判定策略。
 *
 * 所有会弹系统通知的地方（轮询兜底、IMAP IDLE、加载更早）都必须经过
 * `shouldNotifyNewMail`，不要在各调用点各写一份 if，否则新增一档策略时必然漏改。
 */

/** 通知范围：全部文件夹 / 仅收件箱。 */
export type NotificationScope = "all" | "inbox";

export interface NotificationPolicy {
  /** 总开关。关掉后任何账户、任何文件夹都不弹系统通知。 */
  enabled: boolean;
  /** 范围。`inbox` 只在 `special_use === "Inbox"` 的文件夹通知。 */
  scope: NotificationScope;
  /** 静音账户：命中即不弹系统通知，应用内 toast 不受影响。 */
  mutedAccountIds: string[];
}

export const DEFAULT_NOTIFICATION_POLICY: NotificationPolicy = {
  enabled: true,
  scope: "all",
  mutedAccountIds: [],
};

/**
 * 归一化持久化数据。
 *
 * 老版本没有这几项，缺项一律回落默认；scope 只接受两个合法值，其他值回落 `all`，
 * 避免下拉框 value 匹配不到 option 时显示空白。
 */
export function normalizeNotificationPolicy(
  persisted: Partial<NotificationPolicy> | undefined | null
): NotificationPolicy {
  const p = persisted ?? {};
  return {
    enabled: typeof p.enabled === "boolean" ? p.enabled : DEFAULT_NOTIFICATION_POLICY.enabled,
    scope: p.scope === "inbox" ? "inbox" : "all",
    mutedAccountIds: Array.isArray(p.mutedAccountIds)
      ? p.mutedAccountIds.filter((id) => typeof id === "string" && id.length > 0)
      : [],
  };
}

/**
 * 判定是否应弹系统通知。
 *
 * `folderSpecialUse` 取 `MailFolder.special_use`（后端序列化为 PascalCase，如 `"Inbox"`）；
 * 取不到时传 `undefined`，`inbox` 范围下按「不是收件箱」处理，宁可少弹也不误弹。
 */
export function shouldNotifyNewMail(
  policy: NotificationPolicy,
  accountId: string,
  folderSpecialUse?: string | null
): boolean {
  if (!policy.enabled) return false;
  if (policy.mutedAccountIds.includes(accountId)) return false;
  if (policy.scope === "inbox") return folderSpecialUse === "Inbox";
  return true;
}