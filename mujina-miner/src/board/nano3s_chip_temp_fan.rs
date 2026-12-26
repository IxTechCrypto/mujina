//! Fan loop for `fan_chip_temp_target:<C>` (`chip_temp_target_c` in the fan
//! API) while the auto-tuner is off: hold the average chip temperature at the
//! target with as little fan as that takes. The fan harness only knows fixed
//! duties and a curve over outlet temperature, so the loop runs here and sends
//! it duties.
//!
//! Chips that run much cooler than Canaan's 80-90 C make more errors at the
//! same voltage.

use std::time::Duration;

pub(crate) const TICK: Duration = Duration::from_secs(15);
/// Stock's Low mode settles near 18 %.
const DUTY_MIN: f32 = 10.0;
/// Enough to get a stopped fan turning again.
const DUTY_RESTART: f32 = 25.0;
/// Most duty to take over with; stock's High needs about 36%.
const DUTY_START_MAX: f32 = 35.0;
/// The hottest chip runs about 4 C over the average. The driver drops the
/// clocks at 97 C, so go to full fan before that.
/// Stock's High settles with its hottest chip here. Steering by it as well
/// keeps a chain with one warm chip clear of the full-fan limit below.
const HOTTEST_TARGET_C: f32 = 94.0;
const FULL_ON_MAX_C: f32 = 96.0;
const FULL_OFF_MAX_C: f32 = 91.0;
/// Percent of duty per degree of change, and per degree of error each tick.
/// The heatsink takes minutes to respond, so react mainly to the trend.
const GAIN_TREND: f32 = 3.0;
const GAIN_ERROR: f32 = 0.15;

pub(crate) struct ChipTempFan {
    duty: f32,
    last_avg_c: Option<f32>,
    full: bool,
    sent: Option<u8>,
}

impl ChipTempFan {
    /// Take over from whatever the fan is doing now.
    pub(crate) fn new(current_percent: Option<u8>) -> Self {
        // The fan runs flat out while the miner boots; carrying that on would
        // hold cold chips cold. The full-fan limits still apply from here.
        let duty = current_percent.map_or(100.0, |p| f32::from(p).clamp(DUTY_MIN, DUTY_START_MAX));
        Self { duty, last_avg_c: None, full: false, sent: None }
    }

    pub(crate) fn sent(&self) -> Option<u8> {
        self.sent
    }

    /// One tick. Returns a duty to send, or `None` to leave the fan alone.
    pub(crate) fn step(&mut self, avg_c: f32, max_c: f32, target_c: f32, rpm: Option<u32>) -> Option<u8> {
        let plausible = |t: f32| t.is_finite() && (1.0..150.0).contains(&t);
        if !plausible(avg_c) || !plausible(max_c) {
            // Blind: cool as hard as possible.
            self.full = true;
            self.last_avg_c = None;
        } else {
            self.full = max_c >= FULL_ON_MAX_C || (self.full && max_c > FULL_OFF_MAX_C);
            let trend = self.last_avg_c.map_or(0.0, |last| avg_c - last);
            self.last_avg_c = Some(avg_c);
            let change = GAIN_TREND * trend + GAIN_ERROR * (avg_c - target_c).max(max_c - HOTTEST_TARGET_C);
            self.duty = (self.duty + change).clamp(DUTY_MIN, 100.0);
            if rpm == Some(0) {
                self.duty = self.duty.max(DUTY_RESTART);
            }
        }
        let duty = if self.full { 100 } else { self.duty.round() as u8 };
        if self.sent == Some(duty) {
            return None;
        }
        self.sent = Some(duty);
        Some(duty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Heatsink model fitted to one Nano 3S: rise = W * (0.27 + 460 / rpm),
    /// time constant about 300 s, 65 rpm per percent of duty.
    struct Heatsink {
        avg_c: f32,
        room_c: f32,
    }

    impl Heatsink {
        fn run(&mut self, fan: &mut ChipTempFan, duty: &mut u8, watts: f32, target: f32, minutes: u32) -> (f32, f32) {
            let (mut low, mut high) = (f32::MAX, f32::MIN);
            for _ in 0..minutes * 4 {
                let rpm = f32::from(*duty) * 65.0;
                let settled = self.room_c + watts * (0.27 + 460.0 / rpm);
                self.avg_c += (settled - self.avg_c) * (1.0 - (-15.0f32 / 300.0).exp());
                // The board reports whole tenths.
                let seen = (self.avg_c * 10.0).round() / 10.0;
                if let Some(d) = fan.step(seen, seen + watts * 0.045, target, Some(rpm as u32)) {
                    *duty = d;
                }
                low = low.min(self.avg_c);
                high = high.max(self.avg_c);
            }
            (low, high)
        }
    }

    #[test]
    fn holds_the_target_at_low_medium_and_high_power() {
        for (watts, target) in [(62.0, 80.0), (95.0, 85.0), (131.0, 90.0)] {
            for room_c in [12.0, 22.0, 30.0] {
                let mut sink = Heatsink { avg_c: room_c, room_c };
                let (mut fan, mut duty) = (ChipTempFan::new(Some(35)), 35);
                let (_, peak) = sink.run(&mut fan, &mut duty, watts, target, 40);
                assert!(peak < target + 2.5, "{watts} W, room {room_c}: peak {peak}");
                let (low, high) = sink.run(&mut fan, &mut duty, watts, target, 30);
                // A cold room can hold Low under its target at minimum fan.
                let at_hottest = (low + watts * 0.045 - HOTTEST_TARGET_C).abs() < 1.5;
                let at_minimum = f32::from(duty) <= DUTY_MIN;
                assert!(high < target + 1.5 && (low > target - 1.5 || at_minimum || at_hottest), "{watts} W, room {room_c}: {low}..{high} at {duty}%");
            }
        }
    }

    #[test]
    fn low_to_high_does_not_reach_the_clock_cut() {
        let mut sink = Heatsink { avg_c: 22.0, room_c: 26.0 };
        let (mut fan, mut duty) = (ChipTempFan::new(Some(35)), 35);
        sink.run(&mut fan, &mut duty, 62.0, 80.0, 40);
        // Stock overshoots to about 143 W while ramping.
        let (_, peak) = sink.run(&mut fan, &mut duty, 143.0, 90.0, 30);
        assert!(peak + 4.0 < 97.0, "hottest chip {}", peak + 4.0);
    }

    #[test]
    fn medium_to_high_stays_quiet() {
        let mut sink = Heatsink { avg_c: 22.0, room_c: 22.0 };
        let (mut fan, mut duty) = (ChipTempFan::new(Some(35)), 35);
        sink.run(&mut fan, &mut duty, 95.0, 85.0, 40);
        let mut loudest = 0;
        for _ in 0..160 {
            sink.run(&mut fan, &mut duty, 131.0, 90.0, 1);
            loudest = loudest.max(duty);
        }
        assert!(loudest < 60, "{loudest}%");
        assert!(sink.avg_c + 131.0 * 0.045 < 95.0, "{}", sink.avg_c);
    }

    #[test]
    fn full_fan_when_hot_or_blind() {
        let mut fan = ChipTempFan::new(Some(20));
        assert_eq!(fan.step(80.0, 84.0, 85.0, None), Some(19));
        assert_eq!(fan.step(90.0, 96.5, 85.0, None), Some(100));
        // Stays on until clearly cooler.
        assert_eq!(fan.step(88.0, 92.0, 85.0, None), None);
        assert!(fan.step(85.0, 89.0, 85.0, None).unwrap() < 100);
        for bad in [f32::NAN, 0.0, -40.0, 900.0] {
            let mut fan = ChipTempFan::new(Some(20));
            assert_eq!(fan.step(bad, 80.0, 85.0, None), Some(100));
        }
        assert_eq!(ChipTempFan::new(None).step(60.0, 64.0, 85.0, None), Some(96));
    }

    #[test]
    fn a_stopped_fan_is_restarted() {
        let mut fan = ChipTempFan::new(Some(10));
        assert_eq!(fan.step(60.0, 64.0, 80.0, Some(0)), Some(25));
    }
}
