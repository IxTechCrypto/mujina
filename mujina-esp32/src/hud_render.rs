#![cfg(feature = "esp32s3")]
//! Zero-dependency RGB565 software HUD renderer for the 320x170 LilyGO T-Display-S3.

use crate::hw_pins::{LCD_HEIGHT, LCD_WIDTH};
use crate::lcd_driver::{draw_ring, fill_rect, rgb565};
use crate::lcd_hud::{
    CutoffDial, Rect, Screen, ScreenLayout, UiTheme, BOOT_SPLASH_LAYOUT, HEADER_HEIGHT,
    SCREEN_BOUNDS,
};

/// Color palette for a [`UiTheme`] (RGB565).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemePalette {
    pub bg: u16,
    pub header_bg: u16,
    pub card_bg: u16,
    pub border: u16,
    pub ring_track: u16,
    pub trace: u16,
    pub text_primary: u16,
    pub text_muted: u16,
    pub primary: u16,
    pub primary_dim: u16,
    pub secondary: u16,
    pub secondary_dim: u16,
    pub ok: u16,
    pub warn: u16,
    pub eye_alt: u16,
    pub screen_border: Option<u16>,
}

impl ThemePalette {
    /// Resolve the RGB565 palette for a given [`UiTheme`], matching Nano 3S `driver.c`.
    pub const fn for_theme(theme: UiTheme) -> Self {
        match theme {
            UiTheme::Cyberpunk => Self {
                bg: rgb565(5, 6, 12),            // #05060C
                header_bg: rgb565(15, 21, 30),   // #0F151E
                card_bg: rgb565(18, 26, 38),     // #121A26
                border: rgb565(36, 50, 68),
                ring_track: rgb565(26, 36, 52),
                trace: rgb565(56, 86, 114),
                text_primary: rgb565(240, 245, 250),
                text_muted: rgb565(132, 152, 174),
                primary: rgb565(255, 176, 32),   // #FFB020 amber
                primary_dim: rgb565(140, 92, 20),
                secondary: rgb565(56, 214, 240), // #38D6F0 cyan
                secondary_dim: rgb565(24, 96, 118),
                ok: rgb565(64, 224, 136),        // #40E088 green
                warn: rgb565(245, 78, 78),       // #F54E4E red
                eye_alt: rgb565(255, 212, 96),
                screen_border: None,
            },
            UiTheme::Minimal => Self {
                bg: rgb565(242, 244, 248),       // #F2F4F8
                header_bg: rgb565(229, 233, 240),// #E5E9F0
                card_bg: rgb565(255, 255, 255),  // #FFFFFF
                border: rgb565(203, 213, 225),   // #CBD5E1
                ring_track: rgb565(216, 224, 234),
                trace: rgb565(148, 163, 184),
                text_primary: rgb565(15, 23, 42),// #0F172A
                text_muted: rgb565(100, 116, 139),
                primary: rgb565(37, 99, 235),    // #2563EB royal blue
                primary_dim: rgb565(191, 219, 254),
                secondary: rgb565(16, 185, 129), // #10B981 mint
                secondary_dim: rgb565(209, 250, 229),
                ok: rgb565(16, 185, 129),        // #10B981 mint
                warn: rgb565(239, 68, 68),       // #EF4444 coral
                eye_alt: rgb565(96, 165, 250),
                screen_border: None,
            },
            UiTheme::Parasite => Self {
                bg: rgb565(0, 0, 0),             // #000000
                header_bg: rgb565(0, 0, 0),      // #000000
                card_bg: rgb565(10, 10, 10),     // #0A0A0A
                border: rgb565(255, 255, 255),   // #FFFFFF 1 px crisp border
                ring_track: rgb565(32, 32, 32),
                trace: rgb565(156, 163, 175),    // #9CA3AF
                text_primary: rgb565(255, 255, 255), // #FFFFFF
                text_muted: rgb565(156, 163, 175),   // #9CA3AF
                primary: rgb565(255, 255, 255),  // #FFFFFF
                primary_dim: rgb565(64, 64, 64),
                secondary: rgb565(255, 42, 42),  // #FF2A2A accent red
                secondary_dim: rgb565(48, 8, 8),
                ok: rgb565(255, 255, 255),       // #FFFFFF
                warn: rgb565(255, 42, 42),       // #FF2A2A
                eye_alt: rgb565(255, 42, 42),
                screen_border: Some(rgb565(255, 255, 255)),
            },
        }
    }
}

// Raccoon emblem colors
const FUR_LIGHT: u16 = rgb565(186, 196, 208);
const FUR_MID: u16 = rgb565(116, 128, 144);
const MASK_DARK: u16 = rgb565(24, 30, 40);
const NOSE_DARK: u16 = rgb565(12, 16, 22);
const SNOUT_WHITE: u16 = rgb565(240, 245, 250);

#[inline]
fn set_pixel(fb: &mut [u16], x: i32, y: i32, color: u16) {
    if x >= 0 && y >= 0 && x < LCD_WIDTH as i32 && y < LCD_HEIGHT as i32 {
        fb[(y as usize) * (LCD_WIDTH as usize) + (x as usize)] = color;
    }
}

/// 5x7 bitmap font (each byte is a 5-bit row, MSB at bit 4 = leftmost pixel).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '%' => [0x19, 0x1A, 0x02, 0x04, 0x08, 0x0B, 0x13],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '°' => [0x06, 0x09, 0x09, 0x06, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        ' ' => [0x00; 7],
        _ => [0x00, 0x0E, 0x01, 0x06, 0x04, 0x00, 0x04],
    }
}

/// Render a single 5x7 character scaled by `scale` at `(x, y)`.
pub fn draw_char(fb: &mut [u16], x: i32, y: i32, ch: char, scale: i32, color: u16) {
    let s = scale.max(1);
    let rows = glyph_5x7(ch);
    for (ry, &bits) in rows.iter().enumerate() {
        for rx in 0..5 {
            if (bits & (1 << (4 - rx))) != 0 {
                if s == 1 {
                    set_pixel(fb, x + rx, y + ry as i32, color);
                } else {
                    fill_rect(fb, x + rx * s, y + (ry as i32) * s, s, s, color);
                }
            }
        }
    }
}

/// Render a string using the built-in 5x7 bitmap font.
pub fn draw_text(fb: &mut [u16], x: i32, y: i32, text: &str, scale: i32, color: u16) {
    let s = scale.max(1);
    let step = 6 * s;
    let mut cx = x;
    for ch in text.chars() {
        draw_char(fb, cx, y, ch, s, color);
        cx += step;
    }
}

#[inline]
fn text_width(text: &str, scale: i32) -> i32 {
    let n = text.chars().count() as i32;
    if n == 0 {
        0
    } else {
        (n * 6 - 1) * scale.max(1)
    }
}

/// Bresenham integer line drawer.
pub fn draw_line(fb: &mut [u16], mut x0: i32, mut y0: i32, x1: i32, y1: i32, color: u16) {
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        set_pixel(fb, x0, y0, color);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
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

/// Fill a horizontal-base triangle (or general triangle via bounding-box edge function).
fn fill_triangle(
    fb: &mut [u16],
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    color: u16,
) {
    let min_x = x0.min(x1).min(x2).max(0);
    let max_x = x0.max(x1).max(x2).min(LCD_WIDTH as i32 - 1);
    let min_y = y0.min(y1).min(y2).max(0);
    let max_y = y0.max(y1).max(y2).min(LCD_HEIGHT as i32 - 1);
    let area = (x1 - x0) * (y2 - y0) - (y1 - y0) * (x2 - x0);
    if area == 0 {
        return;
    }
    let sign = if area > 0 { 1 } else { -1 };
    for y in min_y..=max_y {
        let base = (y as usize) * (LCD_WIDTH as usize);
        for x in min_x..=max_x {
            let e0 = ((x1 - x0) * (y - y0) - (y1 - y0) * (x - x0)) * sign;
            let e1 = ((x2 - x1) * (y - y1) - (y2 - y1) * (x - x1)) * sign;
            let e2 = ((x0 - x2) * (y - y2) - (y0 - y2) * (x - x2)) * sign;
            if e0 >= 0 && e1 >= 0 && e2 >= 0 {
                fb[base + x as usize] = color;
            }
        }
    }
}

/// Draw a sweeping arc segment on an annulus centered at `(cx, cy)`.
fn draw_arc_segment(
    fb: &mut [u16],
    cx: i32,
    cy: i32,
    r_inner: i32,
    r_outer: i32,
    start_deg: f32,
    sweep_deg: f32,
    color: u16,
) {
    let r_in2 = r_inner * r_inner;
    let r_out2 = r_outer * r_outer;
    let y0 = (cy - r_outer).max(0);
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

/// Stylized geometric Mujina raccoon face emblem centered in `box_rect`.
fn draw_mujina_emblem(fb: &mut [u16], box_rect: Rect, frame: u32, pal: &ThemePalette) {
    let cx = box_rect.x as i32 + (box_rect.w as i32) / 2;
    let cy = box_rect.y as i32 + (box_rect.h as i32) / 2 + 2;

    // Animated outer primary/secondary pulse rings
    let pulse = ((frame % 24) as i32 - 12).abs(); // 0..12
    let r_pulse = 33 + (12 - pulse) / 4;
    let ring_col = if (frame / 12) % 2 == 0 {
        pal.primary
    } else {
        pal.secondary
    };
    draw_ring(fb, cx, cy, r_pulse, r_pulse + 2, ring_col);
    draw_ring(fb, cx, cy, 30, 31, pal.border);

    // Pointed geometric ears
    fill_triangle(fb, cx - 22, cy - 6, cx - 18, cy - 26, cx - 6, cy - 16, FUR_MID);
    fill_triangle(fb, cx - 19, cy - 10, cx - 17, cy - 22, cx - 10, cy - 16, MASK_DARK);
    fill_triangle(fb, cx + 22, cy - 6, cx + 18, cy - 26, cx + 6, cy - 16, FUR_MID);
    fill_triangle(fb, cx + 19, cy - 10, cx + 17, cy - 22, cx + 10, cy - 16, MASK_DARK);

    // Main geometric head silhouette (wide cheeks tapering to snout)
    fill_triangle(fb, cx - 23, cy - 2, cx, cy - 20, cx + 23, cy - 2, FUR_LIGHT);
    fill_triangle(fb, cx - 23, cy - 2, cx + 23, cy - 2, cx, cy + 20, FUR_LIGHT);
    // Forehead center stripe
    fill_triangle(fb, cx - 5, cy - 17, cx + 5, cy - 17, cx, cy - 3, FUR_MID);

    // Dark bandit mask across both eyes
    fill_triangle(fb, cx - 21, cy - 2, cx - 8, cy - 9, cx - 3, cy + 2, MASK_DARK);
    fill_triangle(fb, cx - 21, cy - 2, cx - 12, cy + 6, cx - 3, cy + 2, MASK_DARK);
    fill_triangle(fb, cx + 21, cy - 2, cx + 8, cy - 9, cx + 3, cy + 2, MASK_DARK);
    fill_triangle(fb, cx + 21, cy - 2, cx + 12, cy + 6, cx + 3, cy + 2, MASK_DARK);

    // Glowing eyes (subtle brightness pulse)
    let eye_col = if (frame / 6) % 2 == 0 {
        pal.primary
    } else {
        pal.eye_alt
    };
    fill_rect(fb, cx - 12, cy - 3, 5, 3, eye_col);
    fill_rect(fb, cx + 7, cy - 3, 5, 3, eye_col);
    set_pixel(fb, cx - 11, cy - 2, SNOUT_WHITE);
    set_pixel(fb, cx + 8, cy - 2, SNOUT_WHITE);

    // Snout & nose
    fill_triangle(fb, cx - 8, cy + 5, cx + 8, cy + 5, cx, cy + 17, SNOUT_WHITE);
    fill_triangle(fb, cx - 4, cy + 10, cx + 4, cy + 10, cx, cy + 15, NOSE_DARK);
}

/// Render the animated boot splash screen.
pub fn draw_boot_splash(fb: &mut [u16], frame: u32, total_frames: u32, theme: UiTheme) {
    let pal = ThemePalette::for_theme(theme);
    fb.fill(pal.bg);

    draw_mujina_emblem(fb, BOOT_SPLASH_LAYOUT.raccoon_box, frame, &pal);

    // Centered "MUJINA" title (scale 2)
    let title = "MUJINA";
    let tb = BOOT_SPLASH_LAYOUT.title_box;
    let tw = text_width(title, 2);
    let tx = tb.x as i32 + (tb.w as i32 - tw) / 2;
    let ty = tb.y as i32 + (tb.h as i32 - 14) / 2;
    draw_text(fb, tx + 1, ty + 1, title, 2, pal.primary_dim);
    draw_text(
        fb,
        tx,
        ty,
        title,
        2,
        if (frame / 8) % 2 == 0 {
            pal.primary
        } else {
            pal.text_primary
        },
    );

    // Animated progress bar
    let pb = BOOT_SPLASH_LAYOUT.progress_bar;
    fill_rect(fb, pb.x as i32, pb.y as i32, pb.w as i32, pb.h as i32, pal.ring_track);
    let denom = total_frames.max(1);
    let clamped = frame.min(denom);
    let fill_w = ((pb.w as u32) * clamped / denom) as i32;
    if fill_w > 0 {
        fill_rect(fb, pb.x as i32, pb.y as i32, fill_w, pb.h as i32, pal.primary);
        let tip_x = (pb.x as i32 + fill_w - 3).max(pb.x as i32);
        fill_rect(fb, tip_x, pb.y as i32, 3.min(fill_w), pb.h as i32, pal.secondary);
    }

    if let Some(border_col) = pal.screen_border {
        draw_rect_outline(fb, SCREEN_BOUNDS, border_col);
    }
}

fn draw_callout_card(
    fb: &mut [u16],
    card: Rect,
    label: &str,
    value: &str,
    accent: u16,
    pal: &ThemePalette,
) {
    fill_rect(fb, card.x as i32, card.y as i32, card.w as i32, card.h as i32, pal.card_bg);
    draw_rect_outline(fb, card, pal.border);
    fill_rect(fb, card.x as i32 + 1, card.y as i32 + 1, 3, card.h as i32 - 2, accent);

    // Label on left, value right-aligned inside the card
    let ly = card.y as i32 + (card.h as i32 - 7) / 2;
    draw_text(fb, card.x as i32 + 8, ly, label, 1, pal.text_muted);

    let vw = text_width(value, 1);
    let vx = card.right() as i32 - vw - 6;
    draw_text(fb, vx, ly, value, 1, pal.text_primary);
}

/// Render the primary 320x170 NerdQX mining telemetry HUD.
#[allow(clippy::too_many_arguments)]
pub fn draw_main_hud(
    fb: &mut [u16],
    hashrate_ghs: f32,
    chip_temp_c: Option<f32>,
    vr_temp_c: Option<f32>,
    eff_jth: Option<f32>,
    fan_rpm: Option<u16>,
    ip: &str,
    preset: &str,
    frame: u32,
    theme: UiTheme,
) {
    let pal = ThemePalette::for_theme(theme);
    fb.fill(pal.bg);

    // 1. Top 22 px header strip
    fill_rect(fb, 0, 0, LCD_WIDTH as i32, HEADER_HEIGHT as i32, pal.header_bg);
    fill_rect(fb, 0, HEADER_HEIGHT as i32 - 1, LCD_WIDTH as i32, 1, pal.border);

    draw_text(fb, 6, 7, "MUJINA NERDQX", 1, pal.primary);

    // Preset badge on left next to title
    let preset_w = (text_width(preset, 1) + 8).min(78);
    let preset_rect = Rect::new(90, 4, preset_w as u16, 14);
    fill_rect(
        fb,
        preset_rect.x as i32,
        preset_rect.y as i32,
        preset_rect.w as i32,
        preset_rect.h as i32,
        pal.secondary_dim,
    );
    draw_rect_outline(fb, preset_rect, pal.secondary);
    draw_text(fb, preset_rect.x as i32 + 4, preset_rect.y as i32 + 4, preset, 1, pal.text_primary);

    // IP address right-aligned on top-right
    let ip_w = text_width(ip, 1);
    let ip_x = (LCD_WIDTH as i32 - ip_w - 6).max(172);
    draw_text(fb, ip_x, 7, ip, 1, pal.text_muted);

    // 2. Bottom-left CutoffDial::MAIN_HUD with animated sweeping accent ring
    let dial = CutoffDial::MAIN_HUD;
    let cx = dial.cx as i32;
    let cy = dial.cy as i32;
    let r_out = dial.r_outer as i32;
    let r_mid = dial.r_mid as i32;
    let r_in = dial.r_inner as i32;
    let rw = dial.ring_width as i32;

    draw_ring(fb, cx, cy, r_out - rw, r_out, pal.ring_track);
    draw_ring(fb, cx, cy, r_mid - 4, r_mid, pal.border);
    draw_ring(fb, cx, cy, r_in - 2, r_in, pal.ring_track);

    // Sweeping accent arcs (outer primary sweep + counter-rotating secondary inner accent)
    let sweep_start = ((frame * 9) % 360) as f32;
    draw_arc_segment(fb, cx, cy, r_out - rw, r_out, sweep_start, 75.0, pal.primary);
    let inner_start = (360.0 - ((frame * 6) % 360) as f32).rem_euclid(360.0);
    draw_arc_segment(fb, cx, cy, r_mid - 4, r_mid, inner_start, 55.0, pal.secondary);

    // Prominent hashrate readout inside the cutoff dial
    let (hr_val, hr_unit) = if hashrate_ghs >= 1000.0 {
        (format!("{:.2}", hashrate_ghs / 1000.0), "TH/S")
    } else {
        (format!("{:.0}", hashrate_ghs.max(0.0)), "GH/S")
    };
    let val_scale = if hr_val.len() <= 4 { 3 } else { 2 };
    let vw = text_width(&hr_val, val_scale);
    let vx = (cx - vw / 2).max(6);
    let vy = cy - 14;
    draw_text(fb, vx, vy, &hr_val, val_scale, pal.text_primary);
    let uw = text_width(hr_unit, 1);
    draw_text(fb, (cx - uw / 2).max(6), vy + val_scale * 7 + 5, hr_unit, 1, pal.primary);

    // 3. 45-degree circuit-trace leader lines + 4 telemetry callout cards on the right
    let callout_cards = match Screen::MainHud.layout() {
        ScreenLayout::MainHud { callout_cards, .. } => callout_cards,
        _ => unreachable!(),
    };

    // Anchor points on the outer ring of CutoffDial::MAIN_HUD branching at 45 deg to each card
    let trace_starts: [(i32, i32); 4] = [
        (cx + 56, cy - 65), // top-right of ring -> CHIP card
        (cx + 76, cy - 40), // upper-right -> VR card
        (cx + 85, cy - 12), // mid-right -> EFF card
        (cx + 84, cy + 16), // lower-right -> FAN card
    ];

    for (i, &card) in callout_cards.iter().enumerate() {
        let (sx, sy) = trace_starts[i];
        let ex = card.x as i32;
        let ey = card.y as i32 + (card.h as i32) / 2;
        let dy = ey - sy;
        let knee_x = (sx + dy.abs()).min(ex - 6);
        let knee_y = ey;

        draw_line(fb, sx, sy, knee_x, knee_y, pal.trace);
        draw_line(fb, knee_x, knee_y, ex, ey, pal.trace);
        // Solder pad dots at ring anchor and card entry
        fill_rect(fb, sx - 1, sy - 1, 3, 3, pal.secondary);
        fill_rect(fb, ex - 2, ey - 1, 3, 3, pal.primary);
    }

    let chip_str = chip_temp_c
        .map(|t| format!("{:.1}°C", t))
        .unwrap_or_else(|| "---".to_string());
    let chip_accent = match chip_temp_c {
        Some(t) if t >= 75.0 => pal.warn,
        Some(t) if t >= 65.0 => pal.primary,
        _ => pal.ok,
    };
    draw_callout_card(fb, callout_cards[0], "CHIP", &chip_str, chip_accent, &pal);

    let vr_str = vr_temp_c
        .map(|t| format!("{:.1}°C", t))
        .unwrap_or_else(|| "---".to_string());
    let vr_accent = match vr_temp_c {
        Some(t) if t >= 95.0 => pal.warn,
        Some(t) if t >= 80.0 => pal.primary,
        _ => pal.secondary,
    };
    draw_callout_card(fb, callout_cards[1], "VR", &vr_str, vr_accent, &pal);

    let eff_str = eff_jth
        .map(|e| format!("{:.1} J/TH", e))
        .unwrap_or_else(|| "---".to_string());
    draw_callout_card(fb, callout_cards[2], "EFF", &eff_str, pal.primary, &pal);

    let fan_str = fan_rpm
        .map(|r| format!("{} RPM", r))
        .unwrap_or_else(|| "---".to_string());
    draw_callout_card(fb, callout_cards[3], "FAN", &fan_str, pal.secondary, &pal);

    if let Some(border_col) = pal.screen_border {
        draw_rect_outline(fb, SCREEN_BOUNDS, border_col);
    }
}
