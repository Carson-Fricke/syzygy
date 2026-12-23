"""Exercise the embedded package without importing an application."""

from functools import partial
from pathlib import Path
from tempfile import TemporaryDirectory

from fixture.evals import (
    Case,
    Experiment,
    Grade,
    PromptOverride,
    Proposal,
    RunningTarget,
    Study,
    Surfaces,
    Variant,
    digest,
    evaluate,
)


def check_failure(fn, kind=ValueError):
    try:
        fn()
    except kind:
        return
    raise AssertionError("invalid request accepted")


def make(value):
    return lambda: value


class Bound:
    def __init__(self, n):
        self.n = n

    def __call__(self):
        return self.n


for create in (make, Bound, lambda n: partial(make, n), lambda n: Bound(n).__call__):
    assert digest(create(1)) != digest(create(2))
    assert digest(create(1)) == digest(create(1))

snapshots = []
judges = []


def provider(variant, limits):
    return variant.model


def build(context, env):
    def start():
        for _ in range(8):
            context.schedule(lambda: env.append(1))

    def snapshot():
        snapshots.append(True)
        return {"model": context.provider, "value": len(env), "private": "secret"}

    return RunningTarget(start, lambda: len(env) == 8, snapshot)


def arrange(context):
    judges.append(context.grader().provider)
    context.bindings.prompt("editable", "text")
    return []


def score(observation, env):
    return Grade({"ok": observation.outcome["value"] == 8})


with TemporaryDirectory() as root:
    case = Case(
        "one",
        "test",
        arrange,
        build,
        score,
        Surfaces(prompts=("editable",)),
        incident="shared",
    )
    hidden = Case(
        "hidden",
        "test",
        arrange,
        build,
        score,
        case.surfaces,
        held_out=True,
        incident="shared",
    )
    exp = Experiment(
        "fixture",
        [case, hidden],
        variants=(Variant(model="A"), Variant("different", "B")),
    )
    study = Study(exp, root, revision="1", provider=provider, editable=("editable",))
    check_failure(
        lambda: study.register(Variant(), parent="baseline", hypothesis="bypass")
    )
    study.register(
        Proposal("change", (PromptOverride("editable", "adjust"),)),
        parent="baseline",
        hypothesis="edit",
    )
    batch = study.plan(repeat=2)
    rows = list(study.run(batch))
    assert all(row["passed"] for row in rows), rows[0]["faults"]
    assert len(snapshots) == 12 and judges == ["A"] * 12
    result = study.compare(rows)
    assert len(result["by_incident"]) == 2 and result["by_case"][0]["total"] == 2
    assert "secret" not in str(study.export(rows)) and "hidden" not in str(
        study.export(rows)
    )
    assert all(row["reused"] for row in study.run(batch))
    check_failure(lambda: study.compare(rows[:-1]))
    check_failure(lambda: study.compare([dict(rows[0], study="fake"), *rows[1:]]))
    check_failure(
        lambda: evaluate(case, destination=Path(root), checkpoint=object()), TypeError
    )
    receipt = Path(root) / rows[0]["key"] / "result.json"
    receipt.unlink()
    check_failure(lambda: list(study.run(batch)), RuntimeError)
    repaired = list(study.run(batch, reconcile={rows[0]["key"]: "no external effects"}))
    assert repaired[0]["attempt"] != rows[0]["attempt"]
