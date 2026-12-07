//! Render markup `Document` trees as plain text (notifications, previews, FTS5 indexing)
//! and as HTML (chat export). Spoilers are masked in previews (mirrors `ward/core/markup/plain.py`).

use std::collections::HashSet;

use crate::latex::render_latex_unicode;
use crate::markdown::parse_markdown;
use crate::styling::parse_styling;
use crate::tree::{Block, Document, Run, Style};

pub const SPOILER_MASK: &str = "▒▒▒";

pub fn inlines_text(runs: &[Run], hide_spoilers: bool) -> String {
    let mut out = String::new();
    let mut last_spoiler = 0u32;
    for r in runs {
        if r.styles.contains(&Style::Spoiler) && hide_spoilers {
            if r.spoiler_id != last_spoiler || r.spoiler_id == 0 {
                out.push_str(SPOILER_MASK);
            }
            last_spoiler = r.spoiler_id;
            continue;
        }
        last_spoiler = 0;
        if r.styles.contains(&Style::Math) {
            out.push_str(&render_latex_unicode(&r.text));
        } else {
            out.push_str(&r.text);
        }
    }
    out
}

/// Strip markup to plain text (keeping spoilers unmasked).
pub fn to_plain(doc: &Document) -> String {
    to_plain_masked(doc, false)
}

/// Strip markup to plain text, optionally masking `||spoilers||`.
pub fn to_plain_masked(doc: &Document, hide_spoilers: bool) -> String {
    blocks_plain(&doc.blocks, hide_spoilers)
        .join("\n")
        .trim_matches('\n')
        .to_string()
}

fn blocks_plain(blocks: &[Block], hide: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for b in blocks {
        match b {
            Block::Paragraph(inlines) | Block::Heading { inlines, .. } => {
                for line in inlines_text(inlines, hide).split('\n') {
                    lines.push(line.to_string());
                }
            }
            Block::CodeBlock { text, .. } => {
                for line in text.split('\n') {
                    lines.push(line.to_string());
                }
            }
            Block::MathBlock { text } => {
                for line in render_latex_unicode(text).split('\n') {
                    lines.push(line.to_string());
                }
            }
            Block::Quote(children) => {
                for x in blocks_plain(children, hide) {
                    if x.is_empty() {
                        lines.push(">".to_string());
                    } else {
                        lines.push(format!("> {x}"));
                    }
                }
            }
            Block::List {
                ordered,
                start,
                items,
            } => {
                for (k, it) in items.iter().enumerate() {
                    let bullet = match it.checked {
                        Some(true) => "☑ ".to_string(),
                        Some(false) => "☐ ".to_string(),
                        None if *ordered => format!("{}. ", start + k as u32),
                        None => "• ".to_string(),
                    };
                    let mut sub = blocks_plain(&it.children, hide);
                    if sub.is_empty() {
                        sub.push(String::new());
                    }
                    lines.push(format!("{bullet}{}", sub[0]));
                    for rest in &sub[1..] {
                        lines.push(format!("   {rest}"));
                    }
                }
            }
            Block::Table { header, rows, .. } => {
                if !header.is_empty() {
                    let row_s: Vec<String> = header
                        .iter()
                        .map(|c| inlines_text(c, hide))
                        .collect();
                    lines.push(row_s.join(" | "));
                }
                for row in rows {
                    let row_s: Vec<String> = row
                        .iter()
                        .map(|c| inlines_text(c, hide))
                        .collect();
                    lines.push(row_s.join(" | "));
                }
            }
            Block::Rule => lines.push("———".to_string()),
        }
    }
    lines
}

/// One-line preview for chat list and notifications (masks spoilers).
pub fn preview(doc: &Document, limit: usize) -> String {
    let plain = to_plain_masked(doc, true);
    let collapsed: Vec<&str> = plain
        .split('\n')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let text = collapsed.join(" ");
    if limit == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= limit {
        text
    } else {
        let trunc: String = text.chars().take(limit.saturating_sub(1)).collect();
        format!("{trunc}…")
    }
}

pub fn preview_text(
    text: &str,
    is_markdown: bool,
    limit: usize,
    nicknames: Option<&HashSet<String>>,
    markdown_from_others: bool,
) -> String {
    let use_md = is_markdown || markdown_from_others;
    let slice = if text.len() > 4096 && !text.contains("||") {
        let cap = (limit * 16).max(4096).min(text.len());
        let mut end = cap;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    } else {
        text
    };
    let doc = if use_md {
        parse_markdown(slice, nicknames)
    } else {
        parse_styling(slice, nicknames)
    };
    preview(&doc, limit)
}

// ------------------------------------------------------------------------------------------------- HTML export

fn escape_html(s: &str, escape_quotes: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if escape_quotes => out.push_str("&quot;"),
            '\'' if escape_quotes => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn inlines_html(runs: &[Run]) -> String {
    let mut out = String::new();
    for r in runs {
        let mut t = if r.styles.contains(&Style::Math) {
            escape_html(&render_latex_unicode(&r.text), false)
        } else {
            escape_html(&r.text, false).replace('\n', "<br>")
        };
        if r.styles.contains(&Style::Code) {
            t = format!("<code>{t}</code>");
        }
        if r.styles.contains(&Style::Math) {
            t = format!("<span class=\"math\">{t}</span>");
        }
        if r.styles.contains(&Style::Bold) {
            t = format!("<strong>{t}</strong>");
        }
        if r.styles.contains(&Style::Italic) {
            t = format!("<em>{t}</em>");
        }
        if r.styles.contains(&Style::Strike) {
            t = format!("<del>{t}</del>");
        }
        if r.styles.contains(&Style::Spoiler) {
            t = format!("<span class=\"spoiler\">{t}</span>");
        }
        if r.styles.contains(&Style::Mention) {
            t = format!("<span class=\"mention\">{t}</span>");
        }
        if r.styles.contains(&Style::Link) && !r.href.is_empty() {
            t = format!(
                "<a href=\"{}\" rel=\"noreferrer noopener\">{t}</a>",
                escape_html(&r.href, true)
            );
        }
        out.push_str(&t);
    }
    out
}

/// Export a `Document` as safe sanitized HTML.
pub fn to_html(doc: &Document) -> String {
    blocks_html(&doc.blocks).join("\n")
}

fn blocks_html(blocks: &[Block]) -> Vec<String> {
    let mut out = Vec::with_capacity(blocks.len());
    for b in blocks {
        match b {
            Block::Paragraph(inlines) => {
                out.push(format!("<p>{}</p>", inlines_html(inlines)));
            }
            Block::Heading { level, inlines } => {
                let lvl = (*level + 2).clamp(3, 6);
                out.push(format!("<h{lvl}>{}</h{lvl}>", inlines_html(inlines)));
            }
            Block::CodeBlock { text, language } => {
                let escaped = escape_html(text, false);
                if language.is_empty() {
                    out.push(format!("<pre><code>{escaped}</code></pre>"));
                } else {
                    out.push(format!(
                        "<pre><code class=\"language-{}\">{escaped}</code></pre>",
                        escape_html(language, true)
                    ));
                }
            }
            Block::MathBlock { text } => {
                let uni = escape_html(&render_latex_unicode(text), false);
                out.push(format!("<div class=\"math-block\">{uni}</div>"));
            }
            Block::Quote(children) => {
                out.push(format!("<blockquote>{}</blockquote>", blocks_html(children).join("")));
            }
            Block::List {
                ordered,
                start,
                items,
            } => {
                let tag = if *ordered { "ol" } else { "ul" };
                let open_tag = if *ordered && *start != 1 {
                    format!("<ol start=\"{start}\">")
                } else {
                    format!("<{tag}>")
                };
                let mut items_html = String::new();
                for it in items {
                    let prefix = match it.checked {
                        Some(true) => "☑ ",
                        Some(false) => "☐ ",
                        None => "",
                    };
                    items_html.push_str(&format!(
                        "<li>{prefix}{}</li>",
                        blocks_html(&it.children).join("")
                    ));
                }
                out.push(format!("{open_tag}{items_html}</{tag}>"));
            }
            Block::Table { header, rows, .. } => {
                let head: String = header
                    .iter()
                    .map(|c| format!("<th>{}</th>", inlines_html(c)))
                    .collect();
                let body: String = rows
                    .iter()
                    .map(|row| {
                        let cells: String = row
                            .iter()
                            .map(|c| format!("<td>{}</td>", inlines_html(c)))
                            .collect();
                        format!("<tr>{cells}</tr>")
                    })
                    .collect();
                out.push(format!(
                    "<table><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table>"
                ));
            }
            Block::Rule => out.push("<hr>".to_string()),
        }
    }
    out
}
