# Changelog

All notable changes to **Ward-Rust** (`https://github.com/smiley-mcsmiles/Ward-Rust`) are documented in this file.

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
