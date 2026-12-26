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

# Handle --version V, --target TRIPLE, and --headless before reading Cargo.toml.
TARGET_TRIPLE="${PKG_TARGET:-}"
HEADLESS="${PKG_HEADLESS:-0}"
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
        --target)
            [ $# -ge 2 ] || { echo "--target needs a Rust target triple or arch alias (arm64, armhf, x86_64)" >&2; exit 2; }
            TARGET_TRIPLE="$2"
            shift 2
            ;;
        --target=*)
            TARGET_TRIPLE="${1#*=}"
            shift
            ;;
        --headless)
            HEADLESS=1
            shift
            ;;
        *)
            NEW_ARGS+=("$1")
            shift
            ;;
    esac
done
set -- "${NEW_ARGS[@]+"${NEW_ARGS[@]}"}"

normalize_target() {
    case "${1:-}" in
        ""|host|native) echo "" ;;
        x86_64|amd64|x86_64-unknown-linux-gnu) echo "x86_64-unknown-linux-gnu" ;;
        arm64|aarch64|aarch64-unknown-linux-gnu) echo "aarch64-unknown-linux-gnu" ;;
        armhf|armv7|armv7l|armv7h|armv7-unknown-linux-gnueabihf) echo "armv7-unknown-linux-gnueabihf" ;;
        *-*-*) echo "$1" ;;
        *) echo "unsupported --target: $1 (use arm64/aarch64, armhf/armv7, x86_64/amd64, or a Rust target triple)" >&2; exit 2 ;;
    esac
}
TARGET_TRIPLE=$(normalize_target "$TARGET_TRIPLE")

NAME=ward
PKGNAME=$NAME
[ "$HEADLESS" = "1" ] && PKGNAME="${NAME}-headless"
APPID=io.github.smiley_mcsmiles.Ward
URL=https://github.com/smiley-mcsmiles/Ward-Rust
MAINT="Ward contributors <ward@users.noreply.github.com>"
DESC="XMPP and Matrix client for GTK 4 and libadwaita, encrypted by default"
LONGDESC="Ward is a native GTK 4 and libadwaita XMPP and Matrix client written in Rust, with Ward PQ (PQXDH+SPQR), OMEMO 2, Legacy OMEMO, OpenPGP, and Matrix Olm/Megolm encryption built in."
HEADLESS_DESC="Headless XMPP and Matrix daemon, JSON-RPC API, and MCP server"
HEADLESS_LONGDESC="Ward headless build (zero GTK 4 / Libadwaita or display server dependencies), installing /usr/bin/ward with --headless, --mcp, --api, and --setup-agent support for Raspberry Pi and headless Linux servers."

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

host_triple() {
    case "$(uname -m)" in
        x86_64|amd64)  echo "x86_64-unknown-linux-gnu" ;;
        aarch64|arm64) echo "aarch64-unknown-linux-gnu" ;;
        armv7l|armv7h) echo "armv7-unknown-linux-gnueabihf" ;;
        *)             echo "$(uname -m)-unknown-linux-gnu" ;;
    esac
}

is_cross() {
    [ -n "$TARGET_TRIPLE" ] && [ "$TARGET_TRIPLE" != "$(host_triple)" ]
}

effective_triple() {
    if [ -n "$TARGET_TRIPLE" ]; then
        echo "$TARGET_TRIPLE"
    else
        host_triple
    fi
}

pkg_linux_arch() {
    case "$(effective_triple)" in
        x86_64-*)  echo "x86_64" ;;
        aarch64-*) echo "aarch64" ;;
        armv7-*)   echo "armv7l" ;;
        *)         uname -m ;;
    esac
}

arch_pkg_arch() {
    case "$(effective_triple)" in
        x86_64-*)  echo "x86_64" ;;
        aarch64-*) echo "aarch64" ;;
        armv7-*)   echo "armv7h" ;;
        *)         uname -m ;;
    esac
}

build_cross_bin() {
    local variant="gtk" image deb_foreign gnu_prefix
    local cc_env ar_env linker_env pkgconfig_env pkgconfig_dir
    local cargo_features="" apt_pkgs target_dir apt_cache_dir
    if [ "$HEADLESS" = "1" ]; then
        variant="headless"
        image=${ARM_HEADLESS_IMAGE:-docker.io/library/debian:12}
        cargo_features="--no-default-features"
        target_dir="$BUILD/cross-target-headless"
        apt_cache_dir="$BUILD/cross-apt-debian12"
    else
        image=${ARM_GTK_IMAGE:-docker.io/library/debian:13}
        target_dir="$BUILD/cross-target-gtk"
        apt_cache_dir="$BUILD/cross-apt-debian13"
    fi

    BIN="$BUILD/cross-bin/${variant}/${TARGET_TRIPLE}/ward"
    if [ "${PKG_BIN_DONE:-0}" = "1" ] && [ -x "$BIN" ]; then
        export BIN_STRIPPED=1
        return 0
    fi

    case "$TARGET_TRIPLE" in
        aarch64-unknown-linux-gnu)
            deb_foreign="arm64"
            gnu_prefix="aarch64-linux-gnu"
            cc_env="CC_aarch64_unknown_linux_gnu"
            ar_env="AR_aarch64_unknown_linux_gnu"
            linker_env="CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER"
            pkgconfig_env="PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu"
            pkgconfig_dir="/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig"
            ;;
        armv7-unknown-linux-gnueabihf)
            deb_foreign="armhf"
            gnu_prefix="arm-linux-gnueabihf"
            cc_env="CC_armv7_unknown_linux_gnueabihf"
            ar_env="AR_armv7_unknown_linux_gnueabihf"
            linker_env="CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER"
            pkgconfig_env="PKG_CONFIG_LIBDIR_armv7_unknown_linux_gnueabihf"
            pkgconfig_dir="/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig"
            ;;
        *)
            echo "cross-build container does not support target: $TARGET_TRIPLE" >&2
            exit 1
            ;;
    esac

    local engine
    engine=$(command -v podman || command -v docker || true)
    [ -n "$engine" ] || { echo "cross-building $TARGET_TRIPLE requires podman or docker" >&2; exit 1; }

    apt_pkgs="gcc libc6-dev gcc-${gnu_prefix} libc6-dev:${deb_foreign} binutils-${gnu_prefix} ca-certificates"
    if [ "$HEADLESS" != "1" ]; then
        apt_pkgs="$apt_pkgs pkg-config libgtk-4-dev:${deb_foreign} libadwaita-1-dev:${deb_foreign}"
    fi

    local out_dir="$BUILD/cross-bin/${variant}/${TARGET_TRIPLE}"
    local src_stage="$BUILD/cross-src"
    local cargo_home="$BUILD/cross-cargo"
    mkdir -p "$out_dir" "$src_stage" "$cargo_home" "$target_dir" "$apt_cache_dir"

    if [ ! -d "$cargo_home/registry" ] && [ -d "$HOME/.cargo/registry" ]; then
        log "pre-seeding cross cargo registry cache from ~/.cargo/registry"
        cp -a "$HOME/.cargo/registry" "$cargo_home/registry"
    fi

    rm -rf "$src_stage"
    mkdir -p "$src_stage"
    tar -C "$ROOT" \
        --exclude=./.git \
        --exclude=./.flatpak-builder \
        --exclude=./target \
        --exclude=./crates/ward-matrix-jni/target \
        --exclude=./dist \
        --exclude=./build \
        -cf - . | tar -C "$src_stage" -xf -

    local rustc_real="" toolchain_root="" use_host_toolchain=0
    if have rustup; then
        rustc_real=$(rustup which rustc 2>/dev/null || true)
        [ -n "$rustc_real" ] && toolchain_root=$(dirname "$(dirname "$rustc_real")")
    fi

    local container_args=(run --rm)
    case "$engine" in
        *podman) container_args+=(--security-opt label=disable) ;;
    esac

    if [ -n "$toolchain_root" ] && [ -d "$toolchain_root/lib/rustlib/$TARGET_TRIPLE" ]; then
        use_host_toolchain=1
        container_args+=(-v "$toolchain_root:/rust-toolchain:ro")
    else
        mkdir -p "$BUILD/cross-rustup"
        container_args+=(-v "$BUILD/cross-rustup:/rustup")
    fi

    container_args+=(
        -v "$src_stage:/src:ro"
        -v "$out_dir:/out"
        -v "$cargo_home:/cargo"
        -v "$target_dir:/target"
        -v "$apt_cache_dir:/var/cache/apt/archives"
    )

    local offline_flag=""
    if [ "${WARD_OFFLINE:-0}" = "1" ] || [ -d "$ROOT/vendor" ]; then
        offline_flag="--offline"
    fi

    log "cross-building $PKGNAME ($TARGET_TRIPLE, $variant) in $image with $(basename "$engine")"
    "$engine" "${container_args[@]}" "$image" bash -c "set -euo pipefail
        export DEBIAN_FRONTEND=noninteractive
        rm -f /etc/apt/apt.conf.d/docker-clean /var/cache/apt/archives/lock
        dpkg --add-architecture '$deb_foreign'
        apt-get update -qq
        apt-get install -y -qq --no-install-recommends $apt_pkgs >/dev/null

        export CARGO_HOME=/cargo CARGO_TARGET_DIR=/target
        if [ '$use_host_toolchain' = '1' ]; then
            export PATH=\"/rust-toolchain/bin:\$PATH\"
        else
            export RUSTUP_HOME=/rustup
            export PATH=\"\$CARGO_HOME/bin:\$PATH\"
            if ! command -v rustc >/dev/null 2>&1; then
                apt-get install -y -qq --no-install-recommends curl >/dev/null
                curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path >/dev/null
            fi
            rustup target add '$TARGET_TRIPLE' >/dev/null
        fi

        export $linker_env='$gnu_prefix-gcc'
        export $cc_env='$gnu_prefix-gcc'
        export $ar_env='$gnu_prefix-ar'
        export PKG_CONFIG_ALLOW_CROSS=1
        export $pkgconfig_env='$pkgconfig_dir'

        cd /src
        cargo build --release --locked $offline_flag --target '$TARGET_TRIPLE' -p ward-gtk $cargo_features
        cp \"/target/$TARGET_TRIPLE/release/ward\" /out/ward
        '${gnu_prefix}-strip' --strip-unneeded /out/ward
        chmod 0755 /out/ward
        rm -rf /var/cache/apt/archives/partial /var/cache/apt/archives/lock"

    [ -x "$BIN" ] || { echo "expected cross-built binary at $BIN" >&2; exit 1; }
    export PKG_BIN_DONE=1
    export BIN_STRIPPED=1
}

build_host_bin() {
    if is_cross; then
        build_cross_bin
        return 0
    fi
    if [ "$HEADLESS" = "1" ]; then
        BIN="$BUILD/native-headless/ward"
        if [ "${PKG_BIN_DONE:-0}" = "1" ] && [ -x "$BIN" ]; then
            return 0
        fi
        local cargo_bin
        cargo_bin=$(find_cargo) || { echo "cargo not found; install Rust from https://rustup.rs" >&2; exit 1; }
        export PATH="$(dirname "$cargo_bin"):$PATH"
        local offline=""
        [ "${WARD_OFFLINE:-0}" = "1" ] || [ -d "$ROOT/vendor" ] && offline="--offline"
        log "building native headless release binary (cargo build --release --locked $offline -p ward-gtk --no-default-features)"
        mkdir -p "$BUILD/native-headless" "$BUILD/native-headless-target"
        CARGO_TARGET_DIR="$BUILD/native-headless-target" cargo build --release --locked $offline -p ward-gtk --no-default-features
        install -m 0755 "$BUILD/native-headless-target/release/ward" "$BIN"
        export PKG_BIN_DONE=1
        return 0
    fi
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
    local extra=()
    [ "$HEADLESS" = "1" ] && extra+=(--headless)
    DESTDIR="$dest" sh "$ROOT/install.sh" --prefix "$prefix" --no-post --no-system-links --binary "$BIN" "${extra[@]}" "$@" >/dev/null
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
        --exclude=./.flatpak-builder \
        --exclude=./target \
        --exclude=./crates/ward-matrix-jni/target \
        --exclude=./dist \
        --exclude=./build \
        --exclude='./**/__pycache__' \
        --exclude='*.pyc' \
        -cf - . | tar -C "$stage_dir" -xf -
    tar -C "$BUILD/tar" -czf "$DIST/$SRCNAME.tar.gz" "$SRCNAME"
    log "  -> dist/$SRCNAME.tar.gz"
}

build_bin_tar() {
    build_host_bin
    local arch bin_name stage_dir
    arch=$(pkg_linux_arch)
    bin_name="${PKGNAME}-${VERSION}-linux-${arch}"
    log "pre-built binary tarball ($bin_name.tar.gz)"
    mkdir -p "$DIST" "$BUILD/bin-tar"
    stage_dir="$BUILD/bin-tar/$bin_name"
    rm -rf "$stage_dir"
    mkdir -p "$stage_dir"

    install -m 0755 "$BIN" "$stage_dir/ward"
    if [ "${BIN_STRIPPED:-0}" != "1" ] && ! is_cross && have strip; then
        strip --strip-unneeded "$stage_dir/ward" 2>/dev/null || true
    fi
    install -m 0755 "$ROOT/install.sh" "$stage_dir/install.sh"
    if [ "$HEADLESS" = "1" ]; then
        mkdir -p "$stage_dir/data"
        [ -f "$ROOT/data/ward.1" ] && install -m 0644 "$ROOT/data/ward.1" "$stage_dir/data/ward.1"
        [ -d "$ROOT/data/completions" ] && cp -a "$ROOT/data/completions" "$stage_dir/data/completions"
    else
        mkdir -p "$stage_dir/packaging"
        cp -a "$ROOT/data" "$stage_dir/data"
        [ -d "$ROOT/po" ] && cp -a "$ROOT/po" "$stage_dir/po"
        [ -f "$ROOT/packaging/msgfmt.py" ] && install -m 0644 "$ROOT/packaging/msgfmt.py" "$stage_dir/packaging/msgfmt.py"
        [ -d "$ROOT/LICENSES" ] && cp -a "$ROOT/LICENSES" "$stage_dir/LICENSES"
    fi
    for f in LICENSE THIRD_PARTY_NOTICES.md README.md CHANGELOG.md; do
        [ -f "$ROOT/$f" ] && install -m 0644 "$ROOT/$f" "$stage_dir/$f"
    done

    tar -C "$BUILD/bin-tar" -czf "$DIST/$bin_name.tar.gz" "$bin_name"
    log "  -> dist/$bin_name.tar.gz   (unpack and run: sudo ./install.sh — no Rust/Cargo needed)"
}

# ---------------------------------------------------------------------------------------------- Debian / Ubuntu
deb_arch() {
    case "$(effective_triple)" in
        x86_64-*)  echo amd64 ;;
        aarch64-*) echo arm64 ;;
        armv7-*)   echo armhf ;;
        riscv64-*) echo riscv64 ;;
        *)         uname -m ;;
    esac
}

build_deb() {
    have python3 || skip "python3 not found, cannot build .deb"
    build_host_bin
    local arch size root
    arch=$(deb_arch)
    log "deb ($PKGNAME, $arch)"
    root="$BUILD/deb/${PKGNAME}_${DEBVER}_${arch}"
    stage "$root" /usr
    mkdir -p "$root/DEBIAN" "$DIST"
    size=$(du -sk "$root" | awk '{print $1}')
    if [ "$HEADLESS" = "1" ]; then
        cat > "$root/DEBIAN/control" <<CTL
Package: $PKGNAME
Version: $DEBVER
Section: net
Priority: optional
Architecture: $arch
Installed-Size: $size
Maintainer: $MAINT
Homepage: $URL
Provides: $NAME
Conflicts: $NAME
Replaces: $NAME
Depends: libc6
Recommends: gnupg2 | gnupg
Description: $HEADLESS_DESC
 $HEADLESS_LONGDESC
CTL
    else
        cat > "$root/DEBIAN/control" <<CTL
Package: $PKGNAME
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
    fi
    local out="$DIST/${PKGNAME}_${DEBVER}_${arch}.deb"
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
    is_cross && skip "cross-building rpm is not supported; use dist/recipes/$NAME.spec natively on target arch"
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
        echo "arch=('x86_64' 'aarch64' 'armv7h')"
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
    arch=$(arch_pkg_arch)
    log "arch ($PKGNAME, $arch)"
    local root="$BUILD/arch/${PKGNAME}-$VERSION-$arch"
    stage "$root" /usr
    mkdir -p "$BUILD/arch" "$DIST" "$root/usr/share/licenses/$PKGNAME"
    cp LICENSE "$root/usr/share/licenses/$PKGNAME/LICENSE"
    local args=() d
    if [ "$HEADLESS" = "1" ]; then
        args+=(--depend glibc --optdepend 'gnupg: OpenPGP encryption')
        python3 "$ROOT/packaging/mkarch.py" "$root" "$DIST/$PKGNAME-$PLAINVER-1-Arch-$arch.pkg.tar.xz" \
            --name "$PKGNAME" --version "$PLAINVER" --arch "$arch" --desc "$HEADLESS_DESC" --url "$URL" --packager "$MAINT" \
            "${args[@]}" >/dev/null
    else
        printf 'post_install() {\n%s\n}\npost_upgrade() { post_install; }\npost_remove() {\n%s\n}\n' \
            "$POST_COMMON" "$POSTRM_COMMON" > "$BUILD/arch/ward.install"
        for d in "${ARCH_DEPENDS[@]}"; do args+=(--depend "$d"); done
        for d in "${ARCH_OPTDEPENDS[@]}"; do args+=(--optdepend "$d"); done
        python3 "$ROOT/packaging/mkarch.py" "$root" "$DIST/$PKGNAME-$PLAINVER-1-Arch-$arch.pkg.tar.xz" \
            --name "$PKGNAME" --version "$PLAINVER" --arch "$arch" --desc "$DESC" --url "$URL" --packager "$MAINT" \
            "${args[@]}" --install "$BUILD/arch/ward.install" >/dev/null
    fi
    log "  -> dist/$PKGNAME-$PLAINVER-1-Arch-$arch.pkg.tar.xz   (install: sudo pacman -U ...)"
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
arch="x86_64 aarch64 armv7"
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
KEYWORDS="~amd64 ~arm64 ~arm"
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
    is_cross && skip "cross-building flatpak is not supported; build natively on target arch"
    have flatpak-builder || skip "flatpak-builder not found; manifest copied to dist/recipes/flatpak/"
    local install_deps=()
    if flatpak remote-list --columns=name 2>/dev/null | grep -qx flathub; then
        install_deps=(--install-deps-from=flathub)
    fi
    log "flatpak"
    local repo=$BUILD/flatpak/repo
    flatpak-builder --user --force-clean --state-dir="$BUILD/flatpak/state" \
        --repo="$repo" "${install_deps[@]}" \
        "$BUILD/flatpak/build" "$manifest" >"$BUILD/flatpak/build.log" 2>&1 ||
        { tail -n 40 "$BUILD/flatpak/build.log" >&2; exit 1; }
    flatpak build-bundle "$repo" "$DIST/$NAME-$VERSION.flatpak" "$APPID"
    log "  -> dist/$NAME-$VERSION.flatpak   (install: flatpak install --user dist/$NAME-$VERSION.flatpak)"
}

# ---------------------------------------------------------------------------------------------- AppImage
APPIMAGE_RUNTIME_URL=https://github.com/AppImage/type2-runtime/releases/download/continuous
# Debian 13 (trixie) packages for building the native Rust GTK 4.16+ / libadwaita 1.6+ AppImage
APPIMAGE_DEB_DEPS="patchelf squashfs-tools curl ca-certificates gcc libc6-dev pkg-config python3
libgtk-4-dev libadwaita-1-dev librsvg2-common adwaita-icon-theme hicolor-icon-theme
shared-mime-info dconf-gsettings-backend libglib2.0-bin"

rustc_ok() {
    local cargo_bin=$1 rustc_bin ver
    rustc_bin="$(dirname "$cargo_bin")/rustc"
    [ -x "$rustc_bin" ] || rustc_bin=$(command -v rustc 2>/dev/null || true)
    [ -n "$rustc_bin" ] && [ -x "$rustc_bin" ] || return 1
    ver=$("$rustc_bin" --version | awk '{split($2,a,"."); printf "%d%02d", a[1], a[2]}')
    [ "${ver:-0}" -ge 188 ]
}

appimage_blocker() {
    local cargo_bin ma
    ma=$(python3 -c 'import sysconfig; print(sysconfig.get_config_var("MULTIARCH") or "")' 2>/dev/null || true)
    if [ ! -f /etc/debian_version ] || [ -z "$ma" ] || [ ! -d "/usr/lib/$ma" ]; then
        echo "this is not Debian or Ubuntu"; return 0
    fi
    for t in patchelf mksquashfs curl cc pkg-config; do
        have "$t" || { echo "$t not found"; return 0; }
    done
    pkg-config --atleast-version=4.16 gtk4 2>/dev/null || { echo "gtk4 >= 4.16 dev package not found"; return 0; }
    pkg-config --atleast-version=1.6 libadwaita-1 2>/dev/null || { echo "libadwaita-1 >= 1.6 dev package not found"; return 0; }
    cargo_bin=$(find_cargo) || { echo "cargo not found"; return 0; }
    rustc_ok "$cargo_bin" || { echo "rustc 1.88+ not found"; return 0; }
    return 0
}

build_appimage_container() {
    local engine image owner="" deps=${APPIMAGE_DEB_DEPS//$'\n'/ }
    engine=$(command -v podman || command -v docker || true)
    [ -n "$engine" ] || skip "AppImage: $1. Build on Debian 13+ (apt install $deps), or anywhere with podman or docker"
    image=${APPIMAGE_IMAGE:-docker.io/library/debian:13}
    log "appimage: $1, so in $image with $(basename "$engine")"
    case "$engine" in */docker) owner="chown $(id -u):$(id -g) /out/$NAME-$VERSION-*.AppImage" ;; esac
    local srcstage=$BUILD/appimage-src
    rm -rf "$srcstage"
    mkdir -p "$DIST" "$srcstage" "$BUILD/appimage-rustup" "$BUILD/appimage-cargo" "$BUILD/appimage-target"
    tar -C "$ROOT" --exclude=./build --exclude=./dist --exclude=./.git --exclude=./.flatpak-builder \
        --exclude=./target --exclude=./crates/ward-matrix-jni/target --exclude=./vendor -cf - . | tar -C "$srcstage" -xf -
    "$engine" run --rm -v "$srcstage:/src:Z" -v "$DIST:/out:Z" \
        -v "$BUILD/appimage-rustup:/rustup:Z" -v "$BUILD/appimage-cargo:/cargo:Z" \
        -v "$BUILD/appimage-target:/target:Z" "$image" bash -c "set -e
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install -y -qq --no-install-recommends $deps >/dev/null
        export RUSTUP_HOME=/rustup CARGO_HOME=/cargo CARGO_TARGET_DIR=/target
        export PATH=\"\$CARGO_HOME/bin:\$PATH\"
        if ! command -v rustc >/dev/null 2>&1 || [ \"\$(rustc --version | awk '{split(\$2,a,\".\"); printf \"%d%02d\", a[1], a[2]}')\" -lt 188 ]; then
            curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path >/dev/null
        fi
        mkdir -p /tmp/ward
        tar -C /src -cf - . | tar -C /tmp/ward -xf -
        cd /tmp/ward
        cargo build --release --locked -p ward-gtk
        mkdir -p target/release
        cp /target/release/ward target/release/ward
        APPIMAGE_CONTAINER= PKG_BIN_DONE=1 PKG_CHILD=1 ./package.sh appimage
        cp dist/$NAME-$VERSION-*.AppImage /out/
        $owner" || exit 1
}

build_appimage() {
    [ "$(uname -s)" = Linux ] || skip "AppImages are built on Linux"
    is_cross && skip "cross-building AppImage is not supported (requires native ldd / gdk-pixbuf-query-loaders)"
    local why
    why=$(appimage_blocker)
    if [ -n "${APPIMAGE_CONTAINER:-}" ] || [ -n "$why" ]; then
        build_appimage_container "${why:-APPIMAGE_CONTAINER is set}"
        return 0
    fi
    build_host_bin
    local arch runtime
    arch=$(uname -m)
    log "appimage ($arch, native Rust GTK 4)"
    local appdir=$BUILD/appimage/Ward.AppDir
    stage "$appdir" /usr
    python3 "$ROOT/packaging/mkappimage.py" "$appdir"
    runtime=${APPIMAGE_RUNTIME:-$BUILD/appimage/runtime-$arch}
    if [ ! -s "$runtime" ]; then
        curl -fsSL -o "$runtime.part" "$APPIMAGE_RUNTIME_URL/runtime-$arch" && mv "$runtime.part" "$runtime"
    fi
    local out=$DIST/$NAME-$VERSION-$arch.AppImage
    mkdir -p "$DIST"
    rm -f "$BUILD/appimage/image.squashfs" "$out"
    mksquashfs "$appdir" "$BUILD/appimage/image.squashfs" -root-owned -noappend -comp zstd -Xcompression-level 19 \
        -quiet -no-progress >/dev/null
    cat "$runtime" "$BUILD/appimage/image.squashfs" > "$out"
    chmod 755 "$out"
    log "  -> dist/$(basename "$out")   ($(du -h "$out" | cut -f1); run: chmod +x $(basename "$out") && ./$(basename "$out"))"
}

# ---------------------------------------------------------------------------------------------- ARM / Raspberry Pi
build_arm64_suite() {
    log "ARM64 / Raspberry Pi 64-bit suite (sequential: full GTK4, then headless)"
    PKG_CHILD=1 bash "$ROOT/package.sh" --target arm64 bin-tar deb arch
    PKG_CHILD=1 bash "$ROOT/package.sh" --target arm64 --headless bin-tar deb
}

build_armhf_suite() {
    log "ARMv7 (armhf) / Raspberry Pi 32-bit suite (sequential: headless, then full GTK4)"
    PKG_CHILD=1 bash "$ROOT/package.sh" --target armhf --headless bin-tar deb
    PKG_CHILD=1 bash "$ROOT/package.sh" --target armhf bin-tar deb arch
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
  --bin-tar     pre-built binary tarball - unpack and run: sudo ./install.sh (no Rust/Cargo needed)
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
  --appimage    AppImage (native Rust + GTK 4/libadwaita; uses podman/docker container on non-Debian hosts)
  --arm, --rpi  ARM64 / Raspberry Pi packages (sequential: GTK4 .deb/.tar.gz/Arch + headless .deb/.tar.gz)
  --armhf       ARMv7 32-bit (armhf) packages (sequential: headless + GTK4 .deb/.tar.gz/Arch)
  --target ARCH Cross-compile target: arm64/aarch64, armhf/armv7, x86_64/amd64, or a Rust triple
  --headless    Build zero-GTK ward-headless (--no-default-features, GLIBC <= 2.36 for ARM)
  --recipes     only the recipes in dist/recipes/
  --container   build inside a Fedora container (podman/docker), e.g. --container --rpm
  --version V   set the version everywhere first (Cargo.toml, man page, metainfo, CHANGELOG)
  --clean       remove dist/ and build/
  --help, -h    this message

Plain names work too (./package.sh deb rpm arch, ./package.sh arm). Output: $DIST/
HELP
}

release_files() {
    local f
    for f in "$DIST/$SRCNAME.tar.gz" \
             "$DIST/$NAME-$VERSION-linux-"*.tar.gz \
             "$DIST/$NAME-headless-$VERSION-linux-"*.tar.gz \
             "$DIST/${NAME}_${DEBVER}_"*.deb \
             "$DIST/${NAME}-headless_${DEBVER}_"*.deb \
             "$DIST/$NAME-$DEBVER"-1.*.rpm \
             "$DIST/$NAME-$PLAINVER"-1-*.pkg.tar.* \
             "$DIST/$NAME-headless-$PLAINVER"-1-*.pkg.tar.* \
             "$DIST/$NAME-${PLAINVER}"_1.*.xbps \
             "$DIST/$NAME-$PLAINVER.pkg" \
             "$DIST/$NAME-$VERSION.flatpak" \
             "$DIST/$NAME-$VERSION"-*.AppImage; do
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
         mkdir -p /tmp/build-src && tar -C /src --exclude=./.git --exclude=./target --exclude=./crates/ward-matrix-jni/target --exclude=./dist --exclude=./build -cf - . | tar -C /tmp/build-src -xf - && \
         cd /tmp/build-src && ./package.sh ${targets[*]} && \
         mkdir -p /src/dist && cp dist/*.rpm dist/*.tar.gz dist/*.deb /src/dist/ 2>/dev/null; true"
    summary
    exit 0
fi

if [ "${targets[0]}" = all ]; then
    if is_cross || [ "$HEADLESS" = "1" ]; then
        if [ "$HEADLESS" = "1" ]; then
            targets=(bin-tar deb)
        else
            targets=(bin-tar deb arch)
        fi
    else
        built=(); skipped=(); failed=()
        build_host_bin
        build_tar || { warn "tarball failed"; failed+=(tar); }
        export PKG_TAR_DONE=1 PKG_BIN_DONE=1 PKG_CHILD=1
        for t in bin-tar deb rpm arch void alpine gentoo freebsd openbsd netbsd flatpak appimage recipes; do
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
fi

for t in "${targets[@]}"; do
    case "$t" in
        tar) build_tar ;;
        bin-tar) build_bin_tar ;;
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
        appimage) build_appimage ;;
        appimage-deps) echo "${APPIMAGE_DEB_DEPS//$'\n'/ }"; exit 0 ;;
        arm|rpi|arm64) build_arm64_suite ;;
        armhf) build_armhf_suite ;;
        recipes) build_recipes ;;
        clean)
            rm -rf "$DIST" "$BUILD" 2>/dev/null || { have podman && podman unshare rm -rf "$DIST" "$BUILD"; }
            log "removed dist/ and build/"
            ;;
        *) echo "unknown target: $t (see ./package.sh --help)" >&2; exit 2 ;;
    esac
done
if [ -z "${PKG_CHILD:-}" ] && [ "${targets[*]}" != clean ]; then summary; fi
