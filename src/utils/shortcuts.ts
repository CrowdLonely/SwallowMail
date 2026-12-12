/**
 * 快捷键映射：动作 → 绑定字符串（如 `ctrl+shift+n`）。
 *
 * 绑定用字符串持久化，好处是设置面板能直接展示与改写，新增动作时也不用同步改持久化结构。
 * 解析与匹配全部走这里的纯函数，App 与设置面板共用同一套判定，避免两边规则漂移。
 */

export type ShortcutAction = "delete" | "reply" | "toggleRead" | "nextMail" | "prevMail" | "compose";

/** 动作顺序即设置面板的展示顺序。 */
export const SHORTCUT_ACTIONS: ShortcutAction[] = [
  "delete",
  "reply",
  "toggleRead",
  "nextMail",
  "prevMail",
  "compose",
];

/** 默认绑定与改造前硬编码的按键完全一致，老用户升级后手感不变。 */
export const DEFAULT_SHORTCUTS: Record<ShortcutAction, string> = {
  delete: "Delete",
  reply: "r",
  toggleRead: "m",
  nextMail: "j",
  prevMail: "k",
  compose: "n",
};

const MODIFIERS = ["ctrl", "alt", "shift", "meta"] as const;
type Modifier = (typeof MODIFIERS)[number];

/**
 * `KeyboardEvent.key` 里修饰键的值与绑定语法不同：事件里是 `Control`/`Meta`，
 * 绑定里是 `ctrl`/`meta`。单独按下这些键时事件 key 落在这一组里。
 * `OS` 是旧版 Firefox/部分键盘布局对 Meta 的写法。
 */
const EVENT_MODIFIER_KEYS = new Set(["control", "alt", "shift", "meta", "os"]);

export interface ShortcutBinding {
  key: string;
  ctrl: boolean;
  alt: boolean;
  shift: boolean;
  meta: boolean;
}

/**
 * 统一小写比较：`e.key` 在按住 Shift 时会变成大写（`Shift+R` → `R`），
 * 若按原样比较，`r` 与 `R` 会被当成两个不同的键。
 */
function normalizeKey(key: string): string {
  return key.toLowerCase();
}

export function parseBinding(raw: string): ShortcutBinding | null {
  const parts = raw
    .split("+")
    .map((part) => part.trim())
    .filter(Boolean);
  if (parts.length === 0) return null;

  const binding: ShortcutBinding = { key: "", ctrl: false, alt: false, shift: false, meta: false };
  // 除最后一段外都必须是修饰键，出现 `foo+ctrl` 这类写法直接判非法，免得静默吞掉用户输入
  for (const part of parts.slice(0, -1)) {
    const modifier = part.toLowerCase();
    if (!MODIFIERS.includes(modifier as Modifier)) return null;
    binding[modifier as Modifier] = true;
  }
  binding.key = normalizeKey(parts[parts.length - 1]);
  return binding;
}

/** 四个修饰键必须完全一致：只配 `r` 时按 `Ctrl+R` 不触发，否则会抢浏览器刷新等系统快捷键。 */
export function bindingMatches(event: KeyboardEvent, raw: string): boolean {
  const binding = parseBinding(raw);
  if (!binding) return false;
  return (
    normalizeKey(event.key) === binding.key &&
    event.ctrlKey === binding.ctrl &&
    event.altKey === binding.alt &&
    event.shiftKey === binding.shift &&
    event.metaKey === binding.meta
  );
}

const KEY_LABELS: Record<string, string> = {
  delete: "Delete",
  backspace: "Backspace",
  escape: "Esc",
  enter: "Enter",
  space: "Space",
  tab: "Tab",
  arrowup: "↑",
  arrowdown: "↓",
  arrowleft: "←",
  arrowright: "→",
  pageup: "PageUp",
  pagedown: "PageDown",
  home: "Home",
  end: "End",
};

/** 展示用格式化，固定英文键名（键名本身不参与翻译）。 */
export function formatBinding(raw: string): string {
  const binding = parseBinding(raw);
  if (!binding) return raw;
  const parts: string[] = [];
  if (binding.ctrl) parts.push("Ctrl");
  if (binding.alt) parts.push("Alt");
  if (binding.shift) parts.push("Shift");
  if (binding.meta) parts.push("Meta");
  parts.push(KEY_LABELS[binding.key] ?? binding.key.toUpperCase());
  return parts.join(" + ");
}

/**
 * 从一次按键事件生成绑定字符串。
 * 只按下修饰键时返回 null：用户此时还没按到真正的键，不应提前收工。
 */
export function bindingFromEvent(event: KeyboardEvent): string | null {
  const key = event.key;
  if (!key || EVENT_MODIFIER_KEYS.has(key.toLowerCase())) return null;

  const parts: string[] = [];
  if (event.ctrlKey) parts.push("ctrl");
  if (event.altKey) parts.push("alt");
  if (event.shiftKey) parts.push("shift");
  if (event.metaKey) parts.push("meta");
  // 用 event.key 而非 event.code：中文输入法或非美式键盘下 code 与字符对不上
  parts.push(key.length === 1 ? key.toLowerCase() : key);
  return parts.join("+");
}

function sameBinding(a: ShortcutBinding, b: ShortcutBinding): boolean {
  return (
    a.key === b.key &&
    a.ctrl === b.ctrl &&
    a.alt === b.alt &&
    a.shift === b.shift &&
    a.meta === b.meta
  );
}

/**
 * 查冲突。按规范化后的绑定比较，`R` 与 `shift+r` 这类写法差异不会被误判成两个不同的键。
 * 返回占用该绑定的其他动作，没有冲突返回 null。
 */
export function findConflict(
  shortcuts: Record<ShortcutAction, string>,
  raw: string,
  except: ShortcutAction
): ShortcutAction | null {
  const target = parseBinding(raw);
  if (!target) return null;
  for (const action of SHORTCUT_ACTIONS) {
    if (action === except) continue;
    const other = parseBinding(shortcuts[action]);
    if (other && sameBinding(other, target)) return action;
  }
  return null;
}

/**
 * 持久化迁移：缺项或解析失败的绑定一律回落默认。
 * 老版本没有 `shortcuts` 字段，升级后若不做这一步，设置面板会显示空白且所有快捷键失效。
 */
export function normalizeShortcuts(raw: unknown): Record<ShortcutAction, string> {
  const source = (raw ?? {}) as Partial<Record<ShortcutAction, string>>;
  const result = { ...DEFAULT_SHORTCUTS };
  for (const action of SHORTCUT_ACTIONS) {
    const value = source[action];
    if (typeof value === "string" && parseBinding(value)) result[action] = value;
  }
  return result;
}