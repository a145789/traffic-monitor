#![windows_subsystem = "windows"]

mod collector;
mod config;
mod ffi_guard;
mod power;
mod recovery;
mod renderer;
#[cfg(test)]
mod smoke;
mod state;
mod suspend;
mod tray;
mod update;
mod util;
mod window;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::UI::Input::Ime::ImmDisableIME;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetMessageW, IsWindow, KillTimer,
    MSG, PostMessageW, PostQuitMessage, RegisterWindowMessageW, SW_SHOWNORMAL, SetTimer,
    TranslateMessage, WM_CLOSE, WM_CONTEXTMENU, WM_CREATE, WM_DPICHANGED, WM_PAINT,
    WM_POWERBROADCAST, WM_SETTINGCHANGE, WM_TIMER, WM_WTSSESSION_CHANGE,
};
use windows::core::{PCWSTR, w};

use crate::collector::{
    collect_cpu, collect_memory, collect_network, shutdown_network_notifications,
};
use crate::config::{
    LOWORD_MASK, MAIN_EXIT_POLL_INTERVAL_MS, MAIN_EXIT_WAIT_TIMEOUT_MS, RELAUNCHED_BY_UPDATE_ARG,
    TIMER_ID_AUTO_UPDATE, TIMER_ID_CPU_MEM, TIMER_ID_FULLSCREEN, TIMER_ID_INIT_TRIM,
    TIMER_ID_NETWORK, TIMER_ID_REBUILD_RETRY, TIMER_ID_RECOVERY, TIMER_INTERVAL_INIT_TRIM,
    WATCHDOG_CLASS, WM_APP_TRAY, WM_USER_NETWORK_DISCONNECTED, WM_USER_NETWORK_RECONNECTED,
    WM_USER_QUIT_REQUEST, WM_USER_UPDATE_ACTION,
};
use crate::power::{
    register_power_notifications, register_session_notification, unregister_power_notifications,
    unregister_session_notification,
};
use crate::recovery::{
    arm_rebuild_retry, arm_recovery_timer, disarm_rebuild_retry, disarm_recovery_timer,
    ensure_recovery_timer, rebuild_retry_idle, recovery_tick, rollback_window_to_bitmap, sync_dpi,
};
use crate::renderer::Renderer;
use crate::state::{DPI_DIRTY, ENABLE_AUTO_UPDATE, MONITOR_FULLSCREEN, reset_network_backoff};
use crate::suspend::{
    check_fullscreen, handle_power_broadcast, handle_session_change, is_immersive_color_set,
    is_suspended, resync_monitoring_timers,
};
use crate::tray::{create_tray_icon, remove_tray_icon};
use crate::update::{
    acquire_update_mutex, defer_initial_auto_check, emit_protocol_line, init_cleanup_temp,
    install_handoff_main, load_auto_update_enabled, start_auto_check, subprocess_main,
};
use crate::util::{
    AtomicHwnd, current_process_is_elevated, diag, log_event, main_instance_exists, os_to_wide,
    refresh_debug_log_flag, set_low_memory_priority, show_error, to_wide, trim_working_set,
    wait_main_instance_appear, window_process_is_elevated,
};
use crate::window::{
    create_main_window, create_watchdog_window, embed_in_taskbar, invalidate_last_rect,
    invalidate_taskbar_cache, reembed_if_lost, register_watchdog_class, register_window_class,
    update_taskbar_position,
};

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
/// 当前主窗口句柄。Explorer 重启重建后更新；`None` 表示暂无主窗口。
static CURRENT_MAIN_HWND: AtomicHwnd = AtomicHwnd::new();
/// 退出请求是否已受理。`--quit` 可因超时重试或多次调用重复到达，
/// 退出序列（托盘清理 + `PostQuitMessage`）只应执行一次。
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 只读观测当前主窗口句柄（`#[cfg(test)]` 冒烟测试用）。
///
/// 写方：启动路径与 `rebuild_main_window`；读方：`live_main_hwnd` 与冒烟测试。
/// 收敛：重建间隙为 `None`，由看门狗退避重试收敛到新句柄。
#[cfg(test)]
pub(crate) fn current_main_hwnd() -> Option<HWND> {
    CURRENT_MAIN_HWND.load()
}

/// 启动参数一次性解析结果：`--quit` / `--check-update` / `--update-install` /
/// `--manual` / 更新拉起标记 / 父身份绑定（`--parent-pid` 与 `--parent-start`）/
/// 安装交接载荷（`--installer-path`、`--installer-hash`、`--app-exe`）。
///
/// 单一事实来源：`main()` 只扫描一次 `args_os`；优先级由 `main()` 开头的检查
/// 顺序钉死（`--quit` → `--check-update` → `--update-install`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CliArgs {
    quit: bool,
    check_update: bool,
    /// 安装交接副本模式：更新协调者以临时目录里的自身副本 re-exec，
    /// 携带下方三项载荷（见 `update::install_handoff_main`）。
    update_install: bool,
    manual: bool,
    relaunched_by_update: bool,
    /// 父进程 PID；缺失或非数字时保持 `None`，子进程据此退化为「无父可查」
    /// （恒视为父进程仍在），而不是按「父已退出」误杀手工调用。
    parent_pid: Option<u32>,
    /// 父进程创建时刻（`GetProcessTimes` 的 FILETIME）。只传 PID 不足以判定父身份：
    /// 长时间开机的机器上 PID 会被复用，必须靠创建时刻复核。
    parent_start: Option<u64>,
    /// 交接载荷：已校验安装包路径 / 期望 SHA-256（hex）/ 补拉起目标（主程序安装
    /// 路径）。用 `OsString` 承载：非 Unicode 可表示的路径必须原样保留，有损中转
    /// 会指向另一个路径。
    installer_path: Option<std::ffi::OsString>,
    installer_hash: Option<String>,
    app_exe: Option<std::ffi::OsString>,
}

/// 一次遍历解析启动参数；无关参数即使非 Unicode 也只被忽略，不 panic。
/// 比较为精确匹配：`--quit=1` 这类缀接形式判否；`--parent-pid` /
/// `--parent-start` / 交接载荷三参数取紧随其后的一个参数为值，值不合形状即缺席。
fn parse_cli_args(args: impl IntoIterator<Item = std::ffi::OsString>) -> CliArgs {
    use std::ffi::OsStr;
    let mut cli = CliArgs::default();
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        let s = arg.as_os_str();
        if s == OsStr::new("--quit") {
            cli.quit = true;
        } else if s == OsStr::new("--check-update") {
            cli.check_update = true;
        } else if s == OsStr::new(crate::config::UPDATE_INSTALL_ARG) {
            cli.update_install = true;
        } else if s == OsStr::new("--manual") {
            cli.manual = true;
        } else if s == OsStr::new(RELAUNCHED_BY_UPDATE_ARG) {
            cli.relaunched_by_update = true;
        } else if s == OsStr::new(crate::config::PARENT_PID_ARG) {
            cli.parent_pid = take_parent_value(&mut args);
        } else if s == OsStr::new(crate::config::PARENT_START_ARG) {
            cli.parent_start = take_parent_value(&mut args);
        } else if s == OsStr::new(crate::config::INSTALLER_PATH_ARG) {
            cli.installer_path = take_value_os(&mut args);
        } else if s == OsStr::new(crate::config::INSTALLER_HASH_ARG) {
            // 哈希是 ASCII hex，to_str 无损；与路径类载荷共用 take_value_os 的
            // 「标志形态候选值不消费」语义，不走十进制解析入口。
            cli.installer_hash =
                take_value_os(&mut args).and_then(|value| value.to_str().map(str::to_string));
        } else if s == OsStr::new(crate::config::APP_EXE_ARG) {
            cli.app_exe = take_value_os(&mut args);
        }
    }
    cli
}

/// 取当前标志紧随其后的一个参数值（`OsString`，不要求 UTF-8：路径可能含非 Unicode
/// 可表示字符，有损中转会指向另一个路径）。
///
/// 值不合形状（下一个参数本身是标志、或不存在）按缺席处理，且标志形态的候选值
/// **不消费**：否则 `--installer-path --app-exe x` 会吃掉 `--app-exe`（理由同
/// [`take_parent_value`]）。
fn take_value_os(
    args: &mut std::iter::Peekable<impl Iterator<Item = std::ffi::OsString>>,
) -> Option<std::ffi::OsString> {
    // 非 UTF-8 参数不可能以 ASCII 的 "--" 开头，按「非标志形态」消费是安全的。
    let flag_shaped = args
        .peek()
        .and_then(|next| next.to_str())
        .is_some_and(|text| text.starts_with("--"));
    if flag_shaped {
        return None;
    }
    args.next()
}

/// 取父身份参数紧随其后的十进制值。
///
/// 值不合形状（下一个参数本身是标志、非 UTF-8、或不是数字）一律按「参数缺席」处理，
/// 子进程据此退化为「无父可查」。标志形态的候选值**不消费**：否则 `--parent-pid
/// --manual` 会吃掉 `--manual`，静默改变本次调用的语义。
fn take_parent_value<T: std::str::FromStr>(
    args: &mut std::iter::Peekable<impl Iterator<Item = std::ffi::OsString>>,
) -> Option<T> {
    match args.peek().and_then(|next| next.to_str()) {
        Some(text) if !text.starts_with("--") => {}
        _ => return None,
    }
    // 值已确认是 UTF-8 且非标志形态，消费掉再解析；解析失败说明参数确实无效。
    args.next()?.to_str()?.parse().ok()
}

/// `--quit` 入口：把退出请求交给现存实例的看门狗窗口。
///
/// 必须查 `WATCHDOG_CLASS` 而不是 `WINDOW_CLASS`：主窗口嵌入任务栏后是 `WS_CHILD`
/// 跨进程子窗口，而 `FindWindowW` 只检索顶层窗口——查主窗口必然 miss，「消失轮询」
/// 也会立刻误判为已退出。看门狗是唯一全生命周期不重建的顶层窗口，既是检索锚点，
/// 也在重建间隙（主窗口不存在时）自行完成退出序列。
fn quit_existing_instance() {
    // WATCHDOG_CLASS 常量已含尾 NUL。
    let class_name: Vec<u16> = WATCHDOG_CLASS.encode_utf16().collect();
    let class_pcw = PCWSTR(class_name.as_ptr());
    // SAFETY: class_name 以 NUL 结尾，查询不存在的窗口时安全返回错误。
    let hwnd = unsafe { FindWindowW(class_pcw, PCWSTR(std::ptr::null())) };

    if let Ok(h) = hwnd
        && !h.is_invalid()
    {
        unsafe {
            let _ = PostMessageW(Some(h), WM_USER_QUIT_REQUEST, WPARAM(0), LPARAM(0));
        }
        // 轮询看门狗窗口消失即等价于进程退出：看门狗随进程结束而销毁，且不参与重建。
        // 超时/轮询与子进程 `wait_main_instance_gone` 共用同一对常量（都是「等主进程
        // 退净、上限 5 秒」，仅存在性探针不同）；`installer.iss` 的
        // GracefulWaitTimeoutMs 同量级。
        for _ in 0..(MAIN_EXIT_WAIT_TIMEOUT_MS / MAIN_EXIT_POLL_INTERVAL_MS) {
            std::thread::sleep(std::time::Duration::from_millis(MAIN_EXIT_POLL_INTERVAL_MS));
            let exist = unsafe { FindWindowW(class_pcw, PCWSTR(std::ptr::null())) };
            if exist.is_err() {
                break;
            }
        }
    }
}

/// 已提权实例的自去提权。返回 `true` 表示本进程必须退出（已接管，或本次本就是重复启动）。
/// high IL 下 UIPI 切断与 explorer 所有需要窗口消息的交互（TaskbarCreated、WM_SETTINGCHANGE、
/// `--quit` 的 PostMessageW），且该状态会**自续**（更新子进程继承提权 token），故这里做**无
/// 条件**自检（旧版 `[Run]` 拉起的实例没有 `RELAUNCHED_BY_UPDATE_ARG` 标记），调用位置刻意在
/// 单例锁**之前**——本进程尚未持锁，替代实例可直接拿到锁。
/// 中转只在「确定存在未提权 shell 可托付」时进行；失败或等不到接管时**继续以提权身份运行**。
fn de_elevate_self(relaunched_by_update: bool) -> bool {
    let elevated = match current_process_is_elevated() {
        Some(value) => value,
        None => {
            log_event!("完整性自检: 无法读取本进程令牌的提权状态，维持现状");
            return false;
        }
    };
    if !elevated {
        // 正向可观测点：由更新拉起且未提权，就是问题已修的现场证据（EnableDebugLog 下可见）。
        if relaunched_by_update {
            log_event!("完整性自检: 本次由更新拉起，未提权 (medium IL)");
        }
        return false;
    }
    // 已提权且已有实例在跑：本次是重复启动。先探一次单例互斥量再决定是否中转，
    // 否则会白拉一个注定按重复实例退出的替代实例（多一次进程创建与竞态窗口）。
    // 直接让位退出，与 `init_single_instance` 命中重复实例时一致。
    if main_instance_exists() {
        log_event!("自去提权: 已有实例在跑，本次为重复启动，直接让位退出");
        return true;
    }
    // 只有「存在未提权 shell 可托付」时才值得中转：若承载任务栏的 shell 自身也是
    // 提权的，中转不会降低完整性等级，还可能让替代实例继续提权启动并再次触发本函数
    // ——正是要避免的循环。
    let Some(taskbar) = crate::window::get_taskbar_hwnd() else {
        log_event!("自去提权: 本进程已提权，但没有正在运行的 shell 可中转，维持现状");
        return false;
    };
    if window_process_is_elevated(taskbar) != Some(false) {
        log_event!("自去提权: 承载任务栏的 shell 自身不是未提权进程，中转不会降级，维持现状");
        return false;
    }
    // 退出前必须确认替代实例真的接管（单例互斥量出现），而不是只看 ShellExecuteW 的返回值
    // ——后者只说明 shell 接受了请求。
    if relay_via_shell()
        && wait_main_instance_appear(MAIN_EXIT_WAIT_TIMEOUT_MS, MAIN_EXIT_POLL_INTERVAL_MS)
    {
        log_event!("自去提权: 本进程已提权，已经 explorer 中转拉起非提权实例并退出");
        return true;
    }
    log_event!("自去提权: 经 explorer 中转未成功接管，继续以提权身份运行");
    false
}

/// 经正在运行的 shell 以交互登录用户身份重新启动自己。
/// **不能**对自身直接 `ShellExecuteW("open", self)`：那会继承当前（提权）token。改传
/// `explorer.exe` + 自身路径：explorer 是单例，既有 shell（medium IL、交互登录用户）会代为
/// 启动目标。这依赖「交互登录用户 = 目标用户」，标准用户 + 管理员凭据提升时经 explorer 中转
/// 才能回到交互用户。代价：explorer 不转发参数，替代实例不带 `RELAUNCHED_BY_UPDATE_ARG`，本次
/// 丢失「推迟首个自动检查周期」的优惠（无更新时静默）。返回值只说明 shell 接受了请求；是否接管由调用方用互斥量判定。
fn relay_via_shell() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        log_event!("自去提权: 无法获取自身路径");
        return false;
    };
    let exe_wide = os_to_wide(exe.as_os_str());
    let explorer_wide = to_wide("explorer.exe");
    // 参数串按宽字符直接拼（不经 `String`）：路径可能含非 Unicode 可解码字符，
    // `display()` 的 U+FFFD 替换会指向另一个路径。引号必须有：默认安装目录含空格。
    let mut params: Vec<u16> = Vec::with_capacity(exe_wide.len() + 2);
    params.push(u16::from(b'"'));
    params.extend_from_slice(&exe_wide[..exe_wide.len() - 1]);
    params.push(u16::from(b'"'));
    params.push(0);
    // SAFETY: explorer_wide / params 两个缓冲均含尾 NUL，且在 ShellExecuteW 同步返回前存活。
    // 返回值为 HINSTANCE：>32 表示 shell 接受了请求（该 API 的返回值约定）。
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(explorer_wide.as_ptr()),
            PCWSTR(params.as_ptr()),
            None,
            SW_SHOWNORMAL,
        )
        .0 as isize
            > 32
    }
}

/// 获取单实例锁。已存在实例（重复启动）静默返回 None；锁创建本身失败弹框后返回
/// None。判重协议收口在 `util::acquire_exclusive_mutex`（全项目唯一的 `CreateMutexW`
/// 调用点），本函数只保留「创建失败＝致命，弹框后退出」。
fn init_single_instance() -> Option<crate::ffi_guard::MutexGuard> {
    crate::util::acquire_exclusive_mutex(crate::config::MUTEX_NAME, |_e| {
        // 这一支到不了「已有实例」的情况（那支静默返回 None），文案不能写成
        // 「程序已在运行」；「互斥量」是实现名词，换成人话。
        show_error("无法启动程序：创建单例锁失败，请重新启动程序；若反复出现请重启系统");
    })
}

fn main() {
    let cli = parse_cli_args(std::env::args_os().skip(1));
    if cli.quit {
        quit_existing_instance();
        return;
    }

    // 必须在单例 Mutex 之前拦截 --check-update，否则子进程会被当作重复实例退出。
    if cli.check_update {
        // 调试日志开关要在第一处可能写日志的调用之前加载：互斥量创建失败只在这里留痕，
        // 否则「更新总是 BUSY」在 debug.log 里查不到原因。后续加载幂等。
        refresh_debug_log_flag();

        // 跨进程更新互斥：同一会话内只允许一个更新子进程。位置必须在单例 Mutex
        // 之前——本路径刻意不持有单例锁。guard 须活到进程结束：它是「本进程是唯一
        // 更新者」的存活证明。
        let Some(_update_mutex) = acquire_update_mutex() else {
            // 另一处更新子进程仍在跑（或互斥量创建失败）：BUSY 是「有效动作但非成功
            // 完成」的协议行，父侧据此不把这次结果记成成功检查（冷却不推进）。
            //
            // 写入结果**刻意**忽略：与 EXIT_MAIN 必须把写入结果传播给 R2 分支不同，
            // 这条行发不出去时父进程多半也已消失。
            let _ = emit_protocol_line("BUSY");
            // 同样刻意不给用户任何提示（取舍见 update::update_check_worker）：手工
            // `--check-update --manual` 必须立即静默退出，自动检查必须静默；改由本子
            // 进程弹框会把父进程更新线程阻塞到框被点掉，框还可能成为孤儿。
            std::process::exit(0);
        };
        std::process::exit(subprocess_main(
            cli.manual,
            cli.parent_pid,
            cli.parent_start,
        ));
    }

    // 必须在单例 Mutex 之前拦截 --update-install（与 --check-update 同一位置）：
    // 交接副本刻意不持有单例锁——否则安装器 [Run] 拉起的新实例会被单例门误判为
    // 重复实例退出，装完的组件就没了。
    if cli.update_install {
        // 调试日志开关要在第一处可能写日志的调用之前加载（再次加载幂等）。
        refresh_debug_log_flag();

        // 跨进程更新互斥不在这里申请：协调者此刻多半仍持有它，提前申请只会拿到
        // 「已被占用」。install_handoff_main 等到「协调者已退出」之后再申请，那时确定可得。
        std::process::exit(install_handoff_main(
            cli.installer_path,
            cli.installer_hash,
            cli.app_exe,
            cli.parent_pid,
            cli.parent_start,
        ));
    }

    // 调试日志开关要在第一处可能写日志的调用之前加载：自去提权的自检结论只落在日志里
    // （见 `de_elevate_self`）。主进程只在本入口加载一次。
    refresh_debug_log_flag();

    // 自去提权必须早于单例锁与任何窗口创建：否则本进程已持有互斥量，替代实例会撞上
    // 「重复实例静默退出」，结果是两个都退、组件反而没了（时序理由见 `de_elevate_self`）。
    if de_elevate_self(cli.relaunched_by_update) {
        return;
    }

    // guard 必须活到消息循环结束：它是单例互斥量的存活证明，提前 drop 会让
    // 第二个实例通过 CreateMutexW 拦截。绑定留在 main 栈帧上。
    let _mutex_guard = match init_single_instance() {
        Some(guard) => guard,
        None => return,
    };

    // 主进程常驻期间保持低内存优先级：内存紧张时 OS 优先回收本进程页面，
    // 不影响 CPU 调度；EcoQoS 仍只用于 --check-update 子进程。
    set_low_memory_priority();

    // 首个顶层窗口创建前禁用进程 IME，避免更新弹窗焦点回落触发第三方 TSF 常驻。
    // SAFETY: ImmDisableIME(u32::MAX) 仅改本进程输入法状态；须在 CreateWindowExW 前调用。
    unsafe {
        let _ = ImmDisableIME(u32::MAX);
    }

    if let Err(e) = register_window_class() {
        show_error(&e);
        return;
    }

    if let Err(e) = register_watchdog_class() {
        show_error(&e);
        return;
    }

    // RegisterWindowMessageW 失败返回 0；看门狗过程用 `tcm != 0 && msg == tcm` 防御。
    // 必须在看门狗窗口创建前注册，保证其能收到首次 TaskbarCreated 广播。
    let taskbar_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    if taskbar_msg == 0 {
        // SAFETY: 紧随 RegisterWindowMessageW，未插入其他可改写 last-error 的调用。
        // 勿改为读返回的 Err：该 API 返回 u32 且以 0 表示失败，没有 Err 可取。
        let last = unsafe { GetLastError() };
        show_error(&format!("注册 TaskbarCreated 消息失败: 0x{:08X}", last.0));
    }
    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::Release);

    let watchdog = match create_watchdog_window() {
        Ok(h) => h,
        Err(e) => {
            show_error(&e);
            return;
        }
    };
    arm_recovery_timer(watchdog);

    let hwnd = match create_main_window() {
        Ok(h) => h,
        Err(e) => {
            show_error(&e);
            return;
        }
    };
    CURRENT_MAIN_HWND.store(hwnd);

    register_power_notifications(hwnd);

    // 嵌入失败不中止启动：此处先完成托盘/定时器等其余常驻功能，避免留下零定时器的
    // 活窗口；失败后由全屏检测定时器上的 reembed_if_lost 静默重试到成功为止。
    if let Err(e) = embed_in_taskbar(hwnd) {
        show_error(&format!(
            "嵌入任务栏失败: {e}。请确认 explorer.exe 正在运行。"
        ));
    }

    let auto_update = load_auto_update_enabled();
    ENABLE_AUTO_UPDATE.store(auto_update, Ordering::Relaxed);

    match Renderer::new() {
        Ok(r) => renderer::set_renderer(r),
        Err(e) => {
            show_error(&format!("初始化渲染器失败: {e}"));
            return;
        }
    }

    if !bind_display_and_timers(hwnd) {
        show_error("创建监测定时器失败");
        // 启动失败早退同样要归还已建资源：否则任务栏会留下悬空托盘图标直到进程退出，
        // 渲染器持有的 GDI 资源也不会提前归还。
        remove_tray_icon();
        renderer::take_renderer();
        return;
    }

    register_session_notification(hwnd);

    init_cleanup_temp();
    // 更新流程 relaunch 拉起的进程（安装器已收场后重新拉起，无论装成没装成；
    // 以及 UAC 取消、安装器启动失败）：推迟首个自动检查周期，避免刚决策过
    // 同一版本又立刻弹一次确认框。
    if cli.relaunched_by_update {
        defer_initial_auto_check();
    }
    start_auto_check();

    // 一次性定时器：到时后 trim 初始化冷页；ID 99 不与监测定时器冲突。
    unsafe {
        let _ = SetTimer(
            Some(hwnd),
            TIMER_ID_INIT_TRIM,
            TIMER_INTERVAL_INIT_TRIM,
            None,
        );
    }

    run_message_loop();

    // 注销须针对当前主窗口：Explorer 重启重建后原局部 hwnd 已陈旧。会话通知经状态位
    // 取当前注册句柄，重建路径已注销过的旧注册不会重复发；电源/显示器订阅同理。
    unregister_session_notification();
    unregister_power_notifications();
    // 接口变更通知在消息循环内按需注册；退出时在 UI 线程配对取消（不得从回调内取消）。
    shutdown_network_notifications();

    renderer::take_renderer();
}

/// 主消息循环。`GetMessageW`：>0 有消息；0 收到 WM_QUIT；-1 致命错误须退出。
fn run_message_loop() {
    let mut msg = MSG::default();
    unsafe {
        loop {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                0 => break,
                -1 => {
                    // 勿改为读返回的 Err：GetMessageW 返回 BOOL，失败以 -1 表达，没有 Err 可取。
                    let last = GetLastError();
                    show_error(&format!("消息循环 GetMessageW 致命错误: 0x{:08X}", last.0));
                    break;
                }
                _ => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
}

/// 启动与 Explorer 重建共用的资源绑定尾段：托盘图标 → 渲染参数 → 窗口失效
/// → 监测定时器。两条生命周期路径共用唯一实现，失败文案由调用方报告。
fn bind_display_and_timers(hwnd: HWND) -> bool {
    // 托盘为 best-effort：失败不阻断监测主功能，由 diag 留痕。
    if !create_tray_icon(hwnd) {
        diag!("绑定显示与定时器: 托盘图标创建失败，本会话无图标");
        log_event!("绑定显示与定时器: 托盘图标创建失败，本会话无图标");
    }

    let mut dpi_ok = true;
    renderer::with_renderer(|r| {
        dpi_ok = r.update_dpi(hwnd);
        r.update_text_color();
    });
    if !dpi_ok {
        // 立即把窗口拉回渲染器维持的旧尺寸（「窗口 == 位图」必须始终成立），并把
        // 失败登记为脏位：把窗口几何与位图一起推到新 DPI 的提交动作归恢复调度器的
        // DPI 事务（`recovery::recover_dpi`）——只靠本次回滚永远等不到那次提交。
        rollback_window_to_bitmap(hwnd);
        DPI_DIRTY.store(true, Ordering::Release);
    }

    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }

    // 核心定时器任一失败即登记缺失集合，由恢复调度器只增不删地补建。
    resync_monitoring_timers(hwnd).is_empty()
}

/// Explorer 重启后的主窗口完整重建。
///
/// 不变量：任务栏销毁会级联销毁嵌入其中的跨进程子窗口（旧主窗口已死），且
/// TaskbarCreated 只投递顶层窗口——重建只能由看门狗触发，禁止把该处理挂回主窗口
/// 过程。所有绑定在旧 hwnd 上的资源（电源/会话通知、托盘、定时器）必须逐一重绑到
/// 新 hwnd；网络采样由 WM_TIMER tick 携带的 hwnd 直接投递，无需重绑。
fn rebuild_main_window(watchdog: HWND) {
    invalidate_taskbar_cache();

    // 注销必须全部发生在 DestroyWindow 之前：会话通知与三类电源/显示器订阅都绑定
    // 旧 hwnd，窗口销毁后句柄失效，那时再注销已无意义（且会留下悬空注册）。
    unregister_session_notification();
    unregister_power_notifications();

    let old = CURRENT_MAIN_HWND.take();
    if let Some(old_hwnd) = old {
        // SAFETY: 主窗口与看门狗同在 UI 线程创建；IsWindow 过滤陈旧句柄后销毁安全。
        if unsafe { IsWindow(Some(old_hwnd)) }.as_bool() {
            unsafe {
                let _ = DestroyWindow(old_hwnd);
            }
        }
    }

    let hwnd = match create_main_window() {
        Ok(h) => h,
        Err(e) => {
            // 重建失败不能就此收手：CURRENT_MAIN_HWND 已归零、托盘与定时器全无，而
            // TaskbarCreated 不会有第二轮广播。转为看门狗上的退避重试直到成功；只有
            // 失败序列的首次提示用户，后续重试静默（否则退化成弹窗风暴）。判据须在
            // 武装之前读取：武装会改写重试间隔（属主在 `recovery`）。
            if rebuild_retry_idle() {
                show_error(&format!("Explorer 重启后重建主窗口失败: {e}"));
            }
            arm_rebuild_retry(watchdog);
            return;
        }
    };
    disarm_rebuild_retry(watchdog);
    CURRENT_MAIN_HWND.store(hwnd);
    // 新窗口必须从「无位置缓存」开始：LAST_RECT 已提到模块作用域，重建期间新旧
    // 句柄会共享同一份缓存，不失效会让新窗口继承旧句柄的矩形而跳过首次定位。
    invalidate_last_rect();

    register_power_notifications(hwnd);
    register_session_notification(hwnd);

    remove_tray_icon();

    // 嵌入失败同样不中止恢复：托盘与定时器必须重建，嵌入由 reembed_if_lost 周期兜底
    // ——TaskbarCreated 每次任务栏创建只广播一次，不会再来第二轮。
    if let Err(e) = embed_in_taskbar(hwnd) {
        show_error(&format!("Explorer 重启后嵌入任务栏失败: {e}"));
    }

    if !bind_display_and_timers(hwnd) {
        show_error("Explorer 重启后恢复监测定时器失败");
    }
}

/// 当前有效的主窗口句柄；无主窗口（重建间隙）或句柄已失效时返回 None。
///
/// 所有跨消息/跨线程的控制动作都必须经此校验后使用句柄：任何快照下来的旧句柄都
/// 可能在 Explorer 重建后指向已销毁的窗口，向它投递消息会静默丢失。
pub(crate) fn live_main_hwnd() -> Option<HWND> {
    let hwnd = CURRENT_MAIN_HWND.load()?;
    // SAFETY: IsWindow 是纯查询，对陈旧句柄安全返回布尔，不解引用任何用户内存。
    unsafe { IsWindow(Some(hwnd)) }.as_bool().then_some(hwnd)
}

/// 退出请求的幂等门：`flag` 由 false 翻到 true 的那一次才是真正的执行者。
fn claim_exit_request(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::AcqRel)
}

/// 退出序列：清理托盘并结束消息循环。全仓唯一的退出收尾实现。
/// 幂等门收口在此：`EXIT_REQUESTED` 由 false 翻到 true 的那一次才执行。主窗口过程的 `WM_CLOSE`
/// （托盘菜单「退出」）、看门狗的退出请求与更新交接三个入口共用这一份实现，「退出序列只执行
/// 一次」因此是代码事实。
/// 看门狗**直接执行**退出序列而不转发给主窗口：转发只能确认「消息已入队」，而 Explorer 崩溃
/// 会由 OS 级联销毁主窗口、队列里那条消息随之消失。直接执行让幂等门恰好对应「退出序列已执行」这一不可逆事实，不存在「已置位却没退成」的失效窗口。
pub(crate) fn begin_exit() {
    if !claim_exit_request(&EXIT_REQUESTED) {
        return;
    }
    remove_tray_icon();
    // SAFETY: 三个入口（主窗口过程、看门狗过程、更新交接）都运行在 UI 消息
    // 循环所属线程上，PostQuitMessage 向该线程队列投递 WM_QUIT。
    unsafe {
        PostQuitMessage(0);
    }
}

/// 看门狗完成退出序列：先撤销重建重试与恢复调度（退出在即，留着只会在 WM_QUIT
/// 被处理前再造孤儿窗口或再跑一轮恢复动作），再执行退出序列。
fn finish_exit_from_watchdog(watchdog: HWND) {
    disarm_rebuild_retry(watchdog);
    disarm_recovery_timer(watchdog);
    begin_exit();
}

/// 主题（浅色/深色）变更的共享处理：重算文字颜色并整幅重绘。
///
/// 两个窗口过程共用：主窗口分支只在启动后、嵌入任务栏之前可达（`SetParent` 之后它
/// 是 `WS_CHILD`，收不到 `HWND_BROADCAST`），看门狗分支是嵌入后的常驻路径。启动后
/// 到嵌入前两者同为顶层，同一次广播会各处理一次——两次处理都是幂等的，代价只是一次
/// 多余重绘，因此不需要为去重引入新状态。
fn apply_theme_change(hwnd: HWND) {
    renderer::with_renderer(|r| r.update_text_color());
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// 看门狗收到主题广播后把重绘落到当前主窗口；重建间隙无主窗口则无事可做。
fn apply_theme_change_to_main() {
    if let Some(hwnd) = live_main_hwnd() {
        apply_theme_change(hwnd);
    }
}

pub extern "system" fn watchdog_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tcm = TASKBAR_CREATED_MSG.load(Ordering::Acquire);
    if tcm != 0 && msg == tcm {
        rebuild_main_window(hwnd);
        return LRESULT(0);
    }

    match msg {
        WM_USER_QUIT_REQUEST => {
            finish_exit_from_watchdog(hwnd);
            LRESULT(0)
        }

        // 更新交接（子进程读到 EXIT_MAIN 后投递）：看门狗直接执行收尾语义。
        //
        // 不转发给主窗口：转发成功只代表消息已入队，检查/下载/确认弹窗期间若发生
        // Explorer 重建，消息会随旧主窗口消失，UPDATE_IN_PROGRESS 无人复位，后续所有
        // 检查被挡到进程重启。看门狗与主窗口同属 UI 消息循环线程，线程前提不变。
        WM_USER_UPDATE_ACTION => {
            crate::update::handle_update_action();
            LRESULT(0)
        }

        WM_TIMER if wparam.0 == TIMER_ID_REBUILD_RETRY => {
            // 重建间隙里主窗口不存在，本 tick 可能是唯一还活着的周期入口：顺带补齐恢复调度武装。
            ensure_recovery_timer();
            rebuild_main_window(hwnd);
            LRESULT(0)
        }

        // 恢复调度 tick（DPI 事务 / 补建缺失定时器 / 挂起位自愈）。挂起态与全屏态
        // 下监测定时器集合可能全空，这个 tick 是唯一仍存在的周期入口。
        WM_TIMER if wparam.0 == TIMER_ID_RECOVERY => {
            recovery_tick(hwnd);
            LRESULT(0)
        }

        WM_SETTINGCHANGE => {
            // SAFETY: OS 保证 lparam 指向 NUL 结尾宽字符串（或 null）。
            if unsafe { is_immersive_color_set(lparam) } {
                apply_theme_change_to_main();
            }
            // 显示设置（分辨率/缩放）变更同样走这条顶层广播。主窗口嵌入后是 explorer 的
            // 跨进程子窗口，收不到广播、也收不到 WM_DPICHANGED——这里是它唯一「立刻」
            // 得知缩放变化的通道；周期 tick 的 DPI 探针是兜底。
            if let Some(hwnd) = live_main_hwnd() {
                sync_dpi(hwnd);
            }
            LRESULT(0)
        }

        // 看门狗是常驻顶层窗口，DPI 变化时可能收到本消息（隐藏窗口是否收到由 OS 决定，
        // 只是加速通道，不能当唯一入口）。主窗口自身是跨进程子窗口，这条消息到不了它。
        WM_DPICHANGED => {
            if let Some(hwnd) = live_main_hwnd() {
                sync_dpi(hwnd);
            }
            LRESULT(0)
        }

        // 看门狗没有 UI 也不参与重建，任何 WM_CLOSE 都只能是误发；让它被销毁
        // 等于永久失去 TaskbarCreated 接收者与退出/更新入口。
        WM_CLOSE => LRESULT(0),

        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn handle_timer(hwnd: HWND, wparam: WPARAM) -> LRESULT {
    // 只要主窗口还有任何一个周期 tick 在跑，就顺带把恢复调度 tick 的武装状态补齐
    // （已武装时是空操作）；否则启动期一次 `SetTimer` 失败会永久摘掉整条恢复路径。
    ensure_recovery_timer();
    match wparam.0 {
        TIMER_ID_INIT_TRIM => {
            trim_working_set();
            unsafe {
                KillTimer(Some(hwnd), TIMER_ID_INIT_TRIM).ok();
            }
        }
        TIMER_ID_FULLSCREEN => {
            if !is_suspended() {
                // DPI 探针：嵌入后主窗口是任务栏的跨进程子窗口，收不到 WM_DPICHANGED，
                // 显示设置变更只能靠周期探针发现并成对提交位图与几何。放在挂起门内：
                // 挂起期间组件不可见，恢复后由 resync 重建的 tick 补上。
                sync_dpi(hwnd);
                // 常驻 tick（三种非挂起状态下都存在）兼作嵌入自愈：嵌入失败后
                // TaskbarCreated 不会再来，只能靠这里静默重试；重嵌入成功必须重绘，
                // 否则刚恢复可见的分层窗口仍是空白画布。
                if reembed_if_lost(hwnd) {
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                check_fullscreen(hwnd);
            }
        }
        TIMER_ID_NETWORK => {
            if !is_suspended() && !MONITOR_FULLSCREEN.load(Ordering::Acquire) {
                // 1 Hz 的 DPI 探针是嵌入后缩放变化的主收敛路径。必须在定位之前跑：
                // 它成功后位图与几何已一致，随后的定位才允许改尺寸。
                sync_dpi(hwnd);
                // 任务栏通知区域变化时，即使数值不变也必须刷新新位置的画布。
                let position_changed = update_taskbar_position(hwnd);
                collect_network(hwnd);
                if position_changed {
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                } else {
                    renderer::invalidate_if_values_changed(hwnd);
                }
            }
        }
        TIMER_ID_CPU_MEM => {
            if !is_suspended() && !MONITOR_FULLSCREEN.load(Ordering::Acquire) {
                collect_cpu();
                collect_memory();
                renderer::invalidate_if_values_changed(hwnd);
            }
        }
        TIMER_ID_AUTO_UPDATE => {
            let active = !is_suspended() && !MONITOR_FULLSCREEN.load(Ordering::Acquire);
            if active {
                start_auto_check();
            }
        }
        _ => {}
    }
    LRESULT(0)
}

pub extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => LRESULT(0),

        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: BeginPaint/EndPaint 必须配对。
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            renderer::with_renderer(|r| r.render(hdc));
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }

        WM_TIMER => handle_timer(hwnd, wparam),

        WM_USER_NETWORK_DISCONNECTED => {
            resync_monitoring_timers(hwnd);
            LRESULT(0)
        }

        WM_USER_NETWORK_RECONNECTED => {
            reset_network_backoff();
            resync_monitoring_timers(hwnd);
            start_auto_check();
            LRESULT(0)
        }

        WM_SETTINGCHANGE => {
            // 只在启动后、嵌入任务栏之前的顶层窗口期可达；嵌入后由看门狗接收顶层广播
            // 再落到本窗口（见 watchdog_wnd_proc）。
            // SAFETY: OS 保证 lparam 指向 NUL 结尾宽字符串（或 null）。
            if unsafe { is_immersive_color_set(lparam) } {
                apply_theme_change(hwnd);
            }
            // 显示设置变更同样经 WM_SETTINGCHANGE 广播到达：不区分具体设置项，DPI 探针
            // 是廉价空操作，只在真的变了时重建。
            sync_dpi(hwnd);
            LRESULT(0)
        }

        WM_DPICHANGED => {
            // 顶层窗口期（启动后、嵌入任务栏之前）由本分支处理。嵌入后主窗口是 explorer 的跨进程子窗口，
            // OS 只把本消息投递给顶层窗口——改由周期 tick 的 DPI 探针与看门狗的广播转发接管（见
            // `handle_timer` 与 `watchdog_wnd_proc`）。
            // 返回 false 有两种含义：有效 DPI 未变（无需提交）或事务失败（脏位保持置位，由周期探针
            // 与恢复调度器继续重试）。两种情况都不弹框——DPI 变更本身就是重排，跨屏拖动时连环弹窗
            // 比错版更糟。
            sync_dpi(hwnd);
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }

        // 三类电源/会话通知的投递方式不同，处理器都必须留在主窗口侧：
        // - `PBT_POWERSETTINGCHANGE` 由 `RegisterPowerSettingNotification` 定向到注册 HWND，嵌入为跨进程子窗口后仍直达；
        // - APM 事件是**顶层广播**，嵌入后收不到，靠 `RegisterSuspendResumeNotification` 的定向
        //   订阅才在子窗口上可达（见 `power::register_power_notifications`）；
        // - `WM_WTSSESSION_CHANGE` 由 `WTSRegisterSessionNotification` 定向到本窗口；共同理由：处理器会
        //   把 hwnd 交给 `sync_monitoring_timers`——监测定时器住在主 hwnd 上。
        WM_POWERBROADCAST => handle_power_broadcast(hwnd, wparam, lparam),

        WM_WTSSESSION_CHANGE => handle_session_change(hwnd, wparam),

        WM_CLOSE => {
            begin_exit();
            LRESULT(0)
        }

        WM_APP_TRAY => {
            let event = (lparam.0 as u32) & LOWORD_MASK;
            if event == WM_CONTEXTMENU {
                tray::show_context_menu(hwnd);
            }
            LRESULT(0)
        }

        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    //! 看门狗控制入口的语义测试：只覆盖纯判定与句柄校验，不创建真实窗口。
    //! 恢复能力表（托盘/会话通知补做失败路径）的用例随其实现搬到 `crate::recovery`。

    use super::{CURRENT_MAIN_HWND, claim_exit_request, live_main_hwnd, parse_cli_args};

    #[test]
    fn quit_coexists_with_check_update_both_parsed() {
        // 该组合走退出分支是 main() 先检查 quit 的代码顺序保证的，
        // 本测试只钉死解析结果（两标记同为真），不证明分支优先级。
        let cli = parse_cli_args(
            ["--quit", "--check-update", "--manual"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        assert!(cli.quit, "--quit 应被识别");
        assert!(cli.check_update, "--check-update 应被识别");
        assert!(cli.manual, "--manual 应被识别");
        assert!(!cli.relaunched_by_update);
    }

    #[test]
    fn cli_args_require_exact_match() {
        // 缀接形式与旧 `==` 语义一致判否：精确匹配才算数（父身份参数连同其值一并判否）。
        let cli = parse_cli_args(
            [
                "--quit=1",
                "--check-update=1",
                "--update-install=1",
                "--manual=1",
                "--relaunched-by-update=1",
                "--parent-pid=1",
                "--parent-start=2",
                "--installer-path=1",
                "--installer-hash=1",
                "--app-exe=1",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
        );
        assert_eq!(
            cli,
            super::CliArgs {
                quit: false,
                check_update: false,
                update_install: false,
                manual: false,
                relaunched_by_update: false,
                parent_pid: None,
                parent_start: None,
                installer_path: None,
                installer_hash: None,
                app_exe: None,
            }
        );
    }

    #[test]
    fn cli_args_parse_install_handoff_payload() {
        let cli = parse_cli_args(
            [
                "--update-install",
                "--installer-path",
                "C:\\Program Files\\Traffic Monitor\\TrafficMonitor-Setup-1.7.2.exe",
                "--installer-hash",
                "abc123",
                "--app-exe",
                "C:\\Program Files\\Traffic Monitor\\traffic-monitor.exe",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
        );
        assert!(cli.update_install);
        assert_eq!(
            cli.installer_path.as_deref(),
            Some(std::ffi::OsStr::new(
                "C:\\Program Files\\Traffic Monitor\\TrafficMonitor-Setup-1.7.2.exe"
            ))
        );
        assert_eq!(cli.installer_hash.as_deref(), Some("abc123"));
        assert_eq!(
            cli.app_exe.as_deref(),
            Some(std::ffi::OsStr::new(
                "C:\\Program Files\\Traffic Monitor\\traffic-monitor.exe"
            ))
        );
    }

    #[test]
    fn cli_args_handoff_payload_degrades_without_consuming_flags() {
        // 值位置出现标志形态时不吞掉后续标志：--installer-path 按缺席处理，
        // --installer-hash 仍取到它自己的值（与父身份参数同一约定）。
        let cli = parse_cli_args(
            [
                "--update-install",
                "--installer-path",
                "--installer-hash",
                "abc123",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
        );
        assert!(cli.update_install);
        assert_eq!(cli.installer_path, None);
        assert_eq!(cli.installer_hash.as_deref(), Some("abc123"));
        assert_eq!(cli.app_exe, None);
    }

    #[test]
    fn cli_args_handoff_paths_survive_non_utf8_values() {
        use std::os::windows::ffi::OsStringExt;
        // 路径载荷不要求 UTF-8 可解码：非 UTF-8 的路径必须以 OsString 原样保留，
        // 走 to_string 的有损中转会替换成 U+FFFD 从而指向另一个路径。
        let non_utf8 = std::ffi::OsString::from_wide(&[0xD800u16]);
        let cli = parse_cli_args([
            std::ffi::OsString::from("--update-install"),
            std::ffi::OsString::from("--installer-path"),
            non_utf8.clone(),
            std::ffi::OsString::from("--app-exe"),
            std::ffi::OsString::from("C:\\app.exe"),
        ]);
        assert!(cli.update_install);
        assert_eq!(cli.installer_path, Some(non_utf8));
        assert_eq!(
            cli.app_exe.as_deref(),
            Some(std::ffi::OsStr::new("C:\\app.exe"))
        );
    }

    #[test]
    fn cli_args_parse_parent_identity_pair() {
        let cli = parse_cli_args(
            [
                "--check-update",
                "--parent-pid",
                "4242",
                "--parent-start",
                "133700000000000000",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
        );
        assert!(cli.check_update);
        assert_eq!(cli.parent_pid, Some(4242));
        assert_eq!(cli.parent_start, Some(133700000000000000));
    }

    #[test]
    fn cli_args_degrade_when_parent_identity_is_incomplete_or_invalid() {
        // 值缺失/非数字 ⇒ 保持 None（探针退化为「无父可查」），
        // 绝不能把残缺参数当成「父已退出」：那会误杀手工 `--check-update --manual`。
        let cli = parse_cli_args(
            ["--parent-pid", "--parent-start", "abc", "--manual"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        assert_eq!(cli.parent_pid, None);
        assert_eq!(cli.parent_start, None);
        assert!(cli.manual);

        // 只有一个参数（另一半缺席）同样退化。
        let cli = parse_cli_args(
            ["--parent-start", "42"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        assert_eq!(cli.parent_pid, None);
        assert_eq!(cli.parent_start, Some(42));
    }

    #[test]
    fn cli_args_do_not_swallow_a_following_flag_as_parent_value() {
        // 残缺命令行（手打）：值位置的参数本身是标志时不得被吞掉，
        // 否则 `--parent-pid --manual` 会静默把手动标记丢掉。
        let cli = parse_cli_args(
            ["--check-update", "--parent-pid", "--manual"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        assert_eq!(cli.parent_pid, None, "标志形态的候选值必须按缺席处理");
        assert!(cli.manual, "--manual 必须仍被解析为标志");
        assert!(cli.check_update);
    }

    #[test]
    fn cli_args_parses_each_flag_and_ignores_unknown() {
        use std::os::windows::ffi::OsStringExt;
        // 逐个标记：单个参数应只点亮对应位。
        let cli = parse_cli_args([std::ffi::OsString::from("--quit")]);
        assert!(cli.quit && !cli.check_update && !cli.manual && !cli.relaunched_by_update);
        // 未知参数与非 Unicode 参数只被忽略，不 panic。
        let cli = parse_cli_args(
            ["--unknown", crate::config::RELAUNCHED_BY_UPDATE_ARG]
                .into_iter()
                .map(std::ffi::OsString::from)
                .chain(std::iter::once(std::ffi::OsString::from_wide(&[0xD800u16]))),
        );
        assert!(!cli.quit && !cli.check_update && !cli.manual && cli.relaunched_by_update);
    }

    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn exit_request_gate_accepts_only_first_request() {
        // --quit 可能因轮询/重试重复投递：只有第一次请求执行退出序列，
        // 后续请求必须被幂等门吞掉（不重复清理托盘、不重复 PostQuitMessage）。
        let gate = AtomicBool::new(false);
        assert!(claim_exit_request(&gate), "首次请求应执行退出序列");
        assert!(!claim_exit_request(&gate), "重复请求应被吞掉");
        assert!(!claim_exit_request(&gate), "第三次仍应被吞掉");
        assert!(gate.load(Ordering::Acquire));
    }

    #[test]
    fn stale_main_hwnd_is_rejected() {
        // 模拟 Explorer 重建后残留的旧句柄：IsWindow 必须否决它，使需要向当前主窗口
        // 投递主题/重绘等动作的路径跳过失效目标，而不是把消息投给已销毁的窗口。
        CURRENT_MAIN_HWND.store_raw(0x0BAD_F00D);
        assert!(live_main_hwnd().is_none());

        // 重建间隙（CURRENT_MAIN_HWND 为空）同样没有可转发的目标。
        CURRENT_MAIN_HWND.clear();
        assert!(live_main_hwnd().is_none());
    }
}
