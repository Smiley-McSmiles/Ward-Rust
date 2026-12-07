//! Markup render tree AST: independent of input format (Markdown or XEP-0393)
//! and output target (GTK/Pango, plain text, HTML).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Style {
    Bold,
    Italic,
    Strike,
    Code,
    Math,
    Spoiler,
    Link,
    Mention,
    Directive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub text: String,
    pub styles: BTreeSet<Style>,
    pub href: String,
    pub spoiler_id: u32,
}

impl Run {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            styles: BTreeSet::new(),
            href: String::new(),
            spoiler_id: 0,
        }
    }

    pub fn styled(text: impl Into<String>, styles: BTreeSet<Style>) -> Self {
        Self {
            text: text.into(),
            styles,
            href: String::new(),
            spoiler_id: 0,
        }
    }

    pub fn with_style(&self, style: Style) -> Self {
        let mut next = self.clone();
        next.styles.insert(style);
        next
    }
}

pub type Inlines = Vec<Run>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Align {
    None,
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListItem {
    pub children: Vec<Block>,
    pub checked: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Block {
    Paragraph(Inlines),
    Heading {
        level: u8,
        inlines: Inlines,
    },
    CodeBlock {
        text: String,
        language: String,
    },
    MathBlock {
        text: String,
    },
    Quote(Vec<Block>),
    List {
        ordered: bool,
        start: u32,
        items: Vec<ListItem>,
    },
    Table {
        header: Vec<Inlines>,
        rows: Vec<Vec<Inlines>>,
        align: Vec<Align>,
    },
    Rule,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    pub blocks: Vec<Block>,
    pub markdown: bool,
}

impl Document {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

/// Join neighboring runs with identical styles, href, and spoiler_id, dropping empty runs.
pub fn merge_runs(runs: Inlines) -> Inlines {
    let mut out: Inlines = Vec::with_capacity(runs.len());
    for r in runs {
        if r.text.is_empty() {
            continue;
        }
        if let Some(prev) = out.last_mut()
            && prev.styles == r.styles
            && prev.href == r.href
            && prev.spoiler_id == r.spoiler_id
        {
            prev.text.push_str(&r.text);
        } else {
            out.push(r);
        }
    }
    out
}

/// Concatenate the text of all runs in `runs`.
pub fn inline_text(runs: &[Run]) -> String {
    let mut out = String::new();
    for r in runs {
        out.push_str(&r.text);
    }
    out
}

/// Collect every unique link target (`href`) in document order.
pub fn links(doc: &Document) -> Vec<String> {
    use std::collections::HashSet;

    fn walk_inlines(runs: &[Run], seen: &mut HashSet<String>, out: &mut Vec<String>) {
        for r in runs {
            if !r.href.is_empty() && seen.insert(r.href.clone()) {
                out.push(r.href.clone());
            }
        }
    }

    fn walk_blocks(blocks: &[Block], seen: &mut HashSet<String>, out: &mut Vec<String>) {
        for b in blocks {
            match b {
                Block::Paragraph(inlines) | Block::Heading { inlines, .. } => {
                    walk_inlines(inlines, seen, out);
                }
                Block::Quote(children) => walk_blocks(children, seen, out),
                Block::List { items, .. } => {
                    for it in items {
                        walk_blocks(&it.children, seen, out);
                    }
                }
                Block::Table { header, rows, .. } => {
                    for cell in header {
                        walk_inlines(cell, seen, out);
                    }
                    for row in rows {
                        for cell in row {
                            walk_inlines(cell, seen, out);
                        }
                    }
                }
                Block::CodeBlock { .. } | Block::MathBlock { .. } | Block::Rule => {}
            }
        }
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    walk_blocks(&doc.blocks, &mut seen, &mut out);
    out
}
