import { describe, it, expect } from "vitest";
import {
  lastRecipientToken,
  existingRecipientAddresses,
  matchContacts,
  appendContact,
  isPointInsideRect,
} from "./ComposeWindow";
import { Contact } from "../../stores/mailStore";

const zhangsan: Contact = { name: "张三", address: "zhangsan@example.com", count: 5 };
const alice: Contact = { name: "Alice", address: "alice@corp.example.com", count: 2 };
const bob: Contact = { name: null, address: "bob@example.com", count: 8 };
const all = [zhangsan, alice, bob];

describe("收件人自动补全", () => {
  it("取最后一个逗号或分号后的片段作为查询词", () => {
    expect(lastRecipientToken("")).toBe("");
    expect(lastRecipientToken("a@example.com, zh")).toBe("zh");
    expect(lastRecipientToken("a@example.com; zh")).toBe("zh");
    expect(lastRecipientToken("zhangsan@example.com")).toBe("zhangsan@example.com");
  });

  it("提取已填地址时剥掉尖括号里的显示名", () => {
    expect(existingRecipientAddresses("张三 <zhangsan@example.com>; bob@example.com")).toEqual([
      "zhangsan@example.com",
      "bob@example.com",
    ]);
  });

  it("按地址或名称匹配，且前缀命中排在出现次数之前", () => {
    const byAddress = matchContacts(all, "exa", []);
    expect(byAddress.map((c) => c.address)).toEqual([
      "bob@example.com",
      "zhangsan@example.com",
      "alice@corp.example.com",
    ]);

    const byName = matchContacts(all, "zhang", []);
    expect(byName.map((c) => c.address)).toEqual(["zhangsan@example.com"]);

    const prefixFirst = matchContacts(all, "a", []);
    expect(prefixFirst[0].address).toBe("alice@corp.example.com");
  });

  it("已填地址不再出现在候选里", () => {
    const result = matchContacts(all, "example.com", ["ZHANGSAN@example.com"]);
    expect(result.map((c) => c.address)).not.toContain("zhangsan@example.com");
    expect(result).toHaveLength(2);
  });

  it("查询词为空或全部被排除时返回空列表", () => {
    expect(matchContacts(all, "", [])).toEqual([]);
    expect(matchContacts(all, "   ", [])).toEqual([]);
    expect(matchContacts(all, "a", ["alice@corp.example.com", "zhangsan@example.com", "bob@example.com"])).toEqual(
      []
    );
  });

  it("限制返回条数", () => {
    expect(matchContacts(all, "example.com", [], 2)).toHaveLength(2);
  });

  it("追加联系人时带上显示名并处理已有内容", () => {
    expect(appendContact("", zhangsan)).toBe("张三 <zhangsan@example.com>");
    expect(appendContact("bob@example.com,", alice)).toBe(
      "bob@example.com, Alice <alice@corp.example.com>"
    );
    expect(appendContact("bob@example.com", bob)).toBe("bob@example.com, bob@example.com");
  });
});

describe("拖放命中判断", () => {
  const rect = { left: 100, top: 200, right: 900, bottom: 800 };

  it("矩形内部与边界都算命中", () => {
    expect(isPointInsideRect({ x: 500, y: 500 }, rect)).toBe(true);
    expect(isPointInsideRect({ x: 100, y: 200 }, rect)).toBe(true);
    expect(isPointInsideRect({ x: 900, y: 800 }, rect)).toBe(true);
  });

  it("矩形外部的四个方向都不算命中", () => {
    expect(isPointInsideRect({ x: 50, y: 500 }, rect)).toBe(false);
    expect(isPointInsideRect({ x: 950, y: 500 }, rect)).toBe(false);
    expect(isPointInsideRect({ x: 500, y: 150 }, rect)).toBe(false);
    expect(isPointInsideRect({ x: 500, y: 850 }, rect)).toBe(false);
  });

  it("按缩放比把物理像素换算成 CSS 像素", () => {
    const position = { x: 1000, y: 1000 };
    expect(isPointInsideRect(position, rect, 2)).toBe(true);
    expect(isPointInsideRect(position, rect, 1)).toBe(false);
    expect(isPointInsideRect({ x: 2200, y: 600 }, rect, 2)).toBe(false);
  });
});