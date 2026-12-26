<h1 align="center">Ward (Rust)</h1>

<p align="center">
  <img src="data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward.svg" alt="Ward icon" width="128" height="128">
</p>

<p align="center">
  <a href="https://github.com/smiley-mcsmiles/Ward-Rust/releases"><img src="https://img.shields.io/badge/version-1.2.0-blue.svg?style=flat-square" alt="Version 1.2.0"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-green.svg?style=flat-square" alt="MIT License"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/rust-2024%20edition-orange.svg?style=flat-square" alt="Rust 2024 Edition"></a>
  <a href="https://gtk.org"><img src="https://img.shields.io/badge/toolkit-GTK4%20%7C%20Libadwaita-red.svg?style=flat-square" alt="GTK4 Libadwaita"></a>
  <a href="https://xmpp.org"><img src="https://img.shields.io/badge/protocol-XMPP%20%7C%20Matrix%20%7C%20PQ%20%7C%20OMEMO%20%7C%20Megolm-purple.svg?style=flat-square" alt="XMPP, Matrix, PQ, OMEMO and Megolm"></a>
  <a href="https://github.com/smiley-mcsmiles/Ward-Rust"><img src="https://img.shields.io/badge/calls-Jingle%20%7C%20Matrix%20VoIP%20%7C%20MatrixRTC-teal.svg?style=flat-square" alt="Calls: Jingle, Matrix VoIP and MatrixRTC"></a>
  <a href="https://github.com/smiley-mcsmiles/Ward-Rust"><img src="https://img.shields.io/badge/platform-Linux%20%7C%20BSD-lightgrey.svg?style=flat-square" alt="Linux and the BSDs"></a>
</p>

<p align="center"><strong>Private messaging on XMPP and Matrix — native Rust + GTK 4 &amp; Libadwaita, encrypted by default.</strong></p>

**Ward-Rust** is the active native Rust desktop client (replacing the archived Python [Ward](https://github.com/smiley-mcsmiles/Ward) codebase): a single fast native binary with **zero Python runtime dependencies** (only GTK 4 and Libadwaita are linked dynamically). Run **XMPP** and **Matrix** accounts side-by-side in one unified client. XMPP chats are end-to-end encrypted with **Ward PQ** (PQXDH + SPQR) by default, with pure-Rust **OMEMO 2**, **Legacy OMEMO 0.3**, and optional **OpenPGP** built in; Matrix chats use pure-Rust **Olm/Megolm** E2EE via `vodozemac` with Cross-Signing, SSSS Recovery Key & Key Backup, and SAS/QR device verification. Messages are written in Markdown (with native LaTeX math, clickable task lists, and CSV-exportable tables), and Ward interoperates with Conversations, Monal, Dino, Gajim, Element, Cinny, Ward-Android, and any XMPP or Matrix homeserver.

Ward-Rust is **100% profile-compatible** with Python Ward: it reads your existing `~/.config/ward` and `~/.local/share/ward` SQLite database, OMEMO/PQ identity keys, and trust decisions seamlessly.

![An encrypted chat in Ward](docs/screenshots/chat.png)

| | |
| --- | --- |
| ![A group with its members panel](docs/screenshots/group.png) | ![Dark style](docs/screenshots/chat-dark.png) |
| ![Bubbles layout](docs/screenshots/bubbles.png) | ![Preferences](docs/screenshots/preferences.png) |

<p align="center"><img src="docs/screenshots/narrow.png" alt="Ward on a phone-sized screen" width="260"></p>

## Features

- **Native Rust, zero Python dependencies.** Single compiled binary linking only against `gtk4` and `libadwaita`. SQLite 3 + FTS5 (`rusqlite`), XMPP + TLS (`tokio-rustls`), Matrix Client-Server + E2EE (`ward-matrix` + `vodozemac`), DNS SRV (`hickory-resolver`), Ward PQ (`ward_pq`), OMEMO 2 & Legacy OMEMO (`ward-omemo`), WebRTC (`str0m`), Secret Service keyring (`oo7`/`zbus`), Markdown (`pulldown-cmark`), image decoding, and QR generation are all built into the binary.
- **Encrypted by default (XMPP & Matrix).** On XMPP, **Ward PQ** (`urn:ward:pq:0` PQXDH with ML-KEM-1024 + X25519 + Ed25519 and Sparse Post-Quantum Ratchet) is the default primary protocol, falling back cleanly to pure-Rust **OMEMO 2** (XEP-0384 with Stanza Content Encryption) and **Legacy OMEMO 0.3** (`eu.siacs.conversations.axolotl`). On Matrix, Ward implements native **Olm / Megolm** E2EE (`vodozemac`), **Cross-Signing**, **SSSS Recovery Key & encrypted Key Backup**, and **SAS emoji / QR device verification** — alongside per-chat protocol overrides, BTBV or manual trust, new-device banners, device backup/restore, and trust export.
- **OpenPGP, optional.** XEP-0373/0374 for chats with Gajim's OpenPGP users. Ward shares the GnuPG keyring that [GPGMan](https://github.com/Smiley-McSmiles/GPGMan) manages: pick a key you made there, or import an `.asc` key file.
- **Rich messages & native LaTeX math.** Markdown rendered into native GTK 4 widgets: syntax-highlighted code blocks with line numbers, wrap toggle and Save/Copy, zebra-striped tables with Save/Copy as CSV, clickable task list checkboxes (synced via XEP-0308), quotes, **Matrix threads**, **polls**, **spoilers**, mentions, emoji, **Authenticated Media**, and native inline (`$...$`, `\(...\)`) and display (`$$...$$`, `\[...\]`) LaTeX math rendering.
- **Modern messaging UX.** Bubbles (default), Cozy, and Compact layouts with encryption-coded bubble colors (blue for Ward PQ and encrypted Matrix / Megolm, green for XMPP OMEMO, red for unencrypted), replies, reactions, edits with history, delete for everyone, delivery and read receipts synced across devices, typing notifications, **Silent Send** and **Scheduled Send**, **Saved Messages** (Note to self, `Ctrl+Shift+S`), drafts, encrypted files and images, full-text search, message requests, blocking, and spam reports.
- **Audio and video calls.** Jingle + ICE + DTLS-SRTP (XMPP) and **Matrix VoIP v1** + **MatrixRTC / LiveKit SFU** group calls via pure-Rust `str0m` WebRTC with STUN/TURN from your server, interoperable with Conversations, Dino, Gajim, Element, and Ward.
- **Groups, channels, Spaces & Element parity.** XMPP private groups and public channels plus Matrix rooms and **Spaces** ("Groups & Spaces" sidebar section) with presets, invites, populated members panels with right-click moderation/PM/mention/invite actions, **Threads**, **Polls**, **Pinned Messages**, **Power Levels**, **Room Inspector**, **Matrix DevTools**, **Spoilers**, **Stickers**, **Locations**, **Custom Emotes**, **Room Tags & Unread Markers**, **Server ACLs**, and public directory / federated room search.
- **Several accounts & server administration.** Simultaneous XMPP and Matrix accounts with custom per-account colors, custom Matrix Account Settings, OIDC / MAS (MSC3861) refresh-token rotation & in-place re-authentication, unverified login alerts, certificate pinning for self-hosted servers, proxies and Tor, in-band registration, XMPP ad-hoc server commands & XML console, **Matrix Server Administration** (Synapse Admin API & Conduwuit/Tuwunel `#admins:` rooms), invite links, and service discovery browser.
- **Headless mode, MCP server & AI bridge (optional).** Run Ward without GTK (`--headless`), expose dual-protocol XMPP + Matrix messaging over stdio MCP (`--mcp`) or a local JSON API (`--api`), and bridge chats to AI coding harnesses (`agy`, `opencode`, `claude`, `codex`, `openclaw`, `hermes`) with per-chat isolated workspaces and sandboxed `systemd` units.
- **A good desktop citizen.** Adaptive from phones to wide screens, background mode, unread badge, StatusNotifierItem tray icon, `xmpp:` and `matrix:` / `matrix.to` link handling, and deep searchable preferences.

## Install

Ward-Rust runs on any Linux distribution and on FreeBSD, OpenBSD, and NetBSD with **GTK 4.16+ and libadwaita 1.6+**. Download packages from the [releases page](https://github.com/smiley-mcsmiles/Ward-Rust/releases):

| System | How |
| --- | --- |
| Debian 13+, Ubuntu 24.04+, Mint 22+, Pop!_OS | `sudo apt install ./ward_1.2.0_amd64.deb` (or `_arm64.deb` / `_armhf.deb` on ARM) |
| Raspberry Pi OS Lite / Headless ARM (Bookworm 12+ & Trixie 13+) | `sudo apt install ./ward-headless_1.2.0_arm64.deb` (or `_armhf.deb`; zero GTK deps, installs `/usr/bin/ward`) |
| Fedora 40+, RHEL 10, openSUSE | `sudo dnf install ./ward-1.2.0-1.x86_64.rpm` (`zypper install` on openSUSE) |
| Arch, Manjaro, EndeavourOS, Arch Linux ARM | `sudo pacman -U ward-1.2.0-1-Arch-x86_64.pkg.tar.xz` (or `-aarch64` / `-armv7h`), or the `PKGBUILD` in `dist/recipes/arch/` |
| Flatpak | `flatpak install --user ward-1.2.0.flatpak` (or build from `packaging/flatpak/`) |
| AppImage | `chmod +x ward-1.2.0-x86_64.AppImage && ./ward-1.2.0-x86_64.AppImage` |
| Void | `./package.sh void` (`xbps-install -R dist ward`), or `dist/recipes/void/template` |
| Alpine, postmarketOS | `dist/recipes/alpine/APKBUILD` (`abuild -r`) |
| Gentoo | `dist/recipes/gentoo/net-im/ward/` in a local overlay |
| FreeBSD / OpenBSD / NetBSD | Ports/pkgsrc recipes in `dist/recipes/` or `./install.sh --install-deps` |
| From source (any distro) | `sudo ./install.sh` (or `./install.sh --prefix ~/.local` without root) |

`install.sh` is plain POSIX `sh`. If `target/release/ward` is already built it installs it directly; otherwise it builds the release binary with `cargo` (dropping privileges back to `$SUDO_USER` when invoked with `sudo`). Useful options:

```sh
sudo ./install.sh --install-deps   # install GTK 4 / libadwaita build deps via apt, dnf, zypper, pacman, xbps, apk, emerge, pkg...
./install.sh --check               # verify GTK 4, libadwaita, rustc, and optional runtime tools
sudo ./install.sh                  # install system-wide into /usr/local (also cleans up legacy /usr/local/lib/ward)
./install.sh --prefix ~/.local     # install for current user only, no root required
./install.sh --rebuild             # force a fresh cargo release build before installing
sudo ./install.sh --uninstall      # remove Ward (your chats and settings in ~/.config/ward and ~/.local/share/ward stay)
```

`ward --check` prints the built-in feature and runtime report from an installed binary.

### Optional runtime extras

All encryption protocols (Ward PQ, OMEMO 2, Legacy OMEMO), SQLite + FTS5, Markdown, LaTeX math, WebRTC calls, and Secret Service keyring support are compiled directly into the `ward` binary. The only optional external tools are:

- **GnuPG** (`gpg` / `gnupg2`): only needed if you enable OpenPGP chats.
- **PipeWire / PulseAudio CLI** (`pw-play`, `paplay`, or `aplay`): for notification and ringtone sound playback.
- **xdg-desktop-portal**: for native file pickers and desktop notifications.

## Running in the background, systemd and runit

Closing the window keeps Ward connected (Preferences > General); **Ctrl+Q** or Quit stops it completely. "Start at login" uses XDG autostart, which works with any init system. Optional supervised services are also installed:

```sh
systemctl --user enable --now ward                                                    # systemd
mkdir -p ~/.config/service && cp -r /usr/share/ward/runit ~/.config/service/ward      # runit (Void, with turnstile)
```

### Memory & Graphics Renderer

Ward lets you choose the GTK graphics renderer under Preferences > Advanced > Graphics renderer (overridable via `GSK_RENDERER` or `WARD_RENDERER`). `ward --memory-report` prints a live memory breakdown of the running Ward instance.

## Tray icon

The tray icon (StatusNotifierItem over pure-Rust `zbus` D-Bus) works on KDE Plasma, Cinnamon, XFCE, LXQt, MATE, Budgie, and GNOME with the [AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/). Clicking it toggles the window, its menu provides Show, Preferences, and Quit, and the icon reflects your presence and unread state.

## Keyboard shortcuts

Everything works from the keyboard; **Ctrl+?** or **F1** lists every shortcut.

| Keys | Action |
| --- | --- |
| `Ctrl+K` | Find a chat or contact |
| `Ctrl+N` / `Ctrl+Shift+N` / `Ctrl+J` / `Ctrl+Shift+A` | New chat / new group / join a group / add a contact |
| `Ctrl+Shift+S` | Open Saved Messages (Note to self) |
| `Alt+Up`, `Alt+Down` (`Ctrl+Page Up/Down`) | Previous / next chat |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous chat with unread messages |
| `Alt+1` … `Alt+9` | Go to chat 1 to 9 |
| `Ctrl+F` / `Ctrl+Shift+F` | Search in this chat / search chats |
| `Ctrl+R` / `Ctrl+E` (or `Up`) | Reply to the last message / edit your last message |
| `Ctrl+Shift+Enter` | Send silently or schedule message |
| `Page Up` / `Page Down`, `Ctrl+End` | Scroll messages / jump to latest |
| `Ctrl+L` | Focus message composer |
| `Ctrl+U` or `Ctrl+O` | Send a file |
| `Ctrl+B` / `Ctrl+I` | Bold / italic |
| `Ctrl+Shift+R` / `Ctrl+Shift+M` / `Ctrl+Shift+P` / `Ctrl+Shift+I` | Mark read / mute / pin / chat details |
| `Escape` | Cancel reply or edit, close search, back to list on small screens |
| `Ctrl+Plus` / `Ctrl+Minus` / `Ctrl+0` | Text zoom |
| `Ctrl+,` / `F10` | Preferences / main menu |
| `Ctrl+W` | Close window (Ward stays connected in background) |
| `Ctrl+Q` | Quit Ward completely |

## Matrix Setup

Ward supports Matrix alongside XMPP in the same client and database:

- **Sign in:** Add a Matrix account under **Preferences > Accounts > Add Account** (or the welcome wizard) using either **Password** (`m.login.password`) or **OIDC / MAS Browser SSO** (MSC3861 / OAuth 2.0) with automatic `.well-known/matrix/client` homeserver discovery.
- **Recovery Key & device verification:** Enter your SSSS **Recovery Key** (or generate one) in Account / Encryption settings to unlock encrypted **Key Backup**, bootstrap **Cross-Signing**, and verify sessions with **SAS emoji** or **QR code** comparison.
- **Federated rooms & Spaces:** Press `Ctrl+J` to join any room or Space by ID or alias (for example `#fedora:fedoraproject.org`), or browse public directories and Spaces in the **Groups & Spaces** sidebar section.
- **Headless Matrix bot:** Configure an isolated Matrix agent account with:
  ```sh
  ward --profile bot --setup-agent --protocol matrix --jid @bot:matrix.org --homeserver https://matrix.org --owner @you:matrix.org
  ```

## OpenPGP and GPGMan

Turn OpenPGP on under Preferences > Encryption. With **Share GPGMan's keyring** enabled (default), Ward uses the `gpg` binary and GnuPG home directory configured in [GPGMan](https://github.com/Smiley-McSmiles/GPGMan), so keys created or imported in GPGMan appear in Ward and vice versa. Passphrases are always prompted by `gpg-agent`, never by Ward.

## Headless Bot Bridge & MCP

Ward-Rust includes the full headless XMPP daemon (`--headless`), stdio MCP server (`--mcp`), local Unix-socket JSON API (`--api`), and AI coding harness bridge (`--bridge`) in the same binary.

- Full setup & multi-harness guide: [`docs/BRIDGE.md`](docs/BRIDGE.md)
- Agent skill instructions (MCP tool usage & guest privacy): [`docs/agent/SKILL.md`](docs/agent/SKILL.md)
- Sample OpenCode agent permissions: [`examples/agents/`](examples/agents/)

Quick start with an isolated system user (`UID < 1000`, `nologin` shell) and sandboxed systemd service:

```sh
sudo useradd -r -m -d /var/lib/gemini -s /usr/sbin/nologin gemini
sudo -u gemini -H ward --profile gemini-bot --setup-agent
sudo ward --profile gemini-bot --headless --bridge --systemd --user gemini \
  --harness agy --model hydrogen --workdir /var/lib/gemini/workspaces
```

See [`docs/BRIDGE.md`](docs/BRIDGE.md) for harness configuration (`agy`, `opencode`, `claude`, `codex`, `openclaw`, `hermes`), chat commands, persona cards, and guest scoping.

## Building from source

Requires Rust (2024 edition, `rustc 1.88+`), `pkg-config`, and GTK 4 + Libadwaita development headers (`gtk4-devel libadwaita-devel` on Fedora, `libgtk-4-dev libadwaita-1-dev` on Debian/Ubuntu, `gtk4 libadwaita` on Arch).

```sh
git clone https://github.com/smiley-mcsmiles/Ward-Rust && cd Ward-Rust
cargo build --release -p ward-gtk
./target/release/ward                              # run directly
WARD_HOME=/tmp/ward-test ./target/release/ward     # isolated test profile
./target/release/ward --debug                      # verbose logging to terminal + ward-debug.log
```

Run the workspace test suite:

```sh
cargo test --workspace
```

See [ARCHITECTURE.md](ARCHITECTURE.md) for the workspace crate layout (`ward-pq`, `ward-omemo`, `ward-xmpp`, `ward-matrix`, `ward-storage`, `ward-markup`, `ward-calls`, `ward-core`, `ward-bridge`, `ward-gtk`) and design details.

## Packaging

`./package.sh` builds the source tarball, `.deb`, and Arch `.pkg.tar.xz` on any distribution (needing only `python3` for archive assembly), `.rpm` (where `rpmbuild` is installed, or with `--container`), `.xbps`, FreeBSD `.pkg`, and Flatpak, and generates recipes for Alpine, Gentoo, FreeBSD, OpenBSD, NetBSD, Void, Arch, RPM, and Flatpak into `dist/recipes/` along with `dist/SHA256SUMS`.

```sh
./package.sh                      # build everything this host supports + all recipes
./package.sh deb rpm arch         # build selected formats
./package.sh --version 1.1.5 --all  # bump version across Cargo.toml, man page, metainfo, README, CHANGELOG, then build
./package.sh --clean              # remove dist/ and build/
```

## Translating

Translatable strings live in `po/ward.pot`. Copy it to `po/<language>.po`, translate, and `install.sh` compiles `.mo` catalogs automatically.

## License

MIT — see [LICENSE](LICENSE).

All Rust crates used by Ward-Rust are permissively licensed (MIT, Apache-2.0, BSD, ISC, Zlib, Unicode-3.0). Notification sounds are from `sound-theme-freedesktop` and retain their own licenses; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and [LICENSES/](LICENSES/).
