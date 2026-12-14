import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, cleanup, fireEvent } from "@testing-library/react";
import { SettingsDialog } from "./SettingsDialog";

// vi.mock 工厂会被提升到 import 之前执行，因此这里用 vi.hoisted 保证变量先就绪
const settingsMocks = vi.hoisted(() => ({
  setShortcut: vi.fn(),
  resetShortcuts: vi.fn(),
  setNotificationsEnabled: vi.fn(),
  setNotificationScope: vi.fn(),
  toggleAccountMuted: vi.fn(),
  // 通知用例需要改这些值并让 mock 立即生效，所以放进可变对象而不是写死
  notificationsEnabled: true,
  notificationScope: "all" as string,
  mutedAccountIds: [] as string[],
  remoteImagesPolicy: "banner" as string,
  setRemoteImagesPolicy: vi.fn(),
  addCustomTheme: vi.fn(),
  removeCustomTheme: vi.fn(),
  setActiveCustomTheme: vi.fn(),
  customThemes: [] as { id: string; name: string }[],
  openDialog: vi.fn(),
  remoteImageSenders: [] as { address: string; policy: string }[],
  clearRemoteImageSender: vi.fn(),
  accounts: [] as { id: string; display_name: string; email_address: string }[],
  labels: [] as { id: string; name: string; color: string }[],
  loadLabels: vi.fn(),
  saveLabel: vi.fn(),
  deleteLabel: vi.fn(),
  virtualFolders: [] as {
    id: string;
    name: string;
    account_id: string | null;
    inbox_only: boolean;
    unread_only: boolean;
    flagged_only: boolean;
    has_attachments_only: boolean;
    label_id: string | null;
    keyword: string;
  }[],
  loadVirtualFolders: vi.fn(),
  saveVirtualFolder: vi.fn(),
  deleteVirtualFolder: vi.fn(),
  listRules: vi.fn(),
  saveRule: vi.fn(),
  deleteRule: vi.fn(),
  getAutoReplyConfig: vi.fn(),
  saveAutoReplyConfig: vi.fn(),
  getAiConfig: vi.fn(),
  saveAiConfig: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: settingsMocks.openDialog }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));
vi.mock("../../stores/mailStore", () => ({
  useMailStore: () => ({
    accounts: settingsMocks.accounts,
    folders: [],
    labels: settingsMocks.labels,
    loadLabels: settingsMocks.loadLabels,
    saveLabel: settingsMocks.saveLabel,
    deleteLabel: settingsMocks.deleteLabel,
    virtualFolders: settingsMocks.virtualFolders,
    loadVirtualFolders: settingsMocks.loadVirtualFolders,
    saveVirtualFolder: settingsMocks.saveVirtualFolder,
    deleteVirtualFolder: settingsMocks.deleteVirtualFolder,
    remoteImageSenders: settingsMocks.remoteImageSenders,
    clearRemoteImageSender: settingsMocks.clearRemoteImageSender,
    listRules: settingsMocks.listRules,
    saveRule: settingsMocks.saveRule,
    deleteRule: settingsMocks.deleteRule,
    getFolderMapping: vi.fn(),
    saveFolderMapping: vi.fn(),
    getAutoReplyConfig: settingsMocks.getAutoReplyConfig,
    saveAutoReplyConfig: settingsMocks.saveAutoReplyConfig,
    getAiConfig: settingsMocks.getAiConfig,
    saveAiConfig: settingsMocks.saveAiConfig,
  }),
}));
vi.mock("../../stores/settingsStore", () => ({
  SYNC_INTERVAL_OPTIONS: [30000, 0],
  useSettingsStore: () => ({
    locale: "zh-CN",
    theme: "system",
    signatures: [],
    syncIntervalMs: 30000,
    defaultHtmlMode: false,
    closeToTray: true,
    threadView: true,
    listDensity: "compact",
    // 与 DEFAULT_SHORTCUTS 一致，改键用例需要真实默认值才能判断冲突
    shortcuts: { delete: "Delete", reply: "r", toggleRead: "m", nextMail: "j", prevMail: "k", compose: "n" },
    setLocale: vi.fn(),
    setTheme: vi.fn(),
    setSignature: vi.fn(),
    removeSignature: vi.fn(),
    setSyncInterval: vi.fn(),
    setDefaultHtmlMode: vi.fn(),
    setCloseToTray: vi.fn(),
    setThreadView: vi.fn(),
    setListDensity: vi.fn(),
    setShortcut: settingsMocks.setShortcut,
    resetShortcuts: settingsMocks.resetShortcuts,
    notificationsEnabled: settingsMocks.notificationsEnabled,
    notificationScope: settingsMocks.notificationScope,
    mutedAccountIds: settingsMocks.mutedAccountIds,
    setNotificationsEnabled: settingsMocks.setNotificationsEnabled,
    setNotificationScope: settingsMocks.setNotificationScope,
    toggleAccountMuted: settingsMocks.toggleAccountMuted,
    remoteImagesPolicy: settingsMocks.remoteImagesPolicy,
    setRemoteImagesPolicy: settingsMocks.setRemoteImagesPolicy,
    customThemes: settingsMocks.customThemes,
    activeCustomThemeId: null,
    addCustomTheme: settingsMocks.addCustomTheme,
    removeCustomTheme: settingsMocks.removeCustomTheme,
    setActiveCustomTheme: settingsMocks.setActiveCustomTheme,
  }),
}));

import { invoke } from "@tauri-apps/api/core";

const invokeMock = vi.mocked(invoke);
const CLIENT_ID_PLACEHOLDER = "00000000-0000-0000-0000-000000000000";

/** 只认本用例需要的命令，其余命令直接失败，防止静默走到未打桩分支 */
function routeInvoke(routes: Record<string, (args?: any) => unknown>) {
  invokeMock.mockImplementation(async (cmd: string, args?: any) => {
    // 设置弹窗一挂载就会问一次小组件开关，与各用例关注点无关，统一给个默认值
    if (cmd === "get_widget_visible") return false;
    const handler = routes[cmd];
    if (!handler) throw new Error(`unexpected command: ${cmd}`);
    return handler(args);
  });
}

/** 打开设置并切到微软授权页 */
async function openMicrosoftTab() {
  render(<SettingsDialog onClose={vi.fn()} />);
  fireEvent.click(await screen.findByText("settings.microsoftAuth"));
}

beforeEach(() => {
  vi.clearAllMocks();
  settingsMocks.notificationsEnabled = true;
  settingsMocks.notificationScope = "all";
  settingsMocks.mutedAccountIds = [];
  settingsMocks.accounts = [];
  settingsMocks.labels = [];
  settingsMocks.virtualFolders = [];
  settingsMocks.remoteImagesPolicy = "banner";
  settingsMocks.remoteImageSenders = [];
  settingsMocks.customThemes = [];
  settingsMocks.addCustomTheme.mockReset();
  settingsMocks.openDialog.mockReset();
  // 自动回复页挂载即拉配置，未设默认实现时返回 undefined 会让 .then 直接抛错
  settingsMocks.getAutoReplyConfig.mockReset();
  settingsMocks.getAutoReplyConfig.mockResolvedValue({
    account_id: "acc-a",
    enabled: false,
    subject: "",
    body: "",
    start_at: null,
    end_at: null,
  });
  settingsMocks.saveAutoReplyConfig.mockReset();
  // AI 设置页同样挂载即拉配置，未设默认实现会让 .then 直接抛错
  settingsMocks.getAiConfig.mockReset();
  settingsMocks.getAiConfig.mockResolvedValue({
    enabled: false,
    base_url: "",
    model: "",
    api_key: "",
  });
  settingsMocks.saveAiConfig.mockReset();
  // 规则页挂载即拉列表，未设默认实现时返回 undefined 会让 .then 直接抛错
  settingsMocks.listRules.mockResolvedValue([]);
});

afterEach(() => {
  cleanup();
});

describe("设置页 client_id 管理", () => {
  it("进入微软授权页时回填已配置的 client_id", async () => {
    routeInvoke({ get_oauth_client_id: () => "  existing-id  " });
    await openMicrosoftTab();

    const input = (await screen.findByPlaceholderText(CLIENT_ID_PLACEHOLDER)) as HTMLInputElement;
    await waitFor(() => expect(input.value).toBe("existing-id"));
    // 已配置时不该提示「尚未配置」
    expect(screen.queryByText("settings.microsoftClientIdUnset")).toBeNull();
  });

  it("未配置时给出提示，保存后写入并回显已保存", async () => {
    routeInvoke({
      get_oauth_client_id: () => null,
      set_oauth_client_id: () => null,
    });
    await openMicrosoftTab();

    await waitFor(() => expect(screen.getByText("settings.microsoftClientIdUnset")).toBeTruthy());

    const input = screen.getByPlaceholderText(CLIENT_ID_PLACEHOLDER);
    fireEvent.change(input, { target: { value: "  client-abc  " } });
    fireEvent.click(screen.getByText("settings.microsoftClientIdSave"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("set_oauth_client_id", {
        provider: "microsoft",
        clientId: "client-abc",
      })
    );
    // 保存后「尚未配置」必须消失，否则说明状态没跟着更新
    await waitFor(() => expect(screen.queryByText("settings.microsoftClientIdUnset")).toBeNull());
    expect(screen.getByText("settings.microsoftClientIdSaved")).toBeTruthy();
    expect((input as HTMLInputElement).value).toBe("client-abc");
  });

  it("清空输入框保存即清除配置，未配置提示重新出现", async () => {
    routeInvoke({
      get_oauth_client_id: () => "client-abc",
      set_oauth_client_id: () => null,
    });
    await openMicrosoftTab();

    const input = await screen.findByPlaceholderText(CLIENT_ID_PLACEHOLDER);
    await waitFor(() => expect((input as HTMLInputElement).value).toBe("client-abc"));
    fireEvent.change(input, { target: { value: "   " } });
    fireEvent.click(screen.getByText("settings.microsoftClientIdSave"));

    // 只传空格等同于清空，后端会删掉 app_meta 里的键
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("set_oauth_client_id", {
        provider: "microsoft",
        clientId: "",
      })
    );
    await waitFor(() => expect(screen.getByText("settings.microsoftClientIdUnset")).toBeTruthy());
    expect((input as HTMLInputElement).value).toBe("");
  });

  it("保存失败时展示后端错误，且不标记为已保存", async () => {
    routeInvoke({
      get_oauth_client_id: () => null,
      set_oauth_client_id: () => {
        throw new Error("写入失败");
      },
    });
    await openMicrosoftTab();

    const input = await screen.findByPlaceholderText(CLIENT_ID_PLACEHOLDER);
    fireEvent.change(input, { target: { value: "client-abc" } });
    fireEvent.click(screen.getByText("settings.microsoftClientIdSave"));

    await waitFor(() => expect(screen.getByText(/写入失败/)).toBeTruthy());
    expect(screen.queryByText("settings.microsoftClientIdSaved")).toBeNull();
  });

  it("Google 页签按 google 读写 client_id，与微软那份互不覆盖", async () => {
    routeInvoke({
      // 同一命令按 provider 返回不同值，验证前端确实透传了 provider
      get_oauth_client_id: (args) => (args?.provider === "google" ? "  g-id  " : "  ms-id  "),
      set_oauth_client_id: () => null,
    });
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.googleAuth"));

    const input = (await screen.findByPlaceholderText(CLIENT_ID_PLACEHOLDER)) as HTMLInputElement;
    await waitFor(() => expect(input.value).toBe("g-id"));

    fireEvent.change(input, { target: { value: " new-g " } });
    fireEvent.click(screen.getByText("settings.googleClientIdSave"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("set_oauth_client_id", {
        provider: "google",
        clientId: "new-g",
      })
    );
    expect(screen.getByText("settings.googleClientIdSaved")).toBeTruthy();
    expect(input.value).toBe("new-g");
  });
});

describe("快捷键设置", () => {
  /** 打开设置并切到快捷键页 */
  async function openShortcutsTab() {
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.shortcuts"));
  }

  it("点击键位后按下新按键即保存该动作的绑定", async () => {
    await openShortcutsTab();

    // 回复默认是 r，展示为 R；点它进入捕获态后按 x 应存成新绑定
    fireEvent.click(screen.getByText("R"));
    fireEvent.keyDown(window, { key: "x" });

    expect(settingsMocks.setShortcut).toHaveBeenCalledWith("reply", "x");
  });

  it("与已有动作冲突时不保存，并提示被谁占用", async () => {
    await openShortcutsTab();

    // 写信默认是 n，改成 j 会与「下一封」撞车
    fireEvent.click(screen.getByText("N"));
    fireEvent.keyDown(window, { key: "j" });

    expect(settingsMocks.setShortcut).not.toHaveBeenCalled();
    expect(screen.getByText("settings.shortcutConflict")).toBeTruthy();
  });

  it("Esc 退出捕获态，不写入任何绑定", async () => {
    await openShortcutsTab();

    fireEvent.click(screen.getByText("R"));
    fireEvent.keyDown(window, { key: "Escape" });

    expect(settingsMocks.setShortcut).not.toHaveBeenCalled();
    // 捕获态已结束，键位按钮恢复展示当前绑定
    expect(screen.getByText("R")).toBeTruthy();
  });
});

describe("通知设置", () => {
  /** 打开设置并切到通知页 */
  async function openNotificationsTab() {
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.notifications"));
  }

  it("切换总开关调用对应 setter", async () => {
    await openNotificationsTab();

    fireEvent.click(screen.getAllByRole("checkbox")[0]);

    expect(settingsMocks.setNotificationsEnabled).toHaveBeenCalledWith(false);
  });

  it("切换通知范围调用对应 setter", async () => {
    await openNotificationsTab();

    fireEvent.change(screen.getByRole("combobox"), { target: { value: "inbox" } });

    expect(settingsMocks.setNotificationScope).toHaveBeenCalledWith("inbox");
  });

  it("总开关关闭时范围与静音控件禁用，总开关本身仍可点回开", async () => {
    settingsMocks.notificationsEnabled = false;
    settingsMocks.accounts = [{ id: "acc-a", display_name: "A", email_address: "a@example.com" }];
    await openNotificationsTab();

    // 总开关 + 一个账户静音框共两个复选框：只有总开关保持可用，否则用户无法重新开启
    const checkboxes = screen.getAllByRole("checkbox") as HTMLInputElement[];
    expect(checkboxes).toHaveLength(2);
    expect(checkboxes[0].disabled).toBe(false);
    expect(checkboxes[1].disabled).toBe(true);
    expect((screen.getByRole("combobox") as HTMLSelectElement).disabled).toBe(true);
  });

  it("勾选账户静音把账户 id 传给 setter", async () => {
    settingsMocks.accounts = [{ id: "acc-a", display_name: "A", email_address: "a@example.com" }];
    await openNotificationsTab();

    fireEvent.click(screen.getAllByRole("checkbox")[1]);

    expect(settingsMocks.toggleAccountMuted).toHaveBeenCalledWith("acc-a");
  });

  it("无账户时提示先添加账户，不渲染空列表", async () => {
    await openNotificationsTab();

    expect(screen.getByText("sidebar.addAccount")).toBeTruthy();
    // 只剩总开关一个复选框，静音区没有空行
    expect(screen.getAllByRole("checkbox")).toHaveLength(1);
  });
});

describe("标签管理", () => {
  async function openLabelsTab() {
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.labels"));
  }

  it("进入标签页时重新拉取标签，避免显示其他窗口改过的旧数据", async () => {
    await openLabelsTab();

    expect(settingsMocks.loadLabels).toHaveBeenCalled();
    expect(screen.getByText("settings.labelsEmpty")).toBeTruthy();
  });

  it("输入名称点加号即用默认色新建标签", async () => {
    settingsMocks.saveLabel.mockResolvedValue(true);
    await openLabelsTab();

    fireEvent.change(screen.getByPlaceholderText("settings.labelNamePlaceholder"), {
      target: { value: "客户" },
    });
    fireEvent.click(screen.getByText("+"));

    expect(settingsMocks.saveLabel).toHaveBeenCalledWith(
      expect.objectContaining({ name: "客户", color: "#4a90d9" })
    );
  });

  it("改名后失焦保存新名称，清空则回落到原名不提交", async () => {
    settingsMocks.labels = [{ id: "l-1", name: "工作", color: "#4a90d9" }];
    await openLabelsTab();

    const input = screen.getByDisplayValue("工作");
    fireEvent.change(input, { target: { value: "工作项目" } });
    fireEvent.blur(input);
    expect(settingsMocks.saveLabel).toHaveBeenCalledWith({
      id: "l-1",
      name: "工作项目",
      color: "#4a90d9",
    });

    settingsMocks.saveLabel.mockClear();
    fireEvent.change(input, { target: { value: "   " } });
    fireEvent.blur(input);
    // 空名称会被后端拒绝，前端直接回落原名、不发请求
    expect(settingsMocks.saveLabel).not.toHaveBeenCalled();
    expect((input as HTMLInputElement).value).toBe("工作");
  });
});

describe("虚拟文件夹管理", () => {
  async function openVirtualFoldersTab() {
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.virtualFolders"));
  }

  it("进入虚拟文件夹页时重新拉取列表，空态给出新建入口", async () => {
    await openVirtualFoldersTab();

    expect(settingsMocks.loadVirtualFolders).toHaveBeenCalled();
    expect(screen.getByText("settings.virtualFoldersEmpty")).toBeTruthy();
    expect(screen.getByText("+ settings.virtualFolderNew")).toBeTruthy();
  });

  it("勾选条件并保存时提交完整条件对象", async () => {
    settingsMocks.saveVirtualFolder.mockResolvedValue(true);
    await openVirtualFoldersTab();

    fireEvent.click(screen.getByText("+ settings.virtualFolderNew"));
    fireEvent.change(screen.getByPlaceholderText("settings.virtualFolderNamePlaceholder"), {
      target: { value: "未读附件" },
    });
    fireEvent.click(screen.getByLabelText("settings.virtualFolderInboxOnly"));
    fireEvent.click(screen.getByLabelText("settings.virtualFolderUnreadOnly"));
    fireEvent.click(screen.getByText("settings.virtualFolderSave"));

    expect(settingsMocks.saveVirtualFolder).toHaveBeenCalledWith(
      expect.objectContaining({
        name: "未读附件",
        account_id: null,
        inbox_only: true,
        unread_only: true,
        flagged_only: false,
        has_attachments_only: false,
        label_id: null,
        keyword: "",
      })
    );
  });

  it("名称为空时保存按钮禁用，不提交", async () => {
    await openVirtualFoldersTab();

    fireEvent.click(screen.getByText("+ settings.virtualFolderNew"));
    const save = screen.getByText("settings.virtualFolderSave") as HTMLButtonElement;
    expect(save.disabled).toBe(true);
    fireEvent.click(save);
    expect(settingsMocks.saveVirtualFolder).not.toHaveBeenCalled();
  });

  it("已有视图点删除直接调用删除，不误触发编辑", async () => {
    settingsMocks.virtualFolders = [
      {
        id: "vf-1",
        name: "未读附件",
        account_id: null,
        inbox_only: true,
        unread_only: true,
        flagged_only: false,
        has_attachments_only: false,
        label_id: null,
        keyword: "",
      },
    ];
    await openVirtualFoldersTab();

    fireEvent.click(screen.getByTitle("settings.virtualFolderDelete"));

    expect(settingsMocks.deleteVirtualFolder).toHaveBeenCalledWith("vf-1");
  });
});

describe("自定义主题", () => {
  async function openAppearanceTab() {
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.appearance"));
  }

  it("导入合法主题文件后交给 store 并提示成功", async () => {
    settingsMocks.openDialog.mockResolvedValue("C:\\theme.json");
    routeInvoke({
      read_theme_file: () =>
        JSON.stringify({ name: "Solarized", mode: "dark", colors: { bg: "#002B36", text: "#FFF" } }),
    });
    settingsMocks.addCustomTheme.mockReturnValue("theme-1");
    await openAppearanceTab();

    fireEvent.click(screen.getByText("settings.importTheme"));

    await waitFor(() =>
      expect(settingsMocks.addCustomTheme).toHaveBeenCalledWith({
        name: "Solarized",
        mode: "dark",
        // 三位色值必须在这里就被补成六位，否则同一颜色会在持久化里存成两种写法
        colors: { bg: "#002b36", text: "#ffffff" },
      })
    );
    expect(await screen.findByText("settings.themeImported")).toBeTruthy();
  });

  it("非法 JSON 提示具体原因且不写入 store", async () => {
    settingsMocks.openDialog.mockResolvedValue("C:\\theme.json");
    routeInvoke({ read_theme_file: () => "{broken" });
    await openAppearanceTab();

    fireEvent.click(screen.getByText("settings.importTheme"));

    expect(await screen.findByText("settings.themeIssue.invalidJson")).toBeTruthy();
    expect(settingsMocks.addCustomTheme).not.toHaveBeenCalled();
  });

  it("读文件失败按机器码区分提示", async () => {
    settingsMocks.openDialog.mockResolvedValue("C:\\theme.json");
    routeInvoke({
      read_theme_file: () => {
        throw new Error("theme_file_not_found");
      },
    });
    await openAppearanceTab();

    fireEvent.click(screen.getByText("settings.importTheme"));

    expect(await screen.findByText("settings.themeFileNotFound")).toBeTruthy();
    expect(settingsMocks.addCustomTheme).not.toHaveBeenCalled();
  });

  it("取消选择文件时什么都不做", async () => {
    settingsMocks.openDialog.mockResolvedValue(null);
    routeInvoke({});
    await openAppearanceTab();

    fireEvent.click(screen.getByText("settings.importTheme"));

    // 只看主题文件读取：弹窗挂载时还会查小组件开关，与本用例无关
    await waitFor(() => expect(invokeMock).not.toHaveBeenCalledWith("read_theme_file", expect.anything()));
    expect(settingsMocks.addCustomTheme).not.toHaveBeenCalled();
  });

  it("选中已导入的主题时调用 setActiveCustomTheme", async () => {
    settingsMocks.customThemes = [{ id: "theme-1", name: "Solarized" }];
    await openAppearanceTab();

    const selects = screen.getAllByRole("combobox");
    // 外观页下拉框顺序：语言、内置主题、自定义主题、视图模式、列表密度
    fireEvent.change(selects[2], { target: { value: "theme-1" } });

    expect(settingsMocks.setActiveCustomTheme).toHaveBeenCalledWith("theme-1");
  });

  it("切回内置主题时同时清空自定义主题选择", async () => {
    await openAppearanceTab();

    fireEvent.change(screen.getAllByRole("combobox")[1], { target: { value: "dark" } });

    // 只改 theme 不清 activeCustomThemeId 的话，下拉框点了不会有任何视觉变化
    expect(settingsMocks.setActiveCustomTheme).toHaveBeenCalledWith(null);
  });
});

describe("远程图片策略设置", () => {
  async function openRemoteImagesTab() {
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.remoteImages"));
  }

  it("切换全局档位调用对应 setter", async () => {
    await openRemoteImagesTab();

    fireEvent.change(screen.getByRole("combobox"), { target: { value: "block" } });

    expect(settingsMocks.setRemoteImagesPolicy).toHaveBeenCalledWith("block");
  });

  it("无记忆时显示空态", async () => {
    await openRemoteImagesTab();

    expect(screen.getByText("settings.remoteImagesEmpty")).toBeTruthy();
  });

  it("记忆列表展示地址与策略，删除按地址回调", async () => {
    settingsMocks.remoteImageSenders = [
      { address: "tracker@example.com", policy: "block" },
      { address: "friend@example.com", policy: "allow" },
    ];
    await openRemoteImagesTab();

    expect(screen.getByText("tracker@example.com")).toBeTruthy();
    expect(screen.getByText("settings.remoteImagesBlocked")).toBeTruthy();
    expect(screen.getByText("friend@example.com")).toBeTruthy();
    expect(screen.getByText("settings.remoteImagesAllow")).toBeTruthy();

    fireEvent.click(screen.getAllByTitle("settings.remoteImagesForget")[0]);

    // 按地址精确删除：删错一条会让另一个发件人的图片策略意外失效
    expect(settingsMocks.clearRemoteImageSender).toHaveBeenCalledWith("tracker@example.com");
  });
});

describe("规则管理", () => {
  async function openRulesTab() {
    settingsMocks.accounts = [{ id: "acc-a", display_name: "A", email_address: "a@example.com" }];
    settingsMocks.labels = [{ id: "l-1", name: "工作", color: "#4a90d9" }];
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.rules"));
  }

  it("多条件全部填值后保存，提交完整条件数组", async () => {
    settingsMocks.saveRule.mockResolvedValue(undefined);
    await openRulesTab();

    const inputs = () => screen.getAllByPlaceholderText("settings.ruleValuePlaceholder");
    fireEvent.change(inputs()[0], { target: { value: "  账单  " } });
    fireEvent.click(screen.getByText(`+ settings.ruleConditionAdd`));
    await waitFor(() => expect(inputs()).toHaveLength(2));
    fireEvent.change(inputs()[1], { target: { value: "billing@example.com" } });

    fireEvent.click(screen.getByText("+"));

    expect(settingsMocks.saveRule).toHaveBeenCalledWith(
      expect.objectContaining({
        account_id: "acc-a",
        action: "mark-read",
        enabled: true,
        conditions: [
          { field: "subject", operator: "contains", value: "账单" },
          { field: "subject", operator: "contains", value: "billing@example.com" },
        ],
      })
    );
  });

  it("任一条件值为空时保存按钮禁用，不提交空条件规则", async () => {
    await openRulesTab();

    fireEvent.click(screen.getByText(`+ settings.ruleConditionAdd`));
    fireEvent.change(screen.getAllByPlaceholderText("settings.ruleValuePlaceholder")[0], {
      target: { value: "账单" },
    });

    // 第二条条件还是空值：空条件在后端等于「永不命中」，提交出去只会让用户以为规则生效了
    const save = screen.getByText("+") as HTMLButtonElement;
    expect(save.disabled).toBe(true);
    fireEvent.click(save);
    expect(settingsMocks.saveRule).not.toHaveBeenCalled();
  });

  it("打标签动作展示标签下拉，保存标签 id 作为 action_value", async () => {
    settingsMocks.saveRule.mockResolvedValue(undefined);
    await openRulesTab();

    fireEvent.change(screen.getAllByPlaceholderText("settings.ruleValuePlaceholder")[0], {
      target: { value: "周报" },
    });
    const selects = screen.getAllByRole("combobox") as HTMLSelectElement[];
    fireEvent.change(selects[3], { target: { value: "add-label" } });
    const labelSelect = screen.getAllByRole("combobox")[4] as HTMLSelectElement;
    await waitFor(() => expect(labelSelect.value).toBe(""));
    fireEvent.change(labelSelect, { target: { value: "l-1" } });

    fireEvent.click(screen.getByText("+"));

    expect(settingsMocks.saveRule).toHaveBeenCalledWith(
      expect.objectContaining({ action: "add-label", action_value: "l-1" })
    );
  });

  it("规则列表按「且」拼接多条件，并显示标签名", async () => {
    settingsMocks.listRules.mockResolvedValue([
      {
        id: "r-1",
        account_id: "acc-a",
        conditions: [
          { field: "subject", operator: "contains", value: "账单" },
          { field: "from", operator: "equals", value: "billing@example.com" },
        ],
        action: "add-label",
        action_value: "l-1",
        enabled: true,
      },
    ]);
    await openRulesTab();

    const summary = await screen.findByText(
      (text) =>
        text.includes("settings.ruleField.subject settings.ruleOp.contains \"账单\"") &&
        text.includes("settings.ruleConditionsAnd") &&
        text.includes("settings.ruleField.from settings.ruleOp.equals") &&
        text.includes("工作")
    );
    expect(summary.textContent).toContain("settings.ruleAction.add-label");
  });
});

describe("休假自动回复设置", () => {
  async function openAutoReplyTab() {
    settingsMocks.accounts = [{ id: "acc-a", display_name: "A", email_address: "a@example.com" }];
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.autoReplyTab"));
  }

  it("进入页面时回填已保存的开关、正文与时间窗", async () => {
    const startAt = "2026-03-01T04:00:00.000Z";
    const endAt = "2026-03-10T12:00:00.000Z";
    settingsMocks.getAutoReplyConfig.mockResolvedValue({
      account_id: "acc-a",
      enabled: true,
      subject: "已收到：{subject}",
      body: "我在休假",
      start_at: startAt,
      end_at: endAt,
    });
    await openAutoReplyTab();

    const checkbox = (await screen.findByRole("checkbox")) as HTMLInputElement;
    await waitFor(() => expect(checkbox.checked).toBe(true));

    const body = screen.getByPlaceholderText("settings.autoReply.bodyPlaceholder") as HTMLTextAreaElement;
    await waitFor(() => expect(body.value).toBe("我在休假"));

    const subject = screen.getByPlaceholderText("settings.autoReply.subjectPlaceholder") as HTMLInputElement;
    expect(subject.value).toBe("已收到：{subject}");

    // datetime-local 只能显示本地时间，回填后按本地时区解析必须还原成同一时刻
    const timeInputs = screen.getAllByDisplayValue(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/) as HTMLInputElement[];
    expect(timeInputs).toHaveLength(2);
    expect(new Date(timeInputs[0].value).getTime()).toBe(new Date(startAt).getTime());
    expect(new Date(timeInputs[1].value).getTime()).toBe(new Date(endAt).getTime());
  });

  it("从未配置时按关闭状态展示，不显示上次账户的残留值", async () => {
    settingsMocks.getAutoReplyConfig.mockResolvedValue({
      account_id: "acc-a",
      enabled: false,
      subject: "",
      body: "",
      start_at: null,
      end_at: null,
    });
    await openAutoReplyTab();

    const checkbox = (await screen.findByRole("checkbox")) as HTMLInputElement;
    await waitFor(() => expect(checkbox.checked).toBe(false));
    const body = screen.getByPlaceholderText("settings.autoReply.bodyPlaceholder") as HTMLTextAreaElement;
    expect(body.value).toBe("");
  });

  it("保存时带上当前账户 id 与填写的内容，时间窗清空即 null", async () => {
    settingsMocks.getAutoReplyConfig.mockResolvedValue({
      account_id: "acc-a",
      enabled: false,
      subject: "",
      body: "",
      start_at: null,
      end_at: null,
    });
    settingsMocks.saveAutoReplyConfig.mockResolvedValue(true);
    await openAutoReplyTab();

    fireEvent.click(await screen.findByRole("checkbox"));
    fireEvent.change(screen.getByPlaceholderText("settings.autoReply.bodyPlaceholder"), {
      target: { value: "  外出中，回复可能延迟  " },
    });
    fireEvent.click(screen.getByText("settings.autoReply.save"));

    expect(settingsMocks.saveAutoReplyConfig).toHaveBeenCalledWith({
      account_id: "acc-a",
      enabled: true,
      subject: "",
      body: "  外出中，回复可能延迟  ",
      start_at: null,
      end_at: null,
    });
  });
});

describe("AI 助手设置", () => {
  async function openAiTab() {
    render(<SettingsDialog onClose={vi.fn()} />);
    fireEvent.click(await screen.findByText("settings.aiTab"));
  }

  it("进入页面时回填已保存的地址、模型与密钥", async () => {
    settingsMocks.getAiConfig.mockResolvedValue({
      enabled: true,
      base_url: "https://api.deepseek.com",
      model: "deepseek-chat",
      api_key: "sk-abc",
    });
    await openAiTab();

    const checkbox = (await screen.findByRole("checkbox")) as HTMLInputElement;
    await waitFor(() => expect(checkbox.checked).toBe(true));
    expect((screen.getByPlaceholderText("settings.ai.baseUrlPlaceholder") as HTMLInputElement).value)
      .toBe("https://api.deepseek.com");
    expect((screen.getByPlaceholderText("settings.ai.modelPlaceholder") as HTMLInputElement).value)
      .toBe("deepseek-chat");
    expect((screen.getByPlaceholderText("settings.ai.apiKeyPlaceholder") as HTMLInputElement).value)
      .toBe("sk-abc");
  });

  it("保存时提交当前填写的四项配置", async () => {
    settingsMocks.saveAiConfig.mockResolvedValue(true);
    await openAiTab();

    fireEvent.click(await screen.findByRole("checkbox"));
    fireEvent.change(screen.getByPlaceholderText("settings.ai.baseUrlPlaceholder"), {
      target: { value: "  http://localhost:11434  " },
    });
    fireEvent.change(screen.getByPlaceholderText("settings.ai.modelPlaceholder"), {
      target: { value: "qwen2.5" },
    });
    fireEvent.click(screen.getByText("settings.ai.save"));

    // 地址原样提交，归一化与校验都交给后端，界面不做静默改写
    expect(settingsMocks.saveAiConfig).toHaveBeenCalledWith({
      enabled: true,
      base_url: "  http://localhost:11434  ",
      model: "qwen2.5",
      api_key: "",
    });
  });
});