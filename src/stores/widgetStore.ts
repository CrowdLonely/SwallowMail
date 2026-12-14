import { invoke } from "@tauri-apps/api/core";
import { create } from "zustand";
import type { MailMessage } from "./mailStore";

/** 后端 `get_widget_summary` 的返回结构。 */
export interface WidgetSummary {
  unread_total: number;
  messages: MailMessage[];
}

const EMPTY_SUMMARY: WidgetSummary = { unread_total: 0, messages: [] };

interface WidgetState {
  summary: WidgetSummary;
  loading: boolean;
  error: string;
  actionError: string;
  loadSummary: () => Promise<void>;
  openMail: (messageId: string) => Promise<void>;
  hideWidget: () => Promise<void>;
}

/**
 * 桌面小组件的数据状态。
 *
 * 小组件是独立 WebView，与主窗口不共享 zustand 内存状态，所以这里不复用
 * `mailStore`，只保留一份「未读总数 + 最近未读」的精简快照，靠定时拉取更新。
 */
export const useWidgetStore = create<WidgetState>()((set) => ({
  summary: EMPTY_SUMMARY,
  loading: false,
  error: "",
  actionError: "",
  loadSummary: async () => {
    set({ loading: true });
    try {
      const summary = await invoke<WidgetSummary>("get_widget_summary");
      set({ summary, loading: false, error: "" });
    } catch (error) {
      // 拉取失败保留上一次的数据：网络/数据库偶发失败时小组件不该整块变空
      set({ loading: false, error: String(error) });
    }
  },
  openMail: async (messageId) => {
    try {
      await invoke("open_mail_from_widget", { messageId });
      set({ actionError: "" });
    } catch (error) {
      // 唤起主窗口失败时给出可见提示，不吞掉 IPC 错误
      set({ actionError: String(error) });
    }
  },
  hideWidget: async () => {
    try {
      await invoke("set_widget_visible", { visible: false });
      set({ actionError: "" });
    } catch (error) {
      // 关不掉时把窗口留在原地并提示，避免用户以为已关闭却还挡在桌面上
      set({ actionError: String(error) });
    }
  },
}));