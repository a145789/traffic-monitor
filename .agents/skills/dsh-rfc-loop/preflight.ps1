# 转发壳：预检逻辑唯一真值在 preflight.ts（勿在此复刻）。
# 用法：bun .agents/skills/dsh-rfc-loop/preflight.ts

$ts = Join-Path $PSScriptRoot 'preflight.ts'

if (-not (Get-Command bun -ErrorAction SilentlyContinue)) {
    Write-Output 'PREFLIGHT: STOP'
    Write-Output 'STOP: bun not found on PATH (needed to run preflight.ts)'
    exit 2
}

& bun $ts @args
exit $LASTEXITCODE
