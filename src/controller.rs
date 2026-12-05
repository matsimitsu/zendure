use std::time::Duration;

use chrono::Weekday;
use serde::{Deserialize, Serialize};

use crate::battery::BatteryState;
use crate::clock::Clock;
use crate::config::{Config, SessionConfig};
use crate::models::{ControlDecision, ControlMode, CycleCounts};
use crate::units::{
    ChargerDraw, Elapsed, FloorChargePower, Gain, GridPower, PowerMargin, RampFactor, Setpoint,
    SlewLimit, Soc, SolarPower, Timestamp, Watts,
};
use crate::world::World;

/// The SOC window the controller keeps the pack within on a given day. `min`
/// is the binding floor, so every energy figure measured against it agrees
/// about where usable energy starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocLimits {
    pub min: Soc,
    pub max: Soc,
    pub balance_day: bool,
}

impl SocLimits {
    /// Whichever floor is higher wins: the device refuses to discharge below
    /// its own `minSoc`, and the controller refuses below `[tuning] min_soc`.
    pub fn binding_floor(device_min: Soc, tuning_min: Soc) -> Soc {
        device_min.max(tuning_min)
    }
}

impl Default for SocLimits {
    fn default() -> Self {
        SocLimits {
            min: Soc::ZERO,
            max: Soc::FULL,
            balance_day: false,
        }
    }
}

/// How much of the target is commanded on the first positive setpoint after a
/// mode change. Easing into a new direction rather than stepping straight to full
/// power is a battery-safety measure, and the convention most BMS
/// implementations follow.
const RAMP_FACTOR: RampFactor = RampFactor::new(75);

/// How long the grid must keep importing before a charging battery gives up.
/// A hob or kettle element duty-cycling every few seconds swings the meter
/// between export and a kilowatt of import; leaving charge on the first
/// import tick turned each swing into two mode transitions, re-armed the
/// ramp so the battery never actually charged, and spent the daily cycle
/// budget within two hours. Export that returns inside the window resets it.
const CHARGE_EXIT_HOLD: Duration = Duration::from_secs(45);

/// The knobs [`car_charging`] reads, so the controller, the dashboard and Home
/// Assistant all hold discharge on the same rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChargerGuard {
    /// 0 disables the guard.
    pub threshold: ChargerDraw,
    /// The inbox's blind window: a reading older than this no longer says
    /// what the car is doing now.
    pub max_age: Duration,
}

impl ChargerGuard {
    pub fn from_session(session: &SessionConfig) -> Self {
        ChargerGuard {
            threshold: session.charger_discharge_block_threshold,
            max_age: Duration::from_secs(session.mqtt_timeout_secs),
        }
    }

    /// Whether a reading taken at `sampled_at` still speaks for `now`.
    pub fn fresh(&self, sampled_at: Timestamp, now: Timestamp) -> bool {
        now - sampled_at <= self.max_age
    }

    /// Where the charger stands at `now`, or `None` before it has reported.
    pub fn standing(&self, world: &World, now: Timestamp) -> Option<ChargerStanding> {
        let (_, _, sampled_at) = world.charger()?;
        Some(ChargerStanding {
            fresh: self.fresh(sampled_at, now),
            hold: car_charging(world, now, *self),
        })
    }
}

/// The charger as the controller's guard sees it at one instant, for the
/// dashboard's offline state and hold callout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChargerStanding {
    pub fresh: bool,
    pub hold: Option<ChargerDraw>,
}

/// What the car is drawing, when that is enough to hold battery discharge.
/// Measured power rather than status, because a charger can report Charging
/// at 0 W, and power is what would drain the battery. `None` (fail open) when
/// the guard is off, no charger has reported, or its reading is stale.
pub fn car_charging(world: &World, now: Timestamp, guard: ChargerGuard) -> Option<ChargerDraw> {
    if guard.threshold == ChargerDraw::ZERO {
        return None;
    }
    let (_, state, sampled_at) = world.charger()?;
    (guard.fresh(sampled_at, now) && state.power >= guard.threshold).then_some(state.power)
}

/// The mode `target` settled on, the car's draw when the reason should name
/// the car rather than the mode, and whether the pack is below its floor.
struct Target {
    mode: ControlMode,
    held_for_car: Option<ChargerDraw>,
    below_floor: bool,
}

/// Mutable history, split from the config fields (which live in the journal's
/// `sessions` row) so a decision can be replayed: hysteresis/cooldown history,
/// idle timers, and daily counters. Dropping a field replays silently wrong
/// rather than failing loudly; the equivalence test in this module catches that.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControllerState {
    pub last_mode: ControlMode,
    pub last_active_mode: Option<ControlMode>,
    pub last_mode_change: Timestamp,
    pub last_decision: Timestamp,
    pub last_idle_start: Option<Timestamp>,
    pub daily_transitions: u32,
    pub daily_cooldown_suppressions: u32,
    pub last_cycle_reset_day: u32,
    /// Set on entering charge or discharge, cleared by the first positive
    /// setpoint, which is the one ramped: the mode-change tick itself can be
    /// capped to zero. Defaulted so rows journalled without it still read.
    #[serde(default)]
    pub ramp_pending: bool,
    /// The velocity-form law's own running estimate of what was last
    /// commanded, in the active mode's direction — set from the *final*
    /// decision (post-ramp, post any cooldown/cycle-limit override) at the
    /// end of every `apply_guards` call, so it is always what was actually
    /// sent, not what a candidate briefly proposed. Zero whenever the last
    /// decision was Idle or Standby. Defaulted so a row journalled under the
    /// old absolute-form law still reads: there is no historical value to
    /// recover, and zero is the same clean-slate a fresh mode entry starts
    /// from anyway.
    #[serde(default)]
    pub commanded_power: Watts,
    /// While charging: when the grid started importing without a break, so
    /// [`CHARGE_EXIT_HOLD`] can tell a sustained import from a load blip.
    /// `None` when not charging or still exporting. Defaulted so older rows
    /// still read.
    #[serde(default)]
    pub charge_import_since: Option<Timestamp>,
}

/// Reactive self-consumption control. Deliberately free of clock reads: every
/// decision takes a [`Clock`] captured at the edge, which is what makes the
/// time-dependent branches (cooldown, standby, midnight reset, balance weekday)
/// testable and a recorded event stream replayable.
pub struct Controller {
    /// Everything that changes as decisions are made. Held as one field rather
    /// than spelled out again here: the list already exists on
    /// [`ControllerState`], and a second copy is a second thing to keep in step.
    state: ControllerState,
    min_mode_duration: Duration,
    min_decision_interval: Duration,
    charge_margin: PowerMargin,
    discharge_margin: PowerMargin,
    /// Below this, a fresh adjustment is dropped rather than committed — the
    /// grid reading's own noise floor, not the margin above, which exists for
    /// a different reason (staying on the safe side of the reading, not
    /// filtering it).
    charge_deadband: PowerMargin,
    discharge_deadband: PowerMargin,
    /// `K`: scales the deadbanded error before it's integrated onto
    /// [`ControllerState::commanded_power`]. Symmetric across charge and
    /// discharge — the law itself is, so there's no asymmetry reason to
    /// split this the way the margins/deadbands are.
    gain: Gain,
    /// Bounds both how far `commanded_power` may move in a single decision
    /// and, doubling as anti-windup, how far it may run ahead of what the
    /// device last reported achieving.
    slew_limit: SlewLimit,
    charge_start_threshold: GridPower,
    discharge_start_threshold: GridPower,
    idle_timeout: Duration,
    min_idle_before_discharge: Duration,
    cycle_warn_threshold: u32,
    min_soc: Soc,
    floor_charge_power: FloorChargePower,
    max_soc: Soc,
    balance_weekday: Option<Weekday>,
    solar_discharge_block_threshold: SolarPower,
    charger_guard: ChargerGuard,
}

impl Controller {
    pub fn from_config(config: &Config, clock: &Clock) -> Self {
        Self::from_session(&config.session(), clock)
    }

    /// Builds from `SessionConfig`'s tuning fields alone (`mqtt_timeout_secs`
    /// belongs to `Engine`), so a fixture with no `Config` can construct an
    /// equivalent controller for replay. `Config::session`'s exhaustive
    /// destructure turns a new field into a compile error here, keeping one knob list.
    pub fn from_session(session: &SessionConfig, clock: &Clock) -> Self {
        let min_mode_duration = Duration::from_secs(session.min_mode_duration_secs);
        let min_decision_interval = Duration::from_secs(session.min_decision_interval_secs);
        Self {
            state: ControllerState {
                last_mode: ControlMode::Idle,
                last_active_mode: None,
                last_mode_change: clock.now - Elapsed::of(min_mode_duration),
                last_decision: clock.now - Elapsed::of(min_decision_interval),
                last_idle_start: Some(clock.now),
                daily_transitions: 0,
                daily_cooldown_suppressions: 0,
                last_cycle_reset_day: clock.day_ordinal,
                ramp_pending: false,
                commanded_power: Watts::ZERO,
                charge_import_since: None,
            },
            min_mode_duration,
            min_decision_interval,
            charge_margin: session.charge_margin,
            discharge_margin: session.discharge_margin,
            charge_deadband: session.charge_deadband,
            discharge_deadband: session.discharge_deadband,
            gain: session.gain,
            slew_limit: session.slew_limit,
            charge_start_threshold: session.charge_start_threshold,
            discharge_start_threshold: session.discharge_start_threshold,
            idle_timeout: Duration::from_secs(session.idle_timeout_secs),
            min_idle_before_discharge: Duration::from_secs(session.min_idle_before_discharge_secs),
            cycle_warn_threshold: session.cycle_warn_threshold,
            min_soc: session.min_soc,
            floor_charge_power: session.floor_charge_power,
            max_soc: session.max_soc,
            balance_weekday: session.balance_weekday,
            solar_discharge_block_threshold: session.solar_discharge_block_threshold,
            charger_guard: ChargerGuard::from_session(session),
        }
    }

    pub fn cycle_counts(&self) -> CycleCounts {
        CycleCounts {
            daily_transitions: self.state.daily_transitions,
            daily_cooldown_suppressions: self.state.daily_cooldown_suppressions,
        }
    }

    /// Snapshot the mutable history. Recorded with every decision, so "the state
    /// at time T" is the last decision row at or before T.
    pub fn state(&self) -> ControllerState {
        self.state.clone()
    }

    /// Put a snapshot back. The config half is whatever this controller was
    /// built with — `restore` deliberately cannot change it, so a replay against
    /// different tuning is a different `Controller`, constructed as such, rather
    /// than a half-overwritten one.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn restore(&mut self, state: ControllerState) {
        self.state = state;
    }
    /// A controller with permissive defaults (no cooldown-relevant history,
    /// generous margins) for tests outside this module, e.g. `engine.rs`'s.
    /// This module's own tests build fixtures with more control via
    /// `default_controller`/`controller_in_mode` below.
    #[cfg(test)]
    pub(crate) fn test_default(now_ms: i64, day_ordinal: u32) -> Self {
        let now = Timestamp::from_millis(now_ms);
        let clock = Clock {
            day_ordinal,
            ..Clock::test_at(now_ms)
        };
        // Via `from_session` so knobs match the fixture list; only the history
        // differs, deliberately: a minute of slack on both cooldowns (past
        // `min_mode_duration` and `min_decision_interval`), and no idle start,
        // so a test's first event is never suppressed by timing it didn't ask about.
        let mut controller = Self::from_session(&SessionConfig::test_default(), &clock);
        controller.state.last_mode_change = now - Elapsed::of(Duration::from_secs(60));
        controller.state.last_decision = now - Elapsed::of(Duration::from_secs(60));
        controller.state.last_idle_start = None;
        controller
    }

    /// Returns `None` if the minimum decision interval hasn't elapsed, or if there
    /// is no battery to control.
    pub fn decide(&mut self, world: &World, clock: &Clock) -> Option<ControlDecision> {
        if clock.now - self.state.last_decision < self.min_decision_interval {
            return None;
        }

        // Unreachable in production — main.rs seeds the world from the startup
        // poll, which fails startup if it fails — but the device map makes it
        // representable, and "no decision this tick" is already a state every
        // caller handles.
        let battery = world.battery()?;

        Some(self.decide_at(world, battery, clock))
    }

    /// `battery` is resolved by the caller: this objective is written for
    /// exactly one battery. When a second one lands, that resolution moves to
    /// the allocator, not here.
    pub(crate) fn decide_at(
        &mut self,
        world: &World,
        battery: &BatteryState,
        clock: &Clock,
    ) -> ControlDecision {
        self.state.last_decision = clock.now;

        let grid_power = world.grid.total;

        // 0. SOC calibration — reported SOC is unreliable, stay idle
        if battery.soc_calibrating {
            tracing::info!("SOC calibration in progress, idling");
            self.force_idle(clock);
            return ControlDecision {
                mode: ControlMode::Idle,
                power_watts: Setpoint::ZERO,
                reason: "SOC calibration in progress, idling".to_string(),
                grid_power,
            };
        }

        // 0b. Device-reported fault — stay idle. Idle only writes inputLimit=0 /
        // outputLimit=0, never chargeMaxLimit/inverseMaxPower, so a fault that
        // zeroed those setpoints is left at 0 rather than overwritten by a
        // forced charge.
        if battery.fault {
            tracing::warn!("Device reports a fault, idling");
            self.force_idle(clock);
            return ControlDecision {
                mode: ControlMode::Idle,
                power_watts: Setpoint::ZERO,
                reason: "Device reports a fault, idling".to_string(),
                grid_power,
            };
        }

        self.track_charge_import(world, clock);
        let target = self.target(world, battery, clock);

        let power = self.target_power(&target, grid_power, battery);

        // 3. Apply guards (cooldown, ramp, standby timeout)
        self.apply_guards(target, power, grid_power, clock)
    }

    /// Starts, keeps or clears the import timer [`CHARGE_EXIT_HOLD`] reads.
    fn track_charge_import(&mut self, world: &World, clock: &Clock) {
        let importing = self.state.last_mode == ControlMode::Charge
            && world.underlying_grid() >= GridPower::ZERO;
        self.state.charge_import_since = if importing {
            self.state.charge_import_since.or(Some(clock.now))
        } else {
            None
        };
    }

    /// Drop to idle without going through the guards — used by the overrides
    /// (calibration, fault) that bypass normal mode selection entirely.
    fn force_idle(&mut self, clock: &Clock) {
        if self.state.last_mode != ControlMode::Idle {
            self.state.last_mode = ControlMode::Idle;
            self.state.last_mode_change = clock.now;
            self.state.last_idle_start = Some(clock.now);
            self.state.ramp_pending = false;
        }
    }

    /// The rules' mode with the car guard over it. The car is named whenever
    /// discharge was wanted, even if another guard also held it, so the reason
    /// agrees with the hold Home Assistant and the dashboard report.
    fn target(&self, world: &World, battery: &BatteryState, clock: &Clock) -> Target {
        let mode = self.target_mode(world, battery, clock);
        let held_for_car = (mode != ControlMode::Charge && self.discharge_wanted(world, battery))
            .then(|| self.discharge_hold(world, clock.now))
            .flatten();
        Target {
            mode: if held_for_car.is_some() {
                ControlMode::Idle
            } else {
                mode
            },
            held_for_car,
            below_floor: self.below_floor(battery),
        }
    }

    /// Below `min_soc` with floor charging on: the pack charges from the grid
    /// whatever the meter says, until it is back at `min_soc`.
    fn below_floor(&self, battery: &BatteryState) -> bool {
        !self.floor_charge_power.is_off() && battery.soc < self.min_soc
    }

    /// The car guard alone: whether a charger reading holds discharge at `now`.
    pub fn discharge_hold(&self, world: &World, now: Timestamp) -> Option<ChargerDraw> {
        car_charging(world, now, self.charger_guard)
    }

    pub fn charger_standing(&self, world: &World, now: Timestamp) -> Option<ChargerStanding> {
        self.charger_guard.standing(world, now)
    }

    /// Determines the desired mode from grid state, battery SOC, and time,
    /// before the car guard. Hysteresis: starting charge/discharge needs the
    /// full threshold, but once active only crossing back past 0W stops it,
    /// since the meter reading includes the battery's own effect and would
    /// otherwise oscillate near the start threshold.
    fn target_mode(&self, world: &World, battery: &BatteryState, clock: &Clock) -> ControlMode {
        // Adjust for battery's own grid effect: the meter reading includes
        // the battery's consumption (charging) or production (discharging).
        let underlying_grid = world.underlying_grid();

        // Hysteresis: once charging, keep going until the grid has imported for
        // a whole [`CHARGE_EXIT_HOLD`] (the setpoint law already backs the power
        // off meanwhile). Only require the full start threshold to *begin*.
        let charging = self.state.last_mode == ControlMode::Charge;
        let import_outlasted = self
            .state
            .charge_import_since
            .is_some_and(|since| clock.now - since >= CHARGE_EXIT_HOLD);
        let charge_wanted = if charging {
            !import_outlasted
        } else {
            underlying_grid < self.charge_start_threshold
        };

        // Battery below max SOC and accepts charge, and the grid says so → charge
        let max_soc = self.effective_max_soc(clock.weekday);
        if battery.soc < max_soc
            && !battery.soc_limit_reached
            && (charge_wanted || self.below_floor(battery))
        {
            return ControlMode::Charge;
        }

        // Require minimum idle duration before discharge, but only when the
        // last active mode was Charge. This prevents charge→idle→discharge
        // oscillation during variable solar, while allowing discharge to
        // resume quickly after a brief idle (e.g. demand dip).
        let needs_idle_guard = self.state.last_active_mode == Some(ControlMode::Charge);
        let idle_long_enough = if self.state.last_mode == ControlMode::Discharge {
            true
        } else if needs_idle_guard {
            self.state
                .last_idle_start
                .is_some_and(|t| clock.now - t >= self.min_idle_before_discharge)
        } else {
            true
        };

        // Solar production guard, for loads the controller can't see (a
        // granny charger): while the inverter exports at or above the
        // threshold, those loads pull from grid+solar instead of the battery.
        let solar_below_block = self.solar_below_block(world.solar);

        if idle_long_enough && solar_below_block && self.discharge_wanted(world, battery) {
            ControlMode::Discharge
        } else {
            ControlMode::Idle
        }
    }

    /// Importing from grid with charge above min SOC: what discharge needs
    /// before any guard has its say. Hysteresis: once discharging, keep going
    /// as long as we're still importing (> 0W).
    fn discharge_wanted(&self, world: &World, battery: &BatteryState) -> bool {
        let discharge_threshold = if self.state.last_mode == ControlMode::Discharge {
            GridPower::ZERO
        } else {
            self.discharge_start_threshold
        };
        battery.soc > self.min_soc && world.underlying_grid() > discharge_threshold
    }

    pub fn soc_limits(&self, weekday: Weekday, device_min: Soc) -> SocLimits {
        SocLimits {
            min: SocLimits::binding_floor(device_min, self.min_soc),
            max: self.effective_max_soc(weekday),
            balance_day: self.balance_weekday == Some(weekday),
        }
    }

    /// Max SOC for `weekday`, raised to 100% on `balance_weekday` so the pack
    /// gets a periodic full charge for cell balancing even if `max_soc` is
    /// normally kept lower for longevity.
    fn effective_max_soc(&self, weekday: Weekday) -> Soc {
        if self.balance_weekday == Some(weekday) {
            Soc::FULL
        } else {
            self.max_soc
        }
    }

    /// True when the solar discharge-block guard doesn't apply: either it's
    /// disabled (0 is the sentinel) or production is below the threshold.
    /// For loads the controller can't see (a granny charger); a charger it
    /// reads is [`car_charging`]'s.
    fn solar_below_block(&self, solar_power: SolarPower) -> bool {
        self.solar_discharge_block_threshold == SolarPower::ZERO
            || solar_power < self.solar_discharge_block_threshold
    }

    /// Calculates the target power for a given mode: velocity form. Each
    /// tick integrates the gained, deadbanded error onto the controller's
    /// *own* last commanded value (`ControllerState::commanded_power`), not
    /// the device's polled report — anchoring on a report that is a tick
    /// stale is exactly what made the old absolute-form law hunt (recorded
    /// in `a_lagged_battery_report_still_converges`). The report still
    /// matters, but only inside `step`, as an anti-windup rail.
    ///
    /// Below the floor, charge never falls under `floor_charge_power`; solar
    /// export can still push it higher through the law.
    fn target_power(
        &self,
        target: &Target,
        grid_power: GridPower,
        battery: &BatteryState,
    ) -> Setpoint {
        match target.mode {
            ControlMode::Charge => {
                let raw = grid_power.exporting() - self.charge_margin.watts();
                let error = Self::deadbanded(raw, self.charge_deadband);
                let observed = battery.current_power.charging();
                let stepped = self.step(error, observed);
                let wanted = if target.below_floor {
                    stepped.max(self.floor_charge_power.watts())
                } else {
                    stepped
                };
                Setpoint::clamped(wanted, battery.max_charge_power)
            }
            ControlMode::Discharge => {
                let raw = grid_power.importing() - self.discharge_margin.watts();
                let error = Self::deadbanded(raw, self.discharge_deadband);
                let observed = battery.current_power.discharging();
                let target = self.step(error, observed);
                Setpoint::clamped(target, battery.max_discharge_power)
            }
            ControlMode::Idle | ControlMode::Standby => Setpoint::ZERO,
        }
    }

    /// Below `width`, the grid reading's own tick-to-tick noise moves the
    /// adjustment more than the house does — passing it through anyway is
    /// what turned a steady load into a setpoint that reverses direction on
    /// every other tick (measured live: ~10-30 W of meter jitter against a 5 W
    /// margin). Dropping it to zero holds the last commanded power steady
    /// instead of chasing noise.
    fn deadbanded(raw: Watts, width: PowerMargin) -> Watts {
        if raw.get().abs() < width.watts().get() {
            Watts::ZERO
        } else {
            raw
        }
    }

    /// One velocity-form update: gain the error, integrate it onto the last
    /// commanded value, slew-limit the movement, then anti-wind-up against
    /// `observed` — the device's own report of what it actually achieved.
    /// That second clamp is the whole point of keeping `observed` around at
    /// all: a battery too empty (or full, or faulted) to follow keeps
    /// reporting a figure the accumulator can never out-run by more than one
    /// slew step, rather than climbing unboundedly toward a setpoint it will
    /// never reach.
    fn step(&self, error: Watts, observed: Watts) -> Watts {
        let scaled = self.gain.apply(error);
        let advanced = Self::clamp_step(
            self.state.commanded_power + scaled,
            self.state.commanded_power,
            self.slew_limit,
        );
        Self::clamp_step(advanced, observed, self.slew_limit)
    }

    fn clamp_step(candidate: Watts, anchor: Watts, limit: SlewLimit) -> Watts {
        // Via `Watts`'s own saturating `Add`/`Sub`: a limit near `u32::MAX`
        // (an effectively unbounded `SlewLimit`, as old-journal decoding
        // uses) added to any positive anchor would overflow plain `i32`
        // arithmetic before `clamp` ever sees it.
        let lower = anchor - limit.watts();
        let upper = anchor + limit.watts();
        Watts(candidate.get().clamp(lower.get(), upper.get()))
    }

    /// Applies cooldown, ramp, and standby timeout, then records what was
    /// actually decided as `commanded_power` — the baseline the next
    /// decision's `step` integrates onto. Recorded here rather than inside
    /// `target_power` because only this function knows the *final* answer:
    /// a candidate that cooldown or the cycle limit overrides to Idle was
    /// never really commanded, and `commanded_power` must not remember it as
    /// if it were.
    fn apply_guards(
        &mut self,
        target: Target,
        power: Setpoint,
        grid_power: GridPower,
        clock: &Clock,
    ) -> ControlDecision {
        let decision = self.apply_guards_inner(target, power, grid_power, clock);
        self.state.commanded_power = match decision.mode {
            ControlMode::Charge | ControlMode::Discharge => Watts(decision.power_watts.get()),
            ControlMode::Idle | ControlMode::Standby => Watts::ZERO,
        };
        decision
    }

    fn apply_guards_inner(
        &mut self,
        Target {
            mode,
            held_for_car,
            below_floor,
        }: Target,
        power: Setpoint,
        grid_power: GridPower,
        clock: &Clock,
    ) -> ControlDecision {
        // Reset daily counters at midnight
        if clock.day_ordinal != self.state.last_cycle_reset_day {
            self.state.daily_transitions = 0;
            self.state.daily_cooldown_suppressions = 0;
            self.state.last_cycle_reset_day = clock.day_ordinal;
        }

        // Cycle limit: force standby when daily transitions exceed threshold
        if self.cycle_warn_threshold > 0
            && self.state.daily_transitions >= self.cycle_warn_threshold
        {
            if self.state.last_mode != ControlMode::Standby {
                tracing::warn!(
                    "Daily cycle limit reached ({} transitions) — entering standby until midnight",
                    self.state.daily_transitions,
                );
                self.state.last_mode = ControlMode::Standby;
                self.state.last_mode_change = clock.now;
                self.state.last_idle_start = None;
                self.state.ramp_pending = false;
            }
            return ControlDecision {
                mode: ControlMode::Standby,
                power_watts: Setpoint::ZERO,
                reason: format!(
                    "Cycle limit: {} transitions today (max {}), standby until midnight",
                    self.state.daily_transitions, self.cycle_warn_threshold,
                ),
                grid_power,
            };
        }

        // Cooldown: suppress charge↔discharge toggles that happen too fast
        let in_mode = clock.now - self.state.last_mode_change;
        if is_opposing_switch(self.state.last_mode, mode) && in_mode < self.min_mode_duration {
            self.state.daily_cooldown_suppressions += 1;
            if self.state.last_mode != ControlMode::Idle {
                self.state.last_idle_start = Some(clock.now);
            }
            return ControlDecision {
                mode: ControlMode::Idle,
                power_watts: Setpoint::ZERO,
                reason: format!(
                    "Cooldown: suppressed {} (was {} for {:.0}s, min {}s)",
                    mode,
                    self.state.last_mode,
                    in_mode.as_secs_f64(),
                    self.min_mode_duration.as_secs(),
                ),
                grid_power,
            };
        }

        if mode != self.state.last_mode {
            self.state.daily_transitions += 1;
            let active = matches!(mode, ControlMode::Charge | ControlMode::Discharge);
            if active {
                self.state.last_active_mode = Some(mode);
            }
            self.state.ramp_pending = active;
            self.state.last_mode = mode;
            self.state.last_mode_change = clock.now;
            self.state.last_idle_start = if mode == ControlMode::Idle {
                Some(clock.now)
            } else {
                None
            };
        }

        let ramped = self.state.ramp_pending && power.is_positive();
        let final_power = if ramped {
            self.state.ramp_pending = false;
            power.ramped(RAMP_FACTOR)
        } else {
            power
        };

        // Idle timeout → standby
        let standby = mode == ControlMode::Idle
            && self
                .state
                .last_idle_start
                .is_some_and(|idle_start| clock.now - idle_start >= self.idle_timeout);

        // A car session outlasts the idle timeout, and the car is still the
        // reason the battery sits out.
        let reason = match held_for_car {
            Some(draw) => held_reason(draw, grid_power),
            None if below_floor && mode == ControlMode::Charge => format!(
                "Below min SOC {}%: charging at {final_power}W (grid: {grid_power:.0}W)",
                self.min_soc,
            ),
            None if standby => format!(
                "Idle for {}+ minutes, entering standby",
                self.idle_timeout.as_secs() / 60,
            ),
            None => build_reason(mode, final_power, grid_power, clock.hour, ramped),
        };
        ControlDecision {
            mode: if standby { ControlMode::Standby } else { mode },
            power_watts: final_power,
            reason,
            grid_power,
        }
    }
}

fn held_reason(draw: ChargerDraw, grid_power: GridPower) -> String {
    format!("car charging at {draw}W, discharge held (grid: {grid_power:.0}W)")
}

fn build_reason(
    mode: ControlMode,
    power: Setpoint,
    grid_power: GridPower,
    hour: u32,
    ramped: bool,
) -> String {
    let ramp = if ramped {
        format!(" (ramped {RAMP_FACTOR})")
    } else {
        String::new()
    };
    match mode {
        ControlMode::Charge => {
            format!(
                "Solar excess: exporting {:.0}W, charging at {power}W{ramp}",
                grid_power.exporting(),
            )
        }
        ControlMode::Discharge => {
            format!(
                "Grid demand: importing {grid_power:.0}W, discharging at {power}W (hour {hour}){ramp}",
            )
        }
        ControlMode::Idle => {
            format!("No action needed (grid: {grid_power:.0}W, hour: {hour})")
        }
        ControlMode::Standby => "Standby".to_string(),
    }
}

/// Returns true if switching from `prev` to `next` is a charge↔discharge
/// toggle that should be rate-limited.
fn is_opposing_switch(prev: ControlMode, next: ControlMode) -> bool {
    matches!(
        (prev, next),
        (ControlMode::Charge, ControlMode::Discharge)
            | (ControlMode::Discharge, ControlMode::Charge)
    )
}

#[cfg(test)]
#[path = "controller_tests.rs"]
mod tests;
