//! 6-screen 320x170 rectangular ST7789 HUD (LilyGO T-Display-S3) driven by BTN1/BTN2.
//!
//! Unlike the Avalon Nano 3S's 240x240 circular display, the NerdQX T-Display-S3
//! is a 320x170 landscape rectangle (`gap_y = 35`, `swap_xy = true`) with full
//! usable corners, a 22 px header strip, 140 px page body, and an 8 px footer.

use crate::hw_pins::{LCD_HEIGHT, LCD_WIDTH};

pub const HEADER_HEIGHT: u16 = 22;
pub const FOOTER_HEIGHT: u16 = 8;
pub const PAGE_Y: u16 = HEADER_HEIGHT;
pub const PAGE_HEIGHT: u16 = LCD_HEIGHT - HEADER_HEIGHT - FOOTER_HEIGHT; // 140 px

pub const LONG_PRESS_MS: u32 = 1500;
pub const DUAL_PRESS_MS: u32 = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayShape {
    Rectangular,
    Circular,
}

/// Active LCD HUD visual theme (Nano 3S Direction A 3-theme parity).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum UiTheme {
    #[default]
    Cyberpunk,
    Minimal,
    Parasite,
}

impl UiTheme {
    /// Parse a theme name (case-insensitive). Defaults to [`UiTheme::Cyberpunk`].
    pub fn parse(s: &str) -> Self {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("minimal") || trimmed.eq_ignore_ascii_case("apple") {
            Self::Minimal
        } else if trimmed.eq_ignore_ascii_case("parasite") {
            Self::Parasite
        } else {
            Self::Cyberpunk
        }
    }

    /// Canonical lowercase identifier for API/NVS persistence.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cyberpunk => "cyberpunk",
            Self::Minimal => "minimal",
            Self::Parasite => "parasite",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayGeometry {
    pub width: u16,
    pub height: u16,
    pub shape: DisplayShape,
    pub header_h: u16,
    pub footer_h: u16,
    pub gap_y: u16,
    pub swap_xy: bool,
}

impl DisplayGeometry {
    /// LilyGO T-Display-S3 ST7789 8-bit i80 panel on NerdQX.
    pub const NERDQX_TDISPLAY_S3: Self = Self {
        width: LCD_WIDTH,
        height: LCD_HEIGHT,
        shape: DisplayShape::Rectangular,
        header_h: HEADER_HEIGHT,
        footer_h: FOOTER_HEIGHT,
        gap_y: 35,
        swap_xy: true,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(self) -> u16 {
        self.x + self.w
    }

    pub const fn bottom(self) -> u16 {
        self.y + self.h
    }

    pub const fn fits_in(self, bounds: Rect) -> bool {
        self.w > 0
            && self.h > 0
            && self.x >= bounds.x
            && self.y >= bounds.y
            && self.right() <= bounds.right()
            && self.bottom() <= bounds.bottom()
    }

    pub const fn overlaps(self, other: Rect) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }
}

pub const HEADER_RECT: Rect = Rect::new(0, 0, LCD_WIDTH, HEADER_HEIGHT);
pub const PAGE_BOUNDS: Rect = Rect::new(0, PAGE_Y, LCD_WIDTH, PAGE_HEIGHT);
pub const FOOTER_RECT: Rect = Rect::new(0, PAGE_Y + PAGE_HEIGHT, LCD_WIDTH, FOOTER_HEIGHT);
pub const SCREEN_BOUNDS: Rect = Rect::new(0, 0, LCD_WIDTH, LCD_HEIGHT);

/// Bottom-left cutoff circle geometry inspired by Nano 3S concentric dials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CutoffDial {
    pub cx: i16,
    pub cy: i16,
    pub r_outer: u16,
    pub r_mid: u16,
    pub r_inner: u16,
    pub ring_width: u16,
}

impl CutoffDial {
    pub const MAIN_HUD: Self = Self {
        cx: 64,
        cy: 126,
        r_outer: 86,
        r_mid: 74,
        r_inner: 62,
        ring_width: 9,
    };

    pub const fn right_edge(self) -> i16 {
        self.cx + (self.r_outer as i16)
    }
}

/// Front-loading boot splash layout: Mujina raccoon mark + "MUJINA" + progress bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootSplashLayout {
    pub raccoon_box: Rect,
    pub title_box: Rect,
    pub progress_bar: Rect,
}

pub const BOOT_SPLASH_LAYOUT: BootSplashLayout = BootSplashLayout {
    raccoon_box: Rect::new(112, 13, 96, 78),
    title_box: Rect::new(40, 96, 240, 24),
    progress_bar: Rect::new(70, 138, 180, 5),
};

/// Screen-specific rectangular layout primitives inside `320x170`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenLayout {
    MainHud {
        dial: CutoffDial,
        preset_badge: Rect,
        ip_badge: Rect,
        /// Callout cards connected via 45-deg PCB traces: Chip Temp, VR Temp, Efficiency, Fan.
        callout_cards: [Rect; 4],
    },
    ChipDieGrid {
        cards: [Rect; 4],
        load_bars: [Rect; 4],
    },
    TunerPsu {
        psu_card: Rect,
        power_bar: Rect,
        tuner_card: Rect,
    },
    PoolShares {
        summary_bar: Rect,
        rows: [Rect; 3],
    },
    ClockBtc {
        clock_box: Rect,
        sec_bar: Rect,
        left_card: Rect,
        right_card: Rect,
    },
    SystemQr {
        qr_box: Rect,
        info_card: Rect,
    },
}

impl Screen {
    /// Returns the widescreen 320x170 rectangular layout for this screen.
    pub const fn layout(self) -> ScreenLayout {
        match self {
            Screen::MainHud => ScreenLayout::MainHud {
                dial: CutoffDial::MAIN_HUD,
                preset_badge: Rect::new(178, 4, 46, 15),
                ip_badge: Rect::new(228, 4, 88, 15),
                callout_cards: [
                    Rect::new(186, 26, 128, 29),
                    Rect::new(186, 59, 128, 29),
                    Rect::new(186, 92, 128, 29),
                    Rect::new(186, 125, 128, 29),
                ],
            },
            Screen::ChipDieGrid => ScreenLayout::ChipDieGrid {
                // 4 equal rectangular cards across 320 px (4 + 4*75 + 3*4 + 4 = 320).
                cards: [
                    Rect::new(4, PAGE_Y + 4, 75, 132),
                    Rect::new(83, PAGE_Y + 4, 75, 132),
                    Rect::new(162, PAGE_Y + 4, 75, 132),
                    Rect::new(241, PAGE_Y + 4, 75, 132),
                ],
                load_bars: [
                    Rect::new(11, PAGE_Y + 124, 61, 4),
                    Rect::new(90, PAGE_Y + 124, 61, 4),
                    Rect::new(169, PAGE_Y + 124, 61, 4),
                    Rect::new(248, PAGE_Y + 124, 61, 4),
                ],
            },
            Screen::TunerPsu => ScreenLayout::TunerPsu {
                psu_card: Rect::new(4, PAGE_Y + 4, 154, 132),
                power_bar: Rect::new(12, PAGE_Y + 86, 138, 6),
                tuner_card: Rect::new(162, PAGE_Y + 4, 154, 132),
            },
            Screen::PoolShares => ScreenLayout::PoolShares {
                summary_bar: Rect::new(4, PAGE_Y + 4, 312, 26),
                rows: [
                    Rect::new(4, PAGE_Y + 34, 312, 31),
                    Rect::new(4, PAGE_Y + 69, 312, 31),
                    Rect::new(4, PAGE_Y + 104, 312, 31),
                ],
            },
            Screen::ClockBtc => ScreenLayout::ClockBtc {
                clock_box: Rect::new(4, PAGE_Y + 4, 312, 72),
                sec_bar: Rect::new(4, PAGE_Y + 80, 312, 4),
                left_card: Rect::new(4, PAGE_Y + 88, 154, 48),
                right_card: Rect::new(162, PAGE_Y + 88, 154, 48),
            },
            Screen::SystemQr => ScreenLayout::SystemQr {
                // Square QR code (124x124) fits cleanly inside 140 px vertical page height.
                qr_box: Rect::new(8, PAGE_Y + 8, 124, 124),
                info_card: Rect::new(140, PAGE_Y + 4, 176, 132),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    MainHud,
    ChipDieGrid,
    TunerPsu,
    PoolShares,
    ClockBtc,
    SystemQr,
}

impl Screen {
    pub const ALL: [Screen; 6] = [
        Screen::MainHud,
        Screen::ChipDieGrid,
        Screen::TunerPsu,
        Screen::PoolShares,
        Screen::ClockBtc,
        Screen::SystemQr,
    ];

    fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }
    pub fn next(self) -> Screen {
        Self::ALL[(self.index() + 1) % 6]
    }
    pub fn prev(self) -> Screen {
        Self::ALL[(self.index() + 5) % 6]
    }
}

/// Telemetry snapshot drawn by the HUD screens (plain data so it can be unit-tested on the host).
#[derive(Clone, Debug, Default)]
pub struct HudData {
    pub hashrate_ghs: f32,
    pub chip_hashrates_ghs: [f32; 4],
    pub chip_temps_c: [Option<f32>; 4],
    pub chip_offsets_mhz: [f32; 4],
    pub chip_error_pct: [f32; 4],
    pub vr_temp_c: Option<f32>,
    pub fan_asic_pct: u8,
    pub fan_vr_pct: u8,
    pub vin_v: f32,
    pub iin_a: f32,
    pub pin_w: f32,
    pub budget_w: f32,
    pub psu_tier: String,
    pub vcore_mv: u16,
    pub freq_mhz: f32,
    pub profile: String,
    pub phase: String,
    pub eff_jth: Option<f32>,
    pub pool_url: String,
    pub pool_user: String,
    pub pool_connected: bool,
    pub shares_accepted: u64,
    pub shares_rejected: u64,
    pub best_diff: f64,
    pub pool_diff: f64,
    pub hw_errors: u32,
    pub uptime_s: u64,
    pub net_nbits: u32,
}

/// Network difficulty from a compact `nbits` target (`0` when invalid).
pub fn network_difficulty(nbits: u32) -> f64 {
    let exp = (nbits >> 24) as i32;
    let mant = (nbits & 0x00FF_FFFF) as f64;
    if mant == 0.0 || exp == 0 {
        return 0.0;
    }
    (65535.0 / mant) * 256f64.powi(0x1d - exp)
}

/// Compact difficulty text: `512`, `282.5K`, `1.31M`, `102T`.
pub fn fmt_diff(d: f64) -> String {
    if !d.is_finite() || d <= 0.0 {
        return String::from("---");
    }
    const UNITS: [(&str, f64); 5] = [("P", 1e15), ("T", 1e12), ("G", 1e9), ("M", 1e6), ("K", 1e3)];
    for (suffix, scale) in UNITS {
        if d >= scale {
            let v = d / scale;
            return if v >= 100.0 {
                format!("{v:.0}{suffix}")
            } else if v >= 10.0 {
                format!("{v:.1}{suffix}")
            } else {
                format!("{v:.2}{suffix}")
            };
        }
    }
    format!("{d:.0}")
}

/// `HH:MM:SS` (hours keep counting past 99).
pub fn fmt_hms(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
}

/// Pool `host:port` without the `stratum+tcp://` style scheme.
pub fn pool_host(url: &str) -> &str {
    url.split_once("://").map_or(url, |(_, rest)| rest)
}

/// Worker name: the text after the last `.` of `address.worker` (or the whole user).
pub fn worker_name(user: &str) -> &str {
    user.rsplit_once('.').map_or(user, |(_, w)| w)
}

/// Footer button hint shown on the system/QR screen.
pub const BUTTON_HINT: &str = "BTN1:NEXT  BTN2:PREV";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Btn1,
    Btn2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Press,
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudAction {
    ScreenChanged(Screen),
    BacklightOn,
    BacklightOff,
    Retune,
    SafePowerDown,
}

#[derive(Clone, Copy, Debug)]
pub struct Hud {
    pub screen: Screen,
    pub backlight_on: bool,
    down: [Option<u32>; 2],
    /// A long/dual action already fired for the current gesture.
    fired: bool,
    /// Both buttons were held at some point in this gesture.
    dual: bool,
}

fn idx(b: Button) -> usize {
    match b {
        Button::Btn1 => 0,
        Button::Btn2 => 1,
    }
}

impl Default for Hud {
    fn default() -> Self {
        Self::new()
    }
}

impl Hud {
    pub fn new() -> Self {
        Self { screen: Screen::MainHud, backlight_on: true, down: [None, None], fired: false, dual: false }
    }

    pub fn on_button(&mut self, b: Button, edge: Edge, now_ms: u32) -> Option<HudAction> {
        let i = idx(b);
        match edge {
            Edge::Press => {
                if self.down[i].is_none() {
                    self.down[i] = Some(now_ms);
                }
                if self.down[0].is_some() && self.down[1].is_some() {
                    self.dual = true;
                }
                None
            }
            Edge::Release => {
                let was_down = self.down[i].take().is_some();
                let result = if was_down && !self.fired && !self.dual {
                    self.short_press(b)
                } else {
                    None
                };
                if self.down[0].is_none() && self.down[1].is_none() {
                    self.fired = false;
                    self.dual = false;
                }
                result
            }
        }
    }

    fn short_press(&mut self, b: Button) -> Option<HudAction> {
        if !self.backlight_on {
            self.backlight_on = true;
            return Some(HudAction::BacklightOn); // wake only, no navigation
        }
        self.screen = if b == Button::Btn1 { self.screen.next() } else { self.screen.prev() };
        Some(HudAction::ScreenChanged(self.screen))
    }

    /// Call periodically (e.g. every 50 ms) to detect long presses.
    pub fn tick(&mut self, now_ms: u32) -> Option<HudAction> {
        if self.fired {
            return None;
        }
        if let (Some(a), Some(b)) = (self.down[0], self.down[1]) {
            let since = if a > b { a } else { b };
            if now_ms.wrapping_sub(since) >= DUAL_PRESS_MS {
                self.fired = true;
                return Some(HudAction::SafePowerDown);
            }
            return None;
        }
        if self.dual {
            return None;
        }
        for (b, i) in [(Button::Btn1, 0usize), (Button::Btn2, 1usize)] {
            if let Some(t) = self.down[i] {
                if now_ms.wrapping_sub(t) >= LONG_PRESS_MS {
                    self.fired = true;
                    return Some(match b {
                        Button::Btn1 => {
                            self.backlight_on = !self.backlight_on;
                            if self.backlight_on { HudAction::BacklightOn } else { HudAction::BacklightOff }
                        }
                        Button::Btn2 => HudAction::Retune,
                    });
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screens_cycle_both_ways_through_all_six() {
        let mut s = Screen::MainHud;
        let mut seen = vec![s];
        for _ in 0..5 {
            s = s.next();
            seen.push(s);
        }
        assert_eq!(seen, Screen::ALL.to_vec());
        assert_eq!(s.next(), Screen::MainHud);
        assert_eq!(Screen::MainHud.prev(), Screen::SystemQr);
    }

    #[test]
    fn hud_formatters() {
        assert_eq!(fmt_diff(0.0), "---");
        assert_eq!(fmt_diff(512.0), "512");
        assert_eq!(fmt_diff(283_400.0), "283K");
        assert_eq!(fmt_diff(28_300.0), "28.3K");
        assert_eq!(fmt_diff(1_313_000.0), "1.31M");
        assert_eq!(fmt_diff(101_600_000_000_000.0), "102T");
        assert_eq!(fmt_hms(3_725), "01:02:05");
        assert_eq!(pool_host("stratum+tcp://pool.example.com:3333"), "pool.example.com:3333");
        assert_eq!(worker_name("bc1qabc.nerdqx1"), "nerdqx1");
        assert_eq!(worker_name("plainuser"), "plainuser");
        assert!((network_difficulty(0x1d00ffff) - 1.0).abs() < 1e-9);
        assert!(network_difficulty(0x17034219) > 1.0e13);
        assert_eq!(network_difficulty(0), 0.0);
    }

    #[test]
    fn ui_theme_parse_and_as_str() {
        assert_eq!(UiTheme::default(), UiTheme::Cyberpunk);
        assert_eq!(UiTheme::parse("cyberpunk"), UiTheme::Cyberpunk);
        assert_eq!(UiTheme::parse("minimal"), UiTheme::Minimal);
        assert_eq!(UiTheme::parse("apple"), UiTheme::Minimal);
        assert_eq!(UiTheme::parse("  APPLE "), UiTheme::Minimal);
        assert_eq!(UiTheme::parse("parasite"), UiTheme::Parasite);
        assert_eq!(UiTheme::parse("PARASITE"), UiTheme::Parasite);
        assert_eq!(UiTheme::parse("unknown"), UiTheme::Cyberpunk);
        assert_eq!(UiTheme::parse(""), UiTheme::Cyberpunk);
        assert_eq!(UiTheme::Cyberpunk.as_str(), "cyberpunk");
        assert_eq!(UiTheme::Minimal.as_str(), "minimal");
        assert_eq!(UiTheme::Parasite.as_str(), "parasite");
    }
}
