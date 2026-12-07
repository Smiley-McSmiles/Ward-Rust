# Changelog

All notable changes to **Ward-Rust** (`https://github.com/smiley-mcsmiles/Ward-Rust`) are documented in this file.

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
