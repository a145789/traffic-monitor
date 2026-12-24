[Setup]
AppName=Traffic Monitor
AppVersion=1.8.1
AppPublisher=Traffic Monitor
AppMutex=TrafficMonitor_Mutex_Instance
DefaultDirName={autopf}\Traffic Monitor
DefaultGroupName=Traffic Monitor
; 安装包名派生自本节 AppVersion（更新器按 TrafficMonitor-Setup-<version>.exe 拼下载地址）；
; 只可用 {#SetupSetting("AppVersion")}——{#AppVersion} 不是 ISPP 变量、编译直接失败，
; 且 SetupSetting 只读本行之上已解析的指令，故本行须留在 AppVersion 之后，倒序会静默产出 TrafficMonitor-Setup-.exe。
OutputBaseFilename=TrafficMonitor-Setup-{#SetupSetting("AppVersion")}
Compression=lzma2
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\traffic-monitor.exe
SetupIconFile=assets\icon.ico
WizardStyle=modern
CloseApplications=no
RestartApplications=no
; 安装器以 admin 运行但有意写 HKCU Run 键（startup 任务=安装者本人开机自启），
; 单管理员场景下 UAC 提权账户与登录账户一致；此为知情选择，抑制 IS7 新增警告。
UsedUserAreasWarning=no

[Files]
Source: "target\release\traffic-monitor.exe"; DestDir: "{app}"; Flags: ignoreversion
; 兜底强杀筛选器：dontcopy = 不随安装复制到 {app}，只在 ForceKillRemnant 里用
; ExtractTemporaryFile 释放到 {tmp} 后以 -File 调用（见 [Code] 的 ForceKillRemnant）。
Source: "installer\kill-remnant.ps1"; Flags: dontcopy

[Icons]
Name: "{group}\Traffic Monitor"; Filename: "{app}\traffic-monitor.exe"
Name: "{group}\Uninstall Traffic Monitor"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Traffic Monitor"; Filename: "{app}\traffic-monitor.exe"; Tasks: desktopicon

[Languages]
Name: "chinesesimp"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加任务:"
Name: "startup"; Description: "开机自动启动"; GroupDescription: "启动选项:"; Flags: checkedonce

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "TrafficMonitor"; ValueData: """{app}\traffic-monitor.exe"""; Flags: uninsdeletevalue; Tasks: startup

[Run]
; 拉起点按安装结果分派，任何时候只有一个真正生效，且身份都是非提权的交互用户：
; - 安装成功收尾：由本条目拉起（向导路径给出 postinstall 复选框 UX；静默路径没有
;   Finished 页，条目照常处理，因此手动静默安装/升级也会自动启动组件）。显式写出
;   runasoriginaluser 把意图钉住（它本就是 postinstall 的默认身份，但只有在 SetupLdr
;   有机会以原始凭据跑过代码时才生效——更新器已改用默认动词启动安装器，见
;   src/update/installer.rs）。
; - 安装器起来了却没能成功收尾：本条目按 Inno 语义根本不执行，改由更新子进程在确认
;   组件不在跑之后补拉起（src/update/mod.rs；判据是单例互斥量，不是退出码）。
; 刻意不写 skipifsilent：那会让手动静默安装/升级也失去唯一的拉起者——临时的更新子进程
; 只存在于自动更新路径——正好是「装完之后组件没了」要消灭的现场。
Filename: "{app}\traffic-monitor.exe"; \
Description: "启动 Traffic Monitor"; \
Flags: nowait postinstall runasoriginaluser

[Code]
// 安装交接实行“先礼后兵”：拷贝阶段前先请求旧实例优雅退出并等待其消失，
// 随后无条件对残留实例做有限次强制终止；强杀永远是兜底而非首选。
// 强杀必须无条件执行而不能以“互斥量仍在”为门：单例互斥量消失只证明主实例退出，
// 不证明 {app} 下的 exe 映像已无人占用——旧版更新协调者（--check-update 子进程）
// 刻意不持有单例互斥量，却与主程序共用同一个 exe 映像，它若在复制阶段仍存活，
// 覆写主程序必然失败（v1.7.1→v1.7.2 升级失败的根因）。新版协调者在把交接移交
// 给临时副本后早已退出，这一步对它是空操作。
// 知情代价：无条件执行意味着每次安装/升级（含全新安装）都多跑一轮强杀脚本
// （无残留时是纯枚举空跑，约 0.5–2 秒）；这是为覆盖旧版协调者残留支付的固定成本。
const
  // 优雅退出等待上限（毫秒）：与 src/config.rs 的 MAIN_EXIT_WAIT_TIMEOUT_MS 同值同源语义，
  // 两处 Rust 等待（main.rs 的 quit_existing_instance、update 的 wait_main_instance_gone）
  // 均以此为上限，超时后由下方 ForceKillRemnant / 安装器内 taskkill 兜底。
  GracefulWaitTimeoutMs = 5000;
  ForceKillMaxAttempts = 3;
  KillRemnantScript = 'kill-remnant.ps1';

procedure SetInstallStatus(const Msg: String);
begin
  if not WizardSilent() then
    WizardForm.StatusLabel.Caption := Msg;
end;

procedure RequestGracefulExit;
var
  ExePath: String;
  ResultCode: Integer;
begin
  ExePath := ExpandConstant('{app}\traffic-monitor.exe');
  if not FileExists(ExePath) then
    Exit;
  SetInstallStatus('正在等待旧版本退出…');
  Exec(ExePath, '--quit', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

procedure WaitForSingleInstanceGone(TimeoutMs: Integer);
var
  Elapsed: Integer;
begin
  Elapsed := 0;
  while Elapsed < TimeoutMs do
  begin
    if not CheckForMutexes('TrafficMonitor_Mutex_Instance') then
      Exit;
    Sleep(100);
    Elapsed := Elapsed + 100;
  end;
end;

// 刻意不用 /T 树杀，避免连带其子进程。
// 脚本路径与 -Expected 只作为参数传给 -File，不拼进 PowerShell 源码，避免引号、
// %FOO%、中文、8.3 短路径的多层转义。每轮的完成判定来自脚本退出码：脚本强杀后
// 重新枚举自检，仍有匹配残留即非零退出——单例互斥量在这里当不了完成信号（旧版
// 协调者不持互斥量却占着映像，互斥量消失不代表可以复制）。轮次耗尽仍非零也照常
// 放行，交由安装器原生文件占用提示处理，本过程不弹框。
procedure ForceKillRemnant;
var
  Attempt: Integer;
  ResultCode: Integer;
  KillCmd: String;
begin
  ExtractTemporaryFile(KillRemnantScript);
  KillCmd :=
    '/C powershell -NoProfile -ExecutionPolicy Bypass -File "' +
    ExpandConstant('{tmp}\' + KillRemnantScript) + '" -Expected ' +
    AddQuotes(ExpandConstant('{app}\traffic-monitor.exe'));
  for Attempt := 1 to ForceKillMaxAttempts do
  begin
    SetInstallStatus('旧版本无响应，正在结束残留进程…');
    Exec(ExpandConstant('{cmd}'), KillCmd, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    if ResultCode = 0 then
      Exit;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  // 终止逻辑只允许发生在用户确认安装、即将覆写文件的前一刻；
  // 在此之前取消安装不会触碰正在运行的实例。
  if CurStep = ssInstall then
  begin
    RequestGracefulExit;
    WaitForSingleInstanceGone(GracefulWaitTimeoutMs);
    ForceKillRemnant;
  end;
end;
