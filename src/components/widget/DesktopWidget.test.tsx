import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, cleanup, fireEvent, act } from "@testing-library/react";
import DesktopWidget from "./DesktopWidget";

const mocks = vi.hoisted(() => ({
  summary: {
    unread_total: 0,
    messages: [] as {
      id: string;
      subject: string;
      date: string | null;
      from: { name: string | null; address: string }[];
    }[],
  },
  loading: false,
  error: "",
  actionError: "",
  loadSummary: vi.fn(),
  openMail: vi.fn(),
  hideWidget: vi.fn(),
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key, i18n: { language: "zh-CN" } }),
}));
// 真实 i18n 模块会调用 initReactI18next，与上面的 react-i18next mock 冲突
vi.mock("../../i18n", () => ({}));
vi.mock("../../stores/widgetStore", () => ({
  useWidgetStore: (selector: (state: typeof mocks) => unknown) => selector(mocks),
}));

function message(id: string, overrides: Partial<(typeof mocks.summary.messages)[number]> = {}) {
  return {
    id,
    subject: `主题 ${id}`,
    date: "2026-01-05T08:00:00.000Z",
    from: [{ name: "张三", address: "zhangsan@example.com" }],
    ...overrides,
  };
}

beforeEach(() => {
  mocks.summary = { unread_total: 0, messages: [] };
  mocks.loading = false;
  mocks.error = "";
  mocks.actionError = "";
  mocks.loadSummary.mockReset();
  mocks.openMail.mockReset();
  mocks.hideWidget.mockReset();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("小组件展示", () => {
  it("没有未读时不显示角标，只给空态", () => {
    render(<DesktopWidget />);
    expect(screen.getByText("widget.empty")).toBeTruthy();
    expect(screen.queryByText("0")).toBeNull();
  });

  it("有未读时显示总数角标、发件人名与主题", () => {
    mocks.summary = {
      unread_total: 3,
      messages: [
        message("a", { subject: "季度总结" }),
        message("b", { subject: "周报", from: [{ name: null, address: "li@example.com" }] }),
      ],
    };
    render(<DesktopWidget />);

    expect(screen.getByText("3")).toBeTruthy();
    expect(screen.getByText("季度总结")).toBeTruthy();
    expect(screen.getByText("周报")).toBeTruthy();
    // 没名字时回落地址，不能渲染成空白
    expect(screen.getByText("li@example.com")).toBeTruthy();
    expect(document.querySelector(".widget-item-time")?.textContent).toBeTruthy();
  });

  it("主题只有空白字符时显示「无主题」占位", () => {
    mocks.summary = { unread_total: 1, messages: [message("a", { subject: "   " })] };
    render(<DesktopWidget />);

    expect(screen.getByText("widget.noSubject")).toBeTruthy();
  });

  it("拉取失败与操作失败分别给出提示", () => {
    mocks.error = "load failed";
    mocks.actionError = "action failed";
    render(<DesktopWidget />);

    expect(screen.getByText("widget.loadFailed")).toBeTruthy();
    expect(screen.getByText("widget.openFailed")).toBeTruthy();
  });
});

describe("小组件交互", () => {
  it("点邮件卡片把邮件 id 交给 openMail", () => {
    mocks.summary = { unread_total: 1, messages: [message("msg-7")] };
    render(<DesktopWidget />);

    fireEvent.click(screen.getByText("主题 msg-7"));

    expect(mocks.openMail).toHaveBeenCalledWith("msg-7");
  });

  it("点关闭按钮交给 hideWidget", () => {
    render(<DesktopWidget />);

    fireEvent.click(screen.getByTitle("widget.close"));

    expect(mocks.hideWidget).toHaveBeenCalledTimes(1);
  });

  it("点刷新按钮触发一次拉取，拉取中按钮禁用", () => {
    mocks.loading = true;
    render(<DesktopWidget />);

    const refresh = screen.getByTitle("widget.refresh") as HTMLButtonElement;
    expect(refresh.disabled).toBe(true);

    mocks.loading = false;
    fireEvent.click(refresh);
    expect(mocks.loadSummary).toHaveBeenCalledTimes(1);
  });
});

describe("小组件自轮询", () => {
  it("挂载即拉取，每 60 秒再拉一次，卸载后停止", () => {
    vi.useFakeTimers();
    const { unmount } = render(<DesktopWidget />);

    expect(mocks.loadSummary).toHaveBeenCalledTimes(1);

    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    expect(mocks.loadSummary).toHaveBeenCalledTimes(2);

    unmount();
    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    // 定时器必须随组件销毁，否则窗口关掉后仍在后台拉数据
    expect(mocks.loadSummary).toHaveBeenCalledTimes(2);
  });
});