use super::*;
use windows::Win32::Foundation::{E_FAIL, ERROR_ACCESS_DENIED, ERROR_SUCCESS};

fn hresult_from_win32(code: u32) -> u32 {
    0x8007_0000 | code
}

#[test]
fn test_transient_code_truth_table_through_both_wrappers() {
    for (code, transient) in [
        (ERROR_SHARING_VIOLATION.0, true),
        (ERROR_LOCK_VIOLATION.0, true),
        (ERROR_ACCESS_DENIED.0, false),
    ] {
        assert!(is_transient_code(code) == transient);
        let io = std::io::Error::from_raw_os_error(code as i32);
        assert!(is_transient_sharing_error(&io) == transient);
        assert!(is_transient_launch_error(&InstallerLaunch::Failed(Some(code))) == transient);
    }
}

#[test]
fn test_verify_failure_distinguishes_open_from_content() {
    let missing = cache_test_path("verify-missing");
    let _ = std::fs::remove_file(&missing);
    let err = verify_locked_installer(&missing, "", "00").unwrap_err();
    assert_eq!(
        err.raw_os_error(),
        Some(ERROR_FILE_NOT_FOUND.0 as i32),
        "文件不存在必须归因到「打不开」"
    );

    let tampered = cache_test_path("verify-tampered");
    let _ = std::fs::remove_file(&tampered);
    std::fs::write(&tampered, b"tampered-installer-payload").unwrap();
    let err = verify_locked_installer(&tampered, "", "00").unwrap_err();
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::InvalidData,
        "哈希不符必须归因到「内容层」，不得因可重试而被反复打开"
    );
    assert!(!is_transient_sharing_error(&err));
    let _ = std::fs::remove_file(&tampered);
}

#[test]
fn test_verify_retry_capped_at_max_attempts_and_never_for_content() {
    let transient = std::io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION.0 as i32);
    let retries = (1..=INSTALLER_LAUNCH_MAX_ATTEMPTS + 1)
        .filter(|attempt| should_retry_verify(&transient, *attempt))
        .count();
    assert_eq!(
        retries + 1,
        INSTALLER_LAUNCH_MAX_ATTEMPTS.max(1) as usize,
        "瞬态打开失败的总尝试次数必须恰好是 INSTALLER_LAUNCH_MAX_ATTEMPTS"
    );

    let permanent = std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.0 as i32);
    let content = std::io::Error::new(std::io::ErrorKind::InvalidData, "哈希不符");
    for attempt in 1..=INSTALLER_LAUNCH_MAX_ATTEMPTS + 1 {
        assert!(
            !should_retry_verify(&content, attempt),
            "内容层失败必须终局 (attempt {attempt})"
        );
        assert!(
            !should_retry_verify(&permanent, attempt),
            "非瞬态打开失败必须终局 (attempt {attempt})"
        );
    }
}

#[test]
fn test_permanent_launch_errors_are_not_retried() {
    assert!(!is_transient_launch_error(&InstallerLaunch::Cancelled));
    assert!(!is_transient_launch_error(&InstallerLaunch::Failed(Some(
        ERROR_ACCESS_DENIED.0
    ))));
    assert!(!is_transient_launch_error(&InstallerLaunch::Failed(Some(
        ERROR_FILE_NOT_FOUND.0
    ))));
    assert!(!is_transient_launch_error(&InstallerLaunch::Failed(None)));
}

#[test]
fn test_launch_failure_classification_keeps_win32_codes() {
    assert_eq!(
        classify_launch_hresult(hresult_from_win32(ERROR_CANCELLED.0)),
        InstallerLaunch::Cancelled
    );
    assert_eq!(
        classify_launch_hresult(hresult_from_win32(ERROR_ACCESS_DENIED.0)),
        InstallerLaunch::Failed(Some(ERROR_ACCESS_DENIED.0))
    );
    assert_eq!(
        classify_launch_hresult(hresult_from_win32(ERROR_SHARING_VIOLATION.0)),
        InstallerLaunch::Failed(Some(ERROR_SHARING_VIOLATION.0))
    );
}

#[test]
fn test_launch_failure_without_win32_code_has_no_dialog_code() {
    assert_eq!(
        classify_launch_hresult(E_FAIL.0 as u32),
        InstallerLaunch::Failed(None)
    );
    assert_eq!(
        classify_launch_hresult(hresult_from_win32(ERROR_SUCCESS.0)),
        InstallerLaunch::Failed(None)
    );
}

#[test]
fn settle_failure_message_carries_exit_code_and_relaunch_outcome() {
    assert_eq!(
        settle_failure_message(Some(2), true),
        "安装器未跑完（退出码 2）。已尝试重新启动组件，如未出现请手动打开"
    );
    assert_eq!(
        settle_failure_message(Some(2), false),
        "安装器未跑完（退出码 2），且组件未能自动重新启动，请手动打开"
    );
}

#[test]
fn settle_failure_message_does_not_invent_exit_code_when_unknown() {
    for relaunched in [true, false] {
        let msg = settle_failure_message(None, relaunched);
        assert!(!msg.contains("（退出码"), "取不到码时不得拼出退出码: {msg}");
        assert!(msg.contains("未取得安装器退出码"), "{msg}");
    }
}

#[test]
fn test_wait_for_exit_code_reads_real_process_status() {
    use std::os::windows::io::IntoRawHandle;
    let child = std::process::Command::new("cmd")
        .args(["/C", "exit", "7"])
        .spawn()
        .expect("必须能启动 cmd.exe");
    let process = InstallerProcess(HANDLE(child.into_raw_handle()));
    assert_eq!(
        process.wait_for_exit_code(),
        Some(7),
        "已退出进程的退出码必须原样取回"
    );
}

fn cache_test_path(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "traffic-monitor-reuse-test-{}-{}.tmp",
        std::process::id(),
        tag
    ))
}

#[test]
fn test_cached_reuse_accepts_matching_locked_content() {
    let path = cache_test_path("accept");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, b"good-installer-payload").unwrap();
    let expected = {
        let mut f = open_locked_installer(&path).unwrap();
        compute_sha256_hex_locked(&mut f).unwrap()
    };
    let reused = verify_installer_with_retry(path.clone(), "9.9.9", &expected);
    assert!(reused.is_some(), "锁定句柄哈希一致时必须复用");
    drop(reused);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn test_cached_reuse_rejects_tampered_content() {
    let path = cache_test_path("reject");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, b"good-installer-payload").unwrap();
    let expected_good = {
        let mut f = open_locked_installer(&path).unwrap();
        compute_sha256_hex_locked(&mut f).unwrap()
    };
    std::fs::write(&path, b"tampered-installer-payload").unwrap();
    let reused = verify_installer_with_retry(path.clone(), "9.9.9", &expected_good);
    assert!(reused.is_none(), "锁定句柄哈希不一致时必须拒绝复用");
    let _ = std::fs::remove_file(&path);
}

fn ps_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "''"))
}

/// JSON 字符串字面量转义（只用 ASCII 构造数据，故只需处理反斜杠与引号）。
fn json_escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 以安装器所用的同一可执行体（`powershell`，即 Windows PowerShell 5.1）执行一段
/// 命令，返回 stdout 原始字节：断言只看 ASCII 数字，不依赖控制台代码页。
fn powershell_stdout(args: &[&str]) -> Vec<u8> {
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass"])
        .args(args)
        .output()
        .expect("必须能启动 powershell：安装器的兜底强杀同样依赖它");
    assert!(
        output.status.success(),
        "powershell 退出码非 0：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn contains_ascii(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

#[test]
fn test_kill_remnant_selector_scope() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("installer")
        .join("kill-remnant.ps1");
    assert!(
        script.is_file(),
        "兜底强杀筛选器必须存在：{}",
        script.display()
    );

    // 脚本用 (Get-Process -Id $PID).SessionId 取自身会话，构造记录必须以同一会话号
    // 喂入才算「同会话」；(c) 用 session + 1 构造异会话记录。
    let session: i64 = String::from_utf8_lossy(&powershell_stdout(&[
        "-Command",
        "(Get-Process -Id $PID).SessionId",
    ]))
    .trim()
    .parse()
    .expect("必须能取到当前会话号");

    let target = r"C:\verify-target\traffic-monitor.exe";
    let other_dir = r"C:\verify-other\traffic-monitor.exe";
    let records = format!(
        concat!(
            r#"[{{"ProcessId":424242,"ExecutablePath":"{0}","CommandLine":"\"{0}\"","SessionId":{2}}}"#,
            r#",{{"ProcessId":434343,"ExecutablePath":"{0}","CommandLine":"\"{0}\" --check-update","SessionId":{2}}}"#,
            r#",{{"ProcessId":444444,"ExecutablePath":"{0}","CommandLine":"\"{0}\"","SessionId":{3}}}"#,
            r#",{{"ProcessId":454545,"ExecutablePath":"{0}","CommandLine":null,"SessionId":{2}}}"#,
            r#",{{"ProcessId":464646,"ExecutablePath":"{1}","CommandLine":"\"{1}\"","SessionId":{2}}}"#,
            r#",{{"ProcessId":474747,"ExecutablePath":null,"CommandLine":"x","SessionId":{2}}}]"#
        ),
        json_escape(target),
        json_escape(other_dir),
        session,
        session + 1
    );

    let records_path = std::env::temp_dir().join(format!(
        "traffic-monitor-kill-remnant-{}.json",
        std::process::id()
    ));
    std::fs::write(&records_path, records.as_bytes()).expect("写构造记录失败");
    let command = format!(
        "& {} -Expected {} -Processes (Get-Content -Raw {} | ConvertFrom-Json) -DryRun",
        ps_single_quote(&script.to_string_lossy()),
        ps_single_quote(target),
        ps_single_quote(&records_path.to_string_lossy())
    );
    let stdout = powershell_stdout(&["-Command", &command]);
    let _ = std::fs::remove_file(&records_path);

    let listed = |pid: u32| contains_ascii(&stdout, &pid.to_string());
    assert!(
        listed(424242),
        "目标路径 + 当前会话 + 普通命令行必须被列出 (a)：{}",
        String::from_utf8_lossy(&stdout)
    );
    assert!(
        listed(434343),
        "旧版更新协调者残留（--check-update，同路径同会话）必须被列出 (b)：\
         它占用着待覆写的 exe 映像，豁免它等于让复制阶段必然失败；{}",
        String::from_utf8_lossy(&stdout)
    );
    for (pid, why) in [
        (444444, "异会话的同路径进程不得被列出 (c)"),
        (454545, "命令行取不到时不得被列出 (d)"),
        (464646, "另一目录的同名 exe 不得被列出 (e)"),
        (474747, "可执行文件路径取不到时不得被列出 (f)"),
    ] {
        assert!(!listed(pid), "{why}");
    }
}
