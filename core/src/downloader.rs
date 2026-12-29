use crate::models::{MediaType, WorkRecord};
use crate::naming::{
    build_work_stem, infer_image_ext, release_reserved_path, reserve_unique_file_path,
};
use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_RANGE, COOKIE, RANGE, REFERER, USER_AGENT};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;

const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// 启用单文件多线程分块下载的最小文件体积阈值（1 MB）
const MULTITHREAD_MIN_SIZE: u64 = 1024 * 1024;

/// 单个作品下载进度回调参数
pub struct DownloadProgress {
    pub percent: f64,
    pub speed_bps: u64,
}

/// 支持单线程断点续传与多线程分块并发的媒体下载器（Clone 零开销共享连接池）
#[derive(Clone)]
pub struct MediaDownloader {
    client: reqwest::Client,
}

/// RAII 守卫：确保并发下载结束或中断时自动释放预留路径锁
struct PathReservationGuard(PathBuf);

impl Drop for PathReservationGuard {
    fn drop(&mut self) {
        release_reserved_path(&self.0);
    }
}

impl MediaDownloader {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .context("初始化 HTTP 下载客户端失败")?;
        Ok(Self { client })
    }

    /// 下载单个作品（视频为 1 个 MP4；图集/实况动态图为多张静态图片，不下载音频）
    /// - `download_threads`: 单个视频文件的并发下载线程数（1 = 默认慢速单线程 .tmp 断点续传；>1 = 多线程 Range 分块下载）
    pub async fn download_work<F>(
        &self,
        work: &WorkRecord,
        download_root: &Path,
        creator_folder: &str,
        cookie: &str,
        download_threads: usize,
        cancel_flag: Arc<AtomicBool>,
        on_progress: F,
    ) -> Result<Vec<String>>
    where
        F: FnMut(DownloadProgress) + Send + 'static,
    {
        if work.media_urls.is_empty() {
            return Err(anyhow!("作品 {} 没有可下载的媒体链接", work.aweme_id));
        }

        let target_dir = download_root.join(creator_folder);
        fs::create_dir_all(&target_dir)
            .await
            .context("创建博主下载文件夹失败")?;

        let stem = build_work_stem(work.create_time, &work.title);
        let mut saved_rel_paths = Vec::new();
        let progress_cb = Arc::new(Mutex::new(on_progress));
        let threads = download_threads.clamp(1, 32);

        match work.media_type {
            MediaType::Video => {
                let url = &work.media_urls[0];
                let final_path = reserve_unique_file_path(&target_dir, &stem, None, "mp4");
                let _guard = PathReservationGuard(final_path.clone());

                self.download_file_smart(
                    url,
                    &final_path,
                    cookie,
                    threads,
                    cancel_flag,
                    progress_cb.clone(),
                )
                .await?;

                let path_for_meta = final_path.clone();
                let ts = work.create_time;
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = crate::media_time::apply_publish_time(&path_for_meta, ts);
                })
                .await;
                let rel = final_path
                    .strip_prefix(download_root)
                    .unwrap_or(&final_path)
                    .to_string_lossy()
                    .to_string();
                saved_rel_paths.push(rel);
            }
            MediaType::ImageSet => {
                let total = work.media_urls.len();
                for (idx, url) in work.media_urls.iter().enumerate() {
                    if cancel_flag.load(Ordering::Relaxed) {
                        return Err(anyhow!("下载已取消"));
                    }
                    let ext = infer_image_ext(url, None);
                    let index_arg = if total > 1 { Some((idx, total)) } else { None };
                    let final_path = reserve_unique_file_path(&target_dir, &stem, index_arg, ext);
                    let _guard = PathReservationGuard(final_path.clone());

                    let cb_outer = progress_cb.clone();
                    let sub_cb = Arc::new(Mutex::new(move |p: DownloadProgress| {
                        let overall = ((idx as f64) + p.percent / 100.0) / (total as f64) * 100.0;
                        if let Ok(mut f) = cb_outer.lock() {
                            f(DownloadProgress {
                                percent: overall,
                                speed_bps: p.speed_bps,
                            });
                        }
                    }));

                    // 静态图片同样走 3 次自动重试，避免图集中途瞬断导致整套失败或产生重复编号
                    self.download_file_smart(
                        url,
                        &final_path,
                        cookie,
                        1,
                        cancel_flag.clone(),
                        sub_cb,
                    )
                    .await?;

                    let path_for_meta = final_path.clone();
                    let ts = work.create_time;
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = crate::media_time::apply_publish_time(&path_for_meta, ts);
                    })
                    .await;
                    let rel = final_path
                        .strip_prefix(download_root)
                        .unwrap_or(&final_path)
                        .to_string_lossy()
                        .to_string();
                    saved_rel_paths.push(rel);
                }
            }
        }

        Ok(saved_rel_paths)
    }

    /// 根据配置的线程数智能选择单线程流式下载或多线程 Range 分块并发下载（含网络抖动自动重试与自动降级）
    async fn download_file_smart<F>(
        &self,
        url: &str,
        final_path: &Path,
        cookie: &str,
        threads: usize,
        cancel_flag: Arc<AtomicBool>,
        progress_cb: Arc<Mutex<F>>,
    ) -> Result<()>
    where
        F: FnMut(DownloadProgress) + Send + 'static,
    {
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 1..=3usize {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(anyhow!("下载已取消"));
            }

            // 第 1 次尝试允许使用配置的多线程分块；若多线程分块出现异常，后续重试自动降级为单线程流式续传以保证最大兼容性
            let res = if attempt == 1 && threads > 1 {
                match self.probe_range_total_size(url, cookie).await {
                    Ok(Some(total_size)) if total_size >= MULTITHREAD_MIN_SIZE => {
                        self.download_multithreaded(
                            url,
                            final_path,
                            cookie,
                            total_size,
                            threads,
                            cancel_flag.clone(),
                            progress_cb.clone(),
                        )
                        .await
                    }
                    _ => {
                        self.download_single_stream(
                            url,
                            final_path,
                            cookie,
                            cancel_flag.clone(),
                            progress_cb.clone(),
                        )
                        .await
                    }
                }
            } else {
                self.download_single_stream(
                    url,
                    final_path,
                    cookie,
                    cancel_flag.clone(),
                    progress_cb.clone(),
                )
                .await
            };

            match res {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    if cancel_flag.load(Ordering::Relaxed) || attempt == 3 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1200 * attempt as u64)).await;
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow!("下载失败")))
    }

    /// 发送 `Range: bytes=0-0` 探测 CDN 是否支持分块拉取及文件总字节长度
    async fn probe_range_total_size(&self, url: &str, cookie: &str) -> Result<Option<u64>> {
        let mut req = self
            .client
            .get(url)
            .header(USER_AGENT, DEFAULT_UA)
            .header(REFERER, "https://www.douyin.com/")
            .header(RANGE, "bytes=0-0");
        if !cookie.trim().is_empty() {
            req = req.header(COOKIE, cookie);
        }

        let resp = req.send().await?;
        if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Ok(None);
        }

        // 解析 Content-Range: bytes 0-0/12345678
        if let Some(cr) = resp.headers().get(CONTENT_RANGE) {
            if let Ok(s) = cr.to_str() {
                if let Some(total_part) = s.split('/').nth(1) {
                    if let Ok(total) = total_part.trim().parse::<u64>() {
                        if total > 0 {
                            return Ok(Some(total));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// 多线程 HTTP Range 分块并发下载单个大视频（Windows 下使用无锁 `FileExt::seek_write` 并发写入不同偏移）
    async fn download_multithreaded<F>(
        &self,
        url: &str,
        final_path: &Path,
        cookie: &str,
        total_size: u64,
        threads: usize,
        cancel_flag: Arc<AtomicBool>,
        progress_cb: Arc<Mutex<F>>,
    ) -> Result<()>
    where
        F: FnMut(DownloadProgress) + Send + 'static,
    {
        let tmp_path = final_path.with_extension(format!(
            "{}.mt.tmp",
            final_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("mp4")
        ));

        let std_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .context("创建多线程临时文件失败")?;
        std_file
            .set_len(total_size)
            .context("预分配多线程临时文件大小失败")?;
        let shared_file = Arc::new(std_file);

        let actual_threads = threads.clamp(2, 32) as u64;
        let part_size = total_size.div_ceil(actual_threads);

        let downloaded_total = Arc::new(AtomicU64::new(0));
        let window_bytes = Arc::new(AtomicU64::new(0));
        let last_tick = Arc::new(Mutex::new(Instant::now()));
        // 局部中止标记：任一分块失败立即通知其他分块退出，避免继续浪费带宽或占用文件句柄
        let part_abort = Arc::new(AtomicBool::new(false));

        let mut tasks = Vec::with_capacity(actual_threads as usize);
        for i in 0..actual_threads {
            let start = i * part_size;
            if start >= total_size {
                break;
            }
            let end = ((i + 1) * part_size - 1).min(total_size - 1);

            let client = self.client.clone();
            let url_owned = url.to_string();
            let cookie_owned = cookie.to_string();
            let file_ref = shared_file.clone();
            let cancel_ref = cancel_flag.clone();
            let abort_ref = part_abort.clone();
            let dl_ref = downloaded_total.clone();
            let win_ref = window_bytes.clone();
            let tick_ref = last_tick.clone();
            let cb_ref = progress_cb.clone();

            tasks.push(tokio::spawn(async move {
                let run_part = async {
                    if cancel_ref.load(Ordering::Relaxed) || abort_ref.load(Ordering::Relaxed) {
                        return Err(anyhow!("下载已中止"));
                    }
                    let mut req = client
                        .get(&url_owned)
                        .header(USER_AGENT, DEFAULT_UA)
                        .header(REFERER, "https://www.douyin.com/")
                        .header(RANGE, format!("bytes={}-{}", start, end));
                    if !cookie_owned.trim().is_empty() {
                        req = req.header(COOKIE, &cookie_owned);
                    }

                    let resp = req.send().await.context("发起分块下载请求失败")?;
                    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                        return Err(anyhow!("分块请求未返回 206，状态码: {}", resp.status()));
                    }

                    let mut offset = start;
                    let expected_end = end + 1;
                    let mut stream = resp.bytes_stream();

                    while let Some(chunk_res) = stream.next().await {
                        if cancel_ref.load(Ordering::Relaxed) || abort_ref.load(Ordering::Relaxed) {
                            return Err(anyhow!("下载已中止"));
                        }
                        let chunk = chunk_res.context("读取分块数据流失败")?;
                        if chunk.is_empty() {
                            continue;
                        }

                        let n = chunk.len() as u64;
                        if offset.saturating_add(n) > expected_end {
                            return Err(anyhow!("分块数据越界（超出预期 Range 上限）"));
                        }

                        write_at_offset(&file_ref, &chunk, offset)?;
                        offset += n;

                        let cur_total = dl_ref.fetch_add(n, Ordering::Relaxed) + n;
                        win_ref.fetch_add(n, Ordering::Relaxed);

                        let should_emit = if let Ok(mut guard) = tick_ref.try_lock() {
                            let elapsed = guard.elapsed();
                            if elapsed >= Duration::from_millis(250) {
                                let bytes = win_ref.swap(0, Ordering::Relaxed);
                                let speed_bps = ((bytes as f64) / elapsed.as_secs_f64()) as u64;
                                *guard = Instant::now();
                                Some(speed_bps)
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                        if let Some(speed_bps) = should_emit {
                            let percent =
                                ((cur_total as f64) / (total_size as f64) * 100.0).min(100.0);
                            if let Ok(mut cb) = cb_ref.lock() {
                                cb(DownloadProgress { percent, speed_bps });
                            }
                        }
                    }

                    if offset != expected_end {
                        return Err(anyhow!(
                            "分块传输不完整：预期结束偏移 {}，实际 {}",
                            expected_end,
                            offset
                        ));
                    }

                    Ok::<(), anyhow::Error>(())
                }
                .await;

                if run_part.is_err() {
                    abort_ref.store(true, Ordering::Relaxed);
                }
                run_part
            }));
        }

        // 等待全部子任务结束并释放全部 Arc<File> 句柄后再判断结果与清理临时文件
        let mut first_err: Option<anyhow::Error> = None;
        for h in tasks {
            match h.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    part_abort.store(true, Ordering::Relaxed);
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(join_err) => {
                    part_abort.store(true, Ordering::Relaxed);
                    if first_err.is_none() {
                        first_err = Some(anyhow!("分块下载协程异常: {}", join_err));
                    }
                }
            }
        }
        drop(shared_file);

        if let Some(e) = first_err {
            let _ = fs::remove_file(&tmp_path).await;
            return Err(e);
        }

        let final_downloaded = downloaded_total.load(Ordering::Relaxed);
        if final_downloaded != total_size {
            let _ = fs::remove_file(&tmp_path).await;
            return Err(anyhow!(
                "多线程下载总字节不完整：预期 {}，实际 {}",
                total_size,
                final_downloaded
            ));
        }

        fs::rename(&tmp_path, final_path)
            .await
            .context("重命名多线程临时文件为正式文件失败")?;

        if let Ok(mut cb) = progress_cb.lock() {
            cb(DownloadProgress {
                percent: 100.0,
                speed_bps: 0,
            });
        }
        Ok(())
    }

    /// 单线程顺序流式下载，使用 `.tmp` 临时文件实现断点续传，完成后原子重命名
    async fn download_single_stream<F>(
        &self,
        url: &str,
        final_path: &Path,
        cookie: &str,
        cancel_flag: Arc<AtomicBool>,
        progress_cb: Arc<Mutex<F>>,
    ) -> Result<()>
    where
        F: FnMut(DownloadProgress) + Send + 'static,
    {
        let tmp_path = final_path.with_extension(format!(
            "{}.tmp",
            final_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("bin")
        ));

        let existing_len = match fs::metadata(&tmp_path).await {
            Ok(meta) => meta.len(),
            Err(_) => 0,
        };

        let mut req = self
            .client
            .get(url)
            .header(USER_AGENT, DEFAULT_UA)
            .header(REFERER, "https://www.douyin.com/");

        if !cookie.trim().is_empty() {
            req = req.header(COOKIE, cookie);
        }
        if existing_len > 0 {
            req = req.header(RANGE, format!("bytes={}-", existing_len));
        }

        let resp = req.send().await.context("发起媒体下载请求失败")?;
        let status = resp.status();

        let (resp, resumed_offset) = if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            let _ = fs::remove_file(&tmp_path).await;
            let mut retry_req = self
                .client
                .get(url)
                .header(USER_AGENT, DEFAULT_UA)
                .header(REFERER, "https://www.douyin.com/");
            if !cookie.trim().is_empty() {
                retry_req = retry_req.header(COOKIE, cookie);
            }
            let retry_resp = retry_req.send().await.context("重试媒体下载请求失败")?;
            if !retry_resp.status().is_success() {
                return Err(anyhow!("下载失败，HTTP 状态码: {}", retry_resp.status()));
            }
            (retry_resp, 0u64)
        } else if status == reqwest::StatusCode::PARTIAL_CONTENT {
            // 校验 206 响应的 Content-Range 起始偏移与本地断点一致，防止错位拼接坏文件
            let range_start = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("bytes "))
                .and_then(|s| s.split('-').next())
                .and_then(|s| s.trim().parse::<u64>().ok());
            if let Some(rs) = range_start {
                if rs != existing_len {
                    let _ = fs::remove_file(&tmp_path).await;
                    return Err(anyhow!(
                        "断点续传偏移不匹配（本地 {}，服务端返回 {}），已清理断点等待重试",
                        existing_len,
                        rs
                    ));
                }
            }
            (resp, existing_len)
        } else if status.is_success() {
            (resp, 0u64)
        } else {
            return Err(anyhow!("下载失败，HTTP 状态码: {}", status));
        };

        let total_size = resp
            .content_length()
            .map(|len| len + resumed_offset)
            .unwrap_or(0);

        let mut file = if resumed_offset > 0 {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&tmp_path)
                .await
                .context("以追加模式打开 .tmp 文件失败")?
        } else {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_path)
                .await
                .context("创建 .tmp 文件失败")?
        };

        let mut downloaded = resumed_offset;
        let mut stream = resp.bytes_stream();
        let mut window_bytes: u64 = 0;
        let mut last_tick = Instant::now();

        while let Some(chunk_res) = stream.next().await {
            if cancel_flag.load(Ordering::Relaxed) {
                file.flush().await.ok();
                return Err(anyhow!("下载已暂停或取消（已保留 .tmp 断点文件）"));
            }

            let chunk = chunk_res.context("读取媒体数据流失败")?;
            file.write_all(&chunk)
                .await
                .context("写入 .tmp 文件失败")?;
            let n = chunk.len() as u64;
            downloaded += n;
            window_bytes += n;

            let elapsed = last_tick.elapsed();
            if elapsed >= Duration::from_millis(300) {
                let speed_bps = ((window_bytes as f64) / elapsed.as_secs_f64()) as u64;
                let percent = if total_size > 0 {
                    ((downloaded as f64) / (total_size as f64) * 100.0).min(100.0)
                } else {
                    0.0
                };
                if let Ok(mut cb) = progress_cb.lock() {
                    cb(DownloadProgress { percent, speed_bps });
                }
                window_bytes = 0;
                last_tick = Instant::now();
            }
        }

        file.flush().await.context("刷新文件缓冲区失败")?;
        drop(file);

        if total_size > 0 && downloaded < total_size {
            return Err(anyhow!(
                "下载流提前截断（已收 {} / 预期 {} 字节），已保留 .tmp 断点等待重试",
                downloaded,
                total_size
            ));
        }

        fs::rename(&tmp_path, final_path)
            .await
            .context("重命名 .tmp 为正式文件失败")?;

        if let Ok(mut cb) = progress_cb.lock() {
            cb(DownloadProgress {
                percent: 100.0,
                speed_bps: 0,
            });
        }

        Ok(())
    }
}

/// 在指定字节偏移处完整写入数据块（Windows 原生无锁并发 seek_write）
#[cfg(windows)]
fn write_at_offset(file: &std::fs::File, mut buf: &[u8], mut offset: u64) -> Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let written = file
            .seek_write(buf, offset)
            .context("分块偏移写入文件失败")?;
        if written == 0 {
            return Err(anyhow!("分块写入返回 0 字节"));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(not(windows))]
fn write_at_offset(file: &std::fs::File, mut buf: &[u8], mut offset: u64) -> Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let written = file
            .write_at(buf, offset)
            .context("分块偏移写入文件失败")?;
        if written == 0 {
            return Err(anyhow!("分块写入返回 0 字节"));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}
