use std::collections::HashSet;

use ward_markup::{
    Align, Block, MathNode, SPOILER_MASK, Style, emoji_only, inline_text, is_jumbo_emoji,
    is_me_action, links, parse, parse_latex, parse_markdown, parse_slash_directive, parse_styling,
    preview, preview_text, render_latex_pango, render_latex_svg, render_latex_unicode,
    replace_shortcodes, replace_smileys, safe_href, search_shortcodes, to_html, to_plain,
    to_plain_masked,
};

#[test]
fn currency_safety_does_not_trigger_math() {
    let currency_cases = [
        "It costs $5",
        "Budget is $100 today",
        "Check $HOME/bin",
        "Between $5 and $10",
        "Between $10 and $20!",
        "Prices: $5,$10,$20",
        "Range $5.00-$10.00",
        "Escaped \\$x$ is not math",
        "Spaces $ x $ are not math",
        "Total $5 + $10 = $15",
    ];
    for input in currency_cases {
        let doc = parse(input, true);
        for b in &doc.blocks {
            if let Block::Paragraph(runs) = b {
                assert!(
                    runs.iter().all(|r| !r.styles.contains(&Style::Math)),
                    "unexpected math style for currency input: {input:?} -> {runs:?}"
                );
            } else {
                panic!("unexpected non-paragraph block for {input:?}: {b:?}");
            }
        }
    }
}

#[test]
fn inline_and_display_math_and_code_protection() {
    // Underscores inside $...$ must NOT be eaten as markdown italic!
    let doc = parse("Compute $a_1 + b_2$ and \\(E = mc^2\\)", true);
    let Block::Paragraph(runs) = &doc.blocks[0] else {
        panic!("expected paragraph");
    };
    let math_runs: Vec<&str> = runs
        .iter()
        .filter(|r| r.styles.contains(&Style::Math))
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(math_runs, vec!["a_1 + b_2", "E = mc^2"]);

    // Display math $$...$$ and \[...\]
    let doc2 = parse("Before\n\n$$\\frac{a}{b}$$\n\n\\[\\int_0^1 x\\,dx\\]", true);
    assert!(matches!(&doc2.blocks[0], Block::Paragraph(_)));
    assert_eq!(
        doc2.blocks[1],
        Block::MathBlock {
            text: "\\frac{a}{b}".to_string()
        }
    );
    assert_eq!(
        doc2.blocks[2],
        Block::MathBlock {
            text: "\\int_0^1 x\\,dx".to_string()
        }
    );

    // Math inside inline code or fenced code blocks must stay literal code
    let code_doc = parse("`$x^2$`\n\n```tex\n$$x^2$$\n```", true);
    assert!(matches!(&code_doc.blocks[0], Block::Paragraph(r) if r[0].styles.contains(&Style::Code) && !r[0].styles.contains(&Style::Math)));
    assert_eq!(
        code_doc.blocks[1],
        Block::CodeBlock {
            text: "$$x^2$$".to_string(),
            language: "tex".to_string()
        }
    );
}

#[test]
fn gfm_tables_task_lists_quotes_headings_and_rules() {
    let md = "\
# Title

| Left | Center | Right |
| :--- | :---: | ---: |
| **A** | `b` | c |

- [x] **Done** task
- [ ] Todo task

> Quoted line

---

```rust
fn main() {}
```";
    let doc = parse(md, true);
    assert!(matches!(
        &doc.blocks[0],
        Block::Heading { level: 1, inlines } if inline_text(inlines) == "Title"
    ));

    let Block::Table { header, rows, align } = &doc.blocks[1] else {
        panic!("expected table, got {:?}", doc.blocks[1]);
    };
    assert_eq!(align, &[Align::Left, Align::Center, Align::Right]);
    assert_eq!(header.len(), 3);
    assert_eq!(inline_text(&header[0]), "Left");
    assert!(rows[0][0][0].styles.contains(&Style::Bold));
    assert!(rows[0][1][0].styles.contains(&Style::Code));

    let Block::List { ordered, items, .. } = &doc.blocks[2] else {
        panic!("expected list, got {:?}", doc.blocks[2]);
    };
    assert!(!ordered);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].checked, Some(true));
    assert_eq!(items[1].checked, Some(false));
    assert_eq!(items[0].children.len(), 1);
    if let Block::Paragraph(runs) = &items[0].children[0] {
        assert!(runs[0].styles.contains(&Style::Bold));
        assert_eq!(runs[0].text, "Done");
    } else {
        panic!("expected paragraph inside list item");
    }

    assert!(matches!(&doc.blocks[3], Block::Quote(_)));
    assert_eq!(doc.blocks[4], Block::Rule);
    assert_eq!(
        doc.blocks[5],
        Block::CodeBlock {
            text: "fn main() {}".to_string(),
            language: "rust".to_string()
        }
    );

    // Indented text stays Paragraph (indented code blocks disabled)
    let indented = parse("    indented line", true);
    assert!(matches!(&indented.blocks[0], Block::Paragraph(_)));
}

#[test]
fn spoilers_mentions_autolinks_and_directives() {
    let nicks = HashSet::from(["Alice".to_string()]);
    let doc = parse_markdown(
        "Hey @Alice check ||**hidden** secret|| and ||second|| at https://example.org/wiki/Foo_(bar). Unpaired ||",
        Some(&nicks),
    );
    let Block::Paragraph(runs) = &doc.blocks[0] else {
        panic!("expected paragraph");
    };

    assert!(runs.iter().any(|r| r.text == "@Alice" && r.styles.contains(&Style::Mention)));
    let sp1: Vec<_> = runs.iter().filter(|r| r.spoiler_id == 1).collect();
    let sp2: Vec<_> = runs.iter().filter(|r| r.spoiler_id == 2).collect();
    assert!(!sp1.is_empty());
    assert!(sp1[0].styles.contains(&Style::Bold));
    assert_eq!(sp2[0].text, "second");
    assert!(runs.iter().any(|r| r.text == ". Unpaired ||" && !r.styles.contains(&Style::Spoiler)));

    assert_eq!(
        links(&doc),
        vec!["https://example.org/wiki/Foo_(bar)".to_string()]
    );

    // Notification preview masks spoilers
    let prev = preview(&doc, 120);
    assert!(prev.contains(SPOILER_MASK));
    assert!(!prev.contains("secret"));

    // Unsafe href schemes rejected
    assert_eq!(safe_href("javascript:alert(1)"), "");
    assert_eq!(safe_href("www.example.com"), "https://www.example.com");
    assert_eq!(safe_href("xmpp:room@conf.example.org?join"), "xmpp:room@conf.example.org?join");

    // /me and slash directives
    assert_eq!(is_me_action("/me waves"), Some("waves"));
    assert_eq!(is_me_action("hello"), None);
    assert_eq!(parse_slash_directive("/model opus"), Some(("model", "opus")));
}

#[test]
fn xep0393_message_styling() {
    let doc = parse_styling("> quoted\n*bold* _italic_ ~strike~ `code`\n```py\nprint(1)\n```", None);
    assert!(!doc.markdown);
    assert!(matches!(&doc.blocks[0], Block::Quote(_)));

    let Block::Paragraph(runs) = &doc.blocks[1] else {
        panic!("expected paragraph");
    };
    // Directives remain visible with Style::Directive
    assert!(runs.iter().any(|r| r.text == "*" && r.styles.contains(&Style::Directive)));
    assert!(runs.iter().any(|r| r.text == "bold" && r.styles.contains(&Style::Bold)));
    assert!(runs.iter().any(|r| r.text == "italic" && r.styles.contains(&Style::Italic)));
    assert!(runs.iter().any(|r| r.text == "strike" && r.styles.contains(&Style::Strike)));
    assert!(runs.iter().any(|r| r.text == "code" && r.styles.contains(&Style::Code)));

    assert_eq!(
        doc.blocks[2],
        Block::CodeBlock {
            text: "print(1)".to_string(),
            language: "py".to_string()
        }
    );
}

#[test]
fn emoji_shortcodes_search_and_jumbo() {
    assert_eq!(
        replace_shortcodes("Ship it :rocket: :+1: :unknown_code:"),
        "Ship it 🚀 👍 :unknown_code:"
    );
    assert_eq!(replace_smileys("hi :) <3 https://a.com/:)"), "hi 🙂 ❤️ https://a.com/:)");

    let results = search_shortcodes(":roc", 5);
    assert_eq!(results, vec![("rocket", "🚀")]);
    assert!(search_shortcodes("a", 5).is_empty());

    assert!(is_jumbo_emoji("🚀"));
    assert!(is_jumbo_emoji("👍 🔥 🎉"));
    assert!(is_jumbo_emoji("🏳️‍🌈 ❤️‍🔥"));
    assert_eq!(emoji_only("🇺🇸", 3), 1);
    assert!(!is_jumbo_emoji("🚀 🔥 🎉 💯")); // > 3
    assert!(!is_jumbo_emoji("hello 🚀"));
    assert!(!is_jumbo_emoji("abc"));
}

#[test]
fn latex_ast_unicode_pango_and_svg() {
    let ast = parse_latex(r"\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}");
    assert!(matches!(ast, MathNode::Frac { .. }));
    let uni = render_latex_unicode(r"\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}");
    assert!(uni.contains("−b ± √(b² − 4ac)"));
    assert!(uni.contains("/2a"));

    let sum_uni = render_latex_unicode(r"\sum_{i=1}^{n} x_i^2");
    assert!(sum_uni.contains("∑"));
    assert!(sum_uni.contains("xᵢ²"));

    let mat_ast = parse_latex(r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}");
    assert!(matches!(mat_ast, MathNode::Matrix { .. }));
    assert_eq!(
        render_latex_unicode(r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}"),
        "(1, 2; 3, 4)"
    );
    assert_eq!(render_latex_unicode(r"\binom{n}{k}"), "(n; k)");
    assert_eq!(render_latex_unicode(r"\hat{x} + \vec{v}"), "x\u{0302} + v\u{20d7}");

    let pango = render_latex_pango(r"x^2 + \alpha");
    assert!(pango.contains("<sup>2</sup>"));
    assert!(pango.contains("α"));

    let svg = render_latex_svg(r"\frac{\sqrt{x + 1}}{\sum_{i=1}^{n} i}");
    assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
    assert!(svg.ends_with("</svg>"));
    assert!(svg.contains("<line "));
    assert!(svg.contains("<path "));
    assert!(svg.contains("∑"));
}

#[test]
fn plain_and_html_export() {
    let doc = parse("Hello **world** & <script>alert(1)</script>\n\n[link](https://example.com)", true);
    let plain = to_plain(&doc);
    assert!(plain.contains("Hello world"));
    assert!(plain.contains("link"));

    let masked = to_plain_masked(&parse("Secret ||123||", true), true);
    assert_eq!(masked, format!("Secret {SPOILER_MASK}"));

    let html = to_html(&doc);
    assert!(html.contains("<strong>world</strong>"));
    assert!(html.contains("&lt;script&gt;"));
    assert!(!html.contains("<script>"));
    assert!(html.contains("<a href=\"https://example.com\" rel=\"noreferrer noopener\">link</a>"));

    let p = preview_text("A ||secret|| message", true, 50, None, false);
    assert_eq!(p, format!("A {SPOILER_MASK} message"));
}

#[test]
fn matrix_uri_safe_href_and_autolink() {
    assert_eq!(
        safe_href("matrix:r/fedora:fedoraproject.org"),
        "matrix:r/fedora:fedoraproject.org"
    );
    let doc = parse(
        "Join matrix:r/fedora:fedoraproject.org or [dm](matrix:u/alice:matrix.org)",
        true,
    );
    let found = links(&doc);
    assert!(found.contains(&"matrix:r/fedora:fedoraproject.org".to_string()));
    assert!(found.contains(&"matrix:u/alice:matrix.org".to_string()));
}
