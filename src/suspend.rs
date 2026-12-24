//! 暂停/恢复、全屏与主题变更检测及定时器计划。
//! 挂起位自愈按原因强度分治（见 [`heal_stale_suspend`]）：`SYSTEM` 自证、`SESSION` 查探针、`MONITOR` 保守超长 TTL。

use std::cell::Cell;
use std::sync::atomic::Ordering;
use std::time::Instant;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Power::POWERBROADCAST_SETTING;
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory,
    WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::SystemServices::{GUID_CONSOLE_DISPLAY_STATE, GUID_MONITOR_POWER_ON};
use windows::Win32::UI::WindowsAndMessaging::{
    GetDesktopWindow, GetForegroundWindow, GetShellWindow, GetWindowRect, KillTimer,
    PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE, SetCoalescableTimer,
    WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows::core::PCWSTR;

use crate::collector::{reset_cpu_baseline, reset_network_baseline};
use crate::config::{
    BACKOFF_ZERO_THRESHOLD, CPU_MEM_INTERVAL, SUSPEND_MONITOR_TTL_SECS,
    TIMER_COALESCING_TOLERANCE_MS, TIMER_ID_AUTO_UPDATE, TIMER_ID_CPU_MEM, TIMER_ID_FULLSCREEN,
    TIMER_ID_NETWORK, TIMER_INTERVAL_AUTO_UPDATE, TIMER_INTERVAL_FULLSCREEN,
    TIMER_INTERVAL_NETWORK, TIMER_INTERVAL_NETWORK_BACKOFF,
};
use crate::state::{
    CONSECUTIVE_ZERO_COUNT, MONITOR_FULLSCREEN, SUSPEND_REASON_MONITOR, SUSPEND_REASON_SESSION,
    SUSPEND_REASON_SYSTEM, SUSPEND_REASONS, reset_network_backoff,
};
use crate::util::{diag, log_event, trim_working_set};
use crate::window::{get_taskbar_hwnd, invalidate_window};

thread_local! {
    /// `SUSPEND_REASON_MONITOR` 首次置位时刻（仅服务 MONITOR TTL，UI 线程读写）。
    /// 写：`suspend_system` 首次置位时记时，`resume_system` 清位；读：`monitor_suspended_secs`。
    /// 不变量：为 `Some` ⇒ 位当时已置位。
    static SUSPEND_SINCE: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub fn is_suspended() -> bool {
    SUSPEND_REASONS.is_suspended()
}

pub fn suspend_system(hwnd: HWND, reason: u32) {
    let previous = SUSPEND_REASONS.suspend(reason);
    // TTL 起点只记首次置位：重复置位若刷新起点，持续的重复通知会把 TTL 无限推后。
    if reason == SUSPEND_REASON_MONITOR && previous & SUSPEND_REASON_MONITOR == 0 {
        SUSPEND_SINCE.set(Some(Instant::now()));
    }
    // 进入挂起须清全屏位，防止恢复后 timer_plan 卡在「仅全屏检测」分支。
    MONITOR_FULLSCREEN.store(false, Ordering::Release);
    resync_monitoring_timers(hwnd);
    if previous == 0 {
        trim_working_set();
    }
}

pub fn resume_system(hwnd: HWND, reason: u32) {
    let previous = SUSPEND_REASONS.resume(reason);
    if should_apply_resume_side_effects(previous, reason) {
        if reason == SUSPEND_REASON_MONITOR {
            SUSPEND_SINCE.set(None);
        }
        if should_rebuild_baseline(previous, reason) {
            reset_network_baseline();
            reset_cpu_baseline();
        }
        reset_network_backoff();
        resync_monitoring_timers(hwnd);
        // 挂起期间分层窗口表面可能被丢弃，恢复后强制整幅重绘自愈陈旧画面。
        invalidate_window(hwnd);
    }
}

/// 仅当本次原因位原本已置位才执行恢复副作用（`previous` 为清除前位集），避免重复/无前驱通知重置定时器与退避计数。
fn should_apply_resume_side_effects(previous: u32, reason: u32) -> bool {
    previous & reason != 0
}

/// 仅构成真实 paused→running 边沿（`previous` 非空且清除后无剩余原因）时重建差分基线，防止多原因中途 resume 清空基线。
fn should_rebuild_baseline(previous: u32, reason: u32) -> bool {
    previous != 0 && previous & !reason == 0
}

pub fn handle_power_broadcast(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match wparam.0 as u32 {
        PBT_APMSUSPEND => suspend_system(hwnd, SUSPEND_REASON_SYSTEM),
        PBT_APMRESUMEAUTOMATIC => resume_system(hwnd, SUSPEND_REASON_SYSTEM),
        PBT_POWERSETTINGCHANGE => {
            // SAFETY: PBT_POWERSETTINGCHANGE 时 OS 保证 lparam 为 null 或指向有效结构。
            if let Some(setting) = unsafe { (lparam.0 as *const POWERBROADCAST_SETTING).as_ref() }
                && (setting.PowerSetting == GUID_MONITOR_POWER_ON
                    || setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE)
                && setting.DataLength >= 1
            {
                // 数值含义：0 表示显示器关闭，其余（点亮/变暗）都按「可用」处理。
                if setting.Data[0] != 0 {
                    resume_system(hwnd, SUSPEND_REASON_MONITOR);
                } else {
                    suspend_system(hwnd, SUSPEND_REASON_MONITOR);
                }
            }
        }
        _ => {}
    }
    LRESULT(0)
}

pub fn handle_session_change(hwnd: HWND, wparam: WPARAM) -> LRESULT {
    match wparam.0 as u32 {
        WTS_SESSION_LOCK => suspend_system(hwnd, SUSPEND_REASON_SESSION),
        WTS_SESSION_UNLOCK => resume_system(hwnd, SUSPEND_REASON_SESSION),
        _ => {}
    }
    LRESULT(0)
}

fn monitor_ttl_reached(elapsed_secs: u64) -> bool {
    elapsed_secs >= SUSPEND_MONITOR_TTL_SECS
}

/// 返回 `SUSPEND_REASON_MONITOR` 已置位秒数；若起点意外缺失则从此刻补记并返回 0（保守晚清）。
fn monitor_suspended_secs() -> u64 {
    let Some(start) = SUSPEND_SINCE.get() else {
        SUSPEND_SINCE.set(Some(Instant::now()));
        return 0;
    };
    start.elapsed().as_secs()
}

/// 查询会话锁状态探针（`WTSSessionInfoEx.SessionFlags`）；不可用返回 `None`（保持挂起位）。
/// 语义边界：报的是锁状态而非连接状态（快速用户切换/RDP 断连保留会话未实测）。
fn probe_session_unlocked() -> Option<bool> {
    let mut buffer = windows::core::PWSTR::null();
    let mut bytes = 0u32;
    // SAFETY: 成功时 OS 分配缓冲并通过出参给出指针与字节数，指针由紧随其后的
    // WTSFreeMemory 成对释放；失败时不分配，buffer 保持 null。
    unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )
        .ok()?;
    }
    let buffer = (!buffer.is_null()).then_some(buffer)?;
    let unlocked = if (bytes as usize) >= std::mem::size_of::<WTSINFOEXW>() {
        // SAFETY: 缓冲区已按 WTSINFOEXW 大小校验；`Level` 决定联合体的有效成员，
        // 只有 Level == 1 才读 WTSInfoExLevel1（否则该成员未初始化，不得求值）。
        unsafe {
            let info = &*buffer.0.cast::<WTSINFOEXW>();
            match info.Level {
                1 => Some(info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32),
                _ => None,
            }
        }
    } else {
        None
    };
    // SAFETY: buffer 来自上面成功的 WTSQuerySessionInformationW，只释放一次。
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    unlocked
}

/// 会话锁探针只有明确 `Some(true)` 才算已解锁；`None`/`false` 保持挂起位。
fn is_unlocked(probe: Option<bool>) -> bool {
    probe == Some(true)
}

/// 按原因真值源自愈陈旧挂起位（由恢复 tick 调用）：
/// `SYSTEM` 自证（能跑定时器即已唤醒）、`SESSION` 查探针、`MONITOR` 按超长 TTL。
/// 返回 true 表示本轮 TTL 清掉了 `MONITOR` 位（调用方须重武装显示器订阅）。
pub fn heal_stale_suspend(hwnd: HWND) -> bool {
    // 恢复 tick 上 SYSTEM 位必为陈旧（挂起的机器不跑定时器）；未置位时 resume 幂等早退。
    resume_system(hwnd, SUSPEND_REASON_SYSTEM);

    if SUSPEND_REASONS.is_set(SUSPEND_REASON_SESSION) && is_unlocked(probe_session_unlocked()) {
        resume_system(hwnd, SUSPEND_REASON_SESSION);
    }

    if SUSPEND_REASONS.is_set(SUSPEND_REASON_MONITOR)
        && monitor_ttl_reached(monitor_suspended_secs())
    {
        log_event!("显示器挂起位超过 {SUSPEND_MONITOR_TTL_SECS}s 未见点亮通知，按 TTL 清位");
        resume_system(hwnd, SUSPEND_REASON_MONITOR);
        return true;
    }

    false
}

#[derive(Debug, PartialEq, Eq)]
struct TimerPlan {
    fullscreen: bool,
    network_interval: Option<u32>,
    /// 监测类定时器（CPU/内存采样与自动更新）是否启用。
    active: bool,
}

fn timer_plan(suspended: bool, fullscreen: bool, network_backoff: bool) -> TimerPlan {
    let active = !suspended && !fullscreen;
    TimerPlan {
        fullscreen: !suspended,
        network_interval: active.then_some(if network_backoff {
            TIMER_INTERVAL_NETWORK_BACKOFF
        } else {
            TIMER_INTERVAL_NETWORK
        }),
        active,
    }
}

fn current_timer_plan() -> TimerPlan {
    timer_plan(
        is_suspended(),
        MONITOR_FULLSCREEN.load(Ordering::Acquire),
        CONSECUTIVE_ZERO_COUNT.load(Ordering::Relaxed) >= BACKOFF_ZERO_THRESHOLD,
    )
}

/// 核心定时器位；`CORE_TIMERS` 表每项带一位，`MissingTimers` 即这些位的并集。
const CORE_FULLSCREEN: u8 = 1 << 0;
const CORE_NETWORK: u8 = 1 << 1;
const CORE_CPU_MEM: u8 = 1 << 2;

/// 核心定时器定长表：`(位, 定时器 ID, 日志名)`。
const CORE_TIMERS: [(u8, usize, &str); 3] = [
    (CORE_FULLSCREEN, TIMER_ID_FULLSCREEN, "全屏检测定时器"),
    (CORE_NETWORK, TIMER_ID_NETWORK, "网络采样定时器"),
    (CORE_CPU_MEM, TIMER_ID_CPU_MEM, "CPU/内存采样定时器"),
];

/// 计划给该核心定时器的间隔；`None` 表示计划不要求它运行。
fn core_timer_interval(plan: &TimerPlan, bit: u8) -> Option<u32> {
    match bit {
        CORE_FULLSCREEN => plan.fullscreen.then_some(TIMER_INTERVAL_FULLSCREEN),
        CORE_NETWORK => plan.network_interval,
        CORE_CPU_MEM => plan.active.then_some(CPU_MEM_INTERVAL),
        _ => None,
    }
}

/// 上一轮 `sync_monitoring_timers` 未能创建的核心定时器瞬态集合（位集，位定义见 `CORE_*`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MissingTimers(u8);

impl MissingTimers {
    pub const EMPTY: Self = Self(0);

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

thread_local! {
    /// 最近一轮同步未建起的核心定时器集合；写：`register_missing_timers`（每次整体覆盖）；读：`retry_missing_timers`（UI 线程）。
    static MISSING_TIMERS: Cell<MissingTimers> = const { Cell::new(MissingTimers::EMPTY) };
}

/// 覆盖缺失集合；仅在集合变化且非空时记日志（防止周期重试刷屏）。
fn register_missing_timers(missing: MissingTimers) {
    let previous = MISSING_TIMERS.with(|c| c.replace(missing));
    if previous != missing && !missing.is_empty() {
        log_event!("监测定时器待补建集合: {missing:?}");
    }
}

/// 状态切换后的定时器同步入口：顺带补武装恢复 tick，执行同步并登记缺失集合。
pub fn resync_monitoring_timers(hwnd: HWND) -> MissingTimers {
    crate::recovery::ensure_recovery_timer();
    let missing = sync_monitoring_timers(hwnd);
    register_missing_timers(missing);
    missing
}

/// 仅补建「计划要求且当前缺失」的核心定时器（计划变更后不再要求的缺失项自动丢弃）。
fn pending_core_timers(
    plan: &TimerPlan,
    missing: MissingTimers,
) -> impl Iterator<Item = (u8, usize, u32, &'static str)> {
    CORE_TIMERS.into_iter().filter_map(move |(bit, id, label)| {
        if missing.0 & bit == 0 {
            return None;
        }
        core_timer_interval(plan, bit).map(|interval| (bit, id, interval, label))
    })
}

/// 仅补建缺失定时器，严禁 `KillTimer`（避免单点失败时反复重置健康定时器饿死采样）。
pub fn retry_missing_timers(hwnd: HWND) -> bool {
    let registered = MISSING_TIMERS.get();
    if registered.is_empty() {
        return true;
    }
    let plan = current_timer_plan();
    let mut still_missing = MissingTimers::EMPTY;
    for (bit, id, interval, _) in pending_core_timers(&plan, registered) {
        if !set_coalescable_timer(hwnd, id, interval) {
            diag!("恢复调度: 补建监测定时器({id}) 失败");
            still_missing.0 |= bit;
        }
    }
    register_missing_timers(still_missing);
    still_missing.is_empty()
}

/// 按当前状态「先杀后建」收敛全部定时器；返回缺失的核心定时器集合（自动更新为 best-effort）。
pub fn sync_monitoring_timers(hwnd: HWND) -> MissingTimers {
    let plan = current_timer_plan();

    // SAFETY: hwnd 是主窗口句柄；移除不存在的定时器只会返回错误，不会破坏状态。
    unsafe {
        for timer_id in [
            TIMER_ID_NETWORK,
            TIMER_ID_CPU_MEM,
            TIMER_ID_FULLSCREEN,
            TIMER_ID_AUTO_UPDATE,
        ] {
            KillTimer(Some(hwnd), timer_id).ok();
        }
    }

    let mut missing = MissingTimers::EMPTY;
    for (bit, id, label) in CORE_TIMERS {
        if let Some(interval) = core_timer_interval(&plan, bit)
            && !set_coalescable_timer(hwnd, id, interval)
        {
            missing.0 |= bit;
            diag!("同步监测定时器失败: {label}({id}) 未创建");
        }
    }

    if plan.active {
        let _ = set_coalescable_timer(hwnd, TIMER_ID_AUTO_UPDATE, TIMER_INTERVAL_AUTO_UPDATE);
    }

    missing
}

fn set_coalescable_timer(hwnd: HWND, timer_id: usize, interval: u32) -> bool {
    // SAFETY: hwnd 由当前 UI 线程拥有；定时器 ID/间隔为受控常量；不使用回调函数。
    unsafe {
        SetCoalescableTimer(
            Some(hwnd),
            timer_id,
            interval,
            None,
            TIMER_COALESCING_TOLERANCE_MS,
        ) != 0
    }
}

/// 全屏状态边沿收尾：离开全屏时重建差分基线并强制整幅重绘（同步定时器不动退避）。
fn on_fullscreen_edge(hwnd: HWND, was: bool, now: bool) {
    if was == now {
        return;
    }
    MONITOR_FULLSCREEN.store(now, Ordering::Release);
    if !now {
        reset_network_baseline();
        reset_cpu_baseline();
    }
    resync_monitoring_timers(hwnd);
    if !now {
        // 全屏期间分层窗口表面可能被丢弃，离开全屏后强制整幅重绘自愈陈旧画面。
        invalidate_window(hwnd);
    }
}

pub fn check_fullscreen(hwnd: HWND) {
    let fg = unsafe { GetForegroundWindow() };
    let was = MONITOR_FULLSCREEN.load(Ordering::Acquire);
    let is_desktop_or_shell = unsafe { GetDesktopWindow() == fg || GetShellWindow() == fg };

    if fg.is_invalid() || is_desktop_or_shell || fg == hwnd {
        on_fullscreen_edge(hwnd, was, false);
        return;
    }

    let mut rect = RECT::default();
    let _ = unsafe { GetWindowRect(fg, &mut rect) };

    let hmon_fg = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) };
    let mut mi_fg = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: cbSize 已设；GetMonitorInfoW 写入 mi_fg。
    let fg_ok = unsafe { GetMonitorInfoW(hmon_fg, &mut mi_fg) };

    let is_full = fg_ok.as_bool() && rect == mi_fg.rcMonitor;

    // 任务栏暂不存在（Explorer 重启竞态）：保留上次全屏状态，等下轮重判。
    let Some(h_taskbar) = get_taskbar_hwnd() else {
        return;
    };
    let hmon_tb = unsafe { MonitorFromWindow(h_taskbar, MONITOR_DEFAULTTONEAREST) };
    on_fullscreen_edge(hwnd, was, is_full && hmon_fg == hmon_tb);
}

/// # Safety
/// `lparam` 须指向有效的 NUL 结尾 UTF-16 序列（`WM_SETTINGCHANGE` 时 OS 保证）或 null。
/// 须精确相等，禁止改为前缀匹配。
pub unsafe fn is_immersive_color_set(lparam: LPARAM) -> bool {
    let ptr = lparam.0 as *const u16;
    // SAFETY: 非 null 时调用者保证 ptr 指向有效的 NUL 结尾 UTF-16 序列；非法 UTF-16 只返回 Err，
    // 与「不等于字面量」同判 false。
    !ptr.is_null() && unsafe { PCWSTR(ptr).to_string() }.is_ok_and(|s| s == "ImmersiveColorSet")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AUTO_CHECK_COOLDOWN_SECS;
    use crate::state::SuspendReasons;
    use windows::Win32::Foundation::LPARAM;

    #[test]
    fn test_immersive_color_null_pointer() {
        // SAFETY: LPARAM(0) 表示 null 指针，函数应安全返回 false。
        let result = unsafe { is_immersive_color_set(LPARAM(0)) };
        assert!(!result);
    }

    #[test]
    fn test_immersive_color_valid_string() {
        let valid: Vec<u16> = "ImmersiveColorSet\0".encode_utf16().collect();
        // SAFETY: valid 在栈上，指针在调用期间有效。
        let result = unsafe { is_immersive_color_set(LPARAM(valid.as_ptr() as isize)) };
        assert!(result);
    }

    #[test]
    fn test_immersive_color_longer_name_is_rejected() {
        let longer: Vec<u16> = "ImmersiveColorSetFoo\0".encode_utf16().collect();
        // SAFETY: longer 在栈上，指针在调用期间有效。
        let result = unsafe { is_immersive_color_set(LPARAM(longer.as_ptr() as isize)) };
        assert!(!result);
    }

    #[test]
    fn test_baseline_rebuild_only_on_last_resume_edge() {
        let state = SuspendReasons::new();
        state.suspend(SUSPEND_REASON_SYSTEM);
        state.suspend(SUSPEND_REASON_SESSION);

        let previous = state.resume(SUSPEND_REASON_SYSTEM);
        assert!(
            !should_rebuild_baseline(previous, SUSPEND_REASON_SYSTEM),
            "SESSION 仍暂停，中途 resume 不得触发基线重建"
        );

        let previous = state.resume(SUSPEND_REASON_SESSION);
        assert!(
            should_rebuild_baseline(previous, SUSPEND_REASON_SESSION),
            "清掉最后一个原因位才构成恢复边沿"
        );

        let previous = state.resume(SUSPEND_REASON_SESSION);
        assert!(!should_rebuild_baseline(previous, SUSPEND_REASON_SESSION));
    }

    #[test]
    fn test_resume_side_effects_only_on_reason_edge() {
        assert!(!should_apply_resume_side_effects(0, SUSPEND_REASON_MONITOR));
        assert!(!should_apply_resume_side_effects(0, SUSPEND_REASON_SYSTEM));

        assert!(!should_apply_resume_side_effects(
            SUSPEND_REASON_SESSION,
            SUSPEND_REASON_MONITOR
        ));
        assert!(!should_apply_resume_side_effects(
            SUSPEND_REASON_SYSTEM | SUSPEND_REASON_MONITOR,
            SUSPEND_REASON_SESSION
        ));

        assert!(should_apply_resume_side_effects(
            SUSPEND_REASON_MONITOR,
            SUSPEND_REASON_MONITOR
        ));
        assert!(should_apply_resume_side_effects(
            SUSPEND_REASON_SYSTEM | SUSPEND_REASON_MONITOR,
            SUSPEND_REASON_MONITOR
        ));
    }

    #[test]
    fn test_session_unlocked_confirmed_requires_explicit_unlock() {
        assert!(!is_unlocked(None));
        assert!(!is_unlocked(Some(false)));
        assert!(is_unlocked(Some(true)));
    }

    #[test]
    fn test_monitor_ttl_reached_boundary() {
        assert!(!monitor_ttl_reached(SUSPEND_MONITOR_TTL_SECS - 1));
        assert!(monitor_ttl_reached(SUSPEND_MONITOR_TTL_SECS));
    }

    #[test]
    fn auto_update_poll_interval_must_be_far_below_cooldown() {
        // 轮询间隔须远小于冷却时长（以上界 1/10 钉死），避免状态切换重建定时器导致无限推迟。
        assert!(u64::from(TIMER_INTERVAL_AUTO_UPDATE) <= AUTO_CHECK_COOLDOWN_SECS * 1000 / 10);
    }

    #[test]
    fn test_timer_plan_suspended_has_no_timers() {
        assert_eq!(
            timer_plan(true, false, false),
            TimerPlan {
                fullscreen: false,
                network_interval: None,
                active: false,
            }
        );
    }

    #[test]
    fn test_timer_plan_fullscreen_only_keeps_detection_timer() {
        let plan = timer_plan(false, true, false);
        assert!(plan.fullscreen);
        assert_eq!(plan.network_interval, None);
        assert!(!plan.active);
    }

    #[test]
    fn test_timer_plan_normal_backoff_uses_slow_network_interval() {
        let plan = timer_plan(false, false, true);
        assert!(plan.fullscreen);
        assert_eq!(plan.network_interval, Some(TIMER_INTERVAL_NETWORK_BACKOFF));
        assert!(plan.active);
    }

    #[test]
    fn test_timer_plan_normal_online_uses_regular_network_interval() {
        let plan = timer_plan(false, false, false);
        assert_eq!(plan.network_interval, Some(TIMER_INTERVAL_NETWORK));
        assert!(plan.active);
    }

    #[test]
    fn test_pending_core_timers_only_covers_wanted_and_missing() {
        let all_missing = MissingTimers(CORE_FULLSCREEN | CORE_NETWORK | CORE_CPU_MEM);
        let pending = |plan: TimerPlan, missing: MissingTimers| -> Vec<(u8, usize, u32)> {
            pending_core_timers(&plan, missing)
                .map(|(bit, id, interval, _)| (bit, id, interval))
                .collect()
        };

        assert!(pending(timer_plan(false, false, false), MissingTimers::EMPTY).is_empty());
        assert!(pending(timer_plan(true, false, false), all_missing).is_empty());
        assert_eq!(
            pending(timer_plan(false, false, true), MissingTimers(CORE_NETWORK)),
            vec![(
                CORE_NETWORK,
                TIMER_ID_NETWORK,
                TIMER_INTERVAL_NETWORK_BACKOFF
            )]
        );
        assert_eq!(
            pending(timer_plan(false, true, false), all_missing),
            vec![(
                CORE_FULLSCREEN,
                TIMER_ID_FULLSCREEN,
                TIMER_INTERVAL_FULLSCREEN
            )]
        );
    }

    #[test]
    fn test_missing_timers_bitset_is_empty_only_without_bits() {
        assert!(MissingTimers::EMPTY.is_empty());
        for bit in [CORE_FULLSCREEN, CORE_NETWORK, CORE_CPU_MEM] {
            assert!(!MissingTimers(bit).is_empty());
        }
    }

    #[test]
    fn test_missing_timers_bitset_mark_and_union() {
        let components = [
            (CORE_FULLSCREEN, MissingTimers(CORE_FULLSCREEN)),
            (CORE_NETWORK, MissingTimers(CORE_NETWORK)),
            (CORE_CPU_MEM, MissingTimers(CORE_CPU_MEM)),
        ];
        let mut accumulated = MissingTimers::EMPTY;
        for (bit, expected) in components {
            assert!(!expected.is_empty(), "{expected:?} 必须判为非空");
            assert_eq!(bit.count_ones(), 1, "{bit:#x} 必须只占一位");
            let mut missing = MissingTimers::EMPTY;
            missing.0 |= bit;
            assert_eq!(missing, expected, "{bit:#x} 只能点亮自己那一项");
            accumulated.0 |= bit;
        }
        assert_eq!(
            accumulated,
            MissingTimers(CORE_FULLSCREEN | CORE_NETWORK | CORE_CPU_MEM),
            "累积位并集应等于三个核心位的完整集合"
        );
        assert_eq!(accumulated.0.count_ones(), 3, "三个核心定时器位不得重叠");
    }
}
