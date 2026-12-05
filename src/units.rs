//! Physical quantities as newtypes.
//!
//! Two axes, per `CLAUDE.md`: **units** name what a number measures, and
//! **roles** distinguish values sharing a unit but meaning different things —
//! a signed flow, a non-negative cap, and a commanded setpoint are all watts,
//! and mixing them must not compile. Every type is `#[serde(transparent)]`,
//! serializing as the bare number it wraps, so every wire format (MQTT, HA
//! discovery, the journal, the RTE state file) is unchanged. Casts live only in named
//! conversions here, never in the decision path.

use std::fmt;
use std::ops::{Add, Neg, Sub};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Forward `Display` to the wrapped primitive so format specs survive:
/// `write!(f, "{}", self.0)` silently drops the caller's precision, turning
/// `format!("{v:.1}")` in `publish_rte` from `85.2` into `85.23456789`.
/// Delegating to the primitive's own `fmt` honours width, precision, sign and fill.
macro_rules! forward_display {
    ($t:ty, $inner:ty) => {
        impl fmt::Display for $t {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                <$inner as fmt::Display>::fmt(&self.0, f)
            }
        }
    };
}

// `macro_rules!` is scoped to the rest of *this* file unless it is re-exported.
// Exported crate-locally so the next newtype outside this module gets the
// precision-forwarding behaviour by naming it rather than by remembering to
// reproduce it.
pub(crate) use forward_display;

/// `Deserialize` for a newtype whose constructor enforces an invariant,
/// routing the wire value through that constructor instead of writing the
/// field directly: a derived `Deserialize` builds the struct field-by-field,
/// bypassing every clamp. Serialization stays `transparent`, unchanged for any value
/// that was already valid.
macro_rules! validating_deserialize {
    ($t:ty, $inner:ty, $ctor:expr) => {
        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                <$inner as Deserialize<'de>>::deserialize(d).map($ctor)
            }
        }
    };
}

/// The same, for a constructor that *rejects* rather than clamps: those
/// other constructors are infallible by design (a SOC of 200 clamps kindly
/// to 100), while this one has values it must refuse outright, and the refusal must
/// reach the deserializer as an error, not a silent default.
macro_rules! validating_deserialize_result {
    ($t:ty, $inner:ty, $ctor:expr) => {
        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                <$inner as Deserialize<'de>>::deserialize(d)
                    .and_then(|v| $ctor(v).map_err(serde::de::Error::custom))
            }
        }
    };
}

pub(crate) use validating_deserialize_result;

// --- temperature -----------------------------------------------------------

/// Tenths of a Kelvin, which is how the Zendure reports every temperature.
///
/// A vendor encoding rather than a unit anyone thinks in. Naming it puts the
/// conversion in one function and makes the pair unmixable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeciKelvin(pub u32);

impl DeciKelvin {
    pub fn to_celsius(self) -> Celsius {
        // `from`, not `as`: `u32` to `f64` is lossless and saying so keeps the
        // decision-path rule about casts honest here too.
        Celsius(f64::from(self.0) / 10.0 - 273.15)
    }
}

/// Degrees Celsius. What a person and Home Assistant both read.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Celsius(pub f64);

forward_display!(Celsius, f64);

/// One pack's temperature reading. A named pair rather than `(usize, u32)`,
/// which said neither what the index counted nor what unit the number was
/// in. Belongs here beside the `DeciKelvin` it wraps: the adapter constructs
/// it, and `discovery.rs` only ever borrows what it's handed to publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackTemperature {
    pub index: usize,
    pub temp: DeciKelvin,
}

// --- Watts: the integer-watt arithmetic unit -------------------------------

/// Integer watts: the unit the device speaks and the controller computes
/// in — a working type, not a role, carrying no claim about sign or purpose.
/// Role types (`Setpoint`, `PowerCap`, `BatteryPower`, `PowerMargin`) convert into and
/// out of it through named methods, so every meaning change is a call you can grep for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Watts(pub i32);

forward_display!(Watts, i32);

impl Watts {
    pub const ZERO: Watts = Watts(0);

    /// A non-negative power reading from the device, which reports `u32` watts.
    pub fn from_device(w: u32) -> Self {
        // Device watts are bounded by the hardware's 2400 W rating; the clamp
        // is for a corrupt or hostile payload, not an expected value.
        Watts(w.min(i32::MAX as u32) as i32)
    }

    /// The nearest whole watt to a fractional figure, such as a mean of
    /// readings. Saturates at the `i32` range rather than wrapping.
    pub fn rounded(watts: f64) -> Self {
        Watts(watts.round() as i32)
    }

    pub fn get(self) -> i32 {
        self.0
    }

    pub fn as_f64(self) -> f64 {
        f64::from(self.0)
    }
}

impl Add for Watts {
    type Output = Watts;
    fn add(self, rhs: Watts) -> Watts {
        Watts(self.0.saturating_add(rhs.0))
    }
}

impl Sub for Watts {
    type Output = Watts;
    fn sub(self, rhs: Watts) -> Watts {
        Watts(self.0.saturating_sub(rhs.0))
    }
}

impl Neg for Watts {
    type Output = Watts;
    fn neg(self) -> Watts {
        Watts(self.0.saturating_neg())
    }
}

// --- Roles over watts -----------------------------------------------------

/// Signed power at the grid meter, in watts. Positive = importing from the
/// grid, negative = exporting to it. `f64` because the Shelly reports
/// fractional watts and `ControlDecision.grid_power` is a float on the wire.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GridPower(pub f64);

forward_display!(GridPower, f64);

impl GridPower {
    pub const ZERO: GridPower = GridPower(0.0);

    /// How much we're importing, as integer watts. Negative when exporting.
    pub fn importing(self) -> Watts {
        Watts(self.0 as i32)
    }

    /// How much we're exporting, as integer watts. Negative when importing.
    pub fn exporting(self) -> Watts {
        Watts((-self.0) as i32)
    }

    /// The signed flow as whole [`Watts`], rounded — a reading to display,
    /// not a setpoint to command.
    pub fn into_watts(self) -> Watts {
        Watts::rounded(self.0)
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

impl Neg for GridPower {
    type Output = GridPower;
    fn neg(self) -> GridPower {
        GridPower(-self.0)
    }
}

/// The battery's own flow shifts the meter reading, so the controller decides
/// against the grid *underlying* it: what the house would be drawing if the
/// battery were idle.
impl Add<BatteryPower> for GridPower {
    type Output = GridPower;
    fn add(self, rhs: BatteryPower) -> GridPower {
        GridPower(self.0 + rhs.as_f64())
    }
}

/// Solar inverter production on the configured meter phase, in watts. Never
/// negative — production, not a net flow.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct SolarPower(f64);

validating_deserialize!(SolarPower, f64, SolarPower::new);

forward_display!(SolarPower, f64);

impl SolarPower {
    pub const ZERO: SolarPower = SolarPower(0.0);

    /// Clamps at zero: the phase's *export* is the inverter's output, and an
    /// importing phase means no production to read.
    pub fn new(watts: f64) -> Self {
        SolarPower(if watts > 0.0 { watts } else { 0.0 })
    }

    /// Production read as the export on a meter phase, which the meter reports
    /// as a negative net flow.
    pub fn from_phase_export(phase: GridPower) -> Self {
        SolarPower::new(-phase.get())
    }

    /// Production as whole [`Watts`], rounded — a reading to display, not a
    /// setpoint to command.
    pub fn into_watts(self) -> Watts {
        Watts::rounded(self.0)
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

/// One forecast sample: predicted solar production at a point in time. Named
/// rather than a `(Timestamp, SolarPower)` tuple — same reasoning as
/// `PackTemperature` above (RUST-2): a buffer of pairs cannot say which half
/// is the clock and which is the reading, a buffer of these can't be
/// confused with anything else. Belongs here, beside the `SolarPower` and
/// `Timestamp` it wraps.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SolarForecastPoint {
    /// The start of the period the estimate averages over, so it buckets
    /// into the same slot as the actuals measured during it.
    pub at: Timestamp,
    pub estimate: SolarPower,
}

/// Signed battery flow, in watts. Positive = discharging, negative = charging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BatteryPower(pub i32);

forward_display!(BatteryPower, i32);

impl BatteryPower {
    pub const ZERO: BatteryPower = BatteryPower(0);

    /// The device reports charge and discharge as two non-negative figures.
    pub fn from_flows(discharge: Watts, charge: Watts) -> Self {
        BatteryPower((discharge - charge).get())
    }

    /// The nearest whole watt to a fractional flow, such as a mean of
    /// readings.
    pub fn rounded(watts: f64) -> Self {
        BatteryPower(Watts::rounded(watts).get())
    }

    /// How hard it is currently charging, or zero if it isn't.
    pub fn charging(self) -> Watts {
        Watts(self.0.saturating_neg().max(0))
    }

    /// How hard it is currently discharging, or zero if it isn't.
    pub fn discharging(self) -> Watts {
        Watts(self.0.max(0))
    }

    pub fn as_f64(self) -> f64 {
        f64::from(self.0)
    }

    /// The flow as a plain signed [`Watts`], for a caller that wants the
    /// whole number back rather than split by direction — `simulation.rs`
    /// integrating it with [`WattHours::integrate`], which has no notion of
    /// "charging" or "discharging", only a signed rate.
    pub fn into_watts(self) -> Watts {
        Watts(self.0)
    }
}

/// Saturating, exactly as `Watts`'s `Add` is: two packs cannot come near
/// `i32::MAX` watts, so the saturation is there for a corrupt reading rather
/// than an expected sum — and a corrupt reading must not panic a debug build in
/// the decision path.
impl Add for BatteryPower {
    type Output = BatteryPower;
    fn add(self, rhs: BatteryPower) -> BatteryPower {
        BatteryPower(self.0.saturating_add(rhs.0))
    }
}

/// The combined flow of several batteries, which is what the world's meter
/// correction is made of. Folds with `Add`, as `WattHours`'s `Sum` does, so the
/// overflow behaviour is stated once above rather than reinvented here.
impl std::iter::Sum for BatteryPower {
    fn sum<I: Iterator<Item = BatteryPower>>(iter: I) -> BatteryPower {
        iter.fold(BatteryPower::ZERO, Add::add)
    }
}

/// A non-negative power limit, in watts — what the device will accept, or what
/// the controller will not exceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PowerCap(u32);

forward_display!(PowerCap, u32);

impl PowerCap {
    /// Only tests assert against a zeroed cap; the decision path builds them
    /// from device limits.
    #[cfg(test)]
    pub const ZERO: PowerCap = PowerCap(0);

    pub const fn new(watts: u32) -> Self {
        PowerCap(watts)
    }

    pub fn min(self, other: PowerCap) -> PowerCap {
        PowerCap(self.0.min(other.0))
    }

    /// The cap as an upper bound for setpoint arithmetic. Saturating rather
    /// than casting: a `u32` above `i32::MAX` would otherwise wrap negative and
    /// make `clamp(0, max)` panic.
    pub fn watts(self) -> Watts {
        Watts(self.0.min(i32::MAX as u32) as i32)
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

/// A commanded power setpoint, in watts. Never negative — the direction comes
/// from [`ControlMode`](crate::models::ControlMode), not from the sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Setpoint(i32);

validating_deserialize!(Setpoint, i32, Setpoint::new);

forward_display!(Setpoint, i32);

impl Setpoint {
    pub const ZERO: Setpoint = Setpoint(0);

    /// The only place non-negativity is enforced, so no call site re-checks it.
    pub fn clamped(watts: Watts, cap: PowerCap) -> Self {
        Setpoint(watts.get().clamp(0, cap.watts().get()))
    }

    /// A literal setpoint, clamped at zero. For fixed values (idle, standby)
    /// and tests; the decision path goes through [`Setpoint::clamped`].
    pub fn new(watts: i32) -> Self {
        Setpoint(watts.max(0))
    }

    /// Scale by the ramp factor applied on the first decision after a mode
    /// change. Truncates toward zero.
    pub fn ramped(self, factor: RampFactor) -> Self {
        Setpoint((f64::from(self.0) * factor.fraction()) as i32)
    }

    pub fn is_positive(self) -> bool {
        self.0 > 0
    }

    pub fn get(self) -> i32 {
        self.0
    }
}

/// How much of a target [`Setpoint`] to command on the first decision after a
/// mode change, as a whole percent. `Display` writes the unit, so a journalled
/// reason cannot name a percentage the arithmetic did not use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RampFactor(u32);

impl fmt::Display for RampFactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}%", self.0)
    }
}

impl RampFactor {
    /// `const fn`, so the one caller's `const` rejects a percentage over 100 at
    /// compile time rather than clamping one into a running controller.
    pub const fn new(percent: u32) -> Self {
        assert!(percent <= 100, "a ramp factor cannot exceed 100%");
        RampFactor(percent)
    }

    /// As a 0.0-1.0 multiplier, which is how a setpoint consumes it.
    pub fn fraction(self) -> f64 {
        f64::from(self.0) / 100.0
    }
}

/// The fixed rate, in watts, the battery charges at from the grid while its
/// SOC sits below `min_soc`. 0 disables floor charging.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FloorChargePower(u32);

forward_display!(FloorChargePower, u32);

impl FloorChargePower {
    pub const OFF: FloorChargePower = FloorChargePower(0);

    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn new(watts: u32) -> Self {
        FloorChargePower(watts)
    }

    pub fn is_off(self) -> bool {
        self.0 == 0
    }

    pub fn watts(self) -> Watts {
        Watts(self.0.min(i32::MAX as u32) as i32)
    }
}

/// A non-negative safety margin, in watts, subtracted from a setpoint so the
/// commanded power stays on the safe side of the grid reading it was derived
/// from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PowerMargin(u32);

forward_display!(PowerMargin, u32);

impl PowerMargin {
    pub fn new(watts: u32) -> Self {
        PowerMargin(watts)
    }

    pub fn watts(self) -> Watts {
        Watts(self.0.min(i32::MAX as u32) as i32)
    }
}

/// The maximum a commanded power may move in a single decision — a role, not
/// a unit: this codebase decides once per scan tick, so "watts per decision"
/// is the natural rate, not watts per second. Bounds both how fast the
/// velocity-form law may ratchet its own accumulator and, doubling as
/// anti-windup, how far that accumulator may run ahead of what the device
/// last reported achieving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SlewLimit(u32);

forward_display!(SlewLimit, u32);

impl SlewLimit {
    pub const fn new(watts: u32) -> Self {
        SlewLimit(watts)
    }

    pub fn watts(self) -> Watts {
        Watts(self.0.min(i32::MAX as u32) as i32)
    }
}

/// The proportional gain `K` the velocity-form law scales its error term by,
/// as percent (100 = unity). A role over a fraction, not a bare `f64`: mixing
/// this with [`Percent`] (round-trip efficiency's unit) would silently change
/// what a value here means. Clamped 0-200 on construction — a gain above 2x
/// has no sound justification in this law and is far more likely a typo than
/// an intended tuning, while a bare `u32` would let one through un-noticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Gain(u32);

validating_deserialize!(Gain, u32, Gain::new);

forward_display!(Gain, u32);

impl Gain {
    pub const fn new(percent: u32) -> Self {
        if percent > 200 {
            Gain(200)
        } else {
            Gain(percent)
        }
    }

    /// Scales a raw error term by this gain, rounding to the nearest watt.
    pub fn apply(self, watts: Watts) -> Watts {
        Watts((f64::from(watts.get()) * f64::from(self.0) / 100.0).round() as i32)
    }
}

// --- State of charge and percentages --------------------------------------

/// State of charge, as whole percent. Clamped to 0–100 on construction, so no
/// call site re-checks the range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Soc(u32);

validating_deserialize!(Soc, u32, Soc::new);

forward_display!(Soc, u32);

impl Soc {
    pub const ZERO: Soc = Soc(0);
    pub const FULL: Soc = Soc(100);

    pub fn new(percent: u32) -> Self {
        Soc(percent.min(100))
    }

    /// The device reports some SOC setpoints in tenths of a percent — 1000 is
    /// 100.0%. Naming the conversion is the point: reading one as whole percent
    /// is a 10x error of the same family as milliamps for amps.
    pub fn from_tenths(tenths: u32) -> Self {
        Soc::new(tenths / 10)
    }

    /// The share of the pack sitting above `floor`. Saturating, so an SOC
    /// below the floor reads as nothing usable rather than underflowing.
    pub fn fraction_above(self, floor: Soc) -> Fraction {
        Fraction::new(f64::from(self.0.saturating_sub(floor.0)) / 100.0)
    }

    /// A state of charge from `stored / capacity`. Rounds to a whole percent
    /// and routes through [`Soc::new`], so a value a hair below zero lands at
    /// 0 rather than wrapping. NaN (a zero-capacity pack computing `0.0 / 0.0`)
    /// maps to [`Soc::ZERO`] explicitly, rather than leaning on `NaN as u32` being a
    /// defined-but-meaningless `0`.
    pub fn from_fraction(fraction: f64) -> Self {
        if fraction.is_nan() {
            return Soc::ZERO;
        }
        // The cast saturates rather than wraps (float-to-int `as` has done so
        // since the 2018 edition): a negative fraction lands at 0, one above 1
        // lands at `u32::MAX`, and `Soc::new` clamps either the rest of the way.
        Soc::new((fraction * 100.0).round() as u32)
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

/// A share of a whole, 0.0–1.0: what an energy figure is scaled by.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Fraction(f64);

impl Fraction {
    pub const NONE: Fraction = Fraction(0.0);

    /// Clamps to 0–1, with NaN mapped to nothing rather than carried into
    /// every figure scaled by it.
    pub fn new(fraction: f64) -> Self {
        if fraction.is_nan() {
            return Fraction::NONE;
        }
        Fraction(fraction.clamp(0.0, 1.0))
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

/// A share of a share stays within 0–1, so no re-clamp is needed.
impl std::ops::Mul for Fraction {
    type Output = Fraction;
    fn mul(self, rhs: Fraction) -> Fraction {
        Fraction(self.0 * rhs.0)
    }
}

/// A percentage that is not a state of charge — round-trip efficiency, today.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Percent(pub f64);

forward_display!(Percent, f64);

impl Percent {
    pub fn get(self) -> f64 {
        self.0
    }

    /// As a 0.0–1.0 factor.
    pub fn fraction(self) -> f64 {
        self.0 / 100.0
    }
}

/// A round-trip conversion efficiency, in percent, clamped to 1–100. Not a
/// bare [`Percent`]: `simulation.rs` divides by this, so a `0` would mint
/// infinite energy out of a battery that gave up nothing; clamping at 1 degrades a
/// nonsensical value to "almost total loss" instead of rejecting it.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct Efficiency(f64);

validating_deserialize!(Efficiency, f64, Efficiency::new);

forward_display!(Efficiency, f64);

impl Efficiency {
    /// Clamps to 1–100. NaN clamps to neither bound under `f64::clamp` (it
    /// compares false against both, so an unguarded clamp returns NaN
    /// unchanged) and is mapped to 1 instead — worst-but-defined, rather than a value
    /// that turns every downstream energy computation into NaN.
    pub fn new(percent: f64) -> Self {
        if percent.is_nan() {
            return Efficiency(1.0);
        }
        Efficiency(percent.clamp(1.0, 100.0))
    }

    /// As a 0.0–1.0 factor, for multiplying a charge or dividing a discharge.
    pub fn fraction(self) -> f64 {
        self.0 / 100.0
    }

    /// The raw percent, read back only by the clamping tests. Production goes
    /// through [`Efficiency::fraction`].
    #[cfg(test)]
    pub fn get(self) -> f64 {
        self.0
    }
}

// --- Energy ---------------------------------------------------------------

/// Energy in watt-hours.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WattHours(pub f64);

forward_display!(WattHours, f64);

impl WattHours {
    pub const ZERO: WattHours = WattHours(0.0);

    /// Trapezoidal integration of power over an interval: the one genuinely
    /// dimensional computation in the crate. Watts times hours is watt-hours.
    pub fn integrate(previous: Watts, current: Watts, dt: Duration) -> Self {
        let hours = dt.as_secs_f64() / 3600.0;
        WattHours((previous.as_f64() + current.as_f64()) / 2.0 * hours)
    }

    pub fn to_kwh(self) -> KiloWattHours {
        KiloWattHours(self.0 / 1000.0)
    }

    pub fn scale(self, fraction: Fraction) -> Self {
        WattHours(self.0 * fraction.get())
    }

    /// Energy back to the average power over an interval — the inverse of
    /// [`WattHours::integrate`] for a span `simulation.rs` knows was at
    /// constant power. Guards `dt == 0` (else an infinite/NaN wattage) and
    /// rounds rather than truncates, since inverting an efficiency division leaves
    /// `999.9999999998`-style floats that truncation would turn into a systematic 1 W
    /// undercount.
    pub fn over(self, dt: Duration) -> Watts {
        if dt.is_zero() {
            return Watts::ZERO;
        }
        let hours = dt.as_secs_f64() / 3600.0;
        Watts((self.0 / hours).round() as i32)
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

impl Add for WattHours {
    type Output = WattHours;
    fn add(self, rhs: WattHours) -> WattHours {
        WattHours(self.0 + rhs.0)
    }
}

impl Sub for WattHours {
    type Output = WattHours;
    fn sub(self, rhs: WattHours) -> WattHours {
        WattHours(self.0 - rhs.0)
    }
}

impl std::iter::Sum for WattHours {
    fn sum<I: Iterator<Item = WattHours>>(iter: I) -> WattHours {
        iter.fold(WattHours::ZERO, Add::add)
    }
}

/// Energy in kilowatt-hours — what gets published to Home Assistant.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KiloWattHours(pub f64);

forward_display!(KiloWattHours, f64);

impl KiloWattHours {
    pub const ZERO: KiloWattHours = KiloWattHours(0.0);

    pub fn scale(self, fraction: Fraction) -> Self {
        KiloWattHours(self.0 * fraction.get())
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

// --- Time -----------------------------------------------------------------

/// A wall-clock instant, as unix milliseconds.
///
/// Wall-clock rather than a monotonic `Instant` because a recorded event has to
/// replay identically later, which a process-relative counter can't do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(pub i64);

forward_display!(Timestamp, i64);

impl Timestamp {
    pub fn from_millis(ms: i64) -> Self {
        Timestamp(ms)
    }

    pub fn as_millis(self) -> i64 {
        self.0
    }

    /// The time from `self` to `later` when two readings are close enough to
    /// integrate between; `None` across a gap wider than `max_gap` or one that
    /// runs backwards, as a wall-clock NTP step can.
    pub fn span_within(self, later: Timestamp, max_gap: Duration) -> Option<Duration> {
        let dt = Duration::from_millis(u64::try_from((later - self).as_millis()).ok()?);
        (dt <= max_gap).then_some(dt)
    }
}

/// The one place a `chrono` instant becomes ours.
///
/// CLAUDE.md's rule is that a quantity crossing a boundary is one named call,
/// not a conversion spelled out wherever it is needed.
impl<Tz: chrono::TimeZone> From<chrono::DateTime<Tz>> for Timestamp {
    fn from(dt: chrono::DateTime<Tz>) -> Self {
        Timestamp(dt.timestamp_millis())
    }
}

/// A signed span between two [`Timestamp`]s, in milliseconds. Deliberately
/// not a `Duration`: a backwards NTP step makes a span negative, which reads
/// as "not yet elapsed"; saturating it to zero would flip every comparison against a
/// `Duration::ZERO` threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Elapsed(i64);

impl Elapsed {
    /// The smallest step a `Timestamp` can take.
    pub const MILLISECOND: Elapsed = Elapsed(1);
    /// Named so a span counted in minutes never appears as a bare `60_000`.
    pub const MINUTE: Elapsed = Elapsed(60_000);
    pub const HOUR: Elapsed = Elapsed(3_600_000);

    /// A `Duration` as whole milliseconds, saturating. Config durations are
    /// lenient and unbounded, and a wrapping cast turns an absurd window
    /// negative — already elapsed, so every source reads `Down`. Saturating
    /// keeps the failure on the side of a window that never closes.
    pub fn of(duration: Duration) -> Self {
        Elapsed(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
    }

    pub fn as_secs_f64(self) -> f64 {
        self.0 as f64 / 1000.0
    }

    pub const fn as_millis(self) -> i64 {
        self.0
    }

    /// Whole minutes, never negative.
    pub const fn as_minutes(self) -> i64 {
        if self.0 < 0 { 0 } else { self.0 / 60_000 }
    }
}

/// All three saturating, because `Elapsed::of` saturates: a cooldown stamp
/// backdated by a saturated window is measured against every later `now`,
/// and that span is past `i64::MAX` — a panic in a debug build, and in
/// release a wrap to "not yet elapsed" that holds the cooldown forever.
impl Sub for Timestamp {
    type Output = Elapsed;
    fn sub(self, rhs: Timestamp) -> Elapsed {
        Elapsed(self.0.saturating_sub(rhs.0))
    }
}

impl Sub<Elapsed> for Timestamp {
    type Output = Timestamp;
    fn sub(self, rhs: Elapsed) -> Timestamp {
        Timestamp(self.0.saturating_sub(rhs.0))
    }
}

impl Add<Elapsed> for Timestamp {
    type Output = Timestamp;
    fn add(self, rhs: Elapsed) -> Timestamp {
        Timestamp(self.0.saturating_add(rhs.0))
    }
}

/// Compare a span directly against a configured window, keeping the signed
/// semantics: `Elapsed(-5) < Duration::ZERO` is true.
impl PartialEq<Duration> for Elapsed {
    fn eq(&self, other: &Duration) -> bool {
        self.0 == Elapsed::of(*other).0
    }
}

impl PartialOrd<Duration> for Elapsed {
    fn partial_cmp(&self, other: &Duration) -> Option<std::cmp::Ordering> {
        self.0.partial_cmp(&Elapsed::of(*other).0)
    }
}

/// A journal retention window, in whole days. `prune` computes `now - days`,
/// so a negative value puts the cutoff in the *future*, deleting the entire
/// journal at every startup and midnight while reporting success; a value near
/// `i64::MAX` panics `chrono::Duration::days` on the writer thread, where the panic is
/// swallowed. The constructor is the only way in and clamps once; `Deserialize` routes
/// through it rather than deriving, since a transparent derive would let
/// `retention_days = 0` off a wire (a config file is a wire) put `cutoff` at *now*.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct RetentionDays(i64);

validating_deserialize_result!(RetentionDays, i64, RetentionDays::new);

impl RetentionDays {
    /// Longest window we will honour. Far past any useful retention, and far
    /// below the point where day-to-millisecond arithmetic can overflow.
    pub const MAX_DAYS: i64 = 3_650;

    /// Rejects the values that destroy data rather than clamping them: zero and
    /// negative are almost certainly a typo, and silently reading them as "keep
    /// one day" would be its own surprise. An absurd upper value *is* clamped,
    /// since the intent there is unambiguous.
    pub fn new(days: i64) -> Result<Self, String> {
        if days <= 0 {
            return Err(format!("must be a positive number of days, got {days}"));
        }
        Ok(RetentionDays(days.min(Self::MAX_DAYS)))
    }

    /// The clamped day count, read only by the constructor's tests. `prune`
    /// asks for a [`Timestamp`] via [`RetentionDays::cutoff`].
    #[cfg(test)]
    pub fn days(self) -> i64 {
        self.0
    }

    /// The oldest timestamp worth keeping. Rows strictly before this go.
    ///
    /// Takes `now` rather than reading the clock, so the boundary is testable
    /// without waiting a day — the same reason the controller takes a `Clock`.
    pub fn cutoff(self, now: chrono::DateTime<chrono::Utc>) -> Timestamp {
        (now - chrono::Duration::days(self.0)).into()
    }
}

impl fmt::Display for RetentionDays {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        i64::fmt(&self.0, f)
    }
}

/// How many past days a price backfill reaches for. Zero is legitimate: it
/// turns the backfill off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BackfillDays(u16);

impl BackfillDays {
    pub const fn new(days: u16) -> Self {
        BackfillDays(days)
    }

    pub fn count(self) -> u16 {
        self.0
    }
}

forward_display!(BackfillDays, u16);

// --- EV charger -----------------------------------------------------------

/// A measured current, in milliamps, which is how a charger reports each
/// phase. Distinct from [`Amps`]: a setpoint in one read as the other is a
/// 1000x error that reaches the car.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MilliAmps(pub u32);

forward_display!(MilliAmps, u32);

impl MilliAmps {
    pub const ZERO: MilliAmps = MilliAmps(0);

    pub fn from_whole_amps(amps: u32) -> Self {
        MilliAmps(amps.saturating_mul(1000))
    }

    /// For display: Home Assistant's current sensors read amps.
    pub fn as_amps(self) -> f64 {
        f64::from(self.0) / 1000.0
    }

    /// The power this current draws through one phase at `voltage`.
    pub fn draw_at(self, voltage: Volts) -> ChargerDraw {
        ChargerDraw(self.0.saturating_mul(voltage.0) / 1000)
    }
}

/// A charge-current setpoint in whole amps: off, or the 6–16 A an EV accepts
/// on one phase. The constructor is the only way in, so a value outside that
/// range never reaches a charger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct Amps(u32);

validating_deserialize_result!(Amps, u32, Amps::new);

forward_display!(Amps, u32);

// The charger write side is what sets one; until it exists only tests do.
#[cfg_attr(not(test), allow(dead_code))]
impl Amps {
    pub const OFF: Amps = Amps(0);
    pub const MIN_CHARGING: u32 = 6;
    pub const MAX_CHARGING: u32 = 16;

    pub fn new(amps: u32) -> Result<Self, String> {
        if amps == 0 || (Self::MIN_CHARGING..=Self::MAX_CHARGING).contains(&amps) {
            Ok(Amps(amps))
        } else {
            Err(format!(
                "must be 0 or {}-{} A, got {amps}",
                Self::MIN_CHARGING,
                Self::MAX_CHARGING
            ))
        }
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

/// A phase voltage, in whole volts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Volts(pub u32);

forward_display!(Volts, u32);

/// What an EV charger is drawing from the house, in watts. Never negative,
/// and its own role: it is demand the meter already sees, never a flow the
/// controller commands, so it does not convert into [`BatteryPower`] or
/// [`GridPower`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChargerDraw(u32);

forward_display!(ChargerDraw, u32);

impl ChargerDraw {
    pub const ZERO: ChargerDraw = ChargerDraw(0);

    pub const fn new(watts: u32) -> Self {
        ChargerDraw(watts)
    }

    /// The draw as the import it adds to a grid reading: the one role
    /// conversion from a charger's draw to a signed grid flow.
    pub fn as_import(self) -> GridPower {
        GridPower(f64::from(self.0))
    }

    /// The draw as the unsigned-by-role `Watts` the dashboard formats.
    pub fn into_watts(self) -> Watts {
        Watts::from_device(self.0)
    }

    /// The energy drawn at this power over `elapsed`.
    pub fn over(self, elapsed: Duration) -> WattHours {
        WattHours(f64::from(self.0) * elapsed.as_secs_f64() / 3600.0)
    }
}

impl Add for ChargerDraw {
    type Output = ChargerDraw;
    fn add(self, rhs: ChargerDraw) -> ChargerDraw {
        ChargerDraw(self.0.saturating_add(rhs.0))
    }
}

impl std::iter::Sum for ChargerDraw {
    fn sum<I: Iterator<Item = ChargerDraw>>(iter: I) -> ChargerDraw {
        iter.fold(ChargerDraw::ZERO, Add::add)
    }
}

/// How long the current charging session has run. Whole seconds on the
/// wire, which is how a charger reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionDuration(u64);

impl SessionDuration {
    pub const ZERO: SessionDuration = SessionDuration(0);

    /// Truncated to whole seconds, the resolution a charger reports.
    pub fn new(elapsed: Duration) -> Self {
        SessionDuration(elapsed.as_secs())
    }

    pub fn as_secs(self) -> u64 {
        self.0
    }
}

// --- Money ----------------------------------------------------------------

/// Whole euro-cents: a settled amount of money, never a rate. Integer so sums
/// of settled amounts are exact; the only way in from a float is [`Cost::total`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cents(pub i64);

impl Cents {
    pub const ZERO: Cents = Cents(0);
}

impl Add for Cents {
    type Output = Cents;
    fn add(self, rhs: Cents) -> Cents {
        Cents(self.0 + rhs.0)
    }
}

impl Sub for Cents {
    type Output = Cents;
    fn sub(self, rhs: Cents) -> Cents {
        Cents(self.0 - rhs.0)
    }
}

impl Neg for Cents {
    type Output = Cents;
    fn neg(self) -> Cents {
        Cents(-self.0)
    }
}

impl std::iter::Sum for Cents {
    fn sum<I: Iterator<Item = Cents>>(iter: I) -> Cents {
        iter.fold(Cents::ZERO, Add::add)
    }
}

/// `€12.34`, with the sign ahead of the symbol (`-€0.05`) as a ledger reads it.
impl fmt::Display for Cents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let abs = self.0.unsigned_abs();
        write!(f, "{sign}€{}.{:02}", abs / 100, abs % 100)
    }
}

/// A price per kilowatt-hour, in euro-cents. A rate, not money: multiplying it
/// by energy is what makes [`Cents`], so the two cannot be added by accident.
/// Negative is legitimate — wholesale prices go below zero.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CentsPerKwh(pub f64);

impl CentsPerKwh {
    /// The consumer rate once VAT is added on top. A negative price grows more
    /// negative, which is what the invoice does too.
    pub fn with_vat(self, vat: Percent) -> Self {
        CentsPerKwh(self.0 * (1.0 + vat.fraction()))
    }

    pub fn min(self, other: Self) -> Self {
        CentsPerKwh(self.0.min(other.0))
    }

    pub fn max(self, other: Self) -> Self {
        CentsPerKwh(self.0.max(other.0))
    }

    pub fn abs(self) -> Self {
        CentsPerKwh(self.0.abs())
    }

    /// `None` for an empty input, so a day with no prices has no average
    /// rather than a NaN.
    pub fn mean(prices: impl IntoIterator<Item = CentsPerKwh>) -> Option<Self> {
        let (sum, n) = prices
            .into_iter()
            .fold((0.0, 0u32), |(sum, n), p| (sum + p.0, n + 1));
        (n > 0).then(|| CentsPerKwh(sum / f64::from(n)))
    }
}

/// One decimal, as the dashboard shows it. Values that round to zero print
/// as `0.0`, never `-0.0`.
impl fmt::Display for CentsPerKwh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tenths = (self.0 * 10.0).round();
        let shown = if tenths == 0.0 { 0.0 } else { tenths / 10.0 };
        write!(f, "{shown:.1}")
    }
}

impl Add for CentsPerKwh {
    type Output = CentsPerKwh;
    fn add(self, rhs: CentsPerKwh) -> CentsPerKwh {
        CentsPerKwh(self.0 + rhs.0)
    }
}

impl Sub for CentsPerKwh {
    type Output = CentsPerKwh;
    fn sub(self, rhs: CentsPerKwh) -> CentsPerKwh {
        CentsPerKwh(self.0 - rhs.0)
    }
}

/// Running money total, kept in fractional cents. `analyze` multiplies each
/// 10-second interval's energy by a price, and one interval is worth far less
/// than a cent: rounding per interval would floor a whole day to zero, so the
/// sum stays in `f64` and is rounded once, in [`Cost::total`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Cost(f64);

impl Cost {
    pub fn add(&mut self, energy: WattHours, price: CentsPerKwh) {
        self.0 += energy.to_kwh().get() * price.0;
    }

    /// Rounds half away from zero, so a credit and a charge of the same size
    /// round to equal and opposite amounts. The single `f64`-to-[`Cents`] path.
    pub fn total(self) -> Cents {
        Cents(self.0.round() as i64)
    }
}

#[cfg(test)]
#[path = "units_tests.rs"]
mod tests;
