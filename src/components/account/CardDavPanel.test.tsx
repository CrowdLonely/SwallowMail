import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, cleanup, fireEvent } from "@testing-library/react";
import { CardDavPanel } from "./CardDavPanel";
import type { CardDavConfig, CardDavContact } from "../../stores/mailStore";

const mocks = vi.hoisted(() => ({
  loadCardDavConfig: vi.fn(),
  saveCardDavConfig: vi.fn(),
  deleteCardDavConfig: vi.fn(),
  testCardDavConnection: vi.fn(),
  syncCardDav: vi.fn(),
  listCardDavContacts: vi.fn(),
  saveCardDavContact: vi.fn(),
  deleteCardDavContact: vi.fn(),
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));
vi.mock("../../stores/mailStore", () => ({
  useMailStore: () => mocks,
}));

function config(overrides: Partial<CardDavConfig> = {}): CardDavConfig {
  return {
    account_id: "acc-1",
    base_url: "https://dav.example.com/addressbooks/user",
    book_url: "https://dav.example.com/addressbooks/user/contacts/",
    username: "dav-user",
    password: "secret",
    enabled: true,
    last_sync: "2026-03-04T05:06:07Z",
    ...overrides,
  };
}

function contact(overrides: Partial<CardDavContact> = {}): CardDavContact {
  return {
    account_id: "acc-1",
    href: "https://dav.example.com/addressbooks/user/contacts/a.vcf",
    uid: "uid-a",
    name: "张三",
    address: "zhangsan@example.com",
    etag: "\"e1\"",
    updated_at: "2026-03-04T05:06:07Z",
    ...overrides,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  mocks.loadCardDavConfig.mockResolvedValue(null);
  mocks.listCardDavContacts.mockResolvedValue([]);
  mocks.saveCardDavConfig.mockResolvedValue(true);
  mocks.deleteCardDavConfig.mockResolvedValue(true);
  mocks.testCardDavConnection.mockResolvedValue([]);
  mocks.syncCardDav.mockResolvedValue(null);
  mocks.saveCardDavContact.mockResolvedValue(null);
  mocks.deleteCardDavContact.mockResolvedValue(true);
});

afterEach(() => {
  cleanup();
});

describe("地址簿配置", () => {
  it("未配置时只显示配置区，不显示联系人区与解绑按钮", async () => {
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(mocks.loadCardDavConfig).toHaveBeenCalledWith("acc-1"));
    expect(screen.queryByText("carddav.contacts")).toBeNull();
    expect(screen.queryByText("carddav.unbind")).toBeNull();
  });

  it("已有配置时回填输入框、显示上次同步时间与联系人区", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    mocks.listCardDavContacts.mockResolvedValue([contact()]);
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByDisplayValue("dav-user")).toBeTruthy());
    expect(screen.getByDisplayValue("secret")).toBeTruthy();
    expect(screen.getByText("carddav.contacts")).toBeTruthy();
    expect(screen.getByText("carddav.unbind")).toBeTruthy();
    await waitFor(() => expect(screen.getByText("张三")).toBeTruthy());
  });

  it("测试连接成功时按发现数量提示，不落库", async () => {
    mocks.testCardDavConnection.mockResolvedValue(["https://dav.example.com/a/"]);
    render(<CardDavPanel accountId="acc-1" />);

    fireEvent.change(screen.getByPlaceholderText("carddav.serverUrlPlaceholder"), {
      target: { value: "https://dav.example.com/addressbooks/user" },
    });
    fireEvent.change(screen.getAllByRole("textbox")[1], { target: { value: "dav-user" } });
    fireEvent.click(screen.getByText("carddav.test"));

    await waitFor(() =>
      expect(mocks.testCardDavConnection).toHaveBeenCalledWith(
        "https://dav.example.com/addressbooks/user",
        "dav-user",
        ""
      )
    );
    await waitFor(() => expect(screen.getByText("carddav.testOk")).toBeTruthy());
    expect(mocks.saveCardDavConfig).not.toHaveBeenCalled();
  });

  it("测试连接失败时提示检查地址与口令", async () => {
    render(<CardDavPanel accountId="acc-1" />);

    fireEvent.change(screen.getByPlaceholderText("carddav.serverUrlPlaceholder"), {
      target: { value: "https://dav.example.com/bad" },
    });
    fireEvent.click(screen.getByText("carddav.test"));

    await waitFor(() => expect(screen.getByText("carddav.testFailed")).toBeTruthy());
  });

  it("改了服务器地址后保存会清空已发现的集合地址", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByDisplayValue(config().base_url)).toBeTruthy());
    fireEvent.change(screen.getByDisplayValue(config().base_url), {
      target: { value: "https://dav.example.com/addressbooks/other" },
    });
    fireEvent.click(screen.getByText("carddav.save"));

    await waitFor(() => expect(mocks.saveCardDavConfig).toHaveBeenCalledTimes(1));
    const saved = mocks.saveCardDavConfig.mock.calls[0][0] as CardDavConfig;
    expect(saved.base_url).toBe("https://dav.example.com/addressbooks/other");
    // 根地址变了还留着旧集合地址，同步会继续打在旧集合上，等于改配置无效
    expect(saved.book_url).toBe("");
  });

  it("地址不变时保存保留已发现的集合地址", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByDisplayValue(config().base_url)).toBeTruthy());
    fireEvent.click(screen.getByText("carddav.save"));

    await waitFor(() => expect(mocks.saveCardDavConfig).toHaveBeenCalledTimes(1));
    const saved = mocks.saveCardDavConfig.mock.calls[0][0] as CardDavConfig;
    expect(saved.book_url).toBe(config().book_url);
  });

  it("解绑确认后清空表单与联系人列表", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    mocks.listCardDavContacts.mockResolvedValue([contact()]);
    const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(true);
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByText("carddav.unbind")).toBeTruthy());
    fireEvent.click(screen.getByText("carddav.unbind"));

    await waitFor(() => expect(mocks.deleteCardDavConfig).toHaveBeenCalledWith("acc-1"));
    await waitFor(() => expect(screen.queryByText("carddav.contacts")).toBeNull());
    expect(screen.getByText("carddav.unbound")).toBeTruthy();
    confirmSpy.mockRestore();
  });

  it("解绑被取消时不调用后端", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(false);
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByText("carddav.unbind")).toBeTruthy());
    fireEvent.click(screen.getByText("carddav.unbind"));

    expect(mocks.deleteCardDavConfig).not.toHaveBeenCalled();
    confirmSpy.mockRestore();
  });
});

describe("联系人维护", () => {
  it("立即同步成功后刷新联系人列表", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    mocks.listCardDavContacts.mockResolvedValueOnce([]).mockResolvedValueOnce([contact()]);
    mocks.syncCardDav.mockResolvedValue({
      book_url: config().book_url,
      contacts: 1,
      skipped: 0,
      last_sync: "2026-03-04T06:00:00Z",
    });
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByText("carddav.syncNow")).toBeTruthy());
    fireEvent.click(screen.getByText("carddav.syncNow"));

    await waitFor(() => expect(mocks.syncCardDav).toHaveBeenCalledWith("acc-1"));
    await waitFor(() => expect(screen.getByText("张三")).toBeTruthy());
  });

  it("添加联系人成功后把它追加到列表并清空输入", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    mocks.listCardDavContacts.mockResolvedValue([]);
    const added = contact({ href: "https://dav.example.com/contacts/z.vcf", name: "李四", address: "lisi@example.com" });
    mocks.saveCardDavContact.mockResolvedValue(added);
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByPlaceholderText("carddav.contactAddress")).toBeTruthy());
    fireEvent.change(screen.getByPlaceholderText("carddav.contactName"), { target: { value: "李四" } });
    fireEvent.change(screen.getByPlaceholderText("carddav.contactAddress"), {
      target: { value: "lisi@example.com" },
    });
    fireEvent.click(screen.getByText("carddav.addContact"));

    await waitFor(() =>
      expect(mocks.saveCardDavContact).toHaveBeenCalledWith("acc-1", "李四", "lisi@example.com")
    );
    await waitFor(() => expect(screen.getByText("李四")).toBeTruthy());
    expect((screen.getByPlaceholderText("carddav.contactAddress") as HTMLInputElement).value).toBe("");
  });

  it("地址为空时添加按钮不可用，避免提交空地址", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByText("carddav.addContact")).toBeTruthy());
    expect((screen.getByText("carddav.addContact") as HTMLButtonElement).disabled).toBe(true);
  });

  it("保存失败时不往列表里塞假数据", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    mocks.saveCardDavContact.mockResolvedValue(null);
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByPlaceholderText("carddav.contactAddress")).toBeTruthy());
    fireEvent.change(screen.getByPlaceholderText("carddav.contactAddress"), {
      target: { value: "bad@example.com" },
    });
    fireEvent.click(screen.getByText("carddav.addContact"));

    await waitFor(() => expect(mocks.saveCardDavContact).toHaveBeenCalledTimes(1));
    expect(screen.getByText("carddav.contactsEmpty")).toBeTruthy();
  });

  it("删除联系人成功后从列表移除该条", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    mocks.listCardDavContacts.mockResolvedValue([contact()]);
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByText("张三")).toBeTruthy());
    fireEvent.click(screen.getByText("carddav.deleteContact"));

    await waitFor(() => expect(mocks.deleteCardDavContact).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.queryByText("张三")).toBeNull());
    expect(screen.getByText("carddav.contactsEmpty")).toBeTruthy();
  });

  it("删除失败时保留该条，不制造「已删掉」的错觉", async () => {
    mocks.loadCardDavConfig.mockResolvedValue(config());
    mocks.listCardDavContacts.mockResolvedValue([contact()]);
    mocks.deleteCardDavContact.mockResolvedValue(false);
    render(<CardDavPanel accountId="acc-1" />);

    await waitFor(() => expect(screen.getByText("张三")).toBeTruthy());
    fireEvent.click(screen.getByText("carddav.deleteContact"));

    await waitFor(() => expect(mocks.deleteCardDavContact).toHaveBeenCalledTimes(1));
    expect(screen.getByText("张三")).toBeTruthy();
  });
});