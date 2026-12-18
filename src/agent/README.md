# Local coding agent

The coding definition uses an open model selection. The catalog assigns the
default profile by model family, independent of the provider name. Unknown
families select Plain. An explicit harness selection overrides that default.

The app records the workspace, shell, platform, date, timezone, Git presence
and permission mode as facts. The local host registers the tools and approval
callback for the request's workspace. The engine compiles the selected
capability families, instructions and environment before calling the model.

Use the harness integration tests to compare the coding agent with a
discovery definition that supplies its own instructions, knowledge tool,
private metadata and delegate list.
