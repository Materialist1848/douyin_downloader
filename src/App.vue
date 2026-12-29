<script setup lang="ts">
import { onMounted, onUnmounted, ref } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { api, isDesktopRuntime } from "./api/tauri";
import type {
  AppSettings,
  CreatorWithAccounts,
  DedupScanReport,
  LogEntry,
  LoginProfile,
  RuntimeInfo,
  SyncSnapshot,
} from "./types";
import OverviewPanel from "./components/OverviewPanel.vue";
import CreatorsPanel from "./components/CreatorsPanel.vue";
import LoginPanel from "./components/LoginPanel.vue";
import SettingsPanel from "./components/SettingsPanel.vue";

type TabKey = "overview" | "creators" | "login" | "settings";

const activeTab = ref<TabKey>("overview");
const toastMsg = ref("");
let toastTimer: number | null = null;

const runtime = ref<RuntimeInfo>({
  mode: isDesktopRuntime() ? "desktop" : "docker",
  version: "0.2.0",
  defaultConfigPath: "",
  downloadDirLocked: !isDesktopRuntime(),
});

const login = ref<LoginProfile>({
  loggedIn: false,
  uid: "",
  secUid: "",
  nickname: "",
  avatarUrl: "",
  cookieUpdatedAt: null,
});

const settings = ref<AppSettings>({
  downloadDir: "",
  syncIntervalHours: 24,
  scheduleMode: "interval",
  scheduleHour: 3,
  scheduleMinute: 0,
  autoSyncEnabled: true,
  concurrentDownloads: 1,
  downloadThreads: 1,
  accountDelayMinSec: 2,
  accountDelayMaxSec: 5,
  downloadDelaySec: 2,
  minimizeToTray: true,
  autoStart: false,
  configSyncPath: "",
});

const status = ref<SyncSnapshot>({
  phase: "idle",
  message: "正在初始化...",
  currentCreatorName: null,
  currentCreatorCompletedWorks: 0,
  currentCreatorTotalWorks: 0,
  currentWorkTitle: null,
  currentFileProgress: 0,
  currentSpeedBps: 0,
  scannedAccounts: 0,
  totalAccounts: 0,
  sessionDownloaded: 0,
  sessionFailed: 0,
  nextScheduledAt: null,
  lastFinishedAt: null,
  captchaRequired: false,
});

const creators = ref<CreatorWithAccounts[]>([]);
const logs = ref<LogEntry[]>([]);
const lastDedupReport = ref<DedupScanReport | null>(null);
const dedupAutoOpenSeq = ref(0);

const unlisteners: UnlistenFn[] = [];

function showToast(msg: string) {
  toastMsg.value = msg;
  if (toastTimer) window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => {
    toastMsg.value = "";
  }, 4000);
}

async function refreshAll() {
  try {
    const [rt, p, s, st, c, l, dr] = await Promise.all([
      api.getRuntimeInfo(),
      api.getLoginProfile(),
      api.getSettings(),
      api.getSyncStatus(),
      api.listCreators(),
      api.getLogs(120),
      api.getDedupReport(),
    ]);
    runtime.value = rt;
    login.value = p;
    settings.value = s;
    status.value = st;
    creators.value = c;
    logs.value = l;
    lastDedupReport.value = dr;
  } catch (e) {
    showToast(`加载数据失败: ${String(e)}`);
  }
}

onMounted(async () => {
  await refreshAll();
  unlisteners.push(
    await api.onSyncStatus((st) => {
      status.value = st;
    })
  );
  unlisteners.push(
    await api.onLoginUpdated((p) => {
      login.value = p;
      showToast(p.loggedIn ? `已登录抖音账号：${p.nickname}` : "登录状态已清除");
    })
  );
  unlisteners.push(
    await api.onCreatorsUpdated(async () => {
      creators.value = await api.listCreators();
      logs.value = await api.getLogs(120);
    })
  );
  unlisteners.push(
    await api.onDedupFinished((report) => {
      lastDedupReport.value = report;
      if (report.duplicateGroups.length === 0) {
        showToast(
          `重复检测完成：已扫 ${report.scannedFolders} 个目录 / ${report.scannedUnits} 份作品，未发现完全重复的视频或图集`
        );
      } else {
        activeTab.value = "overview";
        dedupAutoOpenSeq.value += 1;
      }
    })
  );
  // 手机切后台/锁屏后 SSE 重连时自动补拉一次最新进度条、日志与博主列表
  unlisteners.push(
    await api.onSseReconnected(() => {
      refreshAll();
    })
  );
});

onUnmounted(() => {
  for (const fn of unlisteners) fn();
});
</script>

<template>
  <div class="layout">
    <!-- 手机竖屏顶部状态栏（桌面端自动隐藏） -->
    <header class="mobile-header">
      <div class="mobile-brand">
        <strong>抖音关注下载器</strong>
        <span>{{ runtime.mode === "docker" ? "Docker WebUI" : "桌面端" }}</span>
      </div>
      <button class="mobile-account-pill" @click="activeTab = 'login'">
        <span class="status-dot" :class="login.loggedIn ? 'dot-online' : 'dot-offline'" />
        <span class="mobile-account-name">
          {{ login.loggedIn ? login.nickname : "未登录" }}
        </span>
      </button>
    </header>

    <aside class="sidebar">
      <div class="brand">
        抖音关注下载器
        <small>
          {{ runtime.mode === "docker" ? "Docker WebUI · NAS 归档" : "桌面端 · 大小号自动归档" }}
        </small>
      </div>

      <button
        class="nav-item"
        :class="{ active: activeTab === 'overview' }"
        @click="activeTab = 'overview'"
      >
        <span class="nav-label-full">总览与任务</span>
        <span class="nav-label-short">总览</span>
      </button>
      <button
        class="nav-item"
        :class="{ active: activeTab === 'creators' }"
        @click="activeTab = 'creators'"
      >
        <span class="nav-label-full">博主与大小号 ({{ creators.length }})</span>
        <span class="nav-label-short">博主({{ creators.length }})</span>
      </button>
      <button
        class="nav-item"
        :class="{ active: activeTab === 'login' }"
        @click="activeTab = 'login'"
      >
        <span class="nav-label-full">账号登录</span>
        <span class="nav-label-short">登录</span>
      </button>
      <button
        class="nav-item"
        :class="{ active: activeTab === 'settings' }"
        @click="activeTab = 'settings'"
      >
        <span class="nav-label-full">软件设置</span>
        <span class="nav-label-short">设置</span>
      </button>

      <div class="sidebar-footer">
        <div class="account-pill" @click="activeTab = 'login'">
          <div>
            <span class="status-dot" :class="login.loggedIn ? 'dot-online' : 'dot-offline'" />
            <strong style="color: #fff;">
              {{ login.loggedIn ? login.nickname : "未登录抖音" }}
            </strong>
          </div>
          <div style="margin-top: 4px; font-size: 11px;">
            {{ login.loggedIn ? "点击管理登录 / 导入备份" : "点击扫码或导入配置登录" }}
          </div>
        </div>
      </div>
    </aside>

    <main class="main-content">
      <OverviewPanel
        v-if="activeTab === 'overview'"
        :runtime="runtime"
        :status="status"
        :login="login"
        :creators="creators"
        :logs="logs"
        :last-dedup-report="lastDedupReport"
        :dedup-auto-open-seq="dedupAutoOpenSeq"
        @toast="showToast"
        @refresh="refreshAll"
        @goto-login="activeTab = 'login'"
        @clear-dedup-report="lastDedupReport = null"
      />
      <CreatorsPanel
        v-else-if="activeTab === 'creators'"
        :runtime="runtime"
        :creators="creators"
        @toast="showToast"
        @refresh="refreshAll"
      />
      <LoginPanel
        v-else-if="activeTab === 'login'"
        :runtime="runtime"
        :login="login"
        @toast="showToast"
        @refresh="refreshAll"
      />
      <SettingsPanel
        v-else
        :runtime="runtime"
        :settings="settings"
        @toast="showToast"
        @saved="(s) => { settings = s; refreshAll(); }"
        @refresh="refreshAll"
      />
    </main>

    <div v-if="toastMsg" class="toast">{{ toastMsg }}</div>
  </div>
</template>
