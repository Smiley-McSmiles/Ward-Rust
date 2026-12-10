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
use ward_core::{AccountRuntime, AccountState};
use ward_storage::schema::{self, ACCOUNT_SPECS, PAGES, SPECS, Spec, SpecType};
use ward_storage::util::human_size;

use crate::admin::show_admin_dialog;
use crate::check;
use crate::context::AppContext;
use crate::dialogs::{show_account_picker, show_profile_dialog, text_view_dialog};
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
                            "Manual STUN/TURN & relay",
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

fn list_pulse_devices(kind: &str) -> Vec<(String, String)> {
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
        .subtitle(format_subtitle(&initial))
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
            row.set_subtitle(&format_subtitle(&list));
            for word in list {
                let item_row = adw::ActionRow::builder().title(&word).build();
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
                .subtitle(&acc.row.jid)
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
    page.add(&top);

    let specs: Vec<&'static Spec> = ACCOUNT_SPECS
        .iter()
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

    adw::NavigationPage::builder()
        .title(&acc.row.jid)
        .child(&page)
        .build()
}

fn pick_account_then(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    cb: impl Fn(AccountRuntime) + 'static,
) {
    let accounts = ctx.core.accounts.list();
    if accounts.is_empty() {
        dlg.add_toast(adw::Toast::new("Add an account first"));
        return;
    }
    if accounts.len() == 1 {
        cb(accounts[0].clone());
        return;
    }
    show_account_picker(Arc::clone(ctx), Some(dlg.upcast_ref::<gtk::Widget>()), cb);
}

fn populate_encryption_page(
    ctx: &Arc<AppContext>,
    dlg: &adw::PreferencesDialog,
    page: &adw::PreferencesPage,
    _groups: &BTreeMap<String, adw::PreferencesGroup>,
) {
    let status_grp = adw::PreferencesGroup::builder()
        .title("Status & Diagnostics")
        .build();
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
            pick_account_then(&ctx_r, &dlg_r, move |acc| repair_pq(&c2, &d2, &acc));
        });
        status_grp.add(&repair_row);
    }

    let diag_row = adw::ActionRow::builder()
        .title("Encryption Diagnostics")
        .subtitle("Check live PEP device lists, prekey health, and recent encryption errors")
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
                    let sess = core.sessions.get(aid);
                    core.e2e
                        .diagnostics_report(aid, &j_c, sess.as_deref())
                        .await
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
        .subtitle(data_dir.to_string_lossy())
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
        .subtitle(cfg_dir.to_string_lossy())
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
        .subtitle(ctx.core.paths.log_path().to_string_lossy())
        .build();
    log_row.add_css_class("property");
    g.add(&log_row);
}
