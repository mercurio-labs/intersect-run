//! Handwritten version 2 trace: declared signals and sparse values.
//!
//! Every recorded variable is a signal that names its component and, when the
//! language supplied one, its model element. An entry carries only the signals
//! that changed. The value of a signal at a tick is its last recorded value at
//! or before that tick.

use crate::{
    RunError, Time, Trace, TraceKind,
    component::{Cause, ComponentError, Descriptor, Unit, ValueType, Values},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanRef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// The plan itself, as it ran: the clock, every rule and level, and the
    /// digest each component had. With the same components it runs again to
    /// the same trace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Clock {
    pub nanos_per_tick: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentRef {
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signal {
    pub id: u32,
    pub component: String,
    pub variable: String,
    #[serde(rename = "type")]
    pub value_type: ValueType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    /// For an enumerated signal, the model element each value stands for.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub elements: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    RunStart,
    EventDelivered,
    InputRejected,
    StepFired,
    TimeAdvanced,
    /// A component emitted an event during a step. The label is the name a
    /// rule gave the moment, or the event's own name.
    EventEmitted,
    /// A recording tick with no event.
    Sample,
    RunEnd,
}

impl From<TraceKind> for EntryKind {
    fn from(kind: TraceKind) -> Self {
        match kind {
            TraceKind::RunStart => Self::RunStart,
            TraceKind::EventDelivered => Self::EventDelivered,
            TraceKind::InputRejected => Self::InputRejected,
            TraceKind::StepFired => Self::StepFired,
            TraceKind::TimeAdvanced => Self::TimeAdvanced,
            TraceKind::RunEnd => Self::RunEnd,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalEntry {
    pub seq: u64,
    pub time: Time,
    pub kind: EntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// The signals that changed at this entry, by signal identifier.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<u32, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalTrace {
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanRef>,
    pub clock: Clock,
    pub components: Vec<ComponentRef>,
    pub signals: Vec<Signal>,
    pub entries: Vec<SignalEntry>,
}

/// Where one signal's value sits in a version 1 observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationSignal {
    /// An RFC 6901 JSON pointer into the observation.
    pub pointer: String,
    pub variable: String,
    #[serde(rename = "type")]
    pub value_type: ValueType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
}

impl SignalTrace {
    pub const FORMAT: &'static str = "intersect.run.trace.v2";

    /// The value of every signal at `time`. Signals with no value yet are absent.
    pub fn at(&self, time: Time) -> BTreeMap<u32, &Value> {
        let mut values = BTreeMap::new();
        for entry in self.entries.iter().take_while(|entry| entry.time <= time) {
            for (id, value) in &entry.values {
                values.insert(*id, value);
            }
        }
        values
    }

    /// The values at `time` grouped by model element, then by variable.
    /// Signals without an element key are omitted.
    pub fn by_element(&self, time: Time) -> BTreeMap<&str, BTreeMap<&str, &Value>> {
        let values = self.at(time);
        let mut elements: BTreeMap<&str, BTreeMap<&str, &Value>> = BTreeMap::new();
        for signal in &self.signals {
            if let (Some(element), Some(value)) =
                (signal.element.as_deref(), values.get(&signal.id))
            {
                elements
                    .entry(element)
                    .or_default()
                    .insert(signal.variable.as_str(), value);
            }
        }
        elements
    }

    /// The first way `other` differs from this trace, in words, or nothing
    /// when they record the same run. Numbers may differ by `tolerance`,
    /// relative to the larger of the two and to one; zero asks for the same
    /// numbers exactly.
    pub fn difference(&self, other: &Self, tolerance: f64) -> Option<String> {
        if self.clock != other.clock {
            return Some("the clocks differ".into());
        }
        if self.components != other.components {
            let changed = self
                .components
                .iter()
                .find(|component| !other.components.contains(component))
                .or_else(|| {
                    other
                        .components
                        .iter()
                        .find(|component| !self.components.contains(component))
                });
            return Some(format!(
                "component {} differs",
                changed.map_or("order", |component| component.id.as_str())
            ));
        }
        if self.signals != other.signals {
            return Some("the recorded signals differ".into());
        }
        let name = |id: &u32| {
            self.signals
                .iter()
                .find(|signal| signal.id == *id)
                .map_or_else(
                    || id.to_string(),
                    |s| format!("{}.{}", s.component, s.variable),
                )
        };
        let seconds = |time: Time| time as f64 * self.clock.nanos_per_tick as f64 / 1e9;
        let same = |a: &Value, b: &Value| match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() <= tolerance * a.abs().max(b.abs()).max(1.0),
            _ => a == b,
        };
        for (mine, theirs) in self.entries.iter().zip(&other.entries) {
            let at = format!("entry {} at {} s", mine.seq, seconds(mine.time));
            if (
                mine.time,
                mine.kind,
                &mine.component,
                &mine.label,
                &mine.cause,
            ) != (
                theirs.time,
                theirs.kind,
                &theirs.component,
                &theirs.label,
                &theirs.cause,
            ) {
                return Some(format!(
                    "{at}: {:?} {} became {:?} {} at {} s",
                    mine.kind,
                    mine.label,
                    theirs.kind,
                    theirs.label,
                    seconds(theirs.time)
                ));
            }
            for id in mine.values.keys().chain(theirs.values.keys()) {
                match (mine.values.get(id), theirs.values.get(id)) {
                    (Some(a), Some(b)) if same(a, b) => {}
                    (a, b) => {
                        let shown = |value: Option<&Value>| {
                            value.map_or("unchanged".to_owned(), Value::to_string)
                        };
                        return Some(format!(
                            "{at}: {} was {} and is now {}",
                            name(id),
                            shown(a),
                            shown(b)
                        ));
                    }
                }
            }
        }
        if self.entries.len() != other.entries.len() {
            return Some(format!(
                "{} entries became {}",
                self.entries.len(),
                other.entries.len()
            ));
        }
        None
    }

    /// Read a version 1 trace as one component. The language supplies the
    /// signal table once; observation parts it does not name are dropped.
    pub fn from_v1(
        trace: &Trace,
        component: ComponentRef,
        signals: &[ObservationSignal],
    ) -> Result<Self, ComponentError> {
        if trace.header.format != Trace::FORMAT {
            return Err(ComponentError::Input(format!(
                "expected a {} trace",
                Trace::FORMAT
            )));
        }
        let mut recorder = SignalRecorder::new(
            Some(PlanRef {
                name: trace.header.profile.name.clone(),
                digest: trace.header.metadata.model_digest.clone(),
                locked: None,
            }),
            trace.header.profile.nanos_per_tick,
        );
        let ids = signals
            .iter()
            .map(|signal| {
                recorder.add_signal(
                    &component.id,
                    &signal.variable,
                    signal.value_type.clone(),
                    signal.unit.clone(),
                    signal.element.clone(),
                    BTreeMap::new(),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let id = component.id.clone();
        recorder.trace.components.push(component);
        for entry in &trace.entries {
            let mut values = BTreeMap::new();
            if let Some(observation) = &entry.observation {
                for (signal, id) in signals.iter().zip(&ids) {
                    if let Some(value) = observation.pointer(&signal.pointer) {
                        values.insert(*id, value.clone());
                    }
                }
            }
            recorder.push(
                entry.time,
                entry.kind.into(),
                Some(&id),
                &entry.label,
                values,
                None,
            )?;
        }
        Ok(recorder.finish())
    }
}

/// Builds a version 2 trace, writing only the values that changed.
pub struct SignalRecorder {
    trace: SignalTrace,
    index: BTreeMap<(String, String), u32>,
    last: BTreeMap<u32, Value>,
}

impl SignalRecorder {
    pub fn new(plan: Option<PlanRef>, nanos_per_tick: u64) -> Self {
        Self {
            trace: SignalTrace {
                format: SignalTrace::FORMAT.into(),
                plan,
                clock: Clock { nanos_per_tick },
                components: Vec::new(),
                signals: Vec::new(),
                entries: Vec::new(),
            },
            index: BTreeMap::new(),
            last: BTreeMap::new(),
        }
    }

    /// Declare a component and the variables to record from it. Signal
    /// declarations, including element keys, are copied from the descriptor.
    pub fn add_component(
        &mut self,
        descriptor: &Descriptor,
        variables: &[&str],
    ) -> Result<(), ComponentError> {
        if self
            .trace
            .components
            .iter()
            .any(|component| component.id == descriptor.id)
        {
            return Err(ComponentError::Descriptor(format!(
                "component {} is already recorded",
                descriptor.id
            )));
        }
        for name in variables {
            let variable = descriptor
                .variable(name)
                .ok_or_else(|| ComponentError::UnknownVariable((*name).into()))?;
            self.add_signal(
                &descriptor.id,
                &variable.name,
                variable.value_type.clone(),
                variable.unit.clone(),
                variable.element.clone(),
                variable.value_elements.clone(),
            )?;
        }
        self.trace.components.push(ComponentRef {
            id: descriptor.id.clone(),
            kind: descriptor.kind.clone(),
            element: descriptor.element.clone(),
            digest: descriptor.digest.clone(),
        });
        Ok(())
    }

    fn add_signal(
        &mut self,
        component: &str,
        variable: &str,
        value_type: ValueType,
        unit: Option<Unit>,
        element: Option<String>,
        elements: BTreeMap<String, String>,
    ) -> Result<u32, ComponentError> {
        let id = u32::try_from(self.trace.signals.len())
            .map_err(|_| ComponentError::Input("too many signals".into()))?;
        if self
            .index
            .insert((component.into(), variable.into()), id)
            .is_some()
        {
            return Err(ComponentError::Descriptor(format!(
                "signal {component}.{variable} is already recorded"
            )));
        }
        self.trace.signals.push(Signal {
            id,
            component: component.into(),
            variable: variable.into(),
            value_type,
            unit,
            element,
            elements,
        });
        Ok(id)
    }

    /// Append an entry. `values` are the component's current values by
    /// variable name; unchanged ones are left out of the entry.
    pub fn record(
        &mut self,
        time: Time,
        kind: EntryKind,
        component: Option<&str>,
        label: &str,
        values: &Values,
        cause: Option<Cause>,
    ) -> Result<(), ComponentError> {
        let mut ids = BTreeMap::new();
        for (name, value) in values {
            let component = component.ok_or(ComponentError::Input(
                "values need the component they were read from".into(),
            ))?;
            let id = self
                .index
                .get(&(component.to_owned(), name.clone()))
                .ok_or_else(|| ComponentError::UnknownVariable(format!("{component}.{name}")))?;
            ids.insert(*id, value.clone());
        }
        self.push(time, kind, component, label, ids, cause)
    }

    /// Append an entry whose values come from several components. Each value
    /// names the component and variable it was read from.
    pub fn record_ports(
        &mut self,
        time: Time,
        kind: EntryKind,
        component: Option<&str>,
        label: &str,
        values: &[(crate::coordinator::Port, Value)],
        cause: Option<Cause>,
    ) -> Result<(), ComponentError> {
        let mut ids = BTreeMap::new();
        for (port, value) in values {
            let id = self
                .index
                .get(&(port.component.clone(), port.variable.clone()))
                .ok_or_else(|| ComponentError::UnknownVariable(port.to_string()))?;
            ids.insert(*id, value.clone());
        }
        self.push(time, kind, component, label, ids, cause)
    }

    fn push(
        &mut self,
        time: Time,
        kind: EntryKind,
        component: Option<&str>,
        label: &str,
        mut values: BTreeMap<u32, Value>,
        cause: Option<Cause>,
    ) -> Result<(), ComponentError> {
        if let Some(previous) = self.trace.entries.last()
            && time < previous.time
        {
            return Err(RunError::PastEvent {
                now: previous.time,
                requested: time,
            }
            .into());
        }
        values.retain(|id, value| self.last.get(id) != Some(value));
        for (id, value) in &values {
            self.last.insert(*id, value.clone());
        }
        let seq =
            u64::try_from(self.trace.entries.len()).map_err(|_| RunError::SequenceOverflow)?;
        self.trace.entries.push(SignalEntry {
            seq,
            time,
            kind,
            component: component.map(str::to_owned),
            label: label.into(),
            values,
            cause,
        });
        Ok(())
    }

    pub fn finish(self) -> SignalTrace {
        self.trace
    }
}
