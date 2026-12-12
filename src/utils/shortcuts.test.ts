/**
 * 快捷键纯函数单测。
 *
 * 重点锁定三件事：修饰键必须完全一致（否则会抢系统快捷键）、大小写归一
 * （Shift+R 不能被当成另一个键）、冲突检测按规范化后的绑定比较。
 */

import { describe, expect, it } from "vitest";
import {
  DEFAULT_SHORTCUTS,
  bindingFromEvent,
  bindingMatches,
  findConflict,
  formatBinding,
  normalizeShortcuts,
  parseBinding,
} from "./shortcuts";

/** 造一个最小 KeyboardEvent 形状，只填被测逻辑用到的字段。 */
function keyEvent(key: string, mods: Partial<Record<"ctrl" | "alt" | "shift" | "meta", boolean>> = {}) {
  return {
    key,
    ctrlKey: mods.ctrl ?? false,
    altKey: mods.alt ?? false,
    shiftKey: mods.shift ?? false,
    metaKey: mods.meta ?? false,
  } as KeyboardEvent;
}

describe("parseBinding", () => {
  it("解析修饰键与主键", () => {
    expect(parseBinding("ctrl+shift+n")).toEqual({
      key: "n",
      ctrl: true,
      alt: false,
      shift: true,
      meta: false,
    });
  });

  it("非法修饰键与空串返回 null", () => {
    expect(parseBinding("foo+n")).toBeNull();
    expect(parseBinding("")).toBeNull();
  });
});

describe("bindingMatches", () => {
  it("无修饰键的绑定只匹配无修饰键的按键", () => {
    expect(bindingMatches(keyEvent("r"), "r")).toBe(true);
    // 带 Ctrl 时不能触发，否则会抢 Ctrl+R 这类系统快捷键
    expect(bindingMatches(keyEvent("r", { ctrl: true }), "r")).toBe(false);
  });

  it("大小写归一：Shift+R 不会匹配无 Shift 的 r 绑定", () => {
    expect(bindingMatches(keyEvent("R", { shift: true }), "r")).toBe(false);
    expect(bindingMatches(keyEvent("R", { shift: true }), "shift+r")).toBe(true);
  });

  it("特殊键按归一化后比较", () => {
    expect(bindingMatches(keyEvent("Delete"), "Delete")).toBe(true);
    expect(bindingMatches(keyEvent("delete"), "Delete")).toBe(true);
    expect(bindingMatches(keyEvent("Delete", { ctrl: true }), "Delete")).toBe(false);
  });

  it("无法解析的绑定不匹配任何按键", () => {
    expect(bindingMatches(keyEvent("n"), "")).toBe(false);
  });
});

describe("bindingFromEvent", () => {
  it("只按修饰键时返回 null，等真正的键", () => {
    expect(bindingFromEvent(keyEvent("Control", { ctrl: true }))).toBeNull();
    expect(bindingFromEvent(keyEvent("Shift", { shift: true }))).toBeNull();
  });

  it("组合键按固定顺序输出，便于展示与比较", () => {
    expect(bindingFromEvent(keyEvent("N", { ctrl: true, shift: true }))).toBe("ctrl+shift+n");
    expect(bindingFromEvent(keyEvent("j"))).toBe("j");
  });
});

describe("formatBinding", () => {
  it("展示为可读键名", () => {
    expect(formatBinding("ctrl+shift+n")).toBe("Ctrl + Shift + N");
    expect(formatBinding("Delete")).toBe("Delete");
    expect(formatBinding("escape")).toBe("Esc");
  });

  it("无法解析时原样返回，不吞掉用户输入", () => {
    expect(formatBinding("foo+n")).toBe("foo+n");
  });
});

describe("findConflict", () => {
  it("发现被其他动作占用的绑定", () => {
    const shortcuts = { ...DEFAULT_SHORTCUTS, reply: "j" };
    expect(findConflict(shortcuts, "j", "compose")).toBe("reply");
  });

  it("自身占用不算冲突", () => {
    expect(findConflict(DEFAULT_SHORTCUTS, "r", "reply")).toBeNull();
  });

  it("按规范化后的绑定比较，R 与 shift+r 视为同一组合", () => {
    const shortcuts = { ...DEFAULT_SHORTCUTS, reply: "R" };
    // R 会被解析成「无 Shift 的 r」，因此 j 之外的新绑定 r 与之冲突
    expect(findConflict(shortcuts, "r", "compose")).toBe("reply");
  });
});

describe("normalizeShortcuts", () => {
  it("缺项与非法值回落默认", () => {
    const result = normalizeShortcuts({ reply: "ctrl+r", compose: "foo+n" });
    expect(result.reply).toBe("ctrl+r");
    expect(result.compose).toBe(DEFAULT_SHORTCUTS.compose);
    expect(result.delete).toBe(DEFAULT_SHORTCUTS.delete);
  });

  it("老版本没有 shortcuts 字段时全量回落默认", () => {
    expect(normalizeShortcuts(undefined)).toEqual(DEFAULT_SHORTCUTS);
  });
});