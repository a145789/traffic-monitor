//! 安装器管线：缓存复用、流式下载、锁句柄重验、临时副本交接与启动收场。
//! 不变量：`VerifiedInstaller` 仅能由锁定句柄重算哈希构造，禁止按路径另开文件。

use std::os::windows::process::CommandExt;
use std::process::Stdio;
use std::time::Instant;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_LOCK_VIOLATION,
    ERROR_SHARING_VIOLATION, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetExitCodeProcess, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{PCWSTR, w};

use crate::config::{
    APP_EXE_ARG, INSTALLER_EXIT_WAIT_TIMEOUT_MS, INSTALLER_HASH_ARG, INSTALLER_LAUNCH_MAX_ATTEMPTS,
    INSTALLER_LAUNCH_RETRY_DELAY_MS, INSTALLER_MAX_BYTES, INSTALLER_PATH_ARG,
    INSTALLER_SETTLE_TAKEOVER_WAIT_MS, MAIN_EXIT_POLL_INTERVAL_MS, MAIN_EXIT_WAIT_TIMEOUT_MS,
    RELAUNCHED_BY_UPDATE_ARG, UPDATE_INSTALL_ARG,
};
use crate::util::{
    log_event, os_to_wide, show_error, to_wide, wait_main_instance_appear, win32_code_from_hresult,
    win32_error_code,
};

use super::cache::{create_locked_installer, open_locked_installer};
use super::crypto::compute_sha256_hex_locked;
use super::http::{FetchFileError, fetch_to_file};

const _: () = assert!(
    INSTALLER_LAUNCH_MAX_ATTEMPTS >= 1,
    "安装器启动重试上限至少为 1"
);

#[derive(Debug)]
pub(super) struct VerifiedInstaller {
    pub(super) version: String,
    path: std::path::PathBuf,
    /// 期望 SHA-256（hex），供交接副本对同一文件重验身份。
    expected_hash_hex: String,
    // 持只读共享锁至 ShellExecuteExW 返回（持写句柄会与映像加载器冲突失败 32）。
    _file_lock: std::fs::File,
}

/// 已启动的安装器进程句柄（`SEE_MASK_NOCLOSEPROCESS`），`Drop` 关闭句柄。
/// 须等待收场：安装器未成功收尾时 `[Run]` 不执行，旧实例已退出，须由交接进程补拉起。
pub(super) struct InstallerProcess(HANDLE);

impl InstallerProcess {
    /// 等待安装器收场并返回 Inno 退出码（0=成功，非 0=未跑完，None=超时或取码失败）。
    pub(super) fn wait_for_exit_code(self) -> Option<u32> {
        // SAFETY: 句柄由成功的 ShellExecuteExW + SEE_MASK_NOCLOSEPROCESS 唯一取得，本类型
        // 是它的唯一持有者（Drop 中关闭一次，此处不关闭）。两个 API 都只读该句柄指向的
        // 进程状态，不消费句柄；`code` 为本地 u32。
        unsafe {
            if WaitForSingleObject(self.0, INSTALLER_EXIT_WAIT_TIMEOUT_MS) != WAIT_OBJECT_0 {
                return None;
            }
            let mut code = 0u32;
            GetExitCodeProcess(self.0, &mut code).ok()?;
            Some(code)
        }
    }
}

impl Drop for InstallerProcess {
    fn drop(&mut self) {
        // SAFETY: 句柄来自成功的 ShellExecuteExW，且本类型是它的唯一持有者，仅关闭一次。
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// 启动安装器失败归因（成功由 [`InstallerProcess`] 承载，强制类型层面等待收场）。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum InstallerLaunch {
    Cancelled,
    Failed(u32),
    /// 无裸 Win32 码的失败（只记日志，恢复处置同 `Failed`，见 `run_install_handoff`）。
    FailedWithoutCode,
}

/// 锁定句柄重验失败归因：区分瞬态打开失败（可重试）与内容层失败（终局）。
enum VerifyFailure {
    /// 打开失败（内容尚未读到）：`io::Error` 自带裸码，交调用方判是否值得重试。
    Open(std::io::Error),
    /// 内容层失败：读哈希出错，或哈希与期望值不符。
    Content,
}

/// 打开只读共享锁并重算哈希；一致才构造 [`VerifiedInstaller`]。
fn verify_locked_installer(
    path: std::path::PathBuf,
    version: &str,
    expected_hash_hex: &str,
) -> Result<VerifiedInstaller, VerifyFailure> {
    let mut file_lock = open_locked_installer(&path).map_err(VerifyFailure::Open)?;
    let existing_hash =
        compute_sha256_hex_locked(&mut file_lock).map_err(|_| VerifyFailure::Content)?;
    if existing_hash.to_uppercase() != expected_hash_hex {
        return Err(VerifyFailure::Content);
    }
    Ok(VerifiedInstaller {
        version: version.to_string(),
        expected_hash_hex: expected_hash_hex.to_string(),
        path,
        _file_lock: file_lock,
    })
}

/// [`verify_locked_installer`] 的唯一重试包装：仅对瞬态共享/锁定冲突重试（内容失败终局）。
/// `version` 仅用于会弹确认框的缓存复用路径；交接副本传空串。
pub(super) fn verify_installer_with_retry(
    path: std::path::PathBuf,
    version: &str,
    expected_hash_hex: &str,
) -> Option<VerifiedInstaller> {
    let mut attempt = 1;
    loop {
        let failure = match verify_locked_installer(path.clone(), version, expected_hash_hex) {
            Ok(verified) => return Some(verified),
            Err(failure) => failure,
        };
        if !should_retry_verify(&failure, attempt) {
            return None;
        }
        if let VerifyFailure::Open(e) = &failure {
            log_event!("安装包重验打开失败 ({e})，重试");
        }
        attempt += 1;
        std::thread::sleep(std::time::Duration::from_millis(
            INSTALLER_LAUNCH_RETRY_DELAY_MS,
        ));
    }
}

fn should_retry_verify(failure: &VerifyFailure, attempt: u32) -> bool {
    match failure {
        VerifyFailure::Content => false,
        VerifyFailure::Open(e) => {
            is_transient_sharing_error(e) && attempt < INSTALLER_LAUNCH_MAX_ATTEMPTS
        }
    }
}

/// 单源流式下载 → 降级只读共享锁 → 对锁定句柄重算哈希 → 构造 [`VerifiedInstaller`]。
/// 失败时先释放锁再删除残留；`should_continue` 用于逐块取消。
pub(super) fn fetch_verified_installer(
    temp_path: &std::path::Path,
    host: &str,
    url_path: &str,
    expected_hash_hex: &str,
    version: &str,
    should_continue: &impl Fn() -> bool,
) -> Result<VerifiedInstaller, FetchFileError> {
    if let Some(parent) = temp_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(temp_path);
    // 瞬态删除争用重试一次（如杀软扫描刚写完的文件）。
    let mut write_lock = match create_locked_installer(temp_path) {
        Ok(f) => f,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(FetchFileError::Local("创建安装包文件失败".to_string()));
            }
            std::thread::sleep(std::time::Duration::from_millis(
                INSTALLER_LAUNCH_RETRY_DELAY_MS,
            ));
            let _ = std::fs::remove_file(temp_path);
            match create_locked_installer(temp_path) {
                Ok(f) => f,
                Err(_) => {
                    return Err(FetchFileError::Local("创建安装包文件失败".to_string()));
                }
            }
        }
    };
    if let Err(e) = fetch_to_file(
        host,
        url_path,
        INSTALLER_MAX_BYTES,
        &mut write_lock,
        should_continue,
    ) {
        // 先释放写锁再删，否则 Windows 下删除被占用文件会失败而残留。
        drop(write_lock);
        let _ = std::fs::remove_file(temp_path);
        return Err(e);
    }
    // 须先关写句柄再开只读锁（持写句柄启动必失败 32；反向开锁会共享冲突）。
    drop(write_lock);
    let mut file_lock = open_locked_installer(temp_path).map_err(|_| {
        let _ = std::fs::remove_file(temp_path);
        FetchFileError::Local("锁定已下载的安装包失败".to_string())
    })?;
    // 对已锁定句柄重算哈希：关写到开读之间的无锁窗口若被篡改，在此现形。
    let verified_hash = match compute_sha256_hex_locked(&mut file_lock) {
        Ok(h) => h,
        Err(e) => {
            drop(file_lock);
            let _ = std::fs::remove_file(temp_path);
            return Err(FetchFileError::Local(format!("计算安装包哈希失败: {e}")));
        }
    };
    if verified_hash.to_uppercase() != expected_hash_hex {
        drop(file_lock);
        let _ = std::fs::remove_file(temp_path);
        return Err(FetchFileError::Local(format!(
            "安装包校验失败 (预期: {}, 实际: {})",
            expected_hash_hex, verified_hash
        )));
    }
    Ok(VerifiedInstaller {
        version: version.to_string(),
        expected_hash_hex: expected_hash_hex.to_string(),
        path: temp_path.to_path_buf(),
        _file_lock: file_lock,
    })
}

/// 轮询单实例互斥量直至其消失（主进程完全退出），超时则放行交由安装器 taskkill 兜底。
///
/// 超时/轮询与 `--quit` 的 `quit_existing_instance` 共用同一对常量；本子进程在
/// main() 单例锁创建前即被拦截，自身绝不持有该互斥量。
pub(super) fn wait_main_instance_gone() {
    let name = to_wide(crate::config::MUTEX_NAME);
    let deadline =
        Instant::now() + std::time::Duration::from_millis(u64::from(MAIN_EXIT_WAIT_TIMEOUT_MS));
    let mut logged_probe_error = false;

    loop {
        // SAFETY: name 以 NUL 结尾；句柄仅用于存在性探测，立即关闭。
        // 最小权限：SYNCHRONIZE 只够打开既有互斥量做存在性探测；
        // 主进程提权运行时低完整性子进程只会拿到 ACCESS_DENIED 而非「已消失」。
        match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
            Err(e) => {
                if win32_code_from_hresult(e.code().0 as u32) == Some(ERROR_FILE_NOT_FOUND.0) {
                    return;
                }
                // 其余错误（含 ACCESS_DENIED）保守按「互斥量仍存在」继续等待，
                // 超时后交安装器 taskkill 兜底；只记首条，避免 50ms 轮询刷屏。
                if !logged_probe_error {
                    logged_probe_error = true;
                    log_event!(
                        "等待主进程退出: 互斥量仍存在或无权打开 (0x{:08X})，继续等待",
                        win32_error_code(&e)
                    );
                }
            }
            Ok(handle) => unsafe {
                let _ = CloseHandle(handle);
            },
        }

        if Instant::now() >= deadline {
            log_event!("等待主进程退出超时，交安装器兜底");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(MAIN_EXIT_POLL_INTERVAL_MS));
    }
}

/// 仅限检查协调者调用；交接副本须用 [`relaunch_main_app_at`]（自身位于临时目录）。
pub(super) fn relaunch_main_app() {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(_) => {
            log_event!("重新拉起主程序失败: 无法获取自身路径");
            return;
        }
    };
    let _ = relaunch_main_app_at(&exe);
}

/// 按给定路径重新拉起主程序（有限次重试）；返回 true 仅表示 `ShellExecuteW` 受理请求（>32），不证明进程已运行。
pub(super) fn relaunch_main_app_at(exe: &std::path::Path) -> bool {
    let path_wide = os_to_wide(exe.as_os_str());
    let args_wide = to_wide(RELAUNCHED_BY_UPDATE_ARG);
    let mut attempt = 1;
    loop {
        // SAFETY: 两个缓冲均含尾 NUL，ShellExecuteW 同步返回前存活。
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(path_wide.as_ptr()),
                PCWSTR(args_wide.as_ptr()),
                None,
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize > 32 {
            return true;
        }
        if attempt >= INSTALLER_LAUNCH_MAX_ATTEMPTS {
            log_event!(
                "重新拉起主程序失败: ShellExecuteW 返回 {}（组件不会自动回来）",
                result.0 as isize
            );
            return false;
        }
        attempt += 1;
        std::thread::sleep(std::time::Duration::from_millis(
            INSTALLER_LAUNCH_RETRY_DELAY_MS,
        ));
    }
}

/// 将自身复制到临时目录并以 `--update-install` re-exec 脱离，使原协调者可立即退出释放 exe 映像。
pub(super) fn spawn_install_helper(verified: &VerifiedInstaller) -> std::io::Result<()> {
    let self_exe = std::env::current_exe()?;
    let helper_path = super::cache::get_update_helper_path();
    if let Some(parent) = helper_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut command = std::process::Command::new(&helper_path);
    command
        .arg(UPDATE_INSTALL_ARG)
        .arg(INSTALLER_PATH_ARG)
        .arg(&verified.path)
        .arg(INSTALLER_HASH_ARG)
        .arg(&verified.expected_hash_hex)
        .arg(APP_EXE_ARG)
        .arg(&self_exe);
    super::protocol::bind_parent_identity(&mut command);
    command
        .creation_flags(CREATE_NO_WINDOW.0)
        // 副本不输出协议行（父进程即将退出，无人读取），stdio 全部落到 null，
        // 防止继承协调者的 stdout 管道写端或控制台输入。
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // 落盘与 spawn 收进同一个重试回路：删残留 → 复制 → spawn 任一步撞上瞬态占用
    // 都整段重来（复制成功而 spawn 失败时副本未被映射成映像，可安全删除重写）。
    // Child 句柄即刻丢弃即「脱离」：std 的 Child Drop 不终止进程。
    let mut attempt = 1;
    loop {
        // 上一次交接的残留副本先删（副本进程已退出时才删得掉；删不掉则复制同样
        // 失败，交给本回路下一轮）。复制本身会整体覆写目标。
        let _ = std::fs::remove_file(&helper_path);
        let outcome = std::fs::copy(&self_exe, &helper_path).and_then(|_| command.spawn());
        match outcome {
            Ok(_child) => return Ok(()),
            Err(e) => {
                if !is_transient_sharing_error(&e) || attempt >= INSTALLER_LAUNCH_MAX_ATTEMPTS {
                    return Err(e);
                }
            }
        }
        attempt += 1;
        std::thread::sleep(std::time::Duration::from_millis(
            INSTALLER_LAUNCH_RETRY_DELAY_MS,
        ));
    }
}

/// 瞬态文件占用裸码唯一判定处（供重验与安装器启动共用）。
fn is_transient_code(code: u32) -> bool {
    code == ERROR_SHARING_VIOLATION.0 || code == ERROR_LOCK_VIOLATION.0
}

fn is_transient_sharing_error(e: &std::io::Error) -> bool {
    e.raw_os_error()
        .is_some_and(|code| is_transient_code(code as u32))
}

/// 启动安装器并等待收场：退出码 0 时探测单例互斥量决定是否补拉起；非 0/未知时先补拉起再弹中性提示。
/// `app_exe` 须为主程序安装路径（不可传副本 `current_exe()`）。
pub(super) fn run_install_handoff(verified: VerifiedInstaller, app_exe: &std::path::Path) {
    match launch_installer(verified) {
        Ok(process) => {
            let exit_code = process.wait_for_exit_code();
            let instance_present = exit_code == Some(0)
                && wait_main_instance_appear(
                    INSTALLER_SETTLE_TAKEOVER_WAIT_MS,
                    MAIN_EXIT_POLL_INTERVAL_MS,
                );
            if instance_present {
                log_event!("安装器已成功收场，组件已由安装器拉起，不再重复拉起");
            } else {
                match exit_code {
                    Some(0) => {
                        // 退出码 0 = 安装器确实跑完了，只是组件没在跑：补拉一次即可，保持静默。
                        log_event!("安装器已成功收场但组件未在跑，重新拉起主程序");
                        let _ = relaunch_main_app_at(app_exe);
                    }
                    Some(code) => {
                        // 非 0 = Setup 没跑完（官方退出码表），用户取消与静默回滚都在这里。
                        log_event!("安装器未成功收场 (退出码: {code})，重新拉起主程序");
                        // 先拉起再弹框：show_error 是模态的，组件不该等用户点掉框才回来。
                        let relaunched = relaunch_main_app_at(app_exe);
                        show_error(&settle_failure_message(Some(code), relaunched));
                    }
                    None => {
                        log_event!("安装器收场结果未知，重新拉起主程序");
                        let relaunched = relaunch_main_app_at(app_exe);
                        show_error(&settle_failure_message(None, relaunched));
                    }
                }
            }
        }
        Err(InstallerLaunch::Cancelled) => {
            // 默认动词下 UAC 取消发生在 SetupLdr 内部，表现为非 0 退出码（走上面那一支并
            // 拿到中性提示）；本支保留给 ShellExecuteExW 自身返回 ERROR_CANCELLED 的场合。
            // 主程序已按约定退出，重新拉起应用，避免组件凭空消失。
            log_event!("安装器启动被取消，重新拉起主程序");
            let _ = relaunch_main_app_at(app_exe);
        }
        Err(InstallerLaunch::Failed(code)) => {
            log_event!("安装器启动失败 (错误码: {code})，重新拉起主程序");
            // 先拉起再弹框：show_error 是模态的，组件不该等用户点掉框才回来。
            let _ = relaunch_main_app_at(app_exe);
            show_error(&format!("启动安装程序失败 (错误码: {code})"));
        }
        Err(InstallerLaunch::FailedWithoutCode) => {
            log_event!("安装器启动失败（Err 不带 Win32 错误码），重新拉起主程序");
            let _ = relaunch_main_app_at(app_exe);
        }
    }
}

/// 未收场提示文案：仅陈述可证明事实（退出码与是否已受理拉起），不写「已恢复成功」。
fn settle_failure_message(exit_code: Option<u32>, relaunched: bool) -> String {
    let cause = match exit_code {
        Some(code) => format!("安装器未跑完（退出码 {code}）"),
        None => "未取得安装器退出码（等待超时或取码失败）".to_string(),
    };
    if relaunched {
        format!("{cause}。已尝试重新启动组件，如未出现请手动打开")
    } else {
        format!("{cause}，且组件未能自动重新启动，请手动打开")
    }
}

/// 启动安装器（仅对瞬态占用重试）；启动后释放只读锁，不带进安装等待期。
pub(super) fn launch_installer(
    verified: VerifiedInstaller,
) -> Result<InstallerProcess, InstallerLaunch> {
    let mut attempt = 1;
    let result = loop {
        match try_launch_installer(&verified.path) {
            Ok(process) => break Ok(process),
            Err(other) => {
                if !is_transient_launch_error(&other) || attempt >= INSTALLER_LAUNCH_MAX_ATTEMPTS {
                    break Err(other);
                }
            }
        }
        attempt += 1;
        std::thread::sleep(std::time::Duration::from_millis(
            INSTALLER_LAUNCH_RETRY_DELAY_MS,
        ));
    };
    // 影像加载器已在本进程创建成功时就拿到了文件，此后不必继续持有只读锁；
    // 尤其不把它带进「等安装器收场」——那段时间可能长达数分钟。
    drop(verified);
    result
}

fn is_transient_launch_error(launch: &InstallerLaunch) -> bool {
    matches!(launch, InstallerLaunch::Failed(code) if is_transient_code(*code))
}

fn try_launch_installer(path: &std::path::Path) -> Result<InstallerProcess, InstallerLaunch> {
    let path_wide = os_to_wide(path.as_os_str());
    let params_wide = to_wide("/VERYSILENT /SUPPRESSMSGBOXES /NORESTART");

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        // NOCLOSEPROCESS：取回安装器进程句柄，等它收场并读退出码（见 InstallerProcess）。
        // 失败时抑制 Shell 自带错误框：重试期间会连弹多个标准错误框，且与子进程的
        // show_error 形成双重弹窗；统一由子进程报告错误码。
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOCLOSEPROCESS,
        // 须用默认动词（禁 "runas"）："runas" 会让 SetupLdr 全程提权，使 [Run] 的
        // runasoriginaluser 失效，组件被拉起成 high IL 并被 UIPI 切断与 explorer 的消息交互。
        // UAC 取消因此改由「等待退出 + 非 0 退出码」覆盖。
        lpVerb: PCWSTR::null(),
        lpFile: PCWSTR(path_wide.as_ptr()),
        lpParameters: PCWSTR(params_wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    // SAFETY:
    // path_wide 和 params_wide 都是 NUL 终止的 UTF-16 缓冲区，并在 ShellExecuteExW
    // 同步读取 SHELLEXECUTEINFOW 期间保持存活。cbSize 与结构体实际大小一致；fMask 不含
    // 需要调用方提供额外指针的掩码，NOCLOSEPROCESS 要求调用方接管 hProcess，由
    // InstallerProcess 的 Drop 关闭。
    match unsafe { ShellExecuteExW(&mut sei) } {
        // 成功但不返回进程句柄（NOCLOSEPROCESS 下理论上只可能出现在「复用既有实例」的
        // 转发路径上）：不能等、也无从判断收场结果，按启动失败归因并留痕；调用方处置
        // 与其它启动失败一致（重新拉起主程序），不会留下「无人拉起」。
        Ok(()) if sei.hProcess.is_invalid() => {
            log_event!("安装器启动返回成功但未提供进程句柄，无法等待其收场");
            Err(InstallerLaunch::FailedWithoutCode)
        }
        Ok(()) => Ok(InstallerProcess(sei.hProcess)),
        Err(e) => Err(classify_launch_hresult(e.code().0 as u32)),
    }
}

fn classify_launch_hresult(hresult: u32) -> InstallerLaunch {
    match win32_code_from_hresult(hresult) {
        Some(code) if code == ERROR_CANCELLED.0 => InstallerLaunch::Cancelled,
        Some(code) if code != 0 => InstallerLaunch::Failed(code),
        _ => InstallerLaunch::FailedWithoutCode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{E_FAIL, ERROR_ACCESS_DENIED, ERROR_SUCCESS};

    fn hresult_from_win32(code: u32) -> u32 {
        0x8007_0000 | code
    }

    #[test]
    fn test_transient_code_truth_table_through_both_wrappers() {
        for (code, transient) in [
            (ERROR_SHARING_VIOLATION.0, true),
            (ERROR_LOCK_VIOLATION.0, true),
            (ERROR_ACCESS_DENIED.0, false),
        ] {
            assert!(is_transient_code(code) == transient);
            let io = std::io::Error::from_raw_os_error(code as i32);
            assert!(is_transient_sharing_error(&io) == transient);
            assert!(is_transient_launch_error(&InstallerLaunch::Failed(code)) == transient);
        }
    }

    #[test]
    fn test_verify_failure_distinguishes_open_from_content() {
        let missing = cache_test_path("verify-missing");
        let _ = std::fs::remove_file(&missing);
        assert!(
            matches!(
                verify_locked_installer(missing, "", "00"),
                Err(VerifyFailure::Open(_))
            ),
            "文件不存在必须归因到「打不开」"
        );

        let tampered = cache_test_path("verify-tampered");
        let _ = std::fs::remove_file(&tampered);
        std::fs::write(&tampered, b"tampered-installer-payload").unwrap();
        assert!(
            matches!(
                verify_locked_installer(tampered.clone(), "", "00"),
                Err(VerifyFailure::Content)
            ),
            "哈希不符必须归因到「内容层」，不得因可重试而被反复打开"
        );
        let _ = std::fs::remove_file(&tampered);
    }

    #[test]
    fn test_verify_retry_capped_at_max_attempts_and_never_for_content() {
        let transient = VerifyFailure::Open(std::io::Error::from_raw_os_error(
            ERROR_SHARING_VIOLATION.0 as i32,
        ));
        let retries = (1..=INSTALLER_LAUNCH_MAX_ATTEMPTS + 1)
            .filter(|attempt| should_retry_verify(&transient, *attempt))
            .count();
        assert_eq!(
            retries + 1,
            INSTALLER_LAUNCH_MAX_ATTEMPTS.max(1) as usize,
            "瞬态打开失败的总尝试次数必须恰好是 INSTALLER_LAUNCH_MAX_ATTEMPTS"
        );

        let permanent = VerifyFailure::Open(std::io::Error::from_raw_os_error(
            ERROR_ACCESS_DENIED.0 as i32,
        ));
        for attempt in 1..=INSTALLER_LAUNCH_MAX_ATTEMPTS + 1 {
            assert!(
                !should_retry_verify(&VerifyFailure::Content, attempt),
                "内容层失败必须终局 (attempt {attempt})"
            );
            assert!(
                !should_retry_verify(&permanent, attempt),
                "非瞬态打开失败必须终局 (attempt {attempt})"
            );
        }
    }

    #[test]
    fn test_permanent_launch_errors_are_not_retried() {
        assert!(!is_transient_launch_error(&InstallerLaunch::Cancelled));
        assert!(!is_transient_launch_error(&InstallerLaunch::Failed(
            ERROR_ACCESS_DENIED.0
        )));
        assert!(!is_transient_launch_error(&InstallerLaunch::Failed(
            ERROR_FILE_NOT_FOUND.0
        )));
        assert!(!is_transient_launch_error(
            &InstallerLaunch::FailedWithoutCode
        ));
    }

    #[test]
    fn test_launch_failure_classification_keeps_win32_codes() {
        assert_eq!(
            classify_launch_hresult(hresult_from_win32(ERROR_CANCELLED.0)),
            InstallerLaunch::Cancelled
        );
        assert_eq!(
            classify_launch_hresult(hresult_from_win32(ERROR_ACCESS_DENIED.0)),
            InstallerLaunch::Failed(ERROR_ACCESS_DENIED.0)
        );
        assert_eq!(
            classify_launch_hresult(hresult_from_win32(ERROR_SHARING_VIOLATION.0)),
            InstallerLaunch::Failed(ERROR_SHARING_VIOLATION.0)
        );
    }

    #[test]
    fn test_launch_failure_without_win32_code_has_no_dialog_code() {
        assert_eq!(
            classify_launch_hresult(E_FAIL.0 as u32),
            InstallerLaunch::FailedWithoutCode
        );
        assert_eq!(
            classify_launch_hresult(hresult_from_win32(ERROR_SUCCESS.0)),
            InstallerLaunch::FailedWithoutCode
        );
    }

    #[test]
    fn settle_failure_message_carries_exit_code_and_relaunch_outcome() {
        assert_eq!(
            settle_failure_message(Some(2), true),
            "安装器未跑完（退出码 2）。已尝试重新启动组件，如未出现请手动打开"
        );
        assert_eq!(
            settle_failure_message(Some(2), false),
            "安装器未跑完（退出码 2），且组件未能自动重新启动，请手动打开"
        );
    }

    #[test]
    fn settle_failure_message_does_not_invent_exit_code_when_unknown() {
        for relaunched in [true, false] {
            let msg = settle_failure_message(None, relaunched);
            assert!(!msg.contains("（退出码"), "取不到码时不得拼出退出码: {msg}");
            assert!(msg.contains("未取得安装器退出码"), "{msg}");
        }
    }

    #[test]
    fn test_wait_for_exit_code_reads_real_process_status() {
        use std::os::windows::io::IntoRawHandle;
        let child = std::process::Command::new("cmd")
            .args(["/C", "exit", "7"])
            .spawn()
            .expect("必须能启动 cmd.exe");
        let process = InstallerProcess(HANDLE(child.into_raw_handle()));
        assert_eq!(
            process.wait_for_exit_code(),
            Some(7),
            "已退出进程的退出码必须原样取回"
        );
    }

    fn cache_test_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "traffic-monitor-reuse-test-{}-{}.tmp",
            std::process::id(),
            tag
        ))
    }

    #[test]
    fn test_cached_reuse_accepts_matching_locked_content() {
        let path = cache_test_path("accept");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"good-installer-payload").unwrap();
        let expected = {
            let mut f = open_locked_installer(&path).unwrap();
            compute_sha256_hex_locked(&mut f).unwrap()
        };
        let reused = verify_installer_with_retry(path.clone(), "9.9.9", &expected);
        assert!(reused.is_some(), "锁定句柄哈希一致时必须复用");
        drop(reused);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_cached_reuse_rejects_tampered_content() {
        let path = cache_test_path("reject");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"good-installer-payload").unwrap();
        let expected_good = {
            let mut f = open_locked_installer(&path).unwrap();
            compute_sha256_hex_locked(&mut f).unwrap()
        };
        std::fs::write(&path, b"tampered-installer-payload").unwrap();
        let reused = verify_installer_with_retry(path.clone(), "9.9.9", &expected_good);
        assert!(reused.is_none(), "锁定句柄哈希不一致时必须拒绝复用");
        let _ = std::fs::remove_file(&path);
    }

    fn ps_single_quote(raw: &str) -> String {
        format!("'{}'", raw.replace('\'', "''"))
    }

    /// JSON 字符串字面量转义（只用 ASCII 构造数据，故只需处理反斜杠与引号）。
    fn json_escape(raw: &str) -> String {
        raw.replace('\\', "\\\\").replace('"', "\\\"")
    }

    /// 以安装器所用的同一可执行体（`powershell`，即 Windows PowerShell 5.1）执行一段
    /// 命令，返回 stdout 原始字节：断言只看 ASCII 数字，不依赖控制台代码页。
    fn powershell_stdout(args: &[&str]) -> Vec<u8> {
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass"])
            .args(args)
            .output()
            .expect("必须能启动 powershell：安装器的兜底强杀同样依赖它");
        assert!(
            output.status.success(),
            "powershell 退出码非 0：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn contains_ascii(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    }

    #[test]
    fn test_kill_remnant_selector_scope() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("installer")
            .join("kill-remnant.ps1");
        assert!(
            script.is_file(),
            "兜底强杀筛选器必须存在：{}",
            script.display()
        );

        // 脚本用 (Get-Process -Id $PID).SessionId 取自身会话，构造记录必须以同一会话号
        // 喂入才算「同会话」；(c) 用 session + 1 构造异会话记录。
        let session: i64 = String::from_utf8_lossy(&powershell_stdout(&[
            "-Command",
            "(Get-Process -Id $PID).SessionId",
        ]))
        .trim()
        .parse()
        .expect("必须能取到当前会话号");

        let target = r"C:\verify-target\traffic-monitor.exe";
        let other_dir = r"C:\verify-other\traffic-monitor.exe";
        let records = format!(
            concat!(
                r#"[{{"ProcessId":424242,"ExecutablePath":"{0}","CommandLine":"\"{0}\"","SessionId":{2}}}"#,
                r#",{{"ProcessId":434343,"ExecutablePath":"{0}","CommandLine":"\"{0}\" --check-update","SessionId":{2}}}"#,
                r#",{{"ProcessId":444444,"ExecutablePath":"{0}","CommandLine":"\"{0}\"","SessionId":{3}}}"#,
                r#",{{"ProcessId":454545,"ExecutablePath":"{0}","CommandLine":null,"SessionId":{2}}}"#,
                r#",{{"ProcessId":464646,"ExecutablePath":"{1}","CommandLine":"\"{1}\"","SessionId":{2}}}"#,
                r#",{{"ProcessId":474747,"ExecutablePath":null,"CommandLine":"x","SessionId":{2}}}]"#
            ),
            json_escape(target),
            json_escape(other_dir),
            session,
            session + 1
        );

        let records_path = std::env::temp_dir().join(format!(
            "traffic-monitor-kill-remnant-{}.json",
            std::process::id()
        ));
        std::fs::write(&records_path, records.as_bytes()).expect("写构造记录失败");
        let command = format!(
            "& {} -Expected {} -Processes (Get-Content -Raw {} | ConvertFrom-Json) -DryRun",
            ps_single_quote(&script.to_string_lossy()),
            ps_single_quote(target),
            ps_single_quote(&records_path.to_string_lossy())
        );
        let stdout = powershell_stdout(&["-Command", &command]);
        let _ = std::fs::remove_file(&records_path);

        let listed = |pid: u32| contains_ascii(&stdout, &pid.to_string());
        assert!(
            listed(424242),
            "目标路径 + 当前会话 + 普通命令行必须被列出 (a)：{}",
            String::from_utf8_lossy(&stdout)
        );
        assert!(
            listed(434343),
            "旧版更新协调者残留（--check-update，同路径同会话）必须被列出 (b)：\
             它占用着待覆写的 exe 映像，豁免它等于让复制阶段必然失败；{}",
            String::from_utf8_lossy(&stdout)
        );
        for (pid, why) in [
            (444444, "异会话的同路径进程不得被列出 (c)"),
            (454545, "命令行取不到时不得被列出 (d)"),
            (464646, "另一目录的同名 exe 不得被列出 (e)"),
            (474747, "可执行文件路径取不到时不得被列出 (f)"),
        ] {
            assert!(!listed(pid), "{why}");
        }
    }
}
