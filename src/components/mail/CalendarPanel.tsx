import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  LuPlus, LuTrash2, LuPencil, LuUpload, LuDownload, LuBell, LuMapPin,
} from "react-icons/lu";
import { useMailStore, type CalendarEvent } from "../../stores/mailStore";
import { toLocalInput, fromLocalInput } from "../../utils/datetime";
import { eventTimeRange, formatDayLabel, groupEventsByDay, localDateKey } from "../../utils/calendar";

/** 提醒可选项（分钟）。1440 = 提前一天，够覆盖常见日程。 */
const REMINDER_OPTIONS = [5, 10, 15, 30, 60, 1440];

interface EventFormState {
  id: string | null;
  title: string;
  description: string;
  location: string;
  /** `datetime-local` 的「本地时间 + 无时区」字符串，与待办同一套互转口径。 */
  start: string;
  end: string;
  allDay: boolean;
  /** 空串表示不提醒，其余为分钟数的字符串形式。 */
  reminder: string;
  uid: string;
  rrule: string;
  source: string;
  createdAt: string | null;
}

/**
 * 新建事件的默认时间：下一个整点，持续一小时。
 * 直接取「现在」会让用户每建一条都要手动改分钟数。
 */
function emptyForm(): EventFormState {
  const start = new Date();
  start.setMinutes(0, 0, 0);
  start.setHours(start.getHours() + 1);
  const end = new Date(start.getTime() + 60 * 60 * 1000);
  return {
    id: null,
    title: "",
    description: "",
    location: "",
    start: toLocalInput(start.toISOString()),
    end: toLocalInput(end.toISOString()),
    allDay: false,
    reminder: "",
    uid: "",
    rrule: "",
    source: "local",
    createdAt: null,
  };
}

/**
 * 日历面板：占据邮件列表栏位，与待办面板同一形态。
 *
 * 只做本地日程与 `.ics` 导入导出，不做 CalDAV 同步；
 * 提醒由后端后台线程弹出系统通知，应用内以 Toast 呈现并提供「稍后提醒」。
 */
export function CalendarPanel() {
  const { t, i18n } = useTranslation();
  const {
    calendarEvents, saveCalendarEvent, deleteCalendarEvent,
    importCalendarIcs, exportCalendarIcs,
  } = useMailStore();
  const [form, setForm] = useState<EventFormState | null>(null);

  const todayKey = localDateKey(new Date().toISOString());
  const tomorrowKey = useMemo(() => {
    const date = new Date();
    date.setDate(date.getDate() + 1);
    return localDateKey(date.toISOString());
  }, []);

  const groups = useMemo(() => groupEventsByDay(calendarEvents), [calendarEvents]);
  const now = Date.now();

  const openEdit = (event: CalendarEvent) => {
    setForm({
      id: event.id,
      title: event.title,
      description: event.description,
      location: event.location,
      start: toLocalInput(event.start_at),
      end: toLocalInput(event.end_at),
      allDay: event.all_day,
      reminder: event.reminder_minutes === null ? "" : String(event.reminder_minutes),
      uid: event.uid,
      rrule: event.rrule,
      source: event.source,
      createdAt: event.created_at,
    });
  };

  const submit = async () => {
    if (!form) return;
    const title = form.title.trim();
    if (!title) return;

    // 全天事件只关心日期：起点取当天 00:00，终点取当天 23:59，
    // 这样列表里按天分组时不会因为时分不同而跑到别的日期下
    let startIso: string | null;
    let endIso: string | null;
    if (form.allDay) {
      const day = form.start.slice(0, 10);
      const start = new Date(`${day}T00:00:00`);
      const end = new Date(`${day}T23:59:00`);
      startIso = Number.isNaN(start.getTime()) ? null : start.toISOString();
      endIso = Number.isNaN(end.getTime()) ? null : end.toISOString();
    } else {
      startIso = fromLocalInput(form.start);
      endIso = fromLocalInput(form.end);
    }
    if (!startIso || !endIso) return;
    // 结束早于开始时按「开始 + 1 小时」兜底，比直接拒绝保存更符合使用习惯
    if (new Date(endIso) < new Date(startIso)) {
      endIso = new Date(new Date(startIso).getTime() + 60 * 60 * 1000).toISOString();
    }

    const id = form.id ?? crypto.randomUUID();
    const event: CalendarEvent = {
      id,
      title,
      description: form.description.trim(),
      location: form.location.trim(),
      start_at: startIso,
      end_at: endIso,
      all_day: form.allDay,
      // 本地新建事件的 UID 由 id 派生，与后端导入时的兜底规则一致，
      // 这样「本地新建后导出、再导入回来」能按 UID 正确去重
      uid: form.uid || `${id}@swallowmail`,
      rrule: form.rrule,
      reminder_minutes: form.reminder === "" ? null : Number(form.reminder),
      source: form.source || "local",
      created_at: form.createdAt ?? new Date().toISOString(),
      updated_at: new Date().toISOString(),
    };
    const ok = await saveCalendarEvent(event);
    if (ok) setForm(null);
  };

  return (
    <div className="calendar-panel">
      <div className="mail-list-header calendar-panel-header">
        <h2>{t("calendar.title")}</h2>
        {!form && (
          <div className="calendar-header-actions">
            <button
              className="calendar-icon-btn"
              onClick={() => void importCalendarIcs()}
              title={t("calendar.importHint")}
            >
              <LuUpload size={14} />
            </button>
            <button
              className="calendar-icon-btn"
              onClick={() => void exportCalendarIcs()}
              title={t("calendar.exportHint")}
            >
              <LuDownload size={14} />
            </button>
            <button
              className="task-new-btn"
              onClick={() => setForm(emptyForm())}
              title={t("calendar.newHint")}
            >
              <LuPlus size={14} />
              {t("calendar.new")}
            </button>
          </div>
        )}
      </div>

      {form && (
        <div className="calendar-form">
          <input
            className="task-form-title"
            value={form.title}
            autoFocus
            placeholder={t("calendar.titlePlaceholder")}
            onChange={(e) => setForm({ ...form, title: e.target.value })}
            onKeyDown={(e) => {
              if (e.key === "Enter") void submit();
              if (e.key === "Escape") setForm(null);
            }}
          />
          <input
            className="task-form-title"
            value={form.location}
            placeholder={t("calendar.locationPlaceholder")}
            onChange={(e) => setForm({ ...form, location: e.target.value })}
          />
          <div className="calendar-form-row">
            <label className="task-form-due">
              {t("calendar.startAt")}
              <input
                type={form.allDay ? "date" : "datetime-local"}
                value={form.allDay ? form.start.slice(0, 10) : form.start}
                onChange={(e) =>
                  setForm({
                    ...form,
                    start: form.allDay ? `${e.target.value}T00:00` : e.target.value,
                  })
                }
              />
            </label>
            {!form.allDay && (
              <label className="task-form-due">
                {t("calendar.endAt")}
                <input
                  type="datetime-local"
                  value={form.end}
                  onChange={(e) => setForm({ ...form, end: e.target.value })}
                />
              </label>
            )}
          </div>
          <label className="task-form-link">
            <input
              type="checkbox"
              checked={form.allDay}
              onChange={(e) => setForm({ ...form, allDay: e.target.checked })}
            />
            {t("calendar.allDay")}
          </label>
          <label className="task-form-due">
            {t("calendar.reminder")}
            <select
              value={form.reminder}
              onChange={(e) => setForm({ ...form, reminder: e.target.value })}
            >
              <option value="">{t("calendar.noReminder")}</option>
              {REMINDER_OPTIONS.map((minutes) => (
                <option key={minutes} value={String(minutes)}>
                  {t("calendar.reminderMinutes", { minutes })}
                </option>
              ))}
            </select>
          </label>
          <textarea
            className="task-form-note"
            value={form.description}
            placeholder={t("calendar.descriptionPlaceholder")}
            rows={2}
            onChange={(e) => setForm({ ...form, description: e.target.value })}
          />
          <div className="task-form-actions">
            <button
              className="task-btn-primary"
              onClick={() => void submit()}
              disabled={!form.title.trim()}
            >
              {t("calendar.save")}
            </button>
            <button className="task-btn" onClick={() => setForm(null)}>
              {t("calendar.cancel")}
            </button>
          </div>
        </div>
      )}

      <div className="calendar-list">
        {calendarEvents.length === 0 && !form && (
          <div className="task-empty">{t("calendar.empty")}</div>
        )}
        {groups.map((group) => (
          <div key={group.key} className="calendar-day-group">
            <div className={`calendar-day-header ${group.key === todayKey ? "today" : ""}`}>
              {group.key === todayKey
                ? t("calendar.today")
                : group.key === tomorrowKey
                  ? t("calendar.tomorrow")
                  : formatDayLabel(group.key, i18n.language)}
            </div>
            {group.events.map((event) => {
              const past = new Date(event.end_at).getTime() < now;
              return (
                <div key={event.id} className={`calendar-item ${past ? "past" : ""}`}>
                  <div className="calendar-time">
                    {eventTimeRange(event, t("calendar.allDayLabel"))}
                  </div>
                  <div className="task-body">
                    <div className="task-title">{event.title}</div>
                    {event.location && (
                      <div className="calendar-location">
                        <LuMapPin size={11} />
                        {event.location}
                      </div>
                    )}
                    {event.description && (
                      <div className="task-note">{event.description}</div>
                    )}
                    {event.reminder_minutes !== null && (
                      <div className="calendar-reminder">
                        <LuBell size={11} />
                        {t("calendar.reminderMinutes", { minutes: event.reminder_minutes })}
                      </div>
                    )}
                  </div>
                  <div className="task-actions">
                    <button
                      className="task-icon-btn"
                      onClick={() => openEdit(event)}
                      title={t("calendar.edit")}
                    >
                      <LuPencil size={12} />
                    </button>
                    <button
                      className="task-icon-btn"
                      onClick={() => void deleteCalendarEvent(event.id)}
                      title={t("calendar.delete")}
                    >
                      <LuTrash2 size={12} />
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        ))}
      </div>
    </div>
  );
}