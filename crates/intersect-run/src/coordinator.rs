//! Handwritten coordinator: the one master that advances several components
//! on a shared clock.
//!
//! At each communication point it reads, decides which rules fire, delivers
//! their events, propagates values, records, and then advances every
//! component. Components never call each other.
//!
//! A component that may return early is stepped before the others. When it
//! stops short, the others advance to the same tick, the events it emitted are
//! handled there, and the step resumes toward the same communication point.
//! When two of them stop at different ticks, those that went past the earlier
//! one are returned to where they were and stepped to it instead. That needs
//! each to be able to save its state; one that cannot is refused.

use crate::{
    RunError, Time,
    component::{
        Causality, Cause, Component, ComponentError, Delivery, Descriptor, EventDirection,
        StepReason, ValueType, Values, Variability,
    },
    signal_trace::{EntryKind, PlanRef, SignalRecorder, SignalTrace},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// One variable of one component, written `component.variable`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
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

impl From<Port> for String {
    fn from(port: Port) -> Self {
        port.to_string()
    }
}

impl std::fmt::Display for Port {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.component, self.variable)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub from: Port,
    pub to: Port,
    /// The model element the connection comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
}

fn one() -> f64 {
    1.0
}

/// React when a signal first falls below a level, or rises above it when
/// `rising`. The rule fires on entry into the region past the level, including
/// at the first sample, and re-arms when the signal is back on the other side.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThresholdRule {
    pub id: String,
    pub signal: Port,
    /// The variable holding the level. Its value is multiplied by `scale`.
    /// Earlier plans called this `below`.
    #[serde(alias = "below")]
    pub level: Port,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rising: bool,
    #[serde(default = "one")]
    pub scale: f64,
    pub then: Reaction,
    /// The model element the rule comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    /// The binding asked for the moment of crossing, and the component that
    /// owns the signal cannot find it, so the rule is read on the clock.
    #[serde(
        default,
        rename = "insteadOfCrossing",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub instead_of_crossing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseValue {
    pub from: Port,
    #[serde(default = "one")]
    pub scale: f64,
}

/// Write an input from the value selected by another component's state.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateOutput {
    pub id: String,
    /// The model element the rule comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    pub target: Port,
    /// An enumerated variable, such as a state machine's `state`.
    pub selector: Port,
    /// One case per literal of the selector.
    pub cases: BTreeMap<String, CaseValue>,
}

/// What to do when a component emits an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum Reaction {
    /// Deliver an event to another component.
    Send { event: String, to: String },
    /// Note the moment in the trace under this name.
    Record { label: String },
}

/// React to an event a component emits during a step, at the tick it reports.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmittedRule {
    pub id: String,
    /// The component that emits the event.
    pub from: String,
    pub event: String,
    pub then: Reaction,
    /// The model element the rule answers to, such as the attribute that set
    /// a crossing's level. A recorded moment names it as its cause.
    #[serde(default)]
    pub element: Option<String>,
}

/// A value a parameter must hold for the plan to mean what it says, such as
/// the level of a crossing. The host gives it to the component when it builds
/// it; the coordinator checks it once the component is initialized.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Level {
    pub parameter: Port,
    pub value: f64,
}

/// What a component was built from, as the binding named it. Kind and target
/// are opaque here; a host that knows the kind can build the component again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub kind: String,
    pub target: String,
    /// The values given to this one instance in place of those it declares.
    #[serde(default, skip_serializing_if = "Values::is_empty")]
    pub parameters: Values,
}

/// A compiled composition: who runs together, on what clock, and how values
/// and events move between them.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// Rules for events the components emit, in declaration order.
    #[serde(default)]
    pub emitted: Vec<EmittedRule>,
    #[serde(default)]
    pub levels: Vec<Level>,
    #[serde(default)]
    pub outputs: Vec<StateOutput>,
    /// The variables written to the trace.
    #[serde(default)]
    pub record: Vec<Port>,
    /// The digest each component must have, by component. A plan read back
    /// from a trace carries these, and is refused against anything else.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub components: BTreeMap<String, String>,
    /// What each component was built from, by component, when the plan came
    /// from a binding. With these a trace says enough to be run again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, Source>,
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
        for (id, expected) in &plan.components {
            let found = members
                .get(id)
                .ok_or_else(|| invalid(format!("the plan names unknown component {id}")))?
                .component
                .describe()
                .digest
                .as_deref();
            if found != Some(expected.as_str()) {
                return Err(invalid(format!(
                    "{id} is not the component this plan was locked against: expected {expected}, found {}",
                    found.unwrap_or("no digest")
                )));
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
            self.variable(&rule.level)?;
            if let Reaction::Send { event, to } = &rule.then
                && self
                    .descriptor(to)?
                    .event(event, EventDirection::In)
                    .is_none()
            {
                return Err(invalid(format!("{to} does not accept event {event}")));
            }
        }
        for rule in &self.plan.emitted {
            if !rules.insert(&rule.id) {
                return Err(invalid(format!("two rules are named {}", rule.id)));
            }
            if self
                .descriptor(&rule.from)?
                .event(&rule.event, EventDirection::Out)
                .is_none()
            {
                return Err(invalid(format!(
                    "{} does not emit event {}",
                    rule.from, rule.event
                )));
            }
            if let Reaction::Send { event, to } = &rule.then
                && self
                    .descriptor(to)?
                    .event(event, EventDirection::In)
                    .is_none()
            {
                return Err(invalid(format!("{to} does not accept event {event}")));
            }
        }
        for level in &self.plan.levels {
            let variable = self.variable(&level.parameter)?;
            if variable.causality != Causality::Parameter
                || variable.variability == Variability::Continuous
                || !level.value.is_finite()
            {
                return Err(invalid(format!("{} cannot hold a level", level.parameter)));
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
        // Lock the plan: record it with the digest of every component that
        // has one, and name the whole by its content.
        let mut locked = plan.clone();
        locked.digest = None;
        for (id, member) in &self.members {
            if let Some(digest) = &member.component.describe().digest {
                locked.components.insert(id.clone(), digest.clone());
            }
        }
        let locked = serde_json::to_value(&locked)
            .map_err(|error| invalid(format!("the plan cannot be recorded: {error}")))?;
        let mut recorder = SignalRecorder::new(
            Some(PlanRef {
                name: plan.name.clone(),
                // A digest the host gave, such as its binding source's, stands.
                digest: plan
                    .digest
                    .clone()
                    .or_else(|| Some(crate::component::digest(&locked))),
                locked: Some(locked),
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

        for level in &plan.levels {
            let held = number(&level.parameter, &self.get(&level.parameter)?)?;
            if (held - level.value).abs() > 1e-12 * level.value.abs().max(1.0) {
                return Err(invalid(format!(
                    "{} holds {held}, and the plan needs {}",
                    level.parameter, level.value
                )));
            }
        }

        let mut armed: BTreeMap<String, bool> = BTreeMap::new();
        let mut now: Time = 0;
        // Events emitted on the way to `now`, with the component that emitted them.
        let mut emitted: Vec<(String, String)> = Vec::new();
        let mut stalled = 0;
        loop {
            let on_grid = now.is_multiple_of(plan.step);
            // Read and decide against one snapshot, before any event is delivered.
            // Sampled rules are read at communication points only.
            let mut fired = Vec::new();
            for rule in plan.events.iter().filter(|_| on_grid) {
                let level = number(&rule.level, &self.get(&rule.level)?)? * rule.scale;
                let signal = number(&rule.signal, &self.get(&rule.signal)?)?;
                let past = if rule.rising {
                    signal > level
                } else {
                    signal < level
                };
                if past && !armed.get(&rule.id).copied().unwrap_or(false) {
                    match &rule.then {
                        Reaction::Send { event, to } => {
                            fired.push((rule.id.as_str(), event.as_str(), to.as_str()));
                        }
                        Reaction::Record { label } => {
                            let cause = Cause {
                                element: rule.element.clone(),
                                rule: Some(rule.id.clone()),
                                label: None,
                            };
                            recorder.record_ports(
                                now,
                                EntryKind::EventEmitted,
                                Some(&rule.signal.component),
                                label,
                                &[],
                                Some(cause),
                            )?;
                        }
                    }
                }
                armed.insert(rule.id.clone(), past);
            }
            let reacted = !emitted.is_empty();
            for (from, event) in &emitted {
                let mut handled = false;
                for rule in &plan.emitted {
                    if rule.from != *from || rule.event != *event {
                        continue;
                    }
                    handled = true;
                    match &rule.then {
                        Reaction::Send { event, to } => {
                            fired.push((rule.id.as_str(), event.as_str(), to.as_str()));
                        }
                        Reaction::Record { label } => {
                            let cause = Cause {
                                element: rule.element.clone().or_else(|| {
                                    self.descriptor(from)
                                        .ok()?
                                        .event(event, EventDirection::Out)?
                                        .element
                                        .clone()
                                }),
                                rule: Some(rule.id.clone()),
                                label: Some(event.clone()),
                            };
                            recorder.record_ports(
                                now,
                                EntryKind::EventEmitted,
                                Some(from),
                                label,
                                &[],
                                Some(cause),
                            )?;
                        }
                    }
                }
                if !handled {
                    recorder.record_ports(
                        now,
                        EntryKind::EventEmitted,
                        Some(from),
                        event,
                        &[],
                        None,
                    )?;
                }
            }
            emitted.clear();
            // Deliver in declaration order. Each reaction completes before the next.
            for (rule, event, to) in fired {
                let member = self
                    .members
                    .get_mut(to)
                    .ok_or_else(|| invalid(format!("unknown component {to}")))?;
                let delivery = member.component.deliver(event)?;
                let mut cause = member.component.explain().unwrap_or(Cause {
                    element: None,
                    rule: None,
                    label: None,
                });
                cause.rule = Some(rule.to_owned());
                let (kind, label) = match delivery {
                    Delivery::Applied => (EntryKind::EventDelivered, event.to_owned()),
                    Delivery::Rejected(reason) => {
                        (EntryKind::InputRejected, format!("{event}: {reason}"))
                    }
                };
                recorder.record_ports(now, kind, Some(to), &label, &[], Some(cause))?;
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
            // Record what holds at this point, after reactions and propagation:
            // at every communication point, and wherever an event was handled.
            if on_grid || reacted {
                let kind = if now == 0 {
                    EntryKind::RunStart
                } else {
                    EntryKind::Sample
                };
                recorder.record_ports(now, kind, None, "", &self.recorded()?, None)?;
            }

            if now == plan.end {
                break;
            }
            let next =
                (now - now % plan.step)
                    .checked_add(plan.step)
                    .ok_or(RunError::TimeOverflow {
                        now,
                        delay: plan.step,
                    })?;
            // Those that may stop short go first, so the rest can follow them.
            let mut order = self.members.iter_mut().collect::<Vec<_>>();
            order.sort_by_key(|(_, member)| !member.component.describe().time.early_return);
            let leaders = order
                .iter()
                .filter(|(_, member)| member.component.describe().time.early_return)
                .count();
            // With more than one, any of them may stop before the others. Each
            // that can remembers where it is, so it can be brought back.
            let restorable = |member: &Member| {
                let descriptor = member.component.describe();
                descriptor.time.early_return
                    && descriptor.supports(crate::component::Capability::SaveState)
            };
            if leaders > 1 {
                for (_, member) in order.iter_mut() {
                    if restorable(member) {
                        member.component.save_state()?;
                    }
                }
            }
            let mut reached = next;
            // A second pass runs only after a rollback, to the tick the
            // earliest stop of the first pass reached.
            for pass in 0..2 {
                let mut overshot: Vec<String> = Vec::new();
                let mut stepped: Vec<(String, Time)> = Vec::new();
                for (id, member) in order.iter_mut() {
                    let until =
                        reached
                            .checked_mul(member.ratio)
                            .ok_or(RunError::TimeOverflow {
                                now: reached,
                                delay: member.ratio,
                            })?;
                    let result = member.component.step(until)?;
                    let descriptor = member.component.describe();
                    for event in result.events {
                        if descriptor.event(&event, EventDirection::Out).is_none() {
                            return Err(invalid(format!("{id} emitted undeclared event {event}")));
                        }
                        emitted.push(((*id).clone(), event));
                    }
                    match result.reason {
                        StepReason::Terminated => {
                            return Err(invalid(format!(
                                "{id} terminated at tick {}",
                                result.reached
                            )));
                        }
                        _ if result.reached == until => {}
                        StepReason::EarlyReturn
                            if descriptor.time.early_return
                                && result.reached < until
                                && result.reached >= now * member.ratio
                                && result.reached.is_multiple_of(member.ratio) =>
                        {
                            // Everything stepped so far went further than this.
                            overshot.extend(stepped.iter().map(|(id, _)| id.clone()));
                            reached = result.reached / member.ratio;
                        }
                        _ => {
                            return Err(invalid(format!(
                                "{id} reported tick {} for a step to {until}",
                                result.reached
                            )));
                        }
                    }
                    stepped.push(((*id).clone(), reached));
                    if !descriptor.time.early_return && !overshot.is_empty() {
                        // Followers are stepped last, so this cannot happen.
                        return Err(invalid(format!(
                            "{id} was stepped before a component that stopped early"
                        )));
                    }
                }
                if overshot.is_empty() {
                    break;
                }
                // Some went past the earliest stop. Bring those back, forget
                // what they reported on the way, and step everything to it.
                if pass == 1 {
                    return Err(invalid(format!(
                        "the components did not agree on tick {reached} after being brought back"
                    )));
                }
                for (id, member) in order.iter_mut() {
                    if !overshot.contains(*id) {
                        continue;
                    }
                    if !restorable(member) {
                        return Err(invalid(format!(
                            "a component stopped at tick {reached}, earlier than {id} had already reached, and {id} cannot save its state"
                        )));
                    }
                    member.component.restore_state()?;
                }
                emitted.retain(|(id, _)| !overshot.contains(id));
            }
            stalled = if reached == now { stalled + 1 } else { 0 };
            if stalled > 10 {
                return Err(invalid(format!(
                    "the components stopped at tick {now} repeatedly without advancing"
                )));
            }
            now = reached;
        }
        recorder.record_ports(now, EntryKind::RunEnd, None, "end", &[], None)?;
        for member in self.members.values_mut() {
            member.component.terminate()?;
        }
        Ok(recorder.finish())
    }
}
