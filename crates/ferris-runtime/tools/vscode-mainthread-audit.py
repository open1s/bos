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
    r"\n(?P<indent>[ ]{0,2})(?:return )?(?:(?:var |const |let )?(?P<assigned>\w+) = class (?:\w+)?"
    r"|class (?P<named>\w+))(?: extends [^\n{]+)? \{"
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
        # `begin` sits on the newline that ends the previous line; start one
        # line later so a preceding `};` cannot close this class immediately.
        line_index = bisect.bisect_right(offsets, begin) + 1
        end = offsets[-1]
        for next_index in range(line_index, len(lines)):
            if lines[next_index].rstrip("\r\n") in (f"{indent}}}", f"{indent}}};"):
                end = offsets[next_index]
                break
        yield begin, end, name


FUNCTION_START = re.compile(
    r"(?m)^(?P<indent>[ ]{0,2})(?:async )?function\s+(?P<name>[\w$]+)\s*\("
)


def function_spans(source: str):
    """Yield `(begin, end, name)` for top-level function declarations."""
    lines = source.splitlines(keepends=True)
    offsets = []
    total = 0
    for line in lines:
        total += len(line)
        offsets.append(total)
    for match in FUNCTION_START.finditer(source):
        indent = match.group("indent")
        line_index = bisect.bisect_right(offsets, match.start())
        end = offsets[-1]
        for next_index in range(line_index, len(lines)):
            if lines[next_index].rstrip("\r\n") == f"{indent}}}":
                end = offsets[next_index]
                break
        yield match.start(), end, match.group("name")


def class_bodies(source: str):
    """Yield `(name, body)` for every class declaration."""
    for begin, end, name in class_spans(source):
        yield name, source[begin:end]


def _split_constructor_parameters(body: str) -> list[str]:
    match = re.search(r"constructor\(([^)]*)\)", body)
    if not match:
        return []
    parameters = []
    for raw in match.group(1).split(","):
        name = raw.split(":", 1)[0].split("=", 1)[0].strip()
        name = re.sub(r"^(?:private|public|protected|readonly)\s+", "", name)
        if name:
            parameters.append(name)
    return parameters


def _split_call_arguments(source: str, open_paren: int) -> list[str]:
    depth = 0
    index = open_paren
    quote = None
    escaped = False
    while index < len(source):
        char = source[index]
        if quote:
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == quote:
                quote = None
        else:
            if char in "\"\'`":
                quote = char
            elif char == "(":
                depth += 1
            elif char == ")":
                depth -= 1
                if depth == 0:
                    break
        index += 1
    text = source[open_paren + 1 : index]
    arguments = []
    start = 0
    depth = 0
    quote = None
    escaped = False
    for offset, char in enumerate(text):
        if quote:
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == quote:
                quote = None
        else:
            if char in "\"\'`":
                quote = char
            elif char in "([{":
                depth += 1
            elif char in ")]}":
                depth -= 1
            elif char == "," and depth == 0:
                arguments.append(text[start:offset].strip())
                start = offset + 1
    if text.strip():
        arguments.append(text[start:].strip())
    return arguments


def _injected_class_proxies(source: str, spans) -> dict[str, dict[int, str]]:
    """Resolve proxies passed into constructors and stored on `this.<field>`.

    Some ExtHost helpers (test run coordinators, output channels, tree views)
    receive the MainThread proxy as a constructor argument instead of calling
    `getProxy` themselves. Follow `new Class(proxy, ...)` sites until the proxy
    name reaches the stored field.
    """
    names = {name for _, _, name in spans}
    direct: dict[str, dict[str, str]] = {}
    injected: dict[str, dict[str, int]] = {}
    parameters_by_class: dict[str, list[str]] = {}
    bases: dict[str, str] = {}
    for begin, end, name in spans:
        body = source[begin:end]
        header = re.search(r"class\s+" + re.escape(name) + r"\s+extends\s+([\w$]+)", body)
        if header:
            bases[name] = header.group(1)
        direct[name] = {
            match.group(1): match.group(2)
            for match in re.finditer(
                r"this\.(#?[\w$]+)\s*=\s*[\w$.#]+\.getProxy\(MainContext\.(\w+)\)",
                body,
            )
        }
        parameters = _split_constructor_parameters(body)
        parameters_by_class[name] = parameters
        fields = {}
        for index, parameter in enumerate(parameters):
            for match in re.finditer(
                r"this\.(#?[\w$]+)\s*=\s*" + re.escape(parameter) + r"\s*;",
                body,
            ):
                fields[match.group(1)] = index
        injected[name] = fields

    instantiations = []
    pattern = re.compile(r"\bnew\s+([A-Za-z_$][\w$]*)\s*\(")
    for match in pattern.finditer(source):
        if match.group(1) in names:
            instantiations.append(
                (match.start(), match.group(1), _split_call_arguments(source, match.end() - 1))
            )

    spans_sorted = sorted(spans)
    starts = [span[0] for span in spans_sorted]

    def owner(position: int) -> str | None:
        index = bisect.bisect_right(starts, position) - 1
        while index >= 0:
            begin, end, name = spans_sorted[index]
            if begin <= position < end:
                return name
            index -= 1
        return None

    resolved: dict[str, dict[int, str]] = {name: {} for name in names}
    field_proxies: dict[str, dict[str, str]] = {}
    for _ in range(10):
        changed = False
        field_proxies = {}
        for name in names:
            fields = dict(direct[name])
            for field, index in injected[name].items():
                if index in resolved[name]:
                    fields[field] = resolved[name][index]
            field_proxies[name] = fields
        for name in names:
            base = bases.get(name)
            if base not in field_proxies:
                continue
            for field, proxy in field_proxies[base].items():
                if field not in field_proxies[name]:
                    field_proxies[name][field] = proxy
                    changed = True
        for position, target, arguments in instantiations:
            enclosing = owner(position)
            fields = field_proxies.get(enclosing, {}) if enclosing else {}
            for index, argument in enumerate(arguments):
                proxy = None
                field = re.match(r"^this\.(#?[\w$]+)$", argument)
                if field:
                    proxy = fields.get(field.group(1))
                if proxy is None:
                    direct_call = re.search(r"getProxy\(MainContext\.(\w+)\)", argument)
                    if direct_call:
                        proxy = direct_call.group(1)
                if proxy is None:
                    bare = re.match(r"^(?:this\.)?(#?[\w$]+)$", argument)
                    if bare:
                        proxy = fields.get(bare.group(1))
                if not proxy:
                    continue
                current = resolved[target]
                if index not in current:
                    current[index] = proxy
                    changed = True
                elif current[index] != proxy and current[index] != "*":
                    current[index] = "*"
                    changed = True
        if not changed:
            break
    return resolved, field_proxies, parameters_by_class


def called_methods(source: str) -> dict[str, dict[str, set[str]]]:
    """Map proxy name -> method -> classes that call it.

    Aliases resolve to the nearest preceding assignment of the same local name
    inside the owning class, or inside the enclosing top-level function for
    call sites outside any class (for example the quick-input proxy).
    Constructor-injected proxies are resolved separately by following `new`
    expressions from the class that owns the proxy field.
    """
    spans = list(class_spans(source))
    functions = list(function_spans(source))
    aliases = [
        (match.start(), match.group(1).split(".")[-1], match.group(2))
        for match in ALIAS.finditer(source)
    ]
    calls: dict[str, dict[str, set[str]]] = defaultdict(lambda: defaultdict(set))

    def enclosing(spans_to_check, position: int):
        for span in spans_to_check:
            if span[0] <= position < span[1]:
                return span
        return None

    def resolve(position: int) -> tuple[int, str]:
        span = enclosing(spans, position)
        if span:
            return span[0], span[1], span[2]
        return 0, len(source), "top-level"

    def owner(position: int, variable: str, low: int, high: int):
        found = None
        call_class = enclosing(spans, position)
        call_function = enclosing(functions, position)
        for begin, alias, proxy in aliases:
            if alias != variable or begin > position:
                continue
            alias_class = enclosing(spans, begin)
            alias_function = enclosing(functions, begin)
            if alias_class is not None:
                if alias_class != call_class or begin < low or begin >= high:
                    continue
            elif alias_function is not None:
                if alias_function != call_function:
                    continue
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

    resolved, field_proxies, parameters_by_class = _injected_class_proxies(source, spans)
    for begin, end, name in spans:
        body = source[begin:end]
        for field, proxy in field_proxies.get(name, {}).items():
            if not proxy or proxy == "*":
                continue
            for match in re.finditer(
                r"(?:this|that)\." + re.escape(field) + r"\s*\.\s*(\$[\w$]+)\s*\(",
                body,
            ):
                calls[proxy][match.group(1)].add(name)
        for alias_match in re.finditer(
            r"(?:const|let|var)\s+([\w$]+)\s*=\s*this\.(#?[\w$]+)\s*;",
            body,
        ):
            proxy = field_proxies.get(name, {}).get(alias_match.group(2))
            if not proxy or proxy == "*":
                continue
            alias = alias_match.group(1)
            for match in re.finditer(
                r"(?<![\w$.#])" + re.escape(alias) + r"\s*\.\s*(\$[\w$]+)\s*\(",
                body,
            ):
                calls[proxy][match.group(1)].add(name)
        parameters = parameters_by_class.get(name, [])
        for index, proxy in resolved.get(name, {}).items():
            if not proxy or proxy == "*" or index >= len(parameters):
                continue
            parameter = parameters[index]
            for match in re.finditer(
                r"(?<![\w$.#])"
                + re.escape(parameter)
                + r"\s*\.\s*(\$[\w$]+)\s*\(",
                body,
            ):
                calls[proxy][match.group(1)].add(name)
    return calls


# Calls made through dynamic authentication-provider construction and a
# helper-function proxy argument that the static resolver cannot follow.
# They were observed in the pinned bundle and the live integration gate.
MANUAL_SURFACE: dict[str, list[str]] = {
    "MainThreadAuthentication": [
        "$promptForResourceClientSecret",
        "$setSessionsForDynamicAuthProvider",
        "$showContinueNotification",
        "$showDeviceCodeModal",
        "$waitForUriHandler",
    ],
    "MainThreadTesting": ["$updateTestRunConfig"],
}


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
        manual_lines = []
        for proxy, methods in MANUAL_SURFACE.items():
            if proxy not in table:
                continue
            recorded = {
                method
                for entry in report
                if entry["proxy"] == proxy
                for method in entry["methods"]
            }
            manual_lines.extend(
                f"{table[proxy][0]} {proxy} {method}"
                for method in methods
                if method not in recorded
            )
        if manual_lines:
            lines.extend(
                [
                    "",
                    "# Calls reached through dynamic provider construction and helper-function",
                    "# proxy arguments that the static resolver does not follow; verified by the",
                    "# live integration gate against the pinned host bundle.",
                ]
            )
            lines.extend(manual_lines)
        with open(arguments.fixture, "w", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
        print(f"wrote {arguments.fixture} ({len(lines) - 3} entries)")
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
