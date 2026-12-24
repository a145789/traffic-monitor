fn main() {
    let manifest = r#"
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/PM</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#;

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-env-changed=TRAFFIC_MONITOR_DEV_BUILD");

    // 「开发版」唯一真值源：仅 scripts/package.ts dev 路径注入；勿改为嗅探版本号后缀。
    if std::env::var_os("TRAFFIC_MONITOR_DEV_BUILD").is_some() {
        println!("cargo:rustc-env=TRAFFIC_MONITOR_DEV_BUILD=1");
    }

    // MSVC /DELAYLOAD：避免 winhttp/bcrypt 进入标准导入表导致主进程启动时常驻加载。
    // 可穿透 windows-link 的 raw-dylib 机制；MinGW (pc-windows-gnu) 不支持。
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("msvc") {
        println!("cargo:rustc-link-arg=/DELAYLOAD:winhttp.dll");
        println!("cargo:rustc-link-arg=/DELAYLOAD:bcrypt.dll");
        println!("cargo:rustc-link-arg=/DELAYLOAD:bcryptprimitives.dll");
        println!("cargo:rustc-link-lib=dylib=delayimp");
    }

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        let mut res = winresource::WindowsResource::new();
        res.set_manifest(manifest);
        res.set_icon("assets/icon.ico");
        res.compile().unwrap();
    }
}
