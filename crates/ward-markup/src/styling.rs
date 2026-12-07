//! XEP-0393 Message Styling parser (`*strong*`, `_emphasis_`, `~strike~`, `` `pre` ``,
//! ```` ```code blocks``` ````, and `> quotes`). Directive characters stay visible with
//! `Style::Directive` (mirrors `ward/core/markup/styling.py`).

use std::collections::{BTreeSet, HashSet};

use crate::markdown::{plain_fallback, postprocess_inlines};
use crate::tree::{Block, Document, Inlines, Run, Style, merge_runs};

const MAX_STYLING_LEN: usize = 32_768;
const MAX_QUOTE_DEPTH: usize = 32;
const MAX_SPAN_DEPTH: usize = 32;

fn style_for_marker(c: char) -> Option<Style> {
    match c {
        '*' => Some(Style::Bold),
        '_' => Some(Style::Italic),
        '~' => Some(Style::Strike),
        '`' => Some(Style::Code),
        _ => None,
    }
}

/// Parse message text using XEP-0393 Message Styling rules.
pub fn parse_styling(text: &str, nicknames: Option<&HashSet<String>>) -> Document {
    if text.trim().is_empty() {
        return Document {
            blocks: Vec::new(),
            markdown: false,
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

    if text.len() <= MAX_STYLING_LEN
        && !text.contains(['\n', '\r'])
        && !text.starts_with('>')
        && !text.starts_with("```")
        && !text.contains(['*', '_', '~', '`'])
    {
        let mut counter = 0u32;
        return Document {
            blocks: vec![Block::Paragraph(postprocess_inlines(
                vec![Run::plain(text)],
                &nicks,
                &mut counter,
            ))],
            markdown: false,
        };
    }

    if text.len() > MAX_STYLING_LEN {
        return plain_fallback(text, &nicks, false);
    }

    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut counter = 0u32;
    let blocks = parse_blocks(&lines, &nicks, &mut counter, 0);

    Document {
        blocks,
        markdown: false,
    }
}

fn parse_blocks(
    lines: &[&str],
    nicks: &HashSet<String>,
    counter: &mut u32,
    depth: usize,
) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut para: Vec<&str> = Vec::new();

    let flush = |para: &mut Vec<&str>, out: &mut Vec<Block>, counter: &mut u32| {
        if para.is_empty() {
            return;
        }
        let mut runs: Inlines = Vec::new();
        for (k, line) in para.iter().enumerate() {
            if k > 0 {
                runs.push(Run::plain("\n"));
            }
            runs.extend(spans(line, &BTreeSet::new(), 0));
        }
        out.push(Block::Paragraph(postprocess_inlines(
            merge_runs(runs),
            nicks,
            counter,
        )));
        para.clear();
    };

    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with('>') && depth < MAX_QUOTE_DEPTH {
            flush(&mut para, &mut out, counter);
            let mut quoted: Vec<&str> = Vec::new();
            while i < lines.len() && lines[i].starts_with('>') {
                let q = &lines[i][1..];
                quoted.push(q.strip_prefix(' ').unwrap_or(q));
                i += 1;
            }
            out.push(Block::Quote(parse_blocks(&quoted, nicks, counter, depth + 1)));
            continue;
        }
        if let Some(after) = line.strip_prefix("```") {
            flush(&mut para, &mut out, counter);
            let lang = after.split_whitespace().next().unwrap_or("").to_string();
            let mut body: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() && lines[i] != "```" {
                body.push(lines[i]);
                i += 1;
            }
            i += 1; // closing ``` or end of message
            out.push(Block::CodeBlock {
                text: body.join("\n"),
                language: lang,
            });
            continue;
        }
        para.push(line);
        i += 1;
    }
    flush(&mut para, &mut out, counter);

    out.into_iter()
        .filter(|b| match b {
            Block::Paragraph(inlines) => inlines.iter().any(|r| !r.text.trim().is_empty()),
            _ => true,
        })
        .collect()
}

fn can_open(s: &str, byte_idx: usize) -> bool {
    let after = &s[byte_idx + 1..];
    let Some(next_ch) = after.chars().next() else {
        return false;
    };
    if next_ch.is_whitespace() {
        return false;
    }
    if byte_idx == 0 {
        return true;
    }
    let Some(prev_ch) = s[..byte_idx].chars().next_back() else {
        return true;
    };
    prev_ch.is_whitespace() || style_for_marker(prev_ch).is_some()
}

fn find_close(s: &str, open_byte_idx: usize, marker: char) -> Option<usize> {
    let after_open = &s[open_byte_idx + 1..];
    let mut chars = after_open.char_indices();
    // Need at least 1 inner character before closer
    let _first = chars.next()?;
    for (rel_idx, ch) in chars {
        if ch == marker {
            let close_idx = open_byte_idx + 1 + rel_idx;
            let prev = s[..close_idx].chars().next_back()?;
            if !prev.is_whitespace() {
                return Some(close_idx);
            }
        }
    }
    None
}

/// Parse inline XEP-0393 styling spans, keeping directive markers visible as `Style::Directive`.
pub fn spans(s: &str, styles: &BTreeSet<Style>, depth: usize) -> Inlines {
    if depth >= MAX_SPAN_DEPTH {
        return if s.is_empty() {
            Vec::new()
        } else {
            vec![Run::styled(s, styles.clone())]
        };
    }

    let mut out: Inlines = Vec::new();
    let mut dead: HashSet<char> = HashSet::new();
    let mut i = 0usize;
    let mut last = 0usize;

    while i < s.len() {
        let ch = s[i..].chars().next().expect("valid char boundary");
        if let Some(style) = style_for_marker(ch)
            && !dead.contains(&ch)
            && can_open(s, i)
        {
            if let Some(j) = find_close(s, i, ch) {
                if i > last {
                    out.push(Run::styled(&s[last..i], styles.clone()));
                }
                let inner = &s[i + 1..j];
                let mut inner_st = styles.clone();
                inner_st.insert(style);
                let mut dir_st = styles.clone();
                dir_st.insert(Style::Directive);

                let marker_str = ch.to_string();
                out.push(Run::styled(&marker_str, dir_st.clone()));
                if ch == '`' {
                    out.push(Run::styled(inner, inner_st));
                } else {
                    out.extend(spans(inner, &inner_st, depth + 1));
                }
                out.push(Run::styled(marker_str, dir_st));

                i = j + 1;
                last = i;
                continue;
            }
            dead.insert(ch);
        }
        i += ch.len_utf8();
    }

    if last < s.len() {
        out.push(Run::styled(&s[last..], styles.clone()));
    }
    out
}
