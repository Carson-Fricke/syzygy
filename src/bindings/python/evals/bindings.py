"""Resolve explicit controls; unknown, conflicting and unused bindings stay visible."""

from collections import Counter
from collections.abc import Callable, Sequence

from .contracts import Controls, Scope, Surfaces
from .evidence import describe, digest


def merge(base: Controls, variant: Controls) -> Controls:
    def combine[T](before: Sequence[T], after: Sequence[T], identity: Callable):
        result = {}
        for sequence in (before, after):
            seen = set()
            for item in sequence:
                key = identity(item)
                if key in seen:
                    raise ValueError(f"duplicate control: {key}")
                seen.add(key)
                result[key] = item
        return tuple(result.values())

    return Controls(
        combine(base.prompts, variant.prompts, lambda item: (item.slot, item.case)),
        combine(
            base.tools,
            variant.tools,
            lambda item: (item.name, item.scope, item.when, item.case),
        ),
        combine(base.services, variant.services, lambda item: (item.name, item.case)),
    )


class Bindings:
    def __init__(self, controls: Controls, surfaces: Surfaces, journal, case: str):
        self.all_controls, self.journal, self.case = controls, journal, case
        self.controls = controls = Controls(
            tuple(item for item in controls.prompts if item.case in (None, case)),
            tuple(item for item in controls.tools if item.case in (None, case)),
            tuple(item for item in controls.services if item.case in (None, case)),
        )
        self.surfaces = surfaces
        self.used = Counter()
        self.identities = {
            id(item): digest(item)
            for item in (
                *self.all_controls.prompts,
                *self.all_controls.tools,
                *self.all_controls.services,
            )
        }
        for kind, values, available in (
            ("prompt", controls.prompts, surfaces.prompts),
            ("tool", controls.tools, surfaces.tools),
            ("service", controls.services, surfaces.services),
        ):
            for item in values:
                name = getattr(item, "slot" if kind == "prompt" else "name")
                if name not in available:
                    raise ValueError(f"unknown {kind} control surface: {name}")
            if kind != "tool" and len(
                {
                    getattr(item, "slot" if kind == "prompt" else "name")
                    for item in values
                }
            ) != len(values):
                raise ValueError(f"ambiguous {kind} controls")
        for item in controls.tools:
            if item.scope.phase and item.scope.phase not in surfaces.phases:
                raise ValueError(f"unknown phase: {item.scope.phase}")
            if item.scope.workflow and item.scope.workflow not in surfaces.workflows:
                raise ValueError(f"unknown workflow: {item.scope.workflow}")
        for index, first in enumerate(controls.tools):
            for other in controls.tools[index + 1 :]:
                overlap = all(
                    getattr(first.scope, key) is None
                    or getattr(other.scope, key) is None
                    or getattr(first.scope, key) == getattr(other.scope, key)
                    for key in ("workflow", "phase", "agent")
                )
                if (
                    first.name == other.name
                    and overlap
                    and first.when is None
                    and other.when is None
                ):
                    raise ValueError(f"ambiguous tool controls: {first.name}")

    def apply(self, kind, item, **details):
        identity = kind + ":" + self.identities[id(item)]
        self.used[identity] += 1
        self.journal.record("binding_applied", identity=identity, **details)

    def prompt(self, slot: str, default: str) -> str:
        item = next((item for item in self.controls.prompts if item.slot == slot), None)
        text = default if item is None else item.text
        if item:
            self.apply("prompt", item, slot=slot)
        self.journal.record(
            "prompt_resolved",
            slot=slot,
            text=text,
            sha256=digest(text),
            overridden=item is not None,
        )
        return text

    def tool(self, name: str, scope: Scope, arguments, context):
        matches = [
            item
            for item in self.controls.tools
            if item.name == name
            and item.scope.matches(scope)
            and (item.when is None or item.when(arguments, context))
        ]
        if len(matches) > 1:
            raise ValueError(f"ambiguous tool controls at invocation: {name}")
        if matches:
            self.apply("tool", matches[0], name=name, scope=scope)
            return matches[0]
        return None

    def service(self, name: str, default, context):
        item = next(
            (item for item in self.controls.services if item.name == name), None
        )
        if item is None:
            return default()
        self.apply("service", item, name=name)
        return item.factory(context, **item.configuration)

    def report(self):
        rows = []
        for kind, values in (
            ("prompt", self.all_controls.prompts),
            ("tool", self.all_controls.tools),
            ("service", self.all_controls.services),
        ):
            for item in values:
                identity = kind + ":" + self.identities[id(item)]
                rows.append(
                    {
                        "identity": identity,
                        "control": describe(item),
                        "uses": self.used[identity],
                        "active": item.case is None or item.case == self.case,
                    }
                )
        return rows
