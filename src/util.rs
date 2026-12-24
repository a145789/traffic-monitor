use std::cell::RefCell;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::LocalKey;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, FILETIME, GetLastError, HANDLE, HWND,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Power::HPOWERNOTIFY;
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_LOW, OpenMutexW,
    OpenProcess, OpenProcessToken, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, ProcessMemoryPriority, ProcessPowerThrottling,
    SYNCHRONIZATION_SYNCHRONIZE, SetProcessInformation, SetProcessWorkingSetSize,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowThreadProcessId, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MESSAGEBOX_RESULT,
    MESSAGEBOX_STYLE, MessageBoxW,
};
use windows::core::PCWSTR;
use windows_registry::CURRENT_USER;

use crate::config::{
    APP_DATA_DIR_NAME, APP_TITLE, DEBUG_LOG_DISABLE_AFTER_FAILURES, DEBUG_LOG_FILE_NAME,
    DEBUG_LOG_MAX_BYTES, REG_PATH_APP, REG_VALUE_DEBUG_LOG,
};

/// `str` → NUL 结尾 UTF-16；路径与外部原始数据请改用 [`os_to_wide`]（无损）。
pub fn to_wide(s: &str) -> Vec<u16> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend(s.encode_utf16());
    v.push(0);
    v
}

/// 将宽切片截断拷入定长 `dst` 并保证尾 NUL（空 `dst` 直接返回）。
pub fn copy_wide_truncated(dst: &mut [u16], src: &[u16]) {
    if dst.is_empty() {
        return;
    }
    let copy_len = (src.len() + 1).min(dst.len()) - 1;
    dst[..copy_len].copy_from_slice(&src[..copy_len]);
    dst[copy_len] = 0;
}

/// `OsStr` → NUL 结尾 UTF-16。Windows 上可无损转宽字符，不经 `String` 中转：
/// 含非 Unicode 可解码字符的路径不会被替换成 U+FFFD。
pub fn os_to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut v: Vec<u16> = s.encode_wide().collect();
    v.push(0);
    v
}

/// 全项目唯一的 `base * dpi / 96` 舍入实现（`renderer::Layout::measure` 从已舍入宽高反推比例，不经本函数）。
pub fn dpi_scaled(base: i32, dpi: u32) -> i32 {
    ((base as f64) * (dpi as f64) / 96.0).round() as i32
}

/// `FILETIME`（高低 32 位）拼为 100ns 滴答计数的 `u64`（高 32 位在前）。
/// CPU 采样（`GetSystemTimes`）与进程创建时刻复核（`GetProcessTimes`）共用。
pub fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

/// 从 `HRESULT_FROM_WIN32`（`0x8007_xxxx`）还原裸 Win32 错误码；其余返回 `None`。
pub fn win32_code_from_hresult(code: u32) -> Option<u32> {
    const FACILITY_WIN32_HRESULT_PREFIX: u32 = 0x8007_0000;
    (code & 0xFFFF_0000 == FACILITY_WIN32_HRESULT_PREFIX).then_some(code & 0xFFFF)
}

/// 取错误码用于日志：能折回裸 Win32 码就用裸码，否则回落到 `HRESULT` 原文——
/// 取不到码时也不能让日志空掉，那一类 `Err` 正是最需要原样留痕的。
pub fn win32_error_code(err: &windows::core::Error) -> u32 {
    let hresult = err.code().0 as u32;
    win32_code_from_hresult(hresult).unwrap_or(hresult)
}

/// 读当前进程令牌提权标志；查询失败返回 `None`（调用方须保守处理，勿等同 `Some(false)`）。
pub fn current_process_is_elevated() -> Option<bool> {
    // SAFETY: GetCurrentProcess 返回当前进程伪句柄，不需关闭；token 句柄成功取得后
    // 在本函数内关闭一次。
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let elevated = token_is_elevated(token);
        let _ = CloseHandle(token);
        elevated
    }
}

/// 读窗口所属进程提权标志（仅申请 `PROCESS_QUERY_LIMITED_INFORMATION` + `TOKEN_QUERY`）。
pub fn window_process_is_elevated(hwnd: HWND) -> Option<bool> {
    let mut pid = 0u32;
    // SAFETY: 只写本地 u32；hwnd 为调用方持有的窗口句柄，本 API 仅做查询，
    // 对任意句柄值安全返回（取不到所属进程时 pid 保持 0）。
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }
    // SAFETY: OpenProcess 只请求查询权限、不继承句柄；进程句柄与令牌句柄各关闭一次，
    // 且都只在本函数内使用。
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token).is_ok();
        let elevated = if opened {
            token_is_elevated(token)
        } else {
            None
        };
        if opened {
            let _ = CloseHandle(token);
        }
        let _ = CloseHandle(process);
        elevated
    }
}

fn token_is_elevated(token: HANDLE) -> Option<bool> {
    let mut info = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: info 为本地 TOKEN_ELEVATION，长度按 `size_of` 原样给出，GetTokenInformation
    // 同步写入且不超过该长度；returned 为本地 u32。token 的有效性由调用方保证
    // （它来自成功的 OpenProcessToken，且在本函数返回前不被关闭）。
    unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(std::ptr::from_mut(&mut info).cast::<core::ffi::c_void>()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .ok()?;
    }
    Some(info.TokenIsElevated != 0)
}

/// 全项目唯一 `CreateMutexW` 入口：命中已存在时 API 返回 `Ok` 且带外 `GetLastError == ERROR_ALREADY_EXISTS`。
/// 已存在或创建失败均返回 `None`（创建失败回调 `on_create_error`）。
pub fn acquire_exclusive_mutex(
    name: &str,
    on_create_error: impl FnOnce(windows::core::Error),
) -> Option<crate::ffi_guard::MutexGuard> {
    let mutex_name = to_wide(name);
    // SAFETY: mutex_name 以 NUL 结尾，且在本函数返回前保持存活与不可变；CreateMutexW
    // 只同步读取缓冲区，不保留指针。成功返回的句柄是全新取得的独占所有权，经下面互斥的
    // 两条分支移入 MutexGuard 或就地关闭，各只执行一次。
    let handle = match unsafe { CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr())) } {
        Ok(handle) => handle,
        Err(e) => {
            on_create_error(e);
            return None;
        }
    };
    // SAFETY: 紧接 CreateMutexW 读取 last-error，中间无其它可覆盖它的 Win32 调用。
    // 勿改为读返回的 Err：ERROR_ALREADY_EXISTS 是这条 API 文档指定的带外输出通道，
    // 命中「已有实例」时 CreateMutexW 恰恰返回 Ok，Err 分支上根本没有它。
    let last = unsafe { GetLastError() };
    if last == ERROR_ALREADY_EXISTS {
        // 重复路径：句柄不交给 MutexGuard，须在此自行关闭，避免「拿到句柄却不归还」。
        // SAFETY: handle 由紧邻的 CreateMutexW 成功返回，仅关闭一次。
        let _ = unsafe { CloseHandle(handle) };
        return None;
    }
    Some(crate::ffi_guard::MutexGuard(handle))
}

/// 单例互斥量是否存在；任何错误（含 `ACCESS_DENIED`）均保守视为不存在。
pub fn main_instance_exists() -> bool {
    let name = to_wide(crate::config::MUTEX_NAME);
    // SAFETY: name 以 NUL 结尾；句柄仅用于存在性探测，成功取得时立即关闭。
    // 最小权限：SYNCHRONIZE 只够打开既有互斥量做存在性探测。
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
        Ok(handle) => {
            // SAFETY: handle 由紧邻的 OpenMutexW 成功返回，仅关闭一次。
            unsafe {
                let _ = CloseHandle(handle);
            }
            true
        }
        Err(_) => false,
    }
}

/// 轮询等待单例互斥量出现；超时参数由调用方按判错代价传入。
pub fn wait_main_instance_appear(timeout_ms: u64, poll_interval_ms: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        if main_instance_exists() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(poll_interval_ms));
    }
}

/// `HWND` 的原子存储：「0 为空位」约定与内存序配对收口一处。
///
/// - `store`/`clear`（Release）：发布新句柄 / 无条件归零（缓存失效）。
/// - `load`（Acquire）：0 映射为 `None`；不做 `IsWindow` 校验，有效性由调用方查询。
/// - `take`（AcqRel `swap(0)`）：取走语义，重建/注销路径专用；误用会清零丢句柄。
pub struct AtomicHwnd(std::sync::atomic::AtomicIsize);

impl AtomicHwnd {
    pub const fn new() -> Self {
        Self(std::sync::atomic::AtomicIsize::new(0))
    }

    pub fn store(&self, hwnd: HWND) {
        self.0
            .store(hwnd.0 as isize, std::sync::atomic::Ordering::Release);
    }

    pub fn load(&self) -> Option<HWND> {
        let raw = self.0.load(std::sync::atomic::Ordering::Acquire);
        if raw == 0 {
            None
        } else {
            Some(HWND(raw as *mut std::ffi::c_void))
        }
    }

    pub fn take(&self) -> Option<HWND> {
        let raw = self.0.swap(0, std::sync::atomic::Ordering::AcqRel);
        if raw == 0 {
            None
        } else {
            Some(HWND(raw as *mut std::ffi::c_void))
        }
    }

    pub fn clear(&self) {
        self.0.store(0, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub fn store_raw(&self, raw: isize) {
        self.0.store(raw, std::sync::atomic::Ordering::Release);
    }
}

/// `HPOWERNOTIFY` 的原子存储：与 [`AtomicHwnd`] 同构单列。
/// 内存序契约一致（`store`/`clear` 用 Release，`load` 用 Acquire，`take` 用 AcqRel）。
pub struct AtomicPowerNotify(std::sync::atomic::AtomicIsize);

impl AtomicPowerNotify {
    pub const fn new() -> Self {
        Self(std::sync::atomic::AtomicIsize::new(0))
    }

    pub fn store(&self, handle: HPOWERNOTIFY) {
        self.0.store(handle.0, std::sync::atomic::Ordering::Release);
    }

    pub fn load(&self) -> Option<HPOWERNOTIFY> {
        let raw = self.0.load(std::sync::atomic::Ordering::Acquire);
        if raw == 0 {
            None
        } else {
            Some(HPOWERNOTIFY(raw))
        }
    }

    pub fn take(&self) -> Option<HPOWERNOTIFY> {
        let raw = self.0.swap(0, std::sync::atomic::Ordering::AcqRel);
        if raw == 0 {
            None
        } else {
            Some(HPOWERNOTIFY(raw))
        }
    }
}

pub fn module_instance() -> Result<windows::Win32::Foundation::HINSTANCE, String> {
    // SAFETY: GetModuleHandleW(None) 查询当前进程模块，无指针参数。
    unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }
        .map(Into::into)
        .map_err(|e| format!("获取模块句柄失败: {e:?}"))
}

pub fn message_box(msg: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let title = to_wide(APP_TITLE);
    let msg_wide = to_wide(msg);
    // SAFETY: title/msg_wide 含尾 NUL，在 MessageBoxW 返回前存活。
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(msg_wide.as_ptr()),
            PCWSTR(title.as_ptr()),
            style,
        )
    }
}

pub fn show_error(msg: &str) {
    message_box(msg, MB_OK | MB_ICONERROR);
}

pub fn show_info(msg: &str) {
    message_box(msg, MB_OK | MB_ICONINFORMATION);
}

/// 仅降内存优先级（不影响 CPU 调度，常驻主进程可用；子进程会继承）。
pub fn set_low_memory_priority() {
    // SAFETY: MEMORY_PRIORITY_INFORMATION 为 Win32 API 要求的固定布局，
    // 指针只在同步调用期间有效；当前进程伪句柄无需关闭。
    unsafe {
        let memory = MEMORY_PRIORITY_INFORMATION {
            MemoryPriority: MEMORY_PRIORITY_LOW,
        };
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessMemoryPriority,
            &memory as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        );
    }
}

/// 标记为后台低优先级（EcoQoS + 低内存优先级）；仅用于 `--check-update` / `--update-install` 子进程。
pub fn configure_background_process() {
    // SAFETY: PROCESS_POWER_THROTTLING_STATE 为 Win32 API 要求的固定布局，
    // 指针只在同步调用期间有效；当前进程伪句柄无需关闭。
    unsafe {
        let power = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        };
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &power as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }

    set_low_memory_priority();
}

/// 开发期静默失败诊断埋点（debug 走 `OutputDebugStringW`，release 空展开）。
#[cfg(debug_assertions)]
macro_rules! diag {
    ($($arg:tt)*) => {{
        let msg = ::std::format!("traffic-monitor: {}", ::std::format_args!($($arg)*));
        let wide: Vec<u16> = msg.encode_utf16().chain(::std::iter::once(0)).collect();
        // SAFETY: wide 以 NUL 结尾，且仅在本次同步调用期间存活。
        #[allow(unused_unsafe)]
        unsafe {
            ::windows::Win32::System::Diagnostics::Debug::OutputDebugStringW(
                ::windows::core::PCWSTR(wide.as_ptr()),
            );
        }
    }};
}

/// release 版本：整体空展开，但保留 `format_args!` 的形式校验（含参数是否
/// 在作用域内），避免 debug/release 之间的格式串漂移与 unused 变量告警。
#[cfg(not(debug_assertions))]
macro_rules! diag {
    ($($arg:tt)*) => {{ if false { let _ = ::std::format_args!($($arg)*); } }};
}

pub(crate) use diag;

/// release 日志开关快照（真值源为注册表 `REG_PATH_APP\EnableDebugLog`）；写失败达阈值后仅置 false（不改注册表）。
/// 写：`refresh_debug_log_flag` / `write_debug_log`；读：`log_event!`（`Relaxed`）。
static DEBUG_LOG_ENABLED: AtomicBool = AtomicBool::new(false);
/// 连续写失败计数；成功一次即清零。Relaxed（与开关同理）。
static DEBUG_LOG_CONSEC_FAILURES: AtomicU32 = AtomicU32::new(0);

pub fn debug_log_enabled() -> bool {
    DEBUG_LOG_ENABLED.load(Ordering::Relaxed)
}

pub fn refresh_debug_log_flag() {
    let on = reg_read_dword(REG_PATH_APP, REG_VALUE_DEBUG_LOG)
        .map(|v| v != 0)
        .unwrap_or(false);
    DEBUG_LOG_ENABLED.store(on, Ordering::Relaxed);
    DEBUG_LOG_CONSEC_FAILURES.store(0, Ordering::Relaxed);
}

/// 调试日志落盘（`%LOCALAPPDATA%\Traffic Monitor\debug.log`，环形截断）。
///
/// 调用前必须已由 `log_event!` 门控（热路径只付一次原子读）。任何失败静默丢弃并
/// 计入连续失败，达阈值自动关开关：不 panic、不弹框、不阻塞 UI 线程。
pub fn write_debug_log(line: &str) {
    if append_debug_log(&debug_log_path(), line).is_ok() {
        DEBUG_LOG_CONSEC_FAILURES.store(0, Ordering::Relaxed);
    } else {
        let n = DEBUG_LOG_CONSEC_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
        if failures_should_disable(n) {
            DEBUG_LOG_ENABLED.store(false, Ordering::Relaxed);
        }
    }
}

fn failures_should_disable(consec_failures: u32) -> bool {
    consec_failures >= DEBUG_LOG_DISABLE_AFTER_FAILURES
}

/// 失败序列去重：同因连续出现只返回一次 true，原因变化或 `clear_failure` 后重置。
pub fn report_failure_once(slot: &'static LocalKey<RefCell<Option<String>>>, reason: &str) -> bool {
    slot.with(|last| {
        let mut last = last.borrow_mut();
        if last.as_deref() == Some(reason) {
            return false;
        }
        *last = Some(reason.to_string());
        true
    })
}

/// 清空上次失败原因（成功或本就无需提交）。与 [`report_failure_once`] 共用同一份状态，
/// 这是「恢复后再失败仍要记一条」的前提。
pub fn clear_failure(slot: &'static LocalKey<RefCell<Option<String>>>) {
    slot.with(|last| {
        *last.borrow_mut() = None;
    });
}

/// `%LOCALAPPDATA%`；缺失时回退 temp（安装包缓存同策略）。含非 Unicode 可解码字符时
/// `var_os` 无损直转，不经 `String` 中转。
fn local_appdata_base() -> std::path::PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// `%LOCALAPPDATA%\Traffic Monitor`：调试日志与更新缓存/交接副本的共享落盘目录。
pub fn app_data_dir() -> std::path::PathBuf {
    local_appdata_base().join(APP_DATA_DIR_NAME)
}

fn debug_log_path() -> std::path::PathBuf {
    debug_log_path_for_base(&local_appdata_base())
}

fn debug_log_path_for_base(base: &std::path::Path) -> std::path::PathBuf {
    base.join(APP_DATA_DIR_NAME).join(DEBUG_LOG_FILE_NAME)
}

fn append_debug_log(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::metadata(path)
        .map(|m| m.len() > DEBUG_LOG_MAX_BYTES)
        .unwrap_or(false)
    {
        truncate_debug_log(path);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 单次 write_all 落盘，防止多写者（UI/更新线程/子进程）并发交错半行。
    let record = format!("[{now}] {line}\n");
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(record.as_bytes())?;
    Ok(())
}

/// 环形截断：只保留尾部一半；截断失败由本次追加写一并承担（调用方统一计数）。
fn truncate_debug_log(path: &std::path::Path) {
    let keep = (DEBUG_LOG_MAX_BYTES / 2) as usize;
    if let Ok(content) = std::fs::read(path) {
        let start = content.len().saturating_sub(keep);
        let _ = std::fs::write(path, &content[start..]);
    }
}

/// release 现场诊断埋点（写 `%LOCALAPPDATA%\Traffic Monitor\debug.log`）。
///
/// 与 `diag!` 分工：`diag!` 只服务开发期，本宏服务 release 现场。开关关闭时仅一次
/// Relaxed 原子读即返回：`format!` 不求值，无系统调用、无分配。开启且写失败时静默
/// 丢弃并计数，达阈值自动关开关（见 `write_debug_log`）。
macro_rules! log_event {
    ($($arg:tt)*) => {{
        if $crate::util::debug_log_enabled() {
            $crate::util::write_debug_log(&::std::format!($($arg)*));
        }
    }};
}

pub(crate) use log_event;

pub fn reg_read_dword(subkey: &str, value_name: &str) -> Option<u32> {
    CURRENT_USER
        .open(subkey)
        .and_then(|key| key.get_u32(value_name))
        .ok()
}

pub fn reg_write_dword(subkey: &str, value_name: &str, value: u32) -> bool {
    CURRENT_USER
        .create(subkey)
        .and_then(|key| key.set_u32(value_name, value))
        .is_ok()
}

pub fn reg_read_string(subkey: &str, value_name: &str) -> Option<String> {
    CURRENT_USER
        .open(subkey)
        .and_then(|key| key.get_string(value_name))
        .ok()
}

pub fn reg_write_string(subkey: &str, value_name: &str, value: &str) -> bool {
    CURRENT_USER
        .create(subkey)
        .and_then(|key| key.set_string(value_name, value))
        .is_ok()
}

/// `OsStr` → REG_SZ 无损写入。自启项等路径值请走本函数：
/// `reg_write_string` 的 `&str` 接口会把非 Unicode 路径堵死在 `to_string_lossy()`。
/// 布局与 `set_string` 同：`os_to_wide` 恒含尾 NUL，逐码元 reinterpret 为 LE 字节流
/// 后按 `Type::String` 原样写入，不经 `String` 中转。
pub fn reg_write_string_os(subkey: &str, value_name: &str, value: &std::ffi::OsStr) -> bool {
    let wide = os_to_wide(value);
    // SAFETY: u16 LE 码元与 REG_SZ 字节布局逐字节对应；wide 非空含尾 NUL，切片不逃逸。
    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
    CURRENT_USER
        .create(subkey)
        .and_then(|key| key.set_bytes(value_name, windows_registry::Type::String, bytes))
        .is_ok()
}

/// 删除注册表值；值不存在时返回 `false`（调用方按「已经不在」处理）。
///
/// 必须用 `write()` 打开：`open()` 只请求 KEY_READ，而 `RegDeleteValueW` 需要
/// KEY_SET_VALUE，用只读句柄删除会恒失败于 ERROR_ACCESS_DENIED。
pub fn reg_remove_value(subkey: &str, value_name: &str) -> bool {
    CURRENT_USER
        .options()
        .write()
        .open(subkey)
        .and_then(|key| key.remove_value(value_name))
        .is_ok()
}

/// 修剪当前进程工作集（物理页面退到 Standby List）。
///
/// 适合挂起、初始化后等一次性场景调用；不要用于常规周期性 trim，否则页面反复
/// 进出 Standby，工作集可能反弹到更高水位。
pub fn trim_working_set() {
    // SAFETY: GetCurrentProcess() 返回当前进程伪句柄，不需关闭；
    // (usize::MAX, usize::MAX) 是系统约定的工作集修剪命令。
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_to_wide_nul_terminated() {
        let w = to_wide("hello");
        assert_eq!(w.last(), Some(&0));
        let without_nul = &w[..w.len() - 1];
        let expected: Vec<u16> = "hello".encode_utf16().collect();
        assert_eq!(without_nul, expected);
    }

    #[test]
    fn test_to_wide_empty() {
        let w = to_wide("");
        assert_eq!(w, vec![0]);
    }

    #[test]
    fn test_to_wide_unicode() {
        let w = to_wide("\u{2191}\u{2193}");
        let without_nul = &w[..w.len() - 1];
        assert_eq!(without_nul, &[0x2191u16, 0x2193u16]);
    }

    #[test]
    fn test_to_wide_roundtrip() {
        let original = "Traffic Monitor 监控";
        let w = to_wide(original);
        let without_nul = &w[..w.len() - 1];
        let rt = String::from_utf16(without_nul).unwrap();
        assert_eq!(rt, original);
    }

    #[test]
    fn test_copy_wide_truncated_fits_and_truncates() {
        let mut dst = [0xFFFFu16; 4];
        copy_wide_truncated(&mut dst, &to_wide("ab"));
        assert_eq!(dst, [b'a' as u16, b'b' as u16, 0, 0]);

        let mut dst = [0xFFFFu16; 3];
        copy_wide_truncated(&mut dst, &to_wide("abcd"));
        assert_eq!(dst, [b'a' as u16, b'b' as u16, 0]);

        let mut dst: [u16; 0] = [];
        copy_wide_truncated(&mut dst, &to_wide("ab"));
    }

    #[test]
    fn test_os_to_wide_matches_to_wide_on_ascii() {
        let w = os_to_wide(std::ffi::OsStr::new("C:\\Temp\\a.exe"));
        assert_eq!(w, to_wide("C:\\Temp\\a.exe"));
    }

    #[test]
    fn test_os_to_wide_preserves_lone_surrogate() {
        use std::os::windows::ffi::OsStringExt;
        let raw = std::ffi::OsString::from_wide(&[0x41u16, 0xD800u16, 0x42u16]);
        assert_eq!(
            os_to_wide(raw.as_os_str()),
            vec![0x41u16, 0xD800u16, 0x42u16, 0]
        );
        assert_ne!(to_wide(&raw.to_string_lossy()), os_to_wide(raw.as_os_str()));
    }

    #[test]
    fn test_dpi_scaled_matches_forward_formula() {
        for (base, dpi, expected) in [
            (170, 96, 170),
            (32, 96, 32),
            (-3, 96, -3),
            (13, 96, 13),
            (170, 144, 255),
            (32, 144, 48),
            (-3, 144, -5),
            (13, 144, 20),
            (170, 192, 340),
            (32, 192, 64),
            (76, 120, 95),
        ] {
            assert_eq!(dpi_scaled(base, dpi), expected, "base={base} dpi={dpi}");
        }
    }

    #[test]
    fn test_debug_log_path_layout() {
        let p = debug_log_path_for_base(std::path::Path::new("C:\\Base"));
        assert_eq!(
            p,
            std::path::Path::new("C:\\Base\\Traffic Monitor\\debug.log")
        );
    }

    #[test]
    fn test_debug_log_disable_threshold() {
        use crate::config::DEBUG_LOG_DISABLE_AFTER_FAILURES;
        assert!(!failures_should_disable(0));
        assert!(!failures_should_disable(
            DEBUG_LOG_DISABLE_AFTER_FAILURES - 1
        ));
        assert!(failures_should_disable(DEBUG_LOG_DISABLE_AFTER_FAILURES));
        assert!(failures_should_disable(
            DEBUG_LOG_DISABLE_AFTER_FAILURES + 1
        ));
    }

    #[test]
    fn test_log_event_disabled_writes_nothing() {
        assert!(!debug_log_enabled());
        let path = debug_log_path();
        let before = std::fs::read(&path).ok();
        log_event!("disabled-noop-marker");
        let after = std::fs::read(&path).ok();
        assert_eq!(before, after);
    }

    #[test]
    fn test_append_debug_log_ring_truncates() {
        use crate::config::DEBUG_LOG_MAX_BYTES;
        let dir = std::env::temp_dir().join(format!(
            "traffic-monitor-debuglog-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("debug.log");

        append_debug_log(&path, "hello").unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(first.contains("hello"));

        let big = vec![b'x'; DEBUG_LOG_MAX_BYTES as usize + 100];
        std::fs::write(&path, &big).unwrap();
        append_debug_log(&path, "tail").unwrap();
        let kept = std::fs::read(&path).unwrap();
        assert!(kept.len() < big.len(), "超限文件必须被截断");
        assert!(kept.ends_with(b"tail\n"), "截断后本次行必须保留");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_win32_code_from_hresult_folds_only_facility_win32() {
        use windows::Win32::Foundation::{
            E_FAIL, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS,
        };
        let hresult_from_win32 = |code: u32| 0x8007_0000 | code;
        assert_eq!(
            win32_code_from_hresult(hresult_from_win32(ERROR_CANCELLED.0)),
            Some(ERROR_CANCELLED.0)
        );
        assert_eq!(
            win32_code_from_hresult(hresult_from_win32(ERROR_FILE_NOT_FOUND.0)),
            Some(ERROR_FILE_NOT_FOUND.0)
        );
        assert_eq!(win32_code_from_hresult(E_FAIL.0 as u32), None);
        assert_eq!(
            win32_code_from_hresult(hresult_from_win32(ERROR_SUCCESS.0)),
            Some(ERROR_SUCCESS.0)
        );
    }

    #[test]
    fn test_current_process_elevation_is_queryable() {
        // 仅断言可查询性（不写死取值，避免提权环境假红）。
        assert!(
            current_process_is_elevated().is_some(),
            "必须能读到本进程令牌的提权状态"
        );
    }

    #[test]
    fn test_invalid_window_has_no_process_elevation() {
        // 取不到所属进程（空句柄）必须返回 None 而不是 Some(false)：
        // Some(false) 会让 main::de_elevate_self 把「查不到」当成「shell 未提权」，
        // 从而把组件托付给一个根本不该被信任的中转对象。
        assert_eq!(window_process_is_elevated(HWND(std::ptr::null_mut())), None);
    }

    #[test]
    fn test_reg_remove_value_deletes_with_write_access() {
        const SUBKEY: &str = "Software\\Traffic Monitor Test\\remove_value";
        const VALUE: &str = "probe";
        // 受限环境（沙箱、无 HKCU 写权限）写不进去就无从验证删除，直接跳过。这个守卫
        // 不掩盖被测缺陷：它盯的是写入，删除失败仍会让下面的断言变红。
        if !reg_write_string(SUBKEY, VALUE, "x") {
            return;
        }
        assert_eq!(reg_read_string(SUBKEY, VALUE).as_deref(), Some("x"));
        assert!(reg_remove_value(SUBKEY, VALUE), "有写权限时必须删除成功");
        assert_eq!(reg_read_string(SUBKEY, VALUE), None);
        assert!(!reg_remove_value(SUBKEY, VALUE));
        let _ = CURRENT_USER
            .options()
            .write()
            .open("Software")
            .and_then(|key| key.remove_tree("Traffic Monitor Test"));
    }
}
