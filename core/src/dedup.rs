use crate::db::Database;
use crate::models::{DedupCleanResult, DedupGroup, DedupItem, DedupScanReport};
use anyhow::{anyhow, Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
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
    /// 用于快速判重的规范化标题（去掉开头 `YYYY-MM-DD_` 日期前缀、图集编号 `_01` 与 `(2)` 撞名后缀）
    normalized_title: String,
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
    if base.is_empty()
        || !(2..=3).contains(&idx_str.len())
        || !idx_str.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let idx: u32 = idx_str.parse().ok()?;
    if idx == 0 {
        return None;
    }
    Some((base.to_string(), idx, dup_no))
}

/// 剥离发布日期前缀 `YYYY-MM-DD_`（如 `2026-12-15_今天去吃火锅` -> `今天去吃火锅`）
fn strip_date_prefix(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    if bytes.len() > 11
        && bytes[0..4].iter().all(|b| b.is_ascii_digit())
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(|b| b.is_ascii_digit())
        && bytes[10] == b'_'
    {
        &raw[11..]
    } else {
        raw
    }
}

/// 从文件名主体提取规范化标题（忽略日期前缀、`(2)` 撞名后缀、首尾空白与大小写差异）
fn extract_normalized_title(base_stem: &str) -> String {
    let (no_dup, _) = strip_dup_suffix(base_stem);
    let without_date = strip_date_prefix(no_dup);
    without_date
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_lowercase()
}

/// 判断是否为泛化/空标题（如 `无标题`）：这类标题容易在不同作品间撞名，需结合文件总大小一致才判重复
fn is_generic_title(norm_title: &str) -> bool {
    norm_title.is_empty() || norm_title == "无标题" || norm_title == "untitled"
}

/// 收集单个博主文件夹（或下载根目录）下的全部媒体单元（视频 + 整套图集），纯读目录元数据，零文件内容读取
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

    // 1. 优先用数据库中明确记录的图集分组归组（精准还原每套多图图集）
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
            let (no_dup, dup_no) = strip_dup_suffix(stem);
            units.push(MediaUnit {
                folder_name: folder_name.to_string(),
                media_type: "video",
                label: fe.file_name.clone(),
                normalized_title: extract_normalized_title(no_dup),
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
        unit.normalized_title = extract_normalized_title(&base);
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

    let (label, norm_title) = if files.len() > 1 {
        if let Some((base, _, dup_no)) = parse_image_set_stem(first_stem) {
            let lbl = match dup_no {
                Some(n) => format!("{}({})（共 {} 张）", base, n, files.len()),
                None => format!("{}（共 {} 张）", base, files.len()),
            };
            (lbl, extract_normalized_title(&base))
        } else {
            (
                format!("{} 等（共 {} 张）", first.file_name, files.len()),
                extract_normalized_title(first_stem),
            )
        }
    } else {
        (first.file_name.clone(), extract_normalized_title(first_stem))
    };

    MediaUnit {
        folder_name: folder_name.to_string(),
        media_type: "image_set",
        label,
        normalized_title: norm_title,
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

/// 在单个博主文件夹内执行基于标题与元数据的极速去重检测（零文件内容读取）：
/// - 普通非空标题：按 `(类型, 文件张数, 规范化标题)` 直接分组判重（轻松命中大小号同发、下载两次 `(2)` 等）
/// - 「无标题」/空标题：额外要求文件总大小完全一致，避免误删不同内容的无标题作品
fn detect_duplicates_in_folder(
    units: Vec<MediaUnit>,
    next_group_seq: &mut usize,
    cancel_flag: &AtomicBool,
) -> Vec<DedupGroup> {
    let mut groups = Vec::new();
    let mut buckets: HashMap<(String, usize, String, Option<u64>), Vec<MediaUnit>> = HashMap::new();

    for unit in units {
        if cancel_flag.load(Ordering::SeqCst) {
            return groups;
        }
        let total_size: u64 = unit.files.iter().map(|f| f.size).sum();
        let size_guard = if is_generic_title(&unit.normalized_title) {
            Some(total_size)
        } else {
            None
        };
        let key = (
            unit.media_type.to_string(),
            unit.files.len(),
            unit.normalized_title.clone(),
            size_guard,
        );
        buckets.entry(key).or_default().push(unit);
    }

    for (_, mut dup_list) in buckets {
        if cancel_flag.load(Ordering::SeqCst) {
            return groups;
        }
        if dup_list.len() < 2 {
            continue;
        }
        groups.push(build_dedup_group(&mut dup_list, next_group_seq));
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

/// 扫描整个下载目录，返回所有重复的视频与整套图集报告（纯只读，不删除任何文件）
pub fn scan_duplicates(download_root: &Path, db: &Database) -> Result<DedupScanReport> {
    let never_cancel = AtomicBool::new(false);
    scan_duplicates_with_progress(download_root, db, &never_cancel, |_| {})
}

/// 带实时目录级进度回调与取消支持的极速标题重复检测（供桌面端与 Docker 端驱动统一进度条）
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
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    result
                        .errors
                        .push(format!("检测到符号链接，已拒绝删除: {}", norm));
                    continue;
                }
            }
            Err(_) => {
                deleted_rel_set.insert(norm);
                continue;
            }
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
    use crate::models::{BridgeFollowingItem, BridgePostItem, MediaType, WorkStatus};

    #[test]
    fn test_fast_title_based_dedup_for_videos_sets_and_untitled() {
        let temp = std::env::temp_dir().join(format!("dy_dedup_fast_{}", uuid::Uuid::new_v4()));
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
        let cid = db.list_active_creators().unwrap()[0].creator.id;

        // 1. 大号小号发了同标题视频（不同日期）+ 下载器重复下了 (2) 副本 + 一个不同标题的视频
        let v1 = creator_dir.join("2026-01-01_今天去吃火锅.mp4");
        let v2 = creator_dir.join("2026-01-05_今天去吃火锅.mp4");
        let v3 = creator_dir.join("2026-01-01_今天去吃火锅(2).mp4");
        let v_unique = creator_dir.join("2026-01-02_另一条视频.mp4");
        fs::write(&v1, b"video_bytes_1").unwrap();
        fs::write(&v2, b"video_bytes_2_diff_enc").unwrap();
        fs::write(&v3, b"video_bytes_1").unwrap();
        fs::write(&v_unique, b"other_video").unwrap();

        // 2. 两套同标题 3 图图集（不同日期）+ 一套同标题但不同张数（2 张）的图集（不误判）
        let s1_1 = creator_dir.join("2026-02-01_海边风景_01.jpg");
        let s1_2 = creator_dir.join("2026-02-01_海边风景_02.jpg");
        let s1_3 = creator_dir.join("2026-02-01_海边风景_03.jpg");
        let s2_1 = creator_dir.join("2026-02-04_海边风景_01.jpg");
        let s2_2 = creator_dir.join("2026-02-04_海边风景_02.jpg");
        let s2_3 = creator_dir.join("2026-02-04_海边风景_03.jpg");
        let s3_1 = creator_dir.join("2026-02-05_海边风景_01.jpg");
        let s3_2 = creator_dir.join("2026-02-05_海边风景_02.jpg");
        for p in [&s1_1, &s1_2, &s1_3, &s2_1, &s2_2, &s2_3, &s3_1, &s3_2] {
            fs::write(p, b"img_data").unwrap();
        }

        // 3. 无标题作品：不同大小的不应误删；同大小的应精准检出
        let u1 = creator_dir.join("2026-03-01_无标题.mp4");
        let u2 = creator_dir.join("2026-03-02_无标题.mp4");
        let u3 = creator_dir.join("2026-03-01_无标题(2).mp4");
        fs::write(&u1, b"1234567890").unwrap(); // 10B
        fs::write(&u2, b"123456789012345").unwrap(); // 15B（不同视频）
        fs::write(&u3, b"abcdefghij").unwrap(); // 10B（同大小副本）

        db.upsert_discovered_posts(
            "sec_1",
            cid,
            &[BridgePostItem {
                aweme_id: "aweme_repost".into(),
                title: "今天去吃火锅".into(),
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
            Some(&["测试博主/2026-01-05_今天去吃火锅.mp4".into()]),
            None,
        )
        .unwrap();

        let report = scan_duplicates(&dl_root, &db).unwrap();
        assert_eq!(report.duplicate_groups.len(), 3); // 吃火锅视频 + 海边风景3图 + 无标题10B

        // 清理全部重复项
        let to_delete: Vec<String> = report
            .duplicate_groups
            .iter()
            .flat_map(|g| g.duplicates.iter())
            .flat_map(|d| d.rel_paths.iter().cloned())
            .collect();
        let clean = execute_dedup_clean(&dl_root, &db, &to_delete).unwrap();
        assert_eq!(clean.deleted_files, 6); // 2个吃火锅视频 + 3张海边风景 + 1个无标题(2)
        assert_eq!(clean.updated_db_works, 1);

        // 验证保留项均完好
        assert!(v1.exists() && v_unique.exists() && !v2.exists() && !v3.exists());
        assert!(s1_1.exists() && s1_2.exists() && s1_3.exists());
        assert!(!s2_1.exists() && !s2_2.exists() && !s2_3.exists());
        assert!(s3_1.exists() && s3_2.exists());
        assert!(u1.exists() && u2.exists() && !u3.exists());

        // 二次扫描应为 0 重复
        let report2 = scan_duplicates(&dl_root, &db).unwrap();
        assert!(report2.duplicate_groups.is_empty());

        // 数据库保持 completed，不会下次重下
        let (done, pending, total) = db.get_creator_work_counts(cid).unwrap();
        assert_eq!((done, pending, total), (1, 0, 1));

        let _ = fs::remove_dir_all(&temp);
    }
}
