export interface Creator {
  id: number;
  displayName: string;
  folderName: string;
  enabled: boolean;
  note: string;
  createdAt: string;
  updatedAt: string;
}

export interface Account {
  secUid: string;
  uid: string;
  creatorId: number;
  nickname: string;
  uniqueId: string;
  avatarUrl: string;
  label: string;
  source: string;
  isFollowing: boolean;
  initialSyncDone: boolean;
  lastSyncedAt: string | null;
  downloadedCount: number;
}

export interface CreatorWithAccounts {
  creator: Creator;
  accounts: Account[];
  totalDownloaded: number;
  pendingCount: number;
  failedCount: number;
}

export interface LoginProfile {
  loggedIn: boolean;
  uid: string;
  secUid: string;
  nickname: string;
  avatarUrl: string;
  cookieUpdatedAt: string | null;
}

export interface AppSettings {
  downloadDir: string;
  syncIntervalHours: number;
  autoSyncEnabled: boolean;
  concurrentDownloads: number;
  downloadThreads: number;
  accountDelayMinSec: number;
  accountDelayMaxSec: number;
  downloadDelaySec: number;
  minimizeToTray: boolean;
  autoStart: boolean;
}

export interface SyncSnapshot {
  phase: string;
  message: string;
  currentCreatorName: string | null;
  currentCreatorCompletedWorks: number;
  currentCreatorTotalWorks: number;
  currentWorkTitle: string | null;
  currentFileProgress: number;
  currentSpeedBps: number;
  scannedAccounts: number;
  totalAccounts: number;
  sessionDownloaded: number;
  sessionFailed: number;
  nextScheduledAt: string | null;
  lastFinishedAt: string | null;
  captchaRequired: boolean;
}

export interface LogEntry {
  id: number;
  level: string;
  message: string;
  createdAt: string;
}

export interface MergeResult {
  targetCreatorId: number;
  movedFiles: number;
  mergedAccounts: number;
}
