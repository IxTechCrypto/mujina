//! Last line of defence against heat while AutoTune is off.
//!
//! AutoTune lowers the clocks at 97 C itself, but fixed settings have only the
//! fan. If the fan fails or is blocked, slow the chips down, and stop mining
//! if that is not enough either.

/// Same limit as AutoTune's backstop.
const SLOW_C: f32 = super::nano3s_auto_tune::BACKSTOP_TEMP_C as f32;
const STOP_C: f32 = 102.0;
/// With a dead fan at high clocks the chips gain about 3 C per status update,
/// so cut harder than AutoTune does.
const STEP_MHZ: u32 = 60;
const FLOOR_MHZ: u32 = super::nano3s_auto_tune::BACKSTOP_FLOOR_MHZ;

#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    Slow([u32; 4]),
    Stop,
}

/// Call once per fresh status update while mining. Implausible readings are
/// ignored.
pub(crate) fn check(max_c: f32, clocks: [u32; 4]) -> Option<Action> {
    if !max_c.is_finite() || !(SLOW_C..150.0).contains(&max_c) {
        return None;
    }
    if max_c >= STOP_C || clocks[0] <= FLOOR_MHZ {
        return Some(Action::Stop);
    }
    Some(Action::Slow(clocks.map(|f| f.saturating_sub(STEP_MHZ).max(FLOOR_MHZ))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIGH: [u32; 4] = [390, 408, 429, 450];

    #[test]
    fn normal_temperatures_are_left_alone() {
        // MaxHash runs its hottest chip at up to 94 C.
        for t in [f32::NAN, -5.0, 0.0, 60.0, 94.0, 96.9, 900.0] {
            assert_eq!(check(t, HIGH), None, "{t}");
        }
    }

    #[test]
    fn slows_first_then_stops() {
        assert_eq!(check(97.0, HIGH), Some(Action::Slow([330, 348, 369, 390])));
        assert_eq!(check(98.0, [120, 140, 160, 180]), Some(Action::Slow([100, 100, 100, 120])));
        assert_eq!(check(98.0, [100, 100, 100, 120]), Some(Action::Stop));
        assert_eq!(check(102.0, HIGH), Some(Action::Stop));
    }

    /// High clocks with the fan stopped dead: a simple heatsink model that
    /// sheds almost nothing without airflow.
    #[test]
    fn a_dead_fan_in_high_ends_in_a_stop_before_110() {
        let (mut avg, mut clocks, mut peak) = (89.0f32, HIGH, 0.0f32);
        for _ in 0..200 {
            let watts = 25.0 + 106.0 * clocks[0] as f32 / 390.0;
            avg += (watts - (avg - 22.0) / 3.0) * 15.0 / 640.0;
            let max = avg + watts * 0.045;
            peak = peak.max(max);
            match check(max, clocks) {
                Some(Action::Stop) => {
                    assert!(peak < 110.0, "{peak}");
                    return;
                }
                Some(Action::Slow(f)) => clocks = f,
                None => {}
            }
        }
        panic!("never stopped, at {avg} C");
    }
}
