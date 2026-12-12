import { useEffect, useState, type MouseEvent as ReactMouseEvent } from "react";
import { useTranslation } from "react-i18next";
import { LuTriangleAlert } from "react-icons/lu";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import { Sidebar } from "./components/common/Sidebar";
import { MailList } from "./components/mail/MailList";
import { MailReader } from "./components/mail/MailReader";
import { ComposeWindow, ComposeInitialData } from "./components/compose/ComposeWindow";
import { ToastContainer } from "./components/common/ToastContainer";
import { SettingsDialog } from "./components/common/SettingsDialog";
import { EditAccountDialog } from "./components/account/EditAccountDialog";
import { AddAccountDialog } from "./components/account/AddAccountDialog";
import { useMailStore } from "./stores/mailStore";
import { useSettingsStore } from "./stores/settingsStore";
import { bindingMatches, findConflict } from "./utils/shortcuts";
import i18n from "./i18n";

/** 阅读器至少保留的宽度，拖动左右两栏时用它兜底 */
const READER_MIN_WIDTH = 320;
/** 两条分隔条（.column-resizer）占掉的宽度，算可用空间时要扣掉 */
const RESIZER_TOTAL = 12;

/**
 * 系统标题栏由操作系统绘制，高度、最小化/最大化/关闭按钮都是系统原生样式。
 * 这里不再调 set_theme 去强推标题栏明暗：一旦强推，WebView 的 prefers-color-scheme
 * 也会被钉在那个主题上，「跟随系统」就读不到真实的系统明暗（表现为系统是深色却仍是浅色）。
 * 交给系统自己跟随，标题栏与「跟随系统」才能同时正确。
 */
export default function App() {
  const { t } = useTranslation();
  const {
    selectedMail, storeInitialized, initStore, loadAccounts,
    startAutoSync, stopAutoSync, toggleRead, deleteMessage,
    messages, setSelectedMail, accounts,
  } = useMailStore();
  const [showCompose, setShowCompose] = useState(false);
  const [composeInitial, setComposeInitial] = useState<ComposeInitialData | null>(null);
  const [showSettings, setShowSettings] = useState(false);
  const [showAddAccount, setShowAddAccount] = useState(false);
  const [editAccountId, setEditAccountId] = useState<string | null>(null);
  const [isOffline, setIsOffline] = useState(!navigator.onLine);
  const {
    theme, syncIntervalMs, locale, closeToTray,
    sidebarWidth, mailListWidth, setSidebarWidth, setMailListWidth,
    shortcuts,
  } = useSettingsStore();

  useEffect(() => {
    const root = document.documentElement;
    const applyTheme = (isDark: boolean) => {
      if (isDark) {
        root.classList.add("dark");
        root.classList.remove("light");
      } else {
        root.classList.remove("dark");
        root.classList.add("light");
      }
    };

    if (theme === "system") {
      root.classList.remove("light");
      const mq = window.matchMedia("(prefers-color-scheme: dark)");
      applyTheme(mq.matches);
      const handler = (e: MediaQueryListEvent) => applyTheme(e.matches);
      mq.addEventListener("change", handler);
      return () => mq.removeEventListener("change", handler);
    } else {
      applyTheme(theme === "dark");
    }
  }, [theme]);

  // 设置里的语言切换要真正作用到 i18next
  useEffect(() => {
    if (i18n.language !== locale) {
      void i18n.changeLanguage(locale);
    }
  }, [locale]);

  useEffect(() => {
    const onOffline = () => setIsOffline(true);
    const onOnline = () => setIsOffline(false);
    window.addEventListener("offline", onOffline);
    window.addEventListener("online", onOnline);
    return () => {
      window.removeEventListener("offline", onOffline);
      window.removeEventListener("online", onOnline);
    };
  }, []);

  useEffect(() => {
    const bootstrap = async () => {
      if (!storeInitialized) {
        await initStore();
      }
      await loadAccounts();
      // 旧实现只加载账户列表，不选中任何文件夹，进来看到的是一片空白
      await useMailStore.getState().openDefaultMailbox();
    };
    bootstrap();
  }, []);

  // 同步间隔来自设置；设置变更时重启定时器，而不是永远停在 60s。
  useEffect(() => {
    startAutoSync(syncIntervalMs);
    return () => {
      stopAutoSync();
    };
  }, [syncIntervalMs]);

  // IMAP IDLE：服务器推送变化时立即同步；没有 IDLE 的服务器继续靠上面的轮询兜底。
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    listen<{ account_id: string; folder: string }>("imap-idle", (event) => {
      const state = useMailStore.getState();
      const account = state.accounts.find((a) => a.id === event.payload.account_id);
      if (!account || state.syncing) return;
      const folder = event.payload.folder;
      // 静默同步：IDLE 推送是后台行为，不切 syncing 态，否则侧边栏「收取中」会一闪一闪
      void state
        .syncFolder(account, folder, true)
        .then((result) => {
          const latest = useMailStore.getState();
          if (latest.isUnifiedInbox) {
            // 收件箱有新邮件时把新增数带上，让统一收件箱的取数窗口跟着扩张，
            // 否则固定取 50 封会把最旧的一封挤出列表，会话分组在页边界处被拆开
            const isInbox = latest.folders.find((f) => f.name === folder)?.special_use === "Inbox";
            void latest.loadUnifiedInbox(
              true,
              isInbox && result.new_saved > 0 ? { [account.id]: result.new_saved } : {}
            );
          } else if (latest.selectedLabelId) {
            // 标签视图与虚拟文件夹都是条件聚合视图，IDLE 推送来的新邮件不会自动出现在列表里，
            // 必须按当前条件重查一次，否则要等下一轮轮询才刷新
            void latest.selectLabel(latest.selectedLabelId, true);
          } else if (latest.selectedVirtualFolderId) {
            void latest.selectVirtualFolder(latest.selectedVirtualFolderId, true);
          } else if (latest.selectedAccountId === account.id && latest.selectedFolder === folder) {
            // 静默刷新：新邮件到达时不切 loading 态，否则整个列表会被「加载中」替换一下造成闪动；
            // 条数要按「已加载 + 本轮新增」取，否则最旧的那封会被挤出窗口，会话分组在页边界处被拆开
            void latest.loadMessages(
              account.id,
              folder,
              Math.max(latest.messages.length + result.new_saved, 50),
              0,
              false,
              true
            );
          }
        })
        .catch(() => {});
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  // 关闭到托盘的偏好同时存在前端设置与后端状态里，后端要据此决定关窗时隐藏还是退出
  useEffect(() => {
    void invoke("set_close_to_tray", { enabled: closeToTray }).catch(() => {});
  }, [closeToTray]);

  // 托盘右键菜单的「立即收取」：全账户刷新文件夹列表并增量同步
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    listen("tray-fetch-now", () => {
      void useMailStore.getState().fetchNow();
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.target instanceof HTMLInputElement || e.target instanceof HTMLTextAreaElement) return;
      if ((e.target as HTMLElement).isContentEditable) return;

      // 改造前 Delete 与 Backspace 都能删邮件，这里保留 Backspace 兼容；
      // 一旦用户把 Backspace 分给别的动作，就让位给那条绑定，避免一个键触发两件事
      const backspaceFree = findConflict(shortcuts, "Backspace", "delete") === null;
      const deleteHit = bindingMatches(e, shortcuts.delete) || (backspaceFree && bindingMatches(e, "Backspace"));

      if (deleteHit) {
        if (selectedMail) {
          e.preventDefault();
          deleteMessage(selectedMail.id);
        }
      } else if (bindingMatches(e, shortcuts.reply)) {
        if (selectedMail) {
          e.preventDefault();
          handleCompose({
            to: selectedMail.from.map((a) => a.name ? `${a.name} <${a.address}>` : a.address).join(", "),
            cc: "",
            subject: selectedMail.subject.startsWith("Re:") ? selectedMail.subject : `Re: ${selectedMail.subject}`,
            body: `\n\n${t("mail.originalMessage")}\n${selectedMail.body_text || selectedMail.preview || ""}`,
          });
        }
      } else if (bindingMatches(e, shortcuts.toggleRead)) {
        if (selectedMail) {
          e.preventDefault();
          toggleRead(selectedMail.id, !selectedMail.is_read);
        }
      } else if (bindingMatches(e, shortcuts.nextMail)) {
        e.preventDefault();
        const idx = messages.findIndex((m) => m.id === selectedMail?.id);
        if (idx < messages.length - 1) setSelectedMail(messages[idx + 1]);
      } else if (bindingMatches(e, shortcuts.prevMail)) {
        e.preventDefault();
        const idx = messages.findIndex((m) => m.id === selectedMail?.id);
        if (idx > 0) setSelectedMail(messages[idx - 1]);
      } else if (bindingMatches(e, shortcuts.compose)) {
        e.preventDefault();
        handleCompose();
      }
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [selectedMail, messages, accounts, shortcuts]);

  const handleCompose = (initialData?: ComposeInitialData | null) => {
    // 没有账户时写信窗口既没有发件人也没有 SMTP 配置，直接拦掉并提示先添加账户
    if (accounts.length === 0) {
      useMailStore.getState().showToast(t("sidebar.composeNoAccount"), "info");
      return;
    }
    setComposeInitial(initialData || null);
    setShowCompose(true);
  };

  /**
   * 三栏宽度拖动：按住分隔条时在 window 上监听 mousemove，
   * 松手或移出后立刻解绑，避免拖完还在持续改写设置。
   */
  const startColumnResize = (target: "sidebar" | "mailList") => (event: ReactMouseEvent) => {
    event.preventDefault();
    const startX = event.clientX;
    const startWidth = target === "sidebar" ? sidebarWidth : mailListWidth;
    const min = target === "sidebar" ? 160 : 240;
    // 上限除固定值外还要留出阅读器的最小宽度，窄窗口下不会把阅读器挤没
    const otherWidth = target === "sidebar" ? mailListWidth : sidebarWidth;
    const limit = target === "sidebar" ? 420 : 720;
    const max = Math.max(
      min,
      Math.min(limit, window.innerWidth - otherWidth - READER_MIN_WIDTH - RESIZER_TOTAL)
    );
    const apply = target === "sidebar" ? setSidebarWidth : setMailListWidth;
    const onMove = (moveEvent: MouseEvent) => {
      apply(Math.min(max, Math.max(min, startWidth + moveEvent.clientX - startX)));
    };
    const onUp = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      document.body.classList.remove("column-resizing");
    };
    document.body.classList.add("column-resizing");
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  };

  // 窗口变窄时把已保存的栏宽收回来，否则下次启动会直接溢出、阅读器被压到不可用
  useEffect(() => {
    const clampWidths = () => {
      const budget = window.innerWidth - READER_MIN_WIDTH - RESIZER_TOTAL;
      if (sidebarWidth + mailListWidth <= budget) return;
      // 先把侧边栏收到最小，剩下的额度再给邮件列表，保证阅读器有落脚空间
      const sidebarNext = Math.min(sidebarWidth, 160);
      const mailListNext = Math.max(240, Math.min(mailListWidth, budget - sidebarNext));
      // 只在真的越界时写回，避免无意义的持久化写入
      if (sidebarNext !== sidebarWidth) setSidebarWidth(sidebarNext);
      if (mailListNext !== mailListWidth) setMailListWidth(mailListNext);
    };
    clampWidths();
    window.addEventListener("resize", clampWidths);
    return () => window.removeEventListener("resize", clampWidths);
  }, [sidebarWidth, mailListWidth, setSidebarWidth, setMailListWidth]);

  const handleCloseCompose = () => {
    setShowCompose(false);
    setComposeInitial(null);
  };

  // 本地草稿的 uid 恒为 0（见 store::save_draft），点开草稿箱里的条目时直接进入写信界面续写，
  // 旧实现把草稿当普通邮件打开，读完就没了，根本改不了。
  useEffect(() => {
    if (!selectedMail || selectedMail.uid !== 0) return;
    const formatAddrs = (addrs: { name: string | null; address: string }[]) =>
      addrs.map((a) => (a.name ? `${a.name} <${a.address}>` : a.address)).join(", ");
    handleCompose({
      to: formatAddrs(selectedMail.to),
      cc: formatAddrs(selectedMail.cc),
      bcc: formatAddrs(selectedMail.bcc ?? []),
      subject: selectedMail.subject,
      body: selectedMail.body_text || "",
      bodyHtml: selectedMail.body_html || undefined,
      draftId: selectedMail.id,
      accountId: selectedMail.account_id,
      fromAddress: selectedMail.from[0]?.address ?? null,
    });
    setSelectedMail(null);
  }, [selectedMail?.id]);

  return (
    <div className="app-container">
      {isOffline && <div className="offline-banner"><LuTriangleAlert size={13} /> {t("app.offline")}</div>}
      <Sidebar onCompose={() => handleCompose()} onSettings={() => setShowSettings(true)} onEditAccount={(id) => setEditAccountId(id)} onAddAccount={() => setShowAddAccount(true)} />
      <div
        className="column-resizer"
        onMouseDown={startColumnResize("sidebar")}
        title={t("sidebar.resizeHint")}
      />
      <div className="main-content">
        <div className="mail-list-panel" style={{ width: mailListWidth }}>
          <MailList />
        </div>
        <div
          className="column-resizer"
          onMouseDown={startColumnResize("mailList")}
          title={t("mail.resizeHint")}
        />
        <div className="mail-reader-panel">
          {selectedMail ? <MailReader onCompose={handleCompose} /> : <EmptyState />}
        </div>
      </div>
      {showCompose && <ComposeWindow onClose={handleCloseCompose} initialData={composeInitial} />}
      {showSettings && <SettingsDialog onClose={() => setShowSettings(false)} />}
      {showAddAccount && <AddAccountDialog onClose={() => setShowAddAccount(false)} />}
      {editAccountId && <EditAccountDialog accountId={editAccountId} onClose={() => setEditAccountId(null)} />}
      <ToastContainer />
    </div>
  );
}

function EmptyState() {
  const { t } = useTranslation();
  return (
    <div className="empty-state">
      <svg width="64" height="64" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5">
        <path d="M3 8l7.89 5.26a2 2 0 002.22 0L21 8M5 19h14a2 2 0 002-2V7a2 2 0 00-2-2H5a2 2 0 00-2 2v10a2 2 0 002 2z" />
      </svg>
      <p>{t("mail.selectToRead")}</p>
    </div>
  );
}