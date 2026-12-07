//! Markdown, XEP-0393 Message Styling, emoji shortcodes, and native LaTeX math
//! parser & render tree for Ward.

pub mod emoji;
pub mod latex;
pub mod markdown;
pub mod plain;
pub mod styling;
pub mod tree;

use std::collections::HashSet;

pub use emoji::{
    SHORTCODE_ENTRIES, SHORTCODES, SMILEY_ENTRIES, SMILEYS, complete, emoji_only, is_jumbo_emoji,
    lookup_shortcode, replace_shortcodes, replace_smileys, search_shortcodes,
};
pub use latex::{
    MathNode, parse_latex, render_latex_pango, render_latex_svg, render_latex_unicode,
};
pub use markdown::{is_me_action, parse_markdown, parse_slash_directive, safe_href};
pub use plain::{SPOILER_MASK, preview, preview_text, to_html, to_plain, to_plain_masked};
pub use styling::parse_styling;
pub use tree::{
    Align, Block, Document, Inlines, ListItem, Run, Style, inline_text, links, merge_runs,
};

/// Parse message text as Markdown (or XEP-0393 Message Styling when `markdown == false`).
pub fn parse(text: &str, markdown: bool) -> Document {
    if markdown {
        parse_markdown(text, None)
    } else {
        parse_styling(text, None)
    }
}

/// Parse message text with optional `@mention` nickname highlighting and `markdown_from_others` policy.
pub fn parse_with_options(
    text: &str,
    is_markdown: bool,
    nicknames: Option<&HashSet<String>>,
    markdown_from_others: bool,
) -> Document {
    if is_markdown || markdown_from_others {
        parse_markdown(text, nicknames)
    } else {
        parse_styling(text, nicknames)
    }
}
