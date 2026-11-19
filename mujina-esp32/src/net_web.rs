//! ESP-IDF Wi-Fi, embedded HTTP API, and Stratum V1 client for NerdQX (ESP32-S3).

use std::fmt::Write as FmtWrite;
use std::io::{self, BufRead, BufReader, Write as IoWrite};
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use crate::captive_dns::build_captive_dns_reply;

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::http::server::{Configuration as HttpConfig, EspHttpServer};
use esp_idf_svc::http::Method;
use esp_idf_svc::io::{EspIOError, Write as EspWrite};
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use esp_idf_svc::sys::EspError;
use esp_idf_svc::wifi::{
    AccessPointConfiguration, AuthMethod, BlockingWifi, ClientConfiguration, Configuration,
    EspWifi,
};

use crate::lcd_hud::UiTheme;

/// Default fallback SoftAP SSID when no Wi-Fi credentials are configured.
pub const FALLBACK_AP_SSID: &str = "Mujina-NerdQX";

const NVS_NAMESPACE: &str = "mujina";
const DEFAULT_POOL_HOST: &str = "parasite.wtf";
const DEFAULT_POOL_PORT: u16 = 42069;
const DEFAULT_POOL_PASS: &str = "x";
const DEFAULT_UI_THEME: &str = "cyberpunk";
const AP_MODE_IP: &str = "192.168.71.1";

/// Persistent Wi-Fi, Stratum pool, and UI theme configuration stored in ESP-IDF NVS.
#[derive(Clone, Debug, Default)]
pub struct DeviceConfig {
    pub wifi_ssid: String,
    pub wifi_pass: String,
    pub pool_host: String,
    pub pool_port: u16,
    pub pool_user: String,
    pub pool_pass: String,
    pub ui_theme: String,
}

fn nvs_get_string(nvs: &EspNvs<NvsDefault>, key: &str) -> Option<String> {
    let mut buf = [0u8; 256];
    nvs.get_str(key, &mut buf).ok().flatten().map(str::to_owned)
}

/// Load [`DeviceConfig`] from the `"mujina"` NVS namespace, applying defaults
/// for unset pool fields (`parasite.wtf:42069`, password `"x"`) and UI theme (`"cyberpunk"`).
pub fn load_config_nvs(nvs: &EspDefaultNvsPartition) -> DeviceConfig {
    let default_cfg = DeviceConfig {
        wifi_ssid: String::new(),
        wifi_pass: String::new(),
        pool_host: String::from(DEFAULT_POOL_HOST),
        pool_port: DEFAULT_POOL_PORT,
        pool_user: String::new(),
        pool_pass: String::from(DEFAULT_POOL_PASS),
        ui_theme: String::from(DEFAULT_UI_THEME),
    };

    let Ok(store) = EspNvs::<NvsDefault>::new(nvs.clone(), NVS_NAMESPACE, false) else {
        return default_cfg;
    };

    let wifi_ssid = nvs_get_string(&store, "wifi_ssid").unwrap_or_default();
    let wifi_pass = nvs_get_string(&store, "wifi_pass").unwrap_or_default();
    let pool_host = nvs_get_string(&store, "pool_host")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| String::from(DEFAULT_POOL_HOST));
    let pool_port = store
        .get_u16("pool_port")
        .ok()
        .flatten()
        .filter(|&p| p != 0)
        .unwrap_or(DEFAULT_POOL_PORT);
    let pool_user = nvs_get_string(&store, "pool_user").unwrap_or_default();
    let pool_pass = nvs_get_string(&store, "pool_pass")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| String::from(DEFAULT_POOL_PASS));
    let ui_theme = nvs_get_string(&store, "ui_theme")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| String::from(DEFAULT_UI_THEME));

    DeviceConfig {
        wifi_ssid,
        wifi_pass,
        pool_host,
        pool_port,
        pool_user,
        pool_pass,
        ui_theme,
    }
}

/// Persist [`DeviceConfig`] into the `"mujina"` NVS namespace.
pub fn save_config_nvs(nvs: &EspDefaultNvsPartition, cfg: &DeviceConfig) -> Result<(), EspError> {
    let mut store = EspNvs::<NvsDefault>::new(nvs.clone(), NVS_NAMESPACE, true)?;
    store.set_str("wifi_ssid", &cfg.wifi_ssid)?;
    store.set_str("wifi_pass", &cfg.wifi_pass)?;
    store.set_str("pool_host", &cfg.pool_host)?;
    store.set_u16("pool_port", cfg.pool_port)?;
    store.set_str("pool_user", &cfg.pool_user)?;
    store.set_str("pool_pass", &cfg.pool_pass)?;
    let theme = if cfg.ui_theme.is_empty() {
        DEFAULT_UI_THEME
    } else {
        cfg.ui_theme.as_str()
    };
    store.set_str("ui_theme", theme)?;
    Ok(())
}

/// Live miner telemetry shared between the mining loop, HUD, and HTTP API.
#[derive(Debug, Clone)]
pub struct LiveTelemetry {
    pub hashrate_ghs: f32,
    pub chip_hashrates_ghs: [f32; 4],
    pub chip_temps_c: [Option<f32>; 4],
    pub vr_temp_c: f32,
    pub vin_v: f32,
    pub pin_w: f32,
    pub fan_rpm: [Option<u16>; 2],
    pub psu_preset: &'static str,
    pub psu_budget_w: f32,
    pub ip_addr: String,
    pub wifi_ssid: String,
    pub is_ap_mode: bool,
    pub shares_accepted: u64,
    pub ui_theme: UiTheme,
}

impl Default for LiveTelemetry {
    fn default() -> Self {
        Self {
            hashrate_ghs: 0.0,
            chip_hashrates_ghs: [0.0; 4],
            chip_temps_c: [None; 4],
            vr_temp_c: 0.0,
            vin_v: 0.0,
            pin_w: 0.0,
            fan_rpm: [None; 2],
            psu_preset: "stock",
            psu_budget_w: 144.0,
            ip_addr: String::from(AP_MODE_IP),
            wifi_ssid: String::from(FALLBACK_AP_SSID),
            is_ap_mode: true,
            shares_accepted: 0,
            ui_theme: UiTheme::Cyberpunk,
        }
    }
}

/// Thread-safe handle to [`LiveTelemetry`].
pub type SharedTelemetry = Arc<Mutex<LiveTelemetry>>;

/// Create a new [`SharedTelemetry`] initialized with defaults.
pub fn new_shared_telemetry() -> SharedTelemetry {
    Arc::new(Mutex::new(LiveTelemetry::default()))
}

/// Connect to Wi-Fi in STA mode using `ssid`/`password`, or fall back to SoftAP
/// (`Mujina-NerdQX`) if `ssid` is empty or STA connection fails.
///
/// Returns `(wifi_handle, ip_addr, is_ap_mode, active_ssid)`.
pub fn connect_wifi(
    modem: Modem,
    sysloop: EspSystemEventLoop,
    nvs: EspDefaultNvsPartition,
    ssid: &str,
    password: &str,
) -> Result<(BlockingWifi<EspWifi<'static>>, String, bool, String), EspError> {
    let esp_wifi = EspWifi::new(modem, sysloop.clone(), Some(nvs))?;
    let mut wifi = BlockingWifi::wrap(esp_wifi, sysloop)?;

    if !ssid.is_empty() {
        let auth_method = if password.is_empty() {
            AuthMethod::None
        } else {
            AuthMethod::WPA2Personal
        };
        let sta_cfg = ClientConfiguration {
            ssid: ssid.try_into().unwrap_or_default(),
            password: password.try_into().unwrap_or_default(),
            auth_method,
            ..Default::default()
        };
        wifi.set_configuration(&Configuration::Client(sta_cfg))?;
        wifi.start()?;
        match wifi.connect().and_then(|()| wifi.wait_netif_up()) {
            Ok(()) => {
                let ip = wifi.wifi().sta_netif().get_ip_info()?.ip.to_string();
                log::info!("Wi-Fi STA connected ({ssid}): {ip}");
                return Ok((wifi, ip, false, String::from(ssid)));
            }
            Err(e) => {
                log::warn!("Wi-Fi STA failed ({e:?}), falling back to AP {FALLBACK_AP_SSID}");
                let _ = wifi.stop();
            }
        }
    }

    let ap_cfg = AccessPointConfiguration {
        ssid: FALLBACK_AP_SSID.try_into().unwrap_or_default(),
        ssid_hidden: false,
        channel: 1,
        max_connections: 4,
        auth_method: AuthMethod::None,
        ..Default::default()
    };
    wifi.set_configuration(&Configuration::AccessPoint(ap_cfg))?;
    wifi.start()?;
    wifi.wait_netif_up()?;
    let ip = wifi.wifi().ap_netif().get_ip_info()?.ip.to_string();
    log::info!("Wi-Fi SoftAP active ({FALLBACK_AP_SSID}): {ip}");
    Ok((wifi, ip, true, String::from(FALLBACK_AP_SSID)))
}

/// Start a lightweight UDP port 53 DNS responder that resolves every `A`/`ANY` query
/// to `192.168.71.1` so phones trigger captive-portal popup automatically in SoftAP mode.
pub fn start_captive_dns_server() {
    let sock = match UdpSocket::bind("0.0.0.0:53") {
        Ok(s) => s,
        Err(e) => {
            log::warn!("Captive portal DNS failed to bind 0.0.0.0:53: {e:?}");
            return;
        }
    };
    log::info!("Captive portal DNS server listening on 0.0.0.0:53 -> {AP_MODE_IP}");

    let _ = std::thread::Builder::new()
        .name(String::from("captive_dns"))
        .stack_size(8192)
        .spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                let Ok((n, src)) = sock.recv_from(&mut buf) else {
                    continue;
                };
                if let Some(reply) = build_captive_dns_reply(&buf[..n], [192, 168, 71, 1]) {
                    let _ = sock.send_to(&reply, src);
                }
            }
        });
}

/// Start the embedded HTTP server exposing Mujina v0 API endpoints, setup provisioning,
/// captive portal probe handlers, and a compact status page.
pub fn start_http_server(
    telemetry: SharedTelemetry,
    nvs: EspDefaultNvsPartition,
) -> Result<EspHttpServer<'static>, EspError> {
    let http_cfg = HttpConfig {
        stack_size: 16384,
        max_uri_handlers: 24,
        uri_match_wildcard: true,
        ..Default::default()
    };
    let mut server = EspHttpServer::new(&http_cfg).map_err(|e| e.0)?;

    let t_miner = Arc::clone(&telemetry);
    server.fn_handler::<EspIOError, _>("/api/v0/miner", Method::Get, move |req| {
        let snap = t_miner
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let body = format_miner_json(&snap);
        let mut resp = req.into_response(
            200,
            Some("OK"),
            &[("Content-Type", "application/json")],
        )?;
        resp.write_all(body.as_bytes())?;
        Ok(())
    })?;

    let t_psu = Arc::clone(&telemetry);
    server.fn_handler::<EspIOError, _>("/api/v0/boards/nerdqx/psu", Method::Get, move |req| {
        let (preset, budget_w, vin_v, pin_w) = t_psu
            .lock()
            .map(|g| (g.psu_preset, g.psu_budget_w, g.vin_v, g.pin_w))
            .unwrap_or(("stock", 144.0, 0.0, 0.0));
        let body = format!(
            "{{\"board\":\"nerdqx\",\"preset\":\"{preset}\",\"budget_w\":{budget_w:.1},\"vin_v\":{vin_v:.2},\"pin_w\":{pin_w:.1}}}"
        );
        let mut resp = req.into_response(
            200,
            Some("OK"),
            &[("Content-Type", "application/json")],
        )?;
        resp.write_all(body.as_bytes())?;
        Ok(())
    })?;

    let t_display_get = Arc::clone(&telemetry);
    server.fn_handler::<EspIOError, _>("/api/v0/display", Method::Get, move |req| {
        let theme = t_display_get
            .lock()
            .map(|g| g.ui_theme)
            .unwrap_or_default();
        let body = format!("{{\"theme\":\"{}\"}}", theme.as_str());
        let mut resp = req.into_response(
            200,
            Some("OK"),
            &[("Content-Type", "application/json")],
        )?;
        resp.write_all(body.as_bytes())?;
        Ok(())
    })?;

    let t_display_patch = Arc::clone(&telemetry);
    let nvs_display = nvs.clone();
    server.fn_handler::<EspIOError, _>("/api/v0/display", Method::Patch, move |mut req| {
        let mut raw = Vec::with_capacity(256);
        let mut buf = [0u8; 256];
        while raw.len() < 1024 {
            match req.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let take = n.min(1024 - raw.len());
                    raw.extend_from_slice(&buf[..take]);
                }
                Err(e) => return Err(e),
            }
        }

        let body_str = String::from_utf8_lossy(&raw);
        let theme = match extract_json_string_field(&body_str, "\"theme\"") {
            Some(val) => UiTheme::parse(&val),
            None => {
                let mut resp = req.into_response(
                    400,
                    Some("Bad Request"),
                    &[("Content-Type", "application/json")],
                )?;
                resp.write_all(b"{\"error\":\"missing theme field\"}")?;
                return Ok(());
            }
        };

        if let Ok(mut guard) = t_display_patch.lock() {
            guard.ui_theme = theme;
        }
        let mut cfg = load_config_nvs(&nvs_display);
        cfg.ui_theme = String::from(theme.as_str());
        save_config_nvs(&nvs_display, &cfg)?;

        let body = format!("{{\"theme\":\"{}\"}}", theme.as_str());
        let mut resp = req.into_response(
            200,
            Some("OK"),
            &[("Content-Type", "application/json")],
        )?;
        resp.write_all(body.as_bytes())?;
        Ok(())
    })?;

    let nvs_setup = nvs.clone();
    server.fn_handler::<EspIOError, _>("/setup", Method::Get, move |req| {
        let cfg = load_config_nvs(&nvs_setup);
        let body = render_setup_html(&cfg);
        let mut resp = req.into_response(
            200,
            Some("OK"),
            &[("Content-Type", "text/html; charset=utf-8")],
        )?;
        resp.write_all(body.as_bytes())?;
        Ok(())
    })?;

    let nvs_post = nvs.clone();
    server.fn_handler::<EspIOError, _>("/api/v0/setup", Method::Post, move |mut req| {
        let mut raw = Vec::with_capacity(512);
        let mut buf = [0u8; 256];
        while raw.len() < 2048 {
            match req.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let take = n.min(2048 - raw.len());
                    raw.extend_from_slice(&buf[..take]);
                }
                Err(e) => return Err(e),
            }
        }

        let body_str = String::from_utf8_lossy(&raw);
        let cfg = parse_setup_form(&body_str, load_config_nvs(&nvs_post));
        save_config_nvs(&nvs_post, &cfg)?;

        let mut resp = req.into_response(
            200,
            Some("OK"),
            &[("Content-Type", "text/html; charset=utf-8")],
        )?;
        resp.write_all(
            b"<!doctype html><html><head><meta charset=\"utf-8\"><title>Mujina NerdQX</title></head>\
              <body style=\"font-family:monospace;background:#0a0e14;color:#e2e8f0;padding:24px\">\
              <h2>Saved! Rebooting NerdQX...</h2></body></html>",
        )?;

        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            esp_idf_svc::hal::reset::restart();
        });
        Ok(())
    })?;

    let t_root = Arc::clone(&telemetry);
    let nvs_root = nvs.clone();
    server.fn_handler::<EspIOError, _>("/", Method::Get, move |req| {
        let snap = t_root
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let body = if snap.is_ap_mode || snap.ip_addr == AP_MODE_IP {
            let cfg = load_config_nvs(&nvs_root);
            render_setup_html(&cfg)
        } else {
            format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><title>Mujina NerdQX</title></head>\
                 <body style=\"font-family:monospace;background:#0a0e14;color:#e2e8f0;padding:16px\">\
                 <h2>Mujina NerdQX</h2>\
                 <p>Hashrate: {:.1} GH/s | Power: {:.1} W ({:.2} V) | VR: {:.1} C | Shares: {}</p>\
                 <p>PSU: {} ({:.0} W) | IP: {}</p>\
                 <p><a style=\"color:#38bdf8\" href=\"/setup\">Wi-Fi &amp; Pool Setup</a> | \
                 <a style=\"color:#38bdf8\" href=\"/api/v0/miner\">/api/v0/miner</a> | \
                 <a style=\"color:#38bdf8\" href=\"/api/v0/boards/nerdqx/psu\">/api/v0/boards/nerdqx/psu</a></p>\
                 </body></html>",
                snap.hashrate_ghs,
                snap.pin_w,
                snap.vin_v,
                snap.vr_temp_c,
                snap.shares_accepted,
                snap.psu_preset,
                snap.psu_budget_w,
                snap.ip_addr,
            )
        };
        let mut resp = req.into_response(
            200,
            Some("OK"),
            &[("Content-Type", "text/html; charset=utf-8")],
        )?;
        resp.write_all(body.as_bytes())?;
        Ok(())
    })?;

    // Apple iOS / macOS captive portal probes -> serve setup HTML directly (200 OK)
    for path in ["/hotspot-detect.html", "/library/test/success.html"] {
        let nvs_probe = nvs.clone();
        server.fn_handler::<EspIOError, _>(path, Method::Get, move |req| {
            let cfg = load_config_nvs(&nvs_probe);
            let body = render_setup_html(&cfg);
            let mut resp = req.into_response(
                200,
                Some("OK"),
                &[
                    ("Content-Type", "text/html; charset=utf-8"),
                    ("Cache-Control", "no-store"),
                ],
            )?;
            resp.write_all(body.as_bytes())?;
            Ok(())
        })?;
    }

    // Android / Windows / Firefox captive portal probes -> 302 redirect to setup UI
    for path in [
        "/generate_204",
        "/gen_204",
        "/connecttest.txt",
        "/ncsi.txt",
        "/redirect",
        "/canonical.html",
        "/success.txt",
    ] {
        let nvs_probe = nvs.clone();
        server.fn_handler::<EspIOError, _>(path, Method::Get, move |req| {
            let cfg = load_config_nvs(&nvs_probe);
            let body = render_setup_html(&cfg);
            let mut resp = req.into_response(
                302,
                Some("Found"),
                &[
                    ("Location", "http://192.168.71.1/setup"),
                    ("Content-Type", "text/html; charset=utf-8"),
                    ("Cache-Control", "no-store"),
                ],
            )?;
            resp.write_all(body.as_bytes())?;
            Ok(())
        })?;
    }

    // Wildcard catch-all in SoftAP mode -> serve setup HTML for any arbitrary URL
    let t_wild = telemetry;
    let nvs_wild = nvs;
    server.fn_handler::<EspIOError, _>("/*", Method::Get, move |req| {
        let is_ap = t_wild
            .lock()
            .map(|g| g.is_ap_mode || g.ip_addr == AP_MODE_IP)
            .unwrap_or(true);
        if is_ap {
            let cfg = load_config_nvs(&nvs_wild);
            let body = render_setup_html(&cfg);
            let mut resp = req.into_response(
                200,
                Some("OK"),
                &[("Content-Type", "text/html; charset=utf-8")],
            )?;
            resp.write_all(body.as_bytes())?;
        } else {
            let mut resp = req.into_response(
                404,
                Some("Not Found"),
                &[("Content-Type", "text/plain")],
            )?;
            resp.write_all(b"Not Found")?;
        }
        Ok(())
    })?;

    Ok(server)
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_setup_html(cfg: &DeviceConfig) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Mujina NerdQX Setup</title>\
         <style>\
         body{{font-family:monospace;background:#0a0e14;color:#e2e8f0;margin:0;padding:24px}}\
         .card{{max-width:440px;margin:0 auto;background:#111827;border:1px solid #1f2937;border-radius:8px;padding:20px}}\
         h2{{margin:0 0 16px;color:#38bdf8}}\
         label{{display:block;margin:10px 0 4px;font-size:13px;color:#94a3b8}}\
         input{{width:100%;box-sizing:border-box;padding:8px 10px;background:#0a0e14;color:#e2e8f0;border:1px solid #334155;border-radius:4px;font-family:monospace}}\
         button{{margin-top:18px;width:100%;padding:10px;background:#0284c7;color:#fff;border:0;border-radius:4px;font-family:monospace;font-weight:bold;cursor:pointer}}\
         </style></head><body><div class=\"card\">\
         <h2>Mujina NerdQX Setup</h2>\
         <form method=\"POST\" action=\"/api/v0/setup\" enctype=\"application/x-www-form-urlencoded\">\
         <label for=\"wifi_ssid\">Wi-Fi SSID</label>\
         <input id=\"wifi_ssid\" name=\"wifi_ssid\" value=\"{}\" required>\
         <label for=\"wifi_pass\">Wi-Fi Password</label>\
         <input id=\"wifi_pass\" name=\"wifi_pass\" type=\"password\" value=\"{}\">\
         <label for=\"pool_host\">Pool Host</label>\
         <input id=\"pool_host\" name=\"pool_host\" value=\"{}\" required>\
         <label for=\"pool_port\">Pool Port</label>\
         <input id=\"pool_port\" name=\"pool_port\" type=\"number\" min=\"1\" max=\"65535\" value=\"{}\" required>\
         <label for=\"pool_user\">Pool User (BTC Address / Worker)</label>\
         <input id=\"pool_user\" name=\"pool_user\" value=\"{}\">\
         <label for=\"pool_pass\">Pool Password</label>\
         <input id=\"pool_pass\" name=\"pool_pass\" value=\"{}\">\
         <button type=\"submit\">Save &amp; Reboot</button>\
         </form></div></body></html>",
        html_escape(&cfg.wifi_ssid),
        html_escape(&cfg.wifi_pass),
        html_escape(&cfg.pool_host),
        cfg.pool_port,
        html_escape(&cfg.pool_user),
        html_escape(&cfg.pool_pass),
    )
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_setup_form(body: &str, mut cfg: DeviceConfig) -> DeviceConfig {
    for pair in body.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        };
        match k.as_str() {
            "wifi_ssid" => cfg.wifi_ssid = v,
            "wifi_pass" => cfg.wifi_pass = v,
            "pool_host" => {
                let trimmed = v.trim();
                cfg.pool_host = if trimmed.is_empty() {
                    String::from(DEFAULT_POOL_HOST)
                } else {
                    trimmed.to_owned()
                };
            }
            "pool_port" => {
                cfg.pool_port = v
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|&p| p != 0)
                    .unwrap_or(DEFAULT_POOL_PORT);
            }
            "pool_user" => cfg.pool_user = v.trim().to_owned(),
            "pool_pass" => {
                cfg.pool_pass = if v.is_empty() {
                    String::from(DEFAULT_POOL_PASS)
                } else {
                    v
                };
            }
            _ => {}
        }
    }
    cfg
}

fn fmt_opt_f32(v: Option<f32>) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{x:.1}"),
        _ => String::from("null"),
    }
}

fn fmt_opt_u16(v: Option<u16>) -> String {
    match v {
        Some(x) => x.to_string(),
        None => String::from("null"),
    }
}

fn format_miner_json(t: &LiveTelemetry) -> String {
    let mut s = String::with_capacity(320);
    let _ = write!(
        s,
        "{{\"board\":\"nerdqx\",\"hashrate_ghs\":{:.2},\
         \"chip_hashrates_ghs\":[{:.2},{:.2},{:.2},{:.2}],\
         \"chip_temps_c\":[{},{},{},{}],\
         \"vr_temp_c\":{:.1},\"vin_v\":{:.2},\"pin_w\":{:.1},\
         \"fan_rpm\":[{},{}],\
         \"psu_preset\":\"{}\",\"ip_addr\":\"{}\",\"shares_accepted\":{}}}",
        t.hashrate_ghs,
        t.chip_hashrates_ghs[0],
        t.chip_hashrates_ghs[1],
        t.chip_hashrates_ghs[2],
        t.chip_hashrates_ghs[3],
        fmt_opt_f32(t.chip_temps_c[0]),
        fmt_opt_f32(t.chip_temps_c[1]),
        fmt_opt_f32(t.chip_temps_c[2]),
        fmt_opt_f32(t.chip_temps_c[3]),
        t.vr_temp_c,
        t.vin_v,
        t.pin_w,
        fmt_opt_u16(t.fan_rpm[0]),
        fmt_opt_u16(t.fan_rpm[1]),
        t.psu_preset,
        t.ip_addr,
        t.shares_accepted,
    );
    s
}

/// Parsed Stratum V1 `mining.notify` job parameters.
#[derive(Debug, Clone)]
pub struct StratumJob {
    pub job_id: String,
    pub prevhash: String,
    pub coinb1: String,
    pub coinb2: String,
    pub version: String,
    pub nbits: String,
    pub ntime: String,
    pub clean_jobs: bool,
}

/// Incoming Stratum V1 message decoded from a JSON-RPC line.
#[derive(Debug, Clone)]
pub enum StratumEvent {
    Notify(StratumJob),
    SetDifficulty(f64),
    Response { id: u64, accepted: bool },
    Raw(String),
}

/// Minimal Stratum V1 TCP JSON-RPC line client.
pub struct StratumClient {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
    next_id: u64,
}

impl StratumClient {
    /// Connect to a Stratum V1 pool (`host:port`) with connect and read timeouts.
    pub fn connect(addr: &str, timeout: Duration) -> io::Result<Self> {
        let sock = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no socket address"))?;
        let stream = TcpStream::connect_timeout(&sock, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let reader = BufReader::new(stream.try_clone()?);
        Ok(Self {
            writer: stream,
            reader,
            next_id: 1,
        })
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn send_line(&mut self, line: &str) -> io::Result<()> {
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }

    /// Send `mining.subscribe` and return the JSON-RPC request ID.
    pub fn subscribe(&mut self, user_agent: &str) -> io::Result<u64> {
        let id = self.alloc_id();
        let msg = format!(
            "{{\"id\":{id},\"method\":\"mining.subscribe\",\"params\":[\"{user_agent}\"]}}"
        );
        self.send_line(&msg)?;
        Ok(id)
    }

    /// Send `mining.authorize` and return the JSON-RPC request ID.
    pub fn authorize(&mut self, worker: &str, password: &str) -> io::Result<u64> {
        let id = self.alloc_id();
        let msg = format!(
            "{{\"id\":{id},\"method\":\"mining.authorize\",\"params\":[\"{worker}\",\"{password}\"]}}"
        );
        self.send_line(&msg)?;
        Ok(id)
    }

    /// Send `mining.submit` and return the JSON-RPC request ID.
    pub fn submit(
        &mut self,
        worker: &str,
        job_id: &str,
        extranonce2: &str,
        ntime: &str,
        nonce: &str,
    ) -> io::Result<u64> {
        let id = self.alloc_id();
        let msg = format!(
            "{{\"id\":{id},\"method\":\"mining.submit\",\"params\":[\"{worker}\",\"{job_id}\",\"{extranonce2}\",\"{ntime}\",\"{nonce}\"]}}"
        );
        self.send_line(&msg)?;
        Ok(id)
    }

    /// Read and decode one JSON-RPC line. Returns `Ok(None)` on read timeout.
    pub fn poll_event(&mut self) -> io::Result<Option<StratumEvent>> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "stratum connection closed",
            )),
            Ok(_) => Ok(Some(parse_stratum_line(line.trim()))),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

fn parse_stratum_line(line: &str) -> StratumEvent {
    if line.contains("\"mining.notify\"") {
        if let Some(job) = parse_notify_job(line) {
            return StratumEvent::Notify(job);
        }
    } else if line.contains("\"mining.set_difficulty\"") {
        if let Some(params) = extract_bracket_slice(line, "\"params\"") {
            if let Ok(diff) = params.trim().parse::<f64>() {
                return StratumEvent::SetDifficulty(diff);
            }
        }
    } else if let Some(id) = extract_u64_field(line, "\"id\"") {
        let accepted = line.contains("\"result\":true") || line.contains("\"result\": true");
        return StratumEvent::Response { id, accepted };
    }
    StratumEvent::Raw(line.to_string())
}

fn extract_json_string_field(body: &str, key: &str) -> Option<String> {
    let idx = body.find(key)? + key.len();
    let rest = body[idx..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn extract_u64_field(line: &str, key: &str) -> Option<u64> {
    let idx = line.find(key)? + key.len();
    let rest = line[idx..].trim_start().strip_prefix(':')?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn extract_bracket_slice<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let idx = line.find(key)? + key.len();
    let start = line[idx..].find('[')? + idx + 1;
    let end = line[start..].rfind(']')? + start;
    Some(&line[start..end])
}

fn parse_notify_job(line: &str) -> Option<StratumJob> {
    let params = extract_bracket_slice(line, "\"params\"")?;
    let mut strings = Vec::with_capacity(8);
    let mut in_str = false;
    let mut depth = 0usize;
    let mut cur = String::new();

    for ch in params.chars() {
        match ch {
            '[' if !in_str => depth += 1,
            ']' if !in_str => depth = depth.saturating_sub(1),
            '"' if depth == 0 => {
                if in_str {
                    strings.push(core::mem::take(&mut cur));
                }
                in_str = !in_str;
            }
            c if in_str && depth == 0 => cur.push(c),
            _ => {}
        }
    }

    if strings.len() < 7 {
        return None;
    }

    let clean_jobs = params.trim_end().ends_with("true");
    Some(StratumJob {
        job_id: strings[0].clone(),
        prevhash: strings[1].clone(),
        coinb1: strings[2].clone(),
        coinb2: strings[3].clone(),
        version: strings[4].clone(),
        nbits: strings[5].clone(),
        ntime: strings[6].clone(),
        clean_jobs,
    })
}
