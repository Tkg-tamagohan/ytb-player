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


def module_name_of(path: Path) -> str:
    rel = path.relative_to(SRC)
    return rel.parts[0].removesuffix(".rs")


def strip_cfg_test(text: str) -> str:
    marker = "#[cfg(test)]"
    idx = text.find(marker)
    return text[:idx] if idx != -1 else text


def check_layers_and_cycles() -> list[str]:
    errors: list[str] = []
    edges: dict[str, set[str]] = {}
    rs_files = sorted(SRC.rglob("*.rs"))
    known_mods = {module_name_of(p) for p in rs_files}

    for path in rs_files:
        src_mod = module_name_of(path)
        body = strip_cfg_test(path.read_text(encoding="utf-8"))
        if "\ufffd" in body:
            errors.append(f"U+FFFD replacement char found in {path}")
        refs = {
            match.group(1)
            for match in re.finditer(r"\bcrate::([a-zA-Z0-9_]+)", body)
            if match.group(1) in known_mods and match.group(1) != src_mod
        }
        edges.setdefault(src_mod, set()).update(refs)

    for upper, deps in edges.items():
        for dep in deps:
            if upper in SHARED and dep not in SHARED:
                errors.append(f"shared module '{upper}' must not depend on '{dep}'")
            if upper not in UPPER and upper not in SHARED and dep in UPPER:
                errors.append(f"domain module '{upper}' must not depend on upper '{dep}'")

    visiting: set[str] = set()
    visited: set[str] = set()

    def dfs(node: str, stack: list[str]) -> None:
        visiting.add(node)
        for nxt in sorted(edges.get(node, ())):
            if nxt in UPPER:
                continue
            if nxt in visiting:
                cycle = " -> ".join(stack[stack.index(nxt) :] + [nxt])
                errors.append(f"module dependency cycle: {cycle}")
            elif nxt not in visited:
                dfs(nxt, stack + [nxt])
        visiting.remove(node)
        visited.add(node)

    for mod in sorted(edges):
        if mod not in UPPER and mod not in visited:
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
