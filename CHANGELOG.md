# Changelog

All notable changes to **Ward-Rust** (`https://github.com/smiley-mcsmiles/Ward-Rust`) are documented in this file.

## v1.2.0 (2026-12-20)

- **Full Matrix Protocol Support & Dual-Protocol Architecture (`ward-matrix` + `ward-matrix-jni`)**:
  - Built a lean, custom pure-Rust `ward-matrix` crate implementing Matrix Client-Server API (v1.1–v1.16), Sliding Sync (MSC4186) with automatic Sync v3 fallback, `.well-known` discovery, Password / SSO / OIDC-MAS (MSC3861) authentication with rotating refresh tokens, and unified `AccountBackend` routing so XMPP and Matrix accounts run side-by-side.
  - Added `ward-matrix-jni` so Ward-Android shares the exact same Rust `ward-matrix` + `vodozemac` E2EE engine over JNI.
- **Matrix End-to-End Encryption (`vodozemac`)**:
  - Implemented Olm & Megolm E2EE with SQLite persistence, permanent fail-closed encryption for encrypted rooms (including encrypted edits and outer `m.relates_to` per Matrix CS §13.2.1), Cross-Signing (MSK/SSK/USK), SSSS Recovery Key generation/unlock & encrypted room-key Backup/Restore, interactive SAS Emoji & QR device verification, and unverified login alerts.
- **Element Feature Parity & Unified UI**:
  - **Groups & Spaces**: Dual-purpose Groups & Spaces sidebar navigation, Space hierarchy, room directory search, join/knock/leave, room upgrades/tombstones, and alias/visibility management.
  - **Rich Messaging & Views**: Matrix Threads (`m.thread`), Polls (`m.poll.*` / MSC3381), Pinned Messages (`m.room.pinned_events`), Spoilers, Stickers, Locations, Link Previews (`preview_url`), Custom Emotes, Authenticated Media, Room Tags (`m.favourite`, `m.lowpriority`), Marked Unread (`m.marked_unread`), Per-Room Push Rules & Keyword rules, and a populated Room Members panel with right-click context actions (PM, mention, invite, moderate).
  - **Moderation, DevTools & Account Customization**: Interactive Power Levels & Server ACLs, Room Inspector, Matrix DevTools (raw event JSON inspection & state/timeline event sending), custom Matrix Account Settings (hiding XMPP-only options), and per-account color pickers (blue for encrypted Matrix / Ward PQ, green for OMEMO, red for unencrypted).
- **Matrix VoIP v1 & MatrixRTC / LiveKit SFU**:
  - Added 1:1 Matrix VoIP (`m.call.*`) and group MatrixRTC / LiveKit SFU calls using Ward's pure-Rust `str0m` WebRTC stack.
- **Matrix Server Administration & Dual-Protocol AI Bridge / MCP**:
  - Added Matrix Server Administration for Synapse Admin API and Conduwuit/Tuwunel `#admins:` rooms.
  - Extended `--setup-agent`, `--headless`, `--api`, `--mcp`, and `--bridge` to support Matrix accounts (`--protocol matrix`, `--homeserver`), `thread_root_id`, and dual-protocol `resync_history`.
- **Reliability, Sync & Audit Fixes**:
  - Fixed OIDC/MAS token refresh & rotation, Sliding Sync `M_UNKNOWN_POS` recovery, reaction redaction tracking, HTTP PUT 2xx validation (preventing nginx HTTP 413 fake uploads), XMPP RFC 6120 chunked XML framing, fail-closed `sendEdit()`, and completed a full codebase & protocol audit eliminating duplicate crypto/UI logic.

## v1.1.6 (2026-12-10)

- **Automatic Attachment Downloads**:
  - Added **Auto-download attachments** under **Preferences → Chats → Media** (`chats.auto_download_mb`, defaulting to **5 MB** with choices from **Never** up to **100 MB**), enforcing byte limits even when incoming stanzas omit `<size>`, respecting stranger media privacy, and refreshing open chats live once downloaded.
- **Notifications & Preferences Improvements**:
  - Added **Minimum time between sounds** (`notify.sound_cooldown`, default **2 s**, configurable `0–60 s`) to prevent overlapping sounds when multiple messages arrive in a burst.
  - Replaced plain text entries for **Quiet hours** and **Highlight words** with interactive controls (enable switch + 24-hour From/Until pickers; add/remove word list).
  - Consolidated **Storage** into **General** (reducing tabs from 9 to 8 and enlarging the dialog to `760×660` so tabs never truncate), fixed recursive cache clearing, masked TURN passwords/secrets with `PasswordEntryRow`, coupled master-toggle sensitivity dimming, populated live PipeWire/PulseAudio audio devices with live call gain updates, reorganized Encryption diagnostics & Account subpages, split Devices management into **Backup & Restore** vs destructive **Reset keys**, formatted device protocol labels cleanly, moved **Re-sync history** into the chat menu, and hid developer tools from the main menu when `advanced.devtools` is off.
- **Composer Crash Fix**:
  - Fixed a `RefCell already mutably borrowed` panic when editing a message and pressing Send.

## v1.1.5 (2026-12-08)

- **Voice & Video Calls (Jingle / WebRTC / TURN / Linux Audio)**:
  - Fixed calls hanging in `Connecting` until timeout by wiring `MediaSession` event pumping in `ward-core` so ICE+DTLS completion transitions calls to `Active`, trickles `transport-info` ICE candidates, and reports errors cleanly.
  - Fixed TURN relay packet transmission when `calls.relay_only` is disabled (`MediaDriver` now routes relay-sourced traffic through `TurnRelayClient`), plus proactive TURN permission & allocation refresh and 438 stale-nonce retries.
  - Added live Linux audio capture, Opus encoding/decoding, and playback via runtime-loaded `libopus.so.0` + `libpulse-simple.so.0` (with PipeWire/PulseAudio CLI fallback and graceful headless degradation), honoring mute and mic/speaker gains.
  - Advertised all Jingle/JMI capabilities (`urn:xmpp:jingle:1`, `urn:xmpp:jingle-message:0`, ICE-UDP, DTLS, RTP audio/video) in XEP-0030 `disco#info` and XEP-0115 caps.
  - Fixed Carbon/MAM-wrapped JMI routing, callee `LocalCandidate` mid preservation, `local_ice` population for trickled candidates, non-blocking Jingle IQ dispatch, and tolerance for remote `srflx`/`relay` candidates missing `raddr`/`rport`.
- **Ward PQ & Conversation UI**:
  - Fetch Ward PQ bundles before BTBV checks so fresh installs do not stall with false "decide about the new Ward PQ devices first" or "invalid identity key" errors.
  - Fixed "jump to original message" highlight on reply links so jumped-to messages un-highlight cleanly after 2.5 seconds.

## v1.1.4 (2026-12-07)

- **Complete native Rust + GTK 4 / Libadwaita port** (`ward-pq`, `ward-omemo`, `ward-xmpp`, `ward-storage`, `ward-markup`, `ward-calls`, `ward-core`, `ward-bridge`, `ward-gtk`) with zero Python runtime dependencies and full profile compatibility with Python Ward (`~/.config/ward` and `~/.local/share/ward`).
- **Encryption & OMEMO / Ward PQ interoperability**:
  - Built-in Ward PQ (`urn:ward:pq:0` PQXDH + SPQR), pure-Rust OMEMO 2 (XEP-0384), Legacy OMEMO 0.3, and OpenPGP (XEP-0373/0374).
  - Fixed XEdDSA Montgomery signature verification for Legacy OMEMO 0.3 bundles with the Edwards sign bit set in `sig[63]`.
  - Fixed OMEMO 2 associated data (`IK_initiator || IK_responder`) to match XEP-0384 / `python-twomemo` in both directions.
  - Added canonical Curve25519 fingerprint comparison and Python `omemo_store` schema compatibility (`{namespace: bool}` `/active`, `/label`, URL-safe base64 `/identity_key`) so dual-stack devices and migrated profiles don't spuriously reset sessions.
  - Skipped stale/unreachable recipient device bundles instead of aborting encrypted sends, and respected per-chat encryption protocol overrides (Ward PQ / OMEMO 2 / Legacy OMEMO / OpenPGP / Off).
- **Startup & Sync**:
  - Handled servers that omit `<count>` in MAM `<fin>` responses so catch-up pagination and history resync complete cleanly.
  - Preserved `urn:xmpp:features:rosterver` across disco merges so roster versioning works, and avoided redundant startup PEP bundle/device-list republishing.
- **UI & Messaging**:
  - Fixed active-chat unread badges when the conversation is focused and at the bottom.
  - Fixed duplicate "Message details" dialogs and GTK focus-unparent critical warnings when toggling Markdown task list checkboxes.
- **Installer & Distribution Packaging**:
  - Added POSIX `install.sh` (with `--check`, `--install-deps`, `--rebuild`, `--uninstall`, `DESTDIR`, and automatic cleanup of legacy Python Ward `/lib/ward`) and `package.sh` (tarball, `.deb`, `.rpm`, Arch `.pkg.tar.xz`, Flatpak, Void/Alpine/Gentoo/BSD recipes, and `SHA256SUMS`).
