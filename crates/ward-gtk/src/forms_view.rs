//! XEP-0004 Data Forms GTK widget builder (`FormView`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gtk4 as gtk;
use gtk::{gdk, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_xmpp::forms::{DataForm, Field, FieldType, FormKind, Media};

use crate::widgets;

type Getter = Rc<dyn Fn() -> Vec<String>>;

/// Renders a `ward_xmpp::forms::DataForm` into Libadwaita preference rows and collects user edits.
#[derive(Clone)]
pub struct FormView {
    root: gtk::Box,
    form: DataForm,
    skip: HashSet<String>,
    getters: Rc<RefCell<HashMap<String, Getter>>>,
}

impl FormView {
    pub fn new(form: &DataForm, skip: &[&str]) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 18);
        let skip_set: HashSet<String> = skip.iter().map(|s| (*s).to_string()).collect();
        let getters: Rc<RefCell<HashMap<String, Getter>>> = Rc::new(RefCell::new(HashMap::new()));

        let mut group = adw::PreferencesGroup::new();
        if !form.title.is_empty() {
            group.set_title(&widgets::escape(&form.title));
        }
        if !form.instructions.is_empty() {
            group.set_description(Some(&widgets::escape(&form.instructions.join("\n"))));
        }
        root.append(&group);

        for f in &form.fields {
            if f.field_type == FieldType::Hidden || skip_set.contains(&f.var) {
                continue;
            }
            if f.field_type == FieldType::Fixed {
                let text = if !f.value().is_empty() {
                    f.value()
                } else {
                    f.label.as_str()
                };
                if !text.is_empty() {
                    group = adw::PreferencesGroup::new();
                    if text.len() < 60 {
                        group.set_title(&widgets::escape(text));
                    } else {
                        group.set_description(Some(&widgets::escape(text)));
                    }
                    root.append(&group);
                }
                continue;
            }
            for m in &f.media {
                if let Some(pic) = build_media(m) {
                    group.add(&pic);
                }
            }
            if let Some(row) = build_field_row(f, &mut getters.borrow_mut()) {
                group.add(&row);
            }
        }

        if !form.reported.is_empty() && !form.items.is_empty() {
            root.append(&build_reported_table(form));
        }

        Self {
            root,
            form: form.clone(),
            skip: skip_set,
            getters,
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn collect(&self) -> DataForm {
        let getters = self.getters.borrow();
        let mut out = DataForm::new(FormKind::Submit);
        out.title = self.form.title.clone();
        for f in &self.form.fields {
            if f.field_type == FieldType::Fixed {
                continue;
            }
            let values = getters
                .get(&f.var)
                .map(|g| g())
                .unwrap_or_else(|| f.values.clone());
            out.fields.push(Field {
                var: f.var.clone(),
                field_type: f.field_type,
                label: f.label.clone(),
                desc: f.desc.clone(),
                required: f.required,
                values,
                options: f.options.clone(),
                media: Vec::new(),
                open_list: f.open_list,
            });
        }
        out
    }

    pub fn missing(&self) -> Vec<String> {
        let collected = self.collect();
        collected
            .missing_required()
            .into_iter()
            .filter(|f| !self.skip.contains(&f.var))
            .map(|f| {
                if f.label.is_empty() {
                    f.var.clone()
                } else {
                    f.label.clone()
                }
            })
            .collect()
    }
}

fn field_title(f: &Field) -> String {
    let base = if f.label.is_empty() { &f.var } else { &f.label };
    if f.required {
        widgets::escape(&format!("{base} *"))
    } else {
        widgets::escape(base)
    }
}

fn build_field_row(f: &Field, getters: &mut HashMap<String, Getter>) -> Option<gtk::Widget> {
    let title = field_title(f);
    let row: gtk::Widget = match f.field_type {
        FieldType::Boolean => {
            let r = adw::SwitchRow::builder()
                .title(&title)
                .active(f.bool_value())
                .build();
            let r_c = r.clone();
            getters.insert(
                f.var.clone(),
                Rc::new(move || vec![if r_c.is_active() { "1" } else { "0" }.to_string()]),
            );
            r.upcast()
        }
        FieldType::ListSingle if !f.options.is_empty() && !f.open_list => {
            let r = adw::ComboRow::builder().title(&title).build();
            let labels: Vec<&str> = f
                .options
                .iter()
                .map(|(v, l)| if l.is_empty() { v.as_str() } else { l.as_str() })
                .collect();
            r.set_model(Some(&gtk::StringList::new(&labels)));
            let values: Vec<String> = f.options.iter().map(|(v, _)| v.clone()).collect();
            if let Some(pos) = values.iter().position(|v| v == f.value()) {
                r.set_selected(pos as u32);
            }
            let r_c = r.clone();
            let vals_c = values.clone();
            getters.insert(
                f.var.clone(),
                Rc::new(move || {
                    let idx = r_c.selected() as usize;
                    vals_c.get(idx).map(|v| vec![v.clone()]).unwrap_or_default()
                }),
            );
            r.upcast()
        }
        FieldType::ListMulti if !f.options.is_empty() => {
            let r = adw::ExpanderRow::builder().title(&title).build();
            let mut checks = Vec::new();
            for (val, label) in &f.options {
                let lbl = if label.is_empty() { val } else { label };
                let sw = adw::SwitchRow::builder()
                    .title(widgets::escape(lbl))
                    .active(f.values.contains(val))
                    .build();
                r.add_row(&sw);
                checks.push((val.clone(), sw));
            }
            getters.insert(
                f.var.clone(),
                Rc::new(move || {
                    checks
                        .iter()
                        .filter(|(_, sw)| sw.is_active())
                        .map(|(v, _)| v.clone())
                        .collect()
                }),
            );
            r.upcast()
        }
        FieldType::TextMulti | FieldType::JidMulti => {
            let sub = if f.field_type == FieldType::JidMulti {
                "One per line"
            } else {
                ""
            };
            let r = adw::ExpanderRow::builder().title(&title).subtitle(sub).build();
            let view = gtk::TextView::builder()
                .wrap_mode(gtk::WrapMode::WordChar)
                .top_margin(6)
                .bottom_margin(6)
                .left_margin(8)
                .right_margin(8)
                .build();
            view.buffer().set_text(&f.values.join("\n"));
            view.set_size_request(-1, 90);
            let holder = gtk::ListBoxRow::builder().activatable(false).child(&view).build();
            r.add_row(&holder);
            r.set_expanded(!f.values.is_empty() || f.required);
            let v_c = view.clone();
            getters.insert(
                f.var.clone(),
                Rc::new(move || {
                    let buf = v_c.buffer();
                    let txt = buf.text(&buf.start_iter(), &buf.end_iter(), false);
                    txt.lines()
                        .map(|l| l.to_string())
                        .filter(|l| !l.trim().is_empty())
                        .collect()
                }),
            );
            r.upcast()
        }
        FieldType::TextPrivate => {
            let r = adw::PasswordEntryRow::builder().title(&title).build();
            r.set_text(f.value());
            let r_c = r.clone();
            getters.insert(
                f.var.clone(),
                Rc::new(move || {
                    let t = r_c.text().to_string();
                    if t.is_empty() { Vec::new() } else { vec![t] }
                }),
            );
            r.upcast()
        }
        _ => {
            let r = adw::EntryRow::builder().title(&title).build();
            r.set_text(f.value());
            let r_c = r.clone();
            getters.insert(
                f.var.clone(),
                Rc::new(move || {
                    let t = r_c.text().to_string();
                    if t.is_empty() { Vec::new() } else { vec![t] }
                }),
            );
            r.upcast()
        }
    };

    if !f.desc.is_empty() {
        row.set_tooltip_text(Some(&f.desc));
    }
    Some(row)
}

fn build_media(m: &Media) -> Option<gtk::ListBoxRow> {
    let data = m.data.as_ref()?;
    if data.is_empty() {
        return None;
    }
    let bytes = glib::Bytes::from(data);
    let tex = gdk::Texture::from_bytes(&bytes).ok()?;
    let pic = gtk::Picture::for_paintable(&tex);
    pic.set_can_shrink(false);
    pic.add_css_class("captcha");
    Some(gtk::ListBoxRow::builder().activatable(false).child(&pic).build())
}

fn build_reported_table(form: &DataForm) -> gtk::ScrolledWindow {
    let grid = gtk::Grid::builder()
        .column_spacing(12)
        .row_spacing(4)
        .build();
    grid.add_css_class("message-table");
    for (c, f) in form.reported.iter().enumerate() {
        let lbl = gtk::Label::new(Some(if f.label.is_empty() { &f.var } else { &f.label }));
        lbl.add_css_class("header");
        lbl.set_xalign(0.0);
        grid.attach(&lbl, c as i32, 0, 1, 1);
    }
    for (r, item) in form.items.iter().enumerate() {
        for (c, f) in form.reported.iter().enumerate() {
            let val = item
                .get(&f.var)
                .map(|v| v.join(", "))
                .unwrap_or_default();
            let lbl = gtk::Label::new(Some(&val));
            lbl.set_xalign(0.0);
            lbl.set_selectable(true);
            grid.attach(&lbl, c as i32, (r + 1) as i32, 1, 1);
        }
    }
    gtk::ScrolledWindow::builder()
        .vscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&grid)
        .build()
}
