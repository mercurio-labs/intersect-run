//! Handwritten coordinator: the one master that advances several components
//! on a shared clock.
//!
//! At each communication point it reads, decides which rules fire, delivers
//! their events, propagates values, records, and then advances every
//! component. Components never call each other. Early return from a step and
//! events emitted by components are refused in this version.

use crate::{
    RunError, Time,
    component::{
        Causality, Cause, Component, ComponentError, Delivery, Descriptor, EventDirection,
        StepReason, ValueType, Values,
    },
    signal_trace::{EntryKind, PlanRef, SignalRecorder, SignalTrace},
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// One variable of one component, written `component.variable`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct Port {
    pub component: String,
    pub variable: String,
}

impl TryFrom<String> for Port {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        match text.split_once('.') {
            Some((component, variable)) if !component.is_empty() && !variable.is_empty() => {
                Ok(Self {
                    component: component.into(),
                    variable: variable.into(),
                })
            }
            _ => Err(format!("{text} is not a component.variable port")),
        }
    }
}

impl std::fmt::Display for Port {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.component, self.variable)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub from: Port,
    pub to: Port,
}

fn one() -> f64 {
    1.0
}

/// Send an event when a signal first falls below a level. The rule fires on
/// entry into the region below the level, including at the first sample, and
/// re-arms when the signal is at or above it again.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThresholdRule {
    pub id: String,
    pub signal: Port,
    /// The variable holding the level. Its value is multiplied by `scale`.
    pub below: Port,
    #[serde(default = "one")]
    pub scale: f64,
    pub event: String,
    /// The component the event is delivered to.
    pub to: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseValue {
    pub from: Port,
    #[serde(default = "one")]
    pub scale: f64,
}

/// Write an input from the value selected by another component's state.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateOutput {
    pub id: String,
    pub target: Port,
    /// An enumerated variable, such as a state machine's `state`.
    pub selector: Port,
    /// One case per literal of the selector.
    pub cases: BTreeMap<String, CaseValue>,
}

/// A compiled composition: who runs together, on what clock, and how values
/// and events move between them.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Plan {
    pub name: String,
    #[serde(default)]
    pub digest: Option<String>,
    pub nanos_per_tick: u64,
    /// Ticks between communication points.
    pub step: Time,
    /// The last communication point. It must fall on a step.
    pub end: Time,
    #[serde(default)]
    pub connections: Vec<Connection>,
    #[serde(default)]
    pub events: Vec<ThresholdRule>,
    #[serde(default)]
    pub outputs: Vec<StateOutput>,
    /// The variables written to the trace.
    #[serde(default)]
    pub record: Vec<Port>,
}

struct Member {
    component: Box<dyn Component>,
    /// Component ticks per plan tick.
    ratio: u64,
}

pub struct Coordinator {
    plan: Plan,
    members: BTreeMap<String, Member>,
}

fn invalid(message: impl Into<String>) -> ComponentError {
    ComponentError::Input(message.into())
}

fn number(port: &Port, value: &Value) -> Result<f64, ComponentError> {
    value
        .as_f64()
        .filter(|number| number.is_finite())
        .ok_or_else(|| ComponentError::Type(format!("{port} is not a finite number")))
}

impl Coordinator {
    /// Check the plan against the components' descriptors. Nothing runs here.
    pub fn new(plan: Plan, components: Vec<Box<dyn Component>>) -> Result<Self, ComponentError> {
        if plan.nanos_per_tick == 0 || plan.step == 0 || !plan.end.is_multiple_of(plan.step) {
            return Err(invalid(
                "a plan needs a positive tick and step, and an end on a step",
            ));
        }
        let mut members = BTreeMap::new();
        for component in components {
            let descriptor = component.describe();
            descriptor.validate()?;
            let nanos = descriptor.time.nanos_per_tick;
            if !plan.nanos_per_tick.is_multiple_of(nanos) {
                return Err(invalid(format!(
                    "the tick of {} does not divide the plan's tick",
                    descriptor.id
                )));
            }
            let (id, ratio) = (descriptor.id.clone(), plan.nanos_per_tick / nanos);
            if members
                .insert(id.clone(), Member { component, ratio })
                .is_some()
            {
                return Err(invalid(format!("two components are named {id}")));
            }
        }
        let coordinator = Self { plan, members };
        coordinator.check()?;
        Ok(coordinator)
    }

    fn descriptor(&self, component: &str) -> Result<&Descriptor, ComponentError> {
        self.members
            .get(component)
            .map(|member| member.component.describe())
            .ok_or_else(|| invalid(format!("the plan names unknown component {component}")))
    }

    fn variable(&self, port: &Port) -> Result<&crate::component::Variable, ComponentError> {
        self.descriptor(&port.component)?
            .variable(&port.variable)
            .ok_or_else(|| ComponentError::UnknownVariable(port.to_string()))
    }

    fn check(&self) -> Result<(), ComponentError> {
        let mut written = BTreeSet::new();
        let mut writer = |port: &Port| -> Result<(), ComponentError> {
            if self.variable(port)?.causality != Causality::Input {
                return Err(ComponentError::NotWritable(port.to_string()));
            }
            if !written.insert(port.clone()) {
                return Err(invalid(format!("{port} has more than one writer")));
            }
            Ok(())
        };
        for connection in &self.plan.connections {
            writer(&connection.to)?;
            let (from, to) = (
                self.variable(&connection.from)?,
                self.variable(&connection.to)?,
            );
            if from.causality == Causality::Input {
                return Err(invalid(format!("{} is an input", connection.from)));
            }
            if from.value_type != to.value_type {
                return Err(ComponentError::Type(format!(
                    "{} and {} have different types",
                    connection.from, connection.to
                )));
            }
            if let (Some(a), Some(b)) = (&from.unit, &to.unit)
                && !a.same_dimension(b)
            {
                return Err(ComponentError::Type(format!(
                    "{} and {} have different dimensions",
                    connection.from, connection.to
                )));
            }
        }
        for output in &self.plan.outputs {
            writer(&output.target)?;
            let ValueType::Enum(literals) = &self.variable(&output.selector)?.value_type else {
                return Err(ComponentError::Type(format!(
                    "{} is not an enumerated variable",
                    output.selector
                )));
            };
            let cases = output.cases.keys().collect::<BTreeSet<_>>();
            if cases != literals.iter().collect::<BTreeSet<_>>() {
                return Err(invalid(format!(
                    "output {} needs exactly one case per value of {}",
                    output.id, output.selector
                )));
            }
            for case in output.cases.values() {
                self.variable(&case.from)?;
            }
        }
        let mut rules = BTreeSet::new();
        for rule in &self.plan.events {
            if !rules.insert(&rule.id) {
                return Err(invalid(format!("two rules are named {}", rule.id)));
            }
            self.variable(&rule.signal)?;
            self.variable(&rule.below)?;
            if self
                .descriptor(&rule.to)?
                .event(&rule.event, EventDirection::In)
                .is_none()
            {
                return Err(invalid(format!(
                    "{} does not accept event {}",
                    rule.to, rule.event
                )));
            }
        }
        for port in &self.plan.record {
            self.variable(port)?;
        }
        Ok(())
    }

    fn get(&self, port: &Port) -> Result<Value, ComponentError> {
        let member = self
            .members
            .get(&port.component)
            .ok_or_else(|| invalid(format!("unknown component {}", port.component)))?;
        member
            .component
            .get(&[port.variable.as_str()])?
            .remove(&port.variable)
            .ok_or_else(|| ComponentError::UnknownVariable(port.to_string()))
    }

    fn set(&mut self, port: &Port, value: Value) -> Result<(), ComponentError> {
        let member = self
            .members
            .get_mut(&port.component)
            .ok_or_else(|| invalid(format!("unknown component {}", port.component)))?;
        member
            .component
            .set(&Values::from([(port.variable.clone(), value)]))
    }

    fn recorded(&self) -> Result<Vec<(Port, Value)>, ComponentError> {
        self.plan
            .record
            .iter()
            .map(|port| Ok((port.clone(), self.get(port)?)))
            .collect()
    }

    /// Run the plan from tick zero to its end and return the trace.
    pub fn run(mut self) -> Result<SignalTrace, ComponentError> {
        let plan = self.plan.clone();
        let mut recorder = SignalRecorder::new(
            Some(PlanRef {
                name: plan.name.clone(),
                digest: plan.digest.clone(),
            }),
            plan.nanos_per_tick,
        );
        for (id, member) in &self.members {
            let variables = plan
                .record
                .iter()
                .filter(|port| port.component == *id)
                .map(|port| port.variable.as_str())
                .collect::<Vec<_>>();
            recorder.add_component(member.component.describe(), &variables)?;
        }
        for member in self.members.values_mut() {
            member.component.initialize(0)?;
        }

        let mut armed: BTreeMap<String, bool> = BTreeMap::new();
        let mut now: Time = 0;
        loop {
            // Read and decide against one snapshot, before any event is delivered.
            let mut fired = Vec::new();
            for rule in &plan.events {
                let level = number(&rule.below, &self.get(&rule.below)?)? * rule.scale;
                let below = number(&rule.signal, &self.get(&rule.signal)?)? < level;
                if below && !armed.get(&rule.id).copied().unwrap_or(false) {
                    fired.push(rule);
                }
                armed.insert(rule.id.clone(), below);
            }
            // Deliver in declaration order. Each reaction completes before the next.
            for rule in fired {
                let member = self
                    .members
                    .get_mut(&rule.to)
                    .ok_or_else(|| invalid(format!("unknown component {}", rule.to)))?;
                let delivery = member.component.deliver(&rule.event)?;
                let mut cause = member.component.explain().unwrap_or(Cause {
                    element: None,
                    rule: None,
                    label: None,
                });
                cause.rule = Some(rule.id.clone());
                let (kind, label) = match delivery {
                    Delivery::Applied => (EntryKind::EventDelivered, rule.event.clone()),
                    Delivery::Rejected(reason) => (
                        EntryKind::InputRejected,
                        format!("{}: {reason}", rule.event),
                    ),
                };
                recorder.record_ports(now, kind, Some(&rule.to), &label, &[], Some(cause))?;
            }
            // Propagate: state-selected outputs first, then connections, in order.
            for output in &plan.outputs {
                let selected = self.get(&output.selector)?;
                let case = selected
                    .as_str()
                    .and_then(|literal| output.cases.get(literal))
                    .ok_or_else(|| {
                        invalid(format!("output {} has no case for {selected}", output.id))
                    })?;
                let value = number(&case.from, &self.get(&case.from)?)? * case.scale;
                self.set(&output.target, Value::from(value))?;
            }
            for connection in &plan.connections {
                let value = self.get(&connection.from)?;
                self.set(&connection.to, value)?;
            }
            // Record what holds at this point, after reactions and propagation.
            let kind = if now == 0 {
                EntryKind::RunStart
            } else {
                EntryKind::Sample
            };
            recorder.record_ports(now, kind, None, "", &self.recorded()?, None)?;

            if now == plan.end {
                break;
            }
            let next = now.checked_add(plan.step).ok_or(RunError::TimeOverflow {
                now,
                delay: plan.step,
            })?;
            for (id, member) in &mut self.members {
                let until = next
                    .checked_mul(member.ratio)
                    .ok_or(RunError::TimeOverflow {
                        now: next,
                        delay: member.ratio,
                    })?;
                let result = member.component.step(until)?;
                if !result.events.is_empty() {
                    return Err(ComponentError::Unsupported(
                        "events emitted by components are not coordinated yet",
                    ));
                }
                match result.reason {
                    StepReason::Reached | StepReason::Quiescent if result.reached == until => {}
                    StepReason::Terminated => {
                        return Err(invalid(format!(
                            "{id} terminated at tick {}",
                            result.reached
                        )));
                    }
                    _ => {
                        return Err(ComponentError::Unsupported(
                            "early return from a step is not coordinated yet",
                        ));
                    }
                }
            }
            now = next;
        }
        recorder.record_ports(now, EntryKind::RunEnd, None, "end", &[], None)?;
        for member in self.members.values_mut() {
            member.component.terminate()?;
        }
        Ok(recorder.finish())
    }
}
