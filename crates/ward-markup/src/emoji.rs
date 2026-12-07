//! Emoji helpers: `:shortcode:` lookup/completion, ASCII smileys, and jumbo-emoji detection
//! (mirrors `ward/core/markup/emoji.py`).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

pub const SHORTCODE_ENTRIES: &[(&str, &str)] = &[
    // faces
    ("smile", "😄"),
    ("smiley", "😃"),
    ("grin", "😁"),
    ("grinning", "😀"),
    ("laughing", "😆"),
    ("satisfied", "😆"),
    ("sweat_smile", "😅"),
    ("joy", "😂"),
    ("rofl", "🤣"),
    ("slightly_smiling_face", "🙂"),
    ("upside_down_face", "🙃"),
    ("wink", "😉"),
    ("blush", "😊"),
    ("innocent", "😇"),
    ("smiling_face_with_three_hearts", "🥰"),
    ("heart_eyes", "😍"),
    ("star_struck", "🤩"),
    ("kissing_heart", "😘"),
    ("kissing", "😗"),
    ("relaxed", "☺️"),
    ("yum", "😋"),
    ("stuck_out_tongue", "😛"),
    ("stuck_out_tongue_winking_eye", "😜"),
    ("zany_face", "🤪"),
    ("stuck_out_tongue_closed_eyes", "😝"),
    ("money_mouth_face", "🤑"),
    ("hugs", "🤗"),
    ("hugging_face", "🤗"),
    ("hand_over_mouth", "🤭"),
    ("shushing_face", "🤫"),
    ("thinking", "🤔"),
    ("thinking_face", "🤔"),
    ("zipper_mouth_face", "🤐"),
    ("raised_eyebrow", "🤨"),
    ("neutral_face", "😐"),
    ("expressionless", "😑"),
    ("no_mouth", "😶"),
    ("smirk", "😏"),
    ("unamused", "😒"),
    ("roll_eyes", "🙄"),
    ("grimacing", "😬"),
    ("lying_face", "🤥"),
    ("relieved", "😌"),
    ("pensive", "😔"),
    ("sleepy", "😪"),
    ("drooling_face", "🤤"),
    ("sleeping", "😴"),
    ("mask", "😷"),
    ("face_with_thermometer", "🤒"),
    ("nauseated_face", "🤢"),
    ("vomiting_face", "🤮"),
    ("sneezing_face", "🤧"),
    ("hot_face", "🥵"),
    ("cold_face", "🥶"),
    ("woozy_face", "🥴"),
    ("dizzy_face", "😵"),
    ("exploding_head", "🤯"),
    ("cowboy_hat_face", "🤠"),
    ("partying_face", "🥳"),
    ("sunglasses", "😎"),
    ("nerd_face", "🤓"),
    ("monocle_face", "🧐"),
    ("confused", "😕"),
    ("worried", "😟"),
    ("slightly_frowning_face", "🙁"),
    ("frowning_face", "☹️"),
    ("open_mouth", "😮"),
    ("hushed", "😯"),
    ("astonished", "😲"),
    ("flushed", "😳"),
    ("pleading_face", "🥺"),
    ("frowning", "😦"),
    ("anguished", "😧"),
    ("fearful", "😨"),
    ("cold_sweat", "😰"),
    ("disappointed_relieved", "😥"),
    ("cry", "😢"),
    ("sob", "😭"),
    ("scream", "😱"),
    ("confounded", "😖"),
    ("persevere", "😣"),
    ("disappointed", "😞"),
    ("sweat", "😓"),
    ("weary", "😩"),
    ("tired_face", "😫"),
    ("yawning_face", "🥱"),
    ("triumph", "😤"),
    ("rage", "😡"),
    ("pout", "😡"),
    ("angry", "😠"),
    ("cursing_face", "🤬"),
    ("smiling_imp", "😈"),
    ("imp", "👿"),
    ("skull", "💀"),
    ("poop", "💩"),
    ("hankey", "💩"),
    ("clown_face", "🤡"),
    ("ghost", "👻"),
    ("alien", "👽"),
    ("robot", "🤖"),
    ("smiley_cat", "😺"),
    ("joy_cat", "😹"),
    ("heart_eyes_cat", "😻"),
    ("see_no_evil", "🙈"),
    ("hear_no_evil", "🙉"),
    ("speak_no_evil", "🙊"),
    ("melting_face", "🫠"),
    ("saluting_face", "🫡"),
    ("face_holding_back_tears", "🥹"),
    // hands and people
    ("+1", "👍"),
    ("thumbsup", "👍"),
    ("-1", "👎"),
    ("thumbsdown", "👎"),
    ("ok_hand", "👌"),
    ("pinched_fingers", "🤌"),
    ("v", "✌️"),
    ("crossed_fingers", "🤞"),
    ("love_you_gesture", "🤟"),
    ("metal", "🤘"),
    ("call_me_hand", "🤙"),
    ("point_left", "👈"),
    ("point_right", "👉"),
    ("point_up", "☝️"),
    ("point_up_2", "👆"),
    ("point_down", "👇"),
    ("middle_finger", "🖕"),
    ("raised_hand", "✋"),
    ("hand", "✋"),
    ("wave", "👋"),
    ("raised_back_of_hand", "🤚"),
    ("vulcan_salute", "🖖"),
    ("fist", "✊"),
    ("punch", "👊"),
    ("facepunch", "👊"),
    ("clap", "👏"),
    ("raised_hands", "🙌"),
    ("open_hands", "👐"),
    ("palms_up_together", "🤲"),
    ("handshake", "🤝"),
    ("pray", "🙏"),
    ("writing_hand", "✍️"),
    ("nail_care", "💅"),
    ("muscle", "💪"),
    ("eyes", "👀"),
    ("eye", "👁️"),
    ("brain", "🧠"),
    ("tongue", "👅"),
    ("facepalm", "🤦"),
    ("shrug", "🤷"),
    ("bow", "🙇"),
    ("raising_hand", "🙋"),
    ("ok_woman", "🙆"),
    ("no_good", "🙅"),
    ("dancer", "💃"),
    ("man_dancing", "🕺"),
    ("runner", "🏃"),
    ("walking", "🚶"),
    ("baby", "👶"),
    ("ninja", "🥷"),
    // hearts and symbols
    ("heart", "❤️"),
    ("orange_heart", "🧡"),
    ("yellow_heart", "💛"),
    ("green_heart", "💚"),
    ("blue_heart", "💙"),
    ("purple_heart", "💜"),
    ("black_heart", "🖤"),
    ("white_heart", "🤍"),
    ("brown_heart", "🤎"),
    ("broken_heart", "💔"),
    ("heart_on_fire", "❤️‍🔥"),
    ("two_hearts", "💕"),
    ("sparkling_heart", "💖"),
    ("heartpulse", "💗"),
    ("heartbeat", "💓"),
    ("revolving_hearts", "💞"),
    ("cupid", "💘"),
    ("kiss", "💋"),
    ("100", "💯"),
    ("anger", "💢"),
    ("boom", "💥"),
    ("collision", "💥"),
    ("dizzy", "💫"),
    ("sweat_drops", "💦"),
    ("dash", "💨"),
    ("zzz", "💤"),
    ("speech_balloon", "💬"),
    ("thought_balloon", "💭"),
    ("fire", "🔥"),
    ("sparkles", "✨"),
    ("star", "⭐"),
    ("star2", "🌟"),
    ("zap", "⚡"),
    ("white_check_mark", "✅"),
    ("heavy_check_mark", "✔️"),
    ("check", "✔️"),
    ("x", "❌"),
    ("negative_squared_cross_mark", "❎"),
    ("warning", "⚠️"),
    ("no_entry", "⛔"),
    ("no_entry_sign", "🚫"),
    ("question", "❓"),
    ("grey_question", "❔"),
    ("exclamation", "❗"),
    ("bangbang", "‼️"),
    ("interrobang", "⁉️"),
    ("heavy_plus_sign", "➕"),
    ("heavy_minus_sign", "➖"),
    ("arrow_right", "➡️"),
    ("arrow_left", "⬅️"),
    ("arrow_up", "⬆️"),
    ("arrow_down", "⬇️"),
    ("recycle", "♻️"),
    ("infinity", "♾️"),
    ("copyright", "©️"),
    ("registered", "®️"),
    ("tm", "™️"),
    ("lock", "🔒"),
    ("unlock", "🔓"),
    ("key", "🔑"),
    ("bell", "🔔"),
    ("no_bell", "🔕"),
    ("mag", "🔍"),
    ("link", "🔗"),
    ("pushpin", "📌"),
    ("paperclip", "📎"),
    ("memo", "📝"),
    ("pencil2", "✏️"),
    ("bulb", "💡"),
    ("calendar", "📅"),
    ("chart_with_upwards_trend", "📈"),
    ("clipboard", "📋"),
    ("email", "📧"),
    ("envelope", "✉️"),
    ("package", "📦"),
    ("phone", "📱"),
    ("iphone", "📱"),
    ("computer", "💻"),
    ("keyboard", "⌨️"),
    ("camera", "📷"),
    ("movie_camera", "🎥"),
    ("tv", "📺"),
    ("headphones", "🎧"),
    ("musical_note", "🎵"),
    ("notes", "🎶"),
    ("microphone", "🎤"),
    ("loudspeaker", "📢"),
    ("mega", "📣"),
    ("hourglass", "⌛"),
    ("alarm_clock", "⏰"),
    ("stopwatch", "⏱️"),
    ("moneybag", "💰"),
    ("gem", "💎"),
    ("wrench", "🔧"),
    ("hammer", "🔨"),
    ("gear", "⚙️"),
    ("shield", "🛡️"),
    ("crossed_swords", "⚔️"),
    ("bomb", "💣"),
    ("pill", "💊"),
    ("trophy", "🏆"),
    ("medal_sports", "🏅"),
    ("1st_place_medal", "🥇"),
    ("crown", "👑"),
    ("gift", "🎁"),
    ("tada", "🎉"),
    ("confetti_ball", "🎊"),
    ("balloon", "🎈"),
    ("birthday", "🎂"),
    ("rocket", "🚀"),
    ("airplane", "✈️"),
    ("car", "🚗"),
    ("bike", "🚲"),
    ("house", "🏠"),
    ("office", "🏢"),
    ("hospital", "🏥"),
    ("flag_white", "🏳️"),
    ("rainbow_flag", "🏳️‍🌈"),
    ("checkered_flag", "🏁"),
    ("triangular_flag_on_post", "🚩"),
    ("video_game", "🎮"),
    ("dart", "🎯"),
    ("game_die", "🎲"),
    ("jigsaw", "🧩"),
    ("soccer", "⚽"),
    ("basketball", "🏀"),
    ("books", "📚"),
    ("book", "📖"),
    ("mortar_board", "🎓"),
    // nature and food
    ("sunny", "☀️"),
    ("sun", "☀️"),
    ("cloud", "☁️"),
    ("partly_sunny", "⛅"),
    ("rainbow", "🌈"),
    ("umbrella", "☔"),
    ("snowflake", "❄️"),
    ("snowman", "⛄"),
    ("cyclone", "🌀"),
    ("ocean", "🌊"),
    ("earth_africa", "🌍"),
    ("earth_americas", "🌎"),
    ("earth_asia", "🌏"),
    ("globe_with_meridians", "🌐"),
    ("moon", "🌙"),
    ("crescent_moon", "🌙"),
    ("full_moon", "🌕"),
    ("new_moon", "🌑"),
    ("seedling", "🌱"),
    ("herb", "🌿"),
    ("four_leaf_clover", "🍀"),
    ("maple_leaf", "🍁"),
    ("fallen_leaf", "🍂"),
    ("rose", "🌹"),
    ("sunflower", "🌻"),
    ("tulip", "🌷"),
    ("cherry_blossom", "🌸"),
    ("cactus", "🌵"),
    ("palm_tree", "🌴"),
    ("evergreen_tree", "🌲"),
    ("christmas_tree", "🎄"),
    ("mushroom", "🍄"),
    ("dog", "🐶"),
    ("cat", "🐱"),
    ("mouse", "🐭"),
    ("hamster", "🐹"),
    ("rabbit", "🐰"),
    ("fox_face", "🦊"),
    ("bear", "🐻"),
    ("panda_face", "🐼"),
    ("koala", "🐨"),
    ("tiger", "🐯"),
    ("lion", "🦁"),
    ("cow", "🐮"),
    ("pig", "🐷"),
    ("frog", "🐸"),
    ("monkey_face", "🐵"),
    ("chicken", "🐔"),
    ("penguin", "🐧"),
    ("bird", "🐦"),
    ("eagle", "🦅"),
    ("owl", "🦉"),
    ("bat", "🦇"),
    ("wolf", "🐺"),
    ("horse", "🐴"),
    ("unicorn", "🦄"),
    ("bee", "🐝"),
    ("bug", "🐛"),
    ("butterfly", "🦋"),
    ("snail", "🐌"),
    ("turtle", "🐢"),
    ("snake", "🐍"),
    ("dragon", "🐉"),
    ("octopus", "🐙"),
    ("fish", "🐟"),
    ("dolphin", "🐬"),
    ("whale", "🐳"),
    ("shark", "🦈"),
    ("crab", "🦀"),
    ("t-rex", "🦖"),
    ("sloth", "🦥"),
    ("apple", "🍎"),
    ("green_apple", "🍏"),
    ("pear", "🍐"),
    ("tangerine", "🍊"),
    ("lemon", "🍋"),
    ("banana", "🍌"),
    ("watermelon", "🍉"),
    ("grapes", "🍇"),
    ("strawberry", "🍓"),
    ("cherries", "🍒"),
    ("peach", "🍑"),
    ("pineapple", "🍍"),
    ("avocado", "🥑"),
    ("eggplant", "🍆"),
    ("carrot", "🥕"),
    ("corn", "🌽"),
    ("hot_pepper", "🌶️"),
    ("bread", "🍞"),
    ("cheese", "🧀"),
    ("egg", "🥚"),
    ("bacon", "🥓"),
    ("hamburger", "🍔"),
    ("fries", "🍟"),
    ("pizza", "🍕"),
    ("hotdog", "🌭"),
    ("taco", "🌮"),
    ("burrito", "🌯"),
    ("popcorn", "🍿"),
    ("spaghetti", "🍝"),
    ("ramen", "🍜"),
    ("sushi", "🍣"),
    ("rice", "🍚"),
    ("curry", "🍛"),
    ("cookie", "🍪"),
    ("cake", "🍰"),
    ("doughnut", "🍩"),
    ("candy", "🍬"),
    ("chocolate_bar", "🍫"),
    ("ice_cream", "🍨"),
    ("coffee", "☕"),
    ("tea", "🍵"),
    ("beer", "🍺"),
    ("beers", "🍻"),
    ("wine_glass", "🍷"),
    ("cocktail", "🍸"),
    ("tropical_drink", "🍹"),
    ("champagne", "🍾"),
    ("clinking_glasses", "🥂"),
    ("milk_glass", "🥛"),
];

pub const SMILEY_ENTRIES: &[(&str, &str)] = &[
    (":)", "🙂"),
    (":-)", "🙂"),
    (":D", "😃"),
    (":-D", "😃"),
    (";)", "😉"),
    (";-)", "😉"),
    (":(", "🙁"),
    (":-(", "🙁"),
    (":P", "😛"),
    (":-P", "😛"),
    (":p", "😛"),
    (":O", "😮"),
    (":o", "😮"),
    (":'(", "😢"),
    ("<3", "❤️"),
    ("</3", "💔"),
    (":|", "😐"),
    (":-|", "😐"),
    ("B)", "😎"),
    ("8)", "😎"),
    (":*", "😘"),
    (":/", "😕"),
    ("XD", "😆"),
    ("xD", "😆"),
    ("^^", "😊"),
    ("o/", "👋"),
    (":3", "😺"),
];

pub static SHORTCODES: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| SHORTCODE_ENTRIES.iter().copied().collect());

pub static SMILEYS: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| SMILEY_ENTRIES.iter().copied().collect());

static SHORTCODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":([a-z0-9_+\-]+):").expect("valid shortcode regex"));

static CLUSTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    let picto = concat!(
        "[©®‼⁉™ℹ\u{2194}-\u{2199}↩↪⌚⌛⌨⏏\u{23e9}-\u{23f3}",
        "\u{23f8}-\u{23fa}Ⓜ▪▫▶◀\u{25fb}-\u{25fe}\u{2600}-\u{27bf}⤴⤵\u{2b05}-\u{2b07}",
        "⬛⬜⭐⭕〰〽㊗㊙\u{1f000}-\u{1f1e5}\u{1f201}-\u{1faff}]"
    );
    let mod_seq = "[\u{fe0f}\u{fe0e}\u{1f3fb}-\u{1f3ff}\u{e0020}-\u{e007f}]*";
    let pat = format!(
        r"^(?:{picto}{mod_seq}(?:\u{{200d}}{picto}{mod_seq})*|[\U0001f1e6-\U0001f1ff]{{2}}|[0-9#*]\ufe0f?\u20e3)"
    );
    Regex::new(&pat).expect("valid emoji cluster regex")
});

/// Look up a single `:shortcode:` (with or without surrounding colons).
pub fn lookup_shortcode(name: &str) -> Option<&'static str> {
    let key = name.trim_matches(':');
    SHORTCODES.get(key).copied()
}

/// Replace all known `:shortcode:` tokens in `text` with their Unicode emoji.
pub fn replace_shortcodes(text: &str) -> String {
    SHORTCODE_RE
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let name = &caps[1];
            SHORTCODES
                .get(name)
                .copied()
                .unwrap_or_else(|| caps.get(0).map_or("", |m| m.as_str()))
                .to_string()
        })
        .into_owned()
}

/// Replace standalone whitespace-separated ASCII smileys (`:)`, `<3`, etc.) with Unicode emoji.
pub fn replace_smileys(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    // Preserve exact whitespace by scanning token boundaries
    let mut out = String::with_capacity(text.len());
    let mut idx = 0;
    for (i, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if idx < i {
                let tok = &text[idx..i];
                out.push_str(SMILEYS.get(tok).copied().unwrap_or(tok));
            }
            out.push(ch);
            idx = i + ch.len_utf8();
        }
    }
    if idx < text.len() {
        let tok = &text[idx..];
        out.push_str(SMILEYS.get(tok).copied().unwrap_or(tok));
    }
    out
}

/// Shortcode completions/search for `:prefix` -> `[(name, emoji)]`, prefix matches first,
/// deduplicated by emoji character.
pub fn search_shortcodes(prefix: &str, limit: usize) -> Vec<(&'static str, &'static str)> {
    let p = prefix.to_ascii_lowercase();
    let p = p.trim_start_matches(':');
    if p.chars().count() < 2 || limit == 0 {
        return Vec::new();
    }

    let mut starts: Vec<(&'static str, &'static str)> = SHORTCODE_ENTRIES
        .iter()
        .copied()
        .filter(|&(k, _)| k.starts_with(p))
        .collect();
    starts.sort_unstable_by(|a, b| a.0.cmp(b.0));

    let mut contains: Vec<(&'static str, &'static str)> = SHORTCODE_ENTRIES
        .iter()
        .copied()
        .filter(|&(k, _)| k.contains(p) && !k.starts_with(p))
        .collect();
    contains.sort_unstable_by(|a, b| a.0.cmp(b.0));

    let mut seen: HashSet<&'static str> = HashSet::new();
    let mut out = Vec::with_capacity(limit);
    for (k, v) in starts.into_iter().chain(contains) {
        if seen.insert(v) {
            out.push((k, v));
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Alias matching `ward/core/markup/emoji.py:complete`.
pub fn complete(prefix: &str, limit: usize) -> Vec<(&'static str, &'static str)> {
    search_shortcodes(prefix, limit)
}

/// Number of emoji clusters when `text` contains only `1..=limit` emoji (and whitespace), else `0`.
pub fn emoji_only(text: &str, limit: usize) -> usize {
    let s = text.trim();
    if s.is_empty() || s.chars().count() > 64 || s.is_ascii() {
        return 0;
    }
    let mut count = 0usize;
    let mut pos = 0usize;
    while pos < s.len() {
        let rest = &s[pos..];
        let first = rest.chars().next().expect("non-empty slice");
        if first.is_whitespace() {
            pos += first.len_utf8();
            continue;
        }
        let Some(m) = CLUSTER_RE.find(rest) else {
            return 0;
        };
        if m.end() == 0 {
            return 0;
        }
        count += 1;
        if count > limit {
            return 0;
        }
        pos += m.end();
    }
    count
}

/// True when `text` consists purely of 1..=3 emoji (and optional spaces), so UI renders them jumbo-sized.
pub fn is_jumbo_emoji(text: &str) -> bool {
    emoji_only(text, 3) > 0
}
