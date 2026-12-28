<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { api, formatBytes, formatSpeed } from "../api/tauri";
import type {
  CreatorWithAccounts,
  DedupScanReport,
  LogEntry,
  LoginProfile,
  RuntimeInfo,
  SyncSnapshot,
} from "../types";

const props = defineProps<{
  runtime: RuntimeInfo;
  status: SyncSnapshot;
  login: LoginProfile;
  creators: CreatorWithAccounts[];
  logs: LogEntry[];
  lastDedupReport: DedupScanReport | null;
  dedupAutoOpenSeq: number;
}>();

const emit = defineEmits<{
  (e: "toast", msg: string): void;
  (e: "refresh"): void;
  (e: "goto-login"): void;
  (e: "clear-dedup-report"): void;
}>();

const isRunning = computed(() =>
  [
    "syncing_followings",
    "scanning_posts",
    "downloading",
    "waiting_captcha",
    "dedup_scanning",
  ].includes(props.status.phase)
);

const isDedupRunning = computed(() => props.status.phase === "dedup_scanning");

const phaseLabel = computed(() => {
  switch (props.status.phase) {
    case "idle":
      return "空闲";
    case "syncing_followings":
      return "同步关注中";
    case "scanning_posts":
      return "扫描作品中";
    case "downloading":
      return "下载中";
    case "dedup_scanning":
      return "重复检测中";
    case "waiting_captcha":
      return "等待安全验证";
    case "error":
      return "已中断";
    default:
      return props.status.phase;
  }
});

const totalDownloadedAll = computed(() =>
  props.creators.reduce((sum, c) => sum + c.totalDownloaded, 0)
);

const totalAccountsAll = computed(() =>
  props.creators.reduce((sum, c) => sum + c.accounts.length, 0)
);

const totalFailedAll = computed(() =>
  props.creators.reduce((sum, c) => sum + c.failedCount, 0)
);

// 手动重复检测弹窗状态（扫描过程复用统一进度条，支持数万组分页流畅浏览与全量一键清理）
const dedupStarting = ref(false);
const dedupCleaning = ref(false);
const showDedupModal = ref(false);
const dedupSelectAllMode = ref(true);
const dedupExcludedIds = ref<Set<string>>(new Set());
const dedupIncludedIds = ref<Set<string>>(new Set());
const dedupPage = ref(1);
const DEDUP_PAGE_SIZE = 50;

const dedupReport = computed(() => props.lastDedupReport);

const dedupTotalPages = computed(() => {
  const len = dedupReport.value?.duplicateGroups.length || 0;
  return Math.max(1, Math.ceil(len / DEDUP_PAGE_SIZE));
});

const pagedDedupGroups = computed(() => {
  const groups = dedupReport.value?.duplicateGroups || [];
  const start = (dedupPage.value - 1) * DEDUP_PAGE_SIZE;
  return groups.slice(start, start + DEDUP_PAGE_SIZE);
});

function isGroupSelected(groupId: string): boolean {
  if (dedupSelectAllMode.value) {
    return !dedupExcludedIds.value.has(groupId);
  }
  return dedupIncludedIds.value.has(groupId);
}

function resetDedupSelectionToAll() {
  dedupSelectAllMode.value = true;
  dedupExcludedIds.value = new Set();
  dedupIncludedIds.value = new Set();
  dedupPage.value = 1;
}

watch(
  () => props.dedupAutoOpenSeq,
  (seq) => {
    if (seq > 0 && props.lastDedupReport && props.lastDedupReport.duplicateGroups.length > 0) {
      resetDedupSelectionToAll();
      showDedupModal.value = true;
    }
  }
);

function openExistingDedupReport() {
  if (!props.lastDedupReport || props.lastDedupReport.duplicateGroups.length === 0) return;
  resetDedupSelectionToAll();
  showDedupModal.value = true;
}

const isAllDedupSelected = computed(() => {
  const total = dedupReport.value?.duplicateGroups.length || 0;
  if (total === 0) return false;
  return (
    (dedupSelectAllMode.value && dedupExcludedIds.value.size === 0) ||
    (!dedupSelectAllMode.value && dedupIncludedIds.value.size === total)
  );
});

const selectedSummary = computed(() => {
  const report = dedupReport.value;
  if (!report) return { groups: 0, files: 0, bytes: 0 };
  if (dedupSelectAllMode.value && dedupExcludedIds.value.size === 0) {
    return {
      groups: report.duplicateGroups.length,
      files: report.totalDuplicateFiles,
      bytes: report.totalReclaimableBytes,
    };
  }
  let groups = 0;
  let files = 0;
  let bytes = 0;
  for (const g of report.duplicateGroups) {
    if (!isGroupSelected(g.groupId)) continue;
    groups++;
    bytes += g.reclaimableBytes;
    for (const d of g.duplicates) {
      files += d.fileCount;
    }
  }
  return { groups, files, bytes };
});

async function handleScanDuplicates() {
  if (dedupStarting.value || isRunning.value) return;
  dedupStarting.value = true;
  try {
    await api.scanDuplicates();
    emit("toast", "已开始后台重复检测，可在下方进度条实时查看扫描进度");
  } catch (e) {
    emit("toast", `启动重复检测失败：${String(e)}`);
  } finally {
    dedupStarting.value = false;
  }
}

function toggleDedupGroup(groupId: string) {
  if (dedupSelectAllMode.value) {
    const next = new Set(dedupExcludedIds.value);
    if (next.has(groupId)) next.delete(groupId);
    else next.add(groupId);
    dedupExcludedIds.value = next;
  } else {
    const next = new Set(dedupIncludedIds.value);
    if (next.has(groupId)) next.delete(groupId);
    else next.add(groupId);
    dedupIncludedIds.value = next;
  }
}

function toggleSelectAllDedup() {
  if (isAllDedupSelected.value) {
    dedupSelectAllMode.value = false;
    dedupExcludedIds.value = new Set();
    dedupIncludedIds.value = new Set();
  } else {
    resetDedupSelectionToAll();
  }
}

async function handleConfirmDedupClean() {
  const report = dedupReport.value;
  if (!report || selectedSummary.value.files === 0 || dedupCleaning.value) return;
  dedupCleaning.value = true;
  try {
    let res;
    if (dedupSelectAllMode.value) {
      // Docker 端走极轻量 cleanAll 避免超 2MB 请求体；桌面端仍收集路径
      const relPaths =
        props.runtime.mode === "desktop"
          ? report.duplicateGroups
              .filter((g) => !dedupExcludedIds.value.has(g.groupId))
              .flatMap((g) => g.duplicates.flatMap((d) => d.relPaths))
          : [];
      res = await api.cleanDuplicates(relPaths, {
        cleanAll: true,
        excludedGroupIds: Array.from(dedupExcludedIds.value),
      });
    } else {
      const relPaths = report.duplicateGroups
        .filter((g) => dedupIncludedIds.value.has(g.groupId))
        .flatMap((g) => g.duplicates.flatMap((d) => d.relPaths));
      res = await api.cleanDuplicates(relPaths);
    }
    showDedupModal.value = false;
    resetDedupSelectionToAll();
    emit("clear-dedup-report");
    const errTip = res.errors.length > 0 ? `（另有 ${res.errors.length} 个文件未能删除）` : "";
    emit(
      "toast",
      `去重完成：已删除 ${res.deletedFiles} 个重复文件，释放 ${formatBytes(res.reclaimedBytes)} 空间${errTip}`
    );
    emit("refresh");
  } catch (e) {
    emit("toast", `执行去重失败：${String(e)}`);
  } finally {
    dedupCleaning.value = false;
  }
}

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
          class="btn"
          :disabled="dedupStarting || isRunning"
          @click="handleScanDuplicates"
        >
          {{ isDedupRunning ? "重复检测中..." : "重复检测" }}
        </button>
        <button
          v-if="dedupReport && dedupReport.duplicateGroups.length > 0 && !isRunning"
          class="btn btn-warning"
          @click="openExistingDedupReport"
        >
          查看重复结果 ({{ dedupReport.duplicateGroups.length }} 组)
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
        <h3 class="card-title" style="margin: 0;">当前任务状态（同步 / 下载 / 重复检测统一进度）</h3>
        <span
          class="badge"
          :class="{
            'badge-green': status.phase === 'idle',
            'badge-blue': ['syncing_followings', 'scanning_posts', 'downloading', 'dedup_scanning'].includes(status.phase),
            'badge-amber': status.phase === 'waiting_captcha',
            'badge-red': status.phase === 'error',
          }"
        >
          {{ phaseLabel }}
        </span>
      </div>

      <p style="margin: 10px 0 6px; color: var(--text);">{{ status.message }}</p>

      <div v-if="status.currentCreatorName" style="font-size: 13px; color: var(--text-muted);">
        <template v-if="isDedupRunning">
          当前目录：<strong>{{ status.currentCreatorName }}</strong>
          <span v-if="status.totalAccounts > 0">
            （目录进度 {{ status.scannedAccounts }} / {{ status.totalAccounts }}）
          </span>
          <span style="margin-left: 8px; color: var(--text);">
            · 本目录作品：<strong>{{ status.currentCreatorTotalWorks }} 份</strong> · 进度
            <strong>{{ status.currentFileProgress.toFixed(1) }}%</strong>
          </span>
        </template>
        <template v-else>
          当前博主：<strong>{{ status.currentCreatorName }}</strong>
          <span v-if="status.totalAccounts > 0">
            （博主进度 {{ status.scannedAccounts }} / {{ status.totalAccounts }}）
          </span>
          <span style="margin-left: 8px; color: var(--text);">
            · 该博主作品：<strong>已下载 {{ status.currentCreatorCompletedWorks }} / 共 {{ status.currentCreatorTotalWorks }} 个</strong>
          </span>
        </template>
      </div>

      <div v-if="status.currentWorkTitle" style="font-size: 13px; color: var(--text-muted); margin-top: 4px;">
        <template v-if="isDedupRunning">
          检测进度：{{ status.currentWorkTitle }} · {{ status.currentFileProgress.toFixed(1) }}%
        </template>
        <template v-else>
          正在下载：{{ status.currentWorkTitle }} · {{ status.currentFileProgress.toFixed(1) }}% ·
          {{ formatSpeed(status.currentSpeedBps) }}
        </template>
      </div>

      <div class="progress-bar">
        <div class="progress-fill" :style="{ width: `${Math.min(100, status.currentFileProgress)}%` }" />
      </div>

      <div class="task-footer-meta">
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

    <!-- 手动重复检测与清理确认弹窗 -->
    <div
      v-if="showDedupModal && dedupReport"
      class="modal-mask"
      @click.self="!dedupCleaning && (showDedupModal = false)"
    >
      <div class="modal-box dedup-modal">
        <div style="display: flex; justify-content: space-between; align-items: center; gap: 8px;">
          <h3 class="card-title" style="margin: 0;">重复视频 / 图集检测结果</h3>
          <button
            class="btn btn-sm"
            :disabled="dedupCleaning"
            @click="toggleSelectAllDedup"
          >
            {{ isAllDedupSelected ? "取消全选" : "全选全部" }}
          </button>
        </div>

        <p style="font-size: 13px; color: var(--text-muted); margin: 8px 0 12px;">
          已扫描 {{ dedupReport.scannedFolders }} 个目录 / {{ dedupReport.scannedUnits }} 份作品，
          按同标题与张数快速匹配到 <strong>{{ dedupReport.duplicateGroups.length }}</strong> 组重复项（共
          <strong>{{ dedupReport.totalDuplicateFiles }}</strong> 个重复文件，可释放
          <strong>{{ formatBytes(dedupReport.totalReclaimableBytes) }}</strong>）。
          每组默认<strong>保留最干净的一份/一套</strong>（无标题作品已自动核对大小），清理后数据库记录仍保持已完成，不会在下次同步时重新下载。
        </p>

        <div class="dedup-list">
          <div
            v-for="group in pagedDedupGroups"
            :key="group.groupId"
            class="dedup-group-card"
          >
            <div class="dedup-group-header">
              <label style="display: flex; align-items: center; gap: 8px; cursor: pointer; min-width: 0;">
                <input
                  type="checkbox"
                  :checked="isGroupSelected(group.groupId)"
                  style="width: 16px; height: 16px; flex-shrink: 0;"
                  @change="toggleDedupGroup(group.groupId)"
                />
                <strong style="word-break: break-word;">{{ group.folderName }}</strong>
                <span class="badge badge-blue">
                  {{ group.mediaType === "video" ? "视频" : "整套图集" }}
                </span>
              </label>
              <span class="badge badge-amber">
                可释放 {{ formatBytes(group.reclaimableBytes) }}
              </span>
            </div>

            <div class="dedup-keep-row">
              <span class="badge badge-green">保留</span>
              <span class="dedup-filename">{{ group.keep.label }}</span>
              <span class="dedup-size">{{ formatBytes(group.keep.totalBytes) }}</span>
            </div>

            <div
              v-for="(dup, idx) in group.duplicates"
              :key="idx"
              class="dedup-del-row"
            >
              <span class="badge badge-red">将删除</span>
              <span class="dedup-filename">{{ dup.label }}</span>
              <span class="dedup-size">{{ formatBytes(dup.totalBytes) }}</span>
            </div>
          </div>
        </div>

        <div
          v-if="dedupTotalPages > 1"
          style="display: flex; justify-content: space-between; align-items: center; margin-top: 10px; font-size: 12px; color: var(--text-muted);"
        >
          <span>
            第 {{ dedupPage }} / {{ dedupTotalPages }} 页（每页 {{ DEDUP_PAGE_SIZE }} 组，已勾选
            {{ selectedSummary.groups }} 组）
          </span>
          <div class="btn-group">
            <button
              class="btn btn-sm"
              :disabled="dedupPage <= 1"
              @click="dedupPage -= 1"
            >
              上一页
            </button>
            <button
              class="btn btn-sm"
              :disabled="dedupPage >= dedupTotalPages"
              @click="dedupPage += 1"
            >
              下一页
            </button>
          </div>
        </div>

        <div class="btn-group" style="justify-content: flex-end; margin-top: 14px;">
          <button class="btn" :disabled="dedupCleaning" @click="showDedupModal = false">
            取消
          </button>
          <button
            class="btn btn-danger"
            :disabled="dedupCleaning || selectedSummary.files === 0"
            @click="handleConfirmDedupClean"
          >
            {{
              dedupCleaning
                ? "正在清理..."
                : `确认去重（删 ${selectedSummary.files} 个文件，释放 ${formatBytes(selectedSummary.bytes)}）`
            }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
