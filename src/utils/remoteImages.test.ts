/**
 * 远程图片策略纯函数单测。
 *
 * 重点锁定决策链：发件人记忆优先于全局档；地址归一化到小写去空白，
 * 与后端落库规则保持一致；每一档的「是否拦截 / 是否给入口」组合固定。
 */

import { describe, expect, it } from "vitest";
import {
  DEFAULT_REMOTE_IMAGES_POLICY,
  normalizeRemoteImagesPolicy,
  remoteImageDecision,
  remoteImageSenderKey,
  resolveRemoteImagePolicy,
  shouldStripRemoteImages,
} from "./remoteImages";

describe("normalizeRemoteImagesPolicy", () => {
  it("缺项与非法值都回落 banner（与旧行为一致：拦截并给显示入口）", () => {
    expect(normalizeRemoteImagesPolicy(undefined)).toBe(DEFAULT_REMOTE_IMAGES_POLICY);
    expect(normalizeRemoteImagesPolicy("weird")).toBe(DEFAULT_REMOTE_IMAGES_POLICY);
    expect(normalizeRemoteImagesPolicy(null)).toBe(DEFAULT_REMOTE_IMAGES_POLICY);
  });

  it("三档合法值原样保留", () => {
    expect(normalizeRemoteImagesPolicy("always")).toBe("always");
    expect(normalizeRemoteImagesPolicy("banner")).toBe("banner");
    expect(normalizeRemoteImagesPolicy("block")).toBe("block");
  });
});

describe("resolveRemoteImagePolicy", () => {
  it("无记忆时跟随全局档", () => {
    expect(resolveRemoteImagePolicy("banner", undefined)).toBe("banner");
    expect(resolveRemoteImagePolicy("block", undefined)).toBe("block");
  });

  it("发件人记忆优先于全局档", () => {
    // 全局始终拦截，但这个发件人被单独放行
    expect(resolveRemoteImagePolicy("block", "allow")).toBe("always");
    // 全局拦截并给入口，但这个发件人被单独拦死
    expect(resolveRemoteImagePolicy("banner", "block")).toBe("block");
    // 全局始终显示，但这个发件人被单独拦截
    expect(resolveRemoteImagePolicy("always", "block")).toBe("block");
  });
});

describe("remoteImageSenderKey", () => {
  it("取第一个发件人地址并归一化为小写去空白", () => {
    expect(remoteImageSenderKey([{ address: "  Tracker@Example.COM " }])).toBe(
      "tracker@example.com"
    );
  });

  it("无发件人时返回空串，调用方据此不写库", () => {
    expect(remoteImageSenderKey([])).toBe("");
    expect(remoteImageSenderKey(null)).toBe("");
    expect(remoteImageSenderKey(undefined)).toBe("");
  });
});

describe("remoteImageDecision", () => {
  it("三档的拦截与入口组合", () => {
    expect(remoteImageDecision("always")).toEqual({ strip: false, showable: false });
    expect(remoteImageDecision("banner")).toEqual({ strip: true, showable: true });
    // 始终拦截：拦但不给任何入口，邮件里不出现横幅
    expect(remoteImageDecision("block")).toEqual({ strip: true, showable: false });
  });
});

describe("shouldStripRemoteImages", () => {
  it("banner 档点过「显示图片」后本次放行", () => {
    expect(shouldStripRemoteImages("banner", false)).toBe(true);
    expect(shouldStripRemoteImages("banner", true)).toBe(false);
  });

  it("always 档始终不拦，showImages 无关", () => {
    expect(shouldStripRemoteImages("always", false)).toBe(false);
    expect(shouldStripRemoteImages("always", true)).toBe(false);
  });

  it("block 档不受旧的 showImages 影响", () => {
    // 先点「显示图片」再设为始终拦截：旧状态不能让新记忆当场失效
    expect(shouldStripRemoteImages("block", true)).toBe(true);
    expect(shouldStripRemoteImages("block", false)).toBe(true);
  });
});