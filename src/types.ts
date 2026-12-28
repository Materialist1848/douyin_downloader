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
  scheduleMode: "daily" | "interval" | string;
  scheduleHour: number;
  scheduleMinute: number;
  autoSyncEnabled: boolean;
  concurrentDownloads: number;
  downloadThreads: number;
  accountDelayMinSec: number;
  accountDelayMaxSec: number;
  downloadDelaySec: number;
  minimizeToTray: boolean;
  autoStart: boolean;
  configSyncPath: string;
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

export interface ImportBackupResult {
  settingsUpdated: boolean;
  authRestored: boolean;
  creatorsImported: number;
  accountsImported: number;
}

export interface RuntimeInfo {
  mode: "desktop" | "docker" | string;
  version: string;
  defaultConfigPath: string;
  downloadDirLocked: boolean;
}

export interface LoginScreenshot {
  imageBase64: string;
  loggedIn: boolean;
  captchaRequired?: boolean;
  pageTitle?: string;
  pageUrl?: string;
}

export interface DedupItem {
  label: string;
  relPaths: string[];
  fileCount: number;
  totalBytes: number;
  hasDupSuffix: boolean;
}

export interface DedupGroup {
  groupId: string;
  folderName: string;
  mediaType: "video" | "image_set" | string;
  keep: DedupItem;
  duplicates: DedupItem[];
  reclaimableBytes: number;
}

export interface DedupScanReport {
  scannedFolders: number;
  scannedUnits: number;
  duplicateGroups: DedupGroup[];
  totalDuplicateUnits: number;
  totalDuplicateFiles: number;
  totalReclaimableBytes: number;
}

export interface DedupCleanResult {
  deletedFiles: number;
  reclaimedBytes: number;
  updatedDbWorks: number;
  errors: string[];
}

export interface CreatorLedgerEntry {
  awemeId: string;
  publishDate: string;
  mediaType: "video" | "image_set" | string;
  title: string;
  normalizedTitle: string;
  files: string[];
  recordedAt: string;
}

export interface CreatorLedgerResp {
  folderName: string;
  ledgerFileName: string;
  entries: CreatorLedgerEntry[];
}

export interface CreatorLedgerSyncResult {
  syncedFolders: number;
  totalEntries: number;
  addedEntries: number;
}
