#!/usr/bin/env python3
"""Remove Tauri-auto-added tray dependency that ksni does not need.

Tauri's bundler appends libayatana-appindicator3-1 whenever tray-icon is
compiled, even with the pure-Rust ksni backend (the binary does not link it).
Run after `pnpm tauri build`:
    python3 scripts/trim_deb_depends.py src-tauri/target/release/bundle/deb/*.deb
"""
from __future__ import annotations

import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

DROP = "libayatana-appindicator3-1"


def trim(deb: Path) -> None:
    work = Path(tempfile.mkdtemp(prefix="harness-deb-"))
    try:
        root = work / "root"
        subprocess.run(["dpkg-deb", "-R", str(deb), str(root)], check=True)
        control = root / "DEBIAN/control"
        lines = control.read_text().splitlines()
        changed = False
        result = []
        for line in lines:
            if line.startswith("Depends:"):
                deps = [item.strip() for item in line.split(":", 1)[1].split(",") if item.strip()]
                kept = [item for item in deps if item != DROP]
                if kept != deps:
                    changed = True
                    line = "Depends: " + ", ".join(kept)
            result.append(line)
        if not changed:
            print(f"{deb}: {DROP} not present, nothing to trim")
            return
        control.write_text("\n".join(result) + "\n")
        tmp_deb = work / deb.name
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-b", str(root), str(tmp_deb)],
            check=True,
            stdout=subprocess.DEVNULL,
        )
        shutil.move(str(tmp_deb), str(deb))
        print(f"{deb}: removed {DROP}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: trim_deb_depends.py <file.deb>", file=sys.stderr)
        return 2
    for name in sys.argv[1:]:
        trim(Path(name))
    return 0


if __name__ == "__main__":
    sys.exit(main())
