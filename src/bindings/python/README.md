# Python bindings for Syzygy

The `syzygy-python` crate registers Python types and functions in a host
PyO3 extension. The host supplies a `Binding` with its module and error
names, roles, tool namespace, connection scope and request attribution.
Call `register` during module initialization. One extension identity is
supported per linked copy of the crate.

## Session and model API

- `messages` exposes the shared immutable session values and transcript decoder.
- `reads` converts the engine's typed reads for a binding that wraps the
  engine: `event`, `transcript` and `status` turn them into dicts of plain
  values, and `stored` turns each message they hold into a row whose
  `message` is a `SessionMessage`. Effects, result parts and every other
  field come through as the engine serializes them.
- `provider_projection` projects a transcript for a direct request.
- `NativeSessionAdapter` accepts an OpenRouter provider, a ChatGPT subscription
  provider, or a Python object implementing the streaming port. Call
  `engine_provider` to use it with the Rust engine. For a one-shot request,
  `complete` returns a session message with optional `content.result["usage"]`.
- Direct provider completions expose `usage` and optional prompt and completion
  counts. A Python provider can report canonical counts in `usage`. A
  rejection or disconnection exposes `outcome`, `recoverable` and any usage
  the provider reported. Successful replies and errors follow the
  [same accounting contract](../../runtime/core/contracts/) as Rust.
- A `ProviderMessage` carries a tool result as text: a Python provider reads
  the result's parts as `ToolOutput::to_text` writes them, and a projected
  tool message reaches a Syzygy provider as one text part.
- `provider_metadata` converts opaque replay data into display metadata and a
  scoped continuation. Application code should read the normalized
  `model.end` record for accounting and status.

The binding owns Python request and response conversion. Native transports,
wire formats and family-specific protocol handling live under
[`runtime/adapters`](../../runtime/adapters/).

## Optional evaluations

Enable the `evals` feature and call `syzygy_python::evals::register` on a
host module. Expose `EvaluationEngine(core.clone())` to lend an existing
engine to a trial. Its methods observe committed events, check the next
phase, capture a durable workspace and restore a verified payload.

Rust owns study admission, trial leases, proposal policy, process lifetime,
budgets, publication, comparisons and filtered exports. The bundled modules
adapt Python functions, dataclasses, event projections and provider factories.
No Python interpreter is needed by the Rust evaluator or desktop.

Run `cargo test -p syzygy-python --features evals --test evals` to exercise
the package in a small embedded host. Use Python 3.12 or newer. On Windows
the interpreter DLL directory must be on `PATH` when starting the test.
`$env:Path = "$(python -c 'import sys; print(sys.base_prefix)');$env:Path"`
adds it for the current PowerShell session.
See [paired studies](../../../docs/evals/README.md).
