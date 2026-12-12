/**
 * 远程图片策略的判定逻辑。
 *
 * 所有渲染邮件正文的地方都必须经过 `resolveRemoteImagePolicy`，不要各自写一份
 * 「全局档 + 发件人记忆」的合并逻辑，否则新增一档策略时必然漏改。
 */

/** 全局三档：始终显示 / 拦截但给入口 / 始终拦截。 */
export type RemoteImagesPolicy = "always" | "banner" | "block";

/** 发件人级记忆值：allow 始终显示该发件人的图片，block 始终拦截。 */
export type RemoteImageSenderPolicy = "allow" | "block";

/** 一条发件人级远程图片记忆，与后端 `remote_image_senders` 表一一对应。 */
export interface RemoteImageSender {
  address: string;
  policy: RemoteImageSenderPolicy;
}

export const DEFAULT_REMOTE_IMAGES_POLICY: RemoteImagesPolicy = "banner";

/**
 * 归一化持久化值。
 *
 * 老版本没有这一项，缺项回落 `banner`（与旧行为一致：拦截并给「显示图片」入口）；
 * 非法值同样回落，避免下拉框 value 匹配不到 option 时显示空白。
 */
export function normalizeRemoteImagesPolicy(value: unknown): RemoteImagesPolicy {
  return value === "always" || value === "block" ? value : DEFAULT_REMOTE_IMAGES_POLICY;
}

/**
 * 合并全局档与发件人记忆：发件人记忆优先。
 *
 * 没有记忆（`undefined`）时跟随全局；删除记忆记录即回到「跟随全局」。
 */
export function resolveRemoteImagePolicy(
  globalPolicy: RemoteImagesPolicy,
  senderPolicy: RemoteImageSenderPolicy | undefined
): RemoteImagesPolicy {
  if (senderPolicy === "allow") return "always";
  if (senderPolicy === "block") return "block";
  return globalPolicy;
}

/**
 * 取发件人记忆用的地址键。
 *
 * 精确到地址、统一小写：后端也按同样规则归一化，两边不一致会出现
 * 「前端写了一条记忆、后端读到另一条」的错位。没有发件人时返回空串，
 * 调用方应视为「无记忆」，不写库。
 */
export function remoteImageSenderKey(from: readonly { address: string }[] | null | undefined): string {
  const first = from?.[0]?.address ?? "";
  return first.trim().toLowerCase();
}

/** 某一档策略下是否需要拦截图片、是否给「显示图片」入口。 */
export function remoteImageDecision(policy: RemoteImagesPolicy): {
  strip: boolean;
  showable: boolean;
} {
  if (policy === "always") return { strip: false, showable: false };
  if (policy === "block") return { strip: true, showable: false };
  return { strip: true, showable: true };
}

/**
 * 最终是否拦截这批图片。
 *
 * `showImages` 只是 banner 档下的「本次放行」；always 档本就不拦，block 档
 * 不能因为用户之前点过「显示图片」就绕过——否则在邮件里先放行、再设为
 * 始终拦截，旧状态会让新记忆当场失效。
 */
export function shouldStripRemoteImages(
  policy: RemoteImagesPolicy,
  showImages: boolean
): boolean {
  const decision = remoteImageDecision(policy);
  return decision.strip && !(decision.showable && showImages);
}