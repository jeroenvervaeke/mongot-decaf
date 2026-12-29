#!/usr/bin/env python3
"""Writes the licences of everything that is compiled into mongot. scripts/image.sh runs it.

licences.py <target triple> <output file>

Reads `cargo metadata` and the licence files in the sources of the crates. Build-time tools are left
out. Standard error names what needs a person to look at: a crate without a licence file, and a
crate that cannot be used under one of the licences in USUAL.
"""
import json
import pathlib
import re
import subprocess
import sys

USUAL = {"MIT", "MIT-0", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "Unicode-3.0", "0BSD"}
NAME = re.compile(r"^(un)?licen[cs]e|^copying|^copyright|^notice", re.IGNORECASE)
SOURCE = {".rs", ".py", ".go", ".c", ".h", ".sh", ".pl", ".cmake", ".yml", ".yaml", ".toml", ".json"}


def main(triple, output):
    command = ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", triple]
    metadata = json.loads(subprocess.run(command, check=True, stdout=subprocess.PIPE).stdout)
    packages = {package["id"]: package for package in metadata["packages"]}
    crates = sorted((packages[crate] for crate in linked(metadata)), key=lambda crate: (crate["name"], crate["version"]))
    texts, listed = {}, []
    for crate in crates:
        label = f"{crate['name']} {crate['version']}"
        licence = crate["license"] or f"see {crate['license_file']}"
        files = licence_files(pathlib.Path(crate["manifest_path"]).parent, crate["license_file"])
        origin = f", without a licence file; by {', '.join(crate['authors']) or 'its contributors'}, {crate['repository']}"
        listed.append(f"{label}: {licence}" + ("" if files else origin))
        if not files:
            print(f"no licence file: {label} ({licence})", file=sys.stderr)
        if not is_usual(licence):
            print(f"other licence: {label} ({licence})", file=sys.stderr)
        for file, text in files:
            texts.setdefault(text, []).append(f"{label}, {file}")
    sections = ["The Rust crates that are compiled into mongot, and their licences.\n\n" + "\n".join(listed)]
    sections += ["\n".join(users) + "\n\n" + text for text, users in texts.items()]
    rule = "\n\n" + "=" * 80 + "\n\n"
    pathlib.Path(output).write_text(rule.join(sections) + "\n", encoding="utf-8")
    print(f"{len(crates)} crates, {len(texts)} different texts", file=sys.stderr)


def linked(metadata):
    """The crates that mongot depends on other than for its build or its tests."""
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    root = metadata["resolve"]["root"]
    found, to_visit = set(), [root]
    while to_visit:
        for dependency in nodes[to_visit.pop()]["deps"]:
            is_normal = any(kind["kind"] is None for kind in dependency["dep_kinds"])
            if is_normal and dependency["pkg"] not in found:
                found.add(dependency["pkg"])
                to_visit.append(dependency["pkg"])
    return found


def licence_files(directory, named):
    """Also those of C libraries inside a crate."""
    files = [file for file in directory.rglob("*") if file.is_file() and NAME.match(file.name) and file.suffix not in SOURCE]
    files += [directory / named] if named and directory / named not in files and (directory / named).is_file() else []
    return [(file.relative_to(directory), file.read_text(encoding="utf-8", errors="replace").strip()) for file in sorted(files)]


def is_usual(expression):
    """Whether some choice of an SPDX expression needs only usual licences."""
    tokens = re.findall(r"[()]|[^\s()/]+|/", expression)
    words = {"AND": "and", "OR": "or", "/": "or", "(": "(", ")": ")"}
    code, skip = [], False
    for token in tokens:
        if token == "WITH":
            skip = True
        elif skip:
            skip = False
        else:
            code.append(words.get(token) or str(token in USUAL))
    try:
        return bool(eval(" ".join(code), {"__builtins__": {}}))
    except SyntaxError:
        return False


main(*sys.argv[1:])
