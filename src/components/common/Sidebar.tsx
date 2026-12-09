import { useEffect, useMemo, useState, type MouseEvent as ReactMouseEvent } from "react";
import { useTranslation } from "react-i18next";
import {
  LuInbox, LuSend, LuFilePen, LuTrash2, LuTriangleAlert, LuArchive,
  LuStar, LuFlame, LuFolder, LuMailOpen, LuRefreshCw, LuPencil,
  LuPlus, LuSettings, LuSquarePen, LuMailPlus, LuChevronDown, LuChevronRight,
} from "react-icons/lu";
import { useMailStore, MailFolder, buildFolderTree, flattenFolderTree } from "../../stores/mailStore";
import { useSettingsStore } from "../../stores/settingsStore";

/** 应用图标与安装包、任务栏用的是同一张，避免标题栏图标和托盘/快捷方式对不上 */
const APP_ICON_URL = new URL("../../../app-icon-trimmed.png", import.meta.url).href;

/** 文件夹用途 → 图标。未知用途与自定义文件夹统一用普通文件夹图标。 */
function FolderIcon({ specialUse }: { specialUse: string | null }) {
  const size = 15;
  switch (specialUse) {
    case "Inbox": return <LuInbox size={size} />;
    case "Sent": return <LuSend size={size} />;
    case "Drafts": return <LuFilePen size={size} />;
    case "Trash": return <LuTrash2 size={size} />;
    case "Junk": return <LuTriangleAlert size={size} />;
    case "Archive": return <LuArchive size={size} />;
    case "Flagged": return <LuStar size={size} />;
    case "Important": return <LuFlame size={size} />;
    default: return <LuFolder size={size} />;
  }
}

export function Sidebar({ onCompose, onSettings, onEditAccount, onAddAccount }: { onCompose: () => void; onSettings: () => void; onEditAccount: (accountId: string) => void; onAddAccount: () => void }) {
  const { t } = useTranslation();
  const {
    accounts, folders, selectedAccountId, selectedFolder, isUnifiedInbox,
    setSelectedAccount, setSelectedFolder, setUnifiedInbox, loadUnifiedInbox,
    loadFolders, loadMessages, syncFolder, syncUnreadFromServer,
    syncing, unifiedUnread, fetchNow, refreshFolders, markFolderRead,
    setFolderSubscribed,
  } = useMailStore();
  const { sidebarWidth } = useSettingsStore();
  const [folderMenu, setFolderMenu] = useState<{
    x: number;
    y: number;
    folder: MailFolder;
    accountId: string;
  } | null>(null);
  // 被折叠的父文件夹（键为服务器原始名）；默认全部展开
  const [collapsedFolders, setCollapsedFolders] = useState<Set<string>>(new Set());
  /** 是否显示未订阅的文件夹；默认隐藏，避免服务器上几十个系统目录把侧边栏塞满 */
  const [showUnsubscribed, setShowUnsubscribed] = useState(false);

  /** 子目录按 IMAP 分隔符挂到父目录下，否则「其他文件夹」里的子文件夹会被平铺成同级 */
  const folderTree = useMemo(
    () => buildFolderTree(folders.filter((f) => f.subscribed || showUnsubscribed)),
    [folders, showUnsubscribed]
  );
  const visibleFolders = useMemo(
    () => flattenFolderTree(folderTree, collapsedFolders),
    [folderTree, collapsedFolders]
  );

  const toggleFolderCollapsed = (name: string) => {
    setCollapsedFolders((prev) => {
      const next = new Set(prev);
      if (next.has(name)) next.delete(name);
      else next.add(name);
      return next;
    });
  };

  // 菜单是浮层，点空白、滚动或按 Esc 都要收起，否则会一直挂在界面上
  useEffect(() => {
    if (!folderMenu) return;
    const close = () => setFolderMenu(null);
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") close();
    };
    window.addEventListener("click", close);
    window.addEventListener("scroll", close, true);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("click", close);
      window.removeEventListener("scroll", close, true);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [folderMenu]);

  const handleSelectAccount = async (id: string) => {
    setSelectedAccount(id);
    await loadFolders(id);
    // 打开账户时顺带用服务器口径纠正一次未读，其他客户端已读的邮件不会一直显示未读
    const account = accounts.find((a) => a.id === id);
    if (account) void syncUnreadFromServer(account);
  };

  const handleSelectFolder = async (name: string) => {
    setSelectedFolder(name);
    if (selectedAccountId) {
      const account = accounts.find((a) => a.id === selectedAccountId);
      if (account) {
        try {
          await syncFolder(account, name);
        } catch {
          // 同步失败时仍加载本地缓存
        }
        await loadMessages(selectedAccountId, name);
      }
    }
  };

  const handleUnifiedInbox = async () => {
    setUnifiedInbox(true);
    await loadUnifiedInbox();
  };

  // 靠近窗口右/下边缘时翻转菜单位置，避免被裁掉
  const openFolderMenu = (e: ReactMouseEvent, folder: MailFolder, accountId: string) => {
    e.preventDefault();
    e.stopPropagation();
    const menuWidth = 180;
    const menuHeight = 138;
    const x = Math.min(e.clientX, Math.max(8, window.innerWidth - menuWidth - 8));
    const y = e.clientY + menuHeight > window.innerHeight
      ? Math.max(8, e.clientY - menuHeight)
      : e.clientY;
    setFolderMenu({ x, y, folder, accountId });
  };

  const runFolderAction = (action: () => void) => {
    action();
    setFolderMenu(null);
  };

  return (
    <aside className="sidebar" style={{ width: sidebarWidth }}>
      <div className="sidebar-header">
        <h1 className="app-title">
          <img className="app-logo" src={APP_ICON_URL} alt="" />
          <span>SwallowMail</span>
        </h1>
      </div>

      <button
        className="compose-btn"
        onClick={onCompose}
        disabled={accounts.length === 0}
        title={accounts.length === 0 ? t("sidebar.composeNoAccount") : undefined}
      >
        <LuSquarePen size={15} />
        {t("sidebar.compose")}
      </button>

      {accounts.length > 1 && (
        <div
          className={`unified-inbox-item ${isUnifiedInbox ? "active" : ""}`}
          onClick={handleUnifiedInbox}
        >
          <span className="folder-icon"><LuMailOpen size={15} /></span>
          <span className="folder-name">{t("sidebar.unifiedInbox")}</span>
          {unifiedUnread > 0 && <span className="unread-badge">{unifiedUnread}</span>}
        </div>
      )}

      <div className="account-list">
        {accounts.map((account) => (
          <div key={account.id} className="account-section">
            <div
              className={`account-header ${selectedAccountId === account.id ? "active" : ""}`}
              onClick={() => handleSelectAccount(account.id)}
            >
              <span className="account-icon"><LuMailPlus size={15} /></span>
              <span className="account-name">{account.display_name || account.email_address}</span>
              <div className="account-actions">
                <button
                  className="account-edit-btn"
                  onClick={(e) => { e.stopPropagation(); void refreshFolders(account.id); }}
                  title={t("sidebar.refreshFolders")}
                ><LuRefreshCw size={13} /></button>
                <button className="account-edit-btn" onClick={(e) => { e.stopPropagation(); onEditAccount(account.id); }} title={t("account.edit")}><LuPencil size={13} /></button>
              </div>
            </div>
            {selectedAccountId === account.id && (
              <div className="folder-list">
                {visibleFolders.map(({ folder, label, depth, children }) => (
                  <div
                    key={folder.name}
                    className={`folder-item ${selectedFolder === folder.name ? "active" : ""} ${folder.subscribed ? "" : "unsubscribed"}`}
                    style={{ paddingLeft: 36 + depth * 14 }}
                    onClick={() => handleSelectFolder(folder.name)}
                    onContextMenu={(e) => openFolderMenu(e, folder, account.id)}
                  >
                    {children.length > 0 ? (
                      <span
                        className="folder-twisty"
                        onClick={(e) => { e.stopPropagation(); toggleFolderCollapsed(folder.name); }}
                      >
                        {collapsedFolders.has(folder.name)
                          ? <LuChevronRight size={12} />
                          : <LuChevronDown size={12} />}
                      </span>
                    ) : null}
                    <span className="folder-icon"><FolderIcon specialUse={folder.special_use} /></span>
                    <span className="folder-name">{label}</span>
                    {folder.unread_count > 0 && (
                      <span className="unread-badge">{folder.unread_count}</span>
                    )}
                    {syncing && selectedFolder === folder.name && (
                      <span className="sync-indicator"><LuRefreshCw size={12} className="spin" /></span>
                    )}
                  </div>
                ))}
                {folders.some((f) => !f.subscribed) && (
                  <button
                    className="folder-subscribe-toggle"
                    onClick={() => setShowUnsubscribed((v) => !v)}
                  >
                    {showUnsubscribed ? t("folder.hideUnsubscribed") : t("folder.showUnsubscribed")}
                  </button>
                )}
              </div>
            )}
          </div>
        ))}
      </div>

      <div className="sidebar-footer">
        {accounts.length > 0 && (
          <button
            className="add-account-btn-footer"
            onClick={() => void fetchNow()}
            disabled={syncing}
            title={t("sidebar.fetchNowHint")}
          >
            <LuRefreshCw size={14} />
            {syncing ? t("sidebar.fetching") : t("sidebar.fetchNow")}
          </button>
        )}
        <button className="add-account-btn-footer" onClick={onAddAccount}>
          <LuPlus size={14} />
          {t("sidebar.addAccount")}
        </button>
        <button className="settings-btn" onClick={onSettings}>
          <LuSettings size={14} />
          {t("sidebar.settings")}
        </button>
      </div>

      {folderMenu && (
        <div
          className="context-menu"
          style={{ left: folderMenu.x, top: folderMenu.y }}
          onClick={(e) => e.stopPropagation()}
          onContextMenu={(e) => e.preventDefault()}
        >
          <button
            className="context-menu-item"
            onClick={() =>
              runFolderAction(() => {
                const account = accounts.find((a) => a.id === folderMenu.accountId);
                if (account) void markFolderRead(account, folderMenu.folder.name);
              })
            }
          >
            {t("folder.markAllRead")}
          </button>
          <button
            className="context-menu-item"
            onClick={() =>
              runFolderAction(() => {
                const account = accounts.find((a) => a.id === folderMenu.accountId);
                if (!account) return;
                setSelectedAccount(account.id);
                void (async () => {
                  setSelectedFolder(folderMenu.folder.name);
                  try {
                    await syncFolder(account, folderMenu.folder.name);
                  } catch {
                    // 同步失败仍展示本地缓存
                  }
                  await loadMessages(account.id, folderMenu.folder.name);
                })();
              })
            }
          >
            {t("folder.syncNow")}
          </button>
          <button
            className="context-menu-item"
            onClick={() =>
              runFolderAction(() => {
                const account = accounts.find((a) => a.id === folderMenu.accountId);
                if (!account) return;
                void setFolderSubscribed(
                  account,
                  folderMenu.folder.name,
                  !folderMenu.folder.subscribed
                ).catch(() => {
                  // store 已弹 Toast 说明原因，这里只吞掉拒绝，避免未处理的 Promise 拒绝
                });
              })
            }
          >
            {folderMenu.folder.subscribed ? t("folder.unsubscribe") : t("folder.subscribe")}
          </button>
        </div>
      )}
    </aside>
  );
}