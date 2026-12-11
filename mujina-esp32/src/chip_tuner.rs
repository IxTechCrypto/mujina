//! Stage-2 per-chip parallel-rail PLL optimizer for 4x BM1370.

pub const CHIPS: usize = 4;
pub const PLL_STEP_MHZ: f32 = 6.25;
pub const PLL_MAX_OFFSET_MHZ: f32 = 50.0;
const MAX_STEPS: i8 = 8; // 8 * 6.25 = 50
pub const RAMP_START_MHZ: f32 = 56.25;
pub const SAFE_FREQ_MHZ: f32 = 495.0;
pub const SAFE_MV: u32 = 1150;

/// BM1370 die sweet spot (`58..=61` deg C, nominal `60` C) and thermal limits (deg C).
pub const TEMP_TARGET_MIN_C: f32 = 58.0;
pub const TEMP_TARGET_NOMINAL_C: f32 = 60.0;
pub const TEMP_TARGET_C: f32 = 63.0;
pub const TEMP_HOT_C: f32 = 65.0;
pub const TEMP_CRIT_C: f32 = 75.0;
pub const VR_TEMP_LIMIT_C: f32 = 100.0;
pub const ERR_LIMIT_PCT: f32 = 2.0;
pub const ERR_GOOD_PCT: f32 = 0.5;

/// Reg 0x10 version-rolling value: `65536 * 3000 / hz` (15 MHz IO clock / 5000).
pub fn vr_reg_for_hz(hz: u32) -> u32 {
    if hz == 0 {
        return 0;
    }
    ((65536u64 * 3000 + hz as u64 / 2) / hz as u64) as u32
}

/// Number of ramp steps from 56.25 MHz up to `target_mhz` (inclusive of both ends).
pub fn ramp_len(target_mhz: f32) -> usize {
    if target_mhz <= RAMP_START_MHZ {
        return 1;
    }
    let n = (target_mhz - RAMP_START_MHZ) / PLL_STEP_MHZ;
    let mut k = n as usize;
    if (k as f32) < n {
        k += 1;
    }
    k + 1
}

/// Frequency of ramp step `idx` (never exceeds `target_mhz`).
pub fn ramp_freq(idx: usize, target_mhz: f32) -> f32 {
    let f = RAMP_START_MHZ + PLL_STEP_MHZ * idx as f32;
    if f > target_mhz {
        target_mhz
    } else {
        f
    }
}

/// Factory NerdQX operating point and tuner clock/voltage envelope.
pub const START_FREQ_MHZ: u16 = 777;
pub const START_MV: u16 = 1250;
/// Highest base clock the tuner/manual API may request (per-chip offsets add up to +50 on top).
pub const MAX_BASE_FREQ_MHZ: f32 = 825.0;
pub const MIN_BASE_FREQ_MHZ: f32 = 100.0;
pub const MIN_VCORE_MV: u16 = 950;
pub const MAX_VCORE_MV: u16 = 1280;
/// Lowest duty for the VR (VRM) fan header, and for the ASIC fan header.
pub const VR_FAN_MIN_PCT: u8 = 40;
pub const ASIC_FAN_MIN_PCT: u8 = 25;

/// Core voltage the tuner pairs with a base clock: 1150 mV up to 500 MHz, rising linearly
/// to the factory 1250 mV at 777 MHz and on to the 1280 mV rail limit. 5 mV VID steps.
pub fn vcore_for_freq_mv(freq_mhz: f32) -> u16 {
    let f = if freq_mhz.is_finite() { freq_mhz } else { 500.0 };
    let mv = 1150.0 + (f - 500.0) * (100.0 / 277.0);
    let stepped = ((mv / 5.0).round() * 5.0) as i32;
    stepped.clamp(SAFE_MV as i32, MAX_VCORE_MV as i32) as u16
}

/// VRM temperature the VR fan works to hold (deg C).
pub const VR_TARGET_C: f32 = 35.0;
/// VR fan reaches 100% this many degrees above the target.
pub const VR_FAN_FULL_ABOVE_C: f32 = 10.0;

/// VR fan duty from VRM temperature: `VR_FAN_MIN_PCT` at or below `VR_TARGET_C`, rising
/// linearly to 100% at `VR_TARGET_C + 10`, 100% when the reading is missing. Keeps the
/// regulators as cool as the fan allows.
pub fn vr_fan_duty_pct(vr_temp_c: Option<f32>) -> u8 {
    let Some(t) = vr_temp_c.filter(|t| t.is_finite()) else {
        return 100;
    };
    if t <= VR_TARGET_C {
        return VR_FAN_MIN_PCT;
    }
    if t >= VR_TARGET_C + VR_FAN_FULL_ABOVE_C {
        return 100;
    }
    let span = (100 - VR_FAN_MIN_PCT) as f32;
    (VR_FAN_MIN_PCT as f32 + (t - VR_TARGET_C) / VR_FAN_FULL_ABOVE_C * span).round() as u8
}

/// NerdQX (BM1370) tuner profiles as `(id, label, hint)`. The dashboard builds its profile
/// list from these, so NerdQX never shows Nano 3S wording or targets.
pub const NERDQX_PROFILES: [(&str, &str, &str); 5] = [
    ("quiet", "Quiet", "400 MHz @ 1150 mV, 90 W cap, lowest fan noise"),
    ("efficient", "Efficient", "450 MHz @ 1120 mV, 110 W cap, best J/TH"),
    ("balanced", "Balanced", "512 MHz @ 1150 mV, capped by the PSU tier"),
    ("max_hash", "Max hash", "Climbs toward 825 MHz while dies stay under 58-61 C and under the PSU tier"),
    ("target", "Target (power / hashrate)", "Holds a power (W) or hashrate (TH/s) setpoint"),
];

/// Operating point the board starts mining at, by tuner profile: max-hash starts at the factory
/// 777 MHz / 1250 mV, every other profile at the efficient point (450 MHz / 1120 mV).
pub fn boot_point_for_profile(profile: &str) -> (u16, u16) {
    if profile == "max_hash" {
        (START_FREQ_MHZ, START_MV)
    } else {
        let (f, mv, _) = nerdqx_profile_goal("efficient", 0.0);
        (f as u16, mv)
    }
}

/// Goal `(base MHz, core mV, power cap W)` for a NerdQX tuner profile.
pub fn nerdqx_profile_goal(profile: &str, eff_ceiling_w: f32) -> (f32, u16, f32) {
    match profile {
        "quiet" => (400.0, 1100, 90.0),
        "efficient" => (450.0, 1120, 110.0),
        "max_hash" => (MAX_BASE_FREQ_MHZ, vcore_for_freq_mv(MAX_BASE_FREQ_MHZ), eff_ceiling_w),
        _ => (512.5, 1150, eff_ceiling_w),
    }
}

/// When the TMUX/TMP451 mux is not detected, clamp to a conservative operating point.
pub fn tmux_safe_clamp(tmux_ok: bool, freq_mhz: f32, mv: u32) -> (f32, u32) {
    if tmux_ok {
        return (freq_mhz, mv);
    }
    (
        if freq_mhz > SAFE_FREQ_MHZ { SAFE_FREQ_MHZ } else { freq_mhz },
        if mv > SAFE_MV { SAFE_MV } else { mv },
    )
}

#[derive(Clone, Copy, Debug)]
pub struct TuneInput {
    pub chip_temps_c: [f32; CHIPS],
    pub chip_hashrates_ghs: [f32; CHIPS],
    pub chip_error_pct: [f32; CHIPS],
    pub pin_w: f32,
    pub effective_ceiling_w: f32,
    pub vr_temp_c: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TuneOutput {
    pub offsets_mhz: [f32; CHIPS],
    /// Board over ceiling / VR hot: all chips were stepped down.
    pub board_limited: bool,
    /// Chip needing emergency shutdown (temp >= critical).
    pub critical: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ChipTuneEngine {
    steps: [i8; CHIPS],
}

impl ChipTuneEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn offsets_mhz(&self) -> [f32; CHIPS] {
        let mut o = [0.0; CHIPS];
        for i in 0..CHIPS {
            o[i] = self.steps[i] as f32 * PLL_STEP_MHZ;
        }
        o
    }

    pub fn reset(&mut self) {
        self.steps = [0; CHIPS];
    }

    fn bump(&mut self, i: usize, d: i8) {
        let v = self.steps[i] + d;
        self.steps[i] = v.clamp(-MAX_STEPS, MAX_STEPS);
    }

    /// One tuning iteration (one step of at most 6.25 MHz per chip).
    pub fn step(&mut self, inp: &TuneInput) -> TuneOutput {
        // Fail closed: non-finite board readings count as over-limit.
        let bad_board = !inp.pin_w.is_finite() || !inp.effective_ceiling_w.is_finite() || !inp.vr_temp_c.is_finite();
        let over_power = bad_board || inp.pin_w > inp.effective_ceiling_w;
        let near_power = bad_board || inp.pin_w > inp.effective_ceiling_w * 0.97;
        let vr_hot = bad_board || inp.vr_temp_c >= VR_TEMP_LIMIT_C;
        let board_limited = over_power || vr_hot;
        let mut critical = false;

        // Mean hashrate across live chips, for slice attribution of laggards.
        let mut sum = 0.0;
        for h in inp.chip_hashrates_ghs {
            sum += h;
        }
        let mean = sum / CHIPS as f32;

        for i in 0..CHIPS {
            let t = inp.chip_temps_c[i];
            let e = inp.chip_error_pct[i];
            if t >= TEMP_CRIT_C {
                critical = true;
            }
            let bad_chip = !t.is_finite() || !e.is_finite() || t >= TEMP_HOT_C || e > ERR_LIMIT_PCT;
            if board_limited || bad_chip {
                self.bump(i, -1);
            } else if near_power {
                // hold
            } else if t < TEMP_TARGET_C
                && e < ERR_GOOD_PCT
                && inp.chip_hashrates_ghs[i] >= mean * 0.9
            {
                self.bump(i, 1);
            }
        }
        TuneOutput { offsets_mhz: self.offsets_mhz(), board_limited, critical }
    }
}

/// Goal for Stage-2 per-chip optimization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage2Goal {
    #[default]
    Hashrate,
    Efficiency,
}

/// Phase of the Stage-2 Trial/Judge/Revert per-chip optimizer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage2Phase {
    #[default]
    Baseline,
    Trial { chip: usize, from_steps: i8 },
    Converged,
}

impl Stage2Phase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Trial { .. } => "trial",
            Self::Converged => "converged",
        }
    }
}

/// One 15 s tick of per-chip and board metrics for `Stage2ChipTuner`.
#[derive(Clone, Copy, Debug)]
pub struct Stage2Metrics {
    pub chip_ghs: [f32; CHIPS],
    pub chip_fail_pct: [f32; CHIPS],
    pub die_temp_c: [f32; CHIPS],
    pub board_ths: f32,
    pub board_w: f32,
    pub temp_max_c: f32,
    pub vr_temp_c: f32,
}

/// Configuration for `Stage2ChipTuner` (4 parallel BM1370s).
#[derive(Clone, Copy, Debug)]
pub struct Stage2Config {
    pub settle_ticks: u32,
    pub discard_ticks: u32,
    pub min_steps: i8, // -12 * 6.25 = -75.0 MHz
    pub max_steps: i8, // +8  * 6.25 = +50.0 MHz
    pub chip_margin: f32,
    pub board_guard: f32,
    pub total_guard: f32,
    pub weak_fail_pct: f32,
    pub strong_fail_pct: f32,
    pub max_board_fail_pct: f32,
    pub power_cap_w: f32,
    pub up_power_fraction: f32,
    pub chip_temp_cap_c: f32,
    pub vr_temp_cap_c: f32,
    pub retune_temp_delta_c: f32,
    pub reprobe_windows: u32,
    pub max_reprobe_windows: u32,
}

impl Default for Stage2Config {
    fn default() -> Self {
        Self {
            settle_ticks: 6,
            discard_ticks: 2,
            min_steps: -12,
            max_steps: 8,
            chip_margin: 0.006,
            board_guard: 0.01,
            total_guard: 0.02,
            weak_fail_pct: 2.0,
            strong_fail_pct: 0.5,
            max_board_fail_pct: 3.0,
            power_cap_w: f32::INFINITY,
            up_power_fraction: 0.97,
            chip_temp_cap_c: 62.0,
            vr_temp_cap_c: 90.0,
            retune_temp_delta_c: 5.0,
            reprobe_windows: 6,
            max_reprobe_windows: 48,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Stage2Accum {
    n: u32,
    chip_ghs: [f32; CHIPS],
    chip_fail: [f32; CHIPS],
    die_temp_c: [f32; CHIPS],
    ths: f32,
    w: f32,
    temp: f32,
}

impl Stage2Accum {
    fn add(&mut self, m: &Stage2Metrics) {
        self.n += 1;
        for i in 0..CHIPS {
            self.chip_ghs[i] += m.chip_ghs[i];
            self.chip_fail[i] += m.chip_fail_pct[i];
            self.die_temp_c[i] += m.die_temp_c[i];
        }
        self.ths += m.board_ths;
        self.w += m.board_w;
        self.temp += m.temp_max_c;
    }

    fn mean(&self) -> Stage2Window {
        let n = self.n.max(1) as f32;
        Stage2Window {
            chip_ghs: self.chip_ghs.map(|v| v / n),
            chip_fail: self.chip_fail.map(|v| v / n),
            die_temp_c: self.die_temp_c.map(|v| v / n),
            ths: self.ths / n,
            w: self.w / n,
            temp: self.temp / n,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Stage2Window {
    chip_ghs: [f32; CHIPS],
    chip_fail: [f32; CHIPS],
    die_temp_c: [f32; CHIPS],
    ths: f32,
    w: f32,
    temp: f32,
}

const DEAD_CHIP_GHS: f32 = 1.0;

/// Stage-2 Trial/Judge/Revert per-chip PLL optimizer for 4 parallel BM1370s.
pub struct Stage2ChipTuner {
    cfg: Stage2Config,
    goal: Stage2Goal,
    steps: [i8; CHIPS],
    phase: Stage2Phase,
    acc: Stage2Accum,
    discard: u32,
    baseline: Option<Stage2Window>,
    reference: Option<Stage2Window>,
    done_up: [bool; CHIPS],
    done_down: [bool; CHIPS],
    converged_windows: u32,
    reprobe_after: u32,
    ref_temp: Option<f32>,
    last_event: Option<&'static str>,
}

impl Default for Stage2ChipTuner {
    fn default() -> Self {
        Self::new(Stage2Config::default(), Stage2Goal::Hashrate, [0; CHIPS])
    }
}

impl Stage2ChipTuner {
    pub fn new(cfg: Stage2Config, goal: Stage2Goal, init_steps: [i8; CHIPS]) -> Self {
        Self {
            cfg,
            goal,
            steps: init_steps.map(|s| s.clamp(cfg.min_steps, cfg.max_steps)),
            phase: Stage2Phase::Baseline,
            acc: Stage2Accum::default(),
            discard: 0,
            baseline: None,
            reference: None,
            done_up: [false; CHIPS],
            done_down: [false; CHIPS],
            converged_windows: 0,
            reprobe_after: cfg.reprobe_windows,
            ref_temp: None,
            last_event: None,
        }
    }

    pub fn offsets_mhz(&self) -> [f32; CHIPS] {
        self.steps.map(|s| s as f32 * PLL_STEP_MHZ)
    }

    pub fn committed_offsets_mhz(&self) -> [f32; CHIPS] {
        let mut s = self.steps;
        if let Stage2Phase::Trial { chip, from_steps } = self.phase {
            s[chip] = from_steps;
        }
        s.map(|v| v as f32 * PLL_STEP_MHZ)
    }

    pub fn restore_offsets_mhz(&mut self, offsets: [f32; CHIPS]) {
        for i in 0..CHIPS {
            let st = (offsets[i] / PLL_STEP_MHZ).round() as i8;
            self.steps[i] = st.clamp(self.cfg.min_steps, self.cfg.max_steps);
        }
        self.restart("restored");
    }

    pub fn reset(&mut self) {
        self.steps = [0; CHIPS];
        self.restart("reset");
    }

    pub fn phase(&self) -> Stage2Phase {
        self.phase
    }

    pub fn last_event(&self) -> Option<&'static str> {
        self.last_event
    }

    pub fn set_goal(&mut self, goal: Stage2Goal) {
        self.goal = goal;
    }

    pub fn set_power_cap_w(&mut self, w: f32) {
        self.cfg.power_cap_w = w;
    }

    pub fn set_chip_temp_cap_c(&mut self, c: f32) {
        self.cfg.chip_temp_cap_c = c;
    }

    pub fn interrupt(&mut self) {
        if let Stage2Phase::Trial { chip, from_steps } = self.phase {
            self.steps[chip] = from_steps;
            self.discard = self.cfg.discard_ticks;
        }
        self.restart("interrupted");
    }

    pub fn tick(&mut self, m: &Stage2Metrics) -> bool {
        let non_finite = !m.board_ths.is_finite()
            || !m.board_w.is_finite()
            || !m.temp_max_c.is_finite()
            || !m.vr_temp_c.is_finite()
            || m.chip_ghs.iter().any(|v| !v.is_finite())
            || m.chip_fail_pct.iter().any(|v| !v.is_finite())
            || m.die_temp_c.iter().any(|v| !v.is_finite());
        if non_finite {
            if let Stage2Phase::Trial { chip, from_steps } = self.phase {
                if self.steps[chip] > from_steps {
                    self.steps[chip] = from_steps;
                    self.restart_keeping_marks();
                    self.last_event = Some("non-finite safety revert");
                    return true;
                }
            }
            return false;
        }
        let board_fail = m.chip_fail_pct.iter().sum::<f32>() / CHIPS as f32;
        if let Stage2Phase::Trial { chip, from_steps } = self.phase {
            if self.steps[chip] > from_steps
                && (board_fail > self.cfg.max_board_fail_pct
                    || m.board_w > self.cfg.power_cap_w
                    || m.die_temp_c[chip] > self.cfg.chip_temp_cap_c
                    || m.vr_temp_c >= self.cfg.vr_temp_cap_c)
            {
                self.steps[chip] = from_steps;
                self.done_up[chip] = true;
                self.restart_keeping_marks();
                self.discard = self.cfg.discard_ticks;
                self.last_event = Some("fast safety revert");
                return true;
            }
        }
        if self.phase == Stage2Phase::Converged && board_fail > self.cfg.max_board_fail_pct {
            self.restart("board unstable");
            return false;
        }
        if self.discard > 0 {
            self.discard -= 1;
            return false;
        }
        self.acc.add(m);
        if self.acc.n < self.cfg.settle_ticks {
            return false;
        }
        let win = self.acc.mean();
        self.acc = Stage2Accum::default();

        match self.phase {
            Stage2Phase::Baseline => {
                self.baseline = Some(win);
                self.reference.get_or_insert(win);
                self.ref_temp.get_or_insert(win.temp);
                self.start_next_trial(&win)
            }
            Stage2Phase::Trial { chip, from_steps } => self.judge(chip, from_steps, win),
            Stage2Phase::Converged => {
                self.converged_windows += 1;
                if self.ref_temp.is_some_and(|t| (win.temp - t).abs() > self.cfg.retune_temp_delta_c) {
                    self.restart("temp shifted");
                    self.baseline = Some(win);
                    self.reference = Some(win);
                    self.ref_temp = Some(win.temp);
                    return self.start_next_trial(&win);
                }
                if self.converged_windows >= self.reprobe_after {
                    self.done_up = [false; CHIPS];
                    self.converged_windows = 0;
                    self.reprobe_after = (self.reprobe_after * 2).min(self.cfg.max_reprobe_windows);
                    self.baseline = Some(win);
                    self.last_event = Some("re-probing step-ups");
                    return self.start_next_trial(&win);
                }
                false
            }
        }
    }

    fn board_ratio(&self, win: &Stage2Window, base: &Stage2Window) -> f32 {
        match self.goal {
            Stage2Goal::Hashrate => win.ths / base.ths.max(1e-6),
            Stage2Goal::Efficiency => {
                (win.ths / win.w.max(1e-3)) / (base.ths / base.w.max(1e-3)).max(1e-9)
            }
        }
    }

    fn judge(&mut self, chip: usize, from_steps: i8, win: Stage2Window) -> bool {
        let base = self.baseline.expect("trial always follows baseline");
        let reference = self.reference.unwrap_or(base);
        let up = self.steps[chip] > from_steps;
        let chip_gain = win.chip_ghs[chip] / base.chip_ghs[chip].max(DEAD_CHIP_GHS) - 1.0;
        let fail_drop = base.chip_fail[chip] - win.chip_fail[chip];
        let step = self.board_ratio(&win, &base);
        let total = self.board_ratio(&win, &reference);
        let chip_improved = if up {
            chip_gain >= self.cfg.chip_margin
        } else {
            chip_gain >= self.cfg.chip_margin
                || fail_drop >= 1.0
                || base.die_temp_c[chip] > self.cfg.chip_temp_cap_c
        };
        let keep = chip_improved
            && step >= 1.0 - self.cfg.board_guard
            && total >= 1.0 - self.cfg.total_guard;
        if keep {
            if up {
                self.done_down[chip] = true;
            } else {
                self.done_up[chip] = true;
            }
            self.reprobe_after = self.cfg.reprobe_windows;
            self.baseline = Some(win);
            self.ref_temp = Some(win.temp);
            self.phase = Stage2Phase::Baseline;
            self.last_event = Some("kept step");
            self.start_next_trial(&win);
            return true;
        }
        self.steps[chip] = from_steps;
        if up {
            self.done_up[chip] = true;
        } else {
            self.done_down[chip] = true;
        }
        self.discard = self.cfg.discard_ticks;
        self.last_event = Some("reverted step");
        self.phase = Stage2Phase::Baseline;
        true
    }

    fn start_next_trial(&mut self, win: &Stage2Window) -> bool {
        let Some((chip, delta)) = self.pick(win) else {
            self.phase = Stage2Phase::Converged;
            self.converged_windows = 0;
            return false;
        };
        let from_steps = self.steps[chip];
        self.steps[chip] = from_steps + delta;
        self.phase = Stage2Phase::Trial { chip, from_steps };
        self.discard = self.cfg.discard_ticks;
        self.last_event = Some(if delta > 0 { "trying +6.25 MHz" } else { "trying -6.25 MHz" });
        true
    }

    fn pick(&self, win: &Stage2Window) -> Option<(usize, i8)> {
        let mut alive_count = 0usize;
        let mut fails = [0.0f32; CHIPS];
        for i in 0..CHIPS {
            if win.chip_ghs[i] >= DEAD_CHIP_GHS {
                fails[alive_count] = win.chip_fail[i];
                alive_count += 1;
            }
        }
        if alive_count < 2 {
            return None;
        }
        let slice = &mut fails[..alive_count];
        slice.sort_by(f32::total_cmp);
        let median = slice[alive_count / 2];

        let mut best_hot: Option<(usize, f32)> = None;
        for i in 0..CHIPS {
            if win.chip_ghs[i] >= DEAD_CHIP_GHS
                && !self.done_down[i]
                && self.steps[i] - 1 >= self.cfg.min_steps
                && win.die_temp_c[i] > self.cfg.chip_temp_cap_c
            {
                if best_hot.is_none_or(|(_, t)| win.die_temp_c[i] > t) {
                    best_hot = Some((i, win.die_temp_c[i]));
                }
            }
        }
        if let Some((i, _)) = best_hot {
            return Some((i, -1));
        }

        let mut best_weak: Option<(usize, f32)> = None;
        for i in 0..CHIPS {
            if win.chip_ghs[i] >= DEAD_CHIP_GHS
                && !self.done_down[i]
                && self.steps[i] - 1 >= self.cfg.min_steps
                && win.chip_fail[i] > self.cfg.weak_fail_pct
                && (win.chip_fail[i] > 2.0 * median || win.chip_fail[i] > self.cfg.max_board_fail_pct)
            {
                if best_weak.is_none_or(|(_, f)| win.chip_fail[i] > f) {
                    best_weak = Some((i, win.chip_fail[i]));
                }
            }
        }
        if let Some((i, _)) = best_weak {
            return Some((i, -1));
        }

        if win.w > self.cfg.power_cap_w * self.cfg.up_power_fraction {
            return None;
        }

        let mut best_up: Option<usize> = None;
        for i in 0..CHIPS {
            if win.chip_ghs[i] >= DEAD_CHIP_GHS
                && !self.done_up[i]
                && self.steps[i] + 1 <= self.cfg.max_steps
                && win.die_temp_c[i] <= self.cfg.chip_temp_cap_c
                && win.chip_fail[i] < self.cfg.strong_fail_pct
            {
                let better = best_up.is_none_or(|b| {
                    win.chip_fail[i] < win.chip_fail[b]
                        || (win.chip_fail[i] == win.chip_fail[b] && win.chip_ghs[i] > win.chip_ghs[b])
                });
                if better {
                    best_up = Some(i);
                }
            }
        }
        best_up.map(|i| (i, 1))
    }

    fn restart(&mut self, why: &'static str) {
        self.done_up = [false; CHIPS];
        self.done_down = [false; CHIPS];
        self.ref_temp = None;
        self.reference = None;
        self.reprobe_after = self.cfg.reprobe_windows;
        self.restart_keeping_marks();
        self.last_event = Some(why);
    }

    fn restart_keeping_marks(&mut self) {
        self.phase = Stage2Phase::Baseline;
        self.acc = Stage2Accum::default();
        self.baseline = None;
        self.converged_windows = 0;
    }
}

/// Derivative-damped PI+D ASIC fan loop (ported from `nano3s_auto_tune.rs`).
#[derive(Clone, Copy, Debug)]
pub struct AsicFanLoop {
    duty: f32,
    hold_full: bool,
    prev_temp: Option<f32>,
    pre_full_duty: Option<f32>,
}

impl Default for AsicFanLoop {
    fn default() -> Self {
        Self {
            duty: 50.0,
            hold_full: false,
            prev_temp: None,
            pre_full_duty: None,
        }
    }
}

impl AsicFanLoop {
    const KP: f32 = 2.5;
    const KD: f32 = 1.5;
    const FULL_OVER_CAP_C: f32 = 3.0;
    const RELEASE_C: f32 = 4.0;

    pub fn force_full(&mut self) {
        if !self.hold_full {
            self.pre_full_duty = Some(self.duty);
        }
        self.hold_full = true;
        self.duty = 100.0;
    }

    pub fn restore(&mut self, temp: Option<f32>, cap: f32) {
        if let Some(t) = temp.filter(|t| t.is_finite() && *t > 0.0 && *t <= 150.0) {
            if t < cap - Self::RELEASE_C {
                self.hold_full = false;
                if let Some(pre) = self.pre_full_duty.take() {
                    self.duty = (pre + 8.0).clamp(35.0, 80.0);
                }
            }
        }
    }

    pub fn step(&mut self, temp: Option<f32>, target_c: f32, cap_c: f32) -> u8 {
        if !target_c.is_finite() || !cap_c.is_finite() {
            self.force_full();
            return 100;
        }
        let Some(t) = temp.filter(|t| t.is_finite() && *t > 0.0 && *t <= 150.0) else {
            self.force_full();
            self.prev_temp = None;
            return 100;
        };
        if t >= cap_c + Self::FULL_OVER_CAP_C {
            self.force_full();
            self.prev_temp = Some(t);
            return 100;
        }
        if self.hold_full {
            if t < cap_c - Self::RELEASE_C {
                self.hold_full = false;
                if let Some(pre) = self.pre_full_duty.take() {
                    self.duty = (pre + 8.0).clamp(35.0, 80.0);
                }
            } else {
                self.prev_temp = Some(t);
                return 100;
            }
        }
        let dt = self.prev_temp.map_or(0.0, |p| (t - p).clamp(-5.0, 5.0));
        self.prev_temp = Some(t);
        let err = t - target_c;
        let mut delta = err * Self::KP + dt * Self::KD;
        if dt > 0.25 && delta < 0.0 {
            delta = 0.0;
        }
        self.duty = (self.duty + delta).clamp(ASIC_FAN_MIN_PCT as f32, 100.0);
        self.duty.round() as u8
    }

    pub fn duty_percent(&self) -> u8 {
        self.duty.round() as u8
    }
}

#[cfg(test)]
mod stage2_tests {
    use super::*;

    fn s2_flat(fail: f32) -> Stage2Metrics {
        Stage2Metrics {
            chip_ghs: [1100.0; CHIPS],
            chip_fail_pct: [fail; CHIPS],
            die_temp_c: [52.0; CHIPS],
            board_ths: 4.4,
            board_w: 65.0,
            temp_max_c: 52.0,
            vr_temp_c: 36.0,
        }
    }

    fn s2_settle(t: &mut Stage2ChipTuner, m: &Stage2Metrics) -> bool {
        let n = Stage2Config::default().discard_ticks + Stage2Config::default().settle_ticks;
        (0..n).fold(false, |chg, _| t.tick(m) | chg)
    }

    #[test]
    fn hot_chip_backs_off_independently() {
        let mut t = Stage2ChipTuner::default();
        let mut m = s2_flat(0.2);
        m.die_temp_c[2] = 64.0;
        m.temp_max_c = 64.0;
        assert!(s2_settle(&mut t, &m));
        assert_eq!(t.offsets_mhz()[2], -6.25);
        assert_eq!(t.offsets_mhz()[0], 0.0);
    }

    #[test]
    fn weak_step_down_not_aborted_by_high_board_fail() {
        let mut t = Stage2ChipTuner::default();
        let mut m = s2_flat(1.0);
        m.chip_fail_pct[1] = 12.0; // board_fail = 3.75% > max_board_fail_pct (3.0%)
        for _ in 0..Stage2Config::default().settle_ticks {
            t.tick(&m);
        }
        assert_eq!(t.offsets_mhz()[1], -6.25);
        let mut improved = m;
        improved.chip_fail_pct[1] = 9.5; // still > 3.0% board_fail, but improved
        for _ in 0..(Stage2Config::default().discard_ticks + Stage2Config::default().settle_ticks) {
            t.tick(&improved);
        }
        assert_eq!(t.committed_offsets_mhz()[1], -6.25);
    }

    #[test]
    fn bad_step_up_reverts_and_fast_safety_reverts() {
        let cfg = Stage2Config { power_cap_w: 100.0, ..Default::default() };
        let mut t = Stage2ChipTuner::new(cfg, Stage2Goal::Hashrate, [0; CHIPS]);
        let mut m = s2_flat(0.2);
        m.board_w = 80.0;
        assert!(s2_settle(&mut t, &m));
        // Fast safety revert on power cap breach during step-up trial
        let mut over = m;
        over.board_w = 105.0;
        assert!(t.tick(&over));
        assert_eq!(t.offsets_mhz(), [0.0; CHIPS]);
    }

    #[test]
    fn committed_excludes_trial_and_interrupt_reverts() {
        let mut t = Stage2ChipTuner::default();
        let m = s2_flat(0.1);
        assert!(s2_settle(&mut t, &m));
        assert_eq!(t.committed_offsets_mhz(), [0.0; CHIPS]);
        t.interrupt();
        assert_eq!(t.offsets_mhz(), [0.0; CHIPS]);
        assert_eq!(t.phase(), Stage2Phase::Baseline);
    }

    #[test]
    fn temp_shift_reprobes_converged_tuner() {
        let cfg = Stage2Config { reprobe_windows: 1000, ..Default::default() };
        let mut t = Stage2ChipTuner::new(cfg, Stage2Goal::Hashrate, [0; CHIPS]);
        let m = s2_flat(1.0); // neither weak nor strong -> converges
        s2_settle(&mut t, &m);
        assert_eq!(t.phase(), Stage2Phase::Converged);
        let mut shifted = s2_flat(0.1);
        shifted.temp_max_c = 60.0;
        s2_settle(&mut t, &shifted);
        assert!(s2_settle(&mut t, &shifted));
    }

    #[test]
    fn fan_loop_pid_and_force_full_recovery() {
        let mut f = AsicFanLoop::default();
        let d1 = f.step(Some(60.0), 58.0, 62.0);
        assert!(d1 > 50);
        assert_eq!(f.step(Some(66.0), 58.0, 62.0), 100);
        // Release below cap - 4.0 = 58.0 -> resumes near pre_full + 8%
        let rel = f.step(Some(57.0), 58.0, 62.0);
        assert!((35..=80).contains(&rel));
        // NaN fails closed to 100%
        assert_eq!(f.step(Some(f32::NAN), 58.0, 62.0), 100);
    }
}

