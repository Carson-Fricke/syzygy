"""Capture how Claude Code and Codex report each native tool's result.

A loopback mock plays the model: each reply is one scripted tool call, and
the CLI runs it in an empty temp project with a temp config home and a
synthetic key, then sends its result back in the next request. The calls
only read, write and run harmless commands inside that project.

Usage: results.py OUT CLAUDE_EXE CODEX_EXE [claude|codex|both]
"""

import base64
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

if __name__ == "__main__":
    OUT = Path(sys.argv[1])
    CLAUDE = sys.argv[2]
    CODEX = sys.argv[3]
    WHICH = sys.argv[4] if len(sys.argv) > 4 else "both"
    OUT.mkdir(parents=True, exist_ok=True)

PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
)


def project_files(root: Path) -> None:
    (root / "notes.txt").write_text("alpha\nbeta\ngamma\ndelta\nalpha again\n", encoding="utf-8")
    (root / "other.txt").write_text("untouched\n", encoding="utf-8")
    (root / "src").mkdir()
    (root / "src" / "app.py").write_text("def main():\n    return 'alpha'\n", encoding="utf-8")
    (root / "pic.png").write_bytes(PNG)
    (root / "remove.txt").write_text("bye\n", encoding="utf-8")


CLAUDE_STEPS = [
    ("Read", {"file_path": "{root}/notes.txt"}),
    ("Read", {"file_path": "{root}/notes.txt", "offset": 2, "limit": 2}),
    ("Read", {"file_path": "{root}/missing.txt"}),
    ("Read", {"file_path": "{root}/src"}),
    ("Edit", {"file_path": "{root}/notes.txt", "old_string": "beta", "new_string": "BETA"}),
    ("Edit", {"file_path": "{root}/notes.txt", "old_string": "zzz", "new_string": "y"}),
    ("Edit", {"file_path": "{root}/notes.txt", "old_string": "alpha", "new_string": "A"}),
    ("Edit", {"file_path": "{root}/notes.txt", "old_string": "alpha", "new_string": "A", "replace_all": True}),
    ("Edit", {"file_path": "{root}/other.txt", "old_string": "untouched", "new_string": "touched"}),
    ("Write", {"file_path": "{root}/new.txt", "content": "hello\nworld\n"}),
    ("Write", {"file_path": "{root}/other.txt", "content": "replaced\n"}),
    ("Read", {"file_path": "{root}/other.txt"}),
    ("Write", {"file_path": "{root}/other.txt", "content": "replaced\n"}),
    ("Glob", {"pattern": "**/*.txt"}),
    ("Glob", {"pattern": "*.nothing"}),
    ("Grep", {"pattern": "alpha"}),
    ("Grep", {"pattern": "a", "output_mode": "content", "-n": True, "path": "{root}/notes.txt"}),
    ("Grep", {"pattern": "a", "output_mode": "count"}),
    ("Grep", {"pattern": "gamma", "output_mode": "content", "-C": 1}),
    ("Grep", {"pattern": "nomatch"}),
    ("Bash", {"command": "echo hi", "description": "Say hi"}),
    ("Bash", {"command": "echo out; echo err 1>&2; exit 3", "description": "Fail"}),
    ("Bash", {"command": "sleep 1; echo done", "description": "Wait", "run_in_background": True}),
    ("Read", {"file_path": "{root}/pic.png"}),
]

CODEX_STEPS = [
    ("exec_command", {"cmd": "echo hi"}),
    ("exec_command", {"cmd": "Write-Output out; exit 3"}),
    ("exec_command", {"cmd": "Write-Output early; Start-Sleep -Seconds 12; Write-Output late", "yield_time_ms": 1000}),
    ("write_stdin", {"session_id": "{session}", "chars": "", "yield_time_ms": 30000}),
    ("write_stdin", {"session_id": "{session}", "chars": "", "yield_time_ms": 1000}),
    ("apply_patch", "*** Begin Patch\n*** Add File: added.txt\n+one\n+two\n*** Update File: notes.txt\n@@\n alpha\n-beta\n+BETA\n gamma\n*** Delete File: remove.txt\n*** End Patch"),
    ("apply_patch", "*** Begin Patch\n*** Update File: missing.txt\n@@\n-x\n+y\n*** End Patch"),
    ("apply_patch", "*** Begin Patch\n*** Update File: notes.txt\n@@\n-nothing like this\n+y\n*** End Patch"),
    ("view_image", {"path": "pic.png"}),
    ("view_image", {"path": "missing.png"}),
]

log: list[dict] = []
state = {"step": 0, "steps": [], "root": "", "session": ""}


def fill(value):
    if isinstance(value, str):
        return value.replace("{root}", state["root"]).replace("{session}", state["session"])
    if isinstance(value, dict):
        out = {k: fill(v) for k, v in value.items()}
        if out.get("session_id", None) is not None and str(out["session_id"]).isdigit():
            out["session_id"] = int(out["session_id"])
        return out
    return value


def sse(events) -> bytes:
    return "".join(f"event: {e[0]}\ndata: {json.dumps(e[1])}\n\n" for e in events).encode()


def anthropic(blocks, stop) -> bytes:
    events = [("message_start", {"type": "message_start", "message": {
        "id": f"msg_{state['step']}", "type": "message", "role": "assistant",
        "model": "claude-opus-5-5", "content": [], "stop_reason": None, "stop_sequence": None,
        "usage": {"input_tokens": 10, "output_tokens": 1}}})]
    for index, block in enumerate(blocks):
        if block["type"] == "text":
            events.append(("content_block_start", {"type": "content_block_start", "index": index,
                                                   "content_block": {"type": "text", "text": ""}}))
            events.append(("content_block_delta", {"type": "content_block_delta", "index": index,
                                                   "delta": {"type": "text_delta", "text": block["text"]}}))
        else:
            events.append(("content_block_start", {"type": "content_block_start", "index": index,
                                                   "content_block": {"type": "tool_use", "id": block["id"],
                                                                     "name": block["name"], "input": {}}}))
            events.append(("content_block_delta", {"type": "content_block_delta", "index": index,
                                                   "delta": {"type": "input_json_delta",
                                                             "partial_json": json.dumps(block["input"])}}))
        events.append(("content_block_stop", {"type": "content_block_stop", "index": index}))
    events.append(("message_delta", {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None},
                                     "usage": {"output_tokens": 5}}))
    events.append(("message_stop", {"type": "message_stop"}))
    return sse(events)


def responses(item) -> bytes:
    response = {"id": f"resp_{state['step']}", "object": "response", "status": "completed",
                "output": [item], "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12}}
    events = [
        {"type": "response.created", "response": {**response, "status": "in_progress", "output": []}},
        {"type": "response.output_item.added", "output_index": 0, "item": item},
        {"type": "response.output_item.done", "output_index": 0, "item": item},
        {"type": "response.completed", "response": response},
    ]
    return sse([(e["type"], e) for e in events])


def next_claude_reply() -> bytes:
    steps = state["steps"]
    if state["step"] >= len(steps):
        return anthropic([{"type": "text", "text": "Done."}], "end_turn")
    name, arguments = steps[state["step"]]
    state["step"] += 1
    return anthropic([{"type": "tool_use", "id": f"toolu_{state['step']:02d}", "name": name,
                       "input": fill(arguments)}], "tool_use")


def next_codex_reply(body) -> bytes:
    for item in body.get("input", []):
        if item.get("type") in ("function_call_output", "custom_tool_call_output"):
            text = json.dumps(item.get("output"))
            found = re.search(r"session ID (\d+)", text)
            if found:
                state["session"] = found.group(1)
    steps = state["steps"]
    if state["step"] >= len(steps):
        item = {"type": "message", "id": "msg_done", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "Done.", "annotations": []}]}
        return responses(item)
    name, arguments = steps[state["step"]]
    state["step"] += 1
    call_id = f"call_{state['step']:02d}"
    if isinstance(arguments, str):
        item = {"type": "custom_tool_call", "id": f"ctc_{state['step']}", "call_id": call_id,
                "name": name, "input": arguments, "status": "completed"}
    else:
        item = {"type": "function_call", "id": f"fc_{state['step']}", "call_id": call_id,
                "name": name, "arguments": json.dumps(fill(arguments)), "status": "completed"}
    return responses(item)


class Handler(BaseHTTPRequestHandler):
    codex_reply = staticmethod(next_codex_reply)

    def log_message(self, *args):
        pass

    def do_GET(self):
        log.append({"method": "GET", "path": self.path})
        self.send_error(404)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        log.append({"path": self.path, "body": body})
        if self.path.startswith("/v1/messages/count_tokens"):
            data, kind = json.dumps({"input_tokens": 10}).encode(), "application/json"
        elif self.path.startswith("/v1/messages"):
            if body.get("tools"):
                data = next_claude_reply()
            else:
                data = anthropic([{"type": "text", "text": "ok"}], "end_turn")
            kind = "text/event-stream"
        elif self.path.startswith("/v1/responses"):
            data, kind = self.codex_reply(body), "text/event-stream"
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def base_env(home: str) -> dict[str, str]:
    names = ("PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "LANG", "COMSPEC", "PATHEXT",
             "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMDATA", "SYSTEMDRIVE")
    env = {k: os.environ[k] for k in names if k in os.environ}
    env.update(USERPROFILE=home, HOME=home, APPDATA=os.path.join(home, "AppData", "Roaming"),
               LOCALAPPDATA=os.path.join(home, "AppData", "Local"))
    return env


def run(label, command, env, cwd):
    done = subprocess.run(command, cwd=cwd, env=env, capture_output=True, text=True, encoding="utf-8",
                          errors="replace", timeout=240, stdin=subprocess.DEVNULL)
    (OUT / f"{label}-stderr.txt").write_text(done.stderr[-6000:], encoding="utf-8")
    (OUT / f"{label}-stdout.txt").write_text(done.stdout[-6000:], encoding="utf-8")
    print(label, "exit", done.returncode, "requests", len(log), "steps", state["step"])


def results_of(label):
    """Each scripted call with the result the CLI sent back for it."""
    found = []
    for entry in log:
        body = entry.get("body") or {}
        for message in body.get("messages", []):
            content = message.get("content")
            if isinstance(content, list):
                for block in content:
                    if block.get("type") == "tool_result":
                        found.append({"id": block["tool_use_id"], "is_error": block.get("is_error", False),
                                      "content": block.get("content")})
        for item in body.get("input", []):
            if item.get("type") in ("function_call_output", "custom_tool_call_output"):
                found.append({"id": item["call_id"], "type": item["type"], "output": item.get("output")})
    unique = {}
    for result in found:
        unique.setdefault(result["id"], result)
    calls = state["steps"]
    rows = []
    for index, (name, arguments) in enumerate(calls):
        key = f"toolu_{index + 1:02d}" if label == "claude" else f"call_{index + 1:02d}"
        rows.append({"tool": name, "arguments": arguments, "result": unique.get(key)})
    text = json.dumps({"root": "{root}", "calls": rows}, indent=1, ensure_ascii=False)
    text = text.replace(state["root"].replace("\\", "\\\\"), "{root}").replace(state["root"], "{root}")
    (OUT / f"{label}-results.json").write_text(text, encoding="utf-8")
    (OUT / f"{label}-requests.json").write_text(json.dumps(log, indent=1, ensure_ascii=False), encoding="utf-8")


def main():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}"
    if WHICH in ("claude", "both"):
        with tempfile.TemporaryDirectory(prefix="parity-home-") as home, \
                tempfile.TemporaryDirectory(prefix="parity-project-") as project:
            root = Path(project).resolve()
            project_files(root)
            for sub in ("AppData/Roaming", "AppData/Local"):
                os.makedirs(os.path.join(home, sub), exist_ok=True)
            log.clear()
            state.update(step=0, steps=CLAUDE_STEPS, root=str(root).replace("\\", "/"))
            env = base_env(home)
            env.update(ANTHROPIC_BASE_URL=url, ANTHROPIC_API_KEY="fixture-only",
                       CLAUDE_CONFIG_DIR=os.path.join(home, ".claude"),
                       CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1",
                       DISABLE_TELEMETRY="1", DISABLE_ERROR_REPORTING="1")
            run("claude", [CLAUDE, "-p", "Do the scripted steps.", "--model", "claude-opus-5-5",
                           "--permission-mode", "bypassPermissions"], env, str(root))
            results_of("claude")
    if WHICH in ("codex", "both"):
        with tempfile.TemporaryDirectory(prefix="parity-home-") as home, \
                tempfile.TemporaryDirectory(prefix="parity-project-") as project:
            root = Path(project).resolve()
            project_files(root)
            log.clear()
            state.update(step=0, steps=CODEX_STEPS, root=str(root), session="")
            env = base_env(home)
            env.update(CODEX_HOME=os.path.join(home, ".codex"), PARITY_FIXTURE_TOKEN="fixture-only")
            os.makedirs(env["CODEX_HOME"], exist_ok=True)
            settings = {
                "model": "gpt-5.5", "model_provider": "parity",
                "model_providers.parity.name": "Parity loopback",
                "model_providers.parity.base_url": url + "/v1",
                "model_providers.parity.env_key": "PARITY_FIXTURE_TOKEN",
                "model_providers.parity.wire_api": "responses",
                "model_providers.parity.requires_openai_auth": False,
                "model_providers.parity.supports_websockets": False,
                "analytics.enabled": False,
            }
            command = [CODEX, "exec", "--skip-git-repo-check", "--sandbox", "danger-full-access"]
            for key, value in settings.items():
                command += ["-c", f"{key}={json.dumps(value)}"]
            run("codex", command + ["Do the scripted steps."], env, str(root))
            results_of("codex")
    server.shutdown()
    server.server_close()


if __name__ == '__main__':
    main()
