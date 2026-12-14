import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, cleanup, fireEvent } from "@testing-library/react";
import { EditAccountDialog, parseAliases } from "./EditAccountDialog";
import type { MailAccount } from "../../stores/mailStore";

const mocks = vi.hoisted(() => ({
  updateAccount: vi.fn(),
  deleteAccount: vi.fn(),
  accounts: [] as MailAccount[],
  loadCardDavConfig: vi.fn(async () => null),
  saveCardDavConfig: vi.fn(async () => true),
  deleteCardDavConfig: vi.fn(async () => true),
  testCardDavConnection: vi.fn(async () => [] as string[]),
  syncCardDav: vi.fn(async () => null),
  listCardDavContacts: vi.fn(async () => []),
  saveCardDavContact: vi.fn(async () => null),
  deleteCardDavContact: vi.fn(async () => true),
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));
vi.mock("../../stores/mailStore", () => ({
  useMailStore: Object.assign(
    () => ({
      accounts: mocks.accounts,
      updateAccount: mocks.updateAccount,
      deleteAccount: mocks.deleteAccount,
      loadCardDavConfig: mocks.loadCardDavConfig,
      saveCardDavConfig: mocks.saveCardDavConfig,
      deleteCardDavConfig: mocks.deleteCardDavConfig,
      testCardDavConnection: mocks.testCardDavConnection,
      syncCardDav: mocks.syncCardDav,
      listCardDavContacts: mocks.listCardDavContacts,
      saveCardDavContact: mocks.saveCardDavContact,
      deleteCardDavContact: mocks.deleteCardDavContact,
    }),
    {
      // handleDelete 里用 getState() 判断账户是否真的被删掉，桩也要提供，否则删除路径会 TypeError
      getState: () => ({ accounts: mocks.accounts }),
    }
  ),
}));

function oauthAccount(): MailAccount {
  return {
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
    refresh_token: "rt-secret",
  };
}

function passwordAccount(): MailAccount {
  return {
    ...oauthAccount(),
    id: "acc-qq",
    email_address: "user@qq.com",
    account_type: "qq",
    auth_type: "password",
    password: "auth-code",
    refresh_token: null,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("编辑 OAuth2 账户", () => {
  it("隐藏密码输入框并提示该账户不使用密码", async () => {
    mocks.accounts = [oauthAccount()];
    render(<EditAccountDialog accountId="acc-outlook" onClose={vi.fn()} />);

    // 账户口令输入框是 .credentials-form 的直接子 label；地址簿口令在 .carddav-panel 里，需排除
    expect(document.querySelector(".credentials-form > label > input[type=password]")).toBeNull();
    expect(screen.getByText("account.oauthAccountHint")).toBeTruthy();
    // XOAUTH2 的登录身份就是 username，OAuth2 账户必须锁住这个输入框
    const usernameInput = screen.getByDisplayValue("user@outlook.com") as HTMLInputElement;
    expect(usernameInput.disabled).toBe(true);
  });

  it("保存时保留 refresh_token 与 auth_type，不被表单覆盖", async () => {
    mocks.accounts = [oauthAccount()];
    render(<EditAccountDialog accountId="acc-outlook" onClose={vi.fn()} />);

    fireEvent.change(screen.getByDisplayValue("User"), { target: { value: "新名字" } });
    fireEvent.click(screen.getByText("account.save"));

    await waitFor(() => expect(mocks.updateAccount).toHaveBeenCalledTimes(1));
    const saved = mocks.updateAccount.mock.calls[0][0] as MailAccount;
    expect(saved.display_name).toBe("新名字");
    // refresh_token 一旦被抹掉，下次收信就会退化成无凭据的 XOAUTH2，必须断言它还在
    expect(saved.refresh_token).toBe("rt-secret");
    expect(saved.auth_type).toBe("oauth2");
    expect(saved.password).toBe("");
  });

  it("密码账户仍展示密码输入框，且不显示 OAuth2 提示", async () => {
    mocks.accounts = [passwordAccount()];
    render(<EditAccountDialog accountId="acc-qq" onClose={vi.fn()} />);

    // 只取账户口令框，地址簿口令框也在页面上但不能算进来
    const passwordInput = document.querySelector(
      ".credentials-form > label > input[type=password]"
    ) as HTMLInputElement;
    expect(passwordInput).not.toBeNull();
    expect(passwordInput.value).toBe("auth-code");
    expect(screen.queryByText("account.oauthAccountHint")).toBeNull();
  });
});

describe("发送别名", () => {
  it("按逗号拆分，去空白与重复项，空段丢弃", () => {
    expect(parseAliases(" a@x.com , b@x.com ,, a@x.com ")).toEqual(["a@x.com", "b@x.com"]);
    expect(parseAliases("   ")).toEqual([]);
    expect(parseAliases("")).toEqual([]);
  });

  it("保存时把输入框里的别名写进账户，且保留未在表单里出现的字段", async () => {
    mocks.accounts = [passwordAccount()];
    render(<EditAccountDialog accountId="acc-qq" onClose={vi.fn()} />);

    fireEvent.change(screen.getByPlaceholderText("account.aliasesPlaceholder"), {
      target: { value: "sales@qq.com, support@qq.com" },
    });
    fireEvent.click(screen.getByText("account.save"));

    await waitFor(() => expect(mocks.updateAccount).toHaveBeenCalledTimes(1));
    const saved = mocks.updateAccount.mock.calls[0][0] as MailAccount;
    expect(saved.aliases).toEqual(["sales@qq.com", "support@qq.com"]);
    expect(saved.id).toBe("acc-qq");
    expect(saved.password).toBe("auth-code");
  });

  it("清空输入框后保存出空别名列表，不是 undefined", async () => {
    mocks.accounts = [{ ...passwordAccount(), aliases: ["sales@qq.com"] }];
    render(<EditAccountDialog accountId="acc-qq" onClose={vi.fn()} />);

    fireEvent.change(screen.getByDisplayValue("sales@qq.com"), { target: { value: "" } });
    fireEvent.click(screen.getByText("account.save"));

    await waitFor(() => expect(mocks.updateAccount).toHaveBeenCalledTimes(1));
    const saved = mocks.updateAccount.mock.calls[0][0] as MailAccount;
    expect(saved.aliases).toEqual([]);
  });
});