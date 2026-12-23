"""One admission path for local targets, isolated workers and retained checkpoints."""

import hashlib
import json
import sys
from collections import defaultdict
from dataclasses import replace
from pathlib import Path

from . import Ledger, compare, plan
from . import proposal as check_proposal
from .bindings import Bindings, merge
from .checkpoint import Checkpoint, capture
from .contracts import Controls, Proposal, Variant
from .evidence import describe, digest, write_json
from .runner import _evaluate
from .workers import dispatch


def retain(path, value):
    try:
        write_json(path, value)
    except FileExistsError:
        if digest(json.loads(path.read_text(encoding="utf8"))) != digest(value):
            raise ValueError("retained evidence identity conflict") from None


def runtime_identity():
    host = sys.modules[__package__.rsplit(".", 1)[0]]
    path = getattr(host, "__file__", None)
    if path:
        with open(path, "rb") as binary:
            return hashlib.file_digest(binary, "sha256").hexdigest()
    # Statically linked hosts.
    with open(sys.executable, "rb") as binary:
        return hashlib.file_digest(binary, "sha256").hexdigest()


def footprint(paths):
    result = {}
    for path in paths:
        path = Path(path)
        with path.open("rb") as stream:
            result[str(path)] = hashlib.file_digest(stream, "sha256").hexdigest()
    return result


class Study:
    """Trusted declarations pin the providers, fixtures and allowed edits."""

    def __init__(
        self,
        experiment,
        directory,
        *,
        revision,
        provider=None,
        grader_provider=None,
        grader_model=None,
        dependencies=(),
        provider_revision=None,
        editable=(),
    ):
        if not revision:
            raise ValueError("pin the fixture, host and grader revision")
        self.experiment = experiment
        self.directory = Path(directory)
        self.provider = provider
        self.grader_provider = grader_provider or provider
        self.cases = {c.name: c for c in experiment.cases}
        self.variants = {v.name: v for v in experiment.variants}
        base = experiment.variants[0]
        self.baseline = base.name
        self.judge = Variant(model=grader_model or base.model, settings=base.settings)
        self.editable = frozenset(editable)
        self.dependencies = tuple(dependencies)
        self.provider_revision = provider_revision
        self.revision = revision
        self.runtime = runtime_identity()
        self.identity = self._identity()
        self.ledger = Ledger(self.directory, self.identity)
        self.ids = {name: digest(arm) for name, arm in self.variants.items()}

    def _identity(self):
        providers = self.provider_revision or [self.provider, self.grader_provider]
        return digest(
            [
                self.revision,
                self.runtime,
                self.experiment,
                self.judge,
                providers,
                sorted(self.editable),
                footprint(self.dependencies),
            ]
        )

    def _verify(self):
        if self.identity != self._identity() or self.ids != {
            k: digest(v) for k, v in self.variants.items()
        }:
            raise ValueError("study dependencies changed, start a new revision")

    def register(self, proposal: Proposal, *, parent, hypothesis):
        if type(proposal) is not Proposal or not proposal.prompts:
            raise ValueError("expected a prompt proposal")
        if parent not in self.variants or not hypothesis.strip():
            raise ValueError("a proposal needs a known parent and hypothesis")
        if proposal.name in self.variants:
            raise ValueError("candidate already registered")
        check_proposal(
            json.dumps(describe(proposal)),
            list(self.editable),
            {
                k: list(c.surfaces.prompts)
                for k, c in self.cases.items()
                if not c.held_out
            },
        )
        base = self.variants[parent]
        arm = replace(
            base,
            name=proposal.name,
            controls=merge(base.controls, Controls(prompts=tuple(proposal.prompts))),
        )
        retain(
            self.directory / f"candidate-{arm.name}.json",
            {"parent": parent, "hypothesis": hypothesis, "arm": arm},
        )
        self.variants[arm.name] = arm
        self.ids[arm.name] = digest(arm)
        return arm.name

    def _bindings(self, name, arm):
        return Bindings(
            merge(self.experiment.controls, self.variants[arm].controls),
            self.cases[name].surfaces,
            None,
            name,
        )

    def plan(self, *, cases=None, candidates=None, seed=0, repeat=1):
        cases = list(self.cases if cases is None else cases)
        candidates = list(self.variants if candidates is None else candidates)
        if set(cases) - self.cases.keys() or set(candidates) - self.variants.keys():
            raise ValueError("unknown study case or candidate")
        for name in cases:
            for arm in candidates:
                self._bindings(name, arm)
        return plan(cases, candidates, seed, repeat)

    def checkpoint(self, case, *, before, seed=0):
        self._verify()
        return capture(self, case, before=before, seed=seed)

    def _checkpoint(self, identity):
        if not identity["checkpoint"]:
            return None
        cut = self.checkpoint(
            identity["case"], before=identity["before"], seed=identity["seed"]
        )
        if cut.digest != identity["checkpoint"]:
            raise ValueError("checkpoint receipt mismatch")
        cut.validate(
            self.identity,
            identity["case"],
            identity["seed"],
            self.variants[identity["variant"]],
        )
        return cut

    def execute_worker(self, request):
        """Worker entry point for a trusted host which rebuilt this study."""
        self._verify()
        row = request["identity"]
        if (
            row["study"] != self.identity
            or row["candidate_id"] != self.ids[row["variant"]]
        ):
            raise ValueError("worker study mismatch")
        folder = Path(request["folder"])
        if folder.resolve().parent != self.directory.resolve():
            raise ValueError("worker directory mismatch")
        self._verify_plan(row["plan_id"], [row], partial=True)
        return self._execute(folder, row, self._checkpoint(row))

    def _execute(self, folder, row, cut):
        target = self.cases[row["case"]]
        arm = self.variants[row["variant"]]
        limits = target.limits
        return _evaluate(
            target,
            destination=folder,
            variant=arm,
            study=self.identity,
            candidate_id=row["candidate_id"],
            controls=self.experiment.controls,
            seed=row["seed"],
            replica=row["replica"],
            checkpoint=cut,
            provider=self.provider(arm, limits)
            if self.provider and target.requires_model
            else None,
            judge=lambda: (
                self.grader_provider(self.judge, limits)
                if self.grader_provider
                else None
            ),
        )

    def run(
        self,
        batch,
        *,
        checkpoint: Checkpoint | None = None,
        executor=None,
        reconcile=None,
    ):
        self._verify()
        trials = []
        for case, variant, seed, replica in batch:
            self._bindings(case, variant)
            if checkpoint is not None:
                checkpoint.validate(self.identity, case, seed, self.variants[variant])
            trials.append(dict(case=case, variant=variant, seed=seed, replica=replica))
        spec = dict(
            study=self.identity,
            baseline=self.baseline,
            trials=trials,
            checkpoint=checkpoint.digest if checkpoint else None,
            candidates={t["variant"]: self.ids[t["variant"]] for t in trials},
            held_out=sorted(
                {t["case"] for t in trials if self.cases[t["case"]].held_out}
            ),
            incidents={
                t["case"]: self.cases[t["case"]].incident or t["case"] for t in trials
            },
        )
        admission = self.ledger.admit(json.dumps(spec))
        plan_id, keys = admission.id, admission.keys
        if (
            checkpoint
            and self._checkpoint(
                {
                    **trials[0],
                    "checkpoint": checkpoint.digest,
                    "before": checkpoint.receipt["before"],
                }
            ).payload
            != checkpoint.payload
        ):
            raise ValueError("checkpoint is not the retained snapshot")

        def run_one(item, cancel):
            index, (trial, key) = item
            identity = dict(
                **trial,
                plan_id=plan_id,
                study=self.identity,
                candidate_id=self.ids[trial["variant"]],
                mode="checkpoint" if checkpoint else "full",
                checkpoint=spec["checkpoint"],
                before=checkpoint.receipt["before"] if checkpoint else None,
            )
            claim = admission.claim(index, (reconcile or {}).get(key))
            folder = Path(claim.path)
            if claim.reused:
                result = json.loads((folder / "result.json").read_text(encoding="utf8"))
            elif executor:
                result = executor.run(
                    folder, identity, self.cases[trial["case"]].limits.seconds, cancel
                )
            else:
                result = self._execute(folder, identity, checkpoint)
            admission.check(
                index,
                json.dumps(
                    {k: v for k, v in result.items() if k != "outcome"}, allow_nan=False
                ),
            )
            return dict(
                result,
                plan_id=plan_id,
                reused=claim.reused,
                key=key,
                attempt=folder.name,
            )

        yield from dispatch(
            enumerate(zip(trials, keys, strict=True)), run_one, executor
        )

    def _verify_plan(self, plan_id, results, partial=False):
        spec = json.loads(self.ledger.load(plan_id))
        if any(self.ids[name] != value for name, value in spec["candidates"].items()):
            raise ValueError("incompatible candidate")
        if partial:
            row = results[0]
            if spec["checkpoint"] != row["checkpoint"] or not any(
                all(row[k] == v for k, v in t.items()) for t in spec["trials"]
            ):
                raise ValueError("worker outside admitted plan")
        return spec

    def compare(self, results):
        results = list(results)
        plans = {row.get("plan_id") for row in results}
        if len(plans) != 1 or None in plans:
            raise ValueError("a single study plan is required")
        spec = self._verify_plan(plans.pop(), results)
        totals = defaultdict(lambda: dict(runs=0, passed=0, completed=0))
        compact = []
        for row in results:
            counts = totals[row["variant"]]
            counts["runs"] += 1
            counts["passed"] += int(row["passed"])
            counts["completed"] += int(row["status"] == "completed")
            compact.append({k: v for k, v in row.items() if k != "outcome"})
        paired = json.loads(
            compare(json.dumps(compact, allow_nan=False), json.dumps(spec))
        )
        return dict(
            results=compact, baseline=self.baseline, totals=dict(totals), **paired
        )

    def export(self, results):
        """A proposer receives only aggregate, non-held-out search evidence."""
        return self.compare(results)["export"]
