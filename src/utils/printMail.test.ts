import { describe, it, expect } from "vitest";
import { buildPrintHtml, escapeHtml, PrintMailInput } from "./printMail";

const labels = {
  subject: "主题",
  from: "发件人",
  to: "收件人",
  cc: "抄送",
  date: "日期",
  noSubject: "（无主题）",
};

function input(overrides: Partial<PrintMailInput> = {}): PrintMailInput {
  return {
    subject: "季度报告",
    from: "张三 <zhangsan@example.com>",
    to: "李四 <lisi@example.com>",
    cc: "",
    date: "2026-11-10 10:00",
    bodyHtml: null,
    bodyText: "正文内容",
    labels,
    ...overrides,
  };
}

describe("打印邮件文档", () => {
  it("把主题、收发件人与日期写进文档", () => {
    const html = buildPrintHtml(input());
    expect(html).toContain("季度报告");
    expect(html).toContain("zhangsan@example.com");
    expect(html).toContain("lisi@example.com");
    expect(html).toContain("2026-11-10 10:00");
  });

  it("没有抄送时不输出抄送行", () => {
    const html = buildPrintHtml(input());
    expect(html).not.toContain(`${labels.cc}:`);
  });

  it("有抄送时输出抄送行", () => {
    const html = buildPrintHtml(input({ cc: "王五 <wangwu@example.com>" }));
    expect(html).toContain(`${labels.cc}:`);
    expect(html).toContain("wangwu@example.com");
  });

  it("主题为空时用无主题占位", () => {
    const html = buildPrintHtml(input({ subject: "   " }));
    expect(html).toContain(labels.noSubject);
  });

  it("HTML 正文原样嵌入，纯文本正文转义后放进 pre", () => {
    const html = buildPrintHtml(input({ bodyHtml: "<p>富文本正文</p>" }));
    expect(html).toContain("<p>富文本正文</p>");

    const textHtml = buildPrintHtml(input({ bodyText: "<script>alert(1)</script>" }));
    expect(textHtml).toContain("<pre>&lt;script&gt;alert(1)&lt;/script&gt;</pre>");
    expect(textHtml).not.toContain("<script>alert(1)</script>");
  });

  it("转义标题与地址里的特殊字符", () => {
    const html = buildPrintHtml(
      input({ subject: "a<b>&c", from: "张三 <zhangsan@example.com>" })
    );
    expect(html).toContain("a&lt;b&gt;&amp;c");
    expect(html).not.toContain("a<b>&c");
  });

  it("escapeHtml 覆盖五个关键字符", () => {
    expect(escapeHtml(`&<>"'`)).toBe("&amp;&lt;&gt;&quot;&#39;");
  });
});