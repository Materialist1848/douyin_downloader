// 在 Windows 发布版中隐藏控制台黑窗
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    douyin_downloader_lib::run()
}
