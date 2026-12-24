---
name: dsh-rfc-loop
description: 【DSH 专用，依赖 DSH 的 subagent / send_message 与子代理模型路由，其它 Harness 无法执行；完全本地工作流：不 push、不 fetch、不开 PR、不用 gh、不发版、不碰远端】在 traffic-monitor 仓库里以「Lead 只做通信与卡点、写手子代理实施、审阅子代理裁定并落地」的三方闭环，无人值守地把 docs/rfc/ 下**已有的**待办笔记逐篇实现并落到本地 main：每篇各配一个全新子代理（写手负责切分支+改代码+跑门禁+把改动留在暂存区，审阅负责只读评审暂存区），审阅 LGTM 后由审阅自己收口文档、commit 并 rebase 落到 main；最多 3 次裁定，超限即全线停止等用户裁决。它只做「实现既有 RFC」这一件事：不审计、不找候选、不产出新笔记、不自己找活干，与仓库里其它 RFC 相关 skill 相互独立、不互相调用。仅当用户要求「让子代理自动逐篇实施 RFC」「无人值守跑 RFC 闭环」「评审—返工闭环」时使用。
---

# DSH RFC 闭环

完全本地、自包含的流水线，与其它 RFC skill 互不调用。只把 `docs/rfc/` 下已有 `Status: proposed` 的笔记逐篇实现并落到本地 `main`。

## 硬边界（不做）

- 不审计、不找候选、不产出新笔记；待办为 0 条时如实报告并停止。
- 不碰远端：不 push、不 fetch、不开 PR、不用 `gh`、不发版、不写 changelog、不改写 main 历史、不合并别的分支。
- 不替用户做功能取舍：不可行、用户可观察回归或超 3 次裁定即停下等用户。
- Lead 不读实现、不改代码、不跑门禁、不做验收（仅做预检、原文转述、卡轮次与记账）。

## 角色与结构保证

| 角色 | 生命周期 | 职责 | 禁区 |
| :--- | :--- | :--- | :--- |
| **Lead** | 全程 | 跑预检、派活、原文转述、卡轮次、记账、汇报 | 读实现、改代码、跑门禁、做技术裁决 |
| **写手** | 每篇全新 | 切分支、读笔记、改代码、跑四条门禁、`git add -A`、回报 | commit、动 main、改别的 RFC |
| **审阅** | 每篇全新 | 评审暂存区、裁定；LGTM 后删笔记 + commit + ff rebase | 跑任何 cargo/构建/测试命令、改源码 |

- **唯一门禁执行者 = 写手**；门禁放在最后一步，之后只允许 `git add -A` 与回报。
- **同源保证**：写手从不 commit（分支 `HEAD` 恒等于 `{{BASE_SHA}}`），审阅直接评审 `git diff --cached` 并从同一 index 生成 commit，无需哈希校验。
- **严格串行**：同一时刻只允许一个写手；上一篇落地前不派下一篇。
- Lead 最终汇报须声明：「验收证据来自写手与审阅的报告，Lead 未亲自复现」。

## 模型路由

| 角色 | provider | model | 可选 `reasoning_effort` |
| :--- | :--- | :--- | :--- |
| 写手 | `commandcode` | 用户提供 | `low` / `high` / `max` |
| 审阅 | `commandcode` | 用户提供 | `low` / `high` / `max` |

- `provider` 与 `model` 须同时传，`model` 不带 provider 前缀；默认不指定 `reasoning_effort`，不可用时停下问用户，勿静默替换。
- 用 `subagent`（全新上下文，不用 `subagent_fork`）首派；同一角色续接用 `send_message(target: <id>, message: ...)`；每篇均重新派写手与审阅。

## 第 0 步：预检

```bash
bun .agents/skills/dsh-rfc-loop/preflight.ts
```

- 实现为 Bun/TS（`preflight.ps1` 仅转发）；脚本用文件重定向而非 pipe 捕获 git 输出以兼容受限沙箱。
- 退出码 `0`（`PREFLIGHT: OK`）才继续；`2`（`PREFLIGHT: STOP`）原样报给用户并停止，勿自行修复或 stash。
- 抄录 `BASE_SHA`、`TODO[]` 进账本。前提：流程期间 `main` 无其它变更。

## 第 1 步：建账本

路径 `.dsh-rfc-loop-temp/ledger.md`（已 `.gitignore`，不污染工作区）。首次写入时建目录；勿跑 `git clean -xdf`。不建任务板。

## 第 2 步：派写手

使用 [`prompts.md`](prompts.md)「写手提示词模板」，替换 `{{RFC_PATH}}`、`{{BRANCH}}`（`rfc/<笔记文件名去扩展名>`）、`{{BASE_SHA}}`。

- 必收字段缺一即追问：`RFC 路径 / 分支 / git diff --cached --stat 路径清单 / 四条门禁原文 / 与笔记的偏差 / 不确定项与未实测项 / 是否发现用户可观察回归 / 一句话结论`。
- 报「不可行」或「用户可观察回归」→ 立即停（不占轮次）。
- 连续 2 次交不出通过门禁的暂存区 → 立即停（不占轮次）。

## 第 3 步：派审阅

使用 [`prompts.md`](prompts.md)「审阅提示词模板」，传入写手回报原文、`{{RFC_PATH}}`、`{{BRANCH}}`、`{{BASE_SHA}}`。

- 主输入：`git diff --cached` 全量（禁止抽样）；附带扫一眼 `git diff` 与 `git status`，干净即略过，有内容记一笔（不单独阻塞）。
- 允许的 git 命令仅只读：`diff`、`status`、`log`、`show`、`rev-parse`、`blame`、`merge-base`（LGTM 后落地阶段除外）。
- 回报：`裁定（LGTM / 变更要求）` + 每条 `文件:行 + 证据 + 要求 + 严重级（阻塞/建议）` + （LGTM 时）落地报告。
- 仅「阻塞」项须解决；「建议」项仅记入账本，不转写手。

## 第 4 步：转述与轮次

- 每一次审阅裁定计 1 轮，最多 3 轮。
- 非 LGTM：原文 `send_message` 转给同一写手，附剩余轮次与可反驳规则（反驳须带 `文件:行` / 门禁 / 规范证据）。写手返工须重跑门禁并重新 `git add -A`。
- 第 3 次仍非 LGTM → 全线停止，**保持现状不做清理**（main 不动、分支与脏 index 原样留作证据）。

## 第 5 步：LGTM 收口与落地（审阅执行）

任一步失败即停并上报，勿自行修复：

1. `git rm {{RFC_PATH}}`（直接删除该笔记并同步移除暂存区；git 历史即唯一存档，**禁用 `git add -A`**）。
2. `git commit`（分支上仅此 1 条 commit）：中文 + conventional 前缀，先 `git log -6` 对齐风格，须答齐五问（改了什么 / 为什么改 / 对本应用的影响 / 对用户的影响 / 破坏性变更），注明实测 vs 推断，**禁止出现「详见 docs/rfc/...」「见 RFC 笔记」等引用**。
3. `git checkout main` → `git rebase {{BRANCH}}`：确认纯 fast-forward（无 `Applying …` 重放行、无 conflict、无 detached HEAD）。
4. 保留 `rfc/<…>` 分支不删。
5. 回报：落地 commit sha、`git log -1` 原文、rebase 输出、`git status --porcelain`（须为空）、`git log --oneline -2`。

## 第 6 步：推进与收尾

- 仅在收到「已落地 + ff 确认 + `git status` 干净」后才派下一篇，新 `{{BASE_SHA}}` = 新 `main` HEAD。
- 全部完成后核对账本与 `docs/rfc/` 删除状态；结束汇报逐篇 commit、轮次、裁定/反驳要点、未处理「建议」项、未完成项，并附「验收证据来自写手与审阅的报告，Lead 未亲自复现」。

## 审阅标准（共享）

1. **同源与顺序**：写手不 commit，门禁在最后一步。
2. **范围**：diff == 「提案」，不越界「明确不在本次范围」，无无关改动。
3. **`AGENTS.md`**：不违反任何不变量；`unsafe` 注释含真实 `SAFETY:` 不变量；生产路径无新增 `unwrap`/`expect`；新增说明性用户文案为中文。
4. **验收标准**：逐条对账，不跳条。
5. **测试**：行为变更须有覆盖；删测试须点名接管的更强用例。
6. **规范一致**：笔记事实与代码不符时修正笔记。
7. **提交信息**：单一 commit，五问齐全、自足、无文档引用。

## 停止条件（任一命中即全线停、保留现场）

预检非 OK；`main` 被改动；写手报不可行/用户可观察回归；写手连续 2 次交不出过门禁暂存区；第 3 次审阅仍非 LGTM；rebase 非 fast-forward；出现 push / 开 PR / 发版 / 改写历史 / 改依赖等越界需求。

## 账本格式

```markdown
## <RFC 文件名>
- base: <sha>   branch: rfc/<...>
- 轮次: 1) 非LGTM <要点> ；2) 写手反驳 <要点> → 非LGTM ；3) LGTM
- 门禁原文: <原文或见第 N 轮消息>
- "建议"项(未处理): <…>
- landed: <commit sha>   (ff 落地)
- 状态: landed / 停止-等裁决 / 未开始
```
