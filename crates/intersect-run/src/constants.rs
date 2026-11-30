//! Handwritten component that only holds fixed values, such as the limits a
//! requirement states. A coordinator reads them like any other parameter.

use crate::{
    Time,
    component::{
        Causality, Component, ComponentError, Delivery, Descriptor, StepReason, StepResult,
        TimeSpec, Values, Variability, Variable,
    },
    state_machine::ChartParameter,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// The engine identifier a registry installs this component under.
pub const ENGINE_ID: &str = "intersect.constants@1";

/// Engine input for one set of fixed values.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConstantsInput {
    pub id: String,
    /// The element key of whatever declares the values.
    #[serde(default)]
    pub element: Option<String>,
    #[serde(default)]
    pub digest: Option<String>,
    pub nanos_per_tick: u64,
    pub parameters: Vec<ChartParameter>,
}

pub struct ConstantsComponent {
    descriptor: Descriptor,
    values: Values,
    now: Option<Time>,
}

impl ConstantsComponent {
    pub fn new(input: ConstantsInput) -> Result<Self, ComponentError> {
        let mut values = Values::new();
        let mut variables = Vec::new();
        for parameter in input.parameters {
            if !parameter.value_type.admits(&parameter.value) {
                return Err(ComponentError::Type(format!(
                    "parameter {} does not fit its declared type",
                    parameter.name
                )));
            }
            values.insert(parameter.name.clone(), parameter.value.clone());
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
        let descriptor = Descriptor {
            id: input.id,
            kind: ENGINE_ID.into(),
            element: input.element,
            digest: input.digest,
            time: TimeSpec {
                nanos_per_tick: input.nanos_per_tick,
                early_return: false,
            },
            capabilities: Vec::new(),
            variables,
            events: Vec::new(),
        };
        descriptor.validate()?;
        Ok(Self {
            descriptor,
            values,
            now: None,
        })
    }
}

/// Build an instance from engine input, as a registry factory does.
pub fn instantiate(
    input: &Value,
    parameters: &Values,
) -> Result<Box<dyn Component>, ComponentError> {
    let digest = crate::component::digest(input);
    let mut input: ConstantsInput = serde_json::from_value(input.clone())
        .map_err(|error| ComponentError::Input(error.to_string()))?;
    input.digest.get_or_insert(digest);
    // A value given for this instance replaces the declared one.
    for (name, value) in parameters {
        let parameter = input
            .parameters
            .iter_mut()
            .find(|parameter| parameter.name == *name)
            .ok_or_else(|| ComponentError::UnknownVariable(name.clone()))?;
        parameter.value = value.clone();
    }
    Ok(Box::new(ConstantsComponent::new(input)?))
}

impl Component for ConstantsComponent {
    fn describe(&self) -> &Descriptor {
        &self.descriptor
    }

    fn initialize(&mut self, start: Time) -> Result<(), ComponentError> {
        self.now = Some(start);
        Ok(())
    }

    fn set(&mut self, values: &Values) -> Result<(), ComponentError> {
        match values.keys().next() {
            Some(name) if self.values.contains_key(name) => {
                Err(ComponentError::NotWritable(name.clone()))
            }
            Some(name) => Err(ComponentError::UnknownVariable(name.clone())),
            None => Ok(()),
        }
    }

    fn get(&self, names: &[&str]) -> Result<Values, ComponentError> {
        names
            .iter()
            .map(|name| {
                self.values
                    .get(*name)
                    .map(|value| ((*name).to_owned(), value.clone()))
                    .ok_or_else(|| ComponentError::UnknownVariable((*name).into()))
            })
            .collect()
    }

    fn deliver(&mut self, _: &str) -> Result<Delivery, ComponentError> {
        Ok(Delivery::Rejected("fixed values accept no events".into()))
    }

    fn step(&mut self, until: Time) -> Result<StepResult, ComponentError> {
        match self.now {
            Some(now) if until >= now => {
                self.now = Some(until);
                Ok(StepResult {
                    reached: until,
                    events: Vec::new(),
                    reason: StepReason::Reached,
                })
            }
            Some(_) => Err(ComponentError::Lifecycle("cannot step backwards")),
            None => Err(ComponentError::Lifecycle("not initialized")),
        }
    }

    fn terminate(&mut self) -> Result<(), ComponentError> {
        self.now = None;
        Ok(())
    }
}
