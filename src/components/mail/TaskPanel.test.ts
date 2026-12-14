import { describe, it, expect } from "vitest";
import { fromLocalInput, toLocalInput } from "./TaskPanel";

/**
 * 待办到期时间的时区转换是这一块最容易静默出错的地方：
 * `datetime-local` 给的是本地时间，后端存的是 UTC ISO 串，
 * 中间任何一次直接用 `toISOString()` 都会把用户填的时间整体平移时区。
 */
describe("待办到期时间转换", () => {
  it("本地输入串往返后时间点不变", () => {
    const local = "2026-12-20T18:30";
    const iso = fromLocalInput(local);
    expect(iso).not.toBeNull();
    // 往返必须回到同一个「本地墙钟时间」，不能因为时区换算漂移
    expect(toLocalInput(iso)).toBe(local);
  });

  it("空值与非法值不产生时间", () => {
    expect(fromLocalInput("")).toBeNull();
    expect(fromLocalInput("not-a-date")).toBeNull();
    expect(toLocalInput(null)).toBe("");
    expect(toLocalInput("not-a-date")).toBe("");
  });

  it("UTC 串转本地输入串按本地时区展开", () => {
    const iso = "2026-12-20T10:00:00.000Z";
    const local = toLocalInput(iso);
    const date = new Date(iso);
    const pad = (value: number) => String(value).padStart(2, "0");
    expect(local).toBe(
      `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}` +
        `T${pad(date.getHours())}:${pad(date.getMinutes())}`
    );
  });
});