use anyhow::{Context, Result};
use chrono::{Local, TimeZone};
use std::fs::{File, FileTimes, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

/// QuickTime / MP4 时间起点（1904-01-01 00:00:00 UTC）与 Unix 时间起点（1970-01-01 00:00:00 UTC）的秒数差
const MP4_EPOCH_OFFSET_SECS: i64 = 2_082_844_800;

/// 将下载完成的视频或图片文件的元数据时间（MP4 媒体创建时间 / JPEG EXIF 拍摄时间）
/// 以及操作系统文件创建时间/修改时间统一设置为作品发布时间（Unix 秒级时间戳）
pub fn apply_publish_time(path: &Path, create_time: i64) -> Result<()> {
    if create_time <= 0 {
        return Ok(());
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    match ext.as_str() {
        "mp4" | "mov" | "m4v" => {
            let _ = write_mp4_creation_time(path, create_time);
        }
        "jpg" | "jpeg" => {
            let _ = write_jpeg_exif_time(path, create_time);
        }
        _ => {}
    }

    // 同步修改操作系统文件系统的创建时间与最后修改时间
    set_filesystem_times(path, create_time)?;
    Ok(())
}

/// 修改 Windows / OS 文件系统的创建时间（CreationTime）与修改时间（LastWriteTime）
fn set_filesystem_times(path: &Path, create_time: i64) -> Result<()> {
    let sys_time = UNIX_EPOCH + Duration::from_secs(create_time as u64);
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .context("打开文件以修改时间戳失败")?;

    let times = FileTimes::new().set_modified(sys_time).set_accessed(sys_time);
    #[cfg(windows)]
    let times = {
        use std::os::windows::fs::FileTimesExt;
        times.set_created(sys_time)
    };

    file.set_times(times).context("设置文件时间戳失败")?;
    Ok(())
}

/// 原地无损修改 MP4 容器 `moov` Box 中的 `mvhd` / `tkhd` / `mdhd` 创建与修改时间
/// （Windows 资源管理器“媒体创建日期”与各大相册/ExifTool 均读取该标准字段，不改变文件大小与帧偏移）
pub fn write_mp4_creation_time(path: &Path, unix_secs: i64) -> Result<usize> {
    let mp4_secs = (unix_secs + MP4_EPOCH_OFFSET_SECS).max(0) as u64;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .context("打开 MP4 文件失败")?;
    let file_len = file.metadata()?.len();

    let mut pos = 0u64;
    let mut updated_boxes = 0usize;

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        let mut hdr = [0u8; 16];
        file.read_exact(&mut hdr[..8])?;

        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

        let (box_size, header_len) = if size32 == 1 {
            if pos + 16 > file_len {
                break;
            }
            file.read_exact(&mut hdr[8..16])?;
            let size64 = u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            (size64, 16u64)
        } else if size32 == 0 {
            (file_len - pos, 8u64)
        } else {
            (size32, 8u64)
        };

        if box_size < header_len {
            break;
        }
        let Some(box_end) = pos.checked_add(box_size) else {
            break;
        };
        if box_end > file_len {
            break;
        }

        // 只将 `moov` 元数据头读入内存（通常仅几十 KB，最大限制 64 MB 防止异常文件）
        if &box_type == b"moov" {
            let payload_len = box_size - header_len;
            if payload_len <= 64 * 1024 * 1024 {
                let mut moov_buf = vec![0u8; payload_len as usize];
                file.seek(SeekFrom::Start(pos + header_len))?;
                file.read_exact(&mut moov_buf)?;

                let count = patch_moov_buffer(&mut moov_buf, mp4_secs);
                if count > 0 {
                    file.seek(SeekFrom::Start(pos + header_len))?;
                    file.write_all(&moov_buf)?;
                    file.flush()?;
                    updated_boxes += count;
                }
            }
            break;
        }

        pos += box_size;
    }

    Ok(updated_boxes)
}

/// 递归遍历 `moov` 内部子容器（`trak` / `mdia`），原地改写 `mvhd` / `tkhd` / `mdhd` 的时间戳
fn patch_moov_buffer(buf: &mut [u8], mp4_secs: u64) -> usize {
    let mut cursor = 0usize;
    let mut patched = 0usize;

    while cursor + 8 <= buf.len() {
        let size32 = u32::from_be_bytes([
            buf[cursor],
            buf[cursor + 1],
            buf[cursor + 2],
            buf[cursor + 3],
        ]) as usize;
        let box_type = [
            buf[cursor + 4],
            buf[cursor + 5],
            buf[cursor + 6],
            buf[cursor + 7],
        ];

        let (box_size, hdr_len) = if size32 == 1 {
            if cursor + 16 > buf.len() {
                break;
            }
            let s64 = u64::from_be_bytes([
                buf[cursor + 8],
                buf[cursor + 9],
                buf[cursor + 10],
                buf[cursor + 11],
                buf[cursor + 12],
                buf[cursor + 13],
                buf[cursor + 14],
                buf[cursor + 15],
            ]) as usize;
            (s64, 16usize)
        } else if size32 == 0 {
            (buf.len() - cursor, 8usize)
        } else {
            (size32, 8usize)
        };

        if box_size < hdr_len {
            break;
        }
        let Some(box_end) = cursor.checked_add(box_size) else {
            break;
        };
        if box_end > buf.len() {
            break;
        }

        let payload = &mut buf[cursor + hdr_len..box_end];

        match &box_type {
            b"trak" | b"mdia" => {
                patched += patch_moov_buffer(payload, mp4_secs);
            }
            b"mvhd" | b"tkhd" | b"mdhd" => {
                if !payload.is_empty() {
                    let version = payload[0];
                    if version == 0 && payload.len() >= 12 {
                        let ts32 = (mp4_secs.min(u32::MAX as u64) as u32).to_be_bytes();
                        payload[4..8].copy_from_slice(&ts32);
                        payload[8..12].copy_from_slice(&ts32);
                        patched += 1;
                    } else if version == 1 && payload.len() >= 20 {
                        let ts64 = mp4_secs.to_be_bytes();
                        payload[4..12].copy_from_slice(&ts64);
                        payload[12..20].copy_from_slice(&ts64);
                        patched += 1;
                    }
                }
            }
            _ => {}
        }

        cursor += box_size;
    }

    patched
}

/// 为 JPEG 图片写入标准 EXIF 拍摄时间（`DateTime`, `DateTimeOriginal`, `DateTimeDigitized`）
pub fn write_jpeg_exif_time(path: &Path, unix_secs: i64) -> Result<bool> {
    let Some(dt) = Local.timestamp_opt(unix_secs, 0).single() else {
        return Ok(false);
    };
    // EXIF 标准时间格式："YYYY:MM:DD HH:MM:SS\0"（共 20 字节）
    let dt_str = format!("{}\0", dt.format("%Y:%m:%d %H:%M:%S"));
    let dt_bytes = dt_str.as_bytes();
    if dt_bytes.len() != 20 {
        return Ok(false);
    }

    let mut data = Vec::new();
    File::open(path)?.read_to_end(&mut data)?;

    // 校验 JPEG SOI 标记 (FF D8)
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return Ok(false);
    }

    // 检查是否已存在 APP1 Exif 段；若没有则直接构建标准最小 APP1 Exif 段插入到 SOI 之后
    if let Some((exif_start, exif_end)) = find_jpeg_exif_range(&data) {
        // 仅在 APP1 Exif 段内部替换已有的 "YYYY:MM:DD HH:MM:SS\0"，绝不扫描/误改压缩图像数据区
        if patch_existing_exif_datetime(&mut data[exif_start..exif_end], dt_bytes) {
            write_file_atomically(path, &data)?;
            return Ok(true);
        }
        return Ok(false);
    }

    let app1 = build_minimal_exif_app1(dt_bytes);
    let mut out = Vec::with_capacity(data.len() + app1.len());
    out.extend_from_slice(&data[..2]); // FF D8
    out.extend_from_slice(&app1);
    out.extend_from_slice(&data[2..]);

    write_file_atomically(path, &out)?;
    Ok(true)
}

/// 通过同目录临时文件 + 原子重命名写回文件，避免磁盘满或异常退出截断损坏原图
fn write_file_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
    let tmp = path.with_extension(format!("{}.exif.tmp", ext));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let mut f = File::create(path)?;
        f.write_all(bytes)?;
        f.flush()?;
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

fn find_jpeg_exif_range(data: &[u8]) -> Option<(usize, usize)> {
    let mut pos = 2usize;
    while pos + 2 <= data.len() {
        // 跳过 JPEG 段前允许的连续 0xFF 填充字节
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            break;
        }
        let marker = data[pos];
        pos += 1;
        if marker == 0xDA || marker == 0xD9 {
            break; // SOS 或 EOI
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if seg_len < 2 {
            break;
        }
        let Some(seg_end) = pos.checked_add(seg_len) else {
            break;
        };
        if seg_end > data.len() {
            break;
        }
        if marker == 0xE1 && seg_len >= 8 && &data[pos + 2..pos + 8] == b"Exif\0\0" {
            return Some((pos + 2, seg_end));
        }
        pos = seg_end;
    }
    None
}

#[cfg(test)]
fn has_jpeg_exif_segment(data: &[u8]) -> bool {
    find_jpeg_exif_range(data).is_some()
}

fn patch_existing_exif_datetime(data: &mut [u8], new_dt_20: &[u8]) -> bool {
    let mut replaced = false;
    let mut i = 0usize;
    while i + 20 <= data.len() {
        let slice = &data[i..i + 20];
        if is_exif_datetime_pattern(slice) {
            data[i..i + 20].copy_from_slice(new_dt_20);
            replaced = true;
            i += 20;
        } else {
            i += 1;
        }
    }
    replaced
}

fn is_exif_datetime_pattern(b: &[u8]) -> bool {
    if b.len() != 20 || b[19] != 0 {
        return false;
    }
    // YYYY:MM:DD HH:MM:SS
    b[4] == b':'
        && b[7] == b':'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[8..10].iter().all(|c| c.is_ascii_digit())
        && b[11..13].iter().all(|c| c.is_ascii_digit())
        && b[14..16].iter().all(|c| c.is_ascii_digit())
        && b[17..19].iter().all(|c| c.is_ascii_digit())
}

/// 构建一个标准的 Big-Endian TIFF EXIF APP1 段，包含：
/// - IFD0: DateTime (0x0132), ExifIFDPointer (0x8769)
/// - ExifIFD: DateTimeOriginal (0x9003), DateTimeDigitized (0x9004)
fn build_minimal_exif_app1(dt_bytes_20: &[u8]) -> Vec<u8> {
    let mut tiff = Vec::with_capacity(110);
    // TIFF Header (8 bytes, offset 0)
    tiff.extend_from_slice(b"MM"); // Big-endian
    tiff.extend_from_slice(&0x002Au16.to_be_bytes());
    tiff.extend_from_slice(&8u32.to_be_bytes()); // IFD0 offset = 8

    // IFD0 (offset 8): 2 entries -> 2 + 2*12 + 4 = 30 bytes (ends at offset 38)
    // DateTime 字符串放在 offset 38..58 (20 bytes)
    // ExifIFD 放在 offset 58: 2 entries -> 2 + 2*12 + 4 = 30 bytes (ends at 88)
    // ExifIFD 两个时间也可共用 offset 38 的 20 字节字符串！总 TIFF 大小仅 88 字节！
    let dt_offset: u32 = 38;
    let exif_ifd_offset: u32 = 58;

    tiff.extend_from_slice(&2u16.to_be_bytes());
    // Entry 1: DateTime (0x0132), ASCII (2), count 20
    tiff.extend_from_slice(&0x0132u16.to_be_bytes());
    tiff.extend_from_slice(&2u16.to_be_bytes());
    tiff.extend_from_slice(&20u32.to_be_bytes());
    tiff.extend_from_slice(&dt_offset.to_be_bytes());
    // Entry 2: ExifIFDPointer (0x8769), LONG (4), count 1
    tiff.extend_from_slice(&0x8769u16.to_be_bytes());
    tiff.extend_from_slice(&4u16.to_be_bytes());
    tiff.extend_from_slice(&1u32.to_be_bytes());
    tiff.extend_from_slice(&exif_ifd_offset.to_be_bytes());
    // Next IFD offset = 0
    tiff.extend_from_slice(&0u32.to_be_bytes());

    // Offset 38..58: DateTime ASCII string (20 bytes)
    tiff.extend_from_slice(dt_bytes_20);

    // Offset 58..88: Exif SubIFD (2 entries)
    tiff.extend_from_slice(&2u16.to_be_bytes());
    // Entry 1: DateTimeOriginal (0x9003), ASCII (2), count 20
    tiff.extend_from_slice(&0x9003u16.to_be_bytes());
    tiff.extend_from_slice(&2u16.to_be_bytes());
    tiff.extend_from_slice(&20u32.to_be_bytes());
    tiff.extend_from_slice(&dt_offset.to_be_bytes());
    // Entry 2: DateTimeDigitized (0x9004), ASCII (2), count 20
    tiff.extend_from_slice(&0x9004u16.to_be_bytes());
    tiff.extend_from_slice(&2u16.to_be_bytes());
    tiff.extend_from_slice(&20u32.to_be_bytes());
    tiff.extend_from_slice(&dt_offset.to_be_bytes());
    // Next IFD offset = 0
    tiff.extend_from_slice(&0u32.to_be_bytes());

    // 封装为 JPEG APP1 段: FF E1 + length(2 + 6 + tiff.len()) + "Exif\0\0" + tiff
    let seg_len = (2 + 6 + tiff.len()) as u16;
    let mut app1 = Vec::with_capacity(2 + seg_len as usize);
    app1.extend_from_slice(&[0xFF, 0xE1]);
    app1.extend_from_slice(&seg_len.to_be_bytes());
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    app1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_mp4_and_jpeg_publish_time_patching() {
        let temp = std::env::temp_dir().join(format!("dy_time_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();

        // 1. 构造一个带 ftyp + moov(mvhd v0 + trak(tkhd v1)) 的模拟 MP4 文件
        let mp4_path = temp.join("test.mp4");
        let mut mvhd = vec![0u8; 24]; // size(4) + 'mvhd'(4) + v0(1)+flags(3) + ctime(4) + mtime(4) + rest(4)
        mvhd[0..4].copy_from_slice(&24u32.to_be_bytes());
        mvhd[4..8].copy_from_slice(b"mvhd");
        mvhd[8] = 0; // version 0

        let mut tkhd = vec![0u8; 32]; // size(4) + 'tkhd'(4) + v1(1)+flags(3) + ctime(8) + mtime(8) + rest(4)
        tkhd[0..4].copy_from_slice(&32u32.to_be_bytes());
        tkhd[4..8].copy_from_slice(b"tkhd");
        tkhd[8] = 1; // version 1

        let mut trak = Vec::new();
        trak.extend_from_slice(&((8 + tkhd.len()) as u32).to_be_bytes());
        trak.extend_from_slice(b"trak");
        trak.extend_from_slice(&tkhd);

        let mut moov = Vec::new();
        moov.extend_from_slice(&((8 + mvhd.len() + trak.len()) as u32).to_be_bytes());
        moov.extend_from_slice(b"moov");
        moov.extend_from_slice(&mvhd);
        moov.extend_from_slice(&trak);

        let mut mp4_bytes = Vec::new();
        mp4_bytes.extend_from_slice(&16u32.to_be_bytes());
        mp4_bytes.extend_from_slice(b"ftypisom\0\0\0\0");
        mp4_bytes.extend_from_slice(&moov);
        fs::write(&mp4_path, &mp4_bytes).unwrap();

        let publish_ts: i64 = 1_735_689_600; // 2025-01-01 00:00:00 UTC
        apply_publish_time(&mp4_path, publish_ts).unwrap();

        let patched = fs::read(&mp4_path).unwrap();
        assert_eq!(patched.len(), mp4_bytes.len());
        let expected_mp4_ts = (publish_ts + MP4_EPOCH_OFFSET_SECS) as u64;
        // mvhd ctime 在 ftyp(16) + moov_hdr(8) + mvhd_hdr(8) + ver_flags(4) = 36..40
        let actual_v0 = u32::from_be_bytes(patched[36..40].try_into().unwrap()) as u64;
        assert_eq!(actual_v0, expected_mp4_ts);
        // tkhd v1 ctime 在 16 + 8 + 24 + trak_hdr(8) + tkhd_hdr(8) + ver_flags(4) = 68..76
        let actual_v1 = u64::from_be_bytes(patched[68..76].try_into().unwrap());
        assert_eq!(actual_v1, expected_mp4_ts);

        // 2. 构造一个最小无 EXIF JPEG (FF D8 FF D9)
        let jpg_path = temp.join("test.jpg");
        fs::write(&jpg_path, &[0xFF, 0xD8, 0xFF, 0xD9]).unwrap();
        apply_publish_time(&jpg_path, publish_ts).unwrap();
        let jpg_patched = fs::read(&jpg_path).unwrap();
        assert!(has_jpeg_exif_segment(&jpg_patched));

        let _ = fs::remove_dir_all(&temp);
    }
}
