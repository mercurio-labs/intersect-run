# Intersect Run

The execution kernel of Intersect: one contract for anything that advances in
time, one coordinator that runs several such things together, and one trace
that says what happened, keyed by model element.

Run knows no modelling language and no unit. A language package lowers its
models to engine inputs. A host decides what a binding's participants are and
builds them. Views read the trace.

| Crate | What it is |
| --- | --- |
| `intersect-run` | The component contract, the state-machine and constants engines, the coordinator, the binding language, the bridge to a component in another process, and the version 2 trace |
| `intersect-run-catalog` | Versioned engine identifiers and the capabilities each contract promises |

See [docs/architecture.md](docs/architecture.md) for how the parts fit.

## Where it is used

- [intersect-lang-kerml](https://github.com/mercurio-labs/intersect-lang-kerml) lowers SysML state machines and requirements to engine inputs, and its `intersect bind` command runs a binding.
- [mercurio](https://github.com/mercurio-labs/mercurio) runs bindings from its Workbench.
- [intersect-views](https://github.com/mercurio-labs/intersect-views) reads the trace: timeline, plot and values on diagrams.

Each pins a commit of this repository.

## Build and test

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo check -p intersect-run --target wasm32-unknown-unknown
cargo fmt --check
```

Tests that run a real FMU are ignored by default. They need a Python with
FMPy and the FMUs they name:

```sh
INTERSECT_FMPY_PYTHON=/path/to/python \
INTERSECT_BATTERY_FMU=/path/to/Battery.fmu \
INTERSECT_RESERVE_BATTERY_FMU=/path/to/ReserveBattery.fmu \
INTERSECT_LOAD_FMU=/path/to/Load.fmu \
cargo test -p intersect-run --test all -- --include-ignored
```

The FMUs are built from the Modelica sources in the binding examples of
intersect-lang-kerml (`docs/examples/binding-battery`, `binding-reserve`).

## History

These crates lived in
[intersect-model](https://github.com/mercurio-labs/intersect-model) until
30 November 2026. Their history came with them; a commit here corresponds to
the commit there with the same message, with only these crates' files.
