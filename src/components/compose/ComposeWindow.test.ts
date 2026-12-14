import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import {
  lastRecipientToken,
  existingRecipientAddresses,
  matchContacts,
  appendContact,
  isPointInsideRect,
  plainTextToHtml,
  htmlToPlainText,
  applyTemplate,
  localInputToIso,
  toDatetimeLocal,
  hasDraftContent,
  draftFingerprint,
  createDraftAutoSaver,
  DRAFT_AUTOSAVE_DELAY_MS,
  resolveFromAddress,
  type DraftFields,
} from "./ComposeWindow";
import { Contact, MailTemplate, formatScheduledTime } from "../../stores/mailStore";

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

const richTemplate: MailTemplate = {
  id: "t-rich",
  name: "富文本模板",
  subject: "富文本主题",
  body_text: "",
  body_html: "<p>第一段</p><p>第二段</p>",
};

const textTemplate: MailTemplate = {
  id: "t-text",
  name: "纯文本模板",
  subject: "纯文本主题",
  body_text: "第一行\n第二行",
  body_html: "",
};

describe("正文形态转换", () => {
  it("纯文本转 HTML 时先转义再换行", () => {
    expect(plainTextToHtml("a<b\nc&d")).toBe("a&lt;b<br>c&amp;d");
    expect(plainTextToHtml("x\r\ny")).toBe("x<br>y");
  });

  it("富文本转纯文本时段落之间保留换行", () => {
    expect(htmlToPlainText("<p>第一段</p><p>第二段</p>")).toBe("第一段\n第二段");
    expect(htmlToPlainText("a<br>b")).toBe("a\nb");
    expect(htmlToPlainText("")).toBe("");
  });
});

describe("套用模板", () => {
  it("富文本模板必然切到富文本模式，并同时给出纯文本兜底", () => {
    const applied = applyTemplate(richTemplate, false);
    expect(applied).not.toBeNull();
    expect(applied!.htmlMode).toBe(true);
    expect(applied!.subject).toBe("富文本主题");
    expect(applied!.bodyHtml).toBe("<p>第一段</p><p>第二段</p>");
    expect(applied!.body).toBe("第一段\n第二段");
  });

  it("纯文本模板不强行改变当前模式，只把正文转换成对应形态", () => {
    const plainApplied = applyTemplate(textTemplate, false);
    expect(plainApplied!.htmlMode).toBe(false);
    expect(plainApplied!.body).toBe("第一行\n第二行");
    expect(plainApplied!.bodyHtml).toBe("第一行<br>第二行");

    const htmlApplied = applyTemplate(textTemplate, true);
    expect(htmlApplied!.htmlMode).toBe(true);
    expect(htmlApplied!.bodyHtml).toBe("第一行<br>第二行");
  });

  it("正文为空的模板不可套用，避免清空用户已写内容", () => {
    const emptyTemplate: MailTemplate = {
      id: "t-empty",
      name: "只有主题",
      subject: "只有主题",
      body_text: "   ",
      body_html: "",
    };
    expect(applyTemplate(emptyTemplate, false)).toBeNull();
  });
});

describe("发件地址解析", () => {
  const account = { email_address: "me@example.com", aliases: ["alias@example.com"] };

  it("未选择别名时用账户主地址", () => {
    expect(resolveFromAddress(account, null)).toBe("me@example.com");
  });

  it("选中的别名属于当前账户时采用该别名", () => {
    expect(resolveFromAddress(account, "alias@example.com")).toBe("alias@example.com");
  });

  it("选中地址不属于当前账户时回落主地址，避免把别的账户别名带进报文", () => {
    expect(resolveFromAddress(account, "other@example.com")).toBe("me@example.com");
    expect(resolveFromAddress({ email_address: "me@example.com" }, "alias@example.com")).toBe("me@example.com");
  });

  it("没有账户时返回空串，由调用方给出提示", () => {
    expect(resolveFromAddress(undefined, "alias@example.com")).toBe("");
  });
});

describe("定时发送时间换算", () => {
  it("datetime-local 的值按本地时区解释并转成 UTC ISO", () => {
    const iso = localInputToIso("2026-03-01T09:30");
    expect(iso).not.toBeNull();
    // 换算出的时间点必须与本地输入的时分秒一致，而不是被当成 UTC 直接读取
    const back = new Date(iso!);
    expect(back.getFullYear()).toBe(2026);
    expect(back.getMonth()).toBe(2);
    expect(back.getDate()).toBe(1);
    expect(back.getHours()).toBe(9);
    expect(back.getMinutes()).toBe(30);
  });

  it("空值与非法输入返回 null，不把 NaN 传给后端", () => {
    expect(localInputToIso("")).toBeNull();
    expect(localInputToIso("不是时间")).toBeNull();
  });

  it("格式化输出可被 datetime-local 直接回填", () => {
    const local = toDatetimeLocal(new Date(2026, 2, 1, 9, 5));
    expect(local).toBe("2026-03-01T09:05");
    expect(localInputToIso(local)).not.toBeNull();
  });

  it("展示时间按本地时区还原，非法串原样返回", () => {
    expect(formatScheduledTime("2026-03-01T01:30:00Z")).not.toBe("2026-03-01T01:30:00Z");
    expect(formatScheduledTime("坏数据")).toBe("坏数据");
  });
});


describe("草稿自动保存", () => {
  const empty: DraftFields = {
    subject: "",
    to: "",
    cc: "",
    bcc: "",
    body: "",
    bodyHtml: "",
    htmlMode: false,
  };
  const filled: DraftFields = { ...empty, subject: "会议纪要" };

  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("内容全空时不落库，避免草稿箱被空记录塞满", () => {
    expect(hasDraftContent(empty)).toBe(false);
    expect(hasDraftContent({ ...empty, body: "   " })).toBe(false);
    expect(hasDraftContent({ ...empty, bodyHtml: "<p>x</p>", htmlMode: true })).toBe(true);
    expect(hasDraftContent({ ...empty, to: "a@example.com" })).toBe(true);
  });

  it("纯文本模式下改 bodyHtml 不改变指纹，富文本模式下才参与比对", () => {
    const base = { ...empty, body: "正文" };
    expect(draftFingerprint({ ...base, bodyHtml: "<p>a</p>" })).toBe(
      draftFingerprint({ ...base, bodyHtml: "<p>b</p>" })
    );
    expect(draftFingerprint({ ...base, htmlMode: true, bodyHtml: "<p>a</p>" })).not.toBe(
      draftFingerprint({ ...base, htmlMode: true, bodyHtml: "<p>b</p>" })
    );
  });

  it("连续编辑只落库一次，且落的是最后一次内容", async () => {
    const save = vi.fn(async (_fields: DraftFields) => {});
    const saver = createDraftAutoSaver(save);
    saver.schedule({ ...filled, subject: "第一版" });
    vi.advanceTimersByTime(2000);
    saver.schedule({ ...filled, subject: "第二版" });
    expect(save).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(DRAFT_AUTOSAVE_DELAY_MS);
    expect(save).toHaveBeenCalledTimes(1);
    expect(save.mock.calls[0][0].subject).toBe("第二版");
  });

  it("同一内容重复排期不会重复落库", async () => {
    const save = vi.fn(async (_fields: DraftFields) => {});
    const saver = createDraftAutoSaver(save);
    saver.schedule(filled);
    await vi.advanceTimersByTimeAsync(DRAFT_AUTOSAVE_DELAY_MS);
    saver.schedule(filled);
    await vi.advanceTimersByTimeAsync(DRAFT_AUTOSAVE_DELAY_MS);
    expect(save).toHaveBeenCalledTimes(1);
  });

  it("保存失败不重试，也不影响下一次编辑落库", async () => {
    const save = vi.fn(async (_fields: DraftFields) => {}).mockRejectedValueOnce(new Error("网络断了"));
    const saver = createDraftAutoSaver(save);
    saver.schedule(filled);
    await vi.advanceTimersByTimeAsync(DRAFT_AUTOSAVE_DELAY_MS);
    expect(save).toHaveBeenCalledTimes(1);
    saver.schedule({ ...filled, subject: "改过的标题" });
    await vi.advanceTimersByTimeAsync(DRAFT_AUTOSAVE_DELAY_MS);
    expect(save).toHaveBeenCalledTimes(2);
  });

  it("关闭前兜底：计时未到点也立即落库，没有待保存内容时不再写库", async () => {
    const save = vi.fn(async (_fields: DraftFields) => {});
    const saver = createDraftAutoSaver(save);
    // 没有待保存内容时返回 false，关窗路径据此决定不必再同步服务器草稿
    await expect(saver.flush(filled)).resolves.toBe(false);
    expect(save).not.toHaveBeenCalled();

    saver.schedule(filled);
    // 真的写了库才返回 true
    await expect(saver.flush(filled)).resolves.toBe(true);
    expect(save).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(DRAFT_AUTOSAVE_DELAY_MS);
    expect(save).toHaveBeenCalledTimes(1);
  });

  it("取消后计时器不再触发，手动保存过的内容也不再自动落库", async () => {
    const save = vi.fn(async (_fields: DraftFields) => {});
    const saver = createDraftAutoSaver(save);
    saver.schedule(filled);
    saver.cancel();
    await vi.advanceTimersByTimeAsync(DRAFT_AUTOSAVE_DELAY_MS);
    expect(save).not.toHaveBeenCalled();

    saver.markSaved(filled);
    saver.schedule(filled);
    await vi.advanceTimersByTimeAsync(DRAFT_AUTOSAVE_DELAY_MS);
    expect(save).not.toHaveBeenCalled();
  });
});