//! Handwritten bridge: a component that lives outside this process.
//!
//! The bridge forwards each contract call as one JSON request and reads one
//! JSON reply. The far side may be an FMU runner, another simulator, or
//! anything else that answers the same requests. A reply with an `error`
//! member fails the call.
//!
//! Requests carry an `op`: `describe`, `parameters`, `initialize`, `set`,
//! `get`, `deliver`, `step`, `saveState`, `restoreState`, `explain` and
//! `terminate`.

use crate::{
    Time,
    component::{
        Capability, Cause, Component, ComponentError, Delivery, Descriptor, StepReason, StepResult,
        Values,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::cell::RefCell;

/// One request, one reply. Implementations own the connection.
pub trait Transport {
    fn call(&mut self, request: &Value) -> Result<Value, String>;
}

pub struct BridgeComponent<T: Transport> {
    // Reading a value is a request too, so calls through `&self` need the
    // connection. A component is driven by one coordinator at a time.
    transport: RefCell<T>,
    descriptor: Descriptor,
}

fn remote(message: impl Into<String>) -> ComponentError {
    ComponentError::Input(format!("bridge: {}", message.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StepReply {
    reached: Time,
    #[serde(default)]
    events: Vec<String>,
    reason: StepReason,
}

impl<T: Transport> BridgeComponent<T> {
    /// Ask the far side to describe itself, then give it parameter values.
    pub fn connect(mut transport: T, parameters: &Values) -> Result<Self, ComponentError> {
        let reply = Self::exchange(&mut transport, &json!({"op": "describe"}))?;
        let descriptor: Descriptor = serde_json::from_value(reply["descriptor"].clone())
            .map_err(|error| remote(format!("descriptor: {error}")))?;
        descriptor.validate()?;
        if !parameters.is_empty() {
            Self::exchange(
                &mut transport,
                &json!({"op": "parameters", "values": parameters}),
            )?;
        }
        Ok(Self {
            transport: RefCell::new(transport),
            descriptor,
        })
    }

    /// Give the far side parameter values learned after it described itself,
    /// such as the level of a crossing. It accepts them until it is initialized.
    pub fn parameters(&mut self, values: &Values) -> Result<(), ComponentError> {
        self.request(json!({"op": "parameters", "values": values}))
            .map(drop)
    }

    /// Say which model elements the component and its variables realise. The
    /// far side may not know the model it stands for, as an FMU does not; the
    /// host that placed it in a composition does. A key already declared by
    /// the far side is kept.
    pub fn set_elements(
        &mut self,
        component: Option<String>,
        variables: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), ComponentError> {
        for (name, element) in variables {
            let variable = self
                .descriptor
                .variables
                .iter_mut()
                .find(|variable| variable.name == *name)
                .ok_or_else(|| ComponentError::UnknownVariable(name.clone()))?;
            variable.element.get_or_insert_with(|| element.clone());
        }
        if self.descriptor.element.is_none() {
            self.descriptor.element = component;
        }
        Ok(())
    }

    fn exchange(transport: &mut T, request: &Value) -> Result<Value, ComponentError> {
        let reply = transport.call(request).map_err(remote)?;
        match reply.get("error").and_then(Value::as_str) {
            Some(error) => Err(remote(error)),
            None => Ok(reply),
        }
    }

    fn request(&self, request: Value) -> Result<Value, ComponentError> {
        let mut transport = self
            .transport
            .try_borrow_mut()
            .map_err(|_| remote("the connection is already in use"))?;
        Self::exchange(&mut transport, &request)
    }
}

impl<T: Transport> Component for BridgeComponent<T> {
    fn describe(&self) -> &Descriptor {
        &self.descriptor
    }

    fn initialize(&mut self, start: Time) -> Result<(), ComponentError> {
        self.request(json!({"op": "initialize", "start": start}))
            .map(drop)
    }

    fn set(&mut self, values: &Values) -> Result<(), ComponentError> {
        self.request(json!({"op": "set", "values": values}))
            .map(drop)
    }

    fn get(&self, names: &[&str]) -> Result<Values, ComponentError> {
        let reply = self.request(json!({"op": "get", "names": names}))?;
        serde_json::from_value(reply["values"].clone())
            .map_err(|error| remote(format!("values: {error}")))
    }

    fn deliver(&mut self, event: &str) -> Result<Delivery, ComponentError> {
        let reply = self.request(json!({"op": "deliver", "event": event}))?;
        Ok(match reply["applied"].as_bool() {
            Some(true) => Delivery::Applied,
            _ => Delivery::Rejected(
                reply["reason"]
                    .as_str()
                    .unwrap_or("rejected by the bridged component")
                    .into(),
            ),
        })
    }

    fn step(&mut self, until: Time) -> Result<StepResult, ComponentError> {
        let reply = self.request(json!({"op": "step", "until": until}))?;
        let reply: StepReply =
            serde_json::from_value(reply).map_err(|error| remote(format!("step: {error}")))?;
        Ok(StepResult {
            reached: reply.reached,
            events: reply.events,
            reason: reply.reason,
        })
    }

    fn save_state(&mut self) -> Result<(), ComponentError> {
        if !self.descriptor.supports(Capability::SaveState) {
            return Err(ComponentError::Unsupported(
                "the bridged component cannot save its state",
            ));
        }
        self.request(json!({"op": "saveState"})).map(drop)
    }

    fn restore_state(&mut self) -> Result<(), ComponentError> {
        if !self.descriptor.supports(Capability::SaveState) {
            return Err(ComponentError::Unsupported(
                "the bridged component cannot restore a state",
            ));
        }
        self.request(json!({"op": "restoreState"})).map(drop)
    }

    fn explain(&self) -> Option<Cause> {
        if !self.descriptor.supports(Capability::Explain) {
            return None;
        }
        let reply = self.request(json!({"op": "explain"})).ok()?;
        serde_json::from_value(reply["cause"].clone()).ok()
    }

    fn terminate(&mut self) -> Result<(), ComponentError> {
        self.request(json!({"op": "terminate"})).map(drop)
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod process {
    use super::Transport;
    use serde_json::Value;
    use std::{
        io::{BufRead, BufReader, Write},
        path::Path,
        process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    };

    /// A child process that reads one JSON request per line on standard input
    /// and writes one JSON reply per line on standard output.
    pub struct ProcessTransport {
        child: Child,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
    }

    impl ProcessTransport {
        pub fn spawn(mut command: Command) -> Result<Self, String> {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .map_err(|error| format!("could not start the bridged process: {error}"))?;
            let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
                return Err("the bridged process has no standard streams".into());
            };
            Ok(Self {
                child,
                input,
                output: BufReader::new(output),
            })
        }
    }

    impl Transport for ProcessTransport {
        fn call(&mut self, request: &Value) -> Result<Value, String> {
            writeln!(self.input, "{request}")
                .and_then(|()| self.input.flush())
                .map_err(|error| format!("could not write a request: {error}"))?;
            let mut line = String::new();
            let read = self
                .output
                .read_line(&mut line)
                .map_err(|error| format!("could not read a reply: {error}"))?;
            if read == 0 {
                return Err("the bridged process closed its output".into());
            }
            serde_json::from_str(&line).map_err(|error| format!("reply is not JSON: {error}"))
        }
    }

    /// The FMPy runner, so a host can start it without a checkout of this crate.
    pub const FMPY_BRIDGE: &str = include_str!("../bridges/fmpy_bridge.py");

    /// The command that runs one FMI 2.0 or 3.0 Co-Simulation FMU as a bridged
    /// component. `python` must have FMPy installed. Add
    /// `--crossing signal:parameter:indicator[:rising]` for each crossing the FMU is to
    /// report.
    pub fn fmpy_command(python: &Path, fmu: &Path, instance: &str, nanos_per_tick: u64) -> Command {
        let mut command = Command::new(python);
        command
            .args(["-B", "-c", FMPY_BRIDGE])
            .arg(fmu)
            .args(["--id", instance, "--nanos-per-tick"])
            .arg(nanos_per_tick.to_string());
        command
    }

    impl Drop for ProcessTransport {
        fn drop(&mut self) {
            // The process may already have exited after `terminate`.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use process::{FMPY_BRIDGE, ProcessTransport, fmpy_command};
