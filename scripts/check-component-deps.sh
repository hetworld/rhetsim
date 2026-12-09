#!/usr/bin/env bash
# Enforce the Component Kit dependency rule for migrated component crates.
#
# A component that has moved to the CK API depends only on
# `rhetsim-component` (plus ordinary third-party crates). It must not depend
# on `linkme` or on any other `rhetsim-*` crate; `rhetsim-core` and sibling
# components come through the CK façade. Dev/build dependencies are ignored
# (test fixtures may use sibling components).
#
# The default list lives in scripts/component-deps-migrated.txt. Pass
# --all to check every package in a (nested) workspace, which is what the
# external-author template does.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST="$ROOT/Cargo.toml"
MIGRATED="$ROOT/scripts/component-deps-migrated.txt"
ALL=0
while [ $# -gt 0 ]; do
    case "$1" in
        --manifest-path) MANIFEST="$2"; shift 2 ;;
        --manifest-path=*) MANIFEST="${1#*=}"; shift ;;
        --migrated-file) MIGRATED="$2"; shift 2 ;;
        --migrated-file=*) MIGRATED="${1#*=}"; shift ;;
        --all) ALL=1; shift ;;
        --help|-h)
            echo "usage: $0 [--manifest-path PATH] [--migrated-file PATH] [--all]"
            exit 0
            ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

python3 - "$MANIFEST" "$MIGRATED" "$ALL" <<'PY'
import json
import subprocess
import sys

manifest, migrated_file, all_mode = sys.argv[1], sys.argv[2], sys.argv[3] == "1"
metadata = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1",
         "--manifest-path", manifest],
        text=True,
    )
)
packages = {package["name"]: package for package in metadata["packages"]}
if all_mode:
    targets = sorted(packages)
else:
    with open(migrated_file, encoding="utf-8") as handle:
        targets = [
            line.strip()
            for line in handle
            if line.strip() and not line.lstrip().startswith("#")
        ]

errors = []
for name in targets:
    package = packages.get(name)
    if package is None:
        errors.append(f"component '{name}' is not in the workspace")
        continue
    for dependency in package.get("dependencies", []):
        if dependency.get("kind") not in (None, "normal"):
            continue
        dep = dependency["name"]
        if dep == "linkme":
            errors.append(
                f"component '{name}' depends on 'linkme'; use register_component! from rhetsim-component"
            )
        elif dep.startswith("rhetsim-") and dep != "rhetsim-component":
            errors.append(
                f"component '{name}' depends on '{dep}'; components may only depend on rhetsim-component"
            )

for name in targets:
    if name in packages:
        print(f"component-deps: {name} ok")
if errors:
    for error in errors:
        print(f"component-deps: {error}", file=sys.stderr)
    sys.exit(1)
print(f"component-deps: {len(targets)} component(s) ok")
PY
