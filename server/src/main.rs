mod cdp_bridge;
mod routes;
mod scheduler;

use crate::routes::build_router;
use crate::scheduler::{start_background_scheduler, ServerState};
use douyin_core::config_sync;
use douyin_core::db::Database;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(18888);
    let config_dir = PathBuf::from(
        std::env::var("CONFIG_DIR").unwrap_or_else(|_| "/config".to_string()),
    );
    let download_dir = PathBuf::from(
        std::env::var("DOWNLOAD_DIR").unwrap_or_else(|_| "/download".to_string()),
    );
    let static_dir = PathBuf::from(
        std::env::var("STATIC_DIR").unwrap_or_else(|_| "/app/dist".to_string()),
    );

    let _ = std::fs::create_dir_all(&config_dir);
    let _ = std::fs::create_dir_all(&download_dir);

    let db_path = config_dir.join("douyin_downloader.db");
    let db = Arc::new(Database::open(&db_path).expect("初始化 SQLite 数据库失败"));

    // 确保 Docker 环境下默认下载路径与配置备份路径指向 /download 与 /config/config.json
    let config_file_path = config_dir.join("config.json");
    let dl_str = download_dir.to_string_lossy().to_string();

    // 若外部提前放入了桌面端导出的 /config/config.json，启动时自动引导恢复登录态、设置与大小号分组！
    if let Ok(Some(res)) =
        config_sync::bootstrap_from_config_if_needed(&db, &config_file_path, Some(&dl_str))
    {
        db.add_log(
            "info",
            &format!(
                "启动时已自动从 /config/config.json 恢复配置（恢复登录态: {}，{} 个博主 / {} 个账号）",
                if res.auth_restored { "是" } else { "否" },
                res.creators_imported,
                res.accounts_imported
            ),
        );
    }

    if let Ok(mut settings) = db.get_settings() {
        let mut changed = false;
        if settings.download_dir != dl_str {
            settings.download_dir = dl_str.clone();
            changed = true;
        }
        let cfg_str = config_file_path.to_string_lossy().to_string();
        if settings.config_sync_path != cfg_str {
            settings.config_sync_path = cfg_str;
            changed = true;
        }
        if changed {
            let _ = db.save_settings(&settings);
        }
    }

    db.add_log("info", "抖音关注自动下载器 (Docker WebUI 版) 已启动");
    let state = ServerState::create(db.clone(), config_dir, download_dir);
    // 启动时生成或刷新 /config/config.json，保证配置目录随时具备最新备份
    state.persist_config_backup();

    // 后台启动定时巡检调度器
    start_background_scheduler(state.clone());

    let app = build_router(state, static_dir);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    println!("[douyin-server] WebUI listening on http://0.0.0.0:{}", port);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("绑定监听端口失败");
    axum::serve(listener, app)
        .await
        .expect("Web 服务运行失败");
}
