# rfc-ship runbook（按需读）

仅在**工具报错**或**用户明确要求发版**时读取。

## 已知环境坑

| 现象 | 原因与对策 |
| :--- | :--- |
| `rg: not recognized` | `rg` 不在 PATH；用 grep 工具或 `Select-String`（派子代理时须说明） |
| `bun`/node `execSync` 报 `EPERM uv_spawn cmd.exe` | 沙箱拦命名管道（`stdio:'inherit'` 可用，捕获不可用）；`scripts/release.ts` 需提权重试，勿改脚本绕过 |
| `git push` 报 `couldn't create signal pipe, Win32 error 5` | MSYS ssh 缺陷；设 `$env:GIT_SSH='C:\Windows\System32\OpenSSH\ssh.exe'` 重试，勿改 git 配置 |
| `gh run watch` / `gh pr view` 偶发 `EOF` | GitHub API 瞬时故障；重试轮询 |
| PowerShell `$s.Contains('子串')` 全 False / `.Length` 为行数 | `git log --format='%B'` 返回字符串数组；先 `Out-String` 或 `-join` 再处理 |
| `Invoke-WebRequest` 抓 GitHub 报 TLS 失败 | 改用 `gh release download` / `gh api` |
| 新建 Markdown 的 LF/CRLF | `core.autocrlf=true` 会归一化为同一 blob，勿做全仓 EOL 转换 |

## 改写 main（仅用户手工执行）

1. `git commit --amend`（或 `git rebase -i`）改好本地提交。
2. 核对：`git rev-list --count <old-main>..origin/main` 应为 `1`；`git diff --stat <old> HEAD` 无输出。
3. `git push --force-with-lease`。

## 发布（仅用户明确要求时）

- 改版前先 `git tag --list 'v1.*'` 查看现有序列。
- 运行 `bun scripts/release.ts <x.y.z>`（需提权，见上表管道限制）。脚本已内置：分支/工作区/`git fetch` 远端同步/版本递增/tag 占用/三方一致校验、改版前四道 `--locked` 门禁（含 `cargo clippy --all-targets --locked -- -D warnings`）、更新 `Cargo.toml` + `installer.iss` + `Cargo.lock`（`cargo update --workspace`）、改锁后 `cargo build --release --locked`、提交打 tag 并推送。
- 发布后核对三项附件（`TrafficMonitor-Setup-<ver>.exe`、`traffic-monitor.exe`、`version.txt`）：确认 `version.txt` 恰好两行、首行为纯数字 `x.y.z`，并独立下载安装包计算 SHA-256（大写 hex）与第二行逐字比对。
