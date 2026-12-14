import { useEffect } from "react";
import { useTranslation } from "react-i18next";
import { LuMail, LuRefreshCw, LuX } from "react-icons/lu";
import { useWidgetStore } from "../../stores/widgetStore";
import { formatWidgetTime, senderLabel } from "../../utils/widget";
import "../../i18n";

/** 小组件自轮询间隔。主窗口的同步节奏与它无关，这里只求「不会太旧」。 */
const WIDGET_REFRESH_MS = 60_000;

/**
 * 桌面小组件窗口的内容。
 *
 * 与主窗口共用同一份 `index.html`，由 `main.tsx` 按窗口 label 分流。
 * 数据全部来自只读命令 `get_widget_summary`，本窗口不参与同步与账户管理。
 */
export default function DesktopWidget() {
  const { t, i18n } = useTranslation();
  const summary = useWidgetStore((state) => state.summary);
  const loading = useWidgetStore((state) => state.loading);
  const error = useWidgetStore((state) => state.error);
  const actionError = useWidgetStore((state) => state.actionError);
  const loadSummary = useWidgetStore((state) => state.loadSummary);
  const openMail = useWidgetStore((state) => state.openMail);
  const hideWidget = useWidgetStore((state) => state.hideWidget);

  useEffect(() => {
    void loadSummary();
    const timer = setInterval(() => {
      void loadSummary();
    }, WIDGET_REFRESH_MS);
    return () => clearInterval(timer);
  }, [loadSummary]);

  return (
    <div className="widget-shell">
      <header className="widget-header" data-tauri-drag-region>
        <span className="widget-title" data-tauri-drag-region>
          {t("widget.title")}
        </span>
        {summary.unread_total > 0 && (
          <span className="widget-count">{summary.unread_total}</span>
        )}
        <button
          type="button"
          className="widget-action"
          onClick={() => void loadSummary()}
          title={t("widget.refresh")}
          disabled={loading}
        >
          <LuRefreshCw size={13} />
        </button>
        <button
          type="button"
          className="widget-action"
          onClick={() => void hideWidget()}
          title={t("widget.close")}
        >
          <LuX size={13} />
        </button>
      </header>

      <main className="widget-body">
        {error && <p className="widget-error">{t("widget.loadFailed")}</p>}
        {actionError && <p className="widget-error">{t("widget.openFailed")}</p>}
        {summary.messages.length === 0 ? (
          <p className="widget-empty">
            <LuMail size={22} />
            <span>{t("widget.empty")}</span>
          </p>
        ) : (
          <ul className="widget-list">
            {summary.messages.map((message) => (
              <li key={message.id}>
                <button
                  type="button"
                  className="widget-item"
                  onClick={() => void openMail(message.id)}
                >
                  <span className="widget-item-top">
                    <span className="widget-item-from">{senderLabel(message.from)}</span>
                    <span className="widget-item-time">
                      {formatWidgetTime(message.date, i18n.language)}
                    </span>
                  </span>
                  <span className="widget-item-subject">
                    {message.subject.trim() || t("widget.noSubject")}
                  </span>
                </button>
              </li>
            ))}
          </ul>
        )}
      </main>
    </div>
  );
}