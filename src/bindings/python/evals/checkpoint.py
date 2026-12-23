"""Capture an eligible prefix once and verify its engine and host state."""

import hashlib
import json
from dataclasses import dataclass, replace
from time import monotonic

from . import publish
from .bindings import Bindings, merge
from .evidence import Journal, digest, resource_metrics, write_json
from .runner import Budget, RunContext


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


def capture(study, case, *, before, seed):
    target = study.cases[case]
    if target.capture is None:
        raise ValueError("target does not support checkpoint capture")
    arm = study.variants[study.baseline]
    study.plan(cases=[case], candidates=[study.baseline], seed=seed)
    key = [study.identity, case, seed, before]
    folder = study.directory / ("checkpoint-" + digest(key))
    manifest = folder / "checkpoint.json"
    artifact = folder / "engine.json"
    if not manifest.is_file():
        folder.mkdir()
        journal = Journal(folder / "events.jsonl")
        bindings = Bindings(
            merge(study.experiment.controls, arm.controls),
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
            study.provider(arm, target.limits)
            if study.provider and target.requires_model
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
        publish(artifact, payload, False)
        write_json(manifest, {"receipt": receipt, "digest": digest(receipt)})
    checkpoint = Checkpoint(
        artifact.read_bytes(), **json.loads(manifest.read_text(encoding="utf8"))
    )
    checkpoint.validate(study.identity, case, seed, arm)
    if key != checkpoint.receipt["key"]:
        raise ValueError("incompatible checkpoint")
    return checkpoint
