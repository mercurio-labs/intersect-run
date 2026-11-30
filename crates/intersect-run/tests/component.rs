use intersect_run::{
    Budgets, Policy, Profile, RunError, TraceMetadata,
    component::{
        Capability, Causality, Component, ComponentError, Delivery, Descriptor, EventDirection,
        Registry, StepReason, Unit, ValueType, Values,
    },
    signal_trace::{
        ComponentRef, EntryKind, ObservationSignal, PlanRef, SignalRecorder, SignalTrace,
    },
    state_machine::{
        self, Chart, ChartComponent, ChartHooks, ChartInput, ChartSpec, ScenarioLimits, TimedEvent,
    },
};
use serde_json::{Value, json};
use std::error::Error;

type Outcome = Result<(), Box<dyn Error>>;

fn stopwatch() -> Value {
    json!({
        "id": "watch",
        "element": "Watch::Stopwatch",
        "digest": "sha256:0123",
        "nanosPerTick": 1_000_000,
        "chart": {
            "initial": "idle",
            "states": [{"id": "idle"}, {"id": "running"}, {"id": "paused"}],
            "transitions": [
                {"id": "start", "from": "idle", "event": "Start", "to": "running"},
                {"id": "pause", "from": "running", "event": "Pause", "to": "paused"},
                {"id": "resume", "from": "paused", "event": "Start", "to": "running"},
                {"id": "reset", "from": "paused", "event": "Reset", "to": "idle"}
            ],
            "clock_state": "running"
        },
        "elements": {
            "transitions": {"pause": "Watch::Stopwatch::pause"},
            "states": {"running": "Watch::Stopwatch::running", "paused": "Watch::Stopwatch::paused"},
            "events": {"Start": "Watch::Start"}
        }
    })
}

fn registry() -> Result<Registry, ComponentError> {
    let mut registry = Registry::new();
    registry.register(state_machine::ENGINE_ID, state_machine::instantiate)?;
    Ok(registry)
}

/// The smallest coordinator: one component, a list of timed events.
fn drive(
    component: &mut dyn Component,
    events: &[(u64, &str)],
) -> Result<SignalTrace, ComponentError> {
    let descriptor = component.describe().clone();
    let recorded = ["state", "elapsed"];
    let mut recorder = SignalRecorder::new(
        Some(PlanRef {
            name: "stopwatch".into(),
            digest: None,
            locked: None,
        }),
        descriptor.time.nanos_per_tick,
    );
    recorder.add_component(&descriptor, &recorded)?;
    let id = Some(descriptor.id.as_str());
    component.initialize(0)?;
    recorder.record(
        0,
        EntryKind::RunStart,
        id,
        "",
        &component.get(&recorded)?,
        None,
    )?;
    for (at, event) in events {
        let step = component.step(*at)?;
        assert_eq!((step.reached, step.reason), (*at, StepReason::Reached));
        let kind = match component.deliver(event)? {
            Delivery::Applied => EntryKind::EventDelivered,
            Delivery::Rejected(_) => EntryKind::InputRejected,
        };
        recorder.record(
            *at,
            kind,
            id,
            event,
            &component.get(&recorded)?,
            component.explain(),
        )?;
    }
    component.terminate()?;
    Ok(recorder.finish())
}

#[test]
fn a_stopwatch_runs_through_a_component_and_writes_a_version_2_trace() -> Outcome {
    let mut watch =
        registry()?.instantiate(state_machine::ENGINE_ID, &stopwatch(), &Values::new())?;
    let trace = drive(
        watch.as_mut(),
        &[
            (10, "Start"),
            (25, "Pause"),
            (30, "Start"),
            (40, "Pause"),
            (41, "Lap"),
            (50, "Reset"),
        ],
    )?;

    assert_eq!(trace.format, "intersect.run.trace.v2");
    assert_eq!(trace.clock.nanos_per_tick, 1_000_000);
    assert_eq!(
        trace.components,
        [ComponentRef {
            id: "watch".into(),
            kind: "intersect.state-machine@1".into(),
            element: Some("Watch::Stopwatch".into()),
            digest: Some("sha256:0123".into()),
        }]
    );
    let signals = trace
        .signals
        .iter()
        .map(|signal| {
            (
                signal.id,
                signal.variable.as_str(),
                signal.element.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        signals,
        [(0, "state", Some("Watch::Stopwatch")), (1, "elapsed", None)]
    );

    let observed = trace
        .entries
        .iter()
        .map(|entry| (entry.time, entry.kind, json!(entry.values)))
        .collect::<Vec<_>>();
    use EntryKind::{EventDelivered, InputRejected, RunStart};
    assert_eq!(
        observed,
        [
            (0, RunStart, json!({"0": "idle", "1": 0})),
            (10, EventDelivered, json!({"0": "running"})),
            (25, EventDelivered, json!({"0": "paused", "1": 15})),
            (30, EventDelivered, json!({"0": "running"})),
            (40, EventDelivered, json!({"0": "paused", "1": 25})),
            (41, InputRejected, json!({})),
            (50, EventDelivered, json!({"0": "idle"})),
        ]
    );

    let pause = &trace.entries[2];
    let cause = pause.cause.as_ref().ok_or("the pause has a cause")?;
    assert_eq!(cause.element.as_deref(), Some("Watch::Stopwatch::pause"));
    assert_eq!(cause.label.as_deref(), Some("pause"));
    assert_eq!(trace.entries[5].cause, None);

    let slice = trace.at(27);
    assert_eq!(slice.get(&0), Some(&&json!("paused")));
    assert_eq!(slice.get(&1), Some(&&json!(15)));
    let elements = trace.by_element(35);
    assert_eq!(
        elements["Watch::Stopwatch"].get("state"),
        Some(&&json!("running"))
    );
    assert_eq!(elements.len(), 1);

    let wire = serde_json::to_value(&trace)?;
    assert_eq!(
        wire["entries"][2]["values"],
        json!({"0": "paused", "1": 15})
    );
    assert_eq!(wire["entries"][5].get("values"), None);
    assert_eq!(serde_json::from_value::<SignalTrace>(wire)?, trace);
    Ok(())
}

#[test]
fn the_chart_descriptor_declares_locals_events_and_element_keys() -> Outcome {
    let watch = ChartComponent::new(serde_json::from_value::<ChartInput>(stopwatch())?)?;
    let descriptor = watch.describe();
    assert!(descriptor.supports(Capability::Explain));
    assert!(descriptor.supports(Capability::SaveState));
    let state = descriptor.variable("state").ok_or("state is declared")?;
    assert_eq!(state.causality, Causality::Local);
    assert_eq!(
        state.value_type,
        ValueType::Enum(vec!["idle".into(), "running".into(), "paused".into()])
    );
    let events = descriptor
        .events
        .iter()
        .map(|event| (event.name.as_str(), event.element.as_deref()))
        .collect::<Vec<_>>();
    assert_eq!(
        events,
        [
            ("Start", Some("Watch::Start")),
            ("Pause", None),
            ("Reset", None)
        ]
    );
    assert!(descriptor.event("Start", EventDirection::In).is_some());
    assert!(descriptor.event("Start", EventDirection::Out).is_none());

    let wire = serde_json::to_value(descriptor)?;
    assert_eq!(wire["kind"], "intersect.state-machine@1");
    assert_eq!(
        wire["time"],
        json!({"nanosPerTick": 1_000_000, "earlyReturn": false})
    );
    assert_eq!(wire["capabilities"], json!(["explain", "saveState"]));
    assert_eq!(
        wire["variables"][0],
        json!({
            "name": "state", "causality": "local", "variability": "discrete",
            "type": {"enum": ["idle", "running", "paused"]}, "element": "Watch::Stopwatch",
            "valueElements": {"running": "Watch::Stopwatch::running",
                              "paused": "Watch::Stopwatch::paused"}
        })
    );
    assert_eq!(wire["variables"][1]["type"], "int");
    assert_eq!(wire["variables"][1].get("valueElements"), None);
    assert_eq!(&serde_json::from_value::<Descriptor>(wire)?, descriptor);
    Ok(())
}

#[test]
fn a_component_refuses_calls_outside_its_lifecycle_and_writes_to_locals() -> Outcome {
    let mut watch =
        registry()?.instantiate(state_machine::ENGINE_ID, &stopwatch(), &Values::new())?;
    assert!(matches!(
        watch.get(&["state"]),
        Err(ComponentError::Lifecycle(_))
    ));
    assert!(matches!(
        watch.deliver("Start"),
        Err(ComponentError::Lifecycle(_))
    ));
    watch.initialize(5)?;
    assert!(matches!(
        watch.initialize(5),
        Err(ComponentError::Lifecycle(_))
    ));
    assert_eq!(
        watch.set(&Values::from([("state".into(), json!("running"))])),
        Err(ComponentError::NotWritable("state".into()))
    );
    assert_eq!(
        watch.set(&Values::from([("speed".into(), json!(1))])),
        Err(ComponentError::UnknownVariable("speed".into()))
    );
    assert_eq!(
        watch.get(&["speed"]).err(),
        Some(ComponentError::UnknownVariable("speed".into()))
    );
    assert_eq!(
        watch.step(4).err(),
        Some(ComponentError::Run(RunError::PastEvent {
            now: 5,
            requested: 4
        }))
    );
    watch.step(8)?;
    watch.deliver("Start")?;
    watch.step(20)?;
    assert_eq!(watch.get(&["elapsed"])?["elapsed"], json!(12));
    watch.terminate()?;
    assert!(matches!(watch.step(30), Err(ComponentError::Lifecycle(_))));
    Ok(())
}

#[test]
fn a_guard_can_refuse_a_selected_transition() -> Outcome {
    let mut watch = ChartComponent::new(serde_json::from_value::<ChartInput>(stopwatch())?)?
        .with_guard(|source, event, target| {
            Ok((source, event, target) != ("paused", "Reset", "idle"))
        });
    watch.initialize(0)?;
    assert_eq!(watch.deliver("Start")?, Delivery::Applied);
    assert_eq!(watch.deliver("Pause")?, Delivery::Applied);
    assert!(matches!(watch.deliver("Reset")?, Delivery::Rejected(_)));
    assert_eq!(watch.get(&["state"])?["state"], json!("paused"));
    assert_eq!(watch.explain(), None);
    Ok(())
}

#[test]
fn the_registry_accepts_any_versioned_identifier_once() -> Outcome {
    let mut registry = registry()?;
    assert_eq!(
        registry.register(state_machine::ENGINE_ID, state_machine::instantiate),
        Err(ComponentError::DuplicateEngine(
            state_machine::ENGINE_ID.into()
        ))
    );
    assert_eq!(
        registry.register("state machine", state_machine::instantiate),
        Err(ComponentError::EngineId("state machine".into()))
    );
    // An identifier the shared catalog does not know is still installable,
    // but an engine must describe itself under the identifier it was asked for.
    registry.register("example.watch@7", state_machine::instantiate)?;
    assert_eq!(
        registry.ids().collect::<Vec<_>>(),
        ["example.watch@7", "intersect.state-machine@1"]
    );
    assert!(matches!(
        registry
            .instantiate("example.watch@7", &stopwatch(), &Values::new())
            .err(),
        Some(ComponentError::Descriptor(_))
    ));
    assert_eq!(
        registry
            .instantiate("intersect.ode@1", &stopwatch(), &Values::new())
            .err(),
        Some(ComponentError::UnknownEngine("intersect.ode@1".into()))
    );
    assert!(matches!(
        registry
            .instantiate(
                state_machine::ENGINE_ID,
                &json!({"id": "watch"}),
                &Values::new()
            )
            .err(),
        Some(ComponentError::Input(_))
    ));
    assert_eq!(
        registry
            .instantiate(
                state_machine::ENGINE_ID,
                &stopwatch(),
                &Values::from([("limit".into(), json!(3))])
            )
            .err(),
        Some(ComponentError::UnknownVariable("limit".into()))
    );
    Ok(())
}

#[test]
fn a_version_1_trace_is_read_through_a_supplied_signal_table() -> Outcome {
    let input = serde_json::from_value::<ChartInput>(stopwatch())?;
    let chart = Chart::new(ChartSpec {
        immediate: true,
        ..input.chart
    })?;
    let event = |at, event: &str| TimedEvent {
        at,
        event: event.into(),
    };
    let scenario = chart.prepare_scenario(
        vec![event(10, "Start"), event(25, "Pause")],
        ScenarioLimits {
            events: 2,
            last_tick: 25,
        },
    )?;
    let profile = Profile {
        name: "stopwatch".into(),
        language_profile: "stopwatch.v1".into(),
        nanos_per_tick: Profile::NANOS_PER_MILLISECOND,
        policy: Policy::First,
        seed: 0,
        budgets: Budgets {
            steps_per_instant: 4,
            total_steps: 16,
            events: 16,
            end_time: scenario.end(),
        },
    };
    let metadata = TraceMetadata {
        model_digest: Some("sha256:0123".into()),
        language_data: None,
    };
    let v1 = chart.run(&scenario, &profile, metadata, |_, _, _| Ok(true))?;

    let table = [
        ObservationSignal {
            pointer: "/active/0".into(),
            variable: "state".into(),
            value_type: ValueType::String,
            unit: None,
            element: Some("Watch::Stopwatch".into()),
        },
        ObservationSignal {
            pointer: "/elapsed".into(),
            variable: "elapsed".into(),
            value_type: ValueType::Int,
            unit: Some(Unit {
                label: "ms".into(),
                base: [("s".into(), 1)].into(),
                factor: Some(0.001),
                offset: None,
            }),
            element: None,
        },
    ];
    let component = ComponentRef {
        id: "watch".into(),
        kind: "intersect.state-machine@1".into(),
        element: Some("Watch::Stopwatch".into()),
        digest: None,
    };
    let v2 = SignalTrace::from_v1(&v1, component, &table)?;
    assert_eq!(
        v2.plan,
        Some(PlanRef {
            name: "stopwatch".into(),
            digest: Some("sha256:0123".into()),
            locked: None,
        })
    );
    assert_eq!(v2.entries.len(), v1.entries.len());
    assert_eq!(v2.at(9).get(&0), Some(&&json!("idle")));
    assert_eq!(v2.at(10).get(&0), Some(&&json!("running")));
    assert_eq!(v2.at(25).get(&1), Some(&&json!(15)));
    assert_eq!(
        v2.by_element(25)["Watch::Stopwatch"]["state"],
        &json!("paused")
    );
    let changes = v2
        .entries
        .iter()
        .filter(|entry| !entry.values.is_empty())
        .count();
    assert_eq!(changes, 3);
    Ok(())
}

#[test]
fn units_compare_by_dimension_and_ignore_labels() {
    let unit = |label: &str, base: &[(&str, i8)], factor| Unit {
        label: label.into(),
        base: base
            .iter()
            .map(|(symbol, power)| ((*symbol).into(), *power))
            .collect(),
        factor,
        offset: None,
    };
    let watt = unit("W", &[("kg", 1), ("m", 2), ("s", -3)], None);
    let kilowatt = unit(
        "kW",
        &[("kg", 1), ("m", 2), ("s", -3), ("A", 0)],
        Some(1000.0),
    );
    let percent = unit("%", &[], Some(0.01));
    assert!(watt.same_dimension(&kilowatt));
    assert!(!watt.same_dimension(&percent));
    assert!(percent.same_dimension(&unit("1", &[], None)));
}

#[test]
fn chart_parameters_are_fixed_readable_and_replaceable_per_instance() -> Outcome {
    let mut input = stopwatch();
    input["parameters"] = json!([
        {"name": "lapLimit", "type": "int", "value": 3, "element": "Watch::Stopwatch::lapLimit"},
        {"name": "tolerance", "type": "real", "value": 0.5,
         "unit": {"label": "s", "base": {"s": 1}}}
    ]);
    let registry = registry()?;
    let mut watch = registry.instantiate(state_machine::ENGINE_ID, &input, &Values::new())?;
    let limit = watch
        .describe()
        .variable("lapLimit")
        .ok_or("lapLimit is declared")?;
    assert_eq!(limit.causality, Causality::Parameter);
    assert_eq!(limit.start, Some(json!(3)));
    assert_eq!(limit.element.as_deref(), Some("Watch::Stopwatch::lapLimit"));
    watch.initialize(0)?;
    assert_eq!(
        watch.get(&["lapLimit", "tolerance", "state"])?,
        Values::from([
            ("lapLimit".into(), json!(3)),
            ("tolerance".into(), json!(0.5)),
            ("state".into(), json!("idle")),
        ])
    );
    assert_eq!(
        watch.set(&Values::from([("lapLimit".into(), json!(4))])),
        Err(ComponentError::NotWritable("lapLimit".into()))
    );

    let replaced = Values::from([("lapLimit".into(), json!(5))]);
    let mut other = registry.instantiate(state_machine::ENGINE_ID, &input, &replaced)?;
    other.initialize(0)?;
    assert_eq!(other.get(&["lapLimit"])?["lapLimit"], json!(5));
    let start = other
        .describe()
        .variable("lapLimit")
        .and_then(|variable| variable.start.clone());
    assert_eq!(start, Some(json!(5)));

    let wrong = Values::from([("lapLimit".into(), json!("many"))]);
    assert!(matches!(
        registry
            .instantiate(state_machine::ENGINE_ID, &input, &wrong)
            .err(),
        Some(ComponentError::Type(_))
    ));
    let unknown = Values::from([("limit".into(), json!(3))]);
    assert_eq!(
        registry
            .instantiate(state_machine::ENGINE_ID, &input, &unknown)
            .err(),
        Some(ComponentError::UnknownVariable("limit".into()))
    );
    input["parameters"][0]["value"] = json!(1.5);
    assert!(matches!(
        registry
            .instantiate(state_machine::ENGINE_ID, &input, &Values::new())
            .err(),
        Some(ComponentError::Type(_))
    ));
    input["parameters"][0] = json!({"name": "state", "type": "int", "value": 1});
    assert!(matches!(
        registry
            .instantiate(state_machine::ENGINE_ID, &input, &Values::new())
            .err(),
        Some(ComponentError::Descriptor(_))
    ));
    Ok(())
}

/// Stands in for a language's compiled expressions.
struct PanelHooks;

impl ChartHooks for PanelHooks {
    fn guard(&self, name: &str, values: &Values) -> Result<bool, RunError> {
        match name {
            "underLimit" => Ok(values["startCount"].as_i64() < values["startLimit"].as_i64()),
            other => Err(RunError::Semantics(format!("unknown guard {other}"))),
        }
    }

    fn effect(&self, name: &str, values: &Values) -> Result<Values, RunError> {
        let count = values["startCount"].as_i64().unwrap_or(0);
        match name {
            "recordStart" => Ok(Values::from([("startCount".into(), json!(count + 1))])),
            "breakType" => Ok(Values::from([("startCount".into(), json!("many"))])),
            "writeParameter" => Ok(Values::from([("startLimit".into(), json!(9))])),
            other => Err(RunError::Semantics(format!("unknown effect {other}"))),
        }
    }
}

fn panel(effect: &str) -> Value {
    json!({
        "id": "controller",
        "nanosPerTick": 1_000_000,
        "chart": {
            "initial": "Ready",
            "states": [{"id": "Ready"}, {"id": "Running"}],
            "transitions": [
                {"id": "startPanel", "from": "Ready", "event": "Advance", "to": "Running"},
                {"id": "stopPanel", "from": "Running", "event": "Reset", "to": "Ready"}
            ]
        },
        "parameters": [{"name": "startLimit", "type": "int", "value": 2}],
        "variables": [{"name": "startCount", "type": "int", "value": 0,
                       "element": "Box::Controller::startCount"}],
        "hooks": {"guards": {"startPanel": "underLimit"}, "effects": {"startPanel": effect}}
    })
}

#[test]
fn guards_and_effects_run_through_hooks_and_assign_declared_variables() -> Outcome {
    let mut registry = Registry::new();
    registry.register(state_machine::ENGINE_ID, |input, parameters| {
        state_machine::instantiate_with(input, parameters, Box::new(PanelHooks))
    })?;
    let mut controller = registry.instantiate(
        state_machine::ENGINE_ID,
        &panel("recordStart"),
        &Values::new(),
    )?;
    let count = controller
        .describe()
        .variable("startCount")
        .ok_or("startCount is declared")?;
    assert_eq!(count.causality, Causality::Local);
    assert_eq!(
        count.element.as_deref(),
        Some("Box::Controller::startCount")
    );
    controller.initialize(0)?;
    let read = |controller: &dyn Component| controller.get(&["state", "startCount"]);
    for expected in [1, 2] {
        assert_eq!(controller.deliver("Advance")?, Delivery::Applied);
        assert_eq!(read(controller.as_ref())?["startCount"], json!(expected));
        assert_eq!(controller.deliver("Reset")?, Delivery::Applied);
        // A transition without an effect leaves variables alone.
        assert_eq!(read(controller.as_ref())?["startCount"], json!(expected));
    }
    // The guard now fails, so the event is rejected and nothing changes.
    assert!(matches!(
        controller.deliver("Advance")?,
        Delivery::Rejected(_)
    ));
    assert_eq!(
        read(controller.as_ref())?,
        Values::from([
            ("state".into(), json!("Ready")),
            ("startCount".into(), json!(2))
        ])
    );
    assert_eq!(controller.explain(), None);
    Ok(())
}

#[test]
fn a_bad_effect_changes_neither_the_state_nor_the_variables() -> Outcome {
    for (effect, refused_type) in [
        ("breakType", true),
        ("writeParameter", false),
        ("missing", false),
    ] {
        let input = serde_json::from_value::<ChartInput>(panel(effect))?;
        let mut controller = ChartComponent::new(input)?.with_hooks(Box::new(PanelHooks));
        controller.initialize(0)?;
        let failure = controller
            .deliver("Advance")
            .err()
            .ok_or("the effect is refused")?;
        assert_eq!(
            matches!(failure, ComponentError::Type(_)),
            refused_type,
            "{failure}"
        );
        assert_eq!(
            controller.get(&["state", "startCount", "startLimit"])?,
            Values::from([
                ("state".into(), json!("Ready")),
                ("startCount".into(), json!(0)),
                ("startLimit".into(), json!(2)),
            ])
        );
    }
    Ok(())
}

#[test]
fn a_chart_that_names_hooks_does_not_run_without_them() -> Outcome {
    let registry = registry()?;
    assert!(matches!(
        registry
            .instantiate(
                state_machine::ENGINE_ID,
                &panel("recordStart"),
                &Values::new()
            )
            .err(),
        Some(ComponentError::Unsupported(_))
    ));
    let input = serde_json::from_value::<ChartInput>(panel("recordStart"))?;
    let mut bare = ChartComponent::new(input)?;
    assert!(matches!(
        bare.initialize(0),
        Err(ComponentError::Unsupported(_))
    ));
    let mut unknown = panel("recordStart");
    unknown["hooks"]["effects"] = json!({"noSuchTransition": "recordStart"});
    assert!(matches!(
        ChartComponent::new(serde_json::from_value::<ChartInput>(unknown)?).err(),
        Some(ComponentError::Input(_))
    ));
    Ok(())
}

#[test]
fn an_enumerated_signal_carries_the_element_each_value_stands_for() -> Outcome {
    let mut watch =
        registry()?.instantiate(state_machine::ENGINE_ID, &stopwatch(), &Values::new())?;
    let trace = drive(watch.as_mut(), &[(10, "Start")])?;
    let state = &trace.signals[0];
    assert_eq!(
        state.elements.get("running").map(String::as_str),
        Some("Watch::Stopwatch::running")
    );
    assert_eq!(state.elements.get("idle"), None);
    assert!(trace.signals[1].elements.is_empty());
    let wire = serde_json::to_value(&trace)?;
    assert_eq!(
        wire["signals"][0]["elements"]["paused"],
        "Watch::Stopwatch::paused"
    );
    assert_eq!(wire["signals"][1].get("elements"), None);

    // A key for a value the variable cannot take, or on a plain variable, is refused.
    let mut unknown = stopwatch();
    unknown["elements"]["states"] = json!({"stopped": "Watch::Stopwatch::stopped"});
    assert!(matches!(
        registry()?
            .instantiate(state_machine::ENGINE_ID, &unknown, &Values::new())
            .err(),
        Some(ComponentError::Descriptor(_))
    ));
    Ok(())
}
