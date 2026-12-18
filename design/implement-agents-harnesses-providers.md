# Implement the agent redesign in Syzygy and FCA

Execute this entire task autonomously in one run. Implement every in-scope
requirement in `design/agents-harnesses-providers.md`
across Syzygy and its sibling `../FCA`. Read the
whole Markdown design first. It governs over the HTML illustration. The
decisions below resolve ambiguities for this run. Deliver working code,
tests, current documentation and verified pushes to **Syzygy origin/main**
and **FCA origin/master**. Do not stop at planning, a library release, a
partial consumer migration, local commits or a PR.

## Operating rules

- Work through all five stages without waiting for routine decisions.
  Follow both repositories' instructions, including FCA's AGENTS.md and
  every referenced instruction. Use the current checkout as the baseline.
  Preserve pending work and integrate it. Include all pending non-ignored
  changes in both deliveries, including existing commits. Inspect for
  secrets and generated junk before staging. Never publish credentials,
  private local records or build artifacts. Never reset, discard, force
  push or bypass hooks or branch protections.
- Maintain `.codex_redesign_state.md` in the Syzygy root across both repos.
  Keep it local and unstaged. Update it after every milestone, failure,
  verification and push. Re-read it after compaction. Remove it only after
  both deliveries are verified. If blocked, preserve it for resumption.
- Make one hard cutover. Delete superseded contracts, modules, dependencies,
  branches, feature flags and compatibility readers. Keep the adapters,
  codecs and fallbacks the target design requires. No old-record migration,
  dual reads, converters or compatibility APIs. Start fresh or delete only
  obsolete local development/test runtime records when needed. Verify the
  target and scope first. Preserve unrelated data, shared or production
  stores, credentials and frozen fixtures. Preserve append-only semantics,
  recovery and replay for everything created under the new design.

## Decisions for implementation

- Follow the normative public signatures. Implement the elided methods
  and supporting types required to make them usable. Treat TOOL-2 as one
  **tool family** per capability. For example, offer both Codex shell
  operations together and suppress the competing system shell. Reject
  duplicate names, conflicting handlers and unauthorized delegates.
  Plain has no native tools. Application, engine and provider tools still
  compose under Plain. Honor explicit harness choices and Own instructions.
- Pure config builders validate spec constraints. Context-free inspection
  reports spec choices. At creation, change and dispatch, the engine uses
  registries, actor identity and host policy for full ordered validation.
  Expose effective choices and rejection reasons to consumers. Validate
  the entire candidate before accepting any event. Include delegation
  budget, delegates, provider tools, nested settings and resets in the
  typed selection API. Persist explicit selections and effective values
  for deterministic reconstruction. Resolve ties deterministically.
- Fold historical requests using recorded snapshots, including catalog
  defaults, wire format and versioned profile inputs. Never recompute old
  defaults from today's registries. Keep compilation pure. The engine
  appends resolution changes once at the boundary. Bind outstanding
  calls to their originating configuration through completion and recovery.
- Follow sections 9–10 for foreign history. Preserve ordinary calls under
  original names with paired results. Strip reasoning and native data on
  any provider, account or model mismatch. Test switching away and back.
  Use code mode where HAR-2 requires it, Plain for unknown families and
  explicit validation failure for unsupported provider abilities.
- Apply revised POL-1 to the Claude prompt and descriptions. Exact wording
  and minor edits are allowed by the design. Retain G-6 and POL-2–6.
  Use pinned, authorized source material. Never scrape installed programs.
  Separate offline loopback capture and evaluation from runtime requests
  and automated tests. Preserve existing captures. Add separately versioned,
  sanitized fixtures with provenance. Test Plain against its own contract.
- Check external prerequisites early, including release availability,
  client registrations and Copilot terms. Verify against primary sources.
  Enforce POL-5 before building or shipping Copilot. Never invent approval,
  borrow another client's identity, fake a capture or count a stub as
  complete. Continue every independent task if a prerequisite is unavailable.

## 1. Inventory and plan

Fetch both origins. Record branches, upstreams, starting SHAs, pending
changes, dirty files and dependency pins. Check for concurrent changes
before integration. Inventory every section 12 replacement and every caller
in both repositories, including scripts, SDKs, packaging and generated
contracts. Record the target tree, public contracts, deletion list and an
acceptance checklist mapping every requirement ID, normative table and
unnumbered obligation to implementation paths, tests and evidence. Track
conditional requirements separately. Record baseline fixture hashes.

## 2. Build the foundation

Implement sections 1–11 and 13 in dependency order. Build the typed core,
registries, validation, log records and projections, request compiler,
shared capability implementations, all four profiles and their variants,
model catalog, accounts, discovery, transports and shared per-wire codecs.
Cover every specified provider subject to policy. Implement permissions,
local shell jobs, recovery, compaction, delegated and workflow execution,
typed reads and Python bindings. Keep concrete definitions out of runtime
core. Test each slice as it lands. Demonstrate both CMP-0 agents through
the same compiler.

## 3. Migrate all consumers and delete the old paths

- Migrate Syzygy CLI, desktop, configuration, context meter, history,
  switching, approvals, storage and recovery. Update examples and docs.
- Migrate FCA's Rust host and Python extension, stubs, public Python API,
  conversations, agents, tools, knowledge metadata, hooks, workflows,
  assignments, delegation, recovery, eval consumers, HTTP contracts and UI.
  Trace all real entrypoints. Preserve domain behavior, wording, session
  delivery and execution job identity. Keep one neutral inbox, one incoming
  writer and one pure projection for live execution and replay. Update
  affected architecture docs, deployment and SDK producers and consumers.
- Commit the candidate Syzygy tree locally and test FCA against that commit
  before publication. Commit any subsequent fixes and retest the final SHA.
  Use a temporary local Git source or equivalent isolated override. Keep
  machine paths and temporary overrides out of committed files. Rebuild
  and load the native extension so tests cannot pass on an old wheel.
- Remove every superseded implementation and reference. Reconcile the
  deletion list with the actual diff and resolve all imports and callers.

## 4. Prove behavior

Replace obsolete tests with behavior coverage. Keep all mandatory guards.
Exercise all profiles, variants, codecs, discovery, streaming, failures,
tool round trips, permission enforcement, jobs and lost holds, nested
settings, atomic rejection, concurrent changes, historical replay after
defaults change, missing bindings, metadata isolation, compaction and
cross-account switches. Test Rust, Python and end-user flows, including
real FCA workflow and delegated execution against isolated dependencies.
Run FCA's delivery architecture guard, interruption, acknowledgement
mismatch and duplicate admission tests. Verify fixture hashes and parity
under VER-1–4. Use local test databases and simulated providers. Never
contact live services in tests. Report any unavailable optional benchmark.

## 5. Verify and publish in dependency order

Run focused checks while editing. Freeze changes before integration.
Audit both trees with Git and targeted ripgrep searches for every retired
symbol, stale dependency, shim, placeholder and unfinished implementation.
Check staged and unstaged diffs, whitespace and untracked files. Reconcile
every checklist item with evidence. Never weaken tests, add skips, suppress
failures or treat missing infrastructure as a pass.

1. In Syzygy start isolated PostgreSQL using `./scripts/postgres.ps1`
   as documented. Run each command and check its exit status.

   ```powershell
   cargo fmt --all --check
   cargo build --locked --workspace --all-features
   cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
   cargo test --locked --workspace --all-features
   ```

2. After Syzygy passes and FCA integration works locally, confirm the
   verified Syzygy commit, push `git push origin main` and verify the remote
   branch SHA with `git ls-remote`. Pin both `syzygy-python` and `runtime`
   in FCA's `src/thesis_runtime/native/python/Cargo.toml` to that full
   published SHA. Refresh `src/thesis_runtime/native/Cargo.lock` and every
   other affected pin. Remove temporary overrides. Verify Cargo metadata
   and the rebuilt installed extension use the published source.
3. In FCA follow the repo's hook, LF, build, time limit and integration
   run rules. Run the full integration pass once after freeze, with one
   additional full run allowed following a fix. Isolate hangs with hard
   timeouts. Include at minimum these root checks.

   ```powershell
   uv lock --check
   uv run --extra dev ruff check .
   uv run --extra dev ruff format --check .
   uv run --extra dev ty check
   uv run --extra dev pytest -p no:cacheprovider
   ```

   In `src/thesis_runtime/native` run `cargo fmt --all --check`,
   `cargo clippy --locked --workspace --all-targets -- -D warnings` and
   `cargo test --locked --workspace`. In `src/ui` install locked dependencies,
   regenerate and verify wire contracts, then run `npm run check`,
   `npm run build`, `npm test` and `npm run test:e2e`. Include all applicable
   CI, SDK smoke, Lake, packaging, workflow and infrastructure checks for
   the complete pending delivery.
4. Fix failures at their source. Require green builds, type checks, lint
   and full suites with zero failures or skips. If Syzygy changes, reverify,
   republish and repin before FCA delivery. Commit FCA, push
   `git push origin master` and verify the remote SHA. Confirm both local
   heads equal their remote tips and FCA pins the delivered Syzygy SHA.
   Verify required remote checks where configured. Remove the state file
   and confirm both working trees are clean.

Report both commit links, dependency SHA, migrated surfaces, deletions,
local data resets, test counts, timings and gate results. If an external
blocker or exhausted repository verification allowance prevents completion,
finish all independent work and report the exact remaining requirement,
evidence, push status and smallest action needed. Never claim 100% without
the complete checklist and both verified deliveries.
