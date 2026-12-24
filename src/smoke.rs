//! Windows 窗口过程与重建冒烟（opt-in，需真实 Explorer/任务栏，全局状态共享须串行）：
//! `cargo test --locked -- --ignored --test-threads=1`
//!
//! 残留缺口：电源句柄值域不透明，“注销先于 DestroyWindow”仅由代码评审覆盖。
//!
//! 发布前人工核对清单：
//! - 睡眠→唤醒后网速 1–2s、CPU/内存 5s 内恢复更新；跨不同缩放比显示器拖动。
//! - 断网手动检查更新提示失败；确认更新后主程序退出、安装器启动，装完显示新版本号。
//! - UAC 取消或安装中途结束安装器后，组件数秒内恢复且有中性未跑完提示。
//! - 自动拉起后任务管理器「已提升」列为「否」。

use std::sync::atomic::Ordering;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Input::Ime::ImmDisableIME;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, GetParent, GetWindowRect, IsWindow, KillTimer, SendMessageW, WM_DPICHANGED,
};

/// 串行 RAII fixture：建窗与清理配对，`Drop` 不 panic。
struct Fixture {
    main: HWND,
    watchdog: HWND,
}

impl Fixture {
    fn setup() -> Self {
        // SAFETY: 只改本进程输入法状态；首个顶层窗口之前调用，与生产一致。
        unsafe {
            let _ = ImmDisableIME(u32::MAX);
        }
        // 同一进程内串行跑多个用例时类已注册，忽略“已存在”失败；
        // 真缺类时后续建窗会 loud 失败，不会静默通过。
        let _ = crate::window::register_window_class();
        let _ = crate::window::register_watchdog_class();
        let renderer =
            crate::renderer::Renderer::new().expect("冒烟前置失败：Renderer::new 建 GDI 资源失败");
        crate::renderer::set_renderer(renderer);
        let watchdog =
            crate::window::create_watchdog_window().expect("冒烟前置失败：看门狗窗口创建失败");
        let main = crate::window::create_main_window().expect("冒烟前置失败：主窗口创建失败");
        super::CURRENT_MAIN_HWND.store(main);
        Self { main, watchdog }
    }

    fn main(&self) -> HWND {
        self.main
    }

    fn watchdog(&self) -> HWND {
        self.watchdog
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        crate::power::unregister_session_notification();
        crate::power::unregister_power_notifications();
        crate::tray::remove_tray_icon();
        // SAFETY: 两句柄同属本测试线程创建；KillTimer 对不存在的 ID 仅返回错误。
        unsafe {
            KillTimer(Some(self.watchdog), crate::config::TIMER_ID_RECOVERY).ok();
            KillTimer(Some(self.watchdog), crate::config::TIMER_ID_REBUILD_RETRY).ok();
        }
        // 重建用例会替换 CURRENT_MAIN_HWND：先清理当前登记值，再兜底 fixture 自持值；
        // IsWindow 守卫 + 同线程无他者并发，保证不 double-close。
        // SAFETY: IsWindow 纯查询；DestroyWindow 只发给仍存活的本线程窗口。
        if let Some(cur) = super::CURRENT_MAIN_HWND.take()
            && unsafe { IsWindow(Some(cur)) }.as_bool()
        {
            unsafe {
                let _ = DestroyWindow(cur);
            }
        }
        if unsafe { IsWindow(Some(self.main)) }.as_bool() {
            unsafe {
                let _ = DestroyWindow(self.main);
            }
        }
        if unsafe { IsWindow(Some(self.watchdog)) }.as_bool() {
            unsafe {
                let _ = DestroyWindow(self.watchdog);
            }
        }
        crate::window::invalidate_last_rect();
        crate::renderer::take_renderer();
        crate::state::DPI_DIRTY.store(false, Ordering::Release);
        crate::state::MONITOR_FULLSCREEN.store(false, Ordering::Release);
        crate::state::SUSPEND_REASONS.resume(crate::state::SUSPEND_REASON_SYSTEM);
        crate::state::SUSPEND_REASONS.resume(crate::state::SUSPEND_REASON_SESSION);
        crate::state::SUSPEND_REASONS.resume(crate::state::SUSPEND_REASON_MONITOR);
    }
}

fn require_taskbar() -> HWND {
    crate::window::get_taskbar_hwnd()
        .expect("冒烟前置失败：本机无 Explorer/任务栏，跳过前请先启动 explorer.exe")
}

#[test]
#[ignore]
fn build_and_embed_attaches_to_current_taskbar() {
    let fx = Fixture::setup();
    let taskbar = require_taskbar();
    crate::window::embed_in_taskbar(fx.main())
        .expect("嵌入任务栏失败：请确认 explorer.exe 正在运行");
    assert!(
        crate::window::is_embedded(),
        "embed_in_taskbar 返回 Ok 后 EMBEDDED 必须为真"
    );
    // SAFETY: fx.main 刚走完嵌入序列；GetParent 只查询父子关系，跨进程同样有效。
    let parent = unsafe { GetParent(fx.main()) }.ok();
    assert_eq!(parent, Some(taskbar), "嵌入后父窗口必须等于当前任务栏");
}

#[test]
#[ignore]
fn rebuild_rebinds_new_main_window() {
    let fx = Fixture::setup();
    // 重建内含嵌入，失败会弹框：先确认任务栏存在，让缺环境 loud 失败在断言处。
    require_taskbar();
    let old = super::current_main_hwnd().expect("fixture 应已登记主窗口");
    // 与生产启动尾段同顺序建立旧绑定，确保断言验证的是资源迁移而非仅新建成功。
    crate::power::register_power_notifications(old);
    crate::window::embed_in_taskbar(old).expect("旧窗口嵌入失败：请确认 explorer.exe 正在运行");
    assert!(
        super::bind_display_and_timers(old),
        "旧绑定尾段核心定时器须建起"
    );
    crate::power::register_session_notification(old);
    assert_eq!(
        crate::power::session_notify_hwnd(),
        Some(old),
        "旧窗口会话通知须已登记"
    );
    assert!(
        crate::power::power_notify_handle().is_some(),
        "旧窗口订阅须已登记"
    );
    assert!(
        crate::power::display_notify_handle().is_some(),
        "旧窗口订阅须已登记"
    );
    assert!(
        crate::power::suspend_notify_handle().is_some(),
        "旧窗口订阅须已登记"
    );
    assert_eq!(crate::tray::tray_owner(), Some(old), "旧窗口托盘须已绑定");
    assert!(
        !crate::state::DPI_DIRTY.load(Ordering::Acquire),
        "旧绑定成功后脏位须为干净"
    );
    // 刻意绕过 TaskbarCreated 路由，只测重建函数本身（路由依赖真实广播，属人工验收）。
    super::rebuild_main_window(fx.watchdog());
    let new = super::current_main_hwnd().expect("重建后 CURRENT_MAIN_HWND 必须换成新句柄");
    assert_ne!(old.0, new.0, "重建必须换句柄，旧句柄不得复用");
    assert!(crate::window::is_embedded(), "重建后 EMBEDDED 必须为真");
    // 句柄值域为 HWND 的绑定断言迁移到新柄；不透明电源句柄只断言在册。
    assert_eq!(
        crate::power::session_notify_hwnd(),
        Some(new),
        "会话通知必须从旧柄迁移到新柄"
    );
    assert_eq!(
        crate::tray::tray_owner(),
        Some(new),
        "托盘绑定必须从旧柄迁移到新柄"
    );
    assert!(
        crate::power::power_notify_handle().is_some(),
        "重建后 legacy 显示器订阅必须重绑"
    );
    assert!(
        crate::power::display_notify_handle().is_some(),
        "重建后控制台显示状态订阅必须重绑"
    );
    assert!(
        crate::power::suspend_notify_handle().is_some(),
        "重建后休眠定向订阅必须重绑"
    );
    // SAFETY: new 为重建刚登记的新主窗口；GetParent 只查询父子关系。
    let parent = unsafe { GetParent(new) }.ok();
    assert_eq!(
        parent,
        crate::window::get_taskbar_hwnd(),
        "重建后新窗口父级必须等于当前任务栏"
    );
    assert!(
        crate::suspend::retry_missing_timers(new),
        "重建后须无缺失定时器残留"
    );
    // 托盘无残留由 fixture 的 Drop 负责（remove_tray_icon），此处不断言系统托盘状态。
}

#[test]
#[ignore]
fn timers_converge_across_suspend_resume() {
    let fx = Fixture::setup();
    let missing = crate::suspend::sync_monitoring_timers(fx.main());
    assert!(
        missing.is_empty(),
        "正常态定时器应全部建起，缺失集合须为空：{missing:?}"
    );
    crate::suspend::suspend_system(fx.main(), crate::state::SUSPEND_REASON_SESSION);
    crate::suspend::resume_system(fx.main(), crate::state::SUSPEND_REASON_SESSION);
    let missing = crate::suspend::sync_monitoring_timers(fx.main());
    assert!(
        missing.is_empty(),
        "挂起→恢复对称后定时器仍须收敛为空：{missing:?}"
    );
}

#[test]
#[ignore]
fn dpi_change_transaction_commits_window_and_bitmap() {
    let fx = Fixture::setup();
    // 先确认跨进程嵌入可行，再预置脏位触发完整 DPI 事务并验证窗口与位图尺寸一致及探针幂等。
    require_taskbar();
    crate::window::embed_in_taskbar(fx.main())
        .expect("嵌入任务栏失败：请确认 explorer.exe 正在运行");
    crate::state::DPI_DIRTY.store(true, Ordering::Release);
    // SAFETY: fx.main 为本线程有效窗口；WM_DPICHANGED 分支忽略 wparam/lparam，
    // 不解引用任何指针；SendMessageW 同步投递、无悬垂。
    unsafe {
        SendMessageW(fx.main(), WM_DPICHANGED, Some(WPARAM(0)), Some(LPARAM(0)));
    }
    assert!(
        !crate::state::DPI_DIRTY.load(Ordering::Acquire),
        "WM_DPICHANGED 的 DPI 事务成功即清位（清位权仍只在 recover_dpi 内）"
    );
    let mut rc = RECT::default();
    assert!(
        // SAFETY: fx.main 为本线程有效窗口；GetWindowRect 为查询型调用，只写本地 RECT。
        unsafe { GetWindowRect(fx.main(), &mut rc) }.is_ok(),
        "GetWindowRect 须成功"
    );
    let mut bitmap = (0, 0);
    crate::renderer::with_renderer(|r| bitmap = r.bitmap_size());
    assert_eq!(
        (rc.right - rc.left, rc.bottom - rc.top),
        bitmap,
        "DPI 事务提交后窗口尺寸必须等于渲染器位图尺寸，否则 BitBlt 边缘会露色键底色"
    );
    // 同 DPI 下再探一次必须是空操作：周期 tick 每秒都会调用它，若每次都重建位图，
    // 「显示设置不变时零重建」这条就断了。
    assert!(
        !crate::recovery::sync_dpi(fx.main()),
        "有效 DPI 未变时 DPI 探针必须返回 false（空操作）"
    );
    assert!(
        !crate::state::DPI_DIRTY.load(Ordering::Acquire),
        "空操作不得置脏位"
    );
}
