//! `GET /api/v0/system`: the capability document the unified dashboard reads
//! (see docs/unified-dashboard-spec.md). The builder is pure so it tests on
//! the host without the `nano3s` feature.

use crate::board::nano3s_auto_tune::{
    DOMAIN_SPACING_MHZ, MAX_DOMAIN_MHZ, NANO3S_ENVELOPE, POWER_TARGET_DEFAULT_MAX_W,
    POWER_TARGET_MIN_W, VOLT_STEP_MV,
};
use serde_json::{Value, json};

/// Per-board capabilities.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BoardCaps {
    pub chip_grid: &'static str,
    pub temps: Vec<&'static str>,
    pub fan: &'static str,
    pub fan_curve: bool,
    pub fan_target_temp: bool,
    pub fan_vreg: bool,
    pub tuner: Option<String>,
    pub manual_tuning: Option<String>,
}

impl BoardCaps {
    /// Avalon Nano 3S: per-chip grid, asic + outlet NTC, harness-driven fan
    /// with a curve, AutoTune and manual tuning.
    pub(crate) fn nano3s(name: &str) -> Self {
        Self {
            chip_grid: "per_chip",
            temps: vec!["asic", "outlet"],
            fan: "harness",
            fan_curve: false,
            fan_target_temp: false,
            fan_vreg: false,
            tuner: Some(format!("/api/v0/boards/{name}/tuner")),
            manual_tuning: Some(format!("/api/v0/boards/{name}/tuning")),
        }
    }

    /// Generic board with no extra controls wired in this build.
    pub(crate) fn generic() -> Self {
        Self { chip_grid: "none", temps: vec!["asic"], fan: "none", fan_curve: false, fan_target_temp: false, fan_vreg: false, tuner: None, manual_tuning: None }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SystemBoard {
    pub name: String,
    pub model: Option<String>,
    pub chips: u32,
    pub caps: BoardCaps,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SystemNetwork {
    pub interface: String,
    pub kind: &'static str,
    pub ip: String,
    pub link_mbps: Option<u32>,
    pub rssi_dbm: Option<i32>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SystemInfo {
    pub mode: &'static str,
    pub platform: String,
    pub version: &'static str,
    pub build: Option<String>,
    pub update: &'static str,
    pub device_model: Option<String>,
    pub can_reboot: bool,
    pub can_restart_miner: bool,
    pub pool_apply: &'static str,
    pub shared_rail: bool,
    pub ceiling_w: Option<f64>,
    pub psu_contract_w: Option<f64>,
    /// Live maximum user power target (`safety_trip_w - POWER_TARGET_DEADBAND_W`),
    /// or `None` to fall back to `POWER_TARGET_DEFAULT_MAX_W` (132 W).
    pub power_target_max_w: Option<f64>,
    pub network: Option<SystemNetwork>,
    pub boards: Vec<SystemBoard>,
}

/// Chips on an Avalon Nano 3S; reported until the detail snapshot is ready.
pub(crate) const NANO3S_CHIPS: u32 = 12;

/// Git short sha baked in by build.rs, if the build had git.
pub(crate) fn build_sha() -> Option<String> {
    option_env!("MUJINA_GIT_SHA").filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Continuous power ceiling shown to the user: only known when a PD contract
/// was detected (`None` otherwise). `auto_tune_ceiling` is the AutoTune's
/// formula applied to the detected values.
pub(crate) fn ceiling_if_known(psu_contract_w: Option<f64>, auto_tune_ceiling: f32) -> Option<f64> {
    psu_contract_w.filter(|w| w.is_finite()).map(|_| auto_tune_ceiling as f64)
}

/// Parses `ifconfig <iface>`'s `inet addr:X.X.X.X` line.
#[cfg(any(test, feature = "nano3s"))]
pub(crate) fn parse_ifconfig_ipv4(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("inet addr:") {
            let ip = rest.split_whitespace().next()?;
            if !ip.is_empty() && ip != "0.0.0.0" {
                return Some(ip.to_string());
            }
        }
    }
    None
}

/// Parses `/proc/net/wireless` RSSI in dBm for `iface`.
#[cfg(any(test, feature = "nano3s"))]
pub(crate) fn parse_wireless_rssi_dbm(text: &str, iface: &str) -> Option<i32> {
    let prefix = format!("{iface}:");
    for line in text.lines() {
        if let Some(idx) = line.find(&prefix) {
            let rest = &line[idx + prefix.len()..];
            let mut cols = rest.split_whitespace();
            let _status = cols.next()?;
            let _link = cols.next()?;
            let level = cols.next()?;
            if let Ok(v) = level.parse::<f32>() {
                return Some(v.round() as i32);
            }
        }
    }
    None
}

/// Parses `/sys/class/net/<iface>/speed` (returns `None` for `-1` or non-positive values).
#[cfg(any(test, feature = "nano3s"))]
pub(crate) fn parse_sysfs_speed_mbps(text: &str) -> Option<u32> {
    let v = text.trim().parse::<i32>().ok()?;
    if v > 0 { Some(v as u32) } else { None }
}

/// Parses `/sys/class/net/<iface>/carrier` (returns `true` iff `"1"`).
#[cfg(any(test, feature = "nano3s"))]
pub(crate) fn parse_sysfs_carrier(text: &str) -> bool {
    text.trim() == "1"
}

/// Detects the active network interface (`eth0` first when carrier == 1, then `wlan0`) on Linux.
#[cfg(feature = "nano3s")]
pub(crate) fn detect_active_network() -> Option<SystemNetwork> {
    let eth0_carrier = std::fs::read_to_string("/sys/class/net/eth0/carrier")
        .ok()
        .map(|s| parse_sysfs_carrier(&s))
        .unwrap_or(false);
    if eth0_carrier {
        if let Ok(out) = std::process::Command::new("ifconfig").arg("eth0").output() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(ip) = parse_ifconfig_ipv4(&text) {
                let link_mbps = std::fs::read_to_string("/sys/class/net/eth0/speed")
                    .ok()
                    .and_then(|s| parse_sysfs_speed_mbps(&s));
                return Some(SystemNetwork {
                    interface: "eth0".into(),
                    kind: "ethernet",
                    ip,
                    link_mbps,
                    rssi_dbm: None,
                });
            }
        }
    }
    if let Ok(out) = std::process::Command::new("ifconfig").arg("wlan0").output() {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(ip) = parse_ifconfig_ipv4(&text) {
            let rssi_dbm = std::fs::read_to_string("/proc/net/wireless")
                .ok()
                .and_then(|s| parse_wireless_rssi_dbm(&s, "wlan0"));
            return Some(SystemNetwork {
                interface: "wlan0".into(),
                kind: "wifi",
                ip,
                link_mbps: None,
                rssi_dbm,
            });
        }
    }
    None
}

pub(crate) fn build_system(i: &SystemInfo) -> Value {
    json!({
        "api": 1,
        "mode": i.mode,
        "platform": i.platform,
        "firmware": {
            "name": "mujina-minerd",
            "distribution": "ixOS",
            "version": if i.version.starts_with('v') { i.version.to_string() } else { format!("v{}", i.version) },
            "build": i.build,
            "update": i.update,
        },
        "device": {
            "model": i.device_model,
            "can_reboot": i.can_reboot,
            "can_restart_miner": i.can_restart_miner,
        },
        "pool": {
            "endpoint": "/api/v0/pool",
            "pools": "/api/v0/pools",
            "apply": i.pool_apply,
        },
        "power": {
            "shared_rail": i.shared_rail,
            "ceiling_w": i.ceiling_w,
            "psu_contract_w": i.psu_contract_w,
        },
        "network": i.network.as_ref().map(|n| json!({
            "interface": n.interface,
            "type": n.kind,
            "ip": n.ip,
            "link_mbps": n.link_mbps,
            "rssi_dbm": n.rssi_dbm,
        })),
        "boards": i.boards.iter().map(|b| json!({
            "name": b.name,
            "model": b.model,
            "chips": b.chips,
            "caps": {
                "chip_grid": b.caps.chip_grid,
                "temps": b.caps.temps,
                "fan": b.caps.fan,
                "fan_curve": b.caps.fan_curve,
                "fan_target_temp": b.caps.fan_target_temp,
                "fan_vreg": b.caps.fan_vreg,
                "tuner": b.caps.tuner,
                "manual_tuning": b.caps.manual_tuning,
            },
            "limits": if b.name.starts_with("nano3s") || b.caps.chip_grid == "per_chip" {
                let base_max = MAX_DOMAIN_MHZ - (DOMAIN_SPACING_MHZ * 3);
                let pt_max = i.power_target_max_w.unwrap_or(POWER_TARGET_DEFAULT_MAX_W);
                json!({
                    "freq_mhz": [100, base_max],
                    "domain_max_mhz": MAX_DOMAIN_MHZ,
                    "core_mv": [NANO3S_ENVELOPE.min_voltage_mv, NANO3S_ENVELOPE.max_voltage_mv],
                    "voltage_step_mv": VOLT_STEP_MV,
                    "forbidden_mv": NANO3S_ENVELOPE.forbidden_voltages_mv,
                    "power_target_w": [POWER_TARGET_MIN_W, pt_max],
                })
            } else {
                Value::Null
            },
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nano() -> SystemInfo {
        SystemInfo {
            mode: "embedded",
            platform: "nano3s-k230".into(),
            version: "5.0.3",
            build: Some("abc1234".into()),
            update: "bundle",
            device_model: Some("Avalon Nano 3S".into()),
            can_reboot: true,
            can_restart_miner: false,
            pool_apply: "live",
            shared_rail: true,
            ceiling_w: Some(112.0),
            psu_contract_w: Some(140.0),
            power_target_max_w: None,
            network: None,
            boards: vec![SystemBoard {
                name: "nano3s-0".into(),
                model: Some("Avalon Nano 3S".into()),
                chips: 12,
                caps: BoardCaps::nano3s("nano3s-0"),
            }],
        }
    }

    #[test]
    fn embedded_document_matches_the_spec() {
        let v = build_system(&nano());
        println!("{}", serde_json::to_string(&v).unwrap());
        assert_eq!(v["api"], 1);
        assert_eq!(v["mode"], "embedded");
        assert_eq!(v["platform"], "nano3s-k230");
        assert_eq!(v["firmware"]["update"], "bundle");
        assert_eq!(v["firmware"]["version"], "v5.0.3");
        assert_eq!(v["firmware"]["build"], "abc1234");
        assert_eq!(v["device"]["model"], "Avalon Nano 3S");
        assert_eq!(v["device"]["can_reboot"], true);
        assert_eq!(v["device"]["can_restart_miner"], false);
        assert_eq!(v["pool"], json!({ "endpoint": "/api/v0/pool", "pools": "/api/v0/pools", "apply": "live" }));
        assert_eq!(v["power"], json!({ "shared_rail": true, "ceiling_w": 112.0, "psu_contract_w": 140.0 }));
        let b = &v["boards"][0];
        assert_eq!(b["name"], "nano3s-0");
        assert_eq!(b["caps"]["chip_grid"], "per_chip");
        assert_eq!(b["caps"]["temps"], json!(["asic", "outlet"]));
        assert_eq!(b["caps"]["fan"], "harness");
        assert_eq!(b["caps"]["fan_curve"], false);
        assert_eq!(b["caps"]["fan_target_temp"], false);
        assert_eq!(b["caps"]["fan_vreg"], false);
        assert_eq!(b["caps"]["tuner"], "/api/v0/boards/nano3s-0/tuner");
        assert_eq!(b["caps"]["manual_tuning"], "/api/v0/boards/nano3s-0/tuning");
        assert_eq!(b["limits"]["freq_mhz"], json!([100, 520]));
        assert_eq!(b["limits"]["domain_max_mhz"], 580);
        assert_eq!(b["limits"]["core_mv"], json!([3392, 3912]));
        assert_eq!(b["limits"]["voltage_step_mv"], 26);
        assert_eq!(b["limits"]["forbidden_mv"], json!([3600]));
        assert_eq!(b["limits"]["power_target_w"], json!([20.0, 132.0]));
    }

    #[test]
    fn unknown_values_serialize_as_null() {
        let mut i = nano();
        i.build = None;
        i.ceiling_w = None;
        i.psu_contract_w = None;
        i.boards[0].caps = BoardCaps::generic();
        let v = build_system(&i);
        assert!(v["firmware"]["build"].is_null());
        assert!(v["power"]["ceiling_w"].is_null());
        assert!(v["power"]["psu_contract_w"].is_null());
        assert!(v["boards"][0]["caps"]["tuner"].is_null());
        assert_eq!(v["boards"][0]["caps"]["chip_grid"], "none");
    }

    #[test]
    fn ceiling_needs_a_detected_contract() {
        assert_eq!(ceiling_if_known(Some(140.0), 112.0), Some(112.0));
        assert_eq!(ceiling_if_known(None, 134.0), None);
        assert_eq!(ceiling_if_known(Some(f64::INFINITY), 134.0), None);
    }

    #[test]
    fn network_serializes_ethernet_wifi_and_null() {
        let mut i = nano();
        assert!(build_system(&i)["network"].is_null());

        i.network = Some(SystemNetwork {
            interface: "eth0".into(),
            kind: "ethernet",
            ip: "192.168.4.85".into(),
            link_mbps: Some(100),
            rssi_dbm: None,
        });
        let v = build_system(&i);
        assert_eq!(v["network"]["interface"], "eth0");
        assert_eq!(v["network"]["type"], "ethernet");
        assert_eq!(v["network"]["ip"], "192.168.4.85");
        assert_eq!(v["network"]["link_mbps"], 100);
        assert!(v["network"]["rssi_dbm"].is_null());

        i.network = Some(SystemNetwork {
            interface: "wlan0".into(),
            kind: "wifi",
            ip: "192.168.4.84".into(),
            link_mbps: None,
            rssi_dbm: Some(-52),
        });
        let v = build_system(&i);
        assert_eq!(v["network"]["interface"], "wlan0");
        assert_eq!(v["network"]["type"], "wifi");
        assert_eq!(v["network"]["ip"], "192.168.4.84");
        assert!(v["network"]["link_mbps"].is_null());
        assert_eq!(v["network"]["rssi_dbm"], -52);
    }

    #[test]
    fn network_parsers_handle_busybox_and_proc_formats() {
        let ifc = "eth0      Link encap:Ethernet\n          inet addr:192.168.4.85  Bcast:192.168.4.255  Mask:255.255.255.0\n";
        assert_eq!(parse_ifconfig_ipv4(ifc).as_deref(), Some("192.168.4.85"));
        assert_eq!(parse_ifconfig_ipv4("inet addr:0.0.0.0\n"), None);

        let wireless = "\
Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE
 face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22
 wlan0: 0000   68.  -52.  -256        0      0      0      0      0        0\n";
        assert_eq!(parse_wireless_rssi_dbm(wireless, "wlan0"), Some(-52));
        assert_eq!(parse_wireless_rssi_dbm(wireless, "eth0"), None);

        assert_eq!(parse_sysfs_speed_mbps("100\n"), Some(100));
        assert_eq!(parse_sysfs_speed_mbps("-1\n"), None);
        assert_eq!(parse_sysfs_speed_mbps("0\n"), None);

        assert!(parse_sysfs_carrier("1\n"));
        assert!(!parse_sysfs_carrier("0\n"));
        assert!(!parse_sysfs_carrier(""));
    }
}
