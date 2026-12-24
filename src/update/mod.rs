//! 更新检查、下载、SHA-256 校验与安装交接编排。
//! 安装交接由临时目录自身副本执行（见 [`installer::spawn_install_helper`] / [`install_handoff_main`]），
//! 使原协调者得以先行退出并释放主程序 exe 映像。

mod cache;
mod crypto;
mod http;
mod installer;
mod protocol;
mod version;

pub use cache::init_cleanup_temp;

use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONINFORMATION, MB_YESNO, SW_SHOWNORMAL};
use windows::core::{PCWSTR, w};

use crate::config::{
    AUTO_CHECK_COOLDOWN_SECS, AUTO_CHECK_ERROR_COOLDOWN_SECS, DEV_BUILD, MAIN_EXIT_WAIT_TIMEOUT_MS,
    REG_PATH_APP, UPDATE_FETCH_RETRY_DELAY_MS, UPDATE_WORKER_STACK_BYTES, VERSION,
    VERSION_METADATA_MAX_BYTES,
};
use crate::state::{ENABLE_AUTO_UPDATE, UPDATE_IN_PROGRESS};
use crate::util::{
    configure_background_process, log_event, message_box, refresh_debug_log_flag, reg_read_dword,
    reg_read_string, reg_write_dword, reg_write_string, show_error, show_info, to_wide,
};

use cache::get_temp_installer_path;
use http::{FetchFileError, fetch_url};
use installer::{
    VerifiedInstaller, fetch_verified_installer, relaunch_main_app, relaunch_main_app_at,
    run_install_handoff, spawn_install_helper, verify_installer_with_retry,
    wait_main_instance_gone,
};
use protocol::{
    ParentProbe, UpdateContext, reset_update_progress_after_check, run_check_subprocess,
};
/// 子进程侧协议出口：`--check-update` 分支（`main.rs`）需要自己申请跨进程更新互斥
/// 并用 `BUSY` 收尾，故这两项提到 `update` 模块边界之外可见。
pub(crate) use protocol::{acquire_update_mutex, emit_protocol_line};
use version::{compare_versions, parse_update_metadata};

/// 仓库唯一来源；用宏以便 `concat!` 派生路径与 URL。
macro_rules! repo_owner_name {
    () => {
        "a145789/traffic-monitor"
    };
}
const GITHUB_HOST: &str = "github.com";
const PROXY_HOSTS: &[&str] = &["gh-proxy.com", "ghproxy.net"];
const GITHUB_REPOSITORY_URL: &str = concat!("https://github.com/", repo_owner_name!());
const RELEASE_PAGE_URL: &str = concat!("https://github.com/", repo_owner_name!(), "/releases");
const VERSION_PATH: &str = concat!(
    "/",
    repo_owner_name!(),
    "/releases/latest/download/version.txt"
);

/// 用户在更新确认框点「否」后记住的版本号（REG_SZ）。
/// 后续自动检查遇到同一版本不再弹框，直到出现更新的版本。
const REG_VALUE_SKIPPED_VERSION: &str = "SkippedUpdateVersion";

/// 下次允许自动检查的 deadline（禁止用 `Instant - Duration` 回推，见 `collector/rate.rs`）。
/// 写：`update_check_worker` / `defer_initial_auto_check`；读：`start_auto_check`。
static NEXT_CHECK_TIME: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));

pub fn load_auto_update_enabled() -> bool {
    reg_read_dword(REG_PATH_APP, "EnableAutoUpdate")
        .map(|v| v != 0)
        .unwrap_or(true)
}

pub fn save_auto_update_enabled(enabled: bool) {
    reg_write_dword(
        REG_PATH_APP,
        "EnableAutoUpdate",
        if enabled { 1 } else { 0 },
    );
}

fn read_skipped_version() -> Option<String> {
    reg_read_string(REG_PATH_APP, REG_VALUE_SKIPPED_VERSION)
}

fn record_skipped_version(version: &str) {
    reg_write_string(REG_PATH_APP, REG_VALUE_SKIPPED_VERSION, version);
}

/// 判断当前可执行文件是否位于安装版目录（父目录存在 `unins000.exe`）。
/// 仅安装版支持原地自更新；便携版提示用户去网页下载。
fn is_installed_version() -> bool {
    match std::env::current_exe() {
        Ok(exe) => match exe.parent() {
            Some(dir) => dir.join("unins000.exe").exists(),
            None => false,
        },
        Err(_) => false,
    }
}

pub fn start_auto_check() {
    if !ENABLE_AUTO_UPDATE.load(Ordering::Relaxed) {
        return;
    }

    if UPDATE_IN_PROGRESS.swap(true, Ordering::AcqRel) {
        return;
    }

    {
        let next = NEXT_CHECK_TIME.lock().unwrap();
        if let Some(t) = *next
            && Instant::now() < t
        {
            UPDATE_IN_PROGRESS.store(false, Ordering::Release);
            return;
        }
    }

    spawn_update_worker(false);
}

pub fn start_manual_check() {
    // 更新 UI/提示须留在短生命周期子进程；已有检查进行中直接忽略。
    if UPDATE_IN_PROGRESS.swap(true, Ordering::AcqRel) {
        return;
    }

    spawn_update_worker(true);
}

fn spawn_update_worker(is_manual: bool) {
    if std::thread::Builder::new()
        .stack_size(UPDATE_WORKER_STACK_BYTES)
        .spawn(move || {
            update_check_worker(is_manual);
        })
        .is_err()
    {
        UPDATE_IN_PROGRESS.store(false, Ordering::Release);
    }
}

const _: () = assert!(
    AUTO_CHECK_ERROR_COOLDOWN_SECS <= AUTO_CHECK_COOLDOWN_SECS,
    "错误冷却不得长于正常冷却"
);

fn next_check_deadline(now: Instant, is_error: bool) -> Instant {
    let cooldown_secs = if is_error {
        AUTO_CHECK_ERROR_COOLDOWN_SECS
    } else {
        AUTO_CHECK_COOLDOWN_SECS
    };
    now + Duration::from_secs(cooldown_secs)
}

fn update_check_worker(is_manual: bool) {
    let outcome = run_check_subprocess(is_manual);

    if outcome.busy {
        // 占用态仅写日志不弹框（避免主进程驻留 UI DLL 或子进程弹窗阻塞父线程）。
        log_event!("本次更新检查因另一处更新进程占用而跳过（BUSY）");
    }

    if !is_manual {
        let mut next = NEXT_CHECK_TIME.lock().unwrap();
        *next = Some(next_check_deadline(
            Instant::now(),
            should_use_error_cooldown(outcome.is_error, outcome.busy),
        ));
    }

    reset_update_progress_after_check(&outcome);
}

fn should_use_error_cooldown(is_error: bool, busy: bool) -> bool {
    is_error || busy
}

/// 推迟启动期自动检查一个冷却周期（relaunch 场景调用）。
pub fn defer_initial_auto_check() {
    let mut next = NEXT_CHECK_TIME.lock().unwrap();
    *next = Some(Instant::now() + Duration::from_secs(AUTO_CHECK_COOLDOWN_SECS));
}

#[derive(Debug)]
enum CheckResult {
    NoUpdate,
    PortableFound(String),
    InstalledReady(VerifiedInstaller),
    Error(String),
    /// R1：父进程已消失、且用户尚未确认安装 ⇒ 静默放弃（不下载、不弹框、不启安装器）。
    /// 与 `Error` 分开：它既不该弹错误框，也不该回落代理或重试。
    Abandoned,
}

fn do_update_check(is_manual: bool, ctx: &UpdateContext) -> CheckResult {
    if ctx.abandoned() {
        log_event!("父进程已退出且用户未确认安装，放弃本次更新检查");
        return CheckResult::Abandoned;
    }

    // 已知限制：单次 4KiB 元数据请求本身不可取消；仅在重试前复判 R1。
    let mut response = fetch_url(GITHUB_HOST, VERSION_PATH, VERSION_METADATA_MAX_BYTES);
    if response.is_err() {
        std::thread::sleep(Duration::from_millis(UPDATE_FETCH_RETRY_DELAY_MS));
        if ctx.abandoned() {
            log_event!("父进程已退出且用户未确认安装，放弃本次更新检查");
            return CheckResult::Abandoned;
        }
        response = fetch_url(GITHUB_HOST, VERSION_PATH, VERSION_METADATA_MAX_BYTES);
    }

    let response = match response {
        Ok(data) => data,
        Err(e) => return CheckResult::Error(format!("获取版本文件失败: {e}")),
    };

    let text = match String::from_utf8(response) {
        Ok(t) => t,
        Err(_) => return CheckResult::Error("版本文件编码不是 UTF-8".to_string()),
    };

    let metadata = match parse_update_metadata(&text) {
        Ok(m) => m,
        Err(e) => return CheckResult::Error(e),
    };
    let latest_version = metadata.version;
    let expected_hash_hex = metadata.hash_hex;

    let current_version = VERSION;
    if !compare_versions(current_version, &latest_version) {
        return CheckResult::NoUpdate;
    }

    // 自动检查跳过用户拒绝过的版本；手动检查不受限。
    if !is_manual && read_skipped_version().as_deref() == Some(latest_version.as_str()) {
        return CheckResult::NoUpdate;
    }

    if !is_installed_version() {
        return CheckResult::PortableFound(latest_version.to_string());
    }

    let asset_path =
        format!("releases/download/v{latest_version}/TrafficMonitor-Setup-{latest_version}.exe");
    let download_path = format!("/{}/{asset_path}", repo_owner_name!());

    let temp_path = get_temp_installer_path();

    // 下载/复用前的第二次 R1 检查：元数据抓取带一次 500ms 重试，其间父进程可能已退出；
    // 命中后连缓存复用（可能要对 256MiB 缓存重算哈希）也不必再做。
    if ctx.abandoned() {
        log_event!("父进程已退出且用户未确认安装，放弃本次更新检查");
        return CheckResult::Abandoned;
    }

    if let Some(verified) =
        verify_installer_with_retry(temp_path.clone(), &latest_version, &expected_hash_hex)
    {
        return CheckResult::InstalledReady(verified);
    }

    let still_wanted = || !ctx.abandoned();

    match fetch_verified_installer(
        &temp_path,
        GITHUB_HOST,
        &download_path,
        &expected_hash_hex,
        &latest_version,
        &still_wanted,
    ) {
        Ok(verified) => CheckResult::InstalledReady(verified),
        Err(FetchFileError::Download(e)) => {
            let proxy_path = format!("/{GITHUB_REPOSITORY_URL}/{asset_path}");
            let mut proxy_errors = Vec::new();
            for host in PROXY_HOSTS {
                match fetch_verified_installer(
                    &temp_path,
                    host,
                    &proxy_path,
                    &expected_hash_hex,
                    &latest_version,
                    &still_wanted,
                ) {
                    Ok(verified) => return CheckResult::InstalledReady(verified),
                    Err(FetchFileError::Download(pe)) => {
                        proxy_errors.push(format!("{host}: {pe}"));
                    }
                    Err(FetchFileError::Local(pe)) => {
                        return CheckResult::Error(format!(
                            "主源失败({e}), 代理源失败({host}: {pe})"
                        ));
                    }
                    Err(FetchFileError::Cancelled) => return CheckResult::Abandoned,
                }
            }
            CheckResult::Error(format!(
                "主源失败({e}), 代理源失败({})",
                proxy_errors.join("; ")
            ))
        }
        Err(FetchFileError::Local(e)) => CheckResult::Error(e),
        Err(FetchFileError::Cancelled) => CheckResult::Abandoned,
    }
}

/// `--check-update` 子进程入口；stdout 协议与 R1/R2 规则见 `protocol.rs`。
/// 退出码：0=成功（含 `EXIT_MAIN`），1=失败或 R1 放弃。
pub fn subprocess_main(is_manual: bool, parent_pid: Option<u32>, parent_start: Option<u64>) -> i32 {
    // EcoQoS/低内存优先级只加给本短生命周期子进程，不拖慢常驻监控主进程。
    configure_background_process();
    refresh_debug_log_flag();

    let mut ctx = UpdateContext::new(parent_pid, parent_start);

    let result = do_update_check(is_manual, &ctx);
    let is_error = matches!(result, CheckResult::Error(_));
    match complete_update_interaction(result, is_manual, &mut ctx) {
        SubprocessEnd::Done => {
            if let Err(e) = emit_protocol_line("DONE") {
                // 无人在等这条行（父进程要么已收尾，要么已消失）：只留日志。
                log_event!("协议行 DONE 写出失败: {e}");
            }
            i32::from(is_error)
        }
        SubprocessEnd::ExitMain => 0,
        // R1 静默放弃：不输出任何协议行。父侧只会看到非零退出码，自然按失败记账
        // （错误冷却），不会把「没执行」记成「已检查过」。
        SubprocessEnd::Abandoned => 1,
    }
}

/// `--update-install` 临时副本入口：重验安装包 → 等协调者退出 → 申请更新互斥量 → 启动安装器并收场。
/// 退出码：0=交接走完（无论安装成败），1=载荷残缺或重验失败（已先补拉起主程序）。
pub fn install_handoff_main(
    installer_path: Option<std::ffi::OsString>,
    installer_hash: Option<String>,
    app_exe: Option<std::ffi::OsString>,
    parent_pid: Option<u32>,
    parent_start: Option<u64>,
) -> i32 {
    configure_background_process();
    refresh_debug_log_flag();

    // 最先解出补拉起目标，确保其余载荷残缺时仍能恢复主程序。
    let Some(app_exe) = app_exe else {
        log_event!("安装交接缺少补拉起目标参数，放弃交接");
        return 1;
    };
    let app_exe = std::path::PathBuf::from(app_exe);
    let Some(installer_path) = installer_path else {
        log_event!("安装交接缺少安装包路径参数，恢复主程序");
        let _ = relaunch_main_app_at(&app_exe);
        return 1;
    };
    let Some(expected_hash_hex) = installer_hash else {
        log_event!("安装交接缺少安装包哈希参数，恢复主程序");
        let _ = relaunch_main_app_at(&app_exe);
        return 1;
    };

    // 身份绑定不可省略：对锁定句柄重算哈希再启动，排在等协调者退出前可借其只读锁挡第三方写者。
    // version 传空串（本路径无确认框）。
    let Some(verified) = verify_installer_with_retry(
        std::path::PathBuf::from(installer_path),
        "",
        &expected_hash_hex,
    ) else {
        log_event!("安装交接: 安装包重验失败（缺失/占用/哈希不符），恢复主程序");
        // 先拉起再弹框，避免模态框阻塞组件恢复。
        let _ = relaunch_main_app_at(&app_exe);
        show_error("更新安装包校验失败，已取消本次安装。\n组件已重新启动，请稍后重试更新。");
        return 1;
    };
    log_event!("安装交接: 安装包重验通过，等待协调者让出 exe 映像");

    // 等待协调者退出释放 exe 映像锁（有上界，超时交安装器兜底）。
    {
        let probe = ParentProbe::bind(parent_pid, parent_start);
        if !probe.is_bound() {
            // `Unbound`（无身份可查）与 `Gone`（已退出）都走到这里：无需等待，文案不宣称是哪一种。
            log_event!("安装交接: 协调者不在或不可查，不等待，直接移交安装器");
        } else if probe.wait_for_exit(MAIN_EXIT_WAIT_TIMEOUT_MS) {
            log_event!("安装交接: 协调者已退出，exe 映像锁已释放");
        } else {
            log_event!("安装交接: 等待协调者退出超时，照常移交安装器（安装器侧兜底）");
        }
    }

    // 协调者已退出后再申请更新互斥量；获取失败仍继续交接（主程序已退出，不可无人接管）。
    let _update_mutex = acquire_update_mutex();
    if _update_mutex.is_none() {
        log_event!("安装交接: 更新互斥量被占用或创建失败，继续交接");
    }

    run_install_handoff(verified, &app_exe);
    0
}

/// 子进程本次检查的收尾方式（与协议行 `UpdateAction` 分开：R1 不产出协议行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubprocessEnd {
    /// 输出 `DONE`：检查流程结束，主进程继续运行。
    Done,
    /// 已输出 `EXIT_MAIN`：安装交接开始，主进程将按约定退出。
    ExitMain,
    /// R1 静默放弃：不输出协议行，退出码非零。
    Abandoned,
}

/// 手动检查「无更新」文案（`DEV_BUILD` 版本号带后缀必然 `NoUpdate`，不可谎称已是最新）。
fn no_update_message(is_manual: bool, dev_build: bool, version: &str) -> Option<String> {
    if !is_manual {
        return None;
    }
    Some(if dev_build {
        "当前为开发版，不参与升级安装。".to_string()
    } else {
        format!("当前已是最新版本 (v{version})。")
    })
}

/// 用户交互与交接动作；每个模态框返回后复判 R1，用户点「是」后切入 R2。
fn complete_update_interaction(
    result: CheckResult,
    is_manual: bool,
    ctx: &mut UpdateContext,
) -> SubprocessEnd {
    match result {
        CheckResult::Abandoned => SubprocessEnd::Abandoned,
        CheckResult::NoUpdate => {
            if ctx.abandoned() {
                return SubprocessEnd::Abandoned;
            }
            if let Some(msg) = no_update_message(is_manual, DEV_BUILD, VERSION) {
                show_info(&msg);
                if ctx.abandoned() {
                    return SubprocessEnd::Abandoned;
                }
            }
            SubprocessEnd::Done
        }
        CheckResult::PortableFound(version) => {
            if ctx.abandoned() {
                return SubprocessEnd::Abandoned;
            }
            let msg = format!("发现新版本 v{version}。\n是否打开网页下载免安装版？");
            if show_yes_no(&msg) {
                ctx.mark_user_confirmed();
                open_url(RELEASE_PAGE_URL);
            } else {
                record_skipped_version(&version);
            }
            if ctx.abandoned() {
                return SubprocessEnd::Abandoned;
            }
            SubprocessEnd::Done
        }
        CheckResult::InstalledReady(verified) => {
            if ctx.abandoned() {
                return SubprocessEnd::Abandoned;
            }
            let msg = format!(
                "新版本 v{} 已准备就绪。\n是否立即关闭程序并安装？",
                verified.version
            );
            if !show_yes_no(&msg) {
                record_skipped_version(&verified.version);
                if ctx.abandoned() {
                    return SubprocessEnd::Abandoned;
                }
                return SubprocessEnd::Done;
            }
            ctx.mark_user_confirmed();

            if let Err(e) = emit_protocol_line("EXIT_MAIN") {
                if ctx.parent_alive() {
                    // 父进程仍在却收不到 EXIT_MAIN，不会释放 exe 映像，按硬错误取消安装。
                    log_event!("EXIT_MAIN 写出失败 ({e})，主进程仍在，取消本次安装");
                    show_error(&format!("无法通知主程序退出，已取消安装: {e}"));
                    return SubprocessEnd::Done;
                }
                log_event!("EXIT_MAIN 写出失败 ({e})，但主进程已退出，继续安装");
            } else {
                log_event!("已发出 EXIT_MAIN，等待主进程退出");
            }
            wait_main_instance_gone();

            match spawn_install_helper(&verified) {
                Ok(()) => log_event!("安装交接已移交给临时副本进程，协调者退出让出 exe 映像"),
                Err(e) => {
                    // 副本未启动时主程序已退出，须先补拉起再弹模态错误框。
                    log_event!("安装交接副本启动失败 ({e})，重新拉起主程序");
                    relaunch_main_app();
                    show_error(&format!("启动更新交接失败: {e}"));
                }
            }
            SubprocessEnd::ExitMain
        }
        CheckResult::Error(message) => {
            log_event!("更新检查失败: {message}");
            // R1 须先于弹框：父进程已退出时不弹失败框。
            if ctx.abandoned() {
                return SubprocessEnd::Abandoned;
            }
            if is_manual {
                show_error(&format!("检查更新失败: {message}"));
                if ctx.abandoned() {
                    return SubprocessEnd::Abandoned;
                }
            }
            SubprocessEnd::Done
        }
    }
}

/// 看门狗收到 `WM_USER_UPDATE_ACTION` 时调用：复位进行中标志并触发退出序列。
pub fn handle_update_action() {
    UPDATE_IN_PROGRESS.store(false, Ordering::Release);

    crate::begin_exit();
}

fn show_yes_no(msg: &str) -> bool {
    message_box(msg, MB_YESNO | MB_ICONINFORMATION) == IDYES
}

fn open_url(url: &str) {
    let url_wide = to_wide(url);
    // SAFETY: url_wide 含尾 NUL，ShellExecuteW 同步返回前存活。
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(url_wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_check_deadline_delta_matches_cooldown() {
        let now = Instant::now();
        assert_eq!(
            next_check_deadline(now, true),
            now + Duration::from_secs(AUTO_CHECK_ERROR_COOLDOWN_SECS)
        );
        assert_eq!(
            next_check_deadline(now, false),
            now + Duration::from_secs(AUTO_CHECK_COOLDOWN_SECS)
        );
    }

    #[test]
    fn next_check_deadline_is_strictly_in_the_future() {
        let now = Instant::now();
        assert!(next_check_deadline(now, true) > now);
        assert!(next_check_deadline(now, false) > now);
    }

    #[test]
    fn busy_result_must_not_take_the_normal_cooldown() {
        assert!(should_use_error_cooldown(false, true));
        assert!(should_use_error_cooldown(true, false));
        assert!(!should_use_error_cooldown(false, false));
    }

    #[test]
    fn no_update_message_is_silent_for_auto_check() {
        assert!(no_update_message(false, false, "1.6.0").is_none());
        assert!(no_update_message(false, true, "1.6.0-devk3x9zq").is_none());
    }

    #[test]
    fn no_update_message_is_honest_for_dev_build() {
        let msg = no_update_message(true, true, "1.6.0-devk3x9zq").expect("手动检查应给出文案");
        assert_eq!(msg, "当前为开发版，不参与升级安装。");
    }

    #[test]
    fn no_update_message_reports_current_version_for_release_build() {
        let msg = no_update_message(true, false, "1.6.0").expect("手动检查应给出文案");
        assert_eq!(msg, "当前已是最新版本 (v1.6.0)。");
    }
}
