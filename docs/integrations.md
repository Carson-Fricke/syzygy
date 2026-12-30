# Settings and integrations in Syzygy

The [desktop Settings page](../README.md#application-settings) is implemented as a full-window view. It uses the existing agent editor, provider accounts and MCP transport. It supports local skill packages, message hooks, approved desktop completion commands and new-chat defaults. List and grid choices live in `settings.json`. The [current MCP setup](../src/definitions/harness/README.md#web-search-and-mcp) still uses the shared command grant.

The rest of this document describes the target design. In particular, named MCP grants, inline MCP Apps, a package browser, per-skill invocation modes, and workspace overrides are future work.

## Decision

**Settings** occupies the full application window and targets the current user's Syzygy home, normally `~/.syzygy`. Start with personal settings only. Keep conversation overrides in the chat and agent grants in **Agents → Access**. In chat, show interactive MCP Apps where a tool returns a result. Moving a chat between harnesses can change how a tool is called. It must never give the chat more access.

## The Settings page

Open **Settings** from the window header. Keep the title bar draggable across pages and editors. Preserve the layout of the underlying tabs and keep the current chat and draft intact. On first visit show **User settings**. Remember the last section for subsequent visits. A link from an agent, MCP result or skill opens the corresponding item directly. Back returns to the originating view.

Group the Settings sidebar into **General** and **Configuration**. Give every category its own entry. Show **Application** and the resolved home path together at the foot of the sidebar. Keep that label static while only one scope exists.

### General

| Section | What changes here |
| --- | --- |
| User settings | Desktop preferences and defaults for new chats. Show the active home and any explicit configuration path. |
| Providers | Open a connection to see its account limits or balances, recorded Syzygy activity and model list together. Show the most-used models first. Keep connection actions under **Manage connection**. |

**Connect** opens the selected provider's setup in the page. Reuse the [existing account flows](../README.md#run-the-coding-app). ChatGPT opens browser sign-in. Codex links the signed-in Codex CLI. Claude supports a subscription grant or an API key. For API keys, show the expected environment variable name and a way to check the connection without displaying its value. Show pending, canceled and failed attempts with a retry path. Refresh models after success. Disconnecting a link leaves the external CLI signed in. Changing a provider never rebinds an existing chat.

### Configuration

Choose a category to browse all its items in the left pane, including disabled entries. **List** shows compact rows and **Grid** shows tiles. Both show name, source and state. Remember the view, selection and scroll position separately for each category. Empty collections offer the relevant first action, such as **New skill** or **Add server**.

Select an item to see its details on the right. Put **Enabled** and the appropriate edit action beside the item's name. Show the source, save destination and affected agents. Disabling preserves the definition and its options. Explain any blocked state or required dependency before applying a change. Enabling an item never grants it to an agent, runs a command or initiates sign-in.

**Open full page** gives the item the entire content area. **Edit** opens the full-page editor directly. **Save** and **Cancel** return to the calling view. **All skills** or the equivalent category link restores the collection and returns focus to the selected item. Keep the same draft, cursor and selection across resizes. When the panes no longer fit, show the collection and full-page detail one at a time. At the narrowest widths replace the sidebar with a grouped section picker.

| Category | What changes here |
| --- | --- |
| Agents | Saved definitions. Reuse the existing General, Instructions and Access editor, including its save semantics. |
| Plugins | Installed packages, sources, updates and a Browse action for discovery. Link to contributed items in their own sections. |
| Skills | Read, create, edit and choose how personal skills can be invoked. Inspect installed and built-in skills. |
| Tools | Application availability and defaults for built-in, hosted and contributed actions. Show the source and which agents use each action. Enabling availability never adds a grant to a saved agent. |
| MCP servers | Add, import, authenticate, inspect and test a connection. Control inline MCP Apps and open the corresponding tools. |
| Hooks | Review supported events, commands, enablement and approval requirements. A new hook starts disabled. Saving a command never runs it. |
| Workflows | Saved workflows, phase assignments and required skills. Link to the existing workflow inspector for runs. |

The page calls the same host operations as other editors. A chat's **More → Tools** changes that chat. A link from it to Settings makes the wider effect explicit. App-wide changes cannot silently expand an existing chat or an agent's grants. Revocations still apply before the next action.

### Tools and MCP servers

**Tools** answers “What can an agent do?” Each entry describes a grant, which may expose several functions depending on the harness. **MCP servers** answers “Where does the capability come from?” One connection can provide tools, resources and app views. Keep transport settings, credentials and allowed tool names on the server. Today **Run commands** provides MCP access. Link that grant to its server settings in both directions. Inspecting a grant must never launch a server.

Once discovery is available, show individual tools with their server name and description in **Tools** and link back to the connection. Use the same grant and server policy from both pages. A server with only resources still belongs in **MCP servers**.

### Message hooks

In **Settings → Hooks → New hook**, choose an event and enter a JSON array containing an absolute executable path and its arguments. Saving or editing disables the hook. Review the command and the message access before enabling it. Message hooks run automatically with your user permissions in the Syzygy home directory, across workspaces in desktop and terminal chats. They can see private message text and can run arbitrary code. Use only scripts you trust.

| Event | When it runs | Allowed result |
| --- | --- | --- |
| User input · `user_input` | Before a submitted prompt or steering message is previewed, saved or sent to the model | Pass, replace text or block delivery |
| Model output · `model_output` | Once per completed assistant reply, including agent replies, before publication, storage or tool dispatch | Pass, replace text or block the entire reply and its calls |
| After run · `after_run` | After a successful desktop run, in its workspace | Run a command with per-run approval and no message input |

For example, a disabled entry in `~/.syzygy/hooks.json` can reference a script that normalizes whitespace. Replace both paths with your own.

```json
{
  "10-trim": {
    "event": "user_input",
    "argv": ["C:\\Tools\\python.exe", "C:\\Tools\\trim.py"],
    "disabled": true
  }
}
```

Each invocation receives one UTF-8 JSON line on standard input, such as `{"event":"user_input","text":"Hello  "}`. Return one JSON object on standard output and exit successfully. A script that only observes messages should explicitly return `{"action":"pass"}`.

```python
import json
import sys

message = json.load(sys.stdin.buffer)
text = message["text"].rstrip()
if text == message["text"]:
    print(json.dumps({"action": "pass"}))
elif text:
    print(json.dumps({"action": "replace", "text": text}))
else:
    print(json.dumps({"action": "block"}))
```

Enabled hooks run in name order within each event. Each sees the prior hook’s result. A block stops the chain. Invalid decisions, blank replacements, process failures, timeouts (10 seconds per command) or oversized input or output (1 MiB per stream) also stop delivery. The desktop keeps a rejected draft for editing. After an output block, send a new message to continue. Script diagnostics are never copied into the chat.

An output hook holds provisional output until the complete reply is available. Text replacements discard the original provider replay data and keep structured calls and usage counts. Scripts receive text only. Attachments, tool arguments and results, reasoning, and internal compaction requests are outside this contract. Saved history is never filtered again. Entries without an event retain the original `after_run` behavior.

### Editing a skill

Show the rendered instructions first. Editing a personal skill opens its source with **Save** and **Cancel**. Validate before writing and preserve unknown front matter. Keep a flat Markdown file flat. Editing a bundle writes its `SKILL.md` without moving its other files. Warn before discarding changes or overwriting an externally modified file. Make bundled and plugin sources read-only with **Copy to personal skills**. A copy gets a distinct identity and no implicit agent assignments. Existing saved overrides retain their current precedence.

The **Enabled** switch turns a skill off or restores its previous invocation mode, **On demand** or **Manual only**. An agent can narrow that setting. Show the affected agents and link to Access for exceptions. Turning a skill off must explain any affected required workflow phases before saving. Required instructions cannot silently disappear.

### Possible workspace settings later

Add this only when a setting genuinely needs different values across projects. No workspace selector, override files or new workspace menu action ship in the initial design. Existing project discovery, workspace isolation and chat settings continue unchanged.

Both future entry points would open the same page at the same section.

- In the sidebar, **Workspace → … → Workspace settings** opens that workspace directly.
- In Settings, turn the **Application** label into a picker with Application, recent workspaces and **Choose folder…**. Preserve the current section and item when applicable.

Keep the selected workspace name and full path visible. Switching chat tabs must never change the target of an open editor. Show inherited values, explicit overrides and **Reset to application default**. Workspace changes are limited to supported fields. Keep credentials, installation trust and maximum grants under user control. Require a decision on unsaved edits before switching scope. Opening a repository never installs a package or enables a hook.

## Integration concepts

| Concept | What it means | What the operator controls |
| --- | --- | --- |
| Plugin | A versioned package of contributions | Source, version, contents, enable, update, remove |
| MCP server | A connection that supplies tools and resources | Endpoint or process, account, trust, refresh, server limits |
| Tool | One callable action with an input schema | Agent access and approval for that action |
| Resource | Data addressed by a URI on a server | Listing, templates and reading separately from tools |
| MCP App | An interactive view supplied by an MCP server for a tool | Inline display, opening in a pane and permitted interactions |
| Skill | Instructions and supporting files for a task | Source, preview, visibility and invocation |

Standalone servers and skills are first-class entries. A plugin can supply either or both. Installation adds entries to the library. Connection authorizes Syzygy to reach a particular server. An agent grant determines what that agent can use. Completing any one step leaves the others unchanged.

## What informed this design

MCP specifies [tool discovery and calls](https://modelcontextprotocol.io/specification/2025-11-25/server/tools). Each client decides how to present those operations to a model. The following are upstream behaviors. Syzygy's profiles reproduce only parts of those clients.

| Client | Useful precedent | Implication for Syzygy |
| --- | --- | --- |
| Codex | [Resource helpers](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/handlers/mcp_resource_spec.rs) coexist with [individual tool names and namespaces](https://github.com/openai/codex/blob/main/codex-rs/codex-mcp/src/tools.rs) and [per-tool approval](https://learn.chatgpt.com/docs/extend/mcp?surface=cli). | Resource wrappers and typed tool calls solve different problems. Keep both. |
| OpenCode | [Code Mode](https://opencode.ai/docs/mcp-servers/) groups methods by server and allows direct tools per server. [Plugins](https://opencode.ai/docs/build/plugins) can extend the host with executable code. | Make tool presentation a profile choice. A code extension system would require its own trust model. |
| GitHub Copilot CLI | [Tool search](https://docs.github.com/en/copilot/concepts/agent-capabilities/agent-powered-workflows-and-operations/tool-search) depends on inventory size and model support. [Plugin packages](https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/plugins-creating) can bundle skills and MCP configuration. | Keep small catalogs simple and make bundles portable. |
| DeepSeek Harness | The [MCP client at Syzygy's pinned revision](https://github.com/deepseek-ai/deepseek-harness/blob/181d6850adc0aee018af2e4d66def7f42f23e3be/packages/mcp/mcp-client/README.md) supports eager tools or per-agent loading. Its [server manager](https://github.com/deepseek-ai/deepseek-harness/blob/master/docs/subsystems/mcp.md) handles entries from settings and plugins. | Use one connection lifecycle and restrict loaded tools to the caller. |

One compatibility gap matters independently of presentation. [Syzygy's client](../src/definitions/tools/mcp.rs) negotiates initialization-based revisions through 2025-11-25. The [2026-07-28 changes](https://modelcontextprotocol.io/specification/2026-07-28/changelog) remove the handshake and protocol session IDs. A reusable transport can support either protocol. The settings UI should describe availability and compatibility without assuming every server has a session ID.

## Desktop precedents

**GitHub Copilot app.** [Customize](https://docs.github.com/en/copilot/how-tos/github-copilot-app/customize-github-copilot-app) groups discovery by type, with search, featured entries and an Installed view. Users install custom servers or connect verified services. Compatible tools can open an interactive view directly in chat, optionally in a side panel. The app documents reuse of CLI and repository servers and skills. GitHub also manages connector setup and authentication for supported services.

The [Copilot CLI directory reference](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-config-dir-reference) documents personal servers in `~/.copilot/mcp-config.json` under `mcpServers`. Project `.mcp.json` or `.github/mcp.json` definitions take precedence on name conflicts. The CLI separates `skills/`, `installed-plugins/`, internal state in `config.json` and preferences in `settings.json`. It uses keychain-backed credential storage with fallback directories. These are documented CLI inputs and state. The desktop documentation does not identify a local file for every app-only preference or managed connector.

**DeepSeek Harness Desktop.** Its [Plugins workspace](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/client/ui-plugin-manager/README.md) keeps a searchable list visible beside the selected item's details. [Connectors](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/experimental/client-ui-connectors/README.md) is experimental and off by default. Enabling it adds official connectors and custom server forms, including import, account handling and connection tests. [Skills](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/client/ui-skill/README.md) are also accessible directly through slash commands. The [community MCP Apps implementation](https://github.com/deepseek-ai/deepseek-harness/discussions/2104) targets Web. Built-in Desktop rendering remains unverified.

The [desktop profile](https://github.com/deepseek-ai/deepseek-harness/blob/master/apps/desktop/README.md) normally lives at `~/.dsh/profiles/desktop/`. [Bundle activation](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/boot/plugin-manager/README.md) changes the ordered `dsh.profile.bundles` list in `package.json`. Individual switches and custom server rows use `cordis.patch.yml`. A custom entry has an ID like `mcp-server-tracker`, module `@deepseek-ai/dsh-mcp-manager/server`, and config for the server name and transport. [Composition](https://github.com/deepseek-ai/deepseek-harness/blob/master/apps/cli/reference/README.md) applies profile overrides, then the home patch, then invocation overrides. The [local credential provider](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/credentials/credentials-local/README.md) defaults to `~/.dsh/.credentials.yaml`. The [skill reader](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/skill/skill-filesystem/README.md) scans home and project roots. Electron's separate `desktop/settings.json` handles shell preferences.

## Desktop flow

Within Plugins, Browse offers search, type filters and a preview before installation. Installed groups entries by origin with name, status and one primary action per row. Individual servers and skills also have their own sections. Show the source, who uses the item, the connection and any action needed first. Put schema inspection, versions and logs behind details.

1. In **Settings → Plugins → Browse**, choose a package. **Add custom** accepts a local folder. In **MCP servers** or **Skills**, add an individual item directly. **Import** previews supported sources with conflicts, unresolved paths and credential requirements. Never modify another client's files. Every contributed item links back to its package.
2. Open an example plugin, **Issue triage**. Review the source, version, requested network destination, one server and one skill. **Install** records the reviewed version without executing code, contacting that destination or enabling an agent. A standalone server starts at the next step.
3. On **Tracker**, review the URL and account or the full executable, arguments, working directory and environment variable names. Choose **Connect and inspect**. Explicitly authorize starting a local process. Discovery lists tools, input schemas, resource support and any errors. Test performs discovery only. Show the negotiated version and last successful refresh.
4. Choose **Assign to agent**. Open the existing **Edit agent → Access** for `primary`. Select **Allow** for `search_issues`, **Ask** for `create_issue`, leave `close_issue` and resource access **Off**. Enable the **Triage issues** skill on demand. Show the effective decision beside each choice. **Save** affects new chats. **Save and use in this chat** follows existing settings and reprocessing rules.
5. In the composer, **More → Tools** shows the effective selection. Typing `/` offers user-invocable skills with their source. An optional access inspector explains missing or blocked actions for this chat. Changing this chat leaves the saved agent alone. A restricted delegate cannot re-enable a tool its parent lacks.
6. A call appears as **Tracker › Create issue** with the account, agent, target, redacted arguments and source. In Ask mode, offer **Allow once** and **Deny**. The expanded receipt shows the outcome and the exact tool version. Disabling Tracker stops subsequent calls. The skill stays visible with its missing dependency and can still prepare a draft.

The terminal should use the same catalog, mutations and diagnostics. It must also support noninteractive inspection. If an action needs a person and no approval channel exists, decline it with a reason.

## Where Syzygy should save changes

Use one catalog reader and writer across desktop and terminal. The following layout is proposed. Keep the current home resolution through `SYZYGY_HOME`, normally `~/.syzygy`.

| Location | Authoritative data |
| --- | --- |
| `settings.json` (proposed) | Personal preferences, new-chat defaults, agent and workflow availability, tool defaults and skill invocation limits. Keep window layout and each category's view preference in the existing `desktop-layout.json`. |
| `hooks.json` | Personal input, output and completion commands. Preserve the existing [Claude worktree hooks](../src/definitions/harness/claude_code/worktree.rs) in their project settings. Reuse shared [worktree permission checks](../src/definitions/tools/worktree.rs) for that operation. No automatic import or execution of package scripts. |
| `workflows.json` | Existing application workflow catalog. |
| `mcp.json` | Standalone server definitions in the existing top-level name map, including command or URL, arguments, bearer environment reference and tool limits. Keep the strict existing decoder. |
| `integrations.json` (new) | Versioned installation index with package IDs, sources, pinned revisions, enabled flags, links to server definitions, stable instance IDs, account references, reviewed fingerprints and inline display choices. No duplicate endpoints or secret values. |
| `plugins/<installation-id>/<revision>/` (new) | Reviewed package contents. Resolve its contributed servers and skills in place. Keep personal overrides in the index. |
| `skills/` | Existing flat Markdown and proposed personal `<name>/SKILL.md` bundles. Project skill files stay in their current locations. |
| `agents.json` or the selected agent catalog | Agent selections keyed by stable contribution IDs, tool approval overrides, skill invocation modes and explicit app action grants. Changes to the catalog affect new chats unless applied to an open chat. |
| Private credential store | OAuth grants and secrets keyed by connection and account. Use OS protection where available. Preserve environment references. No secret copying on import. |
| PostgreSQL conversation log | Chat-specific selections, approved call identity, safe text result, presentation reference and action receipts. Keep executable app code, private result metadata and credentials out of transcript history. |

For a standalone server named `tracker`, editing its URL changes only its definition in `mcp.json` and invalidates the reviewed binding. Disabling inline views changes the display preference in `integrations.json`. Giving `primary` permission to create issues changes its agent record. Selecting **Allow once** answers only the pending request. A new server with the same name cannot inherit an old approval.

Use a single writer lock, compare revisions, stage writes and atomically replace each changed file. Publish the new index only after referenced files exist. Reject incomplete or mismatched revisions on startup. Recover interrupted changes before enabling entries. Treat external edits as a new revision. A workspace can propose a server or package, but cannot write trust, credentials or grants. Discovery caches are disposable and never confer authority.

## Inline MCP Apps

Support the [MCP Apps extension](https://modelcontextprotocol.io/extensions/apps/overview) in the first desktop integration. The user installs or connects the provider once. An interactive result appears at its call's position in the conversation, visible even after the work details collapse. A host-owned header shows the provider and account, **Show text** and **Open in pane**. Moving the view preserves its state. Returning it to the transcript must not rerun the tool. Use a single live view per result across multiple chat panes. Other panes can focus it or display the static result.

**Example.** A request to prepare a pull request produces an editable draft inline. Editing the description is local to the view. Selecting **Create draft** requests a separate write. Syzygy shows the target repository, branch, final title, acting account and decision in its own approval UI when required. Cancel leaves the draft intact. The receipt appears in the conversation only after a confirmed response. There is no implication that opening the draft published it.

### Rendering and dispatch

1. Advertise `io.modelcontextprotocol/ui` and only supported capabilities when a compatible renderer is available. Discover [tool UI metadata](https://apps.extensions.modelcontextprotocol.io/api/interfaces/app.McpUiToolMeta.html) with the tool. Bind `_meta.ui.resourceUri` to the original server, account, tool and declaration revision. Accept a validated `ui://` resource, never arbitrary HTML from model text, Markdown or a tool's text field.
2. Retrieve the declared view through that server's `resources/read` under an explicit presentation permission scoped to this resource. It grants no general resource browsing. Check the URI, size, MIME type `text/html;profile=mcp-app`, requested permissions and [content security policy](https://apps.extensions.modelcontextprotocol.io/api/documents/csp-and-cors.html). A refused or malformed view leaves the text result intact.
3. Use the existing Windows [CEF host](../src/app/browser/browser.cpp) in a dedicated, sandboxed context with a trusted host page and isolated app frame. Keep it outside browser tabs, browser automation, shared cookies, local file access and general native IPC. Deny unapproved network destinations, navigation, downloads and device access. Apply the intersection of host policy and declared origins. Validate frame identity, origin where available and the active view binding on every bridge message.
4. Follow the [Apps handshake](https://apps.extensions.modelcontextprotocol.io/api/documents/overview.html) with `ui/initialize`, `ui/notifications/initialized`, tool input and result notifications, bounded resize and teardown. Send a safe model projection to the harness. Pass private UI metadata only to the authorized view. Today's [MCP handler](../src/definitions/tools/mcp.rs) serializes the full result into text and [Code Mode](../src/definitions/harness/code_mode/script.rs) can return the full structured value. Split both paths before enabling views. Keep UI markup and private metadata out of model requests, nested JavaScript values, summaries, transcript exports and diagnostics.
5. Honor model versus app [tool visibility](https://apps.extensions.modelcontextprotocol.io/api/interfaces/app.McpUiToolMeta.html). App-only methods stay out of model search and invocation. Model-only methods cannot be invoked by the view. Every app request goes back through the host, scoped to the originating server and account with its own action grant, argument validation, active policy, approval and durable outcome. Never expose a raw server client to the frame. Gate links and chat messages separately. An app cannot send an operator message or grant itself authority.
6. On disconnect, revocation or account switch, invalidate the bridge and pending approvals immediately. On restart show a static receipt with **Reopen** only when the binding still matches and a safe resource and result are available. If private state expired, keep the text and offer an explicit fresh action. Opening history, switching panes or recovering after a crash must never reissue a write. Terminal, unsupported platforms, disabled views and failed renders all use the same text fallback.

The [desktop transcript](../src/app/src/desktop/transcript.rs) currently renders a string per tool activity. Project a trusted presentation reference alongside that text. For nested Code Mode calls, associate the view with the outer call and a unique nested invocation ID so parallel results cannot attach to one another. Keep only an opaque reference in durable records. Use an app-owned, bounded in-memory store for private view data and clear it on teardown or revocation. If a neutral runtime extension is necessary for correlation, review its consumers before implementation.

## What the model gets

For a request to find duplicates of issue 42, a direct profile might call `mcp__tracker__search_issues({"query":"duplicate of #42"})`. A script profile can call `tools.mcp__tracker__search_issues({query:"duplicate of #42"})`. Both resolve to the same registered handler, original input schema and grant. Only the host maps the call to MCP `tools/call`. The model cannot choose an arbitrary endpoint, server or raw tool by filling in a generic envelope.

| Profile | Initial offer | When the inventory grows |
| --- | --- | --- |
| Codex | Named functions or nested Code Mode methods | Include allowed entries in `ALL_TOOLS` with concise descriptions and a way to inspect the exact arguments. Preserve structured returns. |
| Claude Code | Named functions | Extend `ToolSearch` and its deferred declarations to the authorized dynamic inventory. Keep it independent of local file search. |
| DSH | Server-qualified functions | Offer a per-server loader when the profile supports it. Keep loaded selections specific to the agent. |
| Plain | Direct functions | Require a narrower selection when the budget is exceeded until a compatible discovery mechanism is available. |

Start with direct functions for a small selection. Budget the rendered declarations against the chosen model and context, then use the profile's supported discovery mechanism. Measure schema tokens, time to first useful call and task success before setting thresholds. Never silently truncate the selection. Search and loading can expose only tools already authorized for that request. They cannot grant anything.

Keep shared resource listing, template listing and reading where supported. Restrict every result, cursor and URI to permitted servers. Do not advertise empty integrations in new offers. Preserve the pinned Codex fixture where its baseline requires empty resource helpers. Retire the general `list_mcp_tools` and `call_mcp_tool` handlers from new offers in the same cutover to named tools. Preserve historical receipts and never reroute an interrupted wrapper call.

## Policy, identity and changes

**Authority.** Start with the trusted installation and permitted account. Intersect application availability, server limits, saved agent or explicit chat selection, parent ceiling, and active runtime policy. The most restrictive applicable decision wins. **Off** hides a tool and denies dispatch. **Ask** adds a prompt even in Autonomous. **Allow** still obeys the chat's approval mode. Ask and Accept Edits prompt for external execution. Initially classify opaque MCP calls as `Execute`, including resource requests. Keep them out of Read Only and Plan mode. Treat descriptions, annotations and results as untrusted input. A server claiming read-only behavior cannot authorize itself. A narrower classification needs a trusted effect contract.

**Identity.** Keep a stable installation ID, server instance ID and original case-sensitive tool name. Bind the instance to a reviewed definition and account. Persist a deterministic, collision-checked registry name per identity, independent of display labels. Map normalized collisions to stable distinct names. Fail closed on duplicate raw names within a server. Keep the schema digest, definition revision and account binding alongside the offer. Never use the friendly label, the normalized name alone or an access token as authority.

**Discovery.** Startup and settings rendering read local metadata. They must never launch a newly discovered command. After consent, fetch all catalog pages with bounds and cycle detection, validate and publish a complete revision per server. Cache by reviewed definition, account and workspace scope. Never mix data between accounts. Refresh explicitly, after reconnect or on supported change notifications. A slow optional server cannot stall an unrelated chat. Distinguish disconnected, sign-in required, incompatible protocol, stale inventory and denied access.

**Request boundaries.** Bind an immutable authorized inventory at request preparation. Additions wait for a later request and explicit selection. Before dispatch, recheck live revocation and the bound definition, account and schema, including after approval. Cancel pending approvals on revocation. Block changed calls and request a fresh offer. Do not claim a sent action was undone. Record ambiguous effects as unknown and never automatically replay them. Keep historical versions usable for inspection without restoring their authority.

**Outages.** Keep a last-known declaration with a handler that fails closed while a connection is down. Show stale status and an explicit retry. Do not turn a transient outage into permanent withdrawal of a saved grant. Deliberate removal uses the runtime's parameterized withdrawal path. A missing fixed requirement must give an actionable error. Uninstall previews affected agents and workflows and removes only package-owned contributions. Explicitly shared connections survive other packages being removed.

**Trust.** A repository can suggest an integration. Opening it grants no process launch, network access or secret lookup. Bind trust to the resolved location and reviewed contents. Changes to the command, arguments, working directory, environment, account, endpoint or executable package require a new review. Store credential references separately from manifests and logs. Show the real destination with sensitive values masked. Restrict child environments explicitly. Keep HTTP bearer credentials and add interactive OAuth through the same connection record.

## Packaging and skills

Use the [Agent Plugins format](https://agent-plugins.org/) as an import target. Start with root `plugin.json`, `skills/<name>/SKILL.md` and optional plugin `mcp.json`. Detect a supported manifest version before parsing. The existing Syzygy home `mcp.json` has its own schema. Translate both to the same internal server records. Report unsupported requirements before install. Support sandboxed MCP Apps. Defer plugin-supplied executable hooks, in-process extension code, arbitrary desktop UI extensions and marketplace publishing. Never run install scripts as a side effect of inspection.

Follow [Agent Skills progressive disclosure](https://agentskills.io/specification#progressive-disclosure). Show metadata first, load instructions on selection, read supporting files only as needed within the reviewed root. Offer **Off**, **Manual** and **On demand**. A manual skill can be selected by the operator but is absent from automatic discovery. A skill can recommend tools and display unavailable dependencies. It cannot grant access, start a server or execute a bundled script. Scripts use normal executable permissions.

Preserve saved flat Markdown, builtin skills and profile-specific project discovery. Show provenance and existing precedence, including saved overrides of builtins. Qualify new package contributions so they cannot silently shadow a project or factory skill. Keep required workflow phase instructions eager. An update previews content and access differences, preserves unchanged selections and leaves new actions off. Keep the previous reviewed version available for rollback.

## Implementation boundaries

Use the owners and dependencies in [ONTOLOGY.md](../ONTOLOGY.md). This proposal transfers no ownership.

| Owner | Existing path and intended change |
| --- | --- |
| Application, Catalog and accounts, Product defaults | [Catalog](../src/app/src/catalog.rs), [grants](../src/app/definitions/tools.rs) and [saved agents](../src/app/definitions/agents/mod.rs) own installation, source identity, credential choice and operator selections. Supplement the static grant table with dynamic names. Preserve them when editing unrelated static tools. |
| Chat host and Presentation | [Host](../src/app/src/chats/host.rs) binds approved inventories, view lifetimes, approvals and sessions. Presentation owns inline placement, panes, isolated CEF hosting and native input. Extend [tool choices](../src/app/src/desktop/panel/choices.rs), agent Access and terminal commands using the same host operations. Never have the UI start a second MCP client. |
| Shared tools | [MCP](../src/definitions/tools/mcp.rs) and [connections](../src/definitions/tools/mcp/sessions.rs) own transport, discovery, authentication exchange, MCP Apps protocol and validation, effect classification, cancellation and structured results. Separate app-only data from the model result here. |
| Harness and model conventions | [Shared registration](../src/definitions/harness/profiles.rs) converts authorized records to declarations and bound handlers. Extend [Code Mode](../src/definitions/harness/code_mode/describe.rs) and [Claude discovery](../src/definitions/harness/claude_code/project.rs) without dropping structured results or restricting search to builtins. Profiles choose names and presentation. |
| Runtime and adapters | Reuse [application tool installation](../src/runtime/core/engine/src/configuration/compiler.rs), [selection](../src/runtime/core/engine/src/configuration/selection.rs), [workspace readers](../src/runtime/core/src/workspace/project.rs) and [authorized dispatch](../src/runtime/core/tools/src/dispatch.rs). Validate the original schema locally. Adapters project the wire schema. Keep plugin, account and MCP logic out of the engine and provider crates. |

The existing application tool registry requires its key to match the declaration name. Use one stable registry name before profile packaging. Keep the identity lookup in the host and harness. The current request snapshot hashes declarations, which can miss a changed endpoint or a nested tool hidden behind an unchanged script declaration. Verify the bound revision separately on dispatch and recovery. Check FCA's runtime and Python consumers and independently usable provider crates before any public contract change.

## Delivery and exit criteria

Verify Settings with no workspace open, with a non-default `SYZYGY_HOME`, and with a chat using `--config`. Show any alternate catalog explicitly. Editing personal defaults must never write to the open repository. Test provider connection, cancellation, retry and disconnect without revealing credentials or changing a chat's binding. For each category, switch between list and grid, disable and restore an item, and return from the editor with the same selection. Verify keyboard navigation, cancel, external file changes, copying a package skill, resizing during an edit and returning from agent Access.

1. **One complete path.** Add, trust, inspect and assign one server from the app. Support stdio and Streamable HTTP, legacy initialization and [modern MCP discovery](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning). Resolve compatibility during discovery, never by retrying a mutation. Exercise one named tool with shell disabled through all four profiles, including Codex Code Mode. Preserve approvals, results and history.
   Include an inline MCP App fixture in this first path. Test a local edit, denied and allowed submissions, duplicate clicks, parallel nested results, transfer to a pane, blocked cross-server calls, forged messages, stale views after revocation, failed resource loads and text-only replay. Verify that no private metadata reaches any model or exported transcript and that reopening a result performs zero writes.
2. **Migrate existing users in that cutover.** Import configured servers and limits from the current home file without modifying it during inspection. Show a review of affected shell-enabled agents and chats. Do not convert shell into a permanent wildcard. Explicitly approve the selected inventory before use. Keep resource-only allowlists intact. Use one registry for both import and new setup, retire generic dispatch and correct the [session lifetime description](../src/definitions/harness/README.md#web-search-and-mcp). Roll out OAuth for protected remote servers.
3. **Skills and packages.** Install the example bundle, inspect a manual skill, invoke it without write access, switch accounts, review an update that adds a tool, roll back and uninstall. Verify no new authority, automatic script execution, silent shadowing or lost standalone connections.
4. **Scale and recovery.** Test duplicate normalized names, malformed cursors and schemas, stale accounts, revoked approvals, an offline server, change notifications, two agents with different grants, a resumed chat and an interrupted write. Confirm a denied tool never appears in prompts, search, nested methods or direct dispatch. Compare initial and deferred offers at small and large catalog sizes. Run the [workspace checks](../README.md#embed-the-runtime) and exercise a real local server and a protected remote server before release.
