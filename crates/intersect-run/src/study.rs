//! Handwritten study: what a binding measures in a run and what it requires
//! of the measures.
//!
//! ```text
//! run until 340 s
//! measure reserveSeconds is time of ReserveReached in s
//! measure finalCharge is battery.charge at end
//! require reserveSeconds at least criterion.minimumSeconds s
//! case baseline
//! case early { manager.thresholdPercent is 25 }
//! ```
//!
//! A study is read with the binding and judged against a trace. Run knows no
//! unit and no language here either: limits come from parameters the
//! components declare, and units from the host's table.

use crate::{
    Time,
    component::{Causality, Descriptor, Unit},
    compose::{BindingError, Quantity},
    coordinator::Port,
    signal_trace::{EntryKind, SignalTrace},
};
use serde::Serialize;
use std::collections::BTreeMap;

/// What a measure reads from a run.
#[derive(Debug, Clone, PartialEq)]
pub enum MeasureKind {
    /// When a recorded moment or a delivered event first happened.
    TimeOf(String),
    /// A signal's value at the end of the run, or at a stated time.
    At(Port, Option<(f64, String)>),
    Minimum(Port),
    Maximum(Port),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Measure {
    pub name: String,
    pub kind: MeasureKind,
    /// The unit the measure is stated in, as written after `in`.
    pub unit: Option<String>,
    pub line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Comparison {
    AtLeast,
    AtMost,
}

/// What a measure is compared with: a number as written, or a parameter.
#[derive(Debug, Clone, PartialEq)]
pub enum Limit {
    Number(f64, Option<String>),
    Parameter(Quantity),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Requirement {
    pub measure: String,
    pub comparison: Comparison,
    pub limit: Limit,
    /// The model element the requirement comes from, as written after `for`.
    pub element: Option<String>,
    pub line: usize,
}

/// One variant of the run: parameter values that replace the declared ones.
#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    pub name: String,
    pub overrides: Vec<(Port, f64)>,
    pub line: usize,
}

impl Case {
    /// The values this case gives one participant, by variable.
    pub fn parameters(&self, participant: &str) -> BTreeMap<String, serde_json::Value> {
        self.overrides
            .iter()
            .filter(|(port, _)| port.component == participant)
            .map(|(port, value)| {
                // A whole number is given as one, so an integer parameter takes it.
                let value = if value.fract() == 0.0 && value.abs() < 9e15 {
                    serde_json::Value::from(*value as i64)
                } else {
                    serde_json::Value::from(*value)
                };
                (port.variable.clone(), value)
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Study {
    /// How long to run, and the unit it was written in.
    pub until: Option<(f64, String)>,
    pub measures: Vec<Measure>,
    pub requirements: Vec<Requirement>,
    pub cases: Vec<Case>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Verdict {
    Pass,
    Fail,
    /// The run does not settle it, such as a moment that never came.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeasureResult {
    pub name: String,
    /// The value, or nothing when the run does not give one.
    pub value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequirementResult {
    /// The requirement's source lines, as `Name.bind:line`.
    pub id: String,
    pub measure: String,
    pub comparison: Comparison,
    /// The limit in the measure's unit.
    pub limit: f64,
    pub value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
}

/// What one run showed.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseReport {
    pub case: String,
    pub measures: Vec<MeasureResult>,
    pub requirements: Vec<RequirementResult>,
    /// Fail if any requirement fails, else unknown if any is, else pass.
    pub verdict: Verdict,
}

struct ResolvedMeasure {
    name: String,
    kind: ResolvedKind,
    unit: Option<String>,
    /// Multiply a base-unit value by this to state it in the measure's unit.
    factor: f64,
}

enum ResolvedKind {
    TimeOf(String),
    At(Port, Option<Time>),
    Minimum(Port),
    Maximum(Port),
}

struct ResolvedRequirement {
    id: String,
    measure: usize,
    comparison: Comparison,
    limit: f64,
    element: Option<String>,
}

/// A study checked against its components and ready to judge a trace.
pub struct ResolvedStudy {
    measures: Vec<ResolvedMeasure>,
    requirements: Vec<ResolvedRequirement>,
    nanos_per_tick: u64,
}

fn fail<T>(line: usize, message: impl Into<String>) -> Result<T, BindingError> {
    Err(BindingError {
        line,
        message: message.into(),
    })
}

fn is_time(unit: &Unit) -> bool {
    unit.base
        .iter()
        .filter(|(_, power)| **power != 0)
        .eq([(&"s".to_owned(), &1)])
}

impl Study {
    /// The ports a study reads, which a plan must record.
    pub fn ports(&self) -> Vec<Port> {
        self.measures
            .iter()
            .filter_map(|measure| match &measure.kind {
                MeasureKind::At(port, _)
                | MeasureKind::Minimum(port)
                | MeasureKind::Maximum(port) => Some(port.clone()),
                MeasureKind::TimeOf(_) => None,
            })
            .collect()
    }

    /// Check the study against the components and fix every limit as a
    /// number in its measure's unit. `binding` names the requirements.
    pub fn resolve(
        &self,
        binding: &str,
        descriptors: &[&Descriptor],
        units: &BTreeMap<String, Unit>,
        nanos_per_tick: u64,
    ) -> Result<ResolvedStudy, BindingError> {
        let known = |label: &str, line: usize| {
            units.get(label).ok_or_else(|| BindingError {
                line,
                message: format!("unit {label} is not in the unit table"),
            })
        };
        let variable = |port: &Port, line: usize| {
            descriptors
                .iter()
                .find(|descriptor| descriptor.id == port.component)
                .and_then(|descriptor| descriptor.variable(&port.variable))
                .ok_or_else(|| BindingError {
                    line,
                    message: format!("{port} is not a variable of a participant"),
                })
        };
        // A descriptor may give a unit by label alone; the table completes it.
        let unit_of = |port: &Port, line: usize| -> Result<Option<Unit>, BindingError> {
            Ok(variable(port, line)?.unit.as_ref().map(|unit| {
                if unit.base.is_empty() && unit.factor.is_none() {
                    units
                        .get(&unit.label)
                        .cloned()
                        .unwrap_or_else(|| unit.clone())
                } else {
                    unit.clone()
                }
            }))
        };
        let mut measures: Vec<ResolvedMeasure> = Vec::new();
        // The unit each measure is stated in, as data, for converting limits.
        let mut stated: Vec<Option<Unit>> = Vec::new();
        for measure in &self.measures {
            let line = measure.line;
            if measures.iter().any(|known| known.name == measure.name) {
                return fail(line, format!("two measures are named {}", measure.name));
            }
            let written = match &measure.unit {
                Some(label) => Some(known(label, line)?.clone()),
                None => None,
            };
            let (kind, own) = match &measure.kind {
                MeasureKind::TimeOf(moment) => {
                    // A time with no stated unit is in seconds.
                    let seconds = Unit {
                        label: "s".into(),
                        base: [("s".to_owned(), 1)].into(),
                        factor: None,
                        offset: None,
                    };
                    (ResolvedKind::TimeOf(moment.clone()), Some(seconds))
                }
                MeasureKind::At(port, at) => {
                    let at = match at {
                        None => None,
                        Some((value, label)) => {
                            let unit = known(label, line)?;
                            if !is_time(unit) {
                                return fail(line, format!("{label} is not a time unit"));
                            }
                            let ticks =
                                value * unit.factor.unwrap_or(1.0) * 1e9 / nanos_per_tick as f64;
                            if !(0.0..1e15).contains(&ticks) || ticks.fract() != 0.0 {
                                return fail(line, "the time is not a whole number of ticks");
                            }
                            Some(ticks as Time)
                        }
                    };
                    (ResolvedKind::At(port.clone(), at), unit_of(port, line)?)
                }
                MeasureKind::Minimum(port) => {
                    (ResolvedKind::Minimum(port.clone()), unit_of(port, line)?)
                }
                MeasureKind::Maximum(port) => {
                    (ResolvedKind::Maximum(port.clone()), unit_of(port, line)?)
                }
            };
            let factor = match (&own, &written) {
                (Some(own), Some(written)) => {
                    if !own.same_dimension(written) {
                        return fail(
                            line,
                            format!("{} cannot be stated in {}", measure.name, written.label),
                        );
                    }
                    own.factor.unwrap_or(1.0) / written.factor.unwrap_or(1.0)
                }
                // A unit stated for a signal that declares none must be a pure number.
                (None, Some(written)) => {
                    if written.base.values().any(|power| *power != 0) {
                        return fail(
                            line,
                            format!("{} reads a signal that declares no unit", measure.name),
                        );
                    }
                    1.0 / written.factor.unwrap_or(1.0)
                }
                (_, None) => 1.0,
            };
            let unit = written.or(own);
            measures.push(ResolvedMeasure {
                name: measure.name.clone(),
                kind,
                unit: unit.as_ref().map(|unit| unit.label.clone()),
                factor,
            });
            stated.push(unit);
        }

        let mut requirements = Vec::new();
        for requirement in &self.requirements {
            let line = requirement.line;
            let Some(measure) = measures
                .iter()
                .position(|known| known.name == requirement.measure)
            else {
                return fail(line, format!("{} is not a measure", requirement.measure));
            };
            let (number, limit_unit) = match &requirement.limit {
                Limit::Number(value, label) => (
                    *value,
                    match label {
                        Some(label) => Some(known(label, line)?.clone()),
                        None => None,
                    },
                ),
                Limit::Parameter(quantity) => {
                    let source = variable(&quantity.port, line)?;
                    let Some(value) = Some(source)
                        .filter(|source| source.causality == Causality::Parameter)
                        .and_then(|source| source.start.as_ref())
                        .and_then(serde_json::Value::as_f64)
                    else {
                        return fail(
                            line,
                            format!("{} must be a parameter with a number", quantity.port),
                        );
                    };
                    let unit = match &quantity.unit {
                        Some(label) => Some(known(label, line)?.clone()),
                        None => unit_of(&quantity.port, line)?,
                    };
                    (value, unit)
                }
            };
            let limit = match (&limit_unit, &stated[measure]) {
                (Some(limit), Some(measure_unit)) => {
                    if !limit.same_dimension(measure_unit) {
                        return fail(
                            line,
                            format!(
                                "the limit and {} have different dimensions",
                                requirement.measure
                            ),
                        );
                    }
                    number * limit.factor.unwrap_or(1.0) / measure_unit.factor.unwrap_or(1.0)
                }
                (Some(limit), None) => number * limit.factor.unwrap_or(1.0),
                (None, _) => number,
            };
            requirements.push(ResolvedRequirement {
                id: format!("{binding}.bind:{line}"),
                measure,
                comparison: requirement.comparison,
                limit,
                element: requirement.element.clone(),
            });
        }
        let mut names = Vec::new();
        for case in &self.cases {
            if names.contains(&&case.name) {
                return fail(case.line, format!("two cases are named {}", case.name));
            }
            names.push(&case.name);
            for (port, _) in &case.overrides {
                if variable(port, case.line)?.causality != Causality::Parameter {
                    return fail(
                        case.line,
                        format!("{port} is not a parameter a case can set"),
                    );
                }
            }
        }
        Ok(ResolvedStudy {
            measures,
            requirements,
            nanos_per_tick,
        })
    }
}

impl ResolvedStudy {
    /// Read the measures off a trace and judge each requirement.
    pub fn judge(&self, case: &str, trace: &SignalTrace) -> CaseReport {
        let end = trace.entries.last().map_or(0, |entry| entry.time);
        let seconds = |ticks: Time| ticks as f64 * self.nanos_per_tick as f64 / 1e9;
        let signal = |port: &Port| {
            trace
                .signals
                .iter()
                .find(|signal| {
                    signal.component == port.component && signal.variable == port.variable
                })
                .map(|signal| signal.id)
        };
        // Every value a signal took, in order.
        let series = |port: &Port| -> Vec<(Time, f64)> {
            let Some(id) = signal(port) else {
                return Vec::new();
            };
            trace
                .entries
                .iter()
                .filter_map(|entry| Some((entry.time, entry.values.get(&id)?.as_f64()?)))
                .collect()
        };
        let values = self
            .measures
            .iter()
            .map(|measure| {
                let value = match &measure.kind {
                    ResolvedKind::TimeOf(moment) => trace
                        .entries
                        .iter()
                        .find(|entry| {
                            matches!(
                                entry.kind,
                                EntryKind::EventEmitted | EntryKind::EventDelivered
                            ) && entry.label == *moment
                        })
                        .map(|entry| seconds(entry.time)),
                    ResolvedKind::At(port, at) => {
                        let at = at.unwrap_or(end);
                        if at > end {
                            None
                        } else {
                            series(port)
                                .iter()
                                .rev()
                                .find(|(time, _)| *time <= at)
                                .map(|(_, value)| *value)
                        }
                    }
                    ResolvedKind::Minimum(port) => series(port)
                        .iter()
                        .map(|(_, value)| *value)
                        .reduce(f64::min),
                    ResolvedKind::Maximum(port) => series(port)
                        .iter()
                        .map(|(_, value)| *value)
                        .reduce(f64::max),
                };
                value.map(|value| value * measure.factor)
            })
            .collect::<Vec<_>>();
        let requirements = self
            .requirements
            .iter()
            .map(|requirement| {
                let measure = &self.measures[requirement.measure];
                let value = values[requirement.measure];
                let verdict = match (value, requirement.comparison) {
                    (Some(value), Comparison::AtLeast) if value >= requirement.limit => {
                        Verdict::Pass
                    }
                    (Some(value), Comparison::AtMost) if value <= requirement.limit => {
                        Verdict::Pass
                    }
                    (Some(_), _) => Verdict::Fail,
                    // A moment that never came in a run at least as long as
                    // the limit came later than the limit, whenever it comes.
                    (None, comparison) if matches!(measure.kind, ResolvedKind::TimeOf(_)) => {
                        let ran = seconds(end) * measure.factor;
                        match comparison {
                            Comparison::AtLeast if ran >= requirement.limit => Verdict::Pass,
                            Comparison::AtMost if ran >= requirement.limit => Verdict::Fail,
                            _ => Verdict::Unknown,
                        }
                    }
                    (None, _) => Verdict::Unknown,
                };
                RequirementResult {
                    id: requirement.id.clone(),
                    measure: measure.name.clone(),
                    comparison: requirement.comparison,
                    limit: requirement.limit,
                    value,
                    unit: measure.unit.clone(),
                    verdict,
                    element: requirement.element.clone(),
                }
            })
            .collect::<Vec<_>>();
        let verdict = if requirements
            .iter()
            .any(|result| result.verdict == Verdict::Fail)
        {
            Verdict::Fail
        } else if requirements
            .iter()
            .any(|result| result.verdict == Verdict::Unknown)
        {
            Verdict::Unknown
        } else {
            Verdict::Pass
        };
        CaseReport {
            case: case.into(),
            measures: self
                .measures
                .iter()
                .zip(&values)
                .map(|(measure, value)| MeasureResult {
                    name: measure.name.clone(),
                    value: *value,
                    unit: measure.unit.clone(),
                })
                .collect(),
            requirements,
            verdict,
        }
    }
}
