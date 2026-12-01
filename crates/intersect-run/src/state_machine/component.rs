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
    /// State identifier to element key. The `state` variable carries these,
    /// so a reader of its value knows which model element is active.
    #[serde(default)]
    pub states: BTreeMap<String, String>,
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

/// Which named expression decides or follows each transition. The names are
/// the language's; the host resolves them when it supplies [`ChartHooks`].
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChartHookNames {
    /// Transition identifier to the guard that must hold for it to fire.
    #[serde(default)]
    pub guards: BTreeMap<String, String>,
    /// Transition identifier to the effect it performs when it fires.
    #[serde(default)]
    pub effects: BTreeMap<String, String>,
}

/// Language expressions a chart calls while it runs. The engine does not
/// interpret them: it passes the current parameter and variable values and
/// takes back a decision or new variable values.
pub trait ChartHooks {
    fn guard(&self, name: &str, values: &Values) -> Result<bool, RunError>;

    /// The variables the effect assigns, by name. Unnamed ones keep their value.
    fn effect(&self, name: &str, values: &Values) -> Result<Values, RunError>;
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
    /// Values a transition effect may assign. Each is exposed as a discrete
    /// local, starting at its declared value.
    #[serde(default)]
    pub variables: Vec<ChartParameter>,
    #[serde(default)]
    pub hooks: ChartHookNames,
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
    variables: Values,
    hook_names: ChartHookNames,
    hooks: Option<Box<dyn ChartHooks>>,
    guard: Option<Guard>,
    phase: Phase,
    /// The state and variables last remembered by `save_state`.
    saved: Option<(State, Values)>,
}

impl ChartComponent {
    pub fn new(input: ChartInput) -> Result<Self, ComponentError> {
        let chart = Chart::new(input.chart)?;
        // `state` is the innermost active state, so those are its values. A
        // state that holds others is never one of them.
        let leaves = chart.leaves();
        let mut variables = vec![Variable {
            name: STATE.into(),
            causality: Causality::Local,
            variability: Variability::Discrete,
            value_elements: input
                .elements
                .states
                .iter()
                // A name that is no state at all stays, to be refused.
                .filter(|(state, _)| leaves.contains(state) || chart.state_id(state).is_none())
                .map(|(state, element)| (state.clone(), element.clone()))
                .collect(),
            value_type: ValueType::Enum(leaves),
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
                value_elements: BTreeMap::new(),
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
                value_elements: BTreeMap::new(),
            });
        }
        let mut locals = Values::new();
        for variable in input.variables {
            if !variable.value_type.admits(&variable.value) {
                return Err(ComponentError::Type(format!(
                    "variable {} does not fit its declared type",
                    variable.name
                )));
            }
            locals.insert(variable.name.clone(), variable.value.clone());
            variables.push(Variable {
                name: variable.name,
                causality: Causality::Local,
                variability: Variability::Discrete,
                value_type: variable.value_type,
                unit: variable.unit,
                element: variable.element,
                start: Some(variable.value),
                value_elements: BTreeMap::new(),
            });
        }
        for id in input.hooks.guards.keys().chain(input.hooks.effects.keys()) {
            if !chart
                .transitions
                .iter()
                .any(|transition| transition.id == *id)
            {
                return Err(ComponentError::Input(format!(
                    "a hook names unknown transition {id}"
                )));
            }
        }
        let mut events = chart.events.iter().collect::<Vec<_>>();
        events.sort_by_key(|(_, id)| **id);
        let events = events
            .into_iter()
            .map(|(name, _)| EventDecl {
                name: name.clone(),
                direction: EventDirection::In,
                crossing: None,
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
            capabilities: vec![Capability::Explain, Capability::SaveState],
            variables,
            events,
        };
        descriptor.validate()?;
        Ok(Self {
            chart,
            descriptor,
            transitions: input.elements.transitions,
            parameters,
            variables: locals,
            hook_names: input.hooks,
            hooks: None,
            guard: None,
            phase: Phase::Instantiated,
            saved: None,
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

    /// Supply the language expressions this chart's guards and effects name.
    pub fn with_hooks(mut self, hooks: Box<dyn ChartHooks>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    fn needs_hooks(&self) -> bool {
        !self.hook_names.guards.is_empty() || !self.hook_names.effects.is_empty()
    }

    /// Parameters and current variables, as a hook sees them.
    fn hook_values(&self) -> Values {
        let mut values = self.parameters.clone();
        values.extend(self.variables.clone());
        values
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

/// Read an engine input. One that names no digest is named by its content,
/// so a trace can say exactly what ran.
fn read(input: &Value) -> Result<ChartInput, ComponentError> {
    let mut read =
        ChartInput::deserialize(input).map_err(|error| ComponentError::Input(error.to_string()))?;
    read.digest
        .get_or_insert_with(|| crate::component::digest(input));
    Ok(read)
}

/// Registry factory for [`ENGINE_ID`]. The input is a [`ChartInput`];
/// `parameters` may replace the values of the parameters it declares. A chart
/// that names guards or effects needs [`instantiate_with`].
pub fn instantiate(
    input: &Value,
    parameters: &Values,
) -> Result<Box<dyn Component>, ComponentError> {
    let component = ChartComponent::new(read(input)?)?.with_parameters(parameters)?;
    if component.needs_hooks() {
        return Err(ComponentError::Unsupported(
            "this chart names guards or effects and no hooks were supplied",
        ));
    }
    Ok(Box::new(component))
}

/// Like [`instantiate`], for a host that can evaluate the chart's guards and
/// effects. A registry factory is a closure that calls this with its hooks.
pub fn instantiate_with(
    input: &Value,
    parameters: &Values,
    hooks: Box<dyn ChartHooks>,
) -> Result<Box<dyn Component>, ComponentError> {
    Ok(Box::new(
        ChartComponent::new(read(input)?)?
            .with_parameters(parameters)?
            .with_hooks(hooks),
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
        if self.needs_hooks() && self.hooks.is_none() {
            return Err(ComponentError::Unsupported(
                "this chart names guards or effects and no hooks were supplied",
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
                    .variables
                    .get(other)
                    .or_else(|| self.parameters.get(other))
                    .cloned()
                    .ok_or_else(|| ComponentError::UnknownVariable(other.into()))?,
            };
            values.insert((*name).into(), value);
        }
        Ok(values)
    }

    fn save_state(&mut self) -> Result<(), ComponentError> {
        let state = self.ready()?.clone();
        self.saved = Some((state, self.variables.clone()));
        Ok(())
    }

    fn restore_state(&mut self) -> Result<(), ComponentError> {
        self.ready()?;
        let (state, variables) = self
            .saved
            .clone()
            .ok_or(ComponentError::Lifecycle("no state was saved"))?;
        self.phase = Phase::Ready(state);
        self.variables = variables;
        Ok(())
    }

    fn deliver(&mut self, event: &str) -> Result<Delivery, ComponentError> {
        let values = self.hook_values();
        let Phase::Ready(state) = &mut self.phase else {
            return Err(ComponentError::Lifecycle(
                "the component is not initialized",
            ));
        };
        state.last = None;
        let Some(id) = self.chart.event_id(event) else {
            return Ok(Delivery::Rejected("unknown event".into()));
        };
        let chart = &self.chart;
        let (guard, hooks, names) = (&self.guard, &self.hooks, &self.hook_names);
        let hook = |name: &str| {
            hooks
                .as_deref()
                .ok_or_else(|| RunError::Semantics(format!("no hooks were supplied for {name}")))
        };
        let selected = chart.select_by(state, Some(id), &|source, index| {
            let transition = &chart.transitions[index];
            if let Some(guard) = guard
                && !guard(
                    &chart.names[source.0],
                    &transition.event,
                    &chart.names[transition.to.0],
                )?
            {
                return Ok(false);
            }
            match names.guards.get(&transition.id) {
                Some(name) => hook(name)?.guard(name, &values),
                None => Ok(true),
            }
        })?;
        let Some(index) = selected else {
            return Ok(Delivery::Rejected(
                "no transition from an active state".into(),
            ));
        };
        // The effect reads the values from before the transition. Nothing is
        // changed until it has returned assignments that fit their variables.
        let mut assigned = Values::new();
        if let Some(name) = names.effects.get(&chart.transitions[index].id) {
            assigned = hook(name)?.effect(name, &values)?;
            for (variable, value) in &assigned {
                let declared = self
                    .descriptor
                    .variable(variable)
                    .filter(|declared| self.variables.contains_key(&declared.name))
                    .ok_or_else(|| ComponentError::NotWritable(variable.clone()))?;
                if !declared.value_type.admits(value) {
                    return Err(ComponentError::Type(format!(
                        "effect {name} assigned {variable} a value outside its type"
                    )));
                }
            }
        }
        let now = state.now;
        chart.apply(state, index, now);
        self.variables.extend(assigned);
        Ok(Delivery::Applied)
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
