import { describe, expect, it } from "vitest";
import zhCN from "./zh-CN.json";
import en from "./en.json";
import {
  DEFAULT_LANGUAGE,
  FALLBACK_LANGUAGE,
  SUPPORTED_LANGUAGES,
  normalizeLanguage,
} from "./languages";

/** 把嵌套的翻译对象压成 `a.b.c` 形式的扁平 key 列表，用于集合比较。 */
function flattenKeys(value: Record<string, unknown>, prefix = ""): string[] {
  return Object.entries(value).flatMap(([key, child]) => {
    const path = prefix ? `${prefix}.${key}` : key;
    if (child && typeof child === "object" && !Array.isArray(child)) {
      return flattenKeys(child as Record<string, unknown>, path);
    }
    return [path];
  });
}

/** 按扁平 key 取值，取不到返回 undefined。 */
function pick(root: Record<string, unknown>, key: string): unknown {
  return key
    .split(".")
    .reduce<unknown>((node, part) => (node as Record<string, unknown> | undefined)?.[part], root);
}

const resources: Record<string, Record<string, unknown>> = {
  "zh-CN": zhCN as Record<string, unknown>,
  en: en as Record<string, unknown>,
};

describe("i18n 语言资源", () => {
  it("注册的语言都能取到对应资源文件", () => {
    for (const language of SUPPORTED_LANGUAGES) {
      expect(resources[language.code], `缺少 ${language.code} 的资源`).toBeDefined();
    }
  });

  it("注册的语言数量与资源文件数量一致", () => {
    expect(Object.keys(resources).sort()).toEqual(
      SUPPORTED_LANGUAGES.map((item) => item.code).sort()
    );
  });

  it("各语言 key 集合与回落语言完全一致", () => {
    const base = flattenKeys(resources[FALLBACK_LANGUAGE]).sort();
    for (const language of SUPPORTED_LANGUAGES) {
      const keys = flattenKeys(resources[language.code]).sort();
      expect(keys, `${language.code} 的 key 集合与 ${FALLBACK_LANGUAGE} 不一致`).toEqual(base);
    }
  });

  it("各语言没有空文案", () => {
    for (const language of SUPPORTED_LANGUAGES) {
      for (const key of flattenKeys(resources[language.code])) {
        const value = pick(resources[language.code], key);
        expect(typeof value, `${language.code}.${key} 不是字符串`).toBe("string");
        expect((value as string).trim(), `${language.code}.${key} 为空`).not.toBe("");
      }
    }
  });

  it("默认语言在支持清单内且不缺资源", () => {
    expect(SUPPORTED_LANGUAGES.map((item) => item.code)).toContain(DEFAULT_LANGUAGE);
    expect(resources[DEFAULT_LANGUAGE]).toBeDefined();
  });
});

describe("normalizeLanguage", () => {
  it("有效语言码原样返回", () => {
    for (const language of SUPPORTED_LANGUAGES) {
      expect(normalizeLanguage(language.code)).toBe(language.code);
    }
  });

  it("空值与已下线的语言码回落默认语言", () => {
    expect(normalizeLanguage(undefined)).toBe(DEFAULT_LANGUAGE);
    expect(normalizeLanguage(null)).toBe(DEFAULT_LANGUAGE);
    expect(normalizeLanguage("")).toBe(DEFAULT_LANGUAGE);
    expect(normalizeLanguage("ja-JP")).toBe(DEFAULT_LANGUAGE);
  });
});