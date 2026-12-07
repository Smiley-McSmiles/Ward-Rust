#!/usr/bin/env python3
"""Write packaging/flatpak/cargo-sources.json from Cargo.lock for offline Flatpak builds."""

from __future__ import annotations

import json
import os
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LOCK = os.path.join(ROOT, "Cargo.lock")
OUT = os.path.join(ROOT, "packaging", "flatpak", "cargo-sources.json")

CARGO_CONFIG = (
    "[source.crates-io]\n"
    'replace-with = "vendored-sources"\n\n'
    "[source.vendored-sources]\n"
    'directory = "vendor"\n'
)


def main() -> int:
    with open(LOCK, "rb") as fh:
        lock = tomllib.load(fh)
    sources: list[dict[str, str]] = []
    crates = 0
    for pkg in lock.get("package", []):
        checksum = pkg.get("checksum")
        if not checksum:
            continue
        name = pkg["name"]
        version = pkg["version"]
        dest = f"vendor/{name}-{version}"
        sources.append({
            "type": "archive",
            "archive-type": "tar-gzip",
            "url": f"https://static.crates.io/crates/{name}/{name}-{version}.crate",
            "sha256": checksum,
            "dest": dest,
        })
        sources.append({
            "type": "inline",
            "contents": json.dumps({"package": checksum, "files": {}}),
            "dest": dest,
            "dest-filename": ".cargo-checksum.json",
        })
        crates += 1
    sources.append({
        "type": "inline",
        "contents": CARGO_CONFIG,
        "dest": ".cargo",
        "dest-filename": "config.toml",
    })
    with open(OUT, "w", encoding="utf-8") as fh:
        json.dump(sources, fh, indent=2)
        fh.write("\n")
    print(f"wrote {OUT} ({crates} crates)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
