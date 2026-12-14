#!/usr/bin/env python3
"""Enforce dependency direction between Framework, support, and plugins."""

from pathlib import Path
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def area(manifest: Path) -> str | None:
    relative = manifest.relative_to(ROOT)
    return relative.parts[1] if len(relative.parts) >= 3 and relative.parts[0] == "crates" else None


def dependency_specs(data: dict):
    sections = ("dependencies", "dev-dependencies", "build-dependencies")
    for section in sections:
        for alias, spec in data.get(section, {}).items():
            yield section, alias, spec
    for target_cfg, target in data.get("target", {}).items():
        for section in sections:
            for alias, spec in target.get(section, {}).items():
                yield f"target.{target_cfg}.{section}", alias, spec


loaded = []
packages = {}
for manifest in sorted((ROOT / "crates").rglob("Cargo.toml")):
    data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    name = data.get("package", {}).get("name")
    if name:
        entry = (manifest, name, area(manifest), data)
        loaded.append(entry)
        packages[name] = entry

violations = []
for manifest, owner, owner_area, data in loaded:
    for section, alias, spec in dependency_specs(data):
        package_name = spec.get("package", alias) if isinstance(spec, dict) else alias
        target = packages.get(package_name)
        if target is None:
            continue
        target_area = target[2]
        forbidden = (
            owner_area in {"framework", "support"} and target_area == "plugin"
        ) or (
            owner_area == "plugin" and target_area == "plugin" and owner != package_name
        )
        if forbidden:
            violations.append(
                f"{manifest.relative_to(ROOT)} [{section}] -> {package_name}"
            )

if violations:
    print("Forbidden dependency edges:", file=sys.stderr)
    for violation in violations:
        print(f"  {violation}", file=sys.stderr)
    raise SystemExit(1)

print("Architecture dependency boundaries are valid.")
