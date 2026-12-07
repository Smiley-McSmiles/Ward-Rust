#!/usr/bin/env python3
"""Convert model cards from the JSON layout (opencode-xmpp's models/ folder) to Ward's TOML cards.

    tools/cards_to_toml.py SRC_ROOT DST_ROOT

SRC_ROOT holds admin/, guest/ and root *.json cards.  Each card becomes one ``<id>.toml`` in the same
tier folder under DST_ROOT; a ``default.json`` becomes ``default.toml``.  Only id, name, base_model_id and
params.system are kept.  Stdlib only, so it runs on any Python 3.11+.
"""

from __future__ import annotations

import json
import os
import re
import sys

TIERS = ("", "admin", "guest")


def _multiline(text: str) -> str:
    """A TOML multi-line basic string.  Escaping every double quote keeps the closing delimiter unambiguous."""
    body = text.replace("\\", "\\\\").replace('"', '\\"').replace("\r", "")
    return '"""\n' + body + '"""'


def _string(text: str) -> str:
    return json.dumps(text, ensure_ascii=False)


def _entries(path: str) -> list[dict]:
    with open(path, encoding="utf-8") as fh:
        data = json.load(fh)
    return data if isinstance(data, list) else [data]


def _card_toml(entry: dict) -> str | None:
    cid = str(entry.get("id") or entry.get("slug") or entry.get("name") or "").strip()
    name = str(entry.get("name") or cid).strip()
    base = str(entry.get("base_model_id") or entry.get("baseModelId") or "").strip() or cid
    if not cid or not base:
        return None
    params = entry.get("params") if isinstance(entry.get("params"), dict) else {}
    system = str(params.get("system") or "").strip()
    lines = [
        "# Converted from opencode-xmpp JSON. Edit freely.",
        "id = " + _string(cid),
        "name = " + _string(name),
        "base_model_id = " + _string(base),
        "",
        "[params]",
        "system = " + _multiline(system),
    ]
    for key, value in params.items():
        if key == "system" or value is None:
            continue
        if isinstance(value, (dict,)) or (isinstance(value, list) and not all(
                isinstance(v, (str, int, float, bool)) for v in value)):
            print("skipped %s.params.%s: not a scalar or list of scalars" % (cid, key), file=sys.stderr)
            continue
        # json.dumps writes TOML-compatible booleans, numbers, strings and arrays
        lines.append("%s = %s" % (key if re.fullmatch(r"[A-Za-z0-9_-]+", key) else _string(key),
                                  json.dumps(value, ensure_ascii=False)))
    lines.append("")
    return "\n".join(lines)


def _safe(name: str) -> str:
    return re.sub(r"[^a-zA-Z0-9._-]+", "-", name).strip("-") or "card"


def convert(src: str, dst: str) -> int:
    written = 0
    for tier in TIERS:
        folder = os.path.join(src, tier)
        if not os.path.isdir(folder):
            continue
        out_dir = os.path.join(dst, tier)
        os.makedirs(out_dir, exist_ok=True)
        for name in sorted(os.listdir(folder)):
            if not name.endswith(".json"):
                continue
            for entry in _entries(os.path.join(folder, name)):
                text = _card_toml(entry)
                if text is None:
                    continue
                stem = "default" if name == "default.json" else _safe(str(entry.get("id") or name[:-5]))
                with open(os.path.join(out_dir, stem + ".toml"), "w", encoding="utf-8") as fh:
                    fh.write(text)
                written += 1
    return written


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    n = convert(argv[1], argv[2])
    print("wrote %d card(s) to %s" % (n, argv[2]))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
