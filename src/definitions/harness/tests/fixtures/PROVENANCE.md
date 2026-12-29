# Offline wire captures

The versioned folders contain projections of first requests from official npm
releases on Windows against a disposable loopback server with synthetic
credentials, isolated homes and temporary workspaces. Only the offline
capture process launches the clients. The original unversioned fixtures are
unchanged.

* Claude Code 2.1.347, captured with capture_results.py. Retained the
  working prompt, seven core tools and generation settings. Removed billing,
  client identity, messages, metadata, other tools and local memory paths.
* The countdown assertions in the app's chat tests use additional Claude
  Code 2.1.347 loopback captures with default settings. Two Read batches
  reported 60,121 then 60,122 input tokens, 200 cached, 77 cache creation
  and 5 output tokens each. The opening allowance was 15,000,000. Each
  later value subtracts the preceding request's total from that allowance.
  Sonnet 4.6 wrapped the initial user note and appended later reminders
  to the last tool result. Sonnet 5 wrapped system reminders. Opus 4.8
  used unwrapped system reminders and Opus 5.5 omitted the countdown.
  The allowance is independent of the model's context window.
* The additional `claude-2.1.347/sessions.json` fragments came from the same
  pinned Windows executable against the loopback mock with a new HOME,
  synthetic key and disposable project per scenario. The mock requested
  foreground and background helpers, an unknown helper, Read with and without
  scoped project rules, a local Skill, ToolSearch, ReportFindings, a timed
  Bash call, invalid PDF ranges and silent tool batches. A high synthetic
  input count triggered a summary request. No saved conversation was copied.
  The fixtures retain the relevant messages and declarations, using tokens
  for paths, task identifiers, elapsed time, OS and date. The agent list
  contains only the test helper. A further ToolSearch exchange supplied
  the deferred declarations. Their descriptions were narrowed to active
  local children. Client metadata, attribution, private
  identifiers and unrelated bundled skills were omitted. The references do
  not establish HTTP identity, account behavior or live service acceptance.
  Keep expected data separate from the profile templates when updating it.
* The [restricted profile](claude-2.1.347/restricted.json) was recorded
  against the same loopback server with Opus 5.5, default permissions,
  a synthetic helper and [these settings](claude-2.1.347/settings.json)
  supplied via `--settings`. It retains the complete opening tool array.
  The mock requested `select:NotebookEdit`, tried to insert a cell in an
  empty notebook and selected all ten deferred tools in one call. The
  notebook was unchanged. The loaded schemas are in provider order and
  tool references are in selection order. Separate exchanges supplied
  the missing-recipient results and a completed agent's resume receipt.
  The continuation comes from the synthetic high-token session, with
  placeholders for its retired tool names, summary and transcript path.
  No global Claude settings participate in capture or replay.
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
are under `src/definitions/third_party/`. The DSH prompt, session text and schemas under
dsh, Codex request_user_input under codex/vendor and Claude Agent
declaration are taken from the corresponding request here.

## Codex models and code mode

The first two come from the source of openai/codex at rust-v0.179.0
(Apache-2.0), read as text. The third is a capture of that release.

* codex-rust-v0.179.0/models.json lists the models in
  codex-rs/models-manager/models.json with their visibility, tool mode and the
  SHA-256 of their instructions_template. The files codex/vendor/gpt-*.md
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
  codex/vendor/code-mode are composed from them, with these changes:
  * The helpers audio and generatedImage are omitted. notify reports progress
    to the host and retains it in the script output.
  * ALL_TOOLS includes deferred methods when their grants are present.
  * "a fresh V8 isolate" reads "a fresh QuickJS isolate".
  * exec's default wait is the 30000 ms Codex's configuration sets, not the
    10000 ms of the protocol crate. The capture says and does the same.
* codex-rust-v0.179.0/code-mode-calls.json is a capture of codex-cli 0.179.0
  from npm (@openai/codex, win32-x64) with gpt-6.3-astra, on the same kind of
  loopback server, synthetic key and temporary home as capture_results.py. The
  server requested the calls in the file in order. Retained the declarations of
  the four tools offered here, the exec format, the wait declaration and each
  call's output items.

### App Server 0.180.0-alpha.5

Run `python -B src/definitions/harness/tests/capture_profile.py` with the matching
`codex` executable on PATH. A loopback Responses server uses synthetic
credentials and a disposable home, repository, project rules and skill.
The files under `codex-0.180.0-alpha.5` contain request bodies with client
metadata, cache keys and generated item IDs removed. The home path, date,
time zone and command duration are normalized.

* `gpt-5.5.json` and `gpt-6.3-astra.json` include the opening request, inline
  summary and resumed turn. The latter also contains a script call and its
  result. The direct tool declarations in `codex/vendor/direct.json`,
  role and delegation instructions, summary and handoff text come from
  these captures of OpenAI Codex (Apache 2.0).
* `collaboration.json` keeps the first appearance of each function call,
  result and agent message across a primary and worker thread, including
  a follow-up. The mock supplies all assistant replies.
* `codex_models.rs` checks both models' base instructions and summary
  prompts. The app's `tests/unit/codex.rs` checks the three code-mode
  groups, declaration order, non-script schemas, hosted search, ordered
  script output, worker receipts and multi-turn behavior. The script
  description reflects the local runtime and granted tools.

Run `python src/definitions/harness/tests/capture_profile.py --catalog` with the same
pinned binary to refresh `openings.json`. The local server records the base
prompt digest, tool namespaces and names, selected script helpers and
request options for nine model IDs. The capture uses a standard-tier
loopback provider. The account catalog may select a different service tier.

The app uses the App Server envelope for `codex` and standard Responses
declarations for `chatgpt`. Captures check normalized fields and behavior.
They cannot establish network identity or live service acceptance.

The Windows permission probes used the same loopback setup. Claude Code
2.1.347 and 2.1.358 supplied the same bypass guidance in `claude_code/bypass.md`.
The probes covered initial bypass, switching while a reply streamed, leaving
and reentering bypass, and accepting edits. Codex App Server 0.180.0-alpha.5
supplied the developer and environment items in `permissions.json`. Item IDs
were removed and the environment uses placeholders for date, time zone and
workspace. The thread update appeared at the next user prompt, after an
intervening tool result request.

For progress reminders, the Windows Claude Code 2.1.358 loopback probe used
Opus 5.6 and 47 Read calls across 11 silent replies. The next requests after
replies 5 and 10 carried the reminder. Continuing to 21 silent replies added
one more reminder after reply 15. A dropped connection, a partial stream
and a 503 after reply 3 each retried the same messages. The older 2.1.347
client emitted these reminders for Opus 5.5 but omitted them for 5.6.

The separate DSH results capture used the same release and a fresh temporary
workspace containing example.txt with two lines, alpha and bravo. The local
Messages SSE server requested the seven operations in results.json in order,
with workspace-write permissions. Only the tool inputs and text blocks were
retained. The pwsh capture includes local constrained-language stderr. Its
environment-specific diagnostics are separate from stdout.
