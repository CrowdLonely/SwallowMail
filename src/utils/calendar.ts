import type { CalendarEvent } from "../stores/mailStore";

/**
 * 日历展示用的纯函数。
 *
 * 事件在后端一律以 UTC 存储，界面要按本机时区呈现：
 * 分组、时间区间、日期标题都在这里统一换算，组件里不再各算一遍。
 */

/** 本地日期键（`YYYY-MM-DD`），用于把事件按天分组。 */
export function localDateKey(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`;
}

export interface CalendarDayGroup {
  key: string;
  events: CalendarEvent[];
}

/**
 * 按本地日期把事件分组。后端已按开始时间升序返回，
 * 这里只做分组不重排，保证「同一天内的顺序」与后端一致。
 */
export function groupEventsByDay(events: CalendarEvent[]): CalendarDayGroup[] {
  const groups: CalendarDayGroup[] = [];
  const index = new Map<string, CalendarDayGroup>();
  for (const event of events) {
    const key = localDateKey(event.start_at);
    let group = index.get(key);
    if (!group) {
      group = { key, events: [] };
      index.set(key, group);
      groups.push(group);
    }
    group.events.push(event);
  }
  return groups;
}

/** 某一天的事件数，供侧边栏徽标使用。 */
export function countEventsOnDay(events: CalendarEvent[], dayKey: string): number {
  return events.filter((event) => localDateKey(event.start_at) === dayKey).length;
}

/** 事件的时间展示：全天事件只写「全天」，其余按本机时区给出起止时分。 */
export function eventTimeRange(event: CalendarEvent, allDayLabel: string): string {
  if (event.all_day) return allDayLabel;
  const pad = (value: number) => String(value).padStart(2, "0");
  const start = new Date(event.start_at);
  const end = new Date(event.end_at);
  if (Number.isNaN(start.getTime()) || Number.isNaN(end.getTime())) return "";
  const fmt = (date: Date) => `${pad(date.getHours())}:${pad(date.getMinutes())}`;
  return `${fmt(start)} - ${fmt(end)}`;
}

/** 非今天/明天的分组标题：按本地日期显示年月日与星期。 */
export function formatDayLabel(key: string, locale: string): string {
  const date = new Date(`${key}T00:00:00`);
  if (Number.isNaN(date.getTime())) return key;
  return date.toLocaleDateString(locale, {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    weekday: "short",
  });
}