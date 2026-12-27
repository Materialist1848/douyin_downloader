# douyin_downloader

基于 **Rust + Vue 3 + TypeScript + SQLite** 开发的抖音关注自动下载与归档工具，提供 **Windows 桌面版（Tauri 2）** 与 **Linux x86_64 Docker WebUI 版（Axum + Headless Chromium）**，两套形态共享完全一致的界面与 `config.json` 配置备份格式。

## 核心功能

- **桌面端 & Docker WebUI 双端一致体验**：同一套 Vue 3 界面，桌面端走 Tauri 原生集成（托盘常驻、开机自启），Docker 端支持 **x86_64 (`linux/amd64`) 与 ARM64 (`linux/arm64`)** 多架构 NAS，浏览器访问 `http://<宿主机IP>:18888`。
- **配置自动备份与跨端免登录同步（`config.json`）**：
  - 自动保存登录凭证（Cookie）、账号信息、定时规则、并发参数与博主大小号合并分组到 `config.json`。
  - 支持在桌面端导出 `config.json` 直接放入 Docker 的 `/config/config.json`（或在 WebUI 一键导入），免反复扫码登录。
- **灵活定时同步调度**：
  - **每天定时模式**：自定义每天 `HH:MM` 自动巡检一次。
  - **间隔 X 小时模式**：从每天填入的基准时刻 `HH:MM` 起，每隔 **`1、2、3、4、6、12、24`** 小时自动同步一次。
- **关注同步与大小号合并归档**：
  - 新关注自动入队，取关自动移出清单但完整保留本地文件与历史记录。
  - 支持将同一博主的大号、小号合并为一个归档实体共用单个文件夹（自动迁移历史文件），支持手动添加未关注小号（支持网页主页链接与手机端 `v.douyin.com` 分享短链）及单博主一键即时同步。
- **纯净文件归档与发布时间元数据写入**：
  - 默认不分子文件夹平铺存放，命名格式：`YYYY-MM-DD_标题.mp4`（仅多图加 `_01`/`_02` 编号，单个视频/单图不编号）。
  - 图集与实况动态图**仅下载静态图片**，不下载实况视频流与图集背景音乐。
  - 零外部依赖原地改写 **MP4 媒体创建时间（`mvhd`/`tkhd`/`mdhd`）**、**JPEG EXIF 拍摄时间**及 **文件创建/修改时间**为作品真实发布时间。
- **严格按博主顺序下载与可调并发提速**：
  - 严格清空当前博主（含全部绑定大小号）的待下载作品后再切下一个博主。
  - 默认 `1 视频 × 1 线程` 慢速防风控，可在设置中自由调整同时下载视频数（1~16）与单视频分块线程数（1~32）。

---

## Docker 快速部署（支持 Linux x86_64 / ARM64 NAS）

容器仅需挂载两个目录：
- **`/config`**：保存 `config.json` 配置备份、SQLite 数据库与持久化浏览器会话。
- **`/download`**：映射到 NAS 中的下载归档目录。

### 方式一：`docker run`

```bash
docker run -d \
  --name douyin-downloader \
  --restart unless-stopped \
  --shm-size=512m \
  -p 18888:18888 \
  -v /path/to/config:/config \
  -v /path/to/download:/download \
  -e TZ=Asia/Shanghai \
  ghcr.io/materialist1848/douyin_downloader:latest
```

### 方式二：`docker compose`

使用仓库内置的 `docker-compose.yml`：

```bash
docker compose up -d
```

启动后访问 `http://<NAS或宿主机IP>:18888` 即可打开 WebUI。

> **免扫码技巧**：先在 Windows 桌面端登录并整理好大小号，在「软件设置」点击「导出 config.json」，放到宿主机挂载的 `/config/config.json` 后启动容器（或在 WebUI 登录页直接点「导入 config.json 免扫码登录」），即可直接免扫码开跑。

---

## 环境变量（Docker 版）

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `PORT` | `18888` | WebUI 监听端口 |
| `CONFIG_DIR` | `/config` | 持久化配置目录（含 `config.json` 与数据库） |
| `DOWNLOAD_DIR` | `/download` | 媒体下载根目录 |
| `TZ` | `Asia/Shanghai` | 容器时区（决定定时任务与文件名日期） |

---

## 本地开发与构建

```bash
# 安装前端依赖
npm install

# 桌面端开发模式
npm run tauri dev

# 运行共享核心单元测试
cargo test -p douyin-core

# 编译 Docker 后端服务
cargo build --release -p douyin-server

# 编译 Windows 桌面端 Release
npx tauri build --no-bundle
```
