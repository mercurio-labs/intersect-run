use super::{
    compose::units,
    coordinator::{manager, unit},
};
use intersect_run::{
    Time,
    bridge::{BridgeComponent, ProcessTransport, fmpy_command},
    component::{
        Causality, Component, ComponentError, Crossing, Delivery, Descriptor, EventDecl,
        EventDirection, StepReason, StepResult, TimeSpec, ValueType, Values, Variability, Variable,
    },
    compose::{Binding, Rule, Then},
    constants,
    coordinator::Coordinator,
    signal_trace::{EntryKind, SignalTrace},
};
use serde_json::json;
use std::{error::Error, path::Path};

type Outcome = Result<(), Box<dyn Error>>;

/// The reserve study's binding. `criterion` is declared here; the study
/// resolved it through its catalog.
const RESERVE: &str = r#"binding ReserveMeasurement {
    battery is fmu "catalog:EventStation.ReserveBattery"
    load is fmu "catalog:EventStation.Load"
    manager is sysml "BatteryDemo::PowerManager"
    criterion is sysml "BatteryDemo::ChargeReserve"

    when battery.charge crosses below manager.thresholdPercent %
        send BatteryLow to manager

    when battery.charge crosses below criterion.reservePercent %
        record ReserveReached

    set load.requestedPower from manager.state {
        Normal gives manager.normalWatts W
        LowPower gives manager.lowPowerWatts W
    }
    connect load.actualPower to battery.loadPower

    record battery.charge, load.actualPower every 1 s
    record each transition
}
"#;

fn real(name: &str, causality: Causality, label: &str) -> Variable {
    let watt = [("kg", 1), ("m", 2), ("s", -3)];
    Variable {
        name: name.into(),
        causality,
        variability: if causality == Causality::Parameter {
            Variability::Fixed
        } else {
            Variability::Continuous
        },
        value_type: ValueType::Real,
        unit: unit(label, if label == "W" { &watt } else { &[] }),
        element: None,
        start: None,
        value_elements: Default::default(),
    }
}

/// `EventStation.ReserveBattery`: it drains at the load it is given and stops
/// its step at the tick its charge reaches either level.
struct ReserveBattery {
    descriptor: Descriptor,
    /// Each level with the event that reports it and whether charge is at or below it.
    levels: [(f64, &'static str, bool); 2],
    charge: f64,
    load: f64,
    now: Time,
}

impl ReserveBattery {
    fn new(threshold: f64, reserve: f64) -> Self {
        let event = |name: &str, below: &str| EventDecl {
            name: name.into(),
            direction: EventDirection::Out,
            element: None,
            crossing: Some(Crossing {
                signal: "charge".into(),
                below: below.into(),
            }),
        };
        Self {
            descriptor: Descriptor {
                id: "battery".into(),
                kind: "example.reserve-battery@1".into(),
                element: None,
                digest: None,
                time: TimeSpec {
                    nanos_per_tick: 1_000_000,
                    early_return: true,
                },
                capabilities: vec![],
                variables: vec![
                    real("charge", Causality::Output, "1"),
                    real("loadPower", Causality::Input, "W"),
                    real("threshold", Causality::Parameter, "1"),
                    real("reserveThreshold", Causality::Parameter, "1"),
                ],
                events: vec![
                    event("low", "threshold"),
                    event("atReserve", "reserveThreshold"),
                ],
            },
            levels: [(threshold, "low", false), (reserve, "atReserve", false)],
            charge: 0.285,
            load: 0.0,
            now: 0,
        }
    }
}

impl Component for ReserveBattery {
    fn describe(&self) -> &Descriptor {
        &self.descriptor
    }
    fn initialize(&mut self, start: Time) -> Result<(), ComponentError> {
        self.now = start;
        Ok(())
    }
    fn set(&mut self, values: &Values) -> Result<(), ComponentError> {
        for (name, value) in values {
            match (name.as_str(), value.as_f64()) {
                ("loadPower", Some(watts)) => self.load = watts,
                _ => return Err(ComponentError::NotWritable(name.clone())),
            }
        }
        Ok(())
    }
    fn get(&self, names: &[&str]) -> Result<Values, ComponentError> {
        names
            .iter()
            .map(|name| {
                let value = match *name {
                    "charge" => self.charge,
                    "loadPower" => self.load,
                    "threshold" => self.levels[0].0,
                    "reserveThreshold" => self.levels[1].0,
                    other => return Err(ComponentError::UnknownVariable(other.into())),
                };
                Ok(((*name).into(), json!(value)))
            })
            .collect()
    }
    fn deliver(&mut self, _: &str) -> Result<Delivery, ComponentError> {
        Ok(Delivery::Rejected("a battery accepts no events".into()))
    }
    fn step(&mut self, until: Time) -> Result<StepResult, ComponentError> {
        let rate = self.load / 20_000.0 / 1000.0; // charge per tick
        // The first level still above which the charge would fall within this step.
        let stop = self
            .levels
            .iter()
            .filter(|(level, _, below)| !below && rate > 0.0 && self.charge > *level)
            .map(|(level, _, _)| self.now + ((self.charge - level) / rate).round() as Time)
            .filter(|tick| *tick <= until)
            .min();
        let reached = stop.unwrap_or(until);
        self.charge -= rate * (reached - self.now) as f64;
        self.now = reached;
        let mut events = Vec::new();
        for (level, event, below) in &mut self.levels {
            if !*below && self.charge <= *level + 1e-12 {
                *below = true;
                events.push((*event).to_owned());
            }
        }
        Ok(StepResult {
            reached,
            events,
            reason: if reached < until {
                StepReason::EarlyReturn
            } else {
                StepReason::Reached
            },
        })
    }
    fn terminate(&mut self) -> Result<(), ComponentError> {
        Ok(())
    }
}

/// `EventStation.Load`: `actualPower = max(0, requestedPower)`.
struct Load {
    descriptor: Descriptor,
    requested: f64,
}

impl Load {
    fn new() -> Self {
        Self {
            descriptor: Descriptor {
                id: "load".into(),
                kind: "example.load@1".into(),
                element: None,
                digest: None,
                time: TimeSpec {
                    nanos_per_tick: 1_000_000,
                    early_return: false,
                },
                capabilities: vec![],
                variables: vec![
                    real("requestedPower", Causality::Input, "W"),
                    real("actualPower", Causality::Output, "W"),
                ],
                events: vec![],
            },
            requested: 0.0,
        }
    }
}

impl Component for Load {
    fn describe(&self) -> &Descriptor {
        &self.descriptor
    }
    fn initialize(&mut self, _: Time) -> Result<(), ComponentError> {
        Ok(())
    }
    fn set(&mut self, values: &Values) -> Result<(), ComponentError> {
        self.requested = values
            .get("requestedPower")
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| ComponentError::NotWritable("load".into()))?;
        Ok(())
    }
    fn get(&self, names: &[&str]) -> Result<Values, ComponentError> {
        names
            .iter()
            .map(|name| match *name {
                "requestedPower" => Ok(((*name).into(), json!(self.requested))),
                "actualPower" => Ok(((*name).into(), json!(self.requested.max(0.0)))),
                other => Err(ComponentError::UnknownVariable(other.into())),
            })
            .collect()
    }
    fn deliver(&mut self, _: &str) -> Result<Delivery, ComponentError> {
        Ok(Delivery::Rejected("a load accepts no events".into()))
    }
    fn step(&mut self, until: Time) -> Result<StepResult, ComponentError> {
        Ok(StepResult {
            reached: until,
            events: vec![],
            reason: StepReason::Reached,
        })
    }
    fn terminate(&mut self) -> Result<(), ComponentError> {
        Ok(())
    }
}

fn criterion() -> Result<Box<dyn Component>, ComponentError> {
    constants::instantiate(
        &json!({
            "id": "criterion",
            "element": "BatteryDemo::ChargeReserve",
            "nanosPerTick": 1_000_000,
            "parameters": [
                {"name": "reservePercent", "type": "int", "value": 10,
                 "element": "BatteryDemo::ChargeReserve::reservePercent"},
                {"name": "minimumSeconds", "type": "int", "value": 300}
            ]
        }),
        &Values::new(),
    )
}

/// Run the study as the host does: resolve the binding against the
/// components' descriptors, then let `apply` give the battery its levels.
fn run_study<B: Component + 'static>(
    source: &str,
    mut battery: B,
    load: Box<dyn Component>,
    apply: impl FnOnce(&mut B, &Values) -> Result<(), ComponentError>,
) -> Result<SignalTrace, Box<dyn Error>> {
    let binding = Binding::parse(source)?;
    let (manager, criterion) = (manager()?, criterion()?);
    let plan = binding.plan(
        &[
            battery.describe(),
            load.describe(),
            manager.describe(),
            criterion.describe(),
        ],
        &units(),
        1_000_000,
        340_000,
    )?;
    let levels = plan
        .levels
        .iter()
        .map(|level| (level.parameter.variable.clone(), json!(level.value)))
        .collect();
    apply(&mut battery, &levels)?;
    Ok(Coordinator::new(plan, vec![Box::new(battery), load, manager, criterion])?.run()?)
}

fn study(source: &str, apply_levels: bool) -> Result<SignalTrace, Box<dyn Error>> {
    run_study(
        source,
        ReserveBattery::new(0.0, 0.0),
        Box::new(Load::new()),
        |battery, levels| {
            if apply_levels {
                for (level, name) in battery
                    .levels
                    .iter_mut()
                    .zip(["threshold", "reserveThreshold"])
                {
                    level.0 = levels[name].as_f64().unwrap_or(f64::NAN);
                }
            }
            Ok(())
        },
    )
}

fn moment(trace: &SignalTrace, kind: EntryKind, label: &str) -> Option<Time> {
    trace
        .entries
        .iter()
        .find(|entry| entry.kind == kind && entry.label == label)
        .map(|entry| entry.time)
}

#[test]
fn the_reserve_binding_parses_crossings_and_takes_its_clock_from_record() -> Outcome {
    let binding = Binding::parse(RESERVE)?;
    assert_eq!(binding.every, (1.0, "s".into()));
    assert_eq!(binding.participants.len(), 4);
    // A participant may say which model element it stands for.
    let placed = Binding::parse(&RESERVE.replace(
        "\"catalog:EventStation.Load\"",
        "\"catalog:EventStation.Load\" for \"BatteryDemo::station::load\"",
    ))?;
    let elements = placed
        .participants
        .iter()
        .map(|participant| participant.element.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(
        elements,
        [None, Some("BatteryDemo::station::load"), None, None]
    );
    let unquoted = Binding::parse(&RESERVE.replace(
        "\"catalog:EventStation.Load\"",
        "\"catalog:EventStation.Load\" for station",
    ));
    assert!(unquoted.is_err_and(|error| {
        error
            .to_string()
            .starts_with("line 3: expected a quoted model element")
    }));
    let thens = binding
        .rules
        .iter()
        .filter_map(|(rule, _, _)| match rule {
            Rule::Crossing { then, .. } => Some(then.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        thens,
        [
            Then::Send {
                event: "BatteryLow".into(),
                to: "manager".into()
            },
            Then::Record("ReserveReached".into())
        ]
    );
    assert!(
        binding
            .rules
            .iter()
            .any(|(rule, _, _)| *rule == Rule::RecordTransitions)
    );
    Ok(())
}

#[test]
fn the_reserve_study_reaches_reserve_at_the_time_the_battery_reports() -> Outcome {
    // Switching at 20 % and at 25 %, as the study compares them.
    for (source, low, reserve) in [
        (RESERVE.to_owned(), 42_500, 242_500),
        (
            RESERVE.replace("manager.thresholdPercent", "manager.earlyThresholdPercent"),
            17_500,
            317_500,
        ),
    ] {
        let trace = study(&source, true)?;
        assert_eq!(
            moment(&trace, EntryKind::EventDelivered, "BatteryLow"),
            Some(low)
        );
        assert_eq!(
            moment(&trace, EntryKind::EventEmitted, "ReserveReached"),
            Some(reserve)
        );
        let delivered = trace
            .entries
            .iter()
            .find(|entry| entry.kind == EntryKind::EventDelivered)
            .and_then(|entry| entry.cause.clone())
            .ok_or("the transition has no cause")?;
        assert_eq!(
            delivered.rule.as_deref(),
            Some("ReserveMeasurement.bind:7-8")
        );
        assert_eq!(
            delivered.element.as_deref(),
            Some("BatteryDemo::PowerManager::conserve")
        );
        // The recorded moment answers to the attribute that set its level.
        let reached = trace
            .entries
            .iter()
            .find(|entry| entry.kind == EntryKind::EventEmitted)
            .and_then(|entry| entry.cause.clone())
            .ok_or("the moment has no cause")?;
        assert_eq!(
            reached.element.as_deref(),
            Some("BatteryDemo::ChargeReserve::reservePercent")
        );
        // The load changes at the crossing, not at the next recording point.
        let power = trace
            .signals
            .iter()
            .find(|signal| signal.variable == "actualPower")
            .ok_or("actualPower is not recorded")?
            .id;
        let changed = trace
            .entries
            .iter()
            .filter(|entry| entry.values.contains_key(&power))
            .map(|entry| (entry.time, entry.values[&power].clone()))
            .collect::<Vec<_>>();
        assert_eq!(changed, [(0, json!(40.0)), (low, json!(10.0))]);
        // One reading per second, plus the two moments between them.
        let samples = trace
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::RunStart | EntryKind::Sample))
            .count();
        assert_eq!(samples, 341 + 2);
        assert_eq!(trace.entries.last().map(|entry| entry.time), Some(340_000));
    }
    Ok(())
}

#[test]
fn a_five_second_recording_does_not_move_the_moments() -> Outcome {
    let trace = study(&RESERVE.replace("every 1 s", "every 5 s"), true)?;
    assert_eq!(
        moment(&trace, EntryKind::EventDelivered, "BatteryLow"),
        Some(42_500)
    );
    assert_eq!(
        moment(&trace, EntryKind::EventEmitted, "ReserveReached"),
        Some(242_500)
    );
    Ok(())
}

#[test]
fn a_level_the_host_did_not_apply_stops_the_run() -> Outcome {
    let error = study(RESERVE, false)
        .err()
        .ok_or("the run should be refused")?;
    assert!(
        error
            .to_string()
            .contains("battery.threshold holds 0, and the plan needs 0.2")
    );
    Ok(())
}

#[test]
fn crossing_problems_are_reported_with_their_line() -> Outcome {
    let resolve = |source: &str| -> Result<String, Box<dyn Error>> {
        let (battery, load, manager, criterion) = (
            ReserveBattery::new(0.2, 0.1),
            Load::new(),
            manager()?,
            criterion()?,
        );
        Ok(Binding::parse(source)?
            .plan(
                &[
                    battery.describe(),
                    load.describe(),
                    manager.describe(),
                    criterion.describe(),
                ],
                &units(),
                1_000_000,
                340_000,
            )
            .err()
            .map(|error| error.to_string())
            .ok_or("the binding should not resolve")?)
    };
    // The load finds no crossings of its own.
    assert!(
        resolve(&RESERVE.replace(
            "when battery.charge crosses below criterion",
            "when load.actualPower crosses below criterion"
        ))?
        .starts_with("line 10: load reports no crossing of load.actualPower")
    );
    // A level that moves during the run cannot be given to the battery beforehand.
    assert!(
        resolve(&RESERVE.replace("criterion.reservePercent %", "load.actualPower"))?
            .starts_with("line 10: load.actualPower must be a parameter with a number")
    );
    let third = RESERVE.replace(
        "    set load",
        "    when battery.charge crosses below criterion.minimumSeconds %\n        record Third\n    set load",
    );
    assert!(resolve(&third)?.contains("battery reports no further crossing"));
    let parse = |source: &str| Binding::parse(source).err().map(|error| error.to_string());
    assert!(
        parse("binding B { every 1 s { when a.b crosses below c.d send E to c } }")
            .ok_or("refused")?
            .contains("outside the `every` block")
    );
    assert!(
        parse("binding B { record a.b every 1 s record a.c every 2 s }")
            .ok_or("refused")?
            .contains("one clock")
    );
    Ok(())
}

/// The study's own FMUs under the coordinator: an FMI 3.0 battery that stops
/// at its crossings and an FMI 2.0 load that follows it. Set
/// `INTERSECT_FMPY_PYTHON` to a Python with FMPy, and
/// `INTERSECT_RESERVE_BATTERY_FMU` and `INTERSECT_LOAD_FMU` to the FMUs built
/// from `EventStation.mo`.
#[test]
#[ignore = "needs FMPy and the EventStation FMUs"]
fn the_reserve_study_runs_its_fmus_to_the_published_times() -> Outcome {
    let python = std::env::var("INTERSECT_FMPY_PYTHON")?;
    let connect = |variable: &str, id: &str, crossings: &[&str]| -> Result<_, Box<dyn Error>> {
        let mut command = fmpy_command(
            Path::new(&python),
            Path::new(&std::env::var(variable)?),
            id,
            1_000_000,
        );
        for crossing in crossings {
            command.args(["--crossing", crossing]);
        }
        Ok(BridgeComponent::connect(
            ProcessTransport::spawn(command)?,
            &Values::new(),
        )?)
    };
    for (source, low, reserve) in [
        (RESERVE.to_owned(), 42_500, 242_500),
        (
            RESERVE.replace("manager.thresholdPercent", "manager.earlyThresholdPercent"),
            17_500,
            317_500,
        ),
        (RESERVE.replace("every 1 s", "every 5 s"), 42_500, 242_500),
    ] {
        let battery = connect(
            "INTERSECT_RESERVE_BATTERY_FMU",
            "battery",
            &["charge:threshold:low", "charge:reserveThreshold:atReserve"],
        )?;
        assert_eq!(battery.describe().kind, "fmi.cs@3");
        assert!(battery.describe().time.early_return);
        let load = connect("INTERSECT_LOAD_FMU", "load", &[])?;
        assert_eq!(load.describe().kind, "fmi.cs@2");
        let trace = run_study(&source, battery, Box::new(load), |battery, levels| {
            battery.parameters(levels)
        })?;
        assert_eq!(
            moment(&trace, EntryKind::EventDelivered, "BatteryLow"),
            Some(low)
        );
        assert_eq!(
            moment(&trace, EntryKind::EventEmitted, "ReserveReached"),
            Some(reserve)
        );
    }
    Ok(())
}
