#!/usr/bin/env bash
# Build distribution packages and recipes for Ward (native Rust + GTK 4 / libadwaita).
#
#   ./package.sh                 # build everything this host can build + all recipes
#   ./package.sh deb rpm arch    # build selected formats
#   ./package.sh --version 1.1.5 --all
#   ./package.sh --clean

set -euo pipefail

ROOT=$(cd -- "$(dirname -- "$0")" && pwd)
cd "$ROOT"

# Handle --version V before reading Cargo.toml so all outputs use the new version.
NEW_ARGS=()
while [ $# -gt 0 ]; do
    case "$1" in
        --version)
            [ $# -ge 2 ] || { echo "--version needs a version number" >&2; exit 2; }
            python3 "$ROOT/tools/set_version.py" "$2"
            shift 2
            ;;
        --version=*)
            python3 "$ROOT/tools/set_version.py" "${1#*=}"
            shift
            ;;
        *)
            NEW_ARGS+=("$1")
            shift
            ;;
    esac
done
set -- "${NEW_ARGS[@]+"${NEW_ARGS[@]}"}"

NAME=ward
APPID=io.github.smiley_mcsmiles.Ward
URL=https://github.com/smiley-mcsmiles/Ward-Rust
MAINT="Ward contributors <ward@users.noreply.github.com>"
DESC="XMPP client for GTK 4 and libadwaita, encrypted by default"
LONGDESC="Ward is a native GTK 4 and libadwaita XMPP client written in Rust, with Ward PQ (PQXDH+SPQR), OMEMO 2, Legacy OMEMO, and OpenPGP encryption built in."

VERSION=$(awk '
    /^\[workspace\.package\]/ { in_sec=1; next }
    /^\[/ { in_sec=0 }
    in_sec && /^version[[:space:]]*=/ {
        gsub(/^[^"]*"|".*$/, "")
        print
        exit
    }
' "$ROOT/Cargo.toml")
[ -n "$VERSION" ] || { echo "could not read [workspace.package] version from Cargo.toml" >&2; exit 1; }

# Version formatting per package manager:
#   deb/rpm: 1.2.0-rc1 -> 1.2.0~rc1
#   alpine/gentoo: 1.2.0-rc1 -> 1.2.0_rc1
#   arch/void/bsd: 1.2.0-rc1 -> 1.2.0rc1
if [[ "$VERSION" == *-* ]]; then
    BASEVER=${VERSION%%-*}
    PREVER=${VERSION#*-}
    DEBVER="${BASEVER}~${PREVER}"
    ALPVER="${BASEVER}_${PREVER}"
    PLAINVER="${BASEVER}${PREVER}"
else
    DEBVER=$VERSION
    ALPVER=$VERSION
    PLAINVER=$VERSION
fi

SRCNAME="$NAME-$VERSION"
DIST="$ROOT/dist"
BUILD="$ROOT/build"
BIN="$ROOT/target/release/ward"

if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
    C_BOLD='\033[1m'; C_GREEN='\033[32m'; C_YELLOW='\033[33m'; C_RESET='\033[0m'
else
    C_BOLD=''; C_GREEN=''; C_YELLOW=''; C_RESET=''
fi

log()  { printf '%b==>%b %s\n' "$C_BOLD" "$C_RESET" "$*"; }
ok()   { printf '%b ok%b %s\n' "$C_GREEN" "$C_RESET" "$*"; }
warn() { printf '%b!!%b %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
skip() { warn "skip: $*"; exit 3; }
have() { command -v "$1" >/dev/null 2>&1; }

find_cargo() {
    if have cargo; then command -v cargo; return 0; fi
    if [ -x "$HOME/.cargo/bin/cargo" ]; then echo "$HOME/.cargo/bin/cargo"; return 0; fi
    return 1
}

build_host_bin() {
    if [ "${PKG_BIN_DONE:-0}" = "1" ] && [ -x "$BIN" ]; then
        return 0
    fi
    local cargo_bin
    cargo_bin=$(find_cargo) || { echo "cargo not found; install Rust from https://rustup.rs" >&2; exit 1; }
    export PATH="$(dirname "$cargo_bin"):$PATH"
    local offline=""
    [ "${WARD_OFFLINE:-0}" = "1" ] || [ -d "$ROOT/vendor" ] && offline="--offline"
    log "building native release binary (cargo build --release --locked $offline -p ward-gtk)"
    cargo build --release --locked $offline -p ward-gtk
    [ -x "$BIN" ] || { echo "expected release binary at $BIN" >&2; exit 1; }
    export PKG_BIN_DONE=1
}

stage() {
    local dest=$1 prefix=$2; shift 2
    rm -rf "$dest"
    mkdir -p "$dest"
    DESTDIR="$dest" sh "$ROOT/install.sh" --prefix "$prefix" --no-post --no-system-links --binary "$BIN" "$@" >/dev/null
}

POST_COMMON='rm -rf /usr/lib/ward /usr/local/lib/ward 2>/dev/null || true
update-desktop-database -q /usr/share/applications 2>/dev/null || true
gtk4-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true
gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true'

POSTRM_COMMON='update-desktop-database -q /usr/share/applications 2>/dev/null || true
gtk4-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true
gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true'

# ---------------------------------------------------------------------------------------------- Tarball
build_tar() {
    if [ "${PKG_TAR_DONE:-0}" = "1" ] && [ -f "$DIST/$SRCNAME.tar.gz" ]; then
        return 0
    fi
    log "tarball ($SRCNAME.tar.gz)"
    mkdir -p "$DIST" "$BUILD/tar"
    local stage_dir="$BUILD/tar/$SRCNAME"
    rm -rf "$stage_dir"
    mkdir -p "$stage_dir"
    tar -C "$ROOT" \
        --exclude=./.git \
        --exclude=./target \
        --exclude=./dist \
        --exclude=./build \
        --exclude='./**/__pycache__' \
        --exclude='*.pyc' \
        -cf - . | tar -C "$stage_dir" -xf -
    tar -C "$BUILD/tar" -czf "$DIST/$SRCNAME.tar.gz" "$SRCNAME"
    log "  -> dist/$SRCNAME.tar.gz"
}

# ---------------------------------------------------------------------------------------------- Debian / Ubuntu
deb_arch() {
    case "$(uname -m)" in
        x86_64|amd64)  echo amd64 ;;
        aarch64|arm64) echo arm64 ;;
        armv7l)        echo armhf ;;
        riscv64)       echo riscv64 ;;
        *)             uname -m ;;
    esac
}

build_deb() {
    have python3 || skip "python3 not found, cannot build .deb"
    build_host_bin
    local arch size root
    arch=$(deb_arch)
    log "deb ($arch)"
    root="$BUILD/deb/${NAME}_${DEBVER}_${arch}"
    stage "$root" /usr
    mkdir -p "$root/DEBIAN" "$DIST"
    size=$(du -sk "$root" | awk '{print $1}')
    cat > "$root/DEBIAN/control" <<CTL
Package: $NAME
Version: $DEBVER
Section: net
Priority: optional
Architecture: $arch
Installed-Size: $size
Maintainer: $MAINT
Homepage: $URL
Depends: libgtk-4-1 (>= 4.16), libadwaita-1-0 (>= 1.6), libc6
Recommends: gnupg2 | gnupg, pipewire-bin | pulseaudio-utils, xdg-desktop-portal
Description: $DESC
 $LONGDESC
CTL
    printf '#!/bin/sh\nset -e\n%s\n' "$POST_COMMON" > "$root/DEBIAN/postinst"
    printf '#!/bin/sh\nset -e\n%s\n' "$POSTRM_COMMON" > "$root/DEBIAN/postrm"
    chmod 0755 "$root/DEBIAN/postinst" "$root/DEBIAN/postrm"
    local out="$DIST/${NAME}_${DEBVER}_${arch}.deb"
    python3 "$ROOT/packaging/mkdeb.py" "$root" "$out"
    log "  -> dist/$(basename "$out")   (install: sudo apt install ./dist/$(basename "$out"))"
}

# ---------------------------------------------------------------------------------------------- RPM
recipe_rpm() {
    mkdir -p "$DIST/recipes"
    cat > "$DIST/recipes/$NAME.spec" <<SPEC
%global debug_package %{nil}

Name:           $NAME
Version:        $DEBVER
Release:        1%{?dist}
Summary:        $DESC
License:        MIT
URL:            $URL
Source0:        $SRCNAME.tar.gz

BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  gcc
BuildRequires:  pkgconf-pkg-config
BuildRequires:  gtk4-devel >= 4.16
BuildRequires:  libadwaita-devel >= 1.6

Requires:       gtk4 >= 4.16
Requires:       libadwaita >= 1.6
Recommends:     gnupg2
Recommends:     pipewire-utils
Recommends:     xdg-desktop-portal

%description
$LONGDESC

%prep
%autosetup -n $SRCNAME

%build
export PATH="\$HOME/.cargo/bin:\$PATH"
cargo build --release --locked -p ward-gtk

%install
DESTDIR=%{buildroot} sh ./install.sh --prefix %{_prefix} --mandir %{_mandir}/man1 --no-post --no-system-links --binary target/release/ward

%post
$POST_COMMON

%postun
$POSTRM_COMMON

%files
%license LICENSE
%{_bindir}/ward
%{_datadir}/applications/$APPID.desktop
%{_datadir}/metainfo/$APPID.metainfo.xml
%{_datadir}/icons/hicolor/*/apps/$APPID*
%{_datadir}/pixmaps/$APPID.png
%{_datadir}/ward/
%{_datadir}/bash-completion/completions/ward
%{_datadir}/zsh/site-functions/_ward
%{_datadir}/fish/vendor_completions.d/ward.fish
%{_mandir}/man1/ward.1*
%{_prefix}/lib/systemd/user/ward.service

%changelog
* $(LC_ALL=C date '+%a %b %d %Y') $MAINT - $DEBVER-1
- Ward $VERSION (native Rust GTK 4 build)
SPEC
}

build_rpm() {
    recipe_rpm
    have rpmbuild || skip "rpmbuild not found (dnf install rpm-build, or: ./package.sh --container --rpm); spec written to dist/recipes/$NAME.spec"
    log "rpm"
    build_tar
    local top=$BUILD/rpm
    rm -rf "$top"
    mkdir -p "$top"/{SOURCES,SPECS,BUILD,RPMS,SRPMS}
    cp "$DIST/$SRCNAME.tar.gz" "$top/SOURCES/"
    cp "$DIST/recipes/$NAME.spec" "$top/SPECS/"
    if ! rpmbuild --define "_topdir $top" -bb "$top/SPECS/$NAME.spec" >"$top/rpmbuild.log" 2>&1; then
        tail -n 40 "$top/rpmbuild.log" >&2
        echo "rpmbuild failed (full log: $top/rpmbuild.log)" >&2
        exit 1
    fi
    for f in "$top"/RPMS/*/*.rpm; do
        [ -f "$f" ] || continue
        case "$f" in
            *-debuginfo-*|*-debugsource-*) continue ;;
        esac
        cp "$f" "$DIST/"
    done
    log "  -> dist/$(cd "$DIST" && ls -- "$NAME-$DEBVER"-1.*.rpm | tr '\n' ' ' | sed 's/ $//')"
}

# ---------------------------------------------------------------------------------------------- Arch
ARCH_DEPENDS=(gtk4 libadwaita)
ARCH_OPTDEPENDS=(
    'gnupg: OpenPGP encryption'
    'pipewire-audio: notification sounds'
    'xdg-desktop-portal: file chooser and notifications'
)

recipe_arch() {
    mkdir -p "$DIST/recipes/arch"
    {
        echo "# Maintainer: $MAINT"
        echo "pkgname=$NAME"
        echo "pkgver=$PLAINVER"
        echo "pkgrel=1"
        echo "pkgdesc=\"$DESC\""
        echo "arch=('x86_64' 'aarch64')"
        echo "url=\"$URL\""
        echo "license=('MIT')"
        printf "depends=("; printf "'%s' " "${ARCH_DEPENDS[@]}"; echo ")"
        echo "makedepends=('cargo' 'rust' 'pkgconf')"
        printf "optdepends=("; printf "'%s'\n            " "${ARCH_OPTDEPENDS[@]}"; echo ")"
        echo "source=(\"$SRCNAME.tar.gz::$URL/releases/download/v$VERSION/$SRCNAME.tar.gz\")"
        echo "sha256sums=('SKIP')"
        echo
        echo "build() {"
        echo "  cd \"\$srcdir/$SRCNAME\""
        echo "  cargo build --release --locked -p ward-gtk"
        echo "}"
        echo
        echo "package() {"
        echo "  cd \"\$srcdir/$SRCNAME\""
        echo "  DESTDIR=\"\$pkgdir\" ./install.sh --prefix /usr --no-post --binary target/release/ward"
        echo "  install -Dm644 LICENSE \"\$pkgdir/usr/share/licenses/\$pkgname/LICENSE\""
        echo "}"
    } > "$DIST/recipes/arch/PKGBUILD"
}

build_arch() {
    recipe_arch
    have python3 || skip "python3 not found, cannot build the Arch package"
    build_host_bin
    local arch
    arch=$(uname -m)
    log "arch ($arch)"
    local root="$BUILD/arch/${NAME}-$VERSION"
    stage "$root" /usr
    mkdir -p "$BUILD/arch" "$DIST" "$root/usr/share/licenses/$NAME"
    cp LICENSE "$root/usr/share/licenses/$NAME/LICENSE"
    printf 'post_install() {\n%s\n}\npost_upgrade() { post_install; }\npost_remove() {\n%s\n}\n' \
        "$POST_COMMON" "$POSTRM_COMMON" > "$BUILD/arch/ward.install"
    local args=() d
    for d in "${ARCH_DEPENDS[@]}"; do args+=(--depend "$d"); done
    for d in "${ARCH_OPTDEPENDS[@]}"; do args+=(--optdepend "$d"); done
    python3 "$ROOT/packaging/mkarch.py" "$root" "$DIST/$NAME-$PLAINVER-1-$arch.pkg.tar.xz" \
        --name "$NAME" --version "$PLAINVER" --arch "$arch" --desc "$DESC" --url "$URL" --packager "$MAINT" \
        "${args[@]}" --install "$BUILD/arch/ward.install" >/dev/null
    log "  -> dist/$NAME-$PLAINVER-1-$arch.pkg.tar.xz   (install: sudo pacman -U ...)"
}

# ---------------------------------------------------------------------------------------------- Void
VOID_DEPENDS="gtk4 libadwaita"

recipe_void() {
    mkdir -p "$DIST/recipes/void"
    cat > "$DIST/recipes/void/template" <<TPL
# Template file for 'ward' (copy to srcpkgs/ward/template in void-packages)
pkgname=$NAME
version=$PLAINVER
revision=1
wrksrc="$SRCNAME"
hostmakedepends="cargo rust pkg-config"
makedepends="gtk4-devel libadwaita-devel"
depends="$VOID_DEPENDS"
short_desc="$DESC"
maintainer="$MAINT"
license="MIT"
homepage="$URL"
distfiles="\${homepage}/releases/download/v$VERSION/$SRCNAME.tar.gz"
checksum=SKIP

do_build() {
	cargo build --release --locked -p ward-gtk
}

do_install() {
	WARD_NO_SYSTEMD=1 DESTDIR=\${DESTDIR} ./install.sh --prefix /usr --no-post --binary target/release/ward
	vlicense LICENSE
}
TPL
}

build_void() {
    recipe_void
    have xbps-create || skip "xbps-create not found (it comes with Void's xbps); template written to dist/recipes/void/template"
    build_host_bin
    local arch
    arch=$(uname -m)
    log "void ($arch)"
    local root="$BUILD/void/${NAME}-$VERSION"
    WARD_NO_SYSTEMD=1 stage "$root" /usr
    mkdir -p "$DIST"
    (cd "$DIST" && xbps-create -A "$arch" -n "${NAME}-${PLAINVER}_1" -s "$DESC" -D "$VOID_DEPENDS" -H "$URL" -l MIT \
        -m "$MAINT" -t "net" "$root" >/dev/null)
    log "  -> dist/${NAME}-${PLAINVER}_1.$arch.xbps   (install: sudo xbps-install -R dist $NAME)"
}

# ---------------------------------------------------------------------------------------------- Alpine
recipe_alpine() {
    mkdir -p "$DIST/recipes/alpine"
    cat > "$DIST/recipes/alpine/APKBUILD" <<APK
# Maintainer: $MAINT
pkgname=$NAME
pkgver=$ALPVER
pkgrel=0
pkgdesc="$DESC"
url="$URL"
arch="x86_64 aarch64"
license="MIT"
depends="gtk4.0 libadwaita"
makedepends="cargo rust pkgconf gtk4.0-dev libadwaita-dev"
subpackages="\$pkgname-doc \$pkgname-bash-completion \$pkgname-zsh-completion \$pkgname-fish-completion"
source="$SRCNAME.tar.gz::$URL/releases/download/v$VERSION/$SRCNAME.tar.gz"
builddir="\$srcdir/$SRCNAME"
options="!check"

build() {
	cargo build --release --locked -p ward-gtk
}

package() {
	WARD_NO_SYSTEMD=1 DESTDIR="\$pkgdir" ./install.sh --prefix /usr --no-post --binary target/release/ward
	install -Dm644 LICENSE "\$pkgdir"/usr/share/licenses/\$pkgname/LICENSE
}
APK
}

build_alpine() {
    recipe_alpine
    skip "an Alpine .apk is built with abuild on Alpine; APKBUILD written to dist/recipes/alpine/"
}

# ---------------------------------------------------------------------------------------------- Gentoo
recipe_gentoo() {
    mkdir -p "$DIST/recipes/gentoo/net-im/ward"
    cat > "$DIST/recipes/gentoo/net-im/ward/ward-$ALPVER.ebuild" <<'EBUILD'
# Copyright 2026 Ward contributors
# Distributed under the terms of the MIT license

EAPI=8

inherit xdg

DESCRIPTION="XMPP client for GTK 4 and libadwaita, encrypted by default"
HOMEPAGE="https://github.com/smiley-mcsmiles/Ward-Rust"
MY_PV="${PV/_/-}"
MY_P="${PN}-${MY_PV}"
SRC_URI="https://github.com/smiley-mcsmiles/Ward-Rust/releases/download/v${MY_PV}/${MY_P}.tar.gz"
S="${WORKDIR}/${MY_P}"

LICENSE="MIT"
SLOT="0"
KEYWORDS="~amd64 ~arm64"
IUSE="gpg"

BDEPEND=">=virtual/rust-1.88 virtual/pkgconfig"

RDEPEND="
	>=gui-libs/gtk-4.16:4
	>=gui-libs/libadwaita-1.6
	gpg? ( app-crypt/gnupg )
"
DEPEND="${RDEPEND}"

src_compile() {
	cargo build --release --locked -p ward-gtk || die
}

src_install() {
	DESTDIR="${D}" ./install.sh --prefix "${EPREFIX}/usr" --no-post --binary target/release/ward || die
}
EBUILD
}

build_gentoo() {
    recipe_gentoo
    skip "Gentoo builds from the ebuild; written to dist/recipes/gentoo/net-im/ward/"
}

# ---------------------------------------------------------------------------------------------- FreeBSD
recipe_freebsd() {
    local port=$DIST/recipes/freebsd/net-im/ward
    mkdir -p "$port"
    cat > "$port/Makefile" <<MK
PORTNAME=	ward
DISTVERSION=	$VERSION
CATEGORIES=	net-im
MASTER_SITES=	$URL/releases/download/v\${DISTVERSION}/

MAINTAINER=	ward@users.noreply.github.com
COMMENT=	$DESC
WWW=		$URL

LICENSE=	MIT
LICENSE_FILE=	\${WRKSRC}/LICENSE

USES=		desktop-file-utils gnome pkgconfig
USE_GNOME=	gtk40 libadwaita
BUILD_DEPENDS=	rust>0:lang/rust

OPTIONS_DEFINE=	GPG
OPTIONS_DEFAULT=	GPG
GPG_DESC=	OpenPGP encryption with GnuPG
GPG_RUN_DEPENDS=	gpg:security/gnupg

do-build:
	cd \${WRKSRC} && cargo build --release --locked -p ward-gtk

do-install:
	cd \${WRKSRC} && \${SETENV} WARD_NO_SYSTEMD=1 DESTDIR=\${STAGEDIR} ./install.sh --prefix \${PREFIX} \\
		--mandir \${PREFIX}/share/man/man1 --no-post --no-system-links --binary target/release/ward

.include <bsd.port.mk>
MK
    printf '%s\n\nWWW: %s\n' "$LONGDESC" "$URL" > "$port/pkg-descr"
    if [ -x "$BIN" ] && have python3; then
        local s=$BUILD/plist/freebsd
        WARD_NO_SYSTEMD=1 stage "$s" /usr/local --mandir /usr/local/share/man/man1
        python3 "$ROOT/packaging/plist.py" "$s" /usr/local freebsd > "$port/pkg-plist"
    fi
}

build_freebsd() {
    build_host_bin
    recipe_freebsd
    if [ "$(uname -s)" != FreeBSD ] || ! have pkg; then
        skip "a FreeBSD .pkg is built on FreeBSD; the port was written to dist/recipes/freebsd/net-im/ward/"
    fi
    log "freebsd"
    local root=$BUILD/freebsd/stage
    WARD_NO_SYSTEMD=1 stage "$root" /usr/local --mandir /usr/local/share/man/man1
    gzip -9nf "$root/usr/local/share/man/man1/ward.1"
    local abi
    abi=$(pkg config ABI)
    local manifest=$BUILD/freebsd/+MANIFEST
    {
        echo "name: $NAME"
        echo "version: \"$PLAINVER\""
        echo "origin: net-im/ward"
        echo "comment: \"$DESC\""
        echo "desc: \"$(echo "$LONGDESC" | tr '\n' ' ')\""
        echo "maintainer: ward@users.noreply.github.com"
        echo "www: $URL"
        echo "abi: \"$abi\""
        echo "arch: \"$abi\""
        echo "prefix: /usr/local"
        echo "licenselogic: single"
        echo "licenses: [MIT]"
        echo "deps: {"
        for d in gtk4 libadwaita; do
            echo "  $d: { origin: \"$(pkg query '%o' "$d" 2>/dev/null || echo unknown)\", version: \"$(pkg query '%v' "$d" 2>/dev/null || echo 0)\" },"
        done
        echo "}"
        echo "scripts: { post-install: \"update-desktop-database -q /usr/local/share/applications >/dev/null 2>&1 || true\" }"
    } > "$manifest"
    python3 "$ROOT/packaging/plist.py" "$root" /usr/local freebsd | sed 's|^|/usr/local/|' > "$BUILD/freebsd/plist"
    pkg create -M "$manifest" -p "$BUILD/freebsd/plist" -r "$root" -o "$DIST"
    log "  -> dist/$NAME-$PLAINVER.pkg"
}

# ---------------------------------------------------------------------------------------------- OpenBSD
recipe_openbsd() {
    local port=$DIST/recipes/openbsd/net/ward
    mkdir -p "$port/pkg"
    cat > "$port/Makefile" <<MK
COMMENT =		$DESC

DISTNAME =		ward-$VERSION
PKGNAME =		ward-$PLAINVER
CATEGORIES =		net x11
HOMEPAGE =		$URL
MAINTAINER =		$MAINT
SITES =			$URL/releases/download/v$VERSION/

# MIT
PERMIT_PACKAGE =	Yes

BUILD_DEPENDS =		lang/rust
LIB_DEPENDS =		x11/gnome/libadwaita \\
			x11/gtk+4,-main
RUN_DEPENDS =		devel/desktop-file-utils
NO_TEST =		Yes

do-build:
	cd \${WRKSRC} && cargo build --release --locked -p ward-gtk

do-install:
	cd \${WRKSRC} && WARD_NO_SYSTEMD=1 DESTDIR=\${DESTDIR} ./install.sh --prefix \${PREFIX} \\
		--mandir \${PREFIX}/man/man1 --no-post --no-system-links --binary target/release/ward

.include <bsd.port.mk>
MK
    echo "$LONGDESC" > "$port/pkg/DESCR"
    if [ -x "$BIN" ] && have python3; then
        local s=$BUILD/plist/openbsd
        WARD_NO_SYSTEMD=1 stage "$s" /usr/local --mandir /usr/local/man/man1
        python3 "$ROOT/packaging/plist.py" "$s" /usr/local openbsd > "$port/pkg/PLIST"
    fi
}

build_openbsd() {
    build_host_bin
    recipe_openbsd
    skip "OpenBSD packages are built from the port: dist/recipes/openbsd/net/ward/"
}

# ---------------------------------------------------------------------------------------------- NetBSD
recipe_netbsd() {
    local pkg=$DIST/recipes/netbsd/chat/ward
    mkdir -p "$pkg"
    cat > "$pkg/Makefile" <<MK
# \$NetBSD\$

DISTNAME=	ward-$VERSION
PKGNAME=	ward-$PLAINVER
CATEGORIES=	chat
MASTER_SITES=	$URL/releases/download/v$VERSION/

MAINTAINER=	ward@users.noreply.github.com
HOMEPAGE=	$URL
COMMENT=	$DESC
LICENSE=	mit

USE_LANGUAGES=	c
USE_TOOLS+=	pkg-config
TOOL_DEPENDS+=	rust>=1.88:../../lang/rust

.include "../../x11/gtk4/buildlink3.mk"
.include "../../x11/libadwaita/buildlink3.mk"

do-build:
	cd \${WRKSRC} && cargo build --release --locked -p ward-gtk

do-install:
	cd \${WRKSRC} && \${SETENV} WARD_NO_SYSTEMD=1 DESTDIR=\${DESTDIR} ./install.sh --prefix \${PREFIX} \\
		--mandir \${PREFIX}/\${PKGMANDIR}/man1 --no-post --no-system-links --binary target/release/ward

.include "../../mk/bsd.pkg.mk"
MK
    echo "$LONGDESC" > "$pkg/DESCR"
    if [ -x "$BIN" ] && have python3; then
        local s=$BUILD/plist/netbsd
        WARD_NO_SYSTEMD=1 stage "$s" /usr/pkg --mandir /usr/pkg/man/man1
        python3 "$ROOT/packaging/plist.py" "$s" /usr/pkg netbsd > "$pkg/PLIST"
    fi
}

build_netbsd() {
    build_host_bin
    recipe_netbsd
    skip "NetBSD packages are built from pkgsrc: dist/recipes/netbsd/chat/ward/"
}

# ---------------------------------------------------------------------------------------------- Flatpak
build_flatpak() {
    local manifest=$ROOT/packaging/flatpak/$APPID.json
    mkdir -p "$DIST/recipes/flatpak" "$BUILD/flatpak"
    cp "$ROOT"/packaging/flatpak/*.json "$DIST/recipes/flatpak/"
    have flatpak-builder || skip "flatpak-builder not found; manifest copied to dist/recipes/flatpak/"
    # Only build if org.gnome.Platform//48 and org.freedesktop.Sdk.Extension.rust-stable are installed or flathub is configured.
    flatpak remote-list --columns=name 2>/dev/null | grep -qx flathub || \
        skip "flathub remote not configured; manifest copied to dist/recipes/flatpak/"
    log "flatpak"
    local repo=$BUILD/flatpak/repo
    flatpak-builder --user --force-clean --repo="$repo" --install-deps-from=flathub \
        "$BUILD/flatpak/build" "$manifest" >"$BUILD/flatpak/build.log" 2>&1 ||
        { tail -n 40 "$BUILD/flatpak/build.log" >&2; exit 1; }
    flatpak build-bundle "$repo" "$DIST/$NAME-$VERSION.flatpak" "$APPID"
    log "  -> dist/$NAME-$VERSION.flatpak"
}

# ---------------------------------------------------------------------------------------------- Recipes
build_recipes() {
    build_host_bin
    recipe_rpm; recipe_arch; recipe_void; recipe_alpine; recipe_gentoo; recipe_freebsd; recipe_openbsd; recipe_netbsd
    mkdir -p "$DIST/recipes/flatpak"
    cp "$ROOT"/packaging/flatpak/*.json "$DIST/recipes/flatpak/"
    log "recipes -> dist/recipes/"
}

show_help() {
    cat <<HELP
Ward packaging (version $VERSION, native Rust + GTK 4)
Usage: ./package.sh [options]

  --all         every package this machine can build, and all recipes (the default)
  --tar         portable source tarball - unpack and run: sudo ./install.sh
  --deb         Debian, Ubuntu, Mint, Pop!_OS (.deb) - needs only python3
  --rpm         Fedora, RHEL, openSUSE (.rpm) - needs rpmbuild (or use --container)
  --arch        Arch, Manjaro, EndeavourOS (.pkg.tar.xz) and PKGBUILD - needs only python3
  --void        Void Linux (.xbps) and template - needs xbps-create
  --alpine      Alpine / postmarketOS APKBUILD
  --gentoo      Gentoo ebuild
  --freebsd     FreeBSD port (and a .pkg when run on FreeBSD)
  --openbsd     OpenBSD port
  --netbsd      NetBSD pkgsrc package
  --flatpak     Flatpak bundle (needs flatpak-builder) and manifest
  --recipes     only the recipes in dist/recipes/
  --container   build inside a Fedora container (podman/docker), e.g. --container --rpm
  --version V   set the version everywhere first (Cargo.toml, man page, metainfo, CHANGELOG)
  --clean       remove dist/ and build/
  --help, -h    this message

Plain names work too (./package.sh deb rpm arch). Output: $DIST/
HELP
}

release_files() {
    local f
    for f in "$DIST/$SRCNAME.tar.gz" "$DIST/${NAME}_${DEBVER}_"*.deb "$DIST/$NAME-$DEBVER"-1.*.rpm \
             "$DIST/$NAME-$PLAINVER"-1-*.pkg.tar.* "$DIST/$NAME-${PLAINVER}"_1.*.xbps "$DIST/$NAME-$PLAINVER.pkg" \
             "$DIST/$NAME-$VERSION.flatpak"; do
        case "$f" in
            *-debuginfo-*|*-debugsource-*) continue ;;
        esac
        [ -f "$f" ] && echo "$f"
    done
    return 0
}

checksums() {
    local files=() f
    for f in $(release_files); do
        [ -f "$f" ] && files+=("$(basename "$f")")
    done
    [ ${#files[@]} -gt 0 ] || return 0
    if have sha256sum; then
        (cd "$DIST" && sha256sum "${files[@]}") > "$DIST/SHA256SUMS.tmp"
    elif have shasum; then
        (cd "$DIST" && shasum -a 256 "${files[@]}") > "$DIST/SHA256SUMS.tmp"
    elif have sha256; then
        (cd "$DIST" && sha256 -r "${files[@]}" | awk '{print $1 "  " $2}') > "$DIST/SHA256SUMS.tmp"
    else
        warn "no sha256sum, shasum or sha256: dist/SHA256SUMS not written"
        return 0
    fi
    mv "$DIST/SHA256SUMS.tmp" "$DIST/SHA256SUMS"
    log "checksums -> dist/SHA256SUMS (${#files[@]} files)"
}

summary() {
    checksums
    local f
    echo
    ok "Packages in $DIST/:"
    for f in $(release_files) "$DIST/SHA256SUMS"; do
        [ -f "$f" ] && printf '    %s\n' "$(basename "$f")"
    done
    [ -d "$DIST/recipes" ] && printf '    recipes/  (%s)\n' "$(cd "$DIST/recipes" && ls | tr '\n' ' ' | sed 's/ $//')"
    return 0
}

targets=()
container=0
for a in "$@"; do
    case "$a" in
        -h|--help|help) show_help; exit 0 ;;
        --container) container=1 ;;
        --*) targets+=("${a#--}") ;;
        *) targets+=("$a") ;;
    esac
done
[ ${#targets[@]} -eq 0 ] && targets=(all)

if [ "$container" -eq 1 ]; then
    engine=$(command -v podman || command -v docker || true)
    [ -n "$engine" ] || { echo "--container needs podman or docker" >&2; exit 1; }
    image=${PKG_IMAGE:-registry.fedoraproject.org/fedora:latest}
    [ "${targets[*]}" = all ] && targets=(rpm)
    log "building [${targets[*]}] in $image with $(basename "$engine")"
    "$engine" run --rm -v "$ROOT:/src:Z" -w /src "$image" bash -c \
        "dnf -y -q install rpm-build cargo rust gcc pkgconf-pkg-config gtk4-devel libadwaita-devel python3 tar gzip findutils sed >/dev/null && \
         mkdir -p /tmp/build-src && tar -C /src --exclude=./.git --exclude=./target --exclude=./dist --exclude=./build -cf - . | tar -C /tmp/build-src -xf - && \
         cd /tmp/build-src && ./package.sh ${targets[*]} && \
         mkdir -p /src/dist && cp dist/*.rpm dist/*.tar.gz dist/*.deb /src/dist/ 2>/dev/null; true"
    summary
    exit 0
fi

if [ "${targets[0]}" = all ]; then
    built=(); skipped=(); failed=()
    build_host_bin
    build_tar || { warn "tarball failed"; failed+=(tar); }
    export PKG_TAR_DONE=1 PKG_BIN_DONE=1 PKG_CHILD=1
    for t in deb rpm arch void alpine gentoo freebsd openbsd netbsd recipes; do
        set +e
        bash "$ROOT/package.sh" "$t"
        rc=$?
        set -e
        case $rc in
            0) built+=("$t") ;;
            3) skipped+=("$t") ;;
            *) failed+=("$t") ;;
        esac
    done
    log "built:   tar ${built[*]:-}"
    [ ${#skipped[@]} -eq 0 ] || log "skipped: ${skipped[*]}  (their recipes are in dist/recipes/)"
    if [ ${#failed[@]} -gt 0 ]; then
        echo "FAILED:  ${failed[*]}" >&2
        exit 1
    fi
    summary
    exit 0
fi

for t in "${targets[@]}"; do
    case "$t" in
        tar) build_tar ;;
        deb) build_deb ;;
        rpm) build_rpm ;;
        arch) build_arch ;;
        void) build_void ;;
        alpine) build_alpine ;;
        gentoo) build_gentoo ;;
        freebsd) build_freebsd ;;
        openbsd) build_openbsd ;;
        netbsd) build_netbsd ;;
        flatpak) build_flatpak ;;
        recipes) build_recipes ;;
        clean) rm -rf "$DIST" "$BUILD"; log "removed dist/ and build/" ;;
        *) echo "unknown target: $t (see ./package.sh --help)" >&2; exit 2 ;;
    esac
done
if [ -z "${PKG_CHILD:-}" ] && [ "${targets[*]}" != clean ]; then summary; fi
