//! Supervisor-level ASIC auto-tuning.
//!
//! Runs as a task alongside the API server. Each cycle it reads a board's
//! telemetry (ASIC temperature, power, clock, core voltage) plus the
//! measured hashrate, then nudges frequency and voltage toward a profile's
//! goal — always inside hard thermal and power limits — by driving the
//! board through the same [`BoardCommand`] channel the manual tuning API
//! uses.
//!
//! The decision logic ([`AutoTuner::evaluate`]) is a pure function of the
//! current [`Metrics`] and tuner state, so it is unit-tested without any
//! hardware. The [`run`] task wires it to live telemetry and commands.
//!
//! # Prior art / acknowledgements
//!
//! The approach here is informed by the open-source Bitaxe auto-tuning
//! community. Unlike those tools — external scripts that drive the AxeOS
//! HTTP API — this runs inside the miner, but it borrows their proven
//! ideas. With thanks to:
//!
//! - **BitaxePID** by kha1n3vol3 — dual PID control, per-model profiles,
//!   snapshot persistence, and the tuning activity log.
//!   <https://github.com/kha1n3vol3/BitaxePID>
//! - **bitaxe-gamma-oc-script** by terminally-challenged — the sweep +
//!   coefficient-of-variation stability check.
//!   <https://github.com/terminally-challenged/bitaxe-gamma-oc-script>
//! - **bitaxe_frequency_sweeper** by andelorean — stepwise climb with
//!   temperature/VR/power thresholds and a values lookup table.
//!   <https://github.com/andelorean/bitaxe_frequency_sweeper>
//! - **bitaxe-temp-monitor** by Hurllz and **Bitaxe-Hashrate-Benchmark** /
//!   **Bitaxe-Temperature-Control** by WhiteyCookie — thermal-governor
//!   tuning and hashrate benchmarking.
//!   <https://github.com/Hurllz/bitaxe-temp-monitor>,
//!   <https://github.com/WhiteyCookie/Bitaxe-Temperature-Control>,
//!   <https://github.com/WhiteyCookie/Bitaxe-Hashrate-Benchmark>
//! - **AxeBench-Release** by WillItMod — the Quiet / Efficient / Balanced / Max-Hash profile
//!   framing and empirical benchmark harness.
//!   <https://github.com/WillItMod/AxeBench-Release>
//! - **D-Central's** Bitaxe overclocking and auto-tuning guides — safe
//!   frequency/voltage ranges, 24/7 temperature targets, and the
//!   ~15 W / 25 W power limits used for the profile caps.
//!   <https://d-central.tech/bitaxe-auto-tuning-scripts-guide/>

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{self, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

use super::commands::{BoardCommand, FanControlUpdate};
use super::registry::BoardRegistry;
use crate::api_client::types::MinerTelemetry;
use crate::asic::bm13xx::chip_profile;
use crate::tracing::prelude::*;

// --- tuning envelope: aliases the BM1370 entry in `chip_profile`, the
// single source of truth also used by the manual clamps in board/bitaxe.rs
// and asic/bm13xx/thread.rs. Serves as the profile-mode safety-breach floor
// (all profiles, regardless of which chip is attached) and as the
// fallback bound in `evaluate_target` when a board's chip model isn't
// recognized. ---
const MIN_FREQ_MHZ: f32 = chip_profile::BM1370.min_freq_mhz;
const MAX_FREQ_MHZ: f32 = chip_profile::BM1370.max_freq_mhz;
const MIN_VOLT_MV: u16 = chip_profile::BM1370.min_voltage_mv;
/// Ceiling the tuner will raise voltage to on its own. Below the hard
/// clamp: the tuner should never sit near the sustained-damage line.
const AUTO_VOLT_CEIL_MV: u16 = chip_profile::BM1370.auto_voltage_ceiling_mv;

const FREQ_STEP_MHZ: f32 = 25.0;
const VOLT_STEP_MV: u16 = 10;

/// Supervisor cycles between tuning steps. The scheduler's hashrate estimate
/// is a ~300 s windowed average, so a tuning step must wait about that long
/// before the measured hashrate reflects a clock change — otherwise a
/// just-changed clock is judged on stale data and the calibrated baseline
/// ratchets. At the 2 s cadence, 150 cycles ≈ 5 min/step (matching the
/// 5–10 min/point the manual overclocking guides use). Tuning is a slow
/// background optimizer by design.
const SETTLE_CYCLES: u32 = 150;
/// Cycles between successive thermal/power back-off steps. Far shorter than
/// a tuning step: a cap breach must be acted on promptly (temperature and
/// power are instantaneous readings, not windowed), but not every 2 s or we
/// overshoot before the previous drop takes effect.
const SAFETY_SETTLE_CYCLES: u32 = 6;
/// Relative margin a candidate point must beat the recorded best by (on
/// hashrate for hash-seeking profiles, on efficiency for efficiency-seeking
/// ones) to count as a genuine improvement rather than noise. Points judged
/// directly against real measurements from this chip, never an extrapolated
/// nameplate table.
const IMPROVEMENT_MARGIN: f32 = 0.03;
/// Below this hashrate the board is still warming up / not usefully hashing;
/// don't judge stability yet.
const MIN_HASHRATE_THS: f32 = 0.3;
/// Tolerance for comparing a live frequency reading to a recorded setpoint.
const FREQ_TOLERANCE_MHZ: f32 = 0.01;
/// Tolerance (mV) for deciding a live point is "at" a recorded voltage
/// setpoint. Absorbs regulator droop/ADC jitter (a measured vout lags the
/// commanded setpoint by up to ~one step); kept below `VOLT_STEP_MV` so an
/// intentionally-adjacent point is still distinct.
const VOLT_TOLERANCE_MV: u16 = 5;
/// Temperature (C) below the cap the die must fall to before a forced-full
/// fan episode is released. A hysteresis band so a die hovering at the cap
/// (its natural attractor) does not flap the fan every cycle.
const FAN_RELEASE_HYSTERESIS_C: f32 = 2.0;
/// Target mode: fraction of the target value the live measurement must be
/// within to count as "reached" and lock. A live power/hashrate reading
/// jitters cycle to cycle, so an exact match would never latch.
const TARGET_TOLERANCE_FRACTION: f32 = 0.02;
/// Target mode: consecutive settled cycles pinned at a frequency limit
/// (with the setpoint still unreached) before the target is declared
/// unreachable. Matches the two-strikes pattern `pending_reject_mhz` uses
/// elsewhere so a single noisy window doesn't trip it prematurely.
const UNREACHABLE_STRIKES: u32 = 2;

/// Most recent tuner events kept for the activity log.
const LOG_CAPACITY: usize = 40;

/// What the tuner optimizes toward, and the safety caps it respects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TuneProfile {
    /// Low noise/heat: modest clock, tight temperature cap.
    Quiet,
    /// Best efficiency (J/TH): undervolt while stable.
    Efficient,
    /// A middle ground between efficiency and hashrate.
    #[default]
    Balanced,
    /// Push the clock to its stable limit within thermal/power caps.
    MaxHash,
}

/// Hard limits and search bias for a profile.
struct Caps {
    temp_c: f32,
    power_w: f32,
    /// Seek higher clock (raising voltage if needed) vs. hold conservative.
    seek_hash: bool,
    /// Trim voltage for efficiency while stable.
    seek_efficiency: bool,
}

impl TuneProfile {
    fn caps(self) -> Caps {
        match self {
            TuneProfile::Quiet => Caps {
                temp_c: 55.0,
                power_w: 12.0,
                seek_hash: false,
                seek_efficiency: false,
            },
            TuneProfile::Efficient => Caps {
                temp_c: 60.0,
                power_w: 13.0,
                seek_hash: false,
                seek_efficiency: true,
            },
            TuneProfile::Balanced => Caps {
                temp_c: 62.0,
                power_w: 15.0,
                seek_hash: true,
                seek_efficiency: true,
            },
            TuneProfile::MaxHash => Caps {
                temp_c: 68.0,
                power_w: 22.0,
                seek_hash: true,
                seek_efficiency: false,
            },
        }
    }
}

/// A Braiins-OS-style setpoint the tuner converges to and holds, rather
/// than the profiles' "climb as far as the caps allow" search. Kept as a
/// separate type from [`TuneProfile`] (not a variant of it) so the
/// existing profile enum keeps deriving `Eq` and its persisted-file
/// format is untouched.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, ToSchema)]
#[serde(tag = "axis", content = "value", rename_all = "snake_case")]
pub enum TuneTarget {
    /// Target board power draw, in watts.
    Power(f32),
    /// Target aggregate hashrate, in TH/s.
    Hashrate(f32),
}

/// What the tuner is currently driving toward: a cap-based profile, or a
/// specific power/hashrate setpoint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TuneMode {
    Profile(TuneProfile),
    Target(TuneTarget),
}

impl Default for TuneMode {
    fn default() -> Self {
        TuneMode::Profile(TuneProfile::default())
    }
}

impl TuneMode {
    /// Safety caps for this mode. For a profile these are the profile's
    /// own caps (unchanged behavior). For a target these are synthesized
    /// guardrails -- never the setpoint itself, which is handled by the
    /// convergence logic in `evaluate_target`, not by treating the target
    /// as a ceiling to climb toward.
    fn caps(self) -> Caps {
        match self {
            TuneMode::Profile(profile) => profile.caps(),
            // No per-chip thermal max is known here, so reuse MaxHash's
            // ceiling rather than inventing one: target mode shouldn't be
            // more thermally restrictive than the existing highest-cap
            // profile already validated on this hardware.
            TuneMode::Target(TuneTarget::Power(watts)) => Caps {
                temp_c: 68.0,
                // Small headroom above the target so the breach branch
                // doesn't fight the convergence branch right at setpoint.
                power_w: watts * 1.05,
                seek_hash: false,
                seek_efficiency: false,
            },
            TuneMode::Target(TuneTarget::Hashrate(_)) => Caps {
                temp_c: 68.0,
                // The target's power draw isn't known in advance; reuse
                // MaxHash's ceiling as the outer safety bound.
                power_w: 22.0,
                seek_hash: false,
                seek_efficiency: false,
            },
        }
    }
}

/// A frequency/voltage operating point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize, ToSchema)]
pub struct TuneSetpoint {
    pub frequency_mhz: f32,
    pub core_voltage_mv: u16,
}

/// Live inputs to one tuner decision.
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    pub asic_temp_c: f32,
    pub power_w: f32,
    pub hashrate_ths: f32,
    pub frequency_mhz: f32,
    pub core_voltage_mv: u16,
    pub fan_min_percent: Option<u8>,
    pub fan_auto: Option<bool>,
}

/// A change the tuner wants applied to the board.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TuneAction {
    SetFrequency(f32),
    SetVoltage(u16),
    /// Force the fan to 100% duty. Issued once at the start of a
    /// temperature-cap breach, before the clock is touched, so the tuner
    /// never sacrifices hashrate while the fan still has headroom to cool
    /// the chip on its own.
    SetFanFull,
    /// Restore the fan to its automatic default curve once a
    /// temperature-cap breach has cleared.
    RestoreFanAuto,
    /// Slowly adjust the minimum fan speed in automatic mode to find a
    /// stable cooling state.
    SetFanMinPercent(u8),
}

/// Where the tuner is in its search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TunePhase {
    Disabled,
    /// Waiting for the chip/hashrate to settle before the first judgement.
    Warmup,
    /// Actively searching for a better operating point.
    Seeking,
    /// Backed off after hitting a thermal/power cap.
    BackedOff,
    /// Converged; holding the best known-good point.
    Locked,
    /// Target mode: stepping the clock toward the setpoint.
    Converging,
    /// Target mode: pinned at the chip's frequency limit and still not at
    /// the setpoint. Holding rather than continuing to step -- the target
    /// is not achievable on this hardware.
    Unreachable,
}

/// One activity-log entry, surfaced in the dashboard.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct TuneEvent {
    pub message: String,
    pub frequency_mhz: f32,
    pub core_voltage_mv: u16,
    pub asic_temp_c: f32,
    pub efficiency_j_th: Option<f32>,
}

/// Snapshot the API returns for `GET /boards/{name}/autotune`.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct AutoTuneStatus {
    pub enabled: bool,
    /// Set when `mode` is a cap-based profile; `None` in target mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<TuneProfile>,
    /// Set when `mode` is a power/hashrate setpoint; `None` in profile mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<TuneTarget>,
    /// The board's hashrate-target slider bounds (min/max/default/step, in
    /// TH/s), computed from this board's chip model and count. `None` when
    /// the board hasn't reported a recognized chip model yet. Populated
    /// regardless of current mode so a client can render the control
    /// before the user picks a target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hashrate_target_range: Option<TargetRange>,
    pub phase: TunePhase,
    pub frequency_mhz: Option<f32>,
    pub core_voltage_mv: Option<u16>,
    pub efficiency_j_th: Option<f32>,
    pub best: Option<TuneSetpoint>,
    pub log: Vec<TuneEvent>,
}

/// Slider bounds for a target-mode axis.
#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
pub struct TargetRange {
    pub min: f32,
    pub max: f32,
    pub default: f32,
    pub step: f32,
}

/// Compute the hashrate-target slider bounds for a board carrying
/// `chip_count` copies of `chip`. Only ever used for display/input-range
/// purposes -- never as ground truth for tuning decisions, which always
/// judge against live measured hashrate (see [`AutoTuner::evaluate_target`]).
pub fn hashrate_target_range(chip: chip_profile::ChipProfile, chip_count: u32) -> TargetRange {
    let scale = chip.nominal_gh_per_mhz * chip_count as f32 / 1000.0; // GH/s/MHz -> TH/s/MHz
    TargetRange {
        min: chip.min_freq_mhz * scale,
        max: chip.max_freq_mhz * scale,
        default: chip.default_freq_mhz * scale,
        step: 1.0,
    }
}

/// How the board is cooled. `Aio` is only honoured once the operator has
/// confirmed a fuse/PSU upgrade (see [`PowerCoolingConfig::upgraded`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoolingMode {
    /// Stock air cooling.
    #[default]
    Air,
    /// AiO liquid cooling / high-OC.
    Aio,
}

/// Avalon Nano 3S-style power & cooling settings: how much input power the
/// PSU, fuse and cooling can safely carry, and the ceiling the operator
/// picked inside that envelope.
///
/// Defaults are the out-of-the-box air-cooled preset: a stock 15 A fuse caps
/// the board at 180 W (15 A x 12 V), derated 80% to 144 W.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, ToSchema)]
pub struct PowerCoolingConfig {
    pub cooling_mode: CoolingMode,
    /// Nameplate PSU output, in watts.
    pub psu_rated_w: f32,
    /// Share of the maximum ceiling used as the default (1-100).
    pub derate_pct: f32,
    /// Fuse rating in the input path, in amps.
    pub fuse_rating_a: u8,
    /// Operator confirmation that the stock fuse was replaced.
    pub fuse_upgrade_confirmed: bool,
    /// Operator-chosen ceiling, in watts. `None` uses the preset default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_ceiling_w: Option<f32>,
}

impl Default for PowerCoolingConfig {
    /// `#1A Out-of-the-Box Air`.
    fn default() -> Self {
        Self {
            cooling_mode: CoolingMode::Air,
            psu_rated_w: 240.0,
            derate_pct: 80.0,
            fuse_rating_a: STOCK_FUSE_A,
            fuse_upgrade_confirmed: false,
            power_ceiling_w: None,
        }
    }
}

/// Stock input fuse, in amps.
const STOCK_FUSE_A: u8 = 15;
/// Most power a stock-fuse board may draw (15 A x 12 V), in watts.
const STOCK_MAX_W: f32 = 180.0;
/// Lowest selectable power ceiling, in watts.
const MIN_CEILING_W: f32 = 60.0;
/// Smallest fuse that supports the upgraded envelope, in amps.
const UPGRADED_FUSE_A: u8 = 20;
/// Estimated AiO pump/fan draw on the un-metered M3 header, in watts.
const AIO_PUMP_W: f32 = 15.0;

impl PowerCoolingConfig {
    /// `#1B Upgraded Air`: 20 A fuse confirmed, 192 W default, 240 W max.
    pub fn upgraded_air() -> Self {
        Self {
            fuse_rating_a: UPGRADED_FUSE_A,
            fuse_upgrade_confirmed: true,
            ..Self::default()
        }
    }

    /// `#2 AiO Liquid / High-OC`: upgraded fuse, 240 W unlocked.
    pub fn aio() -> Self {
        Self {
            cooling_mode: CoolingMode::Aio,
            derate_pct: 100.0,
            ..Self::upgraded_air()
        }
    }

    /// Whether the operator confirmed a fuse able to carry the upgraded envelope.
    pub fn upgraded(&self) -> bool {
        self.fuse_upgrade_confirmed && self.fuse_rating_a >= UPGRADED_FUSE_A
    }

    /// Preset label this configuration corresponds to.
    pub fn preset(&self) -> &'static str {
        match (self.upgraded(), self.cooling_mode) {
            (false, _) => "1A",
            (true, CoolingMode::Air) => "1B",
            (true, CoolingMode::Aio) => "2",
        }
    }

    /// Lowest ceiling the slider offers.
    pub fn min_ceiling_w(&self) -> f32 {
        MIN_CEILING_W
    }

    /// Highest ceiling the slider offers.
    pub fn max_ceiling_w(&self) -> f32 {
        if self.upgraded() {
            self.psu_rated_w
        } else {
            STOCK_MAX_W.min(self.psu_rated_w)
        }
    }

    /// Ceiling used when the operator picked none.
    pub fn default_ceiling_w(&self) -> f32 {
        (self.max_ceiling_w() * self.derate_pct / 100.0).max(MIN_CEILING_W)
    }

    /// Un-metered load on the input rail, in watts: the AiO pump/fan on M3
    /// draws from +12 V but is not seen by the TPS53647.
    pub fn pump_w(&self) -> f32 {
        if self.upgraded() && self.cooling_mode == CoolingMode::Aio {
            AIO_PUMP_W
        } else {
            0.0
        }
    }

    /// The input-power limit actually enforced, in watts: the chosen (or
    /// default) ceiling held inside the slider range, then clamped to what
    /// the fuse carries at the measured input voltage: `15 A * vin` on the
    /// stock fuse, `fuse_a * vin` less the un-metered pump once upgraded.
    ///
    /// With no usable input-voltage reading (`None`, non-finite, or `<= 0`)
    /// this fails closed to [`MIN_CEILING_W`], matching `mujina-esp32`.
    pub fn effective_ceiling_w(&self, vin_v: Option<f32>) -> f32 {
        let max = self.max_ceiling_w();
        let raw = self
            .power_ceiling_w
            .unwrap_or_else(|| self.default_ceiling_w());
        if !self.psu_rated_w.is_finite()
            || !raw.is_finite()
            || !max.is_finite()
            || max < MIN_CEILING_W
        {
            return MIN_CEILING_W;
        }
        let ceiling = raw.clamp(MIN_CEILING_W, max);
        let Some(vin) = vin_v.filter(|v| v.is_finite() && *v > 0.0) else {
            return MIN_CEILING_W;
        };
        let wall = if self.upgraded() {
            self.fuse_rating_a as f32 * vin - self.pump_w()
        } else {
            STOCK_FUSE_A as f32 * vin
        };
        ceiling.min(wall).max(MIN_CEILING_W)
    }

    /// Reject configurations that would exceed the stock envelope without a
    /// confirmed upgrade, or whose numbers are out of range.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(self.psu_rated_w.is_finite()
            && self.psu_rated_w >= MIN_CEILING_W
            && self.derate_pct > 0.0
            && self.derate_pct <= 100.0)
        {
            return Err("psu_rated_w or derate_pct out of range");
        }
        if !self.upgraded() {
            if self.fuse_upgrade_confirmed {
                return Err("fuse_upgrade_confirmed requires fuse_rating_a >= 20");
            }
            if self.fuse_rating_a > STOCK_FUSE_A {
                return Err("fuse_rating_a above 15 requires fuse_upgrade_confirmed");
            }
            if self.cooling_mode == CoolingMode::Aio {
                return Err("aio cooling requires fuse_upgrade_confirmed");
            }
        }
        if let Some(w) = self.power_ceiling_w
            && !(w >= self.min_ceiling_w() && w <= self.max_ceiling_w())
        {
            return Err("power_ceiling_w outside the allowed range for this fuse");
        }
        Ok(())
    }
}

/// Efficiency in joules per terahash, or `None` when not hashing.
fn efficiency_j_th(power_w: f32, hashrate_ths: f32) -> Option<f32> {
    (hashrate_ths > 0.0).then(|| power_w / hashrate_ths)
}

/// The pure tuning state machine.
///
/// Shared behind a mutex between the API handlers (which flip `enabled`
/// and `profile`) and the supervisor task (which calls [`Self::evaluate`]).
pub struct AutoTuner {
    enabled: bool,
    mode: TuneMode,
    /// Chip envelope for the board this tuner is driving, looked up from
    /// telemetry each cycle by the supervisor. `None` clamps to the
    /// conservative global `MIN/MAX_FREQ_MHZ` fallback.
    chip: Option<chip_profile::ChipProfile>,
    /// Count of chips on the board this tuner is driving, updated from
    /// telemetry each cycle. Defaults to 1.
    chip_count: u32,
    phase: TunePhase,
    /// Cycles since the last applied change (settle gate).
    cycles_since_change: u32,
    /// Best point actually measured this session: the setpoint plus the
    /// hashrate and efficiency it delivered. Every later point is compared
    /// directly against this real measurement rather than an extrapolated
    /// nameplate that may not match this chip.
    best: Option<(TuneSetpoint, f32, f32)>,
    /// Lowest clock a completed tuning step found did NOT improve on `best`
    /// (even after exhausting the voltage-recovery step). The search will
    /// not climb back to it, so it can't oscillate between a losing clock
    /// and its predecessor. Deliberately set ONLY on a genuine
    /// no-improvement verdict — never on a thermal/power safety back-off,
    /// which is transient and must stay retryable. That conflation was the
    /// original bug that capped Max Hash below the manual default.
    probe_ceiling_mhz: f32,
    /// A clock that failed to improve on `best` ONCE and is being re-measured
    /// before it is written off. The ~300 s windowed hashrate has sampling
    /// noise that can exceed the improvement margin, so a single unlucky
    /// window must not permanently exclude a genuinely-good clock (that would
    /// re-introduce the original bug in statistical form). Only a second
    /// consecutive failure at the same clock lowers `probe_ceiling_mhz`.
    pending_reject_mhz: Option<f32>,
    /// Highest voltage an efficiency undervolt step found did NOT improve on
    /// `best` (efficiency got worse, i.e. the undervolt cost hashrate). The
    /// mirror of `probe_ceiling_mhz` for the efficiency walk: the search
    /// won't trim back down to it, so it can't oscillate. `0` means none
    /// found yet.
    probe_floor_mv: u16,
    /// Last voltage this tuner commanded, tracked independently of the
    /// board's measured vout (which lags/droops relative to the setpoint by
    /// about as much as one step), so successive raise/trim steps actually
    /// move the setpoint instead of repeating a no-op.
    last_commanded_voltage_mv: Option<u16>,
    /// Whether the fan has been forced to 100% for the current temperature
    /// back-off episode; restored to automatic once temperature clears the
    /// cap.
    fan_forced_full: bool,
    last_commanded_fan_min_pct: Option<u8>,
    last_efficiency: Option<f32>,
    /// Target mode: consecutive settled cycles pinned at the chip's
    /// frequency limit with the setpoint still unreached. Two consecutive
    /// (mirroring `pending_reject_mhz`'s noise tolerance elsewhere in this
    /// file) trips `TunePhase::Unreachable` rather than stepping forever.
    stuck_at_limit_cycles: u32,
    /// Power/cooling envelope for this board, set through the `/psu` API.
    psu: PowerCoolingConfig,
    /// Whether the board has such an envelope (`BoardTelemetry::psu_limited`).
    /// Only then is `psu` enforced; other boards keep their profile caps.
    psu_enforced: bool,
    /// Measured input voltage and power, updated from telemetry each cycle.
    input_voltage_v: Option<f32>,
    input_power_w: Option<f32>,
    log: VecDeque<TuneEvent>,
}

impl Default for AutoTuner {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: TuneMode::default(),
            chip: None,
            chip_count: 1,
            phase: TunePhase::Disabled,
            cycles_since_change: 0,
            best: None,
            probe_ceiling_mhz: MAX_FREQ_MHZ + FREQ_STEP_MHZ,
            pending_reject_mhz: None,
            probe_floor_mv: 0,
            last_commanded_voltage_mv: None,
            fan_forced_full: false,
            last_commanded_fan_min_pct: None,
            last_efficiency: None,
            stuck_at_limit_cycles: 0,
            psu: PowerCoolingConfig::default(),
            psu_enforced: false,
            input_voltage_v: None,
            input_power_w: None,
            log: VecDeque::with_capacity(LOG_CAPACITY),
        }
    }
}

impl AutoTuner {
    /// Shared state reset for entering a fresh search, regardless of mode.
    ///
    /// Deliberately does NOT reset `fan_forced_full`: that flag tracks
    /// whether the *board* is currently sitting in a forced-100% fan
    /// override, not the tuning search, and switching modes (or
    /// disabling/re-enabling) does not touch the board's actual fan state.
    /// Clearing it here previously left the flag reporting "not forced"
    /// while the fan was still physically pinned at 100% from the prior
    /// profile's breach, so `evaluate` could never issue the
    /// `RestoreFanAuto` that would have handed it back — the fan stayed
    /// stuck at 100% until a fresh breach happened to re-arm the flag.
    fn reset_search(&mut self) {
        self.enabled = true;
        self.phase = TunePhase::Warmup;
        self.cycles_since_change = 0;
        // Fresh search: drop any best/log from a previous mode so we never
        // persist a stale point under the newly-selected mode.
        self.best = None;
        self.probe_ceiling_mhz = MAX_FREQ_MHZ + FREQ_STEP_MHZ;
        self.pending_reject_mhz = None;
        self.probe_floor_mv = 0;
        self.last_commanded_voltage_mv = None;
        self.last_commanded_fan_min_pct = None;
        self.stuck_at_limit_cycles = 0;
        self.log.clear();
    }

    /// Enable tuning with a cap-based profile, resetting the search.
    pub fn enable_profile(&mut self, profile: TuneProfile) {
        self.mode = TuneMode::Profile(profile);
        self.reset_search();
    }

    /// Enable tuning toward a power/hashrate setpoint, resetting the search.
    pub fn enable_target(&mut self, target: TuneTarget) {
        self.mode = TuneMode::Target(target);
        self.reset_search();
    }

    /// Update the chip envelope for the board this tuner is driving,
    /// looked up by the supervisor from the board's reported chip model
    /// each cycle. `None` when the model is unrecognized or not yet
    /// reported; `evaluate` falls back to the conservative global
    /// `MIN/MAX_FREQ_MHZ` in that case.
    pub fn set_chip(&mut self, chip: Option<chip_profile::ChipProfile>) {
        self.chip = chip;
    }

    /// Update the chip count for the board this tuner is driving, looked up
    /// by the supervisor from the board's telemetry each cycle.
    pub fn set_chip_count(&mut self, count: u32) {
        self.chip_count = count;
    }

    /// Set the power/cooling envelope for this board.
    pub fn set_psu(&mut self, psu: PowerCoolingConfig) {
        self.psu = psu;
    }

    pub fn psu(&self) -> PowerCoolingConfig {
        self.psu
    }

    /// Update the measured input voltage and power, and whether the board
    /// has a managed envelope, looked up by the supervisor from the board's
    /// telemetry each cycle.
    pub fn set_input(&mut self, voltage_v: Option<f32>, power_w: Option<f32>, enforced: bool) {
        self.input_voltage_v = voltage_v;
        self.input_power_w = power_w;
        self.psu_enforced = enforced;
    }

    /// Input voltage last seen in telemetry.
    pub fn input_voltage_v(&self) -> Option<f32> {
        self.input_voltage_v
    }

    /// Input power last seen in telemetry.
    pub fn input_power_w(&self) -> Option<f32> {
        self.input_power_w
    }

    /// The board power ceiling currently enforced, in watts.
    pub fn effective_ceiling_w(&self) -> f32 {
        self.psu.effective_ceiling_w(self.input_voltage_v)
    }

    /// The enforced ceiling, or infinity on a board with no managed envelope.
    fn board_limit_w(&self) -> f32 {
        if self.psu_enforced {
            self.effective_ceiling_w()
        } else {
            f32::INFINITY
        }
    }

    /// Retrieve the safety caps for the current mode, scaled dynamically
    /// by the board's chip count and held under the board power ceiling.
    fn caps(&self) -> Caps {
        let mut caps = self.mode.caps();
        // Scale profile caps and default hashrate target ceiling by chip count.
        // Power target mode is already board-wide and does not scale.
        if !matches!(self.mode, TuneMode::Target(TuneTarget::Power(_))) {
            caps.power_w *= self.chip_count as f32;
        }
        caps.power_w = caps.power_w.min(self.board_limit_w());
        caps
    }

    /// Disable tuning. The board keeps whatever setpoint it is at,
    /// including the fan — see [`Self::reset_search`] for why
    /// `fan_forced_full` is not reset here either.
    pub fn disable(&mut self) {
        self.enabled = false;
        self.phase = TunePhase::Disabled;
        self.last_commanded_voltage_mv = None;
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn status(
        &self,
        setpoint: Option<TuneSetpoint>,
        hashrate_target_range: Option<TargetRange>,
    ) -> AutoTuneStatus {
        let (profile, target) = match self.mode {
            TuneMode::Profile(profile) => (Some(profile), None),
            TuneMode::Target(target) => (None, Some(target)),
        };
        AutoTuneStatus {
            enabled: self.enabled,
            profile,
            target,
            hashrate_target_range,
            phase: self.phase,
            frequency_mhz: setpoint.map(|s| s.frequency_mhz),
            core_voltage_mv: setpoint.map(|s| s.core_voltage_mv),
            efficiency_j_th: self.last_efficiency,
            best: self.best.map(|(setpoint, ..)| setpoint),
            log: self.log.iter().cloned().collect(),
        }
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
        });
    }

    /// The core voltage this tuner believes is currently commanded. The
    /// board's measured vout droops below the commanded setpoint (by up to
    /// ~one step) and jitters, so all voltage decisions — recording `best`,
    /// matching `at_best`, computing the next raise/trim — work in this
    /// commanded domain. Falls back to the measured reading only before the
    /// tuner has issued its first voltage command.
    fn commanded_voltage(&self, m: &Metrics) -> u16 {
        self.last_commanded_voltage_mv.unwrap_or(m.core_voltage_mv)
    }

    /// Decide the next action from the latest metrics. Returns `None` when
    /// holding (settling, locked, or disabled). Pure aside from internal
    /// state; the caller applies the returned action to the hardware.
    pub fn evaluate(&mut self, m: &Metrics) -> Option<TuneAction> {
        if !self.enabled {
            return None;
        }
        self.last_efficiency = efficiency_j_th(m.power_w, m.hashrate_ths);
        self.cycles_since_change += 1;

        let caps = self.caps();

        // 1. Safety: over a hard cap -> back off on a fast cadence that does
        //    NOT wait for the long tuning settle (temperature and power are
        //    instantaneous). A breach is treated as a transient condition,
        //    never as permanent evidence the silicon can't run this clock —
        //    nothing here narrows the search space for future attempts.
        // The ceiling is an input-power limit (the fuse sees wall power), so it
        // is also checked against the measured input, not just core power.
        let over_input = self
            .input_power_w
            .is_some_and(|p| p > self.board_limit_w());
        if m.asic_temp_c > caps.temp_c || m.power_w > caps.power_w || over_input {
            self.phase = TunePhase::BackedOff;

            // Temperature breaches get the fan pushed to 100% first — the
            // automatic curve may still have headroom left (e.g. it only
            // reaches 100% well above where a profile's cap sits), so the
            // tuner should not sacrifice clock while the fan still has more
            // to give. Power breaches skip this: more airflow doesn't reduce
            // watts drawn.
            // If the fan is in automatic mode, we slowly increase the min fan
            // speed first to find a stable speed, avoiding thermal oscillation.
            if m.asic_temp_c > caps.temp_c {
                let mut fan_adjusted = false;
                if m.fan_auto == Some(true) {
                    if let Some(min_pct) = m.fan_min_percent {
                        if min_pct < 100 {
                            fan_adjusted = true;
                            let new_min = (min_pct + 5).min(100);
                            if self.last_commanded_fan_min_pct != Some(new_min)
                                || self.cycles_since_change >= SAFETY_SETTLE_CYCLES
                            {
                                self.last_commanded_fan_min_pct = Some(new_min);
                                self.cycles_since_change = 0;
                                self.log_event(
                                    format!(
                                        "temp {:.1}C over {:.0}C cap: slowly increasing fan min to {new_min}%",
                                        m.asic_temp_c, caps.temp_c
                                    ),
                                    m,
                                );
                                return Some(TuneAction::SetFanMinPercent(new_min));
                            }
                        }
                    }
                }

                if !fan_adjusted && !self.fan_forced_full {
                    self.fan_forced_full = true;
                    self.cycles_since_change = 0;
                    self.log_event(
                        format!(
                            "temp {:.1}C over {:.0}C cap: forcing fan to 100%",
                            m.asic_temp_c, caps.temp_c
                        ),
                        m,
                    );
                    return Some(TuneAction::SetFanFull);
                }
            }

            if self.cycles_since_change < SAFETY_SETTLE_CYCLES {
                return None;
            }
            self.cycles_since_change = 0;
            let why = if m.asic_temp_c > caps.temp_c {
                format!("temp {:.1}C over {:.0}C cap", m.asic_temp_c, caps.temp_c)
            } else if over_input {
                format!(
                    "input {:.1}W over {:.0}W ceiling",
                    self.input_power_w.unwrap_or_default(),
                    self.effective_ceiling_w()
                )
            } else {
                format!("power {:.1}W over {:.0}W cap", m.power_w, caps.power_w)
            };
            if m.frequency_mhz > MIN_FREQ_MHZ {
                let target = (m.frequency_mhz - FREQ_STEP_MHZ).max(MIN_FREQ_MHZ);
                self.log_event(format!("{why}: lowering to {target:.0} MHz"), m);
                return Some(TuneAction::SetFrequency(target));
            }
            if m.core_voltage_mv > MIN_VOLT_MV {
                let v = m
                    .core_voltage_mv
                    .saturating_sub(VOLT_STEP_MV)
                    .max(MIN_VOLT_MV);
                self.last_commanded_voltage_mv = Some(v);
                self.log_event(
                    format!("{why}: at clock floor, trimming voltage to {v} mV"),
                    m,
                );
                return Some(TuneAction::SetVoltage(v));
            }
            // At the clock floor and minimum voltage: nothing more to give.
            // The board's own thermal watchdog is the backstop.
            self.log_event(format!("{why}: at floor, holding"), m);
            return None;
        }

        // Not breached: release a forced-full fan episode only once the die
        // has fallen a hysteresis band below the cap. A die parked right at
        // the cap is the natural attractor for a hash-seeking profile, so
        // releasing on the first sub-cap reading would flap the fan (and, by
        // zeroing the counter each flip, stall the tuner). Don't reset the
        // settle counter here: a breach resolved by airflow alone shouldn't
        // also delay the next tuning judgement.
        if self.fan_forced_full && m.asic_temp_c < caps.temp_c - FAN_RELEASE_HYSTERESIS_C {
            self.fan_forced_full = false;
            self.log_event("temp back under cap: restoring automatic fan curve", m);
            return Some(TuneAction::RestoreFanAuto);
        }

        // 2. Tuning steps are slow: wait a full settle so the ~300 s windowed
        //    hashrate reflects the last change before it is judged.
        if self.cycles_since_change < SETTLE_CYCLES {
            return None;
        }
        self.cycles_since_change = 0;

        // Target mode converges to a fixed setpoint rather than climbing as
        // far as the caps allow -- entirely different logic from the
        // profile hill-climb below, so it's handled separately.
        if let TuneMode::Target(target) = self.mode {
            return self.evaluate_target(m, target);
        }

        // Not usefully hashing: genuine first-time warmup holds. A collapse
        // after `best` was already established falls through instead — it is
        // judged (and reverted) below like any other bad candidate, rather
        // than holding here forever.
        if m.hashrate_ths < MIN_HASHRATE_THS && self.best.is_none() {
            self.phase = TunePhase::Warmup;
            return None;
        }

        let hashrate = m.hashrate_ths;
        let efficiency = efficiency_j_th(m.power_w, hashrate).unwrap_or(f32::INFINITY);
        // All voltage reasoning is in the commanded domain (see helper), so a
        // recorded `best`, an `at_best` match, and the next raise/trim all
        // agree instead of chasing regulator droop.
        let commanded_v = self.commanded_voltage(m);

        // 3. At the setpoint recorded as `best`: this is a confirmation, not a
        //    new candidate (e.g. we just returned here after a transient
        //    thermal/power backoff resolved). Refresh the measurement and keep
        //    trying to extend the search from here — this is what lets the
        //    tuner retry climbing past a point it was once knocked away from,
        //    instead of getting stuck exactly where the interruption left it.
        let at_best = self.best.is_some_and(|(b, _, _)| {
            (m.frequency_mhz - b.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ
                && commanded_v.abs_diff(b.core_voltage_mv) <= VOLT_TOLERANCE_MV
        });

        if at_best {
            // A transient collapse while sitting at the known-good point
            // (e.g. a pool hiccup) must not overwrite the good recorded
            // measurement — hold here rather than poisoning `best`.
            if hashrate < MIN_HASHRATE_THS {
                return None;
            }
            self.pending_reject_mhz = None;
            self.best = Some((
                TuneSetpoint {
                    frequency_mhz: m.frequency_mhz,
                    core_voltage_mv: commanded_v,
                },
                hashrate,
                efficiency,
            ));
            return self.seek_further_or_lock(m, &caps);
        }

        // 4. A genuinely new candidate point: judge it directly against the
        //    best ever measured on this chip, never an extrapolated table.
        let strictly_improved = match self.best {
            None => true,
            Some((_, best_hash, best_eff)) => {
                let eff_win = efficiency < best_eff * (1.0 - IMPROVEMENT_MARGIN);
                let hash_win = hashrate > best_hash * (1.0 + IMPROVEMENT_MARGIN);
                if caps.seek_efficiency && caps.seek_hash {
                    eff_win || hash_win
                } else if caps.seek_efficiency {
                    eff_win
                } else {
                    hash_win
                }
            }
        };

        if strictly_improved {
            self.pending_reject_mhz = None;
            self.best = Some((
                TuneSetpoint {
                    frequency_mhz: m.frequency_mhz,
                    core_voltage_mv: commanded_v,
                },
                hashrate,
                efficiency,
            ));
            return self.seek_further_or_lock(m, &caps);
        }

        // Not an improvement. `best` is guaranteed set here — `None` forces
        // `strictly_improved`, so we can't reach this branch without one.
        let (best, ..) = self
            .best
            .expect("a non-improving candidate implies a recorded best");

        // Hash-seeking profiles get one chance to recover a clock ABOVE best
        // with more voltage before giving up on it. Only a climb can pay off
        // this way; a point at or below best just reverts (no point spending
        // ~5 min/step raising voltage at a clock that can't beat best, adding
        // heat the whole time).
        if caps.seek_hash
            && m.frequency_mhz > best.frequency_mhz + FREQ_TOLERANCE_MHZ
            && hashrate >= MIN_HASHRATE_THS
            && commanded_v + VOLT_STEP_MV <= AUTO_VOLT_CEIL_MV
            && m.power_w < caps.power_w - 1.0
        {
            let v = commanded_v + VOLT_STEP_MV;
            self.last_commanded_voltage_mv = Some(v);
            self.phase = TunePhase::Seeking;
            self.log_event(format!("no improvement: raising voltage to {v} mV"), m);
            return Some(TuneAction::SetVoltage(v));
        }

        // Reconcile back to the best point actually found, rather than holding
        // wherever the search ended.
        if (m.frequency_mhz - best.frequency_mhz).abs() > FREQ_TOLERANCE_MHZ {
            // A clock above best that lost even after voltage recovery is a
            // dead end — but the ~300 s hashrate estimate is noisy, so require
            // a SECOND consecutive failure at this clock before excluding it,
            // lest one unlucky window permanently cap a good clock. A collapse
            // below best just reverts upward without excluding anything.
            if m.frequency_mhz > best.frequency_mhz {
                let confirmed = self
                    .pending_reject_mhz
                    .is_some_and(|p| (p - m.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ);
                if confirmed {
                    self.probe_ceiling_mhz = self.probe_ceiling_mhz.min(m.frequency_mhz);
                    self.pending_reject_mhz = None;
                } else {
                    self.pending_reject_mhz = Some(m.frequency_mhz);
                    // A usefully-hashing point that merely underperformed might
                    // just be an unlucky window: hold and re-measure once before
                    // committing to exclude it. A collapse is unambiguous — don't
                    // sit at it, revert now (still only excluded on a second one).
                    if hashrate >= MIN_HASHRATE_THS {
                        self.phase = TunePhase::Seeking;
                        self.log_event(
                            format!(
                                "no improvement at {:.0} MHz: re-measuring before excluding",
                                m.frequency_mhz
                            ),
                            m,
                        );
                        return None;
                    }
                }
            }
            self.phase = TunePhase::Seeking;
            self.log_event(
                format!("reverting to best known-good {:.0} MHz", best.frequency_mhz),
                m,
            );
            return Some(TuneAction::SetFrequency(best.frequency_mhz));
        }
        if commanded_v.abs_diff(best.core_voltage_mv) > VOLT_TOLERANCE_MV {
            // An undervolt below best that lost efficiency/hashrate: record
            // it so the efficiency walk won't trim back down to it.
            if commanded_v < best.core_voltage_mv {
                self.probe_floor_mv = self.probe_floor_mv.max(commanded_v);
            }
            self.phase = TunePhase::Seeking;
            self.last_commanded_voltage_mv = Some(best.core_voltage_mv);
            self.log_event(
                format!("reverting to best known-good {} mV", best.core_voltage_mv),
                m,
            );
            return Some(TuneAction::SetVoltage(best.core_voltage_mv));
        }
        if self.phase != TunePhase::Locked {
            self.phase = TunePhase::Locked;
            self.log_event("converged: holding best known-good point", m);
        }
        None
    }

    /// Target-mode convergence plus efficiency optimization.
    ///
    /// The clock is stepped toward the setpoint, judged against live
    /// `m.power_w` / `m.hashrate_ths` (never an extrapolated table). Once
    /// inside the tolerance band the tuner does not just hold: it trims core
    /// voltage one step per settle window, keeping each trim only if J/TH did
    /// not get worse (and, for a hashrate target, the hashrate stayed in the
    /// band). A trim that hurts is reverted and recorded in `probe_floor_mv`
    /// so the walk never retries it.
    ///
    /// - Hashrate target: the clock holds the target hashrate and the
    ///   undervolt minimizes watts, i.e. best J/TH at that hashrate.
    /// - Power target: each successful trim frees watts, which drops power
    ///   below the band and lets the clock climb again, i.e. the most
    ///   hashrate that fits inside the power envelope. A clock that loses
    ///   hashrate on the way up (unstable at the trimmed voltage) is reverted
    ///   and capped via `probe_ceiling_mhz`.
    fn evaluate_target(&mut self, m: &Metrics, target: TuneTarget) -> Option<TuneAction> {
        let (target_value, current) = match target {
            TuneTarget::Power(watts) => (watts, m.power_w),
            TuneTarget::Hashrate(ths) => (ths, m.hashrate_ths),
        };

        // Not usefully hashing yet: hold rather than judge a target against
        // a chip that hasn't spun up.
        if m.hashrate_ths < MIN_HASHRATE_THS {
            self.phase = TunePhase::Warmup;
            return None;
        }

        let error = target_value - current;
        let tolerance = (target_value.abs() * TARGET_TOLERANCE_FRACTION).max(f32::EPSILON);
        let in_band = error.abs() <= tolerance;
        let min_v = self.chip.map_or(MIN_VOLT_MV, |c| c.min_voltage_mv);
        // Before the first voltage command this is the measured vout, which
        // droops below the setpoint; never record a point below a known
        // chip's floor.
        let commanded_v = match self.chip {
            Some(c) => self.commanded_voltage(m).max(c.min_voltage_mv),
            None => self.commanded_voltage(m),
        };
        let efficiency = efficiency_j_th(m.power_w, m.hashrate_ths).unwrap_or(f32::INFINITY);

        if let Some((best, best_hash, best_eff)) = self.best {
            let same_clock = (m.frequency_mhz - best.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ;

            // An undervolt below the recorded best that cost efficiency, or
            // (hashrate target) dropped hashrate out of the band: revert it
            // and never trim that low again.
            let undervolted = commanded_v + VOLT_TOLERANCE_MV < best.core_voltage_mv;
            let lost_hash = matches!(target, TuneTarget::Hashrate(_)) && error > tolerance;
            if same_clock
                && undervolted
                && (efficiency > best_eff * (1.0 + IMPROVEMENT_MARGIN) || lost_hash)
            {
                self.probe_floor_mv = self.probe_floor_mv.max(commanded_v);
                self.last_commanded_voltage_mv = Some(best.core_voltage_mv);
                self.phase = TunePhase::Converging;
                self.log_event(
                    format!(
                        "undervolt to {commanded_v} mV hurt: reverting to {} mV",
                        best.core_voltage_mv
                    ),
                    m,
                );
                return Some(TuneAction::SetVoltage(best.core_voltage_mv));
            }

            // Power target: a higher clock that delivers less hashrate than
            // the best point is unstable at this voltage. The windowed
            // hashrate is noisy, so re-measure once (the same two-strike rule
            // the profile climb uses) before going back and excluding it.
            if matches!(target, TuneTarget::Power(_))
                && m.frequency_mhz > best.frequency_mhz + FREQ_TOLERANCE_MHZ
                && m.hashrate_ths < best_hash * (1.0 - IMPROVEMENT_MARGIN)
            {
                let confirmed = self
                    .pending_reject_mhz
                    .is_some_and(|p| (p - m.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ);
                if !confirmed {
                    self.pending_reject_mhz = Some(m.frequency_mhz);
                    self.phase = TunePhase::Converging;
                    self.log_event(
                        format!(
                            "{:.0} MHz hashing below best: re-measuring before excluding",
                            m.frequency_mhz
                        ),
                        m,
                    );
                    return None;
                }
                self.pending_reject_mhz = None;
                self.probe_ceiling_mhz = self.probe_ceiling_mhz.min(m.frequency_mhz);
                self.phase = TunePhase::Converging;
                self.log_event(
                    format!(
                        "{:.0} MHz lost hashrate: reverting to {:.0} MHz",
                        m.frequency_mhz, best.frequency_mhz
                    ),
                    m,
                );
                return Some(TuneAction::SetFrequency(best.frequency_mhz));
            }
        }

        let current_point = (
            TuneSetpoint {
                frequency_mhz: m.frequency_mhz,
                core_voltage_mv: commanded_v,
            },
            m.hashrate_ths,
            efficiency,
        );

        if in_band {
            self.stuck_at_limit_cycles = 0;
            self.pending_reject_mhz = None;
            // This point survived the checks above: it is the new reference.
            self.best = Some(current_point);
            let trimmed = commanded_v.saturating_sub(VOLT_STEP_MV);
            if trimmed >= min_v && trimmed > self.probe_floor_mv {
                self.last_commanded_voltage_mv = Some(trimmed);
                self.phase = TunePhase::Seeking;
                self.log_event(
                    format!(
                        "target held at {:.0} MHz: trimming voltage to {trimmed} mV",
                        m.frequency_mhz
                    ),
                    m,
                );
                return Some(TuneAction::SetVoltage(trimmed));
            }
            if self.phase != TunePhase::Locked {
                self.phase = TunePhase::Locked;
                self.log_event(
                    format!(
                        "target reached: holding at {:.0} MHz, {commanded_v} mV",
                        m.frequency_mhz
                    ),
                    m,
                );
            }
            return None;
        }

        let (min_freq, chip_max) = self
            .chip
            .map(|c| (c.min_freq_mhz, c.max_freq_mhz))
            .unwrap_or((MIN_FREQ_MHZ, MAX_FREQ_MHZ));
        // A clock found unstable (power target) is excluded from the climb.
        let max_freq = if self.probe_ceiling_mhz <= chip_max {
            (self.probe_ceiling_mhz - FREQ_STEP_MHZ).max(min_freq)
        } else {
            chip_max
        };
        let step = if error > 0.0 {
            FREQ_STEP_MHZ
        } else {
            -FREQ_STEP_MHZ
        };
        let next = (m.frequency_mhz + step).clamp(min_freq, max_freq);

        // Below a power target but pinned under a clock found unstable: this
        // point passed the efficiency check above, so it is the most hashrate
        // that runs stably in the envelope. Lock (and persist) it rather than
        // reporting the target as unreachable.
        if error > 0.0
            && max_freq < chip_max
            && (next - m.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ
        {
            self.stuck_at_limit_cycles = 0;
            self.best = Some(current_point);
            if self.phase != TunePhase::Locked {
                self.phase = TunePhase::Locked;
                self.log_event(
                    format!(
                        "holding at {:.0} MHz, {commanded_v} mV: higher clocks unstable",
                        m.frequency_mhz
                    ),
                    m,
                );
            }
            return None;
        }

        // Pinned at a limit (the clamp landed back where we started) with
        // the setpoint still unreached: this is what "unreachable" means.
        if (next - m.frequency_mhz).abs() <= FREQ_TOLERANCE_MHZ {
            self.stuck_at_limit_cycles += 1;
            if self.stuck_at_limit_cycles >= UNREACHABLE_STRIKES {
                if self.phase != TunePhase::Unreachable {
                    self.phase = TunePhase::Unreachable;
                    self.log_event(
                        format!(
                            "target not reachable: holding at {:.0} MHz limit",
                            m.frequency_mhz
                        ),
                        m,
                    );
                }
            } else {
                self.phase = TunePhase::Converging;
            }
            return None;
        }

        self.stuck_at_limit_cycles = 0;
        self.phase = TunePhase::Converging;
        self.log_event(format!("converging: stepping to {next:.0} MHz"), m);
        Some(TuneAction::SetFrequency(next))
    }

    /// Having just confirmed or improved on `best`, try to extend the search
    /// (trim voltage for efficiency profiles, climb the clock for
    /// hash-seeking ones); lock if there's nothing further to try.
    fn seek_further_or_lock(&mut self, m: &Metrics, caps: &Caps) -> Option<TuneAction> {
        self.phase = TunePhase::Seeking;

        if caps.seek_hash {
            let power_margin = caps.power_w - m.power_w;
            let temp_margin = caps.temp_c - m.asic_temp_c;
            let step = if power_margin >= 15.0 && temp_margin >= 10.0 {
                2.0 * FREQ_STEP_MHZ
            } else {
                FREQ_STEP_MHZ
            };
            let mut next = m.frequency_mhz + step;
            if next >= self.probe_ceiling_mhz || next > MAX_FREQ_MHZ {
                next = m.frequency_mhz + FREQ_STEP_MHZ;
            }
            let has_headroom = temp_margin > 3.0 && power_margin > 1.0;
            if next <= MAX_FREQ_MHZ && next < self.probe_ceiling_mhz && has_headroom {
                self.log_event(format!("headroom: raising to {next:.0} MHz"), m);
                return Some(TuneAction::SetFrequency(next));
            }
        }

        // Trim from the commanded voltage, not the drooping measured one, so a
        // step moves the setpoint by exactly VOLT_STEP_MV rather than
        // droop+step (which would overshoot the stability cliff).
        let trimmed = self.commanded_voltage(m).saturating_sub(VOLT_STEP_MV);
        if caps.seek_efficiency && trimmed >= MIN_VOLT_MV && trimmed > self.probe_floor_mv {
            self.last_commanded_voltage_mv = Some(trimmed);
            self.log_event(
                format!("trimming voltage to {trimmed} mV for efficiency"),
                m,
            );
            return Some(TuneAction::SetVoltage(trimmed));
        }

        if self.phase != TunePhase::Locked {
            self.phase = TunePhase::Locked;
            self.log_event("converged: holding best known-good point", m);
        }
        None
    }
}

// --- persistence -----------------------------------------------------------

/// Persisted auto-tune state for a board, keyed by serial.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedProfile {
    /// Whether the tuner was actively enabled when this was saved. Only then
    /// is tuning resumed on the next boot, so a board the user left on manual
    /// control is never silently retuned.
    #[serde(default)]
    enabled: bool,
    /// Fallback/legacy field: the profile in effect, or `TuneProfile`'s
    /// default when the tuner was actually in target mode (see `target`).
    #[serde(default)]
    profile: TuneProfile,
    /// Set when the tuner was in target mode when saved. Older state files
    /// predate this field and simply lack it (`#[serde(default)]`), which
    /// resumes as profile mode -- the same behavior they always had.
    #[serde(default)]
    target: Option<TuneTarget>,
    #[serde(default)]
    setpoint: TuneSetpoint,
}

fn state_path() -> PathBuf {
    crate::config::state_dir().join("mujina-autotune.json")
}

fn load_saved() -> HashMap<String, SavedProfile> {
    match std::fs::read(state_path()) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(map) => map,
            Err(e) => {
                // Don't silently wipe on a corrupt file; surface it and start
                // empty rather than overwriting whatever is there.
                warn!(error = %e, "Ignoring unreadable autotune state file");
                Default::default()
            }
        },
        Err(_) => Default::default(),
    }
}

/// Split a [`TuneMode`] into the `(profile, target)` pair [`SavedProfile`]
/// stores. `profile` is always populated (falling back to `TuneProfile`'s
/// default in target mode) since the field predates target mode and other
/// code may still read it; `target` is `Some` only in target mode.
fn saved_profile_fields(mode: TuneMode) -> (TuneProfile, Option<TuneTarget>) {
    match mode {
        TuneMode::Profile(profile) => (profile, None),
        TuneMode::Target(target) => (TuneProfile::default(), Some(target)),
    }
}

fn save_profile(serial: &str, saved: SavedProfile) {
    let mut all = load_saved();
    all.insert(serial.to_string(), saved);
    let Ok(bytes) = serde_json::to_vec_pretty(&all) else {
        return;
    };
    // Atomic write: a crash mid-write must not truncate the file and lose
    // other boards' saved profiles. Write a temp file, then rename over.
    let path = state_path();
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, &bytes) {
        warn!(error = %e, path = %tmp.display(), "Failed to write autotune state");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        warn!(error = %e, path = %path.display(), "Failed to commit autotune state");
    }
}

// --- supervisor task -------------------------------------------------------

/// One independent [`AutoTuner`] per board, keyed by board name.
///
/// Every board tunes on its own: its own phase, its own sweep history, its
/// own enable state. That is only sound because each board now measures its
/// own hashrate (`BoardTelemetry::threads`); when the tuner could see only
/// the miner-wide aggregate it had to refuse to run at all with more than
/// one board connected, since it could not tell whose hashrate had moved.
///
/// Boards are keyed by name rather than serial because that is what the API
/// path uses and what the registry's command channels are keyed by. Serial
/// remains the persistence key -- it survives a rename or a different USB
/// port, which is what a saved profile needs to follow.
#[derive(Default)]
pub struct AutoTuners {
    by_board: HashMap<String, AutoTuner>,
}

impl AutoTuners {
    /// The tuner for `board`, created on first use.
    ///
    /// Creating on read is deliberate: a `GET` for a board that has never
    /// been tuned should report a disabled tuner, not 404, and the caller
    /// should not have to care which came first.
    pub fn get_mut(&mut self, board: &str) -> &mut AutoTuner {
        self.by_board.entry(board.to_string()).or_default()
    }

    /// Drop tuners for boards that are no longer connected, so an unplugged
    /// board does not keep its state and silently resume mid-sweep if a
    /// different board later takes its name.
    fn retain_connected(&mut self, connected: &HashSet<String>) {
        self.by_board.retain(|name, _| connected.contains(name));
    }
}

/// Shared handle: the API reads/writes the tuners, the task drives them.
pub type SharedAutoTuner = Arc<Mutex<AutoTuners>>;

/// Everything the supervisor needs to evaluate one board this tick.
struct BoardSnapshot {
    name: String,
    serial: Option<String>,
    metrics: Metrics,
    sender: mpsc::Sender<BoardCommand>,
    chip: Option<chip_profile::ChipProfile>,
    chip_count: u32,
    input_voltage_v: Option<f32>,
    input_power_w: Option<f32>,
    psu_limited: bool,
}

/// Per-board bookkeeping the supervisor carries between ticks.
///
/// Was loop-local scalars back when only one board could ever be tuned;
/// now one of these per board, or two boards would overwrite each other's
/// "have I already persisted this?" answers and thrash the state file.
#[derive(Default)]
struct Bookkeeping {
    /// Last locked setpoint persisted, so a lock only writes once.
    saved_best: Option<TuneSetpoint>,
    /// Last (enabled, mode) persisted, so an enable/disable transition OR a
    /// mode switch (profile<->target, or a new target value) while staying
    /// enabled is written through -- a reboot must resume the mode the user
    /// actually left running, not just whatever was active the last time
    /// `enabled` itself flipped.
    last_persisted: Option<(bool, TuneMode)>,
}

/// Sum of a board's own per-thread hashrate, in TH/s.
///
/// The board's measurement, never the miner-wide aggregate: with several
/// boards hashing, the aggregate cannot be attributed and tuning against it
/// would make each board react to its neighbours' changes.
fn board_hashrate_ths(board: &crate::api_client::types::BoardTelemetry) -> f32 {
    board.threads.iter().map(|t| t.hashrate).sum::<u64>() as f32 / 1e12
}

/// The boards present this tick, by both keys the supervisor tracks state
/// under: name for the live tuners, serial for the boot-resume record.
struct Connected {
    names: HashSet<String>,
    serials: HashSet<String>,
}

/// Collect a complete snapshot for every board that has one.
///
/// A board missing any reading is skipped for this tick rather than
/// defaulted: a missing temperature must never read as a value that
/// disables a cap, and a missing voltage must never underflow a step.
fn snapshot_boards(
    board_registry: &Arc<Mutex<BoardRegistry>>,
    threads: &[crate::api_client::types::ThreadTelemetry],
) -> (Vec<BoardSnapshot>, Connected) {
    let mut reg = board_registry.lock().unwrap_or_else(|e| e.into_inner());
    let boards = reg.boards(threads);
    // Every registered board, including ones whose telemetry is incomplete
    // this tick -- a board waiting on its first sensor sweep is present,
    // and must not have its tuner pruned out from under it.
    let connected = Connected {
        names: boards.iter().map(|b| b.name.clone()).collect(),
        serials: boards.iter().filter_map(|b| b.serial.clone()).collect(),
    };

    let mut snapshots = Vec::new();
    for board in boards {
        let Some(sender) = reg.command_sender(&board.name) else {
            continue;
        };
        let temp = board
            .temperatures
            .iter()
            .find(|t| t.name == "asic")
            .and_then(|t| t.temperature)
            .map(|t| t.as_degrees_c());
        let core = board.powers.iter().find(|p| p.name == "core");
        let input = board.powers.iter().find(|p| p.name == "input");
        let (Some(temp), Some(freq), Some(core)) = (temp, board.frequency_mhz, core) else {
            continue;
        };
        let (Some(power_w), Some(voltage_v)) = (core.power_w, core.voltage_v) else {
            continue;
        };
        let fan_min_percent = board.fans.first().and_then(|f| f.min_percent);
        let fan_auto = board.fans.first().and_then(|f| f.auto);
        snapshots.push(BoardSnapshot {
            metrics: Metrics {
                asic_temp_c: temp,
                power_w,
                hashrate_ths: board_hashrate_ths(&board),
                frequency_mhz: freq,
                core_voltage_mv: (voltage_v * 1000.0).round() as u16,
                fan_min_percent,
                fan_auto,
            },
            chip: board
                .chip_model
                .as_deref()
                .and_then(chip_profile::profile_for),
            chip_count: board.chip_count.unwrap_or(1),
            input_voltage_v: input.and_then(|p| p.voltage_v),
            input_power_w: input.and_then(|p| p.power_w),
            psu_limited: board.psu_limited,
            name: board.name.clone(),
            serial: board.serial.clone(),
            sender,
        });
    }
    (snapshots, connected)
}

/// Run the auto-tuning supervisor until cancelled.
///
/// Each cycle it evaluates **every** connected board against its own tuner,
/// using that board's own measured hashrate, and applies any action through
/// that board's command channel. Persists each board's best point when its
/// tuner locks.
///
/// One task drives all boards rather than one task per board. The work per
/// tick is a few microseconds of arithmetic and a `try_send`, so there is
/// nothing to gain from parallelism, and a single loop keeps the ordering of
/// state-file writes obvious.
pub async fn run(
    tuners: SharedAutoTuner,
    board_registry: Arc<Mutex<BoardRegistry>>,
    miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    cancel: CancellationToken,
) {
    let mut tick = time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut bookkeeping: HashMap<String, Bookkeeping> = Default::default();
    // Serials we have already considered for boot-time resume, so it happens
    // at most once per board per run.
    let mut resumed: HashSet<String> = Default::default();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tick.tick() => {}
        }

        let telemetry = miner_telemetry_rx.borrow().clone();
        let (snapshots, connected) = snapshot_boards(&board_registry, &telemetry.threads);
        {
            let mut t = tuners.lock().unwrap_or_else(|e| e.into_inner());
            t.retain_connected(&connected.names);
        }
        bookkeeping.retain(|name, _| connected.names.contains(name));
        // Forget the resume record for a board that went away, so a board
        // that comes back -- a USB blip, a replug -- resumes its saved
        // profile again. Its tuner was just dropped above, so without this
        // a momentary disconnect would silently leave that board on manual
        // control for the rest of the daemon's life.
        resumed.retain(|serial| connected.serials.contains(serial));

        for snapshot in snapshots {
            tune_one_board(&tuners, &snapshot, &mut bookkeeping, &mut resumed);
        }
    }
}

/// Evaluate and act on a single board. Split out of [`run`] so the per-board
/// logic reads the same as it did when only one board could ever be tuned.
fn tune_one_board(
    tuners: &SharedAutoTuner,
    snapshot: &BoardSnapshot,
    bookkeeping: &mut HashMap<String, Bookkeeping>,
    resumed: &mut HashSet<String>,
) {
    let BoardSnapshot {
        name,
        serial,
        metrics,
        sender,
        chip,
        chip_count,
        input_voltage_v,
        input_power_w,
        psu_limited,
    } = snapshot;
    let book = bookkeeping.entry(name.clone()).or_default();

    {
        let mut all = tuners.lock().unwrap_or_else(|e| e.into_inner());
        let t = all.get_mut(name);
        t.set_chip(*chip);
        t.set_chip_count(*chip_count);
        t.set_input(*input_voltage_v, *input_power_w, *psu_limited);
    }

    // Boot-time resume: if this board was actively auto-tuning when it was
    // last saved, re-enable its tuner so it converges again. We do NOT
    // blindly re-apply a stored setpoint — a board left on manual control
    // keeps its manual settings.
    let key = serial.as_deref().unwrap_or(name);
    if resumed.insert(key.to_string())
        && let Some(saved) = load_saved().get(key).cloned()
        && saved.enabled
    {
        let mut all = tuners.lock().unwrap_or_else(|e| e.into_inner());
        let t = all.get_mut(name);
        if !t.is_enabled() {
            if let Some(target) = saved.target {
                t.enable_target(target);
                info!(board = %name, ?target, "Resuming saved auto-tune target");
            } else {
                t.enable_profile(saved.profile);
                info!(board = %name, profile = ?saved.profile, "Resuming saved auto-tune profile");
            }
        }
    }

    // Decide (holding the tuner lock only for the decision).
    let (action, locked_best) = {
        let mut all = tuners.lock().unwrap_or_else(|e| e.into_inner());
        let t = all.get_mut(name);
        let action = t.evaluate(metrics);
        let locked = (t.phase == TunePhase::Locked)
            .then(|| t.best.map(|(setpoint, ..)| setpoint))
            .flatten();
        (action, locked)
    };

    // Persist a freshly-locked best-known-good point (once).
    if let Some(best) = locked_best
        && book.saved_best != Some(best)
    {
        book.saved_best = Some(best);
        let mode = tuners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(name)
            .mode;
        let (profile, target) = saved_profile_fields(mode);
        save_profile(
            key,
            SavedProfile {
                enabled: true,
                profile,
                target,
                setpoint: best,
            },
        );
        info!(board = %name, ?best, "Auto-tune converged; profile saved");
    }

    // Persist enable/disable transitions AND mode switches (profile<->
    // target, or a new target value/profile while staying enabled) so a
    // reboot resumes the mode the user actually left running rather than
    // whatever was active the last time `enabled` itself flipped.
    let (enabled_now, mode_now, best_now) = {
        let mut all = tuners.lock().unwrap_or_else(|e| e.into_inner());
        let t = all.get_mut(name);
        (t.enabled, t.mode, t.best.map(|(setpoint, ..)| setpoint))
    };
    if book.last_persisted != Some((enabled_now, mode_now)) {
        book.last_persisted = Some((enabled_now, mode_now));
        // A new mode must persist its own lock, even if it lands on the same
        // setpoint the previous mode locked at.
        book.saved_best = None;
        let setpoint = best_now.unwrap_or(TuneSetpoint {
            frequency_mhz: metrics.frequency_mhz,
            core_voltage_mv: metrics.core_voltage_mv,
        });
        let (profile, target) = saved_profile_fields(mode_now);
        save_profile(
            key,
            SavedProfile {
                enabled: enabled_now,
                profile,
                target,
                setpoint,
            },
        );
    }

    // Apply the action through the board command channel.
    if let Some(action) = action {
        let (cmd, desc): (BoardCommand, String) = match action {
            TuneAction::SetFrequency(mhz) => {
                let (tx, _rx) = oneshot::channel();
                (
                    BoardCommand::SetFrequency { mhz, reply: tx },
                    format!("{mhz:.0} MHz"),
                )
            }
            TuneAction::SetVoltage(mv) => {
                let (tx, _rx) = oneshot::channel();
                (
                    BoardCommand::SetCoreVoltage {
                        millivolts: mv,
                        reply: tx,
                    },
                    format!("{mv} mV"),
                )
            }
            TuneAction::SetFanFull => {
                let (tx, _rx) = oneshot::channel();
                (
                    BoardCommand::SetFanControl {
                        update: FanControlUpdate {
                            auto: false,
                            percent: Some(100),
                            ..Default::default()
                        },
                        reply: tx,
                    },
                    "fan 100%".to_string(),
                )
            }
            TuneAction::RestoreFanAuto => {
                let (tx, _rx) = oneshot::channel();
                (
                    BoardCommand::SetFanControl {
                        // Auto with no overrides: the board resolves the
                        // documented default target/minimum. Phase-1
                        // limitation: this restores the *default* curve,
                        // not a custom one the operator may have set.
                        update: FanControlUpdate {
                            auto: true,
                            ..Default::default()
                        },
                        reply: tx,
                    },
                    "fan auto".to_string(),
                )
            }
            TuneAction::SetFanMinPercent(new_min) => {
                let (tx, _rx) = oneshot::channel();
                (
                    BoardCommand::SetFanControl {
                        update: FanControlUpdate {
                            auto: true,
                            min_percent: Some(new_min),
                            ..Default::default()
                        },
                        reply: tx,
                    },
                    format!("fan auto min {new_min}%"),
                )
            }
        };
        // Best-effort: a full command buffer just means we retry next cycle.
        if let Err(e) = sender.try_send(cmd) {
            debug!(board = %name, error = %e, "Auto-tune command dropped (busy); will retry");
        } else {
            debug!(board = %name, action = %desc, "Auto-tune applied");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(temp: f32, power: f32, hash_ths: f32, freq: f32, volt: u16) -> Metrics {
        Metrics {
            asic_temp_c: temp,
            power_w: power,
            hashrate_ths: hash_ths,
            frequency_mhz: freq,
            core_voltage_mv: volt,
            fan_min_percent: None,
            fan_auto: None,
        }
    }

    /// Drive `evaluate` past the settle gate and return the action taken on
    /// the acting cycle.
    fn step_to_action(t: &mut AutoTuner, metrics: &Metrics) -> Option<TuneAction> {
        let mut last = None;
        for _ in 0..SETTLE_CYCLES {
            last = t.evaluate(metrics);
        }
        last
    }

    #[test]
    fn disabled_tuner_does_nothing() {
        let mut t = AutoTuner::default();
        assert_eq!(t.evaluate(&m(60.0, 12.0, 1.2, 525.0, 1150)), None);
    }

    #[test]
    fn each_board_tunes_independently() {
        // The whole point of the per-board split: enabling one board must
        // not enable another, and their sweeps must not share phase.
        let mut tuners = AutoTuners::default();
        tuners
            .get_mut("board-a")
            .enable_profile(TuneProfile::MaxHash);

        assert!(tuners.get_mut("board-a").is_enabled());
        assert!(!tuners.get_mut("board-b").is_enabled());

        let metrics = m(50.0, 12.0, 1.2, 525.0, 1150);
        assert!(matches!(
            step_to_action(tuners.get_mut("board-a"), &metrics),
            Some(TuneAction::SetFrequency(_))
        ));
        assert_eq!(tuners.get_mut("board-b").evaluate(&metrics), None);
    }

    #[test]
    fn disconnected_boards_lose_their_tuner() {
        // A board that goes away must not leave state behind for whatever
        // reconnects under the same name to resume mid-sweep.
        let mut tuners = AutoTuners::default();
        tuners
            .get_mut("board-a")
            .enable_profile(TuneProfile::MaxHash);
        tuners.get_mut("board-b").enable_profile(TuneProfile::Quiet);

        tuners.retain_connected(&HashSet::from(["board-b".to_string()]));

        assert!(!tuners.get_mut("board-a").is_enabled());
        assert!(tuners.get_mut("board-b").is_enabled());
    }

    #[test]
    fn settles_before_acting() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        let metrics = m(50.0, 12.0, 1.2, 525.0, 1150);
        // No action until the settle gate elapses.
        for _ in 0..SETTLE_CYCLES - 1 {
            assert_eq!(t.evaluate(&metrics), None);
        }
        assert!(matches!(
            t.evaluate(&metrics),
            Some(TuneAction::SetFrequency(_))
        ));
    }

    /// Drive `evaluate` through the (short) safety cadence and return the last
    /// action — over-cap back-off does not wait for the long tuning settle.
    fn safety_step(t: &mut AutoTuner, metrics: &Metrics) -> Option<TuneAction> {
        let mut last = None;
        for _ in 0..SAFETY_SETTLE_CYCLES {
            last = t.evaluate(metrics);
        }
        last
    }

    #[test]
    fn temp_breach_forces_fan_before_dropping_clock() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Balanced); // temp cap 62
        let hot = m(70.0, 14.0, 1.3, 550.0, 1150);
        // First reaction to a temperature breach is to max the fan, NOT to
        // give up clock while the fan curve may still have headroom.
        assert_eq!(t.evaluate(&hot), Some(TuneAction::SetFanFull));
        assert_eq!(t.phase, TunePhase::BackedOff);
        assert!(t.fan_forced_full);
        // Fan already full and still over cap after the safety settle: only
        // now does the clock drop.
        let mut action = None;
        for _ in 0..SAFETY_SETTLE_CYCLES {
            action = t.evaluate(&hot);
        }
        assert_eq!(action, Some(TuneAction::SetFrequency(525.0)));
    }

    #[test]
    fn power_breach_drops_clock_without_touching_fan() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Quiet); // power cap 12
        // Power breaches skip the fan (airflow doesn't cut watts) and drop
        // the clock directly.
        let action = safety_step(&mut t, &m(50.0, 15.0, 1.2, 525.0, 1150));
        assert_eq!(action, Some(TuneAction::SetFrequency(500.0)));
        assert!(!t.fan_forced_full);
    }

    #[test]
    fn restores_fan_when_temp_clears() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash); // temp cap 68
        assert_eq!(
            t.evaluate(&m(70.0, 15.0, 1.0, 550.0, 1150)),
            Some(TuneAction::SetFanFull)
        );
        // Temperature back under cap: restore the automatic curve before
        // resuming normal tuning.
        assert_eq!(
            t.evaluate(&m(60.0, 15.0, 1.0, 550.0, 1150)),
            Some(TuneAction::RestoreFanAuto)
        );
        assert!(!t.fan_forced_full);
    }

    #[test]
    fn profile_switch_does_not_strand_a_forced_full_fan() {
        // Regression test: switching profiles while the fan is forced to
        // 100% from a prior breach must not lose track of that override.
        // Losing it meant the fan stayed physically pinned at 100% forever
        // (or until a fresh breach happened to re-arm the flag), even once
        // temperature was comfortably under the new profile's cap.
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Balanced); // temp cap 62
        assert_eq!(
            t.evaluate(&m(70.0, 14.0, 1.3, 525.0, 1150)),
            Some(TuneAction::SetFanFull)
        );
        assert!(t.fan_forced_full);

        // Operator switches profile while the fan is still forced full.
        t.enable_profile(TuneProfile::Efficient); // temp cap 60
        assert!(
            t.fan_forced_full,
            "switching profiles must not forget the board's fan is still forced full"
        );

        // Comfortably under Efficient's release threshold (60 - 2 = 58): the
        // tuner must still be able to hand the fan back to the auto curve.
        assert_eq!(
            t.evaluate(&m(55.0, 10.0, 1.0, 400.0, 1100)),
            Some(TuneAction::RestoreFanAuto)
        );
        assert!(!t.fan_forced_full);
    }

    #[test]
    fn thermal_backoff_does_not_permanently_cap_climb() {
        // Regression test for the reported bug: a thermal excursion must not
        // teach the tuner that the clock is unreachable. The probe ceiling
        // (which gates future climbing) stays wide open through a full
        // temperature back-off.
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash); // temp cap 68
        let hot = m(70.0, 15.0, 1.0, 550.0, 1150);
        assert_eq!(t.evaluate(&hot), Some(TuneAction::SetFanFull));
        let mut dropped = None;
        for _ in 0..SAFETY_SETTLE_CYCLES {
            dropped = t.evaluate(&hot);
        }
        assert_eq!(dropped, Some(TuneAction::SetFrequency(525.0)));
        assert_eq!(t.probe_ceiling_mhz, MAX_FREQ_MHZ + FREQ_STEP_MHZ);
    }

    #[test]
    fn over_cap_at_clock_floor_trims_voltage() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Quiet); // power cap 12
        // Already at the clock floor and over the power cap: shed voltage.
        // Starts one step above the voltage floor so the trim has somewhere
        // to land (the floor itself equals BM1370's nominal-stock voltage,
        // so there is no headroom below it).
        let action = safety_step(&mut t, &m(50.0, 15.0, 1.0, MIN_FREQ_MHZ, 1160));
        assert_eq!(action, Some(TuneAction::SetVoltage(1150)));
    }

    #[test]
    fn maxhash_climbs_with_headroom() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        // Cool, low power, first solid point -> raise clock.
        let action = step_to_action(&mut t, &m(55.0, 13.0, 1.25, 550.0, 1150));
        assert_eq!(action, Some(TuneAction::SetFrequency(575.0)));
    }

    #[test]
    fn stable_point_with_headroom_climbs_the_clock() {
        // Judged on the measured hashrate directly (no nameplate table): a
        // solid point with thermal/power headroom pushes the clock up.
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        let action = step_to_action(&mut t, &m(55.0, 11.5, 1.0, 525.0, 1150));
        assert_eq!(action, Some(TuneAction::SetFrequency(550.0)));
    }

    #[test]
    fn reverts_to_best_when_higher_clock_does_not_improve() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        // Baseline 525 at the voltage ceiling, ~1.2 TH/s.
        step_to_action(&mut t, &m(55.0, 14.0, 1.2, 525.0, AUTO_VOLT_CEIL_MV));
        // A higher clock delivers no more hashrate and voltage is already
        // maxed (no recovery). First failure only flags it for re-measure —
        // one noisy window must not exclude a clock.
        let first = step_to_action(&mut t, &m(60.0, 15.0, 1.2, 600.0, AUTO_VOLT_CEIL_MV));
        assert_eq!(first, None);
        assert_eq!(t.probe_ceiling_mhz, MAX_FREQ_MHZ + FREQ_STEP_MHZ);
        // A second consecutive failure confirms it: revert to best and mark
        // 600 as the probe ceiling.
        let second = step_to_action(&mut t, &m(60.0, 15.0, 1.2, 600.0, AUTO_VOLT_CEIL_MV));
        assert_eq!(second, Some(TuneAction::SetFrequency(525.0)));
        assert_eq!(t.probe_ceiling_mhz, 600.0);
    }

    #[test]
    fn converges_reapplies_best_then_locks() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        let v = AUTO_VOLT_CEIL_MV;
        // 525 solid -> climb to 550.
        let a1 = step_to_action(&mut t, &m(55.0, 14.0, 1.2, 525.0, v));
        assert_eq!(a1, Some(TuneAction::SetFrequency(550.0)));
        // 550 no better, voltage maxed: first failure re-measures, second
        // reverts to 525.
        assert_eq!(step_to_action(&mut t, &m(56.0, 15.0, 1.2, 550.0, v)), None);
        let a2 = step_to_action(&mut t, &m(56.0, 15.0, 1.2, 550.0, v));
        assert_eq!(a2, Some(TuneAction::SetFrequency(525.0)));
        // Back at best; 550 is now the probe ceiling, so it locks here
        // instead of climbing into the known-bad clock again.
        let a3 = step_to_action(&mut t, &m(55.0, 14.0, 1.2, 525.0, v));
        assert_eq!(a3, None);
        assert_eq!(t.phase, TunePhase::Locked);
        assert_eq!(t.best.map(|(sp, ..)| sp.frequency_mhz), Some(525.0));
    }

    #[test]
    fn one_noisy_window_does_not_exclude_a_good_clock() {
        // The noise guard: a single unlucky hashrate window at a higher clock
        // flags it for re-measure but must NOT lower the probe ceiling. If the
        // clock then measures well, it becomes the new best and climbing
        // continues — the original bug (permanent exclusion) cannot recur.
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        // Baseline 525 ~1.0 TH/s at the voltage ceiling (no recovery ladder).
        step_to_action(&mut t, &m(55.0, 14.0, 1.0, 525.0, AUTO_VOLT_CEIL_MV));
        // 550 reads low once (unlucky window): re-measure, ceiling untouched.
        assert_eq!(
            step_to_action(&mut t, &m(55.0, 14.0, 1.0, 550.0, AUTO_VOLT_CEIL_MV)),
            None
        );
        assert_eq!(t.probe_ceiling_mhz, MAX_FREQ_MHZ + FREQ_STEP_MHZ);
        // 550 now measures well: it becomes best and the tuner keeps climbing.
        let action = step_to_action(&mut t, &m(55.0, 14.0, 1.1, 550.0, AUTO_VOLT_CEIL_MV));
        assert_eq!(action, Some(TuneAction::SetFrequency(575.0)));
        assert_eq!(t.best.map(|(sp, ..)| sp.frequency_mhz), Some(550.0));
    }

    #[test]
    fn best_voltage_tracks_commanded_not_measured_vout() {
        // Regression for the vout-droop domain confusion: after the tuner
        // raises voltage, `best` and the `at_best` match use the commanded
        // value, so a measured reading that droops below it still locks
        // instead of livelocking in a no-op revert.
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        // Baseline 525/1150 -> climb to 550.
        step_to_action(&mut t, &m(55.0, 13.0, 1.0, 525.0, 1150));
        // 550 no gain -> raise voltage to 1160 (commanded).
        assert_eq!(
            step_to_action(&mut t, &m(55.0, 13.0, 1.0, 550.0, 1150)),
            Some(TuneAction::SetVoltage(1160))
        );
        // 1160 improves and becomes best; measured vout reads 1152 (droops
        // below the 1160 commanded). The tuner must still recognise it as best
        // and not thrash.
        let action = step_to_action(&mut t, &m(58.0, 14.0, 1.1, 550.0, 1152));
        // Improved -> record best at commanded 1160 and keep climbing.
        assert_eq!(action, Some(TuneAction::SetFrequency(575.0)));
        assert_eq!(t.best.map(|(sp, ..)| sp.core_voltage_mv), Some(1160));
    }

    #[test]
    fn fan_episode_does_not_flap_at_the_cap() {
        // Hysteresis: with the die hovering just below the cap after a forced
        // -full episode, the fan is NOT released (which would flap it every
        // cycle and stall the tuner). It stays forced until a clear margin.
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash); // temp cap 68
        assert_eq!(
            t.evaluate(&m(70.0, 15.0, 1.0, 550.0, 1150)),
            Some(TuneAction::SetFanFull)
        );
        // 67C is under the 68 cap but inside the 2C hysteresis band: hold the
        // fan full, do not flap.
        assert_eq!(t.evaluate(&m(67.0, 15.0, 1.0, 550.0, 1150)), None);
        assert!(t.fan_forced_full);
        // Only a clear drop below cap-hysteresis releases it.
        assert_eq!(
            t.evaluate(&m(65.0, 15.0, 1.0, 550.0, 1150)),
            Some(TuneAction::RestoreFanAuto)
        );
        assert!(!t.fan_forced_full);
    }

    #[test]
    fn voltage_steps_accumulate_despite_lagging_measurement() {
        // Regression test for the voltage-drift defect: raise steps are
        // computed from the tuner's own last-commanded value, not the
        // regulator's lagging measured vout.
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        // Baseline at 525/1150 -> climb to 550.
        step_to_action(&mut t, &m(55.0, 13.0, 1.0, 525.0, 1150));
        // 550 no hashrate gain -> first voltage raise to 1160.
        let a1 = step_to_action(&mut t, &m(55.0, 13.0, 1.0, 550.0, 1150));
        assert_eq!(a1, Some(TuneAction::SetVoltage(1160)));
        // Measurement still reads the old 1150 (regulator lag), but the next
        // raise builds on the commanded 1160 -> 1170, not another 1160.
        let a2 = step_to_action(&mut t, &m(55.0, 13.0, 1.0, 550.0, 1150));
        assert_eq!(a2, Some(TuneAction::SetVoltage(1170)));
    }

    #[test]
    fn collapse_after_best_reverts_instead_of_holding() {
        // Regression test for the warmup trap: once a good point exists, a
        // hashrate collapse must revert toward it, not sit in warmup forever.
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        step_to_action(&mut t, &m(55.0, 13.0, 1.0, 525.0, 1150));
        let action = step_to_action(&mut t, &m(55.0, 13.0, 0.1, 575.0, 1150));
        assert_eq!(action, Some(TuneAction::SetFrequency(525.0)));
    }

    #[test]
    fn efficient_trims_voltage_when_stable() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Efficient);
        // Starts one step above the voltage floor so the trim has somewhere
        // to land (the floor itself equals BM1370's nominal-stock voltage).
        let action = step_to_action(&mut t, &m(55.0, 12.0, 1.2, 525.0, 1160));
        assert_eq!(action, Some(TuneAction::SetVoltage(1150)));
    }

    #[test]
    fn efficient_reverts_and_locks_when_undervolt_hurts() {
        // The efficiency walk must not oscillate: an undervolt that worsens
        // efficiency is reverted and its voltage marked as the probe floor.
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Efficient); // temp cap 60, power cap 13
        // 1160 solid -> trim to 1150 (the voltage floor, one step below).
        let a1 = step_to_action(&mut t, &m(55.0, 12.0, 1.2, 525.0, 1160));
        assert_eq!(a1, Some(TuneAction::SetVoltage(1150)));
        // 1150 is worse (same hashrate, but we assert efficiency didn't beat
        // best: lower power at same hashrate WOULD be better, so make power
        // higher to model an undervolt that cost hashrate). Model the
        // undervolt hurting: hashrate drops so efficiency worsens.
        let a2 = step_to_action(&mut t, &m(55.0, 12.0, 1.0, 525.0, 1150));
        assert_eq!(a2, Some(TuneAction::SetVoltage(1160)));
        assert_eq!(t.probe_floor_mv, 1150);
        // Back at best; the floor blocks re-trimming to 1150, so it locks.
        let a3 = step_to_action(&mut t, &m(55.0, 12.0, 1.2, 525.0, 1160));
        assert_eq!(a3, None);
        assert_eq!(t.phase, TunePhase::Locked);
    }

    #[test]
    fn quiet_locks_when_stable_and_no_headroom_sought() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Quiet); // not seek_hash, not efficiency
        let action = step_to_action(&mut t, &m(50.0, 11.0, 1.2, 525.0, 1150));
        assert_eq!(action, None);
        assert_eq!(t.phase, TunePhase::Locked);
    }

    #[test]
    fn balanced_climbs_then_undervolts_for_efficiency() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Balanced); // temp cap 62, power cap 15
        // At 525 MHz, 1170 mV with headroom: climbs clock first.
        let a1 = step_to_action(&mut t, &m(50.0, 11.0, 1.2, 525.0, 1170));
        assert_eq!(a1, Some(TuneAction::SetFrequency(550.0)));
        // At 550 MHz with higher hashrate (1.3 TH/s) but pinned at clock ceiling:
        // having improved at the ceiling, trims voltage for efficiency.
        t.probe_ceiling_mhz = 550.0;
        let a2 = step_to_action(&mut t, &m(50.0, 12.0, 1.3, 550.0, 1170));
        assert_eq!(a2, Some(TuneAction::SetVoltage(1160)));
    }

    // --- target mode ---------------------------------------------------

    #[test]
    fn power_target_steps_toward_setpoint_then_locks() {
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Power(15.0));
        // Below target: step up.
        let a1 = step_to_action(&mut t, &m(50.0, 12.0, 1.2, 525.0, 1150));
        assert_eq!(a1, Some(TuneAction::SetFrequency(550.0)));
        assert_eq!(t.phase, TunePhase::Converging);
        // Within 2% tolerance of 15.0 W at the voltage floor: nothing left
        // to trim, so it locks.
        let a2 = step_to_action(&mut t, &m(50.0, 14.9, 1.3, 550.0, 1150));
        assert_eq!(a2, None);
        assert_eq!(t.phase, TunePhase::Locked);
    }

    #[test]
    fn hashrate_target_undervolts_then_reverts_when_hash_drops() {
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Hashrate(1.2));
        // In band: trim voltage instead of just holding.
        let a = step_to_action(&mut t, &m(50.0, 14.0, 1.2, 525.0, 1200));
        assert_eq!(a, Some(TuneAction::SetVoltage(1190)));
        assert_eq!(t.phase, TunePhase::Seeking);
        // Still in band and fewer watts: keep trimming.
        let a = step_to_action(&mut t, &m(50.0, 13.5, 1.2, 525.0, 1190));
        assert_eq!(a, Some(TuneAction::SetVoltage(1180)));
        // Hashrate fell out of the band: revert to the last good voltage.
        let a = step_to_action(&mut t, &m(50.0, 13.0, 1.1, 525.0, 1180));
        assert_eq!(a, Some(TuneAction::SetVoltage(1190)));
        // Back in band at 1190: 1180 is now the floor, so lock there.
        let a = step_to_action(&mut t, &m(50.0, 13.5, 1.2, 525.0, 1190));
        assert_eq!(a, None);
        assert_eq!(t.phase, TunePhase::Locked);
        assert_eq!(t.best.map(|(s, ..)| s.core_voltage_mv), Some(1190));
    }

    #[test]
    fn hashrate_target_reverts_undervolt_that_worsens_efficiency() {
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Hashrate(1.2));
        let a = step_to_action(&mut t, &m(50.0, 14.0, 1.2, 525.0, 1200));
        assert_eq!(a, Some(TuneAction::SetVoltage(1190)));
        // Hashrate still in band but J/TH worse by more than the margin
        // (e.g. error-driven power rise): revert.
        let a = step_to_action(&mut t, &m(50.0, 14.6, 1.19, 525.0, 1190));
        assert_eq!(a, Some(TuneAction::SetVoltage(1200)));
    }

    #[test]
    fn power_target_trims_voltage_then_climbs_into_freed_watts() {
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Power(15.0));
        // In band at 1200 mV: trim.
        let a = step_to_action(&mut t, &m(50.0, 14.9, 1.3, 550.0, 1200));
        assert_eq!(a, Some(TuneAction::SetVoltage(1190)));
        // Trim freed watts (below band) with better J/TH: climb the clock.
        let a = step_to_action(&mut t, &m(50.0, 14.0, 1.3, 550.0, 1190));
        assert_eq!(a, Some(TuneAction::SetFrequency(575.0)));
        assert_eq!(t.phase, TunePhase::Converging);
    }

    #[test]
    fn power_target_reverts_a_clock_that_loses_hashrate() {
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Power(15.0));
        step_to_action(&mut t, &m(50.0, 14.9, 1.3, 550.0, 1200)); // best @550
        step_to_action(&mut t, &m(50.0, 14.0, 1.3, 550.0, 1190)); // -> 575
        // 575 MHz is in the power band but hashes less: one window could be
        // noise, so re-measure first.
        let a = step_to_action(&mut t, &m(50.0, 14.8, 1.1, 575.0, 1190));
        assert_eq!(a, None);
        // Second bad window: unstable here, go back.
        let a = step_to_action(&mut t, &m(50.0, 14.8, 1.1, 575.0, 1190));
        assert_eq!(a, Some(TuneAction::SetFrequency(550.0)));
        // Below band again at 550, but 575 is excluded: lock and record it
        // instead of calling the target unreachable.
        let a = step_to_action(&mut t, &m(50.0, 14.0, 1.3, 550.0, 1190));
        assert_eq!(a, None);
        assert_eq!(t.phase, TunePhase::Locked);
        assert_eq!(
            t.best.map(|(s, ..)| (s.frequency_mhz, s.core_voltage_mv)),
            Some((550.0, 1190))
        );
    }

    #[test]
    fn one_noisy_window_does_not_cap_a_power_target_climb() {
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Power(15.0));
        step_to_action(&mut t, &m(50.0, 14.9, 1.3, 550.0, 1200)); // best @550
        step_to_action(&mut t, &m(50.0, 14.0, 1.3, 550.0, 1190)); // -> 575
        // One low window, then a normal one: 575 is kept, no ceiling.
        assert_eq!(step_to_action(&mut t, &m(50.0, 14.8, 1.1, 575.0, 1190)), None);
        let a = step_to_action(&mut t, &m(50.0, 14.8, 1.4, 575.0, 1190));
        assert_eq!(a, Some(TuneAction::SetVoltage(1180)));
        assert!(t.probe_ceiling_mhz > MAX_FREQ_MHZ);
    }

    #[test]
    fn measured_droop_is_not_recorded_below_the_chip_floor() {
        let mut t = AutoTuner::default();
        t.set_chip(Some(chip_profile::BM1370));
        t.enable_target(TuneTarget::Hashrate(1.2));
        // Commanded 1150 reads 1145 under droop: lock at 1150, not 1145.
        assert_eq!(step_to_action(&mut t, &m(50.0, 14.0, 1.2, 525.0, 1145)), None);
        assert_eq!(t.phase, TunePhase::Locked);
        assert_eq!(t.best.map(|(s, ..)| s.core_voltage_mv), Some(1150));
    }

    #[test]
    fn high_wattage_power_target_does_not_trip_breach() {
        // 1,300 W rig: cap is the target plus 5%, not a per-chip profile cap.
        let mut t = AutoTuner::default();
        t.set_chip(Some(chip_profile::BM1362));
        t.set_chip_count(126);
        t.enable_target(TuneTarget::Power(1300.0));
        let a = step_to_action(&mut t, &m(60.0, 1200.0, 90.0, 325.0, 340));
        assert_eq!(a, Some(TuneAction::SetFrequency(350.0)));
        assert_eq!(t.phase, TunePhase::Converging);
    }

    #[test]
    fn multi_chip_hashrate_target_power_cap_scales_with_chip_count() {
        // 4-chip board at 65 W chasing 6 TH/s: the outer power guard is
        // 22 W x 4 = 88 W, so no false breach.
        let mut t = AutoTuner::default();
        t.set_chip_count(4);
        t.enable_target(TuneTarget::Hashrate(6.0));
        let a = step_to_action(&mut t, &m(60.0, 65.0, 4.8, 525.0, 1150));
        assert_eq!(a, Some(TuneAction::SetFrequency(550.0)));
        assert_eq!(t.phase, TunePhase::Converging);
    }

    #[test]
    fn hashrate_target_steps_down_when_above_setpoint() {
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Hashrate(1.2));
        // Above target: step down.
        let action = step_to_action(&mut t, &m(50.0, 15.0, 1.4, 550.0, 1150));
        assert_eq!(action, Some(TuneAction::SetFrequency(525.0)));
        assert_eq!(t.phase, TunePhase::Converging);
    }

    #[test]
    fn unreachable_hashrate_target_pins_at_chip_max_and_reports_unreachable() {
        let mut t = AutoTuner::default();
        t.set_chip(Some(chip_profile::BM1362));
        t.enable_target(TuneTarget::Hashrate(999.0)); // far beyond any real chip
        // First step: climbs toward max, pinned at the chip ceiling
        // (400 MHz) but still far short -> Converging (first strike).
        let a1 = step_to_action(&mut t, &m(50.0, 15.0, 1.0, 400.0, 340));
        assert_eq!(a1, None);
        assert_eq!(t.phase, TunePhase::Converging);
        // Second consecutive settled cycle still pinned at the ceiling ->
        // declared unreachable rather than looping forever.
        let a2 = step_to_action(&mut t, &m(50.0, 15.0, 1.0, 400.0, 340));
        assert_eq!(a2, None);
        assert_eq!(t.phase, TunePhase::Unreachable);
    }

    #[test]
    fn target_mode_safety_breach_overrides_convergence() {
        // The breach branch runs before any mode dispatch, so a target
        // setpoint must not prevent the same thermal back-off profiles get.
        let mut t = AutoTuner::default();
        t.enable_target(TuneTarget::Power(30.0)); // caps.power_w = 31.5
        assert_eq!(
            t.evaluate(&m(70.0, 15.0, 1.0, 550.0, 1150)), // over the 62C safety cap
            Some(TuneAction::SetFanFull)
        );
        assert_eq!(t.phase, TunePhase::BackedOff);
    }

    #[test]
    fn target_mode_persists_and_resumes_distinctly_from_profile() {
        let saved_profile = SavedProfile {
            enabled: true,
            profile: TuneProfile::Balanced,
            target: None,
            setpoint: TuneSetpoint {
                frequency_mhz: 525.0,
                core_voltage_mv: 1150,
            },
        };
        assert_eq!(saved_profile.target, None);

        let saved_target = SavedProfile {
            enabled: true,
            profile: TuneProfile::default(),
            target: Some(TuneTarget::Power(15.0)),
            setpoint: TuneSetpoint {
                frequency_mhz: 525.0,
                core_voltage_mv: 1150,
            },
        };
        assert_eq!(saved_target.target, Some(TuneTarget::Power(15.0)));

        // Round-trips through the same JSON the state file uses.
        let json = serde_json::to_string(&saved_target).unwrap();
        let restored: SavedProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.target, Some(TuneTarget::Power(15.0)));

        // Old state files predating `target` deserialize fine (defaults to
        // profile-mode resume, matching pre-target-mode behavior).
        let legacy_json = r#"{"enabled":true,"profile":"balanced","setpoint":{"frequency_mhz":525.0,"core_voltage_mv":1150}}"#;
        let legacy: SavedProfile = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.target, None);
        assert_eq!(legacy.profile, TuneProfile::Balanced);
    }

    #[test]
    fn multi_chip_power_caps_scale_correctly() {
        let mut t = AutoTuner::default();
        t.set_chip_count(4);
        t.enable_profile(TuneProfile::MaxHash); // base cap 22W * 4 = 88W

        // 60 W is under the 88W cap, should not trigger breach on evaluation.
        let action = t.evaluate(&m(55.0, 60.0, 4.0, 525.0, 1150));
        assert_eq!(action, None);
        assert_eq!(t.phase, TunePhase::Warmup);

        // Reset cycles_since_change to 0.
        t.enable_profile(TuneProfile::MaxHash);
        // 90 W is over the 88W cap, should trigger a safety breach and back off.
        let action = safety_step(&mut t, &m(55.0, 90.0, 4.0, 525.0, 1150));
        assert_eq!(t.phase, TunePhase::BackedOff);
        assert_eq!(action, Some(TuneAction::SetFrequency(500.0)));
    }

    #[test]
    fn fan_auto_slowly_ramps_instead_of_forcing_100() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::Balanced); // temp cap 62
        
        // Metrics with fan in Auto mode and min_percent at 33%
        let hot_metrics = Metrics {
            asic_temp_c: 70.0,
            power_w: 14.0,
            hashrate_ths: 1.3,
            frequency_mhz: 550.0,
            core_voltage_mv: 1150,
            fan_min_percent: Some(33),
            fan_auto: Some(true),
        };

        // First breach should slowly increase the fan minimum instead of forcing 100%
        assert_eq!(t.evaluate(&hot_metrics), Some(TuneAction::SetFanMinPercent(38)));
        assert_eq!(t.phase, TunePhase::BackedOff);
        assert!(!t.fan_forced_full);

        // Next evaluation within safety settle cycles returns None
        assert_eq!(t.evaluate(&hot_metrics), None);

        // Advance past safety settle cycles
        for _ in 1..SAFETY_SETTLE_CYCLES {
            t.evaluate(&hot_metrics);
        }

        // Under second breach with new telemetry min_percent at 38%, it should increment again to 43%
        let hot_metrics_updated = Metrics {
            fan_min_percent: Some(38),
            ..hot_metrics
        };
        assert_eq!(t.evaluate(&hot_metrics_updated), Some(TuneAction::SetFanMinPercent(43)));
        assert!(!t.fan_forced_full);
    }

    #[test]
    fn preset_1a_out_of_the_box_air() {
        let c = PowerCoolingConfig::default();
        assert_eq!(c.preset(), "1A");
        assert_eq!(c.default_ceiling_w(), 144.0); // 80% of 180 W
        assert_eq!((c.min_ceiling_w(), c.max_ceiling_w()), (60.0, 180.0));
        assert_eq!(c.effective_ceiling_w(Some(12.0)), 144.0);
        // Without a valid input-voltage reading, effective ceiling fails closed.
        assert_eq!(c.effective_ceiling_w(None), MIN_CEILING_W);
        assert_eq!(c.validate(), Ok(()));
    }

    #[test]
    fn preset_1a_ceiling_follows_the_fuse_at_the_measured_input_voltage() {
        let c = PowerCoolingConfig {
            power_ceiling_w: Some(180.0),
            ..Default::default()
        };
        assert_eq!(c.effective_ceiling_w(Some(12.0)), 180.0);
        assert_eq!(c.effective_ceiling_w(Some(11.0)), 165.0); // 15 A x 11 V
        // Missing or unusable readings fail closed.
        assert_eq!(c.effective_ceiling_w(None), 60.0);
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(c.effective_ceiling_w(Some(bad)), 60.0);
        }
        // Slider range holds even when asked for more.
        let over = PowerCoolingConfig {
            power_ceiling_w: Some(400.0),
            ..Default::default()
        };
        assert_eq!(over.effective_ceiling_w(Some(12.0)), 180.0);
        let under = PowerCoolingConfig {
            power_ceiling_w: Some(10.0),
            ..Default::default()
        };
        assert_eq!(under.effective_ceiling_w(Some(12.0)), 60.0);
    }

    #[test]
    fn preset_1b_upgraded_air() {
        let c = PowerCoolingConfig::upgraded_air();
        assert_eq!(c.preset(), "1B");
        assert_eq!(c.default_ceiling_w(), 192.0); // 80% of 240 W
        assert_eq!((c.min_ceiling_w(), c.max_ceiling_w()), (60.0, 240.0));
        assert_eq!(c.validate(), Ok(()));
    }

    #[test]
    fn preset_2_aio_is_unlocked() {
        let c = PowerCoolingConfig::aio();
        assert_eq!(c.preset(), "2");
        assert_eq!(c.cooling_mode, CoolingMode::Aio);
        assert_eq!(c.default_ceiling_w(), 240.0);
        assert_eq!(c.validate(), Ok(()));
        // 20 A at 12 V is 240 W, and the un-metered pump takes 15 W of it.
        assert_eq!(c.pump_w(), 15.0);
        assert_eq!(c.effective_ceiling_w(Some(12.0)), 225.0);
        // A 25 A fuse leaves room for the full 240 W.
        let bigger = PowerCoolingConfig {
            fuse_rating_a: 25,
            ..c
        };
        assert_eq!(bigger.effective_ceiling_w(Some(12.0)), 240.0);
        // Air cooling has no pump to budget for.
        let air = PowerCoolingConfig::upgraded_air();
        assert_eq!(air.pump_w(), 0.0);
        assert_eq!(air.effective_ceiling_w(Some(12.0)), 192.0);
    }

    #[test]
    fn unconfirmed_upgrades_are_rejected() {
        let stock = PowerCoolingConfig::default();
        let bigger_fuse = PowerCoolingConfig {
            fuse_rating_a: 20,
            ..stock
        };
        let hot = PowerCoolingConfig {
            power_ceiling_w: Some(181.0),
            ..stock
        };
        let aio = PowerCoolingConfig {
            cooling_mode: CoolingMode::Aio,
            ..stock
        };
        for c in [bigger_fuse, hot, aio] {
            assert!(c.validate().is_err(), "{c:?}");
        }
        // Confirmation without a fuse that can carry it is refused too.
        let weak = PowerCoolingConfig {
            fuse_upgrade_confirmed: true,
            ..stock
        };
        assert!(weak.validate().is_err());
        // The stock envelope's edge is fine.
        let edge = PowerCoolingConfig {
            power_ceiling_w: Some(180.0),
            ..stock
        };
        assert_eq!(edge.validate(), Ok(()));
    }

    #[test]
    fn bad_psu_or_ceiling_values_are_rejected_and_fail_closed() {
        let stock = PowerCoolingConfig::default();
        for bad in [
            PowerCoolingConfig {
                psu_rated_w: 30.0,
                ..stock
            },
            PowerCoolingConfig {
                psu_rated_w: f32::NAN,
                ..stock
            },
            PowerCoolingConfig {
                psu_rated_w: f32::INFINITY,
                ..stock
            },
            PowerCoolingConfig {
                power_ceiling_w: Some(f32::NAN),
                ..stock
            },
            PowerCoolingConfig {
                power_ceiling_w: Some(f32::INFINITY),
                ..stock
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
            assert_eq!(bad.effective_ceiling_w(Some(12.0)), MIN_CEILING_W);
            assert_eq!(bad.effective_ceiling_w(None), MIN_CEILING_W);
        }
    }

    #[test]
    fn a_default_tuner_is_capped_by_the_stock_ceiling() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        t.set_chip_count(10); // 10 x 22 W would otherwise allow 220 W
        // A board without a managed envelope keeps its profile caps.
        assert_eq!(t.caps().power_w, 220.0);
        t.set_input(None, None, true);
        assert_eq!(t.caps().power_w, MIN_CEILING_W);
        t.set_input(Some(12.0), None, true);
        assert_eq!(t.caps().power_w, 144.0);
        t.set_psu(PowerCoolingConfig::aio());
        assert_eq!(t.caps().power_w, 220.0);
        t.set_input(Some(10.0), None, true);
        assert_eq!(t.caps().power_w, 185.0); // 20 A x 10 V, less the 15 W pump
    }

    #[test]
    fn input_power_over_the_ceiling_backs_off() {
        let mut t = AutoTuner::default();
        t.enable_profile(TuneProfile::MaxHash);
        t.set_chip_count(4);
        // Core power is under every cap; only the wall-side input is over.
        t.set_input(Some(12.0), Some(150.0), true);
        let metrics = m(50.0, 60.0, 4.0, 600.0, 1150);
        let mut action = None;
        for _ in 0..SAFETY_SETTLE_CYCLES {
            action = t.evaluate(&metrics);
        }
        assert_eq!(action, Some(TuneAction::SetFrequency(575.0)));
        assert_eq!(t.phase, TunePhase::BackedOff);
    }
}
