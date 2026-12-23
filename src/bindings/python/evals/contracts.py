"""Experiment declarations and three callable seams; no execution policy."""

from __future__ import annotations

import math
import re
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any


def identifier(value: str) -> None:
    if not isinstance(value, str) or not re.fullmatch(
        r"[A-Za-z0-9][A-Za-z0-9_.-]{0,95}", value
    ):
        raise ValueError("identifiers must be bounded portable path components")


@dataclass(frozen=True)
class Limits:
    """A worker watchdog and optional controls for budgeted experiments."""

    model_calls: int | None = None
    tool_calls: int | None = None
    steps: int | None = None
    output_tokens: int | None = None
    seconds: float = 3600

    def __post_init__(self):
        for name in ("model_calls", "tool_calls", "steps", "output_tokens"):
            value = getattr(self, name)
            if value is not None and (type(value) is not int or value < 1):
                raise ValueError(f"{name} must be a positive integer")
        if (
            type(self.seconds) not in (int, float)
            or not math.isfinite(self.seconds)
            or self.seconds <= 0
        ):
            raise ValueError("seconds must be positive and finite")


@dataclass(frozen=True)
class Scope:
    workflow: str | None = None
    phase: str | None = None
    agent: str | None = None

    def matches(self, actual: Scope) -> bool:
        return all(
            getattr(self, key) is None or getattr(self, key) == getattr(actual, key)
            for key in ("workflow", "phase", "agent")
        )


@dataclass(frozen=True)
class PromptOverride:
    slot: str
    text: str
    case: str | None = None


@dataclass(frozen=True)
class ToolOverride:
    name: str
    handler: Callable[..., Any] | None = None
    scope: Scope = field(default_factory=Scope)
    when: Callable[..., bool] | None = None
    description: str | None = None
    case: str | None = None


@dataclass(frozen=True)
class ServiceOverride:
    name: str
    factory: Callable[..., Any]
    configuration: Mapping[str, Any] = field(default_factory=dict)
    case: str | None = None


@dataclass(frozen=True)
class Controls:
    prompts: tuple[PromptOverride, ...] = ()
    tools: tuple[ToolOverride, ...] = ()
    services: tuple[ServiceOverride, ...] = ()


@dataclass(frozen=True)
class Variant:
    name: str = "baseline"
    model: str = ""
    controls: Controls = field(default_factory=Controls)
    settings: Mapping[str, Any] = field(default_factory=dict)

    def __post_init__(self):
        identifier(self.name)


@dataclass(frozen=True)
class Surfaces:
    prompts: tuple[str, ...] = ()
    tools: tuple[str, ...] = ()
    services: tuple[str, ...] = ()
    phases: tuple[str, ...] = ()
    workflows: tuple[str, ...] = ()


@dataclass
class RunningTarget:
    """Suite composition owns lifecycle and outcomes; the runner owns limits."""

    start: Callable[[], None]
    finished: Callable[[], bool]
    snapshot: Callable[[], Mapping[str, Any]]
    close: Callable[[], None] = lambda: None


@dataclass(frozen=True)
class Observation:
    outcome: Mapping[str, Any]
    events: tuple[Mapping[str, Any], ...]


@dataclass(frozen=True)
class Grade:
    checks: Mapping[str, bool]
    metrics: Mapping[str, float] = field(default_factory=dict)
    findings: tuple[Mapping[str, Any], ...] = ()

    def __post_init__(self):
        if not self.checks or any(
            type(value) is not bool for value in self.checks.values()
        ):
            raise ValueError("grades require nonempty boolean checks")
        if any(
            type(value) not in (float, int) or not math.isfinite(value)
            for value in self.metrics.values()
        ):
            raise ValueError("metrics must be finite numbers")


@dataclass(frozen=True)
class Case:
    name: str
    description: str
    arrange: Callable[..., Any]
    build: Callable[..., RunningTarget]
    score: Callable[[Observation, Any], Grade]
    surfaces: Surfaces = field(default_factory=Surfaces)
    limits: Limits = field(default_factory=Limits)
    provenance: Mapping[str, Any] = field(default_factory=dict)
    requires_model: bool = True
    capture: Callable[..., Any] | None = None
    incident: str | None = None
    held_out: bool = False

    def __post_init__(self):
        identifier(self.name)


@dataclass(frozen=True)
class Proposal:
    """The complete untrusted proposal surface."""

    name: str
    prompts: tuple[PromptOverride, ...]


@dataclass(frozen=True)
class Experiment:
    name: str
    cases: Sequence[Case]
    controls: Controls = field(default_factory=Controls)
    variants: tuple[Variant, ...] = field(default_factory=lambda: (Variant(),))

    def __post_init__(self):
        identifier(self.name)
        for values, label in ((self.cases, "case"), (self.variants, "variant")):
            names = [item.name for item in values]
            if not names or len(names) != len(set(names)):
                raise ValueError(f"{label} names must be nonempty and unique")
        names = {case.name for case in self.cases}
        for controls in (
            self.controls,
            *(variant.controls for variant in self.variants),
        ):
            for item in (*controls.prompts, *controls.tools, *controls.services):
                if item.case is not None and item.case not in names:
                    raise ValueError(f"unknown control case: {item.case}")
