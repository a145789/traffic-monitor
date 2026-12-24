//! 编译期常量。运行时可变状态见 `state.rs`。

use windows::Win32::UI::WindowsAndMessaging::WM_USER;

pub const VERSION: &str = env!("TRAFFIC_MONITOR_VERSION");

/// 是否为开发版构建；真值源是 `build.rs` 注入的环境变量，不是版本号后缀。
pub const DEV_BUILD: bool = option_env!("TRAFFIC_MONITOR_DEV_BUILD").is_some();

pub const APP_NAME: &str = "TrafficMonitor";
pub const APP_TITLE: &str = "Traffic Monitor";
pub const WINDOW_CLASS: &str = "TrafficMonitorWnd";
pub const WATCHDOG_CLASS: &str = "TrafficMonitorWatchdog";
pub const MUTEX_NAME: &str = "TrafficMonitor_Mutex_Instance";
/// 会话级更新互斥量名（无 `Global\` 前缀）；跨会话残留由缓存文件锁兜底。
pub const UPDATE_MUTEX_NAME: &str = "TrafficMonitor_Mutex_Update";
/// 父进程身份绑定参数（PID + 创建时刻 FILETIME 十进制），用于防止 PID 复用误判。
pub const PARENT_PID_ARG: &str = "--parent-pid";
pub const PARENT_START_ARG: &str = "--parent-start";
/// 安装交接临时副本的模式参数（在 `main()` 单例锁前拦截）。
pub const UPDATE_INSTALL_ARG: &str = "--update-install";
/// 交接载荷：已校验安装包路径（副本须重验哈希后再启动）。
pub const INSTALLER_PATH_ARG: &str = "--installer-path";
/// 交接载荷：安装包期望 SHA-256（大写 hex，来自 `version.txt`）。
pub const INSTALLER_HASH_ARG: &str = "--installer-hash";
/// 交接载荷：主程序安装路径（副本位于临时目录，`current_exe()` 非主程序）。
pub const APP_EXE_ARG: &str = "--app-exe";
pub const REG_PATH_APP: &str = "Software\\Traffic Monitor";
pub const REG_PATH_RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
pub const REG_PATH_PERSONALIZE: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";
/// 调试日志开关（REG_DWORD：1=开，0/缺失=关；重启生效）。
pub const REG_VALUE_DEBUG_LOG: &str = "EnableDebugLog";
/// `%LOCALAPPDATA%` 下共享数据目录名（日志、更新缓存与交接副本）。
pub const APP_DATA_DIR_NAME: &str = "Traffic Monitor";
pub const DEBUG_LOG_FILE_NAME: &str = "debug.log";
pub const DEBUG_LOG_MAX_BYTES: u64 = 256 * 1024;
/// 连续写失败达此值即在进程内停写（不改注册表值）。
pub const DEBUG_LOG_DISABLE_AFTER_FAILURES: u32 = 3;

pub const DISPLAY_WIDTH: i32 = 160;
pub const DISPLAY_HEIGHT: i32 = 32;
/// 组件右缘与托盘区（`TrayNotifyWnd`）左缘间距（96-DPI 基准）；须非负，文字实际留白 = `GAP + LAYOUT_SPEED_MARGIN`。
pub const GAP: i32 = 4;

// 列宽不设常量，由 `renderer::Layout::measure` 按当前字体实测。
/// 标签（`CPU:` / `MEM:`）左边界留白（96-DPI 基准）。
pub const LAYOUT_LEFT_MARGIN: i32 = 2;
/// 网速文本右边界留白（96-DPI 基准）。
pub const LAYOUT_SPEED_MARGIN: i32 = 4;
/// 冒号与百分比数值列间距（96-DPI 基准）。
pub const LAYOUT_VALUE_GAP: i32 = 1;
/// 箭头与网速数值列间距（96-DPI 基准）。
pub const LAYOUT_ARROW_GAP: i32 = 1;

pub const WM_USER_NETWORK_DISCONNECTED: u32 = WM_USER + 3;
pub const WM_USER_NETWORK_RECONNECTED: u32 = WM_USER + 4;
pub const WM_USER_UPDATE_ACTION: u32 = WM_USER + 5;
pub const WM_USER_QUIT_REQUEST: u32 = WM_USER + 6;
pub const WM_APP_TRAY: u32 = WM_USER + 100;

pub const TIMER_ID_NETWORK: usize = 1;
pub const TIMER_ID_CPU_MEM: usize = 2;
pub const TIMER_ID_FULLSCREEN: usize = 3;
pub const TIMER_ID_AUTO_UPDATE: usize = 4;
pub const TIMER_ID_REBUILD_RETRY: usize = 5;
pub const TIMER_ID_RECOVERY: usize = 6;
pub const TIMER_ID_INIT_TRIM: usize = 99;

pub const TIMER_INTERVAL_NETWORK: u32 = 1000;
pub const TIMER_INTERVAL_NETWORK_BACKOFF: u32 = 15000;
pub const TIMER_INTERVAL_FULLSCREEN: u32 = 2000;
pub const TIMER_INTERVAL_REBUILD_RETRY_MIN: u32 = 1000;
pub const TIMER_INTERVAL_REBUILD_RETRY_MAX: u32 = 60000;
pub const TIMER_INTERVAL_RECOVERY: u32 = 60 * 1000;
pub const TIMER_INTERVAL_RECOVERY_MAX: u32 = 10 * 60 * 1000;
pub const TIMER_INTERVAL_INIT_TRIM: u32 = 10000;
pub const CPU_MEM_INTERVAL: u32 = 5000;
pub const TIMER_COALESCING_TOLERANCE_MS: u32 = 100;
pub const BACKOFF_ZERO_THRESHOLD: u32 = 5;

pub const BLACKLIST_REFRESH_SECS: u64 = 30;

pub const VERSION_METADATA_MAX_BYTES: usize = 4 * 1024;
pub const INSTALLER_MAX_BYTES: usize = 256 * 1024 * 1024;
pub const HTTP_READ_CHUNK_BYTES: usize = 64 * 1024;
/// WinHTTP 解析/连接/发送/接收统一超时（毫秒）。
pub const HTTP_TIMEOUT_MS: i32 = 15000;

pub const AUTO_CHECK_COOLDOWN_SECS: u64 = 3600;
pub const AUTO_CHECK_ERROR_COOLDOWN_SECS: u64 = 300;
/// `SUSPEND_REASON_MONITOR` 的超长 TTL（秒）：显示器开关无可靠只读探针，保守取 12h 避免误冻结假活。
pub const SUSPEND_MONITOR_TTL_SECS: u64 = 12 * 60 * 60;
/// 外部进程启动（安装器/补拉起主程序）与临时文件瞬态占用重试上限与间隔。
pub const INSTALLER_LAUNCH_MAX_ATTEMPTS: u32 = 3;
pub const INSTALLER_LAUNCH_RETRY_DELAY_MS: u64 = 400;

pub const UPDATE_FETCH_RETRY_DELAY_MS: u64 = 500;
/// 更新工作线程栈保留量（字节）：给 `Command::spawn` 留足余量（按需提交页面）。
pub const UPDATE_WORKER_STACK_BYTES: usize = 256 * 1024;

/// 等待进程状态到位的通用上限与轮询间隔（`--quit`、主实例退出、协调者退出）；
/// 与 `installer.iss::GracefulWaitTimeoutMs` 同步。
pub const MAIN_EXIT_WAIT_TIMEOUT_MS: u32 = 5000;
pub const MAIN_EXIT_POLL_INTERVAL_MS: u64 = 50;

/// 安装器退出码 0 后等待单例互斥量出现的上限（毫秒）；轮询间隔复用 `MAIN_EXIT_POLL_INTERVAL_MS`。
pub const INSTALLER_SETTLE_TAKEOVER_WAIT_MS: u64 = 2000;

/// 等待安装器退出的上限（毫秒，交 `WaitForSingleObject`），防止不可抑制消息框导致无限卡死。
pub const INSTALLER_EXIT_WAIT_TIMEOUT_MS: u32 = 30 * 60 * 1000;

/// 补拉起主进程时的一次性参数：推迟首个自动检查冷却（不是「由更新拉起」的通用判据）。
pub const RELAUNCHED_BY_UPDATE_ARG: &str = "--relaunched-by-update";

/// 临时安装包缓存有效期（秒）；有效期内是否复用由哈希校验决定。
pub const INSTALLER_CACHE_MAX_AGE_SECS: u64 = 7 * 24 * 3600;

/// 交接副本残留清理门槛（秒），避开活跃交接的「复制 → spawn」窗口。
pub const UPDATE_HELPER_STALE_SECS: u64 = 300;

/// 自动更新定时器短轮询间隔（须远小于冷却时长）；是否检查由 `NEXT_CHECK_TIME` 唯一裁决。
pub const TIMER_INTERVAL_AUTO_UPDATE: u32 = 60 * 1000;

pub const COLOR_KEY: u32 = 0x00FF00FF;
pub const COLOR_DARK_TEXT: u32 = 0x00282828;
pub const COLOR_LIGHT_TEXT: u32 = 0x00FFFFFF;

pub const FONT_BASE_SIZE: i32 = 13;
pub const FONT_FACE_NAME: &str = "Segoe UI";
pub const FONT_WEIGHT_NORMAL: i32 = 400;

/// 托盘图标资源 ID（与 `build.rs` `winresource::set_icon` 默认 ID 关联）。
pub const TRAY_ICON_RESOURCE_ID: u16 = 1;

/// 流式 SHA-256 单次读缓冲大小（字节）。
pub const HASH_READ_BUF_BYTES: usize = 8 * 1024;

pub const MENU_ID_AUTOSTART: u32 = 1001;
pub const MENU_ID_EXIT: u32 = 1002;
pub const MENU_ID_AUTO_UPDATE_TOGGLE: u32 = 1005;
pub const MENU_ID_CHECK_UPDATE_MANUAL: u32 = 1006;

pub const LOWORD_MASK: u32 = 0xFFFF;
