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
  keys and local context. gpt-5.6 is not a name in Codex's catalog, so the
  developer block in gpt-5.6.json is Codex's fallback for a model it does not
  know, not any model's own instructions, and nothing here uses it. Its tool
  list is still what this release sent for such a model: shell functions and
  namespaces. This capture does not demonstrate code-mode execution.
* DSH headless dsh-v0.3.0-rc.3, deepseek-ai/deepseek-harness commit
  181d6850adc0aee018af2e4d66def7f42f23e3be (MIT). Sent “Reply done” with
  DEEPSEEK_BASE_URL set to loopback. The server returned a synthetic text
  reply over Messages SSE. Removed plugin package inventory and replaced
  workspace paths.

Results for the scripted calls replace workspace and task paths with
placeholders. No response from a real provider was used. Vendor notices
are under third_party. The DSH prompt, session text and schemas under
src/dsh, Codex request_user_input under src/codex/vendor and Claude Agent
declaration are taken from the corresponding request here.

## Codex models and code mode

These come from the source of openai/codex at rust-v0.179.0 (Apache-2.0), read
as text. That release was not installed for them, so they are not captures.

* codex-rust-v0.179.0/models.json lists the models in
  codex-rs/models-manager/models.json with their visibility, tool mode and the
  SHA-256 of their instructions_template. The files src/codex/vendor/gpt-*.md
  are those templates byte for byte, one per distinct text. Two texts differ:
  * gpt-5.5.md is the text of the gpt-5.5 capture. It lacks one line of the
    template, about keeping a checklist. Codex removes that line itself unless
    its update_plan tool is turned on
    (codex-rs/prompts/src/update_plan_instructions.rs), and the tool is off by
    default. No other template has a line this removes.
  * gpt-daybreak-red-latest, a hidden model, is left out. Its text is the
    gpt-5.6 one without the last line break.
* codex-rust-v0.179.0/code-mode.json holds the constants of
  codex-rs/code-mode-protocol/src/description.rs that make up the exec and
  wait descriptions in Codex's default settings. The files under
  src/codex/vendor/code-mode are composed from them, with these changes:
  * The helpers audio, generatedImage and notify are left out. Nothing here
    carries audio, generates images or adds an output to a call in progress.
  * The paragraph on deferred tools is left out. No tool is deferred.
  * "a fresh V8 isolate" reads "a fresh QuickJS isolate".

codex-cli-0.167.0-alpha.3.2/code-mode.json is a capture of that older version,
not of 0.179.0. It was given the pinned catalog through model_catalog_json and
asked for gpt-6.3-astra, with the same loopback server, synthetic key and
temporary home as capture_results.py. The server requested the calls in the
file in order. Retained the declarations of the four tools offered here, the
exec format, the wait declaration and each call's output items. It checks the
layout of declarations and results. Where its wording is older, the tests use
the pinned source's: the login and max_output_tokens descriptions, and the
detail field of view_image, which 0.179.0 drops for these models.

The separate DSH results capture used the same release and a fresh temporary
workspace containing example.txt with two lines, alpha and bravo. The local
Messages SSE server requested the seven operations in results.json in order,
with workspace-write permissions. Only the tool inputs and text blocks were
retained. The pwsh capture includes local constrained-language stderr. Its
environment-specific diagnostics are separate from stdout.
