//! Stage-1 dual-axis AutoTuner core for NerdQX (4x BM1370 parallel rail).
//!
//! Pure state machine (no hardware/OS dependencies) ported from
//! `mujina-miner/src/board/nano3s_tuner_core.rs` and tuned for BM1370 FinFET
//! silicon (58–65 °C sweet spot, 12.5 MHz PLL steps, 5 mV VR12 steps).

use std::collections::VecDeque;

/// Hard thermal and whole-board power limits for one profile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapLimits {
    pub temp_c: f32,
    pub power_w: f32,
}

/// Board-specific frequency/voltage envelope, settle timing, and profile caps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TuneEnvelope {
    pub min_freq_mhz: f32,
    pub max_freq_mhz: f32,
    pub freq_step_mhz: f32,
    pub min_voltage_mv: u16,
    pub max_voltage_mv: u16,
    pub voltage_step_mv: u16,
    pub forbidden_voltages_mv: &'static [u16],
    pub settle_cycles: u32,
    pub safety_settle_cycles: u32,
    pub power_settle_cycles: u32,
    pub quiet: CapLimits,
    pub efficient: CapLimits,
    pub balanced: CapLimits,
    pub max_hash: CapLimits,
    pub target_temp_c: f32,
    pub target_hashrate_power_w: f32,
    pub target_power_headroom: f32,
    pub max_fail_rate_pct: Option<f32>,
    pub average_judgement: bool,
    pub best_point_margin_w: f32,
    pub trim_steps_per_judgement: u8,
    pub vf_trade_min_temp_c: f32,
}

/// NerdQX 4-chip BM1370 envelope (300–825 MHz @ 12.5 MHz, 950–1280 mV @ 5 mV).
pub const NERDQX_ENVELOPE: TuneEnvelope = TuneEnvelope {
    min_freq_mhz: 300.0,
    max_freq_mhz: 825.0,
    freq_step_mhz: 12.5,
    min_voltage_mv: 950,
    max_voltage_mv: 1280,
    voltage_step_mv: 5,
    forbidden_voltages_mv: &[1000],
    settle_cycles: 8,        // 8 * 15 s = 120 s (discards first 2 = 25%, averages 6 = 90 s)
    safety_settle_cycles: 1, // 15 s thermal backoff
    power_settle_cycles: 3,  // 45 s power-only backoff
    quiet: CapLimits { temp_c: 58.0, power_w: 90.0 },
    efficient: CapLimits { temp_c: 60.0, power_w: 110.0 },
    balanced: CapLimits { temp_c: 62.0, power_w: 192.0 },
    max_hash: CapLimits { temp_c: 65.0, power_w: 240.0 },
    target_temp_c: 65.0,
    target_hashrate_power_w: 240.0,
    target_power_headroom: 1.05,
    max_fail_rate_pct: Some(2.0),
    average_judgement: true,
    best_point_margin_w: 3.0,
    trim_steps_per_judgement: 2, // 10 mV coarse -> 5 mV fine
    vf_trade_min_temp_c: 0.0,    // BM1370 FinFET has no cold-silicon ITD cliff
};

impl Default for TuneEnvelope {
    fn default() -> Self {
        NERDQX_ENVELOPE
    }
}

impl TuneEnvelope {
    fn is_forbidden(&self, mv: u16) -> bool {
        self.forbidden_voltages_mv.contains(&mv)
    }

    fn voltage_down_n(&self, mv: u16, n: u8) -> u16 {
        let v = mv.saturating_sub(self.voltage_step_mv.saturating_mul(n as u16));
        if self.is_forbidden(v) {
            v.saturating_sub(self.voltage_step_mv)
        } else {
            v
        }
    }

    fn voltage_down(&self, mv: u16) -> u16 {
        let mut v = mv.saturating_sub(self.voltage_step_mv);
        if self.is_forbidden(v) {
            v = v.saturating_sub(self.voltage_step_mv);
        }
        v
    }

    fn voltage_up(&self, mv: u16) -> u16 {
        let mut v = mv.saturating_add(self.voltage_step_mv);
        if self.is_forbidden(v) {
            v = v.saturating_add(self.voltage_step_mv);
        }
        v
    }

    fn profile_limits(&self, profile: TuneProfile) -> CapLimits {
        match profile {
            TuneProfile::Quiet => self.quiet,
            TuneProfile::Efficient => self.efficient,
            TuneProfile::Balanced => self.balanced,
            TuneProfile::MaxHash => self.max_hash,
        }
    }
}

const IMPROVEMENT_MARGIN: f32 = 0.03;
const POWER_SAVING_MARGIN: f32 = 0.015;
const HASHRATE_EQUAL_TOLERANCE: f32 = 0.01;
const MIN_HASHRATE_THS: f32 = 0.3;
const FREQ_TOLERANCE_MHZ: f32 = 0.01;
const VOLT_TOLERANCE_MV: u16 = 3;
const FAN_RELEASE_HYSTERESIS_C: f32 = 2.0;
const TARGET_TOLERANCE_FRACTION: f32 = 0.02;
const POWER_TARGET_BAND_LOW: f32 = 0.03;
const POWER_TARGET_BAND_HIGH: f32 = 0.01;
const UNREACHABLE_STRIKES: u32 = 2;
const LOG_CAPACITY: usize = 24;
pub const WARMUP_STALL_TIMEOUT_TICKS: u32 = 20; // 20 * 15 s = 5 min

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TuneProfile {
    Quiet,
    #[default]
    Efficient,
    Balanced,
    MaxHash,
}

impl TuneProfile {
    pub fn parse(s: &str) -> Self {
        match s {
            "quiet" => Self::Quiet,
            "balanced" => Self::Balanced,
            "max_hash" => Self::MaxHash,
            _ => Self::Efficient,
        }
    }

    fn caps(self, env: &TuneEnvelope) -> Caps {
        let limits = env.profile_limits(self);
        let (seek_hash, seek_efficiency) = match self {
            TuneProfile::Quiet => (false, true),
            TuneProfile::Efficient => (false, true),
            TuneProfile::Balanced => (true, true),
            TuneProfile::MaxHash => (true, false),
        };
        let max_fail_rate_pct = match self {
            TuneProfile::MaxHash => env.max_fail_rate_pct.map(|m| m.max(3.5)),
            _ => env.max_fail_rate_pct,
        };
        Caps {
            temp_c: limits.temp_c,
            power_w: limits.power_w,
            safety_power_w: limits.power_w,
            seek_hash,
            seek_efficiency,
            continuous: false,
            vf_trade_at_power_cap: matches!(self, TuneProfile::MaxHash),
            max_fail_rate_pct,
        }
    }
}

pub struct Caps {
    pub temp_c: f32,
    pub power_w: f32,
    pub safety_power_w: f32,
    pub seek_hash: bool,
    pub seek_efficiency: bool,
    pub continuous: bool,
    pub vf_trade_at_power_cap: bool,
    pub max_fail_rate_pct: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TuneTarget {
    Power(f32),
    Hashrate(f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TuneMode {
    Profile(TuneProfile),
    Target(TuneTarget),
}

impl Default for TuneMode {
    fn default() -> Self {
        Self::Profile(TuneProfile::default())
    }
}

impl TuneMode {
    fn caps(self, env: &TuneEnvelope) -> Caps {
        match self {
            TuneMode::Profile(p) => p.caps(env),
            TuneMode::Target(TuneTarget::Power(watts)) => Caps {
                temp_c: env.target_temp_c,
                power_w: watts * env.target_power_headroom,
                safety_power_w: watts * env.target_power_headroom,
                seek_hash: false,
                seek_efficiency: false,
                continuous: false,
                vf_trade_at_power_cap: false,
                max_fail_rate_pct: env.max_fail_rate_pct,
            },
            TuneMode::Target(TuneTarget::Hashrate(_)) => Caps {
                temp_c: env.target_temp_c,
                power_w: env.target_hashrate_power_w,
                safety_power_w: env.target_hashrate_power_w,
                seek_hash: false,
                seek_efficiency: false,
                continuous: false,
                vf_trade_at_power_cap: false,
                max_fail_rate_pct: env.max_fail_rate_pct.map(|m| m.max(3.5)),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TuneSetpoint {
    pub frequency_mhz: f32,
    pub core_voltage_mv: u16,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SearchMemory {
    pub best: TuneSetpoint,
    pub best_hashrate_ths: f32,
    pub best_j_th: f32,
    pub probe_floor_mv: u16,
    pub probe_ceiling_mhz: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    pub asic_temp_c: f32,
    pub power_w: f32,
    pub hashrate_ths: f32,
    pub frequency_mhz: f32,
    pub core_voltage_mv: u16,
    pub fan_auto: Option<bool>,
    pub fail_rate_pct: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TuneAction {
    SetFrequency(f32),
    SetVoltage(u16),
    SetFanFull,
    RestoreFanAuto,
    ReinitChain,
    RebootRecovery,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StallStage {
    #[default]
    None,
    RevertedWaiting,
    ReinitRequested,
    GaveUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TunePhase {
    Disabled,
    Warmup,
    Seeking,
    BackedOff,
    Locked,
    Converging,
    Unreachable,
}

impl TunePhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "off",
            Self::Warmup => "warmup",
            Self::Seeking => "seeking",
            Self::BackedOff => "throttling",
            Self::Locked => "locked",
            Self::Converging => "converging",
            Self::Unreachable => "unreachable",
        }
    }
}

#[derive(Clone, Debug)]
pub struct TuneEvent {
    pub message: String,
    pub frequency_mhz: f32,
    pub core_voltage_mv: u16,
    pub asic_temp_c: f32,
    pub efficiency_j_th: Option<f32>,
    pub power_w: f32,
    pub hashrate_ths: f32,
    pub cycle: u64,
}

fn efficiency_j_th(power_w: f32, hashrate_ths: f32) -> Option<f32> {
    (hashrate_ths > 0.0).then(|| power_w / hashrate_ths)
}

#[derive(Clone, Copy, Debug, Default)]
struct Accum {
    n: u32,
    hash: f32,
    power: f32,
    fail: f32,
    fail_n: u32,
}

impl Accum {
    fn add(&mut self, m: &Metrics) {
        self.n += 1;
        self.hash += m.hashrate_ths;
        self.power += m.power_w;
        if let Some(f) = m.fail_rate_pct {
            self.fail += f;
            self.fail_n += 1;
        }
    }

    fn mean_of(&self, m: &Metrics) -> Metrics {
        if self.n == 0 {
            return *m;
        }
        let n = self.n as f32;
        Metrics {
            hashrate_ths: self.hash / n,
            power_w: self.power / n,
            fail_rate_pct: if self.fail_n > 0 {
                Some(self.fail / self.fail_n as f32)
            } else {
                m.fail_rate_pct
            },
            ..*m
        }
    }
}

pub struct AutoTuner {
    enabled: bool,
    continuous: bool,
    mode: TuneMode,
    envelope: TuneEnvelope,
    chip_count: u32,
    power_ceiling_w: Option<f32>,
    power_safety_w: Option<f32>,
    phase: TunePhase,
    cycles_since_change: u32,
    best: Option<(TuneSetpoint, f32, f32)>,
    probe_ceiling_mhz: f32,
    pending_reject_mhz: Option<f32>,
    probe_floor_mv: u16,
    last_commanded_voltage_mv: Option<u16>,
    fan_forced_full: bool,
    stuck_at_limit_cycles: u32,
    pending_trim_from_mv: Option<u16>,
    acc: Accum,
    cycle: u64,
    log: VecDeque<TuneEvent>,
    has_acted: bool,
    starting_point: Option<TuneSetpoint>,
    stall_ticks: u32,
    stall_stage: StallStage,
    pending_revert_freq: Option<f32>,
    reinit_attempts: u8,
}

impl Default for AutoTuner {
    fn default() -> Self {
        let env = TuneEnvelope::default();
        Self {
            enabled: false,
            continuous: true,
            mode: TuneMode::default(),
            envelope: env,
            chip_count: 1,
            power_ceiling_w: None,
            power_safety_w: None,
            phase: TunePhase::Disabled,
            cycles_since_change: 0,
            best: None,
            probe_ceiling_mhz: env.max_freq_mhz + env.freq_step_mhz,
            pending_reject_mhz: None,
            probe_floor_mv: 0,
            last_commanded_voltage_mv: None,
            fan_forced_full: false,
            stuck_at_limit_cycles: 0,
            pending_trim_from_mv: None,
            acc: Accum::default(),
            cycle: 0,
            log: VecDeque::with_capacity(LOG_CAPACITY),
            has_acted: false,
            starting_point: None,
            stall_ticks: 0,
            stall_stage: StallStage::None,
            pending_revert_freq: None,
            reinit_attempts: 0,
        }
    }
}

impl AutoTuner {
    fn reset_search(&mut self) {
        self.enabled = true;
        self.phase = TunePhase::Warmup;
        self.cycles_since_change = 0;
        self.acc = Accum::default();
        self.best = None;
        self.probe_ceiling_mhz = self.envelope.max_freq_mhz + self.envelope.freq_step_mhz;
        self.pending_reject_mhz = None;
        self.probe_floor_mv = 0;
        self.last_commanded_voltage_mv = None;
        self.stuck_at_limit_cycles = 0;
        self.pending_trim_from_mv = None;
        self.log.clear();
        self.has_acted = false;
        self.starting_point = None;
        self.stall_ticks = 0;
        self.stall_stage = StallStage::None;
        self.pending_revert_freq = None;
        self.reinit_attempts = 0;
    }

    pub fn enable_profile(&mut self, profile: TuneProfile) {
        self.mode = TuneMode::Profile(profile);
        self.reset_search();
    }

    pub fn enable_target(&mut self, target: TuneTarget) {
        self.mode = TuneMode::Target(target);
        self.reset_search();
    }

    pub fn set_envelope(&mut self, envelope: TuneEnvelope) {
        self.envelope = envelope;
        self.probe_ceiling_mhz = envelope.max_freq_mhz + envelope.freq_step_mhz;
        self.pending_reject_mhz = None;
        self.probe_floor_mv = 0;
        self.pending_trim_from_mv = None;
        self.acc = Accum::default();
    }

    pub fn disable(&mut self) {
        self.enabled = false;
        self.phase = TunePhase::Disabled;
        self.last_commanded_voltage_mv = None;
        self.acc = Accum::default();
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_continuous(&mut self, c: bool) {
        self.continuous = c;
    }

    pub fn set_chip_count(&mut self, count: u32) {
        self.chip_count = count;
    }

    pub fn set_power_ceiling(&mut self, watts: Option<f32>) {
        self.power_ceiling_w = watts;
    }

    pub fn set_power_safety(&mut self, watts: Option<f32>) {
        self.power_safety_w = watts;
    }

    pub fn note_external_voltage(&mut self, mv: u16) {
        self.last_commanded_voltage_mv = Some(mv);
        self.pending_trim_from_mv = None;
    }

    pub fn phase(&self) -> TunePhase {
        self.phase
    }

    pub fn mode(&self) -> TuneMode {
        self.mode
    }

    pub fn temp_cap_c(&self) -> f32 {
        self.caps().temp_c
    }

    pub fn power_cap_w(&self) -> f32 {
        self.caps().power_w
    }

    pub fn best_point(&self) -> Option<(TuneSetpoint, f32)> {
        self.best.map(|(sp, _, eff)| (sp, eff))
    }

    pub fn memory(&self) -> Option<SearchMemory> {
        let (best, best_hashrate_ths, best_j_th) = self.best?;
        Some(SearchMemory {
            best,
            best_hashrate_ths,
            best_j_th,
            probe_floor_mv: self.probe_floor_mv,
            probe_ceiling_mhz: self.probe_ceiling_mhz,
        })
    }

    pub fn restore_memory(&mut self, mem: SearchMemory) {
        self.best = Some((mem.best, mem.best_hashrate_ths, mem.best_j_th));
        self.probe_floor_mv = mem.probe_floor_mv;
        self.probe_ceiling_mhz = mem.probe_ceiling_mhz;
    }

    pub fn averaging_progress(&self) -> (u32, u32) {
        let ticks = if self.enabled && self.envelope.average_judgement {
            self.cycles_since_change.min(self.envelope.settle_cycles)
        } else {
            self.acc.n.min(self.envelope.settle_cycles)
        };
        (ticks, self.envelope.settle_cycles)
    }

    pub fn reset_window(&mut self) {
        self.cycles_since_change = 0;
        self.acc = Accum::default();
    }

    pub fn drain_events(&mut self) -> Vec<TuneEvent> {
        self.log.drain(..).collect()
    }

    fn caps(&self) -> Caps {
        let mut caps = self.mode.caps(&self.envelope);
        caps.continuous = self.continuous;
        if !matches!(self.mode, TuneMode::Target(TuneTarget::Power(_))) {
            caps.power_w *= self.chip_count as f32;
        }
        if let Some(ceiling) = self.power_ceiling_w {
            if matches!(
                self.mode,
                TuneMode::Target(TuneTarget::Hashrate(_)) | TuneMode::Profile(TuneProfile::MaxHash)
            ) {
                caps.power_w = ceiling;
            } else {
                caps.power_w = caps.power_w.min(ceiling);
            }
        }
        caps.safety_power_w = self
            .power_safety_w
            .map(|s| s.min(caps.power_w * 1.03))
            .unwrap_or(caps.power_w);
        caps
    }

    fn log_event(&mut self, message: impl Into<String>, m: &Metrics) {
        if self.log.len() == LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(TuneEvent {
            message: message.into(),
            frequency_mhz: m.frequency_mhz,
            core_voltage_mv: m.core_voltage_mv,
            asic_temp_c: m.asic_temp_c,
            efficiency_j_th: efficiency_j_th(m.power_w, m.hashrate_ths),
            power_w: m.power_w,
            hashrate_ths: m.hashrate_ths,
            cycle: self.cycle,
        });
    }

    fn commanded_voltage(&self, m: &Metrics) -> u16 {
        self.last_commanded_voltage_mv.unwrap_or(m.core_voltage_mv)
    }

    pub fn evaluate(&mut self, m: &Metrics) -> Option<TuneAction> {
        if self.enabled {
            self.cycle += 1;
        }
        if self.enabled && self.envelope.average_judgement {
            if self.envelope.settle_cycles >= 4
                && self.cycles_since_change == self.envelope.settle_cycles / 4
            {
                self.acc = Accum::default();
            }
            self.acc.add(m);
        }
        let action = self.evaluate_inner(m);
        if matches!(action, Some(TuneAction::SetFrequency(_) | TuneAction::SetVoltage(_))) {
            self.has_acted = true;
        }
        if matches!(
            action,
            Some(TuneAction::SetFrequency(_) | TuneAction::SetVoltage(_) | TuneAction::ReinitChain)
        ) {
            self.acc = Accum::default();
        }
        action
    }

    fn evaluate_inner(&mut self, m: &Metrics) -> Option<TuneAction> {
        if !self.enabled {
            return None;
        }
        if !m.asic_temp_c.is_finite()
            || !m.power_w.is_finite()
            || !m.hashrate_ths.is_finite()
            || !m.frequency_mhz.is_finite()
            || m.fail_rate_pct.is_some_and(|r| !r.is_finite())
        {
            self.phase = TunePhase::BackedOff;
            if !self.fan_forced_full {
                self.fan_forced_full = true;
                return Some(TuneAction::SetFanFull);
            }
            return None;
        }
        self.cycles_since_change += 1;
        let caps = self.caps();
        let env = self.envelope;

        if matches!(self.mode, TuneMode::Profile(_)) {
            if let Some((b, hash, eff)) = self.best {
                let w = hash * eff;
                if !w.is_finite() || w > caps.power_w - env.best_point_margin_w {
                    self.best = None;
                    self.pending_reject_mhz = None;
                    self.log_event(
                        format!(
                            "best {:.0} MHz / {} mV drew {:.1} W, over {:.0} W cap: discarding",
                            b.frequency_mhz, b.core_voltage_mv, w, caps.power_w
                        ),
                        m,
                    );
                }
            }
        }

        // 1. Instantaneous thermal/power safety back-off.
        if m.asic_temp_c > caps.temp_c || m.power_w > caps.safety_power_w {
            self.phase = TunePhase::BackedOff;
            self.pending_trim_from_mv = None;

            if m.asic_temp_c > caps.temp_c && !self.fan_forced_full {
                self.fan_forced_full = true;
                self.cycles_since_change = 0;
                self.log_event(
                    format!("temp {:.1}C over {:.0}C cap: forcing fan to 100%", m.asic_temp_c, caps.temp_c),
                    m,
                );
                return Some(TuneAction::SetFanFull);
            }

            let settle = if m.asic_temp_c > caps.temp_c {
                env.safety_settle_cycles
            } else {
                env.power_settle_cycles
            };
            if self.cycles_since_change < settle {
                return None;
            }
            self.cycles_since_change = 0;
            let why = if m.asic_temp_c > caps.temp_c {
                format!("temp {:.1}C over {:.0}C cap", m.asic_temp_c, caps.temp_c)
            } else {
                format!("power {:.1}W over {:.1}W cap", m.power_w, caps.safety_power_w)
            };
            if env.best_point_margin_w > 0.0 && m.power_w > caps.safety_power_w {
                if let Some((b, ..)) = self.best {
                    if m.frequency_mhz > b.frequency_mhz + FREQ_TOLERANCE_MHZ {
                        self.probe_ceiling_mhz = self.probe_ceiling_mhz.min(m.frequency_mhz);
                    }
                }
            }
            if m.frequency_mhz > env.min_freq_mhz {
                let target = (m.frequency_mhz - env.freq_step_mhz).max(env.min_freq_mhz);
                self.log_event(format!("{why}: lowering to {target:.1} MHz"), m);
                return Some(TuneAction::SetFrequency(target));
            }
            if m.core_voltage_mv > env.min_voltage_mv {
                let v = env.voltage_down(m.core_voltage_mv).max(env.min_voltage_mv);
                self.last_commanded_voltage_mv = Some(v);
                self.log_event(format!("{why}: at clock floor, trimming voltage to {v} mV"), m);
                return Some(TuneAction::SetVoltage(v));
            }
            return None;
        }

        if self.fan_forced_full && m.asic_temp_c < caps.temp_c - FAN_RELEASE_HYSTERESIS_C {
            self.fan_forced_full = false;
            self.log_event("temp back under cap: restoring automatic fan loop", m);
            return Some(TuneAction::RestoreFanAuto);
        }

        if m.hashrate_ths >= MIN_HASHRATE_THS {
            if self.starting_point.is_none() {
                self.starting_point = Some(TuneSetpoint {
                    frequency_mhz: m.frequency_mhz,
                    core_voltage_mv: self.commanded_voltage(m).max(env.min_voltage_mv),
                });
            }
            self.stall_ticks = 0;
            self.stall_stage = StallStage::None;
            self.pending_revert_freq = None;
            self.reinit_attempts = 0;
        } else if let Some(act) = self.handle_warmup_stall(m, &env) {
            return act;
        }

        // 2. Settle gate.
        if self.cycles_since_change < env.settle_cycles {
            return None;
        }
        self.cycles_since_change = 0;

        let judged = if self.envelope.average_judgement {
            self.acc.mean_of(m)
        } else {
            *m
        };
        self.acc = Accum::default();
        let m = &judged;

        if !matches!(self.mode, TuneMode::Target(TuneTarget::Power(_))) && m.power_w > caps.power_w {
            self.phase = TunePhase::BackedOff;
            self.pending_trim_from_mv = None;
            if env.best_point_margin_w > 0.0 {
                if let Some((b, ..)) = self.best {
                    if m.frequency_mhz > b.frequency_mhz + FREQ_TOLERANCE_MHZ {
                        self.probe_ceiling_mhz = self.probe_ceiling_mhz.min(m.frequency_mhz);
                    }
                }
            }
            if m.frequency_mhz > env.min_freq_mhz {
                let target = (m.frequency_mhz - env.freq_step_mhz).max(env.min_freq_mhz);
                self.log_event(
                    format!("sustained power {:.1}W over {:.0}W cap: lowering to {target:.1} MHz", m.power_w, caps.power_w),
                    m,
                );
                return Some(TuneAction::SetFrequency(target));
            }
            if m.core_voltage_mv > env.min_voltage_mv {
                let v = env.voltage_down(m.core_voltage_mv).max(env.min_voltage_mv);
                self.last_commanded_voltage_mv = Some(v);
                return Some(TuneAction::SetVoltage(v));
            }
            return None;
        }

        if let TuneMode::Target(target) = self.mode {
            return self.evaluate_target(m, target);
        }

        if m.hashrate_ths < MIN_HASHRATE_THS && self.best.is_none() {
            self.phase = TunePhase::Warmup;
            return None;
        }

        let trim_max_fail = if caps.vf_trade_at_power_cap {
            env.max_fail_rate_pct.or(caps.max_fail_rate_pct)
        } else {
            caps.max_fail_rate_pct
        };
        if let Some(prev_mv) = self.pending_trim_from_mv.take() {
            if let (Some(max), Some(rate)) = (trim_max_fail, m.fail_rate_pct) {
                if rate > max {
                    let failed_mv = self.commanded_voltage(m);
                    self.probe_floor_mv = self.probe_floor_mv.max(failed_mv);
                    self.last_commanded_voltage_mv = Some(prev_mv);
                    self.phase = TunePhase::Locked;
                    self.log_event(
                        format!("fail rate {rate:.1}% > {max:.1}% at {failed_mv} mV: back to {prev_mv} mV"),
                        m,
                    );
                    return Some(TuneAction::SetVoltage(prev_mv));
                }
            }
        }

        if let (Some(max), Some(rate)) = (caps.max_fail_rate_pct, m.fail_rate_pct) {
            if rate > max {
                let commanded_v = self.commanded_voltage(m);
                self.probe_floor_mv = self.probe_floor_mv.max(commanded_v);
                if let Some((b, ..)) = self.best {
                    if m.frequency_mhz <= b.frequency_mhz + FREQ_TOLERANCE_MHZ
                        && commanded_v + VOLT_TOLERANCE_MV >= b.core_voltage_mv
                    {
                        self.best = None;
                        self.pending_reject_mhz = None;
                    }
                }
                self.phase = TunePhase::Seeking;
                let up = env.voltage_up(commanded_v);
                if up <= env.max_voltage_mv && m.power_w < caps.power_w - 1.0 {
                    self.last_commanded_voltage_mv = Some(up);
                    self.log_event(format!("fail rate {rate:.1}% > {max:.1}%: raising voltage to {up} mV"), m);
                    return Some(TuneAction::SetVoltage(up));
                }
                let down = m.frequency_mhz - env.freq_step_mhz;
                if down >= env.min_freq_mhz {
                    self.probe_ceiling_mhz = self.probe_ceiling_mhz.min(m.frequency_mhz);
                    self.log_event(format!("fail rate {rate:.1}% > {max:.1}%: lowering clock to {down:.1} MHz"), m);
                    return Some(TuneAction::SetFrequency(down));
                }
                return None;
            }
        }

        let hashrate = m.hashrate_ths;
        let efficiency = efficiency_j_th(m.power_w, hashrate).unwrap_or(f32::INFINITY);
        let commanded_v = self.commanded_voltage(m);
        let near_cap = env.best_point_margin_w > 0.0 && m.power_w > caps.power_w - env.best_point_margin_w;

        if near_cap && self.best.is_none() {
            let down = m.frequency_mhz - env.freq_step_mhz;
            if down >= env.min_freq_mhz {
                self.phase = TunePhase::Seeking;
                self.log_event(format!("at cap with no best: lowering to {down:.1} MHz"), m);
                return Some(TuneAction::SetFrequency(down));
            }
        }

        let at_best = self.best.is_some_and(|(b, _, _)| {
            (m.frequency_mhz - b.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ
                && commanded_v.abs_diff(b.core_voltage_mv) <= VOLT_TOLERANCE_MV
        });
        if at_best {
            if hashrate < MIN_HASHRATE_THS {
                return None;
            }
            self.pending_reject_mhz = None;
            if !near_cap {
                self.best = Some((
                    TuneSetpoint { frequency_mhz: m.frequency_mhz, core_voltage_mv: commanded_v },
                    hashrate,
                    efficiency,
                ));
            }
            return self.seek_further_or_lock(m, &caps);
        }

        let at_cap_candidate = near_cap && self.best.is_some();
        if at_cap_candidate {
            if let Some((b, ..)) = self.best {
                if m.frequency_mhz > b.frequency_mhz + FREQ_TOLERANCE_MHZ {
                    self.probe_ceiling_mhz = self.probe_ceiling_mhz.min(m.frequency_mhz);
                    self.pending_reject_mhz = Some(m.frequency_mhz);
                }
            }
        }

        let strictly_improved = !at_cap_candidate
            && match self.best {
                None => true,
                Some((best_sp, best_hash, best_eff)) => {
                    let best_power = best_eff * best_hash;
                    let power_win = env.trim_steps_per_judgement > 1
                        && m.power_w <= best_power * (1.0 - POWER_SAVING_MARGIN)
                        && hashrate >= best_hash * (1.0 - HASHRATE_EQUAL_TOLERANCE);
                    let eff_win = power_win || efficiency < best_eff * (1.0 - IMPROVEMENT_MARGIN);
                    let is_freq_climb = m.frequency_mhz > best_sp.frequency_mhz + FREQ_TOLERANCE_MHZ;
                    let same_freq = (m.frequency_mhz - best_sp.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ;
                    let is_same_freq_higher_v =
                        same_freq && commanded_v > best_sp.core_voltage_mv + VOLT_TOLERANCE_MV;
                    let is_climb = is_freq_climb
                        || (caps.seek_hash
                            && !caps.seek_efficiency
                            && !caps.vf_trade_at_power_cap
                            && commanded_v > best_sp.core_voltage_mv + VOLT_TOLERANCE_MV);
                    let fine_climb_win = env.average_judgement
                        && is_climb
                        && (hashrate > best_hash * 1.005
                            || (is_freq_climb
                                && m.fail_rate_pct.is_some_and(|r| r <= caps.max_fail_rate_pct.unwrap_or(2.0))
                                && m.power_w > best_power + 0.5
                                && hashrate >= best_hash * (1.0 - HASHRATE_EQUAL_TOLERANCE)));
                    let is_vf_trade_trim = caps.vf_trade_at_power_cap
                        && same_freq
                        && commanded_v + VOLT_TOLERANCE_MV < best_sp.core_voltage_mv;
                    let trim_fail_ok = match (env.max_fail_rate_pct.or(caps.max_fail_rate_pct), m.fail_rate_pct) {
                        (Some(max), Some(rate)) => rate <= max,
                        _ => true,
                    };
                    let vf_trade_win = is_vf_trade_trim
                        && trim_fail_ok
                        && hashrate >= best_hash * (1.0 - HASHRATE_EQUAL_TOLERANCE)
                        && (eff_win || m.power_w <= best_power - 0.8);
                    let hash_win = hashrate > best_hash * (1.0 + IMPROVEMENT_MARGIN) || fine_climb_win;

                    if caps.seek_hash && caps.seek_efficiency {
                        hash_win || eff_win
                    } else if caps.seek_efficiency {
                        eff_win
                    } else if caps.vf_trade_at_power_cap && is_same_freq_higher_v {
                        false
                    } else {
                        hash_win || vf_trade_win
                    }
                }
            };

        if strictly_improved {
            let vf_trade_unlocked_headroom = caps.vf_trade_at_power_cap
                && self.best.is_some_and(|(best_sp, ..)| {
                    (m.frequency_mhz - best_sp.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ
                        && commanded_v + VOLT_TOLERANCE_MV < best_sp.core_voltage_mv
                })
                && (caps.power_w - m.power_w) > (1.0 + env.best_point_margin_w);
            if vf_trade_unlocked_headroom {
                self.probe_ceiling_mhz = env.max_freq_mhz + env.freq_step_mhz;
            }
            self.pending_reject_mhz = None;
            self.best = Some((
                TuneSetpoint { frequency_mhz: m.frequency_mhz, core_voltage_mv: commanded_v },
                hashrate,
                efficiency,
            ));
            return self.seek_further_or_lock(m, &caps);
        }

        let (best, ..) = self.best.expect("non-improving implies recorded best");
        if caps.seek_hash
            && m.frequency_mhz > best.frequency_mhz + FREQ_TOLERANCE_MHZ
            && hashrate >= MIN_HASHRATE_THS
            && !near_cap
            && env.voltage_up(commanded_v) <= env.max_voltage_mv
            && m.power_w < caps.power_w - 1.0
        {
            let v = env.voltage_up(commanded_v);
            self.last_commanded_voltage_mv = Some(v);
            self.phase = TunePhase::Seeking;
            self.log_event(format!("no improvement: raising voltage to {v} mV"), m);
            return Some(TuneAction::SetVoltage(v));
        }

        if commanded_v + VOLT_TOLERANCE_MV < best.core_voltage_mv
            && m.frequency_mhz < best.frequency_mhz - FREQ_TOLERANCE_MHZ
        {
            self.phase = TunePhase::Seeking;
            self.last_commanded_voltage_mv = Some(best.core_voltage_mv);
            self.log_event(format!("raising to best {} mV before clock", best.core_voltage_mv), m);
            return Some(TuneAction::SetVoltage(best.core_voltage_mv));
        }
        if commanded_v > best.core_voltage_mv + VOLT_TOLERANCE_MV
            && m.frequency_mhz < best.frequency_mhz - FREQ_TOLERANCE_MHZ
        {
            self.phase = TunePhase::Seeking;
            self.last_commanded_voltage_mv = Some(best.core_voltage_mv);
            self.log_event(format!("reverting to best {} mV", best.core_voltage_mv), m);
            return Some(TuneAction::SetVoltage(best.core_voltage_mv));
        }
        if (m.frequency_mhz - best.frequency_mhz).abs() > FREQ_TOLERANCE_MHZ {
            if m.frequency_mhz > best.frequency_mhz {
                let confirmed = self
                    .pending_reject_mhz
                    .is_some_and(|p| (p - m.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ);
                if confirmed {
                    self.probe_ceiling_mhz = self.probe_ceiling_mhz.min(m.frequency_mhz);
                    self.pending_reject_mhz = None;
                } else {
                    self.pending_reject_mhz = Some(m.frequency_mhz);
                    if hashrate >= MIN_HASHRATE_THS {
                        self.phase = TunePhase::Seeking;
                        self.log_event(format!("re-measuring {:.1} MHz before excluding", m.frequency_mhz), m);
                        return None;
                    }
                }
            }
            self.phase = TunePhase::Seeking;
            self.log_event(format!("reverting to best {:.1} MHz", best.frequency_mhz), m);
            return Some(TuneAction::SetFrequency(best.frequency_mhz));
        }
        if commanded_v.abs_diff(best.core_voltage_mv) > VOLT_TOLERANCE_MV {
            if commanded_v < best.core_voltage_mv {
                self.probe_floor_mv = self.probe_floor_mv.max(commanded_v);
            }
            self.phase = TunePhase::Seeking;
            self.last_commanded_voltage_mv = Some(best.core_voltage_mv);
            self.log_event(format!("reverting to best {} mV", best.core_voltage_mv), m);
            return Some(TuneAction::SetVoltage(best.core_voltage_mv));
        }
        if self.continuous {
            let cont_temp_margin = 3.0;
            let has_headroom = m.asic_temp_c < caps.temp_c - cont_temp_margin
                && m.power_w < caps.power_w - 4.0 - env.best_point_margin_w;
            if has_headroom && m.frequency_mhz < env.max_freq_mhz {
                self.probe_ceiling_mhz = env.max_freq_mhz + env.freq_step_mhz;
                self.phase = TunePhase::Seeking;
                return Some(TuneAction::SetFrequency(m.frequency_mhz + env.freq_step_mhz));
            }
        }
        if self.phase != TunePhase::Locked {
            self.phase = TunePhase::Locked;
            self.log_event("converged: holding best point", m);
        }
        None
    }

    fn handle_warmup_stall(&mut self, m: &Metrics, env: &TuneEnvelope) -> Option<Option<TuneAction>> {
        if let Some(f) = self.pending_revert_freq.take() {
            self.cycles_since_change = 0;
            self.acc = Accum::default();
            self.log_event(format!("warmup stall: restoring {f:.1} MHz"), m);
            return Some(Some(TuneAction::SetFrequency(f)));
        }
        self.stall_ticks += 1;
        match self.stall_stage {
            StallStage::None => {
                let pending_profile_revert = matches!(self.mode, TuneMode::Profile(_))
                    && self.best.is_some_and(|(b, ..)| {
                        (m.frequency_mhz - b.frequency_mhz).abs() > FREQ_TOLERANCE_MHZ
                            || self.commanded_voltage(m).max(env.min_voltage_mv).abs_diff(b.core_voltage_mv)
                                > VOLT_TOLERANCE_MV
                    });
                let threshold = if !self.has_acted {
                    WARMUP_STALL_TIMEOUT_TICKS * 2
                } else if pending_profile_revert {
                    WARMUP_STALL_TIMEOUT_TICKS.max(env.settle_cycles + 1)
                } else {
                    WARMUP_STALL_TIMEOUT_TICKS
                };
                if self.stall_ticks >= threshold {
                    let revert = self.best.map(|(b, ..)| b).or(self.starting_point);
                    self.stall_stage = StallStage::RevertedWaiting;
                    self.stall_ticks = 0;
                    self.cycles_since_change = 0;
                    self.acc = Accum::default();
                    self.phase = match self.mode {
                        TuneMode::Profile(_) => TunePhase::Seeking,
                        TuneMode::Target(_) => TunePhase::Converging,
                    };
                    if let Some(sp) = revert {
                        let cmd_v = self.commanded_voltage(m).max(env.min_voltage_mv);
                        if cmd_v.abs_diff(sp.core_voltage_mv) > VOLT_TOLERANCE_MV {
                            self.last_commanded_voltage_mv = Some(sp.core_voltage_mv);
                            if (m.frequency_mhz - sp.frequency_mhz).abs() > FREQ_TOLERANCE_MHZ {
                                self.pending_revert_freq = Some(sp.frequency_mhz);
                            }
                            self.log_event(format!("warmup stall: reverting to {} mV", sp.core_voltage_mv), m);
                            return Some(Some(TuneAction::SetVoltage(sp.core_voltage_mv)));
                        }
                        if (m.frequency_mhz - sp.frequency_mhz).abs() > FREQ_TOLERANCE_MHZ {
                            self.log_event(format!("warmup stall: reverting to {:.1} MHz", sp.frequency_mhz), m);
                            return Some(Some(TuneAction::SetFrequency(sp.frequency_mhz)));
                        }
                    }
                    return Some(None);
                }
                if matches!(self.mode, TuneMode::Profile(_)) && self.best.is_some() {
                    None
                } else {
                    self.phase = TunePhase::Warmup;
                    Some(None)
                }
            }
            StallStage::RevertedWaiting => {
                let wait = env.settle_cycles.clamp(1, WARMUP_STALL_TIMEOUT_TICKS);
                if self.stall_ticks >= wait {
                    if self.reinit_attempts < 2 {
                        self.stall_stage = StallStage::ReinitRequested;
                        self.stall_ticks = 0;
                        self.cycles_since_change = 0;
                        self.acc = Accum::default();
                        self.reinit_attempts += 1;
                        self.log_event("warmup stall: requesting chain re-init", m);
                        return Some(Some(TuneAction::ReinitChain));
                    }
                    self.phase = TunePhase::Warmup;
                }
                Some(None)
            }
            StallStage::ReinitRequested => {
                if self.stall_ticks >= WARMUP_STALL_TIMEOUT_TICKS {
                    if self.reinit_attempts < 2 {
                        self.stall_ticks = 0;
                        self.cycles_since_change = 0;
                        self.acc = Accum::default();
                        self.reinit_attempts += 1;
                        self.log_event("warmup stall: retrying chain re-init", m);
                        return Some(Some(TuneAction::ReinitChain));
                    }
                    self.stall_ticks = 0;
                    self.stall_stage = StallStage::GaveUp;
                }
                self.phase = TunePhase::Warmup;
                Some(None)
            }
            StallStage::GaveUp => {
                self.phase = TunePhase::Warmup;
                if self.stall_ticks >= WARMUP_STALL_TIMEOUT_TICKS {
                    self.stall_ticks = 0;
                    self.log_event("warmup stall unresolved: recovery reboot", m);
                    return Some(Some(TuneAction::RebootRecovery));
                }
                Some(None)
            }
        }
    }

    fn evaluate_target(&mut self, m: &Metrics, target: TuneTarget) -> Option<TuneAction> {
        let env = self.envelope;
        let caps = self.caps();
        let (current, lo, hi) = match target {
            TuneTarget::Power(watts) => {
                let w = watts.min(self.power_ceiling_w.unwrap_or(f32::INFINITY));
                (m.power_w, w * (1.0 - POWER_TARGET_BAND_LOW), w * (1.0 - POWER_TARGET_BAND_HIGH))
            }
            TuneTarget::Hashrate(ths) => {
                (m.hashrate_ths, ths * (1.0 - TARGET_TOLERANCE_FRACTION), ths * (1.0 + TARGET_TOLERANCE_FRACTION))
            }
        };
        if m.hashrate_ths < MIN_HASHRATE_THS {
            self.phase = TunePhase::Warmup;
            return None;
        }
        let below = current < lo;
        let in_band = !below && current <= hi;
        let commanded_v = self.commanded_voltage(m).max(env.min_voltage_mv);
        let efficiency = efficiency_j_th(m.power_w, m.hashrate_ths).unwrap_or(f32::INFINITY);
        let failing = matches!((caps.max_fail_rate_pct, m.fail_rate_pct), (Some(max), Some(rate)) if rate > max);
        self.pending_trim_from_mv = None;

        if let Some((best, best_hash, best_eff)) = self.best {
            let same_clock = (m.frequency_mhz - best.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ;
            let undervolted = commanded_v + VOLT_TOLERANCE_MV < best.core_voltage_mv;
            let lost_hash = matches!(target, TuneTarget::Hashrate(_)) && below;
            if same_clock
                && undervolted
                && (failing || lost_hash || efficiency > best_eff * (1.0 + IMPROVEMENT_MARGIN))
            {
                self.probe_floor_mv = self.probe_floor_mv.max(commanded_v);
                self.last_commanded_voltage_mv = Some(best.core_voltage_mv);
                self.phase = TunePhase::Converging;
                self.log_event(format!("undervolt {commanded_v} mV hurt: reverting to {} mV", best.core_voltage_mv), m);
                return Some(TuneAction::SetVoltage(best.core_voltage_mv));
            }
            if matches!(target, TuneTarget::Power(_))
                && m.frequency_mhz > best.frequency_mhz + FREQ_TOLERANCE_MHZ
                && (failing || m.hashrate_ths < best_hash * (1.0 - IMPROVEMENT_MARGIN))
            {
                let confirmed = self.pending_reject_mhz.is_some_and(|p| (p - m.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ);
                if !confirmed {
                    self.pending_reject_mhz = Some(m.frequency_mhz);
                    self.phase = TunePhase::Converging;
                    return None;
                }
                self.pending_reject_mhz = None;
                self.probe_ceiling_mhz = self.probe_ceiling_mhz.min(m.frequency_mhz);
                self.phase = TunePhase::Converging;
                return Some(TuneAction::SetFrequency(best.frequency_mhz));
            }
        }

        let current_point = (
            TuneSetpoint { frequency_mhz: m.frequency_mhz, core_voltage_mv: commanded_v },
            m.hashrate_ths,
            efficiency,
        );

        if failing {
            self.probe_floor_mv = self.probe_floor_mv.max(commanded_v);
            let up = env.voltage_up(commanded_v);
            if up <= env.max_voltage_mv && m.power_w < caps.power_w - 1.0 {
                self.last_commanded_voltage_mv = Some(up);
                self.phase = TunePhase::Converging;
                return Some(TuneAction::SetVoltage(up));
            }
            let confirmed = self.pending_reject_mhz.is_some_and(|p| (p - m.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ);
            if !confirmed {
                self.pending_reject_mhz = Some(m.frequency_mhz);
                self.phase = TunePhase::Converging;
                return None;
            }
            self.pending_reject_mhz = None;
            let down = m.frequency_mhz - env.freq_step_mhz;
            if down >= env.min_freq_mhz {
                self.probe_ceiling_mhz = self.probe_ceiling_mhz.min(m.frequency_mhz);
                self.phase = TunePhase::Converging;
                return Some(TuneAction::SetFrequency(down));
            }
            return None;
        }

        if in_band {
            self.stuck_at_limit_cycles = 0;
            self.pending_reject_mhz = None;
            self.best = Some(current_point);
            let trimmed = (1..=env.trim_steps_per_judgement.max(1))
                .rev()
                .map(|k| env.voltage_down_n(commanded_v, k))
                .find(|t| *t >= env.min_voltage_mv && *t > self.probe_floor_mv);
            if let Some(trimmed) = trimmed {
                self.last_commanded_voltage_mv = Some(trimmed);
                self.phase = TunePhase::Seeking;
                self.log_event(format!("target held: trimming voltage to {trimmed} mV"), m);
                return Some(TuneAction::SetVoltage(trimmed));
            }
            if self.phase != TunePhase::Locked {
                self.phase = TunePhase::Locked;
                self.log_event(format!("target reached: {:.1} MHz @ {commanded_v} mV", m.frequency_mhz), m);
            }
            return None;
        }

        let max_freq = if self.probe_ceiling_mhz <= env.max_freq_mhz {
            (self.probe_ceiling_mhz - env.freq_step_mhz).max(env.min_freq_mhz)
        } else {
            env.max_freq_mhz
        };
        let step = if below { env.freq_step_mhz } else { -env.freq_step_mhz };
        let next = (m.frequency_mhz + step).clamp(env.min_freq_mhz, max_freq);

        if matches!(target, TuneTarget::Power(_))
            && below
            && max_freq < env.max_freq_mhz
            && (next - m.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ
        {
            self.stuck_at_limit_cycles = 0;
            self.best = Some(current_point);
            if self.phase != TunePhase::Locked {
                self.phase = TunePhase::Locked;
            }
            return None;
        }

        if (next - m.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ {
            self.stuck_at_limit_cycles += 1;
            if self.stuck_at_limit_cycles >= UNREACHABLE_STRIKES {
                self.phase = TunePhase::Unreachable;
            } else {
                self.phase = TunePhase::Converging;
            }
            return None;
        }

        self.stuck_at_limit_cycles = 0;
        self.phase = TunePhase::Converging;
        self.log_event(format!("converging: stepping to {next:.1} MHz"), m);
        Some(TuneAction::SetFrequency(next))
    }

    fn seek_further_or_lock(&mut self, m: &Metrics, caps: &Caps) -> Option<TuneAction> {
        self.phase = TunePhase::Seeking;
        let env = self.envelope;
        let current_v = self.commanded_voltage(m);
        let trimmed = (1..=env.trim_steps_per_judgement.max(1))
            .rev()
            .map(|k| env.voltage_down_n(current_v, k))
            .find(|t| *t >= env.min_voltage_mv && *t > self.probe_floor_mv)
            .unwrap_or_else(|| env.voltage_down(current_v));

        if caps.seek_hash {
            let power_margin = caps.power_w - m.power_w;
            let temp_margin = caps.temp_c - m.asic_temp_c;
            let step = if power_margin >= 15.0 && temp_margin >= 3.5 {
                2.0 * env.freq_step_mhz
            } else {
                env.freq_step_mhz
            };
            let mut next = m.frequency_mhz + step;
            if next >= self.probe_ceiling_mhz || next > env.max_freq_mhz {
                next = (m.frequency_mhz + env.freq_step_mhz).min(env.max_freq_mhz);
            }
            let has_headroom = temp_margin > 3.0 && power_margin > (1.0 + env.best_point_margin_w);
            if next > m.frequency_mhz + FREQ_TOLERANCE_MHZ
                && next <= env.max_freq_mhz
                && next < self.probe_ceiling_mhz
                && has_headroom
            {
                self.log_event(format!("headroom: raising to {next:.1} MHz"), m);
                return Some(TuneAction::SetFrequency(next));
            }
        }

        if caps.seek_efficiency && trimmed >= env.min_voltage_mv && trimmed > self.probe_floor_mv {
            self.pending_trim_from_mv = Some(current_v);
            self.last_commanded_voltage_mv = Some(trimmed);
            self.log_event(format!("trimming voltage to {trimmed} mV for efficiency"), m);
            return Some(TuneAction::SetVoltage(trimmed));
        }

        if caps.vf_trade_at_power_cap {
            let power_margin = caps.power_w - m.power_w;
            let power_capped = power_margin <= 6.0 + env.best_point_margin_w;
            let warm_enough = m.asic_temp_c >= env.vf_trade_min_temp_c;
            let stable_enough = m.fail_rate_pct.map_or(true, |r| r < 1.5);
            let vf_trimmed = env.voltage_down(current_v);
            if power_capped
                && m.frequency_mhz < env.max_freq_mhz
                && warm_enough
                && stable_enough
                && vf_trimmed >= env.min_voltage_mv
                && vf_trimmed > self.probe_floor_mv
            {
                self.pending_trim_from_mv = Some(current_v);
                self.last_commanded_voltage_mv = Some(vf_trimmed);
                self.log_event(format!("vf-trade: trimming voltage to {vf_trimmed} mV"), m);
                return Some(TuneAction::SetVoltage(vf_trimmed));
            }
        }

        if self.continuous {
            let has_headroom = m.asic_temp_c < caps.temp_c - 3.0
                && m.power_w < caps.power_w - 4.0 - env.best_point_margin_w;
            if has_headroom && m.frequency_mhz + FREQ_TOLERANCE_MHZ < env.max_freq_mhz {
                self.probe_ceiling_mhz = env.max_freq_mhz + env.freq_step_mhz;
                self.phase = TunePhase::Seeking;
                let next = (m.frequency_mhz + env.freq_step_mhz).min(env.max_freq_mhz);
                return Some(TuneAction::SetFrequency(next));
            }
        }

        if self.phase != TunePhase::Locked {
            self.phase = TunePhase::Locked;
            self.log_event("converged: holding best point", m);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(temp: f32, power: f32, hr: f32, freq: f32, mv: u16, fail: f32) -> Metrics {
        Metrics {
            asic_temp_c: temp,
            power_w: power,
            hashrate_ths: hr,
            frequency_mhz: freq,
            core_voltage_mv: mv,
            fan_auto: Some(true),
            fail_rate_pct: Some(fail),
        }
    }

    fn settle(t: &mut AutoTuner, m: &Metrics) -> Option<TuneAction> {
        let mut last = None;
        for _ in 0..NERDQX_ENVELOPE.settle_cycles {
            last = t.evaluate(m);
        }
        last
    }

    #[test]
    fn pareto_balanced_climbs_then_undervolts() {
        let mut t = AutoTuner::default();
        t.set_power_ceiling(Some(144.0));
        t.enable_profile(TuneProfile::Balanced);
        let a1 = settle(&mut t, &mk(50.0, 95.0, 4.8, 512.5, 1150, 0.2));
        assert_eq!(a1, Some(TuneAction::SetFrequency(537.5)));
        let a2 = settle(&mut t, &mk(56.0, 140.5, 5.4, 537.5, 1150, 0.2));
        assert_eq!(a2, Some(TuneAction::SetVoltage(1140)));
    }

    #[test]
    fn max_hash_vf_trade_runs_at_50c_and_reverts_bad_trim() {
        let mut t = AutoTuner::default();
        t.set_power_ceiling(Some(144.0));
        t.enable_profile(TuneProfile::MaxHash);
        let m1 = mk(50.0, 140.0, 6.2, 650.0, 1200, 0.5);
        assert_eq!(settle(&mut t, &m1), Some(TuneAction::SetVoltage(1195)));
        // Bad trim: fail rate 3.0% > 2.0% envelope limit -> reverts to 1200 mV & locks.
        let m_bad = mk(50.0, 138.0, 6.2, 650.0, 1195, 3.0);
        assert_eq!(settle(&mut t, &m_bad), Some(TuneAction::SetVoltage(1200)));
        assert_eq!(t.phase(), TunePhase::Locked);
    }

    #[test]
    fn two_strike_rejection_excludes_losing_clock() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Balanced);
        let _ = settle(&mut t, &mk(48.0, 80.0, 4.5, 450.0, 1280, 0.1));
        let bad = mk(49.0, 86.0, 4.4, 475.0, 1280, 0.1);
        assert_eq!(settle(&mut t, &bad), None); // 1st strike: re-measure
        assert_eq!(settle(&mut t, &bad), Some(TuneAction::SetFrequency(450.0))); // 2nd strike: revert
    }

    #[test]
    fn target_power_converges_and_undervolts() {
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Power(100.0));
        assert_eq!(
            settle(&mut t, &mk(45.0, 70.0, 4.2, 450.0, 1120, 0.1)),
            Some(TuneAction::SetFrequency(462.5))
        );
        // Inside 97..=99 W band -> undervolts by 2 * 5 mV = 10 mV
        assert_eq!(
            settle(&mut t, &mk(48.0, 98.0, 4.9, 500.0, 1120, 0.1)),
            Some(TuneAction::SetVoltage(1110))
        );
    }

    #[test]
    fn target_hashrate_converges_and_marks_unreachable() {
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Hashrate(10.0));
        let m_max = mk(55.0, 130.0, 7.0, 825.0, 1265, 0.2);
        assert_eq!(settle(&mut t, &m_max), None);
        assert_eq!(t.phase(), TunePhase::Converging);
        assert_eq!(settle(&mut t, &m_max), None);
        assert_eq!(t.phase(), TunePhase::Unreachable);
    }

    #[test]
    fn warmup_stall_escalates_revert_then_reinit() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Balanced);
        let _ = settle(&mut t, &mk(48.0, 80.0, 4.5, 450.0, 1120, 0.1));
        let stall = mk(40.0, 20.0, 0.0, 500.0, 1120, 0.0);
        let mut got_revert = false;
        let mut got_reinit = false;
        for _ in 0..(WARMUP_STALL_TIMEOUT_TICKS * 3) {
            match t.evaluate(&stall) {
                Some(TuneAction::SetFrequency(450.0)) => got_revert = true,
                Some(TuneAction::ReinitChain) => {
                    got_reinit = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(got_revert && got_reinit);
    }

    #[test]
    fn search_memory_roundtrip() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Efficient);
        let _ = settle(&mut t, &mk(45.0, 63.0, 4.5, 450.0, 1120, 0.1));
        let mem = t.memory().expect("best recorded");
        let mut t2 = AutoTuner::default();
        t2.enable_profile(TuneProfile::Efficient);
        t2.restore_memory(mem);
        assert_eq!(t2.best_point().unwrap().0, mem.best);
    }

    #[test]
    fn thermal_breach_forces_fan_full_then_restores() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Efficient);
        assert_eq!(
            t.evaluate(&mk(62.0, 70.0, 4.5, 450.0, 1120, 0.1)),
            Some(TuneAction::SetFanFull)
        );
        assert_eq!(
            t.evaluate(&mk(57.0, 70.0, 4.5, 450.0, 1120, 0.1)),
            Some(TuneAction::RestoreFanAuto)
        );
    }

    #[test]
    fn max_freq_transitions_to_undervolt_and_lock_without_noop_loop() {
        let mut t = AutoTuner::default();
        t.set_power_ceiling(Some(189.0));
        t.enable_profile(TuneProfile::Balanced);
        let at_max = mk(57.0, 111.0, 6.6, 825.0, 1185, 0.0);
        // Must not emit SetFrequency(825.0); should trim voltage instead.
        assert_eq!(settle(&mut t, &at_max), Some(TuneAction::SetVoltage(1175)));
        // If 1175 mV fails, it reverts to 1185 mV, tries fine 5 mV step (1180 mV), and if that fails too, locks at 1185 mV.
        let bad_trim = mk(57.0, 109.0, 6.5, 825.0, 1175, 2.5);
        assert_eq!(settle(&mut t, &bad_trim), Some(TuneAction::SetVoltage(1185)));
        assert_eq!(settle(&mut t, &at_max), Some(TuneAction::SetVoltage(1180)));
        let bad_fine = mk(57.0, 110.0, 6.5, 825.0, 1180, 2.5);
        assert_eq!(settle(&mut t, &bad_fine), Some(TuneAction::SetVoltage(1185)));
        assert_eq!(settle(&mut t, &at_max), None);
        assert_eq!(t.phase(), TunePhase::Locked);
        assert_eq!(settle(&mut t, &at_max), None);
        assert_eq!(t.phase(), TunePhase::Locked);
    }
}
