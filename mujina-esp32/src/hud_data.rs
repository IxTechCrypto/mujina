//! Plain telemetry snapshot and text formatters for the LCD data screens.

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
    pub btc_height: Option<u32>,
    pub btc_price_usd: Option<f64>,
    /// Wall-clock seconds since the Unix epoch once SNTP has set the clock.
    pub utc_s: Option<u64>,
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

/// `HH:MM` and `SS` of a UTC Unix timestamp.
pub fn fmt_utc_clock(utc_s: u64) -> (String, String) {
    let day = utc_s % 86_400;
    (format!("{:02}:{:02}", day / 3600, (day / 60) % 60), format!("{:02}", day % 60))
}

/// Fast 5-bit-alpha RGB565 big-endian blend using 32-bit `0x07E0_F81F` lane packing.
/// Zero divisions, 2 multiplies.
#[inline(always)]
pub const fn blend_rgb565_be(bg_be: u16, fg_be: u16, alpha: u8) -> u16 {
    let a = ((alpha as u32) + 4) >> 3;
    if a == 0 {
        return bg_be;
    }
    if a >= 32 {
        return fg_be;
    }
    let bg = bg_be.swap_bytes() as u32;
    let fg = fg_be.swap_bytes() as u32;
    let bg32 = (bg | (bg << 16)) & 0x07E0_F81F;
    let fg32 = (fg | (fg << 16)) & 0x07E0_F81F;
    let res = ((fg32 * a + bg32 * (32 - a)) >> 5) & 0x07E0_F81F;
    ((res | (res >> 16)) as u16).swap_bytes()
}

/// Fast integer square root for scanline arc spans without `f32::sqrt()`.
#[inline]
pub const fn isqrt_u32(n: u32) -> u32 {
    if n < 2 {
        return n;
    }
    let mut x = 1u32 << ((32 - n.leading_zeros()).div_ceil(2));
    loop {
        let next = (x + n / x) >> 1;
        if next >= x {
            return x;
        }
        x = next;
    }
}

/// Compute tight `[y0, y1]` scanline bounds for an annular arc, clamped to `[y_min, y_max]`.
pub fn arc_y_bounds(
    cy: i32,
    r_inner: i32,
    r_outer: i32,
    start_deg: f32,
    sweep_deg: f32,
    y_min: i32,
    y_max: i32,
) -> (i32, i32) {
    let clamp_y0 = (cy - r_outer).max(y_min);
    let clamp_y1 = (cy + r_outer).min(y_max);
    let sweep = sweep_deg.clamp(0.0, 360.0);
    if sweep >= 180.0 {
        return (clamp_y0, clamp_y1);
    }
    let a0 = start_deg.rem_euclid(360.0);
    let a1 = a0 + sweep;
    let (s0, _) = a0.to_radians().sin_cos();
    let (s1, _) = a1.to_radians().sin_cos();

    let mut min_dy = (s0 * r_inner as f32)
        .min(s0 * r_outer as f32)
        .min(s1 * r_inner as f32)
        .min(s1 * r_outer as f32);
    let mut max_dy = (s0 * r_inner as f32)
        .max(s0 * r_outer as f32)
        .max(s1 * r_inner as f32)
        .max(s1 * r_outer as f32);

    // Check if +90 deg (bottom, +r_outer) or +270 deg (top, -r_outer) lies inside [a0, a1].
    if (a0 <= 90.0 && a1 >= 90.0) || (a0 <= 450.0 && a1 >= 450.0) {
        max_dy = r_outer as f32;
    }
    if (a0 <= 270.0 && a1 >= 270.0) || (a0 <= 630.0 && a1 >= 630.0) {
        min_dy = -(r_outer as f32);
    }

    let y0 = (cy + (min_dy.floor() as i32) - 1).max(clamp_y0);
    let y1 = (cy + (max_dy.ceil() as i32) + 1).min(clamp_y1);
    (y0, y1)
}

/// Fixed-capacity stack-allocated string buffer implementing `core::fmt::Write`
/// to avoid per-frame heap allocations in the HUD renderer.
pub struct StackStr<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Default for StackStr<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> StackStr<N> {
    pub const fn new() -> Self {
        Self { buf: [0; N], len: 0 }
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }
}

impl<const N: usize> core::fmt::Write for StackStr<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let avail = N.saturating_sub(self.len);
        let bytes = s.as_bytes();
        let mut take = bytes.len().min(avail);
        while take > 0 && !s.is_char_boundary(take) {
            take -= 1;
        }
        self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
        Ok(())
    }
}

/// `$97,412` for a USD price (`---` when unknown).
pub fn fmt_usd(price: Option<f64>) -> String {
    price.map_or_else(|| String::from("---"), |p| format!("${}", crate::market::fmt_thousands(p.round() as u64)))
}

/// Latest rendered LCD frame (RGB565, byte-swapped) captured on request for screenshots.
pub static FRAME_SHOT: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
/// Set by the HTTP server; the display loop copies the next frame into [`FRAME_SHOT`].
pub static SHOT_REQ: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Encode a byte-swapped RGB565 frame as a 24-bit top-down BMP.
pub fn frame_to_bmp(frame: &[u16], w: usize, h: usize) -> Vec<u8> {
    let row = (w * 3 + 3) & !3;
    let size = 54 + row * h;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(-(h as i32)).to_le_bytes()); // negative height = top-down rows
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for y in 0..h {
        for x in 0..w {
            let p = frame.get(y * w + x).copied().unwrap_or(0).swap_bytes();
            let r = ((p >> 11) & 0x1F) as u8;
            let g = ((p >> 5) & 0x3F) as u8;
            let b = (p & 0x1F) as u8;
            out.extend_from_slice(&[(b << 3) | (b >> 2), (g << 2) | (g >> 4), (r << 3) | (r >> 2)]);
        }
        out.resize(54 + row * (y + 1), 0);
    }
    out
}

/// Pool `host:port` without the `stratum+tcp://` style scheme.
pub fn pool_host(url: &str) -> &str {
    url.split_once("://").map_or(url, |(_, rest)| rest)
}

/// Worker name: the text after the last `.` of `address.worker` (or the whole user).
pub fn worker_name(user: &str) -> &str {
    user.rsplit_once('.').map_or(user, |(_, w)| w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_price_and_bmp() {
        assert_eq!(fmt_utc_clock(86_400 * 20_000 + 3_725), (String::from("01:02"), String::from("05")));
        assert_eq!(fmt_usd(Some(97_412.4)), "$97,412");
        assert_eq!(fmt_usd(None), "---");
        // One white pixel then black, byte-swapped RGB565.
        let bmp = frame_to_bmp(&[0xFFFF, 0x0000], 2, 1);
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(bmp.len(), 54 + 8);
        assert_eq!(&bmp[54..57], &[255, 255, 255]);
        assert_eq!(&bmp[57..60], &[0, 0, 0]);
        assert_eq!(i32::from_le_bytes(bmp[22..26].try_into().unwrap()), -1);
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
    fn blend_isqrt_arc_bounds_and_stack_str() {
        use core::fmt::Write;
        // blend_rgb565_be: alpha 0 / 255 / 128 without channel bleed
        let black = 0x0000u16;
        let white = 0xFFFFu16;
        let red_be = 0xF800u16.swap_bytes();
        assert_eq!(blend_rgb565_be(black, white, 0), black);
        assert_eq!(blend_rgb565_be(black, white, 255), white);
        let mid = blend_rgb565_be(black, white, 128).swap_bytes();
        assert_eq!((mid >> 11) & 0x1F, 15);
        assert_eq!((mid >> 5) & 0x3F, 31);
        assert_eq!(mid & 0x1F, 15);
        let mid_red = blend_rgb565_be(black, red_be, 128).swap_bytes();
        assert_eq!(mid_red & 0x07FF, 0); // zero green/blue bleed

        // isqrt_u32
        assert_eq!(isqrt_u32(0), 0);
        assert_eq!(isqrt_u32(1), 1);
        assert_eq!(isqrt_u32(99), 9);
        assert_eq!(isqrt_u32(100), 10);
        assert_eq!(isqrt_u32(10_000), 100);

        // arc_y_bounds
        let (y0, y1) = arc_y_bounds(100, 70, 80, 0.0, 20.0, 0, 169);
        assert!(y0 >= 99 && y1 <= 130);
        let (y0_bot, y1_bot) = arc_y_bounds(100, 70, 80, 80.0, 20.0, 0, 169);
        assert_eq!(y1_bot, 169); // clamped at y_max, includes 90 deg bottom
        assert!(y0_bot >= 165);
        let (y0_top, _) = arc_y_bounds(100, 70, 80, 260.0, 20.0, 0, 169);
        assert_eq!(y0_top, 20); // includes 270 deg top
        let (y0_big, y1_big) = arc_y_bounds(100, 70, 80, 0.0, 200.0, 0, 169);
        assert_eq!((y0_big, y1_big), (20, 169));

        // StackStr formatting and truncation safety
        let mut s: StackStr<8> = StackStr::new();
        let _ = write!(s, "5.09 TH");
        assert_eq!(s.as_str(), "5.09 TH");
        let _ = write!(s, "EXTRA");
        assert_eq!(s.as_str(), "5.09 THE");
        s.clear();
        assert_eq!(s.as_str(), "");
    }
}

/// Display loop statistics, refreshed every ~10 s by the main loop and served by `GET /api/v0/display`.
pub static DISPLAY_FPS_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Average time to render one frame into the framebuffer, microseconds.
pub static DISPLAY_RENDER_US: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Average time of the panel transfer (`draw_full`), microseconds.
pub static DISPLAY_DRAW_US: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Longest main-loop iteration in the window, microseconds.
pub static DISPLAY_LOOP_MAX_US: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Per-stage time of the last main-HUD frame, microseconds: background copy, header, dial arcs,
/// trace pulses, hero number, callout cards. Diagnostic only.
pub static DISPLAY_STAGE_US: [std::sync::atomic::AtomicU32; 6] = [
    std::sync::atomic::AtomicU32::new(0),
    std::sync::atomic::AtomicU32::new(0),
    std::sync::atomic::AtomicU32::new(0),
    std::sync::atomic::AtomicU32::new(0),
    std::sync::atomic::AtomicU32::new(0),
    std::sync::atomic::AtomicU32::new(0),
];

/// Minimum free stack remaining (bytes) for each firmware thread (`uxTaskGetStackHighWaterMark`).
pub static STACK_HWM_APP: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub static STACK_HWM_LCD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub static STACK_HWM_STRATUM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub static STACK_HWM_HTTP: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Monotonic heartbeat bumped by `lcd_ui` every loop iteration for stall detection.
pub static LCD_HEARTBEAT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
