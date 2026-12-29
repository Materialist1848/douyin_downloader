import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  Account,
  AppSettings,
  CreatorLedgerResp,
  CreatorLedgerSyncResult,
  CreatorWithAccounts,
  DedupCleanResult,
  DedupScanReport,
  ImportBackupResult,
  LogEntry,
  LoginProfile,
  LoginScreenshot,
  MergeResult,
  RuntimeInfo,
  SyncSnapshot,
} from "../types";

/** 检测当前是否运行在 Tauri 桌面端环境；否则自动走 Docker WebUI HTTP + SSE 模式 */
export function isDesktopRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

async function httpJson<T>(url: string, init?: RequestInit): Promise<T> {
  const resp = await fetch(url, {
    headers: { "Content-Type": "application/json", ...(init?.headers || {}) },
    ...init,
  });
  if (!resp.ok) {
    const text = await resp.text();
    throw new Error(text || `HTTP ${resp.status}`);
  }
  const txt = await resp.text();
  if (!txt.trim()) return undefined as unknown as T;
  return JSON.parse(txt) as T;
}

// Docker WebUI 模式共享一个 SSE EventSource 连接，并在断线重连时通知上层补拉最新状态
type EventCallback = (payload: unknown) => void;
let sharedEventSource: EventSource | null = null;
let sseOpenCount = 0;
const sseListeners: Record<string, Set<EventCallback>> = {
  "sync-status": new Set(),
  "login-updated": new Set(),
  "creators-updated": new Set(),
  "dedup-finished": new Set(),
  "sse-reconnected": new Set(),
};

function ensureSse() {
  if (sharedEventSource || isDesktopRuntime()) return;
  sharedEventSource = new EventSource("/api/events");
  sharedEventSource.onopen = () => {
    sseOpenCount += 1;
    // 第 2 次及以后建立连接说明刚经历手机锁屏/切后台断线重连，触发上层自动补拉最新状态
    if (sseOpenCount > 1) {
      for (const cb of sseListeners["sse-reconnected"]) {
        cb(undefined);
      }
    }
  };
  for (const eventName of Object.keys(sseListeners)) {
    if (eventName === "sse-reconnected") continue;
    sharedEventSource.addEventListener(eventName, (ev) => {
      const msg = ev as MessageEvent;
      let parsed: unknown = undefined;
      try {
        parsed = msg.data ? JSON.parse(msg.data) : undefined;
      } catch {
        parsed = undefined;
      }
      for (const cb of sseListeners[eventName]) {
        cb(parsed);
      }
    });
  }
}

function subscribeSse<T>(eventName: string, cb: (payload: T) => void): UnlistenFn {
  ensureSse();
  const wrapper: EventCallback = (p) => cb(p as T);
  sseListeners[eventName]?.add(wrapper);
  return () => {
    sseListeners[eventName]?.delete(wrapper);
  };
}

export const api = {
  getRuntimeInfo: async (): Promise<RuntimeInfo> =>
    isDesktopRuntime()
      ? invoke<RuntimeInfo>("get_runtime_info")
      : httpJson<RuntimeInfo>("/api/runtime"),

  openDouyinLoginWindow: async (): Promise<void> => {
    if (isDesktopRuntime()) return invoke<void>("open_douyin_login_window");
    await httpJson<LoginScreenshot>("/api/login/open", { method: "POST" });
  },

  openLoginQr: async (): Promise<LoginScreenshot> =>
    httpJson<LoginScreenshot>("/api/login/open", { method: "POST" }),

  reloadLoginPage: async (): Promise<LoginScreenshot> =>
    httpJson<LoginScreenshot>("/api/login/reload", { method: "POST" }),

  getLoginScreenshot: async (): Promise<LoginScreenshot> =>
    httpJson<LoginScreenshot>("/api/login/screenshot"),

  clickLoginPage: async (x: number, y: number): Promise<LoginScreenshot> =>
    httpJson<LoginScreenshot>("/api/login/click", {
      method: "POST",
      body: JSON.stringify({ x, y }),
    }),

  dragLoginPage: async (
    startX: number,
    startY: number,
    endX: number,
    endY: number
  ): Promise<LoginScreenshot> =>
    httpJson<LoginScreenshot>("/api/login/drag", {
      method: "POST",
      body: JSON.stringify({ startX, startY, endX, endY }),
    }),

  checkLoginStatus: async (): Promise<LoginProfile> =>
    isDesktopRuntime()
      ? invoke<LoginProfile>("check_login_status")
      : httpJson<LoginProfile>("/api/login/check", { method: "POST" }),

  importCookieDirect: async (cookie: string): Promise<LoginProfile> =>
    isDesktopRuntime()
      ? invoke<LoginProfile>("import_cookie_direct", { cookie })
      : httpJson<LoginProfile>("/api/login/cookie", {
          method: "POST",
          body: JSON.stringify({ cookie }),
        }),

  hideDouyinWindow: async (): Promise<void> => {
    if (isDesktopRuntime()) return invoke<void>("hide_douyin_window");
  },

  getLoginProfile: async (): Promise<LoginProfile> =>
    isDesktopRuntime()
      ? invoke<LoginProfile>("get_login_profile")
      : httpJson<LoginProfile>("/api/login/profile"),

  clearLoginProfile: async (): Promise<void> =>
    isDesktopRuntime()
      ? invoke<void>("clear_login_profile")
      : httpJson<void>("/api/login/clear", { method: "POST" }),

  getSettings: async (): Promise<AppSettings> =>
    isDesktopRuntime()
      ? invoke<AppSettings>("get_settings")
      : httpJson<AppSettings>("/api/settings"),

  saveSettings: async (settings: AppSettings): Promise<void> =>
    isDesktopRuntime()
      ? invoke<void>("save_settings", { settings })
      : httpJson<void>("/api/settings", {
          method: "POST",
          body: JSON.stringify(settings),
        }),

  exportConfigJson: async (): Promise<string> => {
    if (isDesktopRuntime()) return invoke<string>("export_config_json");
    const resp = await fetch("/api/config/export");
    if (!resp.ok) throw new Error(await resp.text());
    return resp.text();
  },

  importConfigJson: async (jsonContent: string): Promise<ImportBackupResult> =>
    isDesktopRuntime()
      ? invoke<ImportBackupResult>("import_config_json", { jsonContent })
      : httpJson<ImportBackupResult>("/api/config/import", {
          method: "POST",
          body: JSON.stringify({ jsonContent }),
        }),

  openDownloadFolder: async (subfolder?: string): Promise<void> => {
    if (isDesktopRuntime()) {
      return invoke<void>("open_download_folder", { subfolder: subfolder ?? null });
    }
  },

  listCreators: async (): Promise<CreatorWithAccounts[]> =>
    isDesktopRuntime()
      ? invoke<CreatorWithAccounts[]>("list_creators")
      : httpJson<CreatorWithAccounts[]>("/api/creators"),

  mergeCreators: async (
    targetCreatorId: number,
    sourceCreatorIds: number[],
    newDisplayName?: string
  ): Promise<MergeResult> =>
    isDesktopRuntime()
      ? invoke<MergeResult>("merge_creators", {
          targetCreatorId,
          sourceCreatorIds,
          newDisplayName: newDisplayName || null,
        })
      : httpJson<MergeResult>("/api/creators/merge", {
          method: "POST",
          body: JSON.stringify({
            targetCreatorId,
            sourceCreatorIds,
            newDisplayName: newDisplayName || null,
          }),
        }),

  splitAccount: async (secUid: string): Promise<number> =>
    isDesktopRuntime()
      ? invoke<number>("split_account", { secUid })
      : httpJson<number>("/api/creators/split", {
          method: "POST",
          body: JSON.stringify({ secUid }),
        }),

  updateCreator: async (
    creatorId: number,
    displayName: string,
    enabled: boolean
  ): Promise<void> =>
    isDesktopRuntime()
      ? invoke<void>("update_creator", { creatorId, displayName, enabled })
      : httpJson<void>("/api/creators/update", {
          method: "POST",
          body: JSON.stringify({ creatorId, displayName, enabled }),
        }),

  addManualAccount: async (
    creatorId: number | null,
    input: string,
    nickname: string,
    label: string
  ): Promise<Account> =>
    isDesktopRuntime()
      ? invoke<Account>("add_manual_account", { creatorId, input, nickname, label })
      : httpJson<Account>("/api/creators/manual", {
          method: "POST",
          body: JSON.stringify({ creatorId, input, nickname, label }),
        }),

  syncCreatorNow: async (creatorId: number): Promise<void> =>
    isDesktopRuntime()
      ? invoke<void>("sync_creator_now", { creatorId })
      : httpJson<void>("/api/creators/sync", {
          method: "POST",
          body: JSON.stringify({ creatorId }),
        }),

  deactivateAccount: async (secUid: string): Promise<void> =>
    isDesktopRuntime()
      ? invoke<void>("deactivate_account", { secUid })
      : httpJson<void>("/api/creators/deactivate", {
          method: "POST",
          body: JSON.stringify({ secUid }),
        }),

  getCreatorLedger: async (creatorId: number, sync = false): Promise<CreatorLedgerResp> =>
    isDesktopRuntime()
      ? invoke<CreatorLedgerResp>("get_creator_ledger", { creatorId, sync })
      : httpJson<CreatorLedgerResp>(
          `/api/creators/ledger?creatorId=${creatorId}&sync=${sync ? "true" : "false"}`
        ),

  syncAllCreatorLedgers: async (): Promise<CreatorLedgerSyncResult> =>
    isDesktopRuntime()
      ? invoke<CreatorLedgerSyncResult>("sync_all_creator_ledgers")
      : httpJson<CreatorLedgerSyncResult>("/api/creators/ledger/sync", { method: "POST" }),

  removeCreatorLedgerEntry: async (
    creatorId: number,
    awemeId: string,
    normalizedTitle: string
  ): Promise<number> =>
    isDesktopRuntime()
      ? invoke<number>("remove_creator_ledger_entry", { creatorId, awemeId, normalizedTitle })
      : httpJson<number>("/api/creators/ledger/remove", {
          method: "POST",
          body: JSON.stringify({ creatorId, awemeId, normalizedTitle }),
        }),

  startSyncNow: async (): Promise<void> =>
    isDesktopRuntime()
      ? invoke<void>("start_sync_now")
      : httpJson<void>("/api/sync/start", { method: "POST" }),

  stopSync: async (): Promise<void> =>
    isDesktopRuntime()
      ? invoke<void>("stop_sync")
      : httpJson<void>("/api/sync/stop", { method: "POST" }),

  resumeAfterCaptcha: async (): Promise<void> => {
    if (isDesktopRuntime()) return invoke<void>("resume_after_captcha");
  },

  retryFailedWorks: async (): Promise<number> =>
    isDesktopRuntime()
      ? invoke<number>("retry_failed_works")
      : httpJson<number>("/api/sync/retry-failed", { method: "POST" }),

  scanDuplicates: async (): Promise<void> =>
    isDesktopRuntime()
      ? invoke<void>("scan_duplicates")
      : httpJson<void>("/api/dedup/scan", { method: "POST" }),

  getDedupReport: async (): Promise<DedupScanReport | null> =>
    isDesktopRuntime()
      ? invoke<DedupScanReport | null>("get_dedup_report")
      : httpJson<DedupScanReport | null>("/api/dedup/report"),

  cleanDuplicates: async (
    relPaths: string[],
    options?: { cleanAll?: boolean; excludedGroupIds?: string[] }
  ): Promise<DedupCleanResult> =>
    isDesktopRuntime()
      ? invoke<DedupCleanResult>("clean_duplicates", { relPaths })
      : httpJson<DedupCleanResult>("/api/dedup/clean", {
          method: "POST",
          body: JSON.stringify(
            options?.cleanAll
              ? { cleanAll: true, excludedGroupIds: options.excludedGroupIds || [] }
              : { relPaths }
          ),
        }),

  getSyncStatus: async (): Promise<SyncSnapshot> =>
    isDesktopRuntime()
      ? invoke<SyncSnapshot>("get_sync_status")
      : httpJson<SyncSnapshot>("/api/sync/status"),

  getLogs: async (limit = 100): Promise<LogEntry[]> =>
    isDesktopRuntime()
      ? invoke<LogEntry[]>("get_logs", { limit })
      : httpJson<LogEntry[]>(`/api/logs?limit=${limit}`),

  onSyncStatus: async (cb: (status: SyncSnapshot) => void): Promise<UnlistenFn> =>
    isDesktopRuntime()
      ? listen<SyncSnapshot>("sync-status", (e) => cb(e.payload))
      : subscribeSse<SyncSnapshot>("sync-status", cb),

  onLoginUpdated: async (cb: (profile: LoginProfile) => void): Promise<UnlistenFn> =>
    isDesktopRuntime()
      ? listen<LoginProfile>("login-updated", (e) => cb(e.payload))
      : subscribeSse<LoginProfile>("login-updated", cb),

  onCreatorsUpdated: async (cb: () => void): Promise<UnlistenFn> =>
    isDesktopRuntime()
      ? listen<void>("creators-updated", () => cb())
      : subscribeSse<void>("creators-updated", cb),

  onDedupFinished: async (cb: (report: DedupScanReport) => void): Promise<UnlistenFn> =>
    isDesktopRuntime()
      ? listen<DedupScanReport>("dedup-finished", (e) => cb(e.payload))
      : subscribeSse<DedupScanReport>("dedup-finished", cb),

  onSseReconnected: async (cb: () => void): Promise<UnlistenFn> =>
    isDesktopRuntime() ? () => {} : subscribeSse<void>("sse-reconnected", cb),
};

export function formatSpeed(bps: number): string {
  if (!bps || bps <= 0) return "0 KB/s";
  if (bps < 1024) return `${bps} B/s`;
  if (bps < 1024 * 1024) return `${(bps / 1024).toFixed(1)} KB/s`;
  return `${(bps / (1024 * 1024)).toFixed(2)} MB/s`;
}

export function formatBytes(bytes: number): string {
  if (!bytes || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

/** 通用触发浏览器下载 `config.json`（桌面端 WebView2 与浏览器 WebUI 均可直接弹出保存下载） */
export function triggerDownloadJson(content: string, filename = "config.json") {
  const blob = new Blob([content], { type: "application/json;charset=utf-8" });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  document.body.removeChild(a);
  setTimeout(() => URL.revokeObjectURL(url), 2000);
}
