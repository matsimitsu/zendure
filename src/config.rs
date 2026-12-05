use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Weekday;
use chrono_tz::Tz;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

// `SolarPhase` is the meter's own idea of how many wires it watches, so it
// belongs to the adapter that reads them, not here.
use crate::charger::state::PhaseMode;
use crate::schedule::TimeOfDay;
use crate::source::shelly::SolarPhase;
use crate::units::{
    BackfillDays, CentsPerKwh, ChargerDraw, Efficiency, FloorChargePower, Gain, GridPower,
    MilliAmps, Percent, PowerMargin, RetentionDays, SlewLimit, Soc, SolarPower, WattHours, Watts,
};
use crate::world::DeviceId;
use crate::zendure::POLL_INTERVAL_FLOOR;

/// Where the journal lives unless `[journal] path` says otherwise.
///
/// Only a default, not the effective path: `export` reads no config file, so a
/// deployment that sets `[journal] path` must pass `--db` too.
pub const DEFAULT_JOURNAL_PATH: &str = "/var/lib/zendure/journal.db";

/// Where the rolling round-trip-efficiency window is persisted. Not `/tmp`:
/// the window is 24 hours long and `/tmp` clears on boot, which would
/// silently rebuild it from scratch every restart.
pub const DEFAULT_RTE_STATE_PATH: &str = "/var/lib/zendure/rte_state.json";

/// Matches the VW EU Data Act portal's own delivery cadence (a fresh ZIP
/// roughly every 15 minutes) — polling faster would only ever re-download
/// the same snapshot.
const DEFAULT_CAR_BATTERY_POLL_INTERVAL_SECS: u64 = 15 * 60;

/// Where the forecast poller's daily budget and last cached series are
/// persisted. Same reasoning as `DEFAULT_RTE_STATE_PATH`: not `/tmp`, so a
/// restart mid-day does not forget which anchors already fired today.
pub const DEFAULT_PREDICTION_STATE_PATH: &str = "/var/lib/zendure/prediction_state.json";

/// Where `--config` reads from unless told otherwise.
///
/// Also `cli.rs`'s default for the daemon (and `--check`) when `--config` is
/// not given, so this one string is the only place that default is spelled.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/zendure/config.toml";

/// How often a `[[device]] kind = "virtual"` entry is polled when it names no
/// period of its own. A simulator answers in-process, so there is no network
/// round trip to pace.
const DEFAULT_VIRTUAL_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Discharge stops at 0 W, so this is also the width of the idle↔discharge
/// band. It has to clear the device's power resolution and the meter's noise,
/// neither yet measured, so it errs wide: too wide only delays a start by the
/// band's worth of import, because once discharging only 0 W stops it.
pub const DEFAULT_DISCHARGE_START_THRESHOLD: GridPower = GridPower(50.0);

/// Clear of a charger's standby draw and a finished car's trickle, well
/// below the 1.4 kW of the slowest real charge.
const DEFAULT_CHARGER_DISCHARGE_BLOCK_THRESHOLD: ChargerDraw = ChargerDraw::new(500);

fn parse_weekday(s: &str) -> Result<Weekday, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "mon" | "monday" => Ok(Weekday::Mon),
        "tue" | "tuesday" => Ok(Weekday::Tue),
        "wed" | "wednesday" => Ok(Weekday::Wed),
        "thu" | "thursday" => Ok(Weekday::Thu),
        "fri" | "friday" => Ok(Weekday::Fri),
        "sat" | "saturday" => Ok(Weekday::Sat),
        "sun" | "sunday" => Ok(Weekday::Sun),
        // Names what is wrong, not the key: the caller has the key name.
        _ => Err("must be one of Mon, Tue, Wed, Thu, Fri, Sat, Sun, or 'none'".to_string()),
    }
}

/// `[clock] timezone`, wrapping `chrono_tz::Tz`.
///
/// Hand-written so the error names an example (`e.g. Europe/Amsterdam`);
/// `chrono-tz`'s own `serde` feature says only "not a valid timezone".
#[derive(Debug, Clone, Copy)]
struct TimezoneName(Tz);

impl<'de> Deserialize<'de> for TimezoneName {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse::<Tz>()
            .map(TimezoneName)
            .map_err(|_| {
                serde::de::Error::custom("must be a valid IANA timezone (e.g. Europe/Amsterdam)")
            })
    }
}

/// `[tuning] balance_weekday`. `"none"`, `"off"` or `""` (case-insensitive,
/// trimmed) disable the periodic cell-balancing full charge; anything else
/// parses as a weekday via [`parse_weekday`].
#[derive(Debug, Clone, Copy)]
struct BalanceDay(Option<Weekday>);

impl<'de> Deserialize<'de> for BalanceDay {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if matches!(s.trim().to_ascii_lowercase().as_str(), "none" | "off" | "") {
            Ok(BalanceDay(None))
        } else {
            parse_weekday(&s)
                .map(|w| BalanceDay(Some(w)))
                .map_err(serde::de::Error::custom)
        }
    }
}

/// Consumes a parsed TOML table one key at a time; every accessor removes
/// the key it reads, so whatever remains is by construction unrecognised
/// and [`Taker::finish`] turns it into warnings. A wrong-typed *leaf* can
/// fall back to a default, but a wrong-typed *container* has nothing underneath it to
/// fall back to, so it must fail once, loudly, rather than warn-and-default many times
/// over.
struct Taker {
    root: toml::Table,
    /// Dotted paths of every table this reader walked into. `finish` needs it
    /// to tell an unknown key inside a known section (`tuning.mni_soc`) from a
    /// section the schema never mentions (`[extra_stuff]`, named once): once
    /// the known keys are drained both are just "a table with something left".
    known_tables: HashSet<String>,
    /// Warnings from `lenient` leaves whose value was present but the wrong
    /// shape. `finish` appends the unknown-key warnings to these and hands
    /// back one combined list, so a caller has to look in only one place.
    warnings: Vec<String>,
}

impl Taker {
    fn new(root: toml::Table) -> Self {
        Taker {
            root,
            known_tables: HashSet::new(),
            warnings: Vec::new(),
        }
    }

    /// Removes and returns the value at `path`, or `None` if any segment is
    /// absent. Descending through a present-but-not-a-table value is the one
    /// error every caller shares, so it is handled here rather than in each.
    fn take(&mut self, path: &str) -> Result<Option<toml::Value>, String> {
        let mut segments = path.split('.');
        let leaf = segments.next_back().expect("path is never empty");

        let mut table = &mut self.root;
        let mut prefix = String::new();
        for segment in segments {
            prefix = if prefix.is_empty() {
                segment.to_string()
            } else {
                format!("{prefix}.{segment}")
            };
            self.known_tables.insert(prefix.clone());

            match table.get_mut(segment) {
                None => return Ok(None),
                Some(toml::Value::Table(t)) => table = t,
                Some(v) => {
                    return Err(format!("{prefix} is not a table, found {}", v.type_str()));
                }
            }
        }
        Ok(table.remove(leaf))
    }

    /// A connection setting with no default: absent or the wrong type is
    /// fatal either way, so the only thing this adds over `take` is the
    /// error's wording.
    fn required<T: DeserializeOwned>(&mut self, path: &str) -> Result<T, String> {
        match self.take(path)? {
            None => Err(format!("{path} is required")),
            Some(v) => v.try_into::<T>().map_err(|e| format!("{path}: {e}")),
        }
    }

    /// A connection setting with a caller-applied default (e.g.
    /// `.unwrap_or(1883)`). Absence takes the default, but a value that is
    /// *present* and the wrong type is still fatal: `port = "1883"` is a
    /// typo worth stopping for, not a knob worth guessing past.
    fn optional<T: DeserializeOwned>(&mut self, path: &str) -> Result<Option<T>, String> {
        match self.take(path)? {
            None => Ok(None),
            Some(v) => v
                .try_into::<T>()
                .map(Some)
                .map_err(|e| format!("{path}: {e}")),
        }
    }

    /// A tuning knob: absent or wrong-shaped, `default` is used and the
    /// caller finds out via the returned warnings. Warning rather than
    /// failing is deliberate: `Config` is read at startup and systemd
    /// restarts a failed unit, so a strict parse would restart-loop the daemon while
    /// the battery held its last command.
    fn lenient<T: DeserializeOwned + std::fmt::Debug>(
        &mut self,
        path: &str,
        default: T,
    ) -> Result<T, String> {
        match self.take(path)? {
            None => Ok(default),
            Some(v) => match v.try_into::<T>() {
                Ok(v) => Ok(v),
                Err(e) => {
                    // `toml`'s errors carry a multi-line span, which reads
                    // badly inside a one-line warning and worse in a systemd
                    // journal that splits on newlines. The first line is the
                    // part that names what was wrong.
                    let reason = e.to_string();
                    let reason = reason.lines().next().unwrap_or("invalid").trim();
                    self.warnings
                        .push(format!("{path} ignored ({reason}); keeping {default:?}"));
                    Ok(default)
                }
            },
        }
    }

    /// Whether a top-level table is present, without removing anything from
    /// it, checked *before* any field in it is read. `mqtt`, `shelly` and
    /// `meter` need this: their presence, not a flag inside them, selects a
    /// backend, and `known_tables` (which only records tables walked *into*) can't
    /// answer that for an absent one. A present-but-not-a-table key is still fatal.
    fn has_table(&self, name: &str) -> Result<bool, String> {
        // A dotted name (`prices.dynamic`) walks down through its parents; a
        // parent that is absent or not a table means the leaf is absent too,
        // since the parent's own shape is the caller's to validate.
        let mut table = &self.root;
        let mut segments = name.split('.').peekable();
        while let Some(segment) = segments.next() {
            match table.get(segment) {
                None => return Ok(false),
                Some(toml::Value::Table(t)) => table = t,
                Some(v) if segments.peek().is_none() => {
                    return Err(format!("{name} is not a table, found {}", v.type_str()));
                }
                Some(_) => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Turns whatever is left after every known key is taken into one
    /// warning per surviving leaf, alongside every warning `lenient` already
    /// collected. A table walked into recurses, naming a leftover key inside
    /// it (`tuning.mni_soc`); an untouched table is named once at its own path, and a
    /// fully-drained known table warns about nothing.
    fn finish(self) -> Vec<String> {
        fn walk(
            table: toml::Table,
            known_tables: &HashSet<String>,
            prefix: &str,
            warnings: &mut Vec<String>,
        ) {
            for (key, value) in table {
                let path = if prefix.is_empty() {
                    key
                } else {
                    format!("{prefix}.{key}")
                };
                match value {
                    toml::Value::Table(t) if known_tables.contains(&path) => {
                        walk(t, known_tables, &path, warnings);
                    }
                    _ => warnings.push(format!("unknown key `{path}`; ignored")),
                }
            }
        }

        let Taker {
            root,
            known_tables,
            mut warnings,
        } = self;
        walk(root, &known_tables, "", &mut warnings);
        warnings
    }
}

/// A single battery, as `[[device]]` describes it. `registry::from_config` is
/// the only place this becomes a [`crate::registry::Battery`]. Two kinds exist,
/// and the array is checked for exactly one entry (see [`take_device`]).
#[derive(Debug, Clone, PartialEq)]
pub enum DeviceConfig {
    Zendure {
        ip: String,
        sn: String,
        poll_interval: Duration,
    },
    /// `simulation::VirtualBattery`'s constructor, minus the rated
    /// [`crate::device::BatterySpec`]: a virtual device always simulates the
    /// one model this crate knows (`AC2400_PLUS`), the same way `Zendure`
    /// never lets a config file pick a rating — hardware rating is a fact, not a
    /// setting.
    Virtual {
        id: String,
        packs: Vec<WattHours>,
        soc: Soc,
        charge_efficiency: Efficiency,
        discharge_efficiency: Efficiency,
        poll_interval: Duration,
    },
}

impl DeviceConfig {
    /// What `run.rs`'s startup log line calls this box: the identity it will
    /// carry in the world, before `registry::from_config` has built anything.
    pub fn identity(&self) -> &str {
        match self {
            DeviceConfig::Zendure { sn, .. } => sn,
            DeviceConfig::Virtual { id, .. } => id,
        }
    }

    /// How often `run.rs`'s poll timer fires.
    pub fn poll_interval(&self) -> Duration {
        match self {
            DeviceConfig::Zendure { poll_interval, .. } => *poll_interval,
            DeviceConfig::Virtual { poll_interval, .. } => *poll_interval,
        }
    }
}

/// `[mqtt]`, present or not. Presence, not a flag inside it, is what selects
/// the broker backend — see `Taker::has_table`'s doc comment — so this is an
/// `Option<MqttConfig>` on `Config` rather than a `connected: bool` next to a
/// host string that means nothing when it is `false`.
#[derive(Clone, PartialEq)]
pub struct MqttConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub client_id: String,
}

/// Hand-written for the reason `Config`'s own `Debug` is: a derived one would
/// print `password` as `Some("hunter2")`, and this struct rides inside
/// `Config`'s `Debug` output through its `mqtt` field.
impl std::fmt::Debug for MqttConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MqttConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("client_id", &self.client_id)
            .finish()
    }
}

/// `[shelly]`, present or not. Required when [`MeterConfig::Shelly`] is in
/// effect (the default), optional when the meter is synthetic — a synthetic
/// house has no Shelly to configure.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellyConfig {
    pub ip: String,
    pub solar_phase: SolarPhase,
}

/// `[web]`, present or not. Presence selects whether the live dashboard
/// server runs at all, the same rule [`MqttConfig`] follows — a deployment
/// that never adds `[web]` gets no HTTP listener.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WebConfig {
    pub bind_address: std::net::IpAddr,
    pub port: u16,
}

/// `[prediction]`, present or not — same presence-gates-the-feature rule
/// `[mqtt]`/`[web]`/`[shelly]` already follow: no table means no forecast
/// poller runs at all. `kind` selects the backend the same way `meter.kind`
/// selects [`MeterConfig::Shelly`] vs `::Synthetic`.
#[derive(Clone, PartialEq)]
pub enum PredictionConfig {
    Solcast {
        api_key: String,
        site_east: String,
        site_west: String,
        state_path: PathBuf,
        poll_times: Vec<TimeOfDay>,
    },
    Simulated {
        state_path: PathBuf,
        poll_times: Vec<TimeOfDay>,
    },
}

/// Hand-written for the reason `Config`'s own `Debug` is: a derived one would
/// print `api_key` in plain text, and `--check` exists precisely to print a
/// `Config` on the terminal.
impl std::fmt::Debug for PredictionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PredictionConfig::Solcast {
                site_east,
                site_west,
                state_path,
                poll_times,
                ..
            } => f
                .debug_struct("Solcast")
                .field("api_key", &"<redacted>")
                .field("site_east", site_east)
                .field("site_west", site_west)
                .field("state_path", state_path)
                .field("poll_times", poll_times)
                .finish(),
            PredictionConfig::Simulated {
                state_path,
                poll_times,
            } => f
                .debug_struct("Simulated")
                .field("state_path", state_path)
                .field("poll_times", poll_times)
                .finish(),
        }
    }
}

impl PredictionConfig {
    /// Where the poller's daily budget and last cached series live —
    /// `run.rs`'s only use of this without matching on the backend itself.
    pub fn state_path(&self) -> &PathBuf {
        match self {
            PredictionConfig::Solcast { state_path, .. } => state_path,
            PredictionConfig::Simulated { state_path, .. } => state_path,
        }
    }

    /// The configured poll anchors, shared by every backend.
    pub fn poll_times(&self) -> &[TimeOfDay] {
        match self {
            PredictionConfig::Solcast { poll_times, .. } => poll_times,
            PredictionConfig::Simulated { poll_times, .. } => poll_times,
        }
    }
}

/// Which wholesale feed `[prices]` reads, selected by `prices.kind` the same
/// way `prediction.kind` selects its backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceKind {
    EnergyZero,
    Simulated,
}

/// `[prices.dynamic]`: what a dynamic contract adds to the wholesale price to
/// reach the consumer rate. Every field is required: a missing one would
/// silently price energy wrong, and money is not a knob to default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DynamicTariff {
    /// Supplier surcharge on imported energy, excl. VAT.
    pub markup: CentsPerKwh,
    /// Energy tax per kWh, excl. VAT. Changes every January, so the
    /// configured value has to be re-checked yearly.
    pub energy_tax: CentsPerKwh,
    /// Deducted from the wholesale price on exported energy, excl. VAT.
    pub export_markup: CentsPerKwh,
    pub vat: Percent,
}

impl DynamicTariff {
    /// What the contract charges per imported kWh: VAT applies to the whole
    /// sum, surcharges included, as on the invoice.
    pub fn import_price(&self, wholesale: CentsPerKwh) -> CentsPerKwh {
        (wholesale + self.markup + self.energy_tax).with_vat(self.vat)
    }

    /// What the contract credits per exported kWh. VAT-free: a household is
    /// not a VAT-registered seller, so nothing is added on the way out.
    pub fn export_price(&self, wholesale: CentsPerKwh) -> CentsPerKwh {
        wholesale - self.export_markup
    }
}

/// `[prices.fixed]`: a flat contract, already VAT-inclusive.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FixedTariff {
    pub import: CentsPerKwh,
    pub export: CentsPerKwh,
}

/// `[prices]`, present or not — same presence-gates-the-feature rule
/// `[prediction]` follows. A struct rather than an enum like
/// [`PredictionConfig`]: no backend has fields of its own (EnergyZero needs no
/// key), so only `kind` varies.
#[derive(Debug, Clone, PartialEq)]
pub struct PricesConfig {
    pub kind: PriceKind,
    pub poll_times: Vec<TimeOfDay>,
    /// How many past days the first fetch reaches back for.
    pub backfill_days: BackfillDays,
    pub dynamic: Option<DynamicTariff>,
    pub fixed: Option<FixedTariff>,
}

pub const DEFAULT_PRICES_BACKFILL_DAYS: BackfillDays = BackfillDays::new(60);

/// EnergyZero publishes day-ahead prices in the early afternoon, so the
/// afternoon anchors catch tomorrow's; the small-hours one catches a late
/// revision for the day just started.
pub fn default_price_poll_times() -> Vec<TimeOfDay> {
    [(0, 5), (15, 0), (17, 0)]
        .into_iter()
        .map(|(h, m)| TimeOfDay::new(h, m).expect("default price poll time is valid"))
        .collect()
}

/// `[car_battery]`, present or not — same presence-gates-the-feature rule
/// `[mqtt]`/`[web]`/`[prediction]` already follow: no table means no
/// car-battery poller runs and the dashboard's EV card stays a placeholder.
/// `kind` selects the backend the same way `prediction.kind` does.
#[derive(Clone, PartialEq)]
pub enum CarBatteryConfig {
    VwPortal {
        email: String,
        password: String,
        /// Required rather than auto-discovered from the account: this
        /// integration skips the portal's vehicle-listing/relation endpoints
        /// entirely, since the user already knows their one VIN.
        vin: String,
        country: String,
        language: String,
        poll_interval: Duration,
    },
    Simulated {
        poll_interval: Duration,
    },
}

/// Hand-written for the reason `PredictionConfig`'s own `Debug` is: a derived
/// one would print `password` (and `email`, an account identifier) in plain
/// text, and `--check` exists precisely to print a `Config` on the terminal.
impl std::fmt::Debug for CarBatteryConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CarBatteryConfig::VwPortal {
                vin,
                country,
                language,
                poll_interval,
                ..
            } => f
                .debug_struct("VwPortal")
                .field("email", &"<redacted>")
                .field("password", &"<redacted>")
                .field("vin", vin)
                .field("country", country)
                .field("language", language)
                .field("poll_interval", poll_interval)
                .finish(),
            CarBatteryConfig::Simulated { poll_interval } => f
                .debug_struct("Simulated")
                .field("poll_interval", poll_interval)
                .finish(),
        }
    }
}

impl CarBatteryConfig {
    pub fn poll_interval(&self) -> Duration {
        match self {
            CarBatteryConfig::VwPortal { poll_interval, .. } => *poll_interval,
            CarBatteryConfig::Simulated { poll_interval } => *poll_interval,
        }
    }
}

/// `[charger]`, present or not: no table means no charger is sampled and
/// nothing about a run changes. `kind` selects the adapter the same way
/// `car_battery.kind` does.
#[derive(Debug, Clone, PartialEq)]
pub struct ChargerConfig {
    /// The charger's key in the world and the journal, distinct from the
    /// battery's.
    pub id: DeviceId,
    pub kind: ChargerKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChargerKind {
    /// A car on a daily schedule, for a run with a synthetic meter; see
    /// `charger::simulated`.
    Simulated {
        plug_in: TimeOfDay,
        unplug: TimeOfDay,
        current: MilliAmps,
        phases: PhaseMode,
        session_target: WattHours,
    },
    /// A Vestel EVC04 read over Modbus TCP; see `charger::vestel`.
    Vestel {
        host: String,
        port: u16,
        /// 255 on every EVC04 documented so far.
        unit_id: u8,
    },
}

/// Which meter feeds the engine its grid readings. Defaults to `Shelly`,
/// selected by leaving `[meter]` out. `Synthetic` lets a laptop with no
/// broker feed the engine — see `source::synthetic` for why the battery's own flow must
/// feed back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MeterConfig {
    Shelly,
    Synthetic { base_load: Watts, solar_peak: Watts },
}

/// Pulls the required `[[device]]` array out of the root table before
/// `Taker` ever sees it: an array of tables doesn't fit the dotted-path
/// model, and a missing or wrong-typed field here is fatal — an unreachable
/// device is "cannot talk at all", not "decides slightly differently". Exactly
/// one entry, `kind = "zendure"` or `"virtual"`.
fn take_device(root: &mut toml::Table) -> Result<(DeviceConfig, Vec<String>), String> {
    let mut warnings = Vec::new();
    let value = root
        .remove("device")
        .ok_or_else(|| "device is required (at least one [[device]] entry)".to_string())?;

    let entries = match value {
        toml::Value::Array(entries) => entries,
        other => {
            return Err(format!(
                "device must be an array of tables ([[device]]), found {}",
                other.type_str()
            ));
        }
    };

    if entries.len() != 1 {
        return Err(format!(
            "expected exactly one [[device]] entry, found {}",
            entries.len()
        ));
    }

    let mut table = match entries.into_iter().next().expect("checked len == 1") {
        toml::Value::Table(t) => t,
        other => {
            return Err(format!(
                "[[device]] entries must be tables, found {}",
                other.type_str()
            ));
        }
    };

    let kind = take_device_field(&mut table, "kind")?;
    let device = match kind.as_str() {
        "zendure" => {
            let ip = take_device_field(&mut table, "ip")?;
            let sn = take_device_field(&mut table, "sn")?;
            let poll_interval =
                take_zendure_poll_interval(&mut table, "poll_interval_secs", &mut warnings)?;
            DeviceConfig::Zendure {
                ip,
                sn,
                poll_interval,
            }
        }
        "virtual" => {
            let id = take_device_field(&mut table, "id")?;
            let packs = take_device_packs(&mut table, "packs")?;
            let soc = take_device_soc(&mut table, "soc")?;
            let charge_efficiency = take_device_f64(&mut table, "charge_efficiency")?;
            let discharge_efficiency = take_device_f64(&mut table, "discharge_efficiency")?;
            let poll_interval = take_virtual_poll_interval(&mut table, "poll_interval_secs")?;
            DeviceConfig::Virtual {
                id,
                packs,
                soc,
                charge_efficiency: Efficiency::new(charge_efficiency),
                discharge_efficiency: Efficiency::new(discharge_efficiency),
                poll_interval,
            }
        }
        other => {
            return Err(format!(
                "device.kind must be \"zendure\" or \"virtual\", found {other:?}"
            ));
        }
    };

    if let Some(key) = table.keys().next() {
        return Err(format!("device.{key} is not a recognised field"));
    }

    Ok((device, warnings))
}

fn take_zendure_poll_interval(
    table: &mut toml::Table,
    key: &str,
    warnings: &mut Vec<String>,
) -> Result<Duration, String> {
    let secs = take_device_secs(table, key)?;
    let configured = Duration::from_secs(secs);

    if configured < POLL_INTERVAL_FLOOR {
        let floor = POLL_INTERVAL_FLOOR.as_secs();
        warnings.push(format!(
            "device.{key} = {secs} is below the device's {floor} s refresh; polling every {floor} s instead"
        ));
        return Ok(POLL_INTERVAL_FLOOR);
    }

    Ok(configured)
}

/// How many scan rounds must fit inside the blind window. A healthy source is
/// one tick old when a tick reads it, so a window at or under the tick stands
/// the fleet down forever with every source answering.
const MIN_BLIND_ROUNDS: u32 = 3;

/// The failsafe window, never short enough to fire on a source that is
/// answering. Warns and raises rather than rejecting, the policy every
/// `[tuning]` key follows — and `--check` promotes the warning to a failure, so
/// a rendered config still fails its deploy.
fn take_mqtt_timeout(
    taker: &mut Taker,
    tick: Duration,
    warnings: &mut Vec<String>,
) -> Result<Duration, String> {
    let configured = Duration::from_secs(taker.lenient::<u64>("tuning.mqtt_timeout_secs", 60)?);
    let floor = tick * MIN_BLIND_ROUNDS;

    if configured <= floor {
        warnings.push(format!(
            "tuning.mqtt_timeout_secs = {} is not more than {MIN_BLIND_ROUNDS} scan rounds of \
             {} s; standing down after {} s instead",
            configured.as_secs(),
            tick.as_secs(),
            floor.as_secs(),
        ));
        return Ok(floor);
    }

    Ok(configured)
}

/// `K` for the velocity-form law. 50%, chosen empirically against
/// `scenario_tests.rs`: unity (100%) oscillates under a matched-age steady
/// load (integrating the full error again each tick, before the previous
/// tick's correction has been felt, rings rather than settling), while 40-60%
/// all converge cleanly — 50 sits in the middle of that band, not at either
/// edge of it. Zero would freeze `commanded_power` outright — no error term
/// would ever move it — so, like every `[tuning]` key, an unsafe value warns
/// and falls back rather than failing startup.
const DEFAULT_GAIN: Gain = Gain::new(50);

fn take_gain(taker: &mut Taker, warnings: &mut Vec<String>) -> Result<Gain, String> {
    let configured = taker.lenient::<Gain>("tuning.gain", DEFAULT_GAIN)?;

    if configured == Gain::new(0) {
        warnings.push(format!(
            "tuning.gain = 0 would freeze the control loop's own accumulator; using \
             {DEFAULT_GAIN} instead",
        ));
        return Ok(DEFAULT_GAIN);
    }

    Ok(configured)
}

/// A slew limit of 0 W would mean the accumulator can never move at all —
/// the same failure shape as a zero gain, just reached from the other knob.
const DEFAULT_SLEW_LIMIT: SlewLimit = SlewLimit::new(400);

fn take_slew_limit(taker: &mut Taker, warnings: &mut Vec<String>) -> Result<SlewLimit, String> {
    let configured = taker.lenient::<SlewLimit>("tuning.slew_limit", DEFAULT_SLEW_LIMIT)?;

    if configured == SlewLimit::new(0) {
        warnings.push(format!(
            "tuning.slew_limit = 0 W would freeze the control loop's own accumulator; using \
             {DEFAULT_SLEW_LIMIT} instead",
        ));
        return Ok(DEFAULT_SLEW_LIMIT);
    }

    Ok(configured)
}

/// A threshold at or below 0 W leaves the band with no width. Warns and takes
/// the default, the policy every `[tuning]` key follows.
fn take_discharge_start_threshold(
    taker: &mut Taker,
    warnings: &mut Vec<String>,
) -> Result<GridPower, String> {
    let configured = taker.lenient::<GridPower>(
        "tuning.discharge_start_threshold",
        DEFAULT_DISCHARGE_START_THRESHOLD,
    )?;

    if configured <= GridPower::ZERO {
        warnings.push(format!(
            "tuning.discharge_start_threshold = {configured} leaves no band above the 0 W \
             discharge stops at; using {DEFAULT_DISCHARGE_START_THRESHOLD} instead",
        ));
        return Ok(DEFAULT_DISCHARGE_START_THRESHOLD);
    }

    Ok(configured)
}

/// [`POLL_INTERVAL_FLOOR`] is the Zendure firmware's report-refresh rate, so it
/// says nothing about a simulator and is not applied here. Zero is refused
/// because `tokio::time::interval` panics on it.
fn take_virtual_poll_interval(table: &mut toml::Table, key: &str) -> Result<Duration, String> {
    let Some(secs) = take_optional_device_secs(table, key)? else {
        return Ok(DEFAULT_VIRTUAL_POLL_INTERVAL);
    };

    if secs == 0 {
        return Err(format!("device.{key} must be at least 1, found 0"));
    }

    Ok(Duration::from_secs(secs))
}

fn take_device_field(table: &mut toml::Table, key: &str) -> Result<String, String> {
    match table.remove(key) {
        None => Err(format!("device.{key} is required")),
        Some(toml::Value::String(s)) => Ok(s),
        Some(v) => Err(format!(
            "device.{key} must be a string, found {}",
            v.type_str()
        )),
    }
}

fn take_device_secs(table: &mut toml::Table, key: &str) -> Result<u64, String> {
    take_optional_device_secs(table, key)?.ok_or_else(|| format!("device.{key} is required"))
}

fn take_optional_device_secs(table: &mut toml::Table, key: &str) -> Result<Option<u64>, String> {
    match table.remove(key) {
        None => Ok(None),
        Some(toml::Value::Integer(n)) => u64::try_from(n)
            .map(Some)
            .map_err(|_| format!("device.{key} must be a non-negative integer, found {n}")),
        Some(v) => Err(format!(
            "device.{key} must be an integer, found {}",
            v.type_str()
        )),
    }
}

/// A whole, non-negative percentage: `device.soc` on a `[[device]] kind =
/// "virtual"` entry. `Soc::new` does the clamping every other reader of a
/// percentage in this file already goes through.
fn take_device_soc(table: &mut toml::Table, key: &str) -> Result<Soc, String> {
    match table.remove(key) {
        None => Err(format!("device.{key} is required")),
        Some(toml::Value::Integer(n)) => u32::try_from(n)
            .map(Soc::new)
            .map_err(|_| format!("device.{key} must be a non-negative integer, found {n}")),
        Some(v) => Err(format!(
            "device.{key} must be an integer, found {}",
            v.type_str()
        )),
    }
}

/// A bare `f64`, for `device.charge_efficiency` / `device.discharge_efficiency`
/// — TOML distinguishes integers from floats, and a person writing `95` rather
/// than `95.0` must not be met with a fatal type error over a distinction they
/// had no reason to think mattered.
fn take_device_f64(table: &mut toml::Table, key: &str) -> Result<f64, String> {
    match table.remove(key) {
        None => Err(format!("device.{key} is required")),
        Some(toml::Value::Float(f)) => Ok(f),
        Some(toml::Value::Integer(n)) => Ok(n as f64),
        Some(v) => Err(format!(
            "device.{key} must be a number, found {}",
            v.type_str()
        )),
    }
}

/// `device.packs` on a virtual device: the capacity of each connected pack,
/// in watt-hours. An array rather than a single total, mirroring
/// `VirtualBattery`'s own field — see its doc comment for why a heterogeneous
/// fleet is the reason this is a list at all.
fn take_device_packs(table: &mut toml::Table, key: &str) -> Result<Vec<WattHours>, String> {
    match table.remove(key) {
        None => Err(format!("device.{key} is required")),
        Some(toml::Value::Array(items)) => items
            .into_iter()
            .map(|v| match v {
                toml::Value::Integer(n) => Ok(WattHours(n as f64)),
                toml::Value::Float(f) => Ok(WattHours(f)),
                other => Err(format!(
                    "device.{key} entries must be numbers, found {}",
                    other.type_str()
                )),
            })
            .collect(),
        Some(v) => Err(format!(
            "device.{key} must be an array, found {}",
            v.type_str()
        )),
    }
}

/// `[charger]`, if present. Same presence-gates-the-feature rule as
/// `[car_battery]`; the simulated car's knobs are lenient, but the two
/// relationships to other tables are fatal, as is anything that leaves a
/// Vestel unaddressable or a simulated car never plugged in.
fn take_charger(
    taker: &mut Taker,
    device: &DeviceConfig,
    meter: &MeterConfig,
    warnings: &mut Vec<String>,
) -> Result<Option<ChargerConfig>, String> {
    if !taker.has_table("charger")? {
        return Ok(None);
    }

    let kind = taker.required::<String>("charger.kind")?;
    let id = DeviceId::new(taker.lenient::<String>("charger.id", "charger".to_string())?);
    if id.as_str() == device.identity() {
        return Err(format!(
            "charger.id {:?} is the battery's id too — each device needs its own key in the \
             world and the journal",
            id.as_str()
        ));
    }

    let kind = match kind.as_str() {
        "simulated" => {
            // A simulated car drawing on a real meter would hold a real
            // battery to a load that does not exist.
            if !matches!(meter, MeterConfig::Synthetic { .. }) {
                return Err(
                    "charger kind = \"simulated\" requires [meter] kind = \"synthetic\""
                        .to_string(),
                );
            }
            let phases = taker.lenient::<u8>("charger.phases", 3)?;
            let phases = PhaseMode::try_from(phases).unwrap_or_else(|e| {
                warnings.push(format!("charger.phases ignored ({e}); keeping 3"));
                PhaseMode::Three
            });
            let plug_in = taker.lenient("charger.plug_in", default_time(18, 0))?;
            let unplug = taker.lenient("charger.unplug", default_time(7, 0))?;
            if plug_in == unplug {
                return Err(format!(
                    "charger.plug_in and charger.unplug are both {plug_in} — the car would \
                     never be plugged in"
                ));
            }
            ChargerKind::Simulated {
                plug_in,
                unplug,
                current: MilliAmps::from_whole_amps(
                    taker.lenient::<u32>("charger.current_amps", 16)?,
                ),
                phases,
                session_target: taker.lenient("charger.session_target", WattHours(20_000.0))?,
            }
        }
        "vestel" => {
            let host = vestel_host(taker.required("charger.host")?)?;
            let port = taker.optional::<u16>("charger.port")?.unwrap_or(502);
            if port == 0 {
                return Err("charger.port must be a TCP port, found 0".to_string());
            }
            ChargerKind::Vestel {
                host,
                port,
                unit_id: taker.optional("charger.unit_id")?.unwrap_or(255),
            }
        }
        other => {
            return Err(format!(
                "charger.kind must be \"vestel\" or \"simulated\", found {other:?}"
            ));
        }
    };

    Ok(Some(ChargerConfig { id, kind }))
}

/// A bare IPv6 address has two or more colons, so only one colon, or a
/// bracketed address with a port, is read as a port typed into the host.
fn vestel_host(host: String) -> Result<String, String> {
    let host = host.trim().to_string();
    if host.is_empty() {
        return Err("charger.host is empty".to_string());
    }
    if host.matches(':').count() == 1 || host.parse::<std::net::SocketAddr>().is_ok() {
        return Err(format!(
            "charger.host {host:?} carries a port — set the address alone and put the port \
             in charger.port"
        ));
    }
    Ok(host)
}

fn default_time(hour: u32, minute: u32) -> TimeOfDay {
    TimeOfDay::new(hour, minute).expect("a default time of day is valid")
}

#[cfg_attr(test, derive(PartialEq))]
pub struct Config {
    /// `None` when `[mqtt]` is absent from the file — brokerless, per
    /// `run.rs`'s choice of a [`crate::publish::NullPublisher`] in that case.
    /// It is the table's *presence* that selects the backend, not a flag
    /// inside it: see `Taker::has_table`'s doc comment.
    pub mqtt: Option<MqttConfig>,
    pub device: DeviceConfig,
    /// `None` when `[shelly]` is absent — only possible when
    /// [`MeterConfig::Synthetic`] is in effect; `from_toml_str` refuses a
    /// [`MeterConfig::Shelly`] with no `[shelly]` to configure it.
    pub shelly: Option<ShellyConfig>,
    /// Which meter feeds the engine. Defaults to `Shelly` when `[meter]` is
    /// absent, matching every config written before this field existed.
    pub meter: MeterConfig,
    /// `None` when `[web]` is absent — no live dashboard server runs.
    pub web: Option<WebConfig>,
    /// `None` when `[prediction]` is absent — no forecast poller runs, and
    /// the dashboard's forecast panel renders its empty state.
    pub prediction: Option<PredictionConfig>,
    /// `None` when `[prices]` is absent — nothing fetches or applies prices.
    pub prices: Option<PricesConfig>,
    /// `None` when `[car_battery]` is absent — no car-battery poller runs,
    /// and the dashboard's EV card stays a placeholder.
    pub car_battery: Option<CarBatteryConfig>,
    /// `None` when `[charger]` is absent — no charger is sampled.
    pub charger: Option<ChargerConfig>,
    pub ha_publish_prefix: String,
    /// Safety margin subtracted from charge power to avoid grid import
    pub charge_margin: PowerMargin,
    /// Safety margin subtracted from discharge power
    pub discharge_margin: PowerMargin,
    /// Below this, a fresh charge adjustment is dropped rather than committed
    /// — the meter's own noise floor, distinct from `charge_margin` above
    pub charge_deadband: PowerMargin,
    /// Below this, a fresh discharge adjustment is dropped rather than committed
    pub discharge_deadband: PowerMargin,
    /// `K`, the velocity-form law's proportional gain. Symmetric across
    /// charge and discharge.
    pub gain: Gain,
    /// Max change in commanded power per decision, and the anti-windup rail's
    /// width. Symmetric across charge and discharge.
    pub slew_limit: SlewLimit,
    /// Grid power below this triggers charging (negative = exporting)
    pub charge_start_threshold: GridPower,
    /// Grid power above this triggers discharging (positive = importing)
    pub discharge_start_threshold: GridPower,
    /// Minimum time before charge↔discharge toggle
    pub min_mode_duration: Duration,
    /// Minimum time between decisions (API protection)
    pub min_decision_interval: Duration,
    /// Idle duration before entering standby
    pub idle_timeout: Duration,
    /// Warn when daily cycle count reaches this threshold
    pub cycle_warn_threshold: u32,
    /// Minimum SOC before discharge is blocked (default 30)
    pub min_soc: Soc,
    /// Grid charge rate while SOC is below `min_soc`. 0 disables (default).
    pub floor_charge_power: FloorChargePower,
    /// Maximum SOC before charging is blocked (default 100)
    pub max_soc: Soc,
    /// Weekday on which `max_soc` is raised to 100% for a periodic cell-balancing
    /// full charge. `None` disables the override (default: Monday).
    pub balance_weekday: Option<Weekday>,
    /// Solar inverter export on the Shelly's solar phase at or above which discharge is
    /// skipped, for loads the controller can't see (a granny charger), so they
    /// pull from grid+solar instead of draining the home battery. 0 disables
    /// the guard (default).
    pub solar_discharge_block_threshold: SolarPower,
    /// A fresh `[charger]` reading drawing at least this holds discharge, so
    /// the car isn't charged out of the home battery. 0 disables the guard.
    pub charger_discharge_block_threshold: ChargerDraw,
    /// Minimum idle duration before discharge is allowed (prevents charge→discharge
    /// oscillation)
    pub min_idle_before_discharge: Duration,
    /// IANA timezone (e.g. Europe/Amsterdam)
    pub timezone: Tz,
    /// Time without MQTT updates before forcing idle (safety failsafe)
    pub mqtt_timeout: Duration,
    /// SQLite journal of events and decisions.
    pub journal_path: PathBuf,
    /// How long journal rows are kept. The only thing bounding the file.
    pub journal_retention_days: RetentionDays,
    /// Where the rolling RTE window is persisted.
    pub rte_state_path: PathBuf,
    /// `tracing_subscriber::EnvFilter` string, e.g. `"zendure=info"`.
    ///
    /// `RUST_LOG` overrides this at the point the subscriber is built — an
    /// operator's `systemctl edit` override, not configuration this file
    /// owns — so `from_toml_str` never reads it.
    pub log_filter: String,
}

/// Hand-written rather than derived: a derived `Debug` would print
/// `mqtt_password` as `Some("hunter2")`, and `--check` exists
/// precisely to print a `Config` on the terminal. A broker credential has no
/// business being one log line away from a support paste.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("mqtt", &self.mqtt)
            .field("device", &self.device)
            .field("shelly", &self.shelly)
            .field("meter", &self.meter)
            .field("web", &self.web)
            .field("prediction", &self.prediction)
            .field("prices", &self.prices)
            .field("car_battery", &self.car_battery)
            .field("charger", &self.charger)
            .field("ha_publish_prefix", &self.ha_publish_prefix)
            .field("charge_margin", &self.charge_margin)
            .field("discharge_margin", &self.discharge_margin)
            .field("charge_deadband", &self.charge_deadband)
            .field("discharge_deadband", &self.discharge_deadband)
            .field("gain", &self.gain)
            .field("slew_limit", &self.slew_limit)
            .field("charge_start_threshold", &self.charge_start_threshold)
            .field("discharge_start_threshold", &self.discharge_start_threshold)
            .field("min_mode_duration", &self.min_mode_duration)
            .field("min_decision_interval", &self.min_decision_interval)
            .field("idle_timeout", &self.idle_timeout)
            .field("cycle_warn_threshold", &self.cycle_warn_threshold)
            .field("min_soc", &self.min_soc)
            .field("floor_charge_power", &self.floor_charge_power)
            .field("max_soc", &self.max_soc)
            .field("balance_weekday", &self.balance_weekday)
            .field(
                "solar_discharge_block_threshold",
                &self.solar_discharge_block_threshold,
            )
            .field(
                "charger_discharge_block_threshold",
                &self.charger_discharge_block_threshold,
            )
            .field("min_idle_before_discharge", &self.min_idle_before_discharge)
            .field("timezone", &self.timezone)
            .field("mqtt_timeout", &self.mqtt_timeout)
            .field("journal_path", &self.journal_path)
            .field("journal_retention_days", &self.journal_retention_days)
            .field("rte_state_path", &self.rte_state_path)
            .field("log_filter", &self.log_filter)
            .finish()
    }
}

/// The decision-relevant half of [`Config`], recorded once per session so a
/// replay knows the tuning that produced it. Connection settings are
/// excluded to keep a fixture hermetic; durations are whole seconds rather
/// than `Duration`'s own `{"secs":_,"nanos":_}` serde. These field names match
/// `config.example.toml`'s `[tuning]` table verbatim, checked equal by a test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionConfig {
    pub charge_margin: PowerMargin,
    pub discharge_margin: PowerMargin,
    /// Defaulted so a session row journalled before this field existed still
    /// decodes — `export`/`analyze`/replay read arbitrary historical ranges,
    /// which cross sessions older than any given build.
    #[serde(default)]
    pub charge_deadband: PowerMargin,
    #[serde(default)]
    pub discharge_deadband: PowerMargin,
    /// Defaulted to unity (100%) for a session row journalled before `K`
    /// existed: the pre-A3 absolute-form law applied no gain at all, and
    /// unity is the velocity-form value that comes closest to reproducing
    /// that. Deliberately not a derived `Default` (which would be 0% and
    /// freeze the accumulator outright) — the two zero values in this pair
    /// mean opposite things, so both get named functions instead.
    #[serde(default = "unity_gain")]
    pub gain: Gain,
    /// Defaulted to effectively unbounded for the same reason: a pre-A3 row
    /// never had a slew limit, and 0 W would mean the opposite of that.
    #[serde(default = "unbounded_slew_limit")]
    pub slew_limit: SlewLimit,
    pub charge_start_threshold: GridPower,
    pub discharge_start_threshold: GridPower,
    pub min_mode_duration_secs: u64,
    pub min_decision_interval_secs: u64,
    pub idle_timeout_secs: u64,
    pub min_idle_before_discharge_secs: u64,
    pub cycle_warn_threshold: u32,
    pub min_soc: Soc,
    /// Defaulted to off for a session row journalled before floor charging
    /// existed: that build never charged from the grid, and replay must
    /// decide as it did.
    #[serde(default)]
    pub floor_charge_power: FloorChargePower,
    pub max_soc: Soc,
    pub balance_weekday: Option<Weekday>,
    pub solar_discharge_block_threshold: SolarPower,
    /// Defaulted to off for a session row journalled before the guard
    /// existed: that build never held discharge for the car, and replay
    /// must decide as it did.
    #[serde(default)]
    pub charger_discharge_block_threshold: ChargerDraw,
    pub mqtt_timeout_secs: u64,
}

fn unity_gain() -> Gain {
    Gain::new(100)
}

fn unbounded_slew_limit() -> SlewLimit {
    SlewLimit::new(u32::MAX)
}

impl SessionConfig {
    /// The permissive tuning tests decide under: no decision-interval
    /// cooldown, generous margins, no balance day. Shared by
    /// `Controller::test_default` and any fixture needing `session.config`,
    /// so a replay runs the same knobs the recording did instead of two hand-written
    /// copies drifting apart and making `--verify` meaningless.
    #[cfg(test)]
    pub(crate) fn test_default() -> Self {
        Self {
            charge_margin: PowerMargin::new(50),
            discharge_margin: PowerMargin::new(5),
            charge_deadband: PowerMargin::new(25),
            discharge_deadband: PowerMargin::new(25),
            gain: unity_gain(),
            slew_limit: unbounded_slew_limit(),
            charge_start_threshold: GridPower(-100.0),
            discharge_start_threshold: DEFAULT_DISCHARGE_START_THRESHOLD,
            min_mode_duration_secs: 10,
            min_decision_interval_secs: 0,
            idle_timeout_secs: 5 * 60,
            min_idle_before_discharge_secs: 300,
            cycle_warn_threshold: 200,
            min_soc: Soc::new(10),
            floor_charge_power: FloorChargePower::OFF,
            max_soc: Soc::new(100),
            balance_weekday: None,
            solar_discharge_block_threshold: SolarPower::ZERO,
            charger_discharge_block_threshold: DEFAULT_CHARGER_DISCHARGE_BLOCK_THRESHOLD,
            mqtt_timeout_secs: 120,
        }
    }
}

impl Config {
    /// The tuning knobs, without anything that says how to reach a device.
    /// Destructures `self` exhaustively (no `..`) so a new `Config` field is
    /// a compile error here, not a knob silently missing from `config_json`.
    /// `timezone` is excluded because every journaled `Event` already carries a
    /// resolved `Clock`; solar phase is excluded via `shelly`.
    pub fn session(&self) -> SessionConfig {
        let Config {
            // Connection settings: how to reach things, not what to decide.
            mqtt: _,
            device: _,
            shelly: _,
            meter: _,
            web: _,
            prediction: _,
            prices: _,
            car_battery: _,
            charger: _,
            ha_publish_prefix: _,
            journal_path: _,
            journal_retention_days: _,
            rte_state_path: _,
            // A tracing filter, not a decision input.
            log_filter: _,
            // Resolved into every event before it is journaled.
            timezone: _,
            // The decision knobs.
            charge_margin,
            discharge_margin,
            charge_deadband,
            discharge_deadband,
            gain,
            slew_limit,
            charge_start_threshold,
            discharge_start_threshold,
            min_mode_duration,
            min_decision_interval,
            idle_timeout,
            cycle_warn_threshold,
            min_soc,
            floor_charge_power,
            max_soc,
            balance_weekday,
            solar_discharge_block_threshold,
            charger_discharge_block_threshold,
            min_idle_before_discharge,
            mqtt_timeout,
        } = self;

        SessionConfig {
            charge_margin: *charge_margin,
            discharge_margin: *discharge_margin,
            charge_deadband: *charge_deadband,
            discharge_deadband: *discharge_deadband,
            gain: *gain,
            slew_limit: *slew_limit,
            charge_start_threshold: *charge_start_threshold,
            discharge_start_threshold: *discharge_start_threshold,
            min_mode_duration_secs: min_mode_duration.as_secs(),
            min_decision_interval_secs: min_decision_interval.as_secs(),
            idle_timeout_secs: idle_timeout.as_secs(),
            min_idle_before_discharge_secs: min_idle_before_discharge.as_secs(),
            cycle_warn_threshold: *cycle_warn_threshold,
            min_soc: *min_soc,
            floor_charge_power: *floor_charge_power,
            max_soc: *max_soc,
            balance_weekday: *balance_weekday,
            solar_discharge_block_threshold: *solar_discharge_block_threshold,
            charger_discharge_block_threshold: *charger_discharge_block_threshold,
            mqtt_timeout_secs: mqtt_timeout.as_secs(),
        }
    }
}

impl Config {
    /// Parses a TOML configuration file: a missing/wrong-typed connection
    /// setting or anything about a device is fatal; a wrong-typed tuning
    /// knob, journal/logging setting, or unknown key warns and falls back
    /// to its default. Returns warnings instead of logging them, since this runs before
    /// the tracing subscriber exists; builds `Config` from an exhaustive struct literal
    /// (no `..Default::default()`), so a new field is a compile error.
    pub fn from_toml_str(text: &str) -> Result<(Config, Vec<String>), String> {
        let mut root = text.parse::<toml::Table>().map_err(|e| e.to_string())?;

        let (device, mut warnings) = take_device(&mut root)?;

        let mut taker = Taker::new(root);

        // Presence, not a field inside it, is what selects the broker
        // backend — see `Taker::has_table`'s doc comment. `run.rs` reads
        // `mqtt.is_none()` to decide whether to build a real `AsyncClient` at
        // all.
        let mqtt = if taker.has_table("mqtt")? {
            Some(MqttConfig {
                host: taker.required::<String>("mqtt.host")?,
                port: taker.optional::<u16>("mqtt.port")?.unwrap_or(1883),
                username: taker.optional::<String>("mqtt.username")?,
                password: taker.optional::<String>("mqtt.password")?,
                client_id: taker
                    .optional::<String>("mqtt.client_id")?
                    .unwrap_or_else(|| "zendure-controller".to_string()),
            })
        } else {
            None
        };

        let shelly = if taker.has_table("shelly")? {
            Some(ShellyConfig {
                ip: taker.required::<String>("shelly.ip")?,
                solar_phase: taker.lenient::<SolarPhase>("shelly.solar_phase", SolarPhase::A)?,
            })
        } else {
            None
        };

        // `[meter]` picks which source feeds the engine; absent means
        // `Shelly`. `[mqtt]`/`[shelly]` default to *absent* on absence,
        // while this defaults to a *variant*, since "no meter at all" is
        // never a coherent controller.
        let meter = if taker.has_table("meter")? {
            let kind = taker.required::<String>("meter.kind")?;
            match kind.as_str() {
                "shelly" => MeterConfig::Shelly,
                "synthetic" => MeterConfig::Synthetic {
                    base_load: taker.required::<Watts>("meter.base_load")?,
                    solar_peak: taker.required::<Watts>("meter.solar_peak")?,
                },
                other => {
                    return Err(format!(
                        "meter.kind must be \"shelly\" or \"synthetic\", found {other:?}"
                    ));
                }
            }
        } else {
            MeterConfig::Shelly
        };

        // Two coherence checks a per-field reader cannot express, because
        // each is a relationship *between* tables rather than a property of
        // one. Both fatal: getting either wrong means the controller cannot
        // talk to the thing it was just told to use.
        if matches!(meter, MeterConfig::Shelly) && shelly.is_none() {
            return Err(
                "meter is Shelly (the default) but [shelly] is absent — shelly.ip is \
                 required; add [shelly], or set [meter] kind = \"synthetic\""
                    .to_string(),
            );
        }
        if matches!(meter, MeterConfig::Synthetic { .. })
            && !matches!(device, DeviceConfig::Virtual { .. })
        {
            return Err(
                "meter kind = \"synthetic\" requires [[device]] kind = \"virtual\" — the \
                 synthetic meter feeds the battery's own simulated flow back into its reading, \
                 which only a virtual battery can supply"
                    .to_string(),
            );
        }

        // Presence, not a field inside it, selects whether the dashboard
        // server runs at all — the same rule `[mqtt]` follows.
        // `bind_address`/`port` are connection settings, read via `optional`:
        // present-and-wrong-type is fatal, absent takes the default.
        let web = if taker.has_table("web")? {
            Some(WebConfig {
                bind_address: taker
                    .optional::<std::net::IpAddr>("web.bind_address")?
                    .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1))),
                port: taker.optional::<u16>("web.port")?.unwrap_or(8080),
            })
        } else {
            None
        };

        // Presence, not a field inside it, selects whether the forecast
        // poller runs at all — the same rule `[mqtt]`/`[web]` follow. `kind`
        // then selects the backend, the same way `meter.kind` does.
        let prediction = if taker.has_table("prediction")? {
            let kind = taker.required::<String>("prediction.kind")?;
            let poll_times = taker.lenient::<Vec<TimeOfDay>>(
                "prediction.poll_times",
                crate::prediction::default_poll_times().to_vec(),
            )?;
            let state_path = taker.lenient::<PathBuf>(
                "prediction.state_path",
                PathBuf::from(DEFAULT_PREDICTION_STATE_PATH),
            )?;
            Some(match kind.as_str() {
                "solcast" => PredictionConfig::Solcast {
                    api_key: taker.required::<String>("prediction.api_key")?,
                    site_east: taker.required::<String>("prediction.site_east")?,
                    site_west: taker.required::<String>("prediction.site_west")?,
                    state_path,
                    poll_times,
                },
                "simulated" => PredictionConfig::Simulated {
                    state_path,
                    poll_times,
                },
                other => {
                    return Err(format!(
                        "prediction.kind must be \"solcast\" or \"simulated\", found {other:?}"
                    ));
                }
            })
        } else {
            None
        };

        // Same presence-gates-the-feature rule as `[prediction]`. Each tariff
        // table is optional on its own; the fields inside one are not.
        let prices = if taker.has_table("prices")? {
            let kind = match taker.required::<String>("prices.kind")?.as_str() {
                "energyzero" => PriceKind::EnergyZero,
                "simulated" => PriceKind::Simulated,
                other => {
                    return Err(format!(
                        "prices.kind must be \"energyzero\" or \"simulated\", found {other:?}"
                    ));
                }
            };
            let poll_times =
                taker.lenient::<Vec<TimeOfDay>>("prices.poll_times", default_price_poll_times())?;
            let backfill_days = taker
                .lenient::<BackfillDays>("prices.backfill_days", DEFAULT_PRICES_BACKFILL_DAYS)?;
            let dynamic = if taker.has_table("prices.dynamic")? {
                Some(DynamicTariff {
                    markup: taker.required("prices.dynamic.markup")?,
                    energy_tax: taker.required("prices.dynamic.energy_tax")?,
                    export_markup: taker.required("prices.dynamic.export_markup")?,
                    vat: taker.required("prices.dynamic.vat")?,
                })
            } else {
                None
            };
            let fixed = if taker.has_table("prices.fixed")? {
                Some(FixedTariff {
                    import: taker.required("prices.fixed.import")?,
                    export: taker.required("prices.fixed.export")?,
                })
            } else {
                None
            };
            Some(PricesConfig {
                kind,
                poll_times,
                backfill_days,
                dynamic,
                fixed,
            })
        } else {
            None
        };

        // Same presence-gates-the-feature rule as `[prediction]`.
        let car_battery = if taker.has_table("car_battery")? {
            let kind = taker.required::<String>("car_battery.kind")?;
            let poll_interval = Duration::from_secs(taker.lenient::<u64>(
                "car_battery.poll_interval_secs",
                DEFAULT_CAR_BATTERY_POLL_INTERVAL_SECS,
            )?);
            Some(match kind.as_str() {
                "vw_portal" => CarBatteryConfig::VwPortal {
                    email: taker.required::<String>("car_battery.email")?,
                    password: taker.required::<String>("car_battery.password")?,
                    vin: taker.required::<String>("car_battery.vin")?,
                    country: taker.lenient::<String>("car_battery.country", "de".to_string())?,
                    language: taker.lenient::<String>("car_battery.language", "de".to_string())?,
                    poll_interval,
                },
                "simulated" => CarBatteryConfig::Simulated { poll_interval },
                other => {
                    return Err(format!(
                        "car_battery.kind must be \"vw_portal\" or \"simulated\", found {other:?}"
                    ));
                }
            })
        } else {
            None
        };

        let charger = take_charger(&mut taker, &device, &meter, &mut warnings)?;

        let ha_publish_prefix =
            taker.lenient::<String>("homeassistant.publish_prefix", "zendure".to_string())?;

        let timezone = taker
            .lenient::<TimezoneName>("clock.timezone", TimezoneName(Tz::UTC))?
            .0;

        let journal_path =
            taker.lenient::<PathBuf>("journal.path", PathBuf::from(DEFAULT_JOURNAL_PATH))?;
        // MUST go through `lenient`: `RetentionDays::new` rejects 0 and
        // negatives via `Deserialize`. Routed through `required` instead,
        // `retention_days = 0` would be a fatal startup error, and systemd's
        // `Restart=on-failure` would restart-loop the daemon while the battery held its
        // last command.
        let journal_retention_days = taker.lenient::<RetentionDays>(
            "journal.retention_days",
            RetentionDays::new(90).expect("90 is a valid retention"),
        )?;

        let rte_state_path =
            taker.lenient::<PathBuf>("rte.state_path", PathBuf::from(DEFAULT_RTE_STATE_PATH))?;

        let log_filter = taker.lenient::<String>("logging.filter", "zendure=info".to_string())?;

        // `[tuning]` is `SessionConfig`, verbatim — see that struct's doc
        // comment and `the_tuning_table_has_exactly_the_session_config_keys`.
        let charge_margin =
            taker.lenient::<PowerMargin>("tuning.charge_margin", PowerMargin::new(50))?;
        let discharge_margin =
            taker.lenient::<PowerMargin>("tuning.discharge_margin", PowerMargin::new(5))?;
        let charge_deadband =
            taker.lenient::<PowerMargin>("tuning.charge_deadband", PowerMargin::new(25))?;
        let discharge_deadband =
            taker.lenient::<PowerMargin>("tuning.discharge_deadband", PowerMargin::new(25))?;
        let gain = take_gain(&mut taker, &mut warnings)?;
        let slew_limit = take_slew_limit(&mut taker, &mut warnings)?;
        let charge_start_threshold =
            taker.lenient::<GridPower>("tuning.charge_start_threshold", GridPower(-100.0))?;
        let discharge_start_threshold = take_discharge_start_threshold(&mut taker, &mut warnings)?;
        let min_mode_duration =
            Duration::from_secs(taker.lenient::<u64>("tuning.min_mode_duration_secs", 10)?);
        let min_decision_interval =
            Duration::from_secs(taker.lenient::<u64>("tuning.min_decision_interval_secs", 5)?);
        let idle_timeout =
            Duration::from_secs(taker.lenient::<u64>("tuning.idle_timeout_secs", 300)?);
        let min_idle_before_discharge = Duration::from_secs(
            taker.lenient::<u64>("tuning.min_idle_before_discharge_secs", 300)?,
        );
        let cycle_warn_threshold = taker.lenient::<u32>("tuning.cycle_warn_threshold", 200)?;
        let min_soc = taker.lenient::<Soc>("tuning.min_soc", Soc::new(30))?;
        let floor_charge_power = taker
            .lenient::<FloorChargePower>("tuning.floor_charge_power", FloorChargePower::OFF)?;
        let max_soc = taker.lenient::<Soc>("tuning.max_soc", Soc::new(100))?;
        let balance_weekday = taker
            .lenient::<BalanceDay>("tuning.balance_weekday", BalanceDay(Some(Weekday::Mon)))?
            .0;
        let solar_discharge_block_threshold = taker
            .lenient::<SolarPower>("tuning.solar_discharge_block_threshold", SolarPower::ZERO)?;
        let charger_discharge_block_threshold = taker.lenient::<ChargerDraw>(
            "tuning.charger_discharge_block_threshold",
            DEFAULT_CHARGER_DISCHARGE_BLOCK_THRESHOLD,
        )?;
        let mqtt_timeout = take_mqtt_timeout(&mut taker, device.poll_interval(), &mut warnings)?;

        warnings.extend(taker.finish());

        Ok((
            Config {
                mqtt,
                device,
                shelly,
                meter,
                web,
                prediction,
                prices,
                car_battery,
                charger,
                ha_publish_prefix,
                charge_margin,
                discharge_margin,
                charge_deadband,
                discharge_deadband,
                gain,
                slew_limit,
                charge_start_threshold,
                discharge_start_threshold,
                min_mode_duration,
                min_decision_interval,
                idle_timeout,
                cycle_warn_threshold,
                min_soc,
                floor_charge_power,
                max_soc,
                balance_weekday,
                solar_discharge_block_threshold,
                charger_discharge_block_threshold,
                min_idle_before_discharge,
                timezone,
                mqtt_timeout,
                journal_path,
                journal_retention_days,
                rte_state_path,
                log_filter,
            },
            warnings,
        ))
    }

    /// [`Config::from_toml_str`], reading the file at `path` first.
    pub fn from_toml(path: &Path) -> Result<(Config, Vec<String>), String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_toml_str(&text)
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
