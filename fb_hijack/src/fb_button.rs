//! Button controller for Avalon Nano3s.
//! event2 is exclusively grabbed for display/mode control; event1 supplies
//! audible confirmation through the PWM beeper. event0 (system reset) is not touched.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::raw::{c_int, c_ulong};
use std::thread;
use std::time::{Duration, Instant};

const BUTTON_DEV: &str = "/dev/input/event2";
const BEEPER_DEV: &str = "/dev/input/event1";
const PAGE_FILE: &str = "/tmp/fb_page";
const EV_KEY: u16 = 0x01;
const EV_SND: u16 = 0x12;
const EV_SYN: u16 = 0x00;
const SND_TONE: u16 = 0x02;
const EVIOCGRAB: c_ulong = 0x4004_4590;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
}

fn write_event(file: &mut File, typ: u16, code: u16, value: i32) -> std::io::Result<()> {
    // struct input_event on the K230's 64-bit Linux ABI: timeval + type/code/value.
    let mut event = [0u8; 24];
    event[16..18].copy_from_slice(&typ.to_ne_bytes());
    event[18..20].copy_from_slice(&code.to_ne_bytes());
    event[20..24].copy_from_slice(&value.to_ne_bytes());
    file.write_all(&event)
}

fn beep(beeper: &mut File, hz: i32, millis: u64) {
    let _ = write_event(beeper, EV_SND, SND_TONE, hz);
    let _ = write_event(beeper, EV_SYN, 0, 0);
    thread::sleep(Duration::from_millis(millis));
    let _ = write_event(beeper, EV_SND, SND_TONE, 0);
    let _ = write_event(beeper, EV_SYN, 0, 0);
}

mod nano_panel;
mod panel;

fn toggle_page() {
    let current = fs::read_to_string(PAGE_FILE).unwrap_or_default();
    let next = nano_panel::next_page(&current);
    if let Err(e) = fs::write(PAGE_FILE, format!("{next}\n")) {
        eprintln!("fb_button: write {PAGE_FILE} failed: {e}");
    }
}

fn main() {
    let mut button = OpenOptions::new()
        .read(true)
        .open(BUTTON_DEV)
        .unwrap_or_else(|e| panic!("open {BUTTON_DEV}: {e}"));
    let grabbed = unsafe { ioctl(button.as_raw_fd(), EVIOCGRAB, 1i32) };
    if grabbed != 0 {
        panic!(
            "EVIOCGRAB {BUTTON_DEV} failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let mut beeper = OpenOptions::new()
        .write(true)
        .open(BEEPER_DEV)
        .unwrap_or_else(|e| panic!("open {BEEPER_DEV}: {e}"));
    eprintln!("fb_button: exclusively controlling {BUTTON_DEV}; event0 reset remains unchanged");

    // Keep PWM duration out of the input and redraw loop. Drop stale feedback.
    let (tones, receiver) = std::sync::mpsc::sync_channel::<(Instant, i32, u64)>(1);
    thread::spawn(move || {
        for (queued, hz, ms) in receiver {
            if queued.elapsed() < Duration::from_millis(40) {
                beep(&mut beeper, hz, ms);
            }
        }
    });
    let mut screen = nano_panel::Screen::default();
    screen.clear();
    screen.load_preferences();
    screen.sync_quiet();
    let mut key = panel::Key::default();
    let start = Instant::now();
    let mut last = 0;
    let mut event = [0u8; 24];
    loop {
        let mut fds = PollFd {
            fd: button.as_raw_fd(),
            events: 1,
            revents: 0,
        };
        let timeout = if key.idle() && last == 0 { -1 } else {
            let held = key.held(start.elapsed().as_millis() as u64);
            let next = if held < panel::SELECT_MS { panel::SELECT_MS } else { panel::back_ms(screen.home()) };
            if held < next { (next - held).min(25) as i32 } else { 25 }
        };
        let ready = unsafe { poll(&mut fds, 1, timeout) };
        let mut edge = None;
        if ready > 0 {
            if button.read_exact(&mut event).is_err() {
                break;
            }
            if u16::from_ne_bytes([event[16], event[17]]) == EV_KEY {
                edge = match i32::from_ne_bytes(event[20..24].try_into().unwrap()) {
                    0 => Some(false),
                    1 => Some(true),
                    _ => None,
                };
            }
        }
        let now = start.elapsed().as_millis() as u64;
        let idle_before_press = last == 0;
        if edge.is_some() {
            last = now.max(1)
        }
        if let Some(cue) = key.take_hold_cue(now, screen.home()) {
            if !screen.quiet {
                let ms = if cue == panel::Gesture::Select { 33 } else { 42 };
                let _ = tones.try_send((Instant::now(), 120, ms));
            }
        }
        if let Some(g) = key.update(now, edge, screen.home()) {
            screen.act(g);
            last = now.max(1);
        }
        if edge == Some(true) && screen.quiet && idle_before_press {
            screen.sync_quiet();
        }
        if edge == Some(true) && !screen.quiet {
            let _ = tones.try_send((Instant::now(), 2200, 15));
        }
        let idle = now.saturating_sub(last);
        screen.draw(key.held(now), idle);
        if key.idle() && idle >= 15000 {
            last = 0
        }
    }
}
