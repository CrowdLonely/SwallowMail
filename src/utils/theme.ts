/**
 * 自定义主题文件：只认「名字 + 明暗 + 一组配色」三件事。
 *
 * 主题文件是用户从外部导入的 JSON，必须当成不可信输入：这里只做解析与形态校验，
 * 不执行任何脚本、不读文件系统，解析结果再交给 store 持久化。
 * 配色键与 `global.css` 里的 CSS 变量一一对应，未声明的颜色沿用内置明/暗调色板。
 */

export const THEME_COLOR_KEYS = [
  "bg",
  "bgSecondary",
  "bgHover",
  "bgActive",
  "text",
  "textSecondary",
  "textMuted",
  "border",
  "primary",
  "primaryHover",
  "danger",
  "success",
  "unread",
  "star",
  "scrollbarTrack",
  "scrollbarThumb",
  "scrollbarThumbHover",
] as const;

export type ThemeColorKey = (typeof THEME_COLOR_KEYS)[number];
export type ThemeMode = "light" | "dark";
export type ThemeColors = Partial<Record<ThemeColorKey, string>>;

export interface CustomTheme {
  id: string;
  name: string;
  mode: ThemeMode;
  colors: ThemeColors;
}

/** 配色键到 CSS 变量的映射；必须与 global.css 的 `:root` 变量名逐字一致。 */
export const THEME_CSS_VARS: Record<ThemeColorKey, string> = {
  bg: "--color-bg",
  bgSecondary: "--color-bg-secondary",
  bgHover: "--color-bg-hover",
  bgActive: "--color-bg-active",
  text: "--color-text",
  textSecondary: "--color-text-secondary",
  textMuted: "--color-text-muted",
  border: "--color-border",
  primary: "--color-primary",
  primaryHover: "--color-primary-hover",
  danger: "--color-danger",
  success: "--color-success",
  unread: "--color-unread",
  star: "--color-star",
  scrollbarTrack: "--color-scrollbar-track",
  scrollbarThumb: "--color-scrollbar-thumb",
  scrollbarThumbHover: "--color-scrollbar-thumb-hover",
};

/** 最多保存的主题套数：再多下拉框就没法用了，也防止持久化无限膨胀。 */
export const MAX_CUSTOM_THEMES = 20;

const MAX_NAME_LENGTH = 40;

export type ThemeParseIssue =
  | "invalidJson"
  | "notObject"
  | "missingName"
  | "nameTooLong"
  | "badMode"
  | "noColors"
  | "badColor";

export type ThemeParseResult =
  | { ok: true; theme: Omit<CustomTheme, "id"> }
  | { ok: false; issue: ThemeParseIssue };

/** 只接受 `#rgb` / `#rrggbb`，统一转成小写六位，避免 `#FFF` 与 `#ffffff` 被当成两种颜色。 */
function normalizeHex(input: unknown): string | null {
  if (typeof input !== "string") return null;
  const value = input.trim().toLowerCase();
  if (!/^#(?:[0-9a-f]{3}|[0-9a-f]{6})$/.test(value)) return null;
  if (value.length === 4) {
    const [, r, g, b] = value;
    return `#${r}${r}${g}${g}${b}${b}`;
  }
  return value;
}

/**
 * 解析主题文件内容。
 *
 * 未知配色键直接忽略（向前兼容将来新增的变量），但已知键写成非法颜色时整体失败：
 * 静默丢弃会让用户看到一半颜色生效、一半是旧色，反而更难排查。
 */
export function parseThemeFile(raw: string): ThemeParseResult {
  let parsed: unknown;
  try {
    // Windows 记事本等工具可能存成「带 BOM 的 UTF-8」，BOM 不算 JSON 空白，
    // 不去掉会让用户看到一份看着没问题的文件被判成语法错误
    parsed = JSON.parse(raw.replace(/^\uFEFF/, ""));
  } catch {
    return { ok: false, issue: "invalidJson" };
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    return { ok: false, issue: "notObject" };
  }
  const record = parsed as Record<string, unknown>;
  const name = typeof record.name === "string" ? record.name.trim() : "";
  if (!name) return { ok: false, issue: "missingName" };
  if (name.length > MAX_NAME_LENGTH) return { ok: false, issue: "nameTooLong" };
  const mode = record.mode;
  if (mode !== "light" && mode !== "dark") return { ok: false, issue: "badMode" };
  const rawColors = record.colors;
  if (typeof rawColors !== "object" || rawColors === null || Array.isArray(rawColors)) {
    return { ok: false, issue: "noColors" };
  }
  const colors: ThemeColors = {};
  for (const key of THEME_COLOR_KEYS) {
    const value = (rawColors as Record<string, unknown>)[key];
    if (value === undefined) continue;
    const hex = normalizeHex(value);
    if (!hex) return { ok: false, issue: "badColor" };
    colors[key] = hex;
  }
  if (Object.keys(colors).length === 0) return { ok: false, issue: "noColors" };
  return { ok: true, theme: { name, mode, colors } };
}

/**
 * 把持久化读回来的主题数组洗一遍。
 *
 * localStorage 可能被手改或来自旧版本，单条坏数据只丢弃该条，不能让整个设置读取失败。
 */
export function normalizeCustomThemes(value: unknown): CustomTheme[] {
  if (!Array.isArray(value)) return [];
  const themes: CustomTheme[] = [];
  for (const item of value) {
    if (typeof item !== "object" || item === null || Array.isArray(item)) continue;
    const record = item as Record<string, unknown>;
    const id = typeof record.id === "string" ? record.id : "";
    const name = typeof record.name === "string" ? record.name.trim() : "";
    const mode = record.mode === "light" || record.mode === "dark" ? record.mode : null;
    if (!id || !name || !mode) continue;
    const rawColors = record.colors;
    if (typeof rawColors !== "object" || rawColors === null) continue;
    const colors: ThemeColors = {};
    for (const key of THEME_COLOR_KEYS) {
      const hex = normalizeHex((rawColors as Record<string, unknown>)[key]);
      if (hex) colors[key] = hex;
    }
    if (Object.keys(colors).length === 0) continue;
    if (themes.some((theme) => theme.id === id)) continue;
    themes.push({ id, name, mode, colors });
    if (themes.length >= MAX_CUSTOM_THEMES) break;
  }
  return themes;
}

/** 主题 id 只需在本地唯一，不参与任何网络或安全判定，用时间戳 + 随机后缀即可。 */
export function createThemeId(): string {
  return `theme-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
}

/**
 * 把自定义主题写进 `:root` 的内联样式；传 `null` 表示清空。
 *
 * 必须逐键处理：只 set 不清，会让上一套主题的颜色残留在没声明的键上，
 * 切回内置主题后界面还是花的。内联样式优先级高于 `.dark` / `.light` 类规则，
 * 所以自定义主题能覆盖内置调色板，而未声明的键仍回落到内置色。
 */
export function applyCustomTheme(theme: CustomTheme | null): void {
  const root = document.documentElement;
  for (const key of THEME_COLOR_KEYS) {
    const cssVar = THEME_CSS_VARS[key];
    const value = theme?.colors[key];
    if (value) root.style.setProperty(cssVar, value);
    else root.style.removeProperty(cssVar);
  }
}

/**
 * 决定当前该用明色还是暗色。
 *
 * 优先级与主窗口一致：自定义主题自带明暗 > 内置「明/暗」> 「跟随系统」读系统偏好。
 * 小组件是独立窗口，主窗口应用的主题不会自动带过去，需要单独算一次。
 */
export function resolveDarkMode(
  theme: ThemeMode | "system",
  customTheme: CustomTheme | null,
  systemPrefersDark: boolean
): boolean {
  if (customTheme) return customTheme.mode === "dark";
  if (theme === "system") return systemPrefersDark;
  return theme === "dark";
}

/** 把明暗落到 `:root` 的类名上：`.dark` / `.light` 决定内置调色板取哪一套。 */
export function applyDarkClass(isDark: boolean): void {
  const root = document.documentElement;
  root.classList.toggle("dark", isDark);
  root.classList.toggle("light", !isDark);
}