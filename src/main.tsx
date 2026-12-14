import React from "react";
import ReactDOM from "react-dom/client";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import App from "./App";
import DesktopWidget from "./components/widget/DesktopWidget";
import { useSettingsStore } from "./stores/settingsStore";
import { applyCustomTheme, applyDarkClass, resolveDarkMode } from "./utils/theme";
import "./styles/global.css";

/**
 * 当前窗口是不是桌面小组件。
 *
 * 主窗口与小组件共用同一份 `index.html`，只能靠窗口 label 分流；
 * 浏览器里跑 `npm run dev` 时没有 Tauri 运行时，取 label 会抛错，按主窗口渲染。
 */
function isWidgetWindow(): boolean {
  try {
    return getCurrentWebviewWindow().label === "widget";
  } catch {
    return false;
  }
}

const widget = isWidgetWindow();
if (widget) {
  document.documentElement.classList.add("widget-window");
  // 小组件是独立窗口，主窗口应用的主题不会自动带过来，这里按同一套口径补一次
  const { theme, customThemes, activeCustomThemeId } = useSettingsStore.getState();
  const customTheme = customThemes.find((item) => item.id === activeCustomThemeId) ?? null;
  const prefersDark = window.matchMedia("(prefers-color-scheme: dark)").matches;
  applyDarkClass(resolveDarkMode(theme, customTheme, prefersDark));
  applyCustomTheme(customTheme);
}

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>{widget ? <DesktopWidget /> : <App />}</React.StrictMode>,
);