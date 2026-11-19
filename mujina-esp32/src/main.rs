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
    connect_wifi, load_config_nvs, new_shared_telemetry, save_config_nvs,
    start_captive_dns_server, start_http_server, StratumClient, StratumEvent, StratumJob,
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
const STRATUM_TIMEOUT_MS: u64 = 50;
const STRATUM_USER_AGENT: &str = "mujina-esp32/0.1";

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

fn parse_hex_32(s: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    let bytes = s.trim().as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let idx = i * 2;
        if idx + 2 <= bytes.len() {
            if let Ok(hex_str) = core::str::from_utf8(&bytes[idx..idx + 2]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    *slot = val;
                }
            }
        }
    }
    out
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

    let cfg = load_config_nvs(&nvs);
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
            (None, String::from("192.168.71.1"), false, true, String::from(FALLBACK_AP_SSID))
        }
    };

    if let Ok(mut guard) = telemetry.lock() {
        guard.ip_addr = ip_addr.clone();
        guard.wifi_ssid = active_ssid.clone();
        guard.is_ap_mode = is_ap_mode;
        guard.ui_theme = initial_theme;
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

    // 7. Connect Stratum V1 client when STA Wi-Fi and pool credentials are configured.
    let mut stratum: Option<StratumClient> = None;
    let mut auth_req_id: u64 = 0;

    if wifi_ok
        && !is_ap_mode
        && !cfg.pool_host.is_empty()
        && !cfg.pool_user.is_empty()
    {
        let pool_addr = format!("{}:{}", cfg.pool_host, cfg.pool_port);
        match StratumClient::connect(&pool_addr, Duration::from_millis(STRATUM_TIMEOUT_MS)) {
            Ok(mut client) => {
                log::info!("Stratum connected to {pool_addr}");
                if let Err(e) = client.subscribe(STRATUM_USER_AGENT) {
                    log::warn!("Stratum subscribe failed: {e:?}");
                }
                match client.authorize(&cfg.pool_user, &cfg.pool_pass) {
                    Ok(id) => {
                        auth_req_id = id;
                        log::info!("Stratum authorize sent for {}", cfg.pool_user);
                    }
                    Err(e) => log::warn!("Stratum authorize failed: {e:?}"),
                }
                stratum = Some(client);
            }
            Err(e) => {
                log::warn!("Stratum connect to {pool_addr} failed ({e:?}); continuing without pool");
            }
        }
    }

    // 8. Main runtime loop: buttons (20 Hz), sensors (~4 Hz), Stratum + BM1370, HUD render.
    let start_time = Instant::now();
    let mut tick: u32 = 0;
    let mut frame: u32 = 0;
    let mut nonce_hits: u64 = 0;
    let mut shares_accepted: u64 = 0;
    let mut current_diff: f64 = 1.0;
    let mut next_asic_job_id: u8 = 1;
    let mut extranonce2_counter: u32 = 0;
    let mut active_job: Option<StratumJob> = None;

    let mut vr_temp_opt: Option<f32> = None;
    let mut vin_v: f32 = 0.0;
    let mut pin_w: f32 = 0.0;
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

        // Poll I2C telemetry at ~4 Hz.
        if tick % SENSOR_POLL_TICKS == 0 {
            if let Some(bus) = i2c.as_mut() {
                if let Ok(tps) = bus.read_tps53647() {
                    vin_v = tps.vin_v;
                    pin_w = tps.pin_w;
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

        if let Some(client) = stratum.as_mut() {
            let mut drop_client = false;
            match client.poll_event() {
                Ok(Some(StratumEvent::Notify(job))) => {
                    let version = parse_hex_u32(&job.version);
                    let prev_hash = parse_hex_32(&job.prevhash);
                    let merkle_root = parse_hex_32(&job.coinb1);
                    let ntime = parse_hex_u32(&job.ntime);
                    let nbits = parse_hex_u32(&job.nbits);
                    let asic_job_id = next_asic_job_id;
                    next_asic_job_id = next_asic_job_id.wrapping_add(1).max(1);

                    if let Some(chain) = asic.as_mut() {
                        if let Err(e) = chain.send_work(
                            asic_job_id,
                            version,
                            &prev_hash,
                            &merkle_root,
                            ntime,
                            nbits,
                        ) {
                            log::warn!("BM1370 send_work failed: {e:?}");
                        }
                    }
                    active_job = Some(job);
                }
                Ok(Some(StratumEvent::SetDifficulty(diff))) => {
                    if diff.is_finite() && diff > 0.0 {
                        current_diff = diff;
                    }
                }
                Ok(Some(StratumEvent::Response { id, accepted })) => {
                    if accepted && id > auth_req_id {
                        shares_accepted = shares_accepted.saturating_add(1);
                    }
                }
                Ok(Some(StratumEvent::Raw(_))) | Ok(None) => {}
                Err(e) => {
                    log::warn!("Stratum poll error ({e:?}); disconnecting pool");
                    drop_client = true;
                }
            }
            if drop_client {
                stratum = None;
            }
        }

        if let Some(chain) = asic.as_mut() {
            while let Some(hit) = chain.poll_nonce() {
                nonce_hits = nonce_hits.saturating_add(1);
                if let (Some(client), Some(job)) = (stratum.as_mut(), active_job.as_ref()) {
                    extranonce2_counter = extranonce2_counter.wrapping_add(1);
                    let en2 = format!("{extranonce2_counter:08x}");
                    let nonce_hex = format!("{:08x}", hit.nonce);
                    if let Err(e) = client.submit(
                        &cfg.pool_user,
                        &job.job_id,
                        &en2,
                        &job.ntime,
                        &nonce_hex,
                    ) {
                        log::warn!("Stratum submit failed: {e:?}");
                    }
                }
            }
        }

        let elapsed_secs = start_time.elapsed().as_secs_f32().max(1.0);
        let hashrate_ghs =
            (nonce_hits as f32) * (current_diff.max(1.0) as f32) * 4.294_967_3 / elapsed_secs;

        let max_chip_temp_c = chip_temps
            .iter()
            .copied()
            .flatten()
            .filter(|t| t.is_finite())
            .reduce(f32::max);
        let fan_rpm = fan_rpms[0].or(fan_rpms[1]);

        let (preset, ui_theme) = if let Ok(mut guard) = telemetry.lock() {
            guard.chip_temps_c = chip_temps;
            guard.vr_temp_c = vr_temp_opt.unwrap_or(0.0);
            guard.vin_v = vin_v;
            guard.pin_w = pin_w;
            guard.fan_rpm = fan_rpms;
            guard.shares_accepted = shares_accepted;
            guard.hashrate_ghs = hashrate_ghs;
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
