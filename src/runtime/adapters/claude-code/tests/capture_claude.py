"""Capture a pinned Claude Code Messages exchange or compare it with the Rust adapter."""

import argparse
from contextlib import contextmanager
from copy import deepcopy
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
from urllib.parse import urlsplit


VERSION = "2.1.333 (Claude Code)"
MODEL = "claude-sonnet-4-6"
INSTRUCTIONS = "Use the research tools for trial results."
PROMPT = "Read the result for trial-7."
TOOL_NAME = "mcp__research__read_trial"
SCHEMA = {
    "type": "object", "properties": {"trial": {"type": "string"}},
    "required": ["trial"], "additionalProperties": False,
}
TOOL = {"name": "read_trial", "description": "Read a trial result", "inputSchema": SCHEMA}
CALL_ID = "toolu_fixture"
RESULT = '{"passed":true}'
TOKEN = "fixture-only"
RESUME_TEXT = "Continue from where you left off."
TEXT_DELTAS = ["Trial seven ", "passed."]


def events(turn):
    tool_turn = turn == 0
    block = ({"type": "tool_use", "id": CALL_ID, "name": TOOL_NAME, "input": {}}
             if tool_turn else {"type": "text", "text": ""})
    deltas = ([{"type": "input_json_delta", "partial_json": part}
               for part in ['{"trial":', '"trial-7"}']] if tool_turn
              else [{"type": "text_delta", "text": part} for part in TEXT_DELTAS])
    reasoning = [
        {"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}},
        {"type": "content_block_delta", "index": 0,
         "delta": {"type": "thinking_delta", "thinking": "Look up the trial."}},
        {"type": "content_block_delta", "index": 0,
         "delta": {"type": "signature_delta", "signature": "synthetic-signature"}},
        {"type": "content_block_stop", "index": 0},
    ] if tool_turn else []
    index = 1 if tool_turn else 0
    return [
        {"type": "message_start", "message": {
            "id": ["msg_fixture_one", "msg_fixture_two"][turn], "type": "message",
            "role": "assistant", "model": MODEL, "content": [], "stop_reason": None,
            "stop_sequence": None, "usage": {"input_tokens": 20, "output_tokens": 0},
        }},
        *reasoning,
        {"type": "content_block_start", "index": index, "content_block": block},
        *[{"type": "content_block_delta", "index": index, "delta": d} for d in deltas],
        {"type": "content_block_stop", "index": index},
        {"type": "message_delta", "delta": {
            "stop_reason": "tool_use" if tool_turn else "end_turn", "stop_sequence": None,
        }, "usage": {"output_tokens": 8}},
        {"type": "message_stop"},
    ]


def isolated_environment(root, url):
    names = ("PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "ProgramFiles",
             "ProgramFiles(x86)", "ProgramW6432", "LANG", "TERM")
    env = {name: os.environ[name] for name in names if name in os.environ}
    for name, folder in [("HOME", "home"), ("USERPROFILE", "home"), ("APPDATA", "roaming"),
                         ("LOCALAPPDATA", "local"), ("CLAUDE_CONFIG_DIR", "config"),
                         ("TEMP", "temp"), ("TMP", "temp"), ("TMPDIR", "temp")]:
        path = root / folder
        path.mkdir(exist_ok=True)
        env[name] = str(path)
    # Allow loopback endpoints only. Ancillary network requests cannot reach a remote proxy.
    env.update({
        "HTTP_PROXY": "http://127.0.0.1:1", "HTTPS_PROXY": "http://127.0.0.1:1",
        "ALL_PROXY": "http://127.0.0.1:1", "NO_PROXY": "127.0.0.1,localhost,::1",
        "ANTHROPIC_BASE_URL": url,
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "DISABLE_AUTOUPDATER": "1",
        "ENABLE_TOOL_SEARCH": "false",
    })
    # Both clients select their ordinary stored Claude subscription inside a
    # disposable config directory. No existing account material is copied.
    config = Path(env["CLAUDE_CONFIG_DIR"])
    (config / ".credentials.json").write_text(json.dumps({"claudeAiOauth": {
        "accessToken": TOKEN, "refreshToken": TOKEN, "scopes": ["user:inference", "user:profile"],
        "subscriptionType": "max", "expiresAt": int(time.time() * 1000) + 86400000,
    }}), encoding="utf-8")
    (config / ".claude.json").write_text(json.dumps({"oauthAccount": {
        "accountUuid": "4adf5f44-c24d-4788-b8cc-d9cd46eb4415",
        "emailAddress": "fixture@example.invalid",
        "organizationUuid": "1b3a9795-ad61-4052-96e2-ee40e5193e4c",
    }}), encoding="utf-8")
    return env


@contextmanager
def endpoint():
    requests, calls, errors = [], [], []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def reply(self, status, body=None, content_type="application/json"):
            data = (body.encode() if isinstance(body, str) else
                    json.dumps(body).encode() if body is not None else b"")
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            self.reply(405)

        def do_POST(self):
            path = urlsplit(self.path).path
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if path == "/mcp":
                self.mcp(body)
                return
            if path != "/v1/messages":
                self.reply(404)
                return
            if len(requests) >= 2 or self.headers.get("authorization") != f"Bearer {TOKEN}":
                errors.append("unexpected request count or synthetic bearer authorization")
                self.reply(400)
                return
            index = len(requests)
            headers = {name: self.headers[name] for name in
                       ("anthropic-version", "anthropic-beta", "content-type", "authorization")
                       if name in self.headers}
            requests.append({"method": "POST", "path": self.path, "headers": headers, "body": body})
            stream = "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events(index))
            self.reply(200, stream, "text/event-stream")

        def mcp(self, body):
            if "id" not in body:
                self.reply(202)
                return
            method = body["method"]
            if method == "initialize":
                result = {"protocolVersion": body["params"]["protocolVersion"],
                          "capabilities": {"tools": {}},
                          "serverInfo": {"name": "research", "version": "1.0"}}
            elif method == "tools/list":
                result = {"tools": [TOOL]}
            elif method == "tools/call":
                params = body["params"]
                if params.get("name") != TOOL["name"] or params.get("arguments") != {"trial": "trial-7"}:
                    errors.append("unexpected MCP tool call")
                    self.reply(400)
                    return
                calls.append(params["name"])
                result = {"content": [{"type": "text", "text": RESULT}]}
            else:
                self.reply(200, {"jsonrpc": "2.0", "id": body["id"],
                                 "error": {"code": -32601, "message": "Method not found"}})
                return
            self.reply(200, {"jsonrpc": "2.0", "id": body["id"], "result": result})

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", requests, calls
        finally:
            server.shutdown()
            worker.join()
    if errors:
        raise RuntimeError(errors[0])


def run_reference(cli, root, url, env):
    version = subprocess.check_output([cli, "--version"], cwd=root, env=env, text=True).strip()
    if version != VERSION:
        raise RuntimeError(f"expected {VERSION}, found {version}")
    config = {"mcpServers": {"research": {"type": "http", "url": url + "/mcp"}}}
    prompt = {"type": "user", "message": {"role": "user", "content": PROMPT},
              "parent_tool_use_id": None, "session_id": "default", "client_composed": True}
    command = [cli, "--print", "--input-format", "stream-json", "--output-format", "stream-json",
               "--verbose", "--include-partial-messages", "--no-session-persistence",
               "--tools", "", "--strict-mcp-config", "--mcp-config", json.dumps(config),
               "--allowedTools", TOOL_NAME, "--permission-mode", "dontAsk", "--model", MODEL,
               "--system-prompt", INSTRUCTIONS, "--effort", "medium",
               "--setting-sources", "user", "--disable-slash-commands",
               "--settings", '{"disableAllHooks":true,"autoMemoryEnabled":false}']
    proc = subprocess.run(command, input=json.dumps(prompt) + "\n", cwd=root, env=env,
                          text=True, encoding="utf-8", capture_output=True, timeout=120)
    frames = [json.loads(line) for line in proc.stdout.splitlines() if line]
    if proc.returncode or not frames or frames[-1].get("is_error"):
        raise RuntimeError(f"Claude fixture failed (exit {proc.returncode}): "
                           + str(frames[-1].get("result", "") if frames else proc.stderr[-500:]))
    # Omit CLI session IDs, local paths and transport metadata outside the two model replies.
    retained = []
    for frame in frames:
        if frame.get("type") == "assistant":
            retained.append({"type": "assistant", "message": frame["message"]})
        elif frame.get("type") == "stream_event":
            retained.append({"type": "stream_event", "event": frame["event"]})
    deltas = [f["event"]["delta"]["text"] for f in retained
              if f.get("event", {}).get("delta", {}).get("type") == "text_delta"]
    if deltas != TEXT_DELTAS:
        raise RuntimeError(f"unexpected Claude text deltas: {deltas!r}")
    grouped = []
    for frame in retained:
        if frame.get("event", {}).get("type") == "message_start":
            grouped.append([])
        grouped[-1].append(frame)
    if len(grouped) != 2:
        raise RuntimeError("expected two complete CLI message streams")
    return grouped, deltas


def supported(request):
    body = request["body"]
    # Remove only the CLI's environment/date/model/token-budget reminders and
    # cache placement. Preserve every conversation turn, call and result.
    def blocks(content):
        if isinstance(content, str):
            return [{"type": "text", "text": content}]
        retained = []
        for original in content:
            block = {k: v for k, v in original.items() if k != "cache_control"}
            if block["type"] == "text" and block["text"].startswith((
                "<system-reminder>\n# Environment\n", "<system-reminder>\nYou are powered by ",
                "<system-reminder>\nToday's date is ", "<system-reminder>\n<total_tokens>",
                "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n# userEmail\n",
            )):
                continue
            if block["type"] == "tool_result":
                block["content"] = blocks(block["content"])
            retained.append(block)
        return retained
    fields = ("model", "stream", "max_tokens", "tools", "tool_choice", "thinking", "output_config")
    system = [b["text"] for b in body["system"] if INSTRUCTIONS in b.get("text", "")]
    if system != [INSTRUCTIONS] or body.get("output_config", {}).get("effort") != "medium":
        raise RuntimeError("the host's system prompt or requested effort was lost")
    return {**request, "body": {**{k: body[k] for k in fields if k in body},
                                "system": system,
                                "messages": [{**m, "content": blocks(m["content"])} for m in body["messages"]]}}


def capture(cli, adapter=None):
    with tempfile.TemporaryDirectory(prefix="syzygy-claude-wire-") as tmp, endpoint() as (url, reqs, calls):
        root = Path(tmp)
        env = isolated_environment(root, url)
        if adapter:
            env["PATH"] = str(cli.parent) + os.pathsep + env["PATH"]
            subprocess.run([adapter, "--ignored", "--exact", "tests::wire_exchange", "--nocapture"],
                           cwd=root, env=env, check=True, timeout=180)
            frames, deltas = [], []
        else:
            frames, deltas = run_reference(cli, root, url, env)
            if calls != [TOOL["name"]]:
                raise RuntimeError(f"expected one successful reference tool execution, got {calls}")
        if len(reqs) != 2:
            raise RuntimeError(f"expected two Messages requests, got {len(reqs)}")
        return {"claude_version": VERSION, "requests": list(map(supported, reqs)),
                "streams": [events(0), events(1)], "cli_frames": frames, "text_deltas": deltas}


def build_adapter_test():
    build = subprocess.run(
        ["cargo", "test", "--locked", "-p", "syzygy-adapter-claude-code", "--lib", "--no-run",
         "--message-format=json-render-diagnostics"], cwd=Path(__file__).resolve().parent,
        stdout=subprocess.PIPE, text=True, check=True,
    )
    for line in build.stdout.splitlines():
        event = json.loads(line)
        if event.get("executable") and event["target"]["name"] == "syzygy_adapter_claude_code":
            return Path(event["executable"])
    raise RuntimeError("Cargo did not produce the adapter test executable")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--claude", default="claude", help="path to the pinned native executable")
    parser.add_argument("--check", action="store_true",
                        help="compare the CLI and adapter on loopback against the saved fixture")
    parser.add_argument("output", type=Path, nargs="?", default=Path(__file__).with_name("claude_wire.json"))
    args = parser.parse_args()
    cli = shutil.which(args.claude)
    if not cli:
        parser.error(f"cannot find Claude Code executable: {args.claude}")
    reference = capture(Path(cli).resolve())
    if args.check:
        if reference != json.loads(args.output.read_text(encoding="utf-8")):
            raise RuntimeError("captured Claude Code exchange differs from the saved fixture")
        candidate = capture(Path(cli).resolve(), build_adapter_test())
        # A fresh Claude Code process adds this native instruction when it
        # resumes a settled tool result. Require exactly that one extra block.
        expected = deepcopy(reference["requests"])
        expected[1]["body"]["messages"][-1]["content"].append({"type": "text", "text": RESUME_TEXT})
        if candidate["requests"] != expected:
            import difflib
            lines = lambda value: json.dumps(value, indent=2, sort_keys=True).splitlines()
            diff = difflib.unified_diff(lines(expected), lines(candidate["requests"]),
                                        fromfile="Claude Code", tofile="Syzygy")
            raise RuntimeError("Messages HTTP exchanges differ:\n" + "\n".join(diff))
        print(f"Verified two Messages requests against {VERSION} and the saved fixture.")
    else:
        args.output.write_text(json.dumps(reference, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
