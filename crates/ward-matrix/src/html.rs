//! Safe Matrix HTML (`org.matrix.custom.html`) sanitizer and Markdown <-> HTML converter.
//! Supports `<mx-reply>` stripping, `data-mx-spoiler`, `matrix.to` mention pills,
//! code blocks, blockquotes, lists, headings, and XSS/script/event-handler stripping.

use crate::types::Mentions;
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

static RE_MX_REPLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<mx-reply>.*?</mx-reply>").unwrap());
static RE_DANGEROUS_BLOCKS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)(?:<script\b[^>]*>.*?</script>|<style\b[^>]*>.*?</style>|<iframe\b[^>]*>.*?</iframe>|<object\b[^>]*>.*?</object>|<embed\b[^>]*>.*?</embed>|<svg\b[^>]*>.*?</svg>|<math\b[^>]*>.*?</math>|<form\b[^>]*>.*?</form>)",
    )
    .unwrap()
});
static RE_EVENT_ATTRS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)\s+on[a-z]+\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)"#).unwrap());
static RE_JS_HREF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)\bhref\s*=\s*(?:"\s*(?:javascript|data|vbscript):[^"]*"|'\s*(?:javascript|data|vbscript):[^']*')"#)
        .unwrap()
});
static RE_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<(/?)([a-zA-Z0-9-]+)([^>]*)>").unwrap());
static RE_A_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<a\b[^>]*href\s*=\s*["']([^"']+)["'][^>]*>(.*?)</a>"#).unwrap()
});
static RE_SPOILER_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<span\b[^>]*data-mx-spoiler(?:=["'][^"']*["'])?[^>]*>(.*?)</span>"#).unwrap()
});

const ALLOWED_TAGS: &[&str] = &[
    "b", "strong", "i", "em", "u", "del", "s", "strike", "code", "pre", "blockquote", "a", "ul",
    "ol", "li", "h1", "h2", "h3", "h4", "h5", "h6", "p", "br", "hr", "span", "font", "sup", "sub",
    "table", "thead", "tbody", "tr", "th", "td",
];

/// Strip `<mx-reply>...</mx-reply>` fallback block from Matrix HTML.
pub fn strip_mx_reply(html: &str) -> String {
    RE_MX_REPLY.replace_all(html, "").trim().to_string()
}

/// Sanitize untrusted Matrix `formatted_body` HTML, removing scripts, event handlers,
/// dangerous URI schemes, and disallowed tags.
pub fn sanitize_html(html: &str) -> String {
    let without_blocks = RE_DANGEROUS_BLOCKS.replace_all(html, "");
    let without_events = RE_EVENT_ATTRS.replace_all(&without_blocks, "");
    let without_js_href = RE_JS_HREF.replace_all(&without_events, "");

    RE_TAG
        .replace_all(&without_js_href, |caps: &regex::Captures| {
            let slash = &caps[1];
            let tag = caps[2].to_ascii_lowercase();
            let attrs = &caps[3];

            if !ALLOWED_TAGS.contains(&tag.as_str()) {
                return String::new();
            }
            if slash == "/" {
                return format!("</{tag}>");
            }

            let safe_attrs = filter_safe_attrs(&tag, attrs);
            if safe_attrs.is_empty() {
                format!("<{tag}>")
            } else {
                format!("<{tag} {safe_attrs}>")
            }
        })
        .to_string()
}

fn filter_safe_attrs(tag: &str, attrs: &str) -> String {
    let mut kept = Vec::new();
    match tag {
        "a" => {
            if let Some(href) = extract_attr(attrs, "href")
                && is_safe_url(&href)
            {
                kept.push(format!(r#"href="{}""#, escape_attr(&href)));
            }
        }
        "span" | "font" => {
            if tag == "span" && attrs.to_ascii_lowercase().contains("data-mx-spoiler") {
                if let Some(reason) = extract_attr(attrs, "data-mx-spoiler") {
                    kept.push(format!(r#"data-mx-spoiler="{}""#, escape_attr(&reason)));
                } else {
                    kept.push("data-mx-spoiler".to_string());
                }
            }
            if let Some(bg) = extract_attr(attrs, "data-mx-bg-color") {
                kept.push(format!(r#"data-mx-bg-color="{}""#, escape_attr(&bg)));
            }
            if let Some(fg) = extract_attr(attrs, "data-mx-color") {
                kept.push(format!(r#"data-mx-color="{}""#, escape_attr(&fg)));
            }
            if tag == "font"
                && let Some(c) = extract_attr(attrs, "color")
            {
                kept.push(format!(r#"color="{}""#, escape_attr(&c)));
            }
        }
        "code" => {
            if let Some(cls) = extract_attr(attrs, "class")
                && cls.starts_with("language-")
            {
                kept.push(format!(r#"class="{}""#, escape_attr(&cls)));
            }
        }
        _ => {}
    }
    kept.join(" ")
}

fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let needle = name.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return None;
    }
    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let boundary_ok = i == 0
                || (!bytes[i - 1].is_ascii_alphanumeric()
                    && bytes[i - 1] != b'-'
                    && bytes[i - 1] != b'_');
            if boundary_ok {
                let mut j = i + needle.len();
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'=' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        let quote = bytes[j];
                        let val_start = j + 1;
                        if let Some(rel_end) = bytes[val_start..].iter().position(|&b| b == quote) {
                            return Some(attrs[val_start..val_start + rel_end].to_string());
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn is_safe_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:")
        || lower.starts_with("matrix:")
}

fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

static RE_MENTION_USER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^A-Za-z0-9._=\-/+])(@[A-Za-z0-9._=\-/+]+:[A-Za-z0-9.\-]+(?::\d+)?)").unwrap()
});

fn is_ordered_list_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let dot_idx = trimmed.find(". ")?;
    let prefix = &trimmed[..dot_idx];
    if !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit()) {
        Some(&trimmed[dot_idx + 2..])
    } else {
        None
    }
}

fn is_unordered_list_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
}

/// Convert Ward Markdown subset into Matrix `org.matrix.custom.html` (`formatted_body`).
/// Returns `None` if the text has no Markdown formatting or mention pills.
pub fn markdown_to_matrix_html(input: &str) -> Option<String> {
    let has_mention = RE_MENTION_USER.is_match(input);
    let has_heading = input.lines().any(|l| {
        l.starts_with("# ") || l.starts_with("## ") || l.starts_with("### ")
    });
    let has_block = has_heading
        || input.lines().any(|l| {
            l.starts_with("> ")
                || l.trim_start().starts_with("```")
                || is_unordered_list_line(l).is_some()
                || is_ordered_list_line(l).is_some()
        });
    let has_inline_markers = input.contains("**")
        || input.matches('*').count() >= 2
        || input.matches('`').count() >= 2
        || input.matches("~~").count() >= 2
        || input.matches("||").count() >= 2
        || (input.contains('[') && input.contains("]("));
    if !has_mention && !has_block && !has_inline_markers {
        return None;
    }

    let mut out = String::new();
    let mut in_code_block = false;
    let mut in_ul = false;
    let mut in_ol = false;
    let lines: Vec<&str> = input.lines().collect();

    for (idx, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with("```") {
            if in_ul {
                out.push_str("</ul>");
                in_ul = false;
            }
            if in_ol {
                out.push_str("</ol>");
                in_ol = false;
            }
            if in_code_block {
                out.push_str("</code></pre>");
                in_code_block = false;
            } else {
                let lang = line.trim_start().trim_start_matches('`').trim();
                if lang.is_empty() {
                    out.push_str("<pre><code>");
                } else {
                    out.push_str(&format!(
                        r#"<pre><code class="language-{}">"#,
                        escape_attr(lang)
                    ));
                }
                in_code_block = true;
            }
            continue;
        }
        if in_code_block {
            out.push_str(&escape_html(line));
            out.push('\n');
            continue;
        }

        if let Some(item) = is_unordered_list_line(line) {
            if in_ol {
                out.push_str("</ol>");
                in_ol = false;
            }
            if !in_ul {
                out.push_str("<ul>");
                in_ul = true;
            }
            out.push_str(&format!("<li>{}</li>", format_inline(item)));
            continue;
        }

        if let Some(item) = is_ordered_list_line(line) {
            if in_ul {
                out.push_str("</ul>");
                in_ul = false;
            }
            if !in_ol {
                out.push_str("<ol>");
                in_ol = true;
            }
            out.push_str(&format!("<li>{}</li>", format_inline(item)));
            continue;
        }

        if in_ul {
            out.push_str("</ul>");
            in_ul = false;
        }
        if in_ol {
            out.push_str("</ol>");
            in_ol = false;
        }

        if let Some(q) = line.strip_prefix("> ") {
            out.push_str(&format!("<blockquote>{}</blockquote>", format_inline(q)));
        } else if let Some(h) = line.strip_prefix("### ") {
            out.push_str(&format!("<h3>{}</h3>", format_inline(h)));
        } else if let Some(h) = line.strip_prefix("## ") {
            out.push_str(&format!("<h2>{}</h2>", format_inline(h)));
        } else if let Some(h) = line.strip_prefix("# ") {
            out.push_str(&format!("<h1>{}</h1>", format_inline(h)));
        } else {
            out.push_str(&format_inline(line));
            if idx + 1 < lines.len() {
                out.push_str("<br>");
            }
        }
    }
    if in_ul {
        out.push_str("</ul>");
    }
    if in_ol {
        out.push_str("</ol>");
    }
    if in_code_block {
        out.push_str("</code></pre>");
    }
    // If no actual HTML formatting tags were produced (only plain text + optional <br>), omit formatted_body.
    let plain_escaped = lines
        .iter()
        .map(|l| escape_html(l))
        .collect::<Vec<_>>()
        .join("<br>");
    if out == plain_escaped {
        return None;
    }
    Some(out)
}

fn format_inline(line: &str) -> String {
    static RE_CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`]+)`").unwrap());
    static RE_BOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*([^*]+)\*\*").unwrap());
    static RE_ITALIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*([^*]+)\*").unwrap());
    static RE_STRIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~~([^~]+)~~").unwrap());
    static RE_SPOILER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\|\|([^|]+)\|\|").unwrap());
    static RE_LINK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").unwrap());
    static RE_PILL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)(<a\b[^>]*>.*?</a>|<code>.*?</code>)|(@[A-Za-z0-9._=\-/+]+:[A-Za-z0-9.\-]+(?::\d+)?)")
            .unwrap()
    });

    // Extract inline code spans first so Markdown/pill regexes never mangle code contents.
    let mut code_spans: Vec<String> = Vec::new();
    let mut s = RE_CODE
        .replace_all(line, |caps: &regex::Captures| {
            let idx = code_spans.len();
            code_spans.push(format!("<code>{}</code>", escape_html(&caps[1])));
            format!("\u{0000}CODE{idx}\u{0000}")
        })
        .into_owned();

    // Extract markdown links before HTML escaping so URLs with `&` aren't double-escaped.
    let mut link_spans: Vec<String> = Vec::new();
    s = RE_LINK
        .replace_all(&s, |caps: &regex::Captures| {
            let label = &caps[1];
            let url = &caps[2];
            let idx = link_spans.len();
            if is_safe_url(url) {
                link_spans.push(format!(
                    r#"<a href="{}">{}</a>"#,
                    escape_attr(url),
                    escape_html(label)
                ));
            } else {
                link_spans.push(escape_html(label));
            }
            format!("\u{0000}LINK{idx}\u{0000}")
        })
        .into_owned();

    s = escape_html(&s);
    s = RE_BOLD
        .replace_all(&s, "<strong>$1</strong>")
        .into_owned();
    s = RE_ITALIC.replace_all(&s, "<em>$1</em>").into_owned();
    s = RE_STRIKE.replace_all(&s, "<del>$1</del>").into_owned();
    s = RE_SPOILER
        .replace_all(&s, "<span data-mx-spoiler>$1</span>")
        .into_owned();

    // Restore links before pill conversion so `RE_PILL` skips existing `<a>` tags.
    for (idx, html) in link_spans.iter().enumerate() {
        s = s.replace(&format!("\u{0000}LINK{idx}\u{0000}"), html);
    }

    s = RE_PILL
        .replace_all(&s, |caps: &regex::Captures| {
            if let Some(existing) = caps.get(1) {
                existing.as_str().to_string()
            } else if let Some(mxid) = caps.get(2) {
                let m = mxid.as_str();
                format!(
                    r#"<a href="https://matrix.to/#/{}">{}</a>"#,
                    escape_attr(m),
                    m
                )
            } else {
                String::new()
            }
        })
        .into_owned();

    // Restore protected inline code spans last.
    for (idx, html) in code_spans.iter().enumerate() {
        s = s.replace(&format!("\u{0000}CODE{idx}\u{0000}"), html);
    }

    s
}

/// Extract intentional `m.mentions` (`user_ids` and `room`) from plain text and optional Matrix HTML.
pub fn extract_mentions(text: &str, formatted_body: Option<&str>) -> Mentions {
    static RE_ROOM_MENTION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:^|[^A-Za-z0-9_])@room\b").unwrap());
    static RE_MATRIX_TO_USER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"https://matrix\.to/#/(@[A-Za-z0-9._=\-/+]+:[A-Za-z0-9.\-]+(?::\d+)?)"#)
            .unwrap()
    });

    let mut seen = BTreeSet::new();
    let mut user_ids = Vec::new();
    for caps in RE_MENTION_USER.captures_iter(text) {
        let mxid = caps[1].to_string();
        if seen.insert(mxid.clone()) {
            user_ids.push(mxid);
        }
    }
    let mut room = RE_ROOM_MENTION.is_match(text);

    if let Some(html) = formatted_body {
        let stripped = strip_mx_reply(html);
        for caps in RE_MATRIX_TO_USER.captures_iter(&stripped) {
            let mxid = caps[1].to_string();
            if seen.insert(mxid.clone()) {
                user_ids.push(mxid);
            }
        }
        if RE_ROOM_MENTION.is_match(&stripped) {
            room = true;
        }
    }

    Mentions { user_ids, room }
}

/// Convert sanitized Matrix HTML into clean Ward Markdown / plain text.
pub fn matrix_html_to_markdown(html: &str) -> String {
    let clean = sanitize_html(&strip_mx_reply(html));
    let mut s = RE_SPOILER_TAG
        .replace_all(&clean, "||$1||")
        .into_owned();
    s = RE_A_TAG
        .replace_all(&s, |caps: &regex::Captures| {
            let href = &caps[1];
            let label = &caps[2];
            if href.starts_with("https://matrix.to/#/@") && label.starts_with('@') {
                label.to_string()
            } else {
                format!("[{label}]({href})")
            }
        })
        .into_owned();

    let replacements = [
        ("<pre><code>", "```\n"),
        ("</code></pre>", "\n```"),
        ("<h1>", "# "),
        ("</h1>", "\n"),
        ("<h2>", "## "),
        ("</h2>", "\n"),
        ("<h3>", "### "),
        ("</h3>", "\n"),
        ("<h4>", "#### "),
        ("</h4>", "\n"),
        ("<h5>", "##### "),
        ("</h5>", "\n"),
        ("<h6>", "###### "),
        ("</h6>", "\n"),
        ("<strong>", "**"),
        ("</strong>", "**"),
        ("<b>", "**"),
        ("</b>", "**"),
        ("<em>", "*"),
        ("</em>", "*"),
        ("<i>", "*"),
        ("</i>", "*"),
        ("<del>", "~~"),
        ("</del>", "~~"),
        ("<s>", "~~"),
        ("</s>", "~~"),
        ("<code>", "`"),
        ("</code>", "`"),
        ("<pre>", "```\n"),
        ("</pre>", "\n```"),
        ("<blockquote>", "> "),
        ("</blockquote>", "\n"),
        ("<ul>", ""),
        ("</ul>", "\n"),
        ("<ol>", ""),
        ("</ol>", "\n"),
        ("<li>", "- "),
        ("</li>", "\n"),
        ("<br>", "\n"),
        ("<br/>", "\n"),
        ("<br />", "\n"),
        ("</p>", "\n"),
    ];
    for (from, to) in replacements {
        s = s.replace(from, to);
    }

    // Strip any remaining HTML tags
    let stripped = RE_TAG.replace_all(&s, "");
    stripped
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .trim()
        .to_string()
}
