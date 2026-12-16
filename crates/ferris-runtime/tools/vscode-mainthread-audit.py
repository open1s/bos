#!/usr/bin/env python3
"""Audit the MainThread RPC surface the pinned extension host bundle calls.

The Ferris VS Code runtime implements the *MainThread* side of VS Code's
extension-host protocol. That surface is not published as machine-readable
metadata: it only exists as TypeScript interfaces in `extHost.protocol.ts` and
as `this._proxy.$method(...)` call sites inside the bundled extension host.

This tool reads a bundled `bootstrap-exthost.js`, recovers the numeric proxy id
table from `MainContext`, and reports every `$method` the bundle calls on each
`MainThread*` proxy. With `--implemented <file>...` it also extracts the method
names the Rust runtime answers and reports the delta, so a missing handler is
visible instead of silently replying `Empty`.

Usage:
    python3 crates/ferris-runtime/tools/vscode-mainthread-audit.py BUNDLE
    python3 crates/ferris-runtime/tools/vscode-mainthread-audit.py BUNDLE \
        --implemented crates/ferris-runtime/src/vscode.rs \
                      crates/ferris-runtime/src/vscode/workspace.rs
    python3 crates/ferris-runtime/tools/vscode-mainthread-audit.py BUNDLE \
        --proxy MainThreadCommands --json
"""

from __future__ import annotations

import argparse
import bisect
import json
import re
import sys
from collections import defaultdict

PROXY_TABLE_ANCHOR = "MainContext = {"
PROXY_TABLE_END = "// out-exthost/build/src/vs/base/common/uriIpc.ts"

PROXY_ENTRY = re.compile(
    r'(MainThread\w+|ExtHost\w+): createProxyIdentifier\("([^"]+)"\)'
)
CLASS_START = re.compile(
    r"\n(?P<indent>[ ]{0,2})(?:(?:var |const |let )?(?P<assigned>\w+) = class (?:\w+)?"
    r"|class (?P<named>\w+))(?: extends [\w$.]+)? \{"
)
IDENT = r"[\w$.#]+"
ALIAS = re.compile(
    rf"(?:this\.|that\.|const )({IDENT})\s*=\s*{IDENT}\.getProxy\(MainContext\.(\w+)\)"
)
CALL = re.compile(rf"({IDENT})\s*\.\s*(\$[\w$]+)\s*\(")


def read_source(path: str) -> str:
    with open(path, encoding="utf-8") as handle:
        return handle.read()


def proxy_table(source: str) -> dict[str, tuple[int, str]]:
    start = source.index(PROXY_TABLE_ANCHOR)
    end = source.index(PROXY_TABLE_END, start)
    table: dict[str, tuple[int, str]] = {}
    for index, (key, shape_id) in enumerate(PROXY_ENTRY.findall(source[start:end]), 1):
        table.setdefault(key, (index, shape_id))
    return table


def class_spans(source: str):
    """Yield `(begin, end, name)` for each class declaration in the bundle.

    The bundle is emitted with fixed two-space indentation, so a body ends at
    the first line that closes the class at its own indent. Brace counting is
    unreliable here: template literals may contain arbitrarily nested `${}`
    expressions.
    """
    starts = []
    for match in CLASS_START.finditer(source):
        starts.append(
            (
                match.start(),
                match.group("assigned") or match.group("named"),
                match.group("indent"),
            )
        )
    lines = source.splitlines(keepends=True)
    offsets = []
    total = 0
    for line in lines:
        total += len(line)
        offsets.append(total)
    for begin, name, indent in starts:
        line_index = bisect.bisect_right(offsets, begin)
        end = offsets[-1]
        for next_index in range(line_index, len(lines)):
            if lines[next_index].rstrip("\r\n") in (f"{indent}}}", f"{indent}}};"):
                end = offsets[next_index]
                break
        yield begin, end, name


def class_bodies(source: str):
    """Yield `(name, body)` for every class declaration."""
    for begin, end, name in class_spans(source):
        yield name, source[begin:end]


def called_methods(source: str) -> dict[str, dict[str, set[str]]]:
    """Map proxy name -> method -> classes that call it.

    Aliases resolve to the nearest preceding assignment of the same local name
    inside the owning class, or inside the enclosing top-level function for
    call sites outside any class (for example the quick-input proxy).
    """
    spans = list(class_spans(source))
    aliases = [
        (match.start(), match.group(1).split(".")[-1], match.group(2))
        for match in ALIAS.finditer(source)
    ]
    calls: dict[str, dict[str, set[str]]] = defaultdict(lambda: defaultdict(set))

    def resolve(position: int) -> tuple[int, str]:
        for begin, end, name in spans:
            if begin <= position < end:
                return begin, end, name
        return 0, len(source), "top-level"

    def owner(position: int, variable: str, low: int, high: int):
        found = None
        for begin, alias, proxy in aliases:
            if alias == variable and low <= begin <= position and begin < high:
                if found is None or begin > found[0]:
                    found = (begin, proxy)
        return found[1] if found else None

    for match in CALL.finditer(source):
        variable = match.group(1).split(".")[-1]
        position = match.start()
        low, high, caller = resolve(position)
        proxy = owner(position, variable, low, high)
        if proxy is None:
            continue
        calls[proxy][match.group(2)].add(caller)
    return calls


IMPLEMENTED_LITERAL = re.compile(r'"(\$[\w$]+)"')


def implemented_methods(paths: list[str]) -> set[str]:
    methods: set[str] = set()
    for path in paths:
        methods.update(IMPLEMENTED_LITERAL.findall(read_source(path)))
    return methods


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", help="path to bootstrap-exthost.js")
    parser.add_argument(
        "--implemented",
        nargs="*",
        default=[],
        metavar="FILE",
        help="Rust sources that answer MainThread requests",
    )
    parser.add_argument("--proxy", action="append", default=[], help="limit to proxy")
    parser.add_argument("--json", action="store_true", help="emit JSON")
    parser.add_argument(
        "--fixture",
        metavar="PATH",
        help="write a `id proxy method` fixture used by the Rust completeness test",
    )
    parser.add_argument(
        "--only-missing",
        action="store_true",
        help="print only methods the Rust runtime does not answer",
    )
    arguments = parser.parse_args()

    source = read_source(arguments.bundle)
    table = proxy_table(source)
    calls = called_methods(source)
    implemented = implemented_methods(arguments.implemented) if arguments.implemented else None

    selected = [
        proxy
        for proxy in calls
        if not arguments.proxy or proxy in arguments.proxy
    ]
    selected.sort(key=lambda proxy: table.get(proxy, (10_000, proxy))[0])

    report = []
    missing_total = 0
    for proxy in selected:
        proxy_id, shape_id = table.get(proxy, (-1, proxy))
        methods = sorted(calls[proxy])
        missing = [m for m in methods if implemented is not None and m not in implemented]
        missing_total += len(missing)
        report.append(
            {
                "proxy": proxy,
                "id": proxy_id,
                "shape": shape_id,
                "methods": methods,
                "missing": missing,
            }
        )

    if arguments.fixture:
        lines = [
            "# MainThread surface called by the pinned extension host bundle.",
            "# Generated by crates/ferris-runtime/tools/vscode-mainthread-audit.py.",
            "# Regenerate whenever the pinned VS Code host build changes.",
        ]
        for entry in report:
            for method in entry["methods"]:
                lines.append(f"{entry['id']} {entry['proxy']} {method}")
        with open(arguments.fixture, "w", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
        print(f"wrote {arguments.fixture} ({len(lines) - 3} methods)")
        return 0

    if arguments.json:
        print(json.dumps(report, indent=2))
        return 0

    for entry in report:
        listed = entry["missing"] if arguments.only_missing else entry["methods"]
        if arguments.only_missing and not listed:
            continue
        print(f"### {entry['id']:>3} {entry['proxy']} ({entry['shape']})")
        for method in listed:
            marker = "MISSING " if implemented is not None and method in entry["missing"] else ""
            print(f"    {marker}{method}")
    if implemented is not None:
        print(f"\nmissing methods: {missing_total}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
