//! Handwritten binding language: who runs together, on what clock, and the
//! rules that move values and events between them.
//!
//! ```text
//! binding BatteryPower {
//!     battery is fmu "catalog:Battery" for "BatteryDemo::station::battery"
//!     manager is sysml "BatteryDemo::PowerManager"
//!
//!     every 1 s {
//!         when battery.charge falls below manager.thresholdPercent %
//!             send BatteryLow to manager
//!
//!         set battery.loadPower from manager.state {
//!             Normal gives manager.normalWatts W
//!             LowPower gives manager.lowPowerWatts W
//!         }
//!     }
//! }
//! ```
//!
//! Rules inside `every` are read at each communication point. A rule that acts
//! at a crossing stands outside it: the component that owns the signal finds
//! the moment and the coordinator reacts there.
//!
//! ```text
//!     when battery.charge crosses below manager.thresholdPercent %
//!         send BatteryLow to manager
//!     when battery.charge crosses below criterion.reservePercent %
//!         record ReserveReached
//!     record battery.charge every 1 s
//! ```
//!
//! Parsing needs nothing but the text. A participant's kind and target are
//! opaque here: the host resolves them to components. So is the model element
//! a participant stands `for`, which the host turns into the component's key. Turning a binding into a
//! plan needs those components' descriptors and a table of units, both supplied
//! by the host. This module knows no unit of its own.

use crate::{
    Time,
    component::{Causality, ComponentError, Descriptor, Unit},
    coordinator::{
        CaseValue, Connection, EmittedRule, Level, Plan, Port, Reaction, StateOutput, ThresholdRule,
    },
};
use std::{collections::BTreeMap, fmt};

/// A problem in binding source, at a one-based line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for BindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for BindingError {}

impl From<BindingError> for ComponentError {
    fn from(error: BindingError) -> Self {
        Self::Input(error.to_string())
    }
}

fn fail<T>(line: usize, message: impl Into<String>) -> Result<T, BindingError> {
    Err(BindingError {
        line,
        message: message.into(),
    })
}

/// One model taking part, named by an alias the rules use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Participant {
    pub alias: String,
    /// What kind of thing the target is, such as `fmu` or `sysml`.
    pub kind: String,
    pub target: String,
    /// The model element the participant stands for, as written after `for`.
    /// It is opaque here: the host resolves it and gives the component its
    /// key, so the participant's values can be shown on that element.
    pub element: Option<String>,
    pub line: usize,
}

/// A port as written, with the unit its value is to be read in, if stated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quantity {
    pub port: Port,
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    Threshold {
        signal: Port,
        below: Quantity,
        event: String,
        to: String,
    },
    /// React at the moment a signal comes to be at or below a level.
    Crossing {
        signal: Port,
        below: Quantity,
        then: Then,
    },
    StateOutput {
        target: Port,
        selector: Port,
        cases: Vec<(String, Quantity)>,
    },
    Connect {
        from: Port,
        to: Port,
    },
    Record(Vec<Port>),
    /// `record each transition`. Transitions are always in the trace.
    RecordTransitions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Then {
    Send { event: String, to: String },
    Record(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Binding {
    pub name: String,
    pub participants: Vec<Participant>,
    /// The communication interval and the unit it was written in, from the
    /// `every` block or from `record … every`.
    pub every: (f64, String),
    /// Each rule with the first and last source line it occupies.
    pub rules: Vec<(Rule, usize, usize)>,
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Number(f64),
    Text(String),
    Symbol(char),
}

fn tokens(source: &str) -> Result<Vec<(Token, usize)>, BindingError> {
    let mut result = Vec::new();
    for (index, text) in source.lines().enumerate() {
        let line = index + 1;
        let text = text.split("//").next().unwrap_or("");
        let mut characters = text.char_indices().peekable();
        while let Some(&(start, character)) = characters.peek() {
            if character.is_whitespace() {
                characters.next();
            } else if character == '"' {
                characters.next();
                let rest = &text[start + 1..];
                let Some(end) = rest.find('"') else {
                    return fail(line, "unterminated text");
                };
                result.push((Token::Text(rest[..end].into()), line));
                while characters
                    .next_if(|(at, _)| *at <= start + 1 + end)
                    .is_some()
                {}
            } else {
                let stop = |c: char| c.is_whitespace() || "{},.\"".contains(c);
                let mut end = start;
                while let Some((at, c)) = characters.next_if(|(_, c)| !stop(*c)) {
                    end = at + c.len_utf8();
                }
                if end == start {
                    characters.next();
                    result.push((Token::Symbol(character), line));
                    continue;
                }
                let word = &text[start..end];
                // A number may hold one decimal point, which the scan stopped at.
                let mut number = word.to_owned();
                if word.chars().all(|c| c.is_ascii_digit())
                    && characters.next_if(|(_, c)| *c == '.').is_some()
                {
                    number.push('.');
                    while let Some((_, c)) = characters.next_if(|(_, c)| c.is_ascii_digit()) {
                        number.push(c);
                    }
                }
                result.push(match number.parse::<f64>() {
                    Ok(value) if number.starts_with(|c: char| c.is_ascii_digit()) => {
                        (Token::Number(value), line)
                    }
                    _ => (Token::Word(word.into()), line),
                });
            }
        }
    }
    Ok(result)
}

struct Parser {
    tokens: Vec<(Token, usize)>,
    at: usize,
}

impl Parser {
    fn line(&self) -> usize {
        self.tokens
            .get(self.at)
            .or(self.tokens.last())
            .map_or(1, |(_, line)| *line)
    }

    fn previous_line(&self) -> usize {
        self.at
            .checked_sub(1)
            .and_then(|at| self.tokens.get(at))
            .map_or(1, |(_, line)| *line)
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at).map(|(token, _)| token)
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Token::Word(found)) if found == word)
    }

    fn is_symbol(&self, symbol: char) -> bool {
        self.peek() == Some(&Token::Symbol(symbol))
    }

    fn word(&mut self, what: &str) -> Result<String, BindingError> {
        match self.peek() {
            Some(Token::Word(word)) => {
                let word = word.clone();
                self.at += 1;
                Ok(word)
            }
            _ => fail(self.line(), format!("expected {what}")),
        }
    }

    fn keyword(&mut self, word: &str) -> Result<(), BindingError> {
        if self.is_word(word) {
            self.at += 1;
            Ok(())
        } else {
            fail(self.line(), format!("expected `{word}`"))
        }
    }

    fn symbol(&mut self, symbol: char) -> Result<(), BindingError> {
        if self.is_symbol(symbol) {
            self.at += 1;
            Ok(())
        } else {
            fail(self.line(), format!("expected `{symbol}`"))
        }
    }

    fn port(&mut self) -> Result<Port, BindingError> {
        let component = self.word("a participant")?;
        self.symbol('.')?;
        let mut variable = self.word("a variable")?;
        while self.is_symbol('.') {
            self.at += 1;
            variable = format!("{variable}.{}", self.word("a variable")?);
        }
        Ok(Port {
            component,
            variable,
        })
    }

    /// A port and, when one follows on the same line, its unit.
    fn quantity(&mut self) -> Result<Quantity, BindingError> {
        let port = self.port()?;
        let line = self.previous_line();
        let unit = match self.tokens.get(self.at) {
            Some((Token::Word(unit), at)) if *at == line => Some(unit.clone()),
            _ => None,
        };
        if unit.is_some() {
            self.at += 1;
        }
        Ok(Quantity { port, unit })
    }

    fn interval(&mut self) -> Result<(f64, String), BindingError> {
        let Some(Token::Number(interval)) = self.peek().cloned() else {
            return fail(self.line(), "expected an interval");
        };
        self.at += 1;
        Ok((interval, self.word("a time unit")?))
    }

    /// One rule. `sampled` says whether it stands inside an `every` block.
    fn rule(
        &mut self,
        sampled: bool,
        clock: &mut Option<(f64, String)>,
    ) -> Result<(Rule, usize, usize), BindingError> {
        let first = self.line();
        let rule = if self.is_word("when") {
            self.at += 1;
            let signal = self.port()?;
            if self.is_word("crosses") {
                if sampled {
                    return fail(
                        self.line(),
                        "a crossing is not sampled; write it outside the `every` block",
                    );
                }
                self.at += 1;
                self.keyword("below")?;
                let below = self.quantity()?;
                let then = if self.is_word("record") {
                    self.at += 1;
                    Then::Record(self.word("a name for the moment")?)
                } else {
                    self.keyword("send")?;
                    let event = self.word("an event")?;
                    self.keyword("to")?;
                    Then::Send {
                        event,
                        to: self.word("a participant")?,
                    }
                };
                Rule::Crossing {
                    signal,
                    below,
                    then,
                }
            } else {
                if !sampled {
                    return fail(
                        first,
                        "`falls below` is read on a clock and belongs inside an `every` block",
                    );
                }
                self.keyword("falls")?;
                self.keyword("below")?;
                let below = self.quantity()?;
                self.keyword("send")?;
                let event = self.word("an event")?;
                self.keyword("to")?;
                Rule::Threshold {
                    signal,
                    below,
                    event,
                    to: self.word("a participant")?,
                }
            }
        } else if self.is_word("set") {
            self.at += 1;
            let target = self.port()?;
            self.keyword("from")?;
            let selector = self.port()?;
            self.symbol('{')?;
            let mut cases = Vec::new();
            while !self.is_symbol('}') {
                let state = self.word("a state")?;
                self.keyword("gives")?;
                cases.push((state, self.quantity()?));
            }
            self.symbol('}')?;
            Rule::StateOutput {
                target,
                selector,
                cases,
            }
        } else if self.is_word("connect") {
            self.at += 1;
            let from = self.port()?;
            self.keyword("to")?;
            Rule::Connect {
                from,
                to: self.port()?,
            }
        } else if self.is_word("record") {
            self.at += 1;
            if self.is_word("each") {
                self.at += 1;
                self.keyword("transition")?;
                Rule::RecordTransitions
            } else {
                let mut ports = vec![self.port()?];
                while self.is_symbol(',') {
                    self.at += 1;
                    ports.push(self.port()?);
                }
                // An interval belongs to this rule only on the same line;
                // on the next it opens an `every` block.
                if self.is_word("every") && self.line() == self.previous_line() {
                    let line = self.line();
                    self.at += 1;
                    let interval = self.interval()?;
                    if clock.as_ref().is_some_and(|known| *known != interval) {
                        return fail(line, "a binding has one clock");
                    }
                    *clock = Some(interval);
                }
                Rule::Record(ports)
            }
        } else {
            return fail(first, "expected `when`, `set`, `connect` or `record`");
        };
        Ok((rule, first, self.previous_line()))
    }
}

impl Binding {
    pub fn parse(source: &str) -> Result<Self, BindingError> {
        let mut parser = Parser {
            tokens: tokens(source)?,
            at: 0,
        };
        parser.keyword("binding")?;
        let name = parser.word("a binding name")?;
        parser.symbol('{')?;
        let mut participants: Vec<Participant> = Vec::new();
        let mut every = None;
        let mut block = false;
        let mut rules = Vec::new();
        while !parser.is_symbol('}') {
            let line = parser.line();
            if parser.is_word("every") {
                parser.at += 1;
                let interval = parser.interval()?;
                if block || every.as_ref().is_some_and(|known| *known != interval) {
                    return fail(line, "a binding has one clock");
                }
                block = true;
                every = Some(interval);
                parser.symbol('{')?;
                while !parser.is_symbol('}') {
                    rules.push(parser.rule(true, &mut every)?);
                }
                parser.symbol('}')?;
            } else if matches!(parser.peek(), Some(Token::Word(word)) if ["when", "set", "connect", "record"].contains(&word.as_str()))
            {
                rules.push(parser.rule(false, &mut every)?);
            } else {
                let alias = parser.word("a participant or `every`")?;
                parser.keyword("is")?;
                let kind = parser.word("a participant kind")?;
                let Some(Token::Text(target)) = parser.peek().cloned() else {
                    return fail(parser.line(), "expected a quoted target");
                };
                parser.at += 1;
                // `for` belongs to this participant only on the same line.
                let element = if parser.is_word("for") && parser.line() == parser.previous_line() {
                    parser.at += 1;
                    let Some(Token::Text(element)) = parser.peek().cloned() else {
                        return fail(parser.line(), "expected a quoted model element after `for`");
                    };
                    parser.at += 1;
                    Some(element)
                } else {
                    None
                };
                if participants.iter().any(|known| known.alias == alias) {
                    return fail(line, format!("two participants are named {alias}"));
                }
                participants.push(Participant {
                    alias,
                    kind,
                    target,
                    element,
                    line,
                });
            }
        }
        parser.symbol('}')?;
        if parser.peek().is_some() {
            return fail(parser.line(), "unexpected text after the binding");
        }
        let Some(every) = every else {
            return fail(
                1,
                "a binding needs a clock: an `every` block or `record … every`",
            );
        };
        Ok(Self {
            name,
            participants,
            every,
            rules,
        })
    }

    /// Resolve the binding against its components into a plan that ends at
    /// `end` plan ticks. `units` gives every unit label the binding or a
    /// descriptor uses as data; a time unit is one whose only base is `s`.
    pub fn plan(
        &self,
        descriptors: &[&Descriptor],
        units: &BTreeMap<String, Unit>,
        nanos_per_tick: u64,
        end: Time,
    ) -> Result<Plan, BindingError> {
        let known = |label: &str, line: usize| {
            units.get(label).ok_or_else(|| BindingError {
                line,
                message: format!("unit {label} is not in the unit table"),
            })
        };
        let unit_of = |port: &Port, line: usize| -> Result<Option<Unit>, BindingError> {
            let descriptor = descriptors
                .iter()
                .find(|descriptor| descriptor.id == port.component)
                .ok_or_else(|| BindingError {
                    line,
                    message: format!("{} is not a participant", port.component),
                })?;
            let variable = descriptor
                .variable(&port.variable)
                .ok_or_else(|| BindingError {
                    line,
                    message: format!("{port} is not a variable of {}", port.component),
                })?;
            Ok(match &variable.unit {
                // A descriptor may give a label alone; the table completes it.
                Some(unit) if unit.base.is_empty() && unit.factor.is_none() => Some(
                    units
                        .get(&unit.label)
                        .cloned()
                        .unwrap_or_else(|| unit.clone()),
                ),
                other => other.clone(),
            })
        };
        // How to turn a value read in `stated` into the unit `port` uses.
        let scale = |stated: &Quantity, port: &Port, line: usize| -> Result<f64, BindingError> {
            let target = unit_of(port, line)?;
            let source = match &stated.unit {
                Some(label) => Some(known(label, line)?.clone()),
                None => unit_of(&stated.port, line)?,
            };
            match (source, target) {
                (Some(source), Some(target)) => {
                    if !source.same_dimension(&target) {
                        return fail(
                            line,
                            format!("{} and {port} have different dimensions", stated.port),
                        );
                    }
                    if source.offset.is_some() || target.offset.is_some() {
                        return fail(line, "units with an offset cannot be converted by a scale");
                    }
                    Ok(source.factor.unwrap_or(1.0) / target.factor.unwrap_or(1.0))
                }
                // A stated unit against a unit-less variable reads it as a pure number.
                (Some(source), None) if source.base.values().all(|power| *power == 0) => {
                    Ok(source.factor.unwrap_or(1.0))
                }
                (Some(_), None) => fail(line, format!("{port} declares no unit")),
                (None, _) => Ok(1.0),
            }
        };

        let (interval, label) = &self.every;
        let clock = known(label, 1)?;
        if clock
            .base
            .iter()
            .filter(|(_, power)| **power != 0)
            .collect::<Vec<_>>()
            != [(&"s".to_owned(), &1)]
        {
            return fail(1, format!("{label} is not a time unit"));
        }
        let ticks = interval * clock.factor.unwrap_or(1.0) * 1e9 / nanos_per_tick as f64;
        if nanos_per_tick == 0 || ticks < 1.0 || ticks.fract() != 0.0 || ticks > 1e15 {
            return fail(1, "the clock interval is not a whole number of ticks");
        }
        let step = ticks as Time;
        if end == 0 || !end.is_multiple_of(step) {
            return fail(1, "the run must end on a communication point");
        }

        let mut plan = Plan {
            name: self.name.clone(),
            digest: None,
            nanos_per_tick,
            step,
            end,
            connections: Vec::new(),
            events: Vec::new(),
            emitted: Vec::new(),
            levels: Vec::new(),
            outputs: Vec::new(),
            record: Vec::new(),
            components: BTreeMap::new(),
        };
        let mut recorded = Vec::new();
        let mut implied = Vec::new();
        // The crossing events of each component already given to a rule.
        let mut taken: Vec<(String, String)> = Vec::new();
        for (rule, first, last) in &self.rules {
            let id = format!("{}.bind:{first}-{last}", self.name);
            match rule {
                Rule::Threshold {
                    signal,
                    below,
                    event,
                    to,
                } => {
                    implied.push(signal.clone());
                    plan.events.push(ThresholdRule {
                        id,
                        signal: signal.clone(),
                        below: below.port.clone(),
                        scale: scale(below, signal, *first)?,
                        event: event.clone(),
                        to: to.clone(),
                    });
                }
                Rule::Crossing {
                    signal,
                    below,
                    then,
                } => {
                    implied.push(signal.clone());
                    let owner = descriptors
                        .iter()
                        .find(|descriptor| descriptor.id == signal.component)
                        .ok_or_else(|| BindingError {
                            line: *first,
                            message: format!("{} is not a participant", signal.component),
                        })?;
                    // Each of a signal's detectors has its own level, so rules
                    // take them in the order the component declares them.
                    let Some((event, crossing)) = owner.events.iter().find_map(|event| {
                        let crossing = event.crossing.as_ref()?;
                        (crossing.signal == signal.variable
                            && !taken.contains(&(owner.id.clone(), event.name.clone())))
                        .then_some((event, crossing))
                    }) else {
                        return fail(
                            *first,
                            format!(
                                "{} reports no{} crossing of {signal}; it must find the moment itself",
                                signal.component,
                                if taken.iter().any(|(id, _)| *id == owner.id) {
                                    " further"
                                } else {
                                    ""
                                }
                            ),
                        );
                    };
                    taken.push((owner.id.clone(), event.name.clone()));
                    let source = descriptors
                        .iter()
                        .find(|descriptor| descriptor.id == below.port.component)
                        .and_then(|descriptor| descriptor.variable(&below.port.variable));
                    let Some(level) = source
                        .filter(|variable| variable.causality == Causality::Parameter)
                        .and_then(|variable| variable.start.as_ref())
                        .and_then(serde_json::Value::as_f64)
                    else {
                        return fail(
                            *first,
                            format!(
                                "{} must be a parameter with a number: a crossing level is fixed before the run",
                                below.port
                            ),
                        );
                    };
                    plan.levels.push(Level {
                        parameter: Port {
                            component: owner.id.clone(),
                            variable: crossing.below.clone(),
                        },
                        value: level * scale(below, signal, *first)?,
                    });
                    plan.emitted.push(EmittedRule {
                        id,
                        element: source.and_then(|variable| variable.element.clone()),
                        from: owner.id.clone(),
                        event: event.name.clone(),
                        then: match then {
                            Then::Send { event, to } => Reaction::Send {
                                event: event.clone(),
                                to: to.clone(),
                            },
                            Then::Record(label) => Reaction::Record {
                                label: label.clone(),
                            },
                        },
                    });
                }
                Rule::StateOutput {
                    target,
                    selector,
                    cases,
                } => {
                    implied.extend([target.clone(), selector.clone()]);
                    let mut lowered = BTreeMap::new();
                    for (state, value) in cases {
                        let case = CaseValue {
                            from: value.port.clone(),
                            scale: scale(value, target, *first)?,
                        };
                        if lowered.insert(state.clone(), case).is_some() {
                            return fail(*first, format!("state {state} has two cases"));
                        }
                    }
                    plan.outputs.push(StateOutput {
                        id,
                        target: target.clone(),
                        selector: selector.clone(),
                        cases: lowered,
                    });
                }
                Rule::Connect { from, to } => {
                    unit_of(from, *first)?;
                    plan.connections.push(Connection {
                        from: from.clone(),
                        to: to.clone(),
                    });
                }
                Rule::Record(ports) => recorded.extend(ports.iter().cloned()),
                Rule::RecordTransitions => {}
            }
        }
        // Without a `record` rule, record what the rules read and write.
        for port in if recorded.is_empty() {
            implied
        } else {
            recorded
        } {
            if !plan.record.contains(&port) {
                plan.record.push(port);
            }
        }
        Ok(plan)
    }
}
