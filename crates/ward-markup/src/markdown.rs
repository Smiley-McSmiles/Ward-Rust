//! GFM Markdown -> render tree using `pulldown-cmark`, with currency-safe inline/display
//! LaTeX math (`$...$`, `$$...$$`, `\(...\)`, `\[...\]`), `||spoilers||`, `@mentions`,
//! autolinks, and `/me` & slash directive helpers (mirrors `ward/core/markup/parse.py`).

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use regex::Regex;

use crate::tree::{
    Align, Block, Document, Inlines, ListItem, Run, Style, merge_runs,
};

pub const SAFE_SCHEMES: &[&str] = &[
    "http://",
    "https://",
    "xmpp:",
    "matrix:",
    "mailto:",
    "geo:",
    "tel:",
    "aesgcm://",
];

const TRAILING_PUNCT: &str = ".,;:!?)]}'\"";
const MAX_MARKDOWN_LEN: usize = 32_768;
const MAX_DELIM_COUNT: usize = 2_000;
const MAX_FALLBACK_BLOCKS: usize = 512;

static URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:https?://|aesgcm://|www\.)[^\s<>\"'`]+|(?:xmpp|matrix):[^\s<>\"'`]+|geo:-?\d[\d.,;=a-z-]*"#)
        .expect("valid URL regex")
});

static MENTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"@([^\s@,:;!?()\[\]{}<>\"']+)"#).expect("valid mention regex")
});

static MD_SYNTAX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[*_~`\[\]<>!&\\$\x85\u{2028}\u{2029}]").expect("valid md syntax regex")
});

/// Sanitize a URL to allowed safe schemes (`www.` upgrades to `https://`), rejecting `javascript:`, `data:`, etc.
pub fn safe_href(href: &str) -> String {
    let h = href.trim();
    let low = h.to_ascii_lowercase();
    if low.starts_with("www.") {
        return format!("https://{h}");
    }
    if SAFE_SCHEMES.iter().any(|s| low.starts_with(s)) {
        h.to_string()
    } else {
        String::new()
    }
}

/// Parse a leading `/command [args]` slash directive (e.g. `"/me waves"` -> `Some(("me", "waves"))`).
pub fn parse_slash_directive(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim_start();
    let rest = trimmed.strip_prefix('/')?;
    let mut split_at = rest.len();
    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace() {
            split_at = idx;
            break;
        }
    }
    let cmd = &rest[..split_at];
    if cmd.is_empty() || !cmd.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    let args = rest[split_at..].trim_start();
    Some((cmd, args))
}

/// Return the action body if `text` is an XMPP `/me <action>` message.
pub fn is_me_action(text: &str) -> Option<&str> {
    text.strip_prefix("/me ")
}

fn is_plain_md_line(s: &str) -> bool {
    if s.contains(['\n', '\r', '\t', '\0', '\x0b', '\x0c']) {
        return false;
    }
    let first = s.chars().next();
    let last = s.chars().next_back();
    if first.is_none_or(char::is_whitespace) || last.is_none_or(char::is_whitespace) {
        return false;
    }
    if let Some(c) = first
        && ("#>+-*_=~`|".contains(c) || c.is_ascii_digit())
    {
        return false;
    }
    !MD_SYNTAX_RE.is_match(s)
}

/// Parse message text as extended GFM Markdown (with optional `@mention` nicknames).
pub fn parse_markdown(text: &str, nicknames: Option<&HashSet<String>>) -> Document {
    if text.trim().is_empty() {
        return Document {
            blocks: Vec::new(),
            markdown: true,
        };
    }

    let nicks: HashSet<String> = if text.contains('@') {
        nicknames
            .map(|set| {
                set.iter()
                    .filter(|n| !n.is_empty())
                    .map(|n| n.to_lowercase())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        HashSet::new()
    };

    if text.len() <= MAX_MARKDOWN_LEN && is_plain_md_line(text) {
        let mut counter = 0u32;
        return Document {
            blocks: vec![Block::Paragraph(postprocess_inlines(
                vec![Run::plain(text)],
                &nicks,
                &mut counter,
            ))],
            markdown: true,
        };
    }

    let delim_count = text
        .bytes()
        .filter(|&b| matches!(b, b'[' | b']' | b'*' | b'_' | b'~'))
        .count();
    if text.len() > MAX_MARKDOWN_LEN || (text.len() > MAX_DELIM_COUNT && delim_count > MAX_DELIM_COUNT) {
        return plain_fallback(text, &nicks, true);
    }

    let sent = pick_sentinels(text);
    let (preprocessed, math_items) = extract_math(text, &sent);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(&preprocessed, opts);
    let mut blocks = convert_events_with_sent(parser, &math_items, &sent);
    let mut counter = 0u32;
    postprocess_blocks(&mut blocks, &nicks, &mut counter);

    Document {
        blocks,
        markdown: true,
    }
}

pub(crate) fn plain_fallback(text: &str, nicks: &HashSet<String>, markdown: bool) -> Document {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut parts: Vec<String> = normalized
        .split("\n\n")
        .filter(|p| !p.trim().is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if parts.is_empty() {
        return Document {
            blocks: Vec::new(),
            markdown,
        };
    }
    if parts.len() > MAX_FALLBACK_BLOCKS {
        let tail = parts.split_off(MAX_FALLBACK_BLOCKS - 1).join("\n\n");
        parts.push(tail);
    }
    let allow_spoilers = normalized.contains("||") && normalized.matches("||").count() <= 200;
    let mut counter = 0u32;
    let mut blocks = Vec::with_capacity(parts.len());

    for p in parts {
        let mut runs = vec![Run::plain(&p)];
        if allow_spoilers {
            runs = apply_spoilers(runs, &mut counter);
        }
        if p.len() <= MAX_MARKDOWN_LEN * 2 {
            runs = apply_autolinks(runs);
            if !nicks.is_empty() {
                runs = apply_mentions(runs, nicks);
            }
        }
        blocks.push(Block::Paragraph(merge_runs(runs)));
    }

    Document { blocks, markdown }
}

// ---------------------------------------------------------------------------------------------- Math Pre-Extractor

#[derive(Debug, Clone)]
enum MathEntry {
    Block(String),
    Inline(String),
}

struct SentinelPick {
    open: char,
    close: char,
}

fn pick_sentinels(text: &str) -> SentinelPick {
    // Pick unused Supplementary PUA-A codepoints so placeholders never collide with user input
    // and never trigger CommonMark emphasis/autolink/entity rules.
    const CANDIDATES: &[(char, char)] = &[
        ('\u{F0010}', '\u{F0011}'),
        ('\u{F0012}', '\u{F0013}'),
        ('\u{F0014}', '\u{F0015}'),
        ('\u{E100}', '\u{E101}'),
    ];
    for &(o, c) in CANDIDATES {
        if !text.contains(o) && !text.contains(c) {
            return SentinelPick { open: o, close: c };
        }
    }
    SentinelPick {
        open: '\u{F8FE}',
        close: '\u{F8FF}',
    }
}

fn make_token(sent: &SentinelPick, idx: usize, is_block: bool) -> String {
    let kind = if is_block { 'B' } else { 'I' };
    format!("{}{kind}{idx}{}", sent.open, sent.close)
}

fn strip_quote_prefix(line: &str, depth: usize) -> Option<&str> {
    let mut rest = line;
    for _ in 0..depth {
        let trimmed = rest.trim_start_matches(' ');
        if trimmed.len() + 3 < rest.len() {
            return None;
        }
        let after_gt = trimmed.strip_prefix('>')?;
        rest = after_gt.strip_prefix(' ').unwrap_or(after_gt);
    }
    Some(rest)
}

fn count_quote_prefix(line: &str) -> (usize, &str) {
    let mut depth = 0usize;
    let mut rest = line;
    loop {
        let trimmed = rest.trim_start_matches(' ');
        if rest.len() - trimmed.len() > 3 {
            break;
        }
        if let Some(after_gt) = trimmed.strip_prefix('>') {
            depth += 1;
            rest = after_gt.strip_prefix(' ').unwrap_or(after_gt);
        } else {
            break;
        }
    }
    (depth, rest)
}

fn fence_opener(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    if first == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_fence_closer(line: &str, fence_ch: char, min_len: usize) -> bool {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return false;
    }
    let count = trimmed.chars().take_while(|&c| c == fence_ch).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn extract_math(text: &str, sent: &SentinelPick) -> (String, Vec<MathEntry>) {
    let mut items: Vec<MathEntry> = Vec::new();
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");

    // Pass 1: Extract block math ($$...$$ and \[...\]) while skipping fenced code blocks.
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut pass1_lines: Vec<String> = Vec::with_capacity(lines.len());
    let mut li = 0usize;
    let mut in_fence: Option<(char, usize)> = None;

    while li < lines.len() {
        let raw_line = lines[li];
        let (q_depth, inner_line) = count_quote_prefix(raw_line);

        if let Some((fch, flen)) = in_fence {
            pass1_lines.push(raw_line.to_string());
            if is_fence_closer(inner_line, fch, flen) {
                in_fence = None;
            }
            li += 1;
            continue;
        }

        if let Some(opener) = fence_opener(inner_line) {
            in_fence = Some(opener);
            pass1_lines.push(raw_line.to_string());
            li += 1;
            continue;
        }

        let trimmed = inner_line.trim_start_matches(' ');
        let indent = inner_line.len() - trimmed.len();
        let opener_closer = if indent <= 3 {
            if trimmed.starts_with("$$") {
                Some(("$$", "$$"))
            } else if trimmed.starts_with("\\[") {
                Some(("\\[", "\\]"))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((opener, closer)) = opener_closer {
            let after_open = &trimmed[opener.len()..];
            // Single-line $$...$$ or \[...\]
            if let Some(end_idx) = after_open.find(closer)
                && after_open[end_idx + closer.len()..].trim().is_empty()
            {
                let content = after_open[..end_idx].trim();
                if !content.is_empty() {
                    let idx = items.len();
                    items.push(MathEntry::Block(content.to_string()));
                    let tok = make_token(sent, idx, true);
                    let q_prefix = "> ".repeat(q_depth);
                    if q_depth > 0 {
                        pass1_lines.push(q_prefix.clone());
                        pass1_lines.push(format!("{q_prefix}{tok}"));
                        pass1_lines.push(q_prefix);
                    } else {
                        pass1_lines.push(String::new());
                        pass1_lines.push(tok);
                        pass1_lines.push(String::new());
                    }
                    li += 1;
                    continue;
                }
            }

            // Multi-line block math
            let mut body_lines: Vec<String> = Vec::new();
            if !after_open.trim().is_empty() {
                body_lines.push(after_open.to_string());
            }
            let mut next_li = li + 1;
            let mut found = false;
            while next_li < lines.len() {
                let candidate = if q_depth > 0 {
                    match strip_quote_prefix(lines[next_li], q_depth) {
                        Some(s) => s,
                        None => break,
                    }
                } else {
                    lines[next_li]
                };
                if let Some(cidx) = candidate.find(closer)
                    && candidate[cidx + closer.len()..].trim().is_empty()
                {
                    let before = &candidate[..cidx];
                    if !before.trim().is_empty() {
                        body_lines.push(before.to_string());
                    }
                    found = true;
                    next_li += 1;
                    break;
                }
                body_lines.push(candidate.to_string());
                next_li += 1;
            }
            if found {
                let content = body_lines.join("\n").trim().to_string();
                if !content.is_empty() {
                    let idx = items.len();
                    items.push(MathEntry::Block(content));
                    let tok = make_token(sent, idx, true);
                    let q_prefix = "> ".repeat(q_depth);
                    if q_depth > 0 {
                        pass1_lines.push(q_prefix.clone());
                        pass1_lines.push(format!("{q_prefix}{tok}"));
                        pass1_lines.push(q_prefix);
                    } else {
                        pass1_lines.push(String::new());
                        pass1_lines.push(tok);
                        pass1_lines.push(String::new());
                    }
                    li = next_li;
                    continue;
                }
            }
        }

        pass1_lines.push(raw_line.to_string());
        li += 1;
    }

    let pass1 = pass1_lines.join("\n");

    // Pass 2: Extract inline math ($...$ and \(...\)) outside fenced code blocks and inline `code` spans.
    let mut out = String::with_capacity(pass1.len());
    let bytes = pass1.as_bytes();
    let mut i = 0usize;
    let mut line_start = true;
    let mut in_fence_p2: Option<(char, usize)> = None;

    while i < bytes.len() {
        if line_start {
            let line_end = pass1[i..].find('\n').map_or(bytes.len(), |rel| i + rel);
            let line_slice = &pass1[i..line_end];
            let (_, inner) = count_quote_prefix(line_slice);
            if let Some((fch, flen)) = in_fence_p2 {
                out.push_str(line_slice);
                if line_end < bytes.len() {
                    out.push('\n');
                    i = line_end + 1;
                } else {
                    i = line_end;
                }
                if is_fence_closer(inner, fch, flen) {
                    in_fence_p2 = None;
                }
                line_start = true;
                continue;
            }
            if let Some(opener) = fence_opener(inner) {
                in_fence_p2 = Some(opener);
                out.push_str(line_slice);
                if line_end < bytes.len() {
                    out.push('\n');
                    i = line_end + 1;
                } else {
                    i = line_end;
                }
                line_start = true;
                continue;
            }
            line_start = false;
        }

        // Inline code spans: skip matching backtick count verbatim
        if bytes[i] == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close_pos) = find_closing_backticks(&pass1, i + tick_len, tick_len) {
                let end = close_pos + tick_len;
                out.push_str(&pass1[i..end]);
                i = end;
                line_start = out.ends_with('\n');
                continue;
            } else {
                out.push_str(&pass1[i..i + tick_len]);
                i += tick_len;
                continue;
            }
        }

        // Escaped character (`\\` or `\$` or `\(` outside math)
        if bytes[i] == b'\\' {
            if pass1[i..].starts_with("\\(")
                && let Some(rel_end) = pass1[i + 2..].find("\\)")
            {
                let content_raw = &pass1[i + 2..i + 2 + rel_end];
                let content = content_raw.trim();
                if !content.is_empty() && !content_raw.contains("\n\n") {
                    let idx = items.len();
                    items.push(MathEntry::Inline(content.to_string()));
                    out.push_str(&make_token(sent, idx, false));
                    i = i + 2 + rel_end + 2;
                    continue;
                }
            }
            // Consume backslash + escaped char (unless newline)
            out.push('\\');
            i += 1;
            if i < bytes.len() && bytes[i] != b'\n' {
                let ch = pass1[i..].chars().next().expect("valid char");
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }

        // Currency-safe inline `$...$`
        if bytes[i] == b'$' {
            if let Some((end_idx, content)) = match_inline_dollar(&pass1, i) {
                let idx = items.len();
                items.push(MathEntry::Inline(content));
                out.push_str(&make_token(sent, idx, false));
                i = end_idx;
                continue;
            }
            out.push('$');
            i += 1;
            continue;
        }

        let ch = pass1[i..].chars().next().expect("valid char");
        out.push(ch);
        i += ch.len_utf8();
        if ch == '\n' {
            line_start = true;
        }
    }

    (out, items)
}

fn find_closing_backticks(s: &str, start: usize, tick_len: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == tick_len {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn match_inline_dollar(s: &str, pos: usize) -> Option<(usize, String)> {
    let bytes = s.as_bytes();
    // Cannot be `$$`
    if pos + 1 >= bytes.len() || bytes[pos + 1] == b'$' {
        return None;
    }
    // Opening `$` cannot be followed by whitespace
    let next_ch = s[pos + 1..].chars().next()?;
    if next_ch.is_whitespace() {
        return None;
    }

    let mut i = pos + 1;
    while i < bytes.len() {
        let ch = s[i..].chars().next()?;
        if ch == '\\' {
            i += 1;
            if i < bytes.len() {
                let esc = s[i..].chars().next()?;
                i += esc.len_utf8();
            }
            continue;
        }
        if ch == '\n' && s[i + 1..].starts_with('\n') {
            return None;
        }
        if ch == '$' {
            if i == pos + 1 {
                return None;
            }
            let prev_ch = s[..i].chars().next_back()?;
            if prev_ch.is_whitespace() {
                return None;
            }
            if let Some(after) = s[i + 1..].chars().next()
                && after.is_ascii_digit()
            {
                return None;
            }
            let content = &s[pos + 1..i];
            if content.trim().is_empty() {
                return None;
            }
            return Some((i + 1, content.to_string()));
        }
        i += ch.len_utf8();
    }
    None
}

fn expand_text_with_math(
    text: &str,
    cur_styles: &BTreeSet<Style>,
    cur_href: &str,
    math_items: &[MathEntry],
    sent: &SentinelPick,
) -> Vec<ExpandedPiece> {
    if math_items.is_empty() || !text.contains(sent.open) {
        return vec![ExpandedPiece::Run(make_run(text.to_string(), cur_styles, cur_href))];
    }

    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < text.len() {
        let Some(rel_start) = text[pos..].find(sent.open) else {
            out.push(ExpandedPiece::Run(make_run(
                text[pos..].to_string(),
                cur_styles,
                cur_href,
            )));
            break;
        };
        let start = pos + rel_start;
        if start > pos {
            out.push(ExpandedPiece::Run(make_run(
                text[pos..start].to_string(),
                cur_styles,
                cur_href,
            )));
        }
        let after_open = start + sent.open.len_utf8();
        if let Some(rel_end) = text[after_open..].find(sent.close) {
            let token_inner = &text[after_open..after_open + rel_end];
            if let Some(idx_str) = token_inner.strip_prefix('B')
                && let Ok(idx) = idx_str.parse::<usize>()
                && let Some(MathEntry::Block(expr)) = math_items.get(idx)
            {
                out.push(ExpandedPiece::BlockMath(expr.clone()));
                pos = after_open + rel_end + sent.close.len_utf8();
                continue;
            }
            if let Some(idx_str) = token_inner.strip_prefix('I')
                && let Ok(idx) = idx_str.parse::<usize>()
                && let Some(MathEntry::Inline(expr)) = math_items.get(idx)
            {
                let mut st = cur_styles.clone();
                st.insert(Style::Math);
                out.push(ExpandedPiece::Run(make_run(expr.clone(), &st, cur_href)));
                pos = after_open + rel_end + sent.close.len_utf8();
                continue;
            }
        }
        // Not a valid token; emit sentinel char literally
        out.push(ExpandedPiece::Run(make_run(
            sent.open.to_string(),
            cur_styles,
            cur_href,
        )));
        pos = after_open;
    }
    out
}

enum ExpandedPiece {
    Run(Run),
    BlockMath(String),
}

fn make_run(text: String, styles: &BTreeSet<Style>, href: &str) -> Run {
    let mut st = styles.clone();
    if !href.is_empty() {
        st.insert(Style::Link);
    }
    Run {
        text,
        styles: st,
        href: href.to_string(),
        spoiler_id: 0,
    }
}

// ---------------------------------------------------------------------------------------------- Event -> Block AST

enum Container {
    Root(Vec<Block>),
    Quote(Vec<Block>),
    List {
        ordered: bool,
        start: u32,
        items: Vec<ListItem>,
    },
    Item {
        children: Vec<Block>,
        checked: Option<bool>,
    },
    Table {
        header: Vec<Inlines>,
        rows: Vec<Vec<Inlines>>,
        align: Vec<Align>,
        in_head: bool,
        cur_row: Vec<Inlines>,
    },
}

#[derive(Debug, Clone)]
enum InlineTarget {
    Paragraph,
    Heading,
    TableCell,
    CodeBlock { fenced: bool, language: String, text: String },
}

fn map_align(a: Alignment) -> Align {
    match a {
        Alignment::None => Align::None,
        Alignment::Left => Align::Left,
        Alignment::Center => Align::Center,
        Alignment::Right => Align::Right,
    }
}

fn convert_events_with_sent<'a>(
    parser: Parser<'a>,
    math_items: &[MathEntry],
    sent: &SentinelPick,
) -> Vec<Block> {
    let mut stack: Vec<Container> = vec![Container::Root(Vec::new())];
    let mut active_inline: Option<InlineTarget> = None;
    let mut pieces: Vec<ExpandedPiece> = Vec::new();
    let mut styles: BTreeSet<Style> = BTreeSet::new();
    let mut href_stack: Vec<String> = Vec::new();
    let mut image_stack: Vec<(String, String)> = Vec::new();

    let push_block = |stack: &mut Vec<Container>, block: Block| {
        match stack.last_mut() {
            Some(Container::Root(v)) | Some(Container::Quote(v)) => v.push(block),
            Some(Container::Item { children, .. }) => children.push(block),
            _ => {}
        }
    };

    let flush_loose_item_pieces = |pieces: &mut Vec<ExpandedPiece>, stack: &mut Vec<Container>| {
        if !pieces.is_empty() && matches!(stack.last(), Some(Container::Item { .. })) {
            let taken = std::mem::take(pieces);
            flush_paragraph_pieces(taken, stack);
        }
    };

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    flush_loose_item_pieces(&mut pieces, &mut stack);
                    active_inline = Some(InlineTarget::Paragraph);
                    pieces.clear();
                }
                Tag::Heading { .. } => {
                    flush_loose_item_pieces(&mut pieces, &mut stack);
                    active_inline = Some(InlineTarget::Heading);
                    pieces.clear();
                }
                Tag::BlockQuote(_) => {
                    flush_loose_item_pieces(&mut pieces, &mut stack);
                    stack.push(Container::Quote(Vec::new()));
                }
                Tag::CodeBlock(kind) => {
                    flush_loose_item_pieces(&mut pieces, &mut stack);
                    let (fenced, language) = match kind {
                        CodeBlockKind::Indented => (false, String::new()),
                        CodeBlockKind::Fenced(info) => {
                            let lang = info
                                .split_whitespace()
                                .next()
                                .unwrap_or("")
                                .to_string();
                            (true, lang)
                        }
                    };
                    active_inline = Some(InlineTarget::CodeBlock {
                        fenced,
                        language,
                        text: String::new(),
                    });
                }
                Tag::List(start_opt) => {
                    flush_loose_item_pieces(&mut pieces, &mut stack);
                    stack.push(Container::List {
                        ordered: start_opt.is_some(),
                        start: start_opt.unwrap_or(1) as u32,
                        items: Vec::new(),
                    });
                }
                Tag::Item => {
                    stack.push(Container::Item {
                        children: Vec::new(),
                        checked: None,
                    });
                }
                Tag::Table(aligns) => {
                    flush_loose_item_pieces(&mut pieces, &mut stack);
                    stack.push(Container::Table {
                        header: Vec::new(),
                        rows: Vec::new(),
                        align: aligns.into_iter().map(map_align).collect(),
                        in_head: false,
                        cur_row: Vec::new(),
                    });
                }
                Tag::TableHead => {
                    if let Some(Container::Table { in_head, cur_row, .. }) = stack.last_mut() {
                        *in_head = true;
                        cur_row.clear();
                    }
                }
                Tag::TableRow => {
                    if let Some(Container::Table { cur_row, .. }) = stack.last_mut() {
                        cur_row.clear();
                    }
                }
                Tag::TableCell => {
                    active_inline = Some(InlineTarget::TableCell);
                    pieces.clear();
                }
                Tag::Strong => {
                    styles.insert(Style::Bold);
                }
                Tag::Emphasis => {
                    styles.insert(Style::Italic);
                }
                Tag::Strikethrough => {
                    styles.insert(Style::Strike);
                }
                Tag::Link { dest_url, .. } => {
                    href_stack.push(safe_href(&dest_url));
                }
                Tag::Image { dest_url, .. } => {
                    image_stack.push((safe_href(&dest_url), String::new()));
                }
                Tag::HtmlBlock
                | Tag::FootnoteDefinition(_)
                | Tag::DefinitionList
                | Tag::DefinitionListTitle
                | Tag::DefinitionListDefinition
                | Tag::Superscript
                | Tag::Subscript
                | Tag::MetadataBlock(_) => {}
            },

            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => {
                    if matches!(active_inline, Some(InlineTarget::Paragraph)) {
                        active_inline = None;
                        let taken = std::mem::take(&mut pieces);
                        flush_paragraph_pieces(taken, &mut stack);
                    }
                }
                TagEnd::Heading(level) => {
                    if matches!(active_inline, Some(InlineTarget::Heading)) {
                        active_inline = None;
                        let runs = pieces_to_runs(std::mem::take(&mut pieces));
                        push_block(
                            &mut stack,
                            Block::Heading {
                                level: level as u8,
                                inlines: merge_runs(runs),
                            },
                        );
                    }
                }
                TagEnd::BlockQuote(_) => {
                    if let Some(Container::Quote(children)) = stack.pop() {
                        push_block(&mut stack, Block::Quote(children));
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(InlineTarget::CodeBlock {
                        fenced,
                        language,
                        mut text,
                    }) = active_inline.take()
                    {
                        if text.ends_with('\n') {
                            text.pop();
                        }
                        if fenced {
                            push_block(&mut stack, Block::CodeBlock { text, language });
                        } else {
                            // Indented code blocks are disabled in Ward; treat as plain paragraph
                            let cur_href = href_stack.last().map(String::as_str).unwrap_or("");
                            let expanded =
                                expand_text_with_math(&text, &styles, cur_href, math_items, sent);
                            flush_paragraph_pieces(expanded, &mut stack);
                        }
                    }
                }
                TagEnd::List(_) => {
                    if let Some(Container::List {
                        ordered,
                        start,
                        items,
                    }) = stack.pop()
                    {
                        push_block(
                            &mut stack,
                            Block::List {
                                ordered,
                                start,
                                items,
                            },
                        );
                    }
                }
                TagEnd::Item => {
                    flush_loose_item_pieces(&mut pieces, &mut stack);
                    if let Some(Container::Item { children, checked }) = stack.pop()
                        && let Some(Container::List { items, .. }) = stack.last_mut()
                    {
                        items.push(ListItem { children, checked });
                    }
                }
                TagEnd::TableHead => {
                    if let Some(Container::Table {
                        header,
                        in_head,
                        cur_row,
                        ..
                    }) = stack.last_mut()
                    {
                        *header = std::mem::take(cur_row);
                        *in_head = false;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(Container::Table { rows, cur_row, .. }) = stack.last_mut() {
                        rows.push(std::mem::take(cur_row));
                    }
                }
                TagEnd::TableCell => {
                    if matches!(active_inline, Some(InlineTarget::TableCell)) {
                        active_inline = None;
                        let runs = merge_runs(pieces_to_runs(std::mem::take(&mut pieces)));
                        if let Some(Container::Table { cur_row, .. }) = stack.last_mut() {
                            cur_row.push(runs);
                        }
                    }
                }
                TagEnd::Table => {
                    if let Some(Container::Table {
                        header,
                        rows,
                        align,
                        ..
                    }) = stack.pop()
                    {
                        push_block(
                            &mut stack,
                            Block::Table {
                                header,
                                rows,
                                align,
                            },
                        );
                    }
                }
                TagEnd::Strong => {
                    styles.remove(&Style::Bold);
                }
                TagEnd::Emphasis => {
                    styles.remove(&Style::Italic);
                }
                TagEnd::Strikethrough => {
                    styles.remove(&Style::Strike);
                }
                TagEnd::Link => {
                    href_stack.pop();
                }
                TagEnd::Image => {
                    if let Some((src, alt)) = image_stack.pop() {
                        let label = if alt.is_empty() { src.clone() } else { alt };
                        pieces.push(ExpandedPiece::Run(make_run(label, &styles, &src)));
                    }
                }
                _ => {}
            },

            Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => {
                if let Some((_, alt)) = image_stack.last_mut() {
                    alt.push_str(&t);
                    continue;
                }
                if let Some(InlineTarget::CodeBlock { text, .. }) = active_inline.as_mut() {
                    text.push_str(&t);
                    continue;
                }
                let cur_href = href_stack.last().map(String::as_str).unwrap_or("");
                let exp = expand_text_with_math(&t, &styles, cur_href, math_items, sent);
                pieces.extend(exp);
            }

            Event::Code(c) => {
                if let Some((_, alt)) = image_stack.last_mut() {
                    alt.push_str(&c);
                    continue;
                }
                let cur_href = href_stack.last().map(String::as_str).unwrap_or("");
                let mut st = styles.clone();
                st.insert(Style::Code);
                let run = make_run(c.into_string(), &st, cur_href);
                pieces.push(ExpandedPiece::Run(run));
            }

            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, alt)) = image_stack.last_mut() {
                    alt.push(' ');
                    continue;
                }
                let cur_href = href_stack.last().map(String::as_str).unwrap_or("");
                let run = make_run("\n".to_string(), &styles, cur_href);
                pieces.push(ExpandedPiece::Run(run));
            }

            Event::Rule => {
                flush_loose_item_pieces(&mut pieces, &mut stack);
                push_block(&mut stack, Block::Rule);
            }

            Event::TaskListMarker(checked) => {
                for frame in stack.iter_mut().rev() {
                    if let Container::Item { checked: c, .. } = frame {
                        *c = Some(checked);
                        break;
                    }
                }
            }

            Event::InlineMath(m) => {
                let cur_href = href_stack.last().map(String::as_str).unwrap_or("");
                let mut st = styles.clone();
                st.insert(Style::Math);
                pieces.push(ExpandedPiece::Run(make_run(m.into_string(), &st, cur_href)));
            }

            Event::DisplayMath(m) => {
                push_block(
                    &mut stack,
                    Block::MathBlock {
                        text: m.into_string(),
                    },
                );
            }

            Event::FootnoteReference(r) => {
                let cur_href = href_stack.last().map(String::as_str).unwrap_or("");
                pieces.push(ExpandedPiece::Run(make_run(format!("[^{r}]"), &styles, cur_href)));
            }
        }
    }

    match stack.into_iter().next() {
        Some(Container::Root(blocks)) => blocks,
        _ => Vec::new(),
    }
}

fn pieces_to_runs(pieces: Vec<ExpandedPiece>) -> Inlines {
    pieces
        .into_iter()
        .map(|p| match p {
            ExpandedPiece::Run(r) => r,
            ExpandedPiece::BlockMath(expr) => {
                let mut st = BTreeSet::new();
                st.insert(Style::Math);
                Run::styled(expr, st)
            }
        })
        .collect()
}

fn flush_paragraph_pieces(pieces: Vec<ExpandedPiece>, stack: &mut Vec<Container>) {
    let mut cur_runs: Inlines = Vec::new();
    let push_block = |stack: &mut Vec<Container>, block: Block| {
        match stack.last_mut() {
            Some(Container::Root(v)) | Some(Container::Quote(v)) => v.push(block),
            Some(Container::Item { children, .. }) => children.push(block),
            _ => {}
        }
    };

    for p in pieces {
        match p {
            ExpandedPiece::Run(r) => cur_runs.push(r),
            ExpandedPiece::BlockMath(expr) => {
                let merged = merge_runs(std::mem::take(&mut cur_runs));
                if merged.iter().any(|r| !r.text.trim().is_empty()) {
                    push_block(stack, Block::Paragraph(merged));
                }
                push_block(stack, Block::MathBlock { text: expr });
            }
        }
    }

    let merged = merge_runs(cur_runs);
    if !merged.is_empty() && merged.iter().any(|r| !r.text.is_empty()) {
        push_block(stack, Block::Paragraph(merged));
    }
}

// ---------------------------------------------------------------------------------------------- Post-processing

fn postprocess_blocks(blocks: &mut [Block], nicks: &HashSet<String>, counter: &mut u32) {
    for b in blocks {
        match b {
            Block::Paragraph(inlines) | Block::Heading { inlines, .. } => {
                let taken = std::mem::take(inlines);
                *inlines = postprocess_inlines(taken, nicks, counter);
            }
            Block::Quote(children) => postprocess_blocks(children, nicks, counter),
            Block::List { items, .. } => {
                for it in items {
                    postprocess_blocks(&mut it.children, nicks, counter);
                }
            }
            Block::Table { header, rows, .. } => {
                for cell in header {
                    let taken = std::mem::take(cell);
                    *cell = postprocess_inlines(taken, nicks, counter);
                }
                for row in rows {
                    for cell in row {
                        let taken = std::mem::take(cell);
                        *cell = postprocess_inlines(taken, nicks, counter);
                    }
                }
            }
            Block::CodeBlock { .. } | Block::MathBlock { .. } | Block::Rule => {}
        }
    }
}

pub(crate) fn postprocess_inlines(
    runs: Inlines,
    nicks: &HashSet<String>,
    counter: &mut u32,
) -> Inlines {
    let mut runs = apply_spoilers(runs, counter);
    runs = apply_autolinks(runs);
    if !nicks.is_empty() {
        runs = apply_mentions(runs, nicks);
    }
    merge_runs(runs)
}

fn apply_spoilers(runs: Inlines, counter: &mut u32) -> Inlines {
    let mut total = 0usize;
    for r in &runs {
        if !r.styles.contains(&Style::Code)
            && !r.styles.contains(&Style::Math)
            && r.text.contains("||")
        {
            total += r.text.matches("||").count();
        }
    }
    let usable = total - (total % 2);
    if usable == 0 {
        return runs;
    }

    let mut out = Vec::with_capacity(runs.len());
    let mut seen = 0usize;
    let mut active = 0u32;

    for r in runs {
        if r.styles.contains(&Style::Code)
            || r.styles.contains(&Style::Math)
            || !r.text.contains("||")
        {
            if active != 0 {
                let mut st = r.styles;
                st.insert(Style::Spoiler);
                out.push(Run {
                    text: r.text,
                    styles: st,
                    href: r.href,
                    spoiler_id: active,
                });
            } else {
                out.push(r);
            }
            continue;
        }

        let parts: Vec<&str> = r.text.split("||").collect();
        for (k, part) in parts.into_iter().enumerate() {
            if k > 0 {
                seen += 1;
                if seen <= usable {
                    if active != 0 {
                        active = 0;
                    } else {
                        *counter += 1;
                        active = *counter;
                    }
                } else {
                    out.push(Run {
                        text: "||".to_string(),
                        styles: r.styles.clone(),
                        href: r.href.clone(),
                        spoiler_id: 0,
                    });
                }
            }
            if !part.is_empty() {
                let mut st = r.styles.clone();
                if active != 0 {
                    st.insert(Style::Spoiler);
                }
                out.push(Run {
                    text: part.to_string(),
                    styles: st,
                    href: r.href.clone(),
                    spoiler_id: active,
                });
            }
        }
    }
    out
}

fn apply_autolinks(runs: Inlines) -> Inlines {
    let mut out = Vec::with_capacity(runs.len());
    for r in runs {
        if !r.href.is_empty()
            || r.styles.contains(&Style::Code)
            || r.styles.contains(&Style::Math)
            || (!r.text.contains(':') && !r.text.contains('.'))
        {
            out.push(r);
            continue;
        }

        let mut pos = 0usize;
        for m in URL_RE.find_iter(&r.text) {
            // Check boundary: `(?<![\w@/])`
            if m.start() > 0 {
                let prev = r.text[..m.start()].chars().next_back().unwrap_or(' ');
                if prev.is_alphanumeric() || prev == '_' || prev == '@' || prev == '/' {
                    continue;
                }
            }

            let mut url = m.as_str();
            while let Some(last_ch) = url.chars().next_back() {
                if !TRAILING_PUNCT.contains(last_ch) {
                    break;
                }
                if last_ch == ')'
                    && url.bytes().filter(|&b| b == b'(').count()
                        >= url.bytes().filter(|&b| b == b')').count()
                {
                    break;
                }
                url = &url[..url.len() - last_ch.len_utf8()];
            }
            if url.is_empty() {
                continue;
            }
            let href = safe_href(url);
            if href.is_empty() {
                continue;
            }
            let start = m.start();
            let end = start + url.len();
            if start > pos {
                out.push(Run {
                    text: r.text[pos..start].to_string(),
                    styles: r.styles.clone(),
                    href: String::new(),
                    spoiler_id: r.spoiler_id,
                });
            }
            let mut st = r.styles.clone();
            st.insert(Style::Link);
            out.push(Run {
                text: url.to_string(),
                styles: st,
                href,
                spoiler_id: r.spoiler_id,
            });
            pos = end;
        }

        if pos == 0 {
            out.push(r);
        } else if pos < r.text.len() {
            out.push(Run {
                text: r.text[pos..].to_string(),
                styles: r.styles,
                href: String::new(),
                spoiler_id: r.spoiler_id,
            });
        }
    }
    out
}

fn apply_mentions(runs: Inlines, nicks: &HashSet<String>) -> Inlines {
    let mut out = Vec::with_capacity(runs.len());
    for r in runs {
        if !r.href.is_empty() || r.styles.contains(&Style::Code) || !r.text.contains('@') {
            out.push(r);
            continue;
        }
        let mut pos = 0usize;
        for cap in MENTION_RE.captures_iter(&r.text) {
            let full = cap.get(0).expect("group 0");
            let inner = cap.get(1).expect("group 1");
            if full.start() > 0 {
                let prev = r.text[..full.start()].chars().next_back().unwrap_or(' ');
                if prev.is_alphanumeric() || prev == '_' || prev == '@' {
                    continue;
                }
            }
            let name = inner.as_str().trim_end_matches('.');
            if name.is_empty() || !nicks.contains(&name.to_lowercase()) {
                continue;
            }
            let start = full.start();
            let end = inner.start() + name.len();
            if start > pos {
                out.push(Run {
                    text: r.text[pos..start].to_string(),
                    styles: r.styles.clone(),
                    href: String::new(),
                    spoiler_id: r.spoiler_id,
                });
            }
            let mut st = r.styles.clone();
            st.insert(Style::Mention);
            out.push(Run {
                text: r.text[start..end].to_string(),
                styles: st,
                href: String::new(),
                spoiler_id: r.spoiler_id,
            });
            pos = end;
        }

        if pos == 0 {
            out.push(r);
        } else if pos < r.text.len() {
            out.push(Run {
                text: r.text[pos..].to_string(),
                styles: r.styles,
                href: String::new(),
                spoiler_id: r.spoiler_id,
            });
        }
    }
    out
}
