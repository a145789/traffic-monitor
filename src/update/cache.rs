//! 临时安装包缓存与交接副本路径、共享锁打开/创建、启动期过期清理。

use std::os::windows::fs::OpenOptionsExt;

use crate::config::{INSTALLER_CACHE_MAX_AGE_SECS, UPDATE_HELPER_STALE_SECS};
use crate::util::app_data_dir;

const TEMP_FILE_NAME: &str = "traffic-monitor-setup-temp.exe";
/// 安装交接副本进程的文件名：每次交接由协调者把自身 exe 复制到此处再 re-exec。
const UPDATE_HELPER_FILE_NAME: &str = "traffic-monitor-update-helper.exe";

/// 安装器文件以只读共享模式打开，阻止其他进程改写已校验文件。
const FILE_SHARE_READ_ONLY: u32 = 0x0000_0001;

pub(super) fn get_temp_installer_path() -> std::path::PathBuf {
    app_data_dir().join(TEMP_FILE_NAME)
}

pub(super) fn get_update_helper_path() -> std::path::PathBuf {
    app_data_dir().join(UPDATE_HELPER_FILE_NAME)
}

pub(super) fn open_locked_installer(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_ONLY)
        .open(path)
}

pub(super) fn create_locked_installer(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ_ONLY)
        .open(path)
}

/// 启动期清理：交接副本按年龄门控避开活跃交接；安装包仅删超期残留（有效期内由哈希决定复用）。
pub fn init_cleanup_temp() {
    // 交接副本按年龄门控避开「复制 → spawn」窗口；运行中映像占用时删除失败静默忽略。
    let helper_path = get_update_helper_path();
    let helper_stale = std::fs::metadata(&helper_path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|mtime| mtime.elapsed().ok())
        .is_some_and(|age| age.as_secs() > UPDATE_HELPER_STALE_SECS);
    if helper_stale {
        let _ = std::fs::remove_file(&helper_path);
    }

    let path = get_temp_installer_path();
    let expired = std::fs::metadata(&path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|mtime| mtime.elapsed().ok())
        .is_some_and(|age| age.as_secs() > INSTALLER_CACHE_MAX_AGE_SECS);
    if expired {
        let _ = std::fs::remove_file(&path);
    }
}
