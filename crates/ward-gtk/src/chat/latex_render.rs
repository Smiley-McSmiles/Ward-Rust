//! Native GTK4 + Pango/Cairo LaTeX math renderer (`ward_markup::MathNode` -> widgets).

use std::cell::Cell;
use std::rc::Rc;

use gtk4 as gtk;
use gtk::prelude::*;
use gtk::{cairo, gdk, gio, glib};
use ward_markup::{MathNode, parse_latex, render_latex_pango};

/// Escape XML/Pango markup special characters.
pub fn xml_escape(s: &str) -> String {
    glib::markup_escape_text(s).to_string()
}

/// Convert inline LaTeX expression into Pango markup.
pub fn inline_math_pango(expr: &str) -> String {
    render_latex_pango(expr)
}

/// Convert a `MathNode` into plain Unicode text (for sizing/parenthesization checks).
fn node_plain(node: &MathNode) -> String {
    match node {
        MathNode::Text { text, .. } => text.clone(),
        MathNode::Seq(items) => items.iter().map(node_plain).collect(),
        MathNode::SubSup { base, sub, sup } => {
            let mut s = node_plain(base);
            if let Some(sub_n) = sub {
                s.push_str(&node_plain(sub_n));
            }
            if let Some(sup_n) = sup {
                s.push_str(&node_plain(sup_n));
            }
            s
        }
        MathNode::Frac { num, den } => format!("{}/{}", node_plain(num), node_plain(den)),
        MathNode::Sqrt { radicand, .. } => format!("√{}", node_plain(radicand)),
        MathNode::BigOp {
            symbol, sub, sup, ..
        } => {
            let mut s = symbol.clone();
            if let Some(sub_n) = sub {
                s.push_str(&node_plain(sub_n));
            }
            if let Some(sup_n) = sup {
                s.push_str(&node_plain(sup_n));
            }
            s
        }
        MathNode::Accent { body, .. } => node_plain(body),
        MathNode::Matrix { rows, left, right } => {
            let inner: Vec<String> = rows
                .iter()
                .map(|r| r.iter().map(node_plain).collect::<Vec<_>>().join(", "))
                .collect();
            format!("{left}{}{right}", inner.join("; "))
        }
    }
}

/// Convert a `MathNode` tree into Pango markup.
pub fn math_node_pango(node: &MathNode) -> String {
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
        MathNode::Seq(items) => items.iter().map(math_node_pango).collect(),
        MathNode::SubSup { base, sub, sup } => {
            let b = math_node_pango(base);
            let sub_s = sub
                .as_ref()
                .map(|n| format!("<sub>{}</sub>", math_node_pango(n)))
                .unwrap_or_default();
            let sup_s = sup
                .as_ref()
                .map(|n| format!("<sup>{}</sup>", math_node_pango(n)))
                .unwrap_or_default();
            format!("{b}{sub_s}{sup_s}")
        }
        MathNode::Frac { num, den } => {
            let num_p = math_node_pango(num).trim().to_string();
            let den_p = math_node_pango(den).trim().to_string();
            let num_plain = node_plain(num).trim().to_string();
            let den_plain = node_plain(den).trim().to_string();
            let n_str =
                if num_plain.chars().any(|c| " +-−".contains(c)) && num_plain.chars().count() > 2 {
                    format!("({num_p})")
                } else {
                    num_p
                };
            let d_str =
                if den_plain.chars().any(|c| " +-−".contains(c)) && den_plain.chars().count() > 2 {
                    format!("({den_p})")
                } else {
                    den_p
                };
            format!("{n_str}/{d_str}")
        }
        MathNode::Sqrt { radicand, index } => {
            let rad = math_node_pango(radicand).trim().to_string();
            let rad_plain = node_plain(radicand).trim().to_string();
            let idx = index
                .as_ref()
                .map(|n| format!("<sup>{}</sup>", math_node_pango(n)))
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
                .map(|n| format!("<sub>{}</sub>", math_node_pango(n)))
                .unwrap_or_default();
            let sup_s = sup
                .as_ref()
                .map(|n| format!("<sup>{}</sup>", math_node_pango(n)))
                .unwrap_or_default();
            format!("{sym}{sub_s}{sup_s} ")
        }
        MathNode::Accent { kind, body } => {
            if kind == "underline" {
                return format!("<u>{}</u>", math_node_pango(body));
            }
            if kind == "overline" {
                return format!("<span overline='single'>{}</span>", math_node_pango(body));
            }
            let comb = match kind.as_str() {
                "hat" | "widehat" => Some("\u{0302}"),
                "bar" => Some("\u{0304}"),
                "vec" => Some("\u{20d7}"),
                "tilde" | "widetilde" => Some("\u{0303}"),
                "dot" => Some("\u{0307}"),
                "ddot" => Some("\u{0308}"),
                "acute" => Some("\u{0301}"),
                "grave" => Some("\u{0300}"),
                "check" => Some("\u{030c}"),
                "breve" => Some("\u{0306}"),
                _ => None,
            };
            let plain = node_plain(body).trim().to_string();
            let accented = if let Some(c) = comb {
                if plain.chars().count() == 1 {
                    format!("{plain}{c}")
                } else {
                    let mut out = String::new();
                    for ch in plain.chars() {
                        out.push(ch);
                        if !ch.is_whitespace() {
                            out.push_str(c);
                        }
                    }
                    out
                }
            } else {
                plain
            };
            let esc = xml_escape(&accented);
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
                        .map(|c| math_node_pango(c).trim().to_string())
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

/// Save raw text via `gtk::FileDialog` (used by code blocks, CSV tables, and `.tex` formulas).
pub fn save_text_dialog(
    parent: &gtk::Widget,
    text: &str,
    filename: &str,
    button: Option<&gtk::Button>,
) {
    let dialog = gtk::FileDialog::builder().initial_name(filename).build();
    let root = parent.root().and_then(|r| r.downcast::<gtk::Window>().ok());
    let text_owned = text.to_string();
    let btn_weak = button.map(|b| b.downgrade());
    let parent_weak = parent.downgrade();

    dialog.save(
        root.as_ref(),
        None::<&gio::Cancellable>,
        move |res| {
            if let Ok(file) = res
                && let Some(path) = file.path()
            {
                match std::fs::write(&path, text_owned.as_bytes()) {
                    Ok(()) => {
                        if let Some(b) = btn_weak.as_ref().and_then(|w| w.upgrade()) {
                            b.set_icon_name("ward-check-symbolic");
                        }
                    }
                    Err(e) => {
                        if let Some(p) = parent_weak.upgrade() {
                            crate::widgets::alert(
                                Some(&p),
                                "Could not save file",
                                &e.to_string(),
                                &[("ok", "OK", libadwaita::ResponseAppearance::Default)],
                                None::<&gtk::Widget>,
                                |_| {},
                            );
                        }
                    }
                }
            }
        },
    );
}

fn has_layout_node(node: &MathNode) -> bool {
    match node {
        MathNode::Frac { .. }
        | MathNode::BigOp { .. }
        | MathNode::Sqrt { .. }
        | MathNode::Matrix { .. } => true,
        MathNode::Seq(items) => items.iter().any(has_layout_node),
        MathNode::SubSup { base, sub, sup } => {
            has_layout_node(base)
                || sub.as_ref().is_some_and(|n| has_layout_node(n))
                || sup.as_ref().is_some_and(|n| has_layout_node(n))
        }
        MathNode::Accent { body, .. } => has_layout_node(body),
        MathNode::Text { .. } => false,
    }
}

fn math_label(node: &MathNode, compact: bool, zoom: f64) -> gtk::Label {
    let lbl = gtk::Label::builder()
        .xalign(0.5)
        .valign(gtk::Align::Center)
        .selectable(true)
        .css_classes(["math-expr"])
        .build();
    let inner = math_node_pango(node);
    let base_pt = if compact { 9.5 } else { 11.5 };
    let pt_1024 = ((base_pt * zoom) * 1024.0).round().max(6144.0) as i32;
    lbl.set_markup(&format!(
        "<span font_family='serif' size='{pt_1024}'>{inner}</span>"
    ));
    lbl
}

/// Stretchy Cairo-drawn delimiter widget (`(`, `)`, `[`, `]`, `{`, `}`, `|`, `‖`) for matrices & cases.
fn build_delim_widget(delim: &str, is_left: bool, zoom: f64) -> gtk::DrawingArea {
    let width = ((if delim == "‖" { 14.0 } else { 11.0 }) * zoom).round().max(8.0) as i32;
    let da = gtk::DrawingArea::builder()
        .content_width(width)
        .vexpand(true)
        .valign(gtk::Align::Fill)
        .build();
    let delim_owned = delim.to_string();
    da.set_draw_func(move |widget, cr, w, h| {
        let color = widget.color();
        cr.set_source_rgba(
            color.red() as f64,
            color.green() as f64,
            color.blue() as f64,
            (color.alpha() as f64) * 0.85,
        );
        let wf = w as f64;
        let hf = (h as f64).max(16.0);
        let stroke = (1.3 * zoom).max(1.0);
        cr.set_line_width(stroke);
        cr.set_line_cap(cairo::LineCap::Round);
        cr.set_line_join(cairo::LineJoin::Round);

        let pad = stroke + 1.0;
        let top = pad;
        let bot = (hf - pad).max(top + 4.0);
        let mid = (top + bot) / 2.0;

        match delim_owned.as_str() {
            "[" | "]" => {
                let x_spine = if is_left { wf * 0.35 } else { wf * 0.65 };
                let x_tip = if is_left { wf * 0.85 } else { wf * 0.15 };
                cr.move_to(x_tip, top);
                cr.line_to(x_spine, top);
                cr.line_to(x_spine, bot);
                cr.line_to(x_tip, bot);
                let _ = cr.stroke();
            }
            "|" => {
                let cx = wf * 0.5;
                cr.move_to(cx, top);
                cr.line_to(cx, bot);
                let _ = cr.stroke();
            }
            "‖" => {
                let x1 = wf * 0.32;
                let x2 = wf * 0.68;
                cr.move_to(x1, top);
                cr.line_to(x1, bot);
                cr.move_to(x2, top);
                cr.line_to(x2, bot);
                let _ = cr.stroke();
            }
            "{" | "}" => {
                let x_tip = if is_left { wf * 0.15 } else { wf * 0.85 };
                let x_mid = wf * 0.5;
                let x_end = if is_left { wf * 0.85 } else { wf * 0.15 };
                cr.move_to(x_end, top);
                cr.curve_to(x_mid, top, x_mid, top + 4.0, x_mid, mid - 2.0);
                cr.line_to(x_tip, mid);
                cr.line_to(x_mid, mid + 2.0);
                cr.curve_to(x_mid, bot - 4.0, x_mid, bot, x_end, bot);
                let _ = cr.stroke();
            }
            _ => {
                // '(' or ')'
                let x_edge = if is_left { wf * 0.85 } else { wf * 0.15 };
                let x_ctrl = if is_left { wf * 0.10 } else { wf * 0.90 };
                cr.move_to(x_edge, top);
                cr.curve_to(x_ctrl, mid - (bot - top) * 0.25, x_ctrl, mid + (bot - top) * 0.25, x_edge, bot);
                let _ = cr.stroke();
            }
        }
    });
    da
}

/// Stretchy Cairo-drawn radical hook (`√` left-side hook connected to `.math-sqrt-rad` top rule).
fn build_sqrt_hook(zoom: f64) -> gtk::DrawingArea {
    let w = (13.0 * zoom).round().max(10.0) as i32;
    let da = gtk::DrawingArea::builder()
        .content_width(w)
        .vexpand(true)
        .valign(gtk::Align::Fill)
        .build();
    da.set_draw_func(move |widget, cr, width, height| {
        let color = widget.color();
        cr.set_source_rgba(
            color.red() as f64,
            color.green() as f64,
            color.blue() as f64,
            (color.alpha() as f64) * 0.88,
        );
        let wf = width as f64;
        let hf = (height as f64).max(14.0);
        let stroke = (1.25 * zoom).max(1.0);
        cr.set_line_width(stroke);
        cr.set_line_cap(cairo::LineCap::Round);
        cr.set_line_join(cairo::LineJoin::Round);

        let y_mid = hf * 0.58;
        let y_bot = hf - stroke;
        let y_top = stroke * 0.6;
        cr.move_to(0.0, y_mid);
        cr.line_to(wf * 0.28, y_mid);
        cr.line_to(wf * 0.56, y_bot);
        cr.line_to(wf - 0.5, y_top);
        let _ = cr.stroke();
    });
    da
}

fn build_math_widget(node: &MathNode, compact: bool, zoom: f64) -> gtk::Widget {
    if !has_layout_node(node) {
        return math_label(node, compact, zoom).upcast();
    }

    match node {
        MathNode::Seq(items) => {
            let row = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .valign(gtk::Align::Center)
                .spacing(1)
                .build();
            let mut run: Vec<MathNode> = Vec::new();
            let flush = |run: &mut Vec<MathNode>, row: &gtk::Box| {
                if !run.is_empty() {
                    let seq = MathNode::Seq(std::mem::take(run));
                    row.append(&math_label(&seq, compact, zoom));
                }
            };
            for item in items {
                if has_layout_node(item) {
                    flush(&mut run, &row);
                    row.append(&build_math_widget(item, compact, zoom));
                } else {
                    run.push(item.clone());
                }
            }
            flush(&mut run, &row);
            row.upcast()
        }
        MathNode::Frac { num, den } => {
            let col = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .valign(gtk::Align::Center)
                .halign(gtk::Align::Center)
                .css_classes(["math-frac"])
                .build();
            let num_w = build_math_widget(num, true, zoom);
            num_w.set_halign(gtk::Align::Center);
            let den_w = build_math_widget(den, true, zoom);
            den_w.set_halign(gtk::Align::Center);
            let bar = gtk::Separator::builder()
                .orientation(gtk::Orientation::Horizontal)
                .css_classes(["math-frac-bar"])
                .build();
            col.append(&num_w);
            col.append(&bar);
            col.append(&den_w);
            col.upcast()
        }
        MathNode::BigOp {
            symbol,
            sub,
            sup,
            is_text,
        } => {
            let col = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .valign(gtk::Align::Center)
                .halign(gtk::Align::Center)
                .css_classes(["math-bigop"])
                .build();
            if let Some(sup_n) = sup {
                let sup_w = build_math_widget(sup_n, true, zoom);
                sup_w.set_halign(gtk::Align::Center);
                col.append(&sup_w);
            }
            let sym_cls = if *is_text {
                "math-bigop-text"
            } else {
                "math-bigop-sym"
            };
            let sym = gtk::Label::builder()
                .halign(gtk::Align::Center)
                .selectable(true)
                .css_classes([sym_cls])
                .build();
            let base_pt = if *is_text { 11.5 } else { 15.5 };
            let pt_1024 = ((base_pt * zoom) * 1024.0).round().max(6144.0) as i32;
            sym.set_markup(&format!(
                "<span font_family='serif' size='{pt_1024}'>{}</span>",
                xml_escape(symbol)
            ));
            col.append(&sym);
            if let Some(sub_n) = sub {
                let sub_w = build_math_widget(sub_n, true, zoom);
                sub_w.set_halign(gtk::Align::Center);
                col.append(&sub_w);
            }
            col.upcast()
        }
        MathNode::Sqrt { radicand, index } => {
            let row = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .valign(gtk::Align::Center)
                .spacing(0)
                .build();
            if let Some(idx_n) = index {
                let idx = math_label(idx_n, true, zoom * 0.85);
                idx.set_valign(gtk::Align::Start);
                row.append(&idx);
            }
            row.append(&build_sqrt_hook(zoom));
            let rad_box = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .valign(gtk::Align::Center)
                .css_classes(["math-sqrt-rad"])
                .build();
            rad_box.append(&build_math_widget(radicand, compact, zoom));
            row.append(&rad_box);
            row.upcast()
        }
        MathNode::Matrix { rows, left, right } => {
            let outer = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .valign(gtk::Align::Center)
                .spacing(4)
                .build();
            if !left.is_empty() {
                outer.append(&build_delim_widget(left, true, zoom));
            }
            let grid = gtk::Grid::builder()
                .column_spacing((12.0 * zoom).round() as i32)
                .row_spacing((4.0 * zoom).round() as i32)
                .valign(gtk::Align::Center)
                .build();
            for (r_i, row_cells) in rows.iter().enumerate() {
                for (c_i, cell) in row_cells.iter().enumerate() {
                    let w = build_math_widget(cell, compact, zoom);
                    w.set_halign(gtk::Align::Center);
                    grid.attach(&w, c_i as i32, r_i as i32, 1, 1);
                }
            }
            outer.append(&grid);
            if !right.is_empty() {
                outer.append(&build_delim_widget(right, false, zoom));
            }
            outer.upcast()
        }
        MathNode::SubSup { base, sub, sup } => {
            let row = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .valign(gtk::Align::Center)
                .spacing(1)
                .build();
            row.append(&build_math_widget(base, compact, zoom));
            let scripts = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .valign(gtk::Align::Center)
                .build();
            if let Some(sup_n) = sup {
                scripts.append(&build_math_widget(sup_n, true, zoom));
            }
            if let Some(sub_n) = sub {
                scripts.append(&build_math_widget(sub_n, true, zoom));
            }
            row.append(&scripts);
            row.upcast()
        }
        MathNode::Accent { body, .. } => build_math_widget(body, compact, zoom),
        MathNode::Text { .. } => math_label(node, compact, zoom).upcast(),
    }
}

/// Build a full display LaTeX block widget with zoom controls (`Ctrl+`/`Ctrl-`/`Ctrl+0`),
/// **Save as `.tex`**, and **Copy LaTeX** actions.
pub fn build_math_block(expr: &str) -> gtk::Widget {
    let frame = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .css_classes(["message-math"])
        .focusable(true)
        .build();

    let head = gtk::Box::builder().css_classes(["code-header"]).build();
    head.append(
        &gtk::Label::builder()
            .label("Math")
            .xalign(0.0)
            .hexpand(true)
            .build(),
    );

    let zoom_out = gtk::Button::builder()
        .icon_name("zoom-out-symbolic")
        .tooltip_text("Zoom out (Ctrl+-)")
        .css_classes(["flat"])
        .build();
    let zoom_reset = gtk::Button::builder()
        .label("100%")
        .tooltip_text("Reset zoom (Ctrl+0)")
        .css_classes(["flat"])
        .build();
    let zoom_in = gtk::Button::builder()
        .icon_name("zoom-in-symbolic")
        .tooltip_text("Zoom in (Ctrl++)")
        .css_classes(["flat"])
        .build();
    head.append(&zoom_out);
    head.append(&zoom_reset);
    head.append(&zoom_in);

    let save = gtk::Button::builder()
        .icon_name("document-save-symbolic")
        .tooltip_text("Save as .tex…")
        .css_classes(["flat"])
        .build();
    {
        let txt = expr.to_string();
        save.connect_clicked(move |b| {
            save_text_dialog(b.upcast_ref(), &txt, "formula.tex", Some(b));
        });
    }
    head.append(&save);

    let copy = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text("Copy LaTeX")
        .css_classes(["flat"])
        .build();
    {
        let txt = expr.to_string();
        copy.connect_clicked(move |b| {
            b.clipboard().set_text(&txt);
            b.set_icon_name("ward-check-symbolic");
        });
    }
    head.append(&copy);
    frame.append(&head);

    let ast = Rc::new(parse_latex(expr));
    let zoom = Rc::new(Cell::new(1.0_f64));
    let inner = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .css_classes(["math-body"])
        .spacing(2)
        .build();
    inner.append(&build_math_widget(&ast, false, 1.0));

    let sc = gtk::ScrolledWindow::builder()
        .vscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .propagate_natural_width(true)
        .child(&inner)
        .build();
    frame.append(&sc);

    let apply_zoom = {
        let ast = Rc::clone(&ast);
        let zoom = Rc::clone(&zoom);
        let inner = inner.clone();
        let zoom_reset = zoom_reset.clone();
        move |next_zoom: f64| {
            let clamped = next_zoom.clamp(0.7, 2.5);
            zoom.set(clamped);
            zoom_reset.set_label(&format!("{}%", (clamped * 100.0).round() as i32));
            while let Some(ch) = inner.first_child() {
                inner.remove(&ch);
            }
            inner.append(&build_math_widget(&ast, false, clamped));
        }
    };

    {
        let zoom = Rc::clone(&zoom);
        let apply = apply_zoom.clone();
        zoom_out.connect_clicked(move |_| apply(zoom.get() - 0.15));
    }
    {
        let apply = apply_zoom.clone();
        zoom_reset.connect_clicked(move |_| apply(1.0));
    }
    {
        let zoom = Rc::clone(&zoom);
        let apply = apply_zoom.clone();
        zoom_in.connect_clicked(move |_| apply(zoom.get() + 0.15));
    }

    let keys = gtk::EventControllerKey::new();
    {
        let zoom = Rc::clone(&zoom);
        let apply = apply_zoom;
        keys.connect_key_pressed(move |_, keyval, _, state| {
            if !state.contains(gdk::ModifierType::CONTROL_MASK) {
                return glib::Propagation::Proceed;
            }
            if keyval == gdk::Key::plus || keyval == gdk::Key::equal || keyval == gdk::Key::KP_Add {
                apply(zoom.get() + 0.15);
                return glib::Propagation::Stop;
            }
            if keyval == gdk::Key::minus || keyval == gdk::Key::KP_Subtract {
                apply(zoom.get() - 0.15);
                return glib::Propagation::Stop;
            }
            if keyval == gdk::Key::_0 || keyval == gdk::Key::KP_0 {
                apply(1.0);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    frame.add_controller(keys);

    frame.upcast()
}
