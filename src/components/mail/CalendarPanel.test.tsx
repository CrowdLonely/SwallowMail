import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, cleanup, fireEvent } from "@testing-library/react";
import { CalendarPanel } from "./CalendarPanel";
import type { CalendarEvent } from "../../stores/mailStore";

const mocks = vi.hoisted(() => ({
  calendarEvents: [] as CalendarEvent[],
  saveCalendarEvent: vi.fn(),
  deleteCalendarEvent: vi.fn(),
  importCalendarIcs: vi.fn(),
  exportCalendarIcs: vi.fn(),
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key, i18n: { language: "zh-CN" } }),
}));
vi.mock("../../stores/mailStore", () => ({
  useMailStore: () => mocks,
}));

function event(overrides: Partial<CalendarEvent> = {}): CalendarEvent {
  return {
    id: "evt-1",
    title: "周会",
    description: "同步进度",
    location: "3F 会议室",
    start_at: "2026-12-20T10:00:00.000Z",
    end_at: "2026-12-20T11:00:00.000Z",
    all_day: false,
    uid: "evt-1@swallowmail",
    rrule: "",
    reminder_minutes: 15,
    source: "local",
    created_at: "2026-12-01T00:00:00.000Z",
    updated_at: "2026-12-01T00:00:00.000Z",
    ...overrides,
  };
}

/** 把「本地墙钟时间」构造回 UTC 串，用来核对提交给后端的值。 */
function localIso(local: string): string {
  return new Date(local).toISOString();
}

beforeEach(() => {
  vi.clearAllMocks();
  mocks.calendarEvents = [];
  mocks.saveCalendarEvent.mockResolvedValue(true);
  mocks.deleteCalendarEvent.mockResolvedValue(undefined);
  mocks.importCalendarIcs.mockResolvedValue(null);
  mocks.exportCalendarIcs.mockResolvedValue(null);
});

afterEach(() => {
  cleanup();
});

describe("日历面板展示", () => {
  it("没有事件时显示空态", () => {
    render(<CalendarPanel />);
    expect(screen.getByText("calendar.empty")).toBeTruthy();
  });

  it("同一天的事件归入同一分组，今天的分组标题显示「今天」", () => {
    const today = new Date();
    today.setHours(9, 0, 0, 0);
    const todayLater = new Date();
    todayLater.setHours(15, 0, 0, 0);
    mocks.calendarEvents = [
      event({ id: "a", title: "早会", start_at: today.toISOString() }),
      event({ id: "b", title: "复盘", start_at: todayLater.toISOString() }),
    ];
    render(<CalendarPanel />);

    expect(screen.getByText("calendar.today")).toBeTruthy();
    expect(screen.getByText("早会")).toBeTruthy();
    expect(screen.getByText("复盘")).toBeTruthy();
  });

  it("全天事件的时间列显示「全天」文案", () => {
    mocks.calendarEvents = [event({ all_day: true })];
    render(<CalendarPanel />);
    expect(screen.getByText("calendar.allDayLabel")).toBeTruthy();
  });
});

describe("新建与编辑事件", () => {
  it("定时事件提交本地时间对应的 UTC 串，UID 由 id 派生", async () => {
    render(<CalendarPanel />);
    fireEvent.click(screen.getByTitle("calendar.newHint"));

    fireEvent.change(screen.getByPlaceholderText("calendar.titlePlaceholder"), {
      target: { value: "客户拜访" },
    });
    const [startInput, endInput] = screen.getAllByDisplayValue(/T/) as HTMLInputElement[];
    fireEvent.change(startInput, { target: { value: "2026-12-20T18:30" } });
    fireEvent.change(endInput, { target: { value: "2026-12-20T19:30" } });
    fireEvent.click(screen.getByText("calendar.save"));

    await waitFor(() => expect(mocks.saveCalendarEvent).toHaveBeenCalledTimes(1));
    const payload = mocks.saveCalendarEvent.mock.calls[0][0] as CalendarEvent;
    expect(payload.title).toBe("客户拜访");
    expect(payload.start_at).toBe(localIso("2026-12-20T18:30"));
    expect(payload.end_at).toBe(localIso("2026-12-20T19:30"));
    expect(payload.all_day).toBe(false);
    expect(payload.uid).toBe(`${payload.id}@swallowmail`);
    expect(payload.source).toBe("local");
  });

  it("全天事件取当天本地零点到 23:59，标记 all_day", async () => {
    render(<CalendarPanel />);
    fireEvent.click(screen.getByTitle("calendar.newHint"));

    fireEvent.change(screen.getByPlaceholderText("calendar.titlePlaceholder"), {
      target: { value: "年会" },
    });
    fireEvent.click(screen.getByRole("checkbox"));
    const dayInput = screen.getByDisplayValue(/^\d{4}-\d{2}-\d{2}$/);
    fireEvent.change(dayInput, { target: { value: "2026-12-21" } });
    fireEvent.click(screen.getByText("calendar.save"));

    await waitFor(() => expect(mocks.saveCalendarEvent).toHaveBeenCalledTimes(1));
    const payload = mocks.saveCalendarEvent.mock.calls[0][0] as CalendarEvent;
    expect(payload.all_day).toBe(true);
    expect(payload.start_at).toBe(localIso("2026-12-21T00:00:00"));
    expect(payload.end_at).toBe(localIso("2026-12-21T23:59:00"));
  });

  it("结束早于开始时按「开始 + 1 小时」兜底而不是拒绝保存", async () => {
    render(<CalendarPanel />);
    fireEvent.click(screen.getByTitle("calendar.newHint"));

    fireEvent.change(screen.getByPlaceholderText("calendar.titlePlaceholder"), {
      target: { value: "倒挂时间" },
    });
    const [startInput, endInput] = screen.getAllByDisplayValue(/T/) as HTMLInputElement[];
    fireEvent.change(startInput, { target: { value: "2026-12-20T18:30" } });
    fireEvent.change(endInput, { target: { value: "2026-12-20T09:00" } });
    fireEvent.click(screen.getByText("calendar.save"));

    await waitFor(() => expect(mocks.saveCalendarEvent).toHaveBeenCalledTimes(1));
    const payload = mocks.saveCalendarEvent.mock.calls[0][0] as CalendarEvent;
    expect(new Date(payload.end_at).getTime() - new Date(payload.start_at).getTime()).toBe(
      60 * 60 * 1000
    );
  });

  it("编辑已有事件时保留 id、uid 与创建时间", async () => {
    const existing = event();
    mocks.calendarEvents = [existing];
    render(<CalendarPanel />);

    fireEvent.click(screen.getByTitle("calendar.edit"));
    fireEvent.change(screen.getByDisplayValue("周会"), { target: { value: "周会（改）" } });
    fireEvent.click(screen.getByText("calendar.save"));

    await waitFor(() => expect(mocks.saveCalendarEvent).toHaveBeenCalledTimes(1));
    const payload = mocks.saveCalendarEvent.mock.calls[0][0] as CalendarEvent;
    expect(payload.id).toBe(existing.id);
    expect(payload.uid).toBe(existing.uid);
    expect(payload.created_at).toBe(existing.created_at);
    expect(payload.title).toBe("周会（改）");
  });

  it("标题为空时保存按钮不可用", () => {
    render(<CalendarPanel />);
    fireEvent.click(screen.getByTitle("calendar.newHint"));
    const save = screen.getByText("calendar.save") as HTMLButtonElement;
    expect(save.disabled).toBe(true);
  });
});

describe("删除与导入导出", () => {
  it("删除按钮按事件 id 调用删除", () => {
    mocks.calendarEvents = [event({ id: "evt-9" })];
    render(<CalendarPanel />);
    fireEvent.click(screen.getByTitle("calendar.delete"));
    expect(mocks.deleteCalendarEvent).toHaveBeenCalledWith("evt-9");
  });

  it("导入与导出按钮分别调用对应方法", () => {
    render(<CalendarPanel />);
    fireEvent.click(screen.getByTitle("calendar.importHint"));
    expect(mocks.importCalendarIcs).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByTitle("calendar.exportHint"));
    expect(mocks.exportCalendarIcs).toHaveBeenCalledTimes(1);
  });
});