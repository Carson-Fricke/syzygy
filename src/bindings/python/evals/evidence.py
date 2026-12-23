"""Append-only evidence and reproducible binding identities, never credentials."""

import hashlib
import inspect
import json
import os
from collections.abc import Mapping
from dataclasses import fields, is_dataclass
from pathlib import Path
from typing import Any

MODEL_USAGE_JOURNAL = "model_usage.jsonl"


def describe(value: Any) -> Any:
    if is_dataclass(value) and not isinstance(value, type):
        return {
            item.name: describe(getattr(value, item.name)) for item in fields(value)
        }
    if callable(value):
        target = value if hasattr(value, "__qualname__") else type(value)
        try:
            path = inspect.getsourcefile(target)
        except TypeError:
            path = None
        return {
            "callable": f"{target.__module__}:{target.__qualname__}",
            "source_sha256": hashlib.sha256(Path(path).read_bytes()).hexdigest()
            if path and Path(path).is_file()
            else None,
        }
    if isinstance(value, Mapping):
        return {str(key): describe(item) for key, item in value.items()}
    if isinstance(value, (tuple, list)):
        return [describe(item) for item in value]
    return value


def digest(value: Any) -> str:
    return hashlib.sha256(
        json.dumps(describe(value), sort_keys=True, allow_nan=False).encode()
    ).hexdigest()


def write_json(path: Path, value: Any) -> None:
    # Publish complete receipts without overwriting a prior writer.
    import tempfile

    with tempfile.NamedTemporaryFile(
        dir=path.parent, mode="w", encoding="utf-8", delete=False
    ) as stream:
        temp = Path(stream.name)
        try:
            json.dump(
                describe(value), stream, ensure_ascii=True, allow_nan=False, indent=2
            )
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
            stream.close()
            os.link(temp, path)
        finally:
            stream.close()
            temp.unlink(missing_ok=True)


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
    def __init__(self, path: Path):
        self.path = path
        self.events: list[dict[str, Any]] = []

    def record(self, event: str, **data) -> None:
        row = {"index": len(self.events), "event": event, **describe(data)}
        self.events.append(row)
        with self.path.open("a", encoding="utf-8", newline="\n") as stream:
            stream.write(json.dumps(row, ensure_ascii=True, allow_nan=False) + "\n")
            stream.flush()
            os.fsync(stream.fileno())
