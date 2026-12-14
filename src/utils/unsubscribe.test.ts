import { describe, it, expect } from "vitest";
import {
  splitUnsubscribeUris,
  isOneClickPost,
  parseUnsubscribe,
  planUnsubscribeAction,
} from "./unsubscribe";

describe("List-Unsubscribe 头解析", () => {
  it("拆出尖括号内的多个 URI", () => {
    expect(splitUnsubscribeUris("<https://a.com/u>, <mailto:u@a.com>")).toEqual([
      "https://a.com/u",
      "mailto:u@a.com",
    ]);
    // 尖括号外可能夹着注释文字，不应当成 URI
    expect(splitUnsubscribeUris("unsub: <https://a.com/u>")).toEqual(["https://a.com/u"]);
    expect(splitUnsubscribeUris("")).toEqual([]);
  });

  it("没有尖括号的裸地址整串当一项", () => {
    expect(splitUnsubscribeUris("https://a.com/u")).toEqual(["https://a.com/u"]);
  });

  it("One-Click 声明大小写不敏感", () => {
    expect(isOneClickPost("List-Unsubscribe=One-Click")).toBe(true);
    expect(isOneClickPost("list-unsubscribe=one-click")).toBe(true);
    expect(isOneClickPost("List-Unsubscribe=Two-Click")).toBe(false);
    expect(isOneClickPost(null)).toBe(false);
    expect(isOneClickPost("")).toBe(false);
  });
});

describe("退订方式选择", () => {
  it("有 One-Click 声明且头里有 http 地址时走一键退订", () => {
    expect(
      parseUnsubscribe("<https://a.com/u>, <mailto:u@a.com>", "List-Unsubscribe=One-Click")
    ).toEqual({ kind: "one-click", url: "https://a.com/u" });
  });

  it("没有 One-Click 声明时只打开链接", () => {
    expect(parseUnsubscribe("<https://a.com/u>", null)).toEqual({
      kind: "link",
      url: "https://a.com/u",
    });
  });

  it("只有 mailto 时转写信，并拆出 subject 参数", () => {
    expect(parseUnsubscribe("<mailto:u@a.com?subject=unsubscribe%20me>", null)).toEqual({
      kind: "mailto",
      address: "u@a.com",
      subject: "unsubscribe me",
    });
    expect(parseUnsubscribe("<mailto:u@a.com>", null)).toEqual({
      kind: "mailto",
      address: "u@a.com",
      subject: null,
    });
  });

  it("http 与 mailto 同时存在时优先 http", () => {
    expect(parseUnsubscribe("<mailto:u@a.com>, <https://a.com/u>", null)).toEqual({
      kind: "link",
      url: "https://a.com/u",
    });
  });

  it("头为空或没有可用地址时返回 null，按钮不显示", () => {
    expect(parseUnsubscribe(null, "List-Unsubscribe=One-Click")).toBeNull();
    expect(parseUnsubscribe("", null)).toBeNull();
    expect(parseUnsubscribe("<ftp://a.com/u>", null)).toBeNull();
    // One-Click 声明不能凭空造出退订地址
    expect(parseUnsubscribe("<mailto:>", "List-Unsubscribe=One-Click")).toBeNull();
  });
});

describe("退订动作分发", () => {
  it("一键退订映射为提交 POST", () => {
    expect(
      planUnsubscribeAction({
        kind: "one-click",
        url: "https://a.com/u",
      })
    ).toEqual({ type: "post", url: "https://a.com/u" });
  });

  it("普通链接映射为打开网页", () => {
    expect(planUnsubscribeAction({ kind: "link", url: "https://a.com/u" })).toEqual({
      type: "open",
      url: "https://a.com/u",
    });
  });

  it("mailto 映射为写信，主题缺失时用兜底值", () => {
    expect(
      planUnsubscribeAction({ kind: "mailto", address: "u@a.com", subject: "退订" })
    ).toEqual({ type: "compose", to: "u@a.com", subject: "退订" });
    expect(
      planUnsubscribeAction({ kind: "mailto", address: "u@a.com", subject: null })
    ).toEqual({ type: "compose", to: "u@a.com", subject: "unsubscribe" });
    // 兜底主题可由调用方按当前语言传入
    expect(
      planUnsubscribeAction({ kind: "mailto", address: "u@a.com", subject: null }, "取消订阅")
    ).toEqual({ type: "compose", to: "u@a.com", subject: "取消订阅" });
  });

  it("没有可用目标时不产生动作，按钮点击无副作用", () => {
    expect(planUnsubscribeAction(null)).toBeNull();
  });
});