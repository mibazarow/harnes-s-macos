#!/usr/bin/env python3
"""Generate the 88-tool Rust catalog from Core/Agent/ToolDefinitions.swift.

Reads Swift read-only, parses the literal schema dictionaries into JSON, and writes
src-tauri/src/tools/catalog.rs. Run from TAURI_PORT: python3 scripts/gen_catalog.py
"""
from __future__ import annotations

import json
import re
from pathlib import Path

PORT = Path(__file__).resolve().parent.parent
REPO = PORT / "SWIFT_OLD"
SOURCE = REPO / "Core/Agent/ToolDefinitions.swift"
TARGET = PORT / "src-tauri/src/tools/catalog.rs"
CONCURRENCY_SAFE = {
    "fs_read", "fs_list", "fs_grep", "fs_glob", "fs_tree", "read_many",
    "search_code", "memory_search", "websearch", "webfetch",
}

# OS-neutral wording: the Swift source is macOS-first, the catalog is shared with Linux.
REPLACEMENTS = [
    ("AX tree, search, press or focus by path", "Accessibility tree, search, press or focus by path"),
    ("read the Notification Center via AX", "read the notification center via accessibility tree"),
    ("AX tree", "accessibility tree"),
    ("Needs the Accessibility grant", "Needs accessibility access"),
    ("Needs Accessibility", "Needs accessibility access"),
    ("Check Accessibility and Screen Recording grants", "Check accessibility access and screen recording permissions"),
    ("System Events is refused by TCC", "System Events is refused by system permissions"),
    ("TCC", "system permissions"),
    ("Run macOS Shortcuts by name (list, run, view); this is the text channel for Calendar, Mail and other app actions.",
     "Run host automation shortcuts by name (list, run, view); on Linux these are .desktop applications from the menu."),
    ("Run AppleScript or JXA against an application dictionary (Safari, Finder, Mail).",
     "Run a host automation script (macOS: AppleScript/JXA; Linux: shell) against an application."),
    ("Extract text via Vision.", "Extract text via host OCR engine."),
    ("cmd+v", "paste combo"),
    ("Also Spaces, Mission Control and Stage Manager.", "Also virtual desktops."),
    ("through the Spotlight index", "through the system file index"),
    ("Login item, launch agents, Time Machine status", "Autostart item, autostart entries, backup status"),
    ("Login item", "Autostart item"),
    ("LaunchAgents", "autostart entries"),
    ("launch agents", "autostart entries"),
    ("Time Machine", "backup status"),
    ("Notification Center", "notification center"),
    ("screen points", "screen coordinates"),
    ("mount or unmount a DMG", "mount or unmount a disk image"),
    ("bundle id", "app id"),
    ("disable SIP", "disable system protection"),
    ("bounds in points and pixels", "bounds in pixels"),
]


def neutralize(text: str) -> str:
    for old, new in REPLACEMENTS:
        text = text.replace(old, new)
    return text


def neutralize_schema(value):
    if isinstance(value, list):
        return [neutralize_schema(item) for item in value]
    if isinstance(value, dict):
        result = {}
        for key, item in value.items():
            if key == "description" and isinstance(item, str):
                result[key] = neutralize(item)
            else:
                result[key] = neutralize_schema(item)
        return result
    return value


class Parser:
    def __init__(self, text: str):
        self.s = text
        self.i = 0

    def ws(self):
        while self.i < len(self.s) and self.s[self.i].isspace():
            self.i += 1

    def value(self):
        self.ws()
        ch = self.s[self.i]
        if ch == '"':
            return self.string()
        if ch == '[':
            return self.bracket()
        if ch == '-' or ch.isdigit():
            m = re.compile(r'-?\d+(?:\.\d+)?').match(self.s, self.i)
            self.i = m.end()
            return float(m.group()) if '.' in m.group() else int(m.group())
        m = re.compile(r'[A-Za-z_][A-Za-z0-9_]*').match(self.s, self.i)
        if m is None:
            raise ValueError(f"unexpected {self.s[self.i:self.i+20]!r} near {self.s[max(0,self.i-60):self.i+60]!r}")
        word = m.group()
        self.i = m.end()
        if word == 'true':
            return True
        if word == 'false':
            return False
        if word == 'nil':
            return None
        return word

    def string(self):
        start = self.i
        self.i += 1
        while self.i < len(self.s):
            if self.s[self.i] == '\\':
                self.i += 2
                continue
            if self.s[self.i] == '"':
                self.i += 1
                token = self.s[start:self.i]
                token = token.replace("\\'", "'")
                return json.loads(token)
            self.i += 1
        raise ValueError("unterminated string")

    def bracket(self):
        self.i += 1
        self.ws()
        if self.s[self.i] == ':':
            self.i += 1
            self.ws()
            assert self.s[self.i] == ']'
            self.i += 1
            return {}
        if self.s[self.i] == ']':
            self.i += 1
            return []
        # Dictionary if the first item is "key": ... ; array otherwise.
        save = self.i
        if self.s[self.i] == '"':
            self.string()
            self.ws()
            is_dict = self.i < len(self.s) and self.s[self.i] == ':'
        else:
            is_dict = False
        self.i = save
        result = {}
        items = []
        while True:
            self.ws()
            if self.s[self.i] == ']':
                self.i += 1
                return result if is_dict else items
            if is_dict:
                key = self.string()
                self.ws()
                assert self.s[self.i] == ':'
                self.i += 1
                result[key] = self.value()
            else:
                items.append(self.value())
            self.ws()
            if self.s[self.i] == ',':
                self.i += 1
                continue
            assert self.s[self.i] == ']'
            self.i += 1
            return result if is_dict else items


def extract_blocks(text: str):
    starts = [m.start() for m in re.finditer(r'ToolDefinition\(', text)]
    for n, start in enumerate(starts):
        end = starts[n + 1] if n + 1 < len(starts) else text.find("private static func schema", start)
        yield text[start:end]


def balanced(text: str, start: int) -> str:
    depth = 0
    in_string = False
    escape = False
    for index in range(start, len(text)):
        ch = text[index]
        if in_string:
            if escape:
                escape = False
            elif ch == '\\':
                escape = True
            elif ch == '"':
                in_string = False
            continue
        if ch == '"':
            in_string = True
        elif ch == '(':
            depth += 1
        elif ch == ')':
            depth -= 1
            if depth == 0:
                return text[start + 1:index]
    raise ValueError("unbalanced")


def main() -> int:
    text = SOURCE.read_text(encoding="utf-8")
    rows = []
    for block in extract_blocks(text):
        name = re.search(r'name: "([^"]+)"', block).group(1)
        exp_match = re.search(r'exposure: \.(\w+)', block)
        exposure = exp_match.group(1) if exp_match else "normal"
        desc_literal = re.search(r'description: ("(?:\\.|[^"\\])*")', block).group(1)
        description = neutralize(json.loads(desc_literal.replace("\\'", "'")))
        p = block.find("parameters: schema(")
        inner = balanced(block, p + len("parameters: schema"))
        # parser needs the outer dict literal: wrap as array [inner] then split.
        # schema(properties, required: [...]) — split top-level comma after first arg.
        depth = 0
        in_string = False
        escape = False
        split_at = None
        for index, ch in enumerate(inner):
            if in_string:
                if escape:
                    escape = False
                elif ch == '\\':
                    escape = True
                elif ch == '"':
                    in_string = False
                continue
            if ch == '"':
                in_string = True
            elif ch in '[(':
                depth += 1
            elif ch in '])':
                depth -= 1
            elif ch == ',' and depth == 0:
                split_at = index
                break
        props_text = inner[:split_at].strip()
        req_text = inner[split_at + 1:].strip()
        assert req_text.startswith("required:"), req_text
        try:
            properties = Parser(props_text).value()
            required = Parser(req_text[len("required:"):].strip()).value()
        except Exception as error:
            print("parse failure in", name, "at", error)
            print(repr(props_text[:300]))
            raise
        schema = neutralize_schema({"type": "object", "properties": properties, "required": required})
        if name == "launchd":
            # Linux backend supports only login item and autostart/agents listing.
            description = "Autostart item on/off and list autostart entries and user services."
            schema["properties"]["action"]["enum"] = ["login_item", "agents"]
            if "value" in schema["properties"]:
                schema["properties"]["value"]["description"] = "login_item on/off"
            if "limit" in schema["properties"]:
                schema["properties"]["limit"]["description"] = "agents default 60"
            schema["properties"].pop("path", None)
        rows.append((name, exposure, description, schema))

    assert len(rows) == 88, f"expected 88 tools, got {len(rows)}"
    counts = {kind: sum(1 for row in rows if row[1] == kind) for kind in ("core", "normal", "deferred")}
    assert counts == {"core": 14, "normal": 10, "deferred": 64}, counts

    lines = [
        "// @generated by TAURI_PORT/scripts/gen_catalog.py from Core/Agent/ToolDefinitions.swift",
        "// Do not edit by hand. The JSON parameters string is sent to providers verbatim.",
        "",
        "#[derive(Debug, Clone, Copy)]",
        "pub struct ToolDef {",
        "    pub name: &'static str,",
        "    pub exposure: Exposure,",
        "    pub description: &'static str,",
        "    pub parameters_json: &'static str,",
        "    pub concurrency_safe: bool,",
        "}",
        "",
        "#[derive(Debug, Clone, Copy, PartialEq, Eq)]",
        "pub enum Exposure { Core, Normal, Deferred }",
        "",
        "pub static DEFINITIONS: &[ToolDef] = &[",
    ]
    for name, exposure, description, schema in rows:
        exp = {"core": "Exposure::Core", "normal": "Exposure::Normal", "deferred": "Exposure::Deferred"}[exposure]
        desc_js = json.dumps(description, ensure_ascii=False)
        params = json.dumps(schema, ensure_ascii=False, separators=(",", ":"))
        assert '"###' not in params
        lines += [
            "    ToolDef {",
            f"        name: {json.dumps(name)},",
            f"        exposure: {exp},",
            f"        description: {json.dumps(description, ensure_ascii=False)},",
            f"        parameters_json: r###\"{params}\"###,",
            f"        concurrency_safe: {'true' if name in CONCURRENCY_SAFE else 'false'},",
            "    },",
        ]
    lines.append("];")
    lines.append("")
    TARGET.parent.mkdir(parents=True, exist_ok=True)
    TARGET.write_text("\n".join(lines), encoding="utf-8")
    print(f"generated {len(rows)} tools ({counts}) -> {TARGET}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
