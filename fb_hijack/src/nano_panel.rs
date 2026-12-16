use super::{panel::*, *};
#[cfg(not(test))]
#[path = "panel_link.rs"]
mod link;
#[cfg(not(test))]
fn request(cmd: &str) -> String {
    use std::io::ErrorKind;
    match link::call(
        std::path::Path::new(link::DIR),
        cmd,
        Duration::from_millis(1200),
    ) {
        Ok(reply) if !reply.is_empty() => reply,
        Ok(_) => "Empty response".into(),
        Err(err) => {
            eprintln!("Panel request failed: {err}");
            match err.kind() {
                ErrorKind::NotFound
                    if !fs::read_to_string("/proc/net/route")
                        .unwrap_or_default()
                        .contains("wlan0") =>
                {
                    "Check Wi-Fi"
                }
                ErrorKind::NotFound => "Panel not ready",
                ErrorKind::PermissionDenied => "Panel permissions",
                ErrorKind::TimedOut => "Panel timeout",
                _ => "Panel I/O error",
            }
            .into()
        }
    }
}
fn panel_error(state: &str) -> String {
    if matches!(
        state,
        "Check Wi-Fi"
            | "Panel not ready"
            | "Panel permissions"
            | "Panel timeout"
            | "Panel I/O error"
            | "Empty response"
    ) {
        state.into()
    } else {
        "Bad panel reply".into()
    }
}
/// A tap from boot or an externally selected page goes straight to live stats.
pub fn next_page(current: &str) -> &'static str {
    match current.trim() {
        "nano3s" => "nano3s-tuner",
        "nano3s-tuner" => "best-share",
        "best-share" => "ip",
        "ip" => "mujina-logo",
        _ => "nano3s",
    }
}

const TEMP: usize = 0;
const POWER: usize = 1;
const POOL: usize = 2;
const NIGHT: usize = 5;
const SYSTEM: usize = 6;
const EXIT: usize = 7;
const FAN: usize = 8;
const LIGHTS: usize = 9;
const QUICK: usize = 10;
const MAIN: usize = 11;
const TUNER: usize = 12;
const TRIPLE_QUICK: usize = 13;
const SHARE_FORMAT: usize = 14;
const SHARE_FILE: &str = "/data/userconfig/best-share-format.conf";
const SHARE_KEYS: [&str; 2] = ["compact", "scientific"];
const TRIPLE_FILE: &str = "/data/userconfig/panel-triple.conf";
const SHORTCUTS: [usize; 8] = [POWER, TEMP, FAN, POOL, 3, 4, NIGHT, TUNER];
const QUICK_FILE: &str = "/data/userconfig/panel-quick.conf";
fn quick_index(key: &str) -> usize {
    SHORTCUTS
        .iter()
        .position(|&id| KEYS[id] == key.trim())
        .unwrap_or(0)
}
const ROOT: [&str; 15] = [
    "Temp target",
    "Power target",
    "Pool preset",
    "LED effect",
    "LED level",
    "Night mode",
    "System",
    "Exit",
    "Fan preset",
    "Lighting",
    "Double tap",
    "Settings",
    "Auto Tune",
    "Triple tap",
    "Best share format",
];
const KEYS: [&str; 13] = [
    "temp",
    "power",
    "pool",
    "effect",
    "brightness",
    "night",
    "system",
    "",
    "fan",
    "",
    "",
    "",
    "tuner",
];
const FILE: &str = "/tmp/nano_panel";
#[derive(Default)]
pub struct Screen {
    menu: Menu,
    parents: Vec<(Menu, usize)>,
    quick: usize,
    triple: Option<usize>,
    share_format: usize,
    root: usize,
    editing: bool,
    replaces_mode: bool,
    values: Vec<String>,
    note: String,
    toast: String,
    pub quiet: bool,
    previous: String,
}
fn labels(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}
impl Screen {
    pub fn sync_quiet(&mut self) {
        self.quiet = request("current").split_whitespace().nth(5) == Some("true");
    }
    pub fn home(&self) -> bool {
        self.menu.items.is_empty()
    }
    pub fn clear(&mut self) {
        self.editing = false;
        self.parents.clear();
        self.menu = Menu::default();
        self.toast.clear();
        self.previous.clear();
        #[cfg(not(test))]
        let _ = fs::remove_file(FILE);
    }
    pub fn load_preferences(&mut self) {
        self.quick = quick_index(&fs::read_to_string(QUICK_FILE).unwrap_or_default());
        let key = fs::read_to_string(TRIPLE_FILE).unwrap_or_default();
        self.triple = SHORTCUTS.iter().position(|&id| KEYS[id] == key.trim());
        let key = fs::read_to_string(SHARE_FILE).unwrap_or_default();
        self.share_format = usize::from(key.trim() == SHARE_KEYS[1]);
    }
    fn save_preference(&mut self, pos: usize) {
        #[cfg(not(test))]
        {
            let (path, key) = if self.root == SHARE_FORMAT {
                (SHARE_FILE, SHARE_KEYS[pos])
            } else {
                let path = if self.root == TRIPLE_QUICK { TRIPLE_FILE } else { QUICK_FILE };
                (path, SHORTCUTS.get(pos).map_or("toggle-night", |&id| KEYS[id]))
            };
            let temp = format!("{path}.new");
            if fs::write(&temp, key)
                .and_then(|_| fs::rename(&temp, path))
                .is_err()
            {
                self.toast = "Save failed".into();
                return;
            }
        }
        let format_saved = self.root == SHARE_FORMAT;
        if format_saved {
            self.share_format = pos;
        } else if self.root == TRIPLE_QUICK {
            self.triple = (pos < SHORTCUTS.len()).then_some(pos);
        } else {
            self.quick = pos;
        }
        self.return_to_parent();
        self.toast = if format_saved { "Format saved" } else { "Shortcut saved" }.into();
    }
    fn settings(&self) -> Vec<usize> {
        let mut ids = vec![TEMP, POOL, FAN, LIGHTS, TUNER, NIGHT, SHARE_FORMAT, SYSTEM, EXIT];
        if self.quick != 0 && self.triple != Some(0) {
            ids.insert(1, POWER);
        }
        ids
    }
    fn enter(&mut self, id: usize, items: Vec<String>, pos: usize) {
        if !self.home() {
            self.parents
                .push((std::mem::take(&mut self.menu), self.root));
        }
        self.root = id;
        self.menu = Menu {
            items,
            pos,
            confirm: false,
        };
        self.editing = id != MAIN;
    }
    fn open(&mut self, i: usize) {
        self.replaces_mode = false;
        self.values.clear();
        self.note.clear();
        match i {
            MAIN => {
                return self.enter(
                    MAIN,
                    self.settings().iter().map(|&id| ROOT[id].into()).collect(),
                    0,
                )
            }
            LIGHTS => return self.enter(LIGHTS, labels(&[ROOT[3], ROOT[4]]), 0),
            SHARE_FORMAT => {
                return self.enter(i, labels(&["Compact", "Scientific"]), self.share_format);
            }
            SYSTEM => {
                return self.enter(
                    SYSTEM,
                    labels(&[ROOT[QUICK], ROOT[TRIPLE_QUICK], "Pause mining", "Resume mining"]),
                    0,
                )
            }
            QUICK | TRIPLE_QUICK => {
                self.note = "Quick Select".into();
                let mut items: Vec<String> = SHORTCUTS.iter().map(|&id| ROOT[id].into()).collect();
                let pos = if i == TRIPLE_QUICK {
                    items.push("Toggle night".into());
                    self.triple.unwrap_or(SHORTCUTS.len())
                } else {
                    self.quick
                };
                return self.enter(i, items, pos);
            }
            _ => {}
        }
        let state = request("current");
        let fields: Vec<_> = state.split_whitespace().collect();
        if fields.len() != 8 {
            self.toast = panel_error(&state);
            return;
        }
        self.quiet = fields[5] == "true";
        self.values.clear();
        self.note.clear();
        let mut items = vec![];
        let mut pos = 0;
        match i {
            TEMP | POWER => {
                let (choices, unit, suggested): (&[u8], _, _) = if i == POWER {
                    (&[20, 40, 60, 80, 100, 120, 137], "W", 60.)
                } else {
                    (
                        &[30, 35, 40, 45, 50, 55, 60, 65, 70, 75, 80, 85, 90, 95],
                        "C",
                        65.,
                    )
                };
                // The daemon sends watts first, then degrees, independent of menu order.
                let field = if i == POWER { 0 } else { 1 };
                let Ok(current) = fields[field].parse::<f64>() else {
                    self.toast = "Bad panel reply".into();
                    return;
                };
                let label = |value: f64| {
                    if i == POWER && value == 137.0 {
                        "MAX".to_owned()
                    } else {
                        format!("{value} {unit}")
                    }
                };
                let initial = if current == 0. {
                    self.note = "No saved target".into();
                    suggested
                } else {
                    self.values.push("0".into());
                    items.push("Clear target".into());
                    self.note = format!("Saved {}", label(current));
                    current
                };
                let mut nearest = f64::MAX;
                for &v in choices {
                    let distance = (v as f64 - initial).abs();
                    if distance < nearest {
                        pos = items.len();
                        nearest = distance;
                    }
                    self.values.push(v.to_string());
                    items.push(label(f64::from(v)));
                }
                if i == POWER {
                    self.replaces_mode = fields[1] != "0";
                    self.note = if self.replaces_mode {
                        "Clears temp target".into()
                    } else if fields[6].starts_with("power:") {
                        format!("Active {}", label(current))
                    } else {
                        "Starts Auto Tune".into()
                    };
                } else if fields[6] != "off" || fields[2] != "0" {
                    self.replaces_mode = true;
                    self.note = "Stops Auto Tune".into()
                }
            }
            TUNER => {
                items = labels(&["Off", "Quiet", "Efficient", "Balanced", "Max hash"]);
                self.values = labels(&["off", "quiet", "efficient", "balanced", "max_hash"]);
                let mode = fields[6];
                if let Some(idx) = self.values.iter().position(|v| v == mode) {
                    pos = idx;
                } else {
                    pos = items.len();
                    items.push(if let Some(w) = mode.strip_prefix("power:") {
                        format!("Power {w} W")
                    } else {
                        "Hashrate target".into()
                    });
                    self.values.push("keep".into());
                }
                self.note = format!("Active: {}", items[pos]);
                if mode != "off" {
                    let cont = fields[7] == "true";
                    items.push(
                        if cont {
                            "Continuous off"
                        } else {
                            "Continuous on"
                        }
                        .into(),
                    );
                    self.values.push(
                        if cont {
                            "continuous_off"
                        } else {
                            "continuous_on"
                        }
                        .into(),
                    );
                }
            }
            POOL => {
                let reply = request("pools");
                if !reply.starts_with("Saved split\n") {
                    self.toast = reply;
                    return;
                }
                items = reply.lines().map(str::to_owned).collect();
                self.values = (0..items.len()).map(|n| n.to_string()).collect();
            }
            3 => {
                items = labels(&[
                    "auto", "off", "solid", "breathe", "rainbow", "blink", "chase", "scanner",
                ]);
                pos = items.iter().position(|s| s == fields[3]).unwrap_or(0);
                self.values = items.clone();
                self.note = format!("Set: {}", fields[3]);
            }
            4 => {
                items = labels(&["10%", "25%", "50%", "75%", "100%"]);
                self.values = labels(&["26", "64", "128", "191", "255"]);
                pos = self.values.iter().position(|s| s == fields[4]).unwrap_or(2);
                self.note = "Manual effects".into();
            }
            NIGHT => {
                items = labels(&["Night on", "Night off"]);
                self.values = labels(&["on", "off"]);
                pos = self.quiet as usize;
                self.note = "LEDs and sound".into();
            }
            FAN => {
                let fan = request("fan");
                if !matches!(fan.as_str(), "Auto" | "Full speed") && !fan.ends_with("%") {
                    self.toast = fan;
                    return;
                }
                items = labels(&["Auto", "Full speed"]);
                self.values = labels(&["auto", "full"]);
                pos = usize::from(fan == "Full speed");
                self.note = format!("Set: {fan}");
            }
            _ => return,
        }
        self.enter(i, items, pos);
    }
    fn return_to_parent(&mut self) {
        if let Some((mut menu, id)) = self.parents.pop() {
            if id == MAIN {
                let selected = menu.items[menu.pos].clone();
                menu.items = self.settings().iter().map(|&id| ROOT[id].into()).collect();
                menu.pos = menu
                    .items
                    .iter()
                    .position(|name| name == &selected)
                    .unwrap_or(0);
            }
            self.menu = menu;
            self.root = id;
            self.editing = id != MAIN;
            self.note.clear();
        } else {
            self.clear()
        }
    }
    fn needs_review(&self) -> bool {
        self.editing
            && (self.root == POOL
                || (self.root == TUNER && self.values[self.menu.pos] != "keep")
                || (matches!(self.root, TEMP | POWER) && self.replaces_mode)
                || (self.root == SYSTEM && self.menu.pos >= 2)
                || (self.root == POWER && self.values[self.menu.pos] == "0"))
    }
    pub fn act(&mut self, g: Gesture) {
        use Gesture::*;
        self.toast.clear();
        if self.home() {
            match g {
                Next => toggle_page(),
                Previous => self.open(SHORTCUTS[self.quick]),
                Select => self.open(MAIN),
                Back => self.open(SYSTEM),
                Triple => {
                    if let Some(pos) = self.triple {
                        return self.open(SHORTCUTS[pos]);
                    }
                    let state = request("current");
                    match state.split_whitespace().nth(5) {
                        Some("true") => self.night(false),
                        Some("false") => self.night(true),
                        _ => self.toast = panel_error(&state),
                    }
                }
            }
            return;
        }
        match self.menu.navigate(g, self.needs_review()) {
            Action::Stay => {}
            Action::Cancel => self.return_to_parent(),
            Action::Apply(i) if self.root == MAIN => {
                let id = self.settings()[i];
                if id == EXIT {
                    self.clear()
                } else {
                    self.open(id)
                }
            }
            Action::Apply(i) if self.root == LIGHTS => self.open([3, 4][i]),
            Action::Apply(0) if self.root == SYSTEM => self.open(QUICK),
            Action::Apply(1) if self.root == SYSTEM => self.open(TRIPLE_QUICK),
            Action::Apply(i) if matches!(self.root, QUICK | TRIPLE_QUICK | SHARE_FORMAT) => self.save_preference(i),
            Action::Apply(i) if self.root == TUNER && self.values[i] == "keep" => {
                self.return_to_parent()
            }
            Action::Apply(i) => {
                let id = self.root;
                let cmd = if id == SYSTEM {
                    format!("system {}", i - 2)
                } else {
                    format!("{} {}", KEYS[id], self.values[i])
                };
                self.return_to_parent();
                if id == NIGHT {
                    self.night(i == 0)
                } else {
                    self.toast = request(&cmd)
                }
            }
        }
    }
    fn night(&mut self, on: bool) {
        self.toast = request(if on { "night on" } else { "night off" });
        if self.toast.starts_with("Night ") {
            self.quiet = on
        }
    }
    pub fn draw(&mut self, held: u64, idle: u64) {
        if idle >= 15000 && held == 0 {
            self.clear();
            return;
        }
        if idle > 1800 {
            self.toast.clear()
        }
        let home = self.home();
        if home && held < 300 && self.toast.is_empty() {
            if !self.previous.is_empty() {
                self.clear()
            }
            return;
        }
        let m = &self.menu;
        let mut title = "SETTINGS";
        let mut value = if home {
            "Hold to open"
        } else {
            &m.items[m.pos]
        };
        let mut note = String::new();
        let mut hint = "Tap next   2x prev";
        let mut action = "Hold open  3x back";
        let mut progress = (m.pos + 1) * 100 / m.items.len().max(1);
        if !home && self.editing {
            title = ROOT[self.root];
            note = if self.root == SHARE_FORMAT {
                ["123M / 1.23G", "1.2300e+08"][m.pos].into()
            } else if self.root == POOL {
                if m.pos == 0 {
                    "Restore weights"
                } else {
                    "Save 100% share"
                }
                .into()
            } else {
                self.note.clone()
            };
            action = "Hold save  3x back";
            if self.root == LIGHTS || (self.root == SYSTEM && m.pos < 2) {
                action = "Hold open  3x back";
            }
            if self.root < 2 {
                hint = "Tap +   2x -";
                action = "Hold save  3x back";
            }
            if self.needs_review() {
                action = "Hold check 3x back"
            }
            if m.confirm {
                title = "CONFIRM";
                if self.root == TUNER {
                    note = match self.values[m.pos].as_str() {
                        "off" => "Stop Auto Tune",
                        "continuous_on" | "continuous_off" => "Keep current mode",
                        _ => "Replaces targets",
                    }
                    .into();
                }
                hint = "Tap to go back";
                action = "Hold save  3x back"
            }
        }
        if !home && !m.confirm && note.is_empty() {
            note = format!("{} / {}", m.pos + 1, m.items.len());
        }
        if !self.toast.is_empty() {
            title = "PANEL";
            value = &self.toast;
            hint = "";
            action = "";
            note.clear()
        }
        if held >= 300 {
            let back = back_ms(home);
            if home {
                value = if held >= back { "System" } else { "Settings" }
            }
            hint = if home {
                "4s for system"
            } else {
                "3s to go back"
            };
            action = if held >= back {
                if home {
                    "Release to open"
                } else {
                    "Release to go back"
                }
            } else if held >= SELECT_MS {
                "Release now"
            } else {
                "Keep holding"
            };
            progress = if held < SELECT_MS {
                (held * 100 / SELECT_MS) as usize
            } else {
                100
            };
        }
        let data = format!("{progress}\n{title}\n{value}\n{note}\n{hint}\n{action}\n");
        if data != self.previous
            && fs::write("/tmp/nano_panel.new", &data)
                .and_then(|_| fs::rename("/tmp/nano_panel.new", FILE))
                .is_ok()
        {
            self.previous = data
        }
    }
}

#[cfg(test)]
fn request(cmd: &str) -> String {
    match cmd {
        "current" => "100 0 0 auto 128 false power:100 false",
        "pools" => "Saved split\n1 example.org",
        "pool 1" => "Switch queued",
        "power 137" => "137 W queued",
        "power 120" => "Request queued",
        "tuner balanced" => "Tuner updated",
        "tuner off" => "Tuner updated",
        "tuner continuous_on" => "Tuner updated",
        "night on" => "Night on",
        "fan" => "Auto",
        "fan full" => "Fan requested",
        "brightness 191" => "LED updated",
        _ => panic!("Unexpected command: {cmd}"),
    }
    .into()
}
#[cfg(test)]
mod tests {
    use super::*;
    use Gesture::*;
    #[test]
    fn dashboard_cycle_keeps_only_mujina_branding() {
        for page in ["ixlogo", "plasma", "parasite-logo", "", "wifi-setup"] {
            assert_eq!(next_page(page), "nano3s");
        }
        let mut page = "nano3s\n";
        for expected in ["nano3s-tuner", "best-share", "ip", "mujina-logo", "nano3s"] {
            page = next_page(page);
            assert_eq!(page, expected);
        }
    }
    #[test]
    fn double_opens_without_applying() {
        let mut s = Screen::default();
        s.act(Previous);
        assert_eq!(s.menu.items[s.menu.pos], "100 W");
        s.act(Next);
        s.act(Select);
        assert!(s.home());
        assert_eq!(s.toast, "Request queued");
    }
    #[test]
    fn pool_requires_second_hold() {
        let mut s = Screen::default();
        s.act(Select);
        s.act(Next);
        s.act(Select);
        s.act(Next);
        s.act(Select);
        assert!(s.menu.confirm);
        s.act(Next);
        assert!(!s.menu.confirm);
        s.act(Select);
        s.act(Select);
        assert_eq!(s.toast, "Switch queued");
        assert!(!s.editing);
        assert_eq!(s.menu.items[s.menu.pos], "Pool preset");
    }
    #[test]
    fn timeout_discards_edits() {
        let mut s = Screen::default();
        s.act(Back);
        s.act(Next);
        s.act(Next);
        assert_eq!(s.menu.items[s.menu.pos], "Pause mining");
        s.act(Select);
        assert!(s.menu.confirm);
        s.draw(0, 15000);
        assert!(s.home());
        assert!(s.toast.is_empty());
    }
    #[test]
    fn power_is_shortcut_only_and_clear_requires_review() {
        let mut s = Screen::default();
        s.act(Select);
        assert_eq!(
            s.menu.items,
            [
                "Temp target",
                "Pool preset",
                "Fan preset",
                "Lighting",
                "Auto Tune",
                "Night mode",
                "Best share format",
                "System",
                "Exit"
            ]
        );
        s.act(Previous);
        s.act(Select);
        assert!(s.home());
        s.act(Previous);
        for _ in 0..3 {
            s.act(Next)
        }
        assert_eq!(s.menu.items[s.menu.pos], "Clear target");
        s.act(Select);
        assert!(s.menu.confirm);
        s.act(Next);
        s.act(Back);
        assert!(s.home());
    }
    #[test]
    fn max_power_is_137() {
        let mut s = Screen::default();
        s.act(Previous);
        s.act(Next);
        s.act(Next);
        assert_eq!(s.menu.items[s.menu.pos], "MAX");
        assert_eq!(s.menu.pos + 1, s.menu.items.len());
        s.act(Select);
        assert_eq!(s.toast, "137 W queued");
    }
    #[test]
    fn numeric_steps_and_cancel() {
        let mut s = Screen::default();
        s.act(Previous);
        assert_eq!(s.values, ["0", "20", "40", "60", "80", "100", "120", "137"]);
        s.act(Next);
        s.act(Triple);
        assert!(s.home() && !s.quiet);
        assert!(s.toast.is_empty());
        s.act(Select);
        assert_eq!(s.menu.items[s.menu.pos], "Temp target");
        s.act(Select);
        assert_eq!(s.menu.items[s.menu.pos], "65 C");
        s.act(Previous);
        assert_eq!(s.menu.items[s.menu.pos], "60 C");
        assert_eq!(
            s.values,
            ["30", "35", "40", "45", "50", "55", "60", "65", "70", "75", "80", "85", "90", "95"]
        );
        s.act(Back);
        assert!(!s.editing && s.menu.pos == TEMP);
        s.act(Triple);
        assert!(s.home());
    }
    #[test]
    fn exit_during_confirmation() {
        let mut s = Screen::default();
        s.act(Back);
        s.act(Next);
        s.act(Next);
        assert_eq!(s.menu.items[s.menu.pos], "Pause mining");
        s.act(Select);
        assert!(s.menu.confirm);
        s.act(Triple);
        assert!(s.editing && !s.menu.confirm);
        s.act(Triple);
        assert!(s.home() && !s.quiet);
    }
    #[test]
    fn back_tracks_the_actual_entry_point() {
        for back in [Triple, Back] {
            let mut s = Screen::default();
            s.act(Select);
            s.act(Previous);
            s.act(Previous);
            s.act(Select);
            s.act(Previous);
            s.act(Select);
            assert!(s.menu.confirm);
            s.act(back);
            assert!(!s.menu.confirm && s.editing);
            assert_eq!(s.menu.items[s.menu.pos], "Resume mining");
            s.act(back);
            assert!(!s.editing);
            assert_eq!(s.menu.items[s.menu.pos], "System");
            s.act(back);
            assert!(s.home());
            s.act(Back);
            s.act(back);
            assert!(s.home());
        }
    }
    #[test]
    fn quick_select_changes_editor_not_device() {
        assert_eq!(quick_index("unknown"), 0);
        assert_eq!(quick_index("fan\n"), 2);
        let mut s = Screen::default();
        for g in [Back, Select, Next, Next, Select] {
            s.act(g)
        }
        assert_eq!(s.root, SYSTEM);
        assert_eq!(s.quick, 2);
        s.act(Back);
        assert!(s.home());
        s.act(Previous);
        assert_eq!(s.root, FAN);
        assert_eq!(s.menu.items, ["Auto", "Full speed"]);
        s.act(Next);
        s.act(Select);
        assert_eq!(s.toast, "Fan requested");
        s.act(Select);
        assert_eq!(s.menu.items[1], "Power target");
        s.act(Next);
        s.act(Select);
        assert_eq!(s.root, POWER);
    }
    #[test]
    fn lighting_preserves_both_parent_levels() {
        let mut s = Screen::default();
        for g in [Select, Next, Next, Next, Select] {
            s.act(g)
        }
        assert_eq!(s.menu.items, ["LED effect", "LED level"]);
        s.act(Select);
        assert_eq!(s.root, 3);
        s.act(Triple);
        s.act(Next);
        s.act(Select);
        s.act(Next);
        s.act(Select);
        assert_eq!(s.toast, "LED updated");
        assert_eq!(s.menu.items[s.menu.pos], "LED level");
        s.act(Back);
        assert_eq!(s.menu.items[s.menu.pos], "Lighting");
    }
    #[test]
    fn quick_select_cancel_preserves_default() {
        let mut s = Screen::default();
        for g in [Back, Select, Next, Triple, Back, Previous] {
            s.act(g)
        }
        assert_eq!(s.root, POWER);
    }
    #[test]
    fn auto_tune_live_target_and_confirmed_changes() {
        for (steps, label) in [(1, "Continuous on"), (2, "Off"), (5, "Balanced")] {
            let mut s = Screen::default();
            s.act(Select);
            for _ in 0..4 {
                s.act(Next)
            }
            s.act(Select);
            assert_eq!(s.menu.items[s.menu.pos], "Power 100 W");
            for _ in 0..steps {
                s.act(Next)
            }
            assert_eq!(s.menu.items[s.menu.pos], label);
            s.act(Select);
            assert!(s.menu.confirm);
            s.act(Select);
            assert_eq!(s.toast, "Tuner updated");
            assert_eq!(s.menu.items[s.menu.pos], "Auto Tune");
        }
    }
    #[test]
    fn triple_shortcut_is_independent_and_keeps_menu_back() {
        let mut s = Screen::default();
        for g in [Back, Next, Select, Next, Next, Select, Back, Triple] {
            s.act(g);
        }
        assert_eq!(s.root, TEMP);
        s.act(Triple);
        assert!(s.home());
        s.act(Previous);
        assert_eq!(s.root, POWER);
        for g in [Triple, Back, Next, Select, Next, Triple, Back, Triple] {
            s.act(g);
        }
        assert_eq!(s.root, TEMP);
    }
    #[test]
    fn best_share_format_saves_only_on_hold() {
        let mut s = Screen::default();
        for g in [Select, Previous, Previous, Previous, Select] {
            s.act(g);
        }
        assert_eq!(s.root, SHARE_FORMAT);
        assert_eq!(s.menu.items[s.menu.pos], "Compact");
        s.act(Next);
        s.act(Triple);
        assert_eq!(s.menu.items[s.menu.pos], "Best share format");
        s.act(Select);
        assert_eq!(s.menu.pos, 0);
        s.act(Next);
        s.act(Select);
        assert_eq!(s.toast, "Format saved");
        s.act(Select);
        assert_eq!(s.menu.items[s.menu.pos], "Scientific");
        assert_eq!(s.quick, 0);
        assert_eq!(s.triple, None);
    }
    #[test]
    fn quiet_shortcut() {
        let mut s = Screen::default();
        s.act(Triple);
        assert!(s.quiet && s.home())
    }
}
