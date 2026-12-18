# Offline wire captures

The versioned folders contain projections of first requests from official npm
releases on Windows against a disposable loopback server with synthetic
credentials, isolated homes and temporary workspaces. Only the offline
capture process launches the clients. The original unversioned fixtures are
unchanged.

* Claude Code 2.1.347, captured with capture_results.py. Retained the
  working prompt, seven core tools and generation settings. Removed billing,
  client identity, messages, metadata, other tools and local memory paths.
* Codex rust-v0.179.0 (Apache-2.0), same script with gpt-5.5 and a separate
  gpt-5.6 first request without calls. Retained the first developer block,
  tool list and generation settings. Removed message IDs, metadata, cache
  keys and local context. gpt-5.6 exposed shell functions and namespaces
  in this run. This capture does not demonstrate code-mode execution.
* DSH headless dsh-v0.3.0-rc.3, deepseek-ai/deepseek-harness commit
  181d6850adc0aee018af2e4d66def7f42f23e3be (MIT). Sent “Reply done” with
  DEEPSEEK_BASE_URL set to loopback. The server returned a synthetic text
  reply over Messages SSE. Removed plugin package inventory and replaced
  workspace paths.

Results for the scripted calls replace workspace and task paths with
placeholders. No response from a real provider was used. Vendor notices
are under third_party. The DSH prompt, session text and schemas under
src/dsh, Codex gpt-5.6 prompt and request_user_input under src/codex/vendor
and Claude Agent declaration are taken from the corresponding request here.

The separate DSH results capture used the same release and a fresh temporary
workspace containing example.txt with two lines, alpha and bravo. The local
Messages SSE server requested the seven operations in results.json in order,
with workspace-write permissions. Only the tool inputs and text blocks were
retained. The pwsh capture includes local constrained-language stderr. Its
environment-specific diagnostics are separate from stdout.
