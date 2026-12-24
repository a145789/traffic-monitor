//! 更新子进程协议、父身份绑定（[`ParentProbe`]）与 R1/R2 判定（[`UpdateContext`]）：
//! - stdout 单行：`DONE`（继续运行）、`EXIT_MAIN`（移交安装前发出，触发主进程退出让出 exe）、`BUSY`（互斥量占用，非成功完成）。
//! - 父身份：`--parent-pid` + `--parent-start`（FILETIME），防 PID 复用误判。
//! - R1：父已消失且未确认安装 ⇒ 静默放弃（无协议行）；R2：用户已点「是」⇒ 继续交接（父仍在而 `EXIT_MAIN` 写失败为硬错误）。

use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, LPARAM, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_ACCESS_RIGHTS,
    PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::config::{PARENT_PID_ARG, PARENT_START_ARG, UPDATE_MUTEX_NAME, WM_USER_UPDATE_ACTION};
use crate::state::UPDATE_IN_PROGRESS;
use crate::util::{
    acquire_exclusive_mutex, filetime_to_u64, log_event, win32_code_from_hresult, win32_error_code,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpdateAction {
    Done,
    ExitMain,
    /// `BUSY`：本次未执行检查（另一处更新子进程占用），非成功完成。
    Busy,
}

pub(super) struct SubprocessOutcome {
    pub(super) is_error: bool,
    /// 子进程报告 `BUSY`（本次没跑，另一处更新子进程在跑）。与 `is_error` 相互独立：
    /// `BUSY` 不是子进程失败，但绝不能被记成一次成功检查。
    pub(super) busy: bool,
    /// 已在 stdout 中读到 EXIT_MAIN（协议层事实，不代表通知已送达）。
    pub(super) exit_signalled: bool,
    /// EXIT_MAIN 已成功投递给看门狗（消息已入队，等待看门狗处理）。转发失败时主进程不会开始退出，
    /// worker 必须收尾复位进行中标志，否则后续检查被永久挡掉。
    pub(super) exit_forwarded: bool,
}

/// 父进程调用：spawn `--check-update` 子进程，边读 stdout 边转发 `EXIT_MAIN` 至看门狗。
/// 手动按行读避免 `Command::output()` 为 stderr 另建 2MB 栈线程。
pub(super) fn run_check_subprocess(is_manual: bool) -> SubprocessOutcome {
    let failed = || SubprocessOutcome {
        is_error: true,
        busy: false,
        exit_signalled: false,
        exit_forwarded: false,
    };
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(_) => {
            log_event!("更新检查中止: 无法获取自身路径");
            return failed();
        }
    };

    let mut command = std::process::Command::new(exe);
    command.arg("--check-update");
    if is_manual {
        command.arg("--manual");
    }
    bind_parent_identity(&mut command);

    let mut child = match command
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            log_event!("更新子进程启动失败");
            return failed();
        }
    };

    let mut outcome = match child.stdout.take() {
        Some(stdout) => {
            let mut reader = BufReader::new(stdout);
            scan_subprocess_protocol(&mut reader, post_update_action_to_watchdog)
        }
        None => failed(),
    };

    let exit_status = match child.wait() {
        Ok(status) => status,
        Err(_) => {
            log_event!("等待更新子进程退出失败");
            outcome.is_error = true;
            return outcome;
        }
    };

    if outcome.exit_signalled && !outcome.exit_forwarded {
        log_event!("EXIT_MAIN 已读到但未送达看门狗，主进程不会开始退出");
    }

    outcome.is_error |= !exit_status.success();
    outcome
}

/// 将当前进程 PID 与创建时刻写入命令行；取不到创建时刻则两参数都不传（子进程退化为无父可查）。
pub(super) fn bind_parent_identity(command: &mut std::process::Command) {
    // SAFETY: GetCurrentProcess 只返回本进程的伪句柄，不失败、也不需要关闭。
    let this = unsafe { GetCurrentProcess() };
    let Some(start) = process_creation_time(this) else {
        log_event!("无法读取自身创建时刻，本次不绑定父身份");
        return;
    };
    command
        .arg(PARENT_PID_ARG)
        .arg(std::process::id().to_string())
        .arg(PARENT_START_ARG)
        .arg(start.to_string());
}

/// 逐行扫描 stdout 协议：`EXIT_MAIN` 仅转发一次（早于 `child.wait()`），未知行跳过以兼容混跑版本。
fn scan_subprocess_protocol(
    reader: &mut impl BufRead,
    mut on_exit_main: impl FnMut() -> bool,
) -> SubprocessOutcome {
    let mut saw_valid_action = false;
    let mut busy = false;
    let mut exit_signalled = false;
    let mut read_failed = false;
    let mut exit_forwarded = false;

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(action) = parse_update_action(line.as_bytes()) {
                    saw_valid_action = true;
                    if action == UpdateAction::Busy {
                        busy = true;
                    }
                    if action == UpdateAction::ExitMain && !exit_signalled {
                        exit_signalled = true;
                        exit_forwarded = on_exit_main();
                    }
                }
            }
            Err(_) => {
                read_failed = true;
                break;
            }
        }
    }

    SubprocessOutcome {
        is_error: read_failed || !saw_valid_action,
        busy,
        exit_signalled,
        exit_forwarded,
    }
}

fn parse_update_action(stdout: &[u8]) -> Option<UpdateAction> {
    match std::str::from_utf8(stdout).ok()?.trim() {
        "DONE" => Some(UpdateAction::Done),
        "EXIT_MAIN" => Some(UpdateAction::ExitMain),
        "BUSY" => Some(UpdateAction::Busy),
        _ => None,
    }
}

/// 向父进程写一行协议并 flush；`EXIT_MAIN` 依赖返回值判别写失败，不可吞掉。
pub(crate) fn emit_protocol_line(line: &str) -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    stdout.write_all(format!("{line}\n").as_bytes())?;
    stdout.flush()
}

/// 向看门狗投递 `WM_USER_UPDATE_ACTION`；返回是否成功入队。
fn post_update_action_to_watchdog() -> bool {
    let Some(hwnd) = crate::window::watchdog_hwnd() else {
        return false;
    };
    // SAFETY: hwnd 已由 watchdog_hwnd 用 IsWindow 校验存活；PostMessageW 只向目标
    // 线程队列复制整数消息参数，不跨线程解引用 Rust 内存。
    unsafe { PostMessageW(Some(hwnd), WM_USER_UPDATE_ACTION, WPARAM(0), LPARAM(0)).is_ok() }
}

/// 申请会话级更新互斥量；被占用或创建失败均返回 `None`（由调用方输出 `BUSY` 退出）。
pub(crate) fn acquire_update_mutex() -> Option<crate::ffi_guard::MutexGuard> {
    // 创建失败也按「已被占用」收尾：无法确认独占时继续空跑一次完整检查（还可能弹框）
    // 比放弃本轮更糟，且错误冷却会在数分钟后重试。
    acquire_exclusive_mutex(UPDATE_MUTEX_NAME, |e| {
        log_event!("创建更新互斥量失败: {e}");
    })
}

fn process_creation_time(process: HANDLE) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: process 是 OpenProcess/GetCurrentProcess 返回的进程句柄；四个 FILETIME
    // 输出缓冲区均为本函数栈上有效内存。
    unsafe {
        GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user).ok()?;
    }
    Some(filetime_to_u64(creation))
}

/// 父进程存活探针（PID + 创建时刻 `FILETIME`）；唯一构造入口为 [`ParentProbe::bind`]。
pub(super) struct ParentProbe {
    state: ParentState,
}

enum ParentState {
    /// 无父可查（参数缺失，或探测降级）：存活检查恒为真，绝不误杀手工调用。
    Unbound,
    /// 已复核创建时刻并持有父进程句柄；存活与否由句柄的等待结果决定。
    Bound(HANDLE),
    /// 已确认父进程不在：进程不存在，或 PID 已被复用（创建时刻不符）。
    Gone,
}

impl ParentProbe {
    pub(super) fn bind(pid: Option<u32>, start: Option<u64>) -> Self {
        let (Some(pid), Some(start)) = (pid, start) else {
            return Self {
                state: ParentState::Unbound,
            };
        };

        // SYNCHRONIZE 是通用对象同步权限，与 `PROCESS_QUERY_LIMITED_INFORMATION` 同为最小权限组合：
        // 前者够 WaitForSingleObject，后者够 GetProcessTimes。windows crate 只在 Storage::FileSystem
        // 暴露同名常量，故按位等值复用 SYNCHRONIZATION_SYNCHRONIZE 的数值。
        let access = PROCESS_ACCESS_RIGHTS(SYNCHRONIZATION_SYNCHRONIZE.0)
            | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: pid 来自父进程命令行；OpenProcess 只按号段查询，失败返回 Err 且不产生句柄。
        let opened = unsafe { OpenProcess(access, false, pid) };
        let handle = match opened {
            Ok(handle) => handle,
            Err(e) => {
                return Self {
                    state: if win32_code_from_hresult(e.code().0 as u32)
                        == Some(ERROR_INVALID_PARAMETER.0)
                    {
                        // 号段不存在：父进程已消失。
                        ParentState::Gone
                    } else {
                        // 无权限等原因无法判定：保守按「仍在」处理。判错方向的代价不对称——
                        // 误判「已消失」会让一次用户/系统已发起的更新被静默放弃。
                        log_event!(
                            "父身份探测失败 (0x{:08X})，本次不做父进程存活检查",
                            win32_error_code(&e)
                        );
                        ParentState::Unbound
                    },
                };
            }
        };

        match process_creation_time(handle) {
            Some(actual) if actual == start => Self {
                state: ParentState::Bound(handle),
            },
            Some(_) => {
                // SAFETY: handle 由刚才成功的 OpenProcess 返回，此处是它唯一持有者，仅关闭一次。
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Self {
                    state: ParentState::Gone,
                }
            }
            None => {
                // 读不出创建时刻就无法复核身份：按「无父可查」降级（恒视为仍在），与上面 OpenProcess
                // 非「进程不存在」失败同一处置方向——判错方向代价不对称，宁可少一层保护，
                // 也不静默放弃一次正当更新。
                log_event!("读取父进程创建时刻失败，本次不做父进程存活检查");
                // SAFETY: handle 由刚才成功的 OpenProcess 返回，此处是它唯一持有者，仅关闭一次。
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Self {
                    state: ParentState::Unbound,
                }
            }
        }
    }

    /// 仅 `WAIT_OBJECT_0` 判为消失；其余情况保守视为仍在。
    pub(super) fn is_alive(&self) -> bool {
        match &self.state {
            ParentState::Unbound => true,
            ParentState::Gone => false,
            // SAFETY: 句柄由 OpenProcess 成功返回且尚未关闭；0 毫秒超时只做一次状态查询，不阻塞。
            ParentState::Bound(handle) => unsafe {
                WaitForSingleObject(*handle, 0) != WAIT_OBJECT_0
            },
        }
    }

    /// 是否持有已复核身份的父进程句柄（[`Self::bind`] 进入 `Bound` 态）。
    ///
    /// 安装交接副本用它区分「等得到协调者」与「无身份可等」：后者没有可等待的对象，日志必须
    /// 如实说「跳过等待」而不是「已退出」。
    pub(super) fn is_bound(&self) -> bool {
        matches!(self.state, ParentState::Bound(_))
    }

    /// 阻塞等待父进程退出（交接副本专用）；`Unbound`/`Gone` 立即返回 true，超时返回 false。
    pub(super) fn wait_for_exit(&self, timeout_ms: u32) -> bool {
        match &self.state {
            ParentState::Unbound | ParentState::Gone => true,
            // SAFETY: 句柄由 OpenProcess 成功返回且尚未关闭；带超时等待只读进程
            // 状态，不消费句柄（Drop 统一关闭）。
            ParentState::Bound(handle) => unsafe {
                WaitForSingleObject(*handle, timeout_ms) == WAIT_OBJECT_0
            },
        }
    }
}

impl Drop for ParentProbe {
    fn drop(&mut self) {
        if let ParentState::Bound(handle) = &self.state {
            // SAFETY: 句柄来自成功的 OpenProcess，且本类型是它唯一持有者。
            unsafe {
                let _ = CloseHandle(*handle);
            }
        }
    }
}

/// R1/R2 判定上下文：`user_confirmed` 一经置位不清零，父存活状态每次现查不缓存。
pub(super) struct UpdateContext {
    probe: ParentProbe,
    user_confirmed: bool,
}

impl UpdateContext {
    pub(super) fn new(pid: Option<u32>, start: Option<u64>) -> Self {
        Self {
            probe: ParentProbe::bind(pid, start),
            user_confirmed: false,
        }
    }

    /// R1：父已消失、且用户尚未确认安装 ⇒ 本次更新必须静默放弃
    /// （不下载、不弹框、不启动安装器、不输出协议行）。
    ///
    /// 分界为什么是「用户确认」：用户点「是」之前从未对「主程序已经关掉之后还要不要装」
    /// 表达过意见，父进程消失即撤销其意图；点过「是」之后继续交接是用户刚刚表达的
    /// 明确意图（R2），不再依赖父进程还在。
    pub(super) fn abandoned(&self) -> bool {
        !self.user_confirmed && !self.probe.is_alive()
    }

    /// R2 分界：记录用户已在模态框里点「是」。
    pub(super) fn mark_user_confirmed(&mut self) {
        self.user_confirmed = true;
    }

    /// 父进程当前是否仍在（R2 中 `EXIT_MAIN` 写失败的处置依据）。
    pub(super) fn parent_alive(&self) -> bool {
        self.probe.is_alive()
    }
}

pub(super) fn reset_update_progress_after_check(outcome: &SubprocessOutcome) {
    if should_reset_update_progress(outcome.exit_signalled, outcome.exit_forwarded) {
        UPDATE_IN_PROGRESS.store(false, Ordering::Release);
    }
}

/// 仅当 `EXIT_MAIN` 已读到且成功投递看门狗时免复位（其余均须复位，防 `UPDATE_IN_PROGRESS` 永久占位）。
fn should_reset_update_progress(exit_signalled: bool, exit_forwarded: bool) -> bool {
    !(exit_signalled && exit_forwarded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_update_actions() {
        assert_eq!(parse_update_action(b"DONE"), Some(UpdateAction::Done));
        assert_eq!(parse_update_action(b"  DONE\r\n"), Some(UpdateAction::Done));
        assert_eq!(
            parse_update_action(b"EXIT_MAIN"),
            Some(UpdateAction::ExitMain)
        );
        assert_eq!(
            parse_update_action(b"  EXIT_MAIN\r\n"),
            Some(UpdateAction::ExitMain)
        );
        assert_eq!(parse_update_action(b"BUSY"), Some(UpdateAction::Busy));
        assert_eq!(parse_update_action(b"  BUSY\r\n"), Some(UpdateAction::Busy));
    }

    #[test]
    fn test_reject_invalid_update_actions() {
        for input in [
            b"".as_slice(),
            b"NO_UPDATE".as_slice(),
            b"EXIT_MAIN|extra".as_slice(),
            b"some random garbage".as_slice(),
            &[0xFF, 0xFE],
        ] {
            assert_eq!(parse_update_action(input), None);
        }
    }

    fn scan(data: &[u8]) -> (SubprocessOutcome, usize) {
        let mut reader = std::io::Cursor::new(data);
        let mut forwards = 0usize;
        let outcome = scan_subprocess_protocol(&mut reader, || {
            forwards += 1;
            true
        });
        (outcome, forwards)
    }

    fn scan_with_dead_target(data: &[u8]) -> SubprocessOutcome {
        let mut reader = std::io::Cursor::new(data);
        scan_subprocess_protocol(&mut reader, || false)
    }

    #[test]
    fn test_scan_exit_main_forwards_exactly_once() {
        let (outcome, forwards) = scan(b"EXIT_MAIN\n");
        assert!(!outcome.is_error);
        assert!(!outcome.busy);
        assert!(outcome.exit_signalled);
        assert_eq!(forwards, 1);
        assert!(outcome.exit_forwarded);
    }

    #[test]
    fn test_scan_duplicate_exit_main_forward_only_once() {
        let (outcome, forwards) = scan(b"EXIT_MAIN\nEXIT_MAIN\nEXIT_MAIN\n");
        assert!(outcome.exit_signalled);
        assert_eq!(forwards, 1);
    }

    #[test]
    fn test_scan_done_does_not_forward() {
        let (outcome, forwards) = scan(b"DONE\n");
        assert!(!outcome.is_error);
        assert!(!outcome.busy);
        assert!(!outcome.exit_signalled);
        assert_eq!(forwards, 0);
    }

    #[test]
    fn test_scan_busy_is_valid_action_without_completion() {
        let (outcome, forwards) = scan(b"BUSY\n");
        assert!(!outcome.is_error);
        assert!(outcome.busy);
        assert!(!outcome.exit_signalled);
        assert_eq!(forwards, 0);
    }

    #[test]
    fn test_scan_unknown_line_before_busy_does_not_stop_reading() {
        let (outcome, _) = scan(b"NO_UPDATE\nBUSY\n");
        assert!(outcome.busy);
        assert!(!outcome.is_error);
    }

    #[test]
    fn test_scan_invalid_lines_do_not_block_later_exit_main() {
        let (outcome, forwards) = scan(b"NO_UPDATE\nEXIT_MAIN|extra\nEXIT_MAIN\n");
        assert!(!outcome.is_error);
        assert!(!outcome.busy);
        assert!(outcome.exit_signalled);
        assert_eq!(forwards, 1);
    }

    #[test]
    fn test_scan_empty_stream() {
        let (outcome, forwards) = scan(b"");
        assert!(outcome.is_error);
        assert!(!outcome.busy);
        assert!(!outcome.exit_signalled);
        assert_eq!(forwards, 0);
    }

    #[test]
    fn test_scan_invalid_utf8_marks_read_failed() {
        let (outcome, forwards) = scan(&[0xFF, 0xFE, b'\n']);
        assert!(outcome.is_error);
        assert!(!outcome.exit_signalled);
        assert_eq!(forwards, 0);
    }

    #[test]
    fn test_scan_dead_target_still_signals_but_not_forwarded() {
        let outcome = scan_with_dead_target(b"EXIT_MAIN\n");
        assert!(outcome.exit_signalled);
        assert!(!outcome.exit_forwarded);
    }

    #[test]
    fn test_should_reset_update_progress_matrix() {
        assert!(!should_reset_update_progress(true, true));
        assert!(should_reset_update_progress(true, false));
        assert!(should_reset_update_progress(false, false));
    }

    #[test]
    fn test_reset_update_progress_clears_global_flag() {
        // 唯一触碰全局 UPDATE_IN_PROGRESS 的用例（避免并行测试互相覆盖）。
        UPDATE_IN_PROGRESS.store(true, Ordering::Release);
        let outcome = SubprocessOutcome {
            is_error: false,
            busy: false,
            exit_signalled: true,
            exit_forwarded: false,
        };
        reset_update_progress_after_check(&outcome);
        assert!(!UPDATE_IN_PROGRESS.load(Ordering::Acquire));
    }

    fn own_identity() -> (u32, u64) {
        // SAFETY: GetCurrentProcess 只返回本进程伪句柄，不失败、无需关闭。
        let this = unsafe { GetCurrentProcess() };
        let start = process_creation_time(this).expect("读取自身创建时刻");
        (std::process::id(), start)
    }

    #[test]
    fn test_parent_probe_binds_own_process_and_reports_alive() {
        let (pid, start) = own_identity();
        let probe = ParentProbe::bind(Some(pid), Some(start));
        assert!(
            matches!(probe.state, ParentState::Bound(_)),
            "身份完整且创建时刻相符时必须持有句柄"
        );
        assert!(probe.is_alive(), "绑定自身身份的探针必须报告存活");
    }

    #[test]
    fn test_parent_probe_rejects_reused_pid_by_creation_time() {
        let (pid, start) = own_identity();
        let probe = ParentProbe::bind(Some(pid), Some(start ^ 0xFFFF));
        assert!(!probe.is_alive(), "创建时刻不符即父进程已消失");
    }

    #[test]
    fn test_parent_probe_degrades_without_full_identity() {
        assert!(ParentProbe::bind(None, None).is_alive());
        let (pid, _) = own_identity();
        assert!(ParentProbe::bind(Some(pid), None).is_alive());
        assert!(ParentProbe::bind(None, Some(1)).is_alive());
    }

    #[test]
    fn test_update_context_r1_r2_boundary() {
        let mut ctx = UpdateContext::new(None, None);
        assert!(!ctx.abandoned(), "无父可查不得判为放弃");

        let (pid, start) = own_identity();
        let mut gone = UpdateContext::new(Some(pid), Some(start ^ 0xFFFF));
        assert!(gone.abandoned(), "父已消失且未确认时应放弃");

        gone.mark_user_confirmed();
        assert!(!gone.abandoned(), "用户已确认后不得因父进程消失而放弃");

        ctx.mark_user_confirmed();
        assert!(!ctx.abandoned());
    }

    #[test]
    fn test_named_mutex_reports_busy_then_releases() {
        // 用测试专属名避免与本机运行中小组件的 UPDATE_MUTEX_NAME 冲突。
        let name = format!("TrafficMonitor_Mutex_Test_{}", std::process::id());

        // MutexGuard 释放计数的唯一并发构造点就是本用例（生产侧单例/更新锁无单测覆盖，
        // ffi_guard 内无互斥量用例），以下断言精确，不受并行测试干扰。
        // 计数只证明 Drop 恰好执行一次；OS 层面的真正释放由末尾“释放后可重取”证明。
        let drops_before = crate::ffi_guard::MUTEX_GUARD_DROPS.load(Ordering::SeqCst);
        let first = acquire_exclusive_mutex(&name, |e| panic!("创建测试互斥量失败: {e}"))
            .expect("首次申请应成功");
        assert_eq!(
            crate::ffi_guard::MUTEX_GUARD_DROPS.load(Ordering::SeqCst),
            drops_before,
            "持有期间不得发生释放"
        );
        assert!(
            acquire_exclusive_mutex(&name, |e| panic!("创建测试互斥量失败: {e}")).is_none(),
            "同名互斥量已存在时必须报占用（这就是 BUSY 的来源）"
        );

        drop(first);
        assert_eq!(
            crate::ffi_guard::MUTEX_GUARD_DROPS.load(Ordering::SeqCst),
            drops_before + 1,
            "MutexGuard::drop 必须恰好执行一次"
        );
        assert!(
            acquire_exclusive_mutex(&name, |e| panic!("创建测试互斥量失败: {e}")).is_some(),
            "释放后应可重新取得"
        );
    }
}
