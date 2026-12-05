//! Tests for `config.rs`, kept in their own file because the module covers
//! both `from_toml_str` and the `SessionConfig` projection out of it.

use std::collections::BTreeSet;
use std::time::Duration;

use super::*;

// --- `SessionConfig` carries no connection settings -------------------------

/// A config with every connection setting set to something unmistakable, so
/// a leak into `SessionConfig` is visible rather than plausible.
fn config() -> Config {
    Config {
        mqtt: Some(MqttConfig {
            host: "SECRET-HOST".to_string(),
            port: 1883,
            username: Some("SECRET-USER".to_string()),
            password: Some("SECRET-PASSWORD".to_string()),
            client_id: "SECRET-CLIENT".to_string(),
        }),
        device: DeviceConfig::Zendure {
            ip: "SECRET-IP".to_string(),
            sn: "SECRET-SERIAL".to_string(),
            poll_interval: Duration::from_secs(30),
        },
        shelly: Some(ShellyConfig {
            ip: "SECRET-METER-IP".to_string(),
            solar_phase: SolarPhase::A,
        }),
        meter: MeterConfig::Shelly,
        web: None,
        prediction: None,
        prices: None,
        car_battery: None,
        charger: None,
        ha_publish_prefix: "SECRET-PREFIX".to_string(),
        charge_margin: PowerMargin::new(50),
        discharge_margin: PowerMargin::new(5),
        charge_deadband: PowerMargin::new(25),
        discharge_deadband: PowerMargin::new(25),
        gain: Gain::new(100),
        slew_limit: SlewLimit::new(400),
        charge_start_threshold: GridPower(-100.0),
        discharge_start_threshold: GridPower(0.0),
        min_mode_duration: Duration::from_secs(10),
        min_decision_interval: Duration::from_secs(5),
        idle_timeout: Duration::from_secs(300),
        cycle_warn_threshold: 200,
        min_soc: Soc::new(10),
        floor_charge_power: FloorChargePower::OFF,
        max_soc: Soc::new(100),
        rte_state_path: PathBuf::from("/SECRET/rte_state.json"),
        balance_weekday: Some(Weekday::Mon),
        solar_discharge_block_threshold: SolarPower::new(0.0),
        charger_discharge_block_threshold: ChargerDraw::new(750),
        min_idle_before_discharge: Duration::from_secs(300),
        timezone: Tz::UTC,
        mqtt_timeout: Duration::from_secs(60),
        journal_path: PathBuf::from("/SECRET/journal.db"),
        journal_retention_days: RetentionDays::new(90).unwrap(),
        log_filter: "zendure=info".to_string(),
    }
}

/// **A fixture has to be hermetic.** `config_json` is written into an
/// append-only journal and handed around — into a replay, a bug report, a
/// test case — so anything describing how to reach a device makes that unsafe, with no
/// fix once the rows are written.
#[test]
fn the_session_config_carries_no_connection_settings() {
    let json = serde_json::to_string(&config().session()).unwrap();
    for secret in [
        "SECRET-HOST",
        "SECRET-USER",
        "SECRET-PASSWORD",
        "SECRET-CLIENT",
        "SECRET-IP",
        "SECRET-SERIAL",
        "SECRET-METER-IP",
        "SECRET-PREFIX",
        "/SECRET/journal.db",
        "/SECRET/rte_state.json",
    ] {
        assert!(!json.contains(secret), "{secret} leaked into {json}");
    }
}

/// Pins the exact bytes, the way `world.rs` and `command_tests.rs` do:
/// durations are bare seconds rather than serde's `{"secs":_,"nanos":_}`,
/// and the key set is fixed, so a knob quietly dropped from `session()` fails here even
/// if `Config` still has it.
#[test]
fn the_session_config_serializes_to_the_exact_pinned_shape() {
    assert_eq!(
        serde_json::to_string(&config().session()).unwrap(),
        r#"{"charge_margin":50,"discharge_margin":5,"charge_deadband":25,"discharge_deadband":25,"gain":100,"slew_limit":400,"charge_start_threshold":-100.0,"discharge_start_threshold":0.0,"min_mode_duration_secs":10,"min_decision_interval_secs":5,"idle_timeout_secs":300,"min_idle_before_discharge_secs":300,"cycle_warn_threshold":200,"min_soc":10,"floor_charge_power":0,"max_soc":100,"balance_weekday":"Mon","solar_discharge_block_threshold":0.0,"charger_discharge_block_threshold":750,"mqtt_timeout_secs":60}"#
    );
}

/// It round-trips, so a replay can read back the tuning it was recorded
/// with rather than re-deriving it from the environment it happens to run in.
#[test]
fn the_session_config_round_trips() {
    let session = config().session();
    let json = serde_json::to_string(&session).unwrap();
    assert_eq!(session, serde_json::from_str(&json).unwrap());
}

/// A session row journalled before `charge_deadband`/`discharge_deadband`
/// existed still has to decode — `export`/`analyze`/replay read arbitrary
/// historical ranges, which cross sessions older than any given build.
#[test]
fn a_session_config_journalled_without_deadbands_still_reads() {
    let without_deadbands = r#"{"charge_margin":50,"discharge_margin":5,"charge_start_threshold":-100.0,"discharge_start_threshold":0.0,"min_mode_duration_secs":10,"min_decision_interval_secs":5,"idle_timeout_secs":300,"min_idle_before_discharge_secs":300,"cycle_warn_threshold":200,"min_soc":10,"max_soc":100,"balance_weekday":"Mon","solar_discharge_block_threshold":0.0,"mqtt_timeout_secs":60}"#;

    let decoded: SessionConfig = serde_json::from_str(without_deadbands).unwrap();

    assert_eq!(decoded.charge_deadband, PowerMargin::default());
    assert_eq!(decoded.discharge_deadband, PowerMargin::default());
}

/// A row from before the car guard decodes with it off, which is how that
/// build decided.
#[test]
fn a_session_config_journalled_without_the_charger_guard_still_reads() {
    let without_the_guard = r#"{"charge_margin":50,"discharge_margin":5,"charge_start_threshold":-100.0,"discharge_start_threshold":0.0,"min_mode_duration_secs":10,"min_decision_interval_secs":5,"idle_timeout_secs":300,"min_idle_before_discharge_secs":300,"cycle_warn_threshold":200,"min_soc":10,"max_soc":100,"balance_weekday":"Mon","solar_discharge_block_threshold":0.0,"mqtt_timeout_secs":60}"#;

    let decoded: SessionConfig = serde_json::from_str(without_the_guard).unwrap();

    assert_eq!(decoded.charger_discharge_block_threshold, ChargerDraw::ZERO);
}

/// Same, for `gain`/`slew_limit`: a pre-A3 row never had `K` or a slew limit
/// at all, so the historically faithful read is "no gain applied, no limit
/// enforced" — unity and effectively unbounded, not either type's own zero.
#[test]
fn a_session_config_journalled_without_the_velocity_law_still_reads() {
    let without_the_velocity_law = r#"{"charge_margin":50,"discharge_margin":5,"charge_start_threshold":-100.0,"discharge_start_threshold":0.0,"min_mode_duration_secs":10,"min_decision_interval_secs":5,"idle_timeout_secs":300,"min_idle_before_discharge_secs":300,"cycle_warn_threshold":200,"min_soc":10,"max_soc":100,"balance_weekday":"Mon","solar_discharge_block_threshold":0.0,"mqtt_timeout_secs":60}"#;

    let decoded: SessionConfig = serde_json::from_str(without_the_velocity_law).unwrap();

    assert_eq!(decoded.gain, Gain::new(100));
    assert_eq!(decoded.slew_limit, SlewLimit::new(u32::MAX));
}

/// The knobs that reach the controller are the knobs that get recorded.
/// `Controller::from_config` reads seventeen fields; `SessionConfig` carries
/// those plus `mqtt_timeout`, which `Engine` holds. Stated as a value check
/// rather than a comment so it cannot quietly stop being true.
#[test]
fn the_session_config_matches_what_the_controller_was_built_with() {
    let config = config();
    let session = config.session();

    assert_eq!(session.charge_margin, config.charge_margin);
    assert_eq!(session.discharge_margin, config.discharge_margin);
    assert_eq!(session.charge_deadband, config.charge_deadband);
    assert_eq!(session.discharge_deadband, config.discharge_deadband);
    assert_eq!(session.gain, config.gain);
    assert_eq!(session.slew_limit, config.slew_limit);
    assert_eq!(
        session.charge_start_threshold,
        config.charge_start_threshold
    );
    assert_eq!(
        session.discharge_start_threshold,
        config.discharge_start_threshold
    );
    assert_eq!(session.min_soc, config.min_soc);
    assert_eq!(session.max_soc, config.max_soc);
    assert_eq!(session.balance_weekday, config.balance_weekday);
    assert_eq!(session.cycle_warn_threshold, config.cycle_warn_threshold);
    assert_eq!(
        session.solar_discharge_block_threshold,
        config.solar_discharge_block_threshold
    );
    assert_eq!(
        session.charger_discharge_block_threshold,
        config.charger_discharge_block_threshold
    );
    assert_eq!(
        session.min_mode_duration_secs,
        config.min_mode_duration.as_secs()
    );
    assert_eq!(
        session.min_decision_interval_secs,
        config.min_decision_interval.as_secs()
    );
    assert_eq!(session.idle_timeout_secs, config.idle_timeout.as_secs());
    assert_eq!(
        session.min_idle_before_discharge_secs,
        config.min_idle_before_discharge.as_secs()
    );
    assert_eq!(session.mqtt_timeout_secs, config.mqtt_timeout.as_secs());
}

// --- `from_toml_str` --------------------------------------------------------

/// The smallest file that satisfies every fatal requirement: a host, one
/// zendure device, and a Shelly address. Every test below starts here and
/// changes exactly the one thing it means to test, so a failure is never
/// ambiguous about which knob caused it.
fn minimal_toml() -> String {
    r#"
        [mqtt]
        host = "127.0.0.1"

        [[device]]
        kind = "zendure"
        ip = "192.168.1.253"
        sn = "SN123"
        poll_interval_secs = 10

        [shelly]
        ip = "192.168.1.11"
    "#
    .to_string()
}

#[test]
fn the_example_config_parses_with_zero_warnings() {
    let (_, warnings) = Config::from_toml_str(include_str!("../config.example.toml")).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
}

#[test]
fn missing_mqtt_host_is_fatal() {
    // `[mqtt]` present (so the "absent" coherence check below does not fire
    // first) but empty, so the field-level check is what's being pinned.
    let toml = r#"
        [mqtt]

        [[device]]
        kind = "zendure"
        ip = "192.168.1.253"
        sn = "SN123"
        poll_interval_secs = 10

        [shelly]
        ip = "192.168.1.11"
    "#;
    let err = Config::from_toml_str(toml).unwrap_err();
    assert!(err.contains("mqtt.host"), "{err}");
}

/// A broker is an output, not an input: the meter is read over HTTP, so a
/// deployment with a real Shelly and no Home Assistant is coherent and runs
/// through a `NullPublisher`.
#[test]
fn a_shelly_meter_with_no_mqtt_table_is_valid() {
    let toml = r#"
        [[device]]
        kind = "zendure"
        ip = "192.168.1.253"
        sn = "SN123"
        poll_interval_secs = 10

        [shelly]
        ip = "192.168.1.11"
    "#;
    let (config, warnings) = Config::from_toml_str(toml).unwrap();

    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert!(config.mqtt.is_none());
    assert_eq!(config.meter, MeterConfig::Shelly);
}

/// The surviving coherence check: a Shelly meter with no `[shelly]` table has
/// no address to read.
#[test]
fn a_shelly_meter_with_no_shelly_table_is_fatal() {
    let toml = r#"
        [mqtt]
        host = "127.0.0.1"

        [[device]]
        kind = "zendure"
        ip = "192.168.1.253"
        sn = "SN123"
        poll_interval_secs = 10
    "#;
    let err = Config::from_toml_str(toml).unwrap_err();
    assert!(err.contains("[shelly]"), "{err}");
}

#[test]
fn missing_shelly_ip_is_fatal() {
    let toml = r#"
        [mqtt]
        host = "127.0.0.1"

        [[device]]
        kind = "zendure"
        ip = "192.168.1.253"
        sn = "SN123"
        poll_interval_secs = 10

        [shelly]
        solar_phase = "A"
    "#;
    let err = Config::from_toml_str(toml).unwrap_err();
    assert!(err.contains("shelly.ip"), "{err}");
}

#[test]
fn missing_device_ip_is_fatal() {
    let toml = r#"
        [mqtt]
        host = "127.0.0.1"

        [[device]]
        kind = "zendure"
        sn = "SN123"
        poll_interval_secs = 10

        [shelly]
        ip = "192.168.1.11"
    "#;
    let err = Config::from_toml_str(toml).unwrap_err();
    assert!(err.contains("device.ip"), "{err}");
}

#[test]
fn missing_device_sn_is_fatal() {
    let toml = r#"
        [mqtt]
        host = "127.0.0.1"

        [[device]]
        kind = "zendure"
        ip = "192.168.1.253"
        poll_interval_secs = 10

        [shelly]
        ip = "192.168.1.11"
    "#;
    let err = Config::from_toml_str(toml).unwrap_err();
    assert!(err.contains("device.sn"), "{err}");
}

/// Catches a period the device cannot refresh inside reaching the poll timer,
/// and with it a request timeout derived below anything the hardware answers in.
#[test]
fn a_poll_interval_under_the_floor_warns_and_is_raised() {
    let toml = minimal_toml().replace("poll_interval_secs = 10", "poll_interval_secs = 1");

    let (config, warnings) = Config::from_toml_str(&toml).unwrap();

    assert_eq!(config.device.poll_interval(), POLL_INTERVAL_FLOOR);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("device.poll_interval_secs")),
        "{warnings:?}"
    );
}

/// A healthy source is one tick old when a tick reads it, so a window at or
/// inside the tick pins the controller in the failsafe with everything
/// answering.
#[test]
fn a_blind_window_inside_three_scan_rounds_warns_and_is_raised() {
    let toml = format!("{}\n[tuning]\nmqtt_timeout_secs = 10\n", minimal_toml());

    let (config, warnings) = Config::from_toml_str(&toml).unwrap();

    assert_eq!(config.mqtt_timeout, Duration::from_secs(30));
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("tuning.mqtt_timeout_secs")),
        "{warnings:?}"
    );
}

/// Discharge stops at 0 W, so a start threshold at or below it leaves no band
/// between the two and idle↔discharge flips on meter noise.
#[test]
fn a_discharge_start_threshold_with_no_band_warns_and_takes_the_default() {
    for value in ["0.0", "-20.0"] {
        let toml = format!(
            "{}\n[tuning]\ndischarge_start_threshold = {value}\n",
            minimal_toml()
        );

        let (config, warnings) = Config::from_toml_str(&toml).unwrap();

        assert_eq!(
            config.discharge_start_threshold,
            DEFAULT_DISCHARGE_START_THRESHOLD
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("tuning.discharge_start_threshold")),
            "{warnings:?}"
        );
    }
}

#[test]
fn the_shipped_tick_and_blind_window_are_left_alone() {
    let toml = minimal_toml().replace("poll_interval_secs = 10", "poll_interval_secs = 3");

    let (config, warnings) = Config::from_toml_str(&toml).unwrap();

    assert_eq!(config.mqtt_timeout, Duration::from_secs(60));
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
}

/// `Engine`'s failsafe and the inbox's blind window read `Config`, while a
/// replay reads `SessionConfig` — a raise that reached only one of them would
/// make every recorded session verify against a window it never ran with.
#[test]
fn a_raised_blind_window_is_the_one_the_journal_records() {
    let toml = format!("{}\n[tuning]\nmqtt_timeout_secs = 10\n", minimal_toml());

    let (config, _) = Config::from_toml_str(&toml).unwrap();

    assert_eq!(config.session().mqtt_timeout_secs, 30);
    assert_eq!(
        config.session().mqtt_timeout_secs,
        config.mqtt_timeout.as_secs()
    );
}

#[test]
fn a_wrong_typed_connection_setting_is_fatal() {
    let toml = r#"
        [mqtt]
        host = "127.0.0.1"
        port = "1883"

        [[device]]
        kind = "zendure"
        ip = "192.168.1.253"
        sn = "SN123"
        poll_interval_secs = 10

        [shelly]
        ip = "192.168.1.11"
    "#;
    let err = Config::from_toml_str(toml).unwrap_err();
    assert!(err.contains("mqtt.port"), "{err}");
}

#[test]
fn a_non_table_tuning_section_is_fatal_not_fourteen_defaults() {
    // `tuning = "x"` has to come before any `[table]` header: once one is
    // open, a bare key without its own header is a key of *that* table, not
    // of the root — the same reason `minimal_toml()` can't just be appended
    // to here the way the lenient-knob tests below append to it.
    let toml = format!("tuning = \"x\"\n{}", minimal_toml());
    let err = Config::from_toml_str(&toml).unwrap_err();
    assert!(err.contains("tuning"), "{err}");
}

#[test]
fn a_wrong_typed_tuning_knob_warns_and_defaults() {
    let toml = format!("{}\n[tuning]\nmax_soc = \"eighty\"\n", minimal_toml());
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(config.max_soc, Soc::new(100));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("tuning.max_soc"), "{warnings:?}");
}

#[test]
fn an_unknown_key_warns_and_an_unknown_table_does_not_cascade() {
    let toml = format!(
        "{}\n[tuning]\nmni_soc = 5\n\n[extra_stuff]\nfoo = 1\nbar = 2\n",
        minimal_toml()
    );
    let (_, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings.iter().any(|w| w.contains("tuning.mni_soc")),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("extra_stuff")
            && !w.contains("extra_stuff.foo")
            && !w.contains("extra_stuff.bar")),
        "{warnings:?}"
    );
}

#[test]
fn retention_days_zero_warns_and_keeps_ninety() {
    let toml = format!("{}\n[journal]\nretention_days = 0\n", minimal_toml());
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(
        config.journal_retention_days,
        RetentionDays::new(90).unwrap()
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("journal.retention_days")),
        "{warnings:?}"
    );
}

#[test]
fn retention_days_negative_warns_and_keeps_ninety() {
    let toml = format!("{}\n[journal]\nretention_days = -5\n", minimal_toml());
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(
        config.journal_retention_days,
        RetentionDays::new(90).unwrap()
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("journal.retention_days")),
        "{warnings:?}"
    );
}

#[test]
fn invalid_toml_is_fatal() {
    assert!(Config::from_toml_str("this is [ not valid").is_err());
}

/// The non-obvious one: TOML distinguishes integers from floats, and a
/// person copying `200` out of a YAML template or an old `.env` file into
/// `charge_start_threshold` must not silently disable the solar guard by
/// landing on the wrong branch of that distinction.
#[test]
fn an_integer_parses_where_a_float_is_expected() {
    let as_integer = format!(
        "{}\n[tuning]\ncharge_start_threshold = -100\n",
        minimal_toml()
    );
    let as_float = format!(
        "{}\n[tuning]\ncharge_start_threshold = -100.0\n",
        minimal_toml()
    );

    let (from_int, int_warnings) = Config::from_toml_str(&as_integer).unwrap();
    let (from_float, float_warnings) = Config::from_toml_str(&as_float).unwrap();

    assert_eq!(from_int.charge_start_threshold, GridPower(-100.0));
    assert_eq!(from_float.charge_start_threshold, GridPower(-100.0));
    assert_eq!(int_warnings, Vec::<String>::new(), "{int_warnings:?}");
    assert_eq!(float_warnings, Vec::<String>::new(), "{float_warnings:?}");
}

#[test]
fn balance_weekday_accepts_a_weekday_and_every_spelling_of_off() {
    for (raw, expected) in [
        ("Tue", Some(Weekday::Tue)),
        ("none", None),
        ("None", None),
        ("off", None),
        ("OFF", None),
        ("", None),
    ] {
        let toml = format!(
            "{}\n[tuning]\nbalance_weekday = \"{raw}\"\n",
            minimal_toml()
        );
        let (config, warnings) = Config::from_toml_str(&toml).unwrap();
        assert_eq!(config.balance_weekday, expected, "raw={raw:?}");
        assert_eq!(warnings, Vec::<String>::new(), "raw={raw:?} {warnings:?}");
    }
}

#[test]
fn debug_redacts_the_password() {
    let toml = r#"
        [mqtt]
        host = "127.0.0.1"
        password = "hunter2"

        [[device]]
        kind = "zendure"
        ip = "192.168.1.253"
        sn = "SN123"
        poll_interval_secs = 10

        [shelly]
        ip = "192.168.1.11"
    "#;
    let (config, _) = Config::from_toml_str(toml).unwrap();
    let debug = format!("{config:?}");
    assert!(debug.contains("<redacted>"), "{debug}");
    assert!(!debug.contains("hunter2"), "{debug}");
}

/// This is what stops the config file, the journal's `config_json`, a
/// fixture's `session.config` and `replay --set`'s knob names becoming four
/// vocabularies that quietly drift apart.
#[test]
fn the_tuning_table_has_exactly_the_session_config_keys() {
    let root: toml::Table = include_str!("../config.example.toml").parse().unwrap();
    let tuning = root["tuning"].as_table().unwrap();
    let toml_keys: BTreeSet<&str> = tuning.keys().map(String::as_str).collect();

    let session_json = serde_json::to_value(SessionConfig::test_default()).unwrap();
    let session_keys: BTreeSet<&str> = session_json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();

    assert_eq!(toml_keys, session_keys);
}

/// Production's values, pinned as an explicit `Config` literal (every
/// field, in full) rather than a helper that would hide which value belongs
/// to which field. If this ever disagrees with `config.example.toml`, the example file
/// is wrong: it is the record of what production runs, not the other way around.
#[test]
fn the_example_config_is_what_production_runs() {
    let production = Config {
        mqtt: Some(MqttConfig {
            host: "127.0.0.1".to_string(),
            port: 1883,
            username: None,
            password: None,
            client_id: "odroid".to_string(),
        }),
        device: DeviceConfig::Zendure {
            ip: "192.168.1.253".to_string(),
            sn: "HEC4NENCN490270".to_string(),
            poll_interval: Duration::from_secs(3),
        },
        shelly: Some(ShellyConfig {
            ip: "192.168.1.11".to_string(),
            solar_phase: SolarPhase::A,
        }),
        meter: MeterConfig::Shelly,
        web: None,
        prediction: None,
        prices: None,
        car_battery: None,
        charger: None,
        ha_publish_prefix: "zendure".to_string(),
        charge_margin: PowerMargin::new(50),
        discharge_margin: PowerMargin::new(5),
        charge_deadband: PowerMargin::new(25),
        discharge_deadband: PowerMargin::new(25),
        gain: Gain::new(50),
        slew_limit: SlewLimit::new(400),
        charge_start_threshold: GridPower(-100.0),
        discharge_start_threshold: GridPower(50.0),
        min_mode_duration: Duration::from_secs(10),
        min_decision_interval: Duration::from_secs(0),
        idle_timeout: Duration::from_secs(300),
        cycle_warn_threshold: 200,
        min_soc: Soc::new(30),
        floor_charge_power: FloorChargePower::new(400),
        max_soc: Soc::new(95),
        balance_weekday: Some(Weekday::Mon),
        solar_discharge_block_threshold: SolarPower::new(200.0),
        charger_discharge_block_threshold: ChargerDraw::new(500),
        min_idle_before_discharge: Duration::from_secs(300),
        timezone: "Europe/Amsterdam".parse().unwrap(),
        mqtt_timeout: Duration::from_secs(60),
        journal_path: PathBuf::from("/var/lib/zendure/journal.db"),
        journal_retention_days: RetentionDays::new(30).unwrap(),
        rte_state_path: PathBuf::from("/var/lib/zendure/rte_state.json"),
        log_filter: "zendure=info".to_string(),
    };

    let (from_toml, warnings) =
        Config::from_toml_str(include_str!("../config.example.toml")).unwrap();

    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert_eq!(production, from_toml);
}

// --- brokerless / virtual / synthetic ---------------------------------------

/// The smallest brokerless file: no `[mqtt]`, no `[shelly]`, a virtual device,
/// a synthetic meter. The mirror image of `minimal_toml()` — every test below
/// starts here and changes exactly one thing.
fn minimal_virtual_toml() -> String {
    r#"
        [[device]]
        kind = "virtual"
        id = "sim"
        packs = [10000.0]
        soc = 50
        charge_efficiency = 95.0
        discharge_efficiency = 95.0

        [meter]
        kind = "synthetic"
        base_load = 500
        solar_peak = 3000
    "#
    .to_string()
}

#[test]
fn a_brokerless_virtual_config_parses_with_zero_warnings() {
    let (config, warnings) = Config::from_toml_str(&minimal_virtual_toml()).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert!(config.mqtt.is_none());
    assert!(config.shelly.is_none());
    assert_eq!(
        config.meter,
        MeterConfig::Synthetic {
            base_load: Watts(500),
            solar_peak: Watts(3000),
        }
    );
    assert_eq!(
        config.device,
        DeviceConfig::Virtual {
            id: "sim".to_string(),
            packs: vec![WattHours(10_000.0)],
            soc: Soc::new(50),
            charge_efficiency: Efficiency::new(95.0),
            discharge_efficiency: Efficiency::new(95.0),
            poll_interval: Duration::from_secs(1),
        }
    );
}

/// The simulator has no firmware refresh to respect, so the Zendure floor —
/// which would silently triple this period — must not reach it.
#[test]
fn a_virtual_device_sets_its_own_poll_interval_below_the_zendure_floor() {
    let toml = minimal_virtual_toml().replace("soc = 50", "soc = 50\npoll_interval_secs = 1");

    let (config, warnings) = Config::from_toml_str(&toml).unwrap();

    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert_eq!(config.device.poll_interval(), Duration::from_secs(1));
}

#[test]
fn a_virtual_device_without_a_poll_interval_polls_every_second() {
    let (config, _warnings) = Config::from_toml_str(&minimal_virtual_toml()).unwrap();
    assert_eq!(config.device.poll_interval(), Duration::from_secs(1));
}

/// `tokio::time::interval` panics on a zero period, so the config file is
/// where that has to stop.
#[test]
fn a_zero_poll_interval_is_fatal_for_a_virtual_device() {
    let toml = minimal_virtual_toml().replace("soc = 50", "soc = 50\npoll_interval_secs = 0");

    let err = Config::from_toml_str(&toml).unwrap_err();

    assert!(err.contains("device.poll_interval_secs"), "{err}");
}

#[test]
fn a_synthetic_meter_with_a_zendure_device_is_fatal() {
    let toml = r#"
        [[device]]
        kind = "zendure"
        ip = "192.168.1.253"
        sn = "SN123"
        poll_interval_secs = 10

        [meter]
        kind = "synthetic"
        base_load = 500
        solar_peak = 3000
    "#;
    let err = Config::from_toml_str(toml).unwrap_err();
    assert!(err.contains("synthetic"), "{err}");
    assert!(err.contains("virtual"), "{err}");
}

#[test]
fn an_unknown_meter_kind_is_fatal() {
    let toml = format!("{}\n[meter]\nkind = \"telepathic\"\n", minimal_toml());
    let err = Config::from_toml_str(&toml).unwrap_err();
    assert!(err.contains("meter.kind"), "{err}");
}

#[test]
fn missing_device_packs_is_fatal_for_a_virtual_device() {
    let toml = r#"
        [[device]]
        kind = "virtual"
        id = "sim"
        soc = 50
        charge_efficiency = 95.0
        discharge_efficiency = 95.0

        [meter]
        kind = "synthetic"
        base_load = 500
        solar_peak = 3000
    "#;
    let err = Config::from_toml_str(toml).unwrap_err();
    assert!(err.contains("device.packs"), "{err}");
}

#[test]
fn an_unknown_device_kind_is_still_fatal() {
    let toml = r#"
        [[device]]
        kind = "peblar"
        ip = "x"
        sn = "y"
        poll_interval_secs = 10

        [mqtt]
        host = "127.0.0.1"

        [shelly]
        ip = "192.168.1.11"
    "#;
    let err = Config::from_toml_str(toml).unwrap_err();
    assert!(err.contains("device.kind"), "{err}");
}

/// `[mqtt]` may still be configured for a synthetic meter — e.g. to publish
/// over a real broker while simulating the battery — so long as the device is
/// virtual. Only the *combination* "Shelly meter, no mqtt" and "synthetic
/// meter, non-virtual device" are refused.
#[test]
fn mqtt_alongside_a_synthetic_meter_is_allowed() {
    let toml = format!("[mqtt]\nhost = \"127.0.0.1\"\n\n{}", minimal_virtual_toml());
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert!(config.mqtt.is_some());
}

// --- `[web]` -----------------------------------------------------------------

#[test]
fn no_web_table_means_no_dashboard_server() {
    let (config, warnings) = Config::from_toml_str(&minimal_toml()).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert!(config.web.is_none());
}

#[test]
fn a_web_table_with_defaults_binds_localhost_8080() {
    let toml = format!("{}\n[web]\n", minimal_toml());
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert_eq!(
        config.web,
        Some(WebConfig {
            bind_address: std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
            port: 8080,
        })
    );
}

#[test]
fn a_web_table_overrides_bind_address_and_port() {
    let toml = format!(
        "{}\n[web]\nbind_address = \"0.0.0.0\"\nport = 9000\n",
        minimal_toml()
    );
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert_eq!(
        config.web,
        Some(WebConfig {
            bind_address: std::net::IpAddr::V4(std::net::Ipv4Addr::new(0, 0, 0, 0)),
            port: 9000,
        })
    );
}

#[test]
fn an_unparseable_web_bind_address_is_fatal() {
    let toml = format!("{}\n[web]\nbind_address = \"not-an-ip\"\n", minimal_toml());
    let err = Config::from_toml_str(&toml).unwrap_err();
    assert!(err.contains("web.bind_address"), "{err}");
}

#[test]
fn a_wrong_typed_web_port_is_fatal() {
    let toml = format!("{}\n[web]\nport = \"9000\"\n", minimal_toml());
    let err = Config::from_toml_str(&toml).unwrap_err();
    assert!(err.contains("web.port"), "{err}");
}

/// `[web]` is a connection setting, like `[mqtt]`/`[shelly]` — not a decision
/// input, so it must never reach a replay fixture.
#[test]
fn web_never_leaks_into_session_config() {
    let toml = format!("{}\n[web]\nport = 9999\n", minimal_toml());
    let (config, _) = Config::from_toml_str(&toml).unwrap();
    let json = serde_json::to_string(&config.session()).unwrap();
    assert!(!json.contains("9999"), "{json}");
}

// --- `[prediction]` ----------------------------------------------------------

#[test]
fn no_prediction_table_is_none_with_zero_warnings() {
    let (config, warnings) = Config::from_toml_str(&minimal_toml()).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert!(config.prediction.is_none());
}

#[test]
fn a_solcast_prediction_table_parses() {
    let toml = format!(
        "{}\n[prediction]\nkind = \"solcast\"\napi_key = \"KEY\"\nsite_east = \"east-id\"\nsite_west = \"west-id\"\n",
        minimal_toml()
    );
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    match config.prediction {
        Some(PredictionConfig::Solcast {
            api_key,
            site_east,
            site_west,
            poll_times,
            ..
        }) => {
            assert_eq!(api_key, "KEY");
            assert_eq!(site_east, "east-id");
            assert_eq!(site_west, "west-id");
            assert_eq!(poll_times, crate::prediction::default_poll_times().to_vec());
        }
        other => panic!("expected a solcast backend, got {other:?}"),
    }
}

#[test]
fn a_simulated_prediction_table_needs_no_api_key() {
    let toml = format!("{}\n[prediction]\nkind = \"simulated\"\n", minimal_toml());
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert!(matches!(
        config.prediction,
        Some(PredictionConfig::Simulated { .. })
    ));
}

#[test]
fn an_unknown_prediction_kind_is_fatal() {
    let toml = format!("{}\n[prediction]\nkind = \"astrology\"\n", minimal_toml());
    let err = Config::from_toml_str(&toml).unwrap_err();
    assert!(err.contains("prediction.kind"), "{err}");
}

#[test]
fn a_solcast_prediction_table_missing_the_api_key_is_fatal() {
    let toml = format!(
        "{}\n[prediction]\nkind = \"solcast\"\nsite_east = \"e\"\nsite_west = \"w\"\n",
        minimal_toml()
    );
    let err = Config::from_toml_str(&toml).unwrap_err();
    assert!(err.contains("prediction.api_key"), "{err}");
}

/// `poll_times` is a tuning-shaped knob, not a connection setting: a
/// malformed value warns and falls back rather than failing startup.
#[test]
fn malformed_poll_times_warn_and_fall_back_to_the_default() {
    let toml = format!(
        "{}\n[prediction]\nkind = \"simulated\"\npoll_times = [\"25:99\"]\n",
        minimal_toml()
    );
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert!(
        warnings.iter().any(|w| w.contains("prediction.poll_times")),
        "{warnings:?}"
    );
    match config.prediction {
        Some(PredictionConfig::Simulated { poll_times, .. }) => {
            assert_eq!(poll_times, crate::prediction::default_poll_times().to_vec());
        }
        other => panic!("expected a simulated backend, got {other:?}"),
    }
}

/// A derived `Debug` would print the API key in plain text — `--check` exists
/// precisely to print a `Config` on the terminal.
#[test]
fn the_api_key_never_appears_in_debug_output() {
    let toml = format!(
        "{}\n[prediction]\nkind = \"solcast\"\napi_key = \"TOP-SECRET-KEY\"\nsite_east = \"e\"\nsite_west = \"w\"\n",
        minimal_toml()
    );
    let (config, _) = Config::from_toml_str(&toml).unwrap();
    let debug = format!("{config:?}");
    assert!(!debug.contains("TOP-SECRET-KEY"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
}

// --- `[prices]` --------------------------------------------------------------

fn prices_toml(body: &str) -> String {
    format!("{}\n[prices]\n{body}", minimal_toml())
}

#[test]
fn no_prices_table_is_none_with_zero_warnings() {
    let (config, warnings) = Config::from_toml_str(&minimal_toml()).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert!(config.prices.is_none());
}

#[test]
fn prices_defaults_apply_and_tariffs_are_absent() {
    let (config, warnings) =
        Config::from_toml_str(&prices_toml("kind = \"energyzero\"\n")).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    let prices = config.prices.unwrap();
    assert_eq!(prices.kind, PriceKind::EnergyZero);
    assert_eq!(prices.poll_times, default_price_poll_times());
    assert_eq!(prices.backfill_days, BackfillDays::new(60));
    assert_eq!(prices.dynamic, None);
    assert_eq!(prices.fixed, None);
}

#[test]
fn prices_with_both_tariffs_parses() {
    let toml = prices_toml(
        "kind = \"simulated\"\npoll_times = [\"01:00\"]\nbackfill_days = 7\n\
         [prices.dynamic]\nmarkup = 1.5\nenergy_tax = 12.28\nexport_markup = 0.0\nvat = 21.0\n\
         [prices.fixed]\nimport = 28.0\nexport = 5.0\n",
    );
    let (config, warnings) = Config::from_toml_str(&toml).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    let prices = config.prices.unwrap();
    assert_eq!(prices.kind, PriceKind::Simulated);
    assert_eq!(prices.poll_times, vec![TimeOfDay::new(1, 0).unwrap()]);
    assert_eq!(prices.backfill_days, BackfillDays::new(7));
    assert_eq!(
        prices.dynamic,
        Some(DynamicTariff {
            markup: CentsPerKwh(1.5),
            energy_tax: CentsPerKwh(12.28),
            export_markup: CentsPerKwh(0.0),
            vat: Percent(21.0),
        })
    );
    assert_eq!(
        prices.fixed,
        Some(FixedTariff {
            import: CentsPerKwh(28.0),
            export: CentsPerKwh(5.0),
        })
    );
}

#[test]
fn an_unknown_prices_kind_is_a_hard_error() {
    let err = Config::from_toml_str(&prices_toml("kind = \"entsoe\"\n")).unwrap_err();
    assert!(err.contains("prices.kind"), "{err}");
}

#[test]
fn prices_kind_is_required() {
    let err = Config::from_toml_str(&prices_toml("backfill_days = 5\n")).unwrap_err();
    assert!(err.contains("prices.kind is required"), "{err}");
}

#[test]
fn a_dynamic_tariff_missing_a_field_is_a_hard_error() {
    let toml = prices_toml("kind = \"energyzero\"\n[prices.dynamic]\nmarkup = 1.0\n");
    let err = Config::from_toml_str(&toml).unwrap_err();
    assert!(err.contains("prices.dynamic.energy_tax"), "{err}");
}

#[test]
fn a_malformed_backfill_falls_back_with_a_warning() {
    let (config, warnings) = Config::from_toml_str(&prices_toml(
        "kind = \"energyzero\"\nbackfill_days = \"lots\"\n",
    ))
    .unwrap();
    assert_eq!(config.prices.unwrap().backfill_days, BackfillDays::new(60));
    assert!(warnings.iter().any(|w| w.contains("prices.backfill_days")));
}

// --- [charger] ----------------------------------------------------------------

fn charger_toml(body: &str) -> String {
    format!("{}\n[charger]\n{body}\n", minimal_virtual_toml())
}

#[test]
fn no_charger_table_is_none() {
    let (config, _) = Config::from_toml_str(&minimal_virtual_toml()).unwrap();
    assert!(config.charger.is_none());
}

#[test]
fn a_simulated_charger_parses_with_defaults() {
    let (config, warnings) = Config::from_toml_str(&charger_toml("kind = \"simulated\"")).unwrap();

    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert_eq!(
        config.charger,
        Some(ChargerConfig {
            id: DeviceId::new("charger"),
            kind: ChargerKind::Simulated {
                plug_in: TimeOfDay::new(18, 0).unwrap(),
                unplug: TimeOfDay::new(7, 0).unwrap(),
                current: MilliAmps(16_000),
                phases: PhaseMode::Three,
                session_target: WattHours(20_000.0),
            },
        })
    );
}

#[test]
fn a_simulated_charger_takes_every_knob() {
    let (config, warnings) = Config::from_toml_str(&charger_toml(
        r#"
        kind = "simulated"
        id = "ev"
        plug_in = "17:30"
        unplug = "06:45"
        current_amps = 10
        phases = 1
        session_target = 7500
        "#,
    ))
    .unwrap();

    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert_eq!(
        config.charger,
        Some(ChargerConfig {
            id: DeviceId::new("ev"),
            kind: ChargerKind::Simulated {
                plug_in: TimeOfDay::new(17, 30).unwrap(),
                unplug: TimeOfDay::new(6, 45).unwrap(),
                current: MilliAmps(10_000),
                phases: PhaseMode::One,
                session_target: WattHours(7_500.0),
            },
        })
    );
}

#[test]
fn an_unknown_charger_kind_is_fatal() {
    let err = Config::from_toml_str(&charger_toml("kind = \"telepathic\"")).unwrap_err();
    assert!(err.contains("charger.kind"), "{err}");
}

#[test]
fn a_vestel_charger_parses_with_defaults() {
    let (config, warnings) =
        Config::from_toml_str(&charger_toml("kind = \"vestel\"\nhost = \"10.0.0.5\"")).unwrap();

    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        config.charger,
        Some(ChargerConfig {
            id: DeviceId::new("charger"),
            kind: ChargerKind::Vestel {
                host: "10.0.0.5".to_string(),
                port: 502,
                unit_id: 255,
            },
        })
    );
}

#[test]
fn a_vestel_charger_takes_its_port_and_unit_id() {
    let (config, _) = Config::from_toml_str(&charger_toml(
        "kind = \"vestel\"\nhost = \"evc04.lan\"\nport = 5020\nunit_id = 1",
    ))
    .unwrap();

    assert_eq!(
        config.charger.map(|charger| charger.kind),
        Some(ChargerKind::Vestel {
            host: "evc04.lan".to_string(),
            port: 5020,
            unit_id: 1,
        })
    );
}

#[test]
fn a_vestel_charger_without_a_host_is_fatal() {
    let err = Config::from_toml_str(&charger_toml("kind = \"vestel\"")).unwrap_err();
    assert!(err.contains("charger.host"), "{err}");
}

#[test]
fn a_vestel_charger_with_an_empty_host_is_fatal() {
    let err = Config::from_toml_str(&charger_toml("kind = \"vestel\"\nhost = \" \"")).unwrap_err();
    assert!(err.contains("charger.host"), "{err}");
}

#[test]
fn a_vestel_host_carrying_a_port_points_at_charger_port() {
    for host in ["10.0.0.5:502", "evc04.lan:502", "[fe80::1]:502"] {
        let err = Config::from_toml_str(&charger_toml(&format!(
            "kind = \"vestel\"\nhost = \"{host}\""
        )))
        .unwrap_err();
        assert!(err.contains("charger.port"), "{host}: {err}");
    }
}

#[test]
fn a_vestel_host_that_is_a_bare_ipv6_address_parses() {
    let (config, _) =
        Config::from_toml_str(&charger_toml("kind = \"vestel\"\nhost = \"fe80::1\"")).unwrap();
    assert!(matches!(
        config.charger.map(|charger| charger.kind),
        Some(ChargerKind::Vestel { host, .. }) if host == "fe80::1"
    ));
}

#[test]
fn a_vestel_port_of_zero_is_fatal() {
    let err = Config::from_toml_str(&charger_toml(
        "kind = \"vestel\"\nhost = \"10.0.0.5\"\nport = 0",
    ))
    .unwrap_err();
    assert!(err.contains("charger.port"), "{err}");
}

#[test]
fn a_simulated_car_that_plugs_in_as_it_unplugs_is_fatal() {
    let err = Config::from_toml_str(&charger_toml(
        "kind = \"simulated\"\nplug_in = \"07:00\"\nunplug = \"07:00\"",
    ))
    .unwrap_err();
    assert!(err.contains("charger.plug_in"), "{err}");
}

/// A unit id past 255 does not fit the Modbus frame, so it is a typo, not a
/// knob to guess past.
#[test]
fn a_vestel_unit_id_out_of_range_is_fatal() {
    let err = Config::from_toml_str(&charger_toml(
        "kind = \"vestel\"\nhost = \"10.0.0.5\"\nunit_id = 256",
    ))
    .unwrap_err();
    assert!(err.contains("charger.unit_id"), "{err}");
}

#[test]
fn a_charger_table_without_a_kind_is_fatal() {
    let err = Config::from_toml_str(&charger_toml("id = \"ev\"")).unwrap_err();
    assert!(err.contains("charger.kind"), "{err}");
}

/// A fake car on a real meter would hold a real battery to a load that does
/// not exist.
#[test]
fn a_simulated_charger_without_a_synthetic_meter_is_fatal() {
    let toml = format!("{}\n[charger]\nkind = \"simulated\"\n", minimal_toml());
    let err = Config::from_toml_str(&toml).unwrap_err();
    assert!(err.contains("synthetic"), "{err}");
}

#[test]
fn a_charger_id_that_collides_with_the_battery_is_fatal() {
    let err =
        Config::from_toml_str(&charger_toml("kind = \"simulated\"\nid = \"sim\"")).unwrap_err();
    assert!(err.contains("charger.id"), "{err}");
}

#[test]
fn an_unknown_charger_key_warns() {
    let (config, warnings) =
        Config::from_toml_str(&charger_toml("kind = \"simulated\"\nhost = \"10.0.0.5\"")).unwrap();

    assert!(config.charger.is_some());
    assert_eq!(
        warnings,
        vec!["unknown key `charger.host`; ignored".to_string()]
    );
}

#[test]
fn a_wiring_with_two_phases_warns_and_keeps_three() {
    let (config, warnings) =
        Config::from_toml_str(&charger_toml("kind = \"simulated\"\nphases = 2")).unwrap();

    let Some(ChargerConfig {
        kind: ChargerKind::Simulated { phases, .. },
        ..
    }) = config.charger
    else {
        panic!("a simulated charger was configured");
    };
    assert_eq!(phases, PhaseMode::Three);
    assert!(
        warnings.iter().any(|w| w.contains("charger.phases")),
        "{warnings:?}"
    );
}

#[test]
fn the_charger_never_leaks_into_session_config() {
    let (with, _) = Config::from_toml_str(&charger_toml("kind = \"simulated\"")).unwrap();
    let (without, _) = Config::from_toml_str(&minimal_virtual_toml()).unwrap();
    assert_eq!(with.session(), without.session());
}

#[test]
fn the_virtual_example_config_parses_with_zero_warnings() {
    let (config, warnings) =
        Config::from_toml_str(include_str!("../config.example.virtual.toml")).unwrap();
    assert_eq!(warnings, Vec::<String>::new(), "{warnings:?}");
    assert!(
        matches!(
            config.charger,
            Some(ChargerConfig {
                kind: ChargerKind::Simulated { .. },
                ..
            })
        ),
        "the simulator example runs a simulated charger"
    );
}

/// A session row journalled before floor charging existed replays with it
/// off: that build never charged from the grid.
#[test]
fn a_session_row_without_floor_charge_power_reads_as_off() {
    let mut json = serde_json::to_value(SessionConfig::test_default()).unwrap();
    json.as_object_mut().unwrap().remove("floor_charge_power");

    let session: SessionConfig = serde_json::from_value(json).unwrap();

    assert_eq!(session.floor_charge_power, FloorChargePower::OFF);
}
