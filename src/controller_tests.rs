use super::*;
use crate::units::{BatteryPower, ChargerDraw, FloorChargePower, PowerCap, Timestamp, Watts};
use crate::world::{DeviceId, Measurement, MeterReading};

/// A snapshot whose every field differs from a freshly built controller's,
/// so that dropping any one of them from `state`/`restore` is visible.
/// The values are arbitrary and deliberately all distinct.
fn distinctive_state() -> ControllerState {
    ControllerState {
        last_mode: ControlMode::Discharge,
        last_active_mode: Some(ControlMode::Charge),
        last_mode_change: Timestamp::from_millis(11),
        last_decision: Timestamp::from_millis(22),
        last_idle_start: Some(Timestamp::from_millis(33)),
        daily_transitions: 44,
        daily_cooldown_suppressions: 55,
        last_cycle_reset_day: 66,
        ramp_pending: true,
        commanded_power: Watts(77),
        charge_import_since: Some(Timestamp::from_millis(88)),
    }
}

/// `state` and `restore` have to be exact inverses, field for field.
#[test]
fn state_and_restore_are_exact_inverses() {
    let mut controller = Controller::test_default(NOW_MS, DAY);
    assert_ne!(
        controller.state(),
        distinctive_state(),
        "fixture must differ from a fresh controller or this proves nothing"
    );

    controller.restore(distinctive_state());
    assert_eq!(controller.state(), distinctive_state());
}

/// The snapshot is JSON in the journal, so the trip through serde has to
/// close too — including `last_mode`, whose `Deserialize` exists only for
/// this, and the `Option` fields, where a `None`/absent mix-up would read
/// back as a controller that had never idled.
#[test]
fn controller_state_round_trips_through_json() {
    let state = distinctive_state();
    let json = serde_json::to_string(&state).unwrap();
    assert_eq!(state, serde_json::from_str(&json).unwrap());

    let fresh = Controller::test_default(NOW_MS, DAY).state();
    let json = serde_json::to_string(&fresh).unwrap();
    assert_eq!(fresh, serde_json::from_str(&json).unwrap());
}

/// A row journalled before `ramp_pending` existed still has to restore.
#[test]
fn controller_state_without_ramp_pending_still_reads() {
    let mut json = serde_json::to_value(distinctive_state()).unwrap();
    json.as_object_mut().unwrap().remove("ramp_pending");

    let state: ControllerState = serde_json::from_value(json).unwrap();

    assert!(!state.ramp_pending);
}

/// A one-battery world, the shape every test in this module decides against.
/// `MeterReading::total_only` zeroes the phases, which is exact rather than
/// approximate: nothing in the objective reads a phase.
fn world(grid_power: GridPower, solar_power: SolarPower, battery: &BatteryState) -> World {
    let mut world = World::new();
    world.observe_meter(None, MeterReading::total_only(grid_power), solar_power);
    world.observe_device(
        DeviceId::new("test-battery"),
        Timestamp::from_millis(0),
        Measurement::Battery(battery.clone()),
    );
    world
}

/// `decide_at` with the battery resolved from the world, for the tests that
/// want a decision without the min-interval guard. An absent battery is a
/// broken fixture, not a runtime state, so it panics here — the production
/// path returns `None` instead (see `decide`).
fn decide_at(ctrl: &mut Controller, world: &World, clock: &Clock) -> ControlDecision {
    let battery = world.battery().expect("test world has no battery").clone();
    ctrl.decide_at(world, &battery, clock)
}

fn battery(soc: u32) -> BatteryState {
    BatteryState {
        soc: Soc::new(soc),
        max_discharge_power: PowerCap::new(800),
        max_charge_power: PowerCap::new(2400),
        current_power: BatteryPower::ZERO,
        soc_calibrating: false,
        soc_limit_reached: false,
        fault: false,
    }
}

fn battery_discharging(soc: u32, power: i32) -> BatteryState {
    BatteryState {
        soc: Soc::new(soc),
        max_discharge_power: PowerCap::new(800),
        max_charge_power: PowerCap::new(2400),
        current_power: BatteryPower(power),
        soc_calibrating: false,
        soc_limit_reached: false,
        fault: false,
    }
}

fn battery_charging(soc: u32, power: i32) -> BatteryState {
    BatteryState {
        soc: Soc::new(soc),
        max_discharge_power: PowerCap::new(800),
        max_charge_power: PowerCap::new(2400),
        current_power: BatteryPower(-power),
        soc_calibrating: false,
        soc_limit_reached: false,
        fault: false,
    }
}

/// Fixed reference "now" for every test. Stored instants are `NOW_MS -
/// elapsed`, and decisions are made with `clock(hour)` — so nothing here
/// depends on the real clock or on how long the test takes to run.
const NOW_MS: i64 = 1_000_000_000;
const MINUTE_MS: i64 = 60_000;

/// Fixed day-of-year, matching each fixture's `last_cycle_reset_day`, so the
/// midnight reset only fires in the test that asks for it.
const DAY: u32 = 100;

/// Fixed weekday. `default_controller` leaves `balance_weekday: None`, so
/// this only matters to the balance-day tests.
const WEEKDAY: Weekday = Weekday::Wed;

fn clock(hour: u32) -> Clock {
    Clock {
        now: Timestamp::from_millis(NOW_MS),
        hour,
        day_ordinal: DAY,
        weekday: WEEKDAY,
    }
}

/// A clock on a different calendar day, for the midnight-rollover tests.
fn clock_on_day(hour: u32, day_ordinal: u32) -> Clock {
    Clock {
        day_ordinal,
        ..clock(hour)
    }
}

fn default_controller() -> Controller {
    Controller::test_default(NOW_MS, DAY)
}

/// Controller with no cooldown and no idle-before-discharge requirement
/// (for tests that only care about mode/power logic).
fn controller_no_cooldown() -> Controller {
    let base = default_controller();
    Controller {
        min_mode_duration: Duration::ZERO,
        min_idle_before_discharge: Duration::ZERO,
        state: ControllerState {
            last_idle_start: Some(Timestamp::from_millis(NOW_MS - MINUTE_MS)),
            ..base.state
        },
        ..base
    }
}

/// Controller that has been in `mode` for the given duration. Takes a
/// `Duration` so the call sites read the same as they always have.
/// Marks the grid as having imported for longer than the charge exit hold,
/// the state a sustained import (not a load blip) leaves behind.
fn sustained_import(ctrl: &mut Controller) {
    ctrl.state.charge_import_since =
        Some(Timestamp::from_millis(NOW_MS) - Elapsed::of(CHARGE_EXIT_HOLD * 2));
}

fn controller_in_mode(mode: ControlMode, elapsed: Duration) -> Controller {
    let mode_change = Timestamp::from_millis(NOW_MS) - Elapsed::of(elapsed);
    let base = default_controller();
    Controller {
        state: ControllerState {
            last_mode: mode,
            last_active_mode: match mode {
                ControlMode::Charge | ControlMode::Discharge => Some(mode),
                _ => None,
            },
            last_mode_change: mode_change,
            last_idle_start: match mode {
                ControlMode::Idle | ControlMode::Standby => Some(mode_change),
                _ => None,
            },
            ..base.state
        },
        ..base
    }
}

// --- Mode selection tests ---

#[test]
fn soc_at_max_never_charges() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &battery(100)),
        &clock(20),
    );
    assert_ne!(decision.mode, ControlMode::Charge);
}

#[test]
fn soc_below_max_can_charge() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &battery(99)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn soc_at_max_can_still_discharge() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(100)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn soc_at_min_never_discharges() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(10)),
        &clock(20),
    );
    assert_ne!(decision.mode, ControlMode::Discharge);
}

#[test]
fn soc_above_min_can_discharge() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(11)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn charging_transitions_to_idle_when_soc_reaches_max() {
    let mut ctrl = controller_no_cooldown();
    // Start charging at 99%
    let d1 = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &battery(99)),
        &clock(12),
    );
    assert_eq!(d1.mode, ControlMode::Charge);

    // SOC reaches 100% → should stop charging and go idle
    let d2 = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &battery(100)),
        &clock(12),
    );
    assert_eq!(d2.mode, ControlMode::Idle);
}

#[test]
fn discharging_transitions_to_idle_when_soc_reaches_min() {
    let mut ctrl = controller_no_cooldown();
    // Start discharging at 11%
    let d1 = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(11)),
        &clock(20),
    );
    assert_eq!(d1.mode, ControlMode::Discharge);

    // SOC drops to 10% → should stop discharging and go idle
    let d2 = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(10)),
        &clock(20),
    );
    assert_eq!(d2.mode, ControlMode::Idle);
}

#[test]
fn soc_at_min_can_still_charge() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &battery(10)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn idle_within_deadband() {
    let mut ctrl = controller_no_cooldown();
    // 0W is below discharge_start_threshold and above charge_start_threshold
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(0.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn no_discharge_after_charge_before_idle_duration_met() {
    let mut ctrl = controller_no_cooldown();
    // Last active mode was Charge, recently went idle — guard applies
    ctrl.state.last_active_mode = Some(ControlMode::Charge);
    ctrl.state.last_idle_start = Some(Timestamp::from_millis(NOW_MS - 60_000));
    ctrl.min_idle_before_discharge = Duration::from_secs(300);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(80)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn discharge_allowed_after_charge_when_idle_duration_met() {
    let mut ctrl = controller_no_cooldown();
    // Last active mode was Charge, but idle long enough
    ctrl.state.last_active_mode = Some(ControlMode::Charge);
    ctrl.state.last_idle_start = Some(Timestamp::from_millis(NOW_MS - 600_000));
    ctrl.min_idle_before_discharge = Duration::from_secs(300);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(80)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn discharge_resumes_quickly_after_idle() {
    // Last active mode was Discharge, briefly went idle — no guard needed
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(5));
    ctrl.state.last_active_mode = Some(ControlMode::Discharge);
    ctrl.min_idle_before_discharge = Duration::from_secs(300);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(80)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn discharge_allowed_when_already_discharging() {
    // Already discharging — should keep going regardless of idle duration
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    ctrl.min_idle_before_discharge = Duration::from_secs(300);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(80)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn deadband_no_charge_at_minus_80() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-80.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn deadband_no_discharge_at_zero() {
    let mut ctrl = controller_no_cooldown();
    // 0W is below discharge_start_threshold → idle
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(0.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

// --- Power calculation tests ---

#[test]
fn charges_on_solar_excess() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    // Grid at -300W, margin=50W → (300-50) = 250W
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-300.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
    assert_eq!(decision.power_watts, Setpoint::new(250));
}

#[test]
fn charge_power_capped_by_battery_limit() {
    let state = BatteryState {
        soc: Soc::new(50),
        max_discharge_power: PowerCap::new(800),
        max_charge_power: PowerCap::new(1000),
        current_power: BatteryPower::ZERO,
        soc_calibrating: false,
        soc_limit_reached: false,
        fault: false,
    };
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-1500.0), SolarPower::new(0.0), &state),
        &clock(12),
    );
    assert_eq!(decision.power_watts, Setpoint::new(1000));
}

#[test]
fn discharge_capped_by_battery_limit() {
    let state = BatteryState {
        soc: Soc::new(80),
        max_discharge_power: PowerCap::new(500),
        max_charge_power: PowerCap::new(2400),
        current_power: BatteryPower::ZERO,
        soc_calibrating: false,
        soc_limit_reached: false,
        fault: false,
    };
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(1000.0), SolarPower::new(0.0), &state),
        &clock(20),
    );
    assert_eq!(decision.power_watts, Setpoint::new(500));
}

#[test]
fn charge_margin_reduces_power() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    ctrl.charge_margin = PowerMargin::new(100);
    // Grid at -400W, margin=100W → (400-100) = 300W
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-400.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.power_watts, Setpoint::new(300));
}

#[test]
fn discharge_margin_reduces_power() {
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    ctrl.discharge_margin = PowerMargin::new(20);
    // Grid at +300W, margin=20W → (300-20) = 280W
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(300.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.power_watts, Setpoint::new(280));
}

// --- Battery feedback tests ---

#[test]
fn discharge_accounts_for_current_output() {
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    // Already commanding 200W, device reports the same (no windup rail bite),
    // grid still importing 100W. Need: 200 + (100 - 5) = 295W.
    ctrl.state.commanded_power = Watts(200);
    let bat = battery_discharging(50, 200);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(100.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(decision.power_watts, Setpoint::new(295));
}

#[test]
fn charge_accounts_for_current_input() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    // Already commanding 200W, device reports the same, grid still exporting
    // 150W. Need: 200 + (150 - 50) = 300W.
    ctrl.state.commanded_power = Watts(200);
    let bat = battery_charging(50, 200);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-150.0), SolarPower::new(0.0), &bat),
        &clock(12),
    );
    assert_eq!(decision.power_watts, Setpoint::new(300));
}

#[test]
fn discharge_reduces_power_when_overproducing() {
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    // Commanding 400W but grid exporting 50W (overshot).
    // underlying_grid = -50 + 400 = 350W → real demand still high, stay
    // discharging.
    // Power: 400 + (-50 - 5) = 345W (reduces toward balance).
    ctrl.state.commanded_power = Watts(400);
    let bat = battery_discharging(50, 400);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-50.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
    assert_eq!(decision.power_watts, Setpoint::new(345));
}

// --- Ramp tests ---

#[test]
fn first_decision_after_mode_change_uses_75_percent() {
    let mut ctrl = controller_no_cooldown();
    // Idle → Charge: 0.75 ramp on mode change
    // target_power: (400-50) = 350W, ramped: 350*0.75 = 262W
    let d1 = decide_at(
        &mut ctrl,
        &world(GridPower(-400.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(d1.mode, ControlMode::Charge);
    assert_eq!(d1.power_watts, Setpoint::new(262));
    // The whole suffix, not just "ramped": the percentage is interpolated from
    // RAMP_FACTOR, and this is the string the journal and the decision log keep.
    assert!(
        d1.reason.ends_with(" (ramped 75%)"),
        "reason was {:?}",
        d1.reason
    );
}

#[test]
fn second_decision_in_same_mode_uses_full_power() {
    let mut ctrl = controller_no_cooldown();
    let d1 = decide_at(
        &mut ctrl,
        &world(GridPower(-400.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    // Closes the loop: a 400W export capacity, 262W of which the first
    // decision is now absorbing, leaves 138W still on the meter — the
    // velocity-form law's own commanded_power (262, carried over) plus
    // this remaining error lands on the same full 350W the old law reached
    // in one shot. A fixed -400W on both ticks would instead double-count
    // the already-commanded 262W, since nothing in that reading ever
    // reflects the battery having started to close the gap.
    let charging_now = d1.power_watts.get();
    let d2 = decide_at(
        &mut ctrl,
        &world(
            GridPower(-400.0 + f64::from(charging_now)),
            SolarPower::new(0.0),
            &battery_charging(50, charging_now),
        ),
        &clock(12),
    );
    assert_eq!(d2.power_watts, Setpoint::new(350)); // (400-50)*1.0
    assert!(!d2.reason.contains("ramped"));
}

#[test]
fn ramp_on_discharge_mode_change() {
    let mut ctrl = controller_no_cooldown();
    // Idle → Discharge: ramped
    // target_power: (400-5) = 395W, ramped: 395*0.75 = 296W
    let d1 = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(d1.mode, ControlMode::Discharge);
    assert_eq!(d1.power_watts, Setpoint::new(296));

    // Closes the loop, same reasoning as
    // `second_decision_in_same_mode_uses_full_power`: 400W of import, 296W of
    // which the ramped first decision now supplies, leaves 104W still
    // importing.
    let discharging_now = d1.power_watts.get();
    let d2 = decide_at(
        &mut ctrl,
        &world(
            GridPower(400.0 - f64::from(discharging_now)),
            SolarPower::new(0.0),
            &battery_discharging(50, discharging_now),
        ),
        &clock(20),
    );
    assert_eq!(d2.power_watts, Setpoint::new(395));
}

/// A mode change can land on a tick whose caps read zero, so its setpoint is
/// zero and there is nothing to ramp. The ramp belongs to the first setpoint
/// that actually moves power, not to that tick.
#[test]
fn ramp_waits_for_the_first_positive_setpoint_after_a_mode_change() {
    let mut ctrl = controller_no_cooldown();
    let capped = BatteryState {
        max_discharge_power: PowerCap::new(0),
        ..battery(50)
    };

    let d1 = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &capped),
        &clock(20),
    );
    assert_eq!(d1.mode, ControlMode::Discharge);
    assert_eq!(d1.power_watts, Setpoint::ZERO);

    let d2 = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(d2.power_watts, Setpoint::new(296), "{}", d2.reason);
    assert!(d2.reason.ends_with(" (ramped 75%)"), "{}", d2.reason);

    // Closes the loop for the same reason `ramp_on_discharge_mode_change`
    // does: 296W of the 400W import is now covered by d2.
    let discharging_now = d2.power_watts.get();
    let d3 = decide_at(
        &mut ctrl,
        &world(
            GridPower(400.0 - f64::from(discharging_now)),
            SolarPower::new(0.0),
            &battery_discharging(50, discharging_now),
        ),
        &clock(20),
    );
    assert_eq!(d3.power_watts, Setpoint::new(395));
}

// --- Decision interval tests ---

#[test]
fn min_decision_interval_throttles() {
    let mut ctrl = default_controller();
    ctrl.min_decision_interval = Duration::from_secs(5);
    ctrl.state.last_decision = Timestamp::from_millis(NOW_MS);

    assert!(
        ctrl.decide(
            &world(GridPower(-300.0), SolarPower::new(0.0), &battery(50)),
            &clock(12)
        )
        .is_none()
    );
}

#[test]
fn decision_allowed_after_interval() {
    let mut ctrl = default_controller();
    ctrl.min_decision_interval = Duration::from_secs(5);
    ctrl.state.last_decision = Timestamp::from_millis(NOW_MS - 6_000);

    assert!(
        ctrl.decide(
            &world(GridPower(-300.0), SolarPower::new(0.0), &battery(50)),
            &clock(12)
        )
        .is_some()
    );
}

// --- Cooldown tests ---

#[test]
fn charge_to_discharge_blocked_by_idle_duration() {
    // In Charge mode → target_mode returns Idle (no idle time for discharge)
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(5));
    sustained_import(&mut ctrl);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(300.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn toggle_discharge_to_charge_suppressed() {
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(5));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
    assert!(decision.reason.contains("Cooldown"));
}

#[test]
fn discharge_allowed_after_sufficient_idle() {
    // Was in Charge, then idle for 10 minutes (> 5 min default)
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(600));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(300.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn idle_to_charge_always_allowed() {
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(1));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-300.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn idle_to_discharge_allowed_after_idle_duration() {
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(600));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(300.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn charge_to_idle_always_allowed() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(1));
    sustained_import(&mut ctrl);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(20.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn rapid_oscillation_stays_idle() {
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(0));
    ctrl.min_idle_before_discharge = Duration::from_secs(300);
    let bat = battery(50);

    let d1 = decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(d1.mode, ControlMode::Charge);

    // After charging, idle duration not met → stays idle (not discharge)
    sustained_import(&mut ctrl);
    let d2 = decide_at(
        &mut ctrl,
        &world(GridPower(200.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(d2.mode, ControlMode::Idle, "should go idle, not discharge");

    let d3 = decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(d3.mode, ControlMode::Charge);

    sustained_import(&mut ctrl);
    let d4 = decide_at(
        &mut ctrl,
        &world(GridPower(200.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(
        d4.mode,
        ControlMode::Idle,
        "still idle, not enough idle time"
    );
}

// --- Standby tests ---

#[test]
fn idle_timeout_triggers_standby() {
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(16 * 60));
    ctrl.idle_timeout = Duration::from_secs(15 * 60);
    // Grid at 0W — no discharge demand, so idle persists until standby triggers
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(0.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Standby);
    assert!(decision.reason.contains("standby"));
}

#[test]
fn no_standby_before_timeout() {
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(4 * 60));
    // Grid at 0W — no discharge demand
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(0.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn standby_exits_on_demand() {
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(20 * 60));
    ctrl.idle_timeout = Duration::from_secs(15 * 60);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(300.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

// --- Cycle counting tests ---

#[test]
fn transition_increments_daily_cycles() {
    let mut ctrl = controller_no_cooldown();
    assert_eq!(ctrl.state.daily_transitions, 0);

    // Idle → Charge
    decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(ctrl.state.daily_transitions, 1);

    // Charge → Idle (after a sustained import)
    sustained_import(&mut ctrl);
    decide_at(
        &mut ctrl,
        &world(GridPower(20.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(ctrl.state.daily_transitions, 2);
}

#[test]
fn same_mode_does_not_increment() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    decide_at(
        &mut ctrl,
        &world(GridPower(-300.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(ctrl.state.daily_transitions, 0);
}

#[test]
fn cooldown_suppression_increments_counter() {
    // Discharge→Charge toggle within cooldown
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(5));
    assert_eq!(ctrl.state.daily_cooldown_suppressions, 0);

    decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(ctrl.state.daily_cooldown_suppressions, 1);
    // Suppression doesn't count as a transition
    assert_eq!(ctrl.state.daily_transitions, 0);
}

#[test]
fn cycle_counts_returns_current_state() {
    let mut ctrl = controller_no_cooldown();
    decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );

    let counts = ctrl.cycle_counts();
    assert_eq!(counts.daily_transitions, 1);
    assert_eq!(counts.daily_cooldown_suppressions, 0);
}

#[test]
fn cycle_limit_forces_standby() {
    let mut ctrl = controller_no_cooldown();
    ctrl.cycle_warn_threshold = 3;

    // 3 transitions: Idle→Charge, Charge→Idle, Idle→Charge
    decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    sustained_import(&mut ctrl);
    decide_at(
        &mut ctrl,
        &world(GridPower(20.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(ctrl.state.daily_transitions, 3);

    // Next decision should be forced to Standby
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Standby);
    assert!(decision.reason.contains("Cycle limit"));
}

#[test]
fn cycle_limit_standby_persists() {
    let mut ctrl = controller_no_cooldown();
    ctrl.cycle_warn_threshold = 1;

    // 1 transition hits the limit
    decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(ctrl.state.daily_transitions, 1);

    // All subsequent decisions stay in standby
    let d1 = decide_at(
        &mut ctrl,
        &world(GridPower(300.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(d1.mode, ControlMode::Standby);

    let d2 = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(d2.mode, ControlMode::Standby);
}

// --- SOC calibration tests ---

#[test]
fn calibrating_forces_idle() {
    let mut ctrl = controller_no_cooldown();
    let mut bat = battery(50);
    bat.soc_calibrating = true;
    // Would normally charge, but calibration overrides
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &bat),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
    assert_eq!(decision.power_watts, Setpoint::ZERO);
    assert!(decision.reason.contains("calibration"));
}

#[test]
fn calibrating_prevents_discharge() {
    let mut ctrl = controller_no_cooldown();
    let mut bat = battery(80);
    bat.soc_calibrating = true;
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
    assert!(decision.reason.contains("calibration"));
}

#[test]
fn fault_forces_idle_and_does_not_charge() {
    let mut ctrl = controller_no_cooldown();
    let mut bat = battery(34);
    bat.fault = true;
    // Would normally charge on this much solar export, but a fault overrides.
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-1653.0), SolarPower::new(1722.0), &bat),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
    assert_eq!(decision.power_watts, Setpoint::ZERO);
    assert!(decision.reason.contains("fault"));
}

#[test]
fn fault_prevents_discharge() {
    let mut ctrl = controller_no_cooldown();
    let mut bat = battery(80);
    bat.fault = true;
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
    assert!(decision.reason.contains("fault"));
}

#[test]
fn normal_soc_status_allows_decisions() {
    let mut ctrl = controller_no_cooldown();
    let bat = battery(50); // soc_calibrating: false
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &bat),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn cycle_limit_zero_disables() {
    let mut ctrl = controller_no_cooldown();
    ctrl.cycle_warn_threshold = 0;

    // Many transitions should still work
    decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    decide_at(
        &mut ctrl,
        &world(GridPower(20.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

// --- Charge hysteresis tests ---

#[test]
fn charge_hysteresis_keeps_charging_within_deadband() {
    // underlying_grid = -50W, which is between charge_start_threshold (-100W) and
    // 0W.
    // From idle: -50 > -100 → would NOT start charging.
    // But already charging: threshold drops to 0W, -50 < 0 → keeps charging.
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-50.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn charge_hysteresis_does_not_start_within_deadband() {
    // Same grid power (-50W) but starting from idle.
    // underlying_grid = -50 > charge_start_threshold (-100) → stays idle.
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-50.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn charge_hysteresis_stops_when_importing() {
    // Already charging, but underlying_grid >= 0 → even hysteresis can't save it.
    // Battery charging at 200W, grid reads +10W → underlying = 10 + (-200) = -190W.
    // Wait, let's use a simpler case: battery idle, grid +10W → underlying = +10 >=
    // 0.
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    sustained_import(&mut ctrl);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(10.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn charge_hysteresis_boundary_at_zero() {
    // Already charging, underlying_grid = 0.0 exactly → 0.0 < 0.0 is false → stops.
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    sustained_import(&mut ctrl);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(0.0), SolarPower::new(0.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

/// The stove incident (Nov 12-13): a hob element duty-cycling every ~6 s swung
/// the meter between -180 W and +1100 W and flipped idle↔charge each tick,
/// spending the 200-transition daily budget in under two hours.
#[test]
fn a_load_cycling_every_few_seconds_does_not_flap_charge() {
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(60));
    ctrl.min_decision_interval = Duration::ZERO;
    let bat = battery(50);
    let at = |ctrl: &mut Controller, secs: i64, grid: f64| {
        let clock = Clock {
            now: Timestamp::from_millis(NOW_MS + secs * 1000),
            ..clock(12)
        };
        decide_at(
            ctrl,
            &world(GridPower(grid), SolarPower::new(300.0), &bat),
            &clock,
        )
    };

    assert_eq!(at(&mut ctrl, 0, -180.0).mode, ControlMode::Charge);
    for tick in 1..=20 {
        let grid = if tick % 2 == 0 { -180.0 } else { 1100.0 };
        let decision = at(&mut ctrl, tick * 3, grid);
        assert_eq!(decision.mode, ControlMode::Charge, "tick {tick}");
    }
    assert_eq!(ctrl.state.daily_transitions, 1, "only the entry counts");
}

#[test]
fn sustained_import_still_ends_charge() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    ctrl.min_decision_interval = Duration::ZERO;
    let bat = battery(50);
    let mut mode_at = |secs: i64| {
        let clock = Clock {
            now: Timestamp::from_millis(NOW_MS + secs * 1000),
            ..clock(12)
        };
        decide_at(
            &mut ctrl,
            &world(GridPower(300.0), SolarPower::new(0.0), &bat),
            &clock,
        )
        .mode
    };

    assert_eq!(mode_at(0), ControlMode::Charge);
    assert_eq!(mode_at(30), ControlMode::Charge);
    assert_eq!(mode_at(46), ControlMode::Idle);
}

// --- Discharge hysteresis tests ---

#[test]
fn discharge_hysteresis_keeps_discharging_near_zero() {
    // Already discharging. Set a higher start threshold to make the deadband
    // visible.
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    ctrl.discharge_start_threshold = GridPower(100.0);
    // underlying_grid = 50W: below start threshold (100W) but above hysteresis
    // (0W).
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(50.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn discharge_hysteresis_does_not_start_below_threshold() {
    // Same grid power but from idle — should NOT start discharging.
    let mut ctrl = controller_no_cooldown();
    ctrl.discharge_start_threshold = GridPower(100.0);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(50.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn discharge_hysteresis_stops_when_exporting() {
    // Already discharging, but underlying_grid = -10 <= 0 → not > 0 → stops
    // discharging.
    // -10 is also > charge_start_threshold (-100) → not enough export to charge →
    // idle.
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-10.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn discharge_hysteresis_boundary_at_zero() {
    // Already discharging, underlying_grid = 0.0 exactly → 0.0 > 0.0 is false →
    // stops.
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    ctrl.discharge_start_threshold = GridPower(100.0);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(0.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

/// Folds a run of house demands through `ctrl`, the battery reporting exactly
/// the setpoint it was last given, and returns the mode of every decision.
fn modes_under_demand(ctrl: &mut Controller, demands: &[f64]) -> Vec<ControlMode> {
    let mut discharging = 0;
    demands
        .iter()
        .map(|&demand| {
            let bat = battery_discharging(50, discharging);
            let grid = GridPower(demand - f64::from(discharging));
            let decision = decide_at(ctrl, &world(grid, SolarPower::new(0.0), &bat), &clock(20));
            discharging = match decision.mode {
                ControlMode::Discharge => decision.power_watts.get(),
                _ => 0,
            };
            decision.mode
        })
        .collect()
}

fn transitions(modes: &[ControlMode]) -> usize {
    modes.windows(2).filter(|w| w[0] != w[1]).count()
}

/// Meter noise either side of zero is not demand: nothing should start.
#[test]
fn demand_hovering_at_zero_starts_no_discharge() {
    let mut ctrl = controller_no_cooldown();
    let demands: Vec<f64> = (0..20)
        .map(|i| if i % 2 == 0 { 20.0 } else { -20.0 })
        .collect();

    let modes = modes_under_demand(&mut ctrl, &demands);

    assert!(modes.iter().all(|m| *m == ControlMode::Idle), "{modes:?}");
}

/// Demand hovering around the start threshold starts one discharge, which the
/// band then holds rather than handing back to idle every other tick.
#[test]
fn demand_hovering_at_the_start_threshold_discharges_once() {
    let mut ctrl = controller_no_cooldown();
    let threshold = ctrl.discharge_start_threshold.0;
    let demands: Vec<f64> = (0..20)
        .map(|i| threshold + if i % 2 == 0 { 10.0 } else { -10.0 })
        .collect();

    let modes = modes_under_demand(&mut ctrl, &demands);

    assert_eq!(modes[0], ControlMode::Discharge, "{modes:?}");
    assert_eq!(transitions(&modes), 0, "{modes:?}");
}

// --- power-law deadband: `target_power`'s own dead-zone, distinct from the
// mode-selection band above --------------------------------------------------

/// Grid noise smaller than `discharge_deadband` (25 W in test tuning) is
/// dropped rather than committed as a new setpoint: the loop holds the power
/// it was already commanding instead of chasing every few-watt wiggle.
#[test]
fn discharge_holds_steady_within_the_deadband() {
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(600));
    ctrl.state.commanded_power = Watts(200);
    let bat = battery_discharging(50, 200);

    // discharge_margin = 5, discharge_deadband = 25: dropped while
    // |import - 5| < 25, i.e. import in (-20, 30).
    for import in [0.0, 15.0, 5.0, 29.0, 1.0] {
        let decision = decide_at(
            &mut ctrl,
            &world(GridPower(import), SolarPower::new(0.0), &bat),
            &clock(20),
        );
        assert_eq!(
            decision.power_watts.get(),
            200,
            "import={import} should stay within the deadband: {decision:?}"
        );
    }
}

/// Once the error clears the deadband, the setpoint moves — this isn't a
/// dead battery, just a quiet one.
#[test]
fn discharge_moves_once_the_deadband_clears() {
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(600));
    ctrl.state.commanded_power = Watts(200);
    let bat = battery_discharging(50, 200);

    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(40.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );

    // raw = 40 - 5 = 35, |35| >= 25: 200 + 35 = 235.
    assert_eq!(decision.power_watts.get(), 235, "{decision:?}");
}

/// The same dead-zone applies charging, on the export side.
#[test]
fn charge_holds_steady_within_the_deadband() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(600));
    ctrl.state.commanded_power = Watts(300);
    let bat = battery_charging(50, 300);

    // charge_margin = 50, charge_deadband = 25: dropped while
    // |export - 50| < 25, i.e. export in (25, 75).
    for export in [50.0, 30.0, 74.0, 26.0] {
        let decision = decide_at(
            &mut ctrl,
            &world(GridPower(-export), SolarPower::new(0.0), &bat),
            &clock(12),
        );
        assert_eq!(
            decision.power_watts.get(),
            300,
            "export={export} should stay within the deadband: {decision:?}"
        );
    }
}

#[test]
fn charge_moves_once_the_deadband_clears() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(600));
    ctrl.state.commanded_power = Watts(300);
    let bat = battery_charging(50, 300);

    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-100.0), SolarPower::new(0.0), &bat),
        &clock(12),
    );

    // raw = 100 - 50 = 50, |50| >= 25: 300 + 50 = 350.
    assert_eq!(decision.power_watts.get(), 350, "{decision:?}");
}

/// Anti-windup: a battery stuck well below what's commanded (SOC-limited,
/// faulted, or just slow) must not let `commanded_power` sail off toward
/// whatever a persistent, large error would otherwise integrate it to. It
/// gets pulled back to within one slew step of what the device actually
/// reports achieving, tick after tick, no matter how long the mismatch lasts.
#[test]
fn discharge_anti_windup_tracks_a_stuck_battery_not_the_demand() {
    let mut ctrl = Controller {
        slew_limit: SlewLimit::new(50),
        ..controller_in_mode(ControlMode::Discharge, Duration::from_secs(600))
    };
    ctrl.state.commanded_power = Watts(500);
    // The device reports 100W achieved and never moves — as if SOC-limited —
    // while the house asks for far more (1000W import) every tick.
    let bat = battery_discharging(50, 100);

    for tick in 0..5 {
        let decision = decide_at(
            &mut ctrl,
            &world(GridPower(1000.0), SolarPower::new(0.0), &bat),
            &clock(20),
        );
        assert!(
            decision.power_watts.get() <= 150,
            "tick {tick}: {decision:?} ran past observed (100W) + the 50W slew limit"
        );
    }
}

// --- SOC limit tests ---

#[test]
fn soc_limit_reached_prevents_charging() {
    // Battery reports socLimit: 1 at 99% — should not charge
    let mut ctrl = controller_no_cooldown();
    let mut bat = battery(99);
    bat.soc_limit_reached = true;
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &bat),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn soc_limit_reached_stops_active_charging() {
    // Already charging, but battery now reports socLimit: 1
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    let mut bat = battery(99);
    bat.soc_limit_reached = true;
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &bat),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn soc_limit_not_reached_allows_charging() {
    // Battery reports socLimit: 0 at 99% — charging allowed
    let mut ctrl = controller_no_cooldown();
    let bat = battery(99); // soc_limit_reached: false
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &bat),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn soc_limit_does_not_block_discharge() {
    // socLimit should only affect charging, not discharging
    let mut ctrl = controller_no_cooldown();
    let mut bat = battery(99);
    bat.soc_limit_reached = true;
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

// --- Hysteresis with battery feedback tests ---

#[test]
fn charge_hysteresis_with_battery_draw_prevents_oscillation() {
    // Battery charging 300W, grid reads -20W → underlying = -20 + (-300) = -320W.
    // From idle: -20 > -100 (start threshold) → would stay idle. While
    // charging: -320 < 0 (hysteresis threshold) → keeps charging.
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    let bat = battery_charging(50, 300);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-20.0), SolarPower::new(0.0), &bat),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn discharge_hysteresis_with_battery_output_prevents_oscillation() {
    // Battery discharging 400W. Grid reads -30W (slight export = overshot).
    // underlying_grid = -30 + 400 = 370W → still > 0 → keep discharging.
    // From idle: underlying = -30 → not > 0 threshold → idle. Hysteresis prevents
    // flip.
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    let bat = battery_discharging(50, 400);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-30.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

// --- Integration scenario tests ---

#[test]
fn charging_continues_when_own_draw_reduces_export() {
    // Solar 250W, house 100W. Battery already charging at 75W.
    // Grid reads -75W (= -150 + 75 from battery draw).
    // Without the battery, export would be -150W → still above charge threshold.
    // Bug: controller sees -75W > -100W threshold → incorrectly goes Idle.
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    let bat = battery_charging(50, 75);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-75.0), SolarPower::new(0.0), &bat),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn discharging_continues_when_own_output_reduces_import() {
    // House 300W, battery already discharging 250W.
    // Grid reads 50W (= 300 - 250 from battery output).
    // Without battery, import would be 300W → still above discharge threshold.
    // Same bug pattern: raw grid_power near threshold causes toggling.
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    let bat = battery_discharging(50, 250);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(50.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

/// Shelly Pro 3EM gives direct signed grid power. House
/// consuming 150W, battery idle long enough: should ramp from idle to
/// ~150W discharge, converging net grid power to near zero.
#[test]
fn discharge_converges_to_house_consumption() {
    let mut ctrl = controller_no_cooldown();

    let house_total = 150.0_f64;
    let hour = 12;

    // Step 1: Battery idle, house importing 150W from grid.
    let d1 = decide_at(
        &mut ctrl,
        &world(GridPower(150.0), SolarPower::new(0.0), &battery(80)),
        &clock(hour),
    );
    assert_eq!(d1.mode, ControlMode::Discharge, "step 1: should discharge");
    // Idle → Discharge mode change → 75% ramp: (150 - 5) × 0.75 = 108W
    assert_eq!(
        d1.power_watts,
        Setpoint::new(108),
        "step 1: ramped first decision"
    );
    let battery_discharge = d1.power_watts;

    // Step 2: Battery discharging 108W, grid still importing 42W.
    let net = house_total - f64::from(battery_discharge.get()); // 42W
    let bat = battery_discharging(80, battery_discharge.get());
    let d2 = decide_at(
        &mut ctrl,
        &world(GridPower(net), SolarPower::new(0.0), &bat),
        &clock(hour),
    );
    assert_eq!(d2.mode, ControlMode::Discharge, "step 2: still discharging");
    // Same mode, no ramp: 108 + (42 - 5) = 145W
    assert_eq!(d2.power_watts, Setpoint::new(145), "step 2: converging");
    let battery_discharge = d2.power_watts;

    // Step 3: Battery at 145W. Net = 150-145 = 5W (nearly balanced).
    let net = house_total - f64::from(battery_discharge.get()); // 5W
    let bat = battery_discharging(80, battery_discharge.get());
    let d3 = decide_at(
        &mut ctrl,
        &world(GridPower(net), SolarPower::new(0.0), &bat),
        &clock(hour),
    );
    assert_eq!(d3.mode, ControlMode::Discharge, "step 3: still discharging");
    // Same mode: 145 + (5 - 5) = 145W — stable!
    assert_eq!(d3.power_watts, Setpoint::new(145), "step 3: steady state");

    // Final check: battery is discharging within the discharge margin of house
    // demand.
    let final_net = house_total - f64::from(d3.power_watts.get());
    assert!(
        final_net.abs() < 10.0,
        "final net should be near zero, got {final_net:.0}W"
    );
}

/// The failure this catches: a battery report one decision older than the
/// meter destabilising a loop that converges when the two are the same age.
#[test]
fn a_lagged_battery_report_still_converges() {
    let mut ctrl = controller_no_cooldown();
    let house = 150.0_f64;

    // What the meter already reflects, and what the last poll reported — one
    // decision older. Both start at zero: the battery is idle.
    let mut actual = 0_i32;
    let mut reported = 0_i32;

    let mut setpoints = Vec::new();
    for _ in 0..12 {
        let net = house - f64::from(actual);
        let bat = battery_discharging(80, reported);
        let decision = decide_at(
            &mut ctrl,
            &world(GridPower(net), SolarPower::new(0.0), &bat),
            &clock(12),
        );
        reported = actual;
        actual = decision.power_watts.get();
        setpoints.push(actual);
    }

    let reversals = setpoints
        .windows(3)
        .filter(|w| (w[2] - w[1]).signum() * (w[1] - w[0]).signum() < 0)
        .count();
    let final_net = house - f64::from(*setpoints.last().expect("12 decisions"));

    assert!(
        final_net.abs() < 20.0,
        "the loop settled {final_net:.0}W off a steady house: {setpoints:?}"
    );
    assert!(
        reversals <= 2,
        "{reversals} direction reversals against a load that never moved: {setpoints:?}"
    );
}

// --- Solar discharge block tests ---

#[test]
fn solar_above_block_skips_discharge() {
    // Solar inverter exporting 2000W (car charging on another phase) →
    // don't drain the battery, let grid+solar cover the load.
    let mut ctrl = controller_no_cooldown();
    ctrl.solar_discharge_block_threshold = SolarPower::new(1000.0);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(2000.0), &battery(80)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn solar_below_block_still_discharges() {
    // Solar below the threshold → discharge as usual to cover the load.
    let mut ctrl = controller_no_cooldown();
    ctrl.solar_discharge_block_threshold = SolarPower::new(1000.0);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(500.0), &battery(80)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn solar_block_at_threshold_boundary() {
    // Exactly at the threshold → blocked (>= is the trigger).
    let mut ctrl = controller_no_cooldown();
    ctrl.solar_discharge_block_threshold = SolarPower::new(1000.0);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(1000.0), &battery(80)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn solar_block_disabled_discharges_at_high_solar() {
    // Threshold of 0 disables the guard → discharge regardless of solar.
    let mut ctrl = controller_no_cooldown();
    ctrl.solar_discharge_block_threshold = SolarPower::new(0.0);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(400.0), SolarPower::new(3000.0), &battery(80)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn solar_above_block_stops_active_discharge() {
    // Already discharging when solar climbs above the threshold → stop
    // draining and go idle.
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    ctrl.solar_discharge_block_threshold = SolarPower::new(1000.0);
    let bat = battery_discharging(80, 400);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(100.0), SolarPower::new(1500.0), &bat),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn solar_block_does_not_affect_charging() {
    // The guard only gates discharge; charging on solar excess is unaffected.
    let mut ctrl = controller_no_cooldown();
    ctrl.solar_discharge_block_threshold = SolarPower::new(1000.0);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(2000.0), &battery(50)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

// --- Car charging discharge hold tests ---

/// `world` with a charger drawing `draw`, sampled `age` before [`NOW_MS`].
fn with_car(mut world: World, draw: u32, age: Duration) -> World {
    let state = crate::charger::ChargerState {
        power: ChargerDraw::new(draw),
        ..crate::charger::ChargerState::test_sample()
    };
    world.observe_device(
        DeviceId::new("charger"),
        Timestamp::from_millis(NOW_MS) - Elapsed::of(age),
        Measurement::Charger(state),
    );
    world
}

/// The house importing, so everything but the car says discharge.
fn evening_with_car(draw: u32, age: Duration) -> World {
    with_car(
        world(GridPower(7_600.0), SolarPower::ZERO, &battery(80)),
        draw,
        age,
    )
}

const FRESH: Duration = Duration::from_secs(3);

#[test]
fn a_fresh_car_reading_above_threshold_holds_discharge() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(&mut ctrl, &evening_with_car(7_200, FRESH), &clock(20));
    assert_eq!(decision.mode, ControlMode::Idle);
    assert_eq!(decision.power_watts, Setpoint::ZERO);
}

#[test]
fn a_car_drawing_below_threshold_still_discharges() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(&mut ctrl, &evening_with_car(499, FRESH), &clock(20));
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn a_car_drawing_exactly_the_threshold_holds_discharge() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(&mut ctrl, &evening_with_car(500, FRESH), &clock(20));
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn a_stale_car_reading_fails_open() {
    let mut ctrl = controller_no_cooldown();
    let stale = ctrl.charger_guard.max_age + Duration::from_secs(1);
    let decision = decide_at(&mut ctrl, &evening_with_car(7_200, stale), &clock(20));
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn a_reading_at_the_edge_of_the_blind_window_still_holds() {
    let mut ctrl = controller_no_cooldown();
    let edge = ctrl.charger_guard.max_age;
    let decision = decide_at(&mut ctrl, &evening_with_car(7_200, edge), &clock(20));
    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn no_charger_discharges_as_before() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(7_600.0), SolarPower::ZERO, &battery(80)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn a_zero_charger_threshold_disables_the_hold() {
    let mut ctrl = controller_no_cooldown();
    ctrl.charger_guard.threshold = ChargerDraw::ZERO;
    let decision = decide_at(&mut ctrl, &evening_with_car(7_200, FRESH), &clock(20));
    assert_eq!(decision.mode, ControlMode::Discharge);
}

#[test]
fn a_charging_car_still_lets_the_battery_charge_from_export() {
    let mut ctrl = controller_no_cooldown();
    let exporting = with_car(
        world(GridPower(-1_500.0), SolarPower::new(9_000.0), &battery(50)),
        7_200,
        FRESH,
    );
    let decision = decide_at(&mut ctrl, &exporting, &clock(13));
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn a_car_starting_to_charge_drops_an_ongoing_discharge_to_idle() {
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(60));
    let world = with_car(
        world(
            GridPower(7_000.0),
            SolarPower::ZERO,
            &battery_discharging(80, 600),
        ),
        7_200,
        FRESH,
    );
    let decision = decide_at(&mut ctrl, &world, &clock(20));
    assert_eq!(decision.mode, ControlMode::Idle);
    assert_eq!(decision.power_watts, Setpoint::ZERO);
}

#[test]
fn a_held_discharge_names_the_car() {
    let mut ctrl = controller_no_cooldown();
    let decision = decide_at(&mut ctrl, &evening_with_car(7_200, FRESH), &clock(20));
    assert!(
        decision
            .reason
            .contains("car charging at 7200W, discharge held"),
        "{}",
        decision.reason
    );
}

/// A hold that outlasts the idle timeout still names the car once the
/// battery goes to standby.
#[test]
fn a_hold_past_the_idle_timeout_still_names_the_car() {
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(600));
    let decision = decide_at(&mut ctrl, &evening_with_car(7_200, FRESH), &clock(20));
    assert_eq!(decision.mode, ControlMode::Standby);
    assert!(
        decision
            .reason
            .contains("car charging at 7200W, discharge held"),
        "{}",
        decision.reason
    );
}

/// The reason blames the car only when the car is what held discharge.
#[test]
fn an_idle_with_nothing_to_discharge_does_not_blame_the_car() {
    let mut ctrl = controller_no_cooldown();
    let world = with_car(
        world(GridPower(7_600.0), SolarPower::ZERO, &battery(10)),
        7_200,
        FRESH,
    );
    let decision = decide_at(&mut ctrl, &world, &clock(20));
    assert_eq!(decision.mode, ControlMode::Idle);
    assert!(!decision.reason.contains("car"), "{}", decision.reason);
}

/// When the car and another guard both keep discharge off, the reason names
/// the car: Home Assistant and the dashboard report the hold at that moment,
/// and the reason must not say "No action needed" beside them.
#[test]
fn the_car_is_named_over_the_guards_it_coincides_with() {
    let post_charge = {
        let mut ctrl = controller_no_cooldown();
        ctrl.state.last_active_mode = Some(ControlMode::Charge);
        ctrl.state.last_idle_start = Some(Timestamp::from_millis(NOW_MS - 60_000));
        ctrl.min_idle_before_discharge = Duration::from_secs(300);
        (ctrl, SolarPower::ZERO)
    };
    let solar_block = {
        let mut ctrl = controller_no_cooldown();
        ctrl.solar_discharge_block_threshold = SolarPower::new(1_000.0);
        (ctrl, SolarPower::new(2_000.0))
    };

    for (name, (mut ctrl, solar)) in [
        ("post-charge idle", post_charge),
        ("solar block", solar_block),
    ] {
        let world = with_car(world(GridPower(7_600.0), solar, &battery(80)), 7_200, FRESH);
        let decision = decide_at(&mut ctrl, &world, &clock(20));
        assert_eq!(decision.mode, ControlMode::Idle, "{name}");
        assert!(
            decision
                .reason
                .contains("car charging at 7200W, discharge held"),
            "{name}: {}",
            decision.reason
        );
    }
}

/// With the house exporting nothing would discharge, so a charging car is
/// not what keeps the battery idle.
#[test]
fn a_car_with_no_demand_to_hold_is_not_blamed() {
    let mut ctrl = controller_no_cooldown();
    let world = with_car(
        world(GridPower(0.0), SolarPower::ZERO, &battery(100)),
        7_200,
        FRESH,
    );
    let decision = decide_at(&mut ctrl, &world, &clock(20));
    assert_eq!(decision.mode, ControlMode::Idle);
    assert!(!decision.reason.contains("car"), "{}", decision.reason);
}

/// Either guard alone holds discharge; it runs only when both let it.
#[test]
fn the_solar_and_car_guards_combine_with_and() {
    let cases = [
        (SolarPower::ZERO, 0, ControlMode::Discharge),
        (SolarPower::new(2_000.0), 0, ControlMode::Idle),
        (SolarPower::ZERO, 7_200, ControlMode::Idle),
        (SolarPower::new(2_000.0), 7_200, ControlMode::Idle),
    ];
    for (solar, draw, expected) in cases {
        let mut ctrl = controller_no_cooldown();
        ctrl.solar_discharge_block_threshold = SolarPower::new(1_000.0);
        let world = with_car(world(GridPower(7_600.0), solar, &battery(80)), draw, FRESH);
        let decision = decide_at(&mut ctrl, &world, &clock(20));
        assert_eq!(decision.mode, expected, "solar {solar}, car {draw}W");
    }
}

#[test]
fn car_charging_reports_the_draw_it_held_for() {
    let guard = ChargerGuard::from_session(&SessionConfig::test_default());
    let world = evening_with_car(7_200, FRESH);
    assert_eq!(
        car_charging(&world, clock(20).now, guard),
        Some(ChargerDraw::new(7_200))
    );
}

// --- Balance weekday tests ---

#[test]
fn effective_max_soc_raised_on_balance_weekday() {
    let mut ctrl = default_controller();
    ctrl.max_soc = Soc::new(95);
    ctrl.balance_weekday = Some(Weekday::Mon);
    assert_eq!(ctrl.effective_max_soc(Weekday::Mon), Soc::new(100));
    assert_eq!(ctrl.effective_max_soc(Weekday::Tue), Soc::new(95));
}

#[test]
fn soc_limits_floor_is_the_higher_of_device_and_tuning() {
    let mut ctrl = default_controller();
    ctrl.min_soc = Soc::new(10);
    assert_eq!(ctrl.soc_limits(Weekday::Tue, Soc::new(5)).min, Soc::new(10));
    assert_eq!(
        ctrl.soc_limits(Weekday::Tue, Soc::new(15)).min,
        Soc::new(15)
    );
}

#[test]
fn soc_limits_balance_day_is_full_and_flagged() {
    let mut ctrl = default_controller();
    ctrl.max_soc = Soc::new(90);
    ctrl.balance_weekday = Some(Weekday::Mon);

    let balance = ctrl.soc_limits(Weekday::Mon, Soc::ZERO);
    assert_eq!((balance.max, balance.balance_day), (Soc::FULL, true));

    let other = ctrl.soc_limits(Weekday::Tue, Soc::ZERO);
    assert_eq!((other.max, other.balance_day), (Soc::new(90), false));
}

#[test]
fn effective_max_soc_unaffected_when_disabled() {
    let mut ctrl = default_controller();
    ctrl.max_soc = Soc::new(95);
    ctrl.balance_weekday = None;
    assert_eq!(ctrl.effective_max_soc(Weekday::Mon), Soc::new(95));
}

#[test]
fn balance_weekday_allows_charging_past_normal_max_soc() {
    let mut ctrl = controller_no_cooldown();
    ctrl.max_soc = Soc::new(95);
    ctrl.balance_weekday = Some(WEEKDAY);
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &battery(97)),
        &clock(12),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

// --- Midnight rollover ---

#[test]
fn midnight_resets_daily_counters() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    ctrl.state.daily_transitions = 5;
    ctrl.state.daily_cooldown_suppressions = 3;

    // Same mode, so no new transition is counted — the counters show only
    // the effect of the reset.
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-300.0), SolarPower::new(0.0), &battery(50)),
        &clock_on_day(12, DAY + 1),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
    assert_eq!(ctrl.state.daily_transitions, 0);
    assert_eq!(ctrl.state.daily_cooldown_suppressions, 0);
    assert_eq!(ctrl.state.last_cycle_reset_day, DAY + 1);
}

#[test]
fn same_day_does_not_reset_counters() {
    let mut ctrl = controller_in_mode(ControlMode::Charge, Duration::from_secs(60));
    ctrl.state.daily_transitions = 5;
    decide_at(
        &mut ctrl,
        &world(GridPower(-300.0), SolarPower::new(0.0), &battery(50)),
        &clock(23),
    );
    assert_eq!(ctrl.state.daily_transitions, 5);
}

#[test]
fn cycle_limit_standby_is_lifted_at_midnight() {
    let mut ctrl = controller_no_cooldown();
    ctrl.cycle_warn_threshold = 1;

    // One transition hits the limit, the next decision is forced to standby.
    assert_eq!(
        decide_at(
            &mut ctrl,
            &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
            &clock(12)
        )
        .mode,
        ControlMode::Charge
    );
    assert_eq!(
        decide_at(
            &mut ctrl,
            &world(GridPower(-500.0), SolarPower::new(0.0), &battery(50)),
            &clock(12)
        )
        .mode,
        ControlMode::Standby
    );

    // "Standby until midnight" — so midnight must end it.
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-500.0), SolarPower::new(0.0), &battery(50)),
        &clock_on_day(12, DAY + 1),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
    assert_eq!(
        ctrl.state.daily_transitions, 1,
        "counters reset, then this change"
    );
}

// --- Balance weekday, on a fixed weekday ---

#[test]
fn balance_weekday_only_raises_max_soc_on_that_day() {
    let mut ctrl = controller_no_cooldown();
    ctrl.max_soc = Soc::new(95);
    ctrl.balance_weekday = Some(Weekday::Mon);

    let sunday = Clock {
        weekday: Weekday::Sun,
        ..clock(12)
    };
    assert_eq!(
        decide_at(
            &mut ctrl,
            &world(GridPower(-500.0), SolarPower::new(0.0), &battery(97)),
            &sunday
        )
        .mode,
        ControlMode::Idle,
        "97% is above the normal 95% cap"
    );

    let monday = Clock {
        weekday: Weekday::Mon,
        ..clock(12)
    };
    assert_eq!(
        decide_at(
            &mut ctrl,
            &world(GridPower(-500.0), SolarPower::new(0.0), &battery(97)),
            &monday
        )
        .mode,
        ControlMode::Charge,
        "balance day raises the cap to 100%"
    );
}

// --- Exact timing boundaries ---

#[test]
fn cooldown_boundary_is_exclusive() {
    // 1ms short of min_mode_duration (10s) → toggle still suppressed.
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_millis(9_999));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Idle);
    assert!(decision.reason.contains("Cooldown"));

    // Exactly at min_mode_duration → allowed through.
    let mut ctrl = controller_in_mode(ControlMode::Discharge, Duration::from_secs(10));
    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(-200.0), SolarPower::new(0.0), &battery(50)),
        &clock(20),
    );
    assert_eq!(decision.mode, ControlMode::Charge);
}

#[test]
fn idle_timeout_boundary_is_inclusive() {
    // 1ms short of the 5min default → still idle.
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_millis(299_999));
    assert_eq!(
        decide_at(
            &mut ctrl,
            &world(GridPower(0.0), SolarPower::new(0.0), &battery(50)),
            &clock(12)
        )
        .mode,
        ControlMode::Idle
    );

    // Exactly at the timeout → standby.
    let mut ctrl = controller_in_mode(ControlMode::Idle, Duration::from_secs(300));
    assert_eq!(
        decide_at(
            &mut ctrl,
            &world(GridPower(0.0), SolarPower::new(0.0), &battery(50)),
            &clock(12)
        )
        .mode,
        ControlMode::Standby
    );
}

#[test]
fn min_idle_before_discharge_boundary_is_inclusive() {
    // Guard only applies when the last active mode was Charge.
    let mut ctrl = controller_no_cooldown();
    ctrl.state.last_active_mode = Some(ControlMode::Charge);
    ctrl.min_idle_before_discharge = Duration::from_secs(300);

    ctrl.state.last_idle_start = Some(Timestamp::from_millis(NOW_MS - 299_999));
    assert_eq!(
        decide_at(
            &mut ctrl,
            &world(GridPower(400.0), SolarPower::new(0.0), &battery(80)),
            &clock(20)
        )
        .mode,
        ControlMode::Idle
    );

    ctrl.state.last_idle_start = Some(Timestamp::from_millis(NOW_MS - 300_000));
    assert_eq!(
        decide_at(
            &mut ctrl,
            &world(GridPower(400.0), SolarPower::new(0.0), &battery(80)),
            &clock(20)
        )
        .mode,
        ControlMode::Discharge
    );
}

#[test]
fn decision_interval_boundary_is_inclusive() {
    let mut ctrl = default_controller();
    ctrl.min_decision_interval = Duration::from_secs(5);

    ctrl.state.last_decision = Timestamp::from_millis(NOW_MS - 4_999);
    assert!(
        ctrl.decide(
            &world(GridPower(-300.0), SolarPower::new(0.0), &battery(50)),
            &clock(12)
        )
        .is_none()
    );

    ctrl.state.last_decision = Timestamp::from_millis(NOW_MS - 5_000);
    assert!(
        ctrl.decide(
            &world(GridPower(-300.0), SolarPower::new(0.0), &battery(50)),
            &clock(12)
        )
        .is_some()
    );
}

// --- Floor charge tests ---

fn floor_controller(min_soc: u32, floor_watts: u32) -> Controller {
    let mut ctrl = controller_no_cooldown();
    ctrl.min_soc = Soc::new(min_soc);
    ctrl.floor_charge_power = FloorChargePower::new(floor_watts);
    ctrl
}

#[test]
fn below_floor_charges_from_the_grid_at_the_floor_power() {
    let mut ctrl = floor_controller(30, 400);
    ctrl.state.ramp_pending = false;
    ctrl.state.last_mode = ControlMode::Charge;

    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(600.0), SolarPower::new(0.0), &battery(7)),
        &clock(20),
    );

    assert_eq!(decision.mode, ControlMode::Charge);
    assert_eq!(decision.power_watts, Setpoint::new(400));
    assert!(
        decision.reason.contains("Below min SOC 30%"),
        "{}",
        decision.reason
    );
}

#[test]
fn floor_charge_outlasts_the_charge_exit_hold() {
    let mut ctrl = floor_controller(30, 400);
    sustained_import(&mut ctrl);
    ctrl.state.last_mode = ControlMode::Charge;

    let decision = decide_at(
        &mut ctrl,
        &world(
            GridPower(900.0),
            SolarPower::new(0.0),
            &battery_charging(29, 400),
        ),
        &clock(3),
    );

    assert_eq!(decision.mode, ControlMode::Charge);
    assert_eq!(decision.power_watts, Setpoint::new(400));
}

#[test]
fn floor_charge_stops_once_back_at_min_soc_and_does_not_discharge() {
    let mut ctrl = floor_controller(30, 400);
    sustained_import(&mut ctrl);
    ctrl.state.last_mode = ControlMode::Charge;

    let decision = decide_at(
        &mut ctrl,
        &world(
            GridPower(900.0),
            SolarPower::new(0.0),
            &battery_charging(30, 400),
        ),
        &clock(3),
    );

    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn solar_export_lifts_floor_charge_above_the_floor_power() {
    let mut ctrl = floor_controller(30, 400);
    ctrl.state.last_mode = ControlMode::Charge;
    ctrl.state.commanded_power = Watts(400);

    let decision = decide_at(
        &mut ctrl,
        &world(
            GridPower(-600.0),
            SolarPower::new(1000.0),
            &battery_charging(20, 400),
        ),
        &clock(12),
    );

    assert_eq!(decision.mode, ControlMode::Charge);
    assert!(decision.power_watts > Setpoint::new(400), "{decision:?}");
}

#[test]
fn floor_charge_off_leaves_a_low_battery_idle() {
    let mut ctrl = floor_controller(30, 0);

    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(600.0), SolarPower::new(0.0), &battery(7)),
        &clock(20),
    );

    assert_eq!(decision.mode, ControlMode::Idle);
}

#[test]
fn floor_charge_yields_to_a_device_fault() {
    let mut ctrl = floor_controller(30, 400);
    let mut bat = battery(7);
    bat.fault = true;

    let decision = decide_at(
        &mut ctrl,
        &world(GridPower(600.0), SolarPower::new(0.0), &bat),
        &clock(20),
    );

    assert_eq!(decision.mode, ControlMode::Idle);
}
