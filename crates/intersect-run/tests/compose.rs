use super::coordinator::{Battery, manager, unit};
use intersect_run::{
    bridge::{BridgeComponent, ProcessTransport},
    component::{Component, Descriptor, Unit, Values},
    compose::{Binding, Rule},
    coordinator::Coordinator,
    signal_trace::{EntryKind, SignalTrace},
};
use serde_json::json;
use std::{collections::BTreeMap, error::Error, process::Command};

type Outcome = Result<(), Box<dyn Error>>;

/// The battery example's binding, as authored.
const BATTERY_POWER: &str = r#"binding BatteryPower {
    battery is fmu "catalog:Battery"
    manager is sysml "BatteryDemo::PowerManager"

    every 1 s {
        when battery.charge falls below manager.thresholdPercent %
            send BatteryLow to manager

        set battery.loadPower from manager.state {
            Normal gives manager.normalWatts W
            LowPower gives manager.lowPowerWatts W
        }
    }
}
"#;

/// Units are data the host supplies; the binding language knows none.
pub(super) fn units() -> BTreeMap<String, Unit> {
    let scaled = |label: &str, base: &[(&str, i8)], factor: Option<f64>| {
        let mut unit = unit(label, base)?;
        unit.factor = factor;
        Some((label.to_owned(), unit))
    };
    let watt = [("kg", 1), ("m", 2), ("s", -3)];
    [
        scaled("1", &[], None),
        scaled("%", &[], Some(0.01)),
        scaled("W", &watt, None),
        scaled("kW", &watt, Some(1000.0)),
        scaled("s", &[("s", 1)], None),
        scaled("ms", &[("s", 1)], Some(0.001)),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn run(source: &str, battery: Box<dyn Component>) -> Result<SignalTrace, Box<dyn Error>> {
    let manager = manager()?;
    let binding = Binding::parse(source)?;
    let descriptors: Vec<Descriptor> = vec![battery.describe().clone(), manager.describe().clone()];
    let plan = binding.plan(
        &descriptors.iter().collect::<Vec<_>>(),
        &units(),
        1_000_000,
        70_000,
    )?;
    Ok(Coordinator::new(plan, vec![battery, manager])?.run()?)
}

fn delivered(trace: &SignalTrace) -> Vec<(u64, String)> {
    trace
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::EventDelivered)
        .map(|entry| (entry.time, entry.label.clone()))
        .collect()
}

#[test]
fn the_authored_battery_binding_parses_to_participants_a_clock_and_rules() -> Outcome {
    let binding = Binding::parse(BATTERY_POWER)?;
    assert_eq!(binding.name, "BatteryPower");
    let participants = binding
        .participants
        .iter()
        .map(|item| {
            (
                item.alias.as_str(),
                item.kind.as_str(),
                item.target.as_str(),
                item.line,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        participants,
        [
            ("battery", "fmu", "catalog:Battery", 2),
            ("manager", "sysml", "BatteryDemo::PowerManager", 3)
        ]
    );
    assert_eq!(binding.every, (1.0, "s".to_owned()));
    let lines = binding
        .rules
        .iter()
        .map(|(_, first, last)| (*first, *last))
        .collect::<Vec<_>>();
    assert_eq!(lines, [(6, 7), (9, 12)]);
    let Rule::Threshold {
        level: below,
        event,
        to,
        ..
    } = &binding.rules[0].0
    else {
        return Err("the first rule is a threshold".into());
    };
    assert_eq!(below.port.to_string(), "manager.thresholdPercent");
    assert_eq!(below.unit.as_deref(), Some("%"));
    assert_eq!((event.as_str(), to.as_str()), ("BatteryLow", "manager"));
    let Rule::StateOutput { cases, .. } = &binding.rules[1].0 else {
        return Err("the second rule is a state output".into());
    };
    let cases = cases
        .iter()
        .map(|(state, value)| {
            (
                state.as_str(),
                value.port.to_string(),
                value.unit.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        cases,
        [
            ("Normal", "manager.normalWatts".to_owned(), Some("W")),
            ("LowPower", "manager.lowPowerWatts".to_owned(), Some("W"))
        ]
    );
    Ok(())
}

#[test]
fn the_authored_binding_runs_and_names_its_source_lines_as_the_cause() -> Outcome {
    let trace = run(BATTERY_POWER, Box::new(Battery::new(1_000_000)))?;
    assert_eq!(
        trace.plan.as_ref().map(|plan| plan.name.as_str()),
        Some("BatteryPower")
    );
    assert_eq!(delivered(&trace), [(43_000, "BatteryLow".to_owned())]);
    let event = trace
        .entries
        .iter()
        .find(|entry| entry.kind == EntryKind::EventDelivered)
        .ok_or("the event is recorded")?;
    let cause = event.cause.as_ref().ok_or("the event has a cause")?;
    assert_eq!(cause.rule.as_deref(), Some("BatteryPower.bind:6-7"));
    assert_eq!(
        cause.element.as_deref(),
        Some("BatteryDemo::PowerManager::conserve")
    );
    // With no `record` rule, the trace holds what the rules read and write.
    let recorded = trace
        .signals
        .iter()
        .map(|signal| format!("{}.{}", signal.component, signal.variable))
        .collect::<Vec<_>>();
    assert_eq!(
        recorded,
        ["battery.charge", "battery.loadPower", "manager.state"]
    );
    Ok(())
}

#[test]
fn stated_units_scale_values_into_the_unit_of_the_port_they_reach() -> Outcome {
    // Reading the wattages as kilowatts drains the battery a thousand times faster.
    let kilowatts = BATTERY_POWER.replace("Watts W", "Watts kW");
    let trace = run(&kilowatts, Box::new(Battery::new(1_000_000)))?;
    assert_eq!(delivered(&trace), [(1_000, "BatteryLow".to_owned())]);
    // A 400 ms clock samples the same crossing a little earlier. The charge
    // reaches 20% at 42.5 s, between the samples at 42.4 s and 42.8 s.
    let faster = BATTERY_POWER.replace("every 1 s", "every 400 ms");
    let trace = run(&faster, Box::new(Battery::new(1_000_000)))?;
    assert_eq!(delivered(&trace), [(42_800, "BatteryLow".to_owned())]);
    // An explicit record rule replaces the default.
    let recording = BATTERY_POWER.replace(
        "    every 1 s {",
        "    record manager.state, battery.charge\n    every 1 s {",
    );
    let trace = run(&recording, Box::new(Battery::new(1_000_000)))?;
    assert_eq!(trace.signals.len(), 2);
    Ok(())
}

#[test]
fn binding_problems_are_reported_with_their_line() -> Outcome {
    let parse = |source: &str| Binding::parse(source).err().map(|error| error.to_string());
    let message = |source: &str| parse(source).ok_or("the binding should be refused");
    assert!(message("binding B { a is fmu \"x\" }")?.contains("needs a clock"));
    assert!(
        message(&BATTERY_POWER.replace("falls below", "crosses below"))?
            .starts_with("line 6: a crossing is not sampled")
    );
    assert!(
        message(&BATTERY_POWER.replace("\"catalog:Battery\"", "\"catalog:Battery"))?
            .starts_with("line 2: unterminated text")
    );
    assert!(
        message(&BATTERY_POWER.replace("manager is", "battery is"))?
            .starts_with("line 3: two participants are named battery")
    );
    assert!(
        message(&BATTERY_POWER.replace("send BatteryLow", "raise BatteryLow"))?
            .starts_with("line 7: expected `send`")
    );
    assert!(
        message("binding B { when a.b falls below c.d send E to c }")?
            .contains("inside an `every` block")
    );

    let resolve = |source: &str| -> Result<String, Box<dyn Error>> {
        let (battery, manager) = (Battery::new(1_000_000), manager()?);
        let descriptors = [battery.describe(), manager.describe()];
        Ok(Binding::parse(source)?
            .plan(&descriptors, &units(), 1_000_000, 70_000)
            .err()
            .map(|error| error.to_string())
            .ok_or("the binding should not resolve")?)
    };
    assert!(
        resolve(&BATTERY_POWER.replace("normalWatts W", "normalWatts s"))?.starts_with(
            "line 9: manager.normalWatts and battery.loadPower have different dimensions"
        )
    );
    assert!(
        resolve(&BATTERY_POWER.replace("normalWatts W", "normalWatts hp"))?
            .contains("unit hp is not in the unit table")
    );
    assert!(
        resolve(&BATTERY_POWER.replace("battery.charge", "battery.voltage"))?
            .starts_with("line 6: battery.voltage is not a variable of battery")
    );
    assert!(resolve(&BATTERY_POWER.replace("every 1 s", "every 1 W"))?.contains("not a time unit"));
    assert!(
        resolve(&BATTERY_POWER.replace("every 1 s", "every 0.0005 s"))?
            .contains("whole number of ticks")
    );
    assert!(
        resolve(&BATTERY_POWER.replace("every 1 s", "every 3 s"))?
            .contains("end on a communication point")
    );
    Ok(())
}

/// The authored binding with the real FMU. Set `INTERSECT_FMPY_PYTHON` to a
/// Python with FMPy and `INTERSECT_BATTERY_FMU` to the battery example's FMU.
#[test]
#[ignore = "needs FMPy and Battery.fmu"]
fn the_authored_binding_runs_the_battery_fmu() -> Outcome {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/bridges/fmpy_bridge.py");
    let mut command = Command::new(std::env::var("INTERSECT_FMPY_PYTHON")?);
    command.args([
        "-B",
        script,
        &std::env::var("INTERSECT_BATTERY_FMU")?,
        "--id",
        "battery",
    ]);
    let battery = BridgeComponent::connect(ProcessTransport::spawn(command)?, &Values::new())?;
    // The FMU declares no unit for charge and only a label for loadPower.
    assert_eq!(
        battery
            .describe()
            .variable("charge")
            .and_then(|v| v.unit.clone()),
        None
    );
    let trace = run(BATTERY_POWER, Box::new(battery))?;
    assert_eq!(delivered(&trace), [(43_000, "BatteryLow".to_owned())]);
    let load = trace
        .signals
        .iter()
        .find(|signal| signal.variable == "loadPower")
        .map(|signal| signal.id)
        .ok_or("load is recorded")?;
    assert_eq!(trace.at(43_000)[&load], &json!(10.0));
    Ok(())
}
