use crate::db::Database;
use crate::models::{DedupCleanResult, DedupGroup, DedupItem, DedupScanReport};
use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// 重复检测实时进度（用于驱动主界面统一进度条）
#[derive(Debug, Clone)]
pub struct DedupProgress {
    pub folder_index: usize,
    pub total_folders: usize,
    pub folder_name: String,
    pub folder_units: usize,
    pub scanned_units_total: usize,
    pub found_groups_so_far: usize,
    pub percent: f64,
}

/// 内部作品单元表示（1 个视频或 1 套图集）
#[derive(Debug, Clone)]
struct MediaUnit {
    folder_name: String,
    media_type: &'static str, // "video" | "image_set"
    label: String,
    files: Vec<FileEntry>,
    has_dup_suffix: bool,
    sort_key: String,
}

#[derive(Debug, Clone)]
struct FileEntry {
    abs_path: PathBuf,
    rel_path: String,
    file_name: String,
    size: u64,
}

fn is_video_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "mov" | "m4v" | "mkv" | "webm")
}

fn is_image_ext(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "png" | "webp" | "gif" | "heic")
}

fn is_ignored_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".tmp")
        || lower.ends_with(".part")
        || lower == ".ds_store"
        || lower == "thumbs.db"
        || lower == "desktop.ini"
}

fn norm_rel_path(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// 剥离末尾 `(2)` / `(3)` 撞名副本后缀，返回 `(无副本号主体, Some(副本号) | None)`
fn strip_dup_suffix(stem: &str) -> (&str, Option<u32>) {
    if let Some(without_close) = stem.strip_suffix(')') {
        if let Some(open_idx) = without_close.rfind('(') {
            let num_str = &without_close[open_idx + 1..];
            if !num_str.is_empty() && num_str.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(n) = num_str.parse::<u32>() {
                    if n >= 2 {
                        return (&stem[..open_idx], Some(n));
                    }
                }
            }
        }
    }
    (stem, None)
}

/// 解析多图图集编号后缀，例如 `2026-12-15_标题_01` -> Some(("2026-12-15_标题", 1, None))
/// 支持撞名副本：`2026-12-15_标题_01(2)` -> Some(("2026-12-15_标题", 1, Some(2)))
fn parse_image_set_stem(stem: &str) -> Option<(String, u32, Option<u32>)> {
    let (core, dup_no) = strip_dup_suffix(stem);
    let (base, idx_str) = core.rsplit_once('_')?;
    if base.is_empty() || !(2..=3).contains(&idx_str.len()) || !idx_str.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let idx: u32 = idx_str.parse().ok()?;
    if idx == 0 {
        return None;
    }
    Some((base.to_string(), idx, dup_no))
}

/// 计算 MP4/MOV/M4V 的核心 `mdat` 媒体数据总长度（不读内容，毫秒级用于预分桶）
fn mp4_mdat_total_len(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut pos = 0u64;
    let mut total_mdat = 0u64;
    let mut found = false;

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 16];
        file.read_exact(&mut hdr[..8]).ok()?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, hdr_len) = if size32 == 1 {
            if pos + 16 > file_len {
                break;
            }
            file.read_exact(&mut hdr[8..16]).ok()?;
            let s64 = u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            (s64, 16u64)
        } else if size32 == 0 {
            (file_len - pos, 8u64)
        } else {
            (size32, 8u64)
        };
        if box_size < hdr_len || pos + box_size > file_len {
            break;
        }
        if &box_type == b"mdat" {
            total_mdat += box_size - hdr_len;
            found = true;
        }
        pos += box_size;
    }

    if found && total_mdat > 0 {
        Some(total_mdat)
    } else {
        None
    }
}

/// 计算视频文件的规范内容指纹：
/// - MP4/MOV/M4V 优先对全部 `mdat` 媒体流字节算 SHA-256（忽略 `moov` 中因不同发布日期导致的创建时间字节差异）
/// - 其他格式或无 `mdat` 文件退回整文件流式 SHA-256
fn hash_video_canonical(path: &Path) -> Result<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if matches!(ext.as_str(), "mp4" | "mov" | "m4v") {
        if let Ok(Some(digest)) = hash_mp4_mdat_boxes(path) {
            return Ok(format!("mp4_mdat:{}", digest));
        }
    }
    let full = hash_full_file(path)?;
    Ok(format!("file:{}", full))
}

fn hash_mp4_mdat_boxes(path: &Path) -> Result<Option<String>> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut pos = 0u64;
    let mut hasher = Sha256::new();
    let mut hashed_bytes = 0u64;
    let mut buf = vec![0u8; 256 * 1024];

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        let mut hdr = [0u8; 16];
        file.read_exact(&mut hdr[..8])?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, hdr_len) = if size32 == 1 {
            if pos + 16 > file_len {
                break;
            }
            file.read_exact(&mut hdr[8..16])?;
            let s64 = u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            (s64, 16u64)
        } else if size32 == 0 {
            (file_len - pos, 8u64)
        } else {
            (size32, 8u64)
        };

        if box_size < hdr_len || pos + box_size > file_len {
            break;
        }

        if &box_type == b"mdat" {
            let mut remaining = box_size - hdr_len;
            file.seek(SeekFrom::Start(pos + hdr_len))?;
            while remaining > 0 {
                let to_read = remaining.min(buf.len() as u64) as usize;
                let n = file.read(&mut buf[..to_read])?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                hashed_bytes += n as u64;
                remaining -= n as u64;
            }
        }
        pos += box_size;
    }

    if hashed_bytes == 0 {
        return Ok(None);
    }
    Ok(Some(hex_encode(&hasher.finalize())))
}

/// 计算图片文件的规范内容指纹：
/// - JPEG 剥离 `APP1 (0xFFE1)` EXIF 段与 `COM (0xFFFE)` 注释段后对剩余压缩图像数据算 SHA-256
///   （因此不同发布日期改写过 EXIF 时间的同一张图片仍能 100% 精准判重）
/// - PNG / WEBP / GIF 等直接算整文件 SHA-256
fn hash_image_canonical(path: &Path) -> Result<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if matches!(ext.as_str(), "jpg" | "jpeg") {
        let data = fs::read(path).with_context(|| format!("读取图片失败: {}", path.display()))?;
        if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 {
            if let Some(digest) = hash_jpeg_without_exif(&data) {
                return Ok(format!("jpg_core:{}", digest));
            }
        }
    }
    let full = hash_full_file(path)?;
    Ok(format!("file:{}", full))
}

fn hash_jpeg_without_exif(data: &[u8]) -> Option<String> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(&data[..2]);
    let mut pos = 2usize;

    while pos + 2 <= data.len() {
        // 跳过填充 0xFF
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            break;
        }
        let marker = data[pos];
        pos += 1;

        // SOS (0xDA) 之后直到文件结束全部是熵编码图像数据流
        if marker == 0xDA {
            hasher.update([0xFF, marker]);
            hasher.update(&data[pos..]);
            return Some(hex_encode(&hasher.finalize()));
        }
        // EOI (0xD9)
        if marker == 0xD9 {
            hasher.update([0xFF, marker]);
            return Some(hex_encode(&hasher.finalize()));
        }
        // 无长度字段的独立标记（RST0..7, TEM）
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            hasher.update([0xFF, marker]);
            continue;
        }

        if pos + 2 > data.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > data.len() {
            return None;
        }

        // 跳过 APP1 (Exif/XMP 元数据段) 和 COM (注释段)
        if marker != 0xE1 && marker != 0xFE {
            hasher.update([0xFF, marker]);
            hasher.update(&data[pos..pos + seg_len]);
        }
        pos += seg_len;
    }

    Some(hex_encode(&hasher.finalize()))
}

fn hash_full_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("打开文件失败: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

/// 收集单个博主文件夹（或下载根目录）下的全部媒体单元（视频 + 整套图集）
fn collect_folder_units(
    download_root: &Path,
    folder_dir: &Path,
    folder_name: &str,
    db_image_groups: &[Vec<String>],
) -> Vec<MediaUnit> {
    let Ok(entries) = fs::read_dir(folder_dir) else {
        return Vec::new();
    };

    let mut all_files: HashMap<String, FileEntry> = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_string();
        if is_ignored_file(&file_name) {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !is_video_ext(&ext) && !is_image_ext(&ext) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() == 0 {
            continue;
        }
        let Some(rel_path) = norm_rel_path(download_root, &path) else {
            continue;
        };
        all_files.insert(
            rel_path.clone(),
            FileEntry {
                abs_path: path,
                rel_path,
                file_name,
                size: meta.len(),
            },
        );
    }

    let mut claimed: HashSet<String> = HashSet::new();
    let mut units: Vec<MediaUnit> = Vec::new();

    // 1. 优先用数据库中明确记录的图集分组归组（100% 还原每套多图图集）
    for group_rels in db_image_groups {
        let mut members: Vec<FileEntry> = Vec::new();
        for rel in group_rels {
            if !claimed.contains(rel) {
                if let Some(fe) = all_files.get(rel) {
                    let ext = fe
                        .abs_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if is_image_ext(&ext) {
                        members.push(fe.clone());
                    }
                }
            }
        }
        if members.is_empty() {
            continue;
        }
        members.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        for m in &members {
            claimed.insert(m.rel_path.clone());
        }
        units.push(build_image_unit(folder_name, members));
    }

    // 2. 处理剩余文件：视频各自独立；图片按 `_01/_02` 与 `(2)` 命名模式归并为一套图集
    let mut image_buckets: BTreeMap<(String, Option<u32>), Vec<(u32, FileEntry)>> = BTreeMap::new();
    let mut single_images: Vec<FileEntry> = Vec::new();

    let mut remaining: Vec<FileEntry> = all_files
        .into_iter()
        .filter(|(rel, _)| !claimed.contains(rel))
        .map(|(_, fe)| fe)
        .collect();
    remaining.sort_by(|a, b| a.file_name.cmp(&b.file_name));

    for fe in remaining {
        let ext = fe
            .abs_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let stem = fe
            .abs_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&fe.file_name);

        if is_video_ext(&ext) {
            let (_, dup_no) = strip_dup_suffix(stem);
            units.push(MediaUnit {
                folder_name: folder_name.to_string(),
                media_type: "video",
                label: fe.file_name.clone(),
                sort_key: fe.file_name.clone(),
                has_dup_suffix: dup_no.is_some(),
                files: vec![fe],
            });
        } else if is_image_ext(&ext) {
            if let Some((base, idx, dup_no)) = parse_image_set_stem(stem) {
                image_buckets.entry((base, dup_no)).or_default().push((idx, fe));
            } else {
                single_images.push(fe);
            }
        }
    }

    for ((base, dup_no), mut indexed_files) in image_buckets {
        indexed_files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.file_name.cmp(&b.1.file_name)));
        let files: Vec<FileEntry> = indexed_files.into_iter().map(|(_, fe)| fe).collect();
        let mut unit = build_image_unit(folder_name, files);
        if unit.files.len() > 1 {
            unit.label = match dup_no {
                Some(n) => format!("{}({})（共 {} 张）", base, n, unit.files.len()),
                None => format!("{}（共 {} 张）", base, unit.files.len()),
            };
        }
        unit.has_dup_suffix = dup_no.is_some() || unit.has_dup_suffix;
        units.push(unit);
    }

    for fe in single_images {
        units.push(build_image_unit(folder_name, vec![fe]));
    }

    units
}

fn build_image_unit(folder_name: &str, files: Vec<FileEntry>) -> MediaUnit {
    let first = &files[0];
    let first_stem = first
        .abs_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&first.file_name);
    let has_dup = files.iter().any(|f| {
        let st = f
            .abs_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&f.file_name);
        strip_dup_suffix(st).1.is_some()
    });
    let label = if files.len() > 1 {
        if let Some((base, _, dup_no)) = parse_image_set_stem(first_stem) {
            match dup_no {
                Some(n) => format!("{}({})（共 {} 张）", base, n, files.len()),
                None => format!("{}（共 {} 张）", base, files.len()),
            }
        } else {
            format!("{} 等（共 {} 张）", first.file_name, files.len())
        }
    } else {
        first.file_name.clone()
    };

    MediaUnit {
        folder_name: folder_name.to_string(),
        media_type: "image_set",
        label,
        sort_key: first.file_name.clone(),
        has_dup_suffix: has_dup,
        files,
    }
}

fn unit_to_item(unit: &MediaUnit) -> DedupItem {
    DedupItem {
        label: unit.label.clone(),
        rel_paths: unit.files.iter().map(|f| f.rel_path.clone()).collect(),
        file_count: unit.files.len(),
        total_bytes: unit.files.iter().map(|f| f.size).sum(),
        has_dup_suffix: unit.has_dup_suffix,
    }
}

/// 在单个博主文件夹内执行精确重复检测（视频按 mdat/整文件哈希；图集按整套张数+每张图规范哈希多重集）
fn detect_duplicates_in_folder(
    units: Vec<MediaUnit>,
    next_group_seq: &mut usize,
    cancel_flag: &AtomicBool,
) -> Vec<DedupGroup> {
    let mut groups = Vec::new();

    // 1. 视频去重：先按核心媒体长度分桶，仅对同长度桶 (>=2) 计算 SHA-256，极速且零漏检
    let mut video_len_buckets: HashMap<u64, Vec<MediaUnit>> = HashMap::new();
    let mut image_count_buckets: HashMap<usize, Vec<MediaUnit>> = HashMap::new();

    for unit in units {
        if cancel_flag.load(Ordering::SeqCst) {
            return groups;
        }
        if unit.media_type == "video" {
            let fe = &unit.files[0];
            let ext = fe
                .abs_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let key_len = if matches!(ext.as_str(), "mp4" | "mov" | "m4v") {
                mp4_mdat_total_len(&fe.abs_path).unwrap_or(fe.size)
            } else {
                fe.size
            };
            video_len_buckets.entry(key_len).or_default().push(unit);
        } else {
            image_count_buckets
                .entry(unit.files.len())
                .or_default()
                .push(unit);
        }
    }

    for (_, bucket) in video_len_buckets {
        if cancel_flag.load(Ordering::SeqCst) {
            return groups;
        }
        if bucket.len() < 2 {
            continue;
        }
        let mut by_hash: HashMap<String, Vec<MediaUnit>> = HashMap::new();
        for u in bucket {
            if cancel_flag.load(Ordering::SeqCst) {
                return groups;
            }
            if let Ok(h) = hash_video_canonical(&u.files[0].abs_path) {
                by_hash.entry(h).or_default().push(u);
            }
        }
        for (_, mut dup_list) in by_hash {
            if dup_list.len() < 2 {
                continue;
            }
            groups.push(build_dedup_group(&mut dup_list, next_group_seq));
        }
    }

    // 2. 图集（单图 & 多图整套）去重：仅对张数完全相同的桶 (>=2) 计算每张图规范哈希并组成整套指纹
    for (img_cnt, bucket) in image_count_buckets {
        if cancel_flag.load(Ordering::SeqCst) {
            return groups;
        }
        if bucket.len() < 2 || img_cnt == 0 {
            continue;
        }
        let mut by_set_hash: HashMap<String, Vec<MediaUnit>> = HashMap::new();
        for u in bucket {
            if cancel_flag.load(Ordering::SeqCst) {
                return groups;
            }
            let mut per_img_hashes = Vec::with_capacity(u.files.len());
            let mut ok = true;
            for f in &u.files {
                if cancel_flag.load(Ordering::SeqCst) {
                    return groups;
                }
                match hash_image_canonical(&f.abs_path) {
                    Ok(h) => per_img_hashes.push(h),
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            // 对整套图集内各图哈希排序后求总指纹：两套图片张数与每张内容 100% 一致即判定完全重复
            per_img_hashes.sort();
            let mut set_hasher = Sha256::new();
            set_hasher.update(format!("imageset:{}:", img_cnt).as_bytes());
            for h in &per_img_hashes {
                set_hasher.update(h.as_bytes());
                set_hasher.update(b"|");
            }
            let set_key = hex_encode(&set_hasher.finalize());
            by_set_hash.entry(set_key).or_default().push(u);
        }
        for (_, mut dup_list) in by_set_hash {
            if dup_list.len() < 2 {
                continue;
            }
            groups.push(build_dedup_group(&mut dup_list, next_group_seq));
        }
    }

    groups
}

/// 排序并选出最优保留项：无 `(2)` 撞名后缀优先 -> 日期/文件名更早优先 -> 文件名更短优先
fn build_dedup_group(dup_list: &mut Vec<MediaUnit>, next_group_seq: &mut usize) -> DedupGroup {
    dup_list.sort_by(|a, b| {
        a.has_dup_suffix
            .cmp(&b.has_dup_suffix)
            .then_with(|| a.sort_key.cmp(&b.sort_key))
            .then_with(|| a.label.len().cmp(&b.label.len()))
    });

    let keep_unit = dup_list.remove(0);
    let keep = unit_to_item(&keep_unit);
    let duplicates: Vec<DedupItem> = dup_list.iter().map(unit_to_item).collect();
    let reclaimable_bytes: u64 = duplicates.iter().map(|d| d.total_bytes).sum();

    *next_group_seq += 1;
    DedupGroup {
        group_id: format!("dup-{}", *next_group_seq),
        folder_name: keep_unit.folder_name,
        media_type: keep_unit.media_type.to_string(),
        keep,
        duplicates,
        reclaimable_bytes,
    }
}

/// 扫描整个下载目录，返回所有完全重复的视频与整套图集报告（纯只读，不删除任何文件）
pub fn scan_duplicates(download_root: &Path, db: &Database) -> Result<DedupScanReport> {
    let never_cancel = AtomicBool::new(false);
    scan_duplicates_with_progress(download_root, db, &never_cancel, |_| {})
}

/// 带实时目录级进度回调与取消支持的重复检测扫描（供桌面端与 Docker 端驱动统一进度条）
pub fn scan_duplicates_with_progress<F>(
    download_root: &Path,
    db: &Database,
    cancel_flag: &AtomicBool,
    mut on_progress: F,
) -> Result<DedupScanReport>
where
    F: FnMut(DedupProgress),
{
    if !download_root.exists() {
        return Ok(DedupScanReport::default());
    }

    // 预加载数据库中已完成图集的分组，按首级文件夹名索引
    let mut db_groups_by_folder: HashMap<String, Vec<Vec<String>>> = HashMap::new();
    if let Ok(work_groups) = db.list_completed_work_file_groups() {
        for (_, media_type, files) in work_groups {
            if media_type != "image_set" || files.is_empty() {
                continue;
            }
            let norm_files: Vec<String> = files
                .into_iter()
                .map(|f| f.replace('\\', "/"))
                .collect();
            let folder_key = norm_files[0]
                .split_once('/')
                .map(|(dir, _)| dir.to_string())
                .unwrap_or_default();
            db_groups_by_folder
                .entry(folder_key)
                .or_default()
                .push(norm_files);
        }
    }

    let mut folders_to_scan: Vec<(PathBuf, String)> = Vec::new();
    // 支持根目录直接存在文件的情况
    folders_to_scan.push((download_root.to_path_buf(), "下载根目录".to_string()));

    let mut subdirs: Vec<(PathBuf, String)> = fs::read_dir(download_root)
        .with_context(|| format!("读取下载目录失败: {}", download_root.display()))?
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') {
                    return Some((p, name));
                }
            }
            None
        })
        .collect();
    subdirs.sort_by(|a, b| a.1.cmp(&b.1));
    folders_to_scan.extend(subdirs);

    let total_folders = folders_to_scan.len().max(1);
    let mut report = DedupScanReport::default();
    let mut seq = 0usize;

    for (idx, (dir_path, folder_name)) in folders_to_scan.into_iter().enumerate() {
        if cancel_flag.load(Ordering::SeqCst) {
            break;
        }
        let lookup_key = if dir_path == download_root {
            String::new()
        } else {
            folder_name.clone()
        };
        let db_groups = db_groups_by_folder
            .get(&lookup_key)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        let units = collect_folder_units(download_root, &dir_path, &folder_name, db_groups);
        let folder_units = units.len();

        // 进入目录时即上报进度，让进度条与当前检测博主名实时刷新
        let start_pct = ((idx as f64) / (total_folders as f64) * 100.0).min(99.0);
        on_progress(DedupProgress {
            folder_index: idx + 1,
            total_folders,
            folder_name: folder_name.clone(),
            folder_units,
            scanned_units_total: report.scanned_units,
            found_groups_so_far: report.duplicate_groups.len(),
            percent: start_pct,
        });

        if units.is_empty() {
            continue;
        }
        report.scanned_folders += 1;
        report.scanned_units += folder_units;

        let found = detect_duplicates_in_folder(units, &mut seq, cancel_flag);
        report.duplicate_groups.extend(found);

        let done_pct = (((idx + 1) as f64) / (total_folders as f64) * 100.0).min(100.0);
        on_progress(DedupProgress {
            folder_index: idx + 1,
            total_folders,
            folder_name,
            folder_units,
            scanned_units_total: report.scanned_units,
            found_groups_so_far: report.duplicate_groups.len(),
            percent: done_pct,
        });
    }

    report.duplicate_groups.sort_by(|a, b| {
        a.folder_name
            .cmp(&b.folder_name)
            .then_with(|| b.reclaimable_bytes.cmp(&a.reclaimable_bytes))
    });

    for g in &report.duplicate_groups {
        report.total_duplicate_units += g.duplicates.len();
        report.total_duplicate_files += g.duplicates.iter().map(|d| d.file_count).sum::<usize>();
        report.total_reclaimable_bytes += g.reclaimable_bytes;
    }

    Ok(report)
}

/// 安全执行重复文件清理：严格校验路径在 `download_root` 内部，删除文件并更新数据库已存文件记录（保持 completed 不重下）
pub fn execute_dedup_clean(
    download_root: &Path,
    db: &Database,
    rel_paths: &[String],
) -> Result<DedupCleanResult> {
    let canon_root = fs::canonicalize(download_root)
        .with_context(|| format!("下载目录不存在或不可访问: {}", download_root.display()))?;

    let mut result = DedupCleanResult::default();
    let mut deleted_rel_set: HashSet<String> = HashSet::new();

    for raw in rel_paths {
        let norm = raw.replace('\\', "/").trim_start_matches('/').to_string();
        if norm.is_empty() {
            continue;
        }
        let rel = Path::new(&norm);
        // 严禁路径穿越
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            result.errors.push(format!("非法文件路径，已拒绝删除: {}", raw));
            continue;
        }

        let target = download_root.join(rel);
        if !target.exists() {
            deleted_rel_set.insert(norm);
            continue;
        }

        let canon_target = match fs::canonicalize(&target) {
            Ok(p) => p,
            Err(e) => {
                result.errors.push(format!("定位文件失败 {}: {}", norm, e));
                continue;
            }
        };

        if !canon_target.starts_with(&canon_root) || !canon_target.is_file() {
            result
                .errors
                .push(format!("文件超出下载目录范围，已拒绝删除: {}", norm));
            continue;
        }

        let size = fs::metadata(&canon_target).map(|m| m.len()).unwrap_or(0);
        match fs::remove_file(&canon_target) {
            Ok(()) => {
                result.deleted_files += 1;
                result.reclaimed_bytes += size;
                deleted_rel_set.insert(norm);
            }
            Err(e) => {
                result.errors.push(format!("删除失败 {}: {}", norm, e));
            }
        }
    }

    if !deleted_rel_set.is_empty() {
        result.updated_db_works = db
            .prune_deleted_saved_files(&deleted_rel_set)
            .map_err(|e| anyhow!("更新数据库记录失败: {}", e))?;
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_time::apply_publish_time;
    use crate::models::{BridgeFollowingItem, BridgePostItem, MediaType, WorkStatus};

    /// 构造一个带标准 `moov/mvhd` + `mdat` 结构的最小合法 MP4 字节流
    fn build_fake_mp4(mdat_payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        // ftyp box (16 bytes)
        out.extend_from_slice(&16u32.to_be_bytes());
        out.extend_from_slice(b"ftypisom");
        out.extend_from_slice(&0u32.to_be_bytes());

        // mvhd box (version 0, 20 bytes)
        let mut mvhd = Vec::new();
        mvhd.extend_from_slice(&20u32.to_be_bytes());
        mvhd.extend_from_slice(b"mvhd");
        mvhd.extend_from_slice(&[0u8; 12]);

        // moov box
        let moov_size = (8 + mvhd.len()) as u32;
        out.extend_from_slice(&moov_size.to_be_bytes());
        out.extend_from_slice(b"moov");
        out.extend_from_slice(&mvhd);

        // mdat box
        let mdat_size = (8 + mdat_payload.len()) as u32;
        out.extend_from_slice(&mdat_size.to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(mdat_payload);
        out
    }

    /// 构造一个最小合法 JPEG 字节流（SOI + DQT + SOS + 压缩体 + EOI）
    fn build_fake_jpeg(scan_payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        // DQT segment
        out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x04, 0x00, 0x10]);
        // SOS segment + entropy payload
        out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00]);
        out.extend_from_slice(scan_payload);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    #[test]
    fn test_scan_and_clean_duplicate_videos_and_image_sets() {
        let temp = std::env::temp_dir().join(format!("dy_dedup_test_{}", uuid::Uuid::new_v4()));
        let dl_root = temp.join("downloads");
        let creator_dir = dl_root.join("测试博主");
        fs::create_dir_all(&creator_dir).unwrap();

        let db = Database::open(&temp.join("app.db")).unwrap();
        db.reconcile_followings(
            &[BridgeFollowingItem {
                sec_uid: "sec_1".into(),
                uid: "1".into(),
                nickname: "测试博主".into(),
                unique_id: "u1".into(),
                avatar_url: "".into(),
            }],
            true,
        )
        .unwrap();
        let creators = db.list_active_creators().unwrap();
        let cid = creators[0].creator.id;

        // 1. 两个完全相同内容的 MP4（一个在不同发布日期重发导致 mvhd 时间戳不同，还有一个 (2) 副本）
        let mp4_same = build_fake_mp4(b"SAME_VIDEO_STREAM_PAYLOAD_1234567890");
        let mp4_diff = build_fake_mp4(b"DIFFERENT_VIDEO_PAYLOAD_ABCDEFG");
        let v1 = creator_dir.join("2026-01-01_首发视频.mp4");
        let v2 = creator_dir.join("2026-01-05_重发视频.mp4");
        let v3 = creator_dir.join("2026-01-01_首发视频(2).mp4");
        let v_unique = creator_dir.join("2026-01-02_独特视频.mp4");
        fs::write(&v1, &mp4_same).unwrap();
        fs::write(&v2, &mp4_same).unwrap();
        fs::write(&v3, &mp4_same).unwrap();
        fs::write(&v_unique, &mp4_diff).unwrap();
        apply_publish_time(&v1, 1767225600).unwrap();
        apply_publish_time(&v2, 1767571200).unwrap();

        // 2. 两套完全相同的 3 图图集（其中一套改写了不同日期的 JPEG EXIF）+ 1 套不同内容的 3 图图集
        let img_a = build_fake_jpeg(b"IMG_ONE_BYTES");
        let img_b = build_fake_jpeg(b"IMG_TWO_BYTES");
        let img_c = build_fake_jpeg(b"IMG_THREE_BYTES");
        let img_other = build_fake_jpeg(b"IMG_OTHER_BYTES");

        let s1_1 = creator_dir.join("2026-02-01_风景图集_01.jpg");
        let s1_2 = creator_dir.join("2026-02-01_风景图集_02.jpg");
        let s1_3 = creator_dir.join("2026-02-01_风景图集_03.jpg");
        let s2_1 = creator_dir.join("2026-02-03_风景图集重发_01.jpg");
        let s2_2 = creator_dir.join("2026-02-03_风景图集重发_02.jpg");
        let s2_3 = creator_dir.join("2026-02-03_风景图集重发_03.jpg");
        let s3_1 = creator_dir.join("2026-02-04_另一套图集_01.jpg");
        let s3_2 = creator_dir.join("2026-02-04_另一套图集_02.jpg");
        let s3_3 = creator_dir.join("2026-02-04_另一套图集_03.jpg");

        for (p, data) in [
            (&s1_1, &img_a),
            (&s1_2, &img_b),
            (&s1_3, &img_c),
            (&s2_1, &img_a),
            (&s2_2, &img_b),
            (&s2_3, &img_c),
            (&s3_1, &img_a),
            (&s3_2, &img_b),
            (&s3_3, &img_other),
        ] {
            fs::write(p, data).unwrap();
        }
        apply_publish_time(&s1_1, 1769904000).unwrap();
        apply_publish_time(&s2_1, 1770076800).unwrap();

        // 在数据库记录重发视频，校验清理后仍保持 completed
        db.upsert_discovered_posts(
            "sec_1",
            cid,
            &[BridgePostItem {
                aweme_id: "aweme_repost".into(),
                title: "重发视频".into(),
                create_time: 1767571200,
                media_type: MediaType::Video,
                is_top: false,
                media_urls: vec!["https://example.com/v.mp4".into()],
            }],
        )
        .unwrap();
        db.update_work_status(
            "aweme_repost",
            WorkStatus::Completed,
            Some(&["测试博主/2026-01-05_重发视频.mp4".into()]),
            None,
        )
        .unwrap();

        // 执行扫描
        let report = scan_duplicates(&dl_root, &db).unwrap();
        assert_eq!(report.duplicate_groups.len(), 2);

        let video_group = report
            .duplicate_groups
            .iter()
            .find(|g| g.media_type == "video")
            .unwrap();
        assert_eq!(video_group.keep.label, "2026-01-01_首发视频.mp4");
        assert_eq!(video_group.duplicates.len(), 2);

        let set_group = report
            .duplicate_groups
            .iter()
            .find(|g| g.media_type == "image_set")
            .unwrap();
        assert_eq!(set_group.keep.file_count, 3);
        assert_eq!(set_group.duplicates.len(), 1);
        assert_eq!(set_group.duplicates[0].file_count, 3);

        // 执行清理：删除全部检测到的重复项
        let to_delete: Vec<String> = report
            .duplicate_groups
            .iter()
            .flat_map(|g| g.duplicates.iter())
            .flat_map(|d| d.rel_paths.iter().cloned())
            .collect();
        let clean = execute_dedup_clean(&dl_root, &db, &to_delete).unwrap();
        assert_eq!(clean.deleted_files, 5); // 2 个重复视频 + 3 张重复图集
        assert_eq!(clean.updated_db_works, 1);
        assert!(clean.errors.is_empty());

        // 验证保留项均完好，重复项已删除，独特作品完好
        assert!(v1.exists());
        assert!(v_unique.exists());
        assert!(!v2.exists());
        assert!(!v3.exists());
        assert!(s1_1.exists() && s1_2.exists() && s1_3.exists());
        assert!(!s2_1.exists() && !s2_2.exists() && !s2_3.exists());
        assert!(s3_1.exists() && s3_2.exists() && s3_3.exists());

        // 二次扫描应为 0 重复
        let report2 = scan_duplicates(&dl_root, &db).unwrap();
        assert!(report2.duplicate_groups.is_empty());

        // 数据库中已去重的 aweme_repost 仍保持 completed，不会下次重下
        let (done, pending, total) = db.get_creator_work_counts(cid).unwrap();
        assert_eq!((done, pending, total), (1, 0, 1));

        let _ = fs::remove_dir_all(&temp);
    }
}
