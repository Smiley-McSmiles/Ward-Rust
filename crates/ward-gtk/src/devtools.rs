//! Matrix Room Developer Tools modal: browse room state events, inspect/edit account data,
//! and send custom state or timeline events.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::gdk;
use libadwaita as adw;
use libadwaita::prelude::*;
use serde_json::Value;
use ward_matrix::messaging as mx_msg;
use ward_matrix::rooms as mx_rooms;
use ward_matrix::types::MatrixEvent;

use crate::context::AppContext;
use crate::widgets;

const COMMON_ACCOUNT_DATA_TYPES: &[&str] = &[
    "m.direct",
    "m.push_rules",
    "m.ignored_user_list",
    "m.fully_read",
    "m.tag",
    "m.marked_unread",
    "m.secret_storage.default_key",
];

pub fn show_devtools_dialog(ctx: Arc<AppContext>, chat_id: i64) {
    let Some(chat) = ctx.core.chats.get(chat_id) else {
        return;
    };
    let Some(mx) = ctx.core.backends.get_matrix(chat.row.account_id) else {
        return;
    };
    let room_id = chat.row.jid.clone();
    let room_title = if chat.row.name.is_empty() {
        chat.row.jid.clone()
    } else {
        chat.row.name.clone()
    };

    let dlg = adw::Dialog::builder()
        .title(format!("Developer Tools — {room_title}"))
        .content_width(680)
        .content_height(600)
        .build();

    let toasts = adw::ToastOverlay::new();
    let tv = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let stack = adw::ViewStack::new();
    let switcher = adw::ViewSwitcher::builder()
        .stack(&stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();
    header.set_title_widget(Some(&switcher));
    tv.add_top_bar(&header);

    // ── Tab 3 state (shared so State Event rows can pre-fill Send Event) ──
    let send_is_state = Rc::new(RefCell::new(true));
    let mode_combo = adw::ComboRow::builder()
        .title("Event Kind")
        .model(&gtk::StringList::new(&["State Event", "Timeline Event"]))
        .selected(0)
        .build();
    let type_row = adw::EntryRow::builder().title("Event Type").build();
    type_row.set_text("m.room.topic");
    let state_key_row = adw::EntryRow::builder().title("State Key").build();
    let json_buf = gtk::TextBuffer::new(None);
    json_buf.set_text("{\n  \n}");

    // ── Tab 1: Room State Events ──
    let state_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    state_box.set_margin_top(12);
    state_box.set_margin_bottom(12);
    state_box.set_margin_start(12);
    state_box.set_margin_end(12);

    let state_top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Filter by event type, state key, or sender…")
        .hexpand(true)
        .build();
    let refresh_btn = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh_btn.set_tooltip_text(Some("Reload room state"));
    state_top.append(&search);
    state_top.append(&refresh_btn);
    state_box.append(&state_top);

    let state_list = gtk::ListBox::new();
    state_list.add_css_class("boxed-list");
    state_list.set_selection_mode(gtk::SelectionMode::None);
    let state_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&state_list)
        .build();
    state_box.append(&state_scroll);

    let cached_events: Rc<RefCell<Vec<MatrixEvent>>> = Rc::new(RefCell::new(Vec::new()));

    let render_state_list = {
        let state_list = state_list.clone();
        let cached_events = Rc::clone(&cached_events);
        let search = search.clone();
        let toasts = toasts.clone();
        let dlg = dlg.clone();
        let stack = stack.clone();
        let mode_combo = mode_combo.clone();
        let type_row = type_row.clone();
        let state_key_row = state_key_row.clone();
        let json_buf = json_buf.clone();
        Rc::new(move || {
            while let Some(child) = state_list.first_child() {
                state_list.remove(&child);
            }
            let q = search.text().trim().to_lowercase();
            let events = cached_events.borrow();
            let mut count = 0usize;
            for ev in events.iter() {
                let ev_type = ev.event_type.as_str();
                let skey = ev.state_key.as_deref().unwrap_or("");
                let sender = ev.sender.as_deref().unwrap_or("");
                if !q.is_empty()
                    && !ev_type.to_lowercase().contains(&q)
                    && !skey.to_lowercase().contains(&q)
                    && !sender.to_lowercase().contains(&q)
                {
                    continue;
                }
                count += 1;
                let sub = if skey.is_empty() {
                    format!("sender: {sender}")
                } else {
                    format!("state_key: {skey} • sender: {sender}")
                };
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(ev_type))
                    .subtitle(widgets::escape(&sub))
                    .activatable(true)
                    .build();
                let ev_clone = ev.clone();
                let toasts_c = toasts.clone();
                let dlg_c = dlg.clone();
                let stack_c = stack.clone();
                let mode_c = mode_combo.clone();
                let type_c = type_row.clone();
                let skey_c = state_key_row.clone();
                let buf_c = json_buf.clone();
                row.connect_activated(move |_| {
                    show_event_json_popup(
                        &dlg_c,
                        &toasts_c,
                        &ev_clone,
                        Some((&stack_c, &mode_c, &type_c, &skey_c, &buf_c)),
                    );
                });
                state_list.append(&row);
            }
            if count == 0 {
                let empty = adw::ActionRow::builder()
                    .title("No matching state events")
                    .build();
                state_list.append(&empty);
            }
        })
    };

    let load_state = {
        let ctx = Arc::clone(&ctx);
        let mx = Arc::clone(&mx);
        let room_id = room_id.clone();
        let cached_events = Rc::clone(&cached_events);
        let render = Rc::clone(&render_state_list);
        let toasts = toasts.clone();
        Rc::new(move || {
            let mx = Arc::clone(&mx);
            let room_id = room_id.clone();
            let cached = Rc::clone(&cached_events);
            let render = Rc::clone(&render);
            let toasts = toasts.clone();
            ctx.spawn_bg(
                async move {
                    let client = mx.require_client()?;
                    mx_rooms::peek_room_state(&client.http, &room_id)
                        .await
                        .map_err(anyhow::Error::from)
                },
                move |res| match res {
                    Ok(mut events) => {
                        events.sort_by(|a, b| {
                            a.event_type
                                .cmp(&b.event_type)
                                .then(a.state_key.cmp(&b.state_key))
                        });
                        *cached.borrow_mut() = events;
                        render();
                    }
                    Err(e) => toasts.add_toast(adw::Toast::new(&format!("Load state failed: {e}"))),
                },
            );
        })
    };

    {
        let render = Rc::clone(&render_state_list);
        search.connect_search_changed(move |_| render());
    }
    {
        let load = Rc::clone(&load_state);
        refresh_btn.connect_clicked(move |_| load());
    }
    load_state();

    stack.add_titled_with_icon(&state_box, Some("state"), "State Events", "view-list-symbolic");

    // ── Tab 2: Account Data ──
    let ad_page = adw::PreferencesPage::new();
    let ad_query_grp = adw::PreferencesGroup::builder()
        .title("Inspect Account Data")
        .description("Fetch global user account data or room-scoped account data.")
        .build();
    let ad_scope_combo = adw::ComboRow::builder()
        .title("Scope")
        .model(&gtk::StringList::new(&["Global (User)", "Room-Scoped (Local DB)"]))
        .selected(0)
        .build();
    let ad_type_entry = adw::EntryRow::builder().title("Event Type").build();
    ad_type_entry.set_text("m.direct");

    let preset_row = adw::ActionRow::builder().title("Quick Presets").build();
    let preset_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    preset_box.set_valign(gtk::Align::Center);
    for t in COMMON_ACCOUNT_DATA_TYPES.iter().take(4) {
        let b = gtk::Button::with_label(t);
        b.add_css_class("flat");
        let entry_c = ad_type_entry.clone();
        let t_str = (*t).to_string();
        b.connect_clicked(move |_| entry_c.set_text(&t_str));
        preset_box.append(&b);
    }
    preset_row.add_suffix(&preset_box);

    let ad_fetch_row = adw::ActionRow::builder()
        .title("Fetch Account Data")
        .activatable(true)
        .build();
    ad_fetch_row.add_suffix(&gtk::Image::from_icon_name("system-search-symbolic"));

    ad_query_grp.add(&ad_scope_combo);
    ad_query_grp.add(&ad_type_entry);
    ad_query_grp.add(&preset_row);
    ad_query_grp.add(&ad_fetch_row);
    ad_page.add(&ad_query_grp);

    let ad_view_grp = adw::PreferencesGroup::builder()
        .title("Content (JSON)")
        .build();
    let ad_buf = gtk::TextBuffer::new(None);
    ad_buf.set_text("{}");
    let ad_tv = gtk::TextView::builder()
        .buffer(&ad_buf)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    let ad_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(200)
        .child(&ad_tv)
        .build();
    let ad_frame = gtk::Frame::new(None);
    ad_frame.set_child(Some(&ad_scroll));
    ad_view_grp.add(&ad_frame);

    let ad_save_row = adw::ActionRow::builder()
        .title("Save Account Data to Homeserver")
        .activatable(true)
        .build();
    ad_save_row.add_suffix(&gtk::Image::from_icon_name("document-save-symbolic"));
    ad_view_grp.add(&ad_save_row);
    ad_page.add(&ad_view_grp);

    {
        let ctx = Arc::clone(&ctx);
        let mx = Arc::clone(&mx);
        let room_id = room_id.clone();
        let ad_scope = ad_scope_combo.clone();
        let ad_type = ad_type_entry.clone();
        let ad_buf = ad_buf.clone();
        let toasts = toasts.clone();
        ad_fetch_row.connect_activated(move |_| {
            let ev_type = ad_type.text().trim().to_string();
            if ev_type.is_empty() {
                toasts.add_toast(adw::Toast::new("Enter an event type"));
                return;
            }
            let is_room = ad_scope.selected() == 1;
            let mx = Arc::clone(&mx);
            let core_c = Arc::clone(&ctx.core);
            let room_id = room_id.clone();
            let ad_buf = ad_buf.clone();
            let toasts = toasts.clone();
            ctx.spawn_bg(
                async move {
                    if is_room {
                        let account_id = chat.row.account_id;
                        let row = core_c
                            .db
                            .run(move |db| db.get_matrix_account_data(account_id, &room_id, &ev_type))
                            .await?;
                        if let Some(r) = row {
                            let val: Value =
                                serde_json::from_str(&r.content_json).unwrap_or(Value::Null);
                            Ok(val)
                        } else {
                            Err(anyhow::anyhow!("No cached room account data for that type"))
                        }
                    } else {
                        let client = mx.require_client()?;
                        let uid = mx
                            .own_user_id()
                            .ok_or_else(|| anyhow::anyhow!("Not logged in"))?;
                        mx_rooms::get_account_data(&client.http, &uid, &ev_type)
                            .await
                            .map_err(anyhow::Error::from)
                    }
                },
                move |res| match res {
                    Ok(val) => {
                        let pretty =
                            serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
                        ad_buf.set_text(&pretty);
                    }
                    Err(e) => toasts.add_toast(adw::Toast::new(&format!("Fetch failed: {e}"))),
                },
            );
        });
    }

    {
        let ctx = Arc::clone(&ctx);
        let mx = Arc::clone(&mx);
        let room_id = room_id.clone();
        let ad_scope = ad_scope_combo.clone();
        let ad_type = ad_type_entry.clone();
        let ad_buf = ad_buf.clone();
        let toasts = toasts.clone();
        ad_save_row.connect_activated(move |_| {
            let ev_type = ad_type.text().trim().to_string();
            let (s, e) = ad_buf.bounds();
            let raw = ad_buf.text(&s, &e, false).to_string();
            let parsed: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    toasts.add_toast(adw::Toast::new(&format!("Invalid JSON: {err}")));
                    return;
                }
            };
            let is_room = ad_scope.selected() == 1;
            let mx = Arc::clone(&mx);
            let room_id = room_id.clone();
            let toasts = toasts.clone();
            ctx.spawn_bg(
                async move {
                    let client = mx.require_client()?;
                    let uid = mx
                        .own_user_id()
                        .ok_or_else(|| anyhow::anyhow!("Not logged in"))?;
                    if is_room {
                        mx_rooms::set_room_account_data(&client.http, &uid, &room_id, &ev_type, &parsed)
                            .await?;
                    } else {
                        mx_rooms::set_account_data(&client.http, &uid, &ev_type, &parsed).await?;
                    }
                    Ok::<(), anyhow::Error>(())
                },
                move |res| match res {
                    Ok(()) => toasts.add_toast(adw::Toast::new("Account data saved")),
                    Err(err) => toasts.add_toast(adw::Toast::new(&format!("Save failed: {err}"))),
                },
            );
        });
    }

    stack.add_titled_with_icon(
        &ad_page,
        Some("account-data"),
        "Account Data",
        "document-properties-symbolic",
    );

    // ── Tab 3: Send Custom Event ──
    let send_page = adw::PreferencesPage::new();
    let send_meta = adw::PreferencesGroup::builder()
        .title("Event Metadata")
        .build();
    {
        let send_is_state = Rc::clone(&send_is_state);
        let sk_row = state_key_row.clone();
        mode_combo.connect_selected_notify(move |c| {
            let is_state = c.selected() == 0;
            *send_is_state.borrow_mut() = is_state;
            sk_row.set_visible(is_state);
        });
    }
    send_meta.add(&mode_combo);
    send_meta.add(&type_row);
    send_meta.add(&state_key_row);
    send_page.add(&send_meta);

    let send_body_grp = adw::PreferencesGroup::builder()
        .title("Content JSON")
        .build();
    let send_tv = gtk::TextView::builder()
        .buffer(&json_buf)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    let send_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(220)
        .child(&send_tv)
        .build();
    let send_frame = gtk::Frame::new(None);
    send_frame.set_child(Some(&send_scroll));
    send_body_grp.add(&send_frame);

    let send_btn_row = adw::ActionRow::builder()
        .title("Send Event")
        .activatable(true)
        .build();
    send_btn_row.add_css_class("suggested-action");
    send_btn_row.add_suffix(&gtk::Image::from_icon_name("mail-send-symbolic"));
    send_body_grp.add(&send_btn_row);
    send_page.add(&send_body_grp);

    {
        let ctx = Arc::clone(&ctx);
        let mx = Arc::clone(&mx);
        let chat_c = chat.clone();
        let room_id = room_id.clone();
        let send_is_state = Rc::clone(&send_is_state);
        let type_row = type_row.clone();
        let state_key_row = state_key_row.clone();
        let json_buf = json_buf.clone();
        let toasts = toasts.clone();
        let load_state = Rc::clone(&load_state);
        send_btn_row.connect_activated(move |_| {
            let ev_type = type_row.text().trim().to_string();
            if ev_type.is_empty() {
                toasts.add_toast(adw::Toast::new("Event type is required"));
                return;
            }
            let skey = state_key_row.text().to_string();
            let is_state = *send_is_state.borrow();
            let (s, e) = json_buf.bounds();
            let raw = json_buf.text(&s, &e, false).to_string();
            let content: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    toasts.add_toast(adw::Toast::new(&format!("Invalid JSON: {err}")));
                    return;
                }
            };
            let mx = Arc::clone(&mx);
            let chat_c = chat_c.clone();
            let room_id = room_id.clone();
            let toasts = toasts.clone();
            let load_state = Rc::clone(&load_state);
            ctx.spawn_bg(
                async move {
                    let client = mx.require_client()?;
                    if is_state {
                        mx_rooms::set_room_state(&client.http, &room_id, &ev_type, &skey, &content)
                            .await
                            .map_err(anyhow::Error::from)
                    } else {
                        let encrypted = mx.is_room_encrypted(&chat_c).await;
                        if encrypted {
                            let crypto = mx.crypto().ok_or_else(|| {
                                anyhow::anyhow!("Encrypted room requires active crypto machine")
                            })?;
                            let members: Vec<String> = mx
                                .members_for_room(&room_id)
                                .into_iter()
                                .map(|m| m.real_jid)
                                .collect();
                            let guard = crypto.lock().await;
                            guard
                                .send_encrypted_room_event(
                                    &client.http,
                                    &room_id,
                                    &ev_type,
                                    &content,
                                    &members,
                                )
                                .await
                                .map_err(anyhow::Error::from)
                        } else {
                            mx_msg::send_room_event(
                                &client.http,
                                &room_id,
                                &ev_type,
                                &content,
                                false,
                                None,
                            )
                            .await
                            .map_err(anyhow::Error::from)
                        }
                    }
                },
                move |res| match res {
                    Ok(ev_id) => {
                        toasts.add_toast(adw::Toast::new(&format!("Sent event {ev_id}")));
                        if is_state {
                            load_state();
                        }
                    }
                    Err(err) => toasts.add_toast(adw::Toast::new(&format!("Send failed: {err}"))),
                },
            );
        });
    }

    stack.add_titled_with_icon(
        &send_page,
        Some("send"),
        "Send Event",
        "mail-send-symbolic",
    );

    tv.set_content(Some(&stack));
    toasts.set_child(Some(&tv));
    dlg.set_child(Some(&toasts));

    if let Some(win) = ctx.window() {
        dlg.present(Some(&win));
    }
}

fn show_event_json_popup(
    parent: &adw::Dialog,
    toasts: &adw::ToastOverlay,
    ev: &MatrixEvent,
    edit_target: Option<(
        &adw::ViewStack,
        &adw::ComboRow,
        &adw::EntryRow,
        &adw::EntryRow,
        &gtk::TextBuffer,
    )>,
) {
    let ev_type = ev.event_type.as_str();
    let dlg = adw::Dialog::builder()
        .title(ev_type)
        .content_width(560)
        .content_height(460)
        .build();
    let tv = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();

    let pretty = serde_json::to_string_pretty(ev).unwrap_or_else(|_| "{}".into());
    let copy_btn = gtk::Button::with_label("Copy JSON");
    {
        let pretty_c = pretty.clone();
        let toasts_c = toasts.clone();
        copy_btn.connect_clicked(move |_| {
            if let Some(disp) = gdk::Display::default() {
                disp.clipboard().set_text(&pretty_c);
                toasts_c.add_toast(adw::Toast::new("Copied event JSON"));
            }
        });
    }
    header.pack_start(&copy_btn);

    if let Some((stack, mode, type_row, skey_row, buf)) = edit_target {
        let edit_btn = gtk::Button::with_label("Edit & Resend");
        edit_btn.add_css_class("suggested-action");
        let stack_c = stack.clone();
        let mode_c = mode.clone();
        let type_c = type_row.clone();
        let skey_c = skey_row.clone();
        let buf_c = buf.clone();
        let dlg_c = dlg.clone();
        let ev_c = ev.clone();
        edit_btn.connect_clicked(move |_| {
            mode_c.set_selected(0);
            type_c.set_text(&ev_c.event_type);
            skey_c.set_text(ev_c.state_key.as_deref().unwrap_or(""));
            let content_pretty = serde_json::to_string_pretty(&ev_c.content)
                .unwrap_or_else(|_| "{}".into());
            buf_c.set_text(&content_pretty);
            stack_c.set_visible_child_name("send");
            dlg_c.close();
        });
        header.pack_end(&edit_btn);
    }

    tv.add_top_bar(&header);
    let text_buf = gtk::TextBuffer::new(None);
    text_buf.set_text(&pretty);
    let view = gtk::TextView::builder()
        .buffer(&text_buf)
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(12)
        .right_margin(12)
        .build();
    let scroll = gtk::ScrolledWindow::builder().child(&view).build();
    tv.set_content(Some(&scroll));
    dlg.set_child(Some(&tv));
    dlg.present(Some(parent));
}
