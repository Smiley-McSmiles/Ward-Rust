#!/bin/sh
# Install or uninstall Ward (native Rust + GTK 4 / libadwaita build).
#
#   sudo ./install.sh                       # system-wide into /usr/local
#   ./install.sh --prefix "$HOME/.local"    # current user only, no root needed
#   ./install.sh --install-deps             # install GTK 4 / libadwaita / Rust build deps first
#   ./install.sh --check                    # check build & runtime prerequisites
#   sudo ./install.sh --uninstall           # remove Ward from the prefix
#
# Packagers:
#   DESTDIR=/path/to/stage ./install.sh --prefix /usr --no-post [--binary target/release/ward]

set -eu

APPID="io.github.smiley_mcsmiles.Ward"
SRC=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

PREFIX=/usr/local
MANDIR=""
BINARY=""
HEADLESS=0
REBUILD=0
INSTALL_DEPS=0
NO_DEPS=0
YES=0
CHECK_ONLY=0
NO_POST=0
NO_SYSTEM_LINKS=0
UNINSTALL=0

# Color output only on a real terminal.
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
    C_BOLD='\033[1m'
    C_GREEN='\033[32m'
    C_YELLOW='\033[33m'
    C_RED='\033[31m'
    C_RESET='\033[0m'
else
    C_BOLD='' C_GREEN='' C_YELLOW='' C_RED='' C_RESET=''
fi

info() { printf '%b==>%b %s\n' "$C_BOLD" "$C_RESET" "$*"; }
ok()   { printf '%b ok%b %s\n' "$C_GREEN" "$C_RESET" "$*"; }
warn() { printf '%b!!%b %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
die()  { printf '%berror:%b %s\n' "$C_RED" "$C_RESET" "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

usage() {
    cat <<'EOF'
Ward installer (native Rust + GTK 4 / libadwaita)

Usage: ./install.sh [options]

  --prefix DIR       Install prefix (default: /usr/local)
  --mandir DIR       Man page directory (default: PREFIX/share/man/man1)
  --binary PATH      Install a pre-built ward binary instead of building
  --headless         Build/install headless mode (no GTK 4 / Libadwaita or desktop files)
  --rebuild          Force cargo build --release even if target/release/ward exists
  --install-deps     Install distro GTK 4 / libadwaita / build dependencies first
  -y, --yes          Assume yes to prompts
  --no-deps          Skip dependency checks
  --check            Check build and runtime prerequisites, then exit
  --no-post          Skip desktop/icon cache updates and /usr/share links (for packaging)
  --no-system-links  Do not link /usr/local/share desktop/icon files into /usr/share
  --uninstall        Remove Ward from PREFIX
  -h, --help         Show this help

Environment:
  DESTDIR            Stage installation under DESTDIR (implies --no-post)
  WARD_NO_SYSTEMD=1  Skip installing the systemd user service
  WARD_OFFLINE=1     Pass --offline to cargo build
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)           [ $# -ge 2 ] || die "--prefix needs a directory"; PREFIX=$2; shift 2 ;;
        --prefix=*)         PREFIX=${1#*=}; shift ;;
        --mandir)           [ $# -ge 2 ] || die "--mandir needs a directory"; MANDIR=$2; shift 2 ;;
        --mandir=*)         MANDIR=${1#*=}; shift ;;
        --binary)           [ $# -ge 2 ] || die "--binary needs a path"; BINARY=$2; shift 2 ;;
        --binary=*)         BINARY=${1#*=}; shift ;;
        --headless)         HEADLESS=1; shift ;;
        --rebuild)          REBUILD=1; shift ;;
        --install-deps)     INSTALL_DEPS=1; shift ;;
        --no-deps)          NO_DEPS=1; shift ;;
        -y|--yes)           YES=1; shift ;;
        --check)            CHECK_ONLY=1; shift ;;
        --no-post)          NO_POST=1; shift ;;
        --no-system-links)  NO_SYSTEM_LINKS=1; shift ;;
        --uninstall)        UNINSTALL=1; shift ;;
        -h|--help)          usage; exit 0 ;;
        *)                  die "unknown option: $1 (try --help)" ;;
    esac
done

# Strip trailing slash unless root.
case "$PREFIX" in
    /) ;;
    */) PREFIX=${PREFIX%/} ;;
esac

D=${DESTDIR:-}
if [ -n "$D" ]; then
    NO_POST=1
    NO_SYSTEM_LINKS=1
fi

BINDIR="$PREFIX/bin"
SHAREDIR="$PREFIX/share"
[ -n "$MANDIR" ] || MANDIR="$SHAREDIR/man/man1"

# ----------------------------------------------------------------------------
# Locate Rust toolchain binaries (including under sudo where ~/.cargo/bin isn't in PATH)
# ----------------------------------------------------------------------------
target_user_home() {
    if [ -n "${SUDO_USER:-}" ] && [ "$(id -u)" -eq 0 ]; then
        eval "printf '%s' ~$SUDO_USER" 2>/dev/null || printf '%s' "$HOME"
    else
        printf '%s' "$HOME"
    fi
}

find_rust_tool() {
    tool=$1
    if have "$tool"; then
        command -v "$tool"
        return 0
    fi
    if [ -x "$HOME/.cargo/bin/$tool" ]; then
        printf '%s\n' "$HOME/.cargo/bin/$tool"
        return 0
    fi
    if [ -n "${SUDO_USER:-}" ]; then
        su_home=$(eval "printf '%s' ~$SUDO_USER" 2>/dev/null || true)
        if [ -n "$su_home" ] && [ -x "$su_home/.cargo/bin/$tool" ]; then
            printf '%s\n' "$su_home/.cargo/bin/$tool"
            return 0
        fi
    fi
    return 1
}

find_cargo() {
    find_rust_tool cargo
}

# Ward-Rust uses Rust edition 2024 (requires rustc >= 1.85).
MIN_RUSTC_MAJOR=1
MIN_RUSTC_MINOR=85

rustc_version_ok() {
    rustc_bin=$1
    ver=$("$rustc_bin" --version 2>/dev/null | awk '{print $2}')
    [ -n "$ver" ] || return 1
    major=$(printf '%s' "$ver" | cut -d. -f1)
    minor=$(printf '%s' "$ver" | cut -d. -f2)
    case "$major" in ''|*[!0-9]*) return 1 ;; esac
    case "$minor" in ''|*[!0-9]*) return 1 ;; esac
    if [ "$major" -gt "$MIN_RUSTC_MAJOR" ]; then
        return 0
    fi
    if [ "$major" -eq "$MIN_RUSTC_MAJOR" ] && [ "$minor" -ge "$MIN_RUSTC_MINOR" ]; then
        return 0
    fi
    return 1
}

confirm_prompt() {
    prompt=$1
    if [ "$YES" -eq 1 ]; then
        return 0
    fi
    if [ ! -t 0 ]; then
        return 1
    fi
    printf '%s [y/N] ' "$prompt" >&2
    read -r reply || return 1
    case "$reply" in
        y|Y|yes|YES) return 0 ;;
        *) return 1 ;;
    esac
}

install_rustup() {
    have curl || die "curl is required to install rustup automatically; install curl or install Rust manually from https://rustup.rs"
    info "Installing Rust toolchain via rustup (https://rustup.rs)..."
    if [ -n "${SUDO_USER:-}" ] && [ "$(id -u)" -eq 0 ]; then
        su -s /bin/sh "$SUDO_USER" -c "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path"
    else
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    fi
    ok "Installed rustup and cargo"
}

# ----------------------------------------------------------------------------
# Distro detection & dependency installation
# ----------------------------------------------------------------------------
detect_pm() {
    for pm in apt-get dnf zypper pacman xbps-install apk emerge pkg pkg_add pkgin; do
        if have "$pm"; then
            printf '%s\n' "$pm"
            return 0
        fi
    done
    return 1
}

install_distro_deps() {
    pm=$(detect_pm) || die "could not detect a supported package manager; install gtk4, libadwaita, pkg-config, cc, and rust/cargo manually"
    info "Installing Ward build & runtime dependencies via $pm..."
    SUDO=""
    [ "$(id -u)" -eq 0 ] || { have sudo && SUDO=sudo || die "root privileges required for --install-deps (run with sudo)"; }
    case "$pm" in
        apt-get)
            $SUDO apt-get update
            $SUDO apt-get install -y --no-install-recommends \
                build-essential pkg-config libgtk-4-dev libadwaita-1-dev \
                desktop-file-utils shared-mime-info gnupg2
            ;;
        dnf)
            $SUDO dnf install -y \
                gcc pkgconf-pkg-config gtk4-devel libadwaita-devel \
                desktop-file-utils shared-mime-info gnupg2
            ;;
        zypper)
            $SUDO zypper --non-interactive install \
                gcc pkg-config gtk4-devel libadwaita-devel \
                desktop-file-utils shared-mime-info gpg2
            ;;
        pacman)
            $SUDO pacman -S --needed --noconfirm \
                base-devel pkgconf gtk4 libadwaita \
                desktop-file-utils shared-mime-info gnupg
            ;;
        xbps-install)
            $SUDO xbps-install -Sy \
                gcc pkg-config gtk4-devel libadwaita-devel \
                desktop-file-utils shared-mime-info gnupg
            ;;
        apk)
            $SUDO apk add \
                build-base pkgconf gtk4.0-dev libadwaita-dev \
                desktop-file-utils shared-mime-info gnupg
            ;;
        emerge)
            $SUDO emerge --noreplace gui-libs/gtk:4 gui-libs/libadwaita dev-util/pkgconf app-crypt/gnupg
            ;;
        pkg)
            $SUDO pkg install -y gtk4 libadwaita pkgconf desktop-file-utils gnupg
            ;;
        pkg_add)
            $SUDO pkg_add gtk+4 libadwaita pkgconf desktop-file-utils gnupg
            ;;
        pkgin)
            $SUDO pkgin -y install gtk4 libadwaita pkgconf desktop-file-utils gnupg2
            ;;
    esac

    # Ensure Rust toolchain (cargo + rustup) is available for building from source.
    need_rust=0
    if ! find_rust_tool cargo >/dev/null 2>&1; then
        warn "cargo is not installed"
        need_rust=1
    fi
    if ! find_rust_tool rustup >/dev/null 2>&1; then
        warn "rustup is not installed"
        need_rust=1
    fi
    if [ "$need_rust" -eq 1 ]; then
        if confirm_prompt "Install Rust toolchain (rustup + cargo) from https://rustup.rs now?"; then
            install_rustup
        else
            warn "Skipping rustup installation. Install manually with:"
            warn "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
        fi
    fi
}

# ----------------------------------------------------------------------------
# Prerequisite check (--check)
# ----------------------------------------------------------------------------
check_prereqs() {
    missing=0
    info "Checking Ward (Rust) prerequisites..."

    if have pkg-config; then
        for pc in gtk4 libadwaita-1; do
            if pkg-config --exists "$pc" 2>/dev/null; then
                ok "$pc ($(pkg-config --modversion "$pc"))"
            else
                warn "$pc development package not found (needed to build from source)"
                missing=1
            fi
        done
    else
        warn "pkg-config not found (needed to build from source)"
        missing=1
    fi

    if cargo_bin=$(find_rust_tool cargo); then
        ok "cargo ($("$cargo_bin" --version))"
    else
        warn "cargo not found (needed to build from source; install via https://rustup.rs)"
        missing=1
    fi

    if rustc_bin=$(find_rust_tool rustc); then
        if rustc_version_ok "$rustc_bin"; then
            ok "rustc ($("$rustc_bin" --version))"
        else
            warn "rustc ($("$rustc_bin" --version)) is too old; Ward requires Rust >= ${MIN_RUSTC_MAJOR}.${MIN_RUSTC_MINOR} (edition 2024)"
            missing=1
        fi
    else
        warn "rustc not found (needed to build from source; install via https://rustup.rs)"
        missing=1
    fi

    if rustup_bin=$(find_rust_tool rustup); then
        ok "rustup ($("$rustup_bin" --version 2>/dev/null | head -n 1))"
    else
        warn "rustup not found (recommended for Rust >= ${MIN_RUSTC_MAJOR}.${MIN_RUSTC_MINOR}: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh)"
        if ! find_rust_tool cargo >/dev/null 2>&1; then
            missing=1
        fi
    fi

    if have gpg || have gpg2; then
        ok "gnupg (optional, for OpenPGP)"
    else
        warn "gpg not found (optional: needed only for OpenPGP chats)"
    fi

    if have pw-play || have paplay || have aplay; then
        ok "audio player (optional, for notification sounds)"
    else
        warn "pw-play/paplay/aplay not found (optional: needed for notification sounds)"
    fi

    if [ -n "$BINARY" ] && [ -x "$BINARY" ]; then
        echo
        "$BINARY" --check
    elif [ -x "$SRC/target/release/ward" ]; then
        echo
        "$SRC/target/release/ward" --check
    elif have ward; then
        echo
        ward --check
    fi

    return "$missing"
}

# ----------------------------------------------------------------------------
# Post-install helpers
# ----------------------------------------------------------------------------
refresh_caches() {
    [ "$NO_POST" -eq 0 ] || return 0
    have update-desktop-database && update-desktop-database -q "$SHAREDIR/applications" 2>/dev/null || true
    have gtk4-update-icon-cache && gtk4-update-icon-cache -q -t -f "$SHAREDIR/icons/hicolor" 2>/dev/null || true
    have gtk-update-icon-cache && gtk-update-icon-cache -q -t -f "$SHAREDIR/icons/hicolor" 2>/dev/null || true
    if [ "$PREFIX" = "/usr/local" ] && [ "$NO_SYSTEM_LINKS" -eq 0 ] && [ "$(id -u)" -eq 0 ]; then
        have update-desktop-database && update-desktop-database -q /usr/share/applications 2>/dev/null || true
        have gtk4-update-icon-cache && gtk4-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true
        have gtk-update-icon-cache && gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true
    fi
}

link_system_dirs() {
    # Some desktops (KDE, COSMIC, XFCE) only scan /usr/share, not /usr/local/share.
    [ "$PREFIX" = "/usr/local" ] && [ "$NO_SYSTEM_LINKS" -eq 0 ] && [ "$NO_POST" -eq 0 ] || return 0
    [ "$(id -u)" -eq 0 ] || return 0
    [ -d /usr/share/applications ] || return 0

    ln -sfn "$SHAREDIR/applications/$APPID.desktop" "/usr/share/applications/$APPID.desktop"
    if [ -d /usr/share/metainfo ]; then
        ln -sfn "$SHAREDIR/metainfo/$APPID.metainfo.xml" "/usr/share/metainfo/$APPID.metainfo.xml"
    fi
    if [ -d /usr/share/pixmaps ] && [ -f "$SHAREDIR/pixmaps/$APPID.png" ]; then
        ln -sfn "$SHAREDIR/pixmaps/$APPID.png" "/usr/share/pixmaps/$APPID.png"
    fi
    for f in $(cd "$SHAREDIR/icons/hicolor" && find . -type f); do
        rel=${f#./}
        mkdir -p "/usr/share/icons/hicolor/$(dirname "$rel")"
        ln -sfn "$SHAREDIR/icons/hicolor/$rel" "/usr/share/icons/hicolor/$rel"
    done
}

unlink_system_dirs() {
    [ "$PREFIX" = "/usr/local" ] && [ "$NO_SYSTEM_LINKS" -eq 0 ] && [ -z "$D" ] || return 0
    [ "$(id -u)" -eq 0 ] || return 0
    for p in "/usr/share/applications/$APPID.desktop" \
             "/usr/share/metainfo/$APPID.metainfo.xml" \
             "/usr/share/pixmaps/$APPID.png"; do
        [ -L "$p" ] && rm -f "$p"
    done
    if [ -d /usr/share/icons/hicolor ]; then
        find /usr/share/icons/hicolor -type l -name "$APPID*" -exec rm -f {} + 2>/dev/null || true
    fi
}

# ----------------------------------------------------------------------------
# Uninstall
# ----------------------------------------------------------------------------
do_uninstall() {
    info "Uninstalling Ward from $D$PREFIX..."
    rm -f "$D$BINDIR/ward"
    rm -rf "$D$SHAREDIR/ward"
    rm -rf "$D$PREFIX/lib/ward"
    rm -f "$D$SHAREDIR/applications/$APPID.desktop"
    rm -f "$D$SHAREDIR/metainfo/$APPID.metainfo.xml"
    rm -f "$D$SHAREDIR/pixmaps/$APPID.png"
    rm -f "$D$MANDIR/ward.1" "$D$MANDIR/ward.1.gz"
    rm -f "$D$SHAREDIR/bash-completion/completions/ward"
    rm -f "$D$SHAREDIR/zsh/site-functions/_ward"
    rm -f "$D$SHAREDIR/fish/vendor_completions.d/ward.fish"
    rm -f "$D$PREFIX/lib/systemd/user/ward.service"

    if [ -d "$D$SHAREDIR/icons/hicolor" ]; then
        find "$D$SHAREDIR/icons/hicolor" -name "$APPID*" -exec rm -f {} + 2>/dev/null || true
    fi
    if [ -d "$D$SHAREDIR/locale" ]; then
        find "$D$SHAREDIR/locale" -path "*/LC_MESSAGES/ward.mo" -exec rm -f {} + 2>/dev/null || true
    fi

    unlink_system_dirs
    refresh_caches
    ok "Ward uninstalled from $D$PREFIX"
}

if [ "$UNINSTALL" -eq 1 ]; then
    do_uninstall
    exit 0
fi

if [ "$INSTALL_DEPS" -eq 1 ]; then
    install_distro_deps
fi

if [ "$CHECK_ONLY" -eq 1 ]; then
    check_prereqs
    exit $?
fi

check_system_build_deps() {
    missing_sys=""
    if ! have cc && ! have gcc && ! have clang; then
        missing_sys="${missing_sys:+$missing_sys, }C compiler (cc/gcc)"
    fi
    if [ "$HEADLESS" -eq 0 ]; then
        if ! have pkg-config; then
            missing_sys="${missing_sys:+$missing_sys, }pkg-config"
        else
            for pc in glib-2.0 gtk4 libadwaita-1; do
                if ! pkg-config --exists "$pc" 2>/dev/null; then
                    missing_sys="${missing_sys:+$missing_sys, }$pc"
                fi
            done
        fi
    fi
    [ -z "$missing_sys" ] && return 0

    warn "Missing system build dependencies: $missing_sys"
    if [ "$INSTALL_DEPS" -eq 0 ] && confirm_prompt "Install missing system build dependencies via your package manager now?"; then
        install_distro_deps
        # Re-check after installing.
        missing_sys=""
        if ! have cc && ! have gcc && ! have clang; then
            missing_sys="${missing_sys:+$missing_sys, }C compiler (cc/gcc)"
        fi
        if [ "$HEADLESS" -eq 0 ]; then
            if ! have pkg-config; then
                missing_sys="${missing_sys:+$missing_sys, }pkg-config"
            else
                for pc in glib-2.0 gtk4 libadwaita-1; do
                    if ! pkg-config --exists "$pc" 2>/dev/null; then
                        missing_sys="${missing_sys:+$missing_sys, }$pc"
                    fi
                done
            fi
        fi
        [ -z "$missing_sys" ] && return 0
    fi
    die "missing system build dependencies ($missing_sys); run with --install-deps (e.g. sudo ./install.sh --install-deps) or pass --binary /path/to/ward"
}

# ----------------------------------------------------------------------------
# Resolve or build the native ward binary
# ----------------------------------------------------------------------------
build_or_find_binary() {
    if [ -n "$BINARY" ]; then
        [ -f "$BINARY" ] || die "--binary not found: $BINARY"
        return 0
    fi

    default_bin="$SRC/target/release/ward"
    if [ "$REBUILD" -eq 0 ] && [ -x "$default_bin" ]; then
        BINARY="$default_bin"
        info "Using built binary: $BINARY"
        return 0
    fi
    if [ "$REBUILD" -eq 0 ] && [ -x "$SRC/ward" ]; then
        BINARY="$SRC/ward"
        info "Using pre-built binary: $BINARY"
        return 0
    fi

    if [ "$NO_DEPS" -eq 0 ]; then
        check_system_build_deps
    fi

    cargo_bin=$(find_rust_tool cargo || true)
    rustc_bin=$(find_rust_tool rustc || true)
    rustup_bin=$(find_rust_tool rustup || true)

    if [ -z "$cargo_bin" ] || [ -z "$rustc_bin" ]; then
        missing_tools=""
        [ -n "$cargo_bin" ]  || missing_tools="${missing_tools:+$missing_tools, }cargo"
        [ -n "$rustc_bin" ]  || missing_tools="${missing_tools:+$missing_tools, }rustc"
        [ -n "$rustup_bin" ] || missing_tools="${missing_tools:+$missing_tools, }rustup"
        warn "Missing Rust toolchain component(s): $missing_tools"
        if [ "$NO_DEPS" -eq 0 ] && confirm_prompt "Install Rust toolchain (rustup + cargo) from https://rustup.rs now?"; then
            install_rustup
            cargo_bin=$(find_rust_tool cargo || true)
            rustc_bin=$(find_rust_tool rustc || true)
            rustup_bin=$(find_rust_tool rustup || true)
        fi
        if [ -z "$cargo_bin" ] || [ -z "$rustc_bin" ]; then
            warn "Install Rust with: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
            warn "Or run ./install.sh --install-deps, or pass --binary /path/to/ward"
            die "missing required Rust toolchain component(s): $missing_tools"
        fi
    fi

    if [ -z "$rustup_bin" ]; then
        warn "rustup not found (using system cargo/rustc at $(dirname "$cargo_bin"))"
    fi

    if ! rustc_version_ok "$rustc_bin"; then
        die "rustc ($("$rustc_bin" --version)) is too old; Ward requires Rust >= ${MIN_RUSTC_MAJOR}.${MIN_RUSTC_MINOR} (edition 2024). Install or update via rustup: https://rustup.rs"
    fi

    cargo_dir=$(dirname "$cargo_bin")
    PATH="$cargo_dir:$PATH"
    export PATH

    offline_flag=""
    if [ "${WARD_OFFLINE:-0}" = "1" ] || [ -d "$SRC/vendor" ]; then
        offline_flag="--offline"
    fi

    feature_flag=""
    if [ "$HEADLESS" -eq 1 ]; then
        feature_flag="--no-default-features"
    fi

    info "Building Ward release binary (cargo build --release --locked $offline_flag -p ward-gtk $feature_flag)..."
    if [ -n "${SUDO_USER:-}" ] && [ "$(id -u)" -eq 0 ]; then
        # Avoid creating root-owned target/ files when invoked via sudo.
        su -s /bin/sh "$SUDO_USER" -c "PATH='$cargo_dir:'\"\$PATH\" cd '$SRC' && '$cargo_bin' build --release --locked $offline_flag -p ward-gtk $feature_flag"
    else
        (cd "$SRC" && "$cargo_bin" build --release --locked $offline_flag -p ward-gtk $feature_flag)
    fi

    [ -x "$default_bin" ] || die "build finished but $default_bin was not produced"
    BINARY="$default_bin"
}

# Check write access before building so we fail fast if sudo is needed.
check_writable() {
    target="$D$PREFIX"
    while [ ! -e "$target" ] && [ "$target" != "/" ] && [ "$target" != "." ]; do
        target=$(dirname "$target")
    done
    if [ ! -w "$target" ]; then
        die "cannot write to $D$PREFIX (run with sudo, or use: ./install.sh --prefix \"\$HOME/.local\")"
    fi
}

# Auto-detect headless pre-built tarball (no desktop entry bundled).
if [ "$HEADLESS" -eq 0 ] && [ ! -f "$SRC/data/$APPID.desktop" ] && [ -x "$SRC/ward" ]; then
    HEADLESS=1
fi

check_writable
build_or_find_binary

# ----------------------------------------------------------------------------
# Install files
# ----------------------------------------------------------------------------
if [ "$HEADLESS" -eq 1 ]; then
    info "Installing Ward (headless) into $D$PREFIX..."
else
    info "Installing Ward into $D$PREFIX..."
fi

# If upgrading in-place over Python Ward, remove stale Python package files.
if [ -z "$D" ] && [ -d "$PREFIX/lib/ward" ]; then
    info "Removing legacy Python Ward files in $PREFIX/lib/ward..."
    rm -rf "$PREFIX/lib/ward"
fi

# 1. Native binary
mkdir -p "$D$BINDIR"
install -m 0755 "$BINARY" "$D$BINDIR/ward"

if [ "$HEADLESS" -eq 0 ]; then
    # 2. Desktop entry (patch Exec=ward to $BINDIR/ward so user-prefix installs launch cleanly)
    if [ -f "$SRC/data/$APPID.desktop" ]; then
        mkdir -p "$D$SHAREDIR/applications"
        sed "s|^Exec=ward|Exec=$BINDIR/ward|" \
            "$SRC/data/$APPID.desktop" > "$D$SHAREDIR/applications/$APPID.desktop"
        chmod 0644 "$D$SHAREDIR/applications/$APPID.desktop"
    fi

    # 3. AppStream metainfo
    if [ -f "$SRC/data/$APPID.metainfo.xml" ]; then
        mkdir -p "$D$SHAREDIR/metainfo"
        install -m 0644 "$SRC/data/$APPID.metainfo.xml" "$D$SHAREDIR/metainfo/$APPID.metainfo.xml"
    fi

    # 4. Icons (hicolor theme + pixmaps + private fallback under share/ward/icons)
    if [ -d "$SRC/data/icons/hicolor" ]; then
        for f in $(cd "$SRC/data/icons/hicolor" && find . -type f); do
            rel=${f#./}
            dir=$(dirname "$rel")
            mkdir -p "$D$SHAREDIR/icons/hicolor/$dir" "$D$SHAREDIR/ward/icons/hicolor/$dir"
            install -m 0644 "$SRC/data/icons/hicolor/$rel" "$D$SHAREDIR/icons/hicolor/$rel"
            install -m 0644 "$SRC/data/icons/hicolor/$rel" "$D$SHAREDIR/ward/icons/hicolor/$rel"
        done
        if [ -f "$SRC/data/icons/hicolor/128x128/apps/$APPID.png" ]; then
            mkdir -p "$D$SHAREDIR/pixmaps"
            install -m 0644 "$SRC/data/icons/hicolor/128x128/apps/$APPID.png" "$D$SHAREDIR/pixmaps/$APPID.png"
        fi
    fi

    # 5. Notification & call sounds
    if [ -d "$SRC/data/sounds" ]; then
        mkdir -p "$D$SHAREDIR/ward/sounds"
        for s in "$SRC"/data/sounds/*.oga; do
            [ -f "$s" ] || continue
            install -m 0644 "$s" "$D$SHAREDIR/ward/sounds/$(basename "$s")"
        done
        if [ -f "$SRC/LICENSES/sound-theme-freedesktop-CREDITS.txt" ]; then
            install -m 0644 "$SRC/LICENSES/sound-theme-freedesktop-CREDITS.txt" \
                "$D$SHAREDIR/ward/sounds/CREDITS.txt"
        fi
    fi

    # 6. Translations (.po -> .mo)
    if [ -d "$SRC/po" ]; then
        for po in "$SRC"/po/*.po; do
            [ -f "$po" ] || continue
            lang=$(basename "$po" .po)
            mo_dir="$D$SHAREDIR/locale/$lang/LC_MESSAGES"
            mkdir -p "$mo_dir"
            if have msgfmt; then
                msgfmt -o "$mo_dir/ward.mo" "$po"
            elif have python3 && [ -f "$SRC/packaging/msgfmt.py" ]; then
                python3 "$SRC/packaging/msgfmt.py" "$po" "$mo_dir/ward.mo"
            fi
        done
    fi
fi

# 7. Man page
if [ -f "$SRC/data/ward.1" ]; then
    mkdir -p "$D$MANDIR"
    install -m 0644 "$SRC/data/ward.1" "$D$MANDIR/ward.1"
fi

# 8. Shell completions
if [ -f "$SRC/data/completions/ward.bash" ]; then
    mkdir -p "$D$SHAREDIR/bash-completion/completions"
    install -m 0644 "$SRC/data/completions/ward.bash" "$D$SHAREDIR/bash-completion/completions/ward"
fi
if [ -f "$SRC/data/completions/_ward" ]; then
    mkdir -p "$D$SHAREDIR/zsh/site-functions"
    install -m 0644 "$SRC/data/completions/_ward" "$D$SHAREDIR/zsh/site-functions/_ward"
fi
if [ -f "$SRC/data/completions/ward.fish" ]; then
    mkdir -p "$D$SHAREDIR/fish/vendor_completions.d"
    install -m 0644 "$SRC/data/completions/ward.fish" "$D$SHAREDIR/fish/vendor_completions.d/ward.fish"
fi

# 9. Systemd user service & runit service (GUI background daemon; skipped in headless mode)
if [ "$HEADLESS" -eq 0 ]; then
    if [ "${WARD_NO_SYSTEMD:-0}" != "1" ] && [ -f "$SRC/data/init/ward.service" ]; then
        mkdir -p "$D$PREFIX/lib/systemd/user"
        sed "s|@BINDIR@|$BINDIR|g" "$SRC/data/init/ward.service" > "$D$PREFIX/lib/systemd/user/ward.service"
        chmod 0644 "$D$PREFIX/lib/systemd/user/ward.service"
    fi
    if [ -d "$SRC/data/init/runit" ]; then
        mkdir -p "$D$SHAREDIR/ward/runit/log"
        sed "s|@BINDIR@|$BINDIR|g" "$SRC/data/init/runit/run" > "$D$SHAREDIR/ward/runit/run"
        chmod 0755 "$D$SHAREDIR/ward/runit/run"
        if [ -f "$SRC/data/init/runit/log/run" ]; then
            install -m 0755 "$SRC/data/init/runit/log/run" "$D$SHAREDIR/ward/runit/log/run"
        fi
    fi

    # 10. Post-install cache updates & system links
    link_system_dirs
    refresh_caches
fi

ok "Installed Ward to $D$BINDIR/ward"
if [ -z "$D" ]; then
    case ":$PATH:" in
        *":$BINDIR:"*) ;;
        *) warn "$BINDIR is not in your PATH; add it or run $BINDIR/ward directly" ;;
    esac

    # Warn if another ward binary or higher-priority .desktop file (e.g. an older Python Ward)
    # shadows the newly installed Ward-Rust binary.
    installed_real=$(readlink -f "$BINDIR/ward" 2>/dev/null || printf '%s' "$BINDIR/ward")
    resolved_ward=$(command -v ward 2>/dev/null || true)
    resolved_real=$(readlink -f "$resolved_ward" 2>/dev/null || printf '%s' "$resolved_ward")
    if [ -n "$resolved_ward" ] && [ "$resolved_real" != "$installed_real" ]; then
        warn "Another 'ward' binary comes first in PATH: $resolved_ward (installed: $BINDIR/ward)"
        warn "Remove the older installation so 'ward' launches $BINDIR/ward"
    fi
    for other_bin in /usr/bin/ward /usr/local/bin/ward "$(target_user_home)/.local/bin/ward"; do
        other_real=$(readlink -f "$other_bin" 2>/dev/null || printf '%s' "$other_bin")
        if [ "$other_real" != "$installed_real" ] && [ -x "$other_bin" ]; then
            warn "Another 'ward' installation exists at $other_bin; uninstall it to avoid launching an older version"
        fi
    done
    user_desktop="$(target_user_home)/.local/share/applications/$APPID.desktop"
    if [ "$PREFIX" != "$(target_user_home)/.local" ] && [ -f "$user_desktop" ]; then
        warn "User desktop entry $user_desktop overrides system-wide $SHAREDIR/applications/$APPID.desktop"
        warn "Remove it if your app launcher starts an older Ward installation"
    fi
fi
