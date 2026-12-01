//! Handwritten language-neutral component contract.
//!
//! A component is anything that advances in time behind declared variables and
//! events. A coordinator addresses it only through its descriptor and these
//! calls. Units are carried as data and are never interpreted here.

use crate::{RunError, Time};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
};

/// A digest of JSON data as `sha256:<hex>`, for naming an engine input or a
/// locked plan by its content.
pub fn digest(value: &Value) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(value.to_string().as_bytes());
    let hex = hash
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("sha256:{hex}")
}

/// Variable names and portable values. The component checks types.
pub type Values = BTreeMap<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Causality {
    Input,
    Output,
    Parameter,
    /// Internal state exposed for observation.
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Variability {
    Constant,
    Fixed,
    Discrete,
    Continuous,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ValueType {
    Real,
    Int,
    Bool,
    String,
    /// The permitted literals, in declaration order.
    Enum(Vec<String>),
}

impl ValueType {
    /// Whether a portable value fits this type. Integers are accepted as reals.
    pub fn admits(&self, value: &Value) -> bool {
        match self {
            Self::Real => value.as_f64().is_some_and(f64::is_finite),
            Self::Int => value.is_i64() || value.is_u64(),
            Self::Bool => value.is_boolean(),
            Self::String => value.is_string(),
            Self::Enum(literals) => value
                .as_str()
                .is_some_and(|literal| literals.iter().any(|known| known == literal)),
        }
    }
}

/// A unit as data. `base` holds SI base-unit exponents by symbol, and a value
/// in this unit times `factor` plus `offset` is the value in base units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    pub label: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub base: BTreeMap<String, i8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factor: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<f64>,
}

impl Unit {
    /// Whether two units measure the same dimension. Labels are not compared.
    pub fn same_dimension(&self, other: &Self) -> bool {
        let exponents = |unit: &Self| {
            unit.base
                .iter()
                .filter(|(_, exponent)| **exponent != 0)
                .map(|(symbol, exponent)| (symbol.clone(), *exponent))
                .collect::<BTreeMap<_, _>>()
        };
        exponents(self) == exponents(other)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Variable {
    pub name: String,
    pub causality: Causality,
    pub variability: Variability,
    #[serde(rename = "type")]
    pub value_type: ValueType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    /// The language's durable key for the model element this variable realises.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Value>,
    /// For an enumerated variable, the model element each literal stands for,
    /// such as the state a state machine's `state` value names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub value_elements: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventDirection {
    In,
    Out,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventDecl {
    pub name: String,
    pub direction: EventDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    /// For an emitted event, the crossing it reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crossing: Option<Crossing>,
}

/// What an emitted event means: `signal` came to be at or below the level held
/// by the parameter `level`, or at or above it when `rising`. The component
/// finds the time itself and returns from its step there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Crossing {
    pub signal: String,
    /// Earlier descriptors called this `below`.
    #[serde(alias = "below")]
    pub level: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rising: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TimeSpec {
    pub nanos_per_tick: u64,
    /// Whether `step` may stop before the requested tick.
    #[serde(default)]
    pub early_return: bool,
}

/// An optional call. A coordinator never assumes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Capability {
    Explain,
    SaveState,
}

/// Static description of one component instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Descriptor {
    /// The instance name within a composition.
    pub id: String,
    /// The engine identifier, `owner.name@version`.
    pub kind: String,
    /// The language's durable key for the model element this component realises.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    pub time: TimeSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub variables: Vec<Variable>,
    #[serde(default)]
    pub events: Vec<EventDecl>,
}

impl Descriptor {
    pub fn variable(&self, name: &str) -> Option<&Variable> {
        self.variables.iter().find(|variable| variable.name == name)
    }

    pub fn event(&self, name: &str, direction: EventDirection) -> Option<&EventDecl> {
        self.events
            .iter()
            .find(|event| event.name == name && event.direction == direction)
    }

    pub fn supports(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// Check the parts a coordinator relies on before any call.
    pub fn validate(&self) -> Result<(), ComponentError> {
        let invalid = |message: String| Err(ComponentError::Descriptor(message));
        if self.id.is_empty() {
            return invalid("component id is empty".into());
        }
        if !intersect_run_catalog::is_versioned_id(&self.kind) {
            return Err(ComponentError::EngineId(self.kind.clone()));
        }
        if self.time.nanos_per_tick == 0 {
            return invalid("time resolution must be positive".into());
        }
        let mut names = BTreeSet::new();
        for variable in &self.variables {
            if variable.name.is_empty() || !names.insert(variable.name.as_str()) {
                return invalid(format!("duplicate or empty variable {}", variable.name));
            }
            if let ValueType::Enum(literals) = &variable.value_type {
                let unique = literals.iter().collect::<BTreeSet<_>>();
                if literals.is_empty() || unique.len() != literals.len() {
                    return invalid(format!("variable {} needs unique literals", variable.name));
                }
                if let Some(unknown) = variable
                    .value_elements
                    .keys()
                    .find(|literal| !unique.contains(literal))
                {
                    return invalid(format!(
                        "variable {} names an element for unknown value {unknown}",
                        variable.name
                    ));
                }
            } else if !variable.value_elements.is_empty() {
                return invalid(format!(
                    "variable {} is not enumerated and cannot name value elements",
                    variable.name
                ));
            }
        }
        let mut events = BTreeSet::new();
        for event in &self.events {
            if event.name.is_empty() || !events.insert((event.name.as_str(), event.direction as u8))
            {
                return invalid(format!("duplicate or empty event {}", event.name));
            }
            if let Some(crossing) = &event.crossing {
                let parameter = self
                    .variable(&crossing.level)
                    .is_some_and(|level| level.causality == Causality::Parameter);
                if event.direction != EventDirection::Out
                    || !self.time.early_return
                    || self.variable(&crossing.signal).is_none()
                    || !parameter
                {
                    return invalid(format!(
                        "event {} reports a crossing, which needs an emitted event, early return, a signal and a level parameter",
                        event.name
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentError {
    /// The identifier is not `owner.name@version`.
    EngineId(String),
    UnknownEngine(String),
    DuplicateEngine(String),
    Descriptor(String),
    /// The engine input or parameters were refused.
    Input(String),
    UnknownVariable(String),
    /// The variable exists and may not be written.
    NotWritable(String),
    /// The value does not fit the variable's declared type.
    Type(String),
    /// The call is not allowed in the component's current state.
    Lifecycle(&'static str),
    Unsupported(&'static str),
    Run(RunError),
}

impl fmt::Display for ComponentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EngineId(id) => write!(f, "{id} is not an owner.name@version engine identifier"),
            Self::UnknownEngine(id) => write!(f, "no engine is registered as {id}"),
            Self::DuplicateEngine(id) => write!(f, "an engine is already registered as {id}"),
            Self::Descriptor(message) | Self::Input(message) | Self::Type(message) => {
                f.write_str(message)
            }
            Self::UnknownVariable(name) => write!(f, "unknown variable {name}"),
            Self::NotWritable(name) => write!(f, "variable {name} is not an input"),
            Self::Lifecycle(message) | Self::Unsupported(message) => f.write_str(message),
            Self::Run(error) => error.fmt(f),
        }
    }
}

impl Error for ComponentError {}

impl From<RunError> for ComponentError {
    fn from(error: RunError) -> Self {
        Self::Run(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StepReason {
    /// The requested tick was reached.
    Reached,
    /// The component stopped at an earlier tick that needs coordination.
    EarlyReturn,
    /// Nothing further can happen without an input or event.
    Quiescent,
    Terminated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    pub reached: Time,
    /// Names of events emitted during the step, in order.
    pub events: Vec<String>,
    pub reason: StepReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    Applied,
    Rejected(String),
}

/// Why the most recent change happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cause {
    /// The model element responsible, such as a transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    /// The composition rule that fired, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// The engine's own name for the cause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// One instantiated component. Values and events are exchanged only between
/// `initialize` and `terminate`, at the tick the last `step` reached.
pub trait Component {
    fn describe(&self) -> &Descriptor;

    /// Compute initial outputs and locals at the starting tick.
    fn initialize(&mut self, start: Time) -> Result<(), ComponentError>;

    /// Write inputs at the current tick.
    fn set(&mut self, values: &Values) -> Result<(), ComponentError>;

    /// Read variables at the current tick.
    fn get(&self, names: &[&str]) -> Result<Values, ComponentError>;

    /// Offer a named event. The component reacts to completion before returning.
    fn deliver(&mut self, event: &str) -> Result<Delivery, ComponentError>;

    /// Advance to at most `until`.
    fn step(&mut self, until: Time) -> Result<StepResult, ComponentError>;

    /// Remember the component as it is now, replacing what it remembered
    /// before. For components that declare `SaveState`.
    fn save_state(&mut self) -> Result<(), ComponentError> {
        Err(ComponentError::Unsupported(
            "this component cannot save its state",
        ))
    }

    /// Return to the state last remembered, time included.
    fn restore_state(&mut self) -> Result<(), ComponentError> {
        Err(ComponentError::Unsupported(
            "this component cannot restore a state",
        ))
    }

    /// The cause of the last change, for components that declare `Explain`.
    fn explain(&self) -> Option<Cause> {
        None
    }

    fn terminate(&mut self) -> Result<(), ComponentError>;
}

type Factory = Box<dyn Fn(&Value, &Values) -> Result<Box<dyn Component>, ComponentError>>;

/// Engines installed by a host, keyed by open versioned identifiers.
#[derive(Default)]
pub struct Registry {
    engines: BTreeMap<String, Factory>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install a factory that builds one instance from an engine input and
    /// parameter values.
    pub fn register(
        &mut self,
        id: &str,
        factory: impl Fn(&Value, &Values) -> Result<Box<dyn Component>, ComponentError> + 'static,
    ) -> Result<(), ComponentError> {
        if !intersect_run_catalog::is_versioned_id(id) {
            return Err(ComponentError::EngineId(id.into()));
        }
        if self.engines.contains_key(id) {
            return Err(ComponentError::DuplicateEngine(id.into()));
        }
        self.engines.insert(id.into(), Box::new(factory));
        Ok(())
    }

    pub fn contains(&self, id: &str) -> bool {
        self.engines.contains_key(id)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.engines.keys().map(String::as_str)
    }

    /// Build one instance. Its descriptor is validated and must carry the
    /// requested engine identifier.
    pub fn instantiate(
        &self,
        id: &str,
        input: &Value,
        parameters: &Values,
    ) -> Result<Box<dyn Component>, ComponentError> {
        let factory = self
            .engines
            .get(id)
            .ok_or_else(|| ComponentError::UnknownEngine(id.into()))?;
        let component = factory(input, parameters)?;
        let descriptor = component.describe();
        descriptor.validate()?;
        if descriptor.kind != id {
            return Err(ComponentError::Descriptor(format!(
                "engine {id} produced a {} component",
                descriptor.kind
            )));
        }
        Ok(component)
    }
}
