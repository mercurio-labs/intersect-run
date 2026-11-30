//! Handwritten binding language: who runs together, on what clock, and the
//! rules that move values and events between them.
//!
//! ```text
//! binding BatteryPower {
//!     battery is fmu "catalog:Battery"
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
//! Parsing needs nothing but the text. A participant's kind and target are
//! opaque here: the host resolves them to components. Turning a binding into a
//! plan needs those components' descriptors and a table of units, both supplied
//! by the host. This module knows no unit of its own.

use crate::{
    Time,
    component::{ComponentError, Descriptor, Unit},
    coordinator::{CaseValue, Connection, Plan, Port, StateOutput, ThresholdRule},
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct Binding {
    pub name: String,
    pub participants: Vec<Participant>,
    /// The communication interval and the unit it was written in.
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

    fn rule(&mut self) -> Result<(Rule, usize, usize), BindingError> {
        let first = self.line();
        let rule = if self.is_word("when") {
            self.at += 1;
            let signal = self.port()?;
            if self.is_word("crosses") {
                return fail(
                    self.line(),
                    "`crosses` needs early return, which the coordinator does not support yet",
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
            let mut ports = vec![self.port()?];
            while self.is_symbol(',') {
                self.at += 1;
                ports.push(self.port()?);
            }
            Rule::Record(ports)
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
        let mut rules = Vec::new();
        while !parser.is_symbol('}') {
            let line = parser.line();
            if parser.is_word("every") {
                parser.at += 1;
                if every.is_some() {
                    return fail(line, "a binding has one clock");
                }
                let Some(Token::Number(interval)) = parser.peek().cloned() else {
                    return fail(line, "expected an interval");
                };
                parser.at += 1;
                every = Some((interval, parser.word("a time unit")?));
                parser.symbol('{')?;
                while !parser.is_symbol('}') {
                    rules.push(parser.rule()?);
                }
                parser.symbol('}')?;
            } else if matches!(parser.peek(), Some(Token::Word(word)) if word == "connect" || word == "record")
            {
                rules.push(parser.rule()?);
            } else if parser.is_word("when") || parser.is_word("set") {
                return fail(line, "this rule belongs inside an `every` block");
            } else {
                let alias = parser.word("a participant or `every`")?;
                parser.keyword("is")?;
                let kind = parser.word("a participant kind")?;
                let Some(Token::Text(target)) = parser.peek().cloned() else {
                    return fail(parser.line(), "expected a quoted target");
                };
                parser.at += 1;
                if participants.iter().any(|known| known.alias == alias) {
                    return fail(line, format!("two participants are named {alias}"));
                }
                participants.push(Participant {
                    alias,
                    kind,
                    target,
                    line,
                });
            }
        }
        parser.symbol('}')?;
        if parser.peek().is_some() {
            return fail(parser.line(), "unexpected text after the binding");
        }
        let Some(every) = every else {
            return fail(1, "a binding needs an `every` clock");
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
            outputs: Vec::new(),
            record: Vec::new(),
        };
        let mut recorded = Vec::new();
        let mut implied = Vec::new();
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
