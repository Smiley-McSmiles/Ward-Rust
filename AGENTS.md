# Ward-Rust Engineering Guardrails

## Repository Scope
- **Ward Python GTK (`/home/woosah/Projects/ward`) is archived.** All new features and bug fixes target **Ward-Rust** (`/home/woosah/Projects/Ward-Rust`) and **Ward-Android** (`/home/woosah/Projects/ward-android`) only unless the user explicitly asks to touch the archived Python repo.
- **Lean Matrix Engine**: Matrix support uses the pure-Rust `crates/ward-matrix` crate (`vodozemac` kept private/wrapped inside `ward-matrix`) rather than `matrix-sdk`.

## Dual-Protocol (XMPP + Matrix) Invariants
- **Never assume XMPP-only sessions**: Route account actions through `core.backends` (`AccountBackend::Xmpp | AccountBackend::Matrix`), never `core.sessions` or `accounts[0]` directly.
- **Matrix IDs**: `domain_part` / `localpart` split on `:` for `@user:server`, `#alias:server`, `!room:server`; strip leading `@`/`#`/`!` for avatar initials.
- **Fail-Closed Encryption**: Never silently downgrade encrypted chats (XMPP PQ/OMEMO or Matrix `m.room.encryption`) to plaintext—including on message edits. Unencrypted public Matrix rooms must report `"plain"`, never `"blocked"`.
- **Account Option Registration**: Every key saved via `core.accounts.set_option(...)` must be registered in `crates/ward-storage/src/schema.rs` `ACCOUNT_SPECS` (with `.protocol("xmpp")` or `.protocol("matrix")`) so validation does not reject it.
- **Strict UI Separation**: Matrix account settings, devices dialogs, QR codes (`https://matrix.to/#/...` or `m.qr_code.*`), and Server Administration must never display XMPP-only controls (`Allow PLAIN`, `Host`/`Port`/`TLS`, `Ward PQ`, `OMEMO`, `OpenPGP`, `xmpp:` links).
- **Real Core Wiring**: Never leave synthetic/no-op stubs in `MatrixSession`; always emit `CoreEvent` updates after state or recovery changes so open banners and headers refresh immediately.

## GTK 4 / Libadwaita UI Guardrails
- **Escape `&` in Pango markup**: Every `.title(...)` / `.subtitle(...)` on Libadwaita rows/groups (`ActionRow`, `PreferencesGroup`, `ExpanderRow`, `SwitchRow`, `ComboRow`, `ButtonRow`) parses Pango markup—always write `&amp;` or use `widgets::escape(...)` so titles never render blank.
- **Subpage Header Bars**: Wrap every `adw::NavigationPage` subpage inside `adw::ToolbarView` + `adw::HeaderBar` so Back and Close buttons appear.
- **Explicit Dialog Heights**: Do not pass `-1` height to `BaseDialog::new` for dialogs containing entries or lists; use explicit comfortable heights (`480–580`).
- **Spaces UX**: Keep a single `Groups & Spaces` filter pill (no duplicate `Spaces` pill) with Matrix Space sub-chips shown when active.
