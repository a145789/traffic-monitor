//! 网卡流量采样：接口过滤、虚拟网卡偏好判定、断网/恢复判定。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::Instant;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, FreeMibTable, GetIfEntry2, GetIfTable2, IF_TYPE_ETHERNET_CSMACD,
    IF_TYPE_IEEE80211, IF_TYPE_WWANPP, IF_TYPE_WWANPP2, MIB_IF_ROW2, MIB_IF_TABLE2,
    MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, NotifyIpInterfaceChange,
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
/// [`is_virtual_preferred_out`] 的虚拟偏好降级；该缺口需与偏好策略一并决策。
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
/// 按位定义用到的掩码。
const HARDWARE_INTERFACE_FLAG: u8 = 0x01;
const FILTER_INTERFACE_FLAG: u8 = 0x02;

thread_local! {
    static INTERFACE_HISTORY: RefCell<HashMap<u64, Sample>> = RefCell::new(HashMap::with_capacity(16));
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

#[derive(Clone, Copy)]
struct CachedInterface {
    luid: u64,
    virtual_preferred_out: bool,
}

struct QueriedRow {
    row: MIB_IF_ROW2,
    virtual_preferred_out: bool,
}

/// 接口变更通知置位的缓存失效标志。
///
/// 写方：`on_ip_interface_change` 回调（系统只保证回调串行，不承诺固定线程）；
/// 读/清方：UI 线程 `take_cache_rebuild_needed` 用 `swap(false)` 消费。回调只置这一位原子量，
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
/// 采集失败（全量枚举失败或单接口查询失败）按「不可用」早退：保持上次展示值、差分基线与
/// 断网退避计数不变，不把 API 故障伪装成零流量。
pub fn collect_network(hwnd: HWND) {
    ensure_interface_notify();

    let mut rebuilt_this_tick = false;
    loop {
        if take_cache_rebuild_needed() {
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
                CACHE_INVALIDATED.store(true, Ordering::Release);
            }
            QueryOutcome::Unavailable => return,
        }
    }
}

fn take_cache_rebuild_needed() -> bool {
    let invalidated = CACHE_INVALIDATED.swap(false, Ordering::AcqRel);
    let missing = CANDIDATE_CACHE.with(|cell| cell.borrow().is_none());
    let stale = CACHE_BUILT_AT.with(|built| {
        built
            .get()
            .is_none_or(|at| at.elapsed().as_secs() >= BLACKLIST_REFRESH_SECS)
    });
    invalidated || missing || stale
}

/// 全量枚举并重建候选缓存：收结构合格且当前 Up 的接口，记录 LUID 与重建时刻的虚拟网卡
/// 偏好位。只收 Up 接口是为了让每 tick 的 `GetIfEntry2` 次数与真实活跃候选数一致（Down 接口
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
    let entries = build_cache_entries(table_wrapper.rows());
    CANDIDATE_CACHE.with(|cell| *cell.borrow_mut() = Some(entries));
    CACHE_BUILT_AT.with(|built| built.set(Some(Instant::now())));
    true
}

fn build_cache_entries(rows: &[MIB_IF_ROW2]) -> Vec<CachedInterface> {
    rows.iter()
        .filter(|row| is_valid_interface(row) && row.OperStatus == IfOperStatusUp)
        .map(|row| {
            // SAFETY: 系统已初始化的 InterfaceLuid 联合体，只读 Value。
            let luid = unsafe { row.InterfaceLuid.Value };
            CachedInterface {
                luid,
                virtual_preferred_out: is_virtual_preferred_out(row),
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

enum QueryOutcome {
    Complete(Vec<QueriedRow>),
    StaleCache,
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
            virtual_preferred_out: cached.virtual_preferred_out,
        });
    }
    QueryOutcome::Complete(rows)
}

fn finish_collection(hwnd: HWND, rows: &[QueriedRow]) {
    let mut current_data = HashMap::with_capacity(16);
    let fell_back = fill_candidates(&mut current_data, rows);
    report_zero_candidate_fallback(fell_back);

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
/// 类型白名单 + MAC + 排除过滤层是**承重判据**（决定生死），虚拟网卡偏好只是**偏好**：当承重
/// 判据确有 up 接口、但一张都没通过虚拟偏好筛选时，退回忽略偏好选卡并返回 true，否则虚拟化
/// 客户机（唯一网卡为非硬件虚拟网口）会恒为 0 B/s 并被判成断网退避。仍只选一张、仍由
/// `select_winner_interface` 每周期独立择大，不改「同一周期同一张卡、不累加、不跨周期粘滞
/// 赢家」的不变量。类型/MAC 判据本身误杀救不回来；被标记偏好的接口并非唯一候选时不触发救回。
/// 每周期对现取的行重新执行 `is_valid_interface` 与 `OperStatus == Up` 判定。
fn fill_candidates(out: &mut HashMap<u64, (u64, u64)>, rows: &[QueriedRow]) -> bool {
    out.clear();

    let mut eligible: Vec<(u64, u64, u64, bool)> = Vec::with_capacity(rows.len());
    for queried in rows {
        let row = &queried.row;
        if !is_valid_interface(row) || row.OperStatus != IfOperStatusUp {
            continue;
        }
        // SAFETY: 系统已初始化的 InterfaceLuid 联合体，只读 Value。
        let luid = unsafe { row.InterfaceLuid.Value };
        eligible.push((
            luid,
            row.InOctets,
            row.OutOctets,
            queried.virtual_preferred_out,
        ));
    }

    for (luid, in_octets, out_octets, virtual_preferred_out) in &eligible {
        if !virtual_preferred_out {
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

/// 类型白名单 + MAC 非零 + 排除过滤模块接口；虚拟网卡偏好由调用方随后叠加。
///
/// 各判据不可互相替代：类型白名单是显式的产品范围声明，其增删须按类型逐个决策，不能靠
/// 名字兜底代替；过滤层由系统标志 `FilterInterface` 排除；虚拟网卡偏好只影响同周期多候选
/// 时的优先级，不决定接口能否参与统计。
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
    // 网口 HardwareInterface=false，要求硬件标志会让这些环境网速恒为 0。
    if row.InterfaceAndOperStatusFlags._bitfield & FILTER_INTERFACE_FLAG != 0 {
        return false;
    }

    true
}

fn wide_field_to_string(field: &[u16]) -> String {
    let len = field.iter().position(|&c| c == 0).unwrap_or(field.len());
    String::from_utf16_lossy(&field[..len])
}

/// 虚拟网卡偏好判据：原生字段为主、名字启发式为辅，只作**偏好**不单独决定生死。
///
/// - `HardwareInterface=false`：vEthernet / TAP / VPN / Wi-Fi Direct 等非硬件接口优先度
///   低于硬件接口；但绝不作为排除条件（Hyper-V/WSL2/Docker 仅剩虚拟网口时由零候选救回放行）。
/// - 名字关键字：保留既有虚拟设备名偏好，兜住自报 `HardwareInterface=true` 的虚拟适配器；
///   名称取自 `MIB_IF_ROW2` 自带的 `Alias`/`Description`，不再调用 `GetAdaptersAddresses`。
///
/// 候选全灭时由 [`fill_candidates`] 的零候选救回忽略本偏好，故宽带子串（`tap`/`ppp`/`vpn` 等）
/// 即便误伤，也不会再让用户永久看到 0 B/s。
fn is_virtual_preferred_out(row: &MIB_IF_ROW2) -> bool {
    if row.InterfaceAndOperStatusFlags._bitfield & HARDWARE_INTERFACE_FLAG == 0 {
        return true;
    }
    let alias = wide_field_to_string(&row.Alias);
    let desc = wide_field_to_string(&row.Description);
    is_virtual_friendly_name(&alias) || is_virtual_friendly_name(&desc)
}

/// 名字启发式：只作**偏好**，不单独决定生死。
/// 候选全灭时由 [`fill_candidates`] 的零候选救回忽略本偏好。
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::NetworkManagement::IpHelper::IF_TYPE_SOFTWARE_LOOPBACK;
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
            Type: IF_TYPE_SOFTWARE_LOOPBACK,
            PhysicalAddressLength: 6,
            ..Default::default()
        };
        assert!(!is_valid_interface(&row));
    }

    #[test]
    fn test_is_valid_interface_zero_mac_rejected() {
        let row = MIB_IF_ROW2 {
            Type: IF_TYPE_ETHERNET_CSMACD,
            PhysicalAddressLength: 0,
            ..Default::default()
        };
        assert!(!is_valid_interface(&row));
    }

    #[test]
    fn test_is_valid_interface_filter_layer_rejected() {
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
        INTERFACE_HISTORY.with(|hist| {
            hist.borrow_mut().insert(
                100,
                Sample {
                    in_octets: 10000,
                    out_octets: 5000,
                    sampled_at: Instant::now(),
                },
            );
        });
        assert_ne!(sampling_history_len(), 0);

        reset_network_baseline();
        assert_eq!(sampling_history_len(), 0);
    }

    #[test]
    fn test_baseline_reset_first_sample_rebaselines_second_sample_diffs() {
        let t0 = Instant::now();
        INTERFACE_HISTORY.with(|hist| {
            hist.borrow_mut().insert(
                100,
                Sample {
                    in_octets: 10000,
                    out_octets: 5000,
                    sampled_at: t0,
                },
            );
        });
        reset_network_baseline();

        let t_resume = t0 + std::time::Duration::from_secs(3600);
        let mut current = HashMap::new();
        current.insert(100, (160_000_000_000u64, 35_000_000_000u64));
        let (down, up) = INTERFACE_HISTORY
            .with(|hist| select_winner_interface(&current, &mut hist.borrow_mut(), t_resume));
        assert_eq!((down, up), (0, 0));

        let t_next = t_resume + std::time::Duration::from_secs(1);
        let mut resumed = HashMap::new();
        resumed.insert(100, (160_000_001_000u64, 35_000_000_500u64));
        let (down_next, up_next) = INTERFACE_HISTORY
            .with(|hist| select_winner_interface(&resumed, &mut hist.borrow_mut(), t_next));
        assert_eq!((down_next, up_next), (1000, 500));

        reset_network_baseline();
    }

    #[test]
    fn test_virtual_preference_uses_hardware_flag_and_mib_names() {
        let mut hw = candidate_row(1, IF_TYPE_IEEE80211, true);
        hw.InterfaceAndOperStatusFlags._bitfield = HARDWARE_INTERFACE_FLAG;
        set_wide_field(&mut hw.Alias, "WLAN");
        set_wide_field(&mut hw.Description, "Intel(R) Wi-Fi 6E AX211 160MHz");
        assert!(!is_virtual_preferred_out(&hw), "真实硬件网卡不应被偏好排除");

        let mut veth = candidate_row(2, IF_TYPE_ETHERNET_CSMACD, true);
        set_wide_field(&mut veth.Alias, "vEthernet (Default Switch)");
        set_wide_field(&mut veth.Description, "Hyper-V Virtual Ethernet Adapter");
        assert!(is_virtual_preferred_out(&veth));
        assert!(
            is_valid_interface(&veth),
            "非过滤层虚拟网口必须保留候选资格"
        );

        let mut named = candidate_row(3, IF_TYPE_ETHERNET_CSMACD, true);
        named.InterfaceAndOperStatusFlags._bitfield = HARDWARE_INTERFACE_FLAG;
        set_wide_field(&mut named.Alias, "VPN Client Adapter");
        assert!(is_virtual_preferred_out(&named));

        let mut plain = candidate_row(4, IF_TYPE_ETHERNET_CSMACD, true);
        set_wide_field(&mut plain.Alias, "以太网");
        set_wide_field(&mut plain.Description, "Realtek PCIe GbE Family Controller");
        assert!(!is_virtual_friendly_name(&wide_field_to_string(
            &plain.Alias
        )));
        assert!(!is_virtual_friendly_name(&wide_field_to_string(
            &plain.Description
        )));
    }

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

    fn set_wide_field(field: &mut [u16; 257], text: &str) {
        field.fill(0);
        for (slot, unit) in field.iter_mut().zip(text.encode_utf16()) {
            *slot = unit;
        }
    }

    fn queried_row(
        luid: u64,
        if_type: u32,
        is_up: bool,
        virtual_preferred_out: bool,
    ) -> QueriedRow {
        QueriedRow {
            row: candidate_row(luid, if_type, is_up),
            virtual_preferred_out,
        }
    }

    #[test]
    fn test_all_candidates_blacklisted_falls_back() {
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
        let mut zero_mac = candidate_row(300, IF_TYPE_ETHERNET_CSMACD, true);
        zero_mac.PhysicalAddressLength = 0;
        let rows = [
            queried_row(100, IF_TYPE_SOFTWARE_LOOPBACK, true, true),
            queried_row(200, IF_TYPE_ETHERNET_CSMACD, false, true),
            QueriedRow {
                row: zero_mac,
                virtual_preferred_out: true,
            },
        ];
        let mut out = HashMap::new();

        let fell_back = fill_candidates(&mut out, &rows);

        assert!(!fell_back, "没有可采样的 up 接口时不得救回");
        assert!(out.is_empty(), "空候选保持原样：断网退避依赖它");
    }

    #[test]
    fn test_cached_interface_going_down_is_skipped_each_tick() {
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
        let mut real = candidate_row(2, IF_TYPE_IEEE80211, true);
        real.InterfaceAndOperStatusFlags._bitfield = HARDWARE_INTERFACE_FLAG;
        set_wide_field(&mut real.Alias, "WLAN");
        let mut virtual_row = candidate_row(3, IF_TYPE_ETHERNET_CSMACD, true);
        set_wide_field(&mut virtual_row.Alias, "vEthernet (WSL)");
        let mut down = candidate_row(4, IF_TYPE_ETHERNET_CSMACD, false);
        down.InterfaceAndOperStatusFlags._bitfield = HARDWARE_INTERFACE_FLAG;
        let rows = [filter, real, virtual_row, down];

        let entries = build_cache_entries(&rows);

        let luids: Vec<u64> = entries.iter().map(|e| e.luid).collect();
        assert_eq!(
            luids,
            vec![2, 3],
            "过滤层与 Down 接口不入缓存，Up 的网卡保留"
        );
        assert!(!entries[0].virtual_preferred_out, "硬件网卡不标记虚拟偏好");
        assert!(
            entries[1].virtual_preferred_out,
            "非硬件虚拟网口标记虚拟偏好"
        );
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
        assert!(should_log_fallback(false, true));
    }
}
