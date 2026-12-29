"""Check direct, non-test Cargo dependencies against ONTOLOGY.md."""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def parse(text):
    scopes = []
    uses = {}
    owners = set()
    name = None
    for number, line in enumerate(text.splitlines(), 1):
        if heading := re.fullmatch(r"#{2,} (.+)", line):
            name = heading[1]
            if name in owners:
                raise ValueError(f"duplicate owner {name}")
            owners.add(name)
        elif line.startswith(("Scope:", "Uses:")):
            fields = re.findall(r"`([^`]+)`", line)
            if not name or not fields:
                raise ValueError(f"invalid declaration on line {number}")
            if line.startswith("Uses:"):
                if name in uses:
                    raise ValueError(f"duplicate dependency list for {name}")
                uses[name] = {}
                for field in fields:
                    target, bracket, features = field.partition("[")
                    limited = set(features.rstrip("]").split(",")) if bracket else None
                    uses[name][target] = limited
                continue
            scopes.extend((path, name) for path in fields)
    unknown = {
        target.removesuffix("?") for row in uses.values() for target in row
    } - owners
    if unknown:
        raise ValueError(f"unknown dependency owners {sorted(unknown)}")
    return scopes, uses


def manifest_owner(manifest, scopes):
    """The most specific matching scope selects the crate's dependency rules."""
    path = manifest.relative_to(ROOT).as_posix()
    matches = [
        (len(prefix), owner) for prefix, owner in scopes
        if path == prefix or (prefix.endswith("/") and path.startswith(prefix))
    ]
    if not matches:
        return None
    longest = max(length for length, _ in matches)
    owners = {owner for length, owner in matches if length == longest}
    if len(owners) != 1:
        raise ValueError(f"ambiguous dependency rules for {path}: {sorted(owners)}")
    return owners.pop()


def check(packages, scopes, uses):
    owners = {
        manifest.parent: manifest_owner(manifest, scopes)
        for manifest in (Path(pkg["manifest_path"]).resolve() for pkg in packages)
    }
    for pkg in packages:
        owner = owners[Path(pkg["manifest_path"]).parent.resolve()]
        allowed = uses.get(owner, {})
        for dep in pkg["dependencies"]:
            if dep["kind"] == "dev" or not dep.get("path"):
                continue
            target = owners.get(Path(dep["path"]).resolve())
            if owner is None or target is None:
                missing = pkg["manifest_path"] if owner is None else Path(dep["path"]) / "Cargo.toml"
                yield f"Cannot check {pkg['name']} -> {dep['name']}. No dependency rules cover {missing}"
                continue
            rule = target if target in allowed else f"{target}?"
            if rule in allowed and (rule == target or dep["optional"]):
                limit = allowed[rule]
                if limit is None or set(dep["features"]) <= limit:
                    continue
            yield f"{pkg['name']} ({owner}) may not depend on {dep['name']} ({target}) with {dep['features']}"


def main():
    packages = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--locked", "--offline", "--no-deps", "--format-version", "1"],
            cwd=ROOT,
        )
    )["packages"]
    scopes, uses = parse((ROOT / "ONTOLOGY.md").read_text(encoding="utf-8"))
    errors = list(check(packages, scopes, uses))
    print(f"Checked direct production dependencies across {len(packages)} crates")
    for error in errors:
        print(error, file=sys.stderr)
    return bool(errors)


if __name__ == "__main__":
    sys.exit(main())
