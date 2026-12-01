# Architecture

Intersect Run executes models. It knows no modelling language and no unit:
languages lower their models to engine inputs, hosts decide what takes part,
and everything a diagram needs comes back in a trace keyed by model element.

The dependency direction is host or application, then language package, then
Run. Run depends on no language package and on no other Intersect crate. Its
libraries stay compatible with `wasm32-unknown-unknown`; starting a process is
the one thing kept out of that build.

`intersect-run` is the deterministic execution kernel. Execution hosts use
`intersect-run-catalog` for versioned engine identifiers and behaviour
capabilities. Each host registers the engines and request inputs it accepts.

`intersect_run::component` is the language-neutral execution contract. A
component declares its variables and events in a descriptor and is advanced by
an external coordinator through `initialize`, `set`, `get`, `deliver`, `step`
and `terminate`. Variables may carry a unit as data and the language's key for
the model element they realise; Run interprets neither. A host installs engines
in an open `Registry` keyed by `owner.name@version` identifiers. The state-machine
engine is the first one available this way, as `intersect.state-machine@1`.
`intersect_run::signal_trace` is the version 2 trace: a declared signal table and
entries that carry only the values that changed. It reads a version 1 trace when
the language supplies a signal table for its observations.

`intersect_run::coordinator` is the one master. It takes a plan (a clock,
connections, threshold rules that send events, and outputs selected by a state)
and a set of components. At each communication point it reads, decides, delivers,
propagates, records and advances, and it returns a version 2 trace. A plan is
checked against the components' descriptors before anything runs.

A component may declare that an event it emits reports a crossing: a signal
coming to be at or below the level held by one of its parameters, or at or
above it when the crossing is `rising`. Such a
component finds the moment itself and returns from its step there. The
coordinator steps it before the others, advances them to the same tick, reacts
to the event (by delivering an event to another component or by noting the
moment in the trace) and resumes toward the same communication point. Sampled
rules are still read only at communication points. When two components stop
short at different ticks, the ones that went past the earlier stop are returned
to where they were and stepped to it instead. For that each must declare
`SaveState`: `save_state` remembers a component as it is and `restore_state`
returns it there, time included. A state machine does, and so does an FMU that
can hand over its state. One that cannot is refused when it would be needed. A
plan lists the level each such parameter must hold; the host supplies it when
it builds the component and the coordinator checks it after initialization.

A trace carries its plan as it ran: the clock, every rule and level, and the
digest of each component. A state machine and a set of constants are named by
the content of their engine input, an FMU by its file. `Coordinator::new`
accepts that plan again and refuses a component whose digest differs, so a run
can be repeated from its trace and the components it names. A plan that came
from a binding also records each component's `sources` entry: the kind and
target the binding named and the values that one instance was given. Both are
opaque here; a host that knows the kind builds the component again from them.
`binding_host::locked_plan` reads the plan back, `run_plan` runs it, and
`SignalTrace::difference` says where two traces first part, exactly or within
a tolerance.

`intersect_run::bridge` is a component that lives outside the process. It forwards
each contract call as one JSON request over a `Transport`. `ProcessTransport`
talks to a child process over its standard streams, one JSON line each way, and
is not built for WebAssembly. `crates/intersect-run/bridges/fmpy_bridge.py` is
such a process: it runs one FMI 2.0 or 3.0 Co-Simulation FMU through FMPy. Given
the signal, level parameter and Boolean output of a crossing, and `:rising` for
one met from below, it runs an FMI 3.0
FMU with event mode and early return and reports the output as an emitted event.

A state machine may hold states inside a state. A transition is looked for
from the innermost active state outward, and its `state` variable takes the
names of the innermost states only.

`intersect_run::constants` is a component that only holds fixed values, such as
the limits a requirement states, as `intersect.constants@1`.

`intersect_run::compose` is the binding language. A binding names participants by
an opaque kind and target, optionally with the model element each stands for, sets one clock, and states threshold rules, outputs
selected by a state, connections and what to record. Parsing needs only the
text. `Binding::plan` resolves it against the participants' descriptors and a
table of units into a coordinator plan; each rule's identifier is its source
lines. The module knows no unit of its own. The host resolves participants to
components. A rule that acts at a crossing stands outside the clock block and
is matched to a crossing of the same direction that the signal's component
declares (`crosses below` or `crosses above`); its level must be a
parameter with a value, since it is fixed before the run. `record … every` may
set the clock in place of an `every` block.

A binding is also a value a program can build. It prints as `.bind` text, and
the text reads back as the same binding with its rules on the printed lines,
which is how a rule built in code gets the lines it is named by. A language
package may generate a binding from a model this way; it never produces a plan
or a coordinator. Each rule, like each participant, may end with
`for "<model element>"`. The name is opaque here. A host resolves it with
`resolve_elements`, and the plan and so the trace carry it.

A crossing rule on a component that declares no crossing for that signal is
read on the clock instead: it acts at the first communication point at which
the signal is past the level. The plan marks such a rule `insteadOfCrossing`.
Inside the clock block the sampled forms are `falls below` and `rises above`.

`intersect_run::study` is what a binding measures and requires of a run:
`run until`, `measure` (the time of a moment, a signal at the end or at a time,
its minimum or maximum), `require` a measure to be at least or at most a number
or a parameter, and `case`s that replace parameter values. A study is resolved
against the components, which fixes each limit as a number in its measure's
unit, and then judges a trace: pass, fail, or unknown when the run does not
settle it. A host runs each case with the components built for it.

A catalog names components. `is component "catalog:NAME"` is the participant
kind for anything a host builds from a file, with the catalog saying which
engine runs it; `is fmu` and the catalog's `fmus` are the older spelling of
the same thing.

`intersect_run::binding_host` is what every binding host does once it has
resolved the participants: state the units a catalog gives, resolve the binding
into a plan, give each bridged component its levels, and run. It also holds the
catalog format that names FMUs and the crossings they report. A host supplies
the components, the units and the transport to anything bridged.
