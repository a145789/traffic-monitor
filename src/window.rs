use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{COLORREF, GetLastError, HWND, RECT, SetLastError, WIN32_ERROR};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, FindWindowExW, FindWindowW, GWL_EXSTYLE, GWL_STYLE, GetParent,
    GetWindowLongPtrW, GetWindowRect, HWND_TOP, IsWindow, LWA_COLORKEY, RegisterClassExW,
    SET_WINDOW_POS_FLAGS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetParent, SetWindowLongPtrW, SetWindowPos,
    WINDOW_EX_STYLE, WINDOW_LONG_PTR_INDEX, WINDOW_STYLE, WNDCLASSEXW, WNDPROC, WS_CHILD,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPED, WS_POPUP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::config::{
    APP_TITLE, COLOR_KEY, DISPLAY_HEIGHT, DISPLAY_WIDTH, GAP, WATCHDOG_CLASS, WINDOW_CLASS,
};
use crate::state::DPI_DIRTY;
use crate::util::{
    AtomicHwnd, clear_failure, diag, dpi_scaled, log_event, module_instance, report_failure_once,
    to_wide,
};

static TASKBAR_HWND: AtomicHwnd = AtomicHwnd::new();
/// 隐藏顶层看门狗窗口句柄（生命周期内不重建，承接 `TaskbarCreated`、`--quit`、更新交接与主题广播）。
/// 写：`create_watchdog_window`；读：`watchdog_hwnd`。
static WATCHDOG_HWND: AtomicHwnd = AtomicHwnd::new();
/// 当前主窗口是否已完成完整嵌入序列（含分层属性）。
/// 写：`create_main_window`/`embed_in_taskbar`（嵌入前先清位，全链成功才置真）；
/// 读：`reembed_if_lost`/`update_taskbar_position`/`resize_embedded_window`/冒烟测试。
static EMBEDDED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// 上次成功提交的完整目标矩形（含宽高）；`invalidate_last_rect` 主动失效。
    /// 写：`update_taskbar_position`（仅 `SetWindowPos` 成功且未锁尺寸时）/ `invalidate_last_rect`（UI 线程）。
    static LAST_RECT: std::cell::Cell<Option<(i32, i32, i32, i32)>> = const { std::cell::Cell::new(None) };

    /// 上次周期重嵌入失败原因（同因去重，避免 2s 定时器刷日志）；
    /// 写/读：`util::report_failure_once` / `util::clear_failure`（UI 线程）。
    static LAST_REEMBED_FAILURE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

pub fn invalidate_last_rect() {
    LAST_RECT.with(|c| c.set(None));
}

/// 请求主窗口整幅重绘（只标记脏区，不等待绘制）。
pub(crate) fn invalidate_window(hwnd: HWND) {
    // SAFETY: hwnd 是本线程有效的主窗口句柄；InvalidateRect 只把该窗口标记为待重绘，
    // 不转移所有权，也不要求调用方内存在返回后继续存活。
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn register_class(class_name: &str, proc: WNDPROC, err: &str) -> Result<(), String> {
    let class_wide = to_wide(class_name);
    let hinstance = module_instance()?;

    let wnd_class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: proc,
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_wide.as_ptr()),
        ..Default::default()
    };

    // SAFETY: class_wide 与 wnd_class 在 RegisterClassExW 返回前存活。
    let atom = unsafe { RegisterClassExW(&wnd_class) };
    if atom == 0 {
        return Err(err.to_string());
    }
    Ok(())
}

/// 创建窗口；`title` 须含尾 NUL，`class_name` 由本函数转宽字符。
fn create_window(
    class_name: &str,
    title: &[u16],
    width: i32,
    height: i32,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
) -> Result<HWND, String> {
    let class_wide = to_wide(class_name);
    let hinstance = module_instance()?;

    // SAFETY: class_wide 与 title 均含尾 NUL，且在 CreateWindowExW 返回前存活。
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            PCWSTR(class_wide.as_ptr()),
            PCWSTR(title.as_ptr()),
            style,
            0,
            0,
            width,
            height,
            None,
            None,
            Some(hinstance),
            None,
        )
    };

    hwnd.map_err(|e| format!("创建{class_name}窗口失败: {e:?}"))
}

pub fn register_window_class() -> Result<(), String> {
    register_class(WINDOW_CLASS, Some(crate::wnd_proc), "注册窗口类失败")
}

pub fn create_main_window() -> Result<HWND, String> {
    let window_name = to_wide(APP_TITLE);
    let hwnd = create_window(
        WINDOW_CLASS,
        &window_name,
        DISPLAY_WIDTH,
        DISPLAY_HEIGHT,
        WS_POPUP | WS_VISIBLE,
        WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
    )?;
    // 新窗口尚未嵌入；清位让随后嵌入失败时由 reembed_if_lost 继续兜底。
    EMBEDDED.store(false, Ordering::Release);
    Ok(hwnd)
}

pub fn register_watchdog_class() -> Result<(), String> {
    register_class(
        WATCHDOG_CLASS,
        Some(crate::watchdog_wnd_proc),
        "注册看门狗窗口类失败",
    )
}

/// 隐藏顶层看门狗窗口：永不嵌入、无 GDI 资源，负责接收 `TaskbarCreated` 与跨重建消息。
pub fn create_watchdog_window() -> Result<HWND, String> {
    let hwnd = create_window(
        WATCHDOG_CLASS,
        &[0],
        0,
        0,
        WS_OVERLAPPED,
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
    )?;
    WATCHDOG_HWND.store(hwnd);
    Ok(hwnd)
}

/// 当前看门狗窗口句柄；尚未创建（或已销毁）时返回 None。
/// 句柄有效性由内核在投递时裁决：`PostMessageW` 对已销毁句柄返回错误，调用方据此兜底。
pub fn watchdog_hwnd() -> Option<HWND> {
    let hwnd = WATCHDOG_HWND.load()?;
    // SAFETY: IsWindow 是纯查询，对任意句柄值安全返回布尔。
    unsafe { IsWindow(Some(hwnd)) }.as_bool().then_some(hwnd)
}

pub fn get_taskbar_hwnd() -> Option<HWND> {
    if let Some(hwnd) = TASKBAR_HWND.load() {
        // SAFETY: IsWindow 是纯查询，对任意句柄值安全返回布尔。
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return Some(hwnd);
        }
        TASKBAR_HWND.clear();
    }
    // SAFETY: 静态类名 "Shell_TrayWnd"；FindWindowW 仅查询句柄。
    let hwnd = unsafe { FindWindowW(w!("Shell_TrayWnd"), w!("")).ok()? };
    TASKBAR_HWND.store(hwnd);
    Some(hwnd)
}

pub fn invalidate_taskbar_cache() {
    TASKBAR_HWND.clear();
}

/// 仅支持底部横向任务栏：`calc_widget_rect` 推导对竖排任务栏无效，且负坐标 `SetWindowPos` 不会报错。
fn is_horizontal_taskbar(rect: RECT) -> bool {
    rect.bottom - rect.top <= rect.right - rect.left
}

/// 有效 DPI 真值源：任务栏 DPI → 主窗口 DPI → 96 基准。
/// 嵌入后主窗口是跨进程 child，收不到 `WM_DPICHANGED`，须跟随顶层任务栏窗口的 DPI。
pub fn effective_dpi(hwnd: HWND) -> u32 {
    // SAFETY: 两个句柄都只用于纯查询 API；GetDpiForWindow 对任意窗口句柄安全返回
    // （取不到时返回 0），不解引用调用方内存。
    let taskbar_dpi = get_taskbar_hwnd().map_or(0, |h| unsafe { GetDpiForWindow(h) });
    let window_dpi = unsafe { GetDpiForWindow(hwnd) };
    pick_effective_dpi(taskbar_dpi, window_dpi)
}

fn pick_effective_dpi(taskbar_dpi: u32, window_dpi: u32) -> u32 {
    [taskbar_dpi, window_dpi]
        .into_iter()
        .find(|&dpi| dpi != 0)
        .unwrap_or(96)
}

/// 计算组件相对任务栏客户区的 `(x, y, w, h)`；竖排任务栏返回 `None` 走失败重试路径。
fn calc_widget_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    let h_taskbar = get_taskbar_hwnd()?;
    // SAFETY: "TrayNotifyWnd" 为系统托盘子窗口类名。
    let h_tray = unsafe { FindWindowExW(Some(h_taskbar), None, w!("TrayNotifyWnd"), w!("")).ok()? };

    let mut rc_tray = RECT::default();
    let mut rc_taskbar = RECT::default();
    unsafe {
        GetWindowRect(h_tray, &mut rc_tray).ok()?;
        GetWindowRect(h_taskbar, &mut rc_taskbar).ok()?;
    }

    if !is_horizontal_taskbar(rc_taskbar) {
        return None;
    }

    // 尺寸与位图/字体共用同一 DPI 真值源（见 `effective_dpi`）：任一处自行取
    // `GetDpiForWindow` 都会在「任务栏已换 DPI、子窗口尚未刷新」的窗口期分叉。
    let dpi = effective_dpi(hwnd);
    let display_width = dpi_scaled(DISPLAY_WIDTH, dpi);
    let display_height = dpi_scaled(DISPLAY_HEIGHT, dpi);
    let gap = dpi_scaled(GAP, dpi);

    let display_x = rc_tray.left - rc_taskbar.left - gap - display_width;
    let display_y = (rc_taskbar.bottom - rc_taskbar.top - display_height) / 2;

    Some((display_x, display_y, display_width, display_height))
}

/// 封装 `SetWindowLongPtrW` 错误判别协议：前值为 0 时须配合预先 `SetLastError(0)` 与事后 `GetLastError`。
fn set_window_long_checked(
    hwnd: HWND,
    index: WINDOW_LONG_PTR_INDEX,
    value: isize,
    action: &str,
) -> Result<(), String> {
    // SAFETY: hwnd 为调用方已校验有效的窗口句柄；两个 API 都是同步调用，不保留参数
    // 指针，也不解引用调用方内存。
    unsafe {
        SetLastError(WIN32_ERROR(0));
        if SetWindowLongPtrW(hwnd, index, value) == 0 {
            let last = GetLastError();
            if last.0 != 0 {
                return Err(format!("{action}失败: 0x{:08X}", last.0));
            }
        }
    }
    Ok(())
}

/// 执行完整五步嵌入序列并以后置 `GetParent` 断言收尾；失败返回 Err（不弹框，由调用方决定），全程保持 `EMBEDDED = false`。
pub fn embed_in_taskbar(hwnd: HWND) -> Result<(), String> {
    EMBEDDED.store(false, Ordering::Release);

    let (display_x, display_y, display_width, display_height) = calc_widget_rect(hwnd)
        .ok_or_else(|| "找不到 Shell_TrayWnd 或 TrayNotifyWnd".to_string())?;

    let h_taskbar = get_taskbar_hwnd().ok_or_else(|| "找不到 Shell_TrayWnd".to_string())?;

    // SAFETY: hwnd/h_taskbar 已校验有效；五步顺序不可调换（SetParent → GWL_STYLE →
    // WS_EX_LAYERED → SetWindowPos(SWP_FRAMECHANGED) → SetLayeredWindowAttributes）。
    unsafe {
        // SetParent 返回 NULL 存在歧义，父子关系由末尾 GetParent 后置断言裁决。
        SetParent(hwnd, Some(h_taskbar)).map_err(|e| format!("SetParent 嵌入任务栏失败: {e:?}"))?;

        set_window_long_checked(
            hwnd,
            GWL_STYLE,
            (WS_CHILD.0 | WS_VISIBLE.0) as isize,
            "覆盖 GWL_STYLE",
        )?;

        let current_ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        set_window_long_checked(
            hwnd,
            GWL_EXSTYLE,
            current_ex_style | (WS_EX_LAYERED.0 as isize),
            "重新应用 WS_EX_LAYERED",
        )?;

        SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            display_x,
            display_y,
            display_width,
            display_height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
        )
        .map_err(|e| format!("SetWindowPos 嵌入任务栏失败: {e:?}"))?;

        // WS_EX_LAYERED 在本调用成功前不可见，失败须返回 Err 供周期重试。
        SetLayeredWindowAttributes(hwnd, COLORREF(COLOR_KEY), 0, LWA_COLORKEY)
            .map_err(|e| format!("设置分层窗口属性失败: {e:?}"))?;
    }

    // 后置断言：`SetParent` 返回值有歧义，须实查父子关系再置 `EMBEDDED`。
    // SAFETY: GetParent 只查询父子关系，跨进程父窗口同样有效。
    if unsafe { GetParent(hwnd) }.ok() != Some(h_taskbar) {
        return Err("SetParent 后 GetParent 与任务栏不一致".to_string());
    }

    // 几何已重算提交，失效缓存令下个 tick 重新核对。
    invalidate_last_rect();
    EMBEDDED.store(true, Ordering::Release);
    Ok(())
}

/// 仅调整窗口物理宽高（`SWP_NOMOVE`），不检查 `EMBEDDED`（供 DPI 事务与回滚修复尺寸错配）。
pub fn align_window_size_to(hwnd: HWND, width: i32, height: i32) {
    // SAFETY: hwnd 是当前主窗口；SWP_NOMOVE 保留现位置，SWP_FRAMECHANGED 让样式变更
    // 生效，SWP_NOZORDER 不动层级，均不涉及跨进程内存。
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            width,
            height,
            SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOZORDER,
        );
    }
}

/// 已嵌入时把窗口尺寸回滚到位图尺寸（DPI 重建失败兜底，防止露色键底色）。
pub fn resize_embedded_window(hwnd: HWND, width: i32, height: i32) {
    if !EMBEDDED.load(Ordering::Acquire) {
        return;
    }
    align_window_size_to(hwnd, width, height);
}

/// 嵌入自愈守卫（2s 全屏检测 tick 调用）：静默重试至成功；返回 true 表示本轮刚重嵌入需重绘。
pub fn reembed_if_lost(hwnd: HWND) -> bool {
    // SAFETY: GetParent 只查询父子关系，跨进程子窗口同样有效；任务栏暂不存在时维持现状。
    if EMBEDDED.load(Ordering::Acquire)
        && get_taskbar_hwnd().is_none_or(|taskbar| unsafe { GetParent(hwnd).ok() == Some(taskbar) })
    {
        // 已嵌入即清零失败原因，避免恢复后再次失败漏记日志。
        clear_failure(&LAST_REEMBED_FAILURE);
        return false;
    }
    match embed_in_taskbar(hwnd) {
        Ok(()) => {
            clear_failure(&LAST_REEMBED_FAILURE);
            true
        }
        Err(e) => {
            // diag! 在 release 空展开，log_event! 才是现场证据通道，两者都保留。
            diag!("周期重嵌入任务栏失败: {e}");
            if report_failure_once(&LAST_REEMBED_FAILURE, &e) {
                log_event!("周期重嵌入任务栏失败: {e}");
            }
            false
        }
    }
}

/// 定位 `SetWindowPos` 标志：`size_locked` 时追加 `SWP_NOSIZE`（尺寸提交权归 `recovery::recover_dpi`）。
fn position_flags(size_locked: bool) -> SET_WINDOW_POS_FLAGS {
    let base = SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_NOZORDER;
    if size_locked { base | SWP_NOSIZE } else { base }
}

pub fn update_taskbar_position(hwnd: HWND) -> bool {
    // 未嵌入时禁止把任务栏客户区坐标应用到顶层窗口。
    if !EMBEDDED.load(Ordering::Acquire) {
        return false;
    }

    let Some((display_x, display_y, display_width, display_height)) = calc_widget_rect(hwnd) else {
        return false;
    };

    let target = (display_x, display_y, display_width, display_height);
    // 脏位或位图 DPI 落后时锁尺寸，避免出现「新窗口 + 旧位图」。
    let size_locked = DPI_DIRTY.load(Ordering::Acquire) || crate::renderer::dpi_is_stale(hwnd);
    if LAST_RECT.with(|lp| lp.get()) == Some(target) {
        return false;
    }

    let moved = unsafe {
        SetWindowPos(
            hwnd,
            None,
            display_x,
            display_y,
            display_width,
            display_height,
            position_flags(size_locked),
        )
        .is_ok()
    };
    // 仅在移动成功且未锁尺寸（完整几何已生效）时更新缓存。
    if moved && !size_locked {
        LAST_RECT.with(|lp| lp.set(Some(target)));
    }
    moved
}

#[cfg(test)]
pub(crate) use tests::is_embedded;

#[cfg(test)]
mod tests {

    use super::{
        LAST_RECT, LAST_REEMBED_FAILURE, invalidate_last_rect, is_horizontal_taskbar,
        pick_effective_dpi, position_flags,
    };
    use crate::util::{clear_failure, report_failure_once};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{SWP_NOSIZE, SWP_NOZORDER};

    #[test]
    fn test_calc_widget_rect_rejects_vertical_taskbar() {
        let vertical = RECT {
            left: 0,
            top: 0,
            right: 40,
            bottom: 1080,
        };
        assert!(!is_horizontal_taskbar(vertical));
        let horizontal = RECT {
            left: 0,
            top: 1040,
            right: 1920,
            bottom: 1080,
        };
        assert!(is_horizontal_taskbar(horizontal));
    }

    #[test]
    fn dpi_size_lock_keeps_window_size() {
        assert!(position_flags(true).contains(SWP_NOSIZE));
        assert!(!position_flags(false).contains(SWP_NOSIZE));
        // 两个分支都必须保持「不改 Z 序」，否则面板会被拉到任务栏图标之上/之下。
        assert!(position_flags(true).contains(SWP_NOZORDER));
        assert!(position_flags(false).contains(SWP_NOZORDER));
    }

    #[test]
    fn effective_dpi_prefers_taskbar_then_window_then_baseline() {
        assert_eq!(pick_effective_dpi(144, 96), 144);
        assert_eq!(pick_effective_dpi(0, 120), 120);
        assert_eq!(pick_effective_dpi(0, 0), 96);
    }

    #[test]
    fn invalidate_last_rect_clears_committed_cache() {
        LAST_RECT.with(|c| c.set(Some((1, 2, 3, 4))));
        invalidate_last_rect();
        assert_eq!(LAST_RECT.with(|c| c.get()), None);
    }

    #[test]
    fn reembed_failure_state_is_cleared_on_recovery() {
        clear_failure(&LAST_REEMBED_FAILURE);
        assert!(report_failure_once(&LAST_REEMBED_FAILURE, "嵌入失败"));
        assert_eq!(
            LAST_REEMBED_FAILURE.with(|c| c.borrow().clone()),
            Some("嵌入失败".to_string())
        );
        clear_failure(&LAST_REEMBED_FAILURE);
        assert_eq!(LAST_REEMBED_FAILURE.with(|c| c.borrow().clone()), None);
    }

    // 跨模块冒烟测试观测口（仅测试构建存在）。
    pub(crate) fn is_embedded() -> bool {
        super::EMBEDDED.load(std::sync::atomic::Ordering::Acquire)
    }
}
