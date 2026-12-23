"""Offline planning, process supervision and paired evidence."""

import hashlib
import json
import os
import signal
import subprocess
import sys
from collections import defaultdict
from dataclasses import dataclass, replace
from pathlib import Path
from time import monotonic

from . import compare, plan
from .bindings import Bindings, merge
from .evidence import Journal, describe, digest, resource_metrics, write_json
from .runner import Budget, RunContext, evaluate


def run_worker(request, path, module):
    write_json(path, request)
    destination = Path(request["destination"])
    identity = {key: request[key] for key in ("case", "variant", "seed", "replica")}
    identity.update(mode="full", checkpoint=None, variant_exercised=False)
    started = monotonic()
    with path.with_suffix(".log").open("x", encoding="utf-8") as log:
        process = subprocess.Popen(
            [sys.executable, "-m", module, "--worker", str(path)],
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=os.name != "nt",
            creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
        )
        try:
            process.wait(timeout=request["limits"]["seconds"])
        except subprocess.TimeoutExpired:
            try:
                if os.name == "nt":
                    subprocess.run(
                        ["taskkill", "/PID", str(process.pid), "/T", "/F"],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        timeout=5,
                        check=False,
                    )
                else:
                    os.killpg(process.pid, signal.SIGKILL)
            finally:
                process.kill()
                process.wait(timeout=5)
            result = {
                **identity,
                "status": "incomplete",
                "termination": "hard_wall_time",
                "passed": False,
                "metrics": resource_metrics(destination, monotonic() - started),
            }
            destination.mkdir(parents=True, exist_ok=True)
            write_json(destination / "termination.json", result)
            return result
    result_path = destination / "result.json"
    if process.returncode or not result_path.exists():
        result = {
            **identity,
            "status": "error",
            "termination": "worker_error",
            "passed": False,
            "metrics": resource_metrics(destination, monotonic() - started),
        }
        destination.mkdir(parents=True, exist_ok=True)
        write_json(destination / "termination.json", result)
        return result
    result = json.loads(result_path.read_text(encoding="utf-8"))
    return {key: value for key, value in result.items() if key not in ("outcome",)}


def report(results, baseline):
    totals = defaultdict(lambda: {"runs": 0, "passed": 0, "completed": 0})
    compact = []
    for row in results:
        counts = totals[row["variant"]]
        counts["runs"] += 1
        counts["passed"] += int(row["passed"])
        counts["completed"] += int(row["status"] == "completed")
        compact.append(
            {
                k: row[k]
                for k in (
                    "case",
                    "variant",
                    "seed",
                    "status",
                    "passed",
                    "metrics",
                    "variant_exercised",
                    "replica",
                    "checkpoint",
                    "mode",
                )
                if k in row
            }
        )
    paired = json.loads(compare(json.dumps(compact, allow_nan=False), baseline))
    return {
        "results": results,
        "baseline": baseline,
        "totals": dict(totals),
        "paired": paired,
    }


def run_workers(
    directory, cases, variants, seed, repeat, module, request_for, *, workers=1
):
    """Plan before dispatch. Serialize requests once and keep deterministic result order."""
    from concurrent.futures import ThreadPoolExecutor

    if workers < 1:
        raise ValueError("workers must be positive")
    matrix = plan(cases, variants, seed, repeat)
    work = []
    for case, variant, trial_seed, replica in matrix:
        name = f"{replica + 1}-{case}-{variant}"
        request = {
            **request_for(case, variant),
            "case": case,
            "variant": variant,
            "seed": trial_seed,
            "replica": replica,
            "destination": str((directory / name).resolve()),
        }
        work.append((name, request))
    if len({name.casefold() for name, _ in work}) != len(work):
        raise ValueError("ambiguous trial paths")
    write_json(
        directory / "plan.json",
        {"baseline": variants[0], "trials": [r for _, r in work]},
    )

    def trial(item):
        name, request = item
        result = run_worker(request, directory / f"{name}.request.json", module)
        return {**result, "replica": request["replica"]}

    with ThreadPoolExecutor(max_workers=workers) as pool:
        results = []
        for result in pool.map(trial, work):
            results.append(result)
            yield result
    write_json(directory / "summary.json", report(results, variants[0]))


@dataclass(frozen=True)
class Checkpoint:
    """Trusted, durable engine snapshot and eligibility receipt."""

    payload: bytes
    receipt: dict
    digest: str

    def verify(self):
        if (
            digest(self.receipt) != self.digest
            or hashlib.sha256(self.payload).hexdigest() != self.receipt["snapshot"]
        ):
            raise ValueError("checkpoint digest mismatch")

    def validate(self, study, case, seed, arm):
        self.verify()
        if self.receipt["key"] != [study, case, seed, self.receipt["before"]]:
            raise ValueError("checkpoint belongs to a different study, case or seed")
        if self.receipt["prefix"] != prefix(arm, case, self.receipt["editable"]):
            raise ValueError(
                "edit could affect the checkpoint prefix, run a full trial"
            )

    def restore(self, engine):
        self.verify()
        return json.loads(engine.restore(self.payload, self.receipt["snapshot"]))


def prefix(arm, case, editable):
    fixed = replace(
        arm.controls,
        prompts=tuple(
            item
            for item in arm.controls.prompts
            if item.slot not in editable and item.case in (case, None)
        ),
    )
    return digest([arm.model, arm.settings, fixed])


class Study:
    """A trusted experiment bound to one immutable study revision and output."""

    def __init__(self, experiment, directory, *, revision, provider=None):
        if not revision:
            raise ValueError("pin the fixture, host and grader revision")
        self.experiment = experiment
        self.directory = Path(directory)
        self.directory.mkdir(parents=True, exist_ok=True)
        self.provider = provider
        self.cases = {c.name: c for c in experiment.cases}
        self.variants = {v.name: v for v in experiment.variants}
        self.baseline = experiment.variants[0].name
        self.identity = digest([revision, experiment])
        ledger = self.directory / "study.json"
        if ledger.exists():
            if (
                json.loads(ledger.read_text(encoding="utf8"))["identity"]
                != self.identity
            ):
                raise ValueError("incompatible study revision")
        else:
            write_json(
                ledger,
                {
                    "identity": self.identity,
                    "baseline": self.baseline,
                    "revision": revision,
                },
            )

    def register(self, variant, *, parent, hypothesis):
        if parent not in self.variants or not hypothesis.strip():
            raise ValueError("a proposal needs a known parent and hypothesis")
        if variant.name in self.variants:
            raise ValueError("candidate already registered")
        replace(self.experiment, variants=(*self.variants.values(), variant))
        record = {
            "parent": parent,
            "hypothesis": hypothesis,
            "variant": describe(variant),
        }
        path = self.directory / f"candidate-{variant.name}.json"
        if path.exists():
            if digest(json.loads(path.read_text(encoding="utf8"))) != digest(record):
                raise ValueError("candidate identity conflict")
        else:
            write_json(path, record)
        self.variants[variant.name] = variant
        return variant.name

    def plan(self, *, cases=None, candidates=None, seed=0, repeat=1):
        cases = list(self.cases if cases is None else cases)
        candidates = list(self.variants if candidates is None else candidates)
        if set(cases) - self.cases.keys() or set(candidates) - self.variants.keys():
            raise ValueError("unknown study case or candidate")
        for name in cases:
            for arm in candidates:
                Bindings(
                    merge(self.experiment.controls, self.variants[arm].controls),
                    self.cases[name].surfaces,
                    None,
                    name,
                )
        return plan(cases, candidates, seed, repeat)

    def checkpoint(self, case, *, before, seed=0):
        target = self.cases[case]
        if target.capture is None:
            raise ValueError("target does not support checkpoint capture")
        arm = self.variants[self.baseline]
        self.plan(cases=[case], candidates=[self.baseline], seed=seed)
        key = [self.identity, case, seed, before]
        folder = self.directory / ("checkpoint-" + digest(key))
        manifest = folder / "checkpoint.json"
        artifact = folder / "engine.json"
        if not manifest.is_file():
            folder.mkdir()
            journal = Journal(folder / "events.jsonl")
            bindings = Bindings(
                merge(self.experiment.controls, arm.controls),
                target.surfaces,
                journal,
                case,
            )
            budget = Budget(target.limits)
            context = RunContext(
                folder,
                arm,
                seed,
                target.limits,
                journal,
                budget,
                bindings,
                self.provider(arm, target.limits)
                if self.provider and target.requires_model
                else None,
            )
            engine, host, editable = target.capture(
                context, target.arrange(context), before
            )
            if set(editable) - set(target.surfaces.prompts) or any(
                event["event"] == "prompt_resolved" and event["slot"] in editable
                for event in journal.events
            ):
                raise ValueError("invalid or already resolved checkpoint edits")
            payload, checksum = engine.durable_checkpoint(
                json.dumps(host, sort_keys=True, allow_nan=False).encode()
            )
            budget.check()
            elapsed = monotonic() - budget.started
            receipt = {
                "key": key,
                "before": before,
                "snapshot": checksum,
                "prefix": prefix(arm, case, editable),
                "editable": editable,
                "counts": budget.counts,
                "elapsed": elapsed,
                "metrics": resource_metrics(folder, elapsed),
            }
            with artifact.open("xb") as stream:
                stream.write(payload)
                stream.flush()
                os.fsync(stream.fileno())
            write_json(manifest, {"receipt": receipt, "digest": digest(receipt)})
        checkpoint = Checkpoint(
            artifact.read_bytes(), **json.loads(manifest.read_text(encoding="utf8"))
        )
        checkpoint.validate(self.identity, case, seed, arm)
        if key != checkpoint.receipt["key"]:
            raise ValueError("incompatible checkpoint")
        return checkpoint

    def run(self, batch, *, checkpoint=None):
        batch = list(batch)
        if checkpoint is not None:
            for case, variant, seed, _ in batch:
                checkpoint.validate(self.identity, case, seed, self.variants[variant])
        for case, variant, seed, replica in batch:
            arm = self.variants[variant]
            target = self.cases[case]
            key = digest(
                [
                    self.identity,
                    case,
                    arm,
                    seed,
                    replica,
                    checkpoint.digest if checkpoint else None,
                ]
            )
            folder = self.directory / key
            receipt = folder / "result.json"
            if receipt.is_file():
                yield {**json.loads(receipt.read_text(encoding="utf8")), "reused": True}
                continue
            # Claim before opening the provider. Never repeat uncertain work.
            try:
                folder.mkdir()
            except FileExistsError as error:
                raise RuntimeError(
                    "trial already claimed, reconcile its effects"
                ) from error
            result = evaluate(
                target,
                destination=folder,
                variant=arm,
                provider=self.provider(arm, target.limits)
                if self.provider and target.requires_model
                else None,
                controls=self.experiment.controls,
                seed=seed,
                replica=replica,
                checkpoint=checkpoint,
            )
            yield result

    def compare(self, results):
        return report(list(results), self.baseline)
