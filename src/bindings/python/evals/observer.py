"""Incremental metering of one engine execution tree, keyed by conversation."""

import json
import threading

from .evidence import MODEL_USAGE_JOURNAL

# Failures the engine answers a call with before any handler runs.
REFUSALS = frozenset({"invalid_arguments", "unknown_tool", "denied"})


def call_arguments(text: str) -> object:
    try:
        arguments = json.loads(text)
    except ValueError:
        return text
    return arguments if isinstance(arguments, dict) else text


class Observer:
    def __init__(
        self, context, engine, root, invocation, conversation_scope, *, restored=False
    ):
        self.context, self.engine, self.root = context, engine, root
        self.invocation, self.conversation_scope = invocation, conversation_scope
        self.invocations = {}
        self.calls = []
        self.invocation_journal = context.journal_for("invocations.jsonl")
        self.usage_journal = context.journal_for(MODEL_USAGE_JOURNAL)
        self._lock = threading.RLock()
        self._positions: dict[str, int] = {}
        if restored:
            for event in engine.trial_events(self.root, {}):
                self._positions[event["conversation"]] = event["position"]
        self._starts: dict[tuple[str, str], tuple[int, dict]] = {}
        self._requests: dict[tuple[str, str], tuple[str, str, str]] = {}
        self._dispatched: set[tuple[str, str]] = set()
        self._started = 0
        self._charged = 0

    def before_request(self):
        """Charge the next model request to the shared budget. A charge no
        request used yet (the turn compacted or noticed first) covers the
        next one, so each request is charged once."""
        with self._lock:
            self.record()
            if self._started >= self._charged:
                self.context.budget.charge("model_calls")
                self._charged += 1

    def dispatched(self, conversation, call_id):
        with self._lock:
            if call_id is not None:
                self._dispatched.add((conversation, call_id))

    def observed(self, call):
        with self._lock:
            self.calls.append(call)

    def record(self):
        """Journal what landed since the last look: each model request's
        audit when its state changes, the usage a finished request reported,
        and each call the engine refused before any handler ran."""
        with self._lock:
            engine = self.engine
            for event in engine.trial_events(self.root, self._positions):
                conversation = event["conversation"]
                detail = event["detail"]
                kind = event["type"]
                if kind in ("request_started", "request_ended"):
                    key = (conversation, detail["invocation"])
                    if kind == "request_started":
                        if detail.get("request") is None:
                            # A large audit is stored beside the event.
                            audit = engine.request_audit(*key)
                            if audit is not None:
                                detail["request"] = audit
                        self._starts[key] = (event["position"], detail)
                        self._started += 1
                        end = None
                    else:
                        end = detail
                        if detail.get("usage") is not None:
                            self.usage_journal.record(
                                "model_usage",
                                chat_id=self.root,
                                conversation_id=conversation,
                                invocation=detail["invocation"],
                                outcome=detail["outcome"],
                                usage=detail["usage"],
                            )
                    position, start = self._starts[key]
                    row = self.invocation(conversation, position, start, end)
                    self.invocations[key] = row
                    self.invocation_journal.record("invocation", **row)
                    if end is not None:
                        del self._starts[key]
                elif kind == "reply":
                    for call in detail["calls"]:
                        self._requests[conversation, call["id"]] = (
                            conversation,
                            call["name"],
                            call["arguments"],
                        )
                elif kind == "call_result":
                    self._refused(conversation, detail)
                self._positions[conversation] = event["position"]

    def _refused(self, conversation, result):
        """Journal a call result the engine refused before any handler ran."""
        call_id = result["call_id"]
        failure = result["failure"] or {}
        if (
            (conversation, call_id) in self._requests
            and (conversation, call_id) not in self._dispatched
            and failure.get("kind") in REFUSALS
        ):
            self._dispatched.add((conversation, call_id))
            owner, name, arguments = self._requests[conversation, call_id]
            call = {
                "name": name,
                "arguments": call_arguments(arguments),
                "scope": self.conversation_scope(owner),
                "actor": owner,
                "result": {
                    "ok": False,
                    "structured": {},
                    "text": result["message"]["message"].content.text,
                    "failure": failure,
                },
            }
            self.calls.append(call)
            self.context.journal.record("tool_refused", **call)
