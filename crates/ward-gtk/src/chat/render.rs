//! Render `ward_markup::Document` into native GTK 4 widgets + Pango markup.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use gtk4 as gtk;
use gtk::prelude::*;
use gtk::{glib, pango};
use ward_markup::{Align, Block, Document, ListItem, Run, Style, parse_with_options};

use super::latex_render::{build_math_block, inline_math_pango, save_text_dialog, xml_escape};

const MAX_CACHE_ENTRIES: usize = 2000;
const MAX_CACHE_CHARS: usize = 2_000_000;

#[derive(Clone, Eq, PartialEq)]
struct CacheKey {
    msg_id: i64,
    len: usize,
    text_hash: u64,
    is_markdown: bool,
    others_markdown: bool,
    nicks: Vec<String>,
}

impl Hash for CacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.msg_id.hash(state);
        self.len.hash(state);
        self.text_hash.hash(state);
        self.is_markdown.hash(state);
        self.others_markdown.hash(state);
        self.nicks.hash(state);
    }
}

struct ParseCache {
    map: HashMap<CacheKey, (Rc<Document>, usize)>,
    order: VecDeque<CacheKey>,
    total_chars: usize,
}

impl ParseCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_chars: 0,
        }
    }
}

thread_local! {
    static PARSE_CACHE: RefCell<ParseCache> = RefCell::new(ParseCache::new());
}

fn hash_str(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Parse and cache a `ward_markup::Document` keyed by message id, content hash, and nick list.
pub fn parsed(
    msg_id: i64,
    text: &str,
    is_markdown: bool,
    nicknames: Option<&HashSet<String>>,
    others_markdown: bool,
) -> Rc<Document> {
    let mut nicks_vec: Vec<String> = match nicknames {
        Some(set) if !set.is_empty() && text.contains('@') => {
            let mut v: Vec<String> = set.iter().cloned().collect();
            v.sort();
            v
        }
        _ => Vec::new(),
    };
    nicks_vec.dedup();

    let key = CacheKey {
        msg_id,
        len: text.len(),
        text_hash: hash_str(text),
        is_markdown,
        others_markdown,
        nicks: nicks_vec,
    };

    PARSE_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some((doc, _)) = cache.map.get(&key) {
            let doc = Rc::clone(doc);
            cache.order.retain(|k| k != &key);
            cache.order.push_back(key);
            return doc;
        }
        let doc = Rc::new(parse_with_options(
            text,
            is_markdown,
            nicknames.filter(|n| !n.is_empty() && text.contains('@')),
            others_markdown,
        ));
        let cost = text.len();
        cache.map.insert(key.clone(), (Rc::clone(&doc), cost));
        cache.order.push_back(key);
        cache.total_chars += cost;
        while cache.map.len() > MAX_CACHE_ENTRIES
            || (cache.total_chars > MAX_CACHE_CHARS && cache.map.len() > 1)
        {
            if let Some(old_k) = cache.order.pop_front()
                && let Some((_, old_cost)) = cache.map.remove(&old_k)
            {
                cache.total_chars = cache.total_chars.saturating_sub(old_cost);
            }
        }
        doc
    })
}

/// Serialize a Markdown table into RFC 4180 CSV text.
pub fn table_to_csv(header: &[Vec<Run>], rows: &[Vec<Vec<Run>>]) -> String {
    fn csv_cell(cell: &[Run]) -> String {
        let raw: String = cell.iter().map(|r| r.text.as_str()).collect();
        if raw.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", raw.replace('"', "\"\""))
        } else {
            raw
        }
    }

    let mut lines = Vec::new();
    if !header.is_empty() {
        lines.push(
            header
                .iter()
                .map(|c| csv_cell(c))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    for row in rows {
        lines.push(
            row.iter()
                .map(|c| csv_cell(c))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    lines.join("\n")
}

/// Suggested default filename for saving a fenced code block.
pub fn code_filename(language: &str) -> String {
    let token = language
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let token = token.split('{').next().unwrap_or("").trim();
    match token {
        "dockerfile" | "docker" => "Dockerfile".to_string(),
        "makefile" | "make" => "Makefile".to_string(),
        _ => {
            let ext = match token {
                "python" | "py" | "python3" => "py",
                "bash" | "sh" | "shell" | "zsh" | "fish" => "sh",
                "javascript" | "js" | "mjs" | "cjs" => "js",
                "typescript" | "ts" | "mts" => "ts",
                "tsx" => "tsx",
                "jsx" => "jsx",
                "kotlin" | "kt" => "kt",
                "kts" => "kts",
                "java" => "java",
                "c" => "c",
                "h" => "h",
                "cpp" | "c++" | "cc" | "cxx" => "cpp",
                "hpp" => "hpp",
                "csharp" | "cs" | "c#" => "cs",
                "go" | "golang" => "go",
                "rust" | "rs" => "rs",
                "ruby" | "rb" => "rb",
                "php" => "php",
                "swift" => "swift",
                "dart" => "dart",
                "scala" => "scala",
                "lua" => "lua",
                "perl" | "pl" => "pl",
                "r" => "r",
                "sql" => "sql",
                "html" | "htm" => "html",
                "css" => "css",
                "scss" => "scss",
                "sass" => "sass",
                "xml" => "xml",
                "svg" => "svg",
                "json" | "jsonc" => "json",
                "yaml" | "yml" => "yaml",
                "toml" => "toml",
                "ini" => "ini",
                "conf" => "conf",
                "cfg" => "cfg",
                "markdown" | "md" => "md",
                "diff" => "diff",
                "patch" => "patch",
                "powershell" | "ps1" | "pwsh" => "ps1",
                "bat" | "batch" | "cmd" => "bat",
                "zig" => "zig",
                "nix" => "nix",
                "haskell" | "hs" => "hs",
                "elixir" | "ex" => "ex",
                "exs" => "exs",
                "clojure" | "clj" => "clj",
                "proto" | "protobuf" => "proto",
                "graphql" | "gql" => "graphql",
                "csv" => "csv",
                _ => "txt",
            };
            format!("snippet.{ext}")
        }
    }
}

fn run_plain_char_len(r: &Run) -> usize {
    if r.styles.contains(&Style::Math) {
        let pango = inline_math_pango(&r.text);
        if let Ok((_, plain, _)) = pango::parse_markup(&pango, '\0') {
            return plain.chars().count();
        }
    }
    r.text.chars().count()
}

/// Character ranges `(start, end, code_text)` of inline-code runs in a label's plain text.
pub fn inline_code_ranges(runs: &[Run]) -> Vec<(usize, usize, String)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    for r in runs {
        let end = start + run_plain_char_len(r);
        if r.styles.contains(&Style::Code) && !r.text.is_empty() {
            ranges.push((start, end, r.text.clone()));
        }
        start = end;
    }
    ranges
}

/// Convert `ward_markup::Run` slice into Pango markup.
pub fn runs_to_pango(runs: &[Run], revealed: Option<&HashSet<u32>>, dark: bool) -> String {
    let mut out = String::new();
    for r in runs {
        let st = &r.styles;
        let mut t = if st.contains(&Style::Math) {
            inline_math_pango(&r.text)
        } else {
            xml_escape(&r.text)
        };
        if st.contains(&Style::Code) {
            let bg = if dark { "#ffffff" } else { "#000000" };
            t = format!("<tt><span bgalpha='12%' background='{bg}'>{t}</span></tt>");
        }
        if st.contains(&Style::Bold) {
            t = format!("<b>{t}</b>");
        }
        if st.contains(&Style::Italic) {
            t = format!("<i>{t}</i>");
        }
        if st.contains(&Style::Strike) {
            t = format!("<s>{t}</s>");
        }
        if st.contains(&Style::Directive) {
            t = format!("<span alpha='45%'>{t}</span>");
        }
        if st.contains(&Style::Mention) {
            let col = if dark { "#99c1f1" } else { "#1c71d8" };
            t = format!("<b><span foreground='{col}'>{t}</span></b>");
        }
        if st.contains(&Style::Spoiler)
            && !revealed.is_some_and(|set| set.contains(&r.spoiler_id))
        {
            let col = "#77767b";
            t = format!("<span background='{col}' foreground='{col}' fgalpha='1'>{t}</span>");
        }
        if st.contains(&Style::Link) && !r.href.is_empty() {
            t = format!("<a href=\"{}\">{t}</a>", xml_escape(&r.href));
        }
        out.push_str(&t);
    }
    out
}

pub type LinkCallback = Rc<dyn Fn(&str, &str) -> bool>;
pub type CodeCopyCallback = Rc<dyn Fn(&str)>;
pub type TaskToggleCallback = Rc<dyn Fn(usize)>;
pub type MarkupFn = Rc<dyn Fn(&HashSet<u32>) -> String>;

pub struct Renderer {
    pub on_link: Option<LinkCallback>,
    pub on_code_copy: Option<CodeCopyCallback>,
    pub on_task_toggle: Option<TaskToggleCallback>,
    pub dark: bool,
    pub action: bool,
    task_counter: Cell<usize>,
}

impl Renderer {
    pub fn new(
        dark: bool,
        action: bool,
        on_link: Option<LinkCallback>,
        on_code_copy: Option<CodeCopyCallback>,
        on_task_toggle: Option<TaskToggleCallback>,
    ) -> Self {
        Self {
            on_link,
            on_code_copy,
            on_task_toggle,
            dark,
            action,
            task_counter: Cell::new(0),
        }
    }

    pub fn build(&self, doc: &Document) -> gtk::Widget {
        let bx = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .build();
        self.append_blocks(&bx, &doc.blocks);
        bx.upcast()
    }

    fn is_inline_block(b: &Block) -> bool {
        match b {
            Block::Paragraph(_) | Block::Heading { .. } => true,
            Block::Quote(children) => children.iter().all(Self::is_inline_block),
            Block::List { items, .. } => items
                .iter()
                .all(|item| item.children.iter().all(Self::is_inline_block)),
            _ => false,
        }
    }

    fn append_blocks(&self, bx: &gtk::Box, blocks: &[Block]) {
        let mut pending: Vec<&Block> = Vec::new();

        let flush = |pending: &mut Vec<&Block>| {
            if pending.is_empty() {
                return;
            }
            let w = if pending.len() == 1
                && matches!(
                    pending[0],
                    Block::Paragraph(_) | Block::Heading { .. } | Block::Quote(_)
                ) {
                self.block(pending[0])
            } else {
                Some(self.merged_text(pending).upcast())
            };
            if let Some(widget) = w {
                bx.append(&widget);
            }
            pending.clear();
        };

        for b in blocks {
            if Self::is_inline_block(b) {
                pending.push(b);
            } else {
                flush(&mut pending);
                if let Some(w) = self.block(b) {
                    bx.append(&w);
                }
            }
        }
        flush(&mut pending);
    }

    fn merged_text(&self, blocks: &[&Block]) -> gtk::Label {
        let rule_line = "────────────────────────";
        let quote_col = if self.dark { "#99c1f1" } else { "#1c71d8" };

        struct RunBuf<'a> {
            all_runs: Vec<Run>,
            task_ranges: Vec<(usize, usize, usize)>,
            char_pos: usize,
            rule_line: &'a str,
        }

        fn push_run(buf: &mut RunBuf<'_>, r: Run) {
            buf.char_pos += run_plain_char_len(&r);
            buf.all_runs.push(r);
        }

        fn list_prefix(ordered: bool, start: u32, idx: usize, item: &ListItem, depth: usize) -> String {
            let indent = "  ".repeat(depth);
            if let Some(checked) = item.checked {
                format!("{indent}{} ", if checked { "☑" } else { "☐" })
            } else if ordered {
                format!("{indent}{}. ", start as usize + idx)
            } else {
                format!("{indent}• ")
            }
        }

        fn collect_runs(
            renderer: &Renderer,
            blks: &[Block],
            depth: usize,
            qdepth: usize,
            buf: &mut RunBuf<'_>,
        ) {
            let qpre = "┃ ".repeat(qdepth);
            for (idx, b) in blks.iter().enumerate() {
                if idx > 0 {
                    push_run(
                        buf,
                        Run::plain(if depth > 0 { "\n" } else { "\n\n" }),
                    );
                }
                match b {
                    Block::Paragraph(inlines) | Block::Heading { inlines, .. } => {
                        if !qpre.is_empty() {
                            push_run(buf, Run::plain(&qpre));
                        }
                        for r in inlines {
                            push_run(buf, r.clone());
                        }
                    }
                    Block::Rule => {
                        if !qpre.is_empty() {
                            push_run(buf, Run::plain(&qpre));
                        }
                        push_run(buf, Run::plain(buf.rule_line));
                    }
                    Block::Quote(children) => {
                        collect_runs(renderer, children, depth, qdepth + 1, buf);
                    }
                    Block::List {
                        ordered,
                        start,
                        items,
                    } => {
                        for (i, item) in items.iter().enumerate() {
                            if i > 0 {
                                push_run(buf, Run::plain("\n"));
                            }
                            if !qpre.is_empty() {
                                push_run(buf, Run::plain(&qpre));
                            }
                            let prefix = list_prefix(*ordered, *start, i, item, depth);
                            if item.checked.is_some() {
                                let t_idx = renderer.task_counter.get();
                                renderer.task_counter.set(t_idx + 1);
                                let glyph_start = buf.char_pos + (depth * 2);
                                buf.task_ranges.push((glyph_start, glyph_start + 2, t_idx));
                            }
                            push_run(buf, Run::plain(prefix));
                            collect_runs(renderer, &item.children, depth + 1, qdepth, buf);
                        }
                    }
                    _ => {}
                }
            }
        }

        let owned_blocks: Vec<Block> = blocks.iter().map(|b| (*b).clone()).collect();
        let mut buf = RunBuf {
            all_runs: Vec::new(),
            task_ranges: Vec::new(),
            char_pos: 0,
            rule_line,
        };
        collect_runs(self, &owned_blocks, 0, 0, &mut buf);

        fn build_markup(
            blks: &[Block],
            revealed: &HashSet<u32>,
            dark: bool,
            depth: usize,
            qdepth: usize,
            quote_col: &str,
            rule_line: &str,
        ) -> String {
            let mut parts = Vec::new();
            let qbar = if qdepth > 0 {
                format!(
                    "<span foreground='{quote_col}'>{}</span>",
                    "┃ ".repeat(qdepth)
                )
            } else {
                String::new()
            };
            for (idx, b) in blks.iter().enumerate() {
                if idx > 0 {
                    parts.push((if depth > 0 { "\n" } else { "\n\n" }).to_string());
                }
                match b {
                    Block::Paragraph(inlines) => {
                        parts.push(format!("{qbar}{}", runs_to_pango(inlines, Some(revealed), dark)));
                    }
                    Block::Heading { level, inlines } => {
                        let size = match level {
                            1 => "x-large",
                            2 | 3 => "large",
                            _ => "medium",
                        };
                        parts.push(format!(
                            "{qbar}<span size='{size}' weight='bold'>{}</span>",
                            runs_to_pango(inlines, Some(revealed), dark)
                        ));
                    }
                    Block::Rule => {
                        parts.push(format!(
                            "{qbar}<span foreground='#77767b'>{rule_line}</span>"
                        ));
                    }
                    Block::Quote(children) => {
                        parts.push(build_markup(
                            children,
                            revealed,
                            dark,
                            depth,
                            qdepth + 1,
                            quote_col,
                            rule_line,
                        ));
                    }
                    Block::List {
                        ordered,
                        start,
                        items,
                    } => {
                        for (i, item) in items.iter().enumerate() {
                            if i > 0 {
                                parts.push("\n".to_string());
                            }
                            let prefix = xml_escape(&list_prefix(*ordered, *start, i, item, depth));
                            let inner = build_markup(
                                &item.children,
                                revealed,
                                dark,
                                depth + 1,
                                qdepth,
                                quote_col,
                                rule_line,
                            );
                            parts.push(format!("{qbar}{prefix}{inner}"));
                        }
                    }
                    _ => {}
                }
            }
            parts.concat()
        }

        let dark = self.dark;
        let qcol = quote_col.to_string();
        let rline = rule_line.to_string();
        let markup_fn: MarkupFn = Rc::new(move |rev| {
            build_markup(&owned_blocks, rev, dark, 0, 0, &qcol, &rline)
        });

        self.build_text_label(&buf.all_runs, None, Some(markup_fn), &buf.task_ranges)
    }

    pub fn block(&self, b: &Block) -> Option<gtk::Widget> {
        match b {
            Block::Paragraph(inlines) => {
                Some(self.build_text_label(inlines, None, None, &[]).upcast())
            }
            Block::Heading { level, inlines } => {
                let size = match level {
                    1 => "x-large",
                    2 | 3 => "large",
                    _ => "medium",
                };
                let dark = self.dark;
                let runs_clone = inlines.clone();
                let mfn: MarkupFn = Rc::new(move |rev| {
                    format!(
                        "<span size='{size}' weight='bold'>{}</span>",
                        runs_to_pango(&runs_clone, Some(rev), dark)
                    )
                });
                Some(self.build_text_label(inlines, None, Some(mfn), &[]).upcast())
            }
            Block::CodeBlock { text, language } => Some(self.build_code_block(text, language)),
            Block::MathBlock { text } => Some(build_math_block(text)),
            Block::Quote(children) => {
                let q = gtk::Box::builder()
                    .orientation(gtk::Orientation::Vertical)
                    .spacing(2)
                    .css_classes(["quote-block"])
                    .build();
                self.append_blocks(&q, children);
                Some(q.upcast())
            }
            Block::List { .. } => Some(self.merged_text(&[b]).upcast()),
            Block::Table {
                header,
                rows,
                align,
            } => Some(self.build_table(header, rows, align)),
            Block::Rule => Some(
                gtk::Separator::builder()
                    .margin_top(4)
                    .margin_bottom(4)
                    .build()
                    .upcast(),
            ),
        }
    }

    fn build_text_label(
        &self,
        runs: &[Run],
        markup_override: Option<String>,
        markup_fn: Option<MarkupFn>,
        task_ranges: &[(usize, usize, usize)],
    ) -> gtk::Label {
        let lbl = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .selectable(true)
            .css_classes(["message-text"])
            .hexpand(true)
            .max_width_chars(90)
            .build();
        if self.action {
            lbl.add_css_class("action");
        }
        if markup_override.is_none() && markup_fn.is_none() && runs.is_empty() {
            return lbl;
        }
        if markup_override.is_none()
            && markup_fn.is_none()
            && runs.len() == 1
            && runs[0].styles.is_empty()
            && runs[0].href.is_empty()
        {
            lbl.set_text(&runs[0].text);
            return lbl;
        }

        let has_link = runs
            .iter()
            .any(|r| r.styles.contains(&Style::Link) && !r.href.is_empty());
        let has_code = runs.iter().any(|r| r.styles.contains(&Style::Code));
        let has_spoiler = runs.iter().any(|r| r.styles.contains(&Style::Spoiler));

        let revealed = Rc::new(RefCell::new(HashSet::<u32>::new()));
        if let Some(ref mfn) = markup_fn {
            lbl.set_markup(&mfn(&revealed.borrow()));
        } else if let Some(ov) = markup_override {
            lbl.set_markup(&ov);
        } else {
            lbl.set_markup(&runs_to_pango(runs, Some(&revealed.borrow()), self.dark));
        }

        if has_link && let Some(ref on_link) = self.on_link {
            let cb = Rc::clone(on_link);
            let runs_owned = runs.to_vec();
            lbl.connect_activate_link(move |_, uri| {
                let txt: String = runs_owned
                    .iter()
                    .filter(|r| r.href == uri)
                    .map(|r| r.text.as_str())
                    .collect();
                if cb(uri, &txt) {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
        }

        if has_code && let Some(ref on_code) = self.on_code_copy {
            self.attach_inline_code(&lbl, runs, Rc::clone(on_code));
        }

        if !task_ranges.is_empty()
            && let Some(ref on_task) = self.on_task_toggle
        {
            self.attach_task_toggle(&lbl, task_ranges, Rc::clone(on_task));
        }

        if has_spoiler {
            let spoiler_ids: Vec<u32> = runs
                .iter()
                .filter(|r| r.styles.contains(&Style::Spoiler))
                .map(|r| r.spoiler_id)
                .collect();
            let click = gtk::GestureClick::new();
            let lbl_weak = lbl.downgrade();
            let runs_owned = runs.to_vec();
            let dark = self.dark;
            let rev_clone = Rc::clone(&revealed);
            let mfn_clone = markup_fn.clone();
            click.connect_released(move |_, _, _, _| {
                rev_clone.borrow_mut().extend(spoiler_ids.iter().copied());
                if let Some(l) = lbl_weak.upgrade() {
                    let next = match mfn_clone {
                        Some(ref f) => f(&rev_clone.borrow()),
                        None => runs_to_pango(&runs_owned, Some(&rev_clone.borrow()), dark),
                    };
                    l.set_markup(&next);
                }
            });
            lbl.add_controller(click);
            lbl.set_tooltip_text(Some("Spoiler: click to reveal"));
        }

        lbl
    }

    fn hit_test_char_index(lbl: &gtk::Label, x: f64, y: f64) -> Option<usize> {
        let layout = lbl.layout();
        let (ox, oy) = lbl.layout_offsets();
        let px = ((x - ox as f64) * pango::SCALE as f64) as i32;
        let py = ((y - oy as f64) * pango::SCALE as f64) as i32;
        let (found, byte_idx, _trailing) = layout.xy_to_index(px, py);
        if !found {
            return None;
        }
        let text = lbl.text();
        let bytes = text.as_bytes();
        let clamped = (byte_idx.max(0) as usize).min(bytes.len());
        Some(String::from_utf8_lossy(&bytes[..clamped]).chars().count())
    }

    fn attach_inline_code(
        &self,
        lbl: &gtk::Label,
        runs: &[Run],
        on_code_copy: Rc<dyn Fn(&str)>,
    ) {
        let ranges = inline_code_ranges(runs);
        if ranges.is_empty() {
            return;
        }
        let pending: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let click = gtk::GestureClick::builder().button(1).build();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);

        {
            let lbl_weak = lbl.downgrade();
            let ranges = ranges.clone();
            let pending = Rc::clone(&pending);
            click.connect_pressed(move |g, n_press, x, y| {
                *pending.borrow_mut() = None;
                if n_press != 1 {
                    return;
                }
                let Some(l) = lbl_weak.upgrade() else {
                    return;
                };
                if let Some(cidx) = Self::hit_test_char_index(&l, x, y) {
                    for (start, end, code) in &ranges {
                        if cidx >= *start && cidx < *end {
                            *pending.borrow_mut() = Some(code.clone());
                            g.set_state(gtk::EventSequenceState::Claimed);
                            break;
                        }
                    }
                }
            });
        }

        {
            let lbl_weak = lbl.downgrade();
            click.connect_released(move |_, n_press, _, _| {
                let code = pending.borrow_mut().take();
                if n_press == 1
                    && let Some(c) = code
                    && let Some(l) = lbl_weak.upgrade()
                {
                    l.clipboard().set_text(&c);
                    on_code_copy(&c);
                }
            });
        }

        lbl.add_controller(click);
    }

    fn attach_task_toggle(
        &self,
        lbl: &gtk::Label,
        task_ranges: &[(usize, usize, usize)],
        on_task_toggle: Rc<dyn Fn(usize)>,
    ) {
        let ranges = task_ranges.to_vec();
        let pending: Rc<Cell<Option<usize>>> = Rc::new(Cell::new(None));
        let click = gtk::GestureClick::builder().button(1).build();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);

        {
            let lbl_weak = lbl.downgrade();
            let pending = Rc::clone(&pending);
            click.connect_pressed(move |g, _n_press, x, y| {
                pending.set(None);
                let Some(l) = lbl_weak.upgrade() else {
                    return;
                };
                if let Some(cidx) = Self::hit_test_char_index(&l, x, y) {
                    for (start, end, task_idx) in &ranges {
                        if cidx >= *start && cidx < *end {
                            pending.set(Some(*task_idx));
                            g.set_state(gtk::EventSequenceState::Claimed);
                            break;
                        }
                    }
                }
            });
        }

        {
            click.connect_released(move |_, _n_press, _, _| {
                if let Some(i) = pending.take() {
                    on_task_toggle(i);
                }
            });
        }

        lbl.add_controller(click);
    }

    fn build_code_block(&self, text: &str, language: &str) -> gtk::Widget {
        let frame = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["code-block"])
            .build();
        let head = gtk::Box::builder().css_classes(["code-header"]).build();
        let lang_lbl = gtk::Label::builder()
            .label(if language.is_empty() { "Code" } else { language })
            .xalign(0.0)
            .hexpand(true)
            .build();
        head.append(&lang_lbl);

        let wrap_btn = gtk::ToggleButton::builder()
            .icon_name("format-justify-left-symbolic")
            .tooltip_text("Toggle word wrap")
            .css_classes(["flat"])
            .build();
        head.append(&wrap_btn);

        let filename = code_filename(language);
        let save = gtk::Button::builder()
            .icon_name("document-save-symbolic")
            .tooltip_text("Save as…")
            .css_classes(["flat"])
            .build();
        {
            let txt = text.to_string();
            let fname = filename;
            save.connect_clicked(move |b| {
                save_text_dialog(b.upcast_ref(), &txt, &fname, Some(b));
            });
        }
        head.append(&save);

        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text("Copy")
            .css_classes(["flat"])
            .build();
        {
            let txt = text.to_string();
            copy.connect_clicked(move |b| {
                b.clipboard().set_text(&txt);
                b.set_icon_name("ward-check-symbolic");
            });
        }
        head.append(&copy);
        frame.append(&head);

        let line_count = text.lines().count().max(1) + usize::from(text.ends_with('\n'));
        let gutter_text = (1..=line_count)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let gutter = gtk::Label::builder()
            .label(&gutter_text)
            .xalign(1.0)
            .valign(gtk::Align::Start)
            .selectable(false)
            .css_classes(["code-gutter"])
            .build();

        let code_lbl = gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .valign(gtk::Align::Start)
            .selectable(true)
            .hexpand(true)
            .wrap(false)
            .wrap_mode(pango::WrapMode::WordChar)
            .css_classes(["message-code"])
            .build();

        let row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .build();
        row.append(&gutter);
        row.append(&code_lbl);

        // Estimate width of longest line so short/medium code blocks aren't clipped to 0 width.
        let longest: String = text
            .lines()
            .max_by_key(|l| l.len())
            .unwrap_or("")
            .chars()
            .take(160)
            .collect();
        let layout = code_lbl.create_pango_layout(Some(&longest));
        let mono_font = pango::FontDescription::from_string("monospace");
        layout.set_font_description(Some(&mono_font));
        let (pw, _) = layout.pixel_size();
        let want_w = (pw + 44).clamp(240, 860);

        let sc = gtk::ScrolledWindow::builder()
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .propagate_natural_height(true)
            .propagate_natural_width(true)
            .min_content_width(want_w.min(240))
            .max_content_width(want_w)
            .child(&row)
            .build();

        {
            let code_lbl = code_lbl.clone();
            let gutter = gutter.clone();
            let sc_weak = sc.downgrade();
            wrap_btn.connect_toggled(move |btn| {
                let active = btn.is_active();
                code_lbl.set_wrap(active);
                gutter.set_visible(!active);
                if let Some(s) = sc_weak.upgrade() {
                    s.set_policy(
                        if active {
                            gtk::PolicyType::Never
                        } else {
                            gtk::PolicyType::Automatic
                        },
                        gtk::PolicyType::Never,
                    );
                }
            });
        }

        frame.append(&sc);
        frame.upcast()
    }

    fn build_table(
        &self,
        header: &[Vec<Run>],
        rows: &[Vec<Vec<Run>>],
        align: &[Align],
    ) -> gtk::Widget {
        let frame = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["message-table"])
            .build();
        let head = gtk::Box::builder().css_classes(["code-header"]).build();
        head.append(
            &gtk::Label::builder()
                .label("Table")
                .xalign(0.0)
                .hexpand(true)
                .build(),
        );

        let csv_text = table_to_csv(header, rows);
        let save = gtk::Button::builder()
            .icon_name("document-save-symbolic")
            .tooltip_text("Save as CSV…")
            .css_classes(["flat"])
            .build();
        {
            let txt = csv_text.clone();
            save.connect_clicked(move |b| {
                save_text_dialog(b.upcast_ref(), &txt, "table.csv", Some(b));
            });
        }
        head.append(&save);

        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text("Copy as CSV")
            .css_classes(["flat"])
            .build();
        {
            let txt = csv_text;
            copy.connect_clicked(move |b| {
                b.clipboard().set_text(&txt);
                b.set_icon_name("ward-check-symbolic");
            });
        }
        head.append(&copy);
        frame.append(&head);

        let grid = gtk::Grid::builder()
            .css_classes(["table-grid"])
            .column_homogeneous(false)
            .build();
        let total_cells = header.len() + rows.iter().map(Vec::len).sum::<usize>();
        let eager_selectable = total_cells <= 60;

        let col_align = |c: usize| -> f32 {
            match align.get(c).copied().unwrap_or(Align::None) {
                Align::Center => 0.5,
                Align::Right => 1.0,
                Align::Left | Align::None => 0.0,
            }
        };

        for (c, cell) in header.iter().enumerate() {
            let lbl = self.build_table_cell(cell, col_align(c), eager_selectable, "header", false);
            grid.attach(&lbl, c as i32, 0, 1, 1);
        }
        for (r_idx, row) in rows.iter().enumerate() {
            let r = r_idx + 1;
            let row_cls = if r.is_multiple_of(2) {
                "row-odd"
            } else {
                "row-even"
            };
            for (c, cell) in row.iter().enumerate() {
                let lbl = self.build_table_cell(cell, col_align(c), eager_selectable, row_cls, true);
                grid.attach(&lbl, c as i32, r as i32, 1, 1);
            }
        }

        if !eager_selectable {
            let motion = gtk::EventControllerMotion::new();
            let grid_weak = grid.downgrade();
            motion.connect_motion(move |_, x, y| {
                if let Some(g) = grid_weak.upgrade()
                    && let Some(target) = g.pick(x, y, gtk::PickFlags::DEFAULT)
                    && let Ok(lbl) = target.downcast::<gtk::Label>()
                    && !lbl.is_selectable()
                {
                    lbl.set_selectable(true);
                }
            });
            grid.add_controller(motion);
        }

        let sc = gtk::ScrolledWindow::builder()
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .propagate_natural_width(true)
            .child(&grid)
            .build();
        frame.append(&sc);
        frame.upcast()
    }

    fn build_table_cell(
        &self,
        cell: &[Run],
        xalign: f32,
        selectable: bool,
        css_cls: &str,
        ellipsize: bool,
    ) -> gtk::Label {
        let lbl = gtk::Label::builder()
            .xalign(xalign)
            .hexpand(true)
            .selectable(selectable)
            .css_classes([css_cls])
            .build();
        if ellipsize {
            lbl.set_ellipsize(pango::EllipsizeMode::End);
            lbl.set_max_width_chars(60);
        }
        if cell.len() == 1 && cell[0].styles.is_empty() && cell[0].href.is_empty() {
            lbl.set_text(&cell[0].text);
            if ellipsize && cell[0].text.chars().count() > 60 {
                lbl.set_tooltip_text(Some(&cell[0].text));
            }
        } else {
            lbl.set_markup(&runs_to_pango(cell, None, self.dark));
            if ellipsize {
                let total_len: usize = cell.iter().map(|r| r.text.chars().count()).sum();
                if total_len > 60 {
                    let full: String = cell.iter().map(|r| r.text.as_str()).collect();
                    lbl.set_tooltip_text(Some(&full));
                }
            }
            if cell
                .iter()
                .any(|r| r.styles.contains(&Style::Link) && !r.href.is_empty())
                && let Some(ref on_link) = self.on_link
            {
                let cb = Rc::clone(on_link);
                let cell_owned = cell.to_vec();
                lbl.connect_activate_link(move |_, uri| {
                    let txt: String = cell_owned
                        .iter()
                        .filter(|r| r.href == uri)
                        .map(|r| r.text.as_str())
                        .collect();
                    if cb(uri, &txt) {
                        glib::Propagation::Stop
                    } else {
                        glib::Propagation::Proceed
                    }
                });
            }
            if cell.iter().any(|r| r.styles.contains(&Style::Code))
                && let Some(ref on_code) = self.on_code_copy
            {
                self.attach_inline_code(&lbl, cell, Rc::clone(on_code));
            }
        }
        lbl
    }

    /// Render Matrix `org.matrix.custom.html` (`formatted_body`) with `mx-reply` stripping,
    /// click-to-reveal `data-mx-spoiler`, `data-mx-color`, code blocks, and `matrix.to` pill chips.
    pub fn render_matrix_html_into(&self, container: &gtk::Box, html: &str) {
        let stripped = ward_matrix::html::strip_mx_reply(html);
        let clean = ward_matrix::html::sanitize_html(&stripped);
        let mut rest = clean.as_str();

        while !rest.is_empty() {
            // Find next <pre> or <span data-mx-spoiler
            let next_pre = rest.find("<pre");
            let next_spoiler = find_spoiler_tag(rest);

            let (kind, idx) = match (next_pre, next_spoiler) {
                (Some(p), Some(s)) if p <= s => (Some("pre"), p),
                (Some(_), Some(s)) => (Some("spoiler"), s),
                (Some(p), None) => (Some("pre"), p),
                (None, Some(s)) => (Some("spoiler"), s),
                (None, None) => (None, rest.len()),
            };

            if idx > 0 {
                self.append_matrix_html_segment(container, &rest[..idx]);
            }

            match kind {
                Some("pre") => {
                    let after_open = &rest[idx..];
                    if let Some(gt) = after_open.find('>')
                        && let Some(end_pre) = after_open[gt + 1..].find("</pre>")
                    {
                        let inner = &after_open[gt + 1..gt + 1 + end_pre];
                        let code_text = strip_code_tags_and_unescape(inner);
                        container.append(&self.build_simple_code_block(&code_text));
                        rest = &after_open[gt + 1 + end_pre + 6..];
                        continue;
                    }
                    self.append_matrix_html_segment(container, &rest[idx..]);
                    break;
                }
                Some("spoiler") => {
                    let after_open = &rest[idx..];
                    if let Some(gt) = after_open.find('>')
                        && let Some(end_span) = after_open[gt + 1..].find("</span>")
                    {
                        let open_tag = &after_open[..gt];
                        let reason = extract_attr(open_tag, "data-mx-spoiler")
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "Spoiler".to_string());
                        let inner = html_to_plain(&after_open[gt + 1..gt + 1 + end_span]);
                        container.append(&build_spoiler_pill(&reason, &inner));
                        rest = &after_open[gt + 1 + end_span + 7..];
                        continue;
                    }
                    self.append_matrix_html_segment(container, &rest[idx..]);
                    break;
                }
                _ => break,
            }
        }
    }

    fn append_matrix_html_segment(&self, container: &gtk::Box, html: &str) {
        let pango_markup = matrix_html_to_pango(html);
        let trimmed = pango_markup.trim();
        if trimmed.is_empty() {
            return;
        }
        let lbl = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .selectable(true)
            .use_markup(true)
            .build();
        lbl.set_markup(trimmed);
        if let Some(ref on_link) = self.on_link {
            let cb = Rc::clone(on_link);
            lbl.connect_activate_link(move |_, uri| {
                if cb(uri, uri) {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
        }
        container.append(&lbl);
    }

    fn build_simple_code_block(&self, code: &str) -> gtk::Box {
        let box_v = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .css_classes(["code-block"])
            .build();
        let hdr = gtk::Box::builder().spacing(6).build();
        hdr.append(
            &gtk::Label::builder()
                .label("Code")
                .xalign(0.0)
                .hexpand(true)
                .css_classes(["caption", "dim-label"])
                .build(),
        );
        let copy_btn = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .css_classes(["flat", "circular"])
            .tooltip_text("Copy code")
            .build();
        if let Some(ref on_code) = self.on_code_copy {
            let cb = Rc::clone(on_code);
            let code_c = code.to_string();
            copy_btn.connect_clicked(move |_| cb(&code_c));
        }
        hdr.append(&copy_btn);
        box_v.append(&hdr);

        let lbl = gtk::Label::builder()
            .label(code)
            .xalign(0.0)
            .selectable(true)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .css_classes(["monospace"])
            .build();
        box_v.append(&lbl);
        box_v
    }
}

fn find_spoiler_tag(s: &str) -> Option<usize> {
    let mut pos = 0;
    while let Some(i) = s[pos..].find("<span") {
        let abs = pos + i;
        if let Some(gt) = s[abs..].find('>')
            && s[abs..abs + gt].contains("data-mx-spoiler")
        {
            return Some(abs);
        }
        pos = abs + 5;
    }
    None
}

fn extract_attr(tag: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    if let Some(idx) = tag.find(&needle) {
        let start = idx + needle.len();
        if let Some(end) = tag[start..].find('"') {
            return Some(tag[start..start + end].to_string());
        }
    }
    None
}

fn strip_code_tags_and_unescape(s: &str) -> String {
    let mut out = s.to_string();
    if let Some(i) = out.find("<code")
        && let Some(gt) = out[i..].find('>')
    {
        out = out[i + gt + 1..].to_string();
    }
    if let Some(end) = out.rfind("</code>") {
        out.truncate(end);
    }
    html_unescape(&out).trim().to_string()
}

fn html_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn html_to_plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    html_unescape(&out)
}

fn build_spoiler_pill(reason: &str, content: &str) -> gtk::Box {
    let box_h = gtk::Box::builder().spacing(6).build();
    let revealed = Rc::new(Cell::new(false));
    let btn = gtk::Button::builder()
        .label(&format!("Spoiler: {reason} (click to reveal)"))
        .css_classes(["pill", "flat"])
        .build();
    let content_c = content.to_string();
    let reason_c = reason.to_string();
    btn.connect_clicked(move |b| {
        let next = !revealed.get();
        revealed.set(next);
        if next {
            b.set_label(&content_c);
        } else {
            b.set_label(&format!("Spoiler: {reason_c} (click to reveal)"));
        }
    });
    box_h.append(&btn);
    box_h
}

fn matrix_html_to_pango(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    let mut open_spans: Vec<&'static str> = Vec::new();
    while !rest.is_empty() {
        if let Some(lt) = rest.find('<') {
            if lt > 0 {
                out.push_str(&xml_escape(&html_unescape(&rest[..lt])));
            }
            if let Some(gt) = rest[lt..].find('>') {
                let tag = &rest[lt + 1..lt + gt];
                let tag_lower = tag.trim().to_ascii_lowercase();
                if tag_lower == "br" || tag_lower == "br/" || tag_lower == "br /" {
                    out.push('\n');
                } else if tag_lower == "/p" || tag_lower == "/blockquote" || tag_lower == "/li" {
                    out.push('\n');
                } else if tag_lower == "li" {
                    out.push_str("• ");
                } else if tag_lower == "b" || tag_lower == "strong" {
                    out.push_str("<b>");
                    open_spans.push("</b>");
                } else if tag_lower == "/b" || tag_lower == "/strong" {
                    if open_spans.last() == Some(&"</b>") {
                        open_spans.pop();
                        out.push_str("</b>");
                    }
                } else if tag_lower == "i" || tag_lower == "em" {
                    out.push_str("<i>");
                    open_spans.push("</i>");
                } else if tag_lower == "/i" || tag_lower == "/em" {
                    if open_spans.last() == Some(&"</i>") {
                        open_spans.pop();
                        out.push_str("</i>");
                    }
                } else if tag_lower == "u" {
                    out.push_str("<u>");
                    open_spans.push("</u>");
                } else if tag_lower == "/u" {
                    if open_spans.last() == Some(&"</u>") {
                        open_spans.pop();
                        out.push_str("</u>");
                    }
                } else if tag_lower == "s" || tag_lower == "del" || tag_lower == "strike" {
                    out.push_str("<s>");
                    open_spans.push("</s>");
                } else if tag_lower == "/s" || tag_lower == "/del" || tag_lower == "/strike" {
                    if open_spans.last() == Some(&"</s>") {
                        open_spans.pop();
                        out.push_str("</s>");
                    }
                } else if tag_lower == "code" {
                    out.push_str("<tt>");
                    open_spans.push("</tt>");
                } else if tag_lower == "/code" {
                    if open_spans.last() == Some(&"</tt>") {
                        open_spans.pop();
                        out.push_str("</tt>");
                    }
                } else if tag_lower.starts_with("a ") {
                    if let Some(href) = extract_attr(tag, "href") {
                        out.push_str(&format!("<a href=\"{}\">", xml_escape(&href)));
                        open_spans.push("</a>");
                    }
                } else if tag_lower == "/a" {
                    if open_spans.last() == Some(&"</a>") {
                        open_spans.pop();
                        out.push_str("</a>");
                    }
                } else if tag_lower.starts_with("span") || tag_lower.starts_with("font") {
                    let fg = extract_attr(tag, "data-mx-color")
                        .or_else(|| extract_attr(tag, "color"));
                    let bg = extract_attr(tag, "data-mx-bg-color");
                    if fg.is_some() || bg.is_some() {
                        out.push_str("<span");
                        if let Some(c) = fg {
                            out.push_str(&format!(" foreground=\"{}\"", xml_escape(&c)));
                        }
                        if let Some(c) = bg {
                            out.push_str(&format!(" background=\"{}\"", xml_escape(&c)));
                        }
                        out.push('>');
                        open_spans.push("</span>");
                    }
                } else if tag_lower == "/span" || tag_lower == "/font" {
                    if open_spans.last() == Some(&"</span>") {
                        open_spans.pop();
                        out.push_str("</span>");
                    }
                }
                rest = &rest[lt + gt + 1..];
            } else {
                out.push_str(&xml_escape(&html_unescape(rest)));
                break;
            }
        } else {
            out.push_str(&xml_escape(&html_unescape(rest)));
            break;
        }
    }
    while let Some(close) = open_spans.pop() {
        out.push_str(close);
    }
    out
}
