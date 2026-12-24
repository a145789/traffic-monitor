//! 全局运行时原子状态（`config.rs` 存编译期常量）。
//! 内存序：展示/开关类用 `Relaxed`；跨线程握手用 `Acquire`/`Release`/`AcqRel`。
//! `SUSPEND_REASONS` 须经 [`SuspendReasons`] 方法访问，不得绕过封装。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const SUSPEND_REASON_SYSTEM: u32 = 1 << 0;
pub const SUSPEND_REASON_SESSION: u32 = 1 << 1;
pub const SUSPEND_REASON_MONITOR: u32 = 1 << 2;

/// 暂停原因位集；仅当全部原因清除后才恢复采集。
pub struct SuspendReasons(AtomicU32);

impl SuspendReasons {
    pub const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    pub fn is_suspended(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    pub fn is_set(&self, reason: u32) -> bool {
        self.0.load(Ordering::Acquire) & reason != 0
    }

    /// 置位一个暂停原因，返回置位前的位集（供调用方判断是否为首次暂停）。
    pub fn suspend(&self, reason: u32) -> u32 {
        self.0.fetch_or(reason, Ordering::AcqRel)
    }

    /// 清除指定原因并返回清除前的位集；已清位时幂等（`previous & reason == 0`）。
    pub fn resume(&self, reason: u32) -> u32 {
        self.0.fetch_and(!reason, Ordering::AcqRel)
    }
}

/// 全局暂停原因位集；写/读：`AcqRel` / `Acquire`（见 [`SuspendReasons`]）。
pub static SUSPEND_REASONS: SuspendReasons = SuspendReasons::new();

/// 本组件所在显示器前台窗口是否全屏；写：`suspend`；读：定时器（`Release`/`Acquire`）。
pub static MONITOR_FULLSCREEN: AtomicBool = AtomicBool::new(false);

/// DPI 资源重建失败脏位（`Release`/`Acquire`）。
/// 写：`recovery::sync_dpi` 与 `main::bind_display_and_timers` 置位，`recovery::recover_dpi` 清位；
/// 读：`sync_dpi`、`recover_dpi`、`window::update_taskbar_position`（期间锁尺寸）。
pub static DPI_DIRTY: AtomicBool = AtomicBool::new(false);

/// 允许自动检查更新；写/读：`Relaxed`（UI 开关 / 更新检查门）。
pub static ENABLE_AUTO_UPDATE: AtomicBool = AtomicBool::new(true);

/// 更新检查进行中；写/读：`AcqRel` / `Release`（主线程与更新工作线程握手）。
pub static UPDATE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// 上行速率（B/s）；写：采集；读：渲染（`Relaxed`）。
pub static NET_SPEED_UP: AtomicU32 = AtomicU32::new(0);

/// 下行速率（B/s）；写：采集；读：渲染（`Relaxed`）。
pub static NET_SPEED_DOWN: AtomicU32 = AtomicU32::new(0);

/// 连续零速计数（`>= BACKOFF_ZERO_THRESHOLD` 派生退避）；写：采集(`Relaxed`)/恢复(`Release`)，读：定时器(`Relaxed`)。
pub static CONSECUTIVE_ZERO_COUNT: AtomicU32 = AtomicU32::new(0);

/// 清零连续零速计数以恢复快速采样；须在 `sync_monitoring_timers` 前调用（避免 `suspend` 反向依赖 `collector`）。
pub fn reset_network_backoff() {
    CONSECUTIVE_ZERO_COUNT.store(0, Ordering::Release);
}

/// CPU 使用率（0–100）；写：采集；读：渲染（`Relaxed`）。
pub static CPU_USAGE: AtomicU32 = AtomicU32::new(0);

/// 内存使用率（0–100）；写：采集；读：渲染（`Relaxed`）。
pub static MEM_USAGE: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
mod tests {

    use super::{
        SUSPEND_REASON_MONITOR, SUSPEND_REASON_SESSION, SUSPEND_REASON_SYSTEM, SuspendReasons,
    };

    #[test]
    fn lock_then_monitor_off_then_monitor_on_still_suspended() {
        // 位集操作满足交换律，仅覆盖「亮屏未解锁」典型场景。
        let state = SuspendReasons::new();

        state.suspend(SUSPEND_REASON_SESSION);
        assert!(state.is_suspended(), "锁屏后应暂停");

        state.suspend(SUSPEND_REASON_MONITOR);
        assert!(state.is_suspended(), "锁屏+显示器关后应暂停");

        state.resume(SUSPEND_REASON_MONITOR);
        assert!(state.is_suspended(), "显示器开启但未解锁应仍暂停");

        state.resume(SUSPEND_REASON_SESSION);
        assert!(!state.is_suspended(), "解锁后应恢复");
    }

    #[test]
    fn all_three_reasons_must_clear() {
        let state = SuspendReasons::new();

        state.suspend(SUSPEND_REASON_SYSTEM);
        state.suspend(SUSPEND_REASON_SESSION);
        state.suspend(SUSPEND_REASON_MONITOR);
        assert!(state.is_suspended());

        state.resume(SUSPEND_REASON_SYSTEM);
        assert!(state.is_suspended(), "剩两原因未清");

        state.resume(SUSPEND_REASON_SESSION);
        assert!(state.is_suspended(), "剩一原因未清");

        state.resume(SUSPEND_REASON_MONITOR);
        assert!(!state.is_suspended(), "全部清除后应恢复");
    }

    #[test]
    fn resume_idempotent_preserves_other_reasons() {
        let state = SuspendReasons::new();

        state.suspend(SUSPEND_REASON_SESSION | SUSPEND_REASON_MONITOR);
        state.resume(SUSPEND_REASON_SESSION);
        assert!(state.is_suspended(), "MONITOR 原因仍在");

        state.resume(SUSPEND_REASON_SESSION);
        assert!(state.is_suspended(), "重置已清位后 MONITOR 仍在");

        state.resume(SUSPEND_REASON_MONITOR);
        assert!(!state.is_suspended());
    }

    #[test]
    fn resume_returns_pre_clear_bitset() {
        let state = SuspendReasons::new();
        state.suspend(SUSPEND_REASON_SESSION | SUSPEND_REASON_MONITOR);

        assert_eq!(
            state.resume(SUSPEND_REASON_SESSION),
            SUSPEND_REASON_SESSION | SUSPEND_REASON_MONITOR,
            "必须返回清除前的完整位集，而不是被清掉的那一位"
        );
        assert!(!state.is_set(SUSPEND_REASON_SESSION), "本原因位应已清除");
        assert!(state.is_set(SUSPEND_REASON_MONITOR), "其余原因位不得被牵连");

        for _ in 0..2 {
            let previous = state.resume(SUSPEND_REASON_SESSION);
            assert_eq!(
                previous & SUSPEND_REASON_SESSION,
                0,
                "已清位的原因必须报告「没有边沿」"
            );
            assert_eq!(previous, SUSPEND_REASON_MONITOR, "返回值是清除前的剩余位集");
            assert!(state.is_set(SUSPEND_REASON_MONITOR), "重复调用不得改动位集");
        }

        assert_eq!(state.resume(SUSPEND_REASON_MONITOR), SUSPEND_REASON_MONITOR);
        assert!(!state.is_suspended());
        assert_eq!(state.resume(SUSPEND_REASON_MONITOR), 0);
    }
}
