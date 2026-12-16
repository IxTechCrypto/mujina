//! Local panel only. No network endpoint or credentials in display data.
use super::{
    LED_OVERRIDE, MUJINA_CONTROL_FILE, load_tuning, write_led_command, write_pause_command,
    write_temp_target_command,
};
use crate::pool_config::{self, PoolEntry};
#[path = "../../../../fb_hijack/src/panel_link.rs"]
mod link;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::sync::mpsc::Sender;
pub(super) static NIGHT: AtomicBool = AtomicBool::new(false);
pub(crate) fn start(tx: Sender<Vec<PoolEntry>>) {
    std::thread::spawn(move || {
        let dir = std::path::Path::new(link::DIR);
        while let Err(e) = link::initialize(dir) {
            eprintln!("Panel initialization failed: {e}");
            std::thread::sleep(Duration::from_secs(5));
        }
        let mut snapshot = Vec::new();
        while !tx.is_closed() {
            if let Err(e) = link::process(dir, |line| {
                handle(line, &tx, &mut snapshot).unwrap_or_else(|msg| msg.into())
            }) {
                eprintln!("Panel request failed: {e}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}
use super::{TuneChoice, TuneTarget, auto_tune};
use auto_tune::panel::{live_choice, tuner_request};

fn submit_tuner(key: &str, val: &str) -> Result<String, &'static str> {
    let status = auto_tune::read_status();
    if key == "power" && val == "0" && !status.enabled {
        super::write_power_target_command(None).map_err(|_| "Write failed")?;
        return Ok("Clear queued".into());
    }
    let req = tuner_request(key, val, &status)?;
    super::write_auto_tune_command(
        req.profile_change(),
        req.chip_temp_target_c,
        req.per_chip,
        req.continuous,
    )
    .map_err(|_| "Write failed")?;
    // Bound the wait below the panel transport timeout. A live match confirms
    // controller acceptance, not that measured power has already settled.
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(50));
        let now = auto_tune::read_status();
        if req.profile_change().is_none_or(|c| live_choice(&now) == c)
            && req.continuous.is_none_or(|c| now.continuous == c)
        {
            return Ok(if key == "power" && val != "0" {
                if val == "137" {
                    "Target MAX".into()
                } else {
                    format!("Target {val} W")
                }
            } else {
                "Tuner updated".into()
            });
        }
    }
    Ok("Tuner queued".into())
}
const SPLIT: &str = "/data/userconfig/panel-split.conf";
fn pool_key(pools: &[PoolEntry]) -> String {
    use bitcoin::hashes::{Hash, sha256};
    let ids = pools
        .iter()
        .map(|p| format!("{}\0{}", p.url, p.user))
        .collect::<Vec<_>>()
        .join("\n");
    sha256::Hash::hash(ids.as_bytes()).to_string()
}
fn set_pool(pools: &mut [PoolEntry], id: usize) -> Result<(), &'static str> {
    let key = pool_key(pools);
    if id == 0 {
        let backup = std::fs::read_to_string(SPLIT).map_err(|_| "No saved split")?;
        let mut fields = backup.split_whitespace();
        if fields.next() != Some(key.as_str()) {
            return Err("Pools changed");
        }
        for p in pools.iter_mut() {
            p.weight = fields
                .next()
                .and_then(|v| v.parse().ok())
                .ok_or("Bad split")?;
        }
    } else {
        // Only remember weights and a fingerprint of the ordered pool identities.
        if pools.iter().filter(|p| p.weight > 0).count() > 1
            || !std::fs::read_to_string(SPLIT)
                .is_ok_and(|s| s.split_whitespace().next() == Some(key.as_str()))
        {
            let weights = pools
                .iter()
                .map(|p| p.weight.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            super::atomic_write_file(std::path::Path::new(SPLIT), &format!("{key} {weights}\n"))
                .map_err(|_| "Split save failed")?;
        }
        for (i, p) in pools.iter_mut().enumerate() {
            p.weight = if i + 1 == id { 100 } else { 0 };
        }
    }
    pool_config::validate(pools).map_err(|_| "Check pools")?;
    pool_config::save_pools(pools).map_err(|_| "Pool save failed")
}
fn handle(
    line: &str,
    tx: &Sender<Vec<PoolEntry>>,
    snapshot: &mut Vec<PoolEntry>,
) -> Result<String, &'static str> {
    let (key, val) = line.split_once(' ').unwrap_or((line, ""));
    if key == "fan" {
        let command = match val {
            "" => {
                return Ok(
                    match *super::MANUAL_FAN_DUTY
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                    {
                        None => "Auto".into(),
                        Some(100) => "Full speed".into(),
                        Some(duty) => format!("{duty}%"),
                    },
                );
            }
            "auto" => "fan:auto,",
            "full" => "fan:manual,100",
            _ => return Err("Invalid fan mode"),
        };
        if std::fs::metadata(super::HARNESS_CONTROL_FILE).is_ok_and(|m| m.len() > 0) {
            return Err("Fan busy");
        }
        super::write_fan_control_command(command).map_err(|_| "Fan write failed")?;
        return Ok("Fan requested".into());
    }
    if key == "night" {
        let on = match val {
            "on" => true,
            "off" => false,
            _ => return Err("Invalid"),
        };
        NIGHT.store(on, Ordering::Relaxed);
        return Ok(if on { "Night on" } else { "Night off" }.into());
    }
    if key == "pools" {
        *snapshot = pool_config::load_pools();
        pool_config::validate(snapshot).map_err(|_| "Check pools")?;
        let mut out = String::from("Saved split");
        for (i, p) in snapshot.iter().enumerate() {
            let host = p
                .url
                .split("://")
                .last()
                .unwrap_or("")
                .split('/')
                .next()
                .unwrap_or("")
                .rsplit('@')
                .next()
                .unwrap_or("");
            let short: String = host
                .chars()
                .filter(|c| c.is_ascii_graphic())
                .take(18)
                .collect();
            out.push_str(&format!("\n{} {}", i + 1, short));
        }
        return Ok(out);
    }
    if key == "pool" {
        let mut pools = pool_config::load_pools();
        if pools.is_empty() || &pools != snapshot {
            return Err("Reopen pools");
        }
        let id = val.parse::<usize>().map_err(|_| "Invalid")?;
        if id > pools.len() {
            return Err("Invalid");
        }
        let permit = tx.try_reserve().map_err(|_| "Pool busy")?;
        set_pool(&mut pools, id)?;
        permit.send(pools);
        return Ok("Switch queued".into());
    }
    if key == "current" {
        let cfg = load_tuning();
        let status = auto_tune::read_status();
        let choice = live_choice(&status);
        let power = match choice {
            Some(TuneChoice::Target(TuneTarget::Power(w))) => f64::from(w),
            None => cfg.power_target_w.unwrap_or_default(),
            _ => 0.,
        };
        let led = LED_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
        return Ok(format!(
            "{} {} {} {} {} {} {} {}",
            power,
            cfg.temp_target_c.unwrap_or_default(),
            cfg.autotune_hashrate_target_ths.unwrap_or_default(),
            led.effect.as_str(),
            led.brightness,
            NIGHT.load(Ordering::Relaxed),
            auto_tune::choice_text(choice),
            status.continuous
        ));
    }
    let num = val.parse::<u8>().ok();
    if key == "effect" || key == "brightness" {
        let (effect, b) = if key == "effect" {
            (Some(val.to_owned()), None)
        } else {
            (None, Some(num.ok_or("Invalid")?))
        };
        write_led_command(effect, None, b, None).map_err(|_| "LED error")?;
        return Ok("LED updated".into());
    }
    if std::fs::metadata(MUJINA_CONTROL_FILE).is_ok_and(|m| m.len() > 0) {
        return Err("Miner busy");
    }
    if matches!(key, "power" | "tuner") {
        return submit_tuner(key, val);
    }
    let target = num.filter(|v| *v != 0).map(f64::from);
    match (key, num) {
        ("temp", Some(v)) if v == 0 || ((30..=95).contains(&v) && v % 5 == 0) => {
            write_temp_target_command(target)
        }
        ("system", Some(n @ 0..=1)) => write_pause_command(n == 0),
        _ => return Err("Invalid"),
    }
    .map_err(|_| "Write failed")?;
    Ok("Request queued".into())
}
