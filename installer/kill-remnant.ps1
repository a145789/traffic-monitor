# 安装器兜底强杀筛选器（由 installer.iss::ForceKillRemnant 调用）。
# 必须保存为 UTF-8 BOM：Windows PowerShell 5.1 无 BOM 时按 ANSI 解码中文。
#
# 仅终止同时满足三条件的进程（取数失败一律跳过，保守方向=少杀）：
#   1. ExecutablePath -eq -Expected（本次升级目录）
#   2. SessionId 等于安装器当前会话（不跨会话清理）
#   3. CommandLine 非空（不过滤内容：旧版 --check-update 协调者不持互斥量但占用同一 exe）
# 不启用 Set-StrictMode：缺属性取 $null 自然落入「不杀」。
param(
    [Parameter(Mandatory = $true)][string]$Expected,
    [object[]]$Processes,
    [switch]$DryRun
)

if ([string]::IsNullOrEmpty($Expected)) {
    Write-Output '筛选器：未提供 -Expected，不终止任何进程。'
    exit 0
}

$currentSession = (Get-Process -Id $PID).SessionId

# 候选来源：-Processes 由调用方喂入（验收/演练用构造记录），缺省才枚举本机进程。
$candidates = @()
if ($PSBoundParameters.ContainsKey('Processes')) {
    $candidates = @($Processes)
}
else {
    try {
        $candidates = @(Get-CimInstance Win32_Process -ErrorAction Stop)
    }
    catch {
        # CIM 不可用时静默放弃（交由安装器原生文件占用提示）。
        Write-Output '筛选器：枚举进程失败，不终止任何进程。'
        exit 0
    }
}

$targets = @($candidates | Where-Object {
        ($_.ExecutablePath -eq $Expected) -and
        ($_.SessionId -eq $currentSession) -and
        ($null -ne $_.CommandLine)
    })

if ($targets.Count -eq 0) {
    Write-Output '筛选器：没有符合条件的残留进程。'
    exit 0
}

# 已知取舍：CIM 快照与 taskkill 间存在毫秒级 PID 复用窗口，目标已收窄至单一路径。
foreach ($target in $targets) {
    if ($DryRun) {
        Write-Output ('[演练] 将终止 PID {0}' -f $target.ProcessId)
    }
    else {
        taskkill /F /PID $target.ProcessId | Out-Null
    }
}

if ($DryRun) {
    exit 0
}

# 强杀后等待 500ms 复查（映像锁随进程对象销毁释放）；仍有残留或复查失败则返回 1 供安装器重试。
Start-Sleep -Milliseconds 500
try {
    $remaining = @(Get-CimInstance Win32_Process -ErrorAction Stop | Where-Object {
            ($_.ExecutablePath -eq $Expected) -and
            ($_.SessionId -eq $currentSession) -and
            ($null -ne $_.CommandLine)
        })
}
catch {
    Write-Output '筛选器：复查枚举失败，按仍有残留上报。'
    exit 1
}
if ($remaining.Count -gt 0) {
    Write-Output ('筛选器：强杀后仍有 {0} 个残留进程。' -f $remaining.Count)
    exit 1
}
exit 0
