import i18n from "i18next";
import { initReactI18next } from "react-i18next";
import zhCN from "./zh-CN.json";
import en from "./en.json";
import { FALLBACK_LANGUAGE, SUPPORTED_LANGUAGES, normalizeLanguage } from "./languages";
import { useSettingsStore } from "../stores/settingsStore";

// 初始语言直接取持久化设置，而不是先按默认语言渲染、等 App 的 effect 再切换：
// 用户选了英文时，后者会先闪一屏中文再变英文。
// settingsStore 用同步 localStorage 持久化，模块求值时已完成 hydrate，可安全读取。
const initialLanguage = normalizeLanguage(useSettingsStore.getState().locale);

i18n.use(initReactI18next).init({
  resources: {
    "zh-CN": { translation: zhCN },
    en: { translation: en },
  },
  lng: initialLanguage,
  fallbackLng: FALLBACK_LANGUAGE,
  supportedLngs: SUPPORTED_LANGUAGES.map((item) => item.code),
  interpolation: {
    escapeValue: false,
  },
});

export default i18n;