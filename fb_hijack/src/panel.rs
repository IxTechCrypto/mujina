//! Device-independent one-key navigation. Times are monotonic milliseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    Next,
    Previous,
    Triple,
    Select,
    Back,
}
use Gesture::*;
pub const SELECT_MS: u64 = 1500;

fn hold_action(ms: u64, home: bool) -> Option<Gesture> {
    if ms >= back_ms(home) {
        Some(Back)
    } else if ms >= SELECT_MS {
        Some(Select)
    } else {
        None
    }
}

#[derive(Default)]
pub struct Key {
    down: Option<u64>,
    announced: Option<Gesture>,
    released: Option<u64>,
    taps: u8,
}
impl Key {
    // Check before consuming a release in case it falls between polling ticks.
    pub fn take_hold_cue(&mut self, now: u64, home: bool) -> Option<Gesture> {
        let action = hold_action(self.held(now), home)?;
        if self.announced == Some(action) {
            return None;
        }
        self.announced = Some(action);
        Some(action)
    }
    pub fn held(&self, now: u64) -> u64 {
        self.down.map_or(0, |t| now - t)
    }
    pub fn idle(&self) -> bool {
        self.down.is_none() && self.taps == 0
    }
    pub fn update(&mut self, now: u64, event: Option<bool>, home: bool) -> Option<Gesture> {
        let mut result = None;
        if self.down.is_none() && self.taps > 0 && now - self.released.unwrap() >= 290 {
            result = match self.taps {
                1 => Some(Next),
                2 => Some(Previous),
                3 => Some(Triple),
                _ => None,
            };
            self.taps = 0;
        }
        match event {
            Some(true) if self.down.is_none() && self.released.is_none_or(|t| now - t >= 40) => {
                self.announced = None;
                self.down = Some(now)
            }
            Some(false) => {
                if let Some(start) = self.down.take() {
                    self.released = Some(now);
                    let ms = now - start;
                    if let Some(action) = hold_action(ms, home) {
                        self.taps = 0;
                        return Some(action);
                    }
                    if ms >= 25 {
                        self.taps = self.taps.saturating_add(1)
                    }
                }
            }
            _ => {}
        }
        result
    }
}
pub fn back_ms(home: bool) -> u64 {
    if home {
        4000
    } else {
        3000
    }
}

#[test]
fn hold_cues_fire_once_per_threshold_and_reset_between_presses() {
    for home in [true, false] {
        let mut key = Key::default();
        key.update(0, Some(true), home);
        assert_eq!(key.take_hold_cue(1499, home), None);
        assert_eq!(key.take_hold_cue(1500, home), Some(Select));
        assert_eq!(key.take_hold_cue(back_ms(home) - 1, home), None);
        assert_eq!(key.take_hold_cue(back_ms(home), home), Some(Back));
        assert_eq!(key.take_hold_cue(4100, home), None);
        assert_eq!(key.update(4100, Some(false), home), Some(Back));
        key.update(4200, Some(true), home);
        assert_eq!(key.take_hold_cue(5701, home), Some(Select));
        assert_eq!(key.update(5701, Some(false), home), Some(Select));
        assert_eq!(key.take_hold_cue(5800, home), None);
    }
}
#[derive(Default)]
pub struct Menu {
    pub items: Vec<String>,
    pub pos: usize,
    pub confirm: bool,
}
#[derive(Debug, PartialEq)]
pub enum Action {
    Stay,
    Cancel,
    Apply(usize),
}
impl Menu {
    pub fn navigate(&mut self, g: Gesture, review: bool) -> Action {
        use Action::*;
        if self.confirm {
            self.confirm = false;
            return if g == Select { Apply(self.pos) } else { Stay };
        }
        let n = self.items.len();
        match g {
            Next => self.pos = (self.pos + 1) % n,
            Previous => self.pos = (self.pos + n - 1) % n,
            Select if review => self.confirm = true,
            Select => return Apply(self.pos),
            Back | Triple => return Cancel,
        }
        Stay
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn taps() {
        for count in 1..=4 {
            let mut k = Key::default();
            for i in 0..count {
                assert_eq!(k.update(i * 160, Some(true), true), None);
                assert_eq!(k.update(i * 160 + 75, Some(false), true), None);
            }
            assert_eq!(
                k.update(1200, None, true),
                [None, Some(Next), Some(Previous), Some(Triple), None][count as usize]
            );
            assert!(k.idle());
        }
    }
    #[test]
    fn three_taps_inside_menu() {
        let mut k = Key::default();
        for i in 0..3 {
            assert_eq!(k.update(i * 160, Some(true), false), None);
            assert_eq!(k.update(i * 160 + 75, Some(false), false), None);
        }
        assert_eq!(k.update(700, None, false), Some(Triple));
    }
    #[test]
    fn release_only() {
        for (home, ms, g) in [
            (true, 1500, Select),
            (true, 3999, Select),
            (true, 4000, Back),
            (false, 3000, Back),
        ] {
            let mut k = Key::default();
            k.update(0, Some(true), home);
            assert_eq!(k.update(ms, None, home), None);
            assert_eq!(k.update(ms, Some(false), home), Some(g));
        }
    }
    #[test]
    fn review_is_explicit() {
        let mut m = Menu {
            items: vec!["A".into(), "B".into()],
            ..Default::default()
        };
        m.navigate(Previous, true);
        assert_eq!(m.pos, 1);
        assert_eq!(m.navigate(Select, true), Action::Stay);
        assert_eq!(m.navigate(Back, true), Action::Stay);
        assert!(!m.confirm);
        m.navigate(Select, true);
        assert_eq!(m.navigate(Select, true), Action::Apply(1));
        m.navigate(Next, true);
        assert_eq!(m.pos, 0);
    }
}
