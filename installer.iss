[Setup]
AppName=Traffic Monitor
AppVersion=1.8.1
AppPublisher=Traffic Monitor
AppMutex=TrafficMonitor_Mutex_Instance
DefaultDirName={autopf}\Traffic Monitor
DefaultGroupName=Traffic Monitor
; 须留在 AppVersion 之后：SetupSetting 只读已解析指令，倒序会产出 TrafficMonitor-Setup-.exe；
; {#AppVersion} 不是 ISPP 变量，编译会直接失败。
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
; 安装器以 admin 运行但有意写 HKCU Run 键（当前登录者开机自启），抑制 IS7 警告。
UsedUserAreasWarning=no

[Files]
Source: "target\release\traffic-monitor.exe"; DestDir: "{app}"; Flags: ignoreversion
; dontcopy：仅在 ForceKillRemnant 中释放到 {tmp} 并通过 -File 调用。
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
; 显式 runasoriginaluser 以非提权交互用户拉起（需安装器以默认动词启动，见 src/update/installer.rs）。
; 刻意不写 skipifsilent：手动静默安装/升级也依赖本条目自动启动组件；
; 若安装器未成功收尾，本条目不执行，由临时更新副本按单例互斥量补拉起（src/update/installer.rs）。
Filename: "{app}\traffic-monitor.exe"; \
Description: "启动 Traffic Monitor"; \
Flags: nowait postinstall runasoriginaluser

[Code]
// 拷贝阶段前先请求优雅退出并等待互斥量消失，再无条件执行有限次强杀兜底。
// 无条件强杀的原因：互斥量消失不代表 exe 映像已释放（旧版 --check-update 协调者
// 不持单例互斥量但共用同一 exe）。代价是无残留时多约 0.5–2s 空跑。
const
  // 与 src/config.rs::MAIN_EXIT_WAIT_TIMEOUT_MS 同步。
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

// 不用 /T 树杀，避免连带子进程；参数经 -File 传递避免多层转义。
// 以脚本退出码（强杀后复查无残留为 0）判定完成；耗尽仍非零交由安装器原生文件占用提示。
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
  // 仅在进入实际覆写前终止旧实例，此前取消不会影响运行中实例。
  if CurStep = ssInstall then
  begin
    RequestGracefulExit;
    WaitForSingleInstanceGone(GracefulWaitTimeoutMs);
    ForceKillRemnant;
  end;
end;
