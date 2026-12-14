import { describe, expect, it } from "vitest";
import {
  countEventsOnDay,
  eventTimeRange,
  groupEventsByDay,
  localDateKey,
} from "./calendar";
import type { CalendarEvent } from "../stores/mailStore";

/**
 * 日历展示层只做「UTC → 本地」的换算，错一步就会把事件排到别的日期下：
 * 分组按本地日期、时间显示按本地时分、全天事件不显示时分。
 */

/** 造一个最小事件，只填被测逻辑用到的字段。 */
function makeEvent(overrides: Partial<CalendarEvent> = {}): CalendarEvent {
  return {
    id: "e1",
    title: "会议",
    description: "",
    location: "",
    start_at: "2026-12-20T02:00:00.000Z",
    end_at: "2026-12-20T03:00:00.000Z",
    all_day: false,
    uid: "e1@swallowmail",
    rrule: "",
    reminder_minutes: null,
    source: "local",
    created_at: "2026-12-01T00:00:00.000Z",
    updated_at: "2026-12-01T00:00:00.000Z",
    ...overrides,
  };
}

describe("localDateKey", () => {
  it("按本机时区取日期，而不是直接截 UTC 串", () => {
    const key = localDateKey("2026-12-20T02:00:00.000Z");
    const date = new Date("2026-12-20T02:00:00.000Z");
    const pad = (value: number) => String(value).padStart(2, "0");
    expect(key).toBe(
      `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`
    );
  });

  it("非法时间串原样返回，不抛错", () => {
    expect(localDateKey("not-a-date")).toBe("not-a-date");
  });
});

describe("groupEventsByDay", () => {
  it("同一天的事件归到一组，并保持原有顺序", () => {
    const events = [
      makeEvent({ id: "a", start_at: "2026-12-20T02:00:00.000Z" }),
      makeEvent({ id: "b", start_at: "2026-12-20T06:00:00.000Z" }),
      makeEvent({ id: "c", start_at: "2026-12-21T02:00:00.000Z" }),
    ];
    const groups = groupEventsByDay(events);
    const keys = groups.map((group) => group.key);
    // 分组顺序由首次出现的日期决定，不重排
    expect(keys.length).toBeGreaterThanOrEqual(2);
    const first = groups[0];
    expect(first.events.map((event) => event.id)).toEqual(["a", "b"]);
  });

  it("空列表返回空分组", () => {
    expect(groupEventsByDay([])).toEqual([]);
  });
});

describe("countEventsOnDay", () => {
  it("只数指定本地日期的事件", () => {
    const day = localDateKey("2026-12-20T02:00:00.000Z");
    const events = [
      makeEvent({ id: "a", start_at: "2026-12-20T02:00:00.000Z" }),
      makeEvent({ id: "b", start_at: "2026-12-21T02:00:00.000Z" }),
    ];
    expect(countEventsOnDay(events, day)).toBe(1);
  });
});

describe("eventTimeRange", () => {
  it("定时事件按本地时分给出起止", () => {
    const event = makeEvent();
    const text = eventTimeRange(event, "全天");
    const pad = (value: number) => String(value).padStart(2, "0");
    const start = new Date(event.start_at);
    const end = new Date(event.end_at);
    expect(text).toBe(
      `${pad(start.getHours())}:${pad(start.getMinutes())} - ` +
        `${pad(end.getHours())}:${pad(end.getMinutes())}`
    );
  });

  it("全天事件只显示全天标签，不带时分", () => {
    expect(eventTimeRange(makeEvent({ all_day: true }), "全天")).toBe("全天");
  });

  it("非法时间串返回空串", () => {
    expect(
      eventTimeRange(makeEvent({ start_at: "bad", end_at: "bad" }), "全天")
    ).toBe("");
  });
});