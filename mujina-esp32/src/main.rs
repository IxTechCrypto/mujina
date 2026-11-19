//! NerdQX standalone embedded firmware entrypoint (ESP32-S3 / LilyGO T-Display-S3).

use std::thread;
use std::time::{Duration, Instant};

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::gpio::{PinDriver, Pull};
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::log::EspLogger;
use esp_idf_svc::nvs::EspDefaultNvsPartition;

use mujina_esp32::bm1370::Bm1370Chain;
use mujina_esp32::hud_render::{draw_ap_qr_screen, draw_boot_splash, draw_main_hud, QrMode};
use mujina_esp32::hw_pins::{LCD_HEIGHT, LCD_WIDTH};
use mujina_esp32::i2c_bus::NerdqxI2c;
use mujina_esp32::lcd_driver::{rgb565, St7789Panel};
use mujina_esp32::lcd_hud::{Screen, UiTheme};
use mujina_esp32::net_web::{
    compute_merkle_root, connect_wifi, hash_to_wire_words, header_difficulty, load_config_nvs,
    new_shared_telemetry, save_config_nvs, start_captive_dns_server, start_http_server,
    stratum_prevhash_to_internal, DeviceConfig, StratumClient, StratumEvent, StratumJob,
    FALLBACK_AP_SSID,
};
use mujina_esp32::qr_code::QrMatrix;

const APP_STACK_BYTES: usize = 64 * 1024;
const BOOT_SPLASH_FRAMES: u32 = 30;
const BOOT_SPLASH_FRAME_MS: u64 = 40;
const LOOP_TICK_MS: u64 = 50;
const SENSOR_POLL_TICKS: u32 = 5; // 250 ms (~4 Hz)
const DEFAULT_VCORE_MV: u16 = 1150;
const DEFAULT_FAN_DUTY_PCT: u8 = 65;
const DEFAULT_ASIC_FREQ_MHZ: u16 = 495;
const STRATUM_CONNECT_TIMEOUT_MS: u64 = 3000;
const STRATUM_POLL_TIMEOUT_MS: u64 = 20;
const STRATUM_RECONNECT_INTERVAL_S: u64 = 10;
const WORK_ROTATE_INTERVAL_S: u64 = 20;
const ASIC_TICKET_DIFF: f32 = 256.0;
const STRATUM_USER_AGENT: &str = "mujina-esp32/0.1";

#[derive(Clone)]
struct ActiveAsicJob {
    job: StratumJob,
    en2_hex: String,
    prev_internal: [u8; 32],
    merkle_internal: [u8; 32],
    version: u32,
    nbits: u32,
    ntime: u32,
}

fn cycle_theme(theme: UiTheme) -> UiTheme {
    match theme {
        UiTheme::Cyberpunk => UiTheme::Minimal,
        UiTheme::Minimal => UiTheme::Parasite,
        UiTheme::Parasite => UiTheme::Cyberpunk,
    }
}

fn parse_hex_u32(s: &str) -> u32 {
    u32::from_str_radix(s.trim(), 16).unwrap_or(0)
}

fn format_en2_hex(counter: u64, en2_bytes: usize) -> String {
    let width = en2_bytes.clamp(1, 16) * 2;
    let mut full = format!("{counter:0width$x}");
    if full.len() > width {
        let start = full.len() - width;
        full = full[start..].to_owned();
    }
    full
}

fn connect_stratum_client(cfg: &DeviceConfig) -> Option<(StratumClient, u64)> {
    if cfg.pool_host.is_empty() || cfg.pool_user.is_empty() {
        return None;
    }
    let pool_addr = format!("{}:{}", cfg.pool_host, cfg.pool_port);
    match StratumClient::connect(&pool_addr, Duration::from_millis(STRATUM_CONNECT_TIMEOUT_MS)) {
        Ok(mut client) => {
            log::info!("Stratum connected to {pool_addr}");
            let _ = client.set_read_timeout(Duration::from_millis(STRATUM_POLL_TIMEOUT_MS));
            if let Err(e) = client.configure_version_rolling() {
                log::warn!("Stratum configure failed: {e:?}");
            }
            if let Err(e) = client.subscribe(STRATUM_USER_AGENT) {
                log::warn!("Stratum subscribe failed: {e:?}");
            }
            let auth_id = match client.authorize(&cfg.pool_user, &cfg.pool_pass) {
                Ok(id) => {
                    log::info!("Stratum authorize sent for {}", cfg.pool_user);
                    id
                }
                Err(e) => {
                    log::warn!("Stratum authorize failed: {e:?}");
                    0
                }
            };
            Some((client, auth_id))
        }
        Err(e) => {
            log::warn!("Stratum connect to {pool_addr} failed ({e:?}); retrying later");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_work(
    job: &StratumJob,
    client: &StratumClient,
    en2_counter: &mut u64,
    slots: &mut [Option<ActiveAsicJob>; 16],
    next_slot: &mut u8,
    latest_slot: &mut usize,
    asic: Option<&mut Bm1370Chain<'_>>,
) {
    *en2_counter = en2_counter.wrapping_add(1);
    let en2_hex = format_en2_hex(*en2_counter, client.extranonce2_size);
    let prev_internal = stratum_prevhash_to_internal(&job.prevhash);
    let merkle_internal = compute_merkle_root(
        &job.coinb1,
        &client.extranonce1,
        &en2_hex,
        &job.coinb2,
        &job.merkle_branch,
    );
    let version = parse_hex_u32(&job.version);
    let nbits = parse_hex_u32(&job.nbits);
    let ntime = parse_hex_u32(&job.ntime);

    let slot = (*next_slot & 0x0F) as usize;
    *next_slot = next_slot.wrapping_add(1) & 0x0F;
    *latest_slot = slot;

    slots[slot] = Some(ActiveAsicJob {
        job: job.clone(),
        en2_hex,
        prev_internal,
        merkle_internal,
        version,
        nbits,
        ntime,
    });

    if let Some(chain) = asic {
        let prev_wire = hash_to_wire_words(&prev_internal);
        let merkle_wire = hash_to_wire_words(&merkle_internal);
        let asic_job_byte = ((slot as u8) & 0x0F) << 3;
        if let Err(e) = chain.send_work(
            asic_job_byte,
            version,
            &prev_wire,
            &merkle_wire,
            ntime,
            nbits,
        ) {
            log::warn!("BM1370 send_work failed: {e:?}");
        }
    }
}

fn main() {
    esp_idf_svc::sys::link_patches();
    EspLogger::initialize_default();

    // Run on a 64 KiB thread stack so Wi-Fi/net80211/NVS never overflows ESP-IDF's 3.5 KiB main_task.
    thread::Builder::new()
        .name(String::from("mujina_app"))
        .stack_size(APP_STACK_BYTES)
        .spawn(app_main)
        .expect("failed to spawn mujina_app thread")
        .join()
        .expect("mujina_app thread panicked");
}

fn app_main() {
    log::info!("mujina-esp32 starting on NerdQX (ESP32-S3)");

    let peripherals = Peripherals::take().expect("failed to take ESP32-S3 peripherals");
    let sysloop = EspSystemEventLoop::take().expect("failed to take EspSystemEventLoop");
    let nvs = EspDefaultNvsPartition::take().expect("failed to take EspDefaultNvsPartition");

    let mut cfg = load_config_nvs(&nvs);
    let initial_theme = UiTheme::parse(&cfg.ui_theme);

    // 1. Initialize ST7789 320x170 i80 display and play 30-frame Nano 3S-styled boot splash.
    let mut panel = match St7789Panel::init() {
        Ok(p) => {
            log::info!("ST7789 320x170 i80 panel initialized");
            Some(p)
        }
        Err(e) => {
            log::warn!("ST7789 panel init failed ({e:?}); continuing headless");
            None
        }
    };

    let mut fb = vec![rgb565(5, 6, 12); (LCD_WIDTH as usize) * (LCD_HEIGHT as usize)];
    for frame in 0..BOOT_SPLASH_FRAMES {
        draw_boot_splash(&mut fb, frame, BOOT_SPLASH_FRAMES, initial_theme);
        if let Some(p) = panel.as_mut() {
            let _ = p.draw_full(&fb);
        }
        thread::sleep(Duration::from_millis(BOOT_SPLASH_FRAME_MS));
    }

    // 2. Front buttons: BTN1 (GPIO14) and BTN2 (GPIO0), active-low with pull-up.
    let mut btn1 = PinDriver::input(peripherals.pins.gpio14).ok();
    if let Some(b) = btn1.as_mut() {
        let _ = b.set_pull(Pull::Up);
    }
    let mut btn2 = PinDriver::input(peripherals.pins.gpio0).ok();
    if let Some(b) = btn2.as_mut() {
        let _ = b.set_pull(Pull::Up);
    }
    let mut prev_btn1_low = false;
    let mut prev_btn2_low = false;

    // 3. Initialize NerdQX I2C0 bus, fans, power rails, and TPS53647 Vcore.
    let mut i2c = match NerdqxI2c::new(
        peripherals.i2c0,
        peripherals.pins.gpio44,
        peripherals.pins.gpio43,
        peripherals.pins.gpio2,
        peripherals.pins.gpio3,
        peripherals.pins.gpio10,
        peripherals.pins.gpio13,
        peripherals.pins.gpio11,
    ) {
        Ok(mut bus) => {
            log::info!("NerdQX I2C0 bus initialized");
            if let Err(e) = bus.set_fan_duty(DEFAULT_FAN_DUTY_PCT) {
                log::warn!("EMC2302 set_fan_duty({DEFAULT_FAN_DUTY_PCT}%) failed: {e:?}");
            }
            if let Err(e) = bus.set_ldo_en(true) {
                log::warn!("LDO_EN enable failed: {e:?}");
            }
            if let Err(e) = bus.set_pwr_en(true) {
                log::warn!("PWR_EN enable failed: {e:?}");
            }
            if let Err(e) = bus.set_vcore_mv(DEFAULT_VCORE_MV) {
                log::warn!("TPS53647 set_vcore_mv({DEFAULT_VCORE_MV} mV) failed: {e:?}");
            }
            Some(bus)
        }
        Err(e) => {
            log::warn!("NerdQX I2C0 init failed ({e:?}); continuing without I2C telemetry");
            None
        }
    };

    // 4. Initialize 4-chip BM1370 ASIC chain on UART1 + ASIC_RST (GPIO1).
    let mut asic = match Bm1370Chain::new(
        peripherals.uart1,
        peripherals.pins.gpio17.into(),
        peripherals.pins.gpio18.into(),
        peripherals.pins.gpio1.into(),
    ) {
        Ok(mut chain) => {
            if let Err(e) = chain.reset_and_init(DEFAULT_ASIC_FREQ_MHZ) {
                log::warn!("BM1370 chain reset_and_init failed: {e:?}");
            } else {
                log::info!("BM1370 4-chip chain initialized at {DEFAULT_ASIC_FREQ_MHZ} MHz");
            }
            Some(chain)
        }
        Err(e) => {
            log::warn!("BM1370 UART1 init failed ({e:?}); continuing without ASIC chain");
            None
        }
    };

    // 5. Connect Wi-Fi (STA or SoftAP fallback), and start HTTP API.
    let telemetry = new_shared_telemetry();

    let (_wifi, ip_addr, wifi_ok, is_ap_mode, active_ssid) = match connect_wifi(
        peripherals.modem,
        sysloop,
        nvs.clone(),
        cfg.wifi_ssid.as_str(),
        cfg.wifi_pass.as_str(),
    ) {
        Ok((wifi, ip, ap_mode, ssid)) => {
            log::info!("Network ready at {ip} (ssid={ssid}, ap_mode={ap_mode})");
            (Some(wifi), ip, true, ap_mode, ssid)
        }
        Err(e) => {
            log::warn!("Wi-Fi init failed ({e:?}); continuing offline");
            (
                None,
                String::from("192.168.71.1"),
                false,
                true,
                String::from(FALLBACK_AP_SSID),
            )
        }
    };

    let want_initial_pool =
        wifi_ok && !is_ap_mode && !cfg.pool_host.is_empty() && !cfg.pool_user.is_empty();
    if let Ok(mut guard) = telemetry.lock() {
        guard.ip_addr = ip_addr.clone();
        guard.wifi_ssid = active_ssid.clone();
        guard.is_ap_mode = is_ap_mode;
        guard.ui_theme = initial_theme;
        guard.pool_url = format!("stratum+tcp://{}:{}", cfg.pool_host, cfg.pool_port);
        guard.pool_user = cfg.pool_user.clone();
        guard.pool_dirty = want_initial_pool;
    }

    let _http_server = match start_http_server(telemetry.clone(), nvs.clone()) {
        Ok(srv) => {
            log::info!("Embedded HTTP server started on http://{ip_addr}/");
            Some(srv)
        }
        Err(e) => {
            log::warn!("HTTP server failed to start: {e:?}");
            None
        }
    };

    if wifi_ok && is_ap_mode {
        start_captive_dns_server();
    }

    // 6. Precompute QR matrices for fast front-screen rendering.
    let wifi_qr_payload = format!("WIFI:T:nopass;S:{active_ssid};;");
    let url_qr_payload = format!("http://{ip_addr}");
    let qr_wifi = QrMatrix::encode(wifi_qr_payload.as_bytes());
    let qr_url = QrMatrix::encode(url_qr_payload.as_bytes());

    let mut active_screen = if is_ap_mode {
        Screen::SystemQr
    } else {
        Screen::MainHud
    };
    let mut qr_mode = if is_ap_mode {
        QrMode::WifiJoin
    } else {
        QrMode::DashboardUrl
    };

    // 7. Runtime state for Stratum + BM1370 hashing + telemetry.
    let mut stratum: Option<StratumClient> = None;
    let mut auth_req_id: u64 = 0;
    let mut stratum_subscribed = false;
    let mut latest_notify: Option<StratumJob> = None;
    let mut last_stratum_attempt = Instant::now() - Duration::from_secs(STRATUM_RECONNECT_INTERVAL_S);
    let mut last_work_dispatch = Instant::now();

    let mut job_slots: [Option<ActiveAsicJob>; 16] = Default::default();
    let mut next_slot: u8 = 0;
    let mut latest_slot: usize = 0;
    let mut extranonce2_counter: u64 = 0;

    let start_time = Instant::now();
    let mut tick: u32 = 0;
    let mut frame: u32 = 0;
    let mut shares_accepted: u64 = 0;
    let mut best_diff: f64 = 0.0;
    let mut current_diff: f64 = 512.0;

    let mut chip_shares: [u32; 4] = [0; 4];
    let mut window_chip_hits: [u32; 4] = [0; 4];
    let mut chip_hashrates_ghs: [f32; 4] = [0.0; 4];
    let mut window_start = Instant::now();
    let mut last_series_push = Instant::now();

    let mut vr_temp_opt: Option<f32> = None;
    let mut vin_v: f32 = 0.0;
    let mut iin_a: f32 = 0.0;
    let mut pin_w: f32 = 0.0;
    let mut vcore_mv: u16 = DEFAULT_VCORE_MV;
    let mut chip_temps: [Option<f32>; 4] = [None; 4];
    let mut fan_rpms: [Option<u16>; 2] = [None; 2];

    loop {
        // Handle front buttons with rising-edge press detection (active-low).
        let b1_low = btn1.as_ref().is_some_and(|b| b.is_low());
        let b2_low = btn2.as_ref().is_some_and(|b| b.is_low());

        if b1_low && !prev_btn1_low {
            active_screen = match active_screen {
                Screen::MainHud => Screen::SystemQr,
                _ => Screen::MainHud,
            };
        }

        if b2_low && !prev_btn2_low {
            if active_screen == Screen::SystemQr {
                if qr_mode == QrMode::DashboardUrl {
                    qr_mode = QrMode::WifiJoin;
                    let next_t = if let Ok(mut guard) = telemetry.lock() {
                        guard.ui_theme = cycle_theme(guard.ui_theme);
                        Some(guard.ui_theme)
                    } else {
                        None
                    };
                    if let Some(t) = next_t {
                        let mut updated = load_config_nvs(&nvs);
                        updated.ui_theme = String::from(t.as_str());
                        let _ = save_config_nvs(&nvs, &updated);
                    }
                } else {
                    qr_mode = QrMode::DashboardUrl;
                }
            } else {
                let next_t = if let Ok(mut guard) = telemetry.lock() {
                    guard.ui_theme = cycle_theme(guard.ui_theme);
                    Some(guard.ui_theme)
                } else {
                    None
                };
                if let Some(t) = next_t {
                    let mut updated = load_config_nvs(&nvs);
                    updated.ui_theme = String::from(t.as_str());
                    let _ = save_config_nvs(&nvs, &updated);
                }
            }
        }
        let btn_edge = (b1_low && !prev_btn1_low) || (b2_low && !prev_btn2_low);
        prev_btn1_low = b1_low;
        prev_btn2_low = b2_low;

        // Live Stratum connect / reload when requested via dashboard PATCH /api/v0/pool or reconnect backoff.
        let pool_dirty = telemetry
            .lock()
            .map(|mut g| {
                let dirty = g.pool_dirty;
                g.pool_dirty = false;
                dirty
            })
            .unwrap_or(false);

        if pool_dirty {
            cfg = load_config_nvs(&nvs);
            stratum = None;
            stratum_subscribed = false;
            latest_notify = None;
            job_slots = Default::default();
            last_stratum_attempt = Instant::now() - Duration::from_secs(STRATUM_RECONNECT_INTERVAL_S);
        }

        if stratum.is_none()
            && wifi_ok
            && !is_ap_mode
            && !cfg.pool_host.is_empty()
            && !cfg.pool_user.is_empty()
            && last_stratum_attempt.elapsed() >= Duration::from_secs(STRATUM_RECONNECT_INTERVAL_S)
        {
            last_stratum_attempt = Instant::now();
            if let Some((client, aid)) = connect_stratum_client(&cfg) {
                stratum = Some(client);
                auth_req_id = aid;
                stratum_subscribed = false;
                latest_notify = None;
            }
        }

        // Poll I2C telemetry at ~4 Hz.
        if tick % SENSOR_POLL_TICKS == 0 {
            if let Some(bus) = i2c.as_mut() {
                if let Ok(tps) = bus.read_tps53647() {
                    vin_v = tps.vin_v;
                    iin_a = if tps.iout_a > 0.0 { tps.iout_a } else { tps.iin_a };
                    pin_w = tps.pin_w;
                    if tps.vout_v.is_finite() && tps.vout_v > 0.2 {
                        vcore_mv = (tps.vout_v * 1000.0).round() as u16;
                    }
                    vr_temp_opt = if tps.vr_temp_c.is_finite() {
                        Some(tps.vr_temp_c)
                    } else {
                        None
                    };
                }
                chip_temps = bus.read_all_asic_temps();
                fan_rpms = bus.read_fan_rpms();
            }
        }

        // Poll Stratum JSON-RPC events and feed work to BM1370 chain.
        if let Some(client) = stratum.as_mut() {
            let mut drop_client = false;
            for _ in 0..8 {
                match client.poll_event() {
                    Ok(Some(StratumEvent::Subscribed { .. })) => {
                        stratum_subscribed = true;
                        log::info!(
                            "Stratum subscribed: en1={} en2_size={}",
                            client.extranonce1,
                            client.extranonce2_size
                        );
                        if let Some(job) = latest_notify.as_ref() {
                            dispatch_work(
                                job,
                                client,
                                &mut extranonce2_counter,
                                &mut job_slots,
                                &mut next_slot,
                                &mut latest_slot,
                                asic.as_mut(),
                            );
                            last_work_dispatch = Instant::now();
                        }
                    }
                    Ok(Some(StratumEvent::Notify(job))) => {
                        if job.clean_jobs {
                            job_slots = Default::default();
                        }
                        if stratum_subscribed || !client.extranonce1.is_empty() {
                            dispatch_work(
                                &job,
                                client,
                                &mut extranonce2_counter,
                                &mut job_slots,
                                &mut next_slot,
                                &mut latest_slot,
                                asic.as_mut(),
                            );
                            last_work_dispatch = Instant::now();
                        }
                        latest_notify = Some(job);
                    }
                    Ok(Some(StratumEvent::SetDifficulty(diff))) => {
                        if diff.is_finite() && diff > 0.0 {
                            current_diff = diff;
                            log::info!("Stratum difficulty set to {diff}");
                        }
                    }
                    Ok(Some(StratumEvent::Response { id, accepted })) => {
                        if accepted && id > auth_req_id {
                            shares_accepted = shares_accepted.saturating_add(1);
                        } else if !accepted && id > auth_req_id {
                            log::warn!("Stratum rejected share id={id}");
                        }
                    }
                    Ok(Some(StratumEvent::Raw(_))) => {}
                    Ok(None) => break,
                    Err(e) => {
                        log::warn!("Stratum poll error ({e:?}); reconnecting");
                        drop_client = true;
                        break;
                    }
                }
            }

            if !drop_client
                && (stratum_subscribed || !client.extranonce1.is_empty())
                && last_work_dispatch.elapsed() >= Duration::from_secs(WORK_ROTATE_INTERVAL_S)
            {
                if let Some(job) = latest_notify.as_ref() {
                    dispatch_work(
                        job,
                        client,
                        &mut extranonce2_counter,
                        &mut job_slots,
                        &mut next_slot,
                        &mut latest_slot,
                        asic.as_mut(),
                    );
                    last_work_dispatch = Instant::now();
                }
            }

            if drop_client {
                stratum = None;
                stratum_subscribed = false;
            }
        }

        // Poll BM1370 nonces, verify share difficulty, attribute per-chip hashrate, and submit qualifying shares.
        if let Some(chain) = asic.as_mut() {
            while let Some(hit) = chain.poll_nonce() {
                let chip_idx = (hit.chip_index as usize) & 3;
                window_chip_hits[chip_idx] = window_chip_hits[chip_idx].saturating_add(1);
                chip_shares[chip_idx] = chip_shares[chip_idx].saturating_add(1);

                let slot_idx = ((hit.job_id >> 4) & 0x0F) as usize;
                let active_opt = job_slots[slot_idx]
                    .as_ref()
                    .or_else(|| job_slots[latest_slot].as_ref());

                if let Some(active) = active_opt {
                    let full_version = active.version | ((hit.version_bits as u32) << 13);
                    let share_diff = header_difficulty(
                        full_version,
                        &active.prev_internal,
                        &active.merkle_internal,
                        active.ntime,
                        active.nbits,
                        hit.nonce,
                    );
                    if share_diff.is_finite() && share_diff > best_diff {
                        best_diff = share_diff;
                    }
                    if share_diff >= current_diff {
                        if let Some(client) = stratum.as_mut() {
                            let nonce_hex = format!("{:08x}", hit.nonce);
                            let vb_hex = if client.version_rolling || hit.version_bits != 0 {
                                Some(format!("{:08x}", (hit.version_bits as u32) << 13))
                            } else {
                                None
                            };
                            if let Err(e) = client.submit(
                                &cfg.pool_user,
                                &active.job.job_id,
                                &active.en2_hex,
                                &active.job.ntime,
                                &nonce_hex,
                                vb_hex.as_deref(),
                            ) {
                                log::warn!("Stratum submit failed: {e:?}");
                            }
                        }
                    }
                }
            }
        }

        // Smooth 1-second EMA window for per-chip and total GH/s from ASIC_TICKET_DIFF.
        let win_secs = window_start.elapsed().as_secs_f32();
        if win_secs >= 1.0 {
            for i in 0..4 {
                let inst_ghs =
                    (window_chip_hits[i] as f32) * ASIC_TICKET_DIFF * 4.294_967_3 / win_secs;
                chip_hashrates_ghs[i] = chip_hashrates_ghs[i] * 0.70 + inst_ghs * 0.30;
                window_chip_hits[i] = 0;
            }
            window_start = Instant::now();
        }
        let hashrate_ghs: f32 = chip_hashrates_ghs.iter().sum();

        let max_chip_temp_c = chip_temps
            .iter()
            .copied()
            .flatten()
            .filter(|t| t.is_finite())
            .reduce(f32::max);
        let avg_chip_temp_c = {
            let mut sum = 0.0f32;
            let mut n = 0usize;
            for v in chip_temps.into_iter().flatten() {
                if v.is_finite() {
                    sum += v;
                    n += 1;
                }
            }
            if n > 0 {
                sum / n as f32
            } else {
                0.0
            }
        };
        let fan_rpm = fan_rpms[0].or(fan_rpms[1]);
        let push_series = last_series_push.elapsed() >= Duration::from_secs(2);
        if push_series {
            last_series_push = Instant::now();
        }

        let (preset, ui_theme) = if let Ok(mut guard) = telemetry.lock() {
            guard.chip_hashrates_ghs = chip_hashrates_ghs;
            guard.chip_shares = chip_shares;
            guard.chip_temps_c = chip_temps;
            guard.asic_temp_c = avg_chip_temp_c;
            guard.vr_temp_c = vr_temp_opt.unwrap_or(0.0);
            guard.vin_v = vin_v;
            guard.iin_a = iin_a;
            guard.pin_w = pin_w;
            guard.vcore_mv = vcore_mv;
            guard.freq_mhz = DEFAULT_ASIC_FREQ_MHZ as f32;
            guard.fan_rpm = fan_rpms;
            guard.fan_pct = DEFAULT_FAN_DUTY_PCT;
            guard.shares_accepted = shares_accepted;
            guard.best_diff = best_diff;
            guard.pool_diff = current_diff;
            guard.uptime_s = start_time.elapsed().as_secs();
            guard.pool_connected = stratum.is_some();
            guard.hashrate_ghs = hashrate_ghs;
            if push_series {
                guard.series_ghs.push(hashrate_ghs);
                if guard.series_ghs.len() > 60 {
                    let excess = guard.series_ghs.len() - 60;
                    guard.series_ghs.drain(0..excess);
                }
            }
            (guard.psu_preset, guard.ui_theme)
        } else {
            ("stock", initial_theme)
        };

        // Render screen on every sensor poll or button state change (~4 Hz animation)
        if tick % SENSOR_POLL_TICKS == 0 || btn_edge {
            let eff_jth = if hashrate_ghs > 0.1 && pin_w > 0.1 {
                Some(pin_w / (hashrate_ghs / 1000.0))
            } else {
                None
            };

            if active_screen == Screen::SystemQr {
                let qr = match qr_mode {
                    QrMode::WifiJoin => &qr_wifi,
                    QrMode::DashboardUrl => &qr_url,
                };
                draw_ap_qr_screen(
                    &mut fb,
                    qr,
                    qr_mode,
                    &active_ssid,
                    is_ap_mode,
                    &ip_addr,
                    max_chip_temp_c,
                    vr_temp_opt,
                    ui_theme,
                );
            } else {
                draw_main_hud(
                    &mut fb,
                    hashrate_ghs,
                    max_chip_temp_c,
                    vr_temp_opt,
                    eff_jth,
                    fan_rpm,
                    &active_ssid,
                    is_ap_mode,
                    &ip_addr,
                    preset,
                    frame,
                    ui_theme,
                );
            }

            if let Some(p) = panel.as_mut() {
                let _ = p.draw_full(&fb);
            }
            frame = frame.wrapping_add(1);
        }

        tick = tick.wrapping_add(1);
        thread::sleep(Duration::from_millis(LOOP_TICK_MS));
    }
}
