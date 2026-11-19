#![cfg(feature = "esp32s3")]
//! Nano 3S-styled 320x170 RGB565 HUD renderer using 4x-supersampled templates,
//! 8-bit anti-aliased TrueType bitmap fonts, and a Version 3-L QR renderer.

use crate::hw_pins::{LCD_HEIGHT, LCD_WIDTH};
use crate::lcd_driver::{fill_rect, rgb565};
use crate::hud_data::{
    fmt_diff, fmt_hms, fmt_usd, fmt_utc_clock, network_difficulty, pool_host, worker_name, HudData,
};
use crate::market::{blocks_to_halving, fmt_thousands};
use crate::lcd_hud::{
    CutoffDial, Rect, Screen, ScreenLayout, UiTheme, BOOT_SPLASH_LAYOUT, BUTTON_HINT, FOOTER_HEIGHT,
    PAGE_HEIGHT, PAGE_Y,
};
use crate::qr_code::QrMatrix;
use crate::ui_assets::{
    BG_HUD_CYBER, BG_HUD_MINIMAL, BG_HUD_PARASITE, BG_QR_CYBER, BG_QR_MINIMAL, BG_QR_PARASITE,
    BG_SPLASH_CYBER, BG_SPLASH_MINIMAL, BG_SPLASH_PARASITE,
};
use crate::ui_fonts::{
    UiFont, UiGlyph, FONT_BAHN_12, FONT_BAHN_24, FONT_COURIER_11, FONT_COURIER_22, FONT_COURIER_8,
    FONT_ORBITRON_11, FONT_ORBITRON_22, FONT_SEGOE_8, FONT_SPACE_8,
};

const FRAME_LEN: usize = (LCD_WIDTH as usize) * (LCD_HEIGHT as usize);

/// QR code payload mode shown on the Front Wi-Fi AP & QR screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QrMode {
    /// Standard Wi-Fi join payload: `WIFI:T:nopass;S:Mujina-NerdQX;;`
    WifiJoin,
    /// Direct browser setup / dashboard URL: `http://<ip>`
    DashboardUrl,
}

impl QrMode {
    pub const fn toggle(self) -> Self {
        match self {
            Self::WifiJoin => Self::DashboardUrl,
            Self::DashboardUrl => Self::WifiJoin,
        }
    }
}

struct ThemeStyle {
    splash_bg: &'static [u16; FRAME_LEN],
    hud_bg: &'static [u16; FRAME_LEN],
    qr_bg: &'static [u16; FRAME_LEN],
    font_hero: &'static UiFont,
    font_val: &'static UiFont,
    font_sm: &'static UiFont,
    text_primary: u16,
    text_muted: u16,
    primary: u16,
    secondary: u16,
    ok: u16,
    warn: u16,
    pill_bg: u16,
    /// Flat page background, card fill and card outline for the data screens.
    page_bg: u16,
    card_bg: u16,
    card_line: u16,
}

fn theme_style(theme: UiTheme) -> ThemeStyle {
    match theme {
        UiTheme::Cyberpunk => ThemeStyle {
            splash_bg: &BG_SPLASH_CYBER,
            hud_bg: &BG_HUD_CYBER,
            qr_bg: &BG_QR_CYBER,
            font_hero: &FONT_ORBITRON_22,
            font_val: &FONT_ORBITRON_11,
            font_sm: &FONT_SPACE_8,
            text_primary: rgb565(255, 255, 255),
            text_muted: rgb565(132, 162, 192),
            primary: rgb565(255, 176, 0),
            secondary: rgb565(0, 240, 255),
            ok: rgb565(27, 255, 156),
            warn: rgb565(255, 78, 78),
            pill_bg: rgb565(12, 24, 42),
            page_bg: rgb565(4, 8, 16),
            card_bg: rgb565(12, 24, 42),
            card_line: rgb565(0, 96, 110),
        },
        UiTheme::Minimal => ThemeStyle {
            splash_bg: &BG_SPLASH_MINIMAL,
            hud_bg: &BG_HUD_MINIMAL,
            qr_bg: &BG_QR_MINIMAL,
            font_hero: &FONT_BAHN_24,
            font_val: &FONT_BAHN_12,
            font_sm: &FONT_SEGOE_8,
            text_primary: rgb565(30, 41, 59),
            text_muted: rgb565(92, 111, 132),
            primary: rgb565(0, 102, 204),
            secondary: rgb565(16, 185, 129),
            ok: rgb565(16, 185, 129),
            warn: rgb565(239, 68, 68),
            pill_bg: rgb565(255, 255, 255),
            page_bg: rgb565(238, 242, 248),
            card_bg: rgb565(255, 255, 255),
            card_line: rgb565(203, 213, 225),
        },
        UiTheme::Parasite => ThemeStyle {
            splash_bg: &BG_SPLASH_PARASITE,
            hud_bg: &BG_HUD_PARASITE,
            qr_bg: &BG_QR_PARASITE,
            font_hero: &FONT_COURIER_22,
            font_val: &FONT_COURIER_11,
            font_sm: &FONT_COURIER_8,
            text_primary: rgb565(255, 255, 255),
            text_muted: rgb565(165, 165, 165),
            primary: rgb565(255, 255, 255),
            secondary: rgb565(255, 51, 51),
            ok: rgb565(255, 255, 255),
            warn: rgb565(255, 51, 51),
            pill_bg: rgb565(255, 255, 255),
            page_bg: rgb565(0, 0, 0),
            card_bg: rgb565(0, 0, 0),
            card_line: rgb565(120, 120, 120),
        },
    }
}

#[inline]
fn blend_pixel(bg_be: u16, fg_be: u16, alpha: u8) -> u16 {
    if alpha == 0 {
        return bg_be;
    }
    if alpha == 255 {
        return fg_be;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    let bg = bg_be.swap_bytes();
    let fg = fg_be.swap_bytes();

    let br = ((bg >> 11) & 0x1F) as u32;
    let bg_g = ((bg >> 5) & 0x3F) as u32;
    let bb = (bg & 0x1F) as u32;

    let fr = ((fg >> 11) & 0x1F) as u32;
    let fg_g = ((fg >> 5) & 0x3F) as u32;
    let fb_b = (fg & 0x1F) as u32;

    let r = (fr * a + br * inv + 127) / 255;
    let g = (fg_g * a + bg_g * inv + 127) / 255;
    let b = (fb_b * a + bb * inv + 127) / 255;

    let native = ((r as u16) << 11) | ((g as u16) << 5) | (b as u16);
    native.swap_bytes()
}

fn find_glyph(font: &UiFont, cp: u16) -> Option<&'static UiGlyph> {
    if let Ok(idx) = font.glyphs.binary_search_by_key(&cp, |g| g.codepoint) {
        return Some(&font.glyphs[idx]);
    }
    font.glyphs
        .iter()
        .find(|g| g.codepoint == cp)
        .or_else(|| font.glyphs.iter().find(|g| g.codepoint == b'?' as u16))
}

/// Measure pixel width of `text` rendered with `font`.
pub fn measure_aa_text(text: &str, font: &UiFont) -> i32 {
    let mut w = 0i32;
    for ch in text.chars() {
        if let Some(g) = find_glyph(font, ch as u16) {
            w += g.advance as i32;
        }
    }
    w
}

/// Draw anti-aliased 8-bit alpha text at top-left `(x, y)` over existing framebuffer pixels.
pub fn draw_aa_text(fb: &mut [u16], x: i32, y: i32, text: &str, font: &UiFont, color_be: u16) {
    let mut pen_x = x;
    for ch in text.chars() {
        let Some(g) = find_glyph(font, ch as u16) else {
            continue;
        };
        let gw = g.width as i32;
        let gh = g.height as i32;
        let gx0 = pen_x + g.x_off as i32;
        let gy0 = y + g.y_off as i32;
        let base_off = g.data_offset as usize;

        for row in 0..gh {
            let py = gy0 + row;
            if py < 0 || py >= LCD_HEIGHT as i32 {
                continue;
            }
            let fb_row = (py as usize) * (LCD_WIDTH as usize);
            let src_row = base_off + (row as usize) * (gw as usize);
            for col in 0..gw {
                let px = gx0 + col;
                if px < 0 || px >= LCD_WIDTH as i32 {
                    continue;
                }
                let a = font.bitmap[src_row + col as usize];
                if a > 4 {
                    let idx = fb_row + px as usize;
                    fb[idx] = blend_pixel(fb[idx], color_be, a);
                }
            }
        }
        pen_x += g.advance as i32;
    }
}

fn draw_rect_outline(fb: &mut [u16], r: Rect, color: u16) {
    let x = r.x as i32;
    let y = r.y as i32;
    let w = r.w as i32;
    let h = r.h as i32;
    fill_rect(fb, x, y, w, 1, color);
    fill_rect(fb, x, y + h - 1, w, 1, color);
    fill_rect(fb, x, y, 1, h, color);
    fill_rect(fb, x + w - 1, y, 1, h, color);
}

fn draw_arc_segment(
    fb: &mut [u16],
    cx: i32,
    cy: i32,
    r_inner: i32,
    r_outer: i32,
    start_deg: f32,
    sweep_deg: f32,
    color: u16,
    y_min: i32,
) {
    let r_in2 = r_inner * r_inner;
    let r_out2 = r_outer * r_outer;
    let y0 = (cy - r_outer).max(y_min);
    let y1 = (cy + r_outer).min(LCD_HEIGHT as i32 - 1);
    let x0 = (cx - r_outer).max(0);
    let x1 = (cx + r_outer).min(LCD_WIDTH as i32 - 1);
    let start = start_deg.rem_euclid(360.0);
    for y in y0..=y1 {
        let dy = y - cy;
        let dy2 = dy * dy;
        let base = (y as usize) * (LCD_WIDTH as usize);
        for x in x0..=x1 {
            let dx = x - cx;
            let d2 = dx * dx + dy2;
            if d2 >= r_in2 && d2 <= r_out2 {
                let mut ang = (dy as f32).atan2(dx as f32).to_degrees();
                if ang < 0.0 {
                    ang += 360.0;
                }
                let rel = (ang - start).rem_euclid(360.0);
                if rel <= sweep_deg {
                    fb[base + x as usize] = color;
                }
            }
        }
    }
}

/// Render the Nano 3S-styled 320x170 animated boot splash screen.
pub fn draw_boot_splash(fb: &mut [u16], frame: u32, total_frames: u32, theme: UiTheme) {
    let st = theme_style(theme);
    fb[..FRAME_LEN].copy_from_slice(st.splash_bg);

    let pb = BOOT_SPLASH_LAYOUT.progress_bar;
    let bar_y = (pb.y + 8).min(LCD_HEIGHT - 12);
    fill_rect(fb, pb.x as i32, bar_y as i32, pb.w as i32, pb.h as i32, st.text_muted);

    let denom = total_frames.max(1);
    let clamped = frame.min(denom);
    let fill_w = ((pb.w as u32) * clamped / denom) as i32;
    if fill_w > 0 {
        let fill_col = if theme == UiTheme::Parasite {
            st.secondary
        } else {
            st.primary
        };
        fill_rect(fb, pb.x as i32, bar_y as i32, fill_w, pb.h as i32, fill_col);
    }
}

/// Draw `MainHud` using the 4x-supersampled template background, animated dial arcs,
/// Wi-Fi AP/STA network name & IP in the header, and anti-aliased card values.
#[allow(clippy::too_many_arguments)]
pub fn draw_main_hud(
    fb: &mut [u16],
    hashrate_ghs: f32,
    chip_temp_c: Option<f32>,
    vr_temp_c: Option<f32>,
    eff_jth: Option<f32>,
    fan_rpm: Option<u16>,
    wifi_ssid: &str,
    is_ap_mode: bool,
    ip: &str,
    preset: &str,
    frame: u32,
    theme: UiTheme,
) {
    let st = theme_style(theme);
    fb[..FRAME_LEN].copy_from_slice(st.hud_bg);

    // Header right: show broadcast AP / connected SSID + IP + [QR] hint
    let hdr_info = if is_ap_mode {
        format!("AP: {wifi_ssid} • {ip} [QR]")
    } else {
        format!("{wifi_ssid} • {ip}")
    };
    let iw = measure_aa_text(&hdr_info, st.font_sm);
    let ix = (LCD_WIDTH as i32 - iw - 8).max(74);
    let hdr_col = if is_ap_mode {
        if theme == UiTheme::Parasite {
            st.secondary
        } else {
            st.primary
        }
    } else {
        st.text_muted
    };
    draw_aa_text(fb, ix, 6, &hdr_info, st.font_sm, hdr_col);

    // Preset pill next to brand if room remains
    let pw = (measure_aa_text(preset, st.font_sm) + 10).min(56);
    if 74 + pw + 4 < ix {
        let px = 72;
        fill_rect(fb, px, 4, pw, 14, st.pill_bg);
        draw_rect_outline(fb, Rect::new(px as u16, 4, pw as u16, 14), st.secondary);
        let p_fg = if theme == UiTheme::Parasite {
            rgb565(0, 0, 0)
        } else {
            st.text_primary
        };
        draw_aa_text(fb, px + 5, 6, preset, st.font_sm, p_fg);
    }

    // Animated sweeping arcs inside bottom-left CutoffDial::MAIN_HUD
    let dial = CutoffDial::MAIN_HUD;
    let cx = dial.cx as i32;
    let cy = dial.cy as i32;
    let sweep_start = ((frame * 4) % 360) as f32;
    draw_arc_segment(fb, cx, cy, 75, 83, sweep_start, 78.0, st.primary, 23);
    let inner_start = (360.0 - ((frame * 3) % 360) as f32).rem_euclid(360.0);
    draw_arc_segment(fb, cx, cy, 66, 70, inner_start, 56.0, st.secondary, 23);

    // Hero hashrate inside cutoff circle
    let (hr_val, hr_unit) = if hashrate_ghs >= 1000.0 {
        (format!("{:.2}", hashrate_ghs / 1000.0), "TH/S")
    } else {
        (format!("{:.0}", hashrate_ghs.max(0.0)), "GH/S")
    };
    let vw = measure_aa_text(&hr_val, st.font_hero);
    let vx = (cx - vw / 2).max(6);
    let vy = cy - 18;
    draw_aa_text(fb, vx, vy, &hr_val, st.font_hero, st.text_primary);
    let uw = measure_aa_text(hr_unit, st.font_sm);
    draw_aa_text(fb, (cx - uw / 2).max(6), cy + 12, hr_unit, st.font_sm, st.primary);

    // 4 Telemetry callout card values (cards + labels already drawn in BG_HUD_*)
    let cards = match Screen::MainHud.layout() {
        ScreenLayout::MainHud { callout_cards, .. } => callout_cards,
        _ => unreachable!(),
    };

    let chip_str = chip_temp_c
        .map(|t| format!("{t:.1}°C"))
        .unwrap_or_else(|| "---".to_string());
    let chip_col = match chip_temp_c {
        Some(t) if t >= 75.0 => st.warn,
        Some(t) if t >= 65.0 => st.primary,
        _ => st.text_primary,
    };

    let vr_str = vr_temp_c
        .map(|t| format!("{t:.1}°C"))
        .unwrap_or_else(|| "---".to_string());
    let vr_col = match vr_temp_c {
        Some(t) if t >= 95.0 => st.warn,
        _ => st.text_primary,
    };

    let eff_str = eff_jth
        .map(|e| format!("{e:.1} J/TH"))
        .unwrap_or_else(|| "---".to_string());

    let fan_str = fan_rpm
        .map(|r| format!("{r} RPM"))
        .unwrap_or_else(|| "---".to_string());

    let entries = [
        (cards[0], chip_str, chip_col),
        (cards[1], vr_str, vr_col),
        (cards[2], eff_str, st.text_primary),
        (cards[3], fan_str, st.text_primary),
    ];

    for (card, val, col) in entries {
        let w = measure_aa_text(&val, st.font_val);
        let x = card.right() as i32 - w - 8;
        let y = card.y as i32 + (card.h as i32 - 14) / 2;
        draw_aa_text(fb, x, y, &val, st.font_val, col);
    }
}

/// Render the Front Wi-Fi AP & Scannable QR Code screen styled in the active Nano 3S theme.
#[allow(clippy::too_many_arguments)]
pub fn draw_ap_qr_screen(
    fb: &mut [u16],
    qr: &QrMatrix,
    qr_mode: QrMode,
    wifi_ssid: &str,
    is_ap_mode: bool,
    ip: &str,
    chip_temp_c: Option<f32>,
    vr_temp_c: Option<f32>,
    theme: UiTheme,
) {
    let st = theme_style(theme);
    fb[..FRAME_LEN].copy_from_slice(st.qr_bg);

    // Header badge on top-right
    let hdr_status = if is_ap_mode {
        format!("AP BROADCASTING • {ip}")
    } else {
        format!("WLAN ONLINE • {ip}")
    };
    let hw = measure_aa_text(&hdr_status, st.font_sm);
    let hx = (LCD_WIDTH as i32 - hw - 8).max(88);
    draw_aa_text(
        fb,
        hx,
        6,
        &hdr_status,
        st.font_sm,
        if is_ap_mode { st.ok } else { st.text_muted },
    );

    // Left 29x29 QR code inside white quiet-zone box (x=13..137, y=32..156 -> 124x124)
    // 29 * 4 = 116 px centered with 4 px quiet margin on every side.
    let qr_x0 = 17i32;
    let qr_y0 = 36i32;
    let module_px = 4i32;
    let black = rgb565(0, 0, 0);
    for r in 0..qr.size() {
        for c in 0..qr.size() {
            if qr.get(r, c) {
                fill_rect(
                    fb,
                    qr_x0 + (c as i32) * module_px,
                    qr_y0 + (r as i32) * module_px,
                    module_px,
                    module_px,
                    black,
                );
            }
        }
    }

    // Right Info Panel (x=148..312, y=27..161)
    let ix = 156i32;
    let net_label = if is_ap_mode {
        "WIFI NETWORK (AP)"
    } else {
        "CONNECTED WIFI"
    };
    draw_aa_text(fb, ix, 34, net_label, st.font_sm, st.text_muted);
    draw_aa_text(fb, ix, 46, wifi_ssid, st.font_val, st.primary);

    draw_aa_text(fb, ix, 68, "SETUP / DASHBOARD URL", st.font_sm, st.text_muted);
    let url = format!("http://{ip}");
    draw_aa_text(fb, ix, 80, &url, st.font_sm, st.text_primary);

    // Mode pill: SCAN TO JOIN WIFI vs SCAN FOR DASHBOARD
    let mode_txt = match qr_mode {
        QrMode::WifiJoin => "SCAN: JOIN WIFI AP",
        QrMode::DashboardUrl => "SCAN: OPEN SETUP UI",
    };
    fill_rect(fb, ix, 100, 148, 17, st.pill_bg);
    draw_rect_outline(fb, Rect::new(ix as u16, 100, 148, 17), st.secondary);
    let m_fg = if theme == UiTheme::Parasite {
        rgb565(0, 0, 0)
    } else {
        st.secondary
    };
    draw_aa_text(fb, ix + 8, 104, mode_txt, st.font_sm, m_fg);

    // Live safety temps + front button guide
    let t_str = match (chip_temp_c, vr_temp_c) {
        (Some(c), Some(v)) => format!("ASIC {c:.0}°C • VR {v:.0}°C"),
        (Some(c), None) => format!("ASIC {c:.0}°C"),
        _ => String::from("SENSORS READY"),
    };
    draw_aa_text(fb, ix, 126, &t_str, st.font_sm, st.ok);
    draw_aa_text(fb, ix, 143, BUTTON_HINT, st.font_sm, st.text_muted);
}

fn fit_text(text: &str, font: &UiFont, max_w: i32) -> String {
    let mut out = String::from(text);
    while measure_aa_text(&out, font) > max_w && out.pop().is_some() {}
    out
}

fn draw_card(fb: &mut [u16], st: &ThemeStyle, r: Rect) {
    fill_rect(fb, r.x as i32, r.y as i32, r.w as i32, r.h as i32, st.card_bg);
    draw_rect_outline(fb, r, st.card_line);
}

/// Horizontal progress bar: outlined track plus `frac` (0..=1) fill.
fn draw_bar(fb: &mut [u16], st: &ThemeStyle, r: Rect, frac: f32, color: u16, frame: u32) {
    fill_rect(fb, r.x as i32, r.y as i32, r.w as i32, r.h as i32, st.card_line);
    let f = if frac.is_finite() { frac.clamp(0.0, 1.0) } else { 0.0 };
    let w = (r.w as f32 * f) as i32;
    if w > 0 {
        fill_rect(fb, r.x as i32, r.y as i32, w, r.h as i32, color);
        // Bright glint sliding along the filled part, like the Nano 3S dial sweeps.
        let glint = 6;
        let gx = ((frame as i32 * 3) % (w + glint)) - glint;
        let x0 = gx.max(0);
        let x1 = (gx + glint).min(w);
        if x1 > x0 {
            fill_rect(fb, r.x as i32 + x0, r.y as i32, x1 - x0, r.h as i32, st.text_primary);
        }
    }
}

fn temp_color(st: &ThemeStyle, t: Option<f32>) -> u16 {
    match t {
        Some(t) if t >= 75.0 => st.warn,
        Some(t) if t >= 65.0 => st.primary,
        _ => st.text_primary,
    }
}

fn temp_text(t: Option<f32>) -> String {
    t.map_or_else(|| String::from("---"), |t| format!("{t:.1}°C"))
}

/// Start a data screen: themed header from the HUD template, flat page body, screen title.
fn begin_page(fb: &mut [u16], st: &ThemeStyle, title: &str, frame: u32) {
    fb[..FRAME_LEN].copy_from_slice(st.hud_bg);
    fill_rect(fb, 0, PAGE_Y as i32, LCD_WIDTH as i32, PAGE_HEIGHT as i32, st.page_bg);
    let w = measure_aa_text(title, st.font_sm);
    let tx = (LCD_WIDTH as i32 - w - 8).max(86);
    draw_aa_text(fb, tx, 6, title, st.font_sm, st.primary);
    // Header activity ring: two counter-rotating arcs.
    let (cx, cy) = (tx - 12, 11);
    draw_arc_segment(fb, cx, cy, 5, 8, ((frame * 14) % 360) as f32, 100.0, st.primary, 0);
    draw_arc_segment(fb, cx, cy, 2, 4, (360 - (frame * 9) % 360) as f32, 130.0, st.secondary, 0);
}

/// `ChipDieGrid`: one card per BM1370 with die temp, hashrate, clock offset, error rate and load bar.
pub fn draw_chip_grid(fb: &mut [u16], d: &HudData, frame: u32, theme: UiTheme) {
    let st = theme_style(theme);
    begin_page(fb, &st, "CHIP DIES", frame);
    let (cards, bars) = match Screen::ChipDieGrid.layout() {
        ScreenLayout::ChipDieGrid { cards, load_bars } => (cards, load_bars),
        _ => unreachable!(),
    };
    let top = d.chip_hashrates_ghs.iter().cloned().fold(1.0f32, f32::max);
    for i in 0..4 {
        let c = cards[i];
        draw_card(fb, &st, c);
        let x = c.x as i32 + 7;
        let y = c.y as i32;
        draw_aa_text(fb, x, y + 6, &format!("CHIP {}", i + 1), st.font_sm, st.text_muted);
        let t = d.chip_temps_c[i];
        draw_aa_text(fb, x, y + 22, &temp_text(t), st.font_val, temp_color(&st, t));
        let hr = d.chip_hashrates_ghs[i];
        draw_aa_text(fb, x, y + 48, &format!("{:.2}", hr / 1000.0), st.font_val, st.primary);
        draw_aa_text(fb, x, y + 64, "TH/S", st.font_sm, st.text_muted);
        draw_aa_text(fb, x, y + 80, &format!("{:+.0} MHz", d.chip_offsets_mhz[i]), st.font_sm, st.text_primary);
        let err = d.chip_error_pct[i];
        let err_col = if err > 2.0 { st.warn } else { st.ok };
        draw_aa_text(fb, x, y + 96, &format!("ERR {err:.1}%"), st.font_sm, err_col);
        draw_bar(fb, &st, bars[i], hr / top, st.secondary, frame.wrapping_add(i as u32 * 7));
    }
    draw_page_dots(fb, Screen::ChipDieGrid, theme);
}

/// `TunerPsu`: left PSU/power card with budget bar, right auto-tuner card.
pub fn draw_tuner_psu(fb: &mut [u16], d: &HudData, frame: u32, theme: UiTheme) {
    let st = theme_style(theme);
    begin_page(fb, &st, "POWER / TUNER", frame);
    let (psu, bar, tuner) = match Screen::TunerPsu.layout() {
        ScreenLayout::TunerPsu { psu_card, power_bar, tuner_card } => (psu_card, power_bar, tuner_card),
        _ => unreachable!(),
    };
    draw_card(fb, &st, psu);
    let x = psu.x as i32 + 8;
    let y = psu.y as i32;
    draw_aa_text(fb, x, y + 6, &format!("PSU TIER {}", d.psu_tier), st.font_sm, st.text_muted);
    draw_aa_text(fb, x, y + 24, &format!("{:.0} W", d.pin_w), st.font_hero, st.text_primary);
    draw_aa_text(fb, x, y + 58, &format!("of {:.0} W budget", d.budget_w), st.font_sm, st.text_muted);
    let frac = if d.budget_w > 0.0 { d.pin_w / d.budget_w } else { 0.0 };
    let bar_col = if frac >= 0.95 { st.warn } else { st.ok };
    draw_bar(fb, &st, bar, frac, bar_col, frame);
    draw_aa_text(fb, x, y + 100, &format!("{:.2} V  {:.1} A", d.vin_v, d.iin_a), st.font_val, st.primary);
    draw_aa_text(fb, x, y + 118, &format!("CORE {} mV", d.vcore_mv), st.font_sm, st.text_muted);

    draw_card(fb, &st, tuner);
    let tx = tuner.x as i32 + 8;
    let ty = tuner.y as i32;
    let max_w = tuner.w as i32 - 16;
    draw_aa_text(fb, tx, ty + 6, "AUTO TUNER", st.font_sm, st.text_muted);
    let profile = d.profile.replace('_', " ").to_uppercase();
    draw_aa_text(fb, tx, ty + 22, &fit_text(&profile, st.font_val, max_w), st.font_val, st.primary);
    draw_aa_text(fb, tx, ty + 42, &fit_text(&d.phase.to_uppercase(), st.font_sm, max_w), st.font_sm, st.ok);
    draw_aa_text(fb, tx, ty + 60, &format!("{:.0} MHz", d.freq_mhz), st.font_val, st.text_primary);
    let eff = d.eff_jth.map_or_else(|| String::from("--- J/TH"), |e| format!("{e:.1} J/TH"));
    draw_aa_text(fb, tx, ty + 82, &eff, st.font_sm, st.text_primary);
    draw_aa_text(fb, tx, ty + 98, &format!("ASIC FAN {}%", d.fan_asic_pct), st.font_sm, st.text_muted);
    draw_aa_text(fb, tx, ty + 114, &format!("VR FAN {}%  VR {}", d.fan_vr_pct, temp_text(d.vr_temp_c)), st.font_sm, st.text_muted);
    draw_page_dots(fb, Screen::TunerPsu, theme);
}

/// `PoolShares`: accepted/rejected/best summary and pool, worker and difficulty rows.
pub fn draw_pool_shares(fb: &mut [u16], d: &HudData, frame: u32, theme: UiTheme) {
    let st = theme_style(theme);
    begin_page(fb, &st, "POOL / SHARES", frame);
    let (summary, rows) = match Screen::PoolShares.layout() {
        ScreenLayout::PoolShares { summary_bar, rows } => (summary_bar, rows),
        _ => unreachable!(),
    };
    draw_card(fb, &st, summary);
    let sy = summary.y as i32 + (summary.h as i32 - 12) / 2;
    let rej_col = if d.shares_rejected > 0 { st.warn } else { st.text_primary };
    draw_aa_text(fb, summary.x as i32 + 8, sy, &format!("ACC {}", d.shares_accepted), st.font_val, st.ok);
    draw_aa_text(fb, summary.x as i32 + 104, sy, &format!("REJ {}", d.shares_rejected), st.font_val, rej_col);
    draw_aa_text(fb, summary.x as i32 + 190, sy, &format!("BEST {}", fmt_diff(d.best_diff)), st.font_val, st.primary);

    let status = if d.pool_connected { ("ONLINE", st.ok) } else { ("OFFLINE", st.warn) };
    let items = [
        ("POOL", pool_host(&d.pool_url).to_string()),
        ("WORKER", worker_name(&d.pool_user).to_string()),
        ("DIFFICULTY", format!("POOL {}  NET {}  ERR {}", fmt_diff(d.pool_diff), fmt_diff(network_difficulty(d.net_nbits)), d.hw_errors)),
    ];
    for (i, (label, value)) in items.iter().enumerate() {
        let r = rows[i];
        draw_card(fb, &st, r);
        draw_aa_text(fb, r.x as i32 + 8, r.y as i32 + 4, label, st.font_sm, st.text_muted);
        draw_aa_text(fb, r.x as i32 + 8, r.y as i32 + 15, &fit_text(value, st.font_val, r.w as i32 - 90), st.font_val, st.text_primary);
        if i == 0 {
            let w = measure_aa_text(status.0, st.font_sm);
            draw_aa_text(fb, r.right() as i32 - w - 8, r.y as i32 + 4, status.0, st.font_sm, status.1);
        }
    }
    draw_page_dots(fb, Screen::PoolShares, theme);
}

/// `ClockBtc`: animated radar dial with the UTC clock (uptime until SNTP sets the time),
/// Bitcoin block height with halving countdown, and BTC/USD price.
pub fn draw_clock(fb: &mut [u16], d: &HudData, frame: u32, theme: UiTheme) {
    let st = theme_style(theme);
    begin_page(fb, &st, "CLOCK / BTC", frame);
    let (clock, sec, left, right) = match Screen::ClockBtc.layout() {
        ScreenLayout::ClockBtc { clock_box, sec_bar, left_card, right_card } => {
            (clock_box, sec_bar, left_card, right_card)
        }
        _ => unreachable!(),
    };
    draw_card(fb, &st, clock);

    // Radar dial (Nano 3S style concentric sweeps) on the left of the clock box.
    let (cx, cy) = (clock.x as i32 + 38, clock.y as i32 + clock.h as i32 / 2);
    let clip = clock.y as i32 + 1;
    let secs = d.utc_s.map_or(d.uptime_s % 60, |u| u % 60);
    draw_arc_segment(fb, cx, cy, 31, 34, 0.0, 360.0, st.card_line, clip);
    draw_arc_segment(fb, cx, cy, 31, 34, 270.0, (secs as f32 + 1.0) * 6.0, st.ok, clip);
    draw_arc_segment(fb, cx, cy, 24, 28, ((frame * 5) % 360) as f32, 80.0, st.primary, clip);
    draw_arc_segment(fb, cx, cy, 17, 20, (360 - (frame * 8) % 360) as f32, 60.0, st.secondary, clip);
    let bw = measure_aa_text("BTC", st.font_sm);
    draw_aa_text(fb, cx - bw / 2, cy - 5, "BTC", st.font_sm, st.primary);

    let text_x = clock.x as i32 + 84;
    let (hm, ss, label) = match d.utc_s {
        Some(u) => {
            let (hm, ss) = fmt_utc_clock(u);
            (hm, ss, "UTC")
        }
        None => {
            let t = fmt_hms(d.uptime_s);
            (t[..5].to_string(), t[6..].to_string(), "UPTIME")
        }
    };
    draw_aa_text(fb, text_x, clock.y as i32 + 14, &hm, st.font_hero, st.text_primary);
    let hw = measure_aa_text(&hm, st.font_hero);
    draw_aa_text(fb, text_x + hw + 6, clock.y as i32 + 26, &format!(":{ss}"), st.font_val, st.primary);
    draw_aa_text(fb, text_x, clock.y as i32 + 48, label, st.font_sm, st.text_muted);
    let blink = (frame / 5) % 2 == 0;
    let hr_txt = format!("{:.2} TH/S", d.hashrate_ghs / 1000.0);
    let hrw = measure_aa_text(&hr_txt, st.font_sm);
    let hr_col = if blink { st.ok } else { st.text_muted };
    draw_aa_text(fb, clock.right() as i32 - hrw - 10, clock.y as i32 + 48, &hr_txt, st.font_sm, hr_col);

    draw_bar(fb, &st, sec, secs as f32 / 59.0, st.primary, frame);

    // Block height + halving countdown.
    draw_card(fb, &st, left);
    draw_aa_text(fb, left.x as i32 + 8, left.y as i32 + 2, "BLOCK HEIGHT", st.font_sm, st.text_muted);
    let (height, sub) = match d.btc_height {
        Some(h) => (
            fmt_thousands(h as u64),
            format!("HALVING IN {}", fmt_thousands(blocks_to_halving(h) as u64)),
        ),
        None => (String::from("---"), String::from("WAITING FOR NETWORK")),
    };
    let inner_w = left.w as i32 - 16;
    draw_aa_text(fb, left.x as i32 + 8, left.y as i32 + 13, &fit_text(&height, st.font_hero, inner_w), st.font_hero, st.primary);
    draw_aa_text(fb, left.x as i32 + 8, left.y as i32 + 35, &fit_text(&sub, st.font_sm, inner_w), st.font_sm, st.text_muted);

    // BTC / USD price.
    draw_card(fb, &st, right);
    draw_aa_text(fb, right.x as i32 + 8, right.y as i32 + 2, "BTC / USD", st.font_sm, st.text_muted);
    let price = fmt_usd(d.btc_price_usd);
    draw_aa_text(fb, right.x as i32 + 8, right.y as i32 + 13, &fit_text(&price, st.font_hero, inner_w), st.font_hero, st.ok);
    let psub = if d.btc_price_usd.is_some() { "COINGECKO" } else { "WAITING FOR NETWORK" };
    draw_aa_text(fb, right.x as i32 + 8, right.y as i32 + 35, psub, st.font_sm, st.text_muted);
    draw_page_dots(fb, Screen::ClockBtc, theme);
}

/// Page position dots in the footer strip: one per screen, current one filled.
pub fn draw_page_dots(fb: &mut [u16], current: Screen, theme: UiTheme) {
    let st = theme_style(theme);
    let n = Screen::ALL.len() as i32;
    let gap = 10;
    let x0 = (LCD_WIDTH as i32 - (n - 1) * gap) / 2;
    let y = (LCD_HEIGHT - FOOTER_HEIGHT) as i32 + 3;
    for (i, s) in Screen::ALL.iter().enumerate() {
        let (size, col) = if *s == current { (4, st.primary) } else { (2, st.text_muted) };
        fill_rect(fb, x0 + i as i32 * gap - size / 2, y + (4 - size) / 2, size, size, col);
    }
}
