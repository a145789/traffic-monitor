//! 看门狗恢复调度：重建退避重试、恢复 tick 武装与退避、一轮恢复动作（[`run_recovery`]）。
//! 下方四个 `thread_local!` 仅由 UI 线程访问，是本模块唯一状态属主。

use std::sync::atomic::Ordering;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

use crate::config::{
    TIMER_ID_REBUILD_RETRY, TIMER_ID_RECOVERY, TIMER_INTERVAL_REBUILD_RETRY_MAX,
    TIMER_INTERVAL_REBUILD_RETRY_MIN, TIMER_INTERVAL_RECOVERY, TIMER_INTERVAL_RECOVERY_MAX,
};
use crate::live_main_hwnd;
use crate::power::{ensure_power_notifications, ensure_session_notification, rearm_display_notify};
use crate::state::DPI_DIRTY;
use crate::suspend::{heal_stale_suspend, retry_missing_timers};
use crate::tray::ensure_tray_icon;
use crate::util::{clear_failure, diag, log_event, report_failure_once};
use crate::window::{
    align_window_size_to, embed_in_taskbar, invalidate_last_rect, invalidate_window,
    resize_embedded_window, watchdog_hwnd,
};

thread_local! {
    /// 重建重试当前间隔（ms），0=空闲；写：`arm/disarm_rebuild_retry`；读：`rebuild_retry_idle`（UI 线程）。
    static REBUILD_RETRY_INTERVAL_MS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// 恢复 tick 当前退避间隔（ms）；武装态由 `RECOVERY_ARM` 决定（UI 线程）。
    static RECOVERY_INTERVAL_MS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// 恢复 tick 武装三态；写：`set_recovery_interval` / `disarm_recovery_timer`；读：`ensure_recovery_timer`（UI 线程）。
    static RECOVERY_ARM: std::cell::Cell<RecoveryArm> =
        const { std::cell::Cell::new(RecoveryArm::DisarmedUnlogged) };
    /// 上次 DPI 事务失败原因（同因去重，避免脏位期间每秒刷日志）；
    /// 写：`report_dpi_failure`（经 `util::report_failure_once`）；清：`recover_dpi`（经 `util::clear_failure`）；UI 线程。
    static LAST_DPI_FAILURE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// DPI 更新失败时的即时回滚：把窗口尺寸拉回当前位图尺寸，避免 BitBlt 露出色键底色。
pub(crate) fn rollback_window_to_bitmap(hwnd: HWND) {
    crate::renderer::with_renderer(|r| {
        let (width, height) = r.bitmap_size();
        resize_embedded_window(hwnd, width, height);
    });
}

/// 主窗口重建重试是否空闲。须在 [`arm_rebuild_retry`] 之前读取：仅首次失败提示，后续静默。
pub(crate) fn rebuild_retry_idle() -> bool {
    REBUILD_RETRY_INTERVAL_MS.with(|c| c.get()) == 0
}

/// 重建失败退避重试（min 翻倍至 max）；`SetTimer` 复用同 ID 直接重设倒计时。
pub(crate) fn arm_rebuild_retry(watchdog: HWND) {
    let next = match REBUILD_RETRY_INTERVAL_MS.with(|c| c.get()) {
        0 => TIMER_INTERVAL_REBUILD_RETRY_MIN,
        current => (current * 2).min(TIMER_INTERVAL_REBUILD_RETRY_MAX),
    };
    REBUILD_RETRY_INTERVAL_MS.with(|c| c.set(next));
    // SAFETY: watchdog 是看门狗窗口句柄，与调用方同属 UI 线程；不使用回调函数。
    unsafe {
        if SetTimer(Some(watchdog), TIMER_ID_REBUILD_RETRY, next, None) == 0 {
            diag!("重建重试定时器({TIMER_ID_REBUILD_RETRY}) 创建失败");
        }
    }
}

pub(crate) fn disarm_rebuild_retry(watchdog: HWND) {
    REBUILD_RETRY_INTERVAL_MS.with(|c| c.set(0));
    // SAFETY: watchdog 是看门狗窗口句柄，与调用方同属 UI 线程；KillTimer 对不存在的
    // 定时器 ID 只返回错误，无副作用。
    unsafe {
        KillTimer(Some(watchdog), TIMER_ID_REBUILD_RETRY).ok();
    }
}

/// 恢复 tick 三态：区分「已武装 / 未武装未记首条失败 / 未武装已记首条失败」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryArm {
    Armed,
    DisarmedUnlogged,
    DisarmedLogged,
}

/// 计算武装尝试后的新状态，以及是否应记录本失败序列首条日志。
fn arm_attempt_outcome(previous: RecoveryArm, armed: bool) -> (RecoveryArm, bool) {
    if armed {
        return (RecoveryArm::Armed, false);
    }
    (
        RecoveryArm::DisarmedLogged,
        previous != RecoveryArm::DisarmedLogged,
    )
}

/// 在看门狗上武装/重置恢复 tick（看门狗不挂起、不重建，是唯一常驻自愈入口）。
/// 创建失败仅登记状态，由 [`ensure_recovery_timer`] 在其他周期入口补武装。
fn set_recovery_interval(watchdog: HWND, interval: u32) {
    RECOVERY_INTERVAL_MS.with(|c| c.set(interval));
    // SAFETY: watchdog 是看门狗窗口句柄，与调用方同属 UI 线程；不使用回调函数。
    let armed = unsafe { SetTimer(Some(watchdog), TIMER_ID_RECOVERY, interval, None) != 0 };
    let (next, first_failure) = arm_attempt_outcome(RECOVERY_ARM.with(|c| c.get()), armed);
    RECOVERY_ARM.with(|c| c.set(next));
    if first_failure {
        diag!("恢复调度定时器({TIMER_ID_RECOVERY}) 创建失败，将在下个周期 tick 重试");
        log_event!("恢复调度定时器({TIMER_ID_RECOVERY}) 创建失败，将在下个周期 tick 重试");
    }
}

pub(crate) fn arm_recovery_timer(watchdog: HWND) {
    set_recovery_interval(watchdog, TIMER_INTERVAL_RECOVERY);
}

/// 幂等补武装恢复 tick；已武装时立即返回，否则 `SetTimer` 重设倒计时会饿死周期。
pub(crate) fn ensure_recovery_timer() {
    if RECOVERY_ARM.with(|c| c.get()) == RecoveryArm::Armed {
        return;
    }
    if let Some(watchdog) = watchdog_hwnd() {
        arm_recovery_timer(watchdog);
    }
}

/// 退出前撤销恢复 tick，置 `Armed` 防止退出队列处理前被周期入口重新武装。
pub(crate) fn disarm_recovery_timer(watchdog: HWND) {
    RECOVERY_ARM.with(|c| c.set(RecoveryArm::Armed));
    // SAFETY: watchdog 是看门狗窗口句柄，与调用方同属 UI 线程；KillTimer 对不存在的
    // 定时器 ID 只返回错误，无副作用。
    unsafe {
        KillTimer(Some(watchdog), TIMER_ID_RECOVERY).ok();
    }
}

/// 恢复 tick 入口：全成功回到基础间隔，任一失败翻倍至上限。
pub(crate) fn recovery_tick(watchdog: HWND) {
    let all_ok = run_recovery();
    let next = if all_ok {
        TIMER_INTERVAL_RECOVERY
    } else {
        RECOVERY_INTERVAL_MS
            .with(|c| c.get())
            .max(TIMER_INTERVAL_RECOVERY)
            .saturating_mul(2)
            .min(TIMER_INTERVAL_RECOVERY_MAX)
    };
    set_recovery_interval(watchdog, next);
}

/// 一轮恢复动作：DPI 收敛 → 补建缺失定时器 → 补做托盘/会话通知 → 挂起位自愈/补电源订阅。
/// 重建间隙（无主窗口）返回 true，避免拖慢重建成功后的首轮恢复。
fn run_recovery() -> bool {
    let Some(hwnd) = live_main_hwnd() else {
        return true;
    };

    // `sync_dpi` 同时承担探针与事务：主窗口 tick 在挂起/全屏态可能不存在，恢复调度是
    // 这些状态下唯一仍活着的周期入口。返回 false 且脏位仍在 = 事务失败。
    let dpi_ok = sync_dpi(hwnd) || !DPI_DIRTY.load(Ordering::Acquire);
    let timers_ok = retry_missing_timers(hwnd);
    // 托盘图标与会话通知都是一次性注册：失败后除 Explorer 重建外无人重试，而
    // Explorer 可能整场会话都不重启。真值源为空即静默补做一次，失败计入退避。
    let (tray_ok, session_ok) = (ensure_tray_icon(hwnd), ensure_session_notification(hwnd));

    if heal_stale_suspend(hwnd) {
        // TTL 清位等价于本进程承认「可能漏掉了一次点亮通知」：先撤销再重新订阅。
        rearm_display_notify(hwnd);
    } else {
        // 电源订阅缺失尽快补注册，失败不计入退避（避免推迟到上限间隔）。
        ensure_power_notifications(hwnd);
    }

    dpi_ok && timers_ok && tray_ok && session_ok
}

fn report_dpi_failure(reason: &str) {
    if report_failure_once(&LAST_DPI_FAILURE, reason) {
        diag!("DPI 恢复: {reason}");
        log_event!("DPI 恢复: {reason}");
    }
}

/// DPI 事务唯一入口（广播转发与周期探针共用；嵌入后靠周期探针为主路径）。
/// 返回 true=已提交并重绘；false=未变或失败（用 `DPI_DIRTY` 区分）。
pub(crate) fn sync_dpi(hwnd: HWND) -> bool {
    if DPI_DIRTY.load(Ordering::Acquire) {
        return recover_dpi(hwnd);
    }
    if !crate::renderer::dpi_is_stale(hwnd) {
        return false;
    }
    // 先登记脏位再提交：定位路径（`update_taskbar_position`）据此只改位置、不改尺寸，
    // 直到事务把「位图 + 几何」成对推上去。
    DPI_DIRTY.store(true, Ordering::Release);
    recover_dpi(hwnd)
}

/// DPI 恢复事务（四步不可拆）：
/// ① 位图/字体落后时重建；② 无条件对齐窗口尺寸到位图后再嵌入提交几何；
/// ③ 失效位置缓存；④ 全成功才清 `DPI_DIRTY` 并整幅重绘。
/// 任一步失败保持脏位供下轮重试；第 2 步不可挪到失败分支（嵌入失败会清 `EMBEDDED` 挡住回滚门）。
pub(crate) fn recover_dpi(hwnd: HWND) -> bool {
    // 已同步时跳过重建；`None`（渲染器未初始化）与 `Some(false)` 都走重建路径，
    // 后者会由 `with_renderer` 的空转把结果如实报成失败。
    let already_synced = matches!(crate::renderer::bitmap_dpi_matches(hwnd), Some(true));
    let mut dpi_updated = already_synced;
    let mut bitmap_size = (0, 0);
    crate::renderer::with_renderer(|r| {
        dpi_updated = already_synced || r.update_dpi(hwnd);
        bitmap_size = r.bitmap_size();
    });
    if !dpi_updated {
        report_dpi_failure("重建位图/字体失败，保持脏位等待下一轮");
        return false;
    }

    align_window_size_to(hwnd, bitmap_size.0, bitmap_size.1);

    if let Err(e) = embed_in_taskbar(hwnd) {
        report_dpi_failure(&format!("提交窗口几何失败: {e}"));
        return false;
    }

    clear_failure(&LAST_DPI_FAILURE);
    invalidate_last_rect();
    DPI_DIRTY.store(false, Ordering::Release);
    invalidate_window(hwnd);
    true
}

#[cfg(test)]
mod tests {

    use super::{RecoveryArm, arm_attempt_outcome};

    #[test]
    fn arm_attempt_outcome_logs_first_failure_of_each_sequence_only() {
        assert_eq!(
            arm_attempt_outcome(RecoveryArm::DisarmedUnlogged, false),
            (RecoveryArm::DisarmedLogged, true)
        );
        assert_eq!(
            arm_attempt_outcome(RecoveryArm::DisarmedLogged, false),
            (RecoveryArm::DisarmedLogged, false)
        );
        assert_eq!(
            arm_attempt_outcome(RecoveryArm::Armed, false),
            (RecoveryArm::DisarmedLogged, true)
        );
        assert_eq!(
            arm_attempt_outcome(RecoveryArm::DisarmedLogged, true),
            (RecoveryArm::Armed, false)
        );
    }

    #[test]
    fn dpi_failure_reason_dedupes_and_resets() {
        super::clear_failure(&super::LAST_DPI_FAILURE);
        assert_eq!(super::LAST_DPI_FAILURE.with(|c| c.borrow().clone()), None);

        super::report_dpi_failure("提交窗口几何失败: 找不到 Shell_TrayWnd");
        assert_eq!(
            super::LAST_DPI_FAILURE.with(|c| c.borrow().clone()),
            Some("提交窗口几何失败: 找不到 Shell_TrayWnd".to_string())
        );

        super::report_dpi_failure("提交窗口几何失败: 找不到 Shell_TrayWnd");
        assert_eq!(
            super::LAST_DPI_FAILURE.with(|c| c.borrow().clone()),
            Some("提交窗口几何失败: 找不到 Shell_TrayWnd".to_string())
        );

        super::report_dpi_failure("重建位图/字体失败，保持脏位等待下一轮");
        assert_eq!(
            super::LAST_DPI_FAILURE.with(|c| c.borrow().clone()),
            Some("重建位图/字体失败，保持脏位等待下一轮".to_string())
        );

        super::clear_failure(&super::LAST_DPI_FAILURE);
        assert_eq!(super::LAST_DPI_FAILURE.with(|c| c.borrow().clone()), None);
    }

    #[test]
    fn test_recovery_rearms_tray_and_session() {
        use windows::Win32::Foundation::HWND;

        crate::tray::remove_tray_icon();
        crate::power::unregister_session_notification();

        // 无效句柄下两项注册必败，逐项断言避免恢复表遗漏被掩盖。
        let bogus = HWND(0x0BAD_F00D as *mut _);
        let (tray, session) = (
            crate::tray::ensure_tray_icon(bogus),
            crate::power::ensure_session_notification(bogus),
        );
        assert!(!tray, "托盘缺失时本轮必须尝试补建并如实报告失败");
        assert!(!session, "会话通知缺失时本轮必须尝试补注册并如实报告失败");
        assert!(!(tray && session), "任一项补做失败都不得报告为全部就位");

        assert_eq!(
            crate::tray::tray_owner(),
            None,
            "补建失败后 TRAY_DATA 必须保持为空"
        );
        assert_eq!(
            crate::power::session_notify_hwnd(),
            None,
            "补注册失败后 SESSION_NOTIFY_HWND 必须保持为空"
        );

        crate::power::store_session_notify_raw(bogus);
        let (tray, session) = (
            crate::tray::ensure_tray_icon(bogus),
            crate::power::ensure_session_notification(bogus),
        );
        assert!(session, "句柄非空 ⇒ 本轮无需补注册，应报告为已就位");
        assert_eq!(
            crate::power::session_notify_hwnd(),
            Some(bogus),
            "已就位时不得改写会话通知句柄"
        );
        assert!(
            !(tray && session),
            "托盘仍缺失时不得因会话通知已就位而报告全部就位"
        );
        // 收尾清掉预置句柄：注销对未真实注册的句柄只会失败并返回，无副作用。
        crate::power::unregister_session_notification();
    }
}
