"""Run composed targets with shared budgets; domain execution stays in adapters."""

from collections import deque
from dataclasses import dataclass, field, replace
from pathlib import Path
from time import monotonic
from typing import Any

from . import drive
from .bindings import Bindings, merge
from .contracts import Case, Controls, Grade, Limits, Observation, Variant
from .evidence import Journal, describe, digest, resource_metrics, write_json


class BudgetExhausted(BaseException):
    """Runner cancellation, deliberately not a recoverable provider/tool fault."""


class Budget:
    def __init__(self, limits):
        self.limits, self.started = limits, monotonic()
        self.counts = {"model_calls": 0, "tool_calls": 0, "steps": 0}
        self.reason = None

    def check(self):
        if monotonic() - self.started >= self.limits.seconds:
            self.reason = self.reason or "wall_time"
        if self.reason:
            raise BudgetExhausted(f"evaluation budget exhausted: {self.reason}")

    def charge(self, kind):
        self.check()
        limit = getattr(self.limits, kind)
        if limit is not None and self.counts[kind] >= limit:
            self.reason = kind
            self.check()
        self.counts[kind] += 1


@dataclass
class RunContext:
    directory: Path
    variant: Variant
    seed: int
    limits: Limits
    journal: Journal
    budget: Budget
    bindings: Bindings
    provider: Any = None
    checkpoint: Any = None
    _pending: deque = field(default_factory=deque)
    journals: dict[str, Journal] = field(default_factory=dict)

    def schedule(self, action):
        self._pending.append(action)

    def schedule_next(self, action):
        self._pending.appendleft(action)

    def has_pending(self):
        return bool(self._pending)

    def grader(self):
        # Separate queue and bindings. Preserve the trial deadline and metering.
        journal = self.journal_for("grading.jsonl")
        return replace(
            self,
            _pending=deque(),
            checkpoint=None,
            journal=journal,
            variant=Variant(),
            bindings=Bindings(
                Controls(), self.bindings.surfaces, journal, self.bindings.case
            ),
        )

    def step(self, target, record):
        if not self._pending:
            return False
        self.budget.charge("steps")
        self._pending.popleft()()
        if record:
            self.journal.record("checkpoint", outcome=target.snapshot())
        return True

    def drive(self, target, *, record=False):
        return drive(self, target, record)

    def journal_for(self, name):
        if name not in self.journals:
            self.journals[name] = Journal(self.directory / name)
        return self.journals[name]


def evaluate(
    case: Case,
    *,
    destination: Path,
    variant: Variant | None = None,
    controls: Controls | None = None,
    provider=None,
    limits: Limits | None = None,
    seed: int = 0,
    replica: int = 0,
    checkpoint=None,
):
    if type(seed) is not int or seed < 0:
        raise ValueError("seed must be nonnegative")
    variant, limits = variant or Variant(), limits or case.limits
    destination.mkdir(parents=True, exist_ok=True)
    if any(destination.iterdir()):
        raise ValueError("evaluation destination already contains evidence")
    journal = Journal(destination / "events.jsonl")
    bindings = Bindings(
        merge(controls or Controls(), variant.controls),
        case.surfaces,
        journal,
        case.name,
    )
    identity = {
        "replica": replica,
        "mode": "checkpoint" if checkpoint else "full",
        "checkpoint": checkpoint.digest if checkpoint else None,
    }
    manifest = {
        **identity,
        "case": case.name,
        "description": case.description,
        "variant": variant,
        "controls": bindings.controls,
        "surfaces": case.surfaces,
        "limits": limits,
        "seed": seed,
        "provenance": case.provenance,
        "sources": [describe(fn) for fn in (case.arrange, case.build, case.score)],
    }
    manifest["sha256"] = digest(manifest)
    write_json(destination / "manifest.json", manifest)
    context = RunContext(
        destination,
        variant,
        seed,
        limits,
        journal,
        Budget(limits),
        bindings,
        provider,
        checkpoint,
    )
    if checkpoint is not None:
        # Charge the shared prefix against limits. Report its physical cost once
        # in the checkpoint receipt and only new work in each trial.
        context.budget.counts.update(checkpoint.receipt["counts"])
        context.budget.started -= checkpoint.receipt["elapsed"]
    started = monotonic()
    target, environment, outcome, faults, grade = (
        None,
        None,
        {},
        [],
        Grade({"execution_finished": False}),
    )
    status = "incomplete"
    variant_controls = (
        *variant.controls.prompts,
        *variant.controls.tools,
        *variant.controls.services,
    )
    applicable = not variant_controls or any(
        item.case in (None, case.name) for item in variant_controls
    )
    try:
        if applicable:
            context.budget.check()
            environment = case.arrange(context)
            target = case.build(context, environment)
            finished = context.drive(target, record=True)
            context.budget.check()
            outcome = target.snapshot()
            status = "completed" if finished else "incomplete"
            grade = case.score(Observation(outcome, tuple(journal.events)), environment)
            if not isinstance(grade, Grade):
                raise TypeError("scorer must return Grade")
            context.budget.check()
        else:
            status = "not_applicable"
    except (Exception, BudgetExhausted) as error:
        faults.append(f"{type(error).__name__}: {error}")
        status = "incomplete" if context.budget.reason else "error"
    finally:
        if target:
            try:
                outcome = target.snapshot()
            except Exception as error:
                faults.append(f"snapshot: {error}")
                status = "error"
            try:
                target.close()
            except Exception as error:
                faults.append(f"cleanup: {error}")
                status = "error"
    rows = bindings.report()
    variant_ids = {
        kind + ":" + digest(item)
        for kind, values in (
            ("prompt", variant.controls.prompts),
            ("tool", variant.controls.tools),
            ("service", variant.controls.services),
        )
        for item in values
    }
    active = [
        item for item in rows if item["identity"] in variant_ids and item["active"]
    ]
    exercised = all(item["uses"] > 0 for item in active) and (
        not variant_ids or bool(active)
    )
    result = {
        **identity,
        "case": case.name,
        "variant": variant.name,
        "seed": seed,
        "manifest_sha256": manifest["sha256"],
        "status": status,
        "termination": context.budget.reason
        or ("target_finished" if status == "completed" else "no_completion"),
        "checks": dict(grade.checks),
        "metrics": {
            **grade.metrics,
            **resource_metrics(destination, monotonic() - started),
        },
        "findings": grade.findings,
        "passed": status == "completed" and all(grade.checks.values()) and exercised,
        "variant_exercised": exercised,
        "variant_applicable": applicable,
        "counts": {
            k: v - (checkpoint.receipt["counts"][k] if checkpoint else 0)
            for k, v in context.budget.counts.items()
        },
        "outcome": outcome,
        "bindings": rows,
        "faults": faults,
    }
    write_json(destination / "result.json", result)
    return result
