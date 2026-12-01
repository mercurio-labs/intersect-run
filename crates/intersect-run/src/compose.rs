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
//!     when battery.charge crosses above manager.resumePercent %
//!         send resume to manager
//!     record battery.charge every 1 s
//! ```
//!
//! Parsing needs nothing but the text. A participant's kind and target are
//! opaque here: the host resolves them to components. So is the model element
//! a participant stands `for`, which the host turns into the component's key. Turning a binding into a
//! plan needs those components' descriptors and a table of units, both supplied
//! by the host. This module knows no unit of its own.

use crate::study::{Case, Comparison, Limit, Measure, MeasureKind, Requirement, Study};
use crate::{
    Time,
    component::{Causality, ComponentError, Descriptor, Unit},
    coordinator::{
        CaseValue, Connection, EmittedRule, Level, Plan, Port, Reaction, Source, StateOutput,
        ThresholdRule,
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

fn reaction(then: &Then) -> Reaction {
    match then {
        Then::Send { event, to } => Reaction::Send {
            event: event.clone(),
            to: to.clone(),
        },
        Then::Record(label) => Reaction::Record {
            label: label.clone(),
        },
    }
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
    /// Read on the clock: the signal is found below the level, or above it
    /// when `rising`.
    Threshold {
        signal: Port,
        level: Quantity,
        rising: bool,
        event: String,
        to: String,
    },
    /// React at the moment a signal comes to be at or below a level, or at
    /// or above it when `rising`.
    Crossing {
        signal: Port,
        level: Quantity,
        rising: bool,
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
    /// For each rule, the model element it comes from, as written after
    /// `for`. Opaque here, like a participant's: the host resolves it, and
    /// the plan carries it so a trace can say which element a rule answers to.
    pub rule_elements: Vec<Option<String>>,
    /// What the binding measures and requires of a run.
    pub study: Study,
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

    /// `below` or `above`: whether the level is met from above or from below.
    fn side(&mut self) -> Result<bool, BindingError> {
        if self.is_word("above") {
            self.at += 1;
            Ok(true)
        } else if self.is_word("below") {
            self.at += 1;
            Ok(false)
        } else {
            fail(self.line(), "expected `below` or `above`")
        }
    }

    /// The model element a rule or requirement comes from: `for "Name"`.
    fn tag(&mut self) -> Result<Option<String>, BindingError> {
        if !(self.is_word("for")
            && matches!(self.tokens.get(self.at + 1), Some((Token::Text(_), _))))
        {
            return Ok(None);
        }
        self.at += 1;
        let Some(Token::Text(element)) = self.peek().cloned() else {
            return fail(self.line(), "expected a quoted model element after `for`");
        };
        self.at += 1;
        Ok(Some(element))
    }

    /// Whether the next word opens a study statement and is not a participant
    /// that happens to bear that name.
    fn is_statement(&self, word: &str) -> bool {
        self.is_word(word)
            && !matches!(self.tokens.get(self.at + 1), Some((Token::Word(next), _)) if next == "is")
    }

    /// A unit, when one follows on the same line.
    fn unit(&mut self) -> Option<String> {
        let line = self.previous_line();
        match self.tokens.get(self.at) {
            Some((Token::Word(unit), at)) if *at == line && unit != "for" => {
                let unit = unit.clone();
                self.at += 1;
                Some(unit)
            }
            _ => None,
        }
    }

    /// `run until`, `measure`, `require` or `case`.
    fn statement(&mut self, study: &mut Study) -> Result<(), BindingError> {
        let line = self.line();
        if self.is_word("run") {
            self.at += 1;
            self.keyword("until")?;
            if study.until.is_some() {
                return fail(line, "a binding says once how long it runs");
            }
            study.until = Some(self.interval()?);
        } else if self.is_word("measure") {
            self.at += 1;
            let name = self.word("a name for the measure")?;
            self.keyword("is")?;
            let kind = if self.is_word("time") {
                self.at += 1;
                self.keyword("of")?;
                MeasureKind::TimeOf(self.word("a recorded moment or an event")?)
            } else if self.is_word("minimum") || self.is_word("maximum") {
                let least = self.is_word("minimum");
                self.at += 1;
                self.keyword("of")?;
                let port = self.port()?;
                if least {
                    MeasureKind::Minimum(port)
                } else {
                    MeasureKind::Maximum(port)
                }
            } else {
                let port = self.port()?;
                self.keyword("at")?;
                if self.is_word("end") {
                    self.at += 1;
                    MeasureKind::At(port, None)
                } else {
                    MeasureKind::At(port, Some(self.interval()?))
                }
            };
            let unit = if self.is_word("in") {
                self.at += 1;
                Some(self.word("a unit")?)
            } else {
                None
            };
            study.measures.push(Measure {
                name,
                kind,
                unit,
                line,
            });
        } else if self.is_word("require") {
            self.at += 1;
            let measure = self.word("a measure")?;
            self.keyword("at")?;
            let comparison = if self.is_word("least") {
                Comparison::AtLeast
            } else if self.is_word("most") {
                Comparison::AtMost
            } else {
                return fail(self.line(), "expected `at least` or `at most`");
            };
            self.at += 1;
            let limit = if let Some(Token::Number(value)) = self.peek().cloned() {
                self.at += 1;
                Limit::Number(value, self.unit())
            } else {
                let port = self.port()?;
                Limit::Parameter(Quantity {
                    port,
                    unit: self.unit(),
                })
            };
            study.requirements.push(Requirement {
                measure,
                comparison,
                limit,
                element: self.tag()?,
                line,
            });
        } else {
            self.keyword("case")?;
            let name = self.word("a name for the case")?;
            let mut overrides = Vec::new();
            if self.is_symbol('{') {
                self.at += 1;
                while !self.is_symbol('}') {
                    let port = self.port()?;
                    self.keyword("is")?;
                    let Some(Token::Number(value)) = self.peek().cloned() else {
                        return fail(self.line(), "expected a number");
                    };
                    self.at += 1;
                    overrides.push((port, value));
                }
                self.symbol('}')?;
            }
            study.cases.push(Case {
                name,
                overrides,
                line,
            });
        }
        Ok(())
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
                let rising = self.side()?;
                let level = self.quantity()?;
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
                    level,
                    rising,
                    then,
                }
            } else {
                if !sampled {
                    return fail(
                        first,
                        "`falls below` and `rises above` are read on a clock and belong inside an `every` block",
                    );
                }
                let rising = if self.is_word("rises") {
                    self.at += 1;
                    self.keyword("above")?;
                    true
                } else {
                    self.keyword("falls")?;
                    self.keyword("below")?;
                    false
                };
                let level = self.quantity()?;
                self.keyword("send")?;
                let event = self.word("an event")?;
                self.keyword("to")?;
                Rule::Threshold {
                    signal,
                    level,
                    rising,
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
        let mut rule_elements = Vec::new();
        let mut study = Study::default();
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
                    rule_elements.push(parser.tag()?);
                }
                parser.symbol('}')?;
            } else if matches!(parser.peek(), Some(Token::Word(word)) if ["when", "set", "connect", "record"].contains(&word.as_str()))
            {
                rules.push(parser.rule(false, &mut every)?);
                rule_elements.push(parser.tag()?);
            } else if ["run", "measure", "require", "case"]
                .iter()
                .any(|word| parser.is_statement(word))
            {
                parser.statement(&mut study)?;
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
            rule_elements,
            study,
        })
    }

    /// Replace every model element name, on participants, rules and
    /// requirements, by what the host resolves it to: the key its diagrams
    /// carry. A name the host cannot resolve is an error at its line.
    pub fn resolve_elements(
        &mut self,
        mut resolve: impl FnMut(&str) -> Result<String, String>,
    ) -> Result<(), BindingError> {
        let mut resolved =
            |element: &mut Option<String>, line: usize| -> Result<(), BindingError> {
                if let Some(name) = element {
                    *name = resolve(name).map_err(|message| BindingError { line, message })?;
                }
                Ok(())
            };
        for participant in &mut self.participants {
            resolved(&mut participant.element, participant.line)?;
        }
        for (element, (_, first, _)) in self.rule_elements.iter_mut().zip(&self.rules) {
            resolved(element, *first)?;
        }
        for requirement in &mut self.study.requirements {
            resolved(&mut requirement.element, requirement.line)?;
        }
        Ok(())
    }

    /// How long the binding says to run, in plan ticks, when it says.
    pub fn until(
        &self,
        units: &BTreeMap<String, Unit>,
        nanos_per_tick: u64,
    ) -> Result<Option<Time>, BindingError> {
        let Some((value, label)) = &self.study.until else {
            return Ok(None);
        };
        let unit = units.get(label).ok_or_else(|| BindingError {
            line: 1,
            message: format!("unit {label} is not in the unit table"),
        })?;
        let ticks = value * unit.factor.unwrap_or(1.0) * 1e9 / nanos_per_tick.max(1) as f64;
        if !(1.0..1e15).contains(&ticks) || ticks.fract() != 0.0 {
            return fail(1, "`run until` is not a whole number of ticks");
        }
        Ok(Some(ticks as Time))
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
            sources: self
                .participants
                .iter()
                .map(|participant| {
                    (
                        participant.alias.clone(),
                        Source {
                            kind: participant.kind.clone(),
                            target: participant.target.clone(),
                            parameters: BTreeMap::new(),
                        },
                    )
                })
                .collect(),
        };
        let mut recorded = Vec::new();
        let mut implied = Vec::new();
        // The crossing events of each component already given to a rule.
        let mut taken: Vec<(String, String)> = Vec::new();
        for (index, (rule, first, last)) in self.rules.iter().enumerate() {
            let id = format!("{}.bind:{first}-{last}", self.name);
            let element = self.rule_elements.get(index).cloned().flatten();
            match rule {
                Rule::Threshold {
                    signal,
                    level,
                    rising,
                    event,
                    to,
                } => {
                    implied.push(signal.clone());
                    plan.events.push(ThresholdRule {
                        id,
                        signal: signal.clone(),
                        level: level.port.clone(),
                        rising: *rising,
                        scale: scale(level, signal, *first)?,
                        then: Reaction::Send {
                            event: event.clone(),
                            to: to.clone(),
                        },
                        element,
                        instead_of_crossing: false,
                    });
                }
                Rule::Crossing {
                    signal,
                    level: below,
                    rising,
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
                            && crossing.rising == *rising
                            && !taken.contains(&(owner.id.clone(), event.name.clone())))
                        .then_some((event, crossing))
                    }) else {
                        // The component cannot find the moment itself, so the
                        // rule is read on the clock instead: it acts at the
                        // first communication point at which the signal is
                        // past the level. The plan says so.
                        plan.events.push(ThresholdRule {
                            id,
                            signal: signal.clone(),
                            level: below.port.clone(),
                            rising: *rising,
                            scale: scale(below, signal, *first)?,
                            then: reaction(then),
                            element,
                            instead_of_crossing: true,
                        });
                        continue;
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
                            variable: crossing.level.clone(),
                        },
                        value: level * scale(below, signal, *first)?,
                    });
                    plan.emitted.push(EmittedRule {
                        id,
                        // The rule's own element, or else the attribute that
                        // set its level.
                        element: element
                            .or_else(|| source.and_then(|variable| variable.element.clone())),
                        from: owner.id.clone(),
                        event: event.name.clone(),
                        then: reaction(then),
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
                        element,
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
                        element,
                    });
                }
                Rule::Record(ports) => recorded.extend(ports.iter().cloned()),
                Rule::RecordTransitions => {}
            }
        }
        // Without a `record` rule, record what the rules read and write. What
        // a measure reads is recorded either way.
        let chosen = if recorded.is_empty() {
            implied
        } else {
            recorded
        };
        for port in chosen.into_iter().chain(self.study.ports()) {
            unit_of(&port, 1)?;
            if !plan.record.contains(&port) {
                plan.record.push(port);
            }
        }
        Ok(plan)
    }
}

fn number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

impl fmt::Display for Quantity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.port)?;
        match &self.unit {
            Some(unit) => write!(f, " {unit}"),
            None => Ok(()),
        }
    }
}

/// A binding as `.bind` text. Reading the text back gives the same binding,
/// with its rules placed on the lines printed here. A binding built in code is
/// printed and read once so that its rules have lines to be named by.
impl fmt::Display for Binding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tag = |element: &Option<String>| match element {
            Some(element) => format!(" for \"{element}\""),
            None => String::new(),
        };
        let rules = self
            .rules
            .iter()
            .enumerate()
            .map(|(index, (rule, _, _))| {
                (rule, tag(self.rule_elements.get(index).unwrap_or(&None)))
            })
            .collect::<Vec<_>>();
        let (interval, unit) = &self.every;
        let clock = format!("every {} {unit}", number(*interval));
        writeln!(f, "binding {} {{", self.name)?;
        for participant in &self.participants {
            writeln!(
                f,
                "    {} is {} \"{}\"{}",
                participant.alias,
                participant.kind,
                participant.target,
                tag(&participant.element)
            )?;
        }
        // Rules read on the clock stand inside its block.
        let sampled = rules
            .iter()
            .filter(|(rule, _)| matches!(rule, Rule::Threshold { .. }))
            .collect::<Vec<_>>();
        let recorded = rules
            .iter()
            .any(|(rule, _)| matches!(rule, Rule::Record(_)));
        if !sampled.is_empty() || !recorded {
            writeln!(f, "\n    {clock} {{")?;
            for (rule, tag) in &sampled {
                if let Rule::Threshold {
                    signal,
                    level,
                    rising,
                    event,
                    to,
                } = rule
                {
                    let side = if *rising {
                        "rises above"
                    } else {
                        "falls below"
                    };
                    writeln!(f, "        when {signal} {side} {level}")?;
                    writeln!(f, "            send {event} to {to}{tag}")?;
                }
            }
            writeln!(f, "    }}")?;
        }
        let mut first_record = sampled.is_empty();
        let mut previous = "";
        for (rule, tag) in &rules {
            let kind = match rule {
                Rule::Threshold { .. } => continue,
                Rule::Crossing { .. } => "when",
                Rule::StateOutput { .. } | Rule::Connect { .. } => "move",
                Rule::Record(_) | Rule::RecordTransitions => "record",
            };
            if kind != previous || kind == "when" {
                writeln!(f)?;
            }
            previous = kind;
            match rule {
                Rule::Threshold { .. } => {}
                Rule::Crossing {
                    signal,
                    level,
                    rising,
                    then,
                } => {
                    let side = if *rising { "above" } else { "below" };
                    writeln!(f, "    when {signal} crosses {side} {level}")?;
                    match then {
                        Then::Send { event, to } => {
                            writeln!(f, "        send {event} to {to}{tag}")?
                        }
                        Then::Record(label) => writeln!(f, "        record {label}{tag}")?,
                    }
                }
                Rule::StateOutput {
                    target,
                    selector,
                    cases,
                } => {
                    writeln!(f, "    set {target} from {selector} {{")?;
                    for (state, value) in cases {
                        writeln!(f, "        {state} gives {value}")?;
                    }
                    writeln!(f, "    }}{tag}")?;
                }
                Rule::Connect { from, to } => writeln!(f, "    connect {from} to {to}{tag}")?,
                Rule::Record(ports) => {
                    let ports = ports
                        .iter()
                        .map(Port::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    if first_record {
                        writeln!(f, "    record {ports} {clock}{tag}")?;
                    } else {
                        writeln!(f, "    record {ports}{tag}")?;
                    }
                    first_record = false;
                }
                Rule::RecordTransitions => writeln!(f, "    record each transition{tag}")?,
            }
        }
        let study = &self.study;
        if study.until.is_some() || !study.measures.is_empty() {
            writeln!(f)?;
        }
        if let Some((value, unit)) = &study.until {
            writeln!(f, "    run until {} {unit}", number(*value))?;
        }
        for measure in &study.measures {
            write!(f, "    measure {} is ", measure.name)?;
            match &measure.kind {
                MeasureKind::TimeOf(moment) => write!(f, "time of {moment}")?,
                MeasureKind::At(port, None) => write!(f, "{port} at end")?,
                MeasureKind::At(port, Some((value, unit))) => {
                    write!(f, "{port} at {} {unit}", number(*value))?
                }
                MeasureKind::Minimum(port) => write!(f, "minimum of {port}")?,
                MeasureKind::Maximum(port) => write!(f, "maximum of {port}")?,
            }
            match &measure.unit {
                Some(unit) => writeln!(f, " in {unit}")?,
                None => writeln!(f)?,
            }
        }
        for requirement in &study.requirements {
            let comparison = match requirement.comparison {
                Comparison::AtLeast => "at least",
                Comparison::AtMost => "at most",
            };
            let limit = match &requirement.limit {
                Limit::Number(value, Some(unit)) => format!("{} {unit}", number(*value)),
                Limit::Number(value, None) => number(*value),
                Limit::Parameter(quantity) => quantity.to_string(),
            };
            writeln!(
                f,
                "    require {} {comparison} {limit}{}",
                requirement.measure,
                tag(&requirement.element)
            )?;
        }
        if !study.cases.is_empty() {
            writeln!(f)?;
        }
        for case in &study.cases {
            if case.overrides.is_empty() {
                writeln!(f, "    case {}", case.name)?;
            } else {
                let overrides = case
                    .overrides
                    .iter()
                    .map(|(port, value)| format!("{port} is {}", number(*value)))
                    .collect::<Vec<_>>()
                    .join(" ");
                writeln!(f, "    case {} {{ {overrides} }}", case.name)?;
            }
        }
        writeln!(f, "}}")
    }
}
