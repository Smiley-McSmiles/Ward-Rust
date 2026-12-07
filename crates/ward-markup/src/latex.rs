//! Native LaTeX math lexer, recursive AST, Unicode text renderer, Pango markup renderer,
//! and standalone SVG layout renderer (mirrors `ward/core/markup/latex.py`).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

// --------------------------------------------------------------------------------------------------------- AST

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MathNode {
    Seq(Vec<MathNode>),
    Text {
        text: String,
        italic: bool,
        bold: bool,
        mono: bool,
    },
    SubSup {
        base: Box<MathNode>,
        sub: Option<Box<MathNode>>,
        sup: Option<Box<MathNode>>,
    },
    Frac {
        num: Box<MathNode>,
        den: Box<MathNode>,
    },
    Sqrt {
        radicand: Box<MathNode>,
        index: Option<Box<MathNode>>,
    },
    BigOp {
        symbol: String,
        sub: Option<Box<MathNode>>,
        sup: Option<Box<MathNode>>,
        is_text: bool,
    },
    Accent {
        kind: String,
        body: Box<MathNode>,
    },
    Matrix {
        rows: Vec<Vec<MathNode>>,
        left: String,
        right: String,
    },
}

impl MathNode {
    pub fn plain(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            italic: false,
            bold: false,
            mono: false,
        }
    }

    pub fn is_empty_text(&self) -> bool {
        matches!(self, Self::Text { text, .. } if text.is_empty())
    }
}

// ----------------------------------------------------------------------------------------------------- Symbols

static SYMBOLS: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    HashMap::from([
        // Greek lowercase
        ("alpha", "α"), ("beta", "β"), ("gamma", "γ"), ("delta", "δ"), ("epsilon", "ϵ"),
        ("varepsilon", "ε"), ("zeta", "ζ"), ("eta", "η"), ("theta", "θ"), ("vartheta", "ϑ"),
        ("iota", "ι"), ("kappa", "κ"), ("lambda", "λ"), ("mu", "μ"), ("nu", "ν"), ("xi", "ξ"),
        ("omicron", "ο"), ("pi", "π"), ("varpi", "ϖ"), ("rho", "ρ"), ("varrho", "ϱ"),
        ("sigma", "σ"), ("varsigma", "ς"), ("tau", "τ"), ("upsilon", "υ"), ("phi", "ϕ"),
        ("varphi", "φ"), ("chi", "χ"), ("psi", "ψ"), ("omega", "ω"),
        // Greek uppercase
        ("Gamma", "Γ"), ("Delta", "Δ"), ("Theta", "Θ"), ("Lambda", "Λ"), ("Xi", "Ξ"),
        ("Pi", "Π"), ("Sigma", "Σ"), ("Upsilon", "Υ"), ("Phi", "Φ"), ("Psi", "Ψ"), ("Omega", "Ω"),
        // Binary operators & punctuation
        ("pm", "±"), ("mp", "∓"), ("times", "×"), ("div", "÷"), ("cdot", "·"), ("cdots", "⋯"),
        ("ldots", "…"), ("dots", "…"), ("vdots", "⋮"), ("ddots", "⋱"), ("ast", "∗"), ("star", "⋆"),
        ("circ", "∘"), ("bullet", "•"), ("oplus", "⊕"), ("ominus", "⊖"), ("otimes", "⊗"),
        ("oslash", "⊘"), ("odot", "⊙"), ("dagger", "†"), ("ddagger", "‡"), ("setminus", "∖"),
        ("wr", "≀"), ("amalg", "⨿"), ("diamond", "⋄"), ("triangle", "△"),
        // Relations
        ("le", "≤"), ("leq", "≤"), ("leqslant", "≤"), ("ge", "≥"), ("geq", "≥"), ("geqslant", "≥"),
        ("ne", "≠"), ("neq", "≠"), ("approx", "≈"), ("equiv", "≡"), ("sim", "∼"), ("simeq", "≃"),
        ("cong", "≅"), ("propto", "∝"), ("ll", "≪"), ("gg", "≫"), ("prec", "≺"), ("succ", "≻"),
        ("preceq", "⪯"), ("succeq", "⪰"), ("subset", "⊂"), ("supset", "⊃"), ("subseteq", "⊆"),
        ("supseteq", "⊇"), ("nsubseteq", "⊈"), ("nsupseteq", "⊉"), ("in", "∈"), ("notin", "∉"),
        ("ni", "∋"), ("owns", "∋"), ("mid", "∣"), ("nmid", "∤"), ("parallel", "∥"), ("perp", "⊥"),
        ("models", "⊨"), ("vdash", "⊢"), ("dashv", "⊣"), ("asymp", "≍"), ("doteq", "≐"),
        ("triangleq", "≜"), ("colon", ":"),
        // Set & logic
        ("cup", "∪"), ("cap", "∩"), ("uplus", "⊎"), ("sqcap", "⊓"), ("sqcup", "⊔"),
        ("emptyset", "∅"), ("varnothing", "∅"), ("forall", "∀"), ("exists", "∃"), ("nexists", "∄"),
        ("neg", "¬"), ("lnot", "¬"), ("land", "∧"), ("wedge", "∧"), ("lor", "∨"), ("vee", "∨"),
        ("top", "⊤"), ("bot", "⊥"), ("therefore", "∴"), ("because", "∵"), ("qed", "∎"),
        // Arrows
        ("to", "→"), ("rightarrow", "→"), ("leftarrow", "←"), ("gets", "←"),
        ("leftrightarrow", "↔"), ("Rightarrow", "⇒"), ("Leftarrow", "⇐"),
        ("Leftrightarrow", "⇔"), ("implies", "⟹"), ("impliedby", "⟸"), ("iff", "⟺"),
        ("longrightarrow", "⟶"), ("longleftarrow", "⟵"), ("longleftrightarrow", "⟷"),
        ("mapsto", "↦"), ("longmapsto", "⟼"), ("uparrow", "↑"), ("downarrow", "↓"),
        ("updownarrow", "↕"), ("Uparrow", "⇑"), ("Downarrow", "⇓"), ("nearrow", "↗"),
        ("searrow", "↘"), ("swarrow", "↙"), ("nwarrow", "↖"), ("hookrightarrow", "↪"),
        ("hookleftarrow", "↩"), ("rightharpoonup", "⇀"), ("rightharpoondown", "⇁"),
        // Calculus & misc math
        ("infty", "∞"), ("partial", "∂"), ("nabla", "∇"), ("prime", "′"), ("degree", "°"),
        ("angle", "∠"), ("measuredangle", "∡"), ("hbar", "ℏ"), ("ell", "ℓ"), ("wp", "℘"),
        ("Re", "ℜ"), ("Im", "ℑ"), ("aleph", "ℵ"), ("beth", "ℶ"), ("gimel", "ℷ"),
        ("imath", "ı"), ("jmath", "ȷ"), ("flat", "♭"), ("natural", "♮"), ("sharp", "♯"),
        ("clubsuit", "♣"), ("diamondsuit", "♢"), ("heartsuit", "♡"), ("spadesuit", "♠"),
        ("checkmark", "✓"),
        // Delimiters & spaces
        ("langle", "⟨"), ("rangle", "⟩"), ("lceil", "⌈"), ("rceil", "⌉"),
        ("lfloor", "⌊"), ("rfloor", "⌋"), ("lbrace", "{"), ("rbrace", "}"),
        ("vert", "|"), ("Vert", "‖"), ("backslash", "\\"),
        ("quad", "  "), ("qquad", "    "), (",", " "), (";", " "), (":", " "), ("!", ""), (" ", " "),
        ("{", "{"), ("}", "}"), ("%", "%"), ("$", "$"), ("&", "&"), ("#", "#"), ("_", "_"),
    ])
});

static SPACED_SYMBOLS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "pm", "mp", "times", "div", "cdot", "ast", "star", "circ",
        "oplus", "ominus", "otimes", "oslash", "odot", "setminus",
        "cup", "cap", "uplus", "sqcap", "sqcup", "land", "wedge", "lor", "vee",
        "le", "leq", "leqslant", "ge", "geq", "geqslant", "ne", "neq",
        "approx", "equiv", "sim", "simeq", "cong", "propto", "ll", "gg",
        "prec", "succ", "preceq", "succeq", "subset", "supset", "subseteq", "supseteq",
        "nsubseteq", "nsupseteq", "in", "notin", "ni", "owns", "mid", "nmid",
        "parallel", "perp", "models", "vdash", "dashv", "asymp", "doteq", "triangleq",
        "to", "rightarrow", "leftarrow", "gets", "leftrightarrow",
        "Rightarrow", "Leftarrow", "Leftrightarrow", "implies", "impliedby", "iff",
        "longrightarrow", "longleftarrow", "longleftrightarrow", "mapsto", "longmapsto",
    ])
});

static BIG_OPS: LazyLock<HashMap<&'static str, (&'static str, bool)>> = LazyLock::new(|| {
    HashMap::from([
        ("sum", ("∑", false)),
        ("prod", ("∏", false)),
        ("coprod", ("∐", false)),
        ("int", ("∫", false)),
        ("iint", ("∬", false)),
        ("iiint", ("∭", false)),
        ("oint", ("∮", false)),
        ("bigcup", ("⋃", false)),
        ("bigcap", ("⋂", false)),
        ("bigvee", ("⋁", false)),
        ("bigwedge", ("⋀", false)),
        ("bigoplus", ("⨁", false)),
        ("bigotimes", ("⨂", false)),
        ("lim", ("lim", true)),
        ("limsup", ("lim sup", true)),
        ("liminf", ("lim inf", true)),
        ("sup", ("sup", true)),
        ("inf", ("inf", true)),
        ("max", ("max", true)),
        ("min", ("min", true)),
        ("argmax", ("arg max", true)),
        ("argmin", ("arg min", true)),
    ])
});

static FUNCTIONS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "sin", "cos", "tan", "cot", "sec", "csc",
        "arcsin", "arccos", "arctan", "sinh", "cosh", "tanh", "coth",
        "log", "ln", "lg", "exp", "det", "dim", "gcd", "hom", "ker",
        "deg", "arg", "Pr", "mod", "bmod", "pmod", "tr", "rank", "span",
    ])
});

fn blackboard_char(ch: char) -> char {
    match ch {
        'A' => '𝔸', 'B' => '𝔹', 'C' => 'ℂ', 'D' => '𝔻', 'E' => '𝔼', 'F' => '𝔽', 'G' => '𝔾',
        'H' => 'ℍ', 'I' => '𝕀', 'J' => '𝕁', 'K' => '𝕂', 'L' => '𝕃', 'M' => '𝕄', 'N' => 'ℕ',
        'O' => '𝕆', 'P' => 'ℙ', 'Q' => 'ℚ', 'R' => 'ℝ', 'S' => '𝕊', 'T' => '𝕋', 'U' => '𝕌',
        'V' => '𝕍', 'W' => '𝕎', 'X' => '𝕏', 'Y' => '𝕐', 'Z' => 'ℤ',
        other => other,
    }
}

fn calligraphic_char(ch: char) -> char {
    match ch {
        'A' => '𝒜', 'B' => 'ℬ', 'C' => '𝒞', 'D' => '𝒟', 'E' => 'ℰ', 'F' => 'ℱ', 'G' => '𝒢',
        'H' => 'ℋ', 'I' => 'ℐ', 'J' => '𝒥', 'K' => '𝒦', 'L' => 'ℒ', 'M' => 'ℳ', 'N' => '𝒩',
        'O' => '𝒪', 'P' => '𝒫', 'Q' => '𝒬', 'R' => 'ℛ', 'S' => '𝒮', 'T' => '𝒯', 'U' => '𝒰',
        'V' => '𝒱', 'W' => '𝒲', 'X' => '𝒳', 'Y' => '𝒴', 'Z' => '𝒵',
        other => other,
    }
}

fn combining_accent(kind: &str) -> Option<&'static str> {
    match kind {
        "hat" | "widehat" => Some("\u{0302}"),
        "bar" | "overline" => Some("\u{0304}"),
        "vec" => Some("\u{20d7}"),
        "tilde" | "widetilde" => Some("\u{0303}"),
        "dot" => Some("\u{0307}"),
        "ddot" => Some("\u{0308}"),
        "acute" => Some("\u{0301}"),
        "grave" => Some("\u{0300}"),
        "check" => Some("\u{030c}"),
        "breve" => Some("\u{0306}"),
        "underline" => Some("\u{0332}"),
        _ => None,
    }
}

fn matrix_delims(env: &str) -> (&'static str, &'static str) {
    match env {
        "pmatrix" | "smallmatrix" => ("(", ")"),
        "bmatrix" => ("[", "]"),
        "Bmatrix" => ("{", "}"),
        "vmatrix" => ("|", "|"),
        "Vmatrix" => ("‖", "‖"),
        "cases" | "dcases" => ("{", ""),
        _ => ("", ""),
    }
}

fn sup_char(ch: char) -> Option<char> {
    match ch {
        '0' => Some('⁰'), '1' => Some('¹'), '2' => Some('²'), '3' => Some('³'),
        '4' => Some('⁴'), '5' => Some('⁵'), '6' => Some('⁶'), '7' => Some('⁷'),
        '8' => Some('⁸'), '9' => Some('⁹'), '+' => Some('⁺'), '-' => Some('⁻'),
        '=' => Some('⁼'), '(' => Some('⁽'), ')' => Some('⁾'), 'n' => Some('ⁿ'),
        'i' => Some('ⁱ'), 'j' => Some('ʲ'), 'k' => Some('ᵏ'), 'a' => Some('ᵃ'),
        'b' => Some('ᵇ'), 'd' => Some('ᵈ'), 'e' => Some('ᵉ'), 'f' => Some('ᶠ'),
        'g' => Some('ᵍ'), 'h' => Some('ʰ'), 'l' => Some('ˡ'), 'm' => Some('ᵐ'),
        'o' => Some('ᵒ'), 'p' => Some('ᵖ'), 'r' => Some('ʳ'), 's' => Some('ˢ'),
        't' => Some('ᵗ'), 'u' => Some('ᵘ'), 'v' => Some('ᵛ'), 'w' => Some('ʷ'),
        'x' => Some('ˣ'), 'y' => Some('ʸ'), 'z' => Some('ᶻ'),
        'A' => Some('ᴬ'), 'B' => Some('ᴮ'), 'D' => Some('ᴰ'), 'E' => Some('ᴱ'),
        'G' => Some('ᴳ'), 'H' => Some('ᴴ'), 'I' => Some('ᴵ'), 'J' => Some('ᴶ'),
        'K' => Some('ᴷ'), 'L' => Some('ᴸ'), 'M' => Some('ᴹ'), 'N' => Some('ᴺ'),
        'O' => Some('ᴼ'), 'P' => Some('ᴾ'), 'R' => Some('ᴿ'), 'T' => Some('ᵀ'),
        'U' => Some('ᵁ'), 'V' => Some('ⱽ'), 'W' => Some('ᵂ'),
        _ => None,
    }
}

fn sub_char(ch: char) -> Option<char> {
    match ch {
        '0' => Some('₀'), '1' => Some('₁'), '2' => Some('₂'), '3' => Some('₃'),
        '4' => Some('₄'), '5' => Some('₅'), '6' => Some('₆'), '7' => Some('₇'),
        '8' => Some('₈'), '9' => Some('₉'), '+' => Some('₊'), '-' => Some('₋'),
        '=' => Some('₌'), '(' => Some('₍'), ')' => Some('₎'), 'a' => Some('ₐ'),
        'e' => Some('ₑ'), 'o' => Some('ₒ'), 'x' => Some('ₓ'), 'h' => Some('ₕ'),
        'k' => Some('ₖ'), 'l' => Some('ₗ'), 'm' => Some('ₘ'), 'n' => Some('ₙ'),
        'p' => Some('ₚ'), 's' => Some('ₛ'), 't' => Some('ₜ'), 'i' => Some('ᵢ'),
        'j' => Some('ⱼ'), 'r' => Some('ᵣ'), 'u' => Some('ᵤ'), 'v' => Some('ᵥ'),
        _ => None,
    }
}

// ------------------------------------------------------------------------------------------------------ Parser

struct Parser<'a> {
    s: &'a str,
    i: usize, // byte offset (always at UTF-8 char boundary)
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self { s: src, i: 0 }
    }

    fn peek(&self) -> Option<char> {
        self.s[self.i..].chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.i += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.i += c.len_utf8();
            } else {
                break;
            }
        }
    }

    fn read_cmd(&mut self) -> String {
        // assumes current char is '\\'
        self.i += 1;
        let Some(ch) = self.peek() else {
            return String::new();
        };
        if ch.is_alphabetic() {
            let start = self.i;
            while let Some(c) = self.peek() {
                if c.is_alphabetic() || c == '*' {
                    self.i += c.len_utf8();
                } else {
                    break;
                }
            }
            self.s[start..self.i].to_string()
        } else {
            self.i += ch.len_utf8();
            ch.to_string()
        }
    }

    fn read_group_raw(&mut self) -> String {
        self.skip_ws();
        let Some(first) = self.peek() else {
            return String::new();
        };
        if first != '{' {
            if first == '\\' {
                return format!("\\{}", self.read_cmd());
            }
            self.next_char();
            return first.to_string();
        }
        self.i += 1;
        let mut depth = 1usize;
        let start = self.i;
        while self.i < self.s.len() && depth > 0 {
            let ch = self.peek().expect("within bounds");
            if ch == '\\' {
                self.i += 1;
                if let Some(esc) = self.peek() {
                    self.i += esc.len_utf8();
                }
                continue;
            }
            if ch == '{' {
                depth += 1;
                self.i += 1;
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    let out = self.s[start..self.i].to_string();
                    self.i += 1;
                    return out;
                }
                self.i += 1;
            } else {
                self.i += ch.len_utf8();
            }
        }
        self.s[start..self.i].to_string()
    }

    fn read_bracket_raw(&mut self) -> Option<String> {
        self.skip_ws();
        if self.peek() != Some('[') {
            return None;
        }
        self.i += 1;
        let mut depth = 1usize;
        let start = self.i;
        while self.i < self.s.len() && depth > 0 {
            let ch = self.peek().expect("within bounds");
            if ch == '\\' {
                self.i += 1;
                if let Some(esc) = self.peek() {
                    self.i += esc.len_utf8();
                }
                continue;
            }
            if ch == '[' {
                depth += 1;
                self.i += 1;
            } else if ch == ']' {
                depth -= 1;
                if depth == 0 {
                    let out = self.s[start..self.i].to_string();
                    self.i += 1;
                    return Some(out);
                }
                self.i += 1;
            } else {
                self.i += ch.len_utf8();
            }
        }
        Some(self.s[start..self.i].to_string())
    }

    fn read_arg(&mut self) -> MathNode {
        self.skip_ws();
        if self.i >= self.s.len() {
            return MathNode::plain("");
        }
        if self.peek() == Some('{') {
            self.i += 1;
            let node = self.parse_until(Some('}'));
            if self.peek() == Some('}') {
                self.i += 1;
            }
            return node;
        }
        self.parse_atom(true).0.unwrap_or_else(|| MathNode::plain(""))
    }

    fn read_scripts(&mut self) -> (Option<MathNode>, Option<MathNode>) {
        let mut sub: Option<MathNode> = None;
        let mut sup: Option<MathNode> = None;
        loop {
            let save = self.i;
            self.skip_ws();
            match self.peek() {
                Some('_') if sub.is_none() => {
                    self.i += 1;
                    sub = Some(self.read_arg());
                }
                Some('^') if sup.is_none() => {
                    self.i += 1;
                    sup = Some(self.read_arg());
                }
                Some('\'') => {
                    let mut primes = String::new();
                    while self.peek() == Some('\'') {
                        primes.push('′');
                        self.i += 1;
                    }
                    let pnode = MathNode::plain(primes);
                    sup = Some(match sup {
                        None => pnode,
                        Some(prev) => MathNode::Seq(vec![prev, pnode]),
                    });
                }
                _ => {
                    self.i = save;
                    break;
                }
            }
        }
        (sub, sup)
    }

    fn parse_until(&mut self, stop_char: Option<char>) -> MathNode {
        let mut items: Vec<MathNode> = Vec::new();
        let mut expect_operand = true;

        while let Some(c) = self.peek() {
            if stop_char == Some(c) {
                break;
            }
            if c.is_whitespace() {
                self.i += c.len_utf8();
                continue;
            }
            let (maybe_atom, mut next_expect) = self.parse_atom(expect_operand);
            let Some(mut atom) = maybe_atom else {
                break;
            };
            let (sub, sup) = self.read_scripts();
            if sub.is_some() || sup.is_some() {
                match atom {
                    MathNode::BigOp {
                        symbol,
                        sub: None,
                        sup: None,
                        is_text,
                    } => {
                        atom = MathNode::BigOp {
                            symbol,
                            sub: sub.map(Box::new),
                            sup: sup.map(Box::new),
                            is_text,
                        };
                    }
                    other => {
                        atom = MathNode::SubSup {
                            base: Box::new(other),
                            sub: sub.map(Box::new),
                            sup: sup.map(Box::new),
                        };
                        next_expect = false;
                    }
                }
            }
            items.push(atom);
            expect_operand = next_expect;
        }

        match items.len() {
            0 => MathNode::plain(""),
            1 => items.pop().expect("len == 1"),
            _ => MathNode::Seq(items),
        }
    }

    fn parse_environment(&mut self, env: &str) -> MathNode {
        if env == "array" {
            let _ = self.read_group_raw();
        }
        let end_tag = format!("\\end{{{env}}}");
        let body = if let Some(rel) = self.s[self.i..].find(&end_tag) {
            let end_pos = self.i + rel;
            let b = &self.s[self.i..end_pos];
            self.i = end_pos + end_tag.len();
            b
        } else {
            let b = &self.s[self.i..];
            self.i = self.s.len();
            b
        };

        let raw_rows = split_top_level(body, "\\\\");
        let mut rows = Vec::new();
        for raw_row in raw_rows {
            if raw_row.trim().is_empty() {
                continue;
            }
            let cells = split_top_level(&raw_row, "&")
                .into_iter()
                .map(|cell| Parser::new(&cell).parse_until(None))
                .collect();
            rows.push(cells);
        }
        let (left, right) = matrix_delims(env);
        MathNode::Matrix {
            rows,
            left: left.to_string(),
            right: right.to_string(),
        }
    }

    fn parse_atom(&mut self, expect_operand: bool) -> (Option<MathNode>, bool) {
        let Some(c) = self.peek() else {
            return (None, expect_operand);
        };
        if c == '{' {
            self.i += 1;
            let node = self.parse_until(Some('}'));
            if self.peek() == Some('}') {
                self.i += 1;
            }
            return (Some(node), false);
        }
        if c == '}' {
            return (None, expect_operand);
        }
        if c == '~' {
            self.i += 1;
            return (Some(MathNode::plain(" ")), expect_operand);
        }
        if c == '\\' {
            let cmd = self.read_cmd();
            if cmd.is_empty() {
                return (Some(MathNode::plain("\\")), false);
            }
            if cmd == "\\" {
                return (Some(MathNode::plain("\n")), true);
            }
            if cmd == "begin" {
                let env = self.read_group_raw().trim().to_string();
                return (Some(self.parse_environment(&env)), false);
            }
            if matches!(cmd.as_str(), "frac" | "dfrac" | "tfrac" | "cfrac") {
                let num = self.read_arg();
                let den = self.read_arg();
                return (
                    Some(MathNode::Frac {
                        num: Box::new(num),
                        den: Box::new(den),
                    }),
                    false,
                );
            }
            if matches!(cmd.as_str(), "binom" | "dbinom" | "tbinom") {
                let top = self.read_arg();
                let bot = self.read_arg();
                return (
                    Some(MathNode::Matrix {
                        rows: vec![vec![top], vec![bot]],
                        left: "(".to_string(),
                        right: ")".to_string(),
                    }),
                    false,
                );
            }
            if cmd == "sqrt" {
                let idx_raw = self.read_bracket_raw();
                let rad = self.read_arg();
                let idx = idx_raw.map(|r| Box::new(Parser::new(&r).parse_until(None)));
                return (
                    Some(MathNode::Sqrt {
                        radicand: Box::new(rad),
                        index: idx,
                    }),
                    false,
                );
            }
            if matches!(
                cmd.as_str(),
                "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr"
            ) {
                self.skip_ws();
                let Some(next) = self.peek() else {
                    return (Some(MathNode::plain("")), expect_operand);
                };
                if next == '.' {
                    self.i += 1;
                    return (Some(MathNode::plain("")), expect_operand);
                }
                if next == '\\' {
                    let dcmd = self.read_cmd();
                    let sym = SYMBOLS.get(dcmd.as_str()).copied().unwrap_or(&dcmd);
                    return (
                        Some(MathNode::plain(sym)),
                        matches!(cmd.as_str(), "left" | "bigl" | "Bigl"),
                    );
                }
                self.next_char();
                return (Some(MathNode::plain(next.to_string())), matches!(next, '(' | '[' | '{'));
            }
            if matches!(
                cmd.as_str(),
                "text" | "textrm" | "mathrm" | "operatorname" | "mbox" | "hbox"
            ) {
                let raw = self.read_group_raw();
                return (Some(MathNode::plain(raw)), false);
            }
            if matches!(cmd.as_str(), "mathbf" | "textbf" | "boldsymbol" | "bm") {
                let raw = self.read_group_raw();
                return (
                    Some(MathNode::Text {
                        text: render_latex_unicode(&raw),
                        italic: false,
                        bold: true,
                        mono: false,
                    }),
                    false,
                );
            }
            if matches!(cmd.as_str(), "mathit" | "textit") {
                let raw = self.read_group_raw();
                return (
                    Some(MathNode::Text {
                        text: render_latex_unicode(&raw),
                        italic: true,
                        bold: false,
                        mono: false,
                    }),
                    false,
                );
            }
            if matches!(cmd.as_str(), "texttt" | "mathtt") {
                let raw = self.read_group_raw();
                return (
                    Some(MathNode::Text {
                        text: raw,
                        italic: false,
                        bold: false,
                        mono: true,
                    }),
                    false,
                );
            }
            if cmd == "mathbb" {
                let raw = self.read_group_raw();
                let mapped: String = raw.chars().map(blackboard_char).collect();
                return (Some(MathNode::plain(mapped)), false);
            }
            if matches!(cmd.as_str(), "mathcal" | "mathscr") {
                let raw = self.read_group_raw();
                let mapped: String = raw.chars().map(calligraphic_char).collect();
                return (Some(MathNode::plain(mapped)), false);
            }
            if combining_accent(&cmd).is_some() {
                let body = self.read_arg();
                return (
                    Some(MathNode::Accent {
                        kind: cmd,
                        body: Box::new(body),
                    }),
                    false,
                );
            }
            if matches!(
                cmd.as_str(),
                "limits" | "nolimits" | "displaystyle" | "textstyle" | "scriptstyle" | "nonumber" | "notag"
            ) {
                return (Some(MathNode::plain("")), expect_operand);
            }
            if cmd == "color" || cmd == "textcolor" {
                let _ = self.read_group_raw();
                return if cmd == "textcolor" {
                    (Some(self.read_arg()), false)
                } else {
                    (Some(MathNode::plain("")), expect_operand)
                };
            }
            if let Some(&(sym, is_text)) = BIG_OPS.get(cmd.as_str()) {
                return (
                    Some(MathNode::BigOp {
                        symbol: sym.to_string(),
                        sub: None,
                        sup: None,
                        is_text,
                    }),
                    true,
                );
            }
            if FUNCTIONS.contains(cmd.as_str()) {
                return (Some(MathNode::plain(cmd)), true);
            }
            if let Some(&sym) = SYMBOLS.get(cmd.as_str()) {
                if SPACED_SYMBOLS.contains(cmd.as_str()) {
                    if expect_operand && (cmd == "pm" || cmd == "mp") {
                        return (Some(MathNode::plain(sym)), true);
                    }
                    return (Some(MathNode::plain(format!(" {sym} "))), true);
                }
                return (Some(MathNode::plain(sym)), false);
            }
            return (Some(MathNode::plain(cmd)), false);
        }

        if c == '-' {
            self.i += 1;
            return (
                Some(MathNode::plain(if expect_operand { "−" } else { " − " })),
                true,
            );
        }
        if c == '+' {
            self.i += 1;
            return (
                Some(MathNode::plain(if expect_operand { "+" } else { " + " })),
                true,
            );
        }
        if matches!(c, '=' | '<' | '>') {
            self.i += 1;
            return (Some(MathNode::plain(format!(" {c} "))), true);
        }
        if matches!(c, ',' | ';') {
            self.i += 1;
            return (Some(MathNode::plain(format!("{c} "))), true);
        }
        if matches!(c, '(' | '[') {
            self.i += 1;
            return (Some(MathNode::plain(c.to_string())), true);
        }
        if c.is_alphabetic() {
            self.i += c.len_utf8();
            return (
                Some(MathNode::Text {
                    text: c.to_string(),
                    italic: true,
                    bold: false,
                    mono: false,
                }),
                false,
            );
        }
        if c.is_ascii_digit() {
            let start = self.i;
            while let Some(d) = self.peek() {
                if d.is_ascii_digit() || d == '.' {
                    self.i += 1;
                } else {
                    break;
                }
            }
            return (Some(MathNode::plain(&self.s[start..self.i])), false);
        }

        self.i += c.len_utf8();
        (Some(MathNode::plain(c.to_string())), false)
    }
}

fn split_top_level(text: &str, sep: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut buf = String::new();
    let mut i = 0usize;
    let bytes = text.as_bytes();
    let sep_bytes = sep.as_bytes();

    while i < bytes.len() {
        if depth == 0 && bytes[i..].starts_with(sep_bytes) {
            out.push(std::mem::take(&mut buf));
            i += sep_bytes.len();
            continue;
        }
        let ch = text[i..].chars().next().expect("valid char boundary");
        if ch == '{' {
            depth += 1;
        } else if ch == '}' && depth > 0 {
            depth -= 1;
        }
        buf.push(ch);
        i += ch.len_utf8();
    }
    out.push(buf);
    out
}

/// Parse a LaTeX math expression into a `MathNode` AST.
pub fn parse_latex(src: &str) -> MathNode {
    Parser::new(src.trim()).parse_until(None)
}

// --------------------------------------------------------------------------------------------- Plain Unicode

fn to_script_unicode(text: &str, sup: bool, prefix: &str) -> String {
    let t = text.trim();
    if t.is_empty() {
        return String::new();
    }
    let mut mapped = String::with_capacity(t.len());
    let mut all_mapped = true;
    for ch in t.chars() {
        if ch.is_whitespace() {
            mapped.push(ch);
        } else if let Some(m) = if sup { sup_char(ch) } else { sub_char(ch) } {
            mapped.push(m);
        } else {
            all_mapped = false;
            mapped.push(ch);
        }
    }
    if all_mapped {
        return mapped;
    }
    if t.chars().count() > 1 {
        format!("{prefix}({t})")
    } else {
        format!("{prefix}{t}")
    }
}

fn node_unicode(node: &MathNode) -> String {
    match node {
        MathNode::Text { text, .. } => text.clone(),
        MathNode::Seq(items) => items.iter().map(node_unicode).collect(),
        MathNode::SubSup { base, sub, sup } => {
            let b = node_unicode(base);
            let sub_s = sub
                .as_ref()
                .map(|n| to_script_unicode(&node_unicode(n), false, "_"))
                .unwrap_or_default();
            let sup_s = sup
                .as_ref()
                .map(|n| to_script_unicode(&node_unicode(n), true, "^"))
                .unwrap_or_default();
            format!("{b}{sub_s}{sup_s}")
        }
        MathNode::Frac { num, den } => {
            let num_s = node_unicode(num).trim().to_string();
            let den_s = node_unicode(den).trim().to_string();
            let n_str = if num_s.chars().any(|c| " +-−".contains(c)) && num_s.chars().count() > 2 {
                format!("({num_s})")
            } else {
                num_s
            };
            let d_str = if den_s.chars().any(|c| " +-−".contains(c)) && den_s.chars().count() > 2 {
                format!("({den_s})")
            } else {
                den_s
            };
            format!("{n_str}/{d_str}")
        }
        MathNode::Sqrt { radicand, index } => {
            let rad = node_unicode(radicand).trim().to_string();
            let idx = index
                .as_ref()
                .map(|n| to_script_unicode(&node_unicode(n), true, ""))
                .unwrap_or_default();
            if rad.chars().count() > 1 {
                format!("{idx}√({rad})")
            } else {
                format!("{idx}√{rad}")
            }
        }
        MathNode::BigOp {
            symbol, sub, sup, ..
        } => {
            let sub_s = sub
                .as_ref()
                .map(|n| to_script_unicode(&node_unicode(n), false, "_"))
                .unwrap_or_default();
            let sup_s = sup
                .as_ref()
                .map(|n| to_script_unicode(&node_unicode(n), true, "^"))
                .unwrap_or_default();
            format!("{symbol}{sub_s}{sup_s} ")
        }
        MathNode::Accent { kind, body } => {
            let b = node_unicode(body).trim().to_string();
            let Some(comb) = combining_accent(kind) else {
                return b;
            };
            if b.chars().count() == 1 {
                format!("{b}{comb}")
            } else {
                let mut out = String::new();
                for ch in b.chars() {
                    out.push(ch);
                    if !ch.is_whitespace() {
                        out.push_str(comb);
                    }
                }
                out
            }
        }
        MathNode::Matrix { rows, left, right } => {
            let row_strs: Vec<String> = rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|c| node_unicode(c).trim().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .collect();
            format!("{left}{}{right}", row_strs.join("; "))
        }
    }
}

/// Convert a LaTeX math expression into clean readable Unicode text.
pub fn render_latex_unicode(expr: &str) -> String {
    node_unicode(&parse_latex(expr))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// --------------------------------------------------------------------------------------------- Pango Markup

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

fn node_pango(node: &MathNode) -> String {
    match node {
        MathNode::Text {
            text,
            italic,
            bold,
            mono,
        } => {
            let esc = xml_escape(text);
            if esc.is_empty() {
                return String::new();
            }
            if *mono {
                return format!("<tt>{esc}</tt>");
            }
            match (*bold, *italic) {
                (true, true) => format!("<b><i>{esc}</i></b>"),
                (true, false) => format!("<b>{esc}</b>"),
                (false, true) => format!("<i>{esc}</i>"),
                (false, false) => esc,
            }
        }
        MathNode::Seq(items) => items.iter().map(node_pango).collect(),
        MathNode::SubSup { base, sub, sup } => {
            let b = node_pango(base);
            let sub_s = sub
                .as_ref()
                .map(|n| format!("<sub>{}</sub>", node_pango(n)))
                .unwrap_or_default();
            let sup_s = sup
                .as_ref()
                .map(|n| format!("<sup>{}</sup>", node_pango(n)))
                .unwrap_or_default();
            format!("{b}{sub_s}{sup_s}")
        }
        MathNode::Frac { num, den } => {
            let num_p = node_pango(num).trim().to_string();
            let den_p = node_pango(den).trim().to_string();
            let num_plain = node_unicode(num).trim().to_string();
            let den_plain = node_unicode(den).trim().to_string();
            let n_str = if num_plain.chars().any(|c| " +-−".contains(c)) && num_plain.chars().count() > 2 {
                format!("({num_p})")
            } else {
                num_p
            };
            let d_str = if den_plain.chars().any(|c| " +-−".contains(c)) && den_plain.chars().count() > 2 {
                format!("({den_p})")
            } else {
                den_p
            };
            format!("{n_str}/{d_str}")
        }
        MathNode::Sqrt { radicand, index } => {
            let rad = node_pango(radicand).trim().to_string();
            let rad_plain = node_unicode(radicand).trim().to_string();
            let idx = index
                .as_ref()
                .map(|n| format!("<sup>{}</sup>", node_pango(n)))
                .unwrap_or_default();
            if rad_plain.chars().count() > 1 {
                format!("{idx}√({rad})")
            } else {
                format!("{idx}√{rad}")
            }
        }
        MathNode::BigOp {
            symbol, sub, sup, ..
        } => {
            let sym = xml_escape(symbol);
            let sub_s = sub
                .as_ref()
                .map(|n| format!("<sub>{}</sub>", node_pango(n)))
                .unwrap_or_default();
            let sup_s = sup
                .as_ref()
                .map(|n| format!("<sup>{}</sup>", node_pango(n)))
                .unwrap_or_default();
            format!("{sym}{sub_s}{sup_s} ")
        }
        MathNode::Accent { kind, body } => {
            if kind == "underline" {
                return format!("<u>{}</u>", node_pango(body));
            }
            if kind == "overline" {
                return format!("<span overline='single'>{}</span>", node_pango(body));
            }
            let b = node_unicode(body).trim().to_string();
            let txt = if let Some(comb) = combining_accent(kind) {
                if b.chars().count() == 1 {
                    format!("{b}{comb}")
                } else {
                    let mut out = String::new();
                    for ch in b.chars() {
                        out.push(ch);
                        if !ch.is_whitespace() {
                            out.push_str(comb);
                        }
                    }
                    out
                }
            } else {
                b
            };
            let esc = xml_escape(&txt);
            if matches!(&**body, MathNode::Text { italic: true, .. }) {
                format!("<i>{esc}</i>")
            } else {
                esc
            }
        }
        MathNode::Matrix { rows, left, right } => {
            let row_strs: Vec<String> = rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|c| node_pango(c).trim().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .collect();
            format!(
                "{}{}{}",
                xml_escape(left),
                row_strs.join("; "),
                xml_escape(right)
            )
        }
    }
}

/// Convert inline LaTeX math into Pango markup.
pub fn render_latex_pango(expr: &str) -> String {
    let inner = node_pango(&parse_latex(expr)).trim().to_string();
    format!("<span font_family='serif'>{inner}</span>")
}

// --------------------------------------------------------------------------------------------- SVG Layout

#[derive(Debug, Clone)]
struct SvgBox {
    width: f64,
    height: f64,
    baseline: f64, // distance from top of box to math axis/baseline
    elems: Vec<String>,
}

impl SvgBox {
    fn empty() -> Self {
        Self {
            width: 0.0,
            height: 0.0,
            baseline: 0.0,
            elems: Vec::new(),
        }
    }

    fn shift(&self, dx: f64, dy: f64) -> Vec<String> {
        if self.elems.is_empty() {
            return Vec::new();
        }
        if dx == 0.0 && dy == 0.0 {
            return self.elems.clone();
        }
        vec![format!(
            "<g transform=\"translate({dx:.2},{dy:.2})\">{}</g>",
            self.elems.join("")
        )]
    }
}

fn char_advance(ch: char, font_size: f64) -> f64 {
    if ch == ' ' {
        return font_size * 0.28;
    }
    if ch.is_ascii_alphanumeric() {
        return font_size * 0.56;
    }
    if matches!(ch, '.' | ',' | ':' | ';' | '!' | '|' | '\'' | '′' | '(' | ')' | '[' | ']') {
        return font_size * 0.32;
    }
    if matches!(ch, '∑' | '∏' | '∐' | '∫' | '∬' | '∭' | '∮' | '⋃' | '⋂' | '⨁' | '⨂') {
        return font_size * 0.85;
    }
    font_size * 0.62
}

fn estimate_text_width(text: &str, font_size: f64) -> f64 {
    text.chars().map(|c| char_advance(c, font_size)).sum()
}

fn layout_svg(node: &MathNode, font_size: f64) -> SvgBox {
    let ascent = font_size * 0.80;
    let descent = font_size * 0.25;
    let axis = font_size * 0.30; // height of math axis above baseline

    match node {
        MathNode::Text {
            text,
            italic,
            bold,
            mono,
        } => {
            if text.is_empty() {
                return SvgBox::empty();
            }
            let w = estimate_text_width(text, font_size).max(font_size * 0.25);
            let h = ascent + descent;
            let family = if *mono {
                "monospace"
            } else {
                "serif"
            };
            let style = if *italic { "italic" } else { "normal" };
            let weight = if *bold { "bold" } else { "normal" };
            let esc = xml_escape(text);
            let elem = format!(
                "<text x=\"0\" y=\"{ascent:.2}\" font-family=\"{family}\" font-size=\"{font_size:.2}\" \
                 font-style=\"{style}\" font-weight=\"{weight}\" fill=\"currentColor\">{esc}</text>"
            );
            SvgBox {
                width: w,
                height: h,
                baseline: ascent,
                elems: vec![elem],
            }
        }

        MathNode::Seq(items) => {
            let children: Vec<SvgBox> = items
                .iter()
                .map(|n| layout_svg(n, font_size))
                .filter(|b| b.width > 0.0 || !b.elems.is_empty())
                .collect();
            if children.is_empty() {
                return SvgBox::empty();
            }
            let max_above = children.iter().map(|c| c.baseline).fold(0.0_f64, f64::max);
            let max_below = children
                .iter()
                .map(|c| c.height - c.baseline)
                .fold(0.0_f64, f64::max);
            let mut x = 0.0;
            let mut elems = Vec::new();
            for c in children {
                let dy = max_above - c.baseline;
                elems.extend(c.shift(x, dy));
                x += c.width;
            }
            SvgBox {
                width: x,
                height: max_above + max_below,
                baseline: max_above,
                elems,
            }
        }

        MathNode::SubSup { base, sub, sup } => {
            let b = layout_svg(base, font_size);
            let script_fs = (font_size * 0.72).max(8.0);
            let sub_b = sub.as_ref().map(|n| layout_svg(n, script_fs));
            let sup_b = sup.as_ref().map(|n| layout_svg(n, script_fs));

            let sup_shift = font_size * 0.38;
            let sub_shift = font_size * 0.25;

            let above_base = b.baseline;
            let above_sup = sup_b
                .as_ref()
                .map(|s| sup_shift + s.baseline)
                .unwrap_or(0.0);
            let max_above = above_base.max(above_sup);

            let below_base = b.height - b.baseline;
            let below_sub = sub_b
                .as_ref()
                .map(|s| sub_shift + (s.height - s.baseline))
                .unwrap_or(0.0);
            let max_below = below_base.max(below_sub);

            let mut elems = Vec::new();
            elems.extend(b.shift(0.0, max_above - b.baseline));
            let script_x = b.width + font_size * 0.06;
            let mut max_script_w = 0.0_f64;
            if let Some(s) = sup_b {
                max_script_w = max_script_w.max(s.width);
                let dy = max_above - sup_shift - s.baseline;
                elems.extend(s.shift(script_x, dy));
            }
            if let Some(s) = sub_b {
                max_script_w = max_script_w.max(s.width);
                let dy = max_above + sub_shift - s.baseline;
                elems.extend(s.shift(script_x, dy));
            }
            SvgBox {
                width: script_x + max_script_w,
                height: max_above + max_below,
                baseline: max_above,
                elems,
            }
        }

        MathNode::Frac { num, den } => {
            let inner_fs = (font_size * 0.88).max(8.0);
            let n_box = layout_svg(num, inner_fs);
            let d_box = layout_svg(den, inner_fs);
            let pad_x = font_size * 0.22;
            let gap = font_size * 0.16;
            let bar_w = n_box.width.max(d_box.width) + pad_x * 2.0;
            let bar_y = n_box.height + gap;
            let den_y = bar_y + gap;
            let total_h = den_y + d_box.height;

            let mut elems = Vec::new();
            elems.extend(n_box.shift((bar_w - n_box.width) / 2.0, 0.0));
            elems.push(format!(
                "<line x1=\"0\" y1=\"{bar_y:.2}\" x2=\"{bar_w:.2}\" y2=\"{bar_y:.2}\" \
                 stroke=\"currentColor\" stroke-width=\"{:.2}\"/>",
                (font_size * 0.07).max(1.0)
            ));
            elems.extend(d_box.shift((bar_w - d_box.width) / 2.0, den_y));

            SvgBox {
                width: bar_w,
                height: total_h,
                baseline: bar_y + axis,
                elems,
            }
        }

        MathNode::Sqrt { radicand, index } => {
            let rad = layout_svg(radicand, font_size);
            let hook_w = font_size * 0.55;
            let pad_top = font_size * 0.16;
            let pad_right = font_size * 0.12;
            let stroke_w = (font_size * 0.07).max(1.0);

            let idx_box = index
                .as_ref()
                .map(|n| layout_svg(n, (font_size * 0.65).max(7.5)));
            let idx_w = idx_box.as_ref().map_or(0.0, |b| b.width * 0.7);
            let rad_x = idx_w + hook_w;
            let rad_y = pad_top;
            let total_h = pad_top + rad.height;
            let total_w = rad_x + rad.width + pad_right;

            let mut elems = Vec::new();
            if let Some(ib) = idx_box {
                let iy = (total_h * 0.45 - ib.height).max(0.0);
                elems.extend(ib.shift(0.0, iy));
            }
            let x0 = idx_w;
            let x1 = x0 + hook_w * 0.25;
            let x2 = x0 + hook_w * 0.52;
            let x3 = rad_x;
            let y_mid = total_h * 0.58;
            let y_bot = total_h - stroke_w;
            let y_top = stroke_w * 0.8;
            elems.push(format!(
                "<path d=\"M {x0:.2} {y_mid:.2} L {x1:.2} {y_mid:.2} L {x2:.2} {y_bot:.2} \
                 L {x3:.2} {y_top:.2} L {total_w:.2} {y_top:.2}\" fill=\"none\" \
                 stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\" stroke-linejoin=\"round\"/>"
            ));
            elems.extend(rad.shift(rad_x, rad_y));

            SvgBox {
                width: total_w,
                height: total_h,
                baseline: rad_y + rad.baseline,
                elems,
            }
        }

        MathNode::BigOp {
            symbol,
            sub,
            sup,
            is_text,
        } => {
            let op_fs = if *is_text { font_size } else { font_size * 1.45 };
            let op_box = layout_svg(
                &MathNode::plain(symbol.as_str()),
                op_fs,
            );
            let lim_fs = (font_size * 0.68).max(7.5);
            let sup_box = sup.as_ref().map(|n| layout_svg(n, lim_fs));
            let sub_box = sub.as_ref().map(|n| layout_svg(n, lim_fs));

            let col_w = op_box
                .width
                .max(sup_box.as_ref().map_or(0.0, |b| b.width))
                .max(sub_box.as_ref().map_or(0.0, |b| b.width))
                + font_size * 0.2;

            let gap = font_size * 0.08;
            let mut y = 0.0;
            let mut elems = Vec::new();

            if let Some(sb) = sup_box {
                elems.extend(sb.shift((col_w - sb.width) / 2.0, y));
                y += sb.height + gap;
            }
            let op_y = y;
            let baseline = op_y + op_box.baseline;
            elems.extend(op_box.shift((col_w - op_box.width) / 2.0, op_y));
            y += op_box.height;
            if let Some(sb) = sub_box {
                y += gap;
                elems.extend(sb.shift((col_w - sb.width) / 2.0, y));
                y += sb.height;
            }

            SvgBox {
                width: col_w,
                height: y,
                baseline,
                elems,
            }
        }

        MathNode::Accent { kind, body } => {
            let b = layout_svg(body, font_size);
            let pad_top = if kind == "underline" { 0.0 } else { font_size * 0.24 };
            let pad_bot = if kind == "underline" { font_size * 0.14 } else { 0.0 };
            let stroke_w = (font_size * 0.065).max(1.0);
            let mut elems = Vec::new();
            elems.extend(b.shift(0.0, pad_top));

            let w = b.width.max(font_size * 0.4);
            if kind == "underline" {
                let y = b.height + font_size * 0.07;
                elems.push(format!(
                    "<line x1=\"0\" y1=\"{y:.2}\" x2=\"{w:.2}\" y2=\"{y:.2}\" \
                     stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>"
                ));
            } else if kind == "hat" || kind == "widehat" {
                let y_peak = stroke_w;
                let y_base = pad_top * 0.85;
                let mid = w / 2.0;
                elems.push(format!(
                    "<path d=\"M 0 {y_base:.2} L {mid:.2} {y_peak:.2} L {w:.2} {y_base:.2}\" \
                     fill=\"none\" stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>"
                ));
            } else if kind == "vec" {
                let y = pad_top * 0.45;
                let tip = (w - font_size * 0.18).max(0.0);
                let dy = font_size * 0.14;
                elems.push(format!(
                    "<path d=\"M 0 {y:.2} L {w:.2} {y:.2} M {tip:.2} {:.2} L {w:.2} {y:.2} L {tip:.2} {:.2}\" \
                     fill=\"none\" stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>",
                    y - dy,
                    y + dy
                ));
            } else {
                let y = pad_top * 0.45;
                elems.push(format!(
                    "<line x1=\"0\" y1=\"{y:.2}\" x2=\"{w:.2}\" y2=\"{y:.2}\" \
                     stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>"
                ));
            }

            SvgBox {
                width: w,
                height: pad_top + b.height + pad_bot,
                baseline: pad_top + b.baseline,
                elems,
            }
        }

        MathNode::Matrix { rows, left, right } => {
            if rows.is_empty() {
                return SvgBox::empty();
            }
            let cell_fs = (font_size * 0.90).max(8.0);
            let n_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
            let mut laid_out: Vec<Vec<SvgBox>> = Vec::with_capacity(rows.len());
            let mut col_widths = vec![0.0_f64; n_cols];
            let mut row_heights = vec![0.0_f64; rows.len()];

            for (r_idx, row) in rows.iter().enumerate() {
                let mut r_boxes = Vec::with_capacity(row.len());
                for (c_idx, cell) in row.iter().enumerate() {
                    let b = layout_svg(cell, cell_fs);
                    col_widths[c_idx] = col_widths[c_idx].max(b.width);
                    row_heights[r_idx] = row_heights[r_idx].max(b.height);
                    r_boxes.push(b);
                }
                laid_out.push(r_boxes);
            }

            let col_gap = font_size * 0.55;
            let row_gap = font_size * 0.30;
            let delim_w = if left.is_empty() { 0.0 } else { font_size * 0.45 };
            let rdelim_w = if right.is_empty() { 0.0 } else { font_size * 0.45 };

            let grid_w: f64 = col_widths.iter().sum::<f64>()
                + col_gap * (n_cols.saturating_sub(1) as f64);
            let grid_h: f64 = row_heights.iter().sum::<f64>()
                + row_gap * (rows.len().saturating_sub(1) as f64);
            let total_w = delim_w + grid_w + rdelim_w;
            let stroke_w = (font_size * 0.07).max(1.0);

            let mut elems = Vec::new();
            if !left.is_empty() {
                draw_delim(&mut elems, left, 0.0, delim_w, grid_h, stroke_w, true);
            }
            let mut y = 0.0;
            for (r_idx, row) in laid_out.into_iter().enumerate() {
                let rh = row_heights[r_idx];
                let mut x = delim_w;
                for (c_idx, cell) in row.into_iter().enumerate() {
                    let cw = col_widths[c_idx];
                    let cx = x + (cw - cell.width) / 2.0;
                    let cy = y + (rh - cell.height) / 2.0;
                    elems.extend(cell.shift(cx, cy));
                    x += cw + col_gap;
                }
                y += rh + row_gap;
            }
            if !right.is_empty() {
                draw_delim(&mut elems, right, delim_w + grid_w, rdelim_w, grid_h, stroke_w, false);
            }

            SvgBox {
                width: total_w,
                height: grid_h,
                baseline: grid_h / 2.0 + axis,
                elems,
            }
        }
    }
}

fn draw_delim(
    elems: &mut Vec<String>,
    delim: &str,
    x: f64,
    w: f64,
    h: f64,
    stroke_w: f64,
    is_left: bool,
) {
    let pad = stroke_w;
    let top = pad;
    let bot = (h - pad).max(top + 2.0);
    let mid = (top + bot) / 2.0;
    match delim {
        "[" | "]" => {
            let x_spine = if is_left { x + w * 0.3 } else { x + w * 0.7 };
            let x_tip = if is_left { x + w * 0.85 } else { x + w * 0.15 };
            elems.push(format!(
                "<path d=\"M {x_tip:.2} {top:.2} L {x_spine:.2} {top:.2} L {x_spine:.2} {bot:.2} L {x_tip:.2} {bot:.2}\" \
                 fill=\"none\" stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>"
            ));
        }
        "|" => {
            let cx = x + w * 0.5;
            elems.push(format!(
                "<line x1=\"{cx:.2}\" y1=\"{top:.2}\" x2=\"{cx:.2}\" y2=\"{bot:.2}\" \
                 stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>"
            ));
        }
        "‖" => {
            let x1 = x + w * 0.35;
            let x2 = x + w * 0.65;
            elems.push(format!(
                "<line x1=\"{x1:.2}\" y1=\"{top:.2}\" x2=\"{x1:.2}\" y2=\"{bot:.2}\" \
                 stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>\
                 <line x1=\"{x2:.2}\" y1=\"{top:.2}\" x2=\"{x2:.2}\" y2=\"{bot:.2}\" \
                 stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>"
            ));
        }
        "{" | "}" => {
            let x_tip = if is_left { x + w * 0.15 } else { x + w * 0.85 };
            let x_mid = x + w * 0.5;
            let x_end = if is_left { x + w * 0.85 } else { x + w * 0.15 };
            elems.push(format!(
                "<path d=\"M {x_end:.2} {top:.2} Q {x_mid:.2} {top:.2} {x_mid:.2} {mid:.2} \
                 L {x_tip:.2} {mid:.2} L {x_mid:.2} {mid:.2} Q {x_mid:.2} {bot:.2} {x_end:.2} {bot:.2}\" \
                 fill=\"none\" stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>"
            ));
        }
        _ => {
            // '(' or ')'
            let x_edge = if is_left { x + w * 0.85 } else { x + w * 0.15 };
            let x_ctrl = if is_left { x + w * 0.1 } else { x + w * 0.9 };
            elems.push(format!(
                "<path d=\"M {x_edge:.2} {top:.2} Q {x_ctrl:.2} {mid:.2} {x_edge:.2} {bot:.2}\" \
                 fill=\"none\" stroke=\"currentColor\" stroke-width=\"{stroke_w:.2}\"/>"
            ));
        }
    }
}

/// Render a LaTeX math expression as a self-contained SVG diagram with box layout.
pub fn render_latex_svg(expr: &str) -> String {
    let ast = parse_latex(expr);
    let boxed = layout_svg(&ast, 16.0);
    let pad = 4.0;
    let w = (boxed.width + pad * 2.0).max(8.0);
    let h = (boxed.height + pad * 2.0).max(16.0);
    let label = xml_escape(&render_latex_unicode(expr));
    let mut out = String::new();
    let _ = write!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w:.2} {h:.2}\" \
         width=\"{w:.2}\" height=\"{h:.2}\" role=\"img\" aria-label=\"{label}\">\
         <g transform=\"translate({pad:.2},{pad:.2})\">{}</g></svg>",
        boxed.elems.join("")
    );
    out
}
