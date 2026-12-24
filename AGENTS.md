# Traffic Monitor

Windows 11 任务栏小组件，纯 Rust、无配置文件。嵌入系统托盘左侧，双行显示 CPU、内存、网速。

本文件只保留跨模块不变量、代码约定与构建/发布门禁；实现细节留在源码就近说明，待办提案放 [`docs/rfc/`](docs/rfc/README.md)。

## 模块分工

| 模块 | 职责 |
| :--- | :--- |
| `main.rs` / `window.rs` | 入口、CLI 拦截、看门狗/主窗口过程、任务栏嵌入与定位 |
| `recovery.rs` / `suspend.rs` / `power.rs` | 看门狗恢复调度、DPI 事务、挂起/全屏/定时器计划、电源与 WTS 会话订阅 |
| `collector/` / `renderer.rs` / `tray.rs` | CPU/内存/网卡采样与单卡择大、GDI 双缓冲渲染、托盘图标与菜单 |
| `update/` | `--check-update` / `--update-install` 隔离执行、WinHTTP/BCrypt、锁句柄重验与安装交接 |
| `state.rs` / `config.rs` / `util.rs` / `ffi_guard.rs` | 运行时原子状态、编译期常量、Win32 工具与诊断日志、通用句柄 RAII |

## 文档阅读策略（AI）

- 默认不读 `docs/`；历史材料可能过时，不是现行规范。
- `docs/rfc/` 是现行待办提案入口；查询待办：`grep -rn "^Status: *proposed" docs/rfc/`。
- `docs/archive/` 仅在用户明确指定路径或要求查历史时读取。

## 必须保持的不变量

### 任务栏嵌入与 Explorer 重建

- **最终嵌入态**：主窗口必须是任务栏的可见 `WS_CHILD`，物理几何、Z 序、`WS_EX_LAYERED` 与色键透明均已生效；改样式后须以带 frame-change 语义的 `SetWindowPos` 应用，layered child 须完成 `SetLayeredWindowAttributes`，不得留下半嵌入状态。
- **稳定恢复接收者**：`HWND_BROADCAST` 只投递顶层窗口，任务栏销毁会级联销毁跨进程 child；因此须保留不嵌入、隐藏、生命周期长于主窗口的顶层看门狗窗口接收 `TaskbarCreated`。
- **完整重绑**：Explorer/任务栏重建后，所有绑定旧 HWND 的能力（监测、托盘、电源/会话通知、退出与更新交接）须迁移或重建，不得退化为“假活”。
- **收敛与静默重试**：重建/嵌入的瞬态失败须由独立于外部事件次数的调度重试收敛；同一失败序列只提示一次，周期重试静默；未完成有效嵌入前不得把任务栏客户区坐标应用到顶层窗口。
- **注销顺序**：主动销毁存活 HWND 前必须先注销绑定该 HWND 的 WTS 会话通知（窗口销毁后补做无效）。

### 网速采样

- **单卡择大**：每周期仅在合资格接口中选一张并展示其同周期上下行速率；不得累加多卡，也不得跨周期粘滞赢家。名称启发式不是“物理网卡”证明。

### 更新、下载与安装交接

- **进程隔离**：长期主进程不得加载网络/加密依赖、执行下载校验、初始化更新专属 UI 或第三方 TSF/IME；这些工作须在可回收的短生命周期子进程内完成，且更新执行器不得被主实例单例锁误判为重复实例。
- **检查交互**：手工检查对“已是最新”和失败均给出结果；自动检查对无更新/失败静默；已有检查占用时静默退出，不启动第二个交互流程。
- **身份绑定**：安装包信任必须绑定最终启动的同一对象身份（禁止校验后仅按路径另开文件，否则重新打开 TOCTOU 窗口）。
- **让出映像**：安装器进入复制阶段前，旧实例（含共用同一 exe 的协调者）必须已退出或被可靠终止。
- **失败恢复**：安装器启动失败或 UAC 取消时须尝试恢复主程序，并避免立即重复同一版本的确认交互；不得把“发起恢复”表述为“必然恢复成功”。
- **稳定交接**：更新交接须投递到跨 Explorer 重建仍存在的接收者，避免消息丢失导致进行中状态永久占位。

### DPI、低功耗与恢复

- **DPI 事务一致**：有效 DPI 变化后，渲染资源、窗口物理宽高与任务栏内几何须一致；任一步失败须保持旧资源与窗口尺寸匹配并可由恢复路径重试，不得留下“新位图 + 旧窗口”。
- **低功耗与边沿语义**：休眠、锁屏、显示器关闭或本显示器全屏时停止高频监测/更新，离开后恢复。多暂停原因须幂等收敛；仅真实 paused→running 边沿重建 CPU/网络差分基线，全屏边沿同语义。通知、定时器或恢复调度失败不得导致永久冻结的“卡死假活”。

### 资源、内存与并发

- **句柄所有权**：每个成功取得的 Win32 资源须有唯一 owner 与 exactly-once 配对释放路径，失败路径不得泄漏或 double-close。
- **UTF-16 缓冲**：传给同步 Win32 API 的 UTF-16 缓冲须 NUL 终止，并在返回前保持有效、满足别名与可写性要求。
- **禁止可恢复 panic**：release 为 `panic = "abort"`；可恢复生产错误须通过 `Result`、`Option` 或早退处理。
- **单一状态属主**：跨消息/跨线程事实只能有一个 owner，同步须建立所需 happens-before。

## 代码约定

- 新增说明性用户文案默认使用中文；既有英文品牌/标题、技术标识与协议字段保持原样。
- 生产路径避免 `unwrap` / `expect`（测试与经审查的 mutex-poison 恢复路径例外）。
- `unsafe` 注释统一使用 `// SAFETY:`，说明真实安全性不变量（有效性、生命周期、NUL 终止、别名、内存布局、失败歧义、配对释放），不得仅复述“句柄来自成功的 OS API”。
- **注释约定（LLM 优先）**：
  - 只写非显而易见信息（不变量、调用顺序、失败模式、所有权/内存序、关键取舍），不复述代码。
  - 单点真相：跨模块不变量放本文件；局部机制只在属主写一次，调用点最多 1 行引用。
  - 共享状态（`static` / `thread_local!`）就近用紧凑格式标明 `写 / 读 / 收敛`（或内存序）。
  - 禁止版本历史叙事、防御性自辩与易漂移的编号/文件计数引用。
- **单测布局**：中小模块保持同文件 `#[cfg(test)] mod tests`；当单文件超过 ~700–800 行且测试体量较大时，在模块末尾用 `#[cfg(test)] #[path = "<name>_tests.rs"] mod tests;` 拆出同目录伴生测试文件（保留私有项可见性，勿为此将内部项改为 `pub` 或迁入 `tests/`）。改动含伴生测试文件的模块时，须同步查阅并维护对应 `*_tests.rs`。

## 构建与发布门禁

### Rust / Cargo 改动

修改 Rust 源码、`build.rs` 或 Cargo 配置后，先执行 `cargo fmt`，再运行以下只读门禁（全部须成功且人工审查 warning）：

```bash
cargo fmt -- --check
cargo test --locked
cargo build --release --locked
cargo clippy --all-targets --locked -- -D warnings
```

Windows 集成冒烟（opt-in，需真实 Explorer/任务栏，全局窗口状态共享须串行）：

```bash
cargo test --locked -- --ignored --test-threads=1
```

- Cargo 门禁统一带 `--locked`，不得顺手改写 `Cargo.lock`。
- 修改 `Cargo.toml` 依赖或根包版本时须同提交更新 `Cargo.lock`；`scripts/package.ts dev` 通过构建期环境变量与 ISPP 注入版本，不改写受跟踪文件。
- `Cargo.toml` 的 `rust-version` 是 MSRV 唯一来源，CI 的 MSRV job 须与其对账。
- 依赖面、profile、工具链或链接方式变化后须重跑 release build。

### 发版与安装包

```bash
bun scripts/release.ts <version>   # 校验基线、更新三方版本与 lock、提交打 tag 并推送
bun scripts/package.ts             # 本地常规安装包
bun scripts/package.ts dev         # 本地开发包（不参与升级，不改写受跟踪文件）
```

- 发版脚本仅在干净的 `main` 上运行；若改写版本或创建本地 commit/tag 后失败，按输出续做，勿直接重跑。
- 发布 tag、`Cargo.toml` `version`、`installer.iss` `AppVersion` 须一致；更新器与 release workflow 须定位同一资产及摘要，改协议须同批评审。
- 流程为 draft → 上传 → 校验 → publish：预期资产齐备且远端 `version.txt` 版本与安装包摘要一致后才 publish；默认不覆盖同名资产。
- 修复失败发布须显式指定 tag，仅对 draft 中待重传资产执行 repair（不得触碰已 publish release 或无关资产）：

```bash
gh workflow run release.yml --ref v<version> -f repair=true
```
