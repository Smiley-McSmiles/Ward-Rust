#!/usr/bin/env python3
"""Set the Ward version across Cargo.toml, data/ward.1, po/ward.pot, metainfo, and CHANGELOG.md.

    tools/set_version.py 1.1.5 [--note "what changed"]      (package.sh --version 1.1.5 does this first)

Pre-releases are written like 1.2.0-rc1 (also -alpha2, -beta1).
"""

from __future__ import annotations

import os
import re
import sys
import time

VERSION_RE = r"\d+\.\d+\.\d+(?:-(?:rc|alpha|beta|pre|dev)\d*)?"
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
META = "data/io.github.smiley_mcsmiles.Ward.metainfo.xml"


def read(rel: str) -> str:
    with open(os.path.join(ROOT, rel), encoding="utf-8") as fh:
        return fh.read()


def write(rel: str, text: str) -> None:
    with open(os.path.join(ROOT, rel), "w", encoding="utf-8") as fh:
        fh.write(text)


def exists(rel: str) -> bool:
    return os.path.isfile(os.path.join(ROOT, rel))


def sub(rel: str, pattern: str, repl, count: int = 1, flags: int = 0) -> None:
    text = read(rel)
    new, n = re.subn(pattern, repl, text, count=count, flags=flags)
    if n == 0:
        raise SystemExit("set_version: could not find the version in %s" % rel)
    write(rel, new)


def package_versions(version: str) -> dict[str, str]:
    """The version as each package format spells it."""
    m = re.fullmatch(r"(\d+\.\d+\.\d+)(?:-(\w+))?", version)
    if not m:
        raise SystemExit("set_version: %s is not a version" % version)
    base, pre = m.group(1), m.group(2)
    if not pre:
        return {"deb": base, "alpine": base, "plain": base}
    return {"deb": "%s~%s" % (base, pre), "alpine": "%s_%s" % (base, pre), "plain": base + pre}


def workspace_version() -> str:
    text = read("Cargo.toml")
    m = re.search(r'(?ms)^\[workspace\.package\]\s.*?^version\s*=\s*"([^"]+)"', text)
    if not m:
        raise SystemExit("set_version: could not find [workspace.package] version in Cargo.toml")
    return m.group(1)


def set_workspace_version(version: str) -> None:
    text = read("Cargo.toml")
    m = re.search(r'(?ms)(^\[workspace\.package\]\s.*?^version\s*=\s*")([^"]+)(")', text)
    if not m:
        raise SystemExit("set_version: could not find [workspace.package] version in Cargo.toml")
    new = text[: m.start(2)] + version + text[m.end(2) :]
    write("Cargo.toml", new)


def main(argv: list[str]) -> int:
    args = argv[1:]
    note = None
    if "--note" in args:
        i = args.index("--note")
        note = args[i + 1] if i + 1 < len(args) else None
        del args[i : i + 2]
    if len(args) != 1 or not re.fullmatch(VERSION_RE, args[0].lstrip("v")):
        print("usage: set_version.py MAJOR.MINOR.PATCH[-rc1] [--note TEXT]", file=sys.stderr)
        return 2
    version = args[0].lstrip("v")
    old = workspace_version()
    pv, opv = package_versions(version), package_versions(old)
    today = time.strftime("%Y-%m-%d")

    set_workspace_version(version)
    if exists("data/ward.1"):
        sub(
            "data/ward.1",
            r'^\.TH WARD 1 "[^"]*" "Ward v?[^"]+"',
            '.TH WARD 1 "%s" "Ward v%s"' % (time.strftime("%B %Y"), version),
            flags=re.M,
        )
    if exists("po/ward.pot"):
        sub("po/ward.pot", r'"Project-Id-Version: Ward [^\\"]+', '"Project-Id-Version: Ward %s' % version)

    if exists("README.md"):
        readme = read("README.md")
        readme = readme.replace("badge/version-%s-blue.svg" % old, "badge/version-%s-blue.svg" % version)
        readme = readme.replace('alt="Version %s"' % old, 'alt="Version %s"' % version)
        for a, b in (
            ("ward-%s.flatpak" % old, "ward-%s.flatpak" % version),
            ("ward-%s-x86_64.AppImage" % old, "ward-%s-x86_64.AppImage" % version),
            ("ward_%s_amd64.deb" % opv["deb"], "ward_%s_amd64.deb" % pv["deb"]),
            ("ward-%s-1.x86_64.rpm" % opv["deb"], "ward-%s-1.x86_64.rpm" % pv["deb"]),
            ("ward-%s-1-x86_64.pkg.tar.xz" % opv["plain"], "ward-%s-1-x86_64.pkg.tar.xz" % pv["plain"]),
        ):
            readme = readme.replace(a, b)
        write("README.md", readme)

    if exists(META):
        meta = read(META)
        block = re.search(r'    <release version="%s".*?</release>\n' % re.escape(version), meta, re.S)
        if block and not meta.startswith(block.group(0), meta.index("  <releases>\n") + len("  <releases>\n")):
            meta = meta.replace(block.group(0), "", 1).replace("  <releases>\n", "  <releases>\n" + block.group(0), 1)
            write(META, meta)
        if not block:
            entry = (
                '    <release version="%s" date="%s"%s>\n      <description>\n        <p>%s</p>\n'
                '      </description>\n    </release>\n'
            ) % (version, today, ' type="development"' if "-" in version else "", note or "Release %s" % version)
            write(META, meta.replace("  <releases>\n", "  <releases>\n" + entry, 1))
            print("added release %s to the metainfo" % version)

    if exists("CHANGELOG.md"):
        changelog = read("CHANGELOG.md")
        if not re.search(r"^## v?%s\b" % re.escape(version), changelog, re.M):
            section = "## v%s (%s)\n\n%s\n\n" % (version, today, note or "Release %s" % version)
            changelog = re.sub(r"^(## )", section.replace("\\", "\\\\") + r"\1", changelog, count=1, flags=re.M)
            write("CHANGELOG.md", changelog)
            print("added a CHANGELOG.md section for %s - write its notes" % version)

    print("version set to %s" % version)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
