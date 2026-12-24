//! 电源 / 会话 / 显示三类订阅的注册与配对注销。四条订阅点各自独立、互不可替代（各有独立
//! 句柄，见本模块四个原子）：休眠/唤醒 APM 事件本身是顶层广播，主窗口嵌入任务栏后收不到，
//! 只有 `RegisterSuspendResumeNotification` 的定向订阅让休眠位仍有可达生产者；legacy 显示器
//! 开关与控制台显示状态 GUID 不同、都写 `SUSPEND_REASON_MONITOR`（S0 息屏只发后者，legacy
//! 是否仍投递属未验证行为——不得因「同构」合并或删掉一条）；`WTSRegisterSessionNotification`
//! 负责锁屏/解锁。

//! **顺序不变量（对外最重要的调用契约）**：注销必须先于窗口 `DestroyWindow`。四条通知都绑定
//! 注册时的 HWND，窗口销毁后句柄即失效，那时再注销已无意义（且会留下悬空注册）；启动失败早退
//! 路径与 `rebuild_main_window` 因此都在销毁旧窗口**之前**调用本模块的注销入口，改动调用点
//! 顺序前请先确认。
//! **句柄即「该项订阅是否还在」的唯一真值源**：为空 ⇔ 不在。缺失时由恢复调度器周期 tick
//! 静默补注册（`ensure_*`，不弹框），不能等下一次同源事件——那些事件正是靠这条订阅才到达。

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

/// legacy 显示器开关订阅（`GUID_MONITOR_POWER_ON`）的注册句柄。
static POWER_NOTIFY_HANDLE: AtomicPowerNotify = AtomicPowerNotify::new();
/// 控制台显示状态订阅（`GUID_CONSOLE_DISPLAY_STATE`）的注册句柄。
static DISPLAY_NOTIFY_HANDLE: AtomicPowerNotify = AtomicPowerNotify::new();
/// 休眠/唤醒定向订阅（`RegisterSuspendResumeNotification`）的注册句柄。
static SUSPEND_NOTIFY_HANDLE: AtomicPowerNotify = AtomicPowerNotify::new();
/// 已注册会话通知的窗口句柄；`None` 表示当前无注册。重建路径据此在销毁
/// 旧窗口前配对注销，避免每次 Explorer 重启留下悬空注册。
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

/// 注册全部电源/显示器订阅到指定窗口（启动与 Explorer 重建路径）。失败非致命，分别退化为
/// 失去对应的省电触发。
/// 三项失败合并成**一条**提示：逐项弹框会变成连点三次模态框，而它们是同一段启动/重建动作
/// 里的同一次失败序列。周期路径不调用本函数（会弹框），改用 [`ensure_power_notifications`]。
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

/// 配对注销全部电源/显示器订阅。
/// 必须在 `DestroyWindow` **之前**调用——通知绑定的是窗口句柄，窗口销毁后句柄即失效。
/// 仅由 UI 线程调用（启动收尾与 `rebuild_main_window`），与注册调用之间无并发写者。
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

/// 清掉 MONITOR 挂起位后重新武装显示器订阅（恢复调度器在 TTL 清位那一轮调用）。
/// TTL 清位意味着本进程承认可能漏掉了一次点亮通知：先注销再重新订阅。**重新注册走
/// [`ensure_power_notifications`]**，因此即使这里注册失败也不会静默失效——下个周期会继续补。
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

/// 注册会话锁屏通知，并记录句柄供 [`unregister_session_notification`] 配对注销。
/// 失败非致命：锁屏暂停失效，显示器关闭仍由电源通知覆盖。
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

/// 静默补注册缺失的会话通知（恢复调度器每个周期调用一次）。
///
/// 句柄即真值源（同 [`ensure_power_notifications`]）：为空 ⇔ 无注册。注册缺失意味着
/// `SUSPEND_REASON_SESSION` 在本进程内永远没有生产者——锁屏不再暂停采样，且不会再有第二次
/// 提示。因此按真值源在周期 tick 上补，而不是等下一次 Explorer 重建。
/// 失败只留 release 日志，绝不弹框（启动/重建那次失败已提示过）；返回 false 让本轮计入退避。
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

/// 配对注销会话通知并在成功取出句柄时清零状态位。
/// WTS 契约要求每个 `WTSRegisterSessionNotification` 都有对应的注销调用，且必须在窗口
/// **销毁之前**完成——窗口销毁后句柄即失效，那时再注销已无意义，这也是不能在销毁后补做的
/// 原因。仅由 UI 线程调用（启动失败早退路径与 `rebuild_main_window`），与注册之间无并发写者。
pub(crate) fn unregister_session_notification() {
    if let Some(registered) = SESSION_NOTIFY_HWND.take() {
        // SAFETY: registered 由 WTSRegisterSessionNotification 成功返回且被 take 只取走
        // 一次，不存在重复注销；本调用须在窗口销毁前完成，此时该 HWND 仍然有效。
        unsafe {
            let _ = WTSUnRegisterSessionNotification(registered);
        }
    }
}
