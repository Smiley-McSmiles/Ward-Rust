# Ward-Rust Architecture & Transcoding Blueprint

This document is the authoritative architectural contract for transcoding **Ward** (`/home/woosah/Projects/ward`, ~40,650 LOC Python + GTK 4 + Libadwaita + Rust `ward_pq`) into a **100% native Rust** workspace at `/home/woosah/Projects/Ward-Rust` with complete feature, database, wire-protocol, and UI parity.

---

## 1. Design Principles & Environment Constraints

Verified build environment:
- **Toolchain**: `rustc 1.100.1` / `cargo 1.100.1` (Rust 2024 edition).
- **System C libraries (pkg-config present)**: `gtk4 4.24.2`, `libadwaita-1 1.10.0`, `glib-2.0 2.90.1`, `gio-2.0 2.90.1`, `pango 1.58.2`, `cairo 1.18.6`, `gdk-pixbuf-2.0 2.44.8`.
- **System C libraries NOT installed (zero-C-dep pure-Rust replacements)**:
  - No `sqlite3` dev package → **`rusqlite` with `features = ["bundled", "modern_sqlite"]`** (includes FTS5).
  - No `libsecret-1` dev package → **`oo7` (`native_crypto` + `tokio`)** over pure-Rust D-Bus (`zbus`), with encrypted-file fallback when no Secret Service daemon is running.
  - No `gpgme` dev package → **`gpg` CLI subprocess** via `tokio::process::Command` (exact parity with `ward/core/pgp/gnupg.py`).
  - No `gstreamer-*` dev packages → **`str0m` (`default-features = false, features = ["rust-crypto"]`)** pure-Rust Sans-IO WebRTC (ICE + DTLS + SRTP + RTP + SDP) + custom Jingle/STUN/TURN in `ward-calls`.
- **Native Post-Quantum Cryptography**: `/home/woosah/Projects/ward/rust/ward_pq` is copied directly into `crates/ward-pq` (crate name `ward_pq`) as a native Rust workspace dependency — **zero FFI overhead**, directly calling `ward_pq::keys`, `ward_pq::pqxdh`, `ward_pq::ratchet`, `ward_pq::types`.
- **Binary Database Compatibility**: `crates/ward-storage/migrations/` embeds the exact 4 SQL migrations (`0001_init.sql`..`0004_pq.sql`) from Python Ward. Existing `~/.local/share/ward/ward.db` profiles open and migrate seamlessly.
- **Headless / GUI Separation**: `ward-core` has **zero** GTK/GLib dependencies. It runs on `tokio` and broadcasts `CoreEvent` updates via `tokio::sync::broadcast`. `ward-gtk` bridges `tokio` ↔ `glib::MainContext` cleanly, while `ward-bridge` runs completely headless (Unix socket JSON-RPC 2.0, MCP stdio, AI harness bridge).

---

## 2. Workspace Crate Dependency Graph

```text
                       ┌──────────────────┐
                       │     ward-gtk     │  (binary: `ward`)
                       │  GTK4 + Adw UI   │
                       │  CLI / Tray / CSS│
                       └────────┬─────────┘
                                │
                 ┌──────────────┴──────────────┐
                 ▼                             ▼
       ┌──────────────────┐          ┌──────────────────┐
       │   ward-bridge    │          │                  │
       │  JSON-RPC / MCP  │─────────▶│    ward-core     │
       │  AI Harness Bot  │          │  Headless Engine │
       └──────────────────┘          └────────┬─────────┘
                                              │
        ┌──────────────┬──────────────┬───────┼───────┬──────────────┬──────────────┐
        ▼              ▼              ▼       ▼       ▼              ▼              ▼
  ┌───────────┐  ┌───────────┐  ┌──────────┐ │ ┌───────────┐  ┌───────────┐  ┌───────────┐
  │  ward_pq  │  │ward-omemo │  │ward-xmpp │ │ │ward-calls │  │ward-markup│  │ward-storage│
  │PQXDH+SPQR │  │OMEMO2+0.3 │  │Async XMPP│ │ │Jingle/ICE │  │MD/393/TeX │  │SQLite+XDG │
  └───────────┘  └───────────┘  └────▲─────┘ │ └─────┬─────┘  └───────────┘  └───────────┘
                                     └───────┴───────┘
```

### Workspace Members
| Directory | Crate Name | Role |
|---|---|---|
| `crates/ward-pq` | `ward_pq` | Post-quantum PQXDH (ML-KEM-1024 + X25519 + Ed25519) + SPQR ratchet (copied verbatim from `rust/ward_pq`) |
| `crates/ward-omemo` | `ward-omemo` | From-scratch pure-Rust OMEMO 2 (XEP-0384), Legacy OMEMO (0.3), X3DH, Double Ratchet, XEdDSA, SCE (XEP-0420) |
| `crates/ward-xmpp` | `ward-xmpp` | From-scratch async XMPP stream, DNS SRV/TLS/SASL, XML DOM, XEP-0198 SM, Carbons, MAM, MUC, PEP, Disco, HTTP Upload |
| `crates/ward-matrix` | `ward-matrix` | Pure-Rust Matrix Client-Server (v1.1–v1.16, MSC4186/3861/3401), E2EE (`vodozemac` Olm/Megolm, Cross-Signing, SSSS, Key Backup, SAS/QR), VoIP v1, MatrixRTC/LiveKit, and Server Admin |
| `crates/ward-matrix-jni` | `ward-matrix-jni` | Standalone JNI bridge crate (`cdylib`/`rlib`) exposing `ward-matrix` and SQLite E2EE persistence to Ward Android |
| `crates/ward-storage` | `ward-storage` | Bundled SQLite + FTS5 repositories, schema migrations 1–4+, XDG paths, JSON settings & schema defaults |
| `crates/ward-markup` | `ward-markup` | Markdown (`pulldown-cmark`), XEP-0393 Message Styling, emoji shortcodes, native LaTeX math parser & renderer |
| `crates/ward-calls` | `ward-calls` | Jingle (XEP-0166/0167/0353), STUN/TURN (XEP-0215), SDP↔Jingle translation, `str0m` Sans-IO WebRTC engine |
| `crates/ward-core` | `ward-core` | Headless core engine: accounts, sessions, roster, chats, MUC, E2E orchestrator (PQ/OMEMO/PGP), files, history, calls, notifications |
| `crates/ward-bridge` | `ward-bridge` | Headless runner, Unix-socket JSON-RPC 2.0 API, MCP stdio server, AI harness bridge (`opencode`, `agy`, `claude`, `codex`, `openclaw`, `hermes`) |
| `crates/ward-gtk` | `ward-gtk` (`ward` bin) | Native GTK 4 + Libadwaita GUI, CLI (`clap`), tray (StatusNotifierItem via `zbus`), embedded CSS & symbolic SVG icons |

---

## 3. Complete 1:1 Python-to-Rust Module Mapping

### 3.1 Top-Level & Utility Modules (`ward/*.py`)
| Python Module | LOC | Target Rust Crate & Module | Notes |
|---|---:|---|---|
| `ward/__init__.py` | 10 | `ward-core/src/lib.rs` | `APP_NAME`, `APP_ID`, `NS_MARKDOWN`, version |
| `ward/__main__.py` | 5 | `ward-gtk/src/main.rs` | Binary entry point |
| `ward/main.py` | 177 | `ward-gtk/src/main.rs` | `clap` CLI (`--headless`, `--bridge`, `--mcp`, `--api`, `--setup-agent`, `--check`, `--profile`, `--background`, `--quit`, `--systemd`, `--debug`) |
| `ward/aio.py` | 351 | `ward-gtk/src/runtime.rs` | Multi-threaded `tokio::Runtime` bridged to `glib::MainContext` via `async_channel` |
| `ward/paths.py` | 154 | `ward-storage/src/paths.rs` | XDG dirs (`WARD_HOME`, `--profile`, DB, cache, downloads, avatars, sockets) |
| `ward/schema.py` | 474 | `ward-storage/src/schema.rs` | All preference & per-account option schemas, defaults, validation |
| `ward/settings.py` | 112 | `ward-storage/src/settings.rs` | JSON settings persistence + change broadcast |
| `ward/util.py` | 139 | `ward-core/src/util.rs` | JID helpers, timestamps, formatting, atomic file writes |
| `ward/log.py` | 82 | `ward-gtk/src/logging.rs` | `tracing` + `tracing-subscriber` file/terminal logging |
| `ward/i18n.py` | 47 | `ward-core/src/i18n.rs` | Gettext/string passthrough helpers |
| `ward/qr.py` | 286 | `ward-core/src/qr.rs` | `qrcode` crate → SVG/PNG/matrix for `xmpp:` URIs & OMEMO/PQ fingerprints |
| `ward/credits.py` | 35 | `ward-gtk/src/about.rs` | About dialog credits & licenses |
| `ward/deps.py` | 419 | `ward-gtk/src/check.rs` | `--check` capability & runtime diagnostics report |
| `ward/extras.py` | 211 | *(eliminated)* | Native binary needs no Python venv/extras activation |
| `ward/memreport.py` | 224 | `ward-gtk/src/memreport.rs` | `/proc/self/smaps_rollup` + internal cache stats |
| `ward/headless.py` | 241 | `ward-bridge/src/headless.rs` | Headless lifecycle, `--setup-agent`, `--api`, `--systemd` unit installer |

### 3.2 Core Engine (`ward/core/**/*.py`)
| Python Module | LOC | Target Rust Crate & Module | Notes |
|---|---:|---|---|
| `ward/core/core.py` | 570 | `ward-core/src/core.rs` | `Core` coordinator, lifecycle, network monitor (`zbus` NetworkManager/portal), retention |
| `ward/core/models.py` | 598 | `ward-core/src/models.rs` + `ward-storage/src/models.rs` | Plain Rust structs + `CoreEvent` (GTK wraps in `GObject` subclasses in `ward-gtk/src/models.rs`) |
| `ward/core/accounts.py` | 163 | `ward-core/src/accounts.rs` | Account CRUD, ordering, color assignment |
| `ward/core/session.py` | 840 | `ward-core/src/session.rs` + `ward-xmpp/src/client.rs` | Per-account XMPP session, reconnect backoff, SM resumption, IQ/message/presence dispatch |
| `ward/core/stanzas.py` | 644 | `ward-xmpp/src/stanzas.rs` | Raw XML message parser & builder for all XEPs (SID, Receipts, Markers, Chatstates, Correction, Retraction, Moderation, Reactions, Reply, Fallback, OOB, SFS, ESFS, Spoiler, Reference, Silent, EME, Carbons, MAM, Delay) |
| `ward/core/resolver.py` | 101 | `ward-xmpp/src/resolver.rs` | `hickory-resolver` DNS SRV (`_xmpps-client`, `_xmpp-client`) + A/AAAA |
| `ward/core/proxy.py` | 229 | `ward-xmpp/src/proxy.rs` | SOCKS5 / HTTP CONNECT proxy dialer + Tor support |
| `ward/core/register.py` | 336 | `ward-core/src/register.rs` | XEP-0077 In-Band Registration + Data Forms |
| `ward/core/disco.py` | 209 | `ward-core/src/disco.rs` | XEP-0030 Service Discovery + XEP-0115 Entity Caps cache |
| `ward/core/pep.py` | 131 | `ward-core/src/pep.rs` | XEP-0060/0163 PEP publish/fetch/retract/subscribe helpers |
| `ward/core/forms.py` | 205 | `ward-xmpp/src/forms.rs` | XEP-0004 Data Forms parser/serializer |
| `ward/core/roster.py` | 776 | `ward-core/src/roster.rs` | RFC 6121 Roster, subscriptions, presence aggregation, avatars (XEP-0084), nicknames (XEP-0172), blocking (XEP-0191) |
| `ward/core/chats.py` | 652 | `ward-core/src/chats.rs` | Chat list management, unread/mention counters, pinning, muting, archiving, folders, message pagination |
| `ward/core/chat.py` | 1131 | `ward-core/src/chat.rs` | Incoming/outgoing message pipeline, dedup, carbons, edits (XEP-0308), retractions (XEP-0424), reactions (XEP-0444), replies (XEP-0461), receipts (XEP-0184), markers (XEP-0333), typing (XEP-0085), pending_ops |
| `ward/core/muc.py` | 960 | `ward-core/src/muc.rs` | XEP-0045 MUC join/leave/create/configure, XEP-0402 Bookmarks 2, XEP-0421 Occupant IDs, XEP-0425 Moderation, invites, PMs, member roles/affiliations |
| `ward/core/history.py` | 226 | `ward-core/src/history.rs` | XEP-0313 MAM sync & backfill (account archive + MUC archives) |
| `ward/core/search.py` | 177 | `ward-core/src/search.rs` | FTS5 full-text search with filters (`from:`, `before:`, `after:`, `has:file`) |
| `ward/core/requests.py` | 106 | `ward-core/src/requests.rs` | Message requests (strangers) accept/decline/block |
| `ward/core/names.py` | 44 | `ward-core/src/names.rs` | Display name resolution across contacts/MUC occupants |
| `ward/core/colors.py` | 87 | `ward-core/src/colors.rs` | XEP-0392 Consistent Color Generation (HSLuv/CB-safe) |
| `ward/core/uri.py` | 147 | `ward-core/src/uri.rs` | RFC 5122 `xmpp:` URI parser (message, join, register, OMEMO/PQ fingerprints) |
| `ward/core/http.py` | 194 | `ward-core/src/http.rs` | `reqwest` HTTP client with proxy support, streaming download/upload, progress callbacks |
| `ward/core/files.py` | 508 | `ward-core/src/files.rs` | XEP-0363 HTTP File Upload, XEP-0454 `aesgcm://` encryption/decryption, XEP-0447 SFS, cache management |
| `ward/core/images.py` | 267 | `ward-core/src/images.rs` | `image` crate thumbnailing, EXIF stripping, avatar sizing |
| `ward/core/secrets.py` | 129 | `ward-core/src/secrets.rs` | `oo7` Secret Service keyring + encrypted file fallback |
| `ward/core/portal.py` | 190 | `ward-core/src/portal.rs` | XDG Desktop Portal (`zbus`: background/autostart, open URI, notifications) |
| `ward/core/notify.py` | 149 | `ward-core/src/notify.rs` | Desktop notifications (`org.freedesktop.Notifications` via `zbus`) + sound cues |
| `ward/core/admin.py` | 212 | `ward-core/src/admin.rs` | XEP-0050 Ad-Hoc Commands (server admin commands) |
| `ward/core/e2e.py` | 382 | `ward-core/src/e2e.rs` | Unified E2EE policy engine (PQ → OMEMO 2 → Legacy OMEMO → OpenPGP → Plain), pre-quantum warnings, diagnostics report |
| `ward/core/stun.py` | 289 | `ward-calls/src/stun.rs` | RFC 5389/8489 STUN client & message codec |
| `ward/core/turn.py` | 301 | `ward-calls/src/turn.rs` | XEP-0215 External Service Discovery + TURN credential management |
| `ward/core/calls/jingle.py` | 436 | `ward-calls/src/jingle.rs` | XEP-0166/0167/0176/0320/0353 Jingle XML ↔ SDP bidirectional codec |
| `ward/core/calls/media.py` | 682 | `ward-calls/src/media.rs` | Pure-Rust `str0m` Sans-IO WebRTC session + UDP socket loop + audio/video frame hooks |
| `ward/core/calls/service.py` | 822 | `ward-calls/src/service.rs` + `ward-core/src/calls.rs` | Call state machine, JMI ringing/proceed/accept/retract/reject, timeouts, call log messages |
| `ward/core/markup/__init__.py` | 49 | `ward-markup/src/lib.rs` | Public markup API |
| `ward/core/markup/tree.py` | 143 | `ward-markup/src/tree.rs` | `Document`, `Block`, `Run`, `Style`, `merge_runs` |
| `ward/core/markup/parse.py` | 494 | `ward-markup/src/markdown.rs` | `pulldown-cmark` GFM (tables, task lists, strikethrough) + math (`$...$`, `$$...$$`) + spoilers (`\|\|...\|\|`) + mentions + directives + autolinks |
| `ward/core/markup/styling.py` | 148 | `ward-markup/src/styling.rs` | XEP-0393 Message Styling parser |
| `ward/core/markup/plain.py` | 151 | `ward-markup/src/plain.rs` | Plain-text & HTML exporter from `Document` |
| `ward/core/markup/emoji.py` | 159 | `ward-markup/src/emoji.rs` | `:shortcode:` lookup, search, and emoji-only jumbo detection |
| `ward/core/markup/latex.py` | 657 | `ward-markup/src/latex.rs` | Native LaTeX math tokenizer, AST, Unicode & SVG/box layout renderer |
| `ward/core/omemo/__init__.py` | 44 | `ward-omemo/src/lib.rs` | OMEMO public exports |
| `ward/core/omemo/sce.py` | 73 | `ward-omemo/src/sce.rs` | XEP-0420 Stanza Content Encryption envelope builder & verifier |
| `ward/core/omemo/trust.py` | 117 | `ward-omemo/src/trust.rs` | BTBV (Blind Trust Before Verification) trust model |
| `ward/core/omemo/storage.py` | 43 | `ward-omemo/src/store.rs` | `OmemoStore` trait backed by `omemo_store` + `omemo_devices` tables |
| `ward/core/omemo/service.py` | 1289 | `ward-omemo/src/session.rs` + `ward-core/src/omemo.rs` | Full OMEMO 2 + Legacy OMEMO 0.3 PEP device list/bundle publish, X3DH, Double Ratchet, group/1:1 encrypt/decrypt, diagnostics |
| `ward/core/pgp/gnupg.py` | 306 | `ward-core/src/pgp/gnupg.rs` | `gpg` CLI subprocess wrapper (keygen, export/import, sign/encrypt/decrypt, fingerprint listing) |
| `ward/core/pgp/service.py` | 379 | `ward-core/src/pgp/service.rs` | XEP-0373/0374 OpenPGP for XMPP (PEP keylist/pubkey publish, signcrypt envelope, trust) |
| `ward/core/pq/ffi.py` | 321 | *(eliminated — direct Rust calls to `ward_pq`)* | Zero-overhead native crate calls |
| `ward/core/pq/stanzas.py` | 254 | `ward-core/src/pq/stanzas.rs` | `urn:ward:pq:0` XML bundle, device list, and encrypted envelope codecs |
| `ward/core/pq/storage.py` | 285 | `ward-core/src/pq/storage.rs` | `pq_store` + `pq_devices` SQLite persistence |
| `ward/core/pq/service.py` | 1194 | `ward-core/src/pq/service.rs` | PQXDH + SPQR session manager, PEP publish/fetch, OPK/PQOPK replenishment, SPK rotation, BTBV trust, diagnostics |
| `ward/core/storage/db.py` | 436 | `ward-storage/src/db.rs` | SQLite WAL connection, migrations 1–4, typed query/mutation repositories |

### 3.3 API, MCP & AI Harness Bridge (`ward/api/`, `ward/mcp/`, `ward/bridge/`)
| Python Module | LOC | Target Rust Crate & Module | Notes |
|---|---:|---|---|
| `ward/api/server.py` | 443 | `ward-bridge/src/api.rs` | Unix-socket JSON-RPC 2.0 server & client (`status`, `list_chats`, `get_messages`, `search_messages`, `wait_for_messages`, `send_message`, `send_file`, `react`, `retract`, `mark_read`, `list_contacts`, `bridge_status`, etc.) |
| `ward/mcp/server.py` | 358 | `ward-bridge/src/mcp.rs` | Stdio MCP JSON-RPC 2.0 server (`2024-11-05`), tools + base64 image attachments |
| `ward/bridge/config.py` | 156 | `ward-bridge/src/config.rs` | TOML config loader, model aliases, thinking modes, owner/guest ACL |
| `ward/bridge/adapters.py` | 339 | `ward-bridge/src/adapters.rs` | Subprocess/HTTP adapters for `opencode`, `agy`/`antigravity`, `claude`, `codex`, `openclaw`, `hermes`, `command`, `webhook` |
| `ward/bridge/cards.py` | 256 | `ward-bridge/src/cards.rs` | Model card discovery & formatting |
| `ward/bridge/commands.py` | 42 | `ward-bridge/src/commands.rs` | Chat slash-command parser (`/model`, `/harness`, `/thinking`, `/new`, `/status`, `/stop`, `/help`, etc.) |
| `ward/bridge/menu.py` | 51 | `ward-bridge/src/menu.rs` | Interactive status/help menus |
| `ward/bridge/runner.py` | 871 | `ward-bridge/src/runner.rs` | Debounced message dispatch, per-chat isolated workspaces, typing indicators, streaming/chunked replies, attachment handoff |

### 3.4 GTK 4 + Libadwaita Frontend (`ward/gui/`)
| Python Module | LOC | Target Rust Crate & Module | Notes |
|---|---:|---|---|
| `ward/gui/app.py` | 819 | `ward-gtk/src/app.rs` | `adw::Application`, single-instance activation, actions, keyboard shortcuts, URI handling, lifecycle |
| `ward/gui/window.py` | 525 | `ward-gtk/src/window.rs` | `adw::NavigationSplitView`, responsive collapse, search bar, banners, toast overlay |
| `ward/gui/sidebar.py` | 777 | `ward-gtk/src/sidebar.rs` | Chat list, pinned/folders/requests/archived tabs, account switcher, presence popover, filter/sort |
| `ward/gui/chatrow.py` | 286 | `ward-gtk/src/chatrow.rs` | Sidebar chat row widget (avatar, presence dot, unread/mention badge, preview, timestamp, mute/pin icons) |
| `ward/gui/conversation.py` | 2156 | `ward-gtk/src/conversation.rs` | Main chat view: header, E2E shield/banner, virtualized `gtk::ListView` message timeline, date separators, jump-to-bottom, multi-select, typing indicator, drop target |
| `ward/gui/message_row.py` | 1106 | `ward-gtk/src/message_row.rs` | Message bubble/row: reply quote, attachments, reactions bar, edit/status ticks, context popover (reply/edit/react/copy/retract/moderate/info) |
| `ward/gui/render.py` | 1006 | `ward-gtk/src/render.rs` | `ward_markup::Document` → GTK4 widgets + Pango markup (headings, code blocks with copy button, LaTeX math, tables, quotes, spoilers, links, jumbo emoji) |
| `ward/gui/composer.py` | 986 | `ward-gtk/src/composer.rs` | Rich input area: Markdown preview/toolbar, reply/edit banner, attachment staging, clipboard image paste, `/me` & slash commands, `@mention` & `:emoji:` autocomplete, voice note trigger |
| `ward/gui/emoji_picker.py` | 426 | `ward-gtk/src/emoji_picker.rs` | Searchable categorized emoji & reaction picker popover |
| `ward/gui/details.py` | 482 | `ward-gtk/src/details.rs` | Contact & group info sheet (profile, shared media, encryption settings, mute/notify, leave/block) |
| `ward/gui/members.py` | 269 | `ward-gtk/src/members.rs` | MUC occupant list sorted by role/affiliation, kick/ban/grant actions |
| `ward/gui/trust.py` | 749 | `ward-gtk/src/trust.rs` | PQ / OMEMO / OpenPGP device & key trust manager, QR scanner/display, fingerprint comparison, E2E diagnostics sheet |
| `ward/gui/dialogs.py` | 1125 | `ward-gtk/src/dialogs.rs` | Add account, register account, new chat, join/create MUC, invite, certificate trust prompt, account errors |
| `ward/gui/prefs.py` | 945 | `ward-gtk/src/prefs.rs` | `adw::PreferencesDialog` (Accounts, General, Appearance, Encryption, Notifications, Calls/STUN/TURN, Proxy, Advanced) |
| `ward/gui/welcome.py` | 426 | `ward-gtk/src/welcome.rs` | First-run onboarding & account setup wizard |
| `ward/gui/call.py` | 400 | `ward-gtk/src/call.rs` | Incoming call banner/dialog, active audio/video call window (mute, camera, screen, hangup, timer) |
| `ward/gui/video.py` | 125 | `ward-gtk/src/video.rs` | Video surface widget (`gtk::Picture` / `gdk::MemoryTexture` fed by `ward-calls` frames) |
| `ward/gui/tray.py` | 389 | `ward-gtk/src/tray.rs` | `org.kde.StatusNotifierItem` D-Bus tray icon via `zbus` (online/away/dnd/xa/unread/offline icons) |
| `ward/gui/admin.py` | 129 | `ward-gtk/src/admin.rs` | Ad-Hoc server command dialog |
| `ward/gui/forms_view.py` | 134 | `ward-gtk/src/forms_view.rs` | XEP-0004 Data Forms GTK widget generator |
| `ward/gui/tools.py` | 300 | `ward-gtk/src/tools.rs` | XML console & debug tools dialog |
| `ward/gui/widgets.py` | 792 | `ward-gtk/src/widgets.rs` | Reusable widgets: `Avatar`, `PresenceDot`, `ImageLightbox`, `AudioPlayer`, `FileCard` |
| `ward/gui/style.py` + `style.css` | 342 | `ward-gtk/src/style.rs` + `resources/style.css` | Embedded CSS provider, custom icon theme path, density/font/accent overrides |
| `ward/gui/compat.py` + `lifetime.py` | 705 | `ward-gtk/src/util.rs` | GTK4/Adw helpers (no Python GC/signal-leak workarounds needed; Rust RAII handles widget lifetimes) |

### 3.5 Static Assets
- `/home/woosah/Projects/ward/data/` → `/home/woosah/Projects/Ward-Rust/data/` (desktop entry, metainfo XML, manpage, icons, sounds, shell completions, systemd/runit units).
- `/home/woosah/Projects/ward/ward/gui/style.css` → `/home/woosah/Projects/Ward-Rust/crates/ward-gtk/resources/style.css`.
- `/home/woosah/Projects/ward/ward/gui/icons/` → `/home/woosah/Projects/Ward-Rust/crates/ward-gtk/resources/icons/` (27 custom symbolic SVG action icons + app icon).
- `/home/woosah/Projects/ward/po/` → `/home/woosah/Projects/Ward-Rust/po/`.

---

## 4. External Crates vs. From-Scratch Components

### 4.1 Verified External Crates (Pinned in Root `Cargo.toml`)
| Category | Crate | Version | Purpose |
|---|---|---|---|
| **GUI** | `gtk4` | `0.11.5` (`v4_16`) | Native GTK 4 bindings (verified against system GTK 4.24.2) |
| **GUI** | `libadwaita` | `0.9.2` (`v1_6`) | Native Libadwaita bindings (verified against system Libadwaita 1.10.0) |
| **Async / Net** | `tokio` | `1.54` (`full`) | Async runtime, TCP/UDP/Unix sockets, subprocesses, timers |
| **TLS** | `tokio-rustls` + `rustls` + `webpki-roots` | `0.26.6` / `0.23` (`ring`) / `1.0` | Pure-Rust TLS 1.2/1.3 (STARTTLS + Direct TLS + cert inspection/pinning) |
| **DNS** | `hickory-resolver` | `0.26` | Async DNS SRV (`_xmpps-client`, `_xmpp-client`) and A/AAAA |
| **HTTP** | `reqwest` | `0.13` (`rustls-no-provider`, `socks`, `stream`, `json`) | HTTP File Upload/Download, webhooks |
| **XML** | `quick-xml` | `0.42` | Streaming XML parser & writer for XMPP stanzas |
| **Markdown** | `pulldown-cmark` | `0.13` | CommonMark + GFM tables, task lists, strikethrough |
| **Database** | `rusqlite` | `0.43` (`bundled`, `modern_sqlite`) | Bundled SQLite 3 + FTS5 (zero system `sqlite3` dep) |
| **Crypto** | `aes-gcm`, `aes`, `cbc`, `x25519-dalek`, `ed25519-dalek`, `curve25519-dalek`, `ml-kem`, `hkdf`, `hmac`, `sha2`, `sha1`, `zeroize` | Aligned with `ward_pq` | PQXDH/SPQR, OMEMO 2, Legacy OMEMO 0.3, XEdDSA, AES-GCM file encryption, SCRAM |
| **WebRTC** | `str0m` | `0.26.0` (`rust-crypto`) | Pure-Rust Sans-IO WebRTC (ICE, DTLS-SRTP, RTP, SDP) |
| **Matrix E2EE / RTC** | `vodozemac`, `pbkdf2`, `bs58`, `tokio-tungstenite`, `prost` | `0.12` / `0.13` / `0.5` / `0.30` / `0.14` | Olm/Megolm E2EE, SSSS Recovery Keys, LiveKit SFU WebSocket & Protobuf |
| **Android JNI** | `jni` | `0.21` | JNI bindings in `crates/ward-matrix-jni` for Ward Android |
| **Desktop** | `oo7`, `zbus` | `0.7.3` / `6.6` (`tokio`) | Secret Service keyring, D-Bus Notifications, StatusNotifierItem tray, Portals |
| **Media / QR** | `image`, `qrcode` | `0.25` / `0.15` | Image thumbnails/EXIF-free re-encode, QR code generation |
| **CLI / Logging** | `clap`, `tracing`, `tracing-subscriber` | `4.6` / `0.1` / `0.3` | CLI parsing and structured logging |
| **Serialization** | `serde`, `serde_json`, `toml` | `1.0` / `1.0` / `0.9` | JSON settings/RPC/MCP, TOML bridge config |

### 4.2 Components Written From Scratch in Pure Rust
1. **`ward-omemo`**:
   - XEdDSA (sign/verify Curve25519 Montgomery keys using Ed25519 arithmetic via `curve25519-dalek`).
   - X3DH key agreement (both OMEMO 2 HKDF-SHA-256 and Legacy OMEMO 0.3 / Signal v3).
   - Double Ratchet with skipped-message key cache and out-of-order decryption.
   - OMEMO 2 (`urn:xmpp:omemo:2`) AES-256-CBC + HMAC-SHA-256 message framing & XEP-0420 SCE envelope.
   - Legacy OMEMO (`eu.siacs.conversations.axolotl`) AES-128-GCM framing & Signal Protobuf wire codec.
   - BTBV trust model & PEP XML bundle/devicelist serialization.
2. **`ward-xmpp`**:
   - Async RFC 6120 XML stream framing over TCP / SOCKS5 / HTTP CONNECT with Direct TLS & STARTTLS upgrade.
   - SASL state machine (`SCRAM-SHA-256-PLUS`, `SCRAM-SHA-256`, `SCRAM-SHA-1`, `PLAIN`, `EXTERNAL`).
   - XEP-0198 Stream Management (`<enable/>`, `<resume/>`, `<r/>`, `<a/>` queue & replay).
   - Full raw-XML stanza parser & builder (`stanzas.rs`) covering all 25+ XEPs.
   - XEP-0004 Data Forms, XEP-0030/0115 Disco/Caps, XEP-0045 MUC, XEP-0060/0163 PEP, XEP-0280 Carbons, XEP-0313 MAM, XEP-0363 HTTP Upload, XEP-0077 Registration, XEP-0191 Blocking, XEP-0402 Bookmarks 2.
3. **`ward-markup`**:
   - Custom XEP-0393 Message Styling parser.
   - Extended Markdown AST (`pulldown-cmark` + `$...$` / `$$...$$` math, `||spoiler||`, `@mentions`, `/directives`, autolinks).
   - Native LaTeX math parser & Unicode/SVG layout engine (matching `ward/core/markup/latex.py`).
   - Emoji shortcode database & jumbo-emoji detector.
4. **`ward-calls`**:
   - RFC 5389/8489 STUN codec + XEP-0215 External Service Discovery.
   - Jingle (XEP-0166/0167/0176/0320/0353) XML ↔ SDP translation.
   - Async UDP/ICE transport loop driving `str0m::Rtc`.
5. **`ward-matrix`** & **`ward-matrix-jni`**:
   - Pure-Rust Matrix Client-Server API (`discovery`, `auth` with Password + OIDC/MAS SSO, `sync`, `rooms`, `messaging`, `media` with Authenticated Media, `admin` for Synapse Admin API & Conduwuit/Tuwunel `#admins:` rooms, `html` Matrix↔Markdown formatter).
   - Full Matrix E2EE (`crypto/`): `olm`, `megolm`, `cross_signing`, `ssss` (Recovery Key), `backup` (encrypted Key Backup), `verification` (SAS emoji & QR), `canonical_json`, and `store` backed by `vodozemac`.
   - Matrix Calls (`calls/`): `voip_v1` (1:1 calls) and `matrix_rtc` + `livekit_sfu` (MSC3401 MatrixRTC / LiveKit SFU over `tokio-tungstenite` + `prost`).
   - `crates/ward-matrix-jni`: standalone JNI crate (`lib.rs`, `client.rs`, `sqlite_store.rs`) sharing `ward-matrix` with Ward Android.
6. **`ward-core`**, **`ward-bridge`**, and **`ward-gtk`**:
   - Complete dual-protocol (XMPP + Matrix) application core, E2E policy engine, OpenPGP CLI wrapper, PQ session manager, JSON-RPC/MCP/AI bridge, and GTK4/Adwaita desktop UI.

---

## 5. Crate-by-Crate Public API Contracts

Phase 1 workers (`ward-storage`, `ward-markup`, `ward-xmpp`, `ward-omemo`, `ward-calls`) and Phase 2 workers (`ward-core`, `ward-bridge`, `ward-gtk`) build against these frozen contracts:

### 5.1 `ward_pq` (Already Complete & Tested)
- Modules: `keys`, `pqxdh`, `ratchet`, `types`, `error`.
- Keep `[package] name = "ward_pq"` so `cargo test -p ward_pq` and existing imports work without modification.

### 5.2 `ward-storage`
- `MIGRATIONS: &[(u32, &str)]` — embedded SQL migrations 1–4.
- `WardPaths::resolve(profile: Option<&str>) -> WardPaths` (`db_path()`, `settings_path()`, `cache_dir`, `data_dir`, `config_dir`).
- `Database::open(path: &Path) -> Result<Database>`, `Database::open_in_memory() -> Result<Database>`.
- Row types: `AccountRow`, `ContactRow`, `ChatRow`, `MessageRow`, `AttachmentRow`, `ReactionRow`, `ReceiptRow`, `MamStateRow`, `PendingOpRow`, `OmemoDeviceRow`, `PqDeviceRow`, `PgpKeyRow`, `OccupantRow`, `CapsRow`.
- Typed repository methods on `Database` (or `DbHandle` wrapping `Arc<Mutex<Database>>` / dedicated writer thread) for CRUD, paginated message loading, FTS5 search, and KV/OMEMO/PQ stores.
- `Settings` + `Schema` for preferences & per-account options.

### 5.3 `ward-markup`
- AST: `Document { blocks: Vec<Block>, markdown: bool }`, `Block`, `ListItem`, `Align`, `Run`, `Style`.
- `pub fn parse(text: &str, markdown: bool) -> Document`
- `pub fn to_plain(doc: &Document) -> String`
- `pub fn to_html(doc: &Document) -> String`
- `pub fn render_latex_unicode(expr: &str) -> String` and `pub fn render_latex_svg(expr: &str) -> String`
- `pub fn is_jumbo_emoji(text: &str) -> bool` and `pub fn replace_shortcodes(text: &str) -> String`

### 5.4 `ward-xmpp`
- `Jid::parse(&str) -> Result<Jid>` (`bare()`, `full()`, `local`, `domain`, `resource`).
- `Element` + `Node` XML DOM (`new`, `attr`, `set_attr`, `text`, `child`, `children`, `to_xml`, `from_xml`).
- `ConnectConfig` + `StreamEvent` (`Connecting`, `Connected`, `Message`, `Presence`, `Iq`, `CertificateProblem`, `Disconnected`).
- `XmppClient::connect(config: ConnectConfig) -> Result<(XmppClient, mpsc::Receiver<StreamEvent>)>`:
  - `send_stanza(&self, elem: Element) -> Result<()>`
  - `send_iq(&self, iq: Element, timeout: Duration) -> Result<Element>`
  - `disconnect(&self) -> Result<()>`
- `stanzas::parse_message(&Element) -> ParsedMessage` and `stanzas::build_message(...) -> Element`.

### 5.5 `ward-omemo`
- `OmemoVersion` (`Omemo2`, `Legacy`), `TrustLevel` (`Verified`, `Trusted`, `Blind`, `Undecided`, `Distrusted`).
- `OmemoStore` trait (`get`, `set`, `delete`).
- `OmemoManager<S: OmemoStore>`:
  - `init(&self, own_jid: &str) -> Result<PreKeyBundle>`
  - `encrypt(&self, recipients: &[(&str, u32)], version: OmemoVersion, plaintext: &[u8]) -> Result<EncryptedEnvelope>`
  - `decrypt(&self, sender_jid: &str, env: &EncryptedEnvelope) -> Result<DecryptedMessage>`
  - `process_bundle(&self, jid: &str, bundle: PreKeyBundle) -> Result<()>`
  - `set_trust(&self, jid: &str, device_id: u32, trust: TrustLevel) -> Result<()>`
  - `list_devices(&self, jid: &str) -> Result<Vec<DeviceInfo>>`
- `sce::wrap_envelope(...)` and `sce::unwrap_envelope(...)` (XEP-0420).

### 5.6 `ward-calls`
- `CallState`, `CallEndReason`, `IceServer`, `CallInfo`.
- `stun::discover_reflexive(server: &IceServer) -> Result<SocketAddr>`.
- `jingle::jingle_to_sdp(&Element) -> Result<String>` and `jingle::sdp_to_jingle(&str, ...) -> Result<Element>`.
- `MediaSession` wrapping `str0m::Rtc` with async UDP I/O, local/remote candidate trickle, mute/camera toggles, and decoded frame channel.

### 5.7 `ward-core`
- `Core::new(paths: WardPaths) -> Result<Arc<Core>>`, `Core::start(&self) -> Result<()>`, `Core::shutdown(&self) -> Result<()>`.
- `Core::subscribe(&self) -> broadcast::Receiver<CoreEvent>`.
- Sub-services exposed on `Core`: `accounts`, `roster`, `chats`, `messaging`, `muc`, `history`, `search`, `files`, `e2e`, `pq`, `omemo`, `pgp`, `calls`, `disco`, `pep`, `requests`, `admin`, `notifier`, `settings`.

### 5.8 `ward-bridge`
- `ApiServer::serve(socket_path, core, bridge)` + `ApiClient::call(socket_path, method, params)`.
- `mcp::run_stdio(socket_path)` (MCP `2024-11-05`).
- `BridgeRunner::start(core, config)` for AI harness integration.
- `headless::run_headless(...)`, `headless::run_setup_agent(...)`, `headless::install_systemd_service(...)`.

### 5.9 `ward-gtk`
- Binary `ward` with full `clap` CLI parity (`--background`, `--quit`, `--check`, `--memory-report`, `--profile`, `--headless`, `--bridge`, `--systemd`, `--mcp`, `--api`, `--setup-agent`, `--debug`, `xmpp:` URIs).
- GTK 4 + Libadwaita UI subscribing to `Core::subscribe()` on a background `tokio` runtime and dispatching UI mutations onto `glib::MainContext::default()`.

### 5.10 `ward-matrix` & `ward-matrix-jni`
- `crates/ward-matrix`: `MatrixClient` (`discovery`, `auth`, `sync`, `rooms`, `messaging`, `media`, `admin`, `html`), `crypto` (`olm`, `megolm`, `cross_signing`, `ssss`, `backup`, `verification`, `store`), and `calls` (`voip_v1`, `matrix_rtc`, `livekit_sfu`).
- `crates/ward-matrix-jni`: `cdylib`/`rlib` JNI wrapper (`lib.rs`, `client.rs`, `sqlite_store.rs`) exposing `ward-matrix` and SQLite E2EE persistence to Ward Android.

---

## 6. Feature Parity Checklist

- [ ] **XMPP Core & Transport**: DNS SRV, Direct TLS & STARTTLS, cert verification + pinning dialog, SOCKS5/HTTP proxy, SASL (SCRAM-SHA-256-PLUS/256/1, PLAIN, EXTERNAL), XEP-0198 Stream Management, XEP-0199 Ping, auto-reconnect, In-Band Registration (XEP-0077).
- [ ] **Messaging & XEPs**: 1:1 chats, MUC (XEP-0045), Bookmarks 2 (XEP-0402), Occupant IDs (XEP-0421), Carbons (XEP-0280), MAM (XEP-0313), Stanza IDs (XEP-0359), Delivery Receipts (XEP-0184), Chat Markers (XEP-0333), Chat States (XEP-0085), Corrections (XEP-0308), Retractions (XEP-0424), Moderation (XEP-0425), Reactions (XEP-0444), Replies (XEP-0461), Spoilers (XEP-0382), Hints (XEP-0334), Silent messages (`urn:ward:silent:0`), `/me` actions, Message Requests.
- [ ] **End-to-End Encryption**:
  - [ ] Ward Post-Quantum (`urn:ward:pq:0`, PQXDH + SPQR via native `ward_pq`, OPK/PQOPK replenishment, SPK rotation, BTBV trust).
  - [ ] OMEMO 2 (XEP-0384 + XEP-0420 SCE) & Legacy OMEMO 0.3 (`eu.siacs.conversations.axolotl`) in pure Rust (`ward-omemo`).
  - [ ] OpenPGP for XMPP (XEP-0373 / 0374) via `gpg` CLI subprocess.
  - [ ] Unified E2E policy (Always / When available / Off), pre-quantum warning banner, QR fingerprint verification, live encryption diagnostics report.
- [ ] **Files & Media**: XEP-0363 HTTP File Upload, XEP-0454 `aesgcm://` encrypted files, XEP-0447 SFS, image thumbnailing & EXIF stripping, drag-and-drop & clipboard paste, inline image lightbox & audio player.
- [ ] **Rich Markup**: GFM Markdown (headings, tables, task lists, code blocks, quotes, spoilers, links, mentions), XEP-0393 Message Styling, `:emoji:` shortcodes, jumbo emoji, native LaTeX math (`$...$`, `$$...$$`).
- [ ] **Audio/Video Calls**: Jingle Message Initiation (XEP-0353), Jingle RTP/ICE-UDP/DTLS (XEP-0166/0167/0176/0320), STUN/TURN (XEP-0215), pure-Rust `str0m` WebRTC media session, call UI & call history entries.
- [ ] **Storage & Search**: SQLite WAL with exact migrations 1–4, FTS5 full-text search with filters, message retention, profile isolation (`--profile` / `WARD_HOME`).
- [ ] **Desktop Integration**: GTK 4 + Libadwaita responsive UI, custom `style.css` + 27 symbolic SVG icons, `oo7` Secret Service keyring, D-Bus notifications + sound cues, StatusNotifierItem tray icon, XDG autostart portal, `xmpp:` URI handler.
- [ ] **Headless, API, MCP & AI Bridge**: `--headless`, Unix-socket JSON-RPC 2.0 (`--api`), stdio MCP server (`--mcp`), AI harness bridge (`--bridge` for `opencode`, `agy`, `claude`, `codex`, `openclaw`, `hermes`, `command`, `webhook`), `--setup-agent`, `--systemd`.
