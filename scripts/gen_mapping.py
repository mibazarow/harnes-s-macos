#!/usr/bin/env python3
"""Generate the Swift -> Rust -> test map in TAURI_PORT/NOTES.md.

Reads the Swift source tree outside TAURI_PORT (read-only), counts lines of every
Swift file in App/Core/Models/Services/Storage/UI, assigns the planned Rust module,
and replaces the block between MAPPING:START / MAPPING:END in NOTES.md.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

PORT = Path(__file__).resolve().parent.parent
REPO = PORT / "SWIFT_OLD"
SWIFT_DIRS = ["App", "Core", "Models", "Services", "Storage", "UI"]


def snake(name: str) -> str:
    name = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", name)
    name = re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1_\2", name)
    name = name.replace("-", "_").replace("+", "_").lower()
    return re.sub(r"_+", "_", name).strip("_")


def rust_module(rel: str) -> str:
    parts = rel.split("/")
    top, stem = parts[0], Path(parts[-1]).stem
    base = snake(stem)
    if top == "App":
        return f"window::{base}"
    if top == "UI":
        sub = snake(parts[1]) if len(parts) > 2 else "ui"
        return f"ui::{sub}::{base}"
    if top == "Models":
        return f"models::{base}"
    if top == "Services":
        return f"services::{base}"
    if top == "Storage":
        return f"storage::{base}"
    if top == "Core":
        area = snake(parts[1]) if len(parts) > 2 else "core"
        if area == "llm":
            return f"llm::{base}"
        if area == "agent":
            if stem.startswith("ToolRegistry+"):
                return f"tools::registry_{snake(stem.split('+', 1)[1])}"
            if stem == "ToolRegistry":
                return "tools::registry"
            if stem == "ToolDefinitions":
                return "tools::definitions"
            return f"agent::{base}"
        if area == "skills":
            return f"services::skills::{base}"
        if area == "commands":
            return f"commands::{base}"
        if area == "style":
            return f"style::{base}"
        if area == "theme":
            return f"ui::theme::{base}"
        if area == "highlight":
            return f"ui::highlight::{base}"
        if area == "mcp":
            return f"services::mcp::{base}"
        if area == "app":
            return f"app::{base}"
        return f"core::{area}::{base}"
    return base


def swift_test_for(rel: str) -> str:
    stem = Path(rel).stem
    base = stem.split("+", 1)[0]
    candidates = [
        f"{base}Tests.swift",
        f"{base}Test.swift",
    ]
    tests_dir = REPO / "Tests"
    if tests_dir.exists():
        names = {path.name for path in tests_dir.glob("*.swift")}
        for candidate in candidates:
            if candidate in names:
                return f"Tests/{candidate}"
        # A prefix match catches plural/suffix test files (MemoryLinkTests etc.).
        matches = sorted(name for name in names if name.startswith(base) and "Tests" in name)
        if matches:
            return f"Tests/{matches[0]}"
    return f"src-tauri/tests/{snake(base)}_test.rs (план)"


def main() -> int:
    rows = []
    for directory in SWIFT_DIRS:
        root = REPO / directory
        for path in sorted(root.rglob("*.swift")):
            rel = path.relative_to(PORT).as_posix()
            lines = len(path.read_text(encoding="utf-8").splitlines())
            rows.append((rel, lines, rust_module(rel), swift_test_for(rel)))

    if len(rows) != 209:
        print(f"warning: expected 209 Swift files, found {len(rows)}", file=sys.stderr)

    table = [
        "| # | Swift-файл | Строк | Rust-модуль (план) | Тест / эталон |",
        "|---:|---|---:|---|---|",
    ]
    for index, (rel, lines, module, test) in enumerate(rows, 1):
        table.append(f"| {index} | `{rel}` | {lines} | `{module}` | `{test}` |")
    generated = "\n".join(table) + "\n"

    notes = PORT / "NOTES.md"
    text = notes.read_text(encoding="utf-8")
    pattern = re.compile(
        r"(<!-- MAPPING:START -->\n?).*?(\n?<!-- MAPPING:END -->)", re.DOTALL
    )
    if not pattern.search(text):
        print("MAPPING markers not found in NOTES.md", file=sys.stderr)
        return 1
    text = pattern.sub(lambda match: match.group(1) + generated + match.group(2), text)
    notes.write_text(text, encoding="utf-8")
    print(f"mapped {len(rows)} Swift files, {sum(row[1] for row in rows)} lines -> {notes}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
