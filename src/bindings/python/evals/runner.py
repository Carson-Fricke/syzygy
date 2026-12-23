"""Run composed targets with shared budgets; domain execution stays in adapters."""

from collections import deque
from copy import deepcopy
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
    def __init__(self, limits, prefix=None):
        from . import Meter

        self.started = monotonic()
        prefix = prefix or {}
        counts = prefix.get("counts", {"model_calls": 0, "tool_calls": 0, "steps": 0})
        self.meter = Meter(
            limits.seconds - prefix.get("elapsed", 0),
            {k: getattr(limits, k) for k in counts if getattr(limits, k) is not None},
            counts,
        )

    @property
    def counts(self):
        return self.meter.counts

    @property
    def reason(self):
        return self.meter.reason

    def check(self):
        if reason := self.meter.check():
            raise BudgetExhausted(f"evaluation budget exhausted: {reason}")

    def charge(self, kind):
        if reason := self.meter.charge(kind):
            raise BudgetExhausted(f"evaluation budget exhausted: {reason}")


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
    judge: Any = None
    replica: int = 0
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
        directory = self.directory / "grading"
        directory.mkdir(exist_ok=True)
        journal = self.journal_for("grading/events.jsonl")
        return replace(
            self,
            _pending=deque(),
            directory=directory,
            journals={},
            provider=self.judge() if self.judge else self.provider,
            judge=None,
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
            self.journal.record("step", step=self.budget.counts["steps"])
        return True

    def before_phase(self, target, engine, run, phase, attempt=1):
        if engine.before_phase(run, phase, attempt):
            return
        target.start()
        while not engine.before_phase(run, phase, attempt):
            if target.finished() or not self.step(target, False):
                raise ValueError(f"workflow did not reach {phase} attempt {attempt}")

    def drive(self, target, *, record=False):
        return drive(self, target, record)

    def journal_for(self, name):
        if name not in self.journals:
            self.journals[name] = Journal(self.directory / name, retain=False)
        return self.journals[name]


def evaluate(
    case: Case,
    *,
    destination: Path,
    variant=None,
    controls=None,
    provider=None,
    limits=None,
    seed=0,
    replica=0,
    judge=None,
):
    """Standalone full trial. Only Study admits checkpoint trials."""
    return _evaluate(
        case,
        destination=destination,
        variant=variant,
        controls=controls,
        provider=provider,
        limits=limits,
        seed=seed,
        replica=replica,
        judge=judge,
    )


def _evaluate(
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
    study=None,
    candidate_id=None,
    judge=None,
):
    if type(seed) is not int or seed < 0:
        raise ValueError("seed must be nonnegative")
    variant, limits = variant or Variant(), limits or case.limits
    destination.mkdir(parents=True, exist_ok=True)
    if any(
        p.name not in {"reconciliation.json", "request.json", "worker.log"}
        for p in destination.iterdir()
    ):
        raise ValueError("evaluation destination already contains evidence")
    journal = Journal(destination / "events.jsonl")
    bindings = Bindings(
        merge(controls or Controls(), variant.controls),
        case.surfaces,
        journal,
        case.name,
    )
    identity = {
        "study": study,
        "candidate_id": candidate_id,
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
        Budget(limits, checkpoint.receipt if checkpoint else None),
        bindings,
        provider,
        checkpoint,
        judge,
        replica,
    )
    captured = False
    grade_started = None
    target_counts = None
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
            observation = target.snapshot()
            captured = True
            outcome = deepcopy(observation)
            target_counts = context.budget.counts
            grade_started = monotonic()
            status = "completed" if finished else "incomplete"
            grade = case.score(
                Observation(observation, tuple(journal.events)), environment
            )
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
                if not captured:
                    outcome = target.snapshot()
            except Exception as error:
                faults.append(f"snapshot: {error}")
                status = "error"
            try:
                target.close()
            except Exception as error:
                faults.append(f"cleanup: {error}")
                status = "error"
    ended = monotonic()
    target_counts = target_counts or context.budget.counts
    rows = bindings.report()
    variant_ids = {
        kind + ":" + bindings.identities[id(item)]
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
            **resource_metrics(destination, (grade_started or ended) - started),
        },
        "findings": grade.findings,
        "passed": status == "completed" and all(grade.checks.values()) and exercised,
        "variant_exercised": exercised,
        "variant_applicable": applicable,
        "counts": {
            k: v - (checkpoint.receipt["counts"][k] if checkpoint else 0)
            for k, v in target_counts.items()
        },
        "grading_counts": {
            k: v - target_counts[k] for k, v in context.budget.counts.items()
        },
        "grading_metrics": resource_metrics(
            destination / "grading", ended - (grade_started or ended)
        ),
        "outcome": outcome,
        "bindings": rows,
        "faults": faults,
    }
    write_json(destination / "result.json", result)
    return result
