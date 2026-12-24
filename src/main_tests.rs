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
    let cli = parse_cli_args(
        ["--parent-pid", "--parent-start", "abc", "--manual"]
            .into_iter()
            .map(std::ffi::OsString::from),
    );
    assert_eq!(cli.parent_pid, None);
    assert_eq!(cli.parent_start, None);
    assert!(cli.manual);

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
    let cli = parse_cli_args([std::ffi::OsString::from("--quit")]);
    assert!(cli.quit && !cli.check_update && !cli.manual && !cli.relaunched_by_update);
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
    let gate = AtomicBool::new(false);
    assert!(claim_exit_request(&gate), "首次请求应执行退出序列");
    assert!(!claim_exit_request(&gate), "重复请求应被吞掉");
    assert!(!claim_exit_request(&gate), "第三次仍应被吞掉");
    assert!(gate.load(Ordering::Acquire));
}

#[test]
fn stale_main_hwnd_is_rejected() {
    CURRENT_MAIN_HWND.store(super::HWND(0x0BAD_F00D as *mut _));
    assert!(live_main_hwnd().is_none());

    CURRENT_MAIN_HWND.clear();
    assert!(live_main_hwnd().is_none());
}

// 跨模块冒烟测试观测口（仅测试构建存在）。
pub(crate) fn current_main_hwnd() -> Option<super::HWND> {
    CURRENT_MAIN_HWND.load()
}
