import { useState } from "react";
import { useTranslation } from "react-i18next";
import { LuPlus, LuCheck, LuTrash2, LuPencil, LuMail, LuX } from "react-icons/lu";
import { useMailStore, type MailTask } from "../../stores/mailStore";
import { toLocalInput, fromLocalInput } from "../../utils/datetime";

// 单测与日历面板都从这两个函数取值，统一在 utils 里维护一份实现，这里只做转出
export { toLocalInput, fromLocalInput };

/** 到期时间的展示口径：与邮件列表一致，走本地时区的年月日 + 时分。 */
function formatDue(iso: string, locale?: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return date.toLocaleString(locale, {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

interface TaskFormState {
  id: string | null;
  title: string;
  note: string;
  due: string;
  messageId: string | null;
  messageSubject: string;
  createdAt: string | null;
  /** 编辑时沿用原完成状态，否则保存会把已完成的任务悄悄改回未完成。 */
  completed: boolean;
}

const EMPTY_FORM: TaskFormState = {
  id: null,
  title: "",
  note: "",
  due: "",
  messageId: null,
  messageSubject: "",
  createdAt: null,
  completed: false,
};

/**
 * 待办面板：占据邮件列表栏位，与邮件阅读器并列。
 *
 * 待办是纯本地能力，不依赖账户，因此面板本身不区分账户；
 * 关联邮件只是可选的跳转入口，邮件被删除后任务仍保留主题快照继续展示。
 */
export function TaskPanel() {
  const { t, i18n } = useTranslation();
  const {
    tasks, selectedMail, saveTask, setTaskCompleted, deleteTask, openTaskMessage,
  } = useMailStore();
  const [form, setForm] = useState<TaskFormState | null>(null);
  const [linkCurrent, setLinkCurrent] = useState(false);

  const openCreate = () => {
    setLinkCurrent(false);
    setForm({ ...EMPTY_FORM });
  };

  const openEdit = (task: MailTask) => {
    setLinkCurrent(false);
    setForm({
      id: task.id,
      title: task.title,
      note: task.note,
      due: toLocalInput(task.due_at),
      messageId: task.message_id,
      messageSubject: task.message_subject,
      createdAt: task.created_at,
      completed: task.completed,
    });
  };

  const submit = async () => {
    if (!form) return;
    const title = form.title.trim();
    if (!title) return;
    // 勾了「关联当前邮件」就用当前选中邮件覆盖关联信息；
    // 不勾时沿用编辑前已有的关联，避免编辑时把关联悄悄清掉
    const linked = linkCurrent && selectedMail ? selectedMail : null;
    const task: MailTask = {
      id: form.id ?? crypto.randomUUID(),
      title,
      note: form.note.trim(),
      due_at: fromLocalInput(form.due),
      completed: form.completed,
      message_id: linked ? linked.id : form.messageId,
      message_subject: linked ? linked.subject : form.messageSubject,
      created_at: form.createdAt ?? new Date().toISOString(),
    };
    const ok = await saveTask(task);
    if (ok) {
      setForm(null);
      setLinkCurrent(false);
    }
  };

  const pendingCount = tasks.filter((task) => !task.completed).length;

  return (
    <div className="task-panel">
      <div className="mail-list-header task-panel-header">
        <h2>
          {t("task.title")}
          {pendingCount > 0 && <span className="task-pending-count">{pendingCount}</span>}
        </h2>
        {!form && (
          <button className="task-new-btn" onClick={openCreate} title={t("task.newHint")}>
            <LuPlus size={14} />
            {t("task.new")}
          </button>
        )}
      </div>

      {form && (
        <div className="task-form">
          <input
            className="task-form-title"
            value={form.title}
            autoFocus
            placeholder={t("task.titlePlaceholder")}
            onChange={(e) => setForm({ ...form, title: e.target.value })}
            onKeyDown={(e) => {
              if (e.key === "Enter") void submit();
              if (e.key === "Escape") setForm(null);
            }}
          />
          <textarea
            className="task-form-note"
            value={form.note}
            placeholder={t("task.notePlaceholder")}
            rows={2}
            onChange={(e) => setForm({ ...form, note: e.target.value })}
          />
          <label className="task-form-due">
            {t("task.dueAt")}
            <input
              type="datetime-local"
              value={form.due}
              onChange={(e) => setForm({ ...form, due: e.target.value })}
            />
            {form.due && (
              <button className="task-icon-btn" onClick={() => setForm({ ...form, due: "" })}>
                <LuX size={12} />
              </button>
            )}
          </label>
          {selectedMail && (
            <label className="task-form-link">
              <input
                type="checkbox"
                checked={linkCurrent}
                onChange={(e) => setLinkCurrent(e.target.checked)}
              />
              {t("task.linkCurrent", { subject: selectedMail.subject })}
            </label>
          )}
          {!linkCurrent && form.messageId && (
            <div className="task-form-link-existing">
              <LuMail size={12} />
              {form.messageSubject || form.messageId}
              <button
                className="task-icon-btn"
                onClick={() =>
                  setForm({ ...form, messageId: null, messageSubject: "" })
                }
                title={t("task.unlink")}
              >
                <LuX size={12} />
              </button>
            </div>
          )}
          <div className="task-form-actions">
            <button className="task-btn-primary" onClick={() => void submit()} disabled={!form.title.trim()}>
              {t("task.save")}
            </button>
            <button className="task-btn" onClick={() => setForm(null)}>
              {t("task.cancel")}
            </button>
          </div>
        </div>
      )}

      <div className="task-list">
        {tasks.length === 0 && !form && (
          <div className="task-empty">{t("task.empty")}</div>
        )}
        {tasks.map((task) => (
          <div key={task.id} className={`task-item ${task.completed ? "completed" : ""}`}>
            <button
              className="task-check"
              onClick={() => void setTaskCompleted(task.id, !task.completed)}
              title={task.completed ? t("task.markPending") : t("task.markDone")}
            >
              {task.completed && <LuCheck size={12} />}
            </button>
            <div className="task-body">
              <div className="task-title">{task.title}</div>
              {task.note && <div className="task-note">{task.note}</div>}
              <div className="task-meta">
                {task.due_at && (
                  <span className="task-due">{formatDue(task.due_at, i18n.language)}</span>
                )}
                {task.message_id && (
                  <button
                    className="task-mail-link"
                    onClick={() => void openTaskMessage(task.message_id!)}
                    title={t("task.openMessageHint")}
                  >
                    <LuMail size={11} />
                    {task.message_subject || t("task.linkedMessage")}
                  </button>
                )}
              </div>
            </div>
            <div className="task-actions">
              <button className="task-icon-btn" onClick={() => openEdit(task)} title={t("task.edit")}>
                <LuPencil size={12} />
              </button>
              <button className="task-icon-btn" onClick={() => void deleteTask(task.id)} title={t("task.delete")}>
                <LuTrash2 size={12} />
              </button>
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}