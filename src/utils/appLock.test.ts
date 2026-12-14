import { describe, it, expect } from "vitest";
import { PIN_MIN_LENGTH, PIN_MAX_LENGTH, sanitizePin, checkPin } from "./appLock";

describe("PIN 输入清理", () => {
  it("去掉非数字字符", () => {
    expect(sanitizePin("12 34")).toBe("1234");
    expect(sanitizePin("12-34")).toBe("1234");
    expect(sanitizePin("abcd")).toBe("");
  });

  it("超长截断到上限", () => {
    expect(sanitizePin("123456789012")).toBe("12345678");
    expect(sanitizePin("123456789012")).toHaveLength(PIN_MAX_LENGTH);
  });
});

describe("PIN 形态校验", () => {
  it("合法长度边界通过", () => {
    expect(checkPin("1".repeat(PIN_MIN_LENGTH))).toBeNull();
    expect(checkPin("1".repeat(PIN_MAX_LENGTH))).toBeNull();
  });

  it("空值与过短过长分别报对应原因", () => {
    expect(checkPin("")).toBe("empty");
    expect(checkPin("123")).toBe("tooShort");
    expect(checkPin("123456789")).toBe("tooLong");
  });

  it("含非数字字符时单独报 notNumeric", () => {
    expect(checkPin("12a4")).toBe("notNumeric");
  });

  it("清理后的输入一定通过校验或明确为空", () => {
    // 粘贴带空格、连字符的输入是常见场景，清理后应当直接可提交
    expect(checkPin(sanitizePin("12 34"))).toBeNull();
    expect(checkPin(sanitizePin("   "))).toBe("empty");
  });
});