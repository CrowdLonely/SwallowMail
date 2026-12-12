import { describe, it, expect } from "vitest";
import { filterAndSortMessages, groupMessagesByThread } from "./MailList";
import { MailMessage } from "../../stores/mailStore";

function message(overrides: Partial<MailMessage>): MailMessage {
  return {
    id: "m-1",
    account_id: "a-1",
    folder: "INBOX",
    uid: 1,
    subject: "Subject",
    from: [{ name: null, address: "sender@example.com" }],
    to: [{ name: null, address: "me@example.com" }],
    cc: [],
    bcc: [],
    date: "2026-10-20T10:00:00Z",
    is_read: true,
    is_flagged: false,
    has_attachments: false,
    preview: "",
    snoozed_until: null,
    labels: [],
    ...overrides,
  } as MailMessage;
}

const unread = message({ id: "unread", is_read: false, date: "2026-10-18T10:00:00Z" });
const flagged = message({
  id: "flagged",
  is_flagged: true,
  date: "2026-10-19T10:00:00Z",
  from: [{ name: "Zoe", address: "zoe@example.com" }],
});
const withAttachment = message({
  id: "attachment",
  has_attachments: true,
  date: "2026-10-21T10:00:00Z",
  from: [{ name: "Alice", address: "alice@example.com" }],
});

const all = [unread, flagged, withAttachment];

describe("邮件列表筛选排序", () => {
  it("按未读筛选只保留未读邮件", () => {
    const result = filterAndSortMessages(all, "unread", "date-desc");
    expect(result.map((m) => m.id)).toEqual(["unread"]);
  });

  it("按星标筛选只保留星标邮件", () => {
    const result = filterAndSortMessages(all, "flagged", "date-desc");
    expect(result.map((m) => m.id)).toEqual(["flagged"]);
  });

  it("按附件筛选只保留带附件邮件", () => {
    const result = filterAndSortMessages(all, "attachments", "date-desc");
    expect(result.map((m) => m.id)).toEqual(["attachment"]);
  });

  it("按日期升序排列，星标邮件仍然置顶", () => {
    const result = filterAndSortMessages(all, "all", "date-asc");
    expect(result.map((m) => m.id)).toEqual(["flagged", "unread", "attachment"]);
  });

  it("按发件人名称排序，无名称时用地址前缀，星标邮件仍然置顶", () => {
    const result = filterAndSortMessages(all, "all", "sender");
    expect(result.map((m) => m.id)).toEqual(["flagged", "attachment", "unread"]);
  });

  it("星标邮件置顶，其余保持原有顺序", () => {
    const result = filterAndSortMessages(all, "all", "date-desc");
    expect(result.map((m) => m.id)).toEqual(["flagged", "unread", "attachment"]);
    // 入参不能被就地重排
    expect(all.map((m) => m.id)).toEqual(["unread", "flagged", "attachment"]);
  });

  it("排序不修改入参数组", () => {
    const original = [...all];
    filterAndSortMessages(all, "all", "date-asc");
    expect(all).toEqual(original);
  });

  it("稍后提醒未到点的邮件从列表隐藏，到点的自动回来", () => {
    const now = Date.parse("2026-10-22T12:00:00Z");
    const future = message({
      id: "snoozed-future",
      snoozed_until: "2026-10-22T13:00:00Z",
    });
    const due = message({
      id: "snoozed-due",
      snoozed_until: "2026-10-22T11:00:00Z",
    });

    const result = filterAndSortMessages([future, due], "all", "date-desc", now);
    expect(result.map((m) => m.id)).toEqual(["snoozed-due"]);
  });

  it("到点边界取等号：正好等于当前时间视为已到点", () => {
    const now = Date.parse("2026-10-22T12:00:00Z");
    const boundary = message({
      id: "snoozed-boundary",
      snoozed_until: "2026-10-22T12:00:00Z",
    });
    // 同时给一封未到点的邮件，否则「去掉过滤」也能通过，用例锁不住边界
    const future = message({
      id: "snoozed-future",
      snoozed_until: "2026-10-22T12:00:01Z",
    });
    expect(
      filterAndSortMessages([boundary, future], "all", "date-desc", now).map((m) => m.id)
    ).toEqual(["snoozed-boundary"]);
  });

  it("未设置提醒的邮件不受过滤影响", () => {
    const now = Date.parse("2026-10-22T12:00:00Z");
    const result = filterAndSortMessages(all, "all", "date-desc", now);
    expect(result).toHaveLength(all.length);
  });

  it("「提醒中」筛选只列未到点的邮件，供用户取消或改期", () => {
    const now = Date.parse("2026-10-22T12:00:00Z");
    const future = message({
      id: "snoozed-future",
      snoozed_until: "2026-10-22T13:00:00Z",
    });
    const due = message({
      id: "snoozed-due",
      snoozed_until: "2026-10-22T11:00:00Z",
    });
    const plain = message({ id: "plain" });

    const result = filterAndSortMessages(
      [future, due, plain],
      "snoozed",
      "date-desc",
      now
    );
    expect(result.map((m) => m.id)).toEqual(["snoozed-future"]);
  });
});

describe("会话分组", () => {
  const base = message({ id: "m-base", subject: "项目周报" });

  it("半角与全角冒号的回复前缀都能剥离，同一会话只出一组", () => {
    const groups = groupMessagesByThread([
      base,
      message({ id: "m-re", subject: "Re: 项目周报", date: "2026-10-21T10:00:00Z" }),
      message({ id: "m-re-fullwidth", subject: "RE：项目周报", date: "2026-10-22T10:00:00Z" }),
      message({ id: "m-fwd", subject: "转发：项目周报", date: "2026-10-23T10:00:00Z" }),
    ]);

    expect(groups).toHaveLength(1);
    expect(groups[0].count).toBe(4);
    // 分组标题用归一化后的主题，不带上回复前缀
    expect(groups[0].subject).toBe("项目周报");
    expect(groups[0].latest.id).toBe("m-fwd");
  });

  it("归一化后为空的主题（只有 Re: 前缀）仍然并成一组", () => {
    const groups = groupMessagesByThread([
      message({ id: "m-empty-1", subject: "Re:" }),
      message({ id: "m-empty-2", subject: "Re: Re:", date: "2026-10-21T10:00:00Z" }),
    ]);

    expect(groups).toHaveLength(1);
    expect(groups[0].count).toBe(2);
  });

  it("不同账户的同名主题不会被并成同一个会话", () => {
    const groups = groupMessagesByThread([
      base,
      message({ id: "m-other-account", account_id: "a-2", subject: "Re: 项目周报" }),
    ]);

    expect(groups).toHaveLength(2);
    expect(groups.map((g) => g.count)).toEqual([1, 1]);
  });
});