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
        InterfaceAndOperStatusFlags: windows::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2_0 {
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

fn queried_row(luid: u64, if_type: u32, is_up: bool, virtual_preferred_out: bool) -> QueriedRow {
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
