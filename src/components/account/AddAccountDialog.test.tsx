import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, cleanup, fireEvent } from "@testing-library/react";
import { AddAccountDialog } from "./AddAccountDialog";

const mocks = vi.hoisted(() => ({
  addAccount: vi.fn(),
  connectAndLoadFolders: vi.fn(),
  openUrl: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: mocks.openUrl }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: { minutes?: number }) =>
      opts?.minutes !== undefined ? `${key}:${opts.minutes}` : key,
  }),
}));
vi.mock("../../stores/mailStore", () => ({
  useMailStore: () => ({
    addAccount: mocks.addAccount,
    connectAndLoadFolders: mocks.connectAndLoadFolders,
  }),
}));

import { invoke } from "@tauri-apps/api/core";

const invokeMock = vi.mocked(invoke);

const CLIENT_ID_PLACEHOLDER = "00000000-0000-0000-0000-000000000000";

const presets = [
  {
    name: "Outlook / Hotmail",
    account_type: "outlook",
    imap_host: "outlook.office365.com",
    imap_port: 993,
    smtp_host: "smtp.office365.com",
    smtp_port: 587,
    auth_type: "oauth2",
    oauth_provider: "microsoft",
  },
  {
    name: "Exchange / Microsoft 365",
    account_type: "exchange",
    imap_host: "outlook.office365.com",
    imap_port: 993,
    smtp_host: "smtp.office365.com",
    smtp_port: 587,
    auth_type: "oauth2",
    oauth_provider: "microsoft",
  },
  {
    name: "Gmail",
    account_type: "gmail",
    imap_host: "imap.gmail.com",
    imap_port: 993,
    smtp_host: "smtp.gmail.com",
    smtp_port: 465,
    auth_type: "oauth2",
    oauth_provider: "google",
  },
  {
    name: "QQ Mail",
    account_type: "qq",
    imap_host: "imap.qq.com",
    imap_port: 993,
    smtp_host: "smtp.qq.com",
    smtp_port: 465,
    auth_type: "password",
    oauth_provider: null,
  },
];

const microsoftAccount = {
  id: "acc-outlook",
  display_name: "User",
  email_address: "user@outlook.com",
  account_type: "outlook",
  imap_host: "outlook.office365.com",
  imap_port: 993,
  smtp_host: "smtp.office365.com",
  smtp_port: 587,
  username: "user@outlook.com",
  password: "",
  use_ssl: true,
  auth_type: "oauth2",
  refresh_token: "rt",
};

const deviceCodeInfo = {
  device_code: "device-code-secret",
  user_code: "ABCD1234",
  verification_uri: "https://microsoft.com/devicelogin",
  expires_in: 900,
  interval: 1,
  message: null,
};

/** 按命令名分发 invoke，未声明的命令直接失败，避免测试里出现意料之外的调用 */
function routeInvoke(routes: Record<string, (args?: any) => unknown>) {
  invokeMock.mockImplementation(async (cmd: string, args?: any) => {
    const handler = routes[cmd];
    if (!handler) throw new Error(`unexpected command: ${cmd}`);
    return handler(args);
  });
}

const okTest = {
  imap_ok: true,
  imap_error: null,
  folder_count: 5,
  smtp_ok: true,
  smtp_error: null,
};

beforeEach(() => {
  vi.clearAllMocks();
  routeInvoke({ get_provider_presets: () => presets });
});

afterEach(() => {
  cleanup();
});

describe("添加账户的服务商分支", () => {
  it("oauth2 服务商进入设备码授权步骤，不再展示密码表单", async () => {
    routeInvoke({ get_provider_presets: () => presets, get_oauth_client_id: () => null });
    render(<AddAccountDialog onClose={vi.fn()} />);

    fireEvent.click(await screen.findByText("Outlook / Hotmail"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("get_oauth_client_id", { provider: "microsoft" })
    );
    expect(screen.getByText("account.oauthTitle")).toBeTruthy();
    // 密码流程的邮箱输入框不应出现，否则说明又退回了密码登录
    expect(screen.queryByPlaceholderText("name@example.com")).toBeNull();
    expect(document.querySelector("input[type=password]")).toBeNull();
  });

  it("密码服务商仍走密码表单，不读取 client_id", async () => {
    render(<AddAccountDialog onClose={vi.fn()} />);

    fireEvent.click(await screen.findByText("QQ Mail"));

    expect(document.querySelector("input[type=password]")).not.toBeNull();
    expect(screen.getByText("account.qqAuthCodeHint")).toBeTruthy();
    expect(invokeMock).not.toHaveBeenCalledWith("get_oauth_client_id");
  });

  it("切换服务商时不沿用上一家的 client_id", async () => {
    // 微软已配置、Google 的读取迟迟不返回：切到 Gmail 后必须立刻回到「填 client_id」
    // 状态，不能先拿微软的 client_id 显示授权按钮，否则用户会用错身份发起授权
    routeInvoke({
      get_provider_presets: () => presets,
      get_oauth_client_id: (args: { provider: string }) =>
        args.provider === "microsoft" ? "ms-client" : new Promise<string | null>(() => {}),
    });
    render(<AddAccountDialog onClose={vi.fn()} />);

    fireEvent.click(await screen.findByText("Outlook / Hotmail"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("get_oauth_client_id", { provider: "microsoft" })
    );
    // 微软已配置，直接显示授权按钮、不显示输入框
    expect(await screen.findByText("account.oauthStart")).toBeTruthy();
    expect(screen.queryByPlaceholderText(CLIENT_ID_PLACEHOLDER)).toBeNull();

    fireEvent.click(screen.getByText("account.cancel"));
    fireEvent.click(await screen.findByText("Gmail"));

    // Google 那份还没读回来，此刻必须已经是「未配置」形态
    expect(invokeMock).toHaveBeenCalledWith("get_oauth_client_id", { provider: "google" });
    expect(screen.getByPlaceholderText(CLIENT_ID_PLACEHOLDER)).toBeTruthy();
    expect(screen.queryByText("account.oauthStartGoogle")).toBeNull();
  });

  it("未配置 client_id 时先保存，保存后出现授权按钮", async () => {
    routeInvoke({
      get_provider_presets: () => presets,
      get_oauth_client_id: () => null,
      set_oauth_client_id: () => null,
    });
    render(<AddAccountDialog onClose={vi.fn()} />);

    fireEvent.click(await screen.findByText("Outlook / Hotmail"));
    const input = await screen.findByPlaceholderText(CLIENT_ID_PLACEHOLDER);
    fireEvent.change(input, { target: { value: "  client-abc  " } });

    fireEvent.click(screen.getByText("account.oauthClientIdSave"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("set_oauth_client_id", {
        provider: "microsoft",
        clientId: "client-abc",
      })
    );
    expect(screen.queryByPlaceholderText(CLIENT_ID_PLACEHOLDER)).toBeNull();
    expect(screen.getByText("account.oauthStart")).toBeTruthy();
  });
});

describe("设备码授权闭环", () => {
  it("轮询到授权成功后建账户、验证收发、保存并关闭对话框", async () => {
    let polls = 0;
    routeInvoke({
      get_provider_presets: () => presets,
      get_oauth_client_id: () => "client-abc",
      oauth_device_code_start: () => deviceCodeInfo,
      // 第一次仍未授权，第二次授权完成，覆盖 pending → success 两条分支
      oauth_device_code_poll: () => {
        polls += 1;
        return polls === 1
          ? { status: "pending" }
          : {
              status: "success",
              refresh_token: "rt",
              access_token: "at",
              expires_in: 3600,
              email: "user@outlook.com",
              display_name: "User",
            };
      },
      add_microsoft_account: () => microsoftAccount,
      test_account_connection: () => okTest,
    });

    const onClose = vi.fn();
    render(<AddAccountDialog onClose={onClose} />);

    fireEvent.click(await screen.findByText("Outlook / Hotmail"));
    fireEvent.click(await screen.findByText("account.oauthStart"));

    // 用户码要展示出来，且轮询用 device_code 而不是用户码
    expect(await screen.findByText("ABCD1234")).toBeTruthy();

    await waitFor(
      () =>
        expect(invokeMock).toHaveBeenCalledWith("add_microsoft_account", {
          email: "user@outlook.com",
          refreshToken: "rt",
          displayName: "User",
          username: null,
        }),
      { timeout: 5000 }
    );
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("oauth_device_code_poll", {
        provider: "microsoft",
        deviceCode: "device-code-secret",
      })
    );

    await waitFor(() => expect(mocks.addAccount).toHaveBeenCalledTimes(1));
    expect(mocks.addAccount.mock.calls[0][0]).toMatchObject({
      email_address: "user@outlook.com",
      auth_type: "oauth2",
    });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("选择 Exchange 预设时走 add_exchange_account 命令并如实落库", async () => {
    const exchangeAccount = {
      ...microsoftAccount,
      id: "acc-exchange",
      email_address: "me@contoso.com",
      account_type: "exchange",
      display_name: "Contoso",
    };
    routeInvoke({
      get_provider_presets: () => presets,
      get_oauth_client_id: () => "client-abc",
      oauth_device_code_start: () => deviceCodeInfo,
      oauth_device_code_poll: () => ({
        status: "success",
        refresh_token: "rt",
        access_token: "at",
        expires_in: 3600,
        email: "me@contoso.com",
        display_name: "Contoso",
      }),
      add_exchange_account: () => exchangeAccount,
      test_account_connection: () => okTest,
    });

    const onClose = vi.fn();
    render(<AddAccountDialog onClose={onClose} />);

    fireEvent.click(await screen.findByText("Exchange / Microsoft 365"));
    fireEvent.click(await screen.findByText("account.oauthStart"));

    await waitFor(
      () =>
        expect(invokeMock).toHaveBeenCalledWith("add_exchange_account", {
          email: "me@contoso.com",
          refreshToken: "rt",
          displayName: "Contoso",
          username: null,
        }),
      { timeout: 5000 }
    );
    await waitFor(() => expect(mocks.addAccount).toHaveBeenCalledTimes(1));
    expect(mocks.addAccount.mock.calls[0][0]).toMatchObject({
      email_address: "me@contoso.com",
      account_type: "exchange",
    });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("Gmail 走 Google 授权链路：按 google 取 client_id 并建 Gmail 账户", async () => {
    const gmailAccount = {
      ...microsoftAccount,
      id: "acc-gmail",
      email_address: "me@gmail.com",
      account_type: "gmail",
      imap_host: "imap.gmail.com",
      smtp_host: "smtp.gmail.com",
      smtp_port: 465,
    };
    routeInvoke({
      get_provider_presets: () => presets,
      get_oauth_client_id: () => "google-client",
      oauth_device_code_start: () => deviceCodeInfo,
      oauth_device_code_poll: () => ({
        status: "success",
        refresh_token: "rt-google",
        access_token: "at",
        expires_in: 3600,
        email: "me@gmail.com",
        display_name: null,
      }),
      add_gmail_oauth_account: () => gmailAccount,
      test_account_connection: () => okTest,
    });

    const onClose = vi.fn();
    render(<AddAccountDialog onClose={onClose} />);

    fireEvent.click(await screen.findByText("Gmail"));
    expect(screen.getByText("account.oauthTitleGmail")).toBeTruthy();
    // 服务商不同，client_id 必须按 google 取，不能复用微软那份
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("get_oauth_client_id", { provider: "google" })
    );

    fireEvent.click(await screen.findByText("account.oauthStartGoogle"));

    await waitFor(
      () =>
        expect(invokeMock).toHaveBeenCalledWith("add_gmail_oauth_account", {
          email: "me@gmail.com",
          refreshToken: "rt-google",
          displayName: "me@gmail.com",
          username: null,
        }),
      { timeout: 5000 }
    );
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("oauth_device_code_poll", {
        provider: "google",
        deviceCode: "device-code-secret",
      })
    );
    await waitFor(() => expect(mocks.addAccount).toHaveBeenCalledTimes(1));
    expect(mocks.addAccount.mock.calls[0][0]).toMatchObject({
      account_type: "gmail",
      auth_type: "oauth2",
    });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("连接测试未通过时不保存，可重试验证后保存", async () => {
    routeInvoke({
      get_provider_presets: () => presets,
      get_oauth_client_id: () => "client-abc",
      oauth_device_code_start: () => deviceCodeInfo,
      oauth_device_code_poll: () => ({
        status: "success",
        refresh_token: "rt",
        access_token: "at",
        expires_in: 3600,
        email: "user@outlook.com",
        display_name: null,
      }),
      add_microsoft_account: () => microsoftAccount,
      test_account_connection: () => ({ ...okTest, smtp_ok: false, smtp_error: "535 auth failed" }),
    });

    const onClose = vi.fn();
    render(<AddAccountDialog onClose={onClose} />);

    fireEvent.click(await screen.findByText("Outlook / Hotmail"));
    fireEvent.click(await screen.findByText("account.oauthStart"));

    await waitFor(() => expect(screen.getByText("account.oauthTestFailed")).toBeTruthy(), {
      timeout: 5000,
    });
    expect(screen.getByText("535 auth failed")).toBeTruthy();
    expect(mocks.addAccount).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();

    // 重试时后端返回通过，这次才应落库并关闭
    routeInvoke({
      test_account_connection: () => okTest,
    });
    fireEvent.click(screen.getByText("account.oauthRetryTest"));

    await waitFor(() => expect(mocks.addAccount).toHaveBeenCalledTimes(1));
    expect(mocks.addAccount.mock.calls[0][0]).toMatchObject({ id: "acc-outlook" });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("填了共享地址时以共享地址作发件地址、token 邮箱作登录身份", async () => {
    routeInvoke({
      get_provider_presets: () => presets,
      get_oauth_client_id: () => "client-abc",
      oauth_device_code_start: () => deviceCodeInfo,
      oauth_device_code_poll: () => ({
        status: "success",
        refresh_token: "rt",
        access_token: "at",
        expires_in: 3600,
        email: "me@contoso.com",
        display_name: "Me",
      }),
      add_exchange_account: () => ({
        ...microsoftAccount,
        email_address: "shared@contoso.com",
        username: "me@contoso.com",
      }),
      test_account_connection: () => okTest,
    });

    const onClose = vi.fn();
    render(<AddAccountDialog onClose={onClose} />);

    fireEvent.click(await screen.findByText("Exchange / Microsoft 365"));
    fireEvent.change(screen.getByPlaceholderText("shared@company.com"), {
      target: { value: "  shared@contoso.com  " },
    });
    fireEvent.click(await screen.findByText("account.oauthStart"));

    await waitFor(
      () =>
        expect(invokeMock).toHaveBeenCalledWith("add_exchange_account", {
          email: "shared@contoso.com",
          refreshToken: "rt",
          displayName: "Me",
          username: "me@contoso.com",
        }),
      { timeout: 5000 }
    );
    await waitFor(() => expect(mocks.addAccount).toHaveBeenCalledTimes(1));
    expect(mocks.addAccount.mock.calls[0][0]).toMatchObject({
      email_address: "shared@contoso.com",
      username: "me@contoso.com",
    });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });
});

describe("自定义账户的登录用户名", () => {
  const customAccount = {
    ...microsoftAccount,
    id: "acc-custom",
    account_type: "imap",
    auth_type: "password",
    refresh_token: null,
  };

  it("登录用户名留空时传 null，由后端回退为邮箱地址", async () => {
    routeInvoke({
      get_provider_presets: () => presets,
      add_custom_account: () => customAccount,
      test_account_connection: () => okTest,
    });
    render(<AddAccountDialog onClose={vi.fn()} />);

    fireEvent.click(await screen.findByText("account.custom"));
    fireEvent.change(screen.getByLabelText("account.email"), { target: { value: "me@company.com" } });
    fireEvent.change(screen.getByLabelText("account.password"), { target: { value: "pwd" } });
    fireEvent.change(screen.getByLabelText("account.imapHost"), { target: { value: "mail.company.com" } });
    fireEvent.change(screen.getByLabelText("account.smtpHost"), { target: { value: "mail.company.com" } });
    fireEvent.click(screen.getByText("account.testConnection"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith(
        "add_custom_account",
        expect.objectContaining({ email: "me@company.com", username: null })
      )
    );
  });

  it("填了登录用户名时原样传给后端，邮箱地址与登录身份分离", async () => {
    routeInvoke({
      get_provider_presets: () => presets,
      add_custom_account: () => customAccount,
      test_account_connection: () => okTest,
    });
    render(<AddAccountDialog onClose={vi.fn()} />);

    fireEvent.click(await screen.findByText("account.custom"));
    fireEvent.change(screen.getByLabelText("account.email"), { target: { value: "shared@company.com" } });
    fireEvent.change(screen.getByLabelText("account.password"), { target: { value: "pwd" } });
    fireEvent.change(screen.getByLabelText("account.loginUsername"), {
      target: { value: "  me@company.com  " },
    });
    fireEvent.change(screen.getByLabelText("account.imapHost"), { target: { value: "mail.company.com" } });
    fireEvent.change(screen.getByLabelText("account.smtpHost"), { target: { value: "mail.company.com" } });
    fireEvent.click(screen.getByText("account.testConnection"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith(
        "add_custom_account",
        expect.objectContaining({ email: "shared@company.com", username: "me@company.com" })
      )
    );
  });
});

describe("自定义 POP3 账户", () => {
  const pop3Account = {
    ...microsoftAccount,
    id: "acc-pop3",
    account_type: "pop3",
    auth_type: "password",
    refresh_token: null,
  };

  it("收信走 POP3、发信走 SMTP，两组主机端口分别传给 add_pop3_account", async () => {
    routeInvoke({
      get_provider_presets: () => presets,
      add_pop3_account: () => pop3Account,
      test_account_connection: () => okTest,
    });
    render(<AddAccountDialog onClose={vi.fn()} />);

    fireEvent.click(await screen.findByText("account.pop3"));
    fireEvent.change(screen.getByLabelText("account.email"), { target: { value: "me@company.com" } });
    fireEvent.change(screen.getByLabelText("account.password"), { target: { value: "pwd" } });
    fireEvent.change(screen.getByLabelText("account.pop3Host"), { target: { value: "pop3.company.com" } });
    fireEvent.change(screen.getByLabelText("account.smtpHost"), { target: { value: "smtp.company.com" } });
    fireEvent.click(screen.getByText("account.testConnection"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith(
        "add_pop3_account",
        expect.objectContaining({
          email: "me@company.com",
          pop3Host: "pop3.company.com",
          pop3Port: 995,
          smtpHost: "smtp.company.com",
          smtpPort: 465,
          username: null,
        })
      )
    );
  });

  it("未填 POP3 服务器时不能发起连接测试，避免拿 IMAP 端口去连 POP3", async () => {
    routeInvoke({
      get_provider_presets: () => presets,
      add_pop3_account: () => pop3Account,
      test_account_connection: () => okTest,
    });
    render(<AddAccountDialog onClose={vi.fn()} />);

    fireEvent.click(await screen.findByText("account.pop3"));
    fireEvent.change(screen.getByLabelText("account.email"), { target: { value: "me@company.com" } });
    fireEvent.change(screen.getByLabelText("account.password"), { target: { value: "pwd" } });
    fireEvent.change(screen.getByLabelText("account.smtpHost"), { target: { value: "smtp.company.com" } });

    const testBtn = screen.getByText("account.testConnection").closest("button") as HTMLButtonElement;
    expect(testBtn.disabled).toBe(true);
  });
});