<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { open } from "@tauri-apps/plugin-dialog";
import { api, isDesktopRuntime, triggerDownloadJson } from "../api/tauri";
import type { AppSettings, RuntimeInfo } from "../types";

const props = defineProps<{
  runtime: RuntimeInfo;
  settings: AppSettings;
}>();

const emit = defineEmits<{
  (e: "toast", msg: string): void;
  (e: "saved", settings: AppSettings): void;
  (e: "refresh"): void;
}>();

const INTERVAL_OPTIONS = [1, 2, 3, 4, 6, 12, 24] as const;

const form = ref<AppSettings>({ ...props.settings });
const saving = ref(false);
const importInputEl = ref<HTMLInputElement | null>(null);

watch(
  () => props.settings,
  (val) => {
    form.value = { ...val };
  },
  { deep: true }
);

function pad2(n: number): string {
  return String(Math.max(0, Math.floor(n || 0))).padStart(2, "0");
}

const schedulePreview = computed(() => {
  if (!form.value.autoSyncEnabled) {
    return "自动定时同步已关闭，仅在手动点击「立即同步」时运行。";
  }
  const hh = pad2(Math.min(23, form.value.scheduleHour));
  const mm = pad2(Math.min(59, form.value.scheduleMinute));
  if (form.value.scheduleMode === "daily") {
    return `每天固定在 ${hh}:${mm} 自动巡检并下载更新。`;
  }
  const step = INTERVAL_OPTIONS.includes(form.value.syncIntervalHours as (typeof INTERVAL_OPTIONS)[number])
    ? form.value.syncIntervalHours
    : 24;
  const times: string[] = [];
  const baseH = Math.max(0, Math.min(23, Math.floor(form.value.scheduleHour || 0)));
  const startH = baseH % step;
  for (let h = startH; h < 24; h += step) {
    times.push(`${pad2(h)}:${mm}`);
  }
  const sample = times.length <= 8 ? times.join("、") : `${times.slice(0, 6).join("、")} ... 共 ${times.length} 次/天`;
  return `以每天 ${hh}:${mm} 为起始点，每隔 ${step} 小时自动同步一次（每日触发时刻：${sample}）。`;
});

async function chooseDir() {
  if (!isDesktopRuntime()) return;
  try {
    const selected = await open({
      directory: true,
      multiple: false,
      defaultPath: form.value.downloadDir || undefined,
      title: "选择抖音下载根目录",
    });
    if (typeof selected === "string" && selected.trim()) {
      form.value.downloadDir = selected;
    }
  } catch (e) {
    emit("toast", `选择目录失败：${String(e)}`);
  }
}

async function handleSave() {
  saving.value = true;
  try {
    form.value.scheduleHour = Math.max(
      0,
      Math.min(23, Math.floor(Number(form.value.scheduleHour) || 0))
    );
    form.value.scheduleMinute = Math.max(
      0,
      Math.min(59, Math.floor(Number(form.value.scheduleMinute) || 0))
    );
    if (!INTERVAL_OPTIONS.includes(form.value.syncIntervalHours as (typeof INTERVAL_OPTIONS)[number])) {
      form.value.syncIntervalHours = 24;
    }
    form.value.concurrentDownloads = Math.max(
      1,
      Math.min(16, Math.floor(Number(form.value.concurrentDownloads) || 1))
    );
    form.value.downloadThreads = Math.max(
      1,
      Math.min(32, Math.floor(Number(form.value.downloadThreads) || 1))
    );
    if (form.value.accountDelayMaxSec < form.value.accountDelayMinSec) {
      form.value.accountDelayMaxSec = form.value.accountDelayMinSec;
    }
    await api.saveSettings(form.value);
    emit("saved", { ...form.value });
    emit("toast", "设置已保存并自动写入 config.json 备份");
  } catch (e) {
    emit("toast", String(e));
  } finally {
    saving.value = false;
  }
}

async function handleExportConfig() {
  try {
    const content = await api.exportConfigJson();
    triggerDownloadJson(content, "config.json");
    emit("toast", "已导出 config.json（包含登录凭证、设置与大小号绑定关系）");
  } catch (e) {
    emit("toast", `导出配置失败：${String(e)}`);
  }
}

function triggerImportConfig() {
  importInputEl.value?.click();
}

async function handleImportFile(ev: Event) {
  const input = ev.target as HTMLInputElement;
  const file = input.files?.[0];
  if (!file) return;
  try {
    const text = await file.text();
    const res = await api.importConfigJson(text);
    emit(
      "toast",
      `导入成功！登录态: ${res.authRestored ? "已恢复" : "未变更"}，同步 ${res.creatorsImported} 位博主 / ${res.accountsImported} 个账号`
    );
    emit("refresh");
  } catch (e) {
    emit("toast", `导入配置失败：${String(e)}`);
  } finally {
    input.value = "";
  }
}
</script>

<template>
  <div>
    <div class="page-header">
      <h2 class="page-title">软件设置</h2>
      <button class="btn btn-primary" :disabled="saving" @click="handleSave">
        {{ saving ? "保存中..." : "保存设置" }}
      </button>
    </div>

    <!-- 定时同步调度 -->
    <div class="card">
      <h3 class="card-title">自动同步时间设置</h3>

      <div class="form-row">
        <div>
          <strong>开启定时自动巡检</strong>
          <div class="form-desc">
            后台按设定时间自动检查关注列表变动（新增自动入队，取关移出清单但保留文件）并增量下载新作品。
          </div>
        </div>
        <input v-model="form.autoSyncEnabled" type="checkbox" style="width: 18px; height: 18px;" />
      </div>

      <div class="form-row">
        <div>
          <strong>定时模式</strong>
          <div class="form-desc">可选择“每天固定时刻”或“从每天指定时刻起每隔 X 小时”。</div>
        </div>
        <div style="display: flex; gap: 14px; align-items: center;">
          <label style="display: flex; align-items: center; gap: 6px; cursor: pointer;">
            <input v-model="form.scheduleMode" type="radio" value="daily" />
            <span>每天定时</span>
          </label>
          <label style="display: flex; align-items: center; gap: 6px; cursor: pointer;">
            <input v-model="form.scheduleMode" type="radio" value="interval" />
            <span>间隔 X 小时</span>
          </label>
        </div>
      </div>

      <div class="form-row">
        <div>
          <strong>{{ form.scheduleMode === "daily" ? "每天执行时间" : "每日起始基准时间" }}</strong>
          <div class="form-desc">填入 24 小时制的小时（00~23）和分钟（00~59）。</div>
        </div>
        <div style="display: flex; align-items: center; gap: 8px;">
          <input
            v-model.number="form.scheduleHour"
            type="number"
            min="0"
            max="23"
            class="input"
            style="width: 76px; text-align: center;"
          />
          <span>时</span>
          <input
            v-model.number="form.scheduleMinute"
            type="number"
            min="0"
            max="59"
            class="input"
            style="width: 76px; text-align: center;"
          />
          <span>分</span>
        </div>
      </div>

      <div v-if="form.scheduleMode === 'interval'" class="form-row">
        <div>
          <strong>自动同步间隔（小时）</strong>
          <div class="form-desc">从填入的起始时间开始，每隔 X 小时自动触发一次同步。</div>
        </div>
        <div style="display: flex; gap: 6px; flex-wrap: wrap;">
          <button
            v-for="h in INTERVAL_OPTIONS"
            :key="h"
            type="button"
            class="btn btn-sm"
            :class="{ 'btn-primary': form.syncIntervalHours === h }"
            @click="form.syncIntervalHours = h"
          >
            {{ h }} 小时
          </button>
        </div>
      </div>

      <div
        style="margin-top: 10px; padding: 10px 12px; border-radius: 7px; background: #f8fafc; font-size: 13px; color: var(--text);"
      >
        当前生效规则：<strong>{{ schedulePreview }}</strong>
      </div>
    </div>

    <!-- 配置备份与双端同步 -->
    <div class="card">
      <h3 class="card-title">配置备份与双端同步（config.json）</h3>

      <div class="form-row">
        <div>
          <strong>自动配置文件位置</strong>
          <div class="form-desc">
            登录凭证、定时规则、并发参数与大小号绑定关系会自动保存到此文件；复制到 Docker 的
            <code>/config/config.json</code> 或导入另一台设备即可免反复登录。
          </div>
          <div style="font-size: 12px; color: var(--primary); margin-top: 4px; word-break: break-all;">
            默认路径：{{ runtime.defaultConfigPath || "/config/config.json" }}
          </div>
        </div>
        <div class="btn-group" style="flex-shrink: 0;">
          <button class="btn btn-primary" @click="handleExportConfig">导出 config.json</button>
          <button class="btn" @click="triggerImportConfig">导入 config.json</button>
        </div>
      </div>

      <div v-if="runtime.mode === 'desktop'" class="form-row">
        <div>
          <strong>额外同步备份路径（可选）</strong>
          <div class="form-desc">
            例如填写 NAS 共享目录中的 <code>\\NAS\docker\douyin\config\config.json</code>，桌面端变更后会自动同步一份过去。
          </div>
        </div>
        <input
          v-model="form.configSyncPath"
          class="input"
          style="width: 380px;"
          placeholder="留空则仅保存到本机默认配置目录"
        />
      </div>

      <input
        ref="importInputEl"
        type="file"
        accept=".json,application/json"
        style="display: none;"
        @change="handleImportFile"
      />
    </div>

    <!-- 下载目录 -->
    <div class="card">
      <h3 class="card-title">下载目录与归档规则</h3>
      <div class="form-row">
        <div>
          <strong>下载根目录</strong>
          <div class="form-desc">
            <template v-if="runtime.downloadDirLocked">
              Docker 容器内固定保存到 <code>/download</code>，请在启动容器时通过 <code>-v 宿主机NAS目录:/download</code> 挂载。
            </template>
            <template v-else>
              默认为系统“下载”文件夹下的「抖音下载」子目录；每个博主（含绑定的大小号）直接在此目录下建一个独立文件夹，不分子文件夹。
            </template>
          </div>
        </div>
        <div style="display: flex; gap: 8px; width: 420px; flex-shrink: 0;">
          <input
            v-model="form.downloadDir"
            class="input"
            style="flex: 1;"
            :disabled="runtime.downloadDirLocked"
          />
          <button v-if="!runtime.downloadDirLocked" class="btn" @click="chooseDir">选择目录</button>
        </div>
      </div>
    </div>

    <!-- 并发与防风控 -->
    <div class="card">
      <h3 class="card-title">下载速度与防风控控制（默认慢速，按需提速）</h3>

      <div class="form-row">
        <div>
          <strong>同时下载视频数量</strong>
          <div class="form-desc">
            当前正在处理的博主内部同时并行下载的作品数（默认 1 个最稳；调大可提速，仍严格按博主顺序下完一个博主再切下一个）。
          </div>
        </div>
        <div style="display: flex; align-items: center; gap: 8px;">
          <input
            v-model.number="form.concurrentDownloads"
            type="number"
            min="1"
            max="16"
            class="input"
            style="width: 110px;"
          />
          <span>个 (1~16)</span>
        </div>
      </div>

      <div class="form-row">
        <div>
          <strong>单视频下载线程数</strong>
          <div class="form-desc">
            单个大视频 HTTP Range 分块并发拉取的线程数（默认 1 线程顺序流式下载；调大如 4 或 8 可显著提升单个大视频下载速度）。
          </div>
        </div>
        <div style="display: flex; align-items: center; gap: 8px;">
          <input
            v-model.number="form.downloadThreads"
            type="number"
            min="1"
            max="32"
            class="input"
            style="width: 110px;"
          />
          <span>线程 (1~32)</span>
        </div>
      </div>

      <div class="form-row">
        <div>
          <strong>博主间随机冷却间隔（秒）</strong>
          <div class="form-desc">每完成一个有下载任务的博主后随机等待一段时间再切换下一个，降低风控概率。</div>
        </div>
        <div style="display: flex; align-items: center; gap: 8px;">
          <input
            v-model.number="form.accountDelayMinSec"
            type="number"
            min="1"
            max="120"
            class="input"
            style="width: 80px;"
          />
          <span>~</span>
          <input
            v-model.number="form.accountDelayMaxSec"
            type="number"
            min="1"
            max="300"
            class="input"
            style="width: 80px;"
          />
          <span>秒</span>
        </div>
      </div>

      <div class="form-row">
        <div>
          <strong>单个作品下载后停顿（秒）</strong>
          <div class="form-desc">每个作品完成后稍作停顿再继续下一个。</div>
        </div>
        <input
          v-model.number="form.downloadDelaySec"
          type="number"
          min="0"
          max="60"
          class="input"
          style="width: 110px;"
        />
      </div>
    </div>

    <div v-if="runtime.mode === 'desktop'" class="card">
      <h3 class="card-title">Windows 系统行为</h3>

      <div class="form-row">
        <div>
          <strong>关闭主窗口时最小化到系统托盘</strong>
          <div class="form-desc">保持后台定时自动巡检运行，右键托盘图标可完全退出。</div>
        </div>
        <input v-model="form.minimizeToTray" type="checkbox" style="width: 18px; height: 18px;" />
      </div>

      <div class="form-row">
        <div>
          <strong>Windows 开机自动启动</strong>
          <div class="form-desc">开机后自动在后台运行并按设定时间定时巡检。</div>
        </div>
        <input v-model="form.autoStart" type="checkbox" style="width: 18px; height: 18px;" />
      </div>
    </div>
  </div>
</template>
