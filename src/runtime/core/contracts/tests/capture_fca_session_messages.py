"""Capture FCA's stored session-message JSON and its validation wording.

Run once from an FCA checkout whose message classes are still FCA's own,
before they were backed by Syzygy's `session` module:

    uv run python <this file> > fca_session_messages.json

The fixture is frozen. Regenerating it from an FCA that already uses Syzygy's
messages would only compare Syzygy with itself.
"""

import json
import sys

from thesis_runtime._native import (
    MessageContent,
    SessionMessage,
    ToolCorrelation,
    ToolRequest,
)


def stored(message: SessionMessage) -> str:
    # FCA stores `as_dict()` as JSON; key order is part of the shape.
    return json.dumps(message.as_dict(), ensure_ascii=False, separators=(",", ":"))


VALID = [
    SessionMessage(
        "turn-1", "incoming", MessageContent("Read the notes.", "operator"), 3
    ),
    SessionMessage("system", "instruction", MessageContent("Be brief.", "system")),
    SessionMessage(
        "reply-1",
        "outgoing",
        MessageContent(
            "",
            "agent",
            requests=(
                ToolRequest("call-1", "read", '{"path":"notes.md"}'),
                ToolRequest("call-2", "list"),
            ),
        ),
        4,
    ),
    SessionMessage(
        "result:call-1",
        "incoming",
        MessageContent(
            "notes",
            "tool",
            ToolCorrelation("reply-1", "call-1", "read"),
            {
                "ok": True,
                "zeta": None,
                "alpha": [1, 2.5, -0.0, 10**30, 1e16, 1.5e-7, "text"],
                "nested": {"kind": "receipt", "unicode": "é 🧠", "empty": {}},
            },
        ),
        5,
    ),
    SessionMessage(
        "note-1",
        "incoming",
        MessageContent("line one\nline two\t ", "notification", result={}),
        2**53 + 1,
    ),
]

# Each case names the constructor arguments and the error FCA raises.
INVALID = [
    ("message", ["  ", "incoming", ["text", "operator"]]),
    ("message", ["\x1c\x1f", "incoming", ["text", "operator"]]),
    ("message", ["id", "sideways", ["text", "operator"]]),
    ("message", ["id", "incoming", ["", "agent", None, None, [["c", "read", ""]]]]),
    ("message", ["id", "instruction", ["", "agent", None, None, [["c", "read", ""]]]]),
    ("message", ["id", "outgoing", ["", "tool", ["m", "c", "read"]]]),
    ("message", ["id", "instruction", ["", "tool", ["m", "c", "read"]]]),
    ("content", ["text", " 　"]),
    ("request", ["", "read", ""]),
    ("request", ["call", " ", ""]),
    ("correlation", ["\t", "call", "read"]),
    ("correlation", ["message", "", "read"]),
    ("correlation", ["message", "call", "\n"]),
]


def build(kind: str, arguments: list) -> object:
    if kind == "request":
        return ToolRequest(*arguments)
    if kind == "correlation":
        return ToolCorrelation(*arguments)
    if kind == "content":
        text, source, *rest = arguments
        correlation = rest[0] if rest else None
        result = rest[1] if len(rest) > 1 else None
        requests = rest[2] if len(rest) > 2 else ()
        return MessageContent(
            text,
            source,
            build("correlation", correlation) if correlation else None,
            result,
            tuple(build("request", request) for request in requests),
        )
    message_id, direction, content = arguments
    return SessionMessage(message_id, direction, build("content", content))


def rejection(kind: str, arguments: list) -> str:
    try:
        build(kind, arguments)
    except ValueError as error:
        return str(error)
    raise AssertionError(f"FCA accepted {kind} {arguments!r}")


# Stored JSON FCA's decoder rejects for its structure, not a rule.
MALFORMED = [
    {"message_id": "id", "direction": "incoming", "content": {"text": "t"}},
    {
        "message_id": "id",
        "direction": "incoming",
        "content": {"text": "t", "source": "operator", "extra": 1},
    },
    {
        "message_id": "id",
        "direction": "incoming",
        "content": {"text": "t", "source": "operator"},
        "seq": 1,
    },
    {
        "message_id": "id",
        "direction": "incoming",
        "content": {"text": "t", "source": "operator"},
        "position": -1,
    },
    {
        "message_id": "id",
        "direction": "outgoing",
        "content": {
            "text": "",
            "source": "agent",
            "requests": [{"id": "c", "name": "read", "kind": "function"}],
        },
    },
    {
        "message_id": "id",
        "direction": "incoming",
        "content": {"text": "t", "source": "tool", "result": ["not", "a", "map"]},
    },
]


def malformed(value: dict) -> dict:
    try:
        SessionMessage.from_dict(value)
    except ValueError:
        return value
    raise AssertionError(f"FCA accepted {value!r}")


sys.stdout.reconfigure(encoding="utf-8", newline="\n")
json.dump(
    {
        "stored": [stored(message) for message in VALID],
        "rejected": [
            {"kind": kind, "arguments": arguments, "error": rejection(kind, arguments)}
            for kind, arguments in INVALID
        ],
        "malformed": [malformed(value) for value in MALFORMED],
    },
    sys.stdout,
    ensure_ascii=False,
    indent=1,
)
sys.stdout.write("\n")
