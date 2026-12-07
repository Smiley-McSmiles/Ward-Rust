#!/usr/bin/env python3
"""Fill an AppDir for native Rust Ward (GTK 4 + libadwaita, no Python runtime).

usage: mkappimage.py <AppDir with Ward staged under usr/ by install.sh>

Runs on a Debian or Ubuntu build machine (multiarch library folders) with
GTK 4 >= 4.16 and libadwaita >= 1.6. Libraries present on every Linux desktop
(glibc, graphics drivers, X11, Wayland client, ALSA, fontconfig, etc.) remain
on the host per AppImage's excludelist; bundled binaries and shared libraries
resolve each other via $ORIGIN DT_RPATH so LD_LIBRARY_PATH stays unset.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import sysconfig

APPID = "io.github.smiley_mcsmiles.Ward"
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# AppImage excludelist (github.com/AppImageCommunity/pkg2appimage)
EXCLUDE = {
    "ld-linux.so.2", "ld-linux-x86-64.so.2", "ld-linux-aarch64.so.1",
    "libanl.so.1", "libBrokenLocale.so.1", "libcidn.so.1", "libc.so.6",
    "libdl.so.2", "libm.so.6", "libmvec.so.1", "libnss_compat.so.2",
    "libnss_dns.so.2", "libnss_files.so.2", "libnss_hesiod.so.2",
    "libnss_nisplus.so.2", "libnss_nis.so.2", "libpthread.so.0",
    "libresolv.so.2", "librt.so.1", "libthread_db.so.1", "libutil.so.1",
    "libstdc++.so.6", "libgcc_s.so.1",
    "libGL.so.1", "libEGL.so.1", "libGLdispatch.so.0", "libGLX.so.0",
    "libOpenGL.so.0", "libdrm.so.2", "libglapi.so.0", "libgbm.so.1",
    "libvulkan.so.1",
    "libxcb.so.1", "libX11.so.6", "libX11-xcb.so.1", "libxcb-dri3.so.0",
    "libxcb-dri2.so.0", "libwayland-client.so.0",
    "libasound.so.2", "libfontconfig.so.1", "libfreetype.so.6",
    "libharfbuzz.so.0", "libfribidi.so.0", "libcom_err.so.2",
    "libexpat.so.1", "libgpg-error.so.0", "libICE.so.6", "libSM.so.6",
    "libusb-1.0.so.0", "libuuid.so.1", "libz.so.1", "libjack.so.0",
    "libpipewire-0.3.so.0", "libgmp.so.10",
}


def run(*cmd: str, **kw) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, check=True, **kw)


def log(msg: str) -> None:
    print("  " + msg, flush=True)


class Bundle:
    def __init__(self, appdir: str):
        self.appdir = os.path.abspath(appdir)
        self.usr = os.path.join(self.appdir, "usr")
        self.ma = sysconfig.get_config_var("MULTIARCH") or ""
        if not self.ma or not os.path.isdir("/usr/lib/" + self.ma):
            sys.exit("mkappimage.py: needs a Debian or Ubuntu build machine (multiarch library folders)")
        self.syslib = "/usr/lib/" + self.ma
        self.lib = os.path.join(self.usr, "lib", self.ma)
        self.elves: set[str] = set()
        self.libs: dict[str, str] = {}

    def ward(self) -> None:
        """Register the staged native Rust ward binary and drop systemd units from the AppDir."""
        ward_bin = os.path.join(self.usr, "bin", "ward")
        if not os.path.isfile(ward_bin):
            sys.exit("mkappimage.py: expected staged binary at %s" % ward_bin)
        os.chmod(ward_bin, 0o755)
        self.elves.add(ward_bin)
        shutil.rmtree(os.path.join(self.usr, "lib", "systemd"), ignore_errors=True)
        log("binary: usr/bin/ward")

    def gtk_modules(self) -> None:
        """Bundle GIO dconf settings backend and GdkPixbuf loaders (including SVG via librsvg)."""
        for rel in ("gio/modules/libdconfsettings.so",):
            src = os.path.join(self.syslib, rel)
            if os.path.exists(src):
                dest = os.path.join(self.lib, rel)
                os.makedirs(os.path.dirname(dest), exist_ok=True)
                shutil.copy2(src, dest)
                os.chmod(dest, 0o755)
                self.elves.add(dest)

        loaders_src = os.path.join(self.syslib, "gdk-pixbuf-2.0", "2.10.0", "loaders")
        loaders_dest = os.path.join(self.lib, "gdk-pixbuf-2.0", "2.10.0", "loaders")
        if os.path.isdir(loaders_src):
            os.makedirs(loaders_dest, exist_ok=True)
            copied = 0
            for f in sorted(os.listdir(loaders_src)):
                if f.endswith(".so"):
                    dst = os.path.join(loaders_dest, f)
                    shutil.copy2(os.path.join(loaders_src, f), dst)
                    os.chmod(dst, 0o755)
                    self.elves.add(dst)
                    copied += 1
            query_bin = os.path.join(self.syslib, "gdk-pixbuf-2.0", "gdk-pixbuf-query-loaders")
            if os.path.exists(query_bin) and copied:
                cache = run(
                    query_bin,
                    *sorted(os.path.join(loaders_src, f) for f in os.listdir(loaders_src) if f.endswith(".so")),
                    capture_output=True,
                    text=True,
                ).stdout
                rel = "@APPDIR@/usr/lib/%s/gdk-pixbuf-2.0/2.10.0/loaders" % self.ma
                with open(os.path.join(self.lib, "gdk-pixbuf-2.0", "2.10.0", "loaders.cache.in"), "w") as fh:
                    fh.write(cache.replace(loaders_src, rel))
            log("gdk-pixbuf loaders: %d" % copied)

    def gio_launch_desktop(self) -> None:
        """Bundle GLib's gio-launch-desktop helper so opening links/attachments works on any distro."""
        candidates = [
            "/usr/libexec/gio-launch-desktop",
            os.path.join(self.syslib, "glib-2.0", "gio-launch-desktop"),
            "/usr/lib/glib-2.0/gio-launch-desktop",
            "/usr/lib64/glib-2.0/gio-launch-desktop",
        ]
        src = next((p for p in candidates if os.path.exists(p)), "")
        if not src:
            log("GIO launch helper: not on this machine")
            return
        dest = os.path.join(self.usr, "libexec", "gio-launch-desktop")
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        shutil.copy2(src, dest)
        os.chmod(dest, 0o755)
        self.elves.add(dest)
        log("GIO launch helper: %s" % os.path.basename(dest))

    def data(self) -> None:
        """Bundle compiled GSettings schemas, Adwaita/hicolor icons, and MIME database."""
        share = os.path.join(self.usr, "share")
        if os.path.exists("/usr/share/mime/mime.cache"):
            os.makedirs(os.path.join(share, "mime"), exist_ok=True)
            for f in sorted(os.listdir("/usr/share/mime")):
                p = os.path.join("/usr/share/mime", f)
                if os.path.isfile(p):
                    shutil.copy2(p, os.path.join(share, "mime"))
        schemas = "/usr/share/glib-2.0/schemas/gschemas.compiled"
        if os.path.exists(schemas):
            os.makedirs(os.path.join(share, "glib-2.0", "schemas"), exist_ok=True)
            shutil.copy2(schemas, os.path.join(share, "glib-2.0", "schemas"))
        for theme in ("Adwaita", "hicolor"):
            src = os.path.join("/usr/share/icons", theme)
            if not os.path.isdir(src):
                continue
            dest = os.path.join(share, "icons", theme)
            os.makedirs(dest, exist_ok=True)
            idx = os.path.join(src, "index.theme")
            if os.path.exists(idx):
                shutil.copy2(idx, dest)
            if theme == "Adwaita":
                for d in ("symbolic", "symbolic-up-to-32", "scalable"):
                    if os.path.isdir(os.path.join(src, d)):
                        shutil.copytree(os.path.join(src, d), os.path.join(dest, d), dirs_exist_ok=True)

    def _wanted(self, soname: str) -> bool:
        return soname not in EXCLUDE

    def add_lib(self, soname: str, path: str = "") -> None:
        if soname in self.libs or not self._wanted(soname):
            return
        if not path:
            for d in (self.syslib, "/lib/" + self.ma, "/usr/lib", "/lib"):
                cand = os.path.join(d, soname)
                if os.path.exists(cand):
                    path = cand
                    break
            else:
                log("warning: %s not found" % soname)
                return
        os.makedirs(self.lib, exist_ok=True)
        dest = os.path.join(self.lib, soname)
        shutil.copyfile(os.path.realpath(path), dest)
        os.chmod(dest, 0o755)
        self.libs[soname] = dest
        self.elves.add(dest)

    def closure(self) -> None:
        """Collect transitive shared library dependencies for all bundled ELF binaries/modules."""
        done: set[str] = set()
        while True:
            todo = sorted(self.elves - done)
            if not todo:
                break
            for f in todo:
                done.add(f)
                r = subprocess.run(["ldd", f], capture_output=True, text=True)
                for line in r.stdout.splitlines():
                    m = re.match(r"\s*(\S+) => (/\S+)", line)
                    if m:
                        self.add_lib(m.group(1), m.group(2))
                    elif "not found" in line:
                        log("warning: %s: %s" % (os.path.relpath(f, self.appdir), line.strip()))
        log("libraries: %d" % len(self.libs))

    def rpaths(self) -> None:
        """Set $ORIGIN-relative DT_RPATH on every bundled ELF so dlopen() and direct links resolve internally."""
        for f in sorted(self.elves):
            rel = os.path.relpath(self.lib, os.path.dirname(f))
            rpath = "$ORIGIN" if rel == "." else "$ORIGIN/" + rel
            run("patchelf", "--force-rpath", "--set-rpath", rpath, f)

    def top(self) -> None:
        apprun_src = os.path.join(ROOT, "packaging", "appimage", "AppRun")
        apprun_dst = os.path.join(self.appdir, "AppRun")
        shutil.copy2(apprun_src, apprun_dst)
        os.chmod(apprun_dst, 0o755)
        share = os.path.join(self.usr, "share")
        desktop = os.path.join(share, "applications", APPID + ".desktop")
        shutil.copy2(desktop, self.appdir)
        icon = os.path.join(share, "icons", "hicolor", "scalable", "apps", APPID + ".svg")
        shutil.copy2(icon, self.appdir)
        diricon = os.path.join(self.appdir, ".DirIcon")
        if os.path.lexists(diricon):
            os.unlink(diricon)
        os.symlink(APPID + ".svg", diricon)
        meta = os.path.join(share, "metainfo", APPID + ".metainfo.xml")
        if os.path.exists(meta):
            shutil.copy2(meta, os.path.join(share, "metainfo", APPID + ".appdata.xml"))


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    if not shutil.which("patchelf"):
        sys.exit("mkappimage.py: patchelf not found")
    b = Bundle(sys.argv[1])
    b.ward()
    b.gtk_modules()
    b.gio_launch_desktop()
    b.data()
    b.closure()
    b.rpaths()
    b.top()


if __name__ == "__main__":
    main()
