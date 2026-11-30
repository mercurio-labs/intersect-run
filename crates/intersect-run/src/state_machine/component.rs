//! Handwritten adapter that presents a chart through the component contract.
//!
//! An external coordinator owns the clock and delivers events one at a time.
//! Each delivered event is applied before `deliver` returns.

use super::{Chart, ChartSpec, State};
use crate::{
    RunError, Time,
    component::{
        Capability, Causality, Cause, Component, ComponentError, Delivery, Descriptor, EventDecl,
        EventDirection, StepReason, StepResult, TimeSpec, Unit, ValueType, Values, Variability,
        Variable,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The engine identifier a registry installs this adapter under.
pub const ENGINE_ID: &str = "intersect.state-machine@1";

const STATE: &str = "state";
const ELAPSED: &str = "elapsed";

/// Model element keys supplied by the language's lowering.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChartElements {
    /// Transition identifier to element key.
    #[serde(default)]
    pub transitions: BTreeMap<String, String>,
    /// Event name to element key.
    #[serde(default)]
    pub events: BTreeMap<String, String>,
}

/// A named value fixed for the life of an instance, such as a threshold the
/// language declared on the state machine. A coordinator reads it like any
/// other variable.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChartParameter {
    pub name: String,
    #[serde(rename = "type")]
    pub value_type: ValueType,
    #[serde(default)]
    pub unit: Option<Unit>,
    #[serde(default)]
    pub element: Option<String>,
    /// The declared value, used unless the instance is given another.
    pub value: Value,
}

/// Engine input for one state-machine instance.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChartInput {
    pub id: String,
    /// The element key of the state machine itself.
    #[serde(default)]
    pub element: Option<String>,
    #[serde(default)]
    pub digest: Option<String>,
    pub nanos_per_tick: u64,
    pub chart: ChartSpec,
    #[serde(default)]
    pub elements: ChartElements,
    #[serde(default)]
    pub parameters: Vec<ChartParameter>,
}

type Guard = Box<dyn Fn(&str, &str, &str) -> Result<bool, RunError>>;

enum Phase {
    Instantiated,
    Ready(State),
    Terminated,
}

pub struct ChartComponent {
    chart: Chart,
    descriptor: Descriptor,
    transitions: BTreeMap<String, String>,
    parameters: Values,
    guard: Option<Guard>,
    phase: Phase,
}

impl ChartComponent {
    pub fn new(input: ChartInput) -> Result<Self, ComponentError> {
        let chart = Chart::new(input.chart)?;
        let mut variables = vec![Variable {
            name: STATE.into(),
            causality: Causality::Local,
            variability: Variability::Discrete,
            value_type: ValueType::Enum(chart.names.clone()),
            unit: None,
            element: input.element.clone(),
            start: None,
        }];
        if chart.clock_state.is_some() {
            variables.push(Variable {
                name: ELAPSED.into(),
                causality: Causality::Local,
                variability: Variability::Discrete,
                value_type: ValueType::Int,
                unit: None,
                element: None,
                start: None,
            });
        }
        let mut parameters = Values::new();
        for parameter in input.parameters {
            if !parameter.value_type.admits(&parameter.value) {
                return Err(ComponentError::Type(format!(
                    "parameter {} does not fit its declared type",
                    parameter.name
                )));
            }
            parameters.insert(parameter.name.clone(), parameter.value.clone());
            variables.push(Variable {
                name: parameter.name,
                causality: Causality::Parameter,
                variability: Variability::Fixed,
                value_type: parameter.value_type,
                unit: parameter.unit,
                element: parameter.element,
                start: Some(parameter.value),
            });
        }
        let mut events = chart.events.iter().collect::<Vec<_>>();
        events.sort_by_key(|(_, id)| **id);
        let events = events
            .into_iter()
            .map(|(name, _)| EventDecl {
                name: name.clone(),
                direction: EventDirection::In,
                element: input.elements.events.get(name).cloned(),
            })
            .collect();
        let descriptor = Descriptor {
            id: input.id,
            kind: ENGINE_ID.into(),
            element: input.element,
            digest: input.digest,
            time: TimeSpec {
                nanos_per_tick: input.nanos_per_tick,
                early_return: false,
            },
            capabilities: vec![Capability::Explain],
            variables,
            events,
        };
        descriptor.validate()?;
        Ok(Self {
            chart,
            descriptor,
            transitions: input.elements.transitions,
            parameters,
            guard: None,
            phase: Phase::Instantiated,
        })
    }

    /// Replace declared parameter values for this instance, before it is
    /// initialized.
    pub fn with_parameters(mut self, values: &Values) -> Result<Self, ComponentError> {
        for (name, value) in values {
            let variable = self
                .descriptor
                .variables
                .iter_mut()
                .find(|variable| {
                    variable.name == *name && variable.causality == Causality::Parameter
                })
                .ok_or_else(|| ComponentError::UnknownVariable(name.clone()))?;
            if !variable.value_type.admits(value) {
                return Err(ComponentError::Type(format!(
                    "parameter {name} does not fit its declared type"
                )));
            }
            variable.start = Some(value.clone());
            self.parameters.insert(name.clone(), value.clone());
        }
        Ok(self)
    }

    /// Decide whether a selected transition may fire. The guard receives the
    /// source state, event name, and target state. Without one, every
    /// selected transition fires.
    pub fn with_guard(
        mut self,
        guard: impl Fn(&str, &str, &str) -> Result<bool, RunError> + 'static,
    ) -> Self {
        self.guard = Some(Box::new(guard));
        self
    }

    fn ready(&self) -> Result<&State, ComponentError> {
        match &self.phase {
            Phase::Ready(state) => Ok(state),
            _ => Err(ComponentError::Lifecycle(
                "the component is not initialized",
            )),
        }
    }
}

/// Registry factory for [`ENGINE_ID`]. The input is a [`ChartInput`];
/// `parameters` may replace the values of the parameters it declares.
pub fn instantiate(
    input: &Value,
    parameters: &Values,
) -> Result<Box<dyn Component>, ComponentError> {
    let input =
        ChartInput::deserialize(input).map_err(|error| ComponentError::Input(error.to_string()))?;
    Ok(Box::new(
        ChartComponent::new(input)?.with_parameters(parameters)?,
    ))
}

impl Component for ChartComponent {
    fn describe(&self) -> &Descriptor {
        &self.descriptor
    }

    fn initialize(&mut self, start: Time) -> Result<(), ComponentError> {
        if !matches!(self.phase, Phase::Instantiated) {
            return Err(ComponentError::Lifecycle(
                "the component was already initialized",
            ));
        }
        let mut state = self.chart.initial();
        state.now = start;
        state.since = start;
        self.phase = Phase::Ready(state);
        Ok(())
    }

    fn set(&mut self, values: &Values) -> Result<(), ComponentError> {
        self.ready()?;
        match values.keys().next() {
            None => Ok(()),
            Some(name) if self.descriptor.variable(name).is_some() => {
                Err(ComponentError::NotWritable(name.clone()))
            }
            Some(name) => Err(ComponentError::UnknownVariable(name.clone())),
        }
    }

    fn get(&self, names: &[&str]) -> Result<Values, ComponentError> {
        let state = self.ready()?;
        let mut values = Values::new();
        for name in names {
            let value = match *name {
                STATE => json!(self.chart.active_leaf(state)),
                ELAPSED if self.chart.clock_state.is_some() => json!(self.chart.elapsed(state)),
                other => self
                    .parameters
                    .get(other)
                    .cloned()
                    .ok_or_else(|| ComponentError::UnknownVariable(other.into()))?,
            };
            values.insert((*name).into(), value);
        }
        Ok(values)
    }

    fn deliver(&mut self, event: &str) -> Result<Delivery, ComponentError> {
        let Phase::Ready(state) = &mut self.phase else {
            return Err(ComponentError::Lifecycle(
                "the component is not initialized",
            ));
        };
        let Some(id) = self.chart.event_id(event) else {
            state.last = None;
            return Ok(Delivery::Rejected("unknown event".into()));
        };
        let guard = &self.guard;
        let now = state.now;
        let applied = self
            .chart
            .dispatch(state, id, now, |source, event, target| match guard {
                Some(guard) => guard(source, event, target),
                None => Ok(true),
            })?;
        Ok(if applied {
            Delivery::Applied
        } else {
            Delivery::Rejected("no transition from an active state".into())
        })
    }

    fn step(&mut self, until: Time) -> Result<StepResult, ComponentError> {
        let Phase::Ready(state) = &mut self.phase else {
            return Err(ComponentError::Lifecycle(
                "the component is not initialized",
            ));
        };
        if until < state.now {
            return Err(RunError::PastEvent {
                now: state.now,
                requested: until,
            }
            .into());
        }
        state.now = until;
        Ok(StepResult {
            reached: until,
            events: Vec::new(),
            reason: StepReason::Reached,
        })
    }

    fn explain(&self) -> Option<Cause> {
        let Phase::Ready(state) = &self.phase else {
            return None;
        };
        let transition = self.chart.last_transition(state)?;
        Some(Cause {
            element: self.transitions.get(transition).cloned(),
            rule: None,
            label: Some(transition.into()),
        })
    }

    fn terminate(&mut self) -> Result<(), ComponentError> {
        self.phase = Phase::Terminated;
        Ok(())
    }
}
