# Third-Party Notices

**Ward-Rust** itself is licensed under the **MIT License** (see [LICENSE](LICENSE)).

Unlike the original Python build, Ward-Rust implements **Ward PQ**, **OMEMO 2**, and **Legacy OMEMO 0.3** natively in Rust with permissively licensed crates and does not bundle any AGPL Python libraries.

## Rust Crates

All direct and transitive Rust dependencies are pinned in [Cargo.lock](Cargo.lock) and are distributed under permissive open-source licenses (primarily MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, and Unicode-3.0). Key direct dependencies include:

| Crate | Purpose | License |
| --- | --- | --- |
| `gtk4`, `libadwaita` (`gtk-rs`) | GTK 4 & Libadwaita Rust bindings | MIT |
| `tokio`, `tokio-rustls`, `rustls`, `webpki-roots` | Async runtime and TLS | MIT / Apache-2.0 / ISC |
| `hickory-resolver` | DNS & XMPP SRV resolution | MIT / Apache-2.0 |
| `reqwest` | HTTP file upload / download | MIT / Apache-2.0 |
| `quick-xml` | Streaming XMPP XML parser/writer | MIT |
| `pulldown-cmark` | CommonMark / GFM Markdown parser | MIT |
| `rusqlite` (bundled SQLite 3 + FTS5) | Local storage & full-text search | MIT (SQLite is Public Domain) |
| `aes`, `aes-gcm`, `cbc`, `curve25519-dalek`, `ed25519-dalek`, `x25519-dalek`, `hkdf`, `hmac`, `sha1`, `sha2`, `zeroize` | Cryptography (Ward PQ & OMEMO) | MIT / Apache-2.0 / BSD-3-Clause |
| `str0m` | Sans-IO WebRTC for audio/video calls | MIT / Apache-2.0 |
| `vodozemac` | Matrix Olm / Megolm E2EE & cross-signing cryptography | Apache-2.0 |
| `pbkdf2`, `bs58` | Matrix SSSS Recovery Key derivation & Base58 encoding | MIT / Apache-2.0 |
| `tokio-tungstenite` | Async WebSocket transport (MatrixRTC / LiveKit SFU signaling) | MIT / Apache-2.0 |
| `prost` | Protobuf codec (LiveKit SFU signaling & Signal wire messages) | Apache-2.0 |
| `jni` | Java Native Interface bindings (`ward-matrix-jni` for Ward Android) | MIT / Apache-2.0 |
| `oo7`, `zbus` | Secret Service keyring & D-Bus | MIT |
| `image`, `qrcode` | Image processing & QR codes | MIT / Apache-2.0 |
| `clap`, `serde`, `serde_json`, `toml`, `tracing`, `chrono`, `uuid`, `url`, `regex` | CLI, serialization, logging, utilities | MIT / Apache-2.0 |

## Notification & Call Sounds

The `.oga` audio files in `data/sounds/` (`message-new-instant.oga`, `phone-incoming-call.oga`, `phone-outgoing-calling.oga`) are from **sound-theme-freedesktop** and retain their original licenses and attributions. See [LICENSES/sound-theme-freedesktop-CREDITS.txt](LICENSES/sound-theme-freedesktop-CREDITS.txt) and the full license texts in [LICENSES/](LICENSES/).
