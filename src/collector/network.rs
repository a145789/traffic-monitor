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

/// 允许统计的接口类型（不含 `IF_TYPE_PPP`(23)，否则 WAN Miniport 会受虚拟偏好降级）。
/// 须包含蜂窝物理承载 `WWANPP`/`WWANPP2`，否则 LTE/5G 流量恒为 0。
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
    /// 合资格 Up 接口缓存（LUID + 虚拟网卡偏好判定 + 最近一次成功重建时刻）；每 tick 仍用
    /// `GetIfEntry2` 重检。写/读：UI 线程；失效触发：`NotifyIpInterfaceChange` 回调置位或
    /// `BLACKLIST_REFRESH_SECS` 兜底。
    static CANDIDATE_CACHE: RefCell<Option<(Vec<CachedInterface>, Instant)>> = const { RefCell::new(None) };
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

/// 缓存失效标志。写：`on_ip_interface_change` 回调（任意系统线程）；读/清：UI 线程 `swap(false)`。
static CACHE_INVALIDATED: AtomicBool = AtomicBool::new(false);

/// `NotifyIpInterfaceChange` 句柄（0=未注册）。写：`ensure_interface_notify`；取走：`shutdown_network_notifications`（exactly-once）。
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
            unsafe { FreeMibTable(self.0 as *const _) };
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

/// 采集一次流量并更新速率（UI 线程）；API 失败按「不可用」早退，保持上次展示值、基线与退避不变。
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

        let outcome = CANDIDATE_CACHE.with(|cell| match cell.borrow().as_ref() {
            Some((entries, _)) => query_cached_interfaces(entries),
            None => QueryOutcome::Unavailable,
        });
        match outcome {
            QueryOutcome::Complete(rows) => return finish_collection(hwnd, &rows),
            QueryOutcome::StaleCache if !rebuilt_this_tick => {
                CACHE_INVALIDATED.store(true, Ordering::Release);
            }
            // 刚重建过仍查不到接口（或缓存缺失）：按采集不可用处理，避免同一 tick 内死循环重建。
            QueryOutcome::StaleCache | QueryOutcome::Unavailable => return,
        }
    }
}

fn take_cache_rebuild_needed() -> bool {
    CACHE_INVALIDATED.swap(false, Ordering::AcqRel)
        || CANDIDATE_CACHE.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_none_or(|(_, at)| at.elapsed().as_secs() >= BLACKLIST_REFRESH_SECS)
        })
}

/// 全量枚举并重建候选缓存：收结构合格且当前 Up 的接口，记录 LUID 与重建时刻的虚拟网卡
/// 偏好位。只收 Up 接口是为了让每 tick 的 `GetIfEntry2` 次数与真实活跃候选数一致（Down 接口
/// 不应持续占用查询）；Down→Up 的成员变化由接口变更通知触发重建，低频刷新兜底。
/// `GetIfTable2` 失败返回 false（调用方按采集不可用处理）。
fn rebuild_cache() -> bool {
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: 成功时 OS 分配表，由 MibTable Drop → FreeMibTable 释放。
    if unsafe { GetIfTable2(&mut table) }.0 != 0 || table.is_null() {
        return false;
    }
    let entries = build_cache_entries(MibTable(table).rows());
    CANDIDATE_CACHE.with(|cell| *cell.borrow_mut() = Some((entries, Instant::now())));
    true
}

fn build_cache_entries(rows: &[MIB_IF_ROW2]) -> Vec<CachedInterface> {
    rows.iter()
        .filter(|row| is_valid_interface(row) && row.OperStatus == IfOperStatusUp)
        .map(|row| CachedInterface {
            luid: interface_luid(row),
            virtual_preferred_out: is_virtual_preferred_out(row),
        })
        .collect()
}

fn interface_luid(row: &MIB_IF_ROW2) -> u64 {
    // SAFETY: 系统已初始化的 InterfaceLuid 联合体，只读 Value。
    unsafe { row.InterfaceLuid.Value }
}

/// 单接口查询失败归类（纯函数）：`ERROR_FILE_NOT_FOUND` 表示 LUID 已不存在（缓存陈旧），
/// 其余错误不是缓存失效证据，只能按本周期采集不可用处理。
fn classify_query_error(code: u32) -> QueryOutcome {
    if code == ERROR_FILE_NOT_FOUND.0 {
        return QueryOutcome::StaleCache;
    }
    diag!("GetIfEntry2 查询接口失败: {code}");
    QueryOutcome::Unavailable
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
        if CONSECUTIVE_ZERO_COUNT.fetch_add(1, Ordering::Relaxed) + 1 == BACKOFF_ZERO_THRESHOLD {
            post_to_main(hwnd, WM_USER_NETWORK_DISCONNECTED);
        }
    } else if CONSECUTIVE_ZERO_COUNT.swap(0, Ordering::Relaxed) >= BACKOFF_ZERO_THRESHOLD {
        post_to_main(hwnd, WM_USER_NETWORK_RECONNECTED);
    }
}

/// 收集本周期候选并处理「零候选救回」（纯函数，每 tick 重检 `is_valid_interface` 与 `IfOperStatusUp`）。
/// 虚拟偏好仅影响优先级；若合格 Up 接口全被偏好排除则退回全部合格接口，避免纯虚拟网卡环境恒显示 0 B/s。
fn fill_candidates(out: &mut HashMap<u64, (u64, u64)>, rows: &[QueriedRow]) -> bool {
    out.clear();
    let eligible = move || {
        rows.iter()
            .filter(|q| is_valid_interface(&q.row) && q.row.OperStatus == IfOperStatusUp)
    };
    let all_virtual = eligible().all(|q| q.virtual_preferred_out);
    if all_virtual && eligible().next().is_none() {
        return false;
    }
    for q in eligible().filter(|q| all_virtual || !q.virtual_preferred_out) {
        out.insert(interface_luid(&q.row), (q.row.InOctets, q.row.OutOctets));
    }
    all_virtual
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
        if should_log_fallback(active.replace(fell_back), fell_back) {
            log_event!("接口筛选零候选（候选均被名字黑名单否掉），已退回类型+MAC 判据选卡");
        }
    });
}

/// 接口变更通知回调：仅置原子标志（不访问 UI `thread_local!`，禁止回调内调 `CancelMibChangeNotify2` 防死锁）。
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
    let _ = unsafe { CancelMibChangeNotify2(HANDLE(raw as *mut std::ffi::c_void)) };
}

fn post_to_main(hwnd: HWND, msg: u32) {
    // SAFETY: PostMessageW 只投递消息，线程安全；窗口已销毁时返回错误。
    if unsafe { PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0)) }.is_err() {
        diag!("投递网络状态消息({msg}) 到主窗口失败");
    }
}

/// 接口资格判据：类型白名单 + MAC 非零 + 排除 `FilterInterface`（虚拟网卡偏好随后叠加）。
/// 不要求 `HardwareInterface`：Hyper-V/WSL2/Docker 的 vEthernet 等虚拟网口为 false。
fn is_valid_interface(row: &MIB_IF_ROW2) -> bool {
    SUPPORTED_IF_TYPES.contains(&row.Type)
        && row.PhysicalAddressLength != 0
        // 过滤层（WFP/QoS 等）镜像底层接口计数，排除以防重复放大候选。
        && row.InterfaceAndOperStatusFlags._bitfield & FILTER_INTERFACE_FLAG == 0
}

fn wide_field_to_string(field: &[u16]) -> String {
    let len = field.iter().position(|&c| c == 0).unwrap_or(field.len());
    String::from_utf16_lossy(&field[..len])
}

/// 虚拟网卡偏好（仅作偏好，全灭时由 `fill_candidates` 救回）：
/// 优先 `HardwareInterface=false`，并以 `MIB_IF_ROW2` 的 `Alias`/`Description` 关键字启发式兜底。
fn is_virtual_preferred_out(row: &MIB_IF_ROW2) -> bool {
    row.InterfaceAndOperStatusFlags._bitfield & HARDWARE_INTERFACE_FLAG == 0
        || is_virtual_friendly_name(&wide_field_to_string(&row.Alias))
        || is_virtual_friendly_name(&wide_field_to_string(&row.Description))
}

/// 名字启发式：只作**偏好**，不单独决定生死。
/// 候选全灭时由 [`fill_candidates`] 的零候选救回忽略本偏好。
fn is_virtual_friendly_name(name: &str) -> bool {
    const VIRTUAL_KEYWORDS: [&str; 13] = [
        "virtual", "vbox", "vmware", "hyper-v", "wsl", "tap", "vpn", "loopback", "teredo", "6to4",
        "ppp", "kvm", "xen",
    ];
    let name_lower = name.to_ascii_lowercase();
    VIRTUAL_KEYWORDS.iter().any(|kw| name_lower.contains(kw))
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;
