<script setup lang="ts">
import { computed } from "vue";
import { api, formatSpeed } from "../api/tauri";
import type { CreatorWithAccounts, LogEntry, LoginProfile, RuntimeInfo, SyncSnapshot } from "../types";

const props = defineProps<{
  runtime: RuntimeInfo;
  status: SyncSnapshot;
  login: LoginProfile;
  creators: CreatorWithAccounts[];
  logs: LogEntry[];
}>();

const emit = defineEmits<{
  (e: "toast", msg: string): void;
  (e: "refresh"): void;
  (e: "goto-login"): void;
}>();

const isRunning = computed(() =>
  ["syncing_followings", "scanning_posts", "downloading", "waiting_captcha"].includes(
    props.status.phase
  )
);

const totalDownloadedAll = computed(() =>
  props.creators.reduce((sum, c) => sum + c.totalDownloaded, 0)
);

const totalAccountsAll = computed(() =>
  props.creators.reduce((sum, c) => sum + c.accounts.length, 0)
);

const totalFailedAll = computed(() =>
  props.creators.reduce((sum, c) => sum + c.failedCount, 0)
);

async function handleStartSync() {
  if (!props.login.loggedIn) {
    emit("toast", "请先打开内置窗口扫码登录抖音账号");
    emit("goto-login");
    return;
  }
  try {
    await api.startSyncNow();
    emit("toast", "已启动单线程防风控同步任务");
  } catch (e) {
    emit("toast", String(e));
  }
}

async function handleStopSync() {
  try {
    await api.stopSync();
    emit("toast", "正在安全停止，断点文件已保留");
  } catch (e) {
    emit("toast", String(e));
  }
}

async function handleOpenCaptchaWindow() {
  if (props.runtime.mode === "docker") {
    emit("goto-login");
    emit("toast", "请点击「打开内置浏览器画面（扫码 / 过验证）」手动拖动滑块完成验证");
    return;
  }
  await api.openDouyinLoginWindow();
}

async function handleResumeCaptcha() {
  if (props.runtime.mode === "docker") {
    await api.startSyncNow();
    emit("toast", "已重新启动同步任务");
    return;
  }
  await api.resumeAfterCaptcha();
  emit("toast", "已恢复同步任务");
}

async function handleRetryFailed() {
  try {
    const count = await api.retryFailedWorks();
    emit("toast", `已将 ${count} 条失败记录重新加入待下载队列`);
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  }
}

async function handleOpenFolder() {
  try {
    await api.openDownloadFolder();
  } catch (e) {
    emit("toast", String(e));
  }
}
</script>

<template>
  <div>
    <div class="page-header">
      <h2 class="page-title">总览与同步任务</h2>
      <div class="btn-group">
        <button v-if="runtime.mode === 'desktop'" class="btn" @click="handleOpenFolder">
          打开下载目录
        </button>
        <button
          v-if="totalFailedAll > 0 && !isRunning"
          class="btn btn-warning"
          @click="handleRetryFailed"
        >
          重试失败项 ({{ totalFailedAll }})
        </button>
        <button v-if="!isRunning" class="btn btn-primary" @click="handleStartSync">
          立即全量/增量同步
        </button>
        <button v-else class="btn btn-danger" @click="handleStopSync">
          停止当前任务
        </button>
      </div>
    </div>

    <div v-if="status.captchaRequired" class="alert-banner">
      <div>
        <strong>检测到抖音安全验证：</strong>{{ status.message }}
      </div>
      <div class="btn-group">
        <button class="btn btn-sm" @click="handleOpenCaptchaWindow">打开验证窗口</button>
        <button class="btn btn-primary btn-sm" @click="handleResumeCaptcha">我已完成验证，继续</button>
      </div>
    </div>

    <div class="stats-grid">
      <div class="stat-box">
        <div class="stat-label">活跃归档博主 / 绑定账号</div>
        <div class="stat-value">{{ creators.length }} / {{ totalAccountsAll }}</div>
      </div>
      <div class="stat-box">
        <div class="stat-label">累计已下载作品</div>
        <div class="stat-value">{{ totalDownloadedAll }}</div>
      </div>
      <div class="stat-box">
        <div class="stat-label">本次下载 / 失败</div>
        <div class="stat-value">{{ status.sessionDownloaded }} / {{ status.sessionFailed }}</div>
      </div>
      <div class="stat-box">
        <div class="stat-label">下次定时自动巡检</div>
        <div class="stat-value" style="font-size: 13px; margin-top: 6px;">
          {{ status.nextScheduledAt || "未开启自动巡检" }}
        </div>
      </div>
    </div>

    <div class="card">
      <div style="display: flex; justify-content: space-between; align-items: center;">
        <h3 class="card-title" style="margin: 0;">当前任务状态（严格按博主顺序下载）</h3>
        <span
          class="badge"
          :class="{
            'badge-green': status.phase === 'idle',
            'badge-blue': ['syncing_followings', 'scanning_posts', 'downloading'].includes(status.phase),
            'badge-amber': status.phase === 'waiting_captcha',
            'badge-red': status.phase === 'error',
          }"
        >
          {{ status.phase }}
        </span>
      </div>

      <p style="margin: 10px 0 6px; color: var(--text);">{{ status.message }}</p>

      <div v-if="status.currentCreatorName" style="font-size: 13px; color: var(--text-muted);">
        当前博主：<strong>{{ status.currentCreatorName }}</strong>
        <span v-if="status.totalAccounts > 0">
          （博主进度 {{ status.scannedAccounts }} / {{ status.totalAccounts }}）
        </span>
        <span style="margin-left: 8px; color: var(--text);">
          · 该博主作品：<strong>已下载 {{ status.currentCreatorCompletedWorks }} / 共 {{ status.currentCreatorTotalWorks }} 个</strong>
        </span>
      </div>

      <div v-if="status.currentWorkTitle" style="font-size: 13px; color: var(--text-muted); margin-top: 4px;">
        正在下载：{{ status.currentWorkTitle }} · {{ status.currentFileProgress.toFixed(1) }}% ·
        {{ formatSpeed(status.currentSpeedBps) }}
      </div>

      <div class="progress-bar">
        <div class="progress-fill" :style="{ width: `${Math.min(100, status.currentFileProgress)}%` }" />
      </div>

      <div style="font-size: 12px; color: var(--text-muted); display: flex; justify-content: space-between;">
        <span>下载规则：下完当前博主全部作品再切下一个 · 动态图仅存静态图 · 元数据时间自动改为发布时间</span>
        <span v-if="status.lastFinishedAt">上次完成：{{ status.lastFinishedAt }}</span>
      </div>
    </div>

    <div class="card">
      <div style="display: flex; justify-content: space-between; align-items: center; margin-bottom: 10px;">
        <h3 class="card-title" style="margin: 0;">运行日志</h3>
        <button class="btn btn-sm" @click="emit('refresh')">刷新日志</button>
      </div>
      <div class="log-list">
        <div v-if="logs.length === 0" style="color: #94a3b8;">暂无日志记录</div>
        <div
          v-for="item in logs"
          :key="item.id"
          class="log-item"
          :class="{
            'log-warn': item.level === 'warn',
            'log-error': item.level === 'error',
          }"
        >
          <span class="log-time">[{{ item.createdAt }}]</span>
          <span>{{ item.message }}</span>
        </div>
      </div>
    </div>
  </div>
</template>
