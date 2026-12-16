<script setup lang="ts">
import { ref, watch } from "vue";
import { open } from "@tauri-apps/plugin-dialog";
import { api } from "../api/tauri";
import type { AppSettings } from "../types";

const props = defineProps<{
  settings: AppSettings;
}>();

const emit = defineEmits<{
  (e: "toast", msg: string): void;
  (e: "saved", settings: AppSettings): void;
}>();

const form = ref<AppSettings>({ ...props.settings });
const saving = ref(false);

watch(
  () => props.settings,
  (val) => {
    form.value = { ...val };
  },
  { deep: true }
);

async function chooseDir() {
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
    emit("toast", "设置已保存并立即生效");
  } catch (e) {
    emit("toast", String(e));
  } finally {
    saving.value = false;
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

    <div class="card">
      <h3 class="card-title">下载目录与归档规则</h3>
      <div class="form-row">
        <div>
          <strong>下载根目录</strong>
          <div class="form-desc">
            默认为系统“下载”文件夹下的「抖音下载」子目录；每个博主（含绑定的大小号）直接在此目录下建一个独立文件夹，不分子文件夹。
          </div>
        </div>
        <div style="display: flex; gap: 8px; width: 420px; flex-shrink: 0;">
          <input v-model="form.downloadDir" class="input" style="flex: 1;" />
          <button class="btn" @click="chooseDir">选择目录</button>
        </div>
      </div>
    </div>

    <div class="card">
      <h3 class="card-title">下载速度与并发控制（默认慢速防风控，按需手动提速）</h3>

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
    </div>

    <div class="card">
      <h3 class="card-title">24 小时自动巡检与防风控频率</h3>

      <div class="form-row">
        <div>
          <strong>开启定时自动巡检</strong>
          <div class="form-desc">后台定时检查关注列表变动（新增自动入队，取关移出清单但保留文件）并增量下载新作品。</div>
        </div>
        <input v-model="form.autoSyncEnabled" type="checkbox" style="width: 18px; height: 18px;" />
      </div>

      <div class="form-row">
        <div>
          <strong>自动巡检间隔（小时）</strong>
          <div class="form-desc">默认每 24 小时扫描一次。</div>
        </div>
        <input
          v-model.number="form.syncIntervalHours"
          type="number"
          min="1"
          max="168"
          class="input"
          style="width: 110px;"
        />
      </div>

      <div class="form-row">
        <div>
          <strong>博主间随机冷却间隔（秒）</strong>
          <div class="form-desc">每扫描完一个博主后随机等待一段时间再切换下一个，降低风控概率。</div>
        </div>
        <div style="display: flex; align-items: center; gap: 8px;">
          <input
            v-model.number="form.accountDelayMinSec"
            type="number"
            min="2"
            max="120"
            class="input"
            style="width: 80px;"
          />
          <span>~</span>
          <input
            v-model.number="form.accountDelayMaxSec"
            type="number"
            min="2"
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
          <div class="form-desc">默认每次仅下载 1 个作品，完成后稍作停顿再继续下一个。</div>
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

    <div class="card">
      <h3 class="card-title">Windows 系统行为</h3>

      <div class="form-row">
        <div>
          <strong>关闭主窗口时最小化到系统托盘</strong>
          <div class="form-desc">保持后台 24 小时自动巡检运行，右键托盘图标可完全退出。</div>
        </div>
        <input v-model="form.minimizeToTray" type="checkbox" style="width: 18px; height: 18px;" />
      </div>

      <div class="form-row">
        <div>
          <strong>Windows 开机自动启动</strong>
          <div class="form-desc">开机后自动在后台运行并按 24 小时周期巡检。</div>
        </div>
        <input v-model="form.autoStart" type="checkbox" style="width: 18px; height: 18px;" />
      </div>
    </div>
  </div>
</template>
