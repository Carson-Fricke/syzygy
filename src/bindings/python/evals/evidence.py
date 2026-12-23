"""Append-only evidence and reproducible binding identities, never credentials."""

import functools
import hashlib
import inspect
import json
import marshal
from collections.abc import Mapping
from dataclasses import fields, is_dataclass
from pathlib import Path
from typing import Any

from . import publish

MODEL_USAGE_JOURNAL = "model_usage.jsonl"


def describe(value: Any) -> Any:
    if callable(value):
        return fingerprint(value)
    if is_dataclass(value) and not isinstance(value, type):
        return {
            item.name: describe(getattr(value, item.name)) for item in fields(value)
        }
    if isinstance(value, bytes):
        return {"bytes_sha256": hashlib.sha256(value).hexdigest()}
    if isinstance(value, Path):
        return {
            "path": str(value),
            "sha256": hashlib.sha256(value.read_bytes()).hexdigest()
            if value.is_file()
            else None,
        }
    if isinstance(value, (set, frozenset)):
        return sorted(map(describe, value), key=str)
    if isinstance(value, Mapping):
        return {str(key): describe(item) for key, item in value.items()}
    if isinstance(value, (tuple, list)):
        return [describe(item) for item in value]
    return value


def digest(value: Any) -> str:
    return hashlib.sha256(
        json.dumps(
            describe(value),
            sort_keys=True,
            allow_nan=False,
            default=lambda obj: describe(_state(obj)),
        ).encode()
    ).hexdigest()


def _state(value):
    if isinstance(value, type):
        return fingerprint(value)
    state = dict(vars(value)) if hasattr(value, "__dict__") else {}
    for cls in type(value).__mro__:
        slots = vars(cls).get("__slots__", ())
        for slot in (slots,) if isinstance(slots, str) else slots:
            if slot not in ("__weakref__", "__dict__") and hasattr(value, slot):
                state[slot] = getattr(value, slot)
    if (
        not state
        and not hasattr(value, "__dict__")
        and not hasattr(type(value), "__slots__")
    ):
        raise ValueError(
            "opaque callable state, provide an explicit dependency adapter"
        )
    return [type(value).__module__, type(value).__qualname__, state]


def fingerprint(value):
    """Keep captured values out of evidence. Unknown dependencies fail closed."""
    if isinstance(value, functools.partial):
        return {
            "partial": fingerprint(value.func),
            "bound": digest([value.args, value.keywords]),
        }
    receiver = None
    if inspect.ismethod(value):
        receiver = _state(value.__self__)
        value = value.__func__
    elif not (inspect.isroutine(value) or isinstance(value, type)):
        receiver = _state(value)
        value = type(value)
    name = f"{value.__module__}:{value.__qualname__}"
    try:
        path = inspect.getsourcefile(value)
    except TypeError:
        path = None
    code = getattr(value, "__code__", None)
    if not code and not path and value.__module__ != "builtins":
        raise ValueError(f"cannot identify callable {name}")
    if (
        inspect.isbuiltin(value)
        and getattr(value, "__self__", None) is not None
        and not inspect.ismodule(value.__self__)
    ):
        receiver = value.__self__
    captured = [
        cell.cell_contents for cell in getattr(value, "__closure__", None) or ()
    ]
    return {
        "callable": name,
        "source_sha256": hashlib.sha256(Path(path).read_bytes()).hexdigest()
        if path and Path(path).is_file()
        else None,
        # Version 2 does not encode transient CPython reference sharing.
        "code_sha256": hashlib.sha256(marshal.dumps(code, 2)).hexdigest()
        if code
        else None,
        "bound_sha256": digest(
            [
                receiver,
                captured,
                getattr(value, "__defaults__", None),
                getattr(value, "__kwdefaults__", None),
            ]
        ),
    }


def write_json(path: Path, value: Any) -> None:
    publish(
        path,
        (json.dumps(describe(value), allow_nan=False, indent=2) + "\n").encode(),
        False,
    )


def resource_metrics(directory: Path, elapsed_seconds: float) -> dict[str, float]:
    """Summarize retained provider usage, including after worker termination."""
    metrics: dict[str, float] = {
        "elapsed_seconds": round(elapsed_seconds, 3),
        "prompt_tokens": 0,
        "completion_tokens": 0,
        "model_calls_with_usage": 0,
    }
    path = directory / MODEL_USAGE_JOURNAL
    if path.is_file():
        with path.open(encoding="utf-8") as stream:
            for line in stream:
                if not line.endswith("\n"):
                    break  # The watchdog can stop a worker during its last write.
                usage = json.loads(line)["usage"]
                # The engine includes cached input and reasoning in these totals.
                metrics["prompt_tokens"] += usage.get("input_tokens", 0)
                metrics["completion_tokens"] += usage.get("output_tokens", 0)
                metrics["model_calls_with_usage"] += 1
    return metrics


class Journal:
    def __init__(self, path: Path, *, retain=True):
        self.path = path
        self.retain = retain
        self.index = 0
        self.events: list[dict[str, Any]] = []

    def record(self, event: str, **data) -> None:
        row = {"index": self.index, "event": event, **describe(data)}
        publish(self.path, (json.dumps(row, allow_nan=False) + "\n").encode(), True)
        self.index += 1
        if self.retain:
            self.events.append(row)
