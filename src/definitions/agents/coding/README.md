# Coding agent

Use `syzygy_coding_agent::coding` for the default configuration, or customize
the `AgentSpec` returned by `syzygy_coding_agent::spec` before calling
`default_config()`. The definition requires tool calling and leaves the model,
permissions, capabilities, instructions and compaction configurable.

The host supplies a profile, workspace facts and tools. The
[app definitions](../../../app/definitions/) show how to compose chat defaults
and built-in delegates, with [integration tests](../../../app/definitions/tests/harness.rs)
for model selection, instructions and grants.
