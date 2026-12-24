"""Capture sanitized complete Codex App Server exchanges using only loopback."""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
from http.server import ThreadingHTTPServer
from pathlib import Path

from capture_results import Handler, base_env, log, state, responses

sys.path.insert(
    0,
    str(
        Path(__file__).resolve().parents[2] / "runtime/adapters/openai-responses/tests"
    ),
)
from capture_codex import exchange

CODEX = shutil.which("codex")
VERSION = "0.180.0-alpha.5"
assert (
    subprocess.check_output([CODEX, "--version"], text=True).strip()
    == "codex-cli " + VERSION
)
OUT = Path(__file__).parent / "fixtures" / ("codex-" + VERSION)
OUT.mkdir(exist_ok=True)


class TeamHandler(Handler):
    actions = iter(
        [
            (
                "spawn_agent",
                dict(task_name="helper", message="please count", fork_turns="none"),
            ),
            ("list_agents", {}),
            ("wait_agent", dict(timeout_ms=10000)),
            ("followup_task", dict(target="helper", message="verify")),
            ("wait_agent", dict(timeout_ms=10000)),
        ]
    )

    def codex_reply(self, body):
        seq = str(len(log))
        child = body["input"][-1].get("recipient") == "/root/helper"
        action = None if child else next(self.actions, None)
        if action:
            name, args = action
            return responses(
                {
                    "type": "function_call",
                    "namespace": "collaboration",
                    "name": name,
                    "id": "fc_" + seq,
                    "call_id": "call_" + seq,
                    "arguments": json.dumps(args),
                    "status": "completed",
                }
            )
        return responses(
            {
                "type": "message",
                "role": "assistant",
                "id": "msg_" + seq,
                "status": "completed",
                "content": [
                    {
                        "type": "output_text",
                        "text": "Child report" if child else "Done.",
                        "annotations": [],
                    }
                ],
            }
        )


with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}"
    for model, team in [
        ("gpt-5.5", False),
        ("gpt-6.3-astra", False),
        ("gpt-6.3-astra", True),
    ]:
        server.RequestHandlerClass = TeamHandler if team else Handler
        with tempfile.TemporaryDirectory(
            prefix="syzygy-probe-", ignore_cleanup_errors=True
        ) as home:
            root = Path(home) / "testrepo"
            work = root / "sub"
            work.mkdir(parents=True)
            (root / ".git").mkdir()
            (root / "AGENTS.md").write_text("ROOT_GUIDANCE")
            (work / "AGENTS.md").write_text("LOCAL_GUIDANCE")
            (work / "AGENTS.override.md").write_text("OVERRIDE_GUIDANCE")
            skill = root / ".agents" / "skills" / "probe-rule"
            skill.mkdir(parents=True)
            (skill / "SKILL.md").write_text(
                "---\nname: probe-rule\ndescription: Explain a probe.\n---\nA probe\n"
            )
            env = base_env(home)
            env.update(
                CODEX_HOME=os.path.join(home, ".codex"),
                PARITY_FIXTURE_TOKEN="fixture-only",
                NO_PROXY="127.0.0.1",
                HTTPS_PROXY="http://127.0.0.1:1",
                HTTP_PROXY="http://127.0.0.1:1",
            )
            Path(env["CODEX_HOME"]).mkdir()
            (Path(env["CODEX_HOME"]) / "AGENTS.md").write_text("GLOBAL_GUIDANCE")
            log.clear()
            state.update(
                step=0,
                steps=[]
                if model == "gpt-5.5"
                else [("exec", 'text("first");text("second");')],
                root=str(root),
                session="",
            )
            settings = {
                "model": model,
                "model_provider": "parity",
                "model_providers.parity.name": "Parity loopback",
                "model_providers.parity.base_url": url + "/v1",
                "model_providers.parity.env_key": "PARITY_FIXTURE_TOKEN",
                "model_providers.parity.wire_api": "responses",
                "model_providers.parity.requires_openai_auth": False,
                "model_providers.parity.supports_websockets": False,
                "analytics.enabled": False,
                "projects." + json.dumps(str(root)) + ".trust_level": "trusted",
            }
            command = [CODEX, "app-server", "--listen", "stdio://"]
            for key, value in settings.items():
                command += ["-c", f"{key}={json.dumps(value)}"]
            with subprocess.Popen(
                command,
                cwd=str(work),
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                encoding="utf-8",
            ) as proc:
                try:
                    exchange(proc, str(work), model, [], not team)
                finally:
                    proc.kill()
            bodies = [e["body"] for e in log if "body" in e and "input" in e["body"]]
            assert len(bodies) >= 2
            for body in bodies:
                body.pop("client_metadata", None)
                body.pop("prompt_cache_key", None)
                for item in body["input"]:
                    item.pop("id", None)
            if team:
                # The opening catalog is in the model capture. Keep the interleaved
                # mailbox and calls once, in first-seen order.
                unique = {}
                for body in bodies:
                    for item in body["input"]:
                        if item["type"] in (
                            "function_call",
                            "function_call_output",
                            "agent_message",
                        ):
                            unique.setdefault(json.dumps(item), item)
                bodies = list(unique.values())
                assert sum(i["type"] == "agent_message" for i in bodies) >= 3
                model = "collaboration"
            raw = json.dumps(bodies, indent=2, ensure_ascii=False)
            for path in (home, home.replace(chr(92), "/")):
                raw = raw.replace(json.dumps(path)[1:-1], "{home}")
            raw = re.sub(
                r"<current_date>.*?</current_date>",
                "<current_date>{date}</current_date>",
                raw,
            )
            raw = re.sub(
                r"<timezone>.*?</timezone>", "<timezone>{timezone}</timezone>", raw
            )
            raw = re.sub(r"Wall time [0-9.]+ seconds", "Wall time 0.0 seconds", raw)
            assert "Users" + chr(92) * 2 not in raw
            (OUT / (model + ".json")).write_text(raw + "\n", encoding="utf-8")
    server.shutdown()
