import { describe, it, expect, beforeEach } from "vitest";
import {
  MAX_CUSTOM_THEMES,
  applyCustomTheme,
  applyDarkClass,
  normalizeCustomThemes,
  parseThemeFile,
  resolveDarkMode,
  THEME_CSS_VARS,
} from "./theme";

function themeFile(overrides: Record<string, unknown> = {}): string {
  return JSON.stringify({
    name: "Solarized",
    mode: "dark",
    colors: { bg: "#002b36", text: "#FFF", primary: "#268bd2" },
    ...overrides,
  });
}

describe("parseThemeFile", () => {
  it("解析合法主题并把三位色值补成六位", () => {
    const result = parseThemeFile(themeFile());
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.theme.name).toBe("Solarized");
    expect(result.theme.mode).toBe("dark");
    expect(result.theme.colors.bg).toBe("#002b36");
    // #FFF 与 #ffffff 必须归一，否则同一颜色会在持久化里存成两种写法
    expect(result.theme.colors.text).toBe("#ffffff");
    expect(result.theme.colors.primary).toBe("#268bd2");
  });

  it("未知配色键忽略，不影响解析", () => {
    const result = parseThemeFile(themeFile({ colors: { bg: "#111111", unknownKey: "red" } }));
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.theme.colors).toEqual({ bg: "#111111" });
  });

  it("已知配色键写成非法颜色时整体失败", () => {
    const result = parseThemeFile(themeFile({ colors: { bg: "not-a-color" } }));
    expect(result.ok).toBe(false);
    if (result.ok) return;
    expect(result.issue).toBe("badColor");
  });

  it("带 BOM 的 UTF-8 文件照常解析", () => {
    // 记事本存 UTF-8 可能带 BOM，BOM 不是合法 JSON 空白，必须先去再解析
    const result = parseThemeFile("\uFEFF" + themeFile({}));
    expect(result.ok).toBe(true);
  });

  it("逐项报出形态问题", () => {
    const cases: Array<[string, string]> = [
      ["{broken", "invalidJson"],
      ["[1,2,3]", "notObject"],
      [themeFile({ name: "   " }), "missingName"],
      [themeFile({ name: "x".repeat(41) }), "nameTooLong"],
      [themeFile({ mode: "auto" }), "badMode"],
      [themeFile({ colors: {} }), "noColors"],
      [themeFile({ colors: [] }), "noColors"],
      [themeFile({ colors: { bg: "#12345" } }), "badColor"],
    ];
    for (const [raw, issue] of cases) {
      const result = parseThemeFile(raw);
      expect(result.ok).toBe(false);
      if (result.ok) continue;
      expect(result.issue).toBe(issue);
    }
  });
});

describe("normalizeCustomThemes", () => {
  it("丢弃坏条目并保留合法主题", () => {
    const themes = normalizeCustomThemes([
      { id: "a", name: "A", mode: "light", colors: { bg: "#fff" } },
      { id: "", name: "bad", mode: "light", colors: { bg: "#fff" } },
      { id: "b", name: "B", mode: "nope", colors: { bg: "#fff" } },
      { id: "c", name: "C", mode: "dark", colors: { bg: "rgb(0,0,0)" } },
      null,
      "text",
    ]);
    expect(themes).toHaveLength(1);
    expect(themes[0].id).toBe("a");
    expect(themes[0].colors.bg).toBe("#ffffff");
  });

  it("非数组输入回空，重复 id 只保留第一条", () => {
    expect(normalizeCustomThemes(undefined)).toEqual([]);
    expect(normalizeCustomThemes({ id: "a" })).toEqual([]);
    const themes = normalizeCustomThemes([
      { id: "a", name: "A", mode: "light", colors: { bg: "#111111" } },
      { id: "a", name: "A2", mode: "dark", colors: { bg: "#222222" } },
    ]);
    expect(themes).toHaveLength(1);
    expect(themes[0].name).toBe("A");
  });

  it("超出上限时截断", () => {
    const many = Array.from({ length: MAX_CUSTOM_THEMES + 5 }, (_, i) => ({
      id: `t${i}`,
      name: `T${i}`,
      mode: "light",
      colors: { bg: "#ffffff" },
    }));
    expect(normalizeCustomThemes(many)).toHaveLength(MAX_CUSTOM_THEMES);
  });
});

describe("applyCustomTheme", () => {
  beforeEach(() => {
    document.documentElement.removeAttribute("style");
  });

  it("写入声明的变量，并清掉未声明的旧值", () => {
    applyCustomTheme({
      id: "t1",
      name: "T1",
      mode: "dark",
      colors: { bg: "#002b36", primary: "#268bd2" },
    });
    const root = document.documentElement;
    expect(root.style.getPropertyValue(THEME_CSS_VARS.bg)).toBe("#002b36");
    expect(root.style.getPropertyValue(THEME_CSS_VARS.primary)).toBe("#268bd2");
    expect(root.style.getPropertyValue(THEME_CSS_VARS.text)).toBe("");
  });

  it("传 null 清空全部自定义变量", () => {
    applyCustomTheme({
      id: "t1",
      name: "T1",
      mode: "light",
      colors: { bg: "#ffffff", text: "#111111" },
    });
    applyCustomTheme(null);
    const root = document.documentElement;
    expect(root.style.getPropertyValue(THEME_CSS_VARS.bg)).toBe("");
    expect(root.style.getPropertyValue(THEME_CSS_VARS.text)).toBe("");
  });

  it("换主题时上一套未声明的键不残留", () => {
    applyCustomTheme({ id: "a", name: "A", mode: "dark", colors: { bg: "#111111", text: "#eeeeee" } });
    applyCustomTheme({ id: "b", name: "B", mode: "dark", colors: { bg: "#222222" } });
    const root = document.documentElement;
    expect(root.style.getPropertyValue(THEME_CSS_VARS.bg)).toBe("#222222");
    expect(root.style.getPropertyValue(THEME_CSS_VARS.text)).toBe("");
  });
});

describe("resolveDarkMode", () => {
  const darkTheme = { id: "d", name: "D", mode: "dark" as const, colors: {} };

  it("自定义主题的明暗优先于内置设置", () => {
    expect(resolveDarkMode("light", darkTheme, false)).toBe(true);
  });

  it("跟随系统时读系统偏好", () => {
    expect(resolveDarkMode("system", null, true)).toBe(true);
    expect(resolveDarkMode("system", null, false)).toBe(false);
  });

  it("内置明暗设置直接生效", () => {
    expect(resolveDarkMode("dark", null, false)).toBe(true);
    expect(resolveDarkMode("light", null, true)).toBe(false);
  });
});

describe("applyDarkClass", () => {
  beforeEach(() => {
    document.documentElement.className = "";
  });

  it("明暗互斥，不会同时留下两个类", () => {
    applyDarkClass(true);
    expect(document.documentElement.classList.contains("dark")).toBe(true);
    expect(document.documentElement.classList.contains("light")).toBe(false);

    applyDarkClass(false);
    expect(document.documentElement.classList.contains("dark")).toBe(false);
    expect(document.documentElement.classList.contains("light")).toBe(true);
  });
});