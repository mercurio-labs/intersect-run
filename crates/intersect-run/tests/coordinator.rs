use intersect_run::{
    Time,
    component::{
        Causality, Component, ComponentError, Delivery, Descriptor, StepReason, StepResult,
        TimeSpec, Unit, ValueType, Values, Variability, Variable,
    },
    coordinator::{Coordinator, Plan},
    signal_trace::{EntryKind, SignalTrace},
    state_machine,
};
use serde_json::{Value, json};
use std::error::Error;

type Outcome = Result<(), Box<dyn Error>>;

/// An ideal energy store: `der(charge) = -loadPower / capacity`, as in the
/// battery example's Modelica source. Its tick is one millisecond.
pub(super) struct Battery {
    descriptor: Descriptor,
    capacity: f64,
    charge: f64,
    load: f64,
    now: Time,
}

pub(super) fn unit(label: &str, base: &[(&str, i8)]) -> Option<Unit> {
    Some(Unit {
        label: label.into(),
        base: base
            .iter()
            .map(|(symbol, power)| ((*symbol).into(), *power))
            .collect(),
        factor: None,
        offset: None,
    })
}

impl Battery {
    pub(super) fn new(nanos_per_tick: u64) -> Self {
        let variable = |name: &str, causality, unit| Variable {
            name: name.into(),
            causality,
            variability: Variability::Continuous,
            value_type: ValueType::Real,
            unit,
            element: Some(format!("BatteryDemo::Station::battery::{name}")),
            start: None,
            value_elements: Default::default(),
        };
        Self {
            descriptor: Descriptor {
                id: "battery".into(),
                kind: "example.battery@1".into(),
                element: Some("BatteryDemo::Station::battery".into()),
                digest: None,
                time: TimeSpec {
                    nanos_per_tick,
                    early_return: false,
                },
                capabilities: vec![],
                variables: vec![
                    variable("charge", Causality::Output, unit("1", &[])),
                    variable(
                        "loadPower",
                        Causality::Input,
                        unit("W", &[("kg", 1), ("m", 2), ("s", -3)]),
                    ),
                ],
                events: vec![],
            },
            capacity: 20_000.0,
            charge: 0.285,
            load: 0.0,
            now: 0,
        }
    }
}

impl Component for Battery {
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
            .map(|name| match *name {
                "charge" => Ok(((*name).into(), json!(self.charge))),
                "loadPower" => Ok(((*name).into(), json!(self.load))),
                other => Err(ComponentError::UnknownVariable(other.into())),
            })
            .collect()
    }
    fn deliver(&mut self, _: &str) -> Result<Delivery, ComponentError> {
        Ok(Delivery::Rejected("a battery accepts no events".into()))
    }
    fn step(&mut self, until: Time) -> Result<StepResult, ComponentError> {
        let seconds = (until - self.now) as f64 * self.descriptor.time.nanos_per_tick as f64 / 1e9;
        self.charge -= self.load * seconds / self.capacity;
        self.now = until;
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

/// The engine input the KerML lowering produces for `BatteryDemo::PowerManager`.
pub(super) fn manager() -> Result<Box<dyn Component>, ComponentError> {
    state_machine::instantiate(&manager_input(), &Values::new())
}

pub(super) fn manager_input() -> Value {
    let parameter = |name: &str, value: i64| {
        json!({"name": name, "type": "int", "value": value,
               "element": format!("BatteryDemo::PowerManager::{name}")})
    };
    json!({
            "id": "manager",
            "element": "BatteryDemo::PowerManager",
            "nanosPerTick": 1_000_000,
            "chart": {
                "initial": "Normal",
                "states": [{"id": "Normal"}, {"id": "LowPower"}],
                "transitions": [
                    {"id": "conserve", "from": "Normal", "event": "BatteryLow", "to": "LowPower"}
                ],
                "immediate": true
            },
            "elements": {"transitions": {"conserve": "BatteryDemo::PowerManager::conserve"}},
            "parameters": [
                parameter("thresholdPercent", 20),
                parameter("earlyThresholdPercent", 25),
                parameter("normalWatts", 40),
                parameter("lowPowerWatts", 10)
            ]
    })
}

/// `BatteryPower.bind` as a plan: one clock, one threshold rule, one
/// state-selected output.
pub(super) fn plan() -> Value {
    json!({
        "name": "BatteryPower",
        "digest": "sha256:a5d101",
        "nanosPerTick": 1_000_000,
        "step": 1000,
        "end": 70_000,
        "events": [{
            "id": "ThresholdEvent-2",
            "signal": "battery.charge",
            "below": "manager.thresholdPercent",
            "scale": 0.01,
            "then": {"send": {"event": "BatteryLow", "to": "manager"}}
        }],
        "outputs": [{
            "id": "StateOutput-5",
            "target": "battery.loadPower",
            "selector": "manager.state",
            "cases": {
                "Normal": {"from": "manager.normalWatts"},
                "LowPower": {"from": "manager.lowPowerWatts"}
            }
        }],
        "record": ["battery.charge", "battery.loadPower", "manager.state"]
    })
}

fn run(plan: Value) -> Result<SignalTrace, Box<dyn Error>> {
    let plan: Plan = serde_json::from_value(plan)?;
    Ok(Coordinator::new(plan, vec![Box::new(Battery::new(1_000_000)), manager()?])?.run()?)
}

#[test]
fn the_battery_and_its_manager_reproduce_the_recorded_transition() -> Outcome {
    let trace = run(plan())?;
    assert_eq!(trace.format, "intersect.run.trace.v2");
    let signal = |component: &str, variable: &str| {
        trace
            .signals
            .iter()
            .find(|signal| signal.component == component && signal.variable == variable)
            .map(|signal| signal.id)
            .ok_or("signal is recorded")
    };
    let (charge, load, state) = (
        signal("battery", "charge")?,
        signal("battery", "loadPower")?,
        signal("manager", "state")?,
    );

    // The recorded run sends BatteryLow once, at 43 s.
    let events = trace
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::EventDelivered)
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 1);
    let event = events[0];
    assert_eq!((event.time, event.label.as_str()), (43_000, "BatteryLow"));
    assert_eq!(event.component.as_deref(), Some("manager"));
    let cause = event.cause.as_ref().ok_or("the event has a cause")?;
    assert_eq!(cause.rule.as_deref(), Some("ThresholdEvent-2"));
    assert_eq!(
        cause.element.as_deref(),
        Some("BatteryDemo::PowerManager::conserve")
    );

    let at = |time| trace.at(time);
    assert_eq!(at(0)[&load], &json!(40.0));
    assert_eq!(at(42_000)[&state], &json!("Normal"));
    assert_eq!(at(43_000)[&state], &json!("LowPower"));
    assert_eq!(at(43_000)[&load], &json!(10.0));
    let level = |time| at(time)[&charge].as_f64().ok_or("charge is a number");
    assert!((level(0)? - 0.285).abs() < 1e-12);
    assert!(level(42_000)? > 0.2 && level(43_000)? < 0.2);
    // 43 s at 40 W, then 27 s at 10 W, out of 20 kJ.
    assert!((level(70_000)? - (0.285 - 0.086 - 0.0135)).abs() < 1e-9);

    // One entry per communication point, plus the event and the end marker.
    assert_eq!(trace.entries.len(), 71 + 1 + 1);
    assert_eq!(trace.entries[0].kind, EntryKind::RunStart);
    assert_eq!(
        trace.entries.last().map(|entry| (entry.time, entry.kind)),
        Some((70_000, EntryKind::RunEnd))
    );
    let elements = trace.by_element(43_000);
    assert_eq!(
        elements["BatteryDemo::PowerManager"]["state"],
        &json!("LowPower")
    );
    assert!(elements.contains_key("BatteryDemo::Station::battery::charge"));
    Ok(())
}

#[test]
fn the_same_plan_and_components_give_the_same_trace() -> Outcome {
    let first = serde_json::to_string(&run(plan())?)?;
    assert_eq!(first, serde_json::to_string(&run(plan())?)?);
    Ok(())
}

#[test]
fn a_component_with_a_finer_tick_is_stepped_in_its_own_ticks() -> Outcome {
    let plan: Plan = serde_json::from_value(plan())?;
    // The battery counts microseconds; the plan and the manager count milliseconds.
    let trace = Coordinator::new(plan, vec![Box::new(Battery::new(1_000)), manager()?])?.run()?;
    let delivered = trace
        .entries
        .iter()
        .find(|entry| entry.kind == EntryKind::EventDelivered)
        .map(|entry| entry.time);
    assert_eq!(delivered, Some(43_000));
    Ok(())
}

#[test]
fn a_rule_that_already_holds_fires_at_the_first_point_and_only_once() -> Outcome {
    let mut early = plan();
    early["events"][0]["scale"] = json!(0.02);
    let trace = run(early)?;
    let delivered = trace
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::EventDelivered)
        .map(|entry| entry.time)
        .collect::<Vec<_>>();
    assert_eq!(delivered, [0]);
    // The reaction is in effect before the first interval is integrated.
    assert_eq!(trace.entries[1].kind, EntryKind::RunStart);
    let load = trace
        .signals
        .iter()
        .find(|signal| signal.variable == "loadPower");
    let load = load.map(|signal| signal.id).ok_or("load is recorded")?;
    assert_eq!(trace.at(0)[&load], &json!(10.0));
    Ok(())
}

#[test]
fn a_plan_is_checked_against_the_descriptors_before_anything_runs() -> Outcome {
    let refuse = |change: &dyn Fn(&mut Value), nanos| -> Result<ComponentError, Box<dyn Error>> {
        let mut changed = plan();
        change(&mut changed);
        let plan: Plan = serde_json::from_value(changed)?;
        Coordinator::new(plan, vec![Box::new(Battery::new(nanos)), manager()?])
            .err()
            .ok_or_else(|| "the plan should be refused".into())
    };
    let ms = 1_000_000;
    assert!(matches!(
        refuse(&|plan| { plan["outputs"][0]["cases"].as_object_mut().map(|c| c.remove("LowPower")); }, ms)?,
        ComponentError::Input(message) if message.contains("one case per value")
    ));
    assert!(matches!(
        refuse(
            &|plan| plan["connections"] =
                json!([{"from": "manager.normalWatts", "to": "battery.loadPower"}]),
            ms
        )?,
        ComponentError::Type(_)
    ));
    assert!(matches!(
        refuse(&|plan| plan["outputs"][0]["target"] = json!("battery.charge"), ms)?,
        ComponentError::NotWritable(port) if port == "battery.charge"
    ));
    assert!(matches!(
        refuse(&|plan| plan["record"] = json!(["battery.voltage"]), ms)?,
        ComponentError::UnknownVariable(port) if port == "battery.voltage"
    ));
    assert!(matches!(
        refuse(&|plan| plan["events"][0]["then"]["send"]["event"] = json!("BatteryFull"), ms)?,
        ComponentError::Input(message) if message.contains("does not accept")
    ));
    assert!(matches!(
        refuse(&|plan| plan["events"][0]["then"]["send"]["to"] = json!("charger"), ms)?,
        ComponentError::Input(message) if message.contains("unknown component")
    ));
    assert!(matches!(
        refuse(&|plan| plan["end"] = json!(70_500), ms)?,
        ComponentError::Input(_)
    ));
    // A component tick that does not divide the plan's tick cannot be aligned.
    assert!(matches!(
        refuse(&|_| {}, 3_000_000)?,
        ComponentError::Input(message) if message.contains("does not divide")
    ));
    assert!(
        serde_json::from_value::<Plan>(json!({"name": "x", "nanosPerTick": 1, "step": 1,
        "end": 1, "record": ["nodot"]}))
        .is_err()
    );
    Ok(())
}

#[test]
fn a_machine_with_states_inside_a_state_names_the_innermost_as_its_state() -> Outcome {
    let mut machine = intersect_run::state_machine::instantiate(
        &json!({
            "id": "heater",
            "nanosPerTick": 1_000_000,
            "chart": {
                "initial": "Off",
                "states": [
                    {"id": "Off"},
                    {"id": "On", "initial": "Warm"},
                    {"id": "Warm", "parent": "On"},
                    {"id": "Hot", "parent": "On"}
                ],
                "transitions": [
                    {"id": "on", "from": "Off", "event": "Go", "to": "On"},
                    {"id": "heat", "from": "Warm", "event": "Next", "to": "Hot"},
                    {"id": "cool", "from": "Hot", "event": "Stop", "to": "Warm"},
                    {"id": "off", "from": "On", "event": "Stop", "to": "Off"}
                ],
                "immediate": true
            },
            "elements": {"states": {"Off": "k:off", "On": "k:on", "Hot": "k:hot"}}
        }),
        &Default::default(),
    )?;
    // `state` is never `On`, so `On` is not one of its values.
    let state = machine
        .describe()
        .variable("state")
        .ok_or("state is declared")?
        .clone();
    assert_eq!(
        serde_json::to_value(&state.value_type)?,
        json!({"enum": ["Off", "Warm", "Hot"]})
    );
    assert_eq!(
        state.value_elements.keys().collect::<Vec<_>>(),
        ["Hot", "Off"]
    );
    machine.initialize(0)?;
    let mut seen = Vec::new();
    for event in ["Go", "Next", "Stop", "Stop"] {
        machine.deliver(event)?;
        seen.push(machine.get(&["state"])?["state"].clone());
    }
    // In `Hot`, `Stop` is taken by `cool` before `off` is considered.
    assert_eq!(
        seen,
        [json!("Warm"), json!("Hot"), json!("Warm"), json!("Off")]
    );
    Ok(())
}
