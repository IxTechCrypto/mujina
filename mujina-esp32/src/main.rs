//! NerdQX standalone embedded firmware entrypoint (ESP32-S3 / LilyGO T-Display-S3).

use std::thread;
use std::time::Duration;

use esp_idf_svc::log::EspLogger;
use mujina_esp32::hw_pins::{LCD_HEIGHT, LCD_WIDTH};
use mujina_esp32::lcd_driver::{draw_ring, fill_rect, rgb565, St7789Panel};
use mujina_esp32::lcd_hud::{CutoffDial, BOOT_SPLASH_LAYOUT};

fn main() {
    esp_idf_svc::sys::link_patches();
    EspLogger::initialize_default();

    log::info!("mujina-esp32 starting on NerdQX (ESP32-S3)");

    let mut panel = match St7789Panel::init() {
        Ok(p) => {
            log::info!("ST7789 320x170 i80 panel initialized");
            p
        }
        Err(e) => {
            log::error!("Failed to initialize ST7789 panel: {e:?}");
            loop {
                thread::sleep(Duration::from_secs(5));
            }
        }
    };

    let mut fb = vec![rgb565(10, 14, 20); (LCD_WIDTH as usize) * (LCD_HEIGHT as usize)];

    // BootSplash: dark obsidian background + animated amber/cyan concentric rings
    let bg = rgb565(10, 14, 20);
    let amber = rgb565(255, 176, 32);
    let cyan = rgb565(56, 189, 248);
    let dim = rgb565(30, 41, 59);
    let bar = BOOT_SPLASH_LAYOUT.progress_bar;

    for frame in 0..30u32 {
        fb.fill(bg);
        let pulse = (frame % 10) as i32;
        draw_ring(&mut fb, 160, 52, 34 + pulse / 2, 38 + pulse / 2, amber);
        draw_ring(&mut fb, 160, 52, 22, 26, cyan);
        // Progress bar under MUJINA title area
        fill_rect(&mut fb, bar.x as i32, bar.y as i32, bar.w as i32, bar.h as i32, dim);
        fill_rect(
            &mut fb,
            bar.x as i32,
            bar.y as i32,
            ((frame + 1) * (bar.w as u32) / 30) as i32,
            bar.h as i32,
            amber,
        );
        let _ = panel.draw_full(&fb);
        thread::sleep(Duration::from_millis(50));
    }

    // MainHud: bottom-left CutoffDial + header accent
    let dial = CutoffDial::MAIN_HUD;
    loop {
        fb.fill(bg);
        draw_ring(
            &mut fb,
            dial.cx as i32,
            dial.cy as i32,
            (dial.r_outer - dial.ring_width) as i32,
            dial.r_outer as i32,
            amber,
        );
        draw_ring(
            &mut fb,
            dial.cx as i32,
            dial.cy as i32,
            (dial.r_mid - 2) as i32,
            dial.r_mid as i32,
            cyan,
        );
        // Header strip accent
        fill_rect(&mut fb, 0, 0, LCD_WIDTH as i32, 22, rgb565(18, 24, 34));
        let _ = panel.draw_full(&fb);
        thread::sleep(Duration::from_millis(250));
    }
}
