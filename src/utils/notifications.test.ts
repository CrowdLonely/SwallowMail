/**
 * 通知策略纯函数单测。
 *
 * 重点锁定三件事：总开关优先级最高、静音账户按 id 精确命中、
 * 「仅收件箱」范围只认 special_use 为 "Inbox" 的文件夹（取不到时宁可少弹）。
 */

import { describe, expect, it } from "vitest";
import {
  DEFAULT_NOTIFICATION_POLICY,
  NotificationPolicy,
  normalizeNotificationPolicy,
  shouldNotifyNewMail,
} from "./notifications";

function policy(overrides: Partial<NotificationPolicy> = {}): NotificationPolicy {
  return { ...DEFAULT_NOTIFICATION_POLICY, ...overrides };
}

describe("normalizeNotificationPolicy", () => {
  it("缺项回落默认：开、全部文件夹、无静音账户", () => {
    expect(normalizeNotificationPolicy(undefined)).toEqual(DEFAULT_NOTIFICATION_POLICY);
    expect(normalizeNotificationPolicy({})).toEqual(DEFAULT_NOTIFICATION_POLICY);
  });

  it("非法 scope 回落 all，非布尔的 enabled 回落默认", () => {
    const normalized = normalizeNotificationPolicy({
      enabled: "yes" as unknown as boolean,
      scope: "sent" as unknown as "all",
    });
    expect(normalized.enabled).toBe(true);
    expect(normalized.scope).toBe("all");
  });

  it("静音列表剔除非字符串与空串，保留合法 id", () => {
    const normalized = normalizeNotificationPolicy({
      mutedAccountIds: ["acc-1", "", 42 as unknown as string, "acc-2"],
    });
    expect(normalized.mutedAccountIds).toEqual(["acc-1", "acc-2"]);
  });

  it("完整合法配置原样保留", () => {
    const normalized = normalizeNotificationPolicy({
      enabled: false,
      scope: "inbox",
      mutedAccountIds: ["acc-1"],
    });
    expect(normalized).toEqual({ enabled: false, scope: "inbox", mutedAccountIds: ["acc-1"] });
  });
});

describe("shouldNotifyNewMail", () => {
  it("默认策略下任意账户任意文件夹都通知", () => {
    expect(shouldNotifyNewMail(policy(), "acc-1", "Sent")).toBe(true);
    expect(shouldNotifyNewMail(policy(), "acc-1", undefined)).toBe(true);
  });

  it("总开关关闭后任何情况都不通知", () => {
    expect(shouldNotifyNewMail(policy({ enabled: false }), "acc-1", "Inbox")).toBe(false);
  });

  it("静音账户不通知，其他账户不受影响", () => {
    const p = policy({ mutedAccountIds: ["acc-1"] });
    expect(shouldNotifyNewMail(p, "acc-1", "Inbox")).toBe(false);
    expect(shouldNotifyNewMail(p, "acc-2", "Inbox")).toBe(true);
  });

  it("「仅收件箱」范围只对 Inbox 通知", () => {
    const p = policy({ scope: "inbox" });
    expect(shouldNotifyNewMail(p, "acc-1", "Inbox")).toBe(true);
    expect(shouldNotifyNewMail(p, "acc-1", "Sent")).toBe(false);
    // special_use 取不到时按「不是收件箱」处理，宁可少弹也不误弹
    expect(shouldNotifyNewMail(p, "acc-1", undefined)).toBe(false);
    expect(shouldNotifyNewMail(p, "acc-1", null)).toBe(false);
  });

  it("静音优先级高于范围：静音账户即使在收件箱也不通知", () => {
    const p = policy({ scope: "inbox", mutedAccountIds: ["acc-1"] });
    expect(shouldNotifyNewMail(p, "acc-1", "Inbox")).toBe(false);
  });
});