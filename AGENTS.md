# Intersect Run contributor guidance

Read README.md and docs/architecture.md before changing source.

- Use `develop` as the default base for new branches.
- Run names no modelling language, unit, metaclass or demo. A unit is data a
  host supplies; a participant kind is opaque text a host resolves.
- Timeless evaluation belongs to language packages, not here.
- There is one coordinator. Components never call each other and are addressed
  only through the variables and events their descriptors declare.
- Every signal names the model element it belongs to when its source knows one.
- Engine identifiers are open and versioned, `owner.name@version`.
- Keep the libraries compatible with wasm32-unknown-unknown. Process, clock and
  I/O access stay behind explicit adapters and out of that build.
- Keep semantic paths deterministic: the same plan and components give the
  same trace.
- No unwrap or expect in library code. Return meaningful errors.
- Add integration tests as modules of `crates/intersect-run/tests/all.rs`. A
  test that needs an FMU or Python is `#[ignore]`d and says what it needs.
- After a change run the commands in README.md.
