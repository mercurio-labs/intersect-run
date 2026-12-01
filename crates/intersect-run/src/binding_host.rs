//! Handwritten shared half of a binding host: what every host does once it
//! has resolved a binding's participants to components.
//!
//! A host decides what a participant kind means and builds the components.
//! This module then completes their descriptors with the units a catalog
//! states, resolves the binding into a plan, gives each bridged component the
//! levels the plan asks for, and runs the coordinator. It knows no language
//! and no unit: both arrive as data.

use crate::{
    Time,
    bridge::{BridgeComponent, Transport},
    component::{Component, ComponentError, Descriptor, Unit, Values},
    compose::Binding,
    coordinator::{Coordinator, Plan},
    signal_trace::SignalTrace,
    study::Case,
};
use serde::Deserialize;
use std::collections::BTreeMap;

/// `indicator` is the Boolean output a component raises once `signal` is at or
/// below the level held by the parameter `level`, or at or above it when
/// `rising`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogCrossing {
    pub signal: String,
    /// Earlier catalogs called this `below`.
    #[serde(alias = "below")]
    pub level: String,
    #[serde(default)]
    pub rising: bool,
    pub indicator: String,
}

/// One component a binding can name as `catalog:NAME`: something with the
/// component contract's shape that a host builds from a file. An FMU is the
/// usual one.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogFmu {
    /// The engine that runs the file, such as `fmi.cs@3`. Left out, the host
    /// decides from the file.
    #[serde(default)]
    pub engine: Option<String>,
    /// Relative to the catalog file.
    pub file: String,
    /// Variable name to unit label, for variables whose unit the FMU omits.
    #[serde(default)]
    pub units: BTreeMap<String, String>,
    /// The crossings the FMU finds itself. An FMU does not say what its
    /// outputs mean, so the catalog does.
    #[serde(default)]
    pub crossings: Vec<CatalogCrossing>,
    /// How to make the file, in words or as a command. A host shows it when
    /// the file is missing: an FMU is built, and is rarely kept with a project.
    #[serde(default)]
    pub build: Option<String>,
}

impl CatalogFmu {
    /// The arguments that tell the FMPy bridge which crossings to report.
    pub fn bridge_arguments(&self) -> Vec<String> {
        self.crossings
            .iter()
            .flat_map(|crossing| {
                [
                    "--crossing".to_owned(),
                    format!(
                        "{}:{}:{}{}",
                        crossing.signal,
                        crossing.level,
                        crossing.indicator,
                        if crossing.rising { ":rising" } else { "" }
                    ),
                ]
            })
            .collect()
    }
}

/// What a binding's `catalog:` targets resolve to.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Catalog {
    /// What `is component "catalog:NAME"` may name.
    #[serde(default)]
    pub components: BTreeMap<String, CatalogFmu>,
    /// The older spelling, for `is fmu "catalog:NAME"`. Both are searched.
    #[serde(default)]
    pub fmus: BTreeMap<String, CatalogFmu>,
    /// Earlier catalogs also listed SysML files. Model files now reach a host
    /// another way, so this is accepted and unused.
    #[serde(default, rename = "sysml")]
    _sysml: serde_json::Value,
}

impl Catalog {
    /// The entry a participant target of the form `catalog:NAME` names.
    pub fn fmu(&self, target: &str) -> Result<&CatalogFmu, String> {
        let name = target
            .strip_prefix("catalog:")
            .ok_or_else(|| format!("target {target:?} must be catalog:NAME"))?;
        self.components
            .get(name)
            .or_else(|| self.fmus.get(name))
            .ok_or_else(|| format!("the catalog has no component named {name}"))
    }

    /// Whether a participant kind is one this catalog resolves: `component`,
    /// or the older `fmu`.
    pub fn resolves(kind: &str) -> bool {
        matches!(kind, "component" | "fmu")
    }
}

/// A component as a host built it. A bridged one is kept by its own type until
/// the plan is known, since the plan may give it levels.
pub enum Built<T: Transport> {
    Bridged(Box<BridgeComponent<T>>),
    Other(Box<dyn Component>),
}

impl<T: Transport> Built<T> {
    pub fn describe(&self) -> &Descriptor {
        match self {
            Self::Bridged(component) => component.describe(),
            Self::Other(component) => component.describe(),
        }
    }
}

/// One participant, in the binding's order, with the units a catalog states
/// for its variables.
pub struct Resolved<T: Transport> {
    pub component: Built<T>,
    pub units: BTreeMap<String, String>,
}

fn problem(message: String) -> ComponentError {
    ComponentError::Input(message)
}

/// The participants' descriptors, completed with the units a catalog states.
/// A catalog may state a unit the component left out. It only informs how the
/// binding and its study are resolved; a unit the component declares wins.
pub fn descriptors<T: Transport>(
    participants: &[Resolved<T>],
    units: &BTreeMap<String, Unit>,
) -> Result<Vec<Descriptor>, ComponentError> {
    let mut descriptors = Vec::new();
    for participant in participants {
        let mut descriptor = participant.component.describe().clone();
        for (variable, label) in &participant.units {
            let id = descriptor.id.clone();
            let unit = units
                .get(label)
                .ok_or_else(|| problem(format!("{id}: catalog unit {label} is not known")))?;
            let target = descriptor
                .variables
                .iter_mut()
                .find(|known| known.name == *variable)
                .ok_or_else(|| {
                    problem(format!("{id}: catalog names unknown variable {variable}"))
                })?;
            match &target.unit {
                None => target.unit = Some(unit.clone()),
                Some(own) if own.label == *label => {}
                Some(own) => {
                    return Err(problem(format!(
                        "{id}: catalog unit {label} for {variable} conflicts with its own unit {}",
                        own.label
                    )));
                }
            }
        }
        descriptors.push(descriptor);
    }
    Ok(descriptors)
}

/// Resolve the binding against its components and run it to `end` ticks.
/// `units` is every unit label the binding, a catalog or a descriptor uses.
/// `case` is the variant the participants were built for; the plan records
/// its values, so the trace says what each component was given.
pub fn run<T: Transport + 'static>(
    binding: &Binding,
    participants: Vec<Resolved<T>>,
    units: &BTreeMap<String, Unit>,
    nanos_per_tick: u64,
    end: Time,
    case: &Case,
) -> Result<SignalTrace, ComponentError> {
    let descriptors = descriptors(&participants, units)?;
    let mut plan = binding.plan(
        &descriptors.iter().collect::<Vec<_>>(),
        units,
        nanos_per_tick,
        end,
    )?;
    for (alias, source) in &mut plan.sources {
        source.parameters = case.parameters(alias);
    }
    run_plan(plan, participants)
}

/// The plan a trace was run from, as the trace recorded it. Run with the same
/// components it gives the same trace; against any other it is refused.
pub fn locked_plan(trace: &SignalTrace) -> Result<Plan, ComponentError> {
    let locked = trace
        .plan
        .as_ref()
        .and_then(|plan| plan.locked.clone())
        .ok_or_else(|| problem("the trace does not carry the plan it was run from".into()))?;
    serde_json::from_value(locked)
        .map_err(|error| problem(format!("the trace's plan cannot be read: {error}")))
}

/// Run a plan with the components a host built for it.
pub fn run_plan<T: Transport + 'static>(
    plan: Plan,
    participants: Vec<Resolved<T>>,
) -> Result<SignalTrace, ComponentError> {
    // A crossing's level is fixed before the run, so it is given to the
    // component that watches for it now, before the coordinator initializes it.
    let mut ready: Vec<Box<dyn Component>> = Vec::new();
    for participant in participants {
        ready.push(match participant.component {
            Built::Bridged(mut bridged) => {
                let levels: Values = plan
                    .levels
                    .iter()
                    .filter(|level| level.parameter.component == bridged.describe().id)
                    .map(|level| (level.parameter.variable.clone(), level.value.into()))
                    .collect();
                if !levels.is_empty() {
                    bridged.parameters(&levels)?;
                }
                bridged
            }
            Built::Other(component) => component,
        });
    }
    Coordinator::new(plan, ready)?.run()
}
