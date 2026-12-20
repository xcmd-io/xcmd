#!/usr/bin/env python3
"""Writes plugins-<version>.json, the catalog of a release's plugin packages.

Usage: python scripts/plugin-catalog.py <version> <dist folder> <output file>

For each package in packages/, the catalog holds what xcmd needs to show and
offer it without downloading it: its id, name, description and version, its
contributions as its plugin.json declares them (keys, types, names, match
data, commands), without the files they name, and its asset
(xcmd-plugin-<id>-<target>-<version>.<ext>) for each target the release has
an app asset for (xcmd-<target>-<version>.<ext>). Assets are
checked against the release's own sha256 digests, so the catalog holds none.
Fails if a package lacks an asset for one of those targets.
"""

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXTENSIONS = (".zip", ".tar.gz")
# Members naming files in the package, of no use before it is installed.
FILES = ("path", "interpreter")


def target_of(name, prefix, version):
    """The target of asset `name` if it is `<prefix>-<target>-<version><ext>`."""
    for ext in EXTENSIONS:
        tail = f"-{version}{ext}"
        if name.startswith(prefix + "-") and name.endswith(tail):
            target = name[len(prefix) + 1:-len(tail)]
            # The app's prefix also starts the packages' names.
            return target if target and not (prefix == "xcmd" and target.startswith("plugin-")) else None
    return None


def catalog(version, names):
    targets = sorted(t for n in names if (t := target_of(n, "xcmd", version)))
    if not targets:
        sys.exit(f"No xcmd-{version}-<target> assets")
    packages = []
    for source in sorted(p for p in (ROOT / "packages").iterdir() if p.is_dir()):
        manifest = json.loads((source / "plugin.json").read_text("utf-8"))
        id = manifest["id"]
        assets = {t: n for n in names if (t := target_of(n, f"xcmd-plugin-{id}", version))}
        if missing := [t for t in targets if t not in assets]:
            sys.exit(f"Package {id} has no asset for {', '.join(missing)}")
        packages.append({
            "id": id,
            "name": manifest["name"],
            "description": manifest.get("description", ""),
            "version": version,
            "contributes": [{k: v for k, v in c.items() if k not in FILES} for c in manifest["contributes"]],
            "assets": {t: assets[t] for t in targets},
        })
    return {"catalog": 1, "version": version, "packages": packages}


def main():
    if len(sys.argv) != 4:
        sys.exit(f"Usage: {sys.argv[0]} <version> <dist folder> <output file>")
    version, dist, output = sys.argv[1:]
    names = sorted(p.name for p in Path(dist).iterdir() if p.is_file())
    text = json.dumps(catalog(version, names), ensure_ascii=False, indent=1) + "\n"
    Path(output).write_text(text, encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
