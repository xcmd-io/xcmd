#!/usr/bin/env python3
"""Writes the third-party license notices shipped in release packages.

Usage: python scripts/third-party-licenses.py <target-triple> <output-file> [--package <folder>]

Without --package, the notices of the app (the xcmd crate). With it, those of
a plugin package (packages/<id>): of the crates that build the executables
its plugin.json names.

Needs cargo-about (cargo install cargo-about --locked --features cli) and
network access. Crate licenses come from cargo-about (configured by
about.toml); the TextMate grammars and themes that irosashi embeds come from
the NOTICE files of shikijs/textmate-grammars-themes at the commit irosashi
pins.

Most components of a license have the same text apart from the copyright
lines, so each license is printed once and every component is listed with
its own copyright lines. A component whose text differs in more than that
(extra terms, another license in the same file) gets its full text.
"""

import difflib
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.request
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GRAMMARS = "https://raw.githubusercontent.com/shikijs/textmate-grammars-themes/{commit}/packages/{package}/NOTICE"
# Licenses whose full text is already in the package's LICENSE file.
OWN = {"GPL-3.0", "GPL-3.0-only", "GPL-3.0-or-later"}
ALIASES = {"GPL-3.0-only": "GPL-3.0", "GPL-3.0-or-later": "GPL-3.0"}
NAMES = {
    "GPL-3.0": "GNU General Public License v3.0",
    "MPL-2.0": "Mozilla Public License 2.0",
    "NOASSERTION": "Other licenses",
}
# A copyright line names a year or a holder ("Copyright 2020 Jane",
# "Copyright (c) The Rust Project"); license wording such as "copyright notice
# that is included" or "COPYRIGHT HOLDERS BE LIABLE" stays in the license text.
NOTICE = re.compile(
    r"^[\s/*#;-]*(?:(?:copyright|COPYRIGHT|Copyright)(?!\s+(?:(?i:holders?|owners?|notices?|licen[cs]es?|and|or|by)\b))"
    r"\s*(?:\(c\)|\(C\)|©|\d|[A-Z])|\([cC]\)\s*\d|©)")
PLACEHOLDER = re.compile(
    r"\[yyyy\]|\{yyyy\}|<year>|\{year\}|<owner>|<copyright holders>|name of author|Free Software Foundation",
    re.IGNORECASE)
# How many words a component's text may add to the common license text and
# still share it: titles such as "The MIT License (MIT)", or the Apache
# appendix written with {} instead of [].
SLACK = 30
RULE = "=" * 80


def run(*args):
    subprocess.run(args, cwd=ROOT, check=True)


def fetch(url):
    for attempt in range(3):
        try:
            with urllib.request.urlopen(url, timeout=60) as response:
                return response.read().decode("utf-8")
        except OSError:
            if attempt == 2:
                raise
            time.sleep(2 ** attempt)


def clean(text):
    lines = [line.rstrip() for line in text.replace("\r\n", "\n").replace("\r", "\n").split("\n")]
    return "\n".join(lines).strip("\n")


def squash(text):
    return " ".join(text.split())


def is_notice(line):
    return bool(NOTICE.match(line)) and not PLACEHOLDER.search(line)


class Item:
    """One component's license text, split into copyright lines and the rest."""

    def __init__(self, text, label, source):
        self.text = text
        self.label = label + (f" ({source})" if source else "")
        self.notices = []
        rest = []
        for line in text.split("\n"):
            if is_notice(line):
                if line.strip() not in self.notices:
                    self.notices.append(line.strip())
            else:
                rest.append(line)
        # Markdown rules, headings and comment markers aren't license wording.
        self.words = tuple(w for w in "\n".join(rest).split() if not re.fullmatch(r"[-=#*~_/]+", w))

    def body_text(self):
        """The text without its copyright lines, keeping the layout."""
        lines = [line for line in self.text.split("\n") if not is_notice(line)]
        return re.sub(r"\n{3,}", "\n\n", "\n".join(lines)).strip("\n")


def package_crates(folder):
    """The workspace crates (name, manifest path) that build the executables
    package `folder`'s plugin.json names."""
    manifest = json.loads((Path(folder) / "plugin.json").read_text("utf-8"))
    bins = {c["path"].rsplit("/", 1)[-1] for c in manifest["contributes"]
            if c.get("type") == "executable" and not c.get("interpreter")}
    metadata = json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--no-deps"],
        cwd=ROOT, check=True, capture_output=True).stdout)
    found = {}
    for package in metadata["packages"]:
        for target in package["targets"]:
            if "bin" in target["kind"] and target["name"] in bins:
                found[target["name"]] = (package["name"], package["manifest_path"])
    if missing := sorted(bins - found.keys()):
        sys.exit(f"{folder}: no crate builds {', '.join(missing)}")
    return sorted(set(found.values()))


def crates(target, crate, manifest):
    with tempfile.TemporaryDirectory() as tmp:
        # cargo-about refuses to write to a redirected stdout on Windows.
        path = Path(tmp) / "about.json"
        # The features the release is built with (FEATURES, as in CI:
        # <crate>/<feature>, separated by spaces or commas), this crate's.
        wanted = [f.split("/", 1)[1] for f in re.split(r"[\s,]+", os.environ.get("FEATURES", ""))
                  if f.startswith(crate + "/")]
        features = ["--features", " ".join(wanted)] if wanted else []
        run("cargo", "about", "generate", "--manifest-path", manifest, "--config", str(ROOT / "about.toml"),
            "--locked", "--fail", "--target", target, "--format", "json", "-o", str(path), *features)
        licenses = json.loads(path.read_text("utf-8"))["licenses"]
    for license in licenses:
        for use in license["used_by"]:
            crate = use["crate"]
            yield (license["id"], license["name"],
                   Item(clean(license["text"]), f"{crate['name']} {crate['version']}", crate.get("repository")))


def grammars():
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "metadata.json"
        with path.open("w", encoding="utf-8") as out:
            subprocess.run(["cargo", "metadata", "--format-version", "1", "--locked"],
                           cwd=ROOT, check=True, stdout=out)
        metadata = json.loads(path.read_text("utf-8"))
    manifest = next((p["manifest_path"] for p in metadata["packages"] if p["name"] == "irosashi"), None)
    if manifest is None:
        sys.exit("irosashi is not a dependency; drop its notices from scripts/third-party-licenses.py")
    provenance = json.loads((Path(manifest).parent / "assets" / "provenance.lock.json").read_text("utf-8"))
    commit = provenance["submodules"]["grammars-themes"]["commit"]
    header = re.compile(r"^=+\nFiles:(.*)\nLicense:(.*)\nSPDX:(.*)\n-+\n", re.MULTILINE)
    for package, kind in (("tm-grammars", "TextMate grammar"), ("tm-themes", "TextMate theme")):
        notice = clean(fetch(GRAMMARS.format(commit=commit, package=package))) + "\n"
        heads = list(header.finditer(notice))
        if not heads:
            sys.exit(f"Unexpected format of {package}/NOTICE")
        for head, after in zip(heads, heads[1:] + [None]):
            files, url, spdx = (part.strip() for part in head.groups())
            text = clean(notice[head.end():after.start() if after else len(notice)])
            # Upstream sometimes captured a web page instead of the license.
            if re.match(r"<!doctype html|<html", text, re.IGNORECASE):
                text = ""
            yield spdx, None, Item(text, f"{kind} {files}", url)


def added_words(words, template):
    """How many words `words` has beyond `template`."""
    matcher = difflib.SequenceMatcher(None, template, words, autojunk=False)
    return sum(j2 - j1 for op, _, _, j1, j2 in matcher.get_opcodes() if op in ("insert", "replace"))


def section(spdx, items):
    common = Counter(item.words for item in items if item.words).most_common(1)
    template = next((item for item in items if common and item.words == common[0][0]), None)
    added = {}
    users, variants = {}, {}
    for item in items:
        if template and item.words and item.words not in added:
            added[item.words] = added_words(item.words, template.words)
        if template and item.words and added[item.words] <= SLACK:
            notices = users.setdefault(item.label, [])
            notices += [n for n in item.notices if n not in notices]
        else:
            variants.setdefault(squash(item.text), (item.text, {}))[1][item.label] = None
    out = []
    if users:
        out.append("Used by:")
        for label, notices in users.items():
            out += [f"  {label}", *(f"      {notice}" for notice in notices)]
        out.append("")
        out.append("The full license text is in the LICENSE file." if spdx in OWN else template.body_text())
    for text, labels in variants.values():
        if out:
            out += ["", "- " * 40]
        out += ["Used by:", *(f"  {label}" for label in labels), ""]
        out.append(text or "The upstream notice doesn't include the license text; see the link above.")
    return out


def render(target, package=None):
    if package:
        found = [item for crate, manifest in package_crates(package) for item in crates(target, crate, manifest)]
    else:
        # The app, with the grammars and themes irosashi embeds.
        found = [*crates(target, "xcmd", str(ROOT / "crates" / "xcmd" / "Cargo.toml")), *grammars()]
    groups = {}
    for spdx, name, item in found:
        spdx = ALIASES.get(spdx, spdx)
        group = groups.setdefault(spdx, {"name": NAMES.get(spdx, spdx), "items": []})
        group["name"] = name or group["name"]
        # A crate several of the package's executables use, once.
        if all(i.label != item.label for i in group["items"]):
            group["items"].append(item)

    out = [
        "Cross Commander (xcmd) third-party licenses",
        "===========================================",
        "",
        "Cross Commander is licensed under the GNU General Public License, version 3 or",
        "later (see LICENSE). It includes the third-party components below, grouped by",
        "license. Each license text is printed once, after the components that use it",
        "and their copyright notices; a component whose license text differs gets its",
        "own copy.",
    ]
    order = sorted(groups.items(), key=lambda kv: (-len({i.label for i in kv[1]["items"]}), kv[0]))
    out += ["", "Overview", "--------"]
    out += [f"{group['name']}: {len({i.label for i in group['items']})}" for _, group in order]
    for spdx, group in order:
        title = group["name"] if group["name"] == spdx else f"{group['name']} ({spdx})"
        out += ["", RULE, title, "-" * 80, *section(spdx, group["items"])]
    return "\n".join(out) + "\n"


def main():
    args = sys.argv[1:]
    package = None
    if len(args) == 4 and args[2] == "--package":
        package = args.pop(3)
        args.pop(2)
    if len(args) != 2:
        sys.exit(f"Usage: {sys.argv[0]} <target-triple> <output-file> [--package <folder>]")
    Path(args[1]).write_text(render(args[0], package), encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
