# douyin_downloader

基于 **Rust + Vue 3 + TypeScript + SQLite** 开发的抖音关注自动下载与归档工具，提供 **Windows 桌面版（Tauri 2）** 与 **Docker WebUI 版（Linux amd64 / arm64）**，两套形态共享一致的界面与 `config.json` 配置备份格式。

## 核心功能

- **桌面端 & Docker WebUI 双端一致**：同一套 Vue 3 界面，桌面端支持系统托盘与开机自启；Docker 版支持 `linux/amd64` 与 `linux/arm64`，默认端口 `18888`，适配桌面与手机竖屏浏览，内置实时互动画面支持网页扫码与手动拖动滑块过安全验证。
- **配置自动备份与跨端同步（`config.json`）**：自动保存登录凭证、定时规则、并发设置与大小号分组，支持桌面端导出并导入到 Docker 免反复扫码登录。
- **灵活定时同步**：支持每天固定时间 `HH:MM` 自动同步，或从指定时间起每隔 `1 / 2 / 3 / 4 / 6 / 12 / 24` 小时自动巡检。
- **关注同步与大小号合并归档**：新关注自动入队，取关移出清单并保留已下载文件；支持合并同一博主的大小号共用目录，支持手动添加未关注账号（主页链接或分享短链）及单博主即时同步。
- **纯净文件归档与发布时间元数据**：默认平铺存放，命名格式为 `YYYY-MM-DD_标题.mp4`（多图自动编号，图集与实况动态图仅存静态图片，不下载背景音乐），并自动将 MP4 媒体时间、JPEG EXIF 拍摄时间及文件时间戳写为作品发布时间。
- **手动重复检测与一键清理**：支持按同标题与图集张数秒级扫描重复的视频与整套图集（无标题作品自动核对文件大小），与同步/下载共享统一进度条，预览确认后每组仅保留一份/一套且不会下次重下。
- **每博主独立已下载记录表（`已下载记录.csv`）**：在每个博主文件夹内自动维护可用 Excel 打开的 `已下载记录.csv`；下载前自动核对记录表与本地文件名，即使后续对视频进行修改、剪辑、转码或重命名，只要保留原标题即视为同一视频跳过下载，且跨设备搬家目录即可继承记录。

---

## Windows 桌面版下载

前往本仓库右侧 **[Releases](https://github.com/Materialist1848/douyin_downloader/releases)** 页面下载最新版本：

- **安装版（推荐）**：`douyin_downloader_*_x64-setup.exe`（双击按向导安装，支持开机自启与卸载）
- **便携版（免安装）**：`douyin_downloader_*_x64-portable.exe`（单文件直接双击运行）

> 需要 Windows 10 / 11（64 位），系统自带或安装 Microsoft Edge WebView2 运行时即可使用。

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
