import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  Account,
  AppSettings,
  CreatorWithAccounts,
  LogEntry,
  LoginProfile,
  MergeResult,
  SyncSnapshot,
} from "../types";

export const api = {
  openDouyinLoginWindow: () => invoke<void>("open_douyin_login_window"),
  checkLoginStatus: () => invoke<LoginProfile>("check_login_status"),
  hideDouyinWindow: () => invoke<void>("hide_douyin_window"),
  getLoginProfile: () => invoke<LoginProfile>("get_login_profile"),
  clearLoginProfile: () => invoke<void>("clear_login_profile"),

  getSettings: () => invoke<AppSettings>("get_settings"),
  saveSettings: (settings: AppSettings) => invoke<void>("save_settings", { settings }),
  openDownloadFolder: (subfolder?: string) =>
    invoke<void>("open_download_folder", { subfolder: subfolder ?? null }),

  listCreators: () => invoke<CreatorWithAccounts[]>("list_creators"),
  mergeCreators: (
    targetCreatorId: number,
    sourceCreatorIds: number[],
    newDisplayName?: string
  ) =>
    invoke<MergeResult>("merge_creators", {
      targetCreatorId,
      sourceCreatorIds,
      newDisplayName: newDisplayName || null,
    }),
  splitAccount: (secUid: string) => invoke<number>("split_account", { secUid }),
  updateCreator: (creatorId: number, displayName: string, enabled: boolean) =>
    invoke<void>("update_creator", { creatorId, displayName, enabled }),
  addManualAccount: (
    creatorId: number | null,
    input: string,
    nickname: string,
    label: string
  ) =>
    invoke<Account>("add_manual_account", {
      creatorId,
      input,
      nickname,
      label,
    }),
  syncCreatorNow: (creatorId: number) => invoke<void>("sync_creator_now", { creatorId }),
  deactivateAccount: (secUid: string) => invoke<void>("deactivate_account", { secUid }),

  startSyncNow: () => invoke<void>("start_sync_now"),
  stopSync: () => invoke<void>("stop_sync"),
  resumeAfterCaptcha: () => invoke<void>("resume_after_captcha"),
  retryFailedWorks: () => invoke<number>("retry_failed_works"),
  getSyncStatus: () => invoke<SyncSnapshot>("get_sync_status"),
  getLogs: (limit = 100) => invoke<LogEntry[]>("get_logs", { limit }),

  onSyncStatus: (cb: (status: SyncSnapshot) => void): Promise<UnlistenFn> =>
    listen<SyncSnapshot>("sync-status", (e) => cb(e.payload)),
  onLoginUpdated: (cb: (profile: LoginProfile) => void): Promise<UnlistenFn> =>
    listen<LoginProfile>("login-updated", (e) => cb(e.payload)),
  onCreatorsUpdated: (cb: () => void): Promise<UnlistenFn> =>
    listen<void>("creators-updated", () => cb()),
};

export function formatSpeed(bps: number): string {
  if (!bps || bps <= 0) return "0 KB/s";
  if (bps < 1024) return `${bps} B/s`;
  if (bps < 1024 * 1024) return `${(bps / 1024).toFixed(1)} KB/s`;
  return `${(bps / (1024 * 1024)).toFixed(2)} MB/s`;
}
