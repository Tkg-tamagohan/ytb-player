#!/usr/bin/env python3
"""ytb-player のモジュール 3 層依存方向とテキスト健全性を検証する。"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "src"

UPPER = {"main", "lib", "cli", "ipc", "session"}
DOMAIN = {"demux", "decode", "clock", "audio", "render", "subtitle", "window", "ytdl", "ffmpeg", "hdr"}
SHARED = {"model", "protocol", "ringbuf", "error"}

CFG_ATTR_START = re.compile(r"#\s*\[\s*cfg\s*\(")
MODULE_REF = re.compile(r"\b(?:crate|ytb_player|super)::([A-Za-z_][A-Za-z0-9_]*)")
MODULE_GROUP_START = re.compile(r"\b(?:crate|ytb_player|super)::\s*\{")
IDENT_CHAR = re.compile(r"[A-Za-z0-9_]")


def module_name_of(path: Path) -> str:
    rel = path.relative_to(SRC)
    return rel.parts[0].removesuffix(".rs")


def blank_range(chars: list[str], start: int, end: int) -> None:
    for index in range(start, end):
        if chars[index] not in "\r\n":
            chars[index] = " "


def scan_normal_quoted(text: str, start: int, quote_index: int, quote: str) -> int:
    index = quote_index + 1
    escaped = False
    while index < len(text):
        char = text[index]
        if escaped:
            escaped = False
        elif char == "\\":
            escaped = True
        elif char == quote:
            return index + 1
        elif char in "\r\n" and quote == "'":
            return start + 1
        index += 1
    return len(text)


def raw_string_end(text: str, start: int) -> int | None:
    index = start
    if text.startswith("rb", start):
        return None
    if text.startswith(("b", "c"), start):
        index += 1
    if index >= len(text) or text[index] != "r":
        return None
    index += 1
    hashes = 0
    while index + hashes < len(text) and text[index + hashes] == "#":
        hashes += 1
    quote_index = index + hashes
    if quote_index >= len(text) or text[quote_index] != '"':
        return None
    terminator = '"' + "#" * hashes
    end = text.find(terminator, quote_index + 1)
    return len(text) if end == -1 else end + len(terminator)


def mask_rust_noncode(text: str) -> str:
    """依存抽出に不要な文字列・文字リテラル・コメントを空白へ置き換える。"""
    chars = list(text)
    index = 0
    while index < len(text):
        char = text[index]
        if text.startswith("//", index):
            end = text.find("\n", index + 2)
            end = len(text) if end == -1 else end
            blank_range(chars, index, end)
            index = end
            continue
        if text.startswith("/*", index):
            depth = 1
            cursor = index + 2
            while cursor < len(text) and depth:
                if text.startswith("/*", cursor):
                    depth += 1
                    cursor += 2
                elif text.startswith("*/", cursor):
                    depth -= 1
                    cursor += 2
                else:
                    cursor += 1
            blank_range(chars, index, cursor)
            index = cursor
            continue
        raw_end = raw_string_end(text, index)
        if raw_end is not None:
            blank_range(chars, index, raw_end)
            index = raw_end
            continue
        if char == '"' or (
            char in "bc" and index + 1 < len(text) and text[index + 1] == '"'
        ):
            quote_index = index if char == '"' else index + 1
            end = scan_normal_quoted(text, index, quote_index, '"')
            blank_range(chars, index, end)
            index = end
            continue
        if char == "'" or (char == "b" and index + 1 < len(text) and text[index + 1] == "'"):
            quote_index = index if char == "'" else index + 1
            first = quote_index + 1
            end: int | None = None
            if first < len(text) and text[first] == "\\":
                cursor = first + 2
                limit = min(len(text), first + 13)
                while cursor < limit:
                    if text[cursor] == "'":
                        end = cursor + 1
                        break
                    if text[cursor] in "\r\n":
                        break
                    cursor += 1
            elif first + 1 < len(text) and text[first + 1] == "'":
                end = first + 2
            if end is not None:
                blank_range(chars, index, end)
                index = end
                continue
        index += 1
    return "".join(chars)


def find_matching_paren(masked: str, open_index: int) -> int:
    depth = 0
    for index in range(open_index, len(masked)):
        if masked[index] == "(":
            depth += 1
        elif masked[index] == ")":
            depth -= 1
            if depth == 0:
                return index
    return len(masked) - 1


def cfg_attribute_end(masked: str, match: re.Match[str]) -> tuple[int, str]:
    open_paren = match.end() - 1
    close_paren = find_matching_paren(masked, open_paren)
    cursor = close_paren + 1
    while cursor < len(masked) and masked[cursor].isspace():
        cursor += 1
    if cursor < len(masked) and masked[cursor] == "]":
        cursor += 1
    return cursor, masked[open_paren + 1 : close_paren]


def split_cfg_parts(input_text: str) -> list[str]:
    parts: list[str] = []
    depth = 0
    start = 0
    for index, char in enumerate(input_text):
        if char == "(":
            depth += 1
        elif char == ")":
            depth = max(0, depth - 1)
        elif char == "," and depth == 0:
            parts.append(input_text[start:index].strip())
            start = index + 1
    parts.append(input_text[start:].strip())
    return [part for part in parts if part]


def unwrap_cfg_call(expr: str, name: str) -> str | None:
    if not expr.startswith(name):
        return None
    rest = expr[len(name) :].lstrip()
    if not rest.startswith("(") or not rest.endswith(")"):
        return None
    return rest[1:-1]


def cfg_mentions_test(expr: str) -> bool:
    expr = expr.strip()
    if expr == "test":
        return True
    if unwrap_cfg_call(expr, "not") is not None:
        return False
    inner = unwrap_cfg_call(expr, "all")
    if inner is not None:
        return any(cfg_mentions_test(part) for part in split_cfg_parts(inner))
    inner = unwrap_cfg_call(expr, "any")
    if inner is not None:
        parts = split_cfg_parts(inner)
        return bool(parts) and all(cfg_mentions_test(part) for part in parts)
    return False


def skip_attribute(masked: str, start: int) -> int:
    if not masked.startswith("#", start):
        return start
    cursor = start + 1
    while cursor < len(masked) and masked[cursor].isspace():
        cursor += 1
    if cursor >= len(masked) or masked[cursor] != "[":
        return start
    depth = 0
    while cursor < len(masked):
        if masked[cursor] == "[":
            depth += 1
        elif masked[cursor] == "]":
            depth -= 1
            if depth == 0:
                return cursor + 1
        cursor += 1
    return len(masked)


def balanced_brace_end(masked: str, open_index: int) -> int:
    depth = 0
    cursor = open_index
    while cursor < len(masked):
        if masked[cursor] == "{":
            depth += 1
        elif masked[cursor] == "}":
            depth -= 1
            if depth == 0:
                return cursor + 1
        cursor += 1
    return len(masked)


def is_semicolon_terminated_item(prefix: str) -> bool:
    tokens = re.findall(r"\b[A-Za-z_][A-Za-z0-9_]*\b", prefix)
    if any(token in {"fn", "mod", "impl", "trait", "enum", "struct", "union"} for token in tokens):
        return False
    return any(token in {"use", "const", "static", "type", "extern"} for token in tokens)


def find_item_end(masked: str, start: int) -> int:
    cursor = start
    while cursor < len(masked):
        while cursor < len(masked) and masked[cursor].isspace():
            cursor += 1
        if cursor < len(masked) and masked.startswith("#", cursor):
            next_cursor = skip_attribute(masked, cursor)
            if next_cursor != cursor:
                cursor = next_cursor
                continue
        break

    item_start = cursor
    paren_depth = 0
    bracket_depth = 0
    while cursor < len(masked):
        char = masked[cursor]
        if char == "(":
            paren_depth += 1
        elif char == ")":
            paren_depth = max(0, paren_depth - 1)
        elif char == "[":
            bracket_depth += 1
        elif char == "]":
            bracket_depth = max(0, bracket_depth - 1)
        elif paren_depth == 0 and bracket_depth == 0:
            if char == ";":
                return cursor + 1
            if char == "{":
                end = balanced_brace_end(masked, cursor)
                if is_semicolon_terminated_item(masked[item_start:cursor]):
                    cursor = end
                    continue
                return end
        cursor += 1
    return len(masked)


def strip_cfg_test(text: str) -> str:
    """テスト専用 cfg が付いた単一アイテムだけを除去し、後続の本番コードを残す。"""
    masked = mask_rust_noncode(text)
    removals: list[tuple[int, int]] = []
    for match in CFG_ATTR_START.finditer(masked):
        attr_end, expr = cfg_attribute_end(masked, match)
        if not cfg_mentions_test(expr):
            continue
        removals.append((match.start(), find_item_end(masked, attr_end)))

    output: list[str] = []
    cursor = 0
    for start, end in removals:
        if start < cursor:
            continue
        output.append(text[cursor:start])
        cursor = end
    output.append(text[cursor:])
    return "".join(output)


def grouped_module_refs(masked: str, known_mods: set[str], src_mod: str) -> set[str]:
    refs: set[str] = set()
    for match in MODULE_GROUP_START.finditer(masked):
        open_index = match.end() - 1
        depth = 1
        cursor = open_index + 1
        expect_module = True
        while cursor < len(masked) and depth:
            char = masked[cursor]
            if char == "{":
                depth += 1
            elif char == "}":
                depth -= 1
            elif depth == 1:
                if expect_module:
                    if char.isspace():
                        pass
                    elif char.isalpha() or char == "_":
                        end = cursor + 1
                        while end < len(masked) and IDENT_CHAR.fullmatch(masked[end]):
                            end += 1
                        module = masked[cursor:end]
                        if module in known_mods and module != src_mod:
                            refs.add(module)
                        expect_module = False
                        cursor = end
                        continue
                    else:
                        expect_module = False
                elif char == ",":
                    expect_module = True
            cursor += 1
    return refs


def dependency_refs(text: str, known_mods: set[str], src_mod: str) -> set[str]:
    masked = mask_rust_noncode(text)
    refs = {
        match.group(1)
        for match in MODULE_REF.finditer(masked)
        if match.group(1) in known_mods and match.group(1) != src_mod
    }
    refs.update(grouped_module_refs(masked, known_mods, src_mod))
    return refs


def check_layers_and_cycles() -> list[str]:
    errors: list[str] = []
    edges: dict[str, set[str]] = {}
    rs_files = sorted(SRC.rglob("*.rs"))
    known_mods = {module_name_of(p) for p in rs_files}
    classified = UPPER | DOMAIN | SHARED

    if known_mods != classified:
        missing = sorted(classified - known_mods)
        extra = sorted(known_mods - classified)
        if missing:
            errors.append(f"classified modules missing from src/: {', '.join(missing)}")
        if extra:
            errors.append(f"unclassified modules found in src/: {', '.join(extra)}")

    for path in rs_files:
        src_mod = module_name_of(path)
        raw_text = path.read_text(encoding="utf-8")
        if "\ufffd" in raw_text:
            errors.append(f"U+FFFD replacement char found in {path}")
        body = strip_cfg_test(raw_text)
        refs = dependency_refs(body, known_mods, src_mod)
        edges.setdefault(src_mod, set()).update(refs)

    for src_mod, deps in edges.items():
        for dep in deps:
            if src_mod in SHARED and dep not in SHARED:
                errors.append(f"shared module '{src_mod}' must not depend on '{dep}'")
            if src_mod in DOMAIN and dep in UPPER:
                errors.append(f"domain module '{src_mod}' must not depend on upper '{dep}'")

    color: dict[str, str] = {}

    def dfs(node: str, stack: list[str]) -> None:
        color[node] = "visiting"
        for nxt in sorted(edges.get(node, ())):
            if color.get(nxt) == "visiting":
                cycle = " -> ".join(stack[stack.index(nxt) :] + [nxt])
                errors.append(f"module dependency cycle: {cycle}")
            elif color.get(nxt) != "visited":
                dfs(nxt, stack + [nxt])
        color[node] = "visited"

    for mod in sorted(edges):
        if color.get(mod) is None:
            dfs(mod, [mod])

    return errors


def main() -> int:
    errors = check_layers_and_cycles()
    if errors:
        for error in errors:
            print(f"[ERROR] {error}")
        return 1
    print("[OK] layer and cycle checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
