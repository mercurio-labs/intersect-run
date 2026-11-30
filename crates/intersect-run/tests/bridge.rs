use super::coordinator::{manager, plan};
use intersect_run::{
    bridge::{BridgeComponent, ProcessTransport, Transport, fmpy_command},
    component::{Causality, Component, ComponentError, Delivery, StepReason, Values},
    coordinator::{Coordinator, Plan},
    signal_trace::EntryKind,
};
use serde_json::{Value, json};
use std::{cell::RefCell, error::Error, path::Path, process::Command, rc::Rc};

type Outcome = Result<(), Box<dyn Error>>;

/// Answers from a script and keeps what it was asked.
struct Scripted {
    asked: Rc<RefCell<Vec<Value>>>,
}

impl Transport for Scripted {
    fn call(&mut self, request: &Value) -> Result<Value, String> {
        self.asked.borrow_mut().push(request.clone());
        Ok(match request["op"].as_str() {
            Some("describe") => json!({"descriptor": {
                "id": "plant", "kind": "example.remote@1",
                "time": {"nanosPerTick": 1_000_000},
                "variables": [{"name": "level", "causality": "output",
                               "variability": "continuous", "type": "real"}],
                "events": [{"name": "Open", "direction": "in"}]
            }}),
            Some("get") => json!({"values": {"level": 1.5}}),
            Some("deliver") => json!({"applied": request["event"] == "Open", "reason": "closed"}),
            Some("step") => json!({"reached": request["until"], "reason": "reached"}),
            Some("set") => json!({"error": "level is not an input"}),
            Some("bad") => return Err("connection lost".into()),
            _ => json!({}),
        })
    }
}

#[test]
fn a_bridge_forwards_each_call_as_one_request() -> Outcome {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let transport = Scripted {
        asked: Rc::clone(&asked),
    };
    let parameters = Values::from([("gain".into(), json!(2))]);
    let mut plant = BridgeComponent::connect(transport, &parameters)?;
    assert_eq!(plant.describe().id, "plant");
    assert_eq!(
        plant.describe().variable("level").map(|v| v.causality),
        Some(Causality::Output)
    );
    // The host says which model elements the far side stands for.
    plant.set_elements(
        Some("Plant::tank".into()),
        &[("level".to_owned(), "Plant::tank::level".to_owned())].into(),
    )?;
    assert_eq!(plant.describe().element.as_deref(), Some("Plant::tank"));
    assert_eq!(
        plant
            .describe()
            .variable("level")
            .and_then(|v| v.element.as_deref()),
        Some("Plant::tank::level")
    );
    assert!(matches!(
        plant.set_elements(None, &[("depth".to_owned(), "x".to_owned())].into()),
        Err(ComponentError::UnknownVariable(name)) if name == "depth"
    ));
    plant.initialize(0)?;
    assert_eq!(plant.get(&["level"])?["level"], json!(1.5));
    assert_eq!(plant.deliver("Open")?, Delivery::Applied);
    assert_eq!(plant.deliver("Shut")?, Delivery::Rejected("closed".into()));
    let step = plant.step(250)?;
    assert_eq!((step.reached, step.reason), (250, StepReason::Reached));
    // A reply with an error member fails the call and names the far side.
    let refused = plant.set(&Values::from([("level".into(), json!(1))]));
    assert!(matches!(
        refused,
        Err(ComponentError::Input(message)) if message == "bridge: level is not an input"
    ));
    assert_eq!(plant.explain(), None);
    plant.terminate()?;
    let ops = asked
        .borrow()
        .iter()
        .map(|request| request["op"].as_str().unwrap_or("").to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        ops,
        [
            "describe",
            "parameters",
            "initialize",
            "get",
            "deliver",
            "deliver",
            "step",
            "set",
            "terminate"
        ]
    );
    assert_eq!(asked.borrow()[1]["values"], json!({"gain": 2}));
    Ok(())
}

#[test]
fn a_process_that_cannot_start_or_answer_is_an_error_not_a_hang() {
    let missing = ProcessTransport::spawn(Command::new("/nonexistent/intersect-bridge"));
    assert!(missing.is_err_and(|error| error.contains("could not start")));
    // `true` exits without answering, so the first request finds no reply.
    let silent = ProcessTransport::spawn(Command::new("true"))
        .map_err(ComponentError::Input)
        .and_then(|transport| BridgeComponent::connect(transport, &Values::new()).map(drop));
    assert!(matches!(silent, Err(ComponentError::Input(_))));
}

/// The real FMU under the coordinator. Set `INTERSECT_FMPY_PYTHON` to a Python
/// with FMPy and `INTERSECT_BATTERY_FMU` to the battery example's FMU.
#[test]
#[ignore = "needs FMPy and Battery.fmu"]
fn the_battery_fmu_and_its_manager_reproduce_the_recorded_transition() -> Outcome {
    let python = std::env::var("INTERSECT_FMPY_PYTHON")?;
    let fmu = std::env::var("INTERSECT_BATTERY_FMU")?;
    // The runner is started from the copy built into the crate.
    let command = fmpy_command(Path::new(&python), Path::new(&fmu), "battery", 1_000_000);
    let battery = BridgeComponent::connect(ProcessTransport::spawn(command)?, &Values::new())?;

    let descriptor = battery.describe().clone();
    assert_eq!(descriptor.kind, "fmi.cs@2");
    let load = descriptor
        .variable("loadPower")
        .ok_or("loadPower is declared")?;
    assert_eq!(load.causality, Causality::Input);
    assert_eq!(
        load.unit.as_ref().map(|unit| unit.label.as_str()),
        Some("W")
    );
    assert_eq!(
        descriptor.variable("capacity").map(|v| v.causality),
        Some(Causality::Parameter)
    );

    let plan: Plan = serde_json::from_value(plan())?;
    let trace = Coordinator::new(plan, vec![Box::new(battery), manager()?])?.run()?;
    let delivered = trace
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::EventDelivered)
        .map(|entry| (entry.time, entry.label.clone()))
        .collect::<Vec<_>>();
    assert_eq!(delivered, [(43_000, "BatteryLow".to_owned())]);
    let id = |variable: &str| {
        trace
            .signals
            .iter()
            .find(|signal| signal.variable == variable)
            .map(|signal| signal.id)
            .ok_or("signal is recorded")
    };
    let (charge, load, state) = (id("charge")?, id("loadPower")?, id("state")?);
    assert_eq!(trace.at(43_000)[&state], &json!("LowPower"));
    assert_eq!(trace.at(43_000)[&load].as_f64(), Some(10.0));
    let level = |time| trace.at(time)[&charge].as_f64().ok_or("charge is a number");
    assert!((level(0)? - 0.285).abs() < 1e-9);
    assert!(level(42_000)? > 0.2 && level(43_000)? < 0.2);
    assert!((level(70_000)? - 0.1855).abs() < 1e-6, "{}", level(70_000)?);
    Ok(())
}
