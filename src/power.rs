//! 电源 / 会话 / 显示四条独立订阅的注册与配对注销，互不可替代：
//! - `RegisterSuspendResumeNotification`：嵌入任务栏后收不到 APM 顶层广播，靠此定向订阅。
//! - `GUID_MONITOR_POWER_ON` 与 `GUID_CONSOLE_DISPLAY_STATE`：均写 `SUSPEND_REASON_MONITOR`（S0 息屏仅发后者，legacy 是否仍投递未验证，勿合并）。
//! - `WTSRegisterSessionNotification`：锁屏/解锁。
//!
//! **调用顺序**：注销必须先于 `DestroyWindow`（句柄绑定注册 HWND，销毁后补做无效）。
//! **存在性真值源**：句柄非空 ⇔ 已注册；缺失由恢复调度周期 `ensure_*` 静默补注册。

use windows::Win32::Foundation::{HANDLE, HWND};
#[cfg(test)]
use windows::Win32::System::Power::HPOWERNOTIFY;
use windows::Win32::System::Power::{
    RegisterPowerSettingNotification, RegisterSuspendResumeNotification,
    UnregisterPowerSettingNotification, UnregisterSuspendResumeNotification,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::SystemServices::{GUID_CONSOLE_DISPLAY_STATE, GUID_MONITOR_POWER_ON};
use windows::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_WINDOW_HANDLE;

use crate::util::{AtomicHwnd, AtomicPowerNotify, log_event, show_error};

/// legacy 显示器开关订阅句柄（`GUID_MONITOR_POWER_ON`）。写/读：UI 线程。
static POWER_NOTIFY_HANDLE: AtomicPowerNotify = AtomicPowerNotify::new();
/// 控制台显示状态订阅句柄（`GUID_CONSOLE_DISPLAY_STATE`）。写/读：UI 线程。
static DISPLAY_NOTIFY_HANDLE: AtomicPowerNotify = AtomicPowerNotify::new();
/// 休眠/唤醒定向订阅句柄（`RegisterSuspendResumeNotification`）。写/读：UI 线程。
static SUSPEND_NOTIFY_HANDLE: AtomicPowerNotify = AtomicPowerNotify::new();
/// 已注册 WTS 会话通知的窗口句柄；`None` 表示未注册。写/读：UI 线程（销毁前配对注销）。
static SESSION_NOTIFY_HWND: AtomicHwnd = AtomicHwnd::new();

#[cfg(test)]
pub(crate) fn power_notify_handle() -> Option<HPOWERNOTIFY> {
    POWER_NOTIFY_HANDLE.load()
}

#[cfg(test)]
pub(crate) fn display_notify_handle() -> Option<HPOWERNOTIFY> {
    DISPLAY_NOTIFY_HANDLE.load()
}

#[cfg(test)]
pub(crate) fn suspend_notify_handle() -> Option<HPOWERNOTIFY> {
    SUSPEND_NOTIFY_HANDLE.load()
}

#[cfg(test)]
pub(crate) fn session_notify_hwnd() -> Option<HWND> {
    SESSION_NOTIFY_HWND.load()
}

#[cfg(test)]
pub(crate) fn store_session_notify_raw(hwnd: HWND) {
    SESSION_NOTIFY_HWND.store(hwnd);
}

fn register_suspend_resume(hwnd: HWND) -> Result<(), String> {
    // SAFETY: hwnd 是当前主窗口句柄；注册只登记「把通知投递到该窗口」，不解引用
    // 调用方内存；返回句柄存入具名原子供配对注销。
    unsafe {
        RegisterSuspendResumeNotification(HANDLE(hwnd.0), DEVICE_NOTIFY_WINDOW_HANDLE)
            .map(|handle| SUSPEND_NOTIFY_HANDLE.store(handle))
            .map_err(|e| format!("休眠/唤醒: {e:?}"))
    }
}

fn register_monitor_power_on(hwnd: HWND) -> Result<(), String> {
    // SAFETY: 同 `register_suspend_resume`。
    unsafe {
        RegisterPowerSettingNotification(
            HANDLE(hwnd.0),
            &GUID_MONITOR_POWER_ON,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
        .map(|handle| POWER_NOTIFY_HANDLE.store(handle))
        .map_err(|e| format!("显示器开关: {e:?}"))
    }
}

fn register_console_display_state(hwnd: HWND) -> Result<(), String> {
    // DEVICE_NOTIFY_WINDOW_HANDLE = 0；误用 SERVICE_HANDLE(1) 会把 HWND 当服务句柄，
    // 返回 ERROR_SERVICE_NOT_IN_EXE (0x8007043B)。SAFETY: 同 `register_suspend_resume`。
    unsafe {
        RegisterPowerSettingNotification(
            HANDLE(hwnd.0),
            &GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
        .map(|handle| DISPLAY_NOTIFY_HANDLE.store(handle))
        .map_err(|e| format!("显示状态: {e:?}"))
    }
}

/// 启动/重建时注册全部电源与显示器订阅；失败合并为单条提示（周期重试改用 [`ensure_power_notifications`]）。
pub(crate) fn register_power_notifications(hwnd: HWND) {
    let failures: Vec<String> = [
        register_suspend_resume(hwnd),
        register_monitor_power_on(hwnd),
        register_console_display_state(hwnd),
    ]
    .into_iter()
    .filter_map(Result::err)
    .collect();

    if !failures.is_empty() {
        show_error(&format!(
            "注册电源/显示器通知失败（{} 项，失败项对应的省电触发将不生效）: {}",
            failures.len(),
            failures.join("; ")
        ));
    }
}

/// 配对注销全部电源/显示器订阅；须在 `DestroyWindow` 前由 UI 线程调用。
pub(crate) fn unregister_power_notifications() {
    if let Some(handle) = SUSPEND_NOTIFY_HANDLE.take() {
        // SAFETY: handle 由 RegisterSuspendResumeNotification 成功返回且只取走一次。
        unsafe {
            let _ = UnregisterSuspendResumeNotification(handle);
        }
    }
    if let Some(handle) = POWER_NOTIFY_HANDLE.take() {
        // SAFETY: handle 由 RegisterPowerSettingNotification 成功返回且只取走一次。
        unsafe {
            let _ = UnregisterPowerSettingNotification(handle);
        }
    }
    if let Some(handle) = DISPLAY_NOTIFY_HANDLE.take() {
        // SAFETY: 同上，两个订阅点各有独立句柄，不会重复注销。
        unsafe {
            let _ = UnregisterPowerSettingNotification(handle);
        }
    }
}

pub(crate) fn ensure_power_notifications(hwnd: HWND) {
    if SUSPEND_NOTIFY_HANDLE.load().is_none()
        && let Err(e) = register_suspend_resume(hwnd)
    {
        log_event!("补注册休眠/唤醒订阅失败: {e}");
    }
    if POWER_NOTIFY_HANDLE.load().is_none()
        && let Err(e) = register_monitor_power_on(hwnd)
    {
        log_event!("补注册显示器开关订阅失败: {e}");
    }
    if DISPLAY_NOTIFY_HANDLE.load().is_none()
        && let Err(e) = register_console_display_state(hwnd)
    {
        log_event!("补注册显示状态订阅失败: {e}");
    }
}

/// TTL 清掉 `SUSPEND_REASON_MONITOR` 后先注销再通过 [`ensure_power_notifications`] 重武装。
pub(crate) fn rearm_display_notify(hwnd: HWND) {
    for handle in [POWER_NOTIFY_HANDLE.take(), DISPLAY_NOTIFY_HANDLE.take()]
        .into_iter()
        .flatten()
    {
        // SAFETY: 两个句柄各来自一次成功注册且只取走一次。
        unsafe {
            let _ = UnregisterPowerSettingNotification(handle);
        }
    }
    ensure_power_notifications(hwnd);
}

/// 注册 WTS 会话锁屏通知（失败非致命）；句柄记录供配对注销。
pub(crate) fn register_session_notification(hwnd: HWND) {
    if let Err(e) = wts_register_session_notification(hwnd) {
        show_error(&format!("注册会话通知失败: {e:?}"));
    }
}

fn wts_register_session_notification(hwnd: HWND) -> windows::core::Result<()> {
    // SAFETY: hwnd 是当前主窗口句柄；注册只登记「把会话切换通知投递到该窗口」，
    // 不解引用调用方内存，也不要求调用方内存存活到注册之后；注册结果以 HWND 值
    // 存入 SESSION_NOTIFY_HWND，由 unregister_session_notification 配对注销。
    unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }
        .map(|()| SESSION_NOTIFY_HWND.store(hwnd))
}

/// 静默补注册缺失的 WTS 会话通知（恢复周期调用）；失败只写日志，返回 false 计入退避。
pub(crate) fn ensure_session_notification(hwnd: HWND) -> bool {
    if SESSION_NOTIFY_HWND.load().is_some() {
        return true;
    }
    match wts_register_session_notification(hwnd) {
        Ok(()) => true,
        Err(e) => {
            log_event!("补注册会话通知失败: {e:?}");
            false
        }
    }
}

/// 配对注销 WTS 会话通知并清零状态；须在 `DestroyWindow` 前由 UI 线程调用。
pub(crate) fn unregister_session_notification() {
    if let Some(registered) = SESSION_NOTIFY_HWND.take() {
        // SAFETY: registered 由 WTSRegisterSessionNotification 成功返回且被 take 只取走
        // 一次，不存在重复注销；本调用须在窗口销毁前完成，此时该 HWND 仍然有效。
        unsafe {
            let _ = WTSUnRegisterSessionNotification(registered);
        }
    }
}
