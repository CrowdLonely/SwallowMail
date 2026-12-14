import { describe, expect, it } from "vitest";
import { formatWidgetTime, senderLabel } from "./widget";
import type { MailAddress } from "../stores/mailStore";

describe("formatWidgetTime", () => {
  const now = new Date("2026-01-05T20:00:00");

  it("今天的邮件只显示时分", () => {
    const value = formatWidgetTime("2026-01-05T09:30:00", "zh-CN", now);
    expect(value).toContain("09:30");
  });

  it("不是今天的邮件显示月日", () => {
    const value = formatWidgetTime("2026-01-02T09:30:00", "zh-CN", now);
    expect(value).not.toContain("09:30");
    expect(value).toMatch(/1/);
  });

  it("空值与非法日期都返回空串", () => {
    expect(formatWidgetTime(null, "zh-CN", now)).toBe("");
    expect(formatWidgetTime("not-a-date", "zh-CN", now)).toBe("");
  });
});

describe("senderLabel", () => {
  it("优先用名字", () => {
    const from: MailAddress[] = [{ name: "张三", address: "z@example.com" }];
    expect(senderLabel(from)).toBe("张三");
  });

  it("没有名字或名字全空白时回落地址", () => {
    expect(senderLabel([{ name: null, address: "z@example.com" }])).toBe("z@example.com");
    expect(senderLabel([{ name: "   ", address: "z@example.com" }])).toBe("z@example.com");
  });

  it("空数组返回空串", () => {
    expect(senderLabel([])).toBe("");
  });
});