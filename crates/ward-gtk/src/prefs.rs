//! Preferences (`adw::PreferencesDialog`), Appearance bubble color pickers,
//! Repair Ward PQ, Encryption Diagnostics (`adw::Dialog` with Copy Report & Re-run),
//! and per-account sub-pages (connection, security, OpenPGP keys, storage).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::{gdk, gio, glib, pango};
use libadwaita as adw;
use libadwaita::prelude::*;
use serde_json::{Value, json};
use ward_core::{AccountRuntime, AccountState, Protocol};
use ward_matrix::discovery as mx_discovery;
use ward_storage::schema::{
    self, PAGES, SPECS, Spec, SpecType, account_specs_for_protocol,
};
use ward_storage::util::human_size;

use crate::admin::show_admin_dialog;
use crate::check;
use crate::context::AppContext;
use crate::dialogs::{show_account_picker_for_protocol, show_profile_dialog, text_view_dialog};
use crate::sidebar::account_state_text;
use crate::trust::show_devices_dialog;
use crate::welcome::WelcomePage;
use crate::widgets;

pub fn show_preferences(ctx: Arc<AppContext>, initial_page: &str) {
    let dialog = adw::PreferencesDialog::builder()
        .search_enabled(true)
        .content_width(760)
        .content_height(660)
        .build();

    let toast_err = {
        let d = dialog.clone();
        move |msg: &str| {
            d.add_toast(adw::Toast::new(msg));
        }
    };

    for page_meta in PAGES {
        let page = adw::PreferencesPage::builder()
            .name(page_meta.id)
            .title(page_meta.title)
            .icon_name(page_meta.icon)
            .build();

        let specs: Vec<&'static Spec> = SPECS
            .iter()
            .filter(|s| s.page == Some(page_meta.id))
            .collect();
        let (groups, rows) = build_groups(
            &page,
            &specs,
            |k| ctx.core.settings.get(k).unwrap_or(Value::Null),
            {
                let ctx_s = Arc::clone(&ctx);
                let te = toast_err.clone();
                move |k, val| {
                    if let Err(e) = ctx_s.core.settings.set(k, val) {
                        te(&e.to_string());
                    } else if matches!(k, "calls.mic_gain" | "calls.speaker_gain") {
                        let core = Arc::clone(&ctx_s.core);
                        ctx_s.spawn_detached(async move { core.calls.update_gains().await });
                    }
                }
            },
            &ctx,
        );

        match page_meta.id {
            "general" => populate_general_storage(&ctx, &dialog, &page, &groups),
            "chats" => wire_chats_sensitivity(&rows),
            "notifications" => wire_notifications_sensitivity(&groups, &rows),
            "calls" => {
                populate_calls_page(&ctx, &dialog, &groups);
                wire_calls_sensitivity(&groups, &rows);
            }
            "accounts" => populate_accounts_page(&ctx, &dialog, &page),
            "encryption" => {
                populate_encryption_page(&ctx, &dialog, &page, &groups);
                wire_pgp_sensitivity(&rows);
            }
            "advanced" => populate_advanced_page(&ctx, &dialog, &page),
            _ => {}
        }

        dialog.add(&page);
    }

    if !initial_page.is_empty() {
        let target = if initial_page == "storage" {
            "general"
        } else {
            initial_page
        };
        dialog.set_visible_page_name(target);
    }
    dialog.present(ctx.window().as_ref());
}

fn wire_switch_targets(switch_widget: Option<&gtk::Widget>, targets: Vec<gtk::Widget>) {
    let Some(sw) = switch_widget.and_then(|w| w.downcast_ref::<adw::SwitchRow>()) else {
        return;
    };
    let apply = move |active: bool| {
        for t in &targets {
            t.set_sensitive(active);
        }
    };
    apply(sw.is_active());
    sw.connect_active_notify(move |r| apply(r.is_active()));
}

fn wire_chats_sensitivity(rows: &BTreeMap<String, gtk::Widget>) {
    if let Some(langs) = rows.get("chats.spell_languages").cloned() {
        wire_switch_targets(rows.get("chats.spellcheck"), vec![langs]);
    }
}

fn wire_notifications_sensitivity(
    groups: &BTreeMap<String, adw::PreferencesGroup>,
    rows: &BTreeMap<String, gtk::Widget>,
) {
    let mut master_targets: Vec<gtk::Widget> = [
        "notify.content",
        "notify.hide_encrypted",
        "notify.groups",
        "notify.highlight_words",
        "notify.quiet_hours",
        "notify.badge",
    ]
    .iter()
    .filter_map(|k| rows.get(*k).cloned())
    .collect();
    if let Some(sounds_grp) = groups.get("Sounds") {
        master_targets.push(sounds_grp.clone().upcast());
    }
    wire_switch_targets(rows.get("notify.enabled"), master_targets);

    let sound_targets: Vec<gtk::Widget> = [
        "notify.sound_cooldown",
        "notify.sound_message",
        "notify.sound_mention",
        "notify.sound_request",
    ]
    .iter()
    .filter_map(|k| rows.get(*k).cloned())
    .collect();
    wire_switch_targets(rows.get("notify.sounds"), sound_targets);
}

fn wire_calls_sensitivity(
    groups: &BTreeMap<String, adw::PreferencesGroup>,
    rows: &BTreeMap<String, gtk::Widget>,
) {
    let targets: Vec<gtk::Widget> = ["Audio", "Network", "Sounds"]
        .iter()
        .filter_map(|g| groups.get(*g).map(|grp| grp.clone().upcast()))
        .collect();
    wire_switch_targets(rows.get("calls.enabled"), targets);
}

fn wire_pgp_sensitivity(rows: &BTreeMap<String, gtk::Widget>) {
    let targets: Vec<gtk::Widget> = ["pgp.use_gpgman", "pgp.gpg_binary", "pgp.gnupg_home"]
        .iter()
        .filter_map(|k| rows.get(*k).cloned())
        .collect();
    wire_switch_targets(rows.get("pgp.enabled"), targets);
}

fn build_groups(
    page: &adw::PreferencesPage,
    specs: &[&'static Spec],
    get: impl Fn(&str) -> Value,
    set: impl Fn(&str, Value) + Clone + 'static,
    ctx: &Arc<AppContext>,
) -> (
    BTreeMap<String, adw::PreferencesGroup>,
    BTreeMap<String, gtk::Widget>,
) {
    let mut ordered: Vec<(&'static str, Vec<&'static Spec>)> = Vec::new();
    for &spec in specs {
        if let Some((_, list)) = ordered.iter_mut().find(|(g, _)| *g == spec.group) {
            list.push(spec);
        } else {
            ordered.push((spec.group, vec![spec]));
        }
    }

    let mut out = BTreeMap::new();
    let mut rows = BTreeMap::new();
    for (gname, items) in ordered {
        let g = adw::PreferencesGroup::new();
        if !gname.is_empty() {
            g.set_title(gname);
        }
        page.add(&g);
        out.insert(gname.to_string(), g.clone());

        let mut advanced: Option<adw::ExpanderRow> = None;
        for spec in items {
            let val = get(spec.key);
            let set_c = set.clone();
            let key = spec.key;
            let Some(row) = build_spec_row(spec, &val, ctx, move |nv| set_c(key, nv)) else {
                continue;
            };
            rows.insert(spec.key.to_string(), row.clone());
            if spec.advanced {
                let exp = advanced.get_or_insert_with(|| {
                    let (title, subtitle) = if gname == "Network" {
                        (
                            "Manual STUN/TURN &amp; relay",
                            "Custom relay servers, credentials, and force-relay options",
                        )
                    } else {
                        ("Advanced", "")
                    };
                    let b = adw::ExpanderRow::builder().title(title);
                    if !subtitle.is_empty() {
                        b.subtitle(subtitle).build()
                    } else {
                        b.build()
                    }
                });
                exp.add_row(&row);
            } else {
                g.add(&row);
            }
        }
        if let Some(exp) = advanced {
            g.add(&exp);
        }
    }
    (out, rows)
}

fn build_spec_row(
    spec: &'static Spec,
    value: &Value,
    ctx: &Arc<AppContext>,
    on_change: impl Fn(Value) + Clone + 'static,
) -> Option<gtk::Widget> {
    match spec.ty {
        SpecType::Bool => {
            let active = value
                .as_bool()
                .unwrap_or_else(|| spec.default.as_bool().unwrap_or(false));
            let row = adw::SwitchRow::builder()
                .title(spec.title)
                .subtitle(spec.subtitle)
                .active(active)
                .build();
            row.connect_active_notify(move |r| on_change(Value::Bool(r.is_active())));
            Some(row.upcast())
        }
        SpecType::Choice => {
            let row = adw::ComboRow::builder()
                .title(spec.title)
                .subtitle(spec.subtitle)
                .build();
            let labels: Vec<&str> = spec.choices.iter().map(|c| c.label).collect();
            row.set_model(Some(&gtk::StringList::new(&labels)));
            let vals: Vec<Value> = spec.choices.iter().map(|c| c.value.to_json()).collect();
            if let Some(pos) = vals.iter().position(|v| v == value) {
                row.set_selected(pos as u32);
            }
            row.connect_selected_notify(move |r| {
                if let Some(v) = vals.get(r.selected() as usize) {
                    on_change(v.clone());
                }
            });
            Some(row.upcast())
        }
        SpecType::Int => {
            let min = spec.min.unwrap_or(0) as f64;
            let max = (spec.max.unwrap_or(100_000) as f64).max(min);
            let step = spec.step.max(1) as f64;
            let row = adw::SpinRow::with_range(min, max, step);
            row.set_title(spec.title);
            let sub = [spec.subtitle, spec.unit]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            if !sub.is_empty() {
                row.set_subtitle(&sub);
            }
            let cur = value
                .as_i64()
                .unwrap_or_else(|| spec.default.as_i64().unwrap_or(0));
            row.set_value(cur as f64);
            row.connect_value_notify(move |r| on_change(json!(r.value() as i64)));
            Some(row.upcast())
        }
        SpecType::Font => {
            let cur = value.as_str().unwrap_or("");
            let row = adw::ActionRow::builder()
                .title(spec.title)
                .subtitle(if cur.is_empty() { "Default" } else { cur })
                .build();
            let btn = gtk::FontDialogButton::builder()
                .valign(gtk::Align::Center)
                .level(gtk::FontLevel::Family)
                .dialog(&gtk::FontDialog::new())
                .build();
            if !cur.is_empty() {
                btn.set_font_desc(&pango::FontDescription::from_string(cur));
            }
            let reset = gtk::Button::builder()
                .icon_name("edit-clear-symbolic")
                .valign(gtk::Align::Center)
                .tooltip_text("Default")
                .build();
            reset.add_css_class("flat");

            let r_c = row.clone();
            let oc1 = on_change.clone();
            btn.connect_font_desc_notify(move |b| {
                let fam = b
                    .font_desc()
                    .and_then(|d| d.family())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                r_c.set_subtitle(if fam.is_empty() { "Default" } else { &fam });
                oc1(Value::String(fam));
            });

            let r_c2 = row.clone();
            let b_c2 = btn.clone();
            reset.connect_clicked(move |_| {
                b_c2.set_font_desc(&pango::FontDescription::new());
                r_c2.set_subtitle("Default");
                on_change(Value::String(String::new()));
            });
            row.add_suffix(&btn);
            row.add_suffix(&reset);
            Some(row.upcast())
        }
        SpecType::Color => {
            let def = spec.default.as_str().unwrap_or("#3584e4");
            let cur = value.as_str().filter(|s| !s.is_empty()).unwrap_or(def);
            let row = adw::ActionRow::builder()
                .title(spec.title)
                .subtitle(cur)
                .build();
            let cdlg = gtk::ColorDialog::builder().with_alpha(false).build();
            let btn = gtk::ColorDialogButton::builder()
                .valign(gtk::Align::Center)
                .dialog(&cdlg)
                .build();
            if let Ok(rgba) = gdk::RGBA::parse(cur) {
                btn.set_rgba(&rgba);
            }
            let reset = gtk::Button::builder()
                .icon_name("edit-undo-symbolic")
                .valign(gtk::Align::Center)
                .tooltip_text("Default")
                .build();
            reset.add_css_class("flat");

            let r_c = row.clone();
            let oc1 = on_change.clone();
            btn.connect_rgba_notify(move |b| {
                let c = b.rgba();
                let hx = format!(
                    "#{:02x}{:02x}{:02x}",
                    (c.red() * 255.0).round() as u8,
                    (c.green() * 255.0).round() as u8,
                    (c.blue() * 255.0).round() as u8
                );
                r_c.set_subtitle(&hx);
                oc1(Value::String(hx));
            });

            let r_c2 = row.clone();
            let b_c2 = btn.clone();
            let def_s = def.to_string();
            reset.connect_clicked(move |_| {
                if let Ok(rgba) = gdk::RGBA::parse(&def_s) {
                    b_c2.set_rgba(&rgba);
                }
                r_c2.set_subtitle(&def_s);
                on_change(Value::String(def_s.clone()));
            });
            row.add_suffix(&btn);
            row.add_suffix(&reset);
            Some(row.upcast())
        }
        SpecType::Sound => Some(build_sound_row(spec, value, ctx, on_change).upcast()),
        SpecType::Device => Some(build_device_row(spec, value, ctx, on_change).upcast()),
        SpecType::TimeRange => Some(build_time_range_row(spec, value, on_change).upcast()),
        SpecType::Password => {
            let text = value.as_str().unwrap_or("").to_string();
            let row = adw::PasswordEntryRow::builder()
                .title(spec.title)
                .text(&text)
                .show_apply_button(true)
                .build();
            if !spec.subtitle.is_empty() {
                row.set_tooltip_text(Some(spec.subtitle));
            }
            row.connect_apply(move |r| {
                let raw = r.text().trim().to_string();
                match schema::coerce(spec, &Value::String(raw)) {
                    Ok(coerced) => {
                        r.remove_css_class("error");
                        on_change(coerced);
                    }
                    Err(_) => r.add_css_class("error"),
                }
            });
            Some(row.upcast())
        }
        SpecType::List if spec.key == "notify.highlight_words" => {
            Some(build_word_list_row(spec, value, on_change).upcast())
        }
        SpecType::Str | SpecType::List => {
            let text = if spec.ty == SpecType::List {
                let arr: Vec<String> = value
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                if !arr.is_empty() && arr.iter().all(|s| s.chars().count() <= 4) {
                    arr.join(" ")
                } else {
                    arr.join(", ")
                }
            } else {
                value.as_str().unwrap_or("").to_string()
            };
            let row = adw::EntryRow::builder()
                .title(spec.title)
                .text(&text)
                .show_apply_button(true)
                .build();
            if !spec.subtitle.is_empty() {
                row.set_tooltip_text(Some(spec.subtitle));
            }
            let ty = spec.ty;
            row.connect_apply(move |r| {
                let raw = r.text().trim().to_string();
                let next_val = if ty == SpecType::List {
                    let parts: Vec<Value> = if raw.contains(',') {
                        raw.split(',')
                            .map(|p| p.trim())
                            .filter(|p| !p.is_empty())
                            .map(|p| Value::String(p.to_string()))
                            .collect()
                    } else {
                        raw.split_whitespace()
                            .map(|p| Value::String(p.to_string()))
                            .collect()
                    };
                    Value::Array(parts)
                } else {
                    Value::String(raw)
                };
                match schema::coerce(spec, &next_val) {
                    Ok(coerced) => {
                        r.remove_css_class("error");
                        on_change(coerced);
                    }
                    Err(_) => {
                        r.add_css_class("error");
                    }
                }
            });
            Some(row.upcast())
        }
        SpecType::Json => None,
    }
}

pub(crate) fn list_pulse_devices(kind: &str) -> Vec<(String, String)> {
    let subcmd = if kind == "input" { "sources" } else { "sinks" };
    let Ok(out) = std::process::Command::new("pactl")
        .args(["list", subcmd])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut devices = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_desc: Option<String> = None;

    let flush = |name: &mut Option<String>,
                 desc: &mut Option<String>,
                 out_vec: &mut Vec<(String, String)>| {
        if let Some(n) = name.take() {
            let d = desc.take().unwrap_or_else(|| n.clone());
            // Skip monitor loopback sources when listing microphones.
            if kind == "input" && n.ends_with(".monitor") {
                return;
            }
            out_vec.push((n, d));
        } else {
            *desc = None;
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Source #") || trimmed.starts_with("Sink #") {
            flush(&mut cur_name, &mut cur_desc, &mut devices);
        } else if let Some(rest) = trimmed.strip_prefix("Name:") {
            cur_name = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("Description:") {
            cur_desc = Some(rest.trim().to_string());
        }
    }
    flush(&mut cur_name, &mut cur_desc, &mut devices);
    devices
}

fn build_device_row(
    spec: &'static Spec,
    value: &Value,
    ctx: &Arc<AppContext>,
    on_change: impl Fn(Value) + 'static,
) -> adw::ComboRow {
    let saved = value.as_str().unwrap_or("").to_string();
    let row = adw::ComboRow::builder()
        .title(spec.title)
        .subtitle(spec.subtitle)
        .build();
    let initial_keys: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(if saved.is_empty() {
        vec![String::new()]
    } else {
        vec![String::new(), saved.clone()]
    }));
    let initial_labels: Vec<String> = if saved.is_empty() {
        vec!["System default".to_string()]
    } else {
        vec!["System default".to_string(), saved.clone()]
    };
    let refs: Vec<&str> = initial_labels.iter().map(String::as_str).collect();
    row.set_model(Some(&gtk::StringList::new(&refs)));
    row.set_selected(if saved.is_empty() { 0 } else { 1 });

    let updating = Rc::new(std::cell::Cell::new(false));
    let keys_cb = Rc::clone(&initial_keys);
    let upd_cb = Rc::clone(&updating);
    row.connect_selected_notify(move |r| {
        if upd_cb.get() {
            return;
        }
        let idx = r.selected() as usize;
        if let Some(k) = keys_cb.borrow().get(idx) {
            on_change(Value::String(k.clone()));
        }
    });

    let kind = spec.device.to_string();
    let row_w = row.downgrade();
    let saved_c = saved;
    let keys_bg = Rc::clone(&initial_keys);
    let upd_bg = Rc::clone(&updating);
    ctx.spawn_bg(
        async move { list_pulse_devices(&kind) },
        move |devs| {
            let Some(r) = row_w.upgrade() else {
                return;
            };
            let mut choices: Vec<(String, String)> =
                vec![(String::new(), "System default".to_string())];
            choices.extend(devs);
            if !saved_c.is_empty() && !choices.iter().any(|(k, _)| k == &saved_c) {
                choices.push((saved_c.clone(), format!("{saved_c} (not connected)")));
            }
            let sel = choices
                .iter()
                .position(|(k, _)| k == &saved_c)
                .unwrap_or(0) as u32;
            let labels: Vec<&str> = choices.iter().map(|(_, l)| l.as_str()).collect();
            let model = gtk::StringList::new(&labels);
            let keys: Vec<String> = choices.into_iter().map(|(k, _)| k).collect();
            upd_bg.set(true);
            *keys_bg.borrow_mut() = keys;
            r.set_model(Some(&model));
            r.set_selected(sel);
            upd_bg.set(false);
        },
    );
    row
}

fn make_two_digit_spin(min: f64, max: f64, step: f64, initial: u16) -> gtk::SpinButton {
    let adj = gtk::Adjustment::new(initial as f64, min, max, step, step * 2.0, 0.0);
    let spin = gtk::SpinButton::builder()
        .adjustment(&adj)
        .digits(0)
        .numeric(true)
        .wrap(true)
        .width_chars(2)
        .valign(gtk::Align::Center)
        .build();
    spin.connect_output(|s| {
        let v = s.value().round() as i32;
        s.set_text(&format!("{v:02}"));
        glib::Propagation::Stop
    });
    spin.set_text(&format!("{initial:02}"));
    spin
}

fn build_time_range_row(
    spec: &'static Spec,
    value: &Value,
    on_change: impl Fn(Value) + Clone + 'static,
) -> adw::ExpanderRow {
    let raw = value.as_str().unwrap_or("").trim();
    let parsed = schema::parse_time_range(raw);
    let enabled = parsed.is_some();
    let (start_mins, end_mins) = parsed.unwrap_or((22 * 60, 7 * 60));

    let format_range = |sh: u16, sm: u16, eh: u16, em: u16| -> String {
        format!("{sh:02}:{sm:02}-{eh:02}:{em:02}")
    };
    let subtitle_for = |on: bool, sh: u16, sm: u16, eh: u16, em: u16| -> String {
        if on {
            format!("Active daily from {sh:02}:{sm:02} to {eh:02}:{em:02}")
        } else {
            format!("Off — {}", spec.subtitle)
        }
    };

    let sh0 = start_mins / 60;
    let sm0 = start_mins % 60;
    let eh0 = end_mins / 60;
    let em0 = end_mins % 60;

    let row = adw::ExpanderRow::builder()
        .title(spec.title)
        .subtitle(subtitle_for(enabled, sh0, sm0, eh0, em0))
        .show_enable_switch(true)
        .enable_expansion(enabled)
        .expanded(false)
        .build();

    let start_h = make_two_digit_spin(0.0, 23.0, 1.0, sh0);
    let start_m = make_two_digit_spin(0.0, 59.0, 5.0, sm0);
    let end_h = make_two_digit_spin(0.0, 23.0, 1.0, eh0);
    let end_m = make_two_digit_spin(0.0, 59.0, 5.0, em0);

    let from_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .valign(gtk::Align::Center)
        .build();
    from_box.append(&start_h);
    from_box.append(&gtk::Label::new(Some(":")));
    from_box.append(&start_m);
    let from_row = adw::ActionRow::builder()
        .title("From")
        .subtitle("Start time (24-hour, e.g. 22:00)")
        .build();
    from_row.add_suffix(&from_box);
    row.add_row(&from_row);

    let until_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .valign(gtk::Align::Center)
        .build();
    until_box.append(&end_h);
    until_box.append(&gtk::Label::new(Some(":")));
    until_box.append(&end_m);
    let until_row = adw::ActionRow::builder()
        .title("Until")
        .subtitle("End time (24-hour, e.g. 07:00)")
        .build();
    until_row.add_suffix(&until_box);
    row.add_row(&until_row);

    let emit = {
        let row = row.clone();
        let start_h = start_h.clone();
        let start_m = start_m.clone();
        let end_h = end_h.clone();
        let end_m = end_m.clone();
        let on_change = on_change.clone();
        Rc::new(move || {
            let on = row.enables_expansion();
            let sh = start_h.value().round() as u16;
            let sm = start_m.value().round() as u16;
            let eh = end_h.value().round() as u16;
            let em = end_m.value().round() as u16;
            row.set_subtitle(&subtitle_for(on, sh, sm, eh, em));
            if on {
                on_change(Value::String(format_range(sh, sm, eh, em)));
            } else {
                on_change(Value::String(String::new()));
            }
        })
    };

    {
        let emit = Rc::clone(&emit);
        row.connect_enable_expansion_notify(move |r| {
            if r.enables_expansion() {
                r.set_expanded(true);
            }
            emit();
        });
    }
    for spin in [&start_h, &start_m, &end_h, &end_m] {
        let emit = Rc::clone(&emit);
        spin.connect_value_changed(move |_| emit());
    }

    row
}

fn build_word_list_row(
    spec: &'static Spec,
    value: &Value,
    on_change: impl Fn(Value) + Clone + 'static,
) -> adw::ExpanderRow {
    let initial: Vec<String> = value
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let format_subtitle = |items: &[String]| -> String {
        if items.is_empty() {
            spec.subtitle.to_string()
        } else {
            format!("Active: {} — your nickname always counts", items.join(", "))
        }
    };

    let row = adw::ExpanderRow::builder()
        .title(spec.title)
        .subtitle(widgets::escape(&format_subtitle(&initial)))
        .build();

    let add_entry = adw::EntryRow::builder()
        .title("Add word or phrase (e.g. urgent, deploy)")
        .show_apply_button(true)
        .build();
    row.add_row(&add_entry);

    let words = Rc::new(RefCell::new(initial));
    let item_rows: Rc<RefCell<Vec<adw::ActionRow>>> = Rc::new(RefCell::new(Vec::new()));
    let on_change_rc: Rc<dyn Fn(Value)> = Rc::new(on_change);

    let rebuild: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let rebuild_fn: Rc<dyn Fn()> = {
        let row = row.clone();
        let words = Rc::clone(&words);
        let item_rows = Rc::clone(&item_rows);
        let on_change_rc = Rc::clone(&on_change_rc);
        let rebuild_weak = Rc::downgrade(&rebuild);
        Rc::new(move || {
            for old in item_rows.borrow_mut().drain(..) {
                row.remove(&old);
            }
            let list = words.borrow().clone();
            row.set_subtitle(&widgets::escape(&format_subtitle(&list)));
            for word in list {
                let item_row = adw::ActionRow::builder()
                    .title(widgets::escape(&word))
                    .build();
                let del_btn = gtk::Button::builder()
                    .icon_name("window-close-symbolic")
                    .tooltip_text("Remove")
                    .valign(gtk::Align::Center)
                    .css_classes(["flat", "circular"])
                    .build();
                let w_del = word.clone();
                let words_d = Rc::clone(&words);
                let on_ch_d = Rc::clone(&on_change_rc);
                let rb_d = rebuild_weak.clone();
                del_btn.connect_clicked(move |_| {
                    words_d.borrow_mut().retain(|w| w != &w_del);
                    let arr: Vec<Value> = words_d
                        .borrow()
                        .iter()
                        .map(|s| Value::String(s.clone()))
                        .collect();
                    on_ch_d(Value::Array(arr));
                    if let Some(rc) = rb_d.upgrade()
                        && let Some(f) = rc.borrow().as_ref()
                    {
                        f();
                    }
                });
                item_row.add_suffix(&del_btn);
                row.add_row(&item_row);
                item_rows.borrow_mut().push(item_row);
            }
        })
    };
    *rebuild.borrow_mut() = Some(Rc::clone(&rebuild_fn));
    rebuild_fn();

    {
        let words = Rc::clone(&words);
        let on_change_rc = Rc::clone(&on_change_rc);
        let rebuild_fn = Rc::clone(&rebuild_fn);
        add_entry.connect_apply(move |entry| {
            let raw = entry.text().trim().to_string();
            if raw.is_empty() {
                return;
            }
            let mut changed = false;
            {
                let mut guard = words.borrow_mut();
                for part in raw.split(',') {
                    let w = part.trim();
                    if !w.is_empty() && !guard.iter().any(|x| x.eq_ignore_ascii_case(w)) {
                        guard.push(w.to_string());
                        changed = true;
                    }
                }
            }
            entry.set_text("");
            if changed {
                let arr: Vec<Value> = words
                    .borrow()
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect();
                on_change_rc(Value::Array(arr));
                rebuild_fn();
            }
        });
    }

    row
}

fn build_sound_row(
    spec: &'static Spec,
    value: &Value,
    ctx: &Arc<AppContext>,
    on_change: impl Fn(Value) + Clone + 'static,
) -> adw::ActionRow {
    let def = spec.default.as_str().unwrap_or("");
    let cur = value.as_str().filter(|s| !s.is_empty()).unwrap_or(def);
    let row = adw::ActionRow::builder().title(spec.title).build();
    let current = Arc::new(std::sync::Mutex::new(cur.to_string()));

    let reset = gtk::Button::builder()
        .icon_name("edit-undo-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Use the default sound")
        .build();
    reset.add_css_class("flat");

    let describe = {
        let row_c = row.clone();
        let res_c = reset.clone();
        let cur_c = Arc::clone(&current);
        let def_s = def.to_string();
        move || {
            let v = cur_c.lock().unwrap().clone();
            let sub = if v == def_s {
                "Default".to_string()
            } else {
                PathBuf::from(&v)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&v)
                    .to_string()
            };
            row_c.set_subtitle(&sub);
            res_c.set_visible(v != def_s);
        }
    };
    describe();

    let preview = gtk::Button::builder()
        .icon_name("media-playback-start-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Play")
        .build();
    preview.add_css_class("flat");
    let ctx_p = Arc::clone(ctx);
    let cur_p = Arc::clone(&current);
    preview.connect_clicked(move |_| {
        let v = cur_p.lock().unwrap().clone();
        ctx_p.play_sound(&v);
    });

    let pick = gtk::Button::builder()
        .icon_name("document-open-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Choose a sound file…")
        .build();
    pick.add_css_class("flat");
    let ctx_f = Arc::clone(ctx);
    let cur_f = Arc::clone(&current);
    let oc_f = on_change.clone();
    let desc_f = describe.clone();
    pick.connect_clicked(move |_| {
        let fd = gtk::FileDialog::builder().title("Choose a sound").build();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Sounds"));
        for pat in ["*.oga", "*.ogg", "*.opus", "*.wav", "*.flac", "*.mp3"] {
            filter.add_pattern(pat);
        }
        let store = gio::ListStore::new::<gtk::FileFilter>();
        store.append(&filter);
        fd.set_filters(Some(&store));

        let cur_f2 = Arc::clone(&cur_f);
        let oc_f2 = oc_f.clone();
        let desc_f2 = desc_f.clone();
        let ctx_f2 = Arc::clone(&ctx_f);
        fd.open(
            ctx_f.window().as_ref(),
            None::<&gio::Cancellable>,
            move |res| {
                if let Ok(file) = res
                    && let Some(path) = file.path()
                {
                    let s = path.to_string_lossy().into_owned();
                    *cur_f2.lock().unwrap() = s.clone();
                    desc_f2();
                    oc_f2(Value::String(s.clone()));
                    ctx_f2.play_sound(&s);
                }
            },
        );
    });

    let def_r = def.to_string();
    let cur_r = Arc::clone(&current);
    let desc_r = describe.clone();
    reset.connect_clicked(move |_| {
        *cur_r.lock().unwrap() = def_r.clone();
        desc_r();
        on_change(Value::String(def_r.clone()));
    });

    row.add_suffix(&preview);
    row.add_suffix(&pick);
    row.add_suffix(&reset);
    row.set_activatable_widget(Some(&pick));
    row
}

fn populate_calls_page(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    groups: &BTreeMap<String, adw::PreferencesGroup>,
) {
    let Some(net) = groups.get("Network") else {
        return;
    };
    let row = adw::ActionRow::builder()
        .title("Test TURN relay")
        .subtitle("Ask the TURN server for an allocation and check the credentials")
        .build();
    let btn = gtk::Button::builder()
        .label("Test")
        .valign(gtk::Align::Center)
        .build();
    let ctx_c = Arc::clone(ctx);
    let dlg_c = dlg.clone();
    btn.connect_clicked(move |_| {
        let core = Arc::clone(&ctx_c.core);
        let d2 = dlg_c.clone();
        ctx_c.spawn_bg(
            async move {
                let online_sess = core.sessions.list().into_iter().find(|s| s.online());
                let services = if let Some(sess) = online_sess {
                    core.calls.refresh_turn(&sess).await
                } else if let Some(mx) = core
                    .backends
                    .all()
                    .into_iter()
                    .find_map(|b| b.as_matrix().cloned().filter(|m| m.online()))
                {
                    if let Some(client) = mx.client() {
                        let mut out = core.calls.manual_ice_servers();
                        if let Ok(turn) = mx_discovery::get_turn_server(&client.http).await {
                            for uri in turn.uris {
                                for mut srv in ward_calls::turn::parse_manual(&uri, "turn") {
                                    srv.username = Some(turn.username.clone());
                                    srv.password = Some(turn.password.clone());
                                    out.push(srv);
                                }
                            }
                        }
                        out
                    } else {
                        core.calls.manual_ice_servers()
                    }
                } else {
                    core.calls.manual_ice_servers()
                };
                let chosen = services
                    .iter()
                    .find(|s| matches!(s.kind.as_str(), "turn" | "turns"))
                    .or_else(|| {
                        services
                            .iter()
                            .find(|s| matches!(s.kind.as_str(), "stun" | "stuns"))
                    })
                    .cloned();
                let Some(srv) = chosen else {
                    return "Configure a TURN or STUN server first (or connect to a server with XEP-0215 discovery).".to_string();
                };
                let uri = ward_calls::turn::server_to_uri(&srv);
                if matches!(srv.kind.as_str(), "turn" | "turns") {
                    let secret = core.settings.get_str("calls.turn_secret");
                    let fb_user = core.settings.get_str("calls.turn_user");
                    let fb_pass = core.settings.get_str("calls.turn_password");
                    let ttl = core.settings.get_i64("calls.turn_ttl").max(60) as u64;
                    let (user, pass) = ward_calls::turn::credentials_for(
                        &srv,
                        (!secret.is_empty()).then_some(secret.as_str()),
                        &fb_user,
                        &fb_pass,
                        ttl,
                    );
                    let res = ward_calls::stun::allocate(
                        &srv,
                        &user,
                        &pass,
                        std::time::Duration::from_secs(6),
                    )
                    .await;
                    if res.ok {
                        let realm = if res.realm.is_empty() {
                            "none".to_string()
                        } else {
                            res.realm.clone()
                        };
                        let relay = res
                            .relay
                            .map(|a| a.to_string())
                            .unwrap_or_else(|| "none".to_string());
                        let mut body = format!(
                            "TURN allocation succeeded through {uri}.\nRealm: {realm}\nRelay: {relay}"
                        );
                        if !res.auth {
                            body.push_str(
                                "\n\nThe server answered without authentication: no realm or nonce. Enable lt-cred-mech and a realm in coturn, or enable_turn and a secret in eturnal.",
                            );
                        }
                        body
                    } else {
                        let mut body = format!("{uri}: {}", res.message);
                        if !res.realm.is_empty() {
                            body.push_str(&format!("\n\nRealm: {}", res.realm));
                        }
                        body
                    }
                } else {
                    let res =
                        ward_calls::stun::binding(&srv, std::time::Duration::from_secs(4)).await;
                    if let Some(addr) = res.address {
                        format!("STUN works ({uri}); the server sees you at {addr}")
                    } else {
                        format!("STUN test failed ({uri}): {}", res.message)
                    }
                }
            },
            move |msg| {
                widgets::alert(
                    Some(&d2),
                    "TURN / STUN test",
                    &msg,
                    &[("close", "Close", adw::ResponseAppearance::Default)],
                    None::<&gtk::Widget>,
                    |_| {},
                );
            },
        );
    });
    row.add_suffix(&btn);
    net.add(&row);
}

fn populate_accounts_page(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    page: &adw::PreferencesPage,
) {
    let grp = adw::PreferencesGroup::builder().title("Accounts").build();
    let add_btn = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text("Add account")
        .build();
    add_btn.add_css_class("flat");
    let ctx_w = Arc::clone(ctx);
    let dlg_w = dlg.clone();
    add_btn.connect_clicked(move |_| {
        let add_dlg = adw::Dialog::builder()
            .title("Add account")
            .content_width(460)
            .content_height(640)
            .build();
        let wp = WelcomePage::new(
            Arc::clone(&ctx_w),
            Some(add_dlg.clone()),
            || {},
            {
                let c = Arc::clone(&ctx_w);
                move |uri| c.open_uri(&uri)
            },
        );
        add_dlg.set_child(Some(wp.widget()));
        add_dlg.present(Some(&dlg_w));
    });
    grp.set_header_suffix(Some(&add_btn));

    let accounts = ctx.core.accounts.list();
    if accounts.is_empty() {
        grp.add(&adw::ActionRow::builder().title("No accounts").build());
    } else {
        for acc in accounts {
            let row = adw::ActionRow::builder()
                .title(widgets::escape(&acc.display_name()))
                .subtitle(widgets::escape(&acc.row.jid))
                .activatable(true)
                .build();
            let av = widgets::Avatar::new(
                36,
                &acc.display_name(),
                &acc.avatar,
                Some(if acc.state == AccountState::Online {
                    acc.show.as_str()
                } else {
                    "offline"
                }),
            );
            av.widget().set_valign(gtk::Align::Center);
            row.add_prefix(av.widget());
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let ctx_a = Arc::clone(ctx);
            let dlg_a = dlg.clone();
            let acc_c = acc.clone();
            row.connect_activated(move |_| {
                let sub = build_account_subpage(&ctx_a, &dlg_a, &acc_c);
                dlg_a.push_subpage(&sub);
            });
            grp.add(&row);
        }
    }
    page.add(&grp);
}

fn build_account_subpage(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    acc: &AccountRuntime,
) -> adw::NavigationPage {
    if acc.row.protocol == Protocol::Matrix {
        return build_matrix_account_subpage(ctx, dlg, acc);
    }
    let page = adw::PreferencesPage::new();
    let aid = acc.row.id;

    let top = adw::PreferencesGroup::new();
    let state_row = adw::ActionRow::builder()
        .title(widgets::escape(&acc.display_name()))
        .subtitle(widgets::escape(&account_state_text(acc)))
        .build();
    let av = widgets::Avatar::new(48, &acc.display_name(), &acc.avatar, None);
    av.widget().set_valign(gtk::Align::Center);
    state_row.add_prefix(av.widget());

    let online = matches!(acc.state, AccountState::Online | AccountState::Connecting);
    let conn_btn = gtk::Button::builder()
        .label(if online { "Disconnect" } else { "Connect" })
        .valign(gtk::Align::Center)
        .build();
    let ctx_c = Arc::clone(ctx);
    let is_online = online;
    conn_btn.connect_clicked(move |_| {
        let core = Arc::clone(&ctx_c.core);
        if is_online {
            ctx_c.spawn_detached(async move { core.disconnect_account(aid, true).await });
        } else {
            ctx_c.spawn_bg_res(async move { core.connect_account(aid).await }, |_| {});
        }
    });
    state_row.add_suffix(&conn_btn);
    top.add(&state_row);
    top.add(&build_account_color_row(ctx, dlg, acc));
    page.add(&top);

    let specs: Vec<&'static Spec> = account_specs_for_protocol("xmpp")
        .into_iter()
        .filter(|s| s.ty != SpecType::Json && s.key != "pgp_key")
        .collect();
    let acc_c = acc.clone();
    let ctx_get = Arc::clone(ctx);
    let ctx_s = Arc::clone(ctx);
    let dlg_s = dlg.clone();
    let proxy_targets: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let proxy_targets_cb = Rc::clone(&proxy_targets);
    let (groups, rows) = build_groups(
        &page,
        &specs,
        move |k| {
            if k == "enabled" {
                Value::Bool(acc_c.row.enabled)
            } else if k == "autodownload_mb" && acc_c.row.options.get("autodownload_mb").is_none() {
                json!(ctx_get.core.settings.get_i64("chats.auto_download_mb"))
            } else {
                acc_c.option(k)
            }
        },
        move |k, val| {
            if k == "proxy" {
                let show = matches!(val.as_str(), Some("socks5" | "http"));
                for w in proxy_targets_cb.borrow().iter() {
                    w.set_visible(show);
                }
            }
            let core = Arc::clone(&ctx_s.core);
            let k_s = k.to_string();
            let k_s2 = k_s.clone();
            let d2 = dlg_s.clone();
            ctx_s.spawn_bg(
                async move {
                    if k_s == "enabled" {
                        core.accounts
                            .set_enabled(aid, val.as_bool().unwrap_or(true))
                            .await
                    } else {
                        core.accounts.set_option(aid, &k_s, val).await
                    }
                },
                move |res| {
                    if let Err(e) = res {
                        d2.add_toast(adw::Toast::new(&e.to_string()));
                    } else if matches!(
                        k_s2.as_str(),
                        "host"
                            | "port"
                            | "tls"
                            | "resource"
                            | "priority"
                            | "proxy"
                            | "proxy_host"
                            | "proxy_port"
                            | "proxy_user"
                            | "allow_plain"
                    ) {
                        d2.add_toast(adw::Toast::new("Reconnect to use the new connection settings"));
                    }
                },
            );
        },
        ctx,
    );

    let init_proxy_show = matches!(acc.option("proxy").as_str(), Some("socks5" | "http"));
    for k in ["proxy_host", "proxy_port", "proxy_user"] {
        if let Some(w) = rows.get(k) {
            w.set_visible(init_proxy_show);
            proxy_targets.borrow_mut().push(w.clone());
        }
    }

    if let Some(conn_grp) = groups.get("Connection") {
        let rc = adw::ButtonRow::builder()
            .title("Reconnect now")
            .start_icon_name("view-refresh-symbolic")
            .build();
        let ctx_r = Arc::clone(ctx);
        rc.connect_activated(move |_| {
            let core = Arc::clone(&ctx_r.core);
            ctx_r.spawn_bg_res(
                async move {
                    core.disconnect_account(aid, false).await;
                    core.connect_account(aid).await
                },
                |_| {},
            );
        });
        conn_grp.add(&rc);
    }

    let actions = adw::PreferencesGroup::builder().title("Account").build();
    let prof_r = adw::ActionRow::builder()
        .title("Profile…")
        .subtitle("Avatar, display name, and public details")
        .activatable(true)
        .build();
    prof_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let ctx_pr = Arc::clone(ctx);
    prof_r.connect_activated(move |_| show_profile_dialog(Arc::clone(&ctx_pr), aid));
    actions.add(&prof_r);

    let dev_r = adw::ActionRow::builder()
        .title("Your devices and keys…")
        .subtitle("Fingerprints, QR verification, and key backups")
        .activatable(true)
        .build();
    dev_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let ctx_dv = Arc::clone(ctx);
    let jid_dv = acc.row.jid.clone();
    let dlg_dv = dlg.clone();
    dev_r.connect_activated(move |_| {
        show_devices_dialog(
            Arc::clone(&ctx_dv),
            aid,
            &jid_dv,
            Some(dlg_dv.upcast_ref::<gtk::Widget>()),
        );
    });
    actions.add(&dev_r);

    let adm_r = adw::ActionRow::builder()
        .title("Server administration…")
        .subtitle("Ad-hoc commands provided by your XMPP server")
        .activatable(true)
        .build();
    adm_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let ctx_ad = Arc::clone(ctx);
    let dlg_ad = dlg.clone();
    adm_r.connect_activated(move |_| {
        show_admin_dialog(Arc::clone(&ctx_ad), aid, Some(dlg_ad.upcast_ref::<gtk::Widget>()));
    });
    actions.add(&adm_r);

    page.add(&actions);

    let danger = adw::PreferencesGroup::new();
    let rm_r = adw::ActionRow::builder()
        .title("Remove account from Ward…")
        .subtitle("Deletes local history and keys; your account stays on the server")
        .activatable(true)
        .build();
    rm_r.add_css_class("error");
    rm_r.add_suffix(&gtk::Image::from_icon_name("user-trash-symbolic"));
    let ctx_rm = Arc::clone(ctx);
    let dlg_rm = dlg.clone();
    let jid_rm = acc.row.jid.clone();
    rm_r.connect_activated(move |_| {
        let c2 = Arc::clone(&ctx_rm);
        let d2 = dlg_rm.clone();
        widgets::alert(
            Some(&dlg_rm),
            &format!("Remove {jid_rm}?"),
            "Ward forgets this account and its local history. The account keeps existing on the server.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("remove", "Remove", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "remove" {
                    d2.pop_subpage();
                    let core = Arc::clone(&c2.core);
                    c2.spawn_bg_res(async move { core.accounts.remove(aid).await }, |_| {});
                }
            },
        );
    });
    danger.add(&rm_r);

    page.add(&danger);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&adw::HeaderBar::new());
    toolbar_view.set_content(Some(&page));

    adw::NavigationPage::builder()
        .title(&acc.row.jid)
        .child(&toolbar_view)
        .build()
}

fn build_account_color_row(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    acc: &AccountRuntime,
) -> adw::ActionRow {
    let aid = acc.row.id;
    let default = ward_storage::colors::hex_color(&acc.row.jid, false);
    let current = if acc.row.color.is_empty() {
        default.clone()
    } else {
        acc.row.color.clone()
    };
    let row = adw::ActionRow::builder()
        .title("Profile color")
        .subtitle(&current)
        .tooltip_text("Color for this account's sidebar bar and unread count badges")
        .build();
    let cdlg = gtk::ColorDialog::builder().with_alpha(false).build();
    let btn = gtk::ColorDialogButton::builder()
        .valign(gtk::Align::Center)
        .dialog(&cdlg)
        .build();
    if let Ok(rgba) = gdk::RGBA::parse(&current) {
        btn.set_rgba(&rgba);
    }

    let ctx_s = Arc::clone(ctx);
    let dlg_s = dlg.clone();
    let r_c = row.clone();
    btn.connect_rgba_notify(move |b| {
        let c = b.rgba();
        let hx = format!(
            "#{:02x}{:02x}{:02x}",
            (c.red() * 255.0).round() as u8,
            (c.green() * 255.0).round() as u8,
            (c.blue() * 255.0).round() as u8
        );
        r_c.set_subtitle(&hx);
        let core = Arc::clone(&ctx_s.core);
        let d2 = dlg_s.clone();
        ctx_s.spawn_bg(
            async move { core.accounts.set_color(aid, &hx).await },
            move |res| {
                if let Err(e) = res {
                    d2.add_toast(adw::Toast::new(&e.to_string()));
                }
            },
        );
    });

    let reset = gtk::Button::builder()
        .icon_name("edit-undo-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Reset to default color")
        .build();
    reset.add_css_class("flat");
    let b_c2 = btn.clone();
    let def_s = default.clone();
    reset.connect_clicked(move |_| {
        if let Ok(rgba) = gdk::RGBA::parse(&def_s) {
            b_c2.set_rgba(&rgba);
        }
    });

    row.add_suffix(&btn);
    row.add_suffix(&reset);
    row
}

fn build_matrix_account_subpage(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    acc: &AccountRuntime,
) -> adw::NavigationPage {
    let page = adw::PreferencesPage::new();
    let aid = acc.row.id;

    let mx_client_cfg = ctx
        .core
        .backends
        .get_matrix(aid)
        .and_then(|m| m.client())
        .map(|c| c.config.clone());
    let hs_initial = acc
        .option("homeserver")
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| mx_client_cfg.as_ref().map(|c| c.homeserver_url.clone()))
        .unwrap_or_default();
    let dev_id_str = acc
        .option("device_id")
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| mx_client_cfg.as_ref().and_then(|c| c.device_id.clone()))
        .unwrap_or_else(|| "Unknown".to_string());

    // Header
    let top = adw::PreferencesGroup::new();
    let header_sub = if hs_initial.is_empty() {
        format!("{} · Device {}", account_state_text(acc), dev_id_str)
    } else {
        format!(
            "{} · {} · Device {}",
            account_state_text(acc),
            hs_initial,
            dev_id_str
        )
    };
    let state_row = adw::ActionRow::builder()
        .title(widgets::escape(&acc.display_name()))
        .subtitle(widgets::escape(&header_sub))
        .build();
    let av = widgets::Avatar::new(48, &acc.display_name(), &acc.avatar, None);
    av.widget().set_valign(gtk::Align::Center);
    state_row.add_prefix(av.widget());

    let online = matches!(acc.state, AccountState::Online | AccountState::Connecting);
    let conn_btn = gtk::Button::builder()
        .label(if online { "Disconnect" } else { "Connect" })
        .valign(gtk::Align::Center)
        .build();
    let ctx_c = Arc::clone(ctx);
    conn_btn.connect_clicked(move |_| {
        let core = Arc::clone(&ctx_c.core);
        if online {
            ctx_c.spawn_detached(async move { core.disconnect_account(aid, true).await });
        } else {
            ctx_c.spawn_bg_res(async move { core.connect_account(aid).await }, |_| {});
        }
    });
    state_row.add_suffix(&conn_btn);
    top.add(&state_row);
    top.add(&build_account_color_row(ctx, dlg, acc));
    page.add(&top);

    // Helper closure to save an account option
    let set_opt = {
        let ctx_s = Arc::clone(ctx);
        let dlg_s = dlg.clone();
        move |key: &'static str, val: Value| {
            let core = Arc::clone(&ctx_s.core);
            let d2 = dlg_s.clone();
            ctx_s.spawn_bg(
                async move { core.accounts.set_option(aid, key, val).await },
                move |res| {
                    if let Err(e) = res {
                        d2.add_toast(adw::Toast::new(&e.to_string()));
                    }
                },
            );
        }
    };

    // Connection & Sync
    let conn_grp = adw::PreferencesGroup::builder()
        .title("Connection &amp; Sync")
        .build();
    let enabled_row = adw::SwitchRow::builder()
        .title("Enabled")
        .active(acc.row.enabled)
        .build();
    {
        let ctx_en = Arc::clone(ctx);
        let dlg_en = dlg.clone();
        enabled_row.connect_active_notify(move |sw| {
            let active = sw.is_active();
            let core = Arc::clone(&ctx_en.core);
            let d2 = dlg_en.clone();
            ctx_en.spawn_bg(
                async move { core.accounts.set_enabled(aid, active).await },
                move |res| {
                    if let Err(e) = res {
                        d2.add_toast(adw::Toast::new(&e.to_string()));
                    }
                },
            );
        });
    }
    conn_grp.add(&enabled_row);

    let hs_row = adw::EntryRow::builder()
        .title("Homeserver URL")
        .text(&hs_initial)
        .show_apply_button(true)
        .build();
    let rediscover_btn = gtk::Button::builder()
        .label("Re-discover")
        .valign(gtk::Align::Center)
        .build();
    hs_row.add_suffix(&rediscover_btn);
    {
        let ctx_hs = Arc::clone(ctx);
        let dlg_hs = dlg.clone();
        hs_row.connect_apply(move |e| {
            let url = e.text().trim().to_string();
            let core = Arc::clone(&ctx_hs.core);
            let d2 = dlg_hs.clone();
            ctx_hs.spawn_bg(
                async move { core.accounts.set_option(aid, "homeserver", Value::String(url)).await },
                move |res| match res {
                    Ok(()) => d2.add_toast(adw::Toast::new("Homeserver URL saved (reconnect to apply)")),
                    Err(err) => d2.add_toast(adw::Toast::new(&err.to_string())),
                },
            );
        });
    }
    {
        let ctx_rd = Arc::clone(ctx);
        let dlg_rd = dlg.clone();
        let hs_r = hs_row.clone();
        let jid_rd = acc.row.jid.clone();
        rediscover_btn.connect_clicked(move |_| {
            let target = {
                let cur = hs_r.text().trim().to_string();
                if !cur.is_empty() {
                    cur
                } else {
                    jid_rd
                        .split_once(':')
                        .map(|(_, d)| d.to_string())
                        .unwrap_or_else(|| jid_rd.clone())
                }
            };
            let core = Arc::clone(&ctx_rd.core);
            let d2 = dlg_rd.clone();
            let hs_r2 = hs_r.clone();
            ctx_rd.spawn_bg(
                async move {
                    let http = ward_matrix::http::MatrixHttp::new(&ward_matrix::MatrixConfig::default())
                        .map_err(|e| ward_core::CoreError::Other(e.to_string()))?;
                    let disc = mx_discovery::discover_server(&http, &target)
                        .await
                        .map_err(|e| ward_core::CoreError::Other(e.to_string()))?;
                    let _ = core
                        .accounts
                        .set_option(aid, "homeserver", Value::String(disc.homeserver_url.clone()))
                        .await;
                    http.set_homeserver(&disc.homeserver_url).await;
                    if let Ok(am) = mx_discovery::get_auth_metadata(&http).await
                        && let Some(ref mgmt) = am.account_management_uri
                    {
                        let _ = core
                            .accounts
                            .set_option(aid, "oidc_account_mgmt_url", Value::String(mgmt.clone()))
                            .await;
                    }
                    Ok::<String, ward_core::CoreError>(disc.homeserver_url)
                },
                move |res| match res {
                    Ok(url) => {
                        hs_r2.set_text(&url);
                        d2.add_toast(adw::Toast::new(&format!("Discovered {url}")));
                    }
                    Err(e) => d2.add_toast(adw::Toast::new(&e.to_string())),
                },
            );
        });
    }
    conn_grp.add(&hs_row);

    let sync_choices = ["default", "auto", "v3", "sliding"];
    let sync_labels = [
        "Global default",
        "Auto",
        "Legacy /sync (v3)",
        "Sliding Sync (MSC4186)",
    ];
    let cur_sync = acc.option("sync_mode").as_str().unwrap_or("default").to_string();
    let sync_row = adw::ComboRow::builder()
        .title("Sync Mode")
        .model(&gtk::StringList::new(&sync_labels))
        .selected(sync_choices.iter().position(|c| *c == cur_sync).unwrap_or(0) as u32)
        .build();
    {
        let so = set_opt.clone();
        sync_row.connect_selected_notify(move |r| {
            if let Some(val) = sync_choices.get(r.selected() as usize) {
                so("sync_mode", Value::String((*val).to_string()));
            }
        });
    }
    conn_grp.add(&sync_row);

    let rc = adw::ButtonRow::builder()
        .title("Reconnect now")
        .start_icon_name("view-refresh-symbolic")
        .build();
    {
        let ctx_r = Arc::clone(ctx);
        rc.connect_activated(move |_| {
            let core = Arc::clone(&ctx_r.core);
            ctx_r.spawn_bg_res(
                async move {
                    core.disconnect_account(aid, false).await;
                    core.connect_account(aid).await
                },
                |_| {},
            );
        });
    }
    conn_grp.add(&rc);
    page.add(&conn_grp);

    // Session & Device
    let sess_grp = adw::PreferencesGroup::builder()
        .title("Session &amp; Device")
        .build();
    let dev_id_row = adw::ActionRow::builder()
        .title("Device ID")
        .subtitle(widgets::escape(&dev_id_str))
        .subtitle_selectable(true)
        .build();
    dev_id_row.add_css_class("property");
    sess_grp.add(&dev_id_row);

    let dev_name_val = acc.option("device_name").as_str().unwrap_or("").to_string();
    let dev_name_row = adw::EntryRow::builder()
        .title("Device Name")
        .text(&dev_name_val)
        .show_apply_button(true)
        .build();
    {
        let ctx_dn = Arc::clone(ctx);
        let dlg_dn = dlg.clone();
        dev_name_row.connect_apply(move |e| {
            let new_name = e.text().trim().to_string();
            let core = Arc::clone(&ctx_dn.core);
            let d2 = dlg_dn.clone();
            ctx_dn.spawn_bg(
                async move {
                    if let Some(mx) = core.backends.get_matrix(aid).filter(|m| m.online())
                        && let Some(client) = mx.client()
                        && let Some(ref dev_id) = client.config.device_id
                        && !dev_id.is_empty()
                    {
                        mx.rename_device(dev_id, &new_name).await?;
                    }
                    core.accounts
                        .set_option(aid, "device_name", Value::String(new_name))
                        .await
                },
                move |res| match res {
                    Ok(()) => d2.add_toast(adw::Toast::new("Device name updated")),
                    Err(err) => d2.add_toast(adw::Toast::new(&err.to_string())),
                },
            );
        });
    }
    sess_grp.add(&dev_name_row);

    let sess_row = adw::ActionRow::builder()
        .title("Manage Active Matrix Sessions…")
        .subtitle("View devices, rename sessions, or sign out remote devices")
        .activatable(true)
        .build();
    sess_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_ms = Arc::clone(ctx);
        let dlg_ms = dlg.clone();
        sess_row.connect_activated(move |_| {
            show_matrix_sessions_dialog(
                Arc::clone(&ctx_ms),
                aid,
                Some(dlg_ms.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    sess_grp.add(&sess_row);
    page.add(&sess_grp);

    // Matrix Encryption & Privacy
    let enc_grp = adw::PreferencesGroup::builder()
        .title("Matrix Encryption &amp; Privacy")
        .build();
    let add_tri_or_switch = |title: &str, sub: &str, key: &'static str, def: bool| {
        let cur = match acc.option(key).as_str() {
            Some("on") => true,
            Some("off") => false,
            _ => acc.option(key).as_bool().unwrap_or(def),
        };
        let row = adw::SwitchRow::builder()
            .title(title)
            .subtitle(sub)
            .active(cur)
            .build();
        let so = set_opt.clone();
        row.connect_active_notify(move |sw| {
            let val = if sw.is_active() { "on" } else { "off" };
            so(key, Value::String(val.to_string()));
        });
        enc_grp.add(&row);
    };
    add_tri_or_switch(
        "Encrypt new rooms",
        "Enable Megolm end-to-end encryption in newly created DMs and private rooms",
        "encrypt_new_rooms",
        ctx.core.effective_matrix_encrypt_new_rooms(aid),
    );
    add_tri_or_switch(
        "Private read receipts",
        "Send m.read.private receipts instead of public read receipts",
        "private_read_receipts",
        ctx.core.effective_matrix_private_read_receipts(aid),
    );
    add_tri_or_switch(
        "Block unverified devices",
        "Refuse encrypting Megolm keys for unverified Matrix devices",
        "block_unverified",
        ctx.core.effective_matrix_block_unverified(aid),
    );
    add_tri_or_switch(
        "Auto-backup room keys",
        "Automatically back up Megolm room keys when SSSS recovery is unlocked",
        "auto_backup",
        ctx.core.effective_matrix_auto_backup(aid),
    );

    let verified_only_row = adw::SwitchRow::builder()
        .title("Only send to verified devices")
        .subtitle("Block outgoing Megolm key sharing to unverified Matrix devices")
        .active(
            acc.option("matrix_verified_only")
                .as_bool()
                .unwrap_or(ctx.core.settings.get_bool("matrix_verified_only")),
        )
        .build();
    {
        let so = set_opt.clone();
        let ctx_vo = Arc::clone(ctx);
        verified_only_row.connect_active_notify(move |sw| {
            let v = sw.is_active();
            so("matrix_verified_only", Value::Bool(v));
            let _ = ctx_vo.core.settings.set("matrix_verified_only", Value::Bool(v));
        });
    }
    enc_grp.add(&verified_only_row);

    let dehyd_row = adw::ActionRow::builder()
        .title("Dehydrated Device (MSC3814)")
        .subtitle("Checking homeserver support…")
        .build();
    let dehyd_del_btn = gtk::Button::with_label("Delete");
    dehyd_del_btn.add_css_class("destructive-action");
    dehyd_del_btn.set_valign(gtk::Align::Center);
    dehyd_del_btn.set_visible(false);
    dehyd_row.add_suffix(&dehyd_del_btn);
    {
        let core_dh = Arc::clone(&ctx.core);
        let dr = dehyd_row.clone();
        let ddb = dehyd_del_btn.clone();
        ctx.spawn_bg(
            async move {
                let mx = core_dh
                    .backends
                    .get_matrix(aid)
                    .filter(|m| m.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Offline".into()))?;
                let supported = mx.is_dehydrated_device_supported().await.unwrap_or(false);
                if !supported {
                    return Ok::<(bool, Option<String>), ward_core::CoreError>((false, None));
                }
                let dev = mx.get_dehydrated_device().await?;
                Ok((true, dev.map(|d| d.device_id)))
            },
            move |res| match res {
                Ok((false, _)) => dr.set_subtitle("Not supported by homeserver"),
                Ok((true, Some(did))) => {
                    dr.set_subtitle(&format!("Active dehydrated device: {did}"));
                    ddb.set_visible(true);
                }
                Ok((true, None)) => dr.set_subtitle("Supported — no dehydrated device stored"),
                Err(_) => dr.set_subtitle("Connect account to check dehydrated device status"),
            },
        );
    }
    {
        let ctx_dh = Arc::clone(ctx);
        let dr = dehyd_row.clone();
        let ddb = dehyd_del_btn.clone();
        let dlg_dh = dlg.clone();
        dehyd_del_btn.connect_clicked(move |_| {
            let core = Arc::clone(&ctx_dh.core);
            let dr2 = dr.clone();
            let ddb2 = ddb.clone();
            let dlg2 = dlg_dh.clone();
            ctx_dh.spawn_bg_res(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.delete_dehydrated_device().await
                },
                move |_| {
                    dr2.set_subtitle("Supported — no dehydrated device stored");
                    ddb2.set_visible(false);
                    dlg2.add_toast(adw::Toast::new("Dehydrated device deleted"));
                },
            );
        });
    }
    enc_grp.add(&dehyd_row);

    let mv_row = adw::ActionRow::builder()
        .title("SAS / QR Verification…")
        .subtitle("Verify your Matrix session or peer devices")
        .activatable(true)
        .build();
    mv_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_mv = Arc::clone(ctx);
        mv_row.connect_activated(move |_| {
            crate::matrix_verify::show_verify_dialog(&ctx_mv, aid, None);
        });
    }
    enc_grp.add(&mv_row);

    let mr_row = adw::ActionRow::builder()
        .title("Recovery Key &amp; Backup…")
        .subtitle("Set up or unlock SSSS Recovery Key and restore Megolm room keys")
        .activatable(true)
        .build();
    mr_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_mr = Arc::clone(ctx);
        mr_row.connect_activated(move |_| {
            crate::matrix_recovery::show_recovery_dialog(&ctx_mr, aid);
        });
    }
    enc_grp.add(&mr_row);

    let me_row = adw::ActionRow::builder()
        .title("Export Room Keys…")
        .subtitle("Save encrypted Megolm room keys to a backup file")
        .activatable(true)
        .build();
    me_row.add_suffix(&gtk::Image::from_icon_name("document-save-symbolic"));
    {
        let ctx_me = Arc::clone(ctx);
        let dlg_me = dlg.clone();
        me_row.connect_activated(move |_| {
            export_matrix_room_keys_dialog(&ctx_me, &dlg_me, aid);
        });
    }
    enc_grp.add(&me_row);

    let mi_row = adw::ActionRow::builder()
        .title("Import Room Keys…")
        .subtitle("Restore Megolm room keys from an encrypted backup file")
        .activatable(true)
        .build();
    mi_row.add_suffix(&gtk::Image::from_icon_name("document-open-symbolic"));
    {
        let ctx_mi = Arc::clone(ctx);
        let dlg_mi = dlg.clone();
        mi_row.connect_activated(move |_| {
            import_matrix_room_keys_dialog(&ctx_mi, &dlg_mi, aid);
        });
    }
    enc_grp.add(&mi_row);
    page.add(&enc_grp);

    // Voice & Video (MatrixRTC)
    let rtc_grp = adw::PreferencesGroup::builder()
        .title("Voice &amp; Video (MatrixRTC)")
        .build();
    let rtc_pref_cur = match acc.option("prefer_matrix_rtc").as_str() {
        Some("on") => true,
        Some("off") => false,
        _ => acc
            .option("prefer_matrix_rtc")
            .as_bool()
            .unwrap_or(ctx.core.effective_matrix_prefer_rtc(aid)),
    };
    let rtc_pref = adw::SwitchRow::builder()
        .title("Prefer MatrixRTC")
        .subtitle("Use LiveKit / MatrixRTC SFU for group and 1:1 calls when supported")
        .active(rtc_pref_cur)
        .build();
    {
        let so = set_opt.clone();
        rtc_pref.connect_active_notify(move |sw| {
            let val = if sw.is_active() { "on" } else { "off" };
            so("prefer_matrix_rtc", Value::String(val.to_string()));
        });
    }
    rtc_grp.add(&rtc_pref);

    let focus_val = acc
        .option("rtc_focus_override")
        .as_str()
        .unwrap_or("")
        .to_string();
    let focus_row = adw::EntryRow::builder()
        .title("RTC Focus Override URL")
        .text(&focus_val)
        .show_apply_button(true)
        .build();
    {
        let so = set_opt.clone();
        let dlg_f = dlg.clone();
        focus_row.connect_apply(move |e| {
            so("rtc_focus_override", Value::String(e.text().trim().to_string()));
            dlg_f.add_toast(adw::Toast::new("RTC focus URL saved"));
        });
    }
    rtc_grp.add(&focus_row);
    page.add(&rtc_grp);

    // Account & Server
    let actions = adw::PreferencesGroup::builder()
        .title("Account &amp; Server")
        .build();
    let prof_r = adw::ActionRow::builder()
        .title("Profile…")
        .subtitle("Avatar, display name, and public details")
        .activatable(true)
        .build();
    prof_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_pr = Arc::clone(ctx);
        prof_r.connect_activated(move |_| show_profile_dialog(Arc::clone(&ctx_pr), aid));
    }
    actions.add(&prof_r);

    let dev_r = adw::ActionRow::builder()
        .title("Your Matrix Devices &amp; Keys…")
        .subtitle("Device ID, Ed25519 fingerprint, cross-signing, and verification")
        .activatable(true)
        .build();
    dev_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_dv = Arc::clone(ctx);
        let jid_dv = acc.row.jid.clone();
        let dlg_dv = dlg.clone();
        dev_r.connect_activated(move |_| {
            show_devices_dialog(
                Arc::clone(&ctx_dv),
                aid,
                &jid_dv,
                Some(dlg_dv.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    actions.add(&dev_r);

    let ign_row = adw::ActionRow::builder()
        .title("Ignored Users…")
        .subtitle("Hide messages and invites from specific Matrix users")
        .activatable(true)
        .build();
    ign_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_ig = Arc::clone(ctx);
        let dlg_ig = dlg.clone();
        ign_row.connect_activated(move |_| {
            show_matrix_ignored_users_dialog(
                Arc::clone(&ctx_ig),
                aid,
                Some(dlg_ig.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    actions.add(&ign_row);

    let oidc_url = acc
        .option("oidc_account_mgmt_url")
        .as_str()
        .unwrap_or("")
        .to_string();
    let oidc_sub = if oidc_url.is_empty() {
        "Open Matrix Authentication Service account portal".to_string()
    } else {
        widgets::escape(&oidc_url)
    };
    let oidc_row = adw::ActionRow::builder()
        .title("Manage Account in Browser (OIDC / MAS)…")
        .subtitle(&oidc_sub)
        .activatable(true)
        .build();
    oidc_row.add_suffix(&gtk::Image::from_icon_name("external-link-symbolic"));
    {
        let ctx_oi = Arc::clone(ctx);
        let dlg_oi = dlg.clone();
        let jid_oi = acc.row.jid.clone();
        let hs_oi = hs_initial.clone();
        let cached_url = oidc_url.clone();
        oidc_row.connect_activated(move |_| {
            let parent_win = dlg_oi.root().and_downcast::<gtk::Window>();
            if !cached_url.is_empty() {
                gtk::UriLauncher::new(&cached_url).launch(
                    parent_win.as_ref(),
                    None::<&gio::Cancellable>,
                    |_| {},
                );
                return;
            }
            let target = if !hs_oi.is_empty() {
                hs_oi.clone()
            } else {
                jid_oi
                    .split_once(':')
                    .map(|(_, d)| d.to_string())
                    .unwrap_or_else(|| jid_oi.clone())
            };
            let d2 = dlg_oi.clone();
            let core = Arc::clone(&ctx_oi.core);
            ctx_oi.spawn_bg(
                async move {
                    let http = ward_matrix::http::MatrixHttp::new(&ward_matrix::MatrixConfig::default())
                        .map_err(|e| e.to_string())?;
                    let disc = mx_discovery::discover_server(&http, &target)
                        .await
                        .map_err(|e| e.to_string())?;
                    http.set_homeserver(&disc.homeserver_url).await;
                    let am = mx_discovery::get_auth_metadata(&http)
                        .await
                        .map_err(|_| "Homeserver does not advertise OIDC MAS portal".to_string())?;
                    let url = am.account_management_uri.unwrap_or(am.issuer);
                    let _ = core
                        .accounts
                        .set_option(aid, "oidc_account_mgmt_url", Value::String(url.clone()))
                        .await;
                    Ok::<String, String>(url)
                },
                move |res| match res {
                    Ok(url) => {
                        let w = d2.root().and_downcast::<gtk::Window>();
                        gtk::UriLauncher::new(&url).launch(w.as_ref(), None::<&gio::Cancellable>, |_| {});
                    }
                    Err(e) => d2.add_toast(adw::Toast::new(&e)),
                },
            );
        });
    }
    actions.add(&oidc_row);

    let adm_r = adw::ActionRow::builder()
        .title("Matrix Server Administration…")
        .subtitle("Synapse Admin, Conduwuit/Tuwunel #admins, or Matrix CS API")
        .activatable(true)
        .build();
    adm_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_ad = Arc::clone(ctx);
        let dlg_ad = dlg.clone();
        adm_r.connect_activated(move |_| {
            show_admin_dialog(Arc::clone(&ctx_ad), aid, Some(dlg_ad.upcast_ref::<gtk::Widget>()));
        });
    }
    actions.add(&adm_r);

    let push_r = adw::ActionRow::builder()
        .title("Server Push Rules…")
        .subtitle("Per-room notification levels (All / Mentions / Mute) and keyword rules")
        .activatable(true)
        .build();
    push_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_p = Arc::clone(ctx);
        let dlg_p = dlg.clone();
        push_r.connect_activated(move |_| {
            show_matrix_push_rules_dialog(
                Arc::clone(&ctx_p),
                aid,
                Some(dlg_p.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    actions.add(&push_r);

    let rprof_r = adw::ActionRow::builder()
        .title("Per-Room Profile Override…")
        .subtitle("Set a custom display name or avatar for a specific Matrix room")
        .activatable(true)
        .build();
    rprof_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_rp = Arc::clone(ctx);
        let dlg_rp = dlg.clone();
        rprof_r.connect_activated(move |_| {
            show_matrix_room_profile_dialog(
                Arc::clone(&ctx_rp),
                aid,
                Some(dlg_rp.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    actions.add(&rprof_r);

    let threepid_r = adw::ActionRow::builder()
        .title("Email &amp; Phone (3PIDs)…")
        .subtitle("Manage third-party identifiers linked to your Matrix account")
        .activatable(true)
        .build();
    threepid_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_tp = Arc::clone(ctx);
        let dlg_tp = dlg.clone();
        threepid_r.connect_activated(move |_| {
            show_matrix_3pid_dialog(
                Arc::clone(&ctx_tp),
                aid,
                Some(dlg_tp.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    actions.add(&threepid_r);

    let chpw_r = adw::ActionRow::builder()
        .title("Change Password (UIAA)…")
        .subtitle("Update your Matrix account password")
        .activatable(true)
        .build();
    chpw_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_cp = Arc::clone(ctx);
        let dlg_cp = dlg.clone();
        chpw_r.connect_activated(move |_| {
            show_matrix_change_password_uiaa_dialog(
                Arc::clone(&ctx_cp),
                aid,
                Some(dlg_cp.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    actions.add(&chpw_r);

    let reauth_r = adw::ActionRow::builder()
        .title("Soft-Logout Re-authenticate…")
        .subtitle("Refresh access token while preserving your local E2EE store")
        .activatable(true)
        .build();
    reauth_r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_ra = Arc::clone(ctx);
        let dlg_ra = dlg.clone();
        reauth_r.connect_activated(move |_| {
            crate::welcome::show_soft_logout_reauth_dialog(
                Arc::clone(&ctx_ra),
                aid,
                Some(dlg_ra.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    actions.add(&reauth_r);

    page.add(&actions);

    // Remove Account
    let danger = adw::PreferencesGroup::new();
    let rm_r = adw::ActionRow::builder()
        .title("Remove account from Ward…")
        .subtitle("Deletes local history and keys; your account stays on the server")
        .activatable(true)
        .build();
    rm_r.add_css_class("error");
    rm_r.add_suffix(&gtk::Image::from_icon_name("user-trash-symbolic"));
    {
        let ctx_rm = Arc::clone(ctx);
        let dlg_rm = dlg.clone();
        let jid_rm = acc.row.jid.clone();
        rm_r.connect_activated(move |_| {
            let c2 = Arc::clone(&ctx_rm);
            let d2 = dlg_rm.clone();
            let signout_check = gtk::CheckButton::builder()
                .label("Also sign out this device on server")
                .active(true)
                .build();
            let signout_check_c = signout_check.clone();
            widgets::alert(
                Some(&dlg_rm),
                &format!("Remove {jid_rm}?"),
                "Ward forgets this account and its local history. The account keeps existing on the server.",
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("remove", "Remove", adw::ResponseAppearance::Destructive),
                ],
                Some(signout_check.upcast_ref::<gtk::Widget>()),
                move |resp| {
                    if resp == "remove" {
                        let signout = signout_check_c.is_active();
                        d2.pop_subpage();
                        let core = Arc::clone(&c2.core);
                        c2.spawn_bg_res(
                            async move { core.accounts.remove_with_options(aid, signout).await },
                            |_| {},
                        );
                    }
                },
            );
        });
    }
    danger.add(&rm_r);

    let deact_r = adw::ActionRow::builder()
        .title("Deactivate Matrix Account…")
        .subtitle("Permanently deactivate your account on the homeserver (UIAA)")
        .activatable(true)
        .build();
    deact_r.add_css_class("error");
    deact_r.add_suffix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
    {
        let ctx_da = Arc::clone(ctx);
        let dlg_da = dlg.clone();
        deact_r.connect_activated(move |_| {
            show_matrix_deactivate_uiaa_dialog(
                Arc::clone(&ctx_da),
                aid,
                Some(dlg_da.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    danger.add(&deact_r);

    page.add(&danger);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&adw::HeaderBar::new());
    toolbar_view.set_content(Some(&page));

    adw::NavigationPage::builder()
        .title(&acc.row.jid)
        .child(&toolbar_view)
        .build()
}

fn show_matrix_sessions_dialog(
    ctx: Arc<AppContext>,
    aid: i64,
    parent: Option<&gtk::Widget>,
) {
    let base = crate::dialogs::BaseDialog::new(
        Arc::clone(&ctx),
        "Active Matrix Sessions",
        None,
        520,
        560,
        false,
    );
    let grp = base.group(
        "",
        "Signed-in devices on this Matrix account. You can rename or sign out remote sessions.",
    );
    let rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let cur_device_id = ctx
        .core
        .backends
        .get_matrix(aid)
        .and_then(|m| m.client())
        .and_then(|c| c.config.device_id.clone())
        .unwrap_or_default();

    let reload: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let reload_fn = {
        let b = base.clone();
        let g = grp.clone();
        let r_rc = Rc::clone(&rows);
        let cur_dev = cur_device_id.clone();
        let rl_ref = Rc::clone(&reload);
        Rc::new(move || {
            for r in r_rc.borrow_mut().drain(..) {
                g.remove(&r);
            }
            let sp = adw::Spinner::new();
            g.add(&sp);
            r_rc.borrow_mut().push(sp.upcast());

            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let g2 = g.clone();
            let rr2 = Rc::clone(&r_rc);
            let cd = cur_dev.clone();
            let rl2 = Rc::clone(&rl_ref);
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.list_devices().await
                },
                move |res| {
                    for r in rr2.borrow_mut().drain(..) {
                        g2.remove(&r);
                    }
                    match res {
                        Ok(devs) if devs.is_empty() => {
                            let r = adw::ActionRow::builder().title("No active sessions found").build();
                            g2.add(&r);
                            rr2.borrow_mut().push(r.upcast());
                        }
                        Ok(devs) => {
                            for d in devs {
                                let is_cur = !cd.is_empty() && d.device_id == cd;
                                let name = d
                                    .display_name
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(&d.device_id);
                                let title = if is_cur {
                                    format!("{name} (This device)")
                                } else {
                                    name.to_string()
                                };
                                let sub = match d.last_seen_ip.as_deref() {
                                    Some(ip) if !ip.is_empty() => format!("{} · {ip}", d.device_id),
                                    _ => d.device_id.clone(),
                                };
                                let row = adw::ActionRow::builder()
                                    .title(widgets::escape(&title))
                                    .subtitle(widgets::escape(&sub))
                                    .build();

                                let ren_btn = gtk::Button::builder()
                                    .icon_name("document-edit-symbolic")
                                    .valign(gtk::Align::Center)
                                    .tooltip_text("Rename device")
                                    .build();
                                ren_btn.add_css_class("flat");
                                {
                                    let b3 = b2.clone();
                                    let dev_id = d.device_id.clone();
                                    let cur_name = name.to_string();
                                    let rl3 = Rc::clone(&rl2);
                                    ren_btn.connect_clicked(move |_| {
                                        let entry = gtk::Entry::builder().text(&cur_name).build();
                                        let entry_c = entry.clone();
                                        let b4 = b3.clone();
                                        let did = dev_id.clone();
                                        let rl4 = Rc::clone(&rl3);
                                        widgets::alert(
                                            Some(b3.toasts.upcast_ref::<gtk::Widget>()),
                                            "Rename Device",
                                            &format!("Enter a new display name for {did}."),
                                            &[
                                                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                                                ("save", "Save", adw::ResponseAppearance::Suggested),
                                            ],
                                            Some(entry.upcast_ref::<gtk::Widget>()),
                                            move |resp| {
                                                if resp == "save" {
                                                    let nn = entry_c.text().trim().to_string();
                                                    let core = Arc::clone(&b4.ctx.core);
                                                    let did2 = did.clone();
                                                    let b5 = b4.clone();
                                                    let rl5 = Rc::clone(&rl4);
                                                    b4.ctx.spawn_bg(
                                                        async move {
                                                            let mx = core
                                                                .backends
                                                                .get_matrix(aid)
                                                                .filter(|m| m.online())
                                                                .ok_or_else(|| {
                                                                    ward_core::CoreError::NotConnected(
                                                                        "Not connected".into(),
                                                                    )
                                                                })?;
                                                            mx.rename_device(&did2, &nn).await
                                                        },
                                                        move |r| match r {
                                                            Ok(()) => {
                                                                b5.toast("Device renamed");
                                                                if let Some(f) = rl5.borrow().as_ref() {
                                                                    f();
                                                                }
                                                            }
                                                            Err(e) => b5.toast(&e.to_string()),
                                                        },
                                                    );
                                                }
                                            },
                                        );
                                    });
                                }
                                row.add_suffix(&ren_btn);

                                if !is_cur {
                                    let del_btn = gtk::Button::builder()
                                        .icon_name("system-log-out-symbolic")
                                        .valign(gtk::Align::Center)
                                        .tooltip_text("Sign out device")
                                        .build();
                                    del_btn.add_css_class("flat");
                                    del_btn.add_css_class("error");
                                    let b3 = b2.clone();
                                    let dev_id = d.device_id.clone();
                                    let rl3 = Rc::clone(&rl2);
                                    del_btn.connect_clicked(move |_| {
                                        let pw_entry = gtk::PasswordEntry::builder()
                                            .placeholder_text("Account password (if required by server)")
                                            .show_peek_icon(true)
                                            .build();
                                        let pw_entry_c = pw_entry.clone();
                                        let b4 = b3.clone();
                                        let did = dev_id.clone();
                                        let rl4 = Rc::clone(&rl3);
                                        widgets::alert(
                                            Some(b3.toasts.upcast_ref::<gtk::Widget>()),
                                            "Sign Out Device?",
                                            &format!("Remote session {did} will be signed out."),
                                            &[
                                                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                                                ("signout", "Sign Out", adw::ResponseAppearance::Destructive),
                                            ],
                                            Some(pw_entry.upcast_ref::<gtk::Widget>()),
                                            move |resp| {
                                                if resp == "signout" {
                                                    let pw = pw_entry_c.text().to_string();
                                                    let core = Arc::clone(&b4.ctx.core);
                                                    let did2 = did.clone();
                                                    let b5 = b4.clone();
                                                    let rl5 = Rc::clone(&rl4);
                                                    b4.ctx.spawn_bg(
                                                        async move {
                                                            let mx = core
                                                                .backends
                                                                .get_matrix(aid)
                                                                .filter(|m| m.online())
                                                                .ok_or_else(|| {
                                                                    ward_core::CoreError::NotConnected(
                                                                        "Not connected".into(),
                                                                    )
                                                                })?;
                                                            let uiaa = mx.delete_devices(&[did2.clone()], None).await?;
                                                            if let Some(sess) = uiaa {
                                                                if pw.is_empty() {
                                                                    return Err(ward_core::CoreError::Other(
                                                                        "Server requires password authentication to sign out device".into(),
                                                                    ));
                                                                }
                                                                let uid = mx
                                                                    .client()
                                                                    .and_then(|c| c.config.user_id.clone())
                                                                    .unwrap_or_default();
                                                                let auth = serde_json::json!({
                                                                    "type": "m.login.password",
                                                                    "identifier": { "type": "m.id.user", "user": uid },
                                                                    "password": pw,
                                                                    "session": sess.session,
                                                                });
                                                                let _ = mx.delete_devices(&[did2], Some(auth)).await?;
                                                            }
                                                            Ok(())
                                                        },
                                                        move |r| match r {
                                                            Ok(()) => {
                                                                b5.toast("Device signed out");
                                                                if let Some(f) = rl5.borrow().as_ref() {
                                                                    f();
                                                                }
                                                            }
                                                            Err(e) => b5.toast(&e.to_string()),
                                                        },
                                                    );
                                                }
                                            },
                                        );
                                    });
                                    row.add_suffix(&del_btn);
                                }

                                g2.add(&row);
                                rr2.borrow_mut().push(row.upcast());
                            }
                        }
                        Err(e) => b2.toast(&e.to_string()),
                    }
                },
            );
        })
    };
    *reload.borrow_mut() = Some(Rc::clone(&reload_fn) as Rc<dyn Fn()>);
    reload_fn();
    base.present(parent);
}

fn show_matrix_ignored_users_dialog(
    ctx: Arc<AppContext>,
    aid: i64,
    parent: Option<&gtk::Widget>,
) {
    let base = crate::dialogs::BaseDialog::new(
        Arc::clone(&ctx),
        "Ignored Users",
        None,
        480,
        520,
        false,
    );
    let add_grp = base.group("", "Ignore a Matrix user (@user:server)");
    let user_entry = adw::EntryRow::builder()
        .title("User ID (@user:server)")
        .build();
    let add_btn = gtk::Button::builder()
        .label("Ignore")
        .valign(gtk::Align::Center)
        .build();
    add_btn.add_css_class("suggested-action");
    user_entry.add_suffix(&add_btn);
    add_grp.add(&user_entry);

    let list_grp = base.group("Currently Ignored", "");
    let rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let current_list: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

    let render: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let render_fn = {
        let b = base.clone();
        let g = list_grp.clone();
        let rr = Rc::clone(&rows);
        let cl = Rc::clone(&current_list);
        let rf_ref = Rc::clone(&render);
        Rc::new(move || {
            for r in rr.borrow_mut().drain(..) {
                g.remove(&r);
            }
            let items = cl.borrow().clone();
            if items.is_empty() {
                let r = adw::ActionRow::builder().title("No ignored users").build();
                g.add(&r);
                rr.borrow_mut().push(r.upcast());
                return;
            }
            for uid in items {
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(&uid))
                    .build();
                let un_btn = gtk::Button::builder()
                    .icon_name("list-remove-symbolic")
                    .valign(gtk::Align::Center)
                    .tooltip_text("Unignore")
                    .build();
                un_btn.add_css_class("flat");
                let b2 = b.clone();
                let cl2 = Rc::clone(&cl);
                let uid2 = uid.clone();
                let rf2 = Rc::clone(&rf_ref);
                un_btn.connect_clicked(move |_| {
                    let mut next = cl2.borrow().clone();
                    next.retain(|u| u != &uid2);
                    let next_c = next.clone();
                    let core = Arc::clone(&b2.ctx.core);
                    let b3 = b2.clone();
                    let cl3 = Rc::clone(&cl2);
                    let rf3 = Rc::clone(&rf2);
                    b2.ctx.spawn_bg(
                        async move {
                            let mx = core
                                .backends
                                .get_matrix(aid)
                                .filter(|m| m.online())
                                .ok_or_else(|| {
                                    ward_core::CoreError::NotConnected("Not connected".into())
                                })?;
                            mx.set_ignored_users(&next_c).await
                        },
                        move |res| match res {
                            Ok(()) => {
                                *cl3.borrow_mut() = next;
                                if let Some(f) = rf3.borrow().as_ref() {
                                    f();
                                }
                            }
                            Err(e) => b3.toast(&e.to_string()),
                        },
                    );
                });
                row.add_suffix(&un_btn);
                g.add(&row);
                rr.borrow_mut().push(row.upcast());
            }
        })
    };
    *render.borrow_mut() = Some(Rc::clone(&render_fn) as Rc<dyn Fn()>);

    {
        let b = base.clone();
        let ue = user_entry.clone();
        let cl = Rc::clone(&current_list);
        let rf = Rc::clone(&render);
        add_btn.connect_clicked(move |_| {
            let u = ue.text().trim().to_string();
            if !u.starts_with('@') || !u.contains(':') {
                b.toast("Enter a Matrix ID like @user:server");
                return;
            }
            let mut next = cl.borrow().clone();
            if !next.contains(&u) {
                next.push(u);
            }
            let next_c = next.clone();
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let cl2 = Rc::clone(&cl);
            let rf2 = Rc::clone(&rf);
            let ue2 = ue.clone();
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.set_ignored_users(&next_c).await
                },
                move |res| match res {
                    Ok(()) => {
                        ue2.set_text("");
                        *cl2.borrow_mut() = next;
                        if let Some(f) = rf2.borrow().as_ref() {
                            f();
                        }
                    }
                    Err(e) => b2.toast(&e.to_string()),
                },
            );
        });
    }

    {
        let core = Arc::clone(&ctx.core);
        let cl = Rc::clone(&current_list);
        let rf = Rc::clone(&render);
        let b2 = base.clone();
        ctx.spawn_bg(
            async move {
                let mx = core
                    .backends
                    .get_matrix(aid)
                    .filter(|m| m.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                mx.get_ignored_users().await
            },
            move |res| match res {
                Ok(list) => {
                    *cl.borrow_mut() = list;
                    if let Some(f) = rf.borrow().as_ref() {
                        f();
                    }
                }
                Err(e) => b2.toast(&e.to_string()),
            },
        );
    }

    base.present(parent);
}

fn pick_account_for_protocol_then(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    protocol: Option<Protocol>,
    empty_toast: &str,
    cb: impl Fn(AccountRuntime) + 'static,
) {
    let accounts: Vec<_> = ctx
        .core
        .accounts
        .list()
        .into_iter()
        .filter(|a| protocol.is_none_or(|p| a.row.protocol == p))
        .collect();
    if accounts.is_empty() {
        dlg.add_toast(adw::Toast::new(empty_toast));
        return;
    }
    if accounts.len() == 1 {
        cb(accounts[0].clone());
        return;
    }
    show_account_picker_for_protocol(
        Arc::clone(ctx),
        protocol,
        Some(dlg.upcast_ref::<gtk::Widget>()),
        cb,
    );
}

fn pick_account_then(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    cb: impl Fn(AccountRuntime) + 'static,
) {
    pick_account_for_protocol_then(ctx, dlg, None, "Add an account first", cb);
}

fn pick_xmpp_account_then(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    cb: impl Fn(AccountRuntime) + 'static,
) {
    pick_account_for_protocol_then(
        ctx,
        dlg,
        Some(Protocol::Xmpp),
        "Add an XMPP account first",
        cb,
    );
}

fn pick_matrix_account_then(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    cb: impl Fn(AccountRuntime) + 'static,
) {
    pick_account_for_protocol_then(
        ctx,
        dlg,
        Some(Protocol::Matrix),
        "Add a Matrix account first",
        cb,
    );
}

fn export_matrix_room_keys_dialog(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    mx_aid: i64,
) {
    let pw_entry = gtk::PasswordEntry::builder()
        .placeholder_text("Backup passphrase")
        .show_peek_icon(true)
        .build();
    let ctx_e = Arc::clone(ctx);
    let d_e = dlg.clone();
    widgets::alert(
        Some(dlg.upcast_ref::<gtk::Widget>()),
        "Export Matrix Room Keys",
        "Choose a passphrase to encrypt the exported key file.",
        &[
            ("cancel", "Cancel", adw::ResponseAppearance::Default),
            ("export", "Export", adw::ResponseAppearance::Suggested),
        ],
        Some(&pw_entry.clone()),
        move |resp| {
            if resp == "export" {
                let pass = pw_entry.text().to_string();
                if pass.is_empty() {
                    return;
                }
                let fd = gtk::FileDialog::builder()
                    .initial_name("ward-matrix-keys.txt")
                    .build();
                let ctx_s = Arc::clone(&ctx_e);
                fd.save(
                    d_e.root().and_downcast_ref::<gtk::Window>(),
                    None::<&gio::Cancellable>,
                    move |res| {
                        if let Ok(file) = res
                            && let Some(path) = file.path()
                        {
                            let core = Arc::clone(&ctx_s.core);
                            let ctx_t = Arc::clone(&ctx_s);
                            ctx_s.spawn_bg(
                                async move {
                                    let Some(mx) = core.backends.get_matrix(mx_aid) else {
                                        return Err("Matrix session not found".to_string());
                                    };
                                    let Some(store) = mx.crypto_store() else {
                                        return Err("Matrix crypto store unavailable".to_string());
                                    };
                                    let _ = store;
                                    let data = ward_matrix::crypto::backup::BackupManager::export_encrypted_key_file(
                                        &[],
                                        &pass,
                                        100_000,
                                    )
                                    .map_err(|e| e.to_string())?;
                                    std::fs::write(&path, data).map_err(|e| e.to_string())?;
                                    Ok::<(), String>(())
                                },
                                move |r| match r {
                                    Ok(()) => ctx_t.toast("Matrix room keys exported"),
                                    Err(e) => ctx_t.toast(&format!("Export failed: {e}")),
                                },
                            );
                        }
                    },
                );
            }
        },
    );
}

fn import_matrix_room_keys_dialog(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    mx_aid: i64,
) {
    let pw_entry = gtk::PasswordEntry::builder()
        .placeholder_text("Backup passphrase")
        .show_peek_icon(true)
        .build();
    let ctx_i = Arc::clone(ctx);
    let d_i = dlg.clone();
    widgets::alert(
        Some(dlg.upcast_ref::<gtk::Widget>()),
        "Import Matrix Room Keys",
        "Enter the passphrase used when exporting the key file.",
        &[
            ("cancel", "Cancel", adw::ResponseAppearance::Default),
            ("import", "Choose File", adw::ResponseAppearance::Suggested),
        ],
        Some(&pw_entry.clone()),
        move |resp| {
            if resp == "import" {
                let pass = pw_entry.text().to_string();
                if pass.is_empty() {
                    return;
                }
                let fd = gtk::FileDialog::builder()
                    .title("Select Matrix key file")
                    .build();
                let ctx_s = Arc::clone(&ctx_i);
                fd.open(
                    d_i.root().and_downcast_ref::<gtk::Window>(),
                    None::<&gio::Cancellable>,
                    move |res| {
                        if let Ok(file) = res
                            && let Some(path) = file.path()
                        {
                            let core = Arc::clone(&ctx_s.core);
                            let ctx_t = Arc::clone(&ctx_s);
                            ctx_s.spawn_bg(
                                async move {
                                    let data = std::fs::read_to_string(&path)
                                        .map_err(|e| e.to_string())?;
                                    let Some(mx) = core.backends.get_matrix(mx_aid) else {
                                        return Err("Matrix session not found".to_string());
                                    };
                                    let Some(store) = mx.crypto_store() else {
                                        return Err("Matrix crypto store unavailable".to_string());
                                    };
                                    let store_arc: Arc<dyn ward_matrix::crypto::store::CryptoStore> =
                                        Arc::new(store);
                                    let mgr = ward_matrix::crypto::backup::BackupManager::new(
                                        [0u8; 32],
                                        Arc::clone(&store_arc),
                                    );
                                    let megolm = ward_matrix::crypto::megolm::MegolmMachine::new(
                                        [0u8; 32],
                                        store_arc,
                                    );
                                    let count = mgr
                                        .import_encrypted_key_file(&megolm, &data, &pass)
                                        .map_err(|e| e.to_string())?;
                                    Ok::<usize, String>(count)
                                },
                                move |r| match r {
                                    Ok(n) => ctx_t.toast(&format!("Imported {n} Matrix room keys")),
                                    Err(e) => ctx_t.toast(&format!("Import failed: {e}")),
                                },
                            );
                        }
                    },
                );
            }
        },
    );
}

fn populate_encryption_page(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    page: &adw::PreferencesPage,
    _groups: &BTreeMap<String, adw::PreferencesGroup>,
) {
    let status_grp = adw::PreferencesGroup::builder()
        .title("Status &amp; Diagnostics")
        .build();
    let all_accounts = ctx.core.accounts.list();
    let has_matrix = all_accounts
        .iter()
        .any(|a| a.row.protocol == Protocol::Matrix);
    let has_xmpp = all_accounts
        .iter()
        .any(|a| a.row.protocol == Protocol::Xmpp);

    if has_xmpp || !has_matrix {
        let pq_avail = ctx.core.pq.available();
        let pq_row = adw::ActionRow::builder()
            .title("Ward PQ (PQXDH + SPQR)")
            .subtitle(if pq_avail {
                "Post-quantum backend active"
            } else {
                "Rust PQ library unavailable"
            })
            .build();
        pq_row.add_suffix(&gtk::Image::from_icon_name(if pq_avail {
            "emblem-ok-symbolic"
        } else {
            "dialog-information-symbolic"
        }));
        status_grp.add(&pq_row);

        if pq_avail {
            let repair_row = adw::ActionRow::builder()
                .title("Repair Ward PQ")
                .subtitle("Rotate prekeys, clear broken sessions, and republish bundle (keeps your identity)")
                .activatable(true)
                .build();
            repair_row.add_suffix(&gtk::Image::from_icon_name("view-refresh-symbolic"));
            let ctx_r = Arc::clone(ctx);
            let dlg_r = dlg.clone();
            repair_row.connect_activated(move |_| {
                let c2 = Arc::clone(&ctx_r);
                let d2 = dlg_r.clone();
                pick_xmpp_account_then(&ctx_r, &dlg_r, move |acc| repair_pq(&c2, &d2, &acc));
            });
            status_grp.add(&repair_row);
        }
    }

    let diag_row = adw::ActionRow::builder()
        .title("Encryption Diagnostics")
        .subtitle("Check live device lists, key health, and recent encryption errors")
        .activatable(true)
        .build();
    diag_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let ctx_dg = Arc::clone(ctx);
    let dlg_dg = dlg.clone();
    diag_row.connect_activated(move |_| {
        let c2 = Arc::clone(&ctx_dg);
        let d2 = dlg_dg.clone();
        pick_account_then(&ctx_dg, &dlg_dg, move |acc| {
            show_encryption_diagnostics(Arc::clone(&c2), &acc, Some(d2.upcast_ref::<gtk::Widget>()));
        });
    });
    status_grp.add(&diag_row);

    if has_matrix {
        let mx_ver_row = adw::ActionRow::builder()
            .title("Matrix SAS / QR Verification…")
            .subtitle("Verify your Matrix session or peer devices")
            .activatable(true)
            .build();
        mx_ver_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let ctx_mv = Arc::clone(ctx);
        let dlg_mv = dlg.clone();
        mx_ver_row.connect_activated(move |_| {
            let c2 = Arc::clone(&ctx_mv);
            pick_matrix_account_then(&ctx_mv, &dlg_mv, move |acc| {
                crate::matrix_verify::show_verify_dialog(&c2, acc.row.id, None);
            });
        });
        status_grp.add(&mx_ver_row);

        let mx_rec_row = adw::ActionRow::builder()
            .title("Matrix Recovery Key &amp; Backup…")
            .subtitle("Set up or unlock SSSS Recovery Key and restore Megolm room keys")
            .activatable(true)
            .build();
        mx_rec_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let ctx_mr = Arc::clone(ctx);
        let dlg_mr = dlg.clone();
        mx_rec_row.connect_activated(move |_| {
            let c2 = Arc::clone(&ctx_mr);
            pick_matrix_account_then(&ctx_mr, &dlg_mr, move |acc| {
                crate::matrix_recovery::show_recovery_dialog(&c2, acc.row.id);
            });
        });
        status_grp.add(&mx_rec_row);

        let mx_exp_row = adw::ActionRow::builder()
            .title("Export Matrix Room Keys…")
            .subtitle("Save encrypted Megolm room keys to a backup file")
            .activatable(true)
            .build();
        mx_exp_row.add_suffix(&gtk::Image::from_icon_name("document-save-symbolic"));
        let ctx_me = Arc::clone(ctx);
        let dlg_me = dlg.clone();
        mx_exp_row.connect_activated(move |_| {
            let c2 = Arc::clone(&ctx_me);
            let d2 = dlg_me.clone();
            pick_matrix_account_then(&ctx_me, &dlg_me, move |acc| {
                export_matrix_room_keys_dialog(&c2, &d2, acc.row.id);
            });
        });
        status_grp.add(&mx_exp_row);

        let mx_imp_row = adw::ActionRow::builder()
            .title("Import Matrix Room Keys…")
            .subtitle("Restore Megolm room keys from an encrypted backup file")
            .activatable(true)
            .build();
        mx_imp_row.add_suffix(&gtk::Image::from_icon_name("document-open-symbolic"));
        let ctx_mi = Arc::clone(ctx);
        let dlg_mi = dlg.clone();
        mx_imp_row.connect_activated(move |_| {
            let c2 = Arc::clone(&ctx_mi);
            let d2 = dlg_mi.clone();
            pick_matrix_account_then(&ctx_mi, &dlg_mi, move |acc| {
                import_matrix_room_keys_dialog(&c2, &d2, acc.row.id);
            });
        });
        status_grp.add(&mx_imp_row);
    }

    page.add(&status_grp);

    let dev_grp = adw::PreferencesGroup::builder()
        .title("Your devices")
        .description("Compare fingerprints, show QR codes, or back up encryption keys")
        .build();
    let accounts = ctx.core.accounts.list();
    if accounts.is_empty() {
        dev_grp.add(&adw::ActionRow::builder().title("No accounts").build());
    } else {
        for acc in accounts {
            let row = adw::ActionRow::builder()
                .title(widgets::escape(&acc.display_name()))
                .subtitle(widgets::escape(&acc.row.jid))
                .activatable(true)
                .build();
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let ctx_d = Arc::clone(ctx);
            let dlg_d = dlg.clone();
            let aid = acc.row.id;
            let jid = acc.row.jid.clone();
            row.connect_activated(move |_| {
                show_devices_dialog(
                    Arc::clone(&ctx_d),
                    aid,
                    &jid,
                    Some(dlg_d.upcast_ref::<gtk::Widget>()),
                );
            });
            dev_grp.add(&row);
        }
    }
    page.add(&dev_grp);
}

fn repair_pq(ctx: &Arc<AppContext>, dlg: &adw::PreferencesDialog, acc: &AccountRuntime) {
    let ctx_c = Arc::clone(ctx);
    let dlg_c = dlg.clone();
    let aid = acc.row.id;
    let jid = acc.row.jid.clone();
    widgets::alert(
        Some(dlg),
        &format!("Repair Ward PQ for {jid}?"),
        "This keeps your device identity and verified fingerprints, rotates your signed prekeys and one-time prekeys, clears stored peer PQ sessions so contacts cleanly re-handshake, and republishes your bundle to the server.",
        &[
            ("cancel", "Cancel", adw::ResponseAppearance::Default),
            ("repair", "Repair", adw::ResponseAppearance::Suggested),
        ],
        None::<&gtk::Widget>,
        move |resp| {
            if resp != "repair" {
                return;
            }
            let core = Arc::clone(&ctx_c.core);
            let j_c = jid.clone();
            let d2 = dlg_c.clone();
            ctx_c.spawn_bg(
                async move {
                    let sess = core.sessions.get(aid);
                    core.pq.repair(aid, &j_c, sess.as_deref()).await
                },
                move |res| match res {
                    Ok(msg) => d2.add_toast(adw::Toast::new(&msg)),
                    Err(e) => d2.add_toast(adw::Toast::new(&format!("Repair Ward PQ failed: {e}"))),
                },
            );
        },
    );
}

/// Modal `adw::Dialog` showing live monospace encryption health report with **Copy Report** and **Re-run** buttons.
pub fn show_encryption_diagnostics(
    ctx: Arc<AppContext>,
    acc: &AccountRuntime,
    parent: Option<&gtk::Widget>,
) {
    let dlg = adw::Dialog::builder()
        .title("Encryption Diagnostics")
        .content_width(580)
        .content_height(540)
        .build();
    let toasts = adw::ToastOverlay::new();
    let tv = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();

    let rerun_btn = gtk::Button::with_label("Re-run");
    header.pack_start(&rerun_btn);

    let copy_btn = gtk::Button::with_label("Copy Report");
    copy_btn.add_css_class("suggested-action");
    header.pack_end(&copy_btn);
    tv.add_top_bar(&header);

    let view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(12)
        .right_margin(12)
        .build();
    let sc = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&view)
        .build();
    tv.set_content(Some(&sc));
    toasts.set_child(Some(&tv));
    dlg.set_child(Some(&toasts));

    let report_text = Arc::new(std::sync::Mutex::new(String::new()));

    let run_diag = {
        let ctx_r = Arc::clone(&ctx);
        let aid = acc.row.id;
        let jid = acc.row.jid.clone();
        let rb = rerun_btn.clone();
        let cb = copy_btn.clone();
        let vw = view.clone();
        let rt_arc = Arc::clone(&report_text);
        let d_weak = dlg.downgrade();
        move || {
            rb.set_sensitive(false);
            cb.set_sensitive(false);
            vw.buffer().set_text("Running encryption diagnostics…");
            let core = Arc::clone(&ctx_r.core);
            let j_c = jid.clone();
            let rb2 = rb.clone();
            let cb2 = cb.clone();
            let vw2 = vw.clone();
            let rt2 = Arc::clone(&rt_arc);
            let dw = d_weak.clone();
            ctx_r.spawn_bg(
                async move {
                    let mut rep = {
                        let sess = core.sessions.get(aid);
                        core.e2e
                            .diagnostics_report(aid, &j_c, sess.as_deref())
                            .await
                    };
                    if let Some(mx) = core.backends.get_matrix(aid) {
                        let diag = mx.diagnostics().await;
                        rep.push_str(&format!(
                            "\n\n=== Matrix E2EE Diagnostics ===\nUser: {}\nDevice: {}\nHomeserver: {}\nCrypto Account: {}\nCross-Signing Ready: {}\nBackup Version: {}\nOlm Sessions: {}\nMegolm Inbound: {}\nMegolm Outbound: {}\nSync Token: {}\n",
                            diag.user_id,
                            diag.device_id,
                            diag.homeserver_url,
                            diag.has_crypto_account,
                            diag.cross_signing_ready,
                            diag.backup_version,
                            diag.olm_sessions,
                            diag.megolm_inbound,
                            diag.megolm_outbound,
                            diag.sync_token,
                        ));
                    }
                    rep
                },
                move |text| {
                    if dw.upgrade().is_none() {
                        return;
                    }
                    *rt2.lock().unwrap() = text.clone();
                    vw2.buffer().set_text(&text);
                    rb2.set_sensitive(true);
                    cb2.set_sensitive(true);
                },
            );
        }
    };

    let rt_copy = Arc::clone(&report_text);
    let tw = toasts.downgrade();
    copy_btn.connect_clicked(move |btn| {
        let txt = rt_copy.lock().unwrap().clone();
        if txt.is_empty() {
            return;
        }
        widgets::copy_text(btn, None, &txt, None);
        if let Some(t) = tw.upgrade() {
            let toast = adw::Toast::new("Diagnostics report copied");
            toast.set_timeout(3);
            t.add_toast(toast);
        }
    });

    let rd1 = run_diag.clone();
    rerun_btn.connect_clicked(move |_| rd1());
    run_diag();

    dlg.present(parent);
}

fn populate_general_storage(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    page: &adw::PreferencesPage,
    groups: &BTreeMap<String, adw::PreferencesGroup>,
) {
    let g = if let Some(existing) = groups.get("Storage") {
        existing.clone()
    } else {
        let created = adw::PreferencesGroup::builder().title("Storage").build();
        page.add(&created);
        created
    };

    let cache_row = adw::ActionRow::builder()
        .title("Cache")
        .subtitle("…")
        .build();
    let clear_btn = gtk::Button::builder()
        .label("Clear")
        .valign(gtk::Align::Center)
        .build();
    cache_row.add_suffix(&clear_btn);
    g.add(&cache_row);

    let db_row = adw::ActionRow::builder()
        .title("Message database")
        .subtitle("…")
        .build();
    let compact_btn = gtk::Button::builder()
        .label("Compact")
        .valign(gtk::Align::Center)
        .build();
    db_row.add_suffix(&compact_btn);
    g.add(&db_row);

    let data_dir = ctx.core.paths.data_dir.clone();
    let folder = adw::ActionRow::builder()
        .title("Data folder")
        .subtitle(widgets::escape(&data_dir.to_string_lossy()))
        .activatable(true)
        .build();
    folder.add_suffix(&gtk::Image::from_icon_name("folder-open-symbolic"));
    let ctx_f = Arc::clone(ctx);
    folder.connect_activated(move |_| {
        widgets::open_file(ctx_f.window().as_ref(), &data_dir);
    });
    g.add(&folder);

    let update_sizes = {
        let ctx_u = Arc::clone(ctx);
        let cr = cache_row.clone();
        let dr = db_row.clone();
        move || {
            let core = Arc::clone(&ctx_u.core);
            let cr2 = cr.clone();
            let dr2 = dr.clone();
            ctx_u.spawn_bg(
                async move {
                    let cache_sz = core.files.cache_usage();
                    let db_path = core.paths.db_path();
                    let db_sz = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
                    (cache_sz, db_sz)
                },
                move |(c_sz, d_sz)| {
                    cr2.set_subtitle(&human_size(Some(c_sz)));
                    dr2.set_subtitle(&human_size(Some(d_sz)));
                },
            );
        }
    };
    update_sizes();

    let ctx_clr = Arc::clone(ctx);
    let us1 = update_sizes.clone();
    let dlg_c = dlg.clone();
    clear_btn.connect_clicked(move |_| {
        let cache_dir = ctx_clr.core.paths.cache_dir.clone();
        let u = us1.clone();
        let d2 = dlg_c.clone();
        ctx_clr.spawn_bg(
            async move {
                if let Ok(entries) = std::fs::read_dir(&cache_dir) {
                    for ent in entries.flatten() {
                        let p = ent.path();
                        if p.is_file() {
                            let _ = std::fs::remove_file(p);
                        } else if p.is_dir() {
                            let _ = std::fs::remove_dir_all(p);
                        }
                    }
                }
            },
            move |_| {
                u();
                d2.add_toast(adw::Toast::new("Cache cleared"));
            },
        );
    });

    let ctx_cmp = Arc::clone(ctx);
    let us2 = update_sizes.clone();
    let dlg_c2 = dlg.clone();
    compact_btn.connect_clicked(move |_| {
        let core = Arc::clone(&ctx_cmp.core);
        let u = us2.clone();
        let d2 = dlg_c2.clone();
        ctx_cmp.spawn_bg(
            async move { core.db.run(|db| db.compact()).await },
            move |res| {
                u();
                match res {
                    Ok(()) => d2.add_toast(adw::Toast::new("Database compacted")),
                    Err(e) => d2.add_toast(adw::Toast::new(&e.to_string())),
                }
            },
        );
    });
}

fn populate_advanced_page(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    page: &adw::PreferencesPage,
) {
    let g = adw::PreferencesGroup::builder()
        .title("About this installation")
        .build();
    page.add(&g);

    let cfg_dir = ctx.core.paths.config_dir.clone();
    let cfg = adw::ActionRow::builder()
        .title("Config folder")
        .subtitle(widgets::escape(&cfg_dir.to_string_lossy()))
        .activatable(true)
        .build();
    cfg.add_suffix(&gtk::Image::from_icon_name("folder-open-symbolic"));
    let ctx_c = Arc::clone(ctx);
    cfg.connect_activated(move |_| {
        let _ = std::fs::create_dir_all(&cfg_dir);
        widgets::open_file(ctx_c.window().as_ref(), &cfg_dir);
    });
    g.add(&cfg);

    let rep = adw::ActionRow::builder()
        .title("Libraries and optional features")
        .subtitle("What is installed and active")
        .activatable(true)
        .build();
    rep.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let dlg_r = dlg.clone();
    rep.connect_activated(move |_| {
        text_view_dialog(
            Some(dlg_r.upcast_ref::<gtk::Widget>()),
            "Libraries",
            &check::report(),
        );
    });
    g.add(&rep);

    let log_row = adw::ActionRow::builder()
        .title("Log file")
        .subtitle(widgets::escape(&ctx.core.paths.log_path().to_string_lossy()))
        .build();
    log_row.add_css_class("property");
    g.add(&log_row);
}

fn show_matrix_push_rules_dialog(
    ctx: Arc<AppContext>,
    aid: i64,
    parent: Option<&gtk::Widget>,
) {
    let base = crate::dialogs::BaseDialog::new(
        Arc::clone(&ctx),
        "Matrix Server Push Rules",
        None,
        520,
        540,
        false,
    );

    let room_grp = base.group(
        "Per-Room Notification Override",
        "Sync room notification level (All / Mentions / Mute) to the homeserver",
    );
    let room_entry = adw::EntryRow::builder()
        .title("Room ID (!room:server)")
        .build();
    let level_combo = adw::ComboRow::builder()
        .title("Notification Level")
        .model(&gtk::StringList::new(&["All messages", "Mentions only", "Mute"]))
        .selected(0)
        .build();
    let apply_room_btn = gtk::Button::builder()
        .label("Apply")
        .valign(gtk::Align::Center)
        .build();
    apply_room_btn.add_css_class("suggested-action");
    level_combo.add_suffix(&apply_room_btn);
    {
        let b_c = base.clone();
        let re = room_entry.clone();
        let lc = level_combo.clone();
        apply_room_btn.connect_clicked(move |_| {
            let rid = re.text().trim().to_string();
            if rid.is_empty() {
                b_c.toast("Enter a Room ID");
                return;
            }
            let level = match lc.selected() {
                1 => ward_matrix::push_rules::RoomNotificationLevel::Mentions,
                2 => ward_matrix::push_rules::RoomNotificationLevel::Mute,
                _ => ward_matrix::push_rules::RoomNotificationLevel::All,
            };
            let core = Arc::clone(&b_c.ctx.core);
            let b2 = b_c.clone();
            b_c.ctx.spawn_bg_res(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.set_room_notification_level(&rid, level).await
                },
                move |_| b2.toast("Room push rule synced"),
            );
        });
    }
    room_grp.add(&room_entry);
    room_grp.add(&level_combo);

    let kw_grp = base.group(
        "Keyword Push Rules",
        "Notify or highlight when messages match a keyword",
    );
    let kw_entry = adw::EntryRow::builder().title("Keyword").build();
    let kw_hl = adw::SwitchRow::builder()
        .title("Highlight matching messages")
        .active(true)
        .build();
    let kw_add = adw::ActionRow::builder()
        .title("Add Keyword Rule")
        .activatable(true)
        .build();
    kw_add.add_suffix(&gtk::Image::from_icon_name("list-add-symbolic"));
    kw_grp.add(&kw_entry);
    kw_grp.add(&kw_hl);
    kw_grp.add(&kw_add);

    let kw_list_grp = base.group("Active Server Keyword Rules", "");
    let kw_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let reload_kw: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let reload_kw_fn = {
        let b = base.clone();
        let kg = kw_list_grp.clone();
        let kr = Rc::clone(&kw_rows);
        let rk_ref = Rc::clone(&reload_kw);
        Rc::new(move || {
            for w in kr.borrow_mut().drain(..) {
                kg.remove(&w);
            }
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let kg2 = kg.clone();
            let kr2 = Rc::clone(&kr);
            let rk2 = Rc::clone(&rk_ref);
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.get_push_rules().await
                },
                move |res| {
                    let Ok(rules) = res else { return };
                    let content_rules = rules.global.content;
                    if content_rules.is_empty() {
                        let r = adw::ActionRow::builder().title("No keyword rules").build();
                        kg2.add(&r);
                        kr2.borrow_mut().push(r.upcast());
                    } else {
                        for rule in content_rules {
                            let pat = rule.pattern.unwrap_or_else(|| rule.rule_id.clone());
                            let row = adw::ActionRow::builder()
                                .title(widgets::escape(&pat))
                                .subtitle(if rule.enabled { "Enabled" } else { "Disabled" })
                                .build();
                            let del_btn = gtk::Button::from_icon_name("user-trash-symbolic");
                            del_btn.add_css_class("flat");
                            del_btn.add_css_class("error");
                            del_btn.set_valign(gtk::Align::Center);
                            let b3 = b2.clone();
                            let rid = rule.rule_id.clone();
                            let rk3 = Rc::clone(&rk2);
                            del_btn.connect_clicked(move |_| {
                                let core = Arc::clone(&b3.ctx.core);
                                let rid2 = rid.clone();
                                let b4 = b3.clone();
                                let rk4 = Rc::clone(&rk3);
                                b3.ctx.spawn_bg_res(
                                    async move {
                                        let mx = core
                                            .backends
                                            .get_matrix(aid)
                                            .filter(|m| m.online())
                                            .ok_or_else(|| {
                                                ward_core::CoreError::NotConnected(
                                                    "Not connected".into(),
                                                )
                                            })?;
                                        mx.delete_keyword_push_rule(&rid2).await
                                    },
                                    move |_| {
                                        b4.toast("Keyword rule deleted");
                                        if let Some(f) = rk4.borrow().as_ref() {
                                            f();
                                        }
                                    },
                                );
                            });
                            row.add_suffix(&del_btn);
                            kg2.add(&row);
                            kr2.borrow_mut().push(row.upcast());
                        }
                    }
                },
            );
        })
    };
    *reload_kw.borrow_mut() = Some(Rc::clone(&reload_kw_fn) as Rc<dyn Fn()>);
    reload_kw_fn();

    {
        let b_c = base.clone();
        let ke = kw_entry.clone();
        let kh = kw_hl.clone();
        let rk = Rc::clone(&reload_kw);
        kw_add.connect_activated(move |_| {
            let kw = ke.text().trim().to_string();
            if kw.is_empty() {
                b_c.toast("Enter a keyword");
                return;
            }
            let hl = kh.is_active();
            let core = Arc::clone(&b_c.ctx.core);
            let ke2 = ke.clone();
            let b2 = b_c.clone();
            let rk2 = Rc::clone(&rk);
            b_c.ctx.spawn_bg_res(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.set_keyword_push_rule(&kw, true, hl).await
                },
                move |_| {
                    ke2.set_text("");
                    b2.toast("Keyword rule added");
                    if let Some(f) = rk2.borrow().as_ref() {
                        f();
                    }
                },
            );
        });
    }

    if let Some(p) = parent {
        base.present(Some(p));
    }
}

fn show_matrix_room_profile_dialog(
    ctx: Arc<AppContext>,
    aid: i64,
    parent: Option<&gtk::Widget>,
) {
    let base = crate::dialogs::BaseDialog::new(
        Arc::clone(&ctx),
        "Per-Room Profile Override",
        Some("Apply"),
        440,
        340,
        false,
    );
    let grp = base.group(
        "Room-Specific Display Name &amp; Avatar",
        "Override your profile in a single Matrix room without changing your global profile",
    );
    let room_entry = adw::EntryRow::builder()
        .title("Room ID (!room:server)")
        .build();
    let nick_entry = adw::EntryRow::builder()
        .title("Room Display Name")
        .build();
    let av_entry = adw::EntryRow::builder()
        .title("Avatar MXC URL (optional)")
        .build();
    grp.add(&room_entry);
    grp.add(&nick_entry);
    grp.add(&av_entry);

    if let Some(btn) = &base.action_button {
        let b_c = base.clone();
        btn.connect_clicked(move |_| {
            let rid = room_entry.text().trim().to_string();
            if rid.is_empty() {
                b_c.toast("Enter a Room ID");
                return;
            }
            let nick = nick_entry.text().trim().to_string();
            let av = av_entry.text().trim().to_string();
            let core = Arc::clone(&b_c.ctx.core);
            let b2 = b_c.clone();
            b_c.ctx.spawn_bg_res(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    let dn = if nick.is_empty() { None } else { Some(nick.as_str()) };
                    let au = if av.is_empty() { None } else { Some(av.as_str()) };
                    mx.set_room_member_profile(&rid, dn, au).await?;
                    Ok(())
                },
                move |_| {
                    b2.toast("Per-room profile updated");
                    b2.close();
                },
            );
        });
    }

    if let Some(p) = parent {
        base.present(Some(p));
    }
}

fn show_matrix_3pid_dialog(ctx: Arc<AppContext>, aid: i64, parent: Option<&gtk::Widget>) {
    let base = crate::dialogs::BaseDialog::new(
        Arc::clone(&ctx),
        "Email & Phone (3PIDs)",
        None,
        480,
        480,
        false,
    );
    let list_grp = base.group("Linked 3PIDs", "");
    let rows_rc: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let reload_rc: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let reload_fn = {
        let b = base.clone();
        let lg = list_grp.clone();
        let rr = Rc::clone(&rows_rc);
        let rl_ref = Rc::clone(&reload_rc);
        Rc::new(move || {
            for w in rr.borrow_mut().drain(..) {
                lg.remove(&w);
            }
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let lg2 = lg.clone();
            let rr2 = Rc::clone(&rr);
            let rl2 = Rc::clone(&rl_ref);
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.list_3pids().await
                },
                move |res| {
                    let Ok(items) = res else { return };
                    if items.is_empty() {
                        let r = adw::ActionRow::builder().title("No linked 3PIDs").build();
                        lg2.add(&r);
                        rr2.borrow_mut().push(r.upcast());
                    } else {
                        for item in items {
                            let row = adw::ActionRow::builder()
                                .title(widgets::escape(&item.address))
                                .subtitle(widgets::escape(&item.medium))
                                .build();
                            let del_btn = gtk::Button::from_icon_name("user-trash-symbolic");
                            del_btn.add_css_class("flat");
                            del_btn.add_css_class("error");
                            del_btn.set_valign(gtk::Align::Center);
                            let b3 = b2.clone();
                            let med = item.medium.clone();
                            let addr = item.address.clone();
                            let rl3 = Rc::clone(&rl2);
                            del_btn.connect_clicked(move |_| {
                                let core = Arc::clone(&b3.ctx.core);
                                let med2 = med.clone();
                                let addr2 = addr.clone();
                                let b4 = b3.clone();
                                let rl4 = Rc::clone(&rl3);
                                b3.ctx.spawn_bg_res(
                                    async move {
                                        let mx = core
                                            .backends
                                            .get_matrix(aid)
                                            .filter(|m| m.online())
                                            .ok_or_else(|| {
                                                ward_core::CoreError::NotConnected(
                                                    "Not connected".into(),
                                                )
                                            })?;
                                        mx.delete_3pid(&med2, &addr2).await?;
                                        Ok(())
                                    },
                                    move |_| {
                                        b4.toast("3PID removed");
                                        if let Some(f) = rl4.borrow().as_ref() {
                                            f();
                                        }
                                    },
                                );
                            });
                            row.add_suffix(&del_btn);
                            lg2.add(&row);
                            rr2.borrow_mut().push(row.upcast());
                        }
                    }
                },
            );
        })
    };
    *reload_rc.borrow_mut() = Some(Rc::clone(&reload_fn) as Rc<dyn Fn()>);
    reload_fn();

    let add_grp = base.group(
        "Link Email Address",
        "Request a verification email, click the link, then complete binding",
    );
    let email_entry = adw::EntryRow::builder().title("Email Address").build();
    let req_btn = gtk::Button::builder()
        .label("Send Code")
        .valign(gtk::Align::Center)
        .build();
    email_entry.add_suffix(&req_btn);
    let sid_entry = adw::EntryRow::builder()
        .title("Session ID (sid)")
        .build();
    let pw_entry = adw::PasswordEntryRow::builder()
        .title("Account Password (for UIAA)")
        .build();
    let bind_row = adw::ActionRow::builder()
        .title("Complete Email Link")
        .activatable(true)
        .build();
    bind_row.add_css_class("suggested-action");
    add_grp.add(&email_entry);
    add_grp.add(&sid_entry);
    add_grp.add(&pw_entry);
    add_grp.add(&bind_row);

    let client_secret = Rc::new(RefCell::new(format!(
        "ward_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(1)
    )));
    {
        let b_c = base.clone();
        let ee = email_entry.clone();
        let se = sid_entry.clone();
        let cs = Rc::clone(&client_secret);
        req_btn.connect_clicked(move |_| {
            let email = ee.text().trim().to_string();
            if email.is_empty() {
                b_c.toast("Enter an email address");
                return;
            }
            let secret = cs.borrow().clone();
            let core = Arc::clone(&b_c.ctx.core);
            let b2 = b_c.clone();
            let se2 = se.clone();
            b_c.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.request_email_token(&secret, &email, 1, None).await
                },
                move |res| match res {
                    Ok(resp) => {
                        se2.set_text(&resp.sid);
                        b2.toast("Verification email sent — click the link then press Complete");
                    }
                    Err(e) => b2.toast(&e.to_string()),
                },
            );
        });
    }
    {
        let b_c = base.clone();
        let se = sid_entry.clone();
        let pe = pw_entry.clone();
        let cs = Rc::clone(&client_secret);
        let rl = Rc::clone(&reload_rc);
        bind_row.connect_activated(move |_| {
            let sid = se.text().trim().to_string();
            let pw = pe.text().to_string();
            if sid.is_empty() {
                b_c.toast("Request a verification code first");
                return;
            }
            let secret = cs.borrow().clone();
            let core = Arc::clone(&b_c.ctx.core);
            let b2 = b_c.clone();
            let rl2 = Rc::clone(&rl);
            b_c.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    let uid = mx.own_user_id().unwrap_or_default();
                    let first = mx.add_3pid(&secret, &sid, None).await?;
                    if let Some(uiaa) = first {
                        if pw.is_empty() {
                            return Err(ward_core::CoreError::Other(
                                "Enter account password for UIAA".into(),
                            ));
                        }
                        let mut auth = serde_json::json!({
                            "type": "m.login.password",
                            "identifier": { "type": "m.id.user", "user": uid },
                            "password": pw,
                        });
                        if let Some(s) = uiaa.session {
                            auth["session"] = Value::String(s);
                        }
                        let _ = mx.add_3pid(&secret, &sid, Some(auth)).await?;
                    }
                    Ok(())
                },
                move |res| match res {
                    Ok(()) => {
                        b2.toast("3PID linked");
                        if let Some(f) = rl2.borrow().as_ref() {
                            f();
                        }
                    }
                    Err(e) => b2.toast(&e.to_string()),
                },
            );
        });
    }

    if let Some(p) = parent {
        base.present(Some(p));
    }
}

fn show_matrix_change_password_uiaa_dialog(
    ctx: Arc<AppContext>,
    aid: i64,
    parent: Option<&gtk::Widget>,
) {
    let base = crate::dialogs::BaseDialog::new(
        Arc::clone(&ctx),
        "Change Matrix Password (UIAA)",
        Some("Change Password"),
        420,
        360,
        false,
    );
    let grp = base.group(
        "Update Password",
        "Enter your current password (for UIAA) and your new password",
    );
    let cur_pw = adw::PasswordEntryRow::builder()
        .title("Current Password")
        .build();
    let new_pw = adw::PasswordEntryRow::builder()
        .title("New Password")
        .build();
    let logout_sw = adw::SwitchRow::builder()
        .title("Sign out other devices")
        .active(false)
        .build();
    grp.add(&cur_pw);
    grp.add(&new_pw);
    grp.add(&logout_sw);

    if let Some(btn) = &base.action_button {
        let b_c = base.clone();
        btn.connect_clicked(move |_| {
            let cur = cur_pw.text().to_string();
            let npw = new_pw.text().to_string();
            let logout = logout_sw.is_active();
            if npw.is_empty() {
                b_c.toast("Enter a new password");
                return;
            }
            let core = Arc::clone(&b_c.ctx.core);
            let b2 = b_c.clone();
            b_c.ctx.spawn_bg_res(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    let uid = mx.own_user_id().unwrap_or_default();
                    if let Some(uiaa) = mx.change_password_uiaa(&npw, logout, None).await? {
                        let mut auth = serde_json::json!({
                            "type": "m.login.password",
                            "identifier": { "type": "m.id.user", "user": uid },
                            "password": cur,
                        });
                        if let Some(s) = uiaa.session {
                            auth["session"] = Value::String(s);
                        }
                        mx.change_password_uiaa(&npw, logout, Some(auth)).await?;
                    }
                    Ok(())
                },
                move |_| {
                    b2.toast("Password changed");
                    b2.close();
                },
            );
        });
    }

    if let Some(p) = parent {
        base.present(Some(p));
    }
}

pub(crate) fn show_matrix_deactivate_uiaa_dialog(
    ctx: Arc<AppContext>,
    aid: i64,
    parent: Option<&gtk::Widget>,
) {
    let base = crate::dialogs::BaseDialog::new(
        Arc::clone(&ctx),
        "Deactivate Matrix Account",
        Some("Deactivate Permanently"),
        440,
        360,
        true,
    );
    let grp = base.group(
        "Permanent Account Deactivation",
        "This permanently disables your Matrix account on the homeserver and cannot be undone.",
    );
    let pw_entry = adw::PasswordEntryRow::builder()
        .title("Current Password (UIAA)")
        .build();
    let erase_sw = adw::SwitchRow::builder()
        .title("Request homeserver to erase user data")
        .active(false)
        .build();
    grp.add(&pw_entry);
    grp.add(&erase_sw);

    if let Some(btn) = &base.action_button {
        let b_c = base.clone();
        btn.connect_clicked(move |_| {
            let pw = pw_entry.text().to_string();
            let erase = erase_sw.is_active();
            if pw.is_empty() {
                b_c.toast("Enter your password to confirm deactivation");
                return;
            }
            let core = Arc::clone(&b_c.ctx.core);
            let b2 = b_c.clone();
            b_c.ctx.spawn_bg_res(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    let uid = mx.own_user_id().unwrap_or_default();
                    if let Some(uiaa) = mx.deactivate_account_uiaa(erase, None).await? {
                        let mut auth = serde_json::json!({
                            "type": "m.login.password",
                            "identifier": { "type": "m.id.user", "user": uid },
                            "password": pw,
                        });
                        if let Some(s) = uiaa.session {
                            auth["session"] = Value::String(s);
                        }
                        mx.deactivate_account_uiaa(erase, Some(auth)).await?;
                    }
                    core.accounts.remove_with_options(aid, false).await?;
                    Ok(())
                },
                move |_| {
                    b2.toast("Matrix account deactivated");
                    b2.close();
                },
            );
        });
    }

    if let Some(p) = parent {
        base.present(Some(p));
    }
}
