//! NerdQX standalone embedded firmware entrypoint (ESP32-S3 / LilyGO T-Display-S3).

use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::gpio::{AnyIOPin, Input, PinDriver, Pull};
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::hal::task::thread::ThreadSpawnConfiguration;
use esp_idf_svc::log::EspLogger;
use esp_idf_svc::nvs::EspDefaultNvsPartition;

use mujina_esp32::bm1370::{Bm1370Chain, ChainHashrateWindow};
use mujina_esp32::chip_tuner::{
    tmux_safe_clamp, vr_fan_duty_pct, AsicFanLoop, Stage2ChipTuner, Stage2Goal, Stage2Metrics,
    ASIC_FAN_MIN_PCT, MAX_BASE_FREQ_MHZ, MAX_VCORE_MV, MIN_BASE_FREQ_MHZ, MIN_VCORE_MV,
    VR_FAN_MIN_PCT,
};
use mujina_esp32::tuner_core::{
    AutoTuner, Metrics as Stage1Metrics, SearchMemory, TuneAction, TunePhase, TuneProfile,
    TuneTarget,
};
use mujina_esp32::hud_render::{
    draw_ap_qr_screen, draw_boot_splash, draw_chip_grid, draw_clock, draw_main_hud, draw_page_dots,
    draw_pool_shares, draw_tuner_psu, QrMode, ThemeBgCache,
};
use mujina_esp32::hw_pins::{LCD_HEIGHT, LCD_WIDTH};
use mujina_esp32::i2c_bus::NerdqxI2c;
use mujina_esp32::lcd_driver::{rgb565, DmaFramebuffer, St7789Panel};
use mujina_esp32::hud_data::HudData;
use mujina_esp32::lcd_hud::{Screen, UiTheme};
use mujina_esp32::net_web::{
    compute_merkle_root, connect_wifi, extract_reject_reason,
    hash_to_wire_words, header_difficulty, load_config_nvs, load_tuner_memory_nvs,
    new_shared_telemetry, psu_info, record_reject_reason, reset_reason_name,
    save_tuner_memory_nvs, start_captive_dns_server, start_http_server,
    stratum_prevhash_to_internal, clear_tuner_memory_nvs, DeviceConfig, LiveTelemetry,
    ShareDedupRing, StratumClient, StratumEvent, StratumJob, TunerLogEntry, FALLBACK_AP_SSID,
};
use mujina_esp32::qr_code::QrMatrix;
use mujina_esp32::power_cooling::{
    evaluate_safety_cutoff, PowerCoolingConfig, Preset,
};

const APP_STACK_BYTES: usize = 44 * 1024;
const LCD_UI_STACK_BYTES: usize = 16 * 1024;
const STRATUM_STACK_BYTES: usize = 12 * 1024;
const BOOT_SPLASH_FRAMES: u32 = 30;
const BOOT_SPLASH_FRAME_MS: u64 = 40;
const LOOP_TICK_MS: u64 = 50;
const LCD_REFRESH_MS: u64 = 250;
const SENSOR_POLL_TICKS: u32 = 5; // 250 ms (~4 Hz)
const DEFAULT_FAN_DUTY_PCT: u8 = 50;
const STRATUM_CONNECT_TIMEOUT_MS: u64 = 3000;
const STRATUM_POLL_TIMEOUT_MS: u64 = 25;
const STRATUM_WRITE_TIMEOUT_MS: u64 = 500;
const STRATUM_IDLE_TIMEOUT_S: u64 = 180;
const WIFI_RECONNECT_INTERVAL_S: u64 = 5;
const MAX_NONCES_PER_TICK: usize = 64;
const WORK_ROTATE_INTERVAL_S: u64 = 5;
const AUTOTUNE_INTERVAL_S: u64 = 15;
const MAX_TUNER_EVENTS: usize = 16;
const STRATUM_USER_AGENT: &str = concat!("ixos-nerdqx/", env!("CARGO_PKG_VERSION"));

fn stack_hwm_bytes() -> u32 {
    unsafe { esp_idf_svc::sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) }
}

fn read_heap_kb() -> (u32, u32, u32) {
    unsafe {
        let int_caps = esp_idf_svc::sys::MALLOC_CAP_INTERNAL | esp_idf_svc::sys::MALLOC_CAP_8BIT;
        let free_int = (esp_idf_svc::sys::heap_caps_get_free_size(int_caps) / 1024) as u32;
        let min_int = (esp_idf_svc::sys::heap_caps_get_minimum_free_size(int_caps) / 1024) as u32;
        let free_psram =
            (esp_idf_svc::sys::heap_caps_get_free_size(esp_idf_svc::sys::MALLOC_CAP_SPIRAM) / 1024)
                as u32;
        (free_int, min_int, free_psram)
    }
}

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

/// Lightweight snapshot shared with the Core 1 `lcd_ui` thread.
#[derive(Clone, Default)]
struct DisplaySnapshot {
    hud: HudData,
    wifi_ssid: String,
    ip_addr: String,
    is_ap_mode: bool,
    preset: String,
    ui_theme: UiTheme,
    fan_rpm: Option<u16>,
    max_chip_temp_c: Option<f32>,
    rev: u64,
    boot_ready: bool,
    screen_req: Option<u8>,
}

enum StratumCmd {
    Connect(DeviceConfig),
    Disconnect,
    Submit {
        session_id: u64,
        user: String,
        job_id: String,
        en2_hex: String,
        ntime: String,
        nonce_hex: String,
        vb_hex: Option<String>,
    },
}

enum StratumMsg {
    Connected {
        session_id: u64,
        auth_req_id: u64,
        extranonce1: String,
        extranonce2_size: usize,
    },
    Event {
        session_id: u64,
        event: StratumEvent,
        extranonce1: String,
        extranonce2_size: usize,
        version_rolling: bool,
    },
    Disconnected {
        session_id: u64,
    },
}

fn spawn_stratum_thread(
    cmd_rx: mpsc::Receiver<StratumCmd>,
    msg_tx: mpsc::Sender<StratumMsg>,
) {
    if let Err(e) = thread::Builder::new()
        .name(String::from("stratum_io"))
        .stack_size(STRATUM_STACK_BYTES)
        .spawn(move || {
            let mut desired_cfg: Option<DeviceConfig> = None;
            let mut client: Option<StratumClient> = None;
            let mut active_session: u64 = 0;
            let mut last_rx = Instant::now();
            let mut backoff_s: u64 = 5;
            let mut next_attempt = Instant::now();

            loop {
                mujina_esp32::hud_data::STACK_HWM_STRATUM
                    .store(stack_hwm_bytes(), std::sync::atomic::Ordering::Relaxed);
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        StratumCmd::Connect(cfg) => {
                            let prev = active_session;
                            active_session = active_session.wrapping_add(1);
                            desired_cfg = Some(cfg);
                            if client.take().is_some() {
                                let _ = msg_tx.send(StratumMsg::Disconnected { session_id: prev });
                            }
                            backoff_s = 5;
                            next_attempt = Instant::now();
                        }
                        StratumCmd::Disconnect => {
                            let prev = active_session;
                            active_session = active_session.wrapping_add(1);
                            desired_cfg = None;
                            if client.take().is_some() {
                                let _ = msg_tx.send(StratumMsg::Disconnected { session_id: prev });
                            }
                        }
                        StratumCmd::Submit {
                            session_id,
                            user,
                            job_id,
                            en2_hex,
                            ntime,
                            nonce_hex,
                            vb_hex,
                        } => {
                            if session_id != active_session {
                                continue;
                            }
                            if let Some(c) = client.as_mut() {
                                if let Err(e) = c.submit(
                                    &user,
                                    &job_id,
                                    &en2_hex,
                                    &ntime,
                                    &nonce_hex,
                                    vb_hex.as_deref(),
                                ) {
                                    log::warn!("Stratum submit failed ({e:?}); dropping connection");
                                    let prev = active_session;
                                    active_session = active_session.wrapping_add(1);
                                    client = None;
                                    next_attempt = Instant::now() + Duration::from_secs(backoff_s);
                                    let _ = msg_tx.send(StratumMsg::Disconnected { session_id: prev });
                                }
                            }
                        }
                    }
                }

                if client.is_none() {
                    if let Some(cfg) = desired_cfg.as_ref() {
                        if Instant::now() >= next_attempt {
                            if let Some((c, auth_req_id)) = connect_stratum_client(cfg) {
                                let en1 = c.extranonce1.clone();
                                let en2_size = c.extranonce2_size;
                                active_session = active_session.wrapping_add(1);
                                client = Some(c);
                                last_rx = Instant::now();
                                backoff_s = 5;
                                let _ = msg_tx.send(StratumMsg::Connected {
                                    session_id: active_session,
                                    auth_req_id,
                                    extranonce1: en1,
                                    extranonce2_size: en2_size,
                                });
                            } else {
                                next_attempt = Instant::now() + Duration::from_secs(backoff_s);
                                backoff_s = (backoff_s * 2).min(30);
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }

                let mut drop_client = false;
                let mut polled = 0usize;
                if let Some(c) = client.as_mut() {
                    for _ in 0..8 {
                        match c.poll_event() {
                            Ok(Some(event)) => {
                                polled += 1;
                                last_rx = Instant::now();
                                let _ = msg_tx.send(StratumMsg::Event {
                                    session_id: active_session,
                                    event,
                                    extranonce1: c.extranonce1.clone(),
                                    extranonce2_size: c.extranonce2_size,
                                    version_rolling: c.version_rolling,
                                });
                            }
                            Ok(None) => break,
                            Err(e) => {
                                log::warn!("Stratum poll error ({e:?}); reconnecting");
                                drop_client = true;
                                break;
                            }
                        }
                    }
                    if !drop_client && last_rx.elapsed() >= Duration::from_secs(STRATUM_IDLE_TIMEOUT_S) {
                        log::warn!("Stratum idle for {STRATUM_IDLE_TIMEOUT_S}s without messages; reconnecting");
                        drop_client = true;
                    }
                }
                if !drop_client && polled == 8 {
                    thread::sleep(Duration::from_millis(1));
                }

                if drop_client {
                    let prev = active_session;
                    active_session = active_session.wrapping_add(1);
                    client = None;
                    next_attempt = Instant::now() + Duration::from_secs(backoff_s);
                    backoff_s = (backoff_s * 2).min(30);
                    let _ = msg_tx.send(StratumMsg::Disconnected { session_id: prev });
                }
            }
        }) {
        log::error!("Failed to spawn stratum_io thread: {e:?}");
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_lcd_ui_thread(
    mut panel: Option<St7789Panel>,
    mut fbs: [DmaFramebuffer; 2],
    btn1: Option<PinDriver<'static, AnyIOPin, Input>>,
    btn2: Option<PinDriver<'static, AnyIOPin, Input>>,
    disp_snap: Arc<Mutex<DisplaySnapshot>>,
    initial_theme: UiTheme,
) {
    let prev_cfg = ThreadSpawnConfiguration::get().unwrap_or_default();
    let _ = ThreadSpawnConfiguration {
        name: Some(b"lcd_ui\0"),
        stack_size: LCD_UI_STACK_BYTES,
        priority: 4,
        pin_to_core: Some(esp_idf_svc::hal::cpu::Core::Core1),
        ..Default::default()
    }
    .set();

    if let Err(e) = thread::Builder::new()
        .name(String::from("lcd_ui"))
        .stack_size(LCD_UI_STACK_BYTES)
        .spawn(move || {
            let mut bg_cache = ThemeBgCache::new();
            let mut frame: u32 = 0;
            let mut fb_idx: usize = 0;

            // Play 30-frame boot splash while app_main initializes I2C/BM1370/Wi-Fi in parallel.
            loop {
                mujina_esp32::hud_data::LCD_HEARTBEAT
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let fb = fbs[fb_idx].as_mut_slice();
                draw_boot_splash(fb, frame.min(BOOT_SPLASH_FRAMES), BOOT_SPLASH_FRAMES, initial_theme);
                if let Some(p) = panel.as_mut() {
                    let _ = p.draw_full(fb);
                    fb_idx ^= 1;
                }
                let ready = disp_snap.lock().is_ok_and(|g| g.boot_ready);
                if frame >= BOOT_SPLASH_FRAMES && ready {
                    break;
                }
                frame = frame.saturating_add(1);
                thread::sleep(Duration::from_millis(BOOT_SPLASH_FRAME_MS));
            }
            if let Some(p) = panel.as_mut() {
                p.wait_done(100);
            }

            let init_snap = disp_snap.lock().map(|g| g.clone()).unwrap_or_default();
            let mut active_screen = if init_snap.is_ap_mode {
                Screen::SystemQr
            } else {
                Screen::MainHud
            };
            let qr_base_mode = if init_snap.is_ap_mode {
                QrMode::WifiJoin
            } else {
                QrMode::DashboardUrl
            };
            let mut cached_ssid = init_snap.wifi_ssid.clone();
            let mut cached_ip = init_snap.ip_addr.clone();
            let mut qr_wifi = QrMatrix::encode(format!("WIFI:T:nopass;S:{cached_ssid};;").as_bytes());
            let mut qr_url = QrMatrix::encode(format!("http://{cached_ip}").as_bytes());

            let mut backlight_on = true;
            let mut prev_btn1_low = false;
            let mut prev_btn2_low = false;
            let mut btn1_press_at: Option<Instant> = None;
            let mut btn1_long_fired = false;

            let mut last_drawn: Option<(Screen, UiTheme, QrMode, u64)> = None;
            let qr_t0 = Instant::now();
            let mut last_render = Instant::now() - Duration::from_millis(LCD_REFRESH_MS);
            let mut st_window = Instant::now();
            let mut st_frames: u32 = 0;
            let mut st_render_us: u64 = 0;
            let mut st_draw_us: u64 = 0;
            let mut st_loop_max_us: u64 = 0;
            frame = 0;

            loop {
                let loop_t0 = Instant::now();
                mujina_esp32::hud_data::LCD_HEARTBEAT
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let b1_low = btn1.as_ref().is_some_and(|b| b.is_low());
                let b2_low = btn2.as_ref().is_some_and(|b| b.is_low());

                if b1_low && !prev_btn1_low {
                    btn1_press_at = Some(Instant::now());
                    btn1_long_fired = false;
                }
                if b1_low && !btn1_long_fired {
                    if let Some(t0) = btn1_press_at {
                        if t0.elapsed() >= Duration::from_millis(1500) {
                            btn1_long_fired = true;
                            backlight_on = !backlight_on;
                            if let Some(p) = panel.as_mut() {
                                p.set_backlight(backlight_on);
                            }
                            last_drawn = None;
                        }
                    }
                }
                if !b1_low && prev_btn1_low && !btn1_long_fired {
                    if !backlight_on {
                        backlight_on = true;
                        if let Some(p) = panel.as_mut() {
                            p.set_backlight(true);
                        }
                    } else {
                        active_screen = active_screen.next();
                    }
                    last_drawn = None;
                }
                if b2_low && !prev_btn2_low {
                    if !backlight_on {
                        backlight_on = true;
                        if let Some(p) = panel.as_mut() {
                            p.set_backlight(true);
                        }
                    } else {
                        active_screen = active_screen.prev();
                    }
                    last_drawn = None;
                }
                prev_btn1_low = b1_low;
                prev_btn2_low = b2_low;

                let snap = if let Ok(mut g) = disp_snap.lock() {
                    if let Some(n) = g.screen_req.take() {
                        active_screen = Screen::ALL[(n as usize) % Screen::ALL.len()];
                        last_drawn = None;
                    }
                    g.clone()
                } else {
                    DisplaySnapshot::default()
                };

                if snap.wifi_ssid != cached_ssid {
                    cached_ssid = snap.wifi_ssid.clone();
                    qr_wifi = QrMatrix::encode(format!("WIFI:T:nopass;S:{cached_ssid};;").as_bytes());
                }
                if snap.ip_addr != cached_ip {
                    cached_ip = snap.ip_addr.clone();
                    qr_url = QrMatrix::encode(format!("http://{cached_ip}").as_bytes());
                }

                let qr_mode = if (qr_t0.elapsed().as_secs() / 3) % 2 == 0 {
                    qr_base_mode
                } else {
                    qr_base_mode.toggle()
                };
                let shot_req =
                    mujina_esp32::hud_data::SHOT_REQ.swap(false, std::sync::atomic::Ordering::SeqCst);
                let is_static = matches!(active_screen, Screen::SystemQr | Screen::PoolShares);
                let sig = (active_screen, snap.ui_theme, qr_mode, snap.rev);
                let force_draw = shot_req
                    || last_drawn.is_none()
                    || last_drawn.is_some_and(|(s, t, q, _)| {
                        s != active_screen || t != snap.ui_theme || q != qr_mode
                    });
                let due_refresh = last_render.elapsed() >= Duration::from_millis(LCD_REFRESH_MS);
                let need_draw = shot_req
                    || (backlight_on && (force_draw || (due_refresh && (!is_static || last_drawn != Some(sig)))));

                if need_draw {
                    last_render = Instant::now();
                    let render_t0 = Instant::now();
                    let fb = fbs[fb_idx].as_mut_slice();
                    match active_screen {
                        Screen::ChipDieGrid => {
                            draw_chip_grid(fb, &mut bg_cache, &snap.hud, frame, snap.ui_theme);
                        }
                        Screen::TunerPsu => {
                            draw_tuner_psu(fb, &mut bg_cache, &snap.hud, frame, snap.ui_theme);
                        }
                        Screen::PoolShares => {
                            draw_pool_shares(fb, &mut bg_cache, &snap.hud, frame, snap.ui_theme);
                        }
                        Screen::ClockBtc => {
                            draw_clock(fb, &mut bg_cache, &snap.hud, frame, snap.ui_theme);
                        }
                        Screen::SystemQr => {
                            let qr = match qr_mode {
                                QrMode::WifiJoin => &qr_wifi,
                                QrMode::DashboardUrl => &qr_url,
                            };
                            draw_ap_qr_screen(
                                fb,
                                &mut bg_cache,
                                qr,
                                qr_mode,
                                &snap.wifi_ssid,
                                snap.is_ap_mode,
                                &snap.ip_addr,
                                snap.max_chip_temp_c,
                                snap.hud.vr_temp_c,
                                snap.ui_theme,
                            );
                            draw_page_dots(fb, Screen::SystemQr, snap.ui_theme);
                        }
                        Screen::MainHud => {
                            draw_main_hud(
                                fb,
                                &mut bg_cache,
                                snap.hud.hashrate_ghs,
                                snap.max_chip_temp_c,
                                snap.hud.vr_temp_c,
                                snap.hud.eff_jth,
                                snap.fan_rpm,
                                &snap.wifi_ssid,
                                snap.is_ap_mode,
                                &snap.ip_addr,
                                &snap.preset,
                                frame,
                                snap.ui_theme,
                            );
                            draw_page_dots(fb, Screen::MainHud, snap.ui_theme);
                        }
                    }

                    if shot_req {
                        if let Ok(mut shot) = mujina_esp32::hud_data::FRAME_SHOT.lock() {
                            shot.clear();
                            shot.extend_from_slice(fb);
                        }
                    }

                    let draw_t0 = Instant::now();
                    st_render_us += (draw_t0 - render_t0).as_micros() as u64;
                    if backlight_on {
                        if let Some(p) = panel.as_mut() {
                            let _ = p.draw_full(fb);
                            fb_idx ^= 1;
                        }
                    }
                    st_draw_us += draw_t0.elapsed().as_micros() as u64;
                    st_frames += 1;
                    last_drawn = Some(sig);
                    frame = frame.wrapping_add(1);
                }

                st_loop_max_us = st_loop_max_us.max(loop_t0.elapsed().as_micros() as u64);
                if st_window.elapsed() >= Duration::from_secs(10) {
                    use std::sync::atomic::Ordering::Relaxed;
                    let secs = st_window.elapsed().as_secs_f32().max(0.1);
                    let fps_x10 = (st_frames as f32 / secs * 10.0) as u32;
                    let render_us = if st_frames > 0 { (st_render_us / st_frames as u64) as u32 } else { 0 };
                    let draw_us = if st_frames > 0 { (st_draw_us / st_frames as u64) as u32 } else { 0 };
                    mujina_esp32::hud_data::DISPLAY_FPS_X10.store(fps_x10, Relaxed);
                    mujina_esp32::hud_data::DISPLAY_RENDER_US.store(render_us, Relaxed);
                    mujina_esp32::hud_data::DISPLAY_DRAW_US.store(draw_us, Relaxed);
                    mujina_esp32::hud_data::DISPLAY_LOOP_MAX_US.store(st_loop_max_us as u32, Relaxed);
                    let hwm_lcd = stack_hwm_bytes();
                    mujina_esp32::hud_data::STACK_HWM_LCD.store(hwm_lcd, Relaxed);
                    let hwm_app = mujina_esp32::hud_data::STACK_HWM_APP.load(Relaxed);
                    let hwm_stratum = mujina_esp32::hud_data::STACK_HWM_STRATUM.load(Relaxed);
                    let hwm_http = mujina_esp32::hud_data::STACK_HWM_HTTP.load(Relaxed);
                    log::info!(
                        "display: {:.1} fps, render {:.1} ms, panel transfer {:.1} ms, longest loop {:.1} ms, stack_free_b(app={hwm_app} lcd={hwm_lcd} stratum={hwm_stratum} http={hwm_http})",
                        fps_x10 as f32 / 10.0,
                        render_us as f32 / 1000.0,
                        draw_us as f32 / 1000.0,
                        st_loop_max_us as f32 / 1000.0
                    );
                    st_window = Instant::now();
                    st_frames = 0;
                    st_render_us = 0;
                    st_draw_us = 0;
                    st_loop_max_us = 0;
                }

                let spent = loop_t0.elapsed();
                let budget = Duration::from_millis(LOOP_TICK_MS);
                thread::sleep(if spent < budget { budget - spent } else { Duration::from_millis(1) });
            }
        }) {
        log::error!("Failed to spawn lcd_ui thread: {e:?}");
    }

    let _ = prev_cfg.set();
}

/// Snapshot of the live telemetry for the LCD data screens.
fn hud_snapshot(t: &LiveTelemetry, vr_temp: Option<f32>, net_nbits: u32) -> HudData {
    let hr_ths = t.hashrate_ghs / 1000.0;
    HudData {
        hashrate_ghs: t.hashrate_ghs,
        chip_hashrates_ghs: t.chip_hashrates_ghs,
        chip_temps_c: t.chip_temps_c,
        chip_offsets_mhz: t.chip_offsets_mhz,
        chip_error_pct: t.chip_error_pct,
        vr_temp_c: vr_temp,
        fan_asic_pct: t.fan_pct,
        fan_vr_pct: t.fan_vr_pct,
        vin_v: t.vin_v,
        iin_a: t.iin_a,
        pin_w: t.pin_w,
        budget_w: t.psu_budget_w,
        psu_tier: String::from(t.psu_preset),
        vcore_mv: t.vcore_mv,
        freq_mhz: t.freq_mhz,
        profile: t.tuner.profile.clone(),
        phase: t.tuner.phase.clone(),
        eff_jth: (hr_ths > 0.1 && t.pin_w > 1.0).then(|| t.pin_w / hr_ths),
        pool_url: t.pool_url.clone(),
        pool_user: t.pool_user.clone(),
        pool_connected: t.pool_connected,
        shares_accepted: t.shares_accepted,
        shares_rejected: t.shares_rejected,
        best_diff: t.best_diff,
        pool_diff: t.pool_diff,
        hw_errors: t.hw_errors,
        uptime_s: t.uptime_s,
        net_nbits,
        btc_height: t.btc_height,
        btc_price_usd: t.btc_price_usd,
        utc_s: wall_clock_utc_s(),
    }
}

/// Seconds since the Unix epoch once SNTP has set the clock (`None` before that).
fn wall_clock_utc_s() -> Option<u64> {
    const MIN_VALID_UNIX_S: u64 = 1_704_067_200; // 2024-01-01
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
        .filter(|s| *s >= MIN_VALID_UNIX_S)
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
            let _ = client.set_write_timeout(Duration::from_millis(STRATUM_WRITE_TIMEOUT_MS));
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

fn power_config_for_preset(preset: &str) -> PowerCoolingConfig {
    match preset {
        "2A" | "12v15a" => {
            let mut c = PowerCoolingConfig::for_preset(Preset::StockAir, 15, false);
            c.power_ceiling_w = 180.0;
            c
        }
        "1B" | "upgraded_air" => PowerCoolingConfig::for_preset(Preset::UpgradedAir, 20, true),
        "2" | "4A" | "12v20a" | "aio" => PowerCoolingConfig::for_preset(Preset::AiO, 20, true),
        _ => PowerCoolingConfig::default_stock(),
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_work(
    job: &StratumJob,
    en1: &str,
    en2_size: usize,
    en2_counter: &mut u64,
    slots: &mut [Option<ActiveAsicJob>; 16],
    next_slot: &mut u8,
    share_dedup: &mut ShareDedupRing,
    asic: Option<&mut Bm1370Chain<'_>>,
) {
    *en2_counter = en2_counter.wrapping_add(1);
    let en2_hex = format_en2_hex(*en2_counter, en2_size);
    let prev_internal = stratum_prevhash_to_internal(&job.prevhash);
    let merkle_internal = compute_merkle_root(
        &job.coinb1,
        en1,
        &en2_hex,
        &job.coinb2,
        &job.merkle_branch,
    );
    let version = parse_hex_u32(&job.version);
    let nbits = parse_hex_u32(&job.nbits);
    let ntime = parse_hex_u32(&job.ntime);

    let slot = (*next_slot & 0x0F) as usize;
    *next_slot = next_slot.wrapping_add(1) & 0x0F;
    share_dedup.clear_slot(slot as u8);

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

/// Safely transition core frequency and core voltage (voltage-first when raising clock).
fn apply_freq_and_vcore(
    asic: &mut Option<Bm1370Chain<'_>>,
    i2c: &mut Option<NerdqxI2c<'_>>,
    cur_freq: &mut f32,
    cur_mv: &mut u16,
    req_freq: f32,
    req_mv: u16,
    offsets: &[f32; 4],
) {
    let tmux_ok = i2c.as_ref().is_some_and(|b| b.is_using_tmp451());
    let (safe_f, safe_mv) = tmux_safe_clamp(
        tmux_ok,
        req_freq.clamp(MIN_BASE_FREQ_MHZ, MAX_BASE_FREQ_MHZ),
        req_mv.clamp(MIN_VCORE_MV, MAX_VCORE_MV) as u32,
    );
    let target_mv = safe_mv as u16;
    let raising = safe_f > *cur_freq;

    if raising && target_mv != *cur_mv {
        let Some(bus) = i2c.as_mut() else {
            log::warn!("Skipping clock raise to {safe_f:.1} MHz: I2C VR unavailable");
            return;
        };
        match bus.set_vcore_mv_clamped(target_mv) {
            Ok(applied) => *cur_mv = applied,
            Err(e) => {
                log::warn!("Skipping clock raise to {safe_f:.1} MHz: set_vcore_mv({target_mv}) failed ({e:?})");
                return;
            }
        }
    }
    if (safe_f - *cur_freq).abs() >= 0.5 {
        if let Some(chain) = asic.as_mut() {
            if chain.set_chain_frequency(*cur_freq, safe_f).is_ok() {
                *cur_freq = safe_f;
                for (idx, &off) in offsets.iter().enumerate() {
                    if off.abs() >= 0.5 {
                        let _ = chain.set_chip_frequency(idx as u8, safe_f + off);
                    }
                }
            }
        } else {
            *cur_freq = safe_f;
        }
    }
    if !raising && target_mv != *cur_mv {
        if let Some(bus) = i2c.as_mut() {
            if let Ok(applied) = bus.set_vcore_mv_clamped(target_mv) {
                *cur_mv = applied;
            }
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
    let reset_reason = reset_reason_name(unsafe { esp_idf_svc::sys::esp_reset_reason() } as u32);
    let (init_int_kb, init_min_kb, init_psram_kb) = read_heap_kb();
    log::info!(
        "ixOS Embedded v{} starting on NerdQX (ESP32-S3) reset_reason={reset_reason} \
         heap_internal={init_int_kb}KiB (min={init_min_kb}KiB) psram={init_psram_kb}KiB",
        env!("CARGO_PKG_VERSION"),
    );

    let peripherals = Peripherals::take().expect("failed to take ESP32-S3 peripherals");
    let sysloop = EspSystemEventLoop::take().expect("failed to take EspSystemEventLoop");
    let nvs = EspDefaultNvsPartition::take().expect("failed to take EspDefaultNvsPartition");

    let mut cfg = load_config_nvs(&nvs);
    let initial_theme = UiTheme::parse(&cfg.ui_theme);

    // 1. Initialize ST7789 320x170 i80 display + front buttons and spawn Core 1 lcd_ui thread
    //    so the 30-frame boot splash plays in parallel with hardware/Wi-Fi bring-up.
    let panel = match St7789Panel::init() {
        Ok(p) => {
            log::info!("ST7789 320x170 i80 panel initialized");
            Some(p)
        }
        Err(e) => {
            log::warn!("ST7789 panel init failed ({e:?}); continuing headless");
            None
        }
    };

    let fb_len = (LCD_WIDTH as usize) * (LCD_HEIGHT as usize);
    let bg = rgb565(5, 6, 12);
    let fbs = [
        DmaFramebuffer::new(fb_len, bg),
        DmaFramebuffer::new(fb_len, bg),
    ];

    // 2. Front buttons: BTN1 (GPIO14) and BTN2 (GPIO0), active-low with pull-up.
    let mut btn1 = PinDriver::input(AnyIOPin::from(peripherals.pins.gpio14)).ok();
    if let Some(b) = btn1.as_mut() {
        let _ = b.set_pull(Pull::Up);
    }
    let mut btn2 = PinDriver::input(AnyIOPin::from(peripherals.pins.gpio0)).ok();
    if let Some(b) = btn2.as_mut() {
        let _ = b.set_pull(Pull::Up);
    }

    let disp_snap = Arc::new(Mutex::new(DisplaySnapshot {
        ui_theme: initial_theme,
        ..DisplaySnapshot::default()
    }));
    spawn_lcd_ui_thread(panel, fbs, btn1, btn2, disp_snap.clone(), initial_theme);

    // 3. Initialize NerdQX I2C0 bus, fans, TPS53647 configuration, LDO_EN -> PWR_EN -> VR_RDY,
    //    then re-apply VOUT_COMMAND and settle 50 ms before bringing up the BM1370 chain.
    let mut fault_latched = false;
    let mut fault_reason: Option<String> = None;
    let mut rail_ready = false;

    // Boot at 450 MHz / 1120 mV so stock 144W PSU never trips 5s fault on max_hash.
    let (start_freq_mhz, start_mv) = (450, 1120);
    let mut boot_freq_mhz: u16 = start_freq_mhz;
    let mut boot_mv: u16 = start_mv;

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
            if let Err(e) = bus.init_emc2302() {
                log::warn!("EMC2302 init failed: {e:?}");
            }
            if let Err(e) = bus.set_fan_duties(vr_fan_duty_pct(None).min(60), DEFAULT_FAN_DUTY_PCT) {
                log::warn!("EMC2302 set_fan_duties failed: {e:?}");
            }
            // Without a working TMP451 die-temp path, fall back to the conservative point.
            let (bf, bmv) = tmux_safe_clamp(
                bus.is_using_tmp451(),
                start_freq_mhz as f32,
                start_mv as u32,
            );
            boot_freq_mhz = bf as u16;
            boot_mv = bmv as u16;
            log::info!("Boot operating point: {boot_freq_mhz} MHz @ {boot_mv} mV");
            match bus.init_tps53647_and_enable(boot_mv) {
                Ok(()) => {
                    rail_ready = true;
                }
                Err(reason) => {
                    log::error!("Core rail power-up aborted: {reason}");
                    bus.emergency_shutdown();
                    fault_latched = true;
                    fault_reason = Some(String::from(reason));
                }
            }
            Some(bus)
        }
        Err(e) => {
            log::warn!("NerdQX I2C0 init failed ({e:?}); continuing fail-closed");
            fault_latched = true;
            fault_reason = Some(String::from("i2c0_init_failed"));
            None
        }
    };

    // 4. Initialize 4-chip BM1370 ASIC chain ONLY after VR_RDY + post-enable VOUT verify,
    //    and require all 4 chips to answer broadcast ChipId at 1 Mbps.
    let mut detected_chips: u8 = 0;
    let mut asic = if rail_ready {
        match Bm1370Chain::new(
            peripherals.uart1,
            peripherals.pins.gpio17.into(),
            peripherals.pins.gpio18.into(),
            peripherals.pins.gpio1.into(),
        ) {
            Ok(mut chain) => {
                match chain.reset_and_init(boot_freq_mhz) {
                    Ok(count) if count == 4 => {
                        detected_chips = count;
                        log::info!(
                            "BM1370 4/4 chips initialized and verified at {boot_freq_mhz} MHz"
                        );
                    }
                    Ok(count) => {
                        detected_chips = count;
                        log::error!(
                            "BM1370 chain enumeration mismatch: detected {count}/4 chips"
                        );
                    }
                    Err(e) => {
                        log::error!("BM1370 chain reset_and_init failed: {e:?}");
                    }
                }
                Some(chain)
            }
            Err(e) => {
                log::warn!("BM1370 UART1 init failed ({e:?}); continuing without ASIC chain");
                None
            }
        }
    } else {
        log::error!("Skipping BM1370 chain init because core rail did not reach VR_RDY");
        None
    };

    // 5. Connect Wi-Fi (STA or SoftAP fallback), and start HTTP API.
    let telemetry = new_shared_telemetry();

    let (mut wifi, mut ip_addr, wifi_ok, is_ap_mode, active_ssid) = match connect_wifi(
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
        let (psu_hud, _psu_code, psu_budget_w, _fuse_a) =
            psu_info(&cfg.psu_preset).unwrap_or(("1B", "1B", 192.0, 20.0));
        guard.psu_preset = psu_hud;
        guard.psu_budget_w = psu_budget_w;
        guard.tuner.profile = cfg.tuner_profile.clone();
        guard.fan_auto = cfg.fan_auto;
        guard.fan_target_c = cfg.fan_target_c;
        guard.tuner.fan_target_c = cfg.fan_target_c;
        guard.fan_manual_pct = cfg.fan_manual_pct;
        guard.fan_vr_manual_pct = cfg.fan_vr_manual_pct;
        guard.pool_url = format!("stratum+tcp://{}:{}", cfg.pool_host, cfg.pool_port);
        guard.pool_user = cfg.pool_user.clone();
        guard.reset_reason = reset_reason;
        guard.free_internal_kb = init_int_kb;
        guard.min_internal_kb = init_min_kb;
        guard.free_psram_kb = init_psram_kb;
    }

    let _http_server = match start_http_server(telemetry.clone(), nvs.clone()) {
        Ok(srv) => {
            log::info!("Embedded HTTP server started on http://{ip_addr}/");
            mujina_esp32::ota::confirm_running_ota_image();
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

    // 6. Spawn off-loop Stratum I/O thread and signal lcd_ui that boot is ready.
    let (stratum_cmd_tx, stratum_cmd_rx) = mpsc::channel::<StratumCmd>();
    let (stratum_msg_tx, stratum_msg_rx) = mpsc::channel::<StratumMsg>();
    spawn_stratum_thread(stratum_cmd_rx, stratum_msg_tx);
    if want_initial_pool {
        let _ = stratum_cmd_tx.send(StratumCmd::Connect(cfg.clone()));
    }
    if let Ok(mut g) = disp_snap.lock() {
        g.wifi_ssid = active_ssid.clone();
        g.ip_addr = ip_addr.clone();
        g.is_ap_mode = is_ap_mode;
        g.ui_theme = initial_theme;
        g.boot_ready = true;
        g.rev = 1;
    }

    // 7. Runtime state for Stratum + BM1370 hashing + telemetry.
    let mut stratum_connected = false;
    let mut stratum_session: u64 = 0;
    let mut stratum_en1 = String::new();
    let mut stratum_en2_size: usize = 4;
    let mut stratum_version_rolling = false;
    let mut auth_req_id: u64 = 0;
    let mut stratum_subscribed = false;
    let mut latest_notify: Option<StratumJob> = None;
    let mut last_work_dispatch = Instant::now();
    let mut last_autotune_tick = Instant::now();
    let mut last_lcd_hb = mujina_esp32::hud_data::LCD_HEARTBEAT.load(std::sync::atomic::Ordering::Relaxed);
    let mut last_lcd_hb_at = Instant::now();
    let mut last_lcd_hb_warn = Instant::now() - Duration::from_secs(10);

    let mut job_slots: [Option<ActiveAsicJob>; 16] = Default::default();
    let mut next_slot: u8 = 0;
    let mut extranonce2_counter: u64 = 0;

    let start_time = Instant::now();
    let mut tick: u32 = 0;
    let mut disp_rev: u64 = 1;
    let mut last_fault_pushed: Option<String> = None;
    let mut last_fan_loop_tick = Instant::now();
    let mut shares_accepted: u64 = 0;
    let mut shares_rejected: u64 = 0;
    let mut reject_reasons: Vec<(String, u64)> = Vec::new();
    let mut share_dedup = ShareDedupRing::new();
    let mut best_diff: f64 = 0.0;
    let mut current_diff: f64 = 512.0;

    let mut base_freq_mhz: f32 = boot_freq_mhz as f32;
    let mut target_vcore_mv: u16 = boot_mv;
    let mut paused: bool = false;
    let mut hw_errors: u32 = 0;

    let mut chip_shares: [u32; 4] = [0; 4];
    let mut hr_window = ChainHashrateWindow::new();
    let (saved_mem, saved_offsets) = load_tuner_memory_nvs(&nvs, &cfg.tuner_profile);
    let mut stage1 = AutoTuner::default();
    stage1.set_chip_count(1);
    stage1.enable_profile(TuneProfile::parse(&cfg.tuner_profile));
    if let Some(mem) = saved_mem {
        stage1.restore_memory(mem);
    }
    let mut stage2 = Stage2ChipTuner::default();
    if saved_offsets.iter().any(|&o| o.abs() >= 0.5) {
        stage2.restore_offsets_mhz(saved_offsets);
        if let Some(chain) = asic.as_mut() {
            for (idx, &off) in saved_offsets.iter().enumerate() {
                if off.abs() >= 0.5 {
                    let _ = chain.set_chip_frequency(idx as u8, boot_freq_mhz as f32 + off);
                }
            }
        }
    }
    let mut last_saved_mem: Option<SearchMemory> = saved_mem;
    let mut last_saved_offsets: [f32; 4] = saved_offsets;
    let mut asic_fan_loop = AsicFanLoop::default();
    let mut window_start = Instant::now();
    let mut last_series_push = Instant::now();

    let mut vr_temp_opt: Option<f32> = None;
    let mut vin_v: f32 = 0.0;
    let mut iin_a: f32 = 0.0;
    let mut iout_a: f32 = 0.0;
    let mut pin_w: f32 = 0.0;
    let mut vcore_mv: u16 = boot_mv;
    let mut fan_pct: u8 = if fault_latched { 100 } else { DEFAULT_FAN_DUTY_PCT };
    let mut tps_comm_failures: u8 = 0;
    let mut chip_temps: [Option<f32>; 4] = [None; 4];
    let mut vr_fan_pct: u8 = 60;
    let mut fan_rpms: [Option<u16>; 2] = [None; 2];

    let mut wifi_connected = wifi_ok && !is_ap_mode;
    let mut last_wifi_check = Instant::now();

    // Wall clock (needed for TLS certificate checks and the LCD clock) and BTC market data.
    let _sntp = if wifi_connected {
        esp_idf_svc::sntp::EspSntp::new_default().ok()
    } else {
        None
    };
    if !is_ap_mode {
        mujina_esp32::market::spawn(telemetry.clone());
    }

    unsafe {
        let _ = esp_idf_svc::sys::esp_task_wdt_add(core::ptr::null_mut());
    }

    loop {
        let loop_t0 = Instant::now();
        unsafe {
            let _ = esp_idf_svc::sys::esp_task_wdt_reset();
        }
        let hb_now = mujina_esp32::hud_data::LCD_HEARTBEAT.load(std::sync::atomic::Ordering::Relaxed);
        if hb_now != last_lcd_hb {
            last_lcd_hb = hb_now;
            last_lcd_hb_at = Instant::now();
        } else if last_lcd_hb_at.elapsed() >= Duration::from_secs(2)
            && last_lcd_hb_warn.elapsed() >= Duration::from_secs(10)
        {
            log::warn!(
                "lcd_ui heartbeat stale for {} ms (hb={})",
                last_lcd_hb_at.elapsed().as_millis(),
                last_lcd_hb
            );
            last_lcd_hb_warn = Instant::now();
        }
        // Consume dashboard control flags (pool update, pause/resume, manual tuning, autotuner reset).
        let (pool_dirty, pause_req, manual_req, tuner_dirty, preset, ui_theme, fan_auto, fan_target_c, fan_manual_pct, fan_vr_manual_pct, screen_req) =
            if let Ok(mut g) = telemetry.lock() {
                let p_dirty = g.pool_dirty;
                g.pool_dirty = false;
                let p_req = g.pause_dirty.take();
                let m_req = g.pending_manual_tune.take();
                let t_dirty = g.tuner.dirty;
                g.tuner.dirty = false;
                let s_req = g.screen_req.take();
                (
                    p_dirty,
                    p_req,
                    m_req,
                    t_dirty,
                    g.psu_preset,
                    g.ui_theme,
                    g.fan_auto,
                    g.fan_target_c,
                    g.fan_manual_pct,
                    g.fan_vr_manual_pct,
                    s_req,
                )
            } else {
                (
                    false,
                    None,
                    None,
                    false,
                    "1B",
                    initial_theme,
                    true,
                    60.0,
                    DEFAULT_FAN_DUTY_PCT,
                    60,
                    None,
                )
            };
        if let Some(s_req) = screen_req {
            if let Ok(mut ds) = disp_snap.lock() {
                ds.screen_req = Some(s_req);
            }
        }

        if let Some(want_pause) = pause_req {
            if want_pause && !paused {
                paused = true;
                if let Some(chain) = asic.as_mut() {
                    chain.hold_reset_low();
                }
                hr_window.reset();
                job_slots = Default::default();
                log::info!("Miner paused via API");
            } else if !want_pause && paused && !fault_latched {
                paused = false;
                hr_window.reset();
                stage1.reset_window();
                stage2.interrupt();
                if let Some(chain) = asic.as_mut() {
                    match chain.reset_and_init(base_freq_mhz.round() as u16) {
                        Ok(cnt) if cnt == 4 => {
                            detected_chips = cnt;
                            log::info!("BM1370 4/4 chips re-initialized on resume");
                        }
                        Ok(cnt) => {
                            detected_chips = cnt;
                            log::error!("BM1370 resume enumeration mismatch: detected {cnt}/4 chips");
                        }
                        Err(e) => {
                            detected_chips = 0;
                            log::error!("BM1370 resume reset_and_init failed: {e:?}");
                        }
                    }
                    unsafe {
                        let _ = esp_idf_svc::sys::esp_task_wdt_reset();
                    }
                    let offsets = stage2.offsets_mhz();
                    for (idx, &off) in offsets.iter().enumerate() {
                        if off.abs() >= 0.5 {
                            let _ = chain.set_chip_frequency(idx as u8, base_freq_mhz + off);
                        }
                    }
                }
                if stratum_connected {
                    if let Some(job) = latest_notify.as_ref() {
                        dispatch_work(
                            job,
                            &stratum_en1,
                            stratum_en2_size,
                            &mut extranonce2_counter,
                            &mut job_slots,
                            &mut next_slot,
                            &mut share_dedup,
                            asic.as_mut(),
                        );
                        last_work_dispatch = Instant::now();
                    }
                }
                log::info!("Miner resumed via API");
            }
        }

        if let Some((req_freq, req_mv)) = manual_req {
            if !fault_latched && !paused {
                let prev_f = base_freq_mhz;
                let prev_mv = target_vcore_mv;
                stage1.disable();
                stage2.reset();
                clear_tuner_memory_nvs(&nvs);
                apply_freq_and_vcore(
                    &mut asic,
                    &mut i2c,
                    &mut base_freq_mhz,
                    &mut target_vcore_mv,
                    req_freq,
                    req_mv,
                    &[0.0; 4],
                );
                hr_window.reset();
                log::info!(
                    "Manual tuning applied: {prev_f:.1}->{base_freq_mhz:.1} MHz @ {prev_mv}->{target_vcore_mv} mV"
                );
            }
        }

        if tuner_dirty {
            stage2.reset();
            clear_tuner_memory_nvs(&nvs);
            last_saved_mem = None;
            last_saved_offsets = [0.0; 4];
            if let Ok(g) = telemetry.lock() {
                if !g.tuner.enabled {
                    stage1.disable();
                } else if let (Some(ax), Some(val)) = (g.tuner.target_axis.as_deref(), g.tuner.target_value) {
                    let tgt = if ax == "hashrate" {
                        TuneTarget::Hashrate(val)
                    } else {
                        TuneTarget::Power(val)
                    };
                    stage1.enable_target(tgt);
                    stage1.set_continuous(g.tuner.continuous);
                } else {
                    stage1.enable_profile(TuneProfile::parse(&g.tuner.profile));
                    stage1.set_continuous(g.tuner.continuous);
                }
            }
            last_autotune_tick = Instant::now();
        }

        if pool_dirty {
            cfg = load_config_nvs(&nvs);
            stratum_connected = false;
            stratum_subscribed = false;
            stratum_en1.clear();
            latest_notify = None;
            job_slots = Default::default();
            stratum_session = stratum_session.wrapping_add(1);
            if wifi_connected && !is_ap_mode && !cfg.pool_host.is_empty() && !cfg.pool_user.is_empty() {
                let _ = stratum_cmd_tx.send(StratumCmd::Connect(cfg.clone()));
            } else {
                let _ = stratum_cmd_tx.send(StratumCmd::Disconnect);
            }
        }

        if wifi_ok
            && !is_ap_mode
            && last_wifi_check.elapsed() >= Duration::from_secs(WIFI_RECONNECT_INTERVAL_S)
        {
            last_wifi_check = Instant::now();
            if let Some(w) = wifi.as_mut() {
                let connected = w.is_connected().unwrap_or(false);
                if !connected {
                    if wifi_connected {
                        log::warn!(
                            "Wi-Fi STA link lost; dropping Stratum and triggering reconnect"
                        );
                    }
                    wifi_connected = false;
                    stratum_connected = false;
                    stratum_subscribed = false;
                    let _ = stratum_cmd_tx.send(StratumCmd::Disconnect);
                    let err = unsafe { esp_idf_svc::sys::esp_wifi_connect() };
                    if err != 0 {
                        log::debug!("esp_wifi_connect() returned {err}");
                    }
                } else if !wifi_connected {
                    if let Ok(ip_info) = w.wifi().sta_netif().get_ip_info() {
                        let new_ip = ip_info.ip.to_string();
                        if new_ip != "0.0.0.0" {
                            wifi_connected = true;
                            if new_ip != ip_addr {
                                ip_addr = new_ip;
                                if let Ok(mut guard) = telemetry.lock() {
                                    guard.ip_addr = ip_addr.clone();
                                }
                            }
                            if !cfg.pool_host.is_empty() && !cfg.pool_user.is_empty() {
                                let _ = stratum_cmd_tx.send(StratumCmd::Connect(cfg.clone()));
                            }
                            log::info!("Wi-Fi STA reconnected ({active_ssid}): {ip_addr}");
                        }
                    }
                }
            }
        }

        // Step non-blocking TMP451 mux state machine (one 50 ms step per loop tick) and poll I2C at ~4 Hz.
        if let Some(bus) = i2c.as_mut() {
            bus.step_temp_mux();
            if tick % SENSOR_POLL_TICKS == 0 {
                match bus.read_tps53647() {
                    Ok(tps) => {
                        tps_comm_failures = 0;
                        vin_v = tps.vin_v;
                        iin_a = tps.iin_a;
                        iout_a = tps.iout_a;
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
                    Err(e) => {
                        tps_comm_failures = tps_comm_failures.saturating_add(1);
                        // Keep the previous vr_temp_opt so a single transient I2C error does not
                        // trip vr_overtemp_or_invalid before the tps_comm_failures >= 3 streak limit.
                        log::warn!("TPS53647 read error ({e:?}) [streak={tps_comm_failures}]");
                    }
                }
                chip_temps = bus.asic_temps();
                fan_rpms = bus.read_fan_rpms();
            }
        }

        // Drain non-blocking Stratum JSON-RPC events from stratum_io thread.
        while let Ok(msg) = stratum_msg_rx.try_recv() {
            match msg {
                StratumMsg::Connected {
                    session_id,
                    auth_req_id: aid,
                    extranonce1,
                    extranonce2_size,
                } => {
                    stratum_session = session_id;
                    stratum_connected = true;
                    auth_req_id = aid;
                    stratum_en1 = extranonce1;
                    stratum_en2_size = extranonce2_size;
                    stratum_subscribed = false;
                    stratum_version_rolling = false;
                    latest_notify = None;
                    job_slots = Default::default();
                    share_dedup.clear_all();
                }
                StratumMsg::Disconnected { session_id } => {
                    if session_id == stratum_session {
                        stratum_connected = false;
                        stratum_subscribed = false;
                        stratum_en1.clear();
                    }
                }
                StratumMsg::Event {
                    session_id,
                    event,
                    extranonce1,
                    extranonce2_size,
                    version_rolling,
                } => {
                    if session_id != stratum_session || !stratum_connected {
                        continue;
                    }
                    stratum_en1 = extranonce1;
                    stratum_en2_size = extranonce2_size;
                    stratum_version_rolling = version_rolling;
                    match event {
                        StratumEvent::Subscribed { .. } => {
                            stratum_subscribed = true;
                            log::info!(
                                "Stratum subscribed: en1={} en2_size={}",
                                stratum_en1,
                                stratum_en2_size
                            );
                            if !fault_latched && !paused && stratum_connected {
                                if let Some(job) = latest_notify.as_ref() {
                                    dispatch_work(
                                        job,
                                        &stratum_en1,
                                        stratum_en2_size,
                                        &mut extranonce2_counter,
                                        &mut job_slots,
                                        &mut next_slot,
                                        &mut share_dedup,
                                        asic.as_mut(),
                                    );
                                    last_work_dispatch = Instant::now();
                                }
                            }
                        }
                        StratumEvent::Notify(job) => {
                            if job.clean_jobs {
                                job_slots = Default::default();
                                share_dedup.clear_all();
                            }
                            if stratum_connected
                                && !fault_latched
                                && !paused
                                && (stratum_subscribed || !stratum_en1.is_empty())
                            {
                                dispatch_work(
                                    &job,
                                    &stratum_en1,
                                    stratum_en2_size,
                                    &mut extranonce2_counter,
                                    &mut job_slots,
                                    &mut next_slot,
                                    &mut share_dedup,
                                    asic.as_mut(),
                                );
                                last_work_dispatch = Instant::now();
                            }
                            latest_notify = Some(job);
                        }
                        StratumEvent::SetDifficulty(diff) => {
                            if diff.is_finite() && diff > 0.0 {
                                current_diff = diff;
                                log::info!("Stratum difficulty set to {diff}");
                            }
                        }
                        StratumEvent::Response { id, accepted, error } => {
                            if accepted && id > auth_req_id {
                                shares_accepted = shares_accepted.saturating_add(1);
                            } else if !accepted && id > auth_req_id {
                                shares_rejected = shares_rejected.saturating_add(1);
                                let reason = extract_reject_reason(error.as_deref().unwrap_or("unknown"));
                                record_reject_reason(&mut reject_reasons, &reason);
                                log::warn!(
                                    "Stratum rejected share id={id}: {}",
                                    error.as_deref().unwrap_or("unknown")
                                );
                            }
                        }
                        StratumEvent::Raw(raw) => {
                            if raw.contains("\"version-rolling\"") {
                                log::info!("Stratum configure reply: {raw}");
                            }
                        }
                    }
                }
            }
        }

        if stratum_connected
            && !fault_latched
            && !paused
            && (stratum_subscribed || !stratum_en1.is_empty())
        {
            if last_work_dispatch.elapsed() >= Duration::from_secs(WORK_ROTATE_INTERVAL_S) {
                if let Some(job) = latest_notify.as_ref() {
                    dispatch_work(
                        job,
                        &stratum_en1,
                        stratum_en2_size,
                        &mut extranonce2_counter,
                        &mut job_slots,
                        &mut next_slot,
                        &mut share_dedup,
                        asic.as_mut(),
                    );
                    last_work_dispatch = Instant::now();
                }
            }
        }

        // Poll BM1370 nonces, verify share difficulty, update 120s sliding window, and submit shares.
        if !paused && !fault_latched {
            if let Some(chain) = asic.as_mut() {
                for _ in 0..MAX_NONCES_PER_TICK {
                    let Some(hit) = chain.poll_nonce() else {
                        break;
                    };
                    let chip_idx = (hit.chip_index as usize) & 3;
                    let slot_idx = ((hit.job_id >> 4) & 0x0F) as usize;
                    let Some(active) = job_slots[slot_idx].as_ref() else {
                        // Ignore stale in-flight nonce from a cleared job slot.
                        continue;
                    };
                    let full_version = active.version | ((hit.version_bits as u32) << 13);
                    let share_diff = header_difficulty(
                        full_version,
                        &active.prev_internal,
                        &active.merkle_internal,
                        active.ntime,
                        active.nbits,
                        hit.nonce,
                    );
                    if share_diff.is_finite() && share_diff >= 128.0 {
                        hr_window.record_valid(chip_idx);
                        chip_shares[chip_idx] = chip_shares[chip_idx].saturating_add(1);
                        if share_diff > best_diff {
                            best_diff = share_diff;
                        }
                        if share_diff >= current_diff && stratum_connected {
                            if !share_dedup.insert_if_new(slot_idx as u8, hit.version_bits, hit.nonce) {
                                continue;
                            }
                            let nonce_hex = format!("{:08x}", hit.nonce);
                            let vb_hex = if stratum_version_rolling || hit.version_bits != 0 {
                                Some(format!("{:08x}", (hit.version_bits as u32) << 13))
                            } else {
                                None
                            };
                            let _ = stratum_cmd_tx.send(StratumCmd::Submit {
                                session_id: stratum_session,
                                user: cfg.pool_user.clone(),
                                job_id: active.job.job_id.clone(),
                                en2_hex: active.en2_hex.clone(),
                                ntime: active.job.ntime.clone(),
                                nonce_hex,
                                vb_hex,
                            });
                        }
                    } else {
                        hr_window.record_error(chip_idx);
                        hw_errors = hw_errors.saturating_add(1);
                    }
                }
            }
        }

        // Commit 1-second slice to 120-second sliding-window estimator.
        if window_start.elapsed() >= Duration::from_secs(1) {
            if !paused {
                hr_window.commit_second();
            }
            window_start = Instant::now();
        }
        let chip_hashrates_ghs = hr_window.chip_ghs;
        let hashrate_ghs: f32 = hr_window.total_ghs();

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

        // Fail-closed thermal / power cutoff & dynamic fan curve (~4 Hz).
        let eff_ceiling_w = power_config_for_preset(preset).effective_ceiling_w(vin_v);
        if tick % SENSOR_POLL_TICKS == 0 {
            let warmup_done = start_time.elapsed().as_secs() >= 5;
            if !fault_latched {
                if let Some(reason) = evaluate_safety_cutoff(
                    warmup_done,
                    vin_v,
                    pin_w,
                    eff_ceiling_w,
                    vr_temp_opt,
                    &chip_temps,
                    tps_comm_failures,
                ) {
                    log::error!(
                        "SAFETY CUTOFF TRIGGERED ({reason}): pin={pin_w:.1}W ceiling={eff_ceiling_w:.1}W vin={vin_v:.2}V vr={vr_temp_opt:?}"
                    );
                    if let Some(chain) = asic.as_mut() {
                        chain.hold_reset_low();
                    }
                    if let Some(bus) = i2c.as_mut() {
                        bus.emergency_shutdown();
                    }
                    fault_latched = true;
                    fault_reason = Some(String::from(reason));
                }
            }
            let thermal_emergency = fault_latched
                || max_chip_temp_c.is_none_or(|t| !t.is_finite() || t >= 72.0)
                || vr_temp_opt.is_none_or(|v| !v.is_finite() || v >= 80.0);
            // EMC2302 ch1 = VR fan (>= 40%, follows VRM temp in Auto); ch2 = ASIC fan (closed-loop on target ASIC temp).
            if fan_auto && !thermal_emergency && last_fan_loop_tick.elapsed() >= Duration::from_secs(AUTOTUNE_INTERVAL_S) {
                last_fan_loop_tick = Instant::now();
                let (eff_target, eff_cap) = if stage1.is_enabled() {
                    let cap = stage1.temp_cap_c();
                    (fan_target_c.clamp(50.0, (cap - 1.5).max(50.0)), cap)
                } else {
                    (fan_target_c.clamp(50.0, 65.0), (fan_target_c.clamp(50.0, 65.0) + 4.0).clamp(58.0, 69.0))
                };
                let _ = asic_fan_loop.step(max_chip_temp_c, eff_target, eff_cap);
            }
            let (target_vr_fan, target_fan) = if thermal_emergency {
                asic_fan_loop.force_full();
                (100, 100)
            } else if !fan_auto {
                (
                    fan_vr_manual_pct.max(vr_fan_duty_pct(vr_temp_opt)).clamp(VR_FAN_MIN_PCT, 100),
                    fan_manual_pct.clamp(ASIC_FAN_MIN_PCT, 100),
                )
            } else {
                (
                    vr_fan_duty_pct(vr_temp_opt),
                    asic_fan_loop.duty_percent().clamp(ASIC_FAN_MIN_PCT, 100),
                )
            };
            if target_fan != fan_pct || target_vr_fan != vr_fan_pct {
                if let Some(bus) = i2c.as_mut() {
                    if bus.set_fan_duties(target_vr_fan, target_fan).is_ok() {
                        fan_pct = target_fan;
                        vr_fan_pct = target_vr_fan;
                    }
                } else {
                    fan_pct = target_fan;
                    vr_fan_pct = target_vr_fan;
                }
            }
        }

        // Embedded auto-tuner cycle (every 15 seconds when enabled and actively mining).
        let uptime_s = start_time.elapsed().as_secs();
        if last_autotune_tick.elapsed() >= Duration::from_secs(AUTOTUNE_INTERVAL_S) {
            last_autotune_tick = Instant::now();
            if !fault_latched && !paused && stratum_connected && latest_notify.is_some() && !is_ap_mode {
                let mut tuner_snap = telemetry.lock().ok().map(|g| g.tuner.clone());
                if let Some(mut tu) = tuner_snap.take() {
                    if tu.enabled {
                        let hr_ths = hashrate_ghs / 1000.0;
                        let max_t = max_chip_temp_c.unwrap_or(avg_chip_temp_c);
                        let vr_t = vr_temp_opt.unwrap_or(100.0);
                        stage1.set_power_ceiling(Some((eff_ceiling_w - 3.0).max(60.0)));
                        stage1.set_power_safety(Some((eff_ceiling_w - 1.5).max(60.0)));
                        stage1.set_continuous(tu.continuous);

                        let s1_metrics = Stage1Metrics {
                            asic_temp_c: max_t,
                            power_w: pin_w,
                            hashrate_ths: hr_ths,
                            frequency_mhz: base_freq_mhz,
                            core_voltage_mv: target_vcore_mv,
                            fan_auto: Some(fan_auto),
                            fail_rate_pct: Some(hr_window.board_err_pct),
                        };

                        if let Some(action) = stage1.evaluate(&s1_metrics) {
                            match action {
                                TuneAction::SetFrequency(next_f) => {
                                    let prev_f = base_freq_mhz;
                                    let clamped_f = next_f.clamp(MIN_BASE_FREQ_MHZ, MAX_BASE_FREQ_MHZ);
                                    if (clamped_f - prev_f).abs() >= 0.5 {
                                        stage2.interrupt();
                                        let offs = stage2.offsets_mhz();
                                        let cur_mv = target_vcore_mv;
                                        apply_freq_and_vcore(
                                            &mut asic,
                                            &mut i2c,
                                            &mut base_freq_mhz,
                                            &mut target_vcore_mv,
                                            clamped_f,
                                            cur_mv,
                                            &offs,
                                        );
                                        if (base_freq_mhz - prev_f).abs() >= 0.5 {
                                            hr_window.reset();
                                        }
                                    }
                                }
                                TuneAction::SetVoltage(next_mv) => {
                                    let prev_mv = target_vcore_mv;
                                    let clamped_mv = next_mv.clamp(MIN_VCORE_MV, MAX_VCORE_MV);
                                    if clamped_mv != prev_mv {
                                        stage2.interrupt();
                                        let offs = stage2.offsets_mhz();
                                        let cur_f = base_freq_mhz;
                                        apply_freq_and_vcore(
                                            &mut asic,
                                            &mut i2c,
                                            &mut base_freq_mhz,
                                            &mut target_vcore_mv,
                                            cur_f,
                                            clamped_mv,
                                            &offs,
                                        );
                                        if target_vcore_mv != prev_mv {
                                            if let Some(chain) = asic.as_mut() {
                                                for (idx, &off) in offs.iter().enumerate() {
                                                    let _ = chain.set_chip_frequency(
                                                        idx as u8,
                                                        (base_freq_mhz + off).clamp(MIN_BASE_FREQ_MHZ, 900.0),
                                                    );
                                                }
                                            }
                                            stage1.note_external_voltage(target_vcore_mv);
                                            hr_window.reset();
                                        }
                                    }
                                }
                                TuneAction::SetFanFull => asic_fan_loop.force_full(),
                                TuneAction::RestoreFanAuto => {
                                    asic_fan_loop.restore(max_chip_temp_c, stage1.temp_cap_c());
                                }
                                TuneAction::ReinitChain => {
                                    stage2.interrupt();
                                    if let Some(chain) = asic.as_mut() {
                                        let _ = chain.reset_and_init(base_freq_mhz.round() as u16);
                                        let offs = stage2.offsets_mhz();
                                        for (idx, &off) in offs.iter().enumerate() {
                                            if off.abs() >= 0.5 {
                                                let _ = chain.set_chip_frequency(
                                                    idx as u8,
                                                    (base_freq_mhz + off).clamp(MIN_BASE_FREQ_MHZ, 900.0),
                                                );
                                            }
                                        }
                                    }
                                    hr_window.reset();
                                }
                                TuneAction::RebootRecovery => {
                                    if uptime_s >= 300 {
                                        log::error!("AutoTuner: persistent warmup stall, rebooting");
                                        unsafe { esp_idf_svc::sys::esp_restart(); }
                                    }
                                }
                            }
                        }

                        tu.phase = String::from(stage1.phase().as_str());
                        let (avg_t, avg_n) = stage1.averaging_progress();
                        tu.avg_ticks = avg_t;
                        tu.avg_needed = avg_n;
                        if let Some((sp, eff)) = stage1.best_point() {
                            tu.best_freq_mhz = Some(sp.frequency_mhz);
                            tu.best_vcore_mv = Some(sp.core_voltage_mv);
                            tu.best_j_th = Some(eff);
                        }

                        // Stage-2 per-chip PLL optimization once Stage 1 is Locked, TMP451 is active, and all 4 die temps are valid.
                        let tmux_ok = i2c.as_ref().is_some_and(|b| b.is_using_tmp451());
                        if stage1.phase() == TunePhase::Locked && tu.per_chip_enabled && tmux_ok {
                            if let [Some(t0), Some(t1), Some(t2), Some(t3)] = chip_temps {
                                stage2.set_power_cap_w(stage1.power_cap_w());
                                stage2.set_chip_temp_cap_c((stage1.temp_cap_c() - 0.5).min(fan_target_c + 2.0));
                                stage2.set_goal(if tu.profile == "efficient" || tu.profile == "quiet" {
                                    Stage2Goal::Efficiency
                                } else {
                                    Stage2Goal::Hashrate
                                });
                                let old_offs = stage2.offsets_mhz();
                                let s2m = Stage2Metrics {
                                    chip_ghs: chip_hashrates_ghs,
                                    chip_fail_pct: hr_window.chip_err_pct,
                                    die_temp_c: [t0, t1, t2, t3],
                                    board_ths: hr_ths,
                                    board_w: pin_w,
                                    temp_max_c: max_t,
                                    vr_temp_c: vr_t,
                                };
                                if stage2.tick(&s2m) {
                                    let new_offs = stage2.offsets_mhz();
                                    for idx in 0..4 {
                                        if (new_offs[idx] - old_offs[idx]).abs() >= 0.5 {
                                            if let Some(chain) = asic.as_mut() {
                                                let _ = chain.set_chip_frequency(
                                                    idx as u8,
                                                    (base_freq_mhz + new_offs[idx]).clamp(MIN_BASE_FREQ_MHZ, 900.0),
                                                );
                                            }
                                        }
                                    }
                                }
                                tu.per_chip_phase = String::from(stage2.phase().as_str());
                                tu.per_chip_last_event = stage2.last_event().map(String::from);
                            }
                        } else {
                            stage2.interrupt();
                            tu.per_chip_phase = String::from(if tu.per_chip_enabled { "waiting" } else { "off" });
                        }

                        // Persist Stage-1 SearchMemory + Stage-2 committed offsets only when quantized setpoints change.
                        let cur_mem = stage1.memory();
                        let cur_comm = stage2.committed_offsets_mhz();
                        let mem_q = |m: Option<SearchMemory>| {
                            m.map(|x| (
                                (x.best.frequency_mhz * 4.0).round() as u16,
                                x.best.core_voltage_mv,
                                x.probe_floor_mv,
                                (x.probe_ceiling_mhz * 4.0).round() as u16,
                            ))
                        };
                        if mem_q(cur_mem) != mem_q(last_saved_mem) || cur_comm != last_saved_offsets {
                            save_tuner_memory_nvs(&nvs, &tu.profile, cur_mem, cur_comm);
                            last_saved_mem = cur_mem;
                            last_saved_offsets = cur_comm;
                        }

                        for ev in stage1.drain_events() {
                            tu.events.push(TunerLogEntry {
                                created_uptime_s: uptime_s,
                                frequency_mhz: ev.frequency_mhz,
                                core_voltage_mv: ev.core_voltage_mv,
                                power_w: ev.power_w,
                                hashrate_ths: ev.hashrate_ths,
                                efficiency_j_th: ev.efficiency_j_th.unwrap_or(999.0),
                                asic_temp_c: ev.asic_temp_c,
                                message: ev.message,
                            });
                            if tu.events.len() > MAX_TUNER_EVENTS {
                                let excess = tu.events.len() - MAX_TUNER_EVENTS;
                                tu.events.drain(0..excess);
                            }
                        }

                        if let Ok(mut guard) = telemetry.lock() {
                            if !guard.tuner.dirty {
                                guard.tuner = tu;
                            }
                        }
                    }
                }
            }
        }

        if let Ok(mut guard) = telemetry.lock() {
            guard.chip_hashrates_ghs = chip_hashrates_ghs;
            guard.chip_shares = chip_shares;
            guard.chip_offsets_mhz = stage2.offsets_mhz();
            guard.chip_error_pct = hr_window.chip_err_pct;
            guard.fail_rate_pct = hr_window.board_err_pct;
            guard.hw_errors = hw_errors;
            guard.chip_temps_c = chip_temps;
            guard.asic_temp_c = avg_chip_temp_c;
            guard.vr_temp_c = vr_temp_opt.unwrap_or(0.0);
            guard.vin_v = vin_v;
            guard.iin_a = iin_a;
            guard.iout_a = iout_a;
            guard.pin_w = pin_w;
            guard.vcore_mv = vcore_mv;
            guard.target_vcore_mv = target_vcore_mv;
            guard.chip_count = detected_chips;
            if fault_reason != last_fault_pushed {
                last_fault_pushed = fault_reason.clone();
                guard.fault_reason = last_fault_pushed.clone();
            }
            guard.freq_mhz = base_freq_mhz;
            guard.fan_rpm = fan_rpms;
            guard.fan_pct = fan_pct;
            guard.fan_vr_pct = vr_fan_pct;
            guard.paused = paused;
            guard.shares_accepted = shares_accepted;
            guard.shares_rejected = shares_rejected;
            guard.reject_reasons = reject_reasons.clone();
            guard.best_diff = best_diff;
            guard.pool_diff = current_diff;
            guard.uptime_s = uptime_s;
            guard.pool_connected = stratum_connected;
            guard.hashrate_ghs = hashrate_ghs;
            if push_series {
                mujina_esp32::hud_data::STACK_HWM_APP
                    .store(stack_hwm_bytes(), std::sync::atomic::Ordering::Relaxed);
                let (free_int_kb, min_int_kb, free_psram_kb) = read_heap_kb();
                guard.free_internal_kb = free_int_kb;
                guard.min_internal_kb = min_int_kb;
                guard.free_psram_kb = free_psram_kb;
                guard.series_ghs.push(hashrate_ghs);
                if guard.series_ghs.len() > 60 {
                    let excess = guard.series_ghs.len() - 60;
                    guard.series_ghs.drain(0..excess);
                }
            }
        }

        // Publish updated DisplaySnapshot to Core 1 lcd_ui thread at ~4 Hz.
        if tick % SENSOR_POLL_TICKS == 0 {
            let nbits = latest_notify.as_ref().map_or(0, |j| parse_hex_u32(&j.nbits));
            if let Some(hud) = telemetry.lock().ok().map(|g| hud_snapshot(&g, vr_temp_opt, nbits)) {
                disp_rev = disp_rev.wrapping_add(1);
                if let Ok(mut ds) = disp_snap.lock() {
                    ds.hud = hud;
                    ds.wifi_ssid = active_ssid.clone();
                    ds.ip_addr = ip_addr.clone();
                    ds.is_ap_mode = is_ap_mode;
                    ds.preset = String::from(preset);
                    ds.ui_theme = ui_theme;
                    ds.fan_rpm = fan_rpm;
                    ds.max_chip_temp_c = max_chip_temp_c;
                    ds.rev = disp_rev;
                }
            }
        }

        tick = tick.wrapping_add(1);
        // Pace to a fixed period: sleep only for what is left of the tick.
        let spent = loop_t0.elapsed();
        let budget = Duration::from_millis(LOOP_TICK_MS);
        thread::sleep(if spent < budget { budget - spent } else { Duration::from_millis(1) });
    }
}
