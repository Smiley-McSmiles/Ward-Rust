//! Settings & per-account option schemas, defaults, and validation (mirrors `ward/schema.py`).

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Result, StorageError};

pub const MB: i64 = 1_000 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpecType {
    Bool,
    Choice,
    Int,
    Str,
    Password,
    List,
    Font,
    TimeRange,
    Color,
    Sound,
    Device,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub value: ChoiceValue,
    pub label: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChoiceValue {
    Str(&'static str),
    Int(i64),
}

impl ChoiceValue {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Str(s) => Value::String((*s).to_string()),
            Self::Int(i) => json!(*i),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Spec {
    pub key: &'static str,
    pub ty: SpecType,
    pub default: Value,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub page: Option<&'static str>,
    pub group: &'static str,
    pub choices: Vec<Choice>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub step: i64,
    pub unit: &'static str,
    pub advanced: bool,
    pub device: &'static str,
    /// Protocol scope: `""` for all protocols, `"xmpp"` for XMPP-only, `"matrix"` for Matrix-only.
    pub protocol: &'static str,
}

impl Spec {
    fn new(key: &'static str, ty: SpecType, default: Value) -> Self {
        Self {
            key,
            ty,
            default,
            title: "",
            subtitle: "",
            page: None,
            group: "",
            choices: Vec::new(),
            min: None,
            max: None,
            step: 1,
            unit: "",
            advanced: false,
            device: "",
            protocol: "",
        }
    }

    fn title(mut self, t: &'static str) -> Self {
        self.title = t;
        self
    }

    fn subtitle(mut self, s: &'static str) -> Self {
        self.subtitle = s;
        self
    }

    fn page(mut self, p: &'static str) -> Self {
        self.page = Some(p);
        self
    }

    fn group(mut self, g: &'static str) -> Self {
        self.group = g;
        self
    }

    fn str_choices(mut self, c: &[(&'static str, &'static str)]) -> Self {
        self.choices = c
            .iter()
            .map(|&(v, l)| Choice {
                value: ChoiceValue::Str(v),
                label: l,
            })
            .collect();
        self
    }

    fn int_choices(mut self, c: &[(i64, &'static str)]) -> Self {
        self.choices = c
            .iter()
            .map(|&(v, l)| Choice {
                value: ChoiceValue::Int(v),
                label: l,
            })
            .collect();
        self
    }

    fn range(mut self, min: i64, max: i64) -> Self {
        self.min = Some(min);
        self.max = Some(max);
        self
    }

    fn step(mut self, step: i64) -> Self {
        self.step = step;
        self
    }

    fn unit(mut self, unit: &'static str) -> Self {
        self.unit = unit;
        self
    }

    fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }

    fn device(mut self, dev: &'static str) -> Self {
        self.device = dev;
        self
    }

    fn protocol(mut self, proto: &'static str) -> Self {
        self.protocol = proto;
        self
    }
}

pub struct PageMeta {
    pub id: &'static str,
    pub title: &'static str,
    pub icon: &'static str,
}

pub const PAGES: &[PageMeta] = &[
    PageMeta { id: "general", title: "General", icon: "preferences-system-symbolic" },
    PageMeta { id: "appearance", title: "Appearance", icon: "applications-graphics-symbolic" },
    PageMeta { id: "chats", title: "Chats", icon: "ward-chat-symbolic" },
    PageMeta { id: "calls", title: "Calls", icon: "call-start-symbolic" },
    PageMeta { id: "notifications", title: "Notifications", icon: "preferences-system-notifications-symbolic" },
    PageMeta { id: "accounts", title: "Accounts", icon: "system-users-symbolic" },
    PageMeta { id: "encryption", title: "Encryption", icon: "channel-secure-symbolic" },
    PageMeta { id: "advanced", title: "Advanced", icon: "applications-engineering-symbolic" },
];

pub const ACCENTS: &[(&str, &str)] = &[
    ("system", "Follow system"),
    ("blue", "Blue"),
    ("teal", "Teal"),
    ("green", "Green"),
    ("yellow", "Yellow"),
    ("orange", "Orange"),
    ("red", "Red"),
    ("pink", "Pink"),
    ("purple", "Purple"),
    ("slate", "Slate"),
];

pub const ACCENT_COLORS: &[(&str, &str)] = &[
    ("blue", "#3584e4"),
    ("teal", "#2190a4"),
    ("green", "#3a944a"),
    ("yellow", "#c88800"),
    ("orange", "#ed5b00"),
    ("red", "#e62d42"),
    ("pink", "#d56199"),
    ("purple", "#9141ac"),
    ("slate", "#6f8396"),
];

pub const DEFAULT_REACTIONS: &[&str] = &["👍", "❤️", "😂", "😮", "😢", "🎉"];

pub const PROXY_CHOICES: &[(&str, &str)] = &[
    ("system", "System settings"),
    ("none", "None"),
    ("socks5", "SOCKS5"),
    ("http", "HTTP CONNECT"),
    ("tor", "Tor (127.0.0.1:9050)"),
];

pub static SPECS: LazyLock<Vec<Spec>> = LazyLock::new(|| {
    vec![
        // -------------------------------------------------------------- General
        Spec::new("general.background", SpecType::Bool, json!(true))
            .title("Run in the background")
            .subtitle("Stay connected when the window is closed, so messages and notifications still arrive")
            .page("general")
            .group("Running"),
        Spec::new("general.autostart", SpecType::Bool, json!(false))
            .title("Start at login")
            .subtitle("Start hidden, in the background")
            .page("general")
            .group("Running"),
        Spec::new("general.tray", SpecType::Choice, json!("auto"))
            .title("Tray icon")
            .subtitle("Automatic shows it when the desktop has a tray: KDE, Cinnamon, XFCE, or GNOME with the AppIndicator extension")
            .page("general")
            .group("Running")
            .str_choices(&[("auto", "Automatic"), ("always", "Always"), ("never", "Never")]),
        Spec::new("general.confirm_quit", SpecType::Bool, json!(false))
            .title("Confirm before quitting")
            .page("general")
            .group("Running"),
        Spec::new("general.uri_handler", SpecType::Bool, json!(true))
            .title("Open xmpp: links with Ward")
            .subtitle("Links to contacts and groups in your browser open the right chat")
            .page("general")
            .group("Links"),
        Spec::new("general.search_provider", SpecType::Bool, json!(false))
            .title("Show contacts in desktop search")
            .subtitle("Lets GNOME Shell search find your contacts and chats by name")
            .page("general")
            .group("Links"),

        // -------------------------------------------------------------- Appearance
        Spec::new("appearance.style", SpecType::Choice, json!("system"))
            .title("Style")
            .page("appearance")
            .group("Colours")
            .str_choices(&[("system", "Follow system"), ("light", "Light"), ("dark", "Dark")]),
        Spec::new("appearance.accent", SpecType::Choice, json!("system"))
            .title("Accent colour")
            .page("appearance")
            .group("Colours")
            .str_choices(ACCENTS),
        Spec::new("appearance.bubble_color_plain", SpecType::Color, json!("#e01b24"))
            .title("Unencrypted bubble colour")
            .subtitle("Background tint for unencrypted message bubbles")
            .page("appearance")
            .group("Colours"),
        Spec::new("appearance.bubble_color_omemo", SpecType::Color, json!("#3a944a"))
            .title("OMEMO bubble colour")
            .subtitle("Background tint for OMEMO-encrypted message bubbles")
            .page("appearance")
            .group("Colours"),
        Spec::new("appearance.bubble_color_pq", SpecType::Color, json!("#3584e4"))
            .title("PQ bubble colour")
            .subtitle("Background tint for PQ-encrypted message bubbles")
            .page("appearance")
            .group("Colours"),
        Spec::new("appearance.nick_colors", SpecType::Bool, json!(true))
            .title("Coloured nicknames")
            .subtitle("The same colour for a person as in Conversations and Dino")
            .page("appearance")
            .group("Colours"),
        Spec::new("appearance.code_scheme", SpecType::Str, json!("auto"))
            .title("Code block colour scheme (default: auto)")
            .subtitle("“auto” uses a matching light and dark pair")
            .page("appearance")
            .group("Colours")
            .advanced(),
        Spec::new("appearance.text_scale", SpecType::Int, json!(100))
            .title("Text size")
            .subtitle("Also Ctrl+Plus and Ctrl+Minus")
            .page("appearance")
            .group("Text")
            .range(80, 200)
            .step(10)
            .unit("%"),
        Spec::new("appearance.message_font", SpecType::Font, json!(""))
            .title("Message font")
            .page("appearance")
            .group("Text"),
        Spec::new("appearance.code_font", SpecType::Font, json!(""))
            .title("Code font")
            .page("appearance")
            .group("Text"),
        Spec::new("appearance.line_spacing", SpecType::Choice, json!("normal"))
            .title("Line spacing")
            .page("appearance")
            .group("Text")
            .str_choices(&[("compact", "Compact"), ("normal", "Normal"), ("relaxed", "Relaxed")]),
        Spec::new("appearance.large_emoji", SpecType::Bool, json!(true))
            .title("Large emoji in emoji-only messages")
            .page("appearance")
            .group("Text"),
        Spec::new("appearance.layout", SpecType::Choice, json!("bubbles"))
            .title("Message layout")
            .page("appearance")
            .group("Messages")
            .str_choices(&[
                ("bubbles", "Bubbles"),
                ("cozy", "Cozy: names and avatars"),
                ("compact", "Compact: like IRC"),
            ]),
        Spec::new("appearance.chat_animations", SpecType::Bool, json!(true))
            .title("Animate chats")
            .subtitle("Slide a chat up into the message area when you open it")
            .page("appearance")
            .group("Messages"),
        Spec::new("appearance.message_animations", SpecType::Bool, json!(true))
            .title("Animate messages")
            .subtitle("New messages slide up into the conversation")
            .page("appearance")
            .group("Messages"),
        Spec::new("appearance.avatars", SpecType::Choice, json!("always"))
            .title("Avatars in chats")
            .page("appearance")
            .group("Messages")
            .str_choices(&[("always", "Always"), ("groups", "Groups only"), ("never", "Never")]),
        Spec::new("appearance.avatar_shape", SpecType::Choice, json!("circle"))
            .title("Avatar shape")
            .page("appearance")
            .group("Messages")
            .str_choices(&[("circle", "Circle"), ("rounded", "Rounded square")]),
        Spec::new("appearance.timestamps", SpecType::Choice, json!("hover"))
            .title("Timestamps")
            .page("appearance")
            .group("Messages")
            .str_choices(&[("always", "Always"), ("hover", "On hover"), ("off", "Off")]),
        Spec::new("appearance.time_format", SpecType::Choice, json!("system"))
            .title("Time format")
            .page("appearance")
            .group("Messages")
            .str_choices(&[("system", "Follow system"), ("12", "12-hour"), ("24", "24-hour")]),
        Spec::new("appearance.time_seconds", SpecType::Bool, json!(false))
            .title("Show seconds")
            .page("appearance")
            .group("Messages")
            .advanced(),
        Spec::new("appearance.list_density", SpecType::Choice, json!("comfortable"))
            .title("Chat list density")
            .page("appearance")
            .group("Chat list")
            .str_choices(&[("comfortable", "Comfortable"), ("compact", "Compact")]),
        Spec::new("appearance.list_previews", SpecType::Bool, json!(true))
            .title("Message previews in the chat list")
            .page("appearance")
            .group("Chat list"),

        // -------------------------------------------------------------- Chats
        Spec::new("chats.send_with", SpecType::Choice, json!("enter"))
            .title("Send with")
            .subtitle("The other key combination adds a new line")
            .page("chats")
            .group("Writing")
            .str_choices(&[("enter", "Enter"), ("ctrl_enter", "Ctrl+Enter")]),
        Spec::new("chats.toolbar", SpecType::Bool, json!(false))
            .title("Formatting toolbar")
            .page("chats")
            .group("Writing"),
        Spec::new("chats.shortcodes", SpecType::Bool, json!(true))
            .title("Convert :shortcodes: to emoji")
            .page("chats")
            .group("Writing"),
        Spec::new("chats.ascii_smileys", SpecType::Bool, json!(false))
            .title("Convert smileys like :) to emoji")
            .page("chats")
            .group("Writing"),
        Spec::new("chats.spellcheck", SpecType::Bool, json!(true))
            .title("Spell check")
            .page("chats")
            .group("Writing"),
        Spec::new("chats.spell_languages", SpecType::List, json!([]))
            .title("Spell check languages (e.g. en_US, de_DE)")
            .subtitle("Empty means the system language")
            .page("chats")
            .group("Writing")
            .advanced(),
        Spec::new("chats.quick_reactions", SpecType::List, json!(DEFAULT_REACTIONS))
            .title("Quick reactions (space-separated emoji)")
            .subtitle("The six emoji in the reaction bar")
            .page("chats")
            .group("Messages"),
        Spec::new("chats.recent_emoji", SpecType::List, json!([])),
        Spec::new("chats.emoji_skin_tone", SpecType::Int, json!(0)).range(0, 5),
        Spec::new("chats.markdown_others", SpecType::Bool, json!(true))
            .title("Render Markdown from other apps")
            .subtitle("Other apps use simpler styling, where *text* is bold instead of italic")
            .page("chats")
            .group("Messages"),
        Spec::new("chats.collapse_after", SpecType::Int, json!(25))
            .title("Collapse long messages after")
            .subtitle("Lines; 0 never collapses")
            .page("chats")
            .group("Messages")
            .range(0, 100)
            .step(5)
            .unit("lines"),
        Spec::new("chats.animations", SpecType::Choice, json!("always"))
            .title("Play animated images")
            .page("chats")
            .group("Messages")
            .str_choices(&[("always", "Always"), ("hover", "On hover"), ("never", "Never")]),
        Spec::new("chats.link_previews", SpecType::Choice, json!("contacts"))
            .title("Link previews")
            .subtitle("Fetching a preview shows your IP address to the website")
            .page("chats")
            .group("Messages")
            .str_choices(&[("off", "Off"), ("contacts", "Only from contacts"), ("always", "Always")]),
        Spec::new("chats.confirm_delete", SpecType::Bool, json!(true))
            .title("Confirm “Delete for everyone”")
            .page("chats")
            .group("Messages"),
        Spec::new("chats.send_typing", SpecType::Bool, json!(true))
            .title("Send typing indicators")
            .page("chats")
            .group("Sharing"),
        Spec::new("chats.show_typing", SpecType::Bool, json!(true))
            .title("Show typing indicators")
            .page("chats")
            .group("Sharing"),
        Spec::new("chats.send_markers", SpecType::Bool, json!(true))
            .title("Send read markers")
            .page("chats")
            .group("Sharing"),
        Spec::new("chats.send_receipts", SpecType::Bool, json!(true))
            .title("Send delivery receipts")
            .page("chats")
            .group("Sharing"),
        Spec::new("chats.join_leave", SpecType::Choice, json!("summary"))
            .title("Join and leave lines in groups")
            .page("chats")
            .group("Groups")
            .str_choices(&[("summary", "Summary"), ("all", "Every line"), ("hidden", "Hidden")]),
        Spec::new("chats.show_matrix_state_events", SpecType::Bool, json!(true))
            .title("Show Matrix state events")
            .subtitle("Display room topic, power level, and membership change lines in Matrix timelines")
            .page("chats")
            .group("Groups"),
        Spec::new("chats.matrix_url_previews", SpecType::Bool, json!(false))
            .title("Matrix URL previews")
            .subtitle("Fetch server-side URL preview metadata via the Matrix homeserver")
            .page("chats")
            .group("Messages"),
        Spec::new("chats.auto_download_mb", SpecType::Choice, json!(5))
            .title("Auto-download attachments")
            .subtitle("Download images, voice messages, and files from contacts automatically up to this size")
            .page("chats")
            .group("Media")
            .int_choices(&[
                (0, "Never"),
                (1, "1 MB"),
                (2, "2 MB"),
                (5, "5 MB"),
                (10, "10 MB"),
                (25, "25 MB"),
                (50, "50 MB"),
                (100, "100 MB"),
            ]),
        Spec::new("chats.voice_quality", SpecType::Choice, json!("standard"))
            .title("Voice message quality")
            .page("chats")
            .group("Media")
            .str_choices(&[("standard", "Standard"), ("high", "High")]),

        // -------------------------------------------------------------- Calls
        Spec::new("calls.enabled", SpecType::Bool, json!(true))
            .title("Audio and video calls")
            .subtitle("Contacts can call you, and you them, on this device")
            .page("calls")
            .group("Calls"),
        Spec::new("calls.mic_device", SpecType::Device, json!(""))
            .title("Microphone")
            .subtitle("The input device used for calls")
            .page("calls")
            .group("Audio")
            .device("input"),
        Spec::new("calls.speaker_device", SpecType::Device, json!(""))
            .title("Speaker")
            .subtitle("The output device used for calls")
            .page("calls")
            .group("Audio")
            .device("output"),
        Spec::new("calls.mic_gain", SpecType::Int, json!(100))
            .title("Microphone volume")
            .subtitle("Applied to the microphone before encoding")
            .page("calls")
            .group("Audio")
            .range(0, 200)
            .step(5)
            .unit("%"),
        Spec::new("calls.speaker_gain", SpecType::Int, json!(100))
            .title("Speaker volume")
            .subtitle("Applied to the other side's audio")
            .page("calls")
            .group("Audio")
            .range(0, 200)
            .step(5)
            .unit("%"),
        Spec::new("calls.discover", SpecType::Bool, json!(true))
            .title("Discover STUN/TURN from the server")
            .subtitle("Use XEP-0215 external service discovery for call relay servers")
            .page("calls")
            .group("Network"),
        Spec::new("calls.stun", SpecType::Str, json!(""))
            .title("STUN servers (e.g. stun:stun.example.org:3478)")
            .subtitle("Space-separated stun:host:port addresses; the server can provide these too.")
            .page("calls")
            .group("Network")
            .advanced(),
        Spec::new("calls.turn", SpecType::Str, json!(""))
            .title("TURN servers (e.g. turn:turn.example.org:3478)")
            .subtitle("Space-separated turn:host:port addresses; add ?transport=tcp for TCP")
            .page("calls")
            .group("Network")
            .advanced(),
        Spec::new("calls.turn_user", SpecType::Str, json!(""))
            .title("TURN username")
            .page("calls")
            .group("Network")
            .advanced(),
        Spec::new("calls.turn_password", SpecType::Password, json!(""))
            .title("TURN password")
            .page("calls")
            .group("Network")
            .advanced(),
        Spec::new("calls.turn_secret", SpecType::Password, json!(""))
            .title("TURN shared secret")
            .subtitle("For time-limited credentials, as used by coturn and eturnal")
            .page("calls")
            .group("Network")
            .advanced(),
        Spec::new("calls.turn_ttl", SpecType::Int, json!(86400))
            .title("TURN credential lifetime")
            .subtitle("Seconds; used with the shared secret")
            .page("calls")
            .group("Network")
            .range(300, 604_800)
            .step(3600)
            .unit("seconds")
            .advanced(),
        Spec::new("calls.relay_only", SpecType::Bool, json!(false))
            .title("Always relay calls")
            .subtitle("Use TURN even when a direct connection is possible")
            .page("calls")
            .group("Network")
            .advanced(),
        Spec::new("calls.ringtone", SpecType::Sound, json!("phone-incoming-call"))
            .title("Ringtone")
            .subtitle("Played while an incoming call is ringing")
            .page("calls")
            .group("Sounds"),
        Spec::new("calls.ringback", SpecType::Sound, json!("phone-outgoing-calling"))
            .title("Calling tone")
            .subtitle("Played while an outgoing call is ringing")
            .page("calls")
            .group("Sounds"),

        // -------------------------------------------------------------- Notifications
        Spec::new("notify.enabled", SpecType::Bool, json!(true))
            .title("Notifications")
            .page("notifications")
            .group("Notifications"),
        Spec::new("notify.content", SpecType::Choice, json!("full"))
            .title("Show in notification")
            .page("notifications")
            .group("Notifications")
            .str_choices(&[("full", "Sender and text"), ("sender", "Sender only"), ("nothing", "Nothing")]),
        Spec::new("notify.hide_encrypted", SpecType::Bool, json!(true))
            .title("Hide text for encrypted chats")
            .page("notifications")
            .group("Notifications"),
        Spec::new("notify.groups", SpecType::Choice, json!("mentions"))
            .title("Group chats")
            .page("notifications")
            .group("Notifications")
            .str_choices(&[("all", "All messages"), ("mentions", "Mentions and replies"), ("none", "None")]),
        Spec::new("notify.highlight_words", SpecType::List, json!([]))
            .title("Highlight words")
            .subtitle("Notify in group chats when these words appear (your nickname always counts)")
            .page("notifications")
            .group("Notifications"),
        Spec::new("notify.quiet_hours", SpecType::TimeRange, json!(""))
            .title("Quiet hours")
            .subtitle("Silence sounds and pop-ups during a daily window (e.g. 22:00–07:00)")
            .page("notifications")
            .group("Notifications"),
        Spec::new("notify.badge", SpecType::Bool, json!(true))
            .title("Unread count on the dock icon")
            .page("notifications")
            .group("Notifications"),
        Spec::new("notify.sounds", SpecType::Bool, json!(true))
            .title("Sounds")
            .page("notifications")
            .group("Sounds"),
        Spec::new("notify.sound_cooldown", SpecType::Int, json!(2))
            .title("Minimum time between sounds")
            .subtitle("Wait before playing another message sound (0 for no limit)")
            .page("notifications")
            .group("Sounds")
            .range(0, 60)
            .step(1)
            .unit("seconds"),
        Spec::new("notify.sound_message", SpecType::Sound, json!("message-new-instant"))
            .title("New message")
            .page("notifications")
            .group("Sounds")
            .advanced(),
        Spec::new("notify.sound_mention", SpecType::Sound, json!("message-new-instant"))
            .title("Mention")
            .page("notifications")
            .group("Sounds")
            .advanced(),
        Spec::new("notify.sound_request", SpecType::Sound, json!("dialog-information"))
            .title("Contact request")
            .page("notifications")
            .group("Sounds")
            .advanced(),

        // -------------------------------------------------------------- Encryption & Privacy
        Spec::new("encryption.default", SpecType::Choice, json!("always"))
            .title("Default encryption")
            .subtitle("Each account and chat can override this")
            .page("encryption")
            .group("Encryption")
            .str_choices(&[
                ("always", "Always (recommended)"),
                ("available", "When available"),
                ("off", "Off"),
            ]),
        Spec::new("encryption.protocol", SpecType::Choice, json!("omemo-legacy"))
            .title("Preferred encryption protocol")
            .subtitle("Default protocol for new chats; selects the lowest compatible method by default, or pick Ward PQ manually per chat")
            .page("encryption")
            .group("Encryption")
            .str_choices(&[
                ("omemo-legacy", "OMEMO (legacy / 0.3)"),
                ("omemo2", "OMEMO 2"),
                ("pq", "Ward PQ (PQXDH + SPQR)"),
            ]),
        Spec::new("encryption.trust", SpecType::Choice, json!("btbv"))
            .title("Trust new devices")
            .page("encryption")
            .group("Encryption")
            .str_choices(&[("btbv", "Blind trust before verification"), ("manual", "Ask every time")]),
        Spec::new("encryption.new_device_notice", SpecType::Choice, json!("banner"))
            .title("Tell me about new devices")
            .page("encryption")
            .group("Encryption")
            .str_choices(&[("banner", "Chat banner"), ("notify", "Banner and notification")]),
        Spec::new("encryption.inactive_days", SpecType::Choice, json!(90))
            .title("Mark devices inactive after")
            .page("encryption")
            .group("Encryption")
            .int_choices(&[(30, "30 days"), (90, "90 days"), (180, "180 days"), (0, "Never")]),
        Spec::new("encryption.legacy_omemo", SpecType::Bool, json!(true))
            .title("Allow legacy OMEMO (0.3)")
            .subtitle("Most other apps still use it")
            .page("encryption")
            .group("Encryption"),
        Spec::new("encryption.limit_legacy_extras", SpecType::Bool, json!(false))
            .title("Limit unencrypted extras with legacy OMEMO")
            .subtitle("Legacy OMEMO only encrypts the text: don’t send reactions or typing")
            .page("encryption")
            .group("Encryption")
            .advanced(),
        Spec::new("pgp.enabled", SpecType::Bool, json!(false))
            .title("OpenPGP")
            .subtitle("Optional end-to-end encryption with your GnuPG keys (XEP-0373), for chats with Gajim OpenPGP users")
            .page("encryption")
            .group("OpenPGP"),
        Spec::new("pgp.use_gpgman", SpecType::Bool, json!(true))
            .title("Share GPGMan’s keyring")
            .subtitle("Use the gpg program and key folder chosen in GPGMan, so both apps see the same keys")
            .page("encryption")
            .group("OpenPGP"),
        Spec::new("pgp.gpg_binary", SpecType::Str, json!(""))
            .title("gpg program (empty = auto)")
            .subtitle("Empty finds gpg automatically")
            .page("encryption")
            .group("OpenPGP")
            .advanced(),
        Spec::new("pgp.gnupg_home", SpecType::Str, json!(""))
            .title("GnuPG folder (empty = ~/.gnupg)")
            .subtitle("Empty uses ~/.gnupg")
            .page("encryption")
            .group("OpenPGP")
            .advanced(),
        Spec::new("privacy.strip_metadata", SpecType::Bool, json!(true))
            .title("Strip image location and camera data")
            .subtitle("Before sending a photo")
            .page("encryption")
            .group("Privacy"),
        Spec::new("privacy.strangers", SpecType::Choice, json!("requests"))
            .title("Messages from strangers")
            .page("encryption")
            .group("Privacy")
            .str_choices(&[("requests", "Requests folder"), ("block", "Block"), ("allow", "Allow")]),
        Spec::new("privacy.stranger_media", SpecType::Bool, json!(false))
            .title("Load images and previews from strangers")
            .page("encryption")
            .group("Privacy"),

        // -------------------------------------------------------------- Storage (consolidated under General)
        Spec::new("storage.cache_limit", SpecType::Choice, json!(1000 * MB))
            .title("Cache size limit")
            .subtitle("Downloaded files, thumbnails, avatars and previews")
            .page("general")
            .group("Storage")
            .int_choices(&[(250 * MB, "250 MB"), (1000 * MB, "1 GB"), (5000 * MB, "5 GB"), (0, "Unlimited")]),
        Spec::new("storage.delete_files_after", SpecType::Choice, json!(0))
            .title("Delete downloaded files after")
            .page("general")
            .group("Storage")
            .int_choices(&[(30, "30 days"), (90, "90 days"), (365, "365 days"), (0, "Never")]),

        // -------------------------------------------------------------- Advanced
        Spec::new("advanced.renderer", SpecType::Choice, json!("auto"))
            .title("Graphics renderer")
            .subtitle("GTK's choice (Vulkan on modern systems) is the most reliable; OpenGL or Software can save memory. Applies after a restart")
            .page("advanced")
            .group("Performance")
            .str_choices(&[
                ("auto", "GTK's choice (often Vulkan)"),
                ("opengl", "OpenGL"),
                ("software", "Software: no graphics driver, half the memory"),
            ]),
        Spec::new("advanced.free_window", SpecType::Bool, json!(true))
            .title("Free the window's memory in the background")
            .subtitle("Closing the window releases it instead of hiding it; reopening takes a moment")
            .page("advanced")
            .group("Performance"),
        Spec::new("advanced.devtools", SpecType::Bool, json!(false))
            .title("Developer tools")
            .subtitle("XML console, service discovery and PEP browser")
            .page("advanced")
            .group("Developer"),
        Spec::new("advanced.debug_log", SpecType::Choice, json!("off"))
            .title("Debug log")
            .page("advanced")
            .group("Developer")
            .str_choices(&[("off", "Off"), ("normal", "Normal"), ("verbose", "Verbose")]),
        Spec::new("advanced.custom_css", SpecType::Bool, json!(false))
            .title("Load custom.css")
            .subtitle("A style sheet in the config folder, loaded last")
            .page("advanced")
            .group("Developer"),
        Spec::new("advanced.keepalive", SpecType::Int, json!(60))
            .title("Keepalive ping interval")
            .page("advanced")
            .group("Connection")
            .range(30, 600)
            .step(30)
            .unit("seconds"),
        Spec::new("advanced.reconnect_cap", SpecType::Int, json!(5))
            .title("Reconnect delay cap")
            .page("advanced")
            .group("Connection")
            .range(1, 30)
            .unit("minutes"),
        Spec::new("advanced.ip_preference", SpecType::Choice, json!("auto"))
            .title("Internet protocol")
            .page("advanced")
            .group("Connection")
            .str_choices(&[("auto", "Automatic"), ("ipv4", "Prefer IPv4"), ("ipv6", "Prefer IPv6")]),
        Spec::new("advanced.spk_rotation_days", SpecType::Int, json!(7))
            .title("Signed prekey rotation")
            .subtitle("Applies to both Ward PQ and OMEMO")
            .page("advanced")
            .group("Encryption keys")
            .range(7, 30)
            .unit("days"),
        Spec::new("advanced.prekey_threshold", SpecType::Int, json!(99))
            .title("Refill prekeys below")
            .subtitle("Applies to both Ward PQ and OMEMO")
            .page("advanced")
            .group("Encryption keys")
            .range(25, 99),

        // -------------------------------------------------------------- Matrix
        Spec::new("matrix.sync_mode", SpecType::Choice, json!("auto"))
            .title("Matrix sync mode")
            .subtitle("Sliding Sync (MSC4186) is faster when supported by the homeserver")
            .page("advanced")
            .group("Matrix")
            .protocol("matrix")
            .str_choices(&[
                ("auto", "Automatic (Sliding Sync with /sync fallback)"),
                ("sliding", "Sliding Sync (MSC4186)"),
                ("v3", "Legacy /sync (v3)"),
            ]),
        Spec::new("matrix.encrypt_new_rooms", SpecType::Bool, json!(true))
            .title("Encrypt new Matrix rooms by default")
            .subtitle("Enable Megolm end-to-end encryption when creating DMs and private rooms")
            .page("encryption")
            .group("Matrix")
            .protocol("matrix"),
        Spec::new("matrix.private_read_receipts", SpecType::Bool, json!(false))
            .title("Send private read receipts")
            .subtitle("Hide your Matrix read receipts from other room members (MSC2285)")
            .page("encryption")
            .group("Matrix")
            .protocol("matrix"),
        Spec::new("matrix.block_unverified", SpecType::Bool, json!(false))
            .title("Block messages to unverified Matrix devices")
            .subtitle("Refuse to share Megolm keys with unverified devices")
            .page("encryption")
            .group("Matrix")
            .protocol("matrix"),
        Spec::new("matrix.prefer_matrix_rtc", SpecType::Bool, json!(true))
            .title("Prefer MatrixRTC for group calls")
            .subtitle("Use LiveKit SFU (MSC3401) when available on the homeserver")
            .page("calls")
            .group("Matrix")
            .protocol("matrix"),
        Spec::new("matrix.auto_backup", SpecType::Bool, json!(true))
            .title("Automatically back up Matrix room keys")
            .subtitle("Upload Megolm session keys to encrypted server backup (SSSS)")
            .page("encryption")
            .group("Matrix")
            .protocol("matrix"),
        Spec::new("matrix.key_rotation_days", SpecType::Int, json!(7))
            .title("Matrix key rotation age")
            .subtitle("Rotate outbound Megolm session keys after this many days")
            .page("advanced")
            .group("Matrix")
            .protocol("matrix")
            .range(1, 90)
            .unit("days"),
        Spec::new("matrix.key_rotation_msgs", SpecType::Int, json!(100))
            .title("Matrix key rotation message limit")
            .subtitle("Rotate outbound Megolm session keys after this many messages")
            .page("advanced")
            .group("Matrix")
            .protocol("matrix")
            .range(10, 1000)
            .step(10),
        Spec::new("matrix.rtc_focus_override", SpecType::Str, json!(""))
            .title("MatrixRTC focus URL override")
            .subtitle("Optional LiveKit SFU focus URL overriding homeserver .well-known")
            .page("calls")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),

        // -------------------------------------------------------------- Internal state
        Spec::new("window.width", SpecType::Int, json!(1000)),
        Spec::new("window.height", SpecType::Int, json!(720)),
        Spec::new("window.maximized", SpecType::Bool, json!(false)),
        Spec::new("ui.chat_filter", SpecType::Str, json!("all")),
        Spec::new("ui.account_filter", SpecType::Str, json!("")),
        Spec::new("ui.last_chat", SpecType::Str, json!("")),
        Spec::new("ui.members_panel", SpecType::Bool, json!(true)),
        Spec::new("matrix_verified_only", SpecType::Bool, json!(false)),
    ]
});

pub static ACCOUNT_SPECS: LazyLock<Vec<Spec>> = LazyLock::new(|| {
    vec![
        Spec::new("enabled", SpecType::Bool, json!(true))
            .title("Enabled")
            .group("Connection"),
        Spec::new("autoconnect", SpecType::Bool, json!(true))
            .title("Connect on startup")
            .group("Connection"),
        Spec::new("host", SpecType::Str, json!(""))
            .title("Server address (empty = auto)")
            .subtitle("Empty looks the server up automatically")
            .group("Connection")
            .protocol("xmpp")
            .advanced(),
        Spec::new("port", SpecType::Int, json!(0))
            .title("Port")
            .subtitle("0 for the default")
            .group("Connection")
            .protocol("xmpp")
            .range(0, 65535)
            .advanced(),
        Spec::new("tls", SpecType::Choice, json!("auto"))
            .title("Encryption of the connection")
            .group("Connection")
            .protocol("xmpp")
            .advanced()
            .str_choices(&[("auto", "Automatic"), ("starttls", "STARTTLS"), ("direct", "Direct TLS")]),
        Spec::new("resource", SpecType::Str, json!(""))
            .title("Resource (device name on server)")
            .subtitle("The name of this device on the server")
            .group("Connection")
            .protocol("xmpp")
            .advanced(),
        Spec::new("priority", SpecType::Int, json!(0))
            .title("Priority")
            .group("Connection")
            .protocol("xmpp")
            .range(-128, 127)
            .advanced(),
        Spec::new("proxy", SpecType::Choice, json!("system"))
            .title("Proxy")
            .group("Connection")
            .str_choices(PROXY_CHOICES),
        Spec::new("proxy_host", SpecType::Str, json!(""))
            .title("Proxy host")
            .group("Connection"),
        Spec::new("proxy_port", SpecType::Int, json!(0))
            .title("Proxy port")
            .group("Connection")
            .range(0, 65535),
        Spec::new("proxy_user", SpecType::Str, json!(""))
            .title("Proxy user name")
            .group("Connection")
            .advanced(),
        Spec::new("allow_plain", SpecType::Bool, json!(false))
            .title("Allow PLAIN sign-in")
            .subtitle("Only over an encrypted connection; needed by some old servers")
            .group("Security")
            .protocol("xmpp"),
        Spec::new("pinned_certs", SpecType::Json, json!([]))
            .group("Security")
            .protocol("xmpp"),
        Spec::new("client_cert", SpecType::Str, json!(""))
            .title("Client certificate")
            .subtitle("Sign in with a certificate (SASL EXTERNAL)")
            .group("Security")
            .protocol("xmpp")
            .advanced(),
        Spec::new("store_password", SpecType::Choice, json!("keyring"))
            .title("Remember password")
            .group("Security")
            .str_choices(&[
                ("keyring", "In the system keyring"),
                ("file", "In a file (less safe)"),
                ("never", "Ask every time"),
            ]),
        Spec::new("encryption", SpecType::Choice, json!("default"))
            .title("Default encryption")
            .group("Security")
            .protocol("xmpp")
            .str_choices(&[
                ("default", "Like Preferences"),
                ("always", "Always"),
                ("available", "When available"),
                ("pq", "PQ"),
                ("off", "Off"),
            ]),
        Spec::new("pgp_key", SpecType::Str, json!(""))
            .title("OpenPGP key")
            .group("Security")
            .protocol("xmpp"),
        Spec::new("answer_version", SpecType::Bool, json!(false))
            .title("Tell others which app you use")
            .group("Privacy")
            .protocol("xmpp"),
        Spec::new("answer_time", SpecType::Bool, json!(false))
            .title("Tell others your local time")
            .group("Privacy")
            .protocol("xmpp"),
        Spec::new("answer_last", SpecType::Bool, json!(false))
            .title("Tell others when you were last active")
            .group("Privacy")
            .protocol("xmpp"),
        Spec::new("send_idle", SpecType::Bool, json!(true))
            .title("Send idle time")
            .subtitle("Contacts see how long you have been away")
            .group("Privacy")
            .protocol("xmpp"),
        Spec::new("first_sync_days", SpecType::Int, json!(7))
            .title("Days of history to load on first sync")
            .group("History")
            .range(1, 365),
        Spec::new("retention_days", SpecType::Choice, json!(0))
            .title("Keep local history")
            .group("History")
            .int_choices(&[(0, "Forever"), (30, "30 days"), (90, "90 days"), (365, "365 days")]),
        Spec::new("image_quality", SpecType::Choice, json!("balanced"))
            .title("Image upload quality")
            .group("Files")
            .str_choices(&[("original", "Original"), ("balanced", "Balanced"), ("small", "Small")]),
        Spec::new("autodownload_mb", SpecType::Int, json!(5))
            .title("Download automatically up to")
            .subtitle("Per-account override for contacts; follows Preferences → Chats by default (0 to disable)")
            .group("Files")
            .range(0, 1000)
            .unit("MB"),
        Spec::new("allow_large_uploads", SpecType::Bool, json!(false))
            .title("Allow uploads larger than 100 MB")
            .group("Files"),
        Spec::new("nickname", SpecType::Str, json!(""))
            .title("Nickname")
            .group("Profile"),

        // -------------------------------------------------------------- Matrix per-account
        Spec::new("sync_mode", SpecType::Choice, json!("default"))
            .title("Sync mode")
            .subtitle("Override Preferences → Advanced → Matrix sync mode")
            .group("Matrix")
            .protocol("matrix")
            .str_choices(&[
                ("default", "Like Preferences"),
                ("auto", "Automatic (Sliding Sync with /sync fallback)"),
                ("sliding", "Sliding Sync (MSC4186)"),
                ("v3", "Legacy /sync (v3)"),
            ]),
        Spec::new("encrypt_new_rooms", SpecType::Choice, json!("default"))
            .title("Encrypt new rooms by default")
            .group("Matrix")
            .protocol("matrix")
            .str_choices(&[("default", "Like Preferences"), ("on", "On"), ("off", "Off")]),
        Spec::new("private_read_receipts", SpecType::Choice, json!("default"))
            .title("Send private read receipts")
            .group("Matrix")
            .protocol("matrix")
            .str_choices(&[("default", "Like Preferences"), ("on", "On"), ("off", "Off")]),
        Spec::new("block_unverified", SpecType::Choice, json!("default"))
            .title("Block messages to unverified devices")
            .group("Matrix")
            .protocol("matrix")
            .str_choices(&[("default", "Like Preferences"), ("on", "On"), ("off", "Off")]),
        Spec::new("prefer_matrix_rtc", SpecType::Choice, json!("default"))
            .title("Prefer MatrixRTC for group calls")
            .group("Matrix")
            .protocol("matrix")
            .str_choices(&[("default", "Like Preferences"), ("on", "On"), ("off", "Off")]),
        Spec::new("auto_backup", SpecType::Choice, json!("default"))
            .title("Automatically back up room keys")
            .group("Matrix")
            .protocol("matrix")
            .str_choices(&[("default", "Like Preferences"), ("on", "On"), ("off", "Off")]),
        Spec::new("rtc_focus_override", SpecType::Str, json!(""))
            .title("MatrixRTC focus URL override")
            .subtitle("Optional LiveKit SFU focus URL for this account")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),
        Spec::new("homeserver", SpecType::Str, json!(""))
            .title("Homeserver URL")
            .subtitle("Matrix homeserver base URL for this account")
            .group("Matrix")
            .protocol("matrix"),
        Spec::new("device_id", SpecType::Str, json!(""))
            .title("Device ID")
            .subtitle("Matrix device identifier for this session")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),
        Spec::new("device_name", SpecType::Str, json!(""))
            .title("Device display name")
            .subtitle("Human-readable name for this Matrix session")
            .group("Matrix")
            .protocol("matrix"),
        Spec::new("oidc_account_mgmt_url", SpecType::Str, json!(""))
            .title("OIDC account management URL")
            .subtitle("Discovered Matrix Authentication Service (MAS) account URL")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),
        Spec::new("matrix_recovery_unlocked", SpecType::Bool, json!(false))
            .title("Recovery key unlocked")
            .subtitle("Whether Matrix Secret Storage and key backup have been unlocked on this device")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),
        Spec::new("matrix_unverified_session", SpecType::Bool, json!(false))
            .title("Unverified session")
            .subtitle("Whether this Matrix session is not yet cross-signed or verified")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),
        Spec::new("matrix_dismissed_login_devices", SpecType::Str, json!("[]"))
            .title("Dismissed unverified login alerts")
            .subtitle("JSON list of Matrix device IDs whose new-login warning was dismissed")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),
        Spec::new("matrix_refresh_token", SpecType::Str, json!(""))
            .title("Refresh token")
            .subtitle("Rotating Matrix refresh token for automatic access token renewal")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),
        Spec::new("matrix_oidc_token_endpoint", SpecType::Str, json!(""))
            .title("OIDC token endpoint")
            .subtitle("Discovered MAS / OIDC token endpoint for refresh")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),
        Spec::new("matrix_oidc_client_id", SpecType::Str, json!(""))
            .title("OIDC client ID")
            .subtitle("Registered OIDC client ID used for MAS token refresh")
            .group("Matrix")
            .protocol("matrix")
            .advanced(),
        Spec::new("matrix_verified_only", SpecType::Bool, json!(false))
            .title("Only send to verified devices")
            .subtitle("Block outgoing Megolm key sharing to unverified Matrix devices")
            .group("Matrix")
            .protocol("matrix"),
    ]
});

pub fn spec(key: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.key == key)
}

pub fn account_spec(key: &str) -> Option<&'static Spec> {
    ACCOUNT_SPECS.iter().find(|s| s.key == key)
}

/// Return all account specs applicable to `protocol` (`"xmpp"` or `"matrix"`).
pub fn account_specs_for_protocol(protocol: &str) -> Vec<&'static Spec> {
    ACCOUNT_SPECS
        .iter()
        .filter(|s| s.protocol.is_empty() || s.protocol == protocol)
        .collect()
}

/// Returns true when an account option key is XMPP-only and should be hidden on Matrix accounts.
pub fn is_xmpp_only_account_option(key: &str) -> bool {
    account_spec(key).is_some_and(|s| s.protocol == "xmpp")
}

pub fn default(key: &str) -> Option<Value> {
    spec(key).map(|s| s.default.clone())
}

pub fn account_default(key: &str) -> Option<Value> {
    account_spec(key).map(|s| s.default.clone())
}

/// Coerce and validate `value` against `spec`, returning the normalized JSON value or a `StorageError::Validation`.
pub fn coerce(spec: &Spec, value: &Value) -> Result<Value> {
    match spec.ty {
        SpecType::Bool => match value {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Ok(Value::Bool(i != 0))
                } else if let Some(f) = n.as_f64() {
                    Ok(Value::Bool(f != 0.0))
                } else {
                    Err(StorageError::Validation(format!("expected on/off, got {value}")))
                }
            }
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Ok(Value::Bool(true)),
                "0" | "false" | "no" | "off" => Ok(Value::Bool(false)),
                _ => Err(StorageError::Validation(format!("expected on/off, got {s:?}"))),
            },
            Value::Null => Ok(Value::Bool(false)),
            _ => Err(StorageError::Validation(format!("expected bool, got {value}"))),
        },
        SpecType::Int => {
            let n = match value {
                Value::Number(num) => num
                    .as_i64()
                    .or_else(|| num.as_f64().map(|f| f as i64))
                    .ok_or_else(|| StorageError::Validation(format!("expected whole number, got {value}")))?,
                Value::String(s) => s
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| StorageError::Validation(format!("expected whole number, got {s:?}")))?,
                Value::Bool(b) => i64::from(*b),
                _ => return Err(StorageError::Validation(format!("expected whole number, got {value}"))),
            };
            if let Some(min) = spec.min
                && n < min
            {
                return Err(StorageError::Validation(format!("must be at least {min}")));
            }
            if let Some(max) = spec.max
                && n > max
            {
                return Err(StorageError::Validation(format!("must be at most {max}")));
            }
            Ok(json!(n))
        }
        SpecType::Choice => {
            for c in &spec.choices {
                match (&c.value, value) {
                    (ChoiceValue::Str(s), Value::String(vs)) if *s == vs => {
                        return Ok(Value::String((*s).to_string()));
                    }
                    (ChoiceValue::Int(i), Value::Number(n)) if n.as_i64() == Some(*i) => {
                        return Ok(json!(*i));
                    }
                    (ChoiceValue::Int(i), Value::String(vs)) if vs.trim().parse::<i64>().ok() == Some(*i) => {
                        return Ok(json!(*i));
                    }
                    _ => {}
                }
            }
            let allowed: Vec<String> = spec
                .choices
                .iter()
                .map(|c| match c.value {
                    ChoiceValue::Str(s) => s.to_string(),
                    ChoiceValue::Int(i) => i.to_string(),
                })
                .collect();
            Err(StorageError::Validation(format!(
                "must be one of: {}",
                allowed.join(", ")
            )))
        }
        SpecType::List => match value {
            Value::Array(arr) => {
                let items: Vec<Value> = arr
                    .iter()
                    .filter_map(|v| match v {
                        Value::String(s) => Some(s.trim().to_string()),
                        Value::Null => None,
                        other => Some(other.to_string().trim().to_string()),
                    })
                    .filter(|s| !s.is_empty())
                    .map(Value::String)
                    .collect();
                Ok(Value::Array(items))
            }
            Value::String(s) => {
                let items: Vec<Value> = s
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(|l| Value::String(l.to_string()))
                    .collect();
                Ok(Value::Array(items))
            }
            _ => Err(StorageError::Validation("expected a list".into())),
        },
        SpecType::TimeRange => {
            let v = match value {
                Value::Null => String::new(),
                Value::String(s) => s.trim().to_string(),
                other => other.to_string().trim().to_string(),
            };
            if !v.is_empty() && parse_time_range(&v).is_none() {
                return Err(StorageError::Validation(format!("expected HH:MM-HH:MM, got {v:?}")));
            }
            Ok(Value::String(v))
        }
        SpecType::Color => {
            let v = match value {
                Value::Null => String::new(),
                Value::String(s) => s.trim().to_ascii_lowercase(),
                other => other.to_string().trim().to_ascii_lowercase(),
            };
            if v.len() == 7
                && v.starts_with('#')
                && v[1..].bytes().all(|b| b.is_ascii_hexdigit())
            {
                Ok(Value::String(v))
            } else {
                Err(StorageError::Validation(format!("expected #RRGGBB hex colour, got {value}")))
            }
        }
        SpecType::Json => Ok(value.clone()),
        SpecType::Str | SpecType::Password | SpecType::Font | SpecType::Sound | SpecType::Device => {
            let s = match value {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            Ok(Value::String(s))
        }
    }
}

/// `'22:00-07:30' -> Some((1320, 450))` minutes after midnight.
pub fn parse_time_range(v: &str) -> Option<(u16, u16)> {
    let (a, b) = v.split_once('-')?;
    let parse_mins = |part: &str| -> Option<u16> {
        let (hh, mm) = part.trim().split_once(':')?;
        let h: u16 = hh.trim().parse().ok()?;
        let m: u16 = mm.trim().parse().ok()?;
        if h < 24 && m < 60 {
            Some(h * 60 + m)
        } else {
            None
        }
    };
    Some((parse_mins(a)?, parse_mins(b)?))
}

pub fn in_time_range(v: &str, minute_of_day: u16) -> bool {
    if v.is_empty() {
        return false;
    }
    let Some((a, b)) = parse_time_range(v) else {
        return false;
    };
    if a == b {
        return false;
    }
    if a < b {
        a <= minute_of_day && minute_of_day < b
    } else {
        minute_of_day >= a || minute_of_day < b
    }
}

/// Strip account options that equal their default (preserving `_` internal keys), matching `ward/core/accounts.py:_clean`.
pub fn clean_account_options(opts: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for (k, v) in opts {
        if k.starts_with('_') {
            out.insert(k.clone(), v.clone());
            continue;
        }
        match account_default(k) {
            Some(def) if &def == v => {}
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}
