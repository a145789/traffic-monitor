//! 网卡流量采样：接口过滤、虚拟网卡黑名单缓存、断网/恢复判定。

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::Instant;
use windows::Win32::Foundation::{
    ERROR_BUFFER_OVERFLOW, ERROR_FILE_NOT_FOUND, HANDLE, HWND, LPARAM, WPARAM,
};
use windows::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, FreeMibTable, GET_ADAPTERS_ADDRESSES_FLAGS, GetAdaptersAddresses,
    GetIfEntry2, GetIfTable2, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IF_TYPE_WWANPP,
    IF_TYPE_WWANPP2, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2, MIB_IF_TABLE2, MIB_IPINTERFACE_ROW,
    MIB_NOTIFICATION_TYPE, NotifyIpInterfaceChange,
};
use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, NET_LUID_LH};
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use super::rate::{Sample, select_winner_interface};
use crate::config::{
    BACKOFF_ZERO_THRESHOLD, BLACKLIST_REFRESH_SECS, WM_USER_NETWORK_DISCONNECTED,
    WM_USER_NETWORK_RECONNECTED,
};
use crate::state::{CONSECUTIVE_ZERO_COUNT, NET_SPEED_DOWN, NET_SPEED_UP};
use crate::util::{diag, log_event};

/// 允许统计的接口类型。数值取自 windows crate 的 `IpHelper`，勿在本文件手写。
///
/// 除以太网/WiFi 外必须含蜂窝物理承载 `WWANPP`（GSM 系）/`WWANPP2`（CDMA 系）：LTE/5G 模块
/// 的流量由这两个类型承载，漏放会让网速恒显示 0。两者同为 NDIS 定义的物理承载类型，一并放行。
/// 刻意不含 `IF_TYPE_PPP`(23)：拨号/PPPoE 的 WAN Miniport 名字含 "ppp"，会先被
/// [`is_virtual_friendly_name`] 黑名单拦下；该缺口需与黑名单策略一并决策。
const SUPPORTED_IF_TYPES: [u32; 4] = [
    IF_TYPE_ETHERNET_CSMACD,
    IF_TYPE_IEEE80211,
    IF_TYPE_WWANPP,
    IF_TYPE_WWANPP2,
];

/// `MIB_IF_ROW2.InterfaceAndOperStatusFlags` 的 `FilterInterface` 位。
///
/// SDK 的位域布局（MSVC 小端，bit0 起）：bit0 `HardwareInterface`、bit1 `FilterInterface`、
/// bit2 `ConnectorPresent`、bit3 `NotAuthenticated`、bit4 `NotMediaConnected`、bit5 `Paused`、
/// bit6 `LowPower`、bit7 `EndPointInterface`。windows crate 只暴露 `_bitfield` 字节，故此处
/// 按位定义唯一用到的掩码。
const FILTER_INTERFACE_FLAG: u8 = 0x02;

thread_local! {
    static INTERFACE_HISTORY: RefCell<HashMap<u64, Sample>> = RefCell::new(HashMap::with_capacity(16));
    // 值 + 可选时间戳：空名单即合法初值，None 表示从未刷新。
    static VIRTUAL_BLACKLIST: RefCell<(HashSet<u64>, Option<Instant>)> =
        RefCell::new((HashSet::new(), None));
    /// 本轮是否走了「零候选救回」；日志按进入该状态的那一次记一条（见
    /// `should_log_fallback`）。仅 UI 线程访问，故用 `Cell` 而非原子。
    static FALLBACK_ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// 合资格接口（`is_valid_interface` 且重建时刻 `OperStatus == Up`）的候选缓存：
    /// 身份（LUID）+ 重建时刻的名字黑名单判定。
    ///
    /// 只缓存接口身份集合，不把缓存里的任何状态当作权威：每个 tick 仍用 `GetIfEntry2`
    /// 现取完整行并重新执行 `is_valid_interface` 与 `OperStatus == Up` 判定，因此缓存中的
    /// 网卡变为 Down 后会被本周期立即跳过。集合成员变化（拔插/禁用启用/链路 up-down）由
    /// `NotifyIpInterfaceChange` 置失效标志触发重建，另有 `BLACKLIST_REFRESH_SECS` 低频
    /// 全量刷新兜底。`None` 表示尚未建立或上次重建失败。仅 UI 线程读写。
    static CANDIDATE_CACHE: RefCell<Option<Vec<CachedInterface>>> = const { RefCell::new(None) };
    /// 缓存最近一次成功重建的时刻；低频全量刷新兜底的判据。仅 UI 线程读写。
    static CACHE_BUILT_AT: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// 一个合资格接口（结构合格且重建时 Up）的缓存条目。
#[derive(Clone, Copy)]
struct CachedInterface {
    luid: u64,
    /// 重建时刻该 LUID 是否命中名字黑名单（虚拟网卡偏好）；每 tick 与 `OperStatus` 等
    /// 动态判据一起参与 [`fill_candidates`]，保留既有零候选救回语义。
    blacklisted: bool,
}

/// 本周期从 `GetIfEntry2` 现取的候选行。
struct QueriedRow {
    row: MIB_IF_ROW2,
    blacklisted: bool,
}

/// 接口变更通知置位的缓存失效标志。
///
/// 写方：`on_ip_interface_change` 回调（系统只保证回调串行，不承诺固定线程）；
/// 读/清方：UI 线程 `cache_needs_rebuild` 用 `swap(false)` 消费。回调只置这一位原子量，
/// 不执行枚举、不访问 UI 线程独占的 `thread_local!`，也不在回调内取消注册。
static CACHE_INVALIDATED: AtomicBool = AtomicBool::new(false);

/// `NotifyIpInterfaceChange` 的注册句柄：0 表示未注册。
///
/// 唯一写方 `ensure_interface_notify`（成功注册才写入），唯一取走方
/// `shutdown_network_notifications`（`swap(0)`，恰好一次），配对调用
/// `CancelMibChangeNotify2`。
static NOTIFY_HANDLE: AtomicIsize = AtomicIsize::new(0);

struct MibTable(*mut MIB_IF_TABLE2);

impl MibTable {
    fn rows(&self) -> &[MIB_IF_ROW2] {
        // SAFETY: self.0 是由成功返回的 GetIfTable2 分配的非空有效指针
        //（唯一构造点 `rebuild_cache` 已判空，无其他构造路径）。
        let num_entries = unsafe { (*self.0).NumEntries as usize };
        if num_entries == 0 {
            return &[];
        }
        // SAFETY: Table 是 C 柔性数组，实际为 num_entries 个连续 MIB_IF_ROW2；
        // 切片借用绑定 &self，MibTable 析构前始终有效。
        unsafe { std::slice::from_raw_parts((*self.0).Table.as_ptr(), num_entries) }
    }
}

impl Drop for MibTable {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: self.0 由 GetIfTable2 分配，FreeMibTable 配对释放。
            unsafe {
                FreeMibTable(self.0 as *const _);
            }
        }
    }
}

pub fn reset_network_baseline() {
    INTERFACE_HISTORY.with(|hist| hist.borrow_mut().clear());
}

#[cfg(test)]
pub(crate) fn sampling_history_len() -> usize {
    INTERFACE_HISTORY.with(|hist| hist.borrow().len())
}

/// 采样一次全网卡流量并更新速率状态；断网/恢复消息投递给调用方提供的当前主窗口。
/// 仅由 UI 线程调用：计数自增/清零与退避边沿判定全在同一线程内完成，故可用 Relaxed 派生
/// 退避谓词。
///
/// 每周期不再全量枚举接口：候选 LUID 缓存在 `CANDIDATE_CACHE`，本周期用 `GetIfEntry2`
/// 逐个现取并重新判定动态状态。缓存重建的触发源有三类：首次/上次失败（`None`）、接口变更
/// 通知置位的失效标志、低频全量刷新兜底（`BLACKLIST_REFRESH_SECS`）。
/// 采集失败（全量枚举失败或单接口查询失败）按「不可用」早退：保持上次展示值、差分基线与
/// 断网退避计数不变，不把 API 故障伪装成零流量。
pub fn collect_network(hwnd: HWND) {
    ensure_interface_notify();

    let mut rebuilt_this_tick = false;
    loop {
        if cache_needs_rebuild() {
            if !rebuild_cache() {
                // 全量枚举失败：保留失效标志，下个周期继续尝试重建（不能因 TTL 未到沿用旧缓存）。
                CACHE_INVALIDATED.store(true, Ordering::Release);
                return;
            }
            rebuilt_this_tick = true;
        }

        let outcome = CANDIDATE_CACHE.with(|cell| {
            let cache = cell.borrow();
            match cache.as_deref() {
                Some(cache) => query_cached_interfaces(cache),
                None => QueryOutcome::Unavailable,
            }
        });

        match outcome {
            QueryOutcome::Complete(rows) => {
                finish_collection(hwnd, &rows);
                return;
            }
            QueryOutcome::StaleCache => {
                if rebuilt_this_tick {
                    // 刚重建过仍查不到接口：按采集不可用处理，避免同一 tick 内死循环重建。
                    return;
                }
                // 缓存中的 LUID 已不存在：置失效标志，回到循环顶部重建并重试一次。
                CACHE_INVALIDATED.store(true, Ordering::Release);
            }
            QueryOutcome::Unavailable => return,
        }
    }
}

/// 缓存是否需要重建：接口变更通知置位、尚未建立、或超过低频全量刷新间隔。
/// 消费失效标志（`swap(false)`）与判定合并：即使本轮重建失败，调用方也会把标志写回。
fn cache_needs_rebuild() -> bool {
    let invalidated = CACHE_INVALIDATED.swap(false, Ordering::AcqRel);
    let missing = CANDIDATE_CACHE.with(|cell| cell.borrow().is_none());
    let stale = CACHE_BUILT_AT.with(|built| {
        built
            .get()
            .is_none_or(|at| at.elapsed().as_secs() >= BLACKLIST_REFRESH_SECS)
    });
    invalidated || missing || stale
}

/// 全量枚举并重建候选缓存：收结构合格且当前 Up 的接口，记录 LUID 与重建时刻的名字黑名单
/// 判定。只收 Up 接口是为了让每 tick 的 `GetIfEntry2` 次数与真实活跃候选数一致（Down 接口
/// 不应持续占用查询）；Down→Up 的成员变化由接口变更通知触发重建，低频刷新兜底。
/// `GetIfTable2` 失败返回 false（调用方按采集不可用处理）。
fn rebuild_cache() -> bool {
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: 成功时 OS 分配表，由 MibTable Drop → FreeMibTable 释放。
    let result = unsafe { GetIfTable2(&mut table) };
    if result.0 != 0 || table.is_null() {
        return false;
    }

    let table_wrapper = MibTable(table);
    with_virtual_blacklist(|virtual_blacklist| {
        let entries = build_cache_entries(table_wrapper.rows(), |luid| {
            virtual_blacklist.contains(&luid)
        });
        CANDIDATE_CACHE.with(|cell| *cell.borrow_mut() = Some(entries));
        CACHE_BUILT_AT.with(|built| built.set(Some(Instant::now())));
    });
    true
}

/// 由全量枚举行构建缓存条目（纯函数，便于离线单测）：只保留 `is_valid_interface` 且当前 Up
/// 的行，名字黑名单只记录为偏好位，供每周期 `fill_candidates` 的零候选救回使用。
fn build_cache_entries(
    rows: &[MIB_IF_ROW2],
    is_blacklisted: impl Fn(u64) -> bool,
) -> Vec<CachedInterface> {
    rows.iter()
        .filter(|row| is_valid_interface(row) && row.OperStatus == IfOperStatusUp)
        .map(|row| {
            // SAFETY: 系统已初始化的 InterfaceLuid 联合体，只读 Value。
            let luid = unsafe { row.InterfaceLuid.Value };
            CachedInterface {
                luid,
                blacklisted: is_blacklisted(luid),
            }
        })
        .collect()
}

/// 单接口查询失败归类（纯函数）：`ERROR_FILE_NOT_FOUND` 表示 LUID 已不存在（缓存陈旧），
/// 其余错误不是缓存失效证据，只能按本周期采集不可用处理。
fn classify_query_error(code: u32) -> QueryOutcome {
    if code == ERROR_FILE_NOT_FOUND.0 {
        QueryOutcome::StaleCache
    } else {
        diag!("GetIfEntry2 查询接口失败: {code}");
        QueryOutcome::Unavailable
    }
}

/// 本周期对缓存中全部候选 LUID 逐个调用 `GetIfEntry2` 的结果。
enum QueryOutcome {
    /// 全部候选查询成功（是否合格/Up 由 `fill_candidates` 逐行重新判定）。
    Complete(Vec<QueriedRow>),
    /// 有候选 LUID 已不存在：缓存陈旧，调用方重建后重试一次。
    StaleCache,
    /// API 失败：本周期采集不可用，不得伪装成零流量。
    Unavailable,
}

/// 对缓存中的每个 LUID 现取一行 `MIB_IF_ROW2`；任一失败即整体按失败归类，不拿不完整候选集
/// 继续择一（否则会破坏「每周期比较全部合格接口」的语义）。
fn query_cached_interfaces(cache: &[CachedInterface]) -> QueryOutcome {
    let mut rows = Vec::with_capacity(cache.len());
    for cached in cache {
        let mut row = MIB_IF_ROW2 {
            InterfaceLuid: NET_LUID_LH { Value: cached.luid },
            ..Default::default()
        };
        // SAFETY: row 是栈上独占、已填 InterfaceLuid 的 MIB_IF_ROW2；API 仅在调用期间写入。
        let result = unsafe { GetIfEntry2(&mut row) };
        if result.0 != 0 {
            return classify_query_error(result.0);
        }
        rows.push(QueriedRow {
            row,
            blacklisted: cached.blacklisted,
        });
    }
    QueryOutcome::Complete(rows)
}

/// 采集成功后的统一收尾：筛选候选 → 独立择一 → 写速率 → 更新断网退避状态。
fn finish_collection(hwnd: HWND, rows: &[QueriedRow]) {
    let mut current_data = HashMap::with_capacity(16);
    let fell_back = fill_candidates(&mut current_data, rows);
    report_zero_candidate_fallback(fell_back);

    // 首 tick 基线不需要独立标志：历史表为空时 select_winner_interface 对每个 LUID 都取不到
    // 历史并返回 (0, 0)，同时写入本次数据——"无历史即零速"是被单测钉死的唯一属主。
    let now = Instant::now();
    let (best_speed_down, best_speed_up) = INTERFACE_HISTORY
        .with(|hist| select_winner_interface(&current_data, &mut hist.borrow_mut(), now));

    NET_SPEED_DOWN.store(best_speed_down, Ordering::Relaxed);
    NET_SPEED_UP.store(best_speed_up, Ordering::Relaxed);

    if current_data.is_empty() {
        let count = CONSECUTIVE_ZERO_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if count == BACKOFF_ZERO_THRESHOLD {
            post_to_main(hwnd, WM_USER_NETWORK_DISCONNECTED);
        }
    } else {
        let previous = CONSECUTIVE_ZERO_COUNT.swap(0, Ordering::Relaxed);
        if previous >= BACKOFF_ZERO_THRESHOLD {
            post_to_main(hwnd, WM_USER_NETWORK_RECONNECTED);
        }
    }
}

/// 候选收集 + 「零候选救回」的唯一实现（纯函数：只写 `out`，便于离线单测）。
/// 类型白名单 + MAC + 排除过滤层是**承重判据**（决定生死），名字黑名单只是**偏好**：当承重判据
/// 确有 up 接口、但一张都没通过名字黑名单时，退回忽略黑名单选卡并返回 true，否则虚拟化客户机
/// （唯一网卡名字必含 `hyper-v` / `vmware` / `vbox`）会恒为 0 B/s 并被判成断网退避。仍只选一张、
/// 仍由 `select_winner_interface` 每周期独立择大，不改「同一周期同一张卡、不累加、不跨周期
/// 粘滞赢家」的不变量。类型/MAC 判据本身误杀救不回来；被拉黑接口并非唯一候选时不触发救回。
/// 每周期对现取的行重新执行 `is_valid_interface` 与 `OperStatus == Up` 判定。
fn fill_candidates(out: &mut HashMap<u64, (u64, u64)>, rows: &[QueriedRow]) -> bool {
    out.clear();

    // 先收「承重判据 + up」的全体候选；名字黑名单留到第二步才参与。
    let mut eligible: Vec<(u64, u64, u64, bool)> = Vec::with_capacity(rows.len());
    for queried in rows {
        let row = &queried.row;
        if !is_valid_interface(row) || row.OperStatus != IfOperStatusUp {
            continue;
        }
        // SAFETY: 系统已初始化的 InterfaceLuid 联合体，只读 Value。
        let luid = unsafe { row.InterfaceLuid.Value };
        eligible.push((luid, row.InOctets, row.OutOctets, queried.blacklisted));
    }

    for (luid, in_octets, out_octets, blacklisted) in &eligible {
        if !blacklisted {
            out.insert(*luid, (*in_octets, *out_octets));
        }
    }

    if out.is_empty() && !eligible.is_empty() {
        out.extend(eligible.into_iter().map(|(luid, i, o, _)| (luid, (i, o))));
        return true;
    }

    false
}

/// 救回日志去重（纯函数）：只在「本轮进入救回状态」时为真。
///
/// 长期处于救回状态的机器上每 tick 一条日志，等于把唯一的现场诊断通道刷成噪声，
/// 所以去重不是可选优化而是本条机制的一部分。
fn should_log_fallback(previous: bool, current: bool) -> bool {
    current && !previous
}

/// 按状态切换记录救回日志：进入救回状态记一条，退出时复位以便下次进入再记一条。
fn report_zero_candidate_fallback(fell_back: bool) {
    FALLBACK_ACTIVE.with(|active| {
        if should_log_fallback(active.get(), fell_back) {
            log_event!("接口筛选零候选（候选均被名字黑名单否掉），已退回类型+MAC 判据选卡");
        }
        active.set(fell_back);
    });
}

/// 接口变更通知回调：只置原子失效标志。
///
/// 系统只保证回调串行，不承诺固定线程；因此这里不访问 UI 线程独占的 `thread_local!`、不枚举
/// 接口，也不在回调内调用 `CancelMibChangeNotify2`（从回调自身取消注册可能死锁）。回调参数中的
/// `MIB_IPINTERFACE_ROW` 也不是完整的 `MIB_IF_ROW2`，不用于重建候选列表。
unsafe extern "system" fn on_ip_interface_change(
    _caller_context: *const std::ffi::c_void,
    _row: *const MIB_IPINTERFACE_ROW,
    _notification_type: MIB_NOTIFICATION_TYPE,
) {
    CACHE_INVALIDATED.store(true, Ordering::Release);
}

/// 惰性注册接口变更通知（只注册一次）；失败不致命——缓存仍有低频全量刷新兜底。
fn ensure_interface_notify() {
    if NOTIFY_HANDLE.load(Ordering::Acquire) != 0 {
        return;
    }
    let mut handle = HANDLE::default();
    // SAFETY: 回调是 'static 函数项，不捕获调用方数据；CallerContext 传 None 且回调不使用它；
    // InitialNotification=false 表示初始枚举由 rebuild_cache 负责。成功后系统写出通知句柄，
    // 存入 NOTIFY_HANDLE 供退出时 CancelMibChangeNotify2 配对取消。
    let result = unsafe {
        NotifyIpInterfaceChange(
            AF_UNSPEC,
            Some(on_ip_interface_change),
            None,
            false,
            &mut handle,
        )
    };
    if result.0 != 0 || handle.0.is_null() {
        diag!("注册接口变更通知失败: {}", result.0);
        return;
    }
    NOTIFY_HANDLE.store(handle.0 as isize, Ordering::Release);
}

/// 退出时取消接口变更通知（UI 线程、消息循环结束后调用；不得从回调内调用）。
/// 句柄经 `swap(0)` 只取走一次，与注册成功路径构成 exactly-once 配对释放。
pub fn shutdown_network_notifications() {
    let raw = NOTIFY_HANDLE.swap(0, Ordering::AcqRel);
    if raw == 0 {
        return;
    }
    // SAFETY: raw 来自成功的 NotifyIpInterfaceChange 且经 swap(0) 只取走一次；调用点不在
    // 回调内，CancelMibChangeNotify2 会等待在途回调结束后返回，之后不再有回调访问本模块状态。
    unsafe {
        let _ = CancelMibChangeNotify2(HANDLE(raw as *mut std::ffi::c_void));
    }
}

fn post_to_main(hwnd: HWND, msg: u32) {
    // SAFETY: PostMessageW 只投递消息，线程安全；窗口已销毁时返回错误。
    unsafe {
        if PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0)).is_err() {
            diag!("投递网络状态消息({msg}) 到主窗口失败");
        }
    }
}

/// 类型白名单 + MAC 非零 + 排除过滤模块接口；虚拟网卡黑名单由调用方随后叠加。
///
/// 各判据不可互相替代：黑名单是名字关键字启发式，只认得已知虚拟设备名；类型白名单是显式的
/// 产品范围声明，其增删须按类型逐个决策，不能靠名字兜底代替。
fn is_valid_interface(row: &MIB_IF_ROW2) -> bool {
    if !SUPPORTED_IF_TYPES.contains(&row.Type) {
        return false;
    }

    if row.PhysicalAddressLength == 0 {
        return false;
    }

    // 过滤模块接口（NDIS 轻量过滤层：WFP/QoS/虚拟 WiFi 过滤驱动等）不是独立网卡，只是镜像
    // 底层接口的计数器；它们的类型与 MAC 往往和底层接口相同，不排除会让候选数被过滤层放大
    // （每个物理接口挂多个过滤层）。只排除 FilterInterface，不要求 HardwareInterface 或
    // ConnectorPresent：Hyper-V / WSL2 / Docker Desktop 下承载真实流量的 vEthernet 等虚拟
    // 网口 HardwareInterface=false，要求硬件标志会让这些环境网速恒为 0。虚拟网口过滤交由
    // 名字黑名单完成。
    if row.InterfaceAndOperStatusFlags._bitfield & FILTER_INTERFACE_FLAG != 0 {
        return false;
    }

    true
}

/// 名字启发式：只作**偏好**，不单独决定生死。
/// 候选全灭时由 [`fill_candidates`] 的零候选救回忽略本表，故宽带子串（`tap`/`ppp`/`vpn` 等）
/// 即便误伤，也不会再让用户永久看到 0 B/s。
fn is_virtual_friendly_name(name: &str) -> bool {
    let name_lower = name.to_ascii_lowercase();
    name_lower.contains("virtual")
        || name_lower.contains("vbox")
        || name_lower.contains("vmware")
        || name_lower.contains("hyper-v")
        || name_lower.contains("wsl")
        || name_lower.contains("tap")
        || name_lower.contains("vpn")
        || name_lower.contains("loopback")
        || name_lower.contains("teredo")
        || name_lower.contains("6to4")
        || name_lower.contains("ppp")
        || name_lower.contains("kvm")
        || name_lower.contains("xen")
}

/// # Safety
///
/// 调用者必须保证 `ptr` 指向有效的、以 NUL 结尾的 UTF-16 宽字符序列，
/// 且在本函数返回前该内存保持有效且不可变。
unsafe fn read_wide_string(ptr: *mut u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0;
    // SAFETY: 按函数契约在 NUL 终止的缓冲区边界内扫描。
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

fn build_virtual_blacklist() -> Option<HashSet<u64>> {
    let mut buf_size: u32 = 0;
    // SAFETY: 首次调用传 None 缓冲区，仅让系统回填所需字节数到 buf_size。
    let ret = unsafe {
        GetAdaptersAddresses(
            0,
            GET_ADAPTERS_ADDRESSES_FLAGS(0),
            None,
            None,
            &mut buf_size,
        )
    };
    if ret != ERROR_BUFFER_OVERFLOW.0 {
        return None;
    }

    // 以 u64 分配保证结构体对齐。
    let mut buf: Vec<u64> = vec![0u64; (buf_size as usize).div_ceil(8)];
    let adapter_ptr = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;

    // SAFETY: adapter_ptr 指向大小为 buf_size 字节的 u64 对齐缓冲区，调用期间独占。
    let ret = unsafe {
        GetAdaptersAddresses(
            0,
            GET_ADAPTERS_ADDRESSES_FLAGS(0),
            None,
            Some(adapter_ptr),
            &mut buf_size,
        )
    };
    if ret != 0 {
        return None;
    }

    let mut blacklist = HashSet::new();
    let mut current = adapter_ptr;
    while !current.is_null() {
        // SAFETY: 链表节点完整驻留在 buf 生命周期内，期间 buf 不可变且无重分配。
        let adapter = unsafe { &*current };

        // SAFETY: FriendlyName/Description 由 API 成功填充，为 NUL 结尾宽字符串，
        // 在 buf 生命周期内有效，满足 read_wide_string 契约。
        let friendly = unsafe { read_wide_string(adapter.FriendlyName.0) };
        let desc = unsafe { read_wide_string(adapter.Description.0) };

        if is_virtual_friendly_name(&friendly) || is_virtual_friendly_name(&desc) {
            // SAFETY: 成功返回的节点中 Luid 联合体已完全初始化，此处只读其拷贝。
            let luid_val = unsafe { adapter.Luid.Value };
            blacklist.insert(luid_val);
        }

        current = adapter.Next;
    }

    Some(blacklist)
}

/// 在 UI 线程上读取黑名单；过期时先就地重建缓存。判定与重建合并进单一可变借用锁域，避免
/// 「条件内临时借用 + 块内 borrow_mut」依赖借用 drop 时序——等价重构会变成运行时双重借用，
/// 在 `panic = "abort"` 下直接中止进程。闭包执行期间禁止再次调用本函数。
fn with_virtual_blacklist<R>(f: impl FnOnce(&HashSet<u64>) -> R) -> R {
    VIRTUAL_BLACKLIST.with(|cell| {
        let now = Instant::now();
        let mut cache = cell.borrow_mut();
        if blacklist_needs_refresh(&cache, now) {
            rebuild_virtual_blacklist(&mut cache, now, build_virtual_blacklist);
        }

        let (blacklist, _) = &*cache;
        f(blacklist)
    })
}

fn blacklist_needs_refresh(cache: &(HashSet<u64>, Option<Instant>), now: Instant) -> bool {
    let (_, last_refresh) = cache;
    last_refresh
        .is_none_or(|t| now.saturating_duration_since(t).as_secs() >= BLACKLIST_REFRESH_SECS)
}

/// 重建黑名单缓存：成功覆盖表；失败保留旧表并刷新时间戳，沿用旧表一个缓存周期。
fn rebuild_virtual_blacklist(
    cache: &mut (HashSet<u64>, Option<Instant>),
    now: Instant,
    rebuild: impl FnOnce() -> Option<HashSet<u64>>,
) {
    match rebuild() {
        Some(set) => *cache = (set, Some(now)),
        None => cache.1 = Some(now),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusDown;

    #[test]
    fn test_is_valid_interface_ethernet() {
        let row = MIB_IF_ROW2 {
            Type: IF_TYPE_ETHERNET_CSMACD,
            PhysicalAddressLength: 6,
            ..Default::default()
        };
        assert!(is_valid_interface(&row));
    }

    #[test]
    fn test_is_valid_interface_wifi() {
        let row = MIB_IF_ROW2 {
            Type: IF_TYPE_IEEE80211,
            PhysicalAddressLength: 6,
            ..Default::default()
        };
        assert!(is_valid_interface(&row));
    }

    #[test]
    fn test_is_valid_interface_wwan_accepted() {
        // 用 crate 常量（而非本文件数组）作输入，删掉白名单里的 WWANPP 即变红：
        // 蜂窝上网设备此前因白名单只放行 6/71 而恒显示 0 速率。
        for if_type in [IF_TYPE_WWANPP, IF_TYPE_WWANPP2] {
            let row = MIB_IF_ROW2 {
                Type: if_type,
                PhysicalAddressLength: 6,
                ..Default::default()
            };
            assert!(is_valid_interface(&row), "IfType {if_type} 应被放行");
        }
    }

    #[test]
    fn test_is_valid_interface_unknown_type_rejected() {
        let row = MIB_IF_ROW2 {
            Type: 24,
            PhysicalAddressLength: 6,
            ..Default::default()
        };
        assert!(!is_valid_interface(&row));
    }

    #[test]
    fn test_is_valid_interface_zero_mac_rejected() {
        // PhysicalAddressLength == 0 表示无 MAC 地址，不可用于流量统计。
        let row = MIB_IF_ROW2 {
            Type: IF_TYPE_ETHERNET_CSMACD,
            PhysicalAddressLength: 0,
            ..Default::default()
        };
        assert!(!is_valid_interface(&row));
    }

    #[test]
    fn test_is_valid_interface_filter_layer_rejected() {
        // NDIS 过滤层（WFP/QoS/虚拟 WiFi 过滤驱动）类型与 MAC 可与底层网卡相同，
        // 只有 FilterInterface 标志能区分它们；不排除会让候选数被过滤层放大。
        let row = MIB_IF_ROW2 {
            Type: IF_TYPE_IEEE80211,
            PhysicalAddressLength: 6,
            InterfaceAndOperStatusFlags:
                windows::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2_0 {
                    _bitfield: FILTER_INTERFACE_FLAG,
                },
            ..Default::default()
        };
        assert!(!is_valid_interface(&row), "FilterInterface 必须被排除");
    }

    #[test]
    fn test_is_valid_interface_keeps_non_hardware_virtual_adapter() {
        // Hyper-V / WSL2 / Docker 的 vEthernet 等接口 HardwareInterface=false 但承载真实流量；
        // 只排除 FilterInterface，不得把 HardwareInterface/ConnectorPresent 当必要条件。
        let row = MIB_IF_ROW2 {
            Type: IF_TYPE_ETHERNET_CSMACD,
            PhysicalAddressLength: 6,
            ..Default::default()
        };
        assert_eq!(row.InterfaceAndOperStatusFlags._bitfield, 0);
        assert!(is_valid_interface(&row), "非过滤层虚拟网口必须放行");
    }

    #[test]
    fn test_virtual_friendly_name_matrix() {
        // 每个样本只命中其标注的关键字：若删掉任一 contains 判据，对应样本即变红。
        let virtual_cases = [
            ("Virtual Ethernet Device", "virtual"),
            ("VBoxNetLwf", "vbox"),
            ("VMware VMNet Bridge", "vmware"),
            ("Hyper-V Network Adapter", "hyper-v"),
            ("vEthernet (WSL)", "wsl"),
            ("TAP-Windows Adapter V9", "tap"),
            ("VPN Client Adapter", "vpn"),
            ("Microsoft Loopback Adapter", "loopback"),
            ("Teredo Tunneling Pseudo-Interface", "teredo"),
            // ISATAP 名字含 "tap" 子串而被拉黑，这不是误伤、但确实是已知代价：
            // 该代价由 `fill_candidates` 的零候选救回承担（候选全灭时忽略本表），
            // 名字判据因此不再单独决定生死。
            ("Microsoft ISATAP Adapter", "tap"),
            ("Microsoft 6to4 Adapter", "6to4"),
            ("PPP Adapter", "ppp"),
            ("KVM Net Adapter", "kvm"),
            ("Xen Network Interface", "xen"),
            ("VBOX Network Adapter", "vbox"),
        ];
        for (name, keyword) in virtual_cases {
            assert!(
                is_virtual_friendly_name(name),
                "{name} 应命中关键字 {keyword}"
            );
        }

        for name in [
            "Intel(R) Ethernet Connection I219-LM",
            "Realtek PCIe GbE Family Controller",
            "Killer Wi-Fi 6 AX1650",
        ] {
            assert!(!is_virtual_friendly_name(name), "{name} 不应误判");
        }
    }

    #[test]
    fn test_reset_network_baseline_clears_history() {
        // 非空前置：先写入暂停前的旧基线，否则空历史断言恒成立、
        // reset 写成空函数也能通过，抓不住生产重置失效的回归。
        INTERFACE_HISTORY.with(|hist| {
            hist.borrow_mut().insert(100, (10000, 5000, Instant::now()));
        });
        assert_ne!(sampling_history_len(), 0);

        reset_network_baseline();
        assert_eq!(sampling_history_len(), 0);
    }

    #[test]
    fn test_baseline_reset_first_sample_rebaselines_second_sample_diffs() {
        // 贯通语义：真历史 → 真重置入口 → 首样本只建基线零速 → 次样本正常差分。
        let t0 = Instant::now();
        INTERFACE_HISTORY.with(|hist| {
            hist.borrow_mut().insert(100, (10000, 5000, t0));
        });
        reset_network_baseline();

        // 锁屏 1 小时期间的累计流量（+150GB）不得参与差分。
        let t_resume = t0 + std::time::Duration::from_secs(3600);
        let mut current = HashMap::new();
        current.insert(100, (160_000_000_000u64, 35_000_000_000u64));
        let (down, up) = INTERFACE_HISTORY
            .with(|hist| select_winner_interface(&current, &mut hist.borrow_mut(), t_resume));
        assert_eq!((down, up), (0, 0));

        // 次样本：1s 后小增量应正常差分，而非继续零速。
        let t_next = t_resume + std::time::Duration::from_secs(1);
        let mut resumed = HashMap::new();
        resumed.insert(100, (160_000_001_000u64, 35_000_000_500u64));
        let (down_next, up_next) = INTERFACE_HISTORY
            .with(|hist| select_winner_interface(&resumed, &mut hist.borrow_mut(), t_next));
        assert_eq!((down_next, up_next), (1000, 500));

        reset_network_baseline();
    }

    #[test]
    fn test_blacklist_needs_refresh_when_empty_or_stale() {
        let now = Instant::now();

        assert!(blacklist_needs_refresh(&(HashSet::new(), None), now));
        // 「刷新时间戳就是 now」不算陈旧。这一侧断言刻意放在下面的提前 return 之前，
        // 否则开机不足 30 秒时整条用例只跑了一半就结束。
        assert!(!blacklist_needs_refresh(&(HashSet::new(), Some(now)), now));
        // Instant 只可加不可回推：它以 QPC 为原点（自系统启动计数），开机不足
        // BLACKLIST_REFRESH_SECS 秒时 `now - Duration` 会 panic（release 是
        // panic=abort，直接终结进程）。此时构造不出「陈旧时间戳」，跳过这一侧。
        let Some(stale) = now.checked_sub(std::time::Duration::from_secs(BLACKLIST_REFRESH_SECS))
        else {
            return;
        };
        assert!(blacklist_needs_refresh(&(HashSet::new(), Some(stale)), now));
    }

    #[test]
    fn test_blacklist_refresh_success_replaces_cache() {
        let old_time = Instant::now();
        let mut cache = (HashSet::from([1]), Some(old_time));
        let now = old_time + std::time::Duration::from_secs(BLACKLIST_REFRESH_SECS + 1);

        rebuild_virtual_blacklist(&mut cache, now, || Some(HashSet::from([2])));

        let (list, refreshed_at) = &cache;
        assert_eq!(list, &HashSet::from([2]));
        assert!(refreshed_at.is_some_and(|t| t >= old_time));
        assert!(!blacklist_needs_refresh(&cache, now));
    }

    #[test]
    fn test_blacklist_refresh_failure_keeps_old_list_and_resets_timer() {
        let old_time = Instant::now();
        let mut cache = (HashSet::from([7]), Some(old_time));
        let now = old_time + std::time::Duration::from_secs(BLACKLIST_REFRESH_SECS + 1);

        let mut rebuild_calls = 0;
        rebuild_virtual_blacklist(&mut cache, now, || {
            rebuild_calls += 1;
            None
        });

        assert_eq!(rebuild_calls, 1);
        let (list, refreshed_at) = &cache;
        assert_eq!(list, &HashSet::from([7]));
        assert_eq!(*refreshed_at, Some(now));
        assert!(!blacklist_needs_refresh(&cache, now));
    }

    #[test]
    fn test_blacklist_refresh_failure_without_old_list_stores_empty_list() {
        let now = Instant::now();
        let mut cache = (HashSet::new(), None);

        rebuild_virtual_blacklist(&mut cache, now, || None);

        let (list, refreshed_at) = &cache;
        assert!(list.is_empty());
        assert_eq!(*refreshed_at, Some(now));
        assert!(!blacklist_needs_refresh(&cache, now));
    }

    // ===== 候选筛选与零候选救回 =====

    /// 构造一行用于筛选的接口记录：只填筛选与计数用到的字段。
    fn candidate_row(luid: u64, if_type: u32, is_up: bool) -> MIB_IF_ROW2 {
        MIB_IF_ROW2 {
            InterfaceLuid: NET_LUID_LH { Value: luid },
            Type: if_type,
            PhysicalAddressLength: 6,
            OperStatus: if is_up {
                IfOperStatusUp
            } else {
                IfOperStatusDown
            },
            InOctets: 1_000,
            OutOctets: 2_000,
            ..Default::default()
        }
    }

    /// 构造本周期 GetIfEntry2 现取行 + 缓存中的名字黑名单偏好位。
    fn queried_row(luid: u64, if_type: u32, is_up: bool, blacklisted: bool) -> QueriedRow {
        QueriedRow {
            row: candidate_row(luid, if_type, is_up),
            blacklisted,
        }
    }

    #[test]
    fn test_all_candidates_blacklisted_falls_back() {
        // 虚拟化客户机场景：唯一那张网卡的名字必被黑名单命中，其 LUID 因此进黑名单
        // （此处直接以 LUID 表达 build_virtual_blacklist 的结论，名字判据本身由下面
        // 这条断言钉住）。没有救回时这里恒为空候选 ⇒ 永久 0 B/s + 断网退避。
        assert!(is_virtual_friendly_name(
            "Microsoft Hyper-V Network Adapter"
        ));
        let rows = [queried_row(100, IF_TYPE_ETHERNET_CSMACD, true, true)];
        let mut out = HashMap::new();

        let fell_back = fill_candidates(&mut out, &rows);

        assert!(fell_back, "候选全灭时必须走救回");
        assert_eq!(
            out,
            HashMap::from([(100, (1_000, 2_000))]),
            "救回后仍要选出一张"
        );
    }

    #[test]
    fn test_partial_blacklist_does_not_fall_back() {
        // 救回只在「零候选」时生效：还剩一张能过筛的卡时不得把被拉黑的卡放回来，
        // 否则就从「显示那张卡」退化为「显示另一张卡」。
        let rows = [
            queried_row(100, IF_TYPE_ETHERNET_CSMACD, true, true),
            queried_row(200, IF_TYPE_IEEE80211, true, false),
        ];
        let mut out = HashMap::new();

        let fell_back = fill_candidates(&mut out, &rows);

        assert!(!fell_back);
        assert_eq!(out, HashMap::from([(200, (1_000, 2_000))]));
    }

    #[test]
    fn test_no_up_interface_does_not_fall_back() {
        // 承重判据自己一张都不放行时救回不得触发：此时恒 0 与断网退避是正确语义，
        // 救回会把「真的没有可采样接口」掩盖成有数据。
        let mut zero_mac = candidate_row(300, IF_TYPE_ETHERNET_CSMACD, true);
        zero_mac.PhysicalAddressLength = 0;
        let rows = [
            queried_row(100, 24, true, true), // 类型不在白名单
            queried_row(200, IF_TYPE_ETHERNET_CSMACD, false, true), // 非 up
            QueriedRow {
                row: zero_mac, // 无 MAC
                blacklisted: true,
            },
        ];
        let mut out = HashMap::new();

        let fell_back = fill_candidates(&mut out, &rows);

        assert!(!fell_back, "没有可采样的 up 接口时不得救回");
        assert!(out.is_empty(), "空候选保持原样：断网退避依赖它");
    }

    #[test]
    fn test_cached_interface_going_down_is_skipped_each_tick() {
        // 缓存只存身份：即使该 LUID 仍在缓存里，本周期现取的行 OperStatus=Down 时也不得参与择一。
        let down = [queried_row(100, IF_TYPE_IEEE80211, false, false)];
        let mut out = HashMap::new();
        assert!(!fill_candidates(&mut out, &down));
        assert!(out.is_empty(), "Down 的缓存接口必须被本周期跳过");

        let up = [queried_row(100, IF_TYPE_IEEE80211, true, false)];
        assert!(!fill_candidates(&mut out, &up));
        assert_eq!(out, HashMap::from([(100, (1_000, 2_000))]));
    }

    #[test]
    fn test_build_cache_entries_excludes_filter_layers_and_records_blacklist() {
        let mut filter = candidate_row(1, IF_TYPE_IEEE80211, true);
        filter.InterfaceAndOperStatusFlags._bitfield = FILTER_INTERFACE_FLAG;
        let real = candidate_row(2, IF_TYPE_IEEE80211, true);
        let blacklisted = candidate_row(3, IF_TYPE_ETHERNET_CSMACD, true);
        let down = candidate_row(4, IF_TYPE_ETHERNET_CSMACD, false);
        let rows = [filter, real, blacklisted, down];

        let entries = build_cache_entries(&rows, |luid| luid == 3);

        let luids: Vec<u64> = entries.iter().map(|e| e.luid).collect();
        assert_eq!(
            luids,
            vec![2, 3],
            "过滤层与 Down 接口不入缓存，Up 的真实网卡保留"
        );
        assert!(!entries[0].blacklisted);
        assert!(entries[1].blacklisted, "黑名单偏好位随条目缓存");
    }

    #[test]
    fn test_classify_query_error_distinguishes_stale_from_unavailable() {
        assert!(matches!(
            classify_query_error(ERROR_FILE_NOT_FOUND.0),
            QueryOutcome::StaleCache
        ));
        assert!(matches!(classify_query_error(5), QueryOutcome::Unavailable));
    }

    #[test]
    fn test_fallback_log_dedup() {
        assert!(should_log_fallback(false, true), "进入救回记一条");
        assert!(
            !should_log_fallback(true, true),
            "持续处于救回不得每 tick 记"
        );
        assert!(!should_log_fallback(false, false), "常态不记");
        // 退出救回后再进入是新的状态切换，必须再记一条。
        assert!(should_log_fallback(false, true));
    }
}
