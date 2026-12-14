/**
 * 支持的语言清单。语言下拉框、i18next 初始化与设置归一化都从这里取，
 * 新增语言只需在这里加一行、并在 `src/i18n/` 放一份同名 json。
 *
 * label 用语言自身的写法（中文、English），不随界面语言翻译：
 * 用户看不懂当前界面语言时，母语写法是唯一能认出来的线索。
 */
export interface SupportedLanguage {
  code: string;
  label: string;
}

export const SUPPORTED_LANGUAGES: readonly SupportedLanguage[] = [
  { code: "zh-CN", label: "中文" },
  { code: "en", label: "English" },
];

export const DEFAULT_LANGUAGE = "zh-CN";

/** 缺键回落语言：所有语言的 key 集合以它为准，缺键时补它。 */
export const FALLBACK_LANGUAGE = "en";

/** 老库或手改配置可能存着已下线的语言码，一律回落默认，否则界面会整片显示 key。 */
export function normalizeLanguage(code?: string | null): string {
  if (!code) return DEFAULT_LANGUAGE;
  return SUPPORTED_LANGUAGES.some((item) => item.code === code) ? code : DEFAULT_LANGUAGE;
}