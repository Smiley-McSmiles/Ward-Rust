//! Developer tools: XML Console (live XMPP stanza log + raw stanza sender) and Service Discovery browser (XEP-0030).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gtk4 as gtk;
use gtk::glib;
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::{CoreEvent, Protocol};
use ward_matrix::discovery as mx_discovery;
use ward_storage::util::domain_part;
use ward_xmpp::Element;

use crate::context::AppContext;
use crate::dialogs::BaseDialog;
use crate::forms_view::FormView;
use crate::runtime;
use crate::widgets;

const MAX_LINES: i32 = 4000;

pub fn show_xml_console(ctx: Arc<AppContext>) {
    let win = adw::Window::builder()
        .title("Protocol Console")
        .default_width(760)
        .default_height(640)
        .build();
    if let Some(main_win) = ctx.window() {
        win.set_transient_for(Some(&main_win));
        if let Some(app) = main_win.application() {
            win.set_application(Some(&app));
        }
    }

    let tv = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    tv.add_top_bar(&header);

    let accounts = ctx.core.accounts.list();
    let jid_labels: Vec<String> = if accounts.is_empty() {
        vec!["No accounts".to_string()]
    } else {
        accounts.iter().map(|a| a.row.jid.clone()).collect()
    };
    let strs: Vec<&str> = jid_labels.iter().map(|s| s.as_str()).collect();
    let acc_drop = gtk::DropDown::from_strings(&strs);
    header.pack_start(&acc_drop);

    let pause_btn = gtk::ToggleButton::builder()
        .icon_name("media-playback-pause-symbolic")
        .tooltip_text("Pause the view; stanzas are still collected")
        .build();
    header.pack_end(&pause_btn);

    let clear_btn = gtk::Button::builder()
        .icon_name("edit-clear-all-symbolic")
        .tooltip_text("Clear the collected stanzas")
        .build();
    header.pack_end(&clear_btn);

    let filter = gtk::SearchEntry::builder()
        .placeholder_text("Only stanzas containing…")
        .build();
    header.set_title_widget(Some(&filter));

    let paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Vertical)
        .vexpand(true)
        .build();

    let view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(8)
        .right_margin(8)
        .top_margin(8)
        .build();
    view.add_css_class("xml-console");
    let buffer = view.buffer();
    let tag_in = buffer.create_tag(Some("in"), &[("foreground", &"#1c71d8")]).unwrap();
    let tag_out = buffer
        .create_tag(Some("out"), &[("foreground", &"#26a269")])
        .unwrap();
    let tag_head = buffer
        .create_tag(
            Some("head"),
            &[("weight", &700i32), ("scale", &0.85f64)],
        )
        .unwrap();

    let sc = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&view)
        .build();
    paned.set_start_child(Some(&sc));

    let end_mark = buffer.create_mark(Some("end"), &buffer.end_iter(), false);
    let stick_bottom = Rc::new(Cell::new(true));
    let prog_scroll = Rc::new(Cell::new(false));
    let scroll_to_bottom = {
        let view_s = view.clone();
        let sc_s = sc.clone();
        let mark_s = end_mark.clone();
        let stick_s = Rc::clone(&stick_bottom);
        let prog_s = Rc::clone(&prog_scroll);
        move || {
            stick_s.set(true);
            prog_s.set(true);
            view_s.scroll_to_mark(&mark_s, 0.0, false, 0.0, 1.0);
            let adj = sc_s.vadjustment();
            adj.set_value((adj.upper() - adj.page_size()).max(0.0));
            prog_s.set(false);
        }
    };
    {
        let stick_v = Rc::clone(&stick_bottom);
        let prog_v = Rc::clone(&prog_scroll);
        sc.vadjustment().connect_value_changed(move |a| {
            if !prog_v.get() {
                stick_v.set(a.value() + a.page_size() >= a.upper() - 60.0);
            }
        });
    }
    {
        let stick_u = Rc::clone(&stick_bottom);
        let stb_u = scroll_to_bottom.clone();
        sc.vadjustment().connect_upper_notify(move |_| {
            if stick_u.get() {
                stb_u();
            }
        });
    }

    let send_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    send_box.set_margin_start(8);
    send_box.set_margin_end(8);
    send_box.set_margin_top(6);
    send_box.set_margin_bottom(8);

    let input = gtk::TextView::builder()
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(6)
        .bottom_margin(6)
        .left_margin(6)
        .right_margin(6)
        .build();
    input.add_css_class("card");
    let isc = gtk::ScrolledWindow::builder()
        .min_content_height(90)
        .child(&input)
        .build();
    send_box.append(&isc);

    let btn_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (lbl, snippet) in [
        (
            "iq",
            "<iq type=\"get\" to=\"\" id=\"console1\">\n  <query xmlns=\"http://jabber.org/protocol/disco#info\"/>\n</iq>",
        ),
        (
            "message",
            "<message to=\"\" type=\"chat\">\n  <body></body>\n</message>",
        ),
        ("presence", "<presence/>"),
    ] {
        let b = gtk::Button::with_label(lbl);
        b.add_css_class("flat");
        let inp = input.clone();
        b.connect_clicked(move |_| inp.buffer().set_text(snippet));
        btn_row.append(&b);
    }
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    btn_row.append(&spacer);

    let send_btn = gtk::Button::with_label("Send");
    send_btn.add_css_class("suggested-action");
    btn_row.append(&send_btn);
    send_box.append(&btn_row);

    paned.set_end_child(Some(&send_box));
    paned.set_resize_end_child(false);

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&paned));
    tv.set_content(Some(&toasts));
    win.set_content(Some(&tv));

    let account_ids: Vec<i64> = accounts.iter().map(|a| a.row.id).collect();
    let paused = Rc::new(Cell::new(false));
    let closed = Rc::new(Cell::new(false));
    let attached_id: Rc<Cell<Option<i64>>> = Rc::new(Cell::new(None));

    let selected_account_id = {
        let ids = account_ids.clone();
        let drop = acc_drop.clone();
        move || -> Option<i64> { ids.get(drop.selected() as usize).copied() }
    };

    let detach = {
        let ctx_d = Arc::clone(&ctx);
        let att_d = Rc::clone(&attached_id);
        move || {
            if let Some(old_id) = att_d.take()
                && let Some(sess) = ctx_d.core.sessions.get(old_id)
            {
                sess.console_active.store(false, Ordering::SeqCst);
            }
        }
    };

    let attach_current = {
        let ctx_a = Arc::clone(&ctx);
        let att_a = Rc::clone(&attached_id);
        let sel_a = selected_account_id.clone();
        let det_a = detach.clone();
        move || {
            let new_id = sel_a();
            if att_a.get() != new_id {
                det_a();
                att_a.set(new_id);
            }
            if let Some(aid) = new_id
                && let Some(sess) = ctx_a.core.sessions.get(aid)
            {
                sess.console_active.store(true, Ordering::SeqCst);
            }
        }
    };

    let insert_entry = {
        let buf = buffer.clone();
        let ti = tag_in.clone();
        let to = tag_out.clone();
        let th = tag_head.clone();
        move |incoming: bool, text: &str, ts_secs: i64| {
            let dt = chrono::Local
                .timestamp_opt(ts_secs, 0)
                .single()
                .map(|d| d.format("%H:%M:%S").to_string())
                .unwrap_or_default();
            let head = format!(
                "{dt} {}\n",
                if incoming { "received" } else { "sent" }
            );
            let mut end = buf.end_iter();
            buf.insert_with_tags(&mut end, &head, &[&th]);
            let mut end = buf.end_iter();
            let tag = if incoming { &ti } else { &to };
            buf.insert_with_tags(&mut end, &format!("{text}\n\n"), &[tag]);

            let lines = buf.line_count();
            if lines > MAX_LINES {
                let mut start = buf.start_iter();
                if let Some(mut cut) = buf.iter_at_line(lines - MAX_LINES) {
                    buf.delete(&mut start, &mut cut);
                }
            }
        }
    };
    use chrono::TimeZone;

    let rebuild = {
        let ctx_r = Arc::clone(&ctx);
        let buf = buffer.clone();
        let filt = filter.clone();
        let sel_acc = selected_account_id.clone();
        let att_r = attach_current.clone();
        let ins = insert_entry.clone();
        let stick_r = Rc::clone(&stick_bottom);
        let stb_r = scroll_to_bottom.clone();
        move || {
            att_r();
            buf.set_text("");
            let Some(aid) = sel_acc() else { return };
            let Some(sess) = ctx_r.core.sessions.get(aid) else {
                return;
            };
            let f = filt.text().trim().to_string();
            let history = sess.xml_history();
            let mut selected = Vec::new();
            let mut total_lines = 0i32;
            for entry in history.iter().rev() {
                if !f.is_empty() && !entry.stanza.contains(&f) {
                    continue;
                }
                total_lines += 3 + entry.stanza.matches('\n').count() as i32;
                selected.push(entry);
                if total_lines >= MAX_LINES {
                    break;
                }
            }
            buf.begin_irreversible_action();
            for entry in selected.into_iter().rev() {
                ins(entry.incoming, &entry.stanza, entry.timestamp as i64);
            }
            buf.end_irreversible_action();
            stick_r.set(true);
            let stb2 = stb_r.clone();
            glib::idle_add_local_once(move || {
                stb2();
            });
        }
    };

    rebuild();

    let rb1 = rebuild.clone();
    acc_drop.connect_selected_notify(move |_| rb1());
    let rb2 = rebuild.clone();
    filter.connect_search_changed(move |_| rb2());

    let p_c = Rc::clone(&paused);
    let rb3 = rebuild.clone();
    pause_btn.connect_toggled(move |b| {
        let on = b.is_active();
        p_c.set(on);
        if !on {
            rb3();
        }
    });

    let ctx_cl = Arc::clone(&ctx);
    let buf_cl = buffer.clone();
    let sel_cl = selected_account_id.clone();
    clear_btn.connect_clicked(move |_| {
        buf_cl.set_text("");
        if let Some(aid) = sel_cl()
            && let Some(sess) = ctx_cl.core.sessions.get(aid)
        {
            sess.clear_xml_history();
        }
    });

    let ctx_sn = Arc::clone(&ctx);
    let sel_sn = selected_account_id.clone();
    let toasts_sn = toasts.clone();
    send_btn.connect_clicked(move |_| {
        let b = input.buffer();
        let text = b.text(&b.start_iter(), &b.end_iter(), false).trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(aid) = sel_sn() else { return };
        let Some(sess) = ctx_sn.core.sessions.get(aid) else {
            toasts_sn.add_toast(adw::Toast::new("Not connected"));
            return;
        };
        let wrapped = format!("<w xmlns=\"jabber:client\">{text}</w>");
        match Element::from_xml(&wrapped) {
            Ok(wrapper) => {
                for el in wrapper.all_children() {
                    if let Err(e) = sess.send_stanza(el.clone()) {
                        toasts_sn.add_toast(adw::Toast::new(&e.to_string()));
                        break;
                    }
                }
            }
            Err(e) => {
                toasts_sn.add_toast(adw::Toast::new(&format!("Not valid XML: {e}")));
            }
        }
    });

    let det_cl = detach.clone();
    let closed_cl = Rc::clone(&closed);
    win.connect_close_request(move |_| {
        closed_cl.set(true);
        det_cl();
        glib::Propagation::Proceed
    });

    let win_weak = win.downgrade();
    let p_ev = Rc::clone(&paused);
    let closed_ev = Rc::clone(&closed);
    let ctx_ev = Arc::clone(&ctx);
    let sel_ev = selected_account_id.clone();
    let filt_ev = filter.clone();
    let ins_ev = insert_entry.clone();
    let stick_ev = Rc::clone(&stick_bottom);
    let stb_ev = scroll_to_bottom.clone();
    runtime::subscribe_events(&ctx.rt, ctx.core.subscribe(), move |ev| {
        if closed_ev.get() || win_weak.upgrade().is_none() {
            return glib::ControlFlow::Break;
        }
        match ev {
            CoreEvent::AccountStateChanged { account_id, .. } => {
                if sel_ev() == Some(account_id)
                    && let Some(sess) = ctx_ev.core.sessions.get(account_id)
                {
                    sess.console_active.store(true, Ordering::SeqCst);
                }
            }
            CoreEvent::XmlStanza {
                account_id,
                incoming,
                stanza,
            } => {
                if !p_ev.get() && sel_ev() == Some(account_id) {
                    let f = filt_ev.text().trim().to_string();
                    if f.is_empty() || stanza.contains(&f) {
                        let should_scroll = stick_ev.get();
                        ins_ev(incoming, &stanza, chrono::Utc::now().timestamp());
                        if should_scroll {
                            stb_ev();
                            let stb2 = stb_ev.clone();
                            glib::idle_add_local_once(move || {
                                stb2();
                            });
                        }
                    }
                }
            }
            _ => {}
        }
        glib::ControlFlow::Continue
    });

    win.present();
}

pub fn show_disco_browser(
    ctx: Arc<AppContext>,
    account_id: i64,
    parent: Option<&gtk::Widget>,
) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        return;
    };
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Server Discovery",
        None,
        600,
        680,
        false,
    );
    let is_matrix = acc.row.protocol == Protocol::Matrix;
    let dom = if is_matrix {
        acc.row
            .jid
            .split_once(':')
            .map(|(_, s)| s.to_string())
            .unwrap_or_else(|| acc.row.homeserver_url.clone())
    } else {
        domain_part(&acc.row.jid).to_string()
    };
    let grp = base.group("", "");
    let jid_row = adw::EntryRow::builder()
        .title(if is_matrix { "Matrix server" } else { "Address" })
        .text(&dom)
        .show_apply_button(true)
        .build();
    let node_row = adw::EntryRow::builder()
        .title("Node (optional)")
        .show_apply_button(true)
        .visible(!is_matrix)
        .build();
    grp.add(&jid_row);
    grp.add(&node_row);

    let history: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let back_btn = gtk::Button::builder()
        .icon_name("go-previous-symbolic")
        .tooltip_text("Back")
        .build();
    base.header.pack_start(&back_btn);

    let result_groups: Rc<RefCell<Vec<adw::PreferencesGroup>>> = Rc::new(RefCell::new(Vec::new()));
    let browse_cell: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));

    let browse: Rc<dyn Fn()> = {
        let b = base.clone();
        let jr = jid_row.clone();
        let nr = node_row.clone();
        let hist = Rc::clone(&history);
        let rg = Rc::clone(&result_groups);
        let bc = Rc::clone(&browse_cell);
        Rc::new(move || {
            let jid = jr.text().trim().to_string();
            let node = nr.text().trim().to_string();
            hist.borrow_mut().push((jid.clone(), node.clone()));
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let rg2 = Rc::clone(&rg);
            let jr2 = jr.clone();
            let nr2 = nr.clone();
            let bc2 = Rc::clone(&bc);
            b.ctx.spawn_bg(
                async move {
                    if is_matrix {
                        let http = ward_matrix::http::MatrixHttp::new(&ward_matrix::MatrixConfig {
                            homeserver_url: if jid.starts_with("http") {
                                jid.clone()
                            } else {
                                format!("https://{jid}")
                            },
                            ..Default::default()
                        })?;
                        let disc = mx_discovery::discover_server(&http, &jid).await?;
                        let hs_http = ward_matrix::http::MatrixHttp::new(&ward_matrix::MatrixConfig {
                            homeserver_url: disc.homeserver_url.clone(),
                            ..Default::default()
                        })?;
                        let versions = mx_discovery::get_versions(&hs_http).await.ok();
                        let auth_meta = mx_discovery::get_auth_metadata(&hs_http).await.ok();

                        let mut rows: Vec<(String, String)> = vec![
                            ("Homeserver URL".into(), disc.homeserver_url.clone()),
                        ];
                        if let Some(id_srv) = disc.identity_server_url {
                            rows.push(("Identity Server".into(), id_srv));
                        }
                        if let Some(am) = auth_meta {
                            rows.push(("OIDC Issuer".into(), am.issuer));
                            rows.push(("OIDC Auth Endpoint".into(), am.authorization_endpoint));
                        }
                        let feats: Vec<String> = versions
                            .map(|v| v.versions)
                            .unwrap_or_default();
                        return Ok::<_, ward_core::CoreError>(Err((rows, feats)));
                    }
                    let sess = core
                        .sessions
                        .get(account_id)
                        .filter(|s| s.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    let info = core.disco.info(&sess, Some(&jid), &node).await?;
                    let items = core.disco.items(&sess, Some(&jid), &node).await.unwrap_or_default();
                    Ok::<_, ward_core::CoreError>(Ok((info, items)))
                },
                move |res| {
                    for g in rg2.borrow_mut().drain(..) {
                        b2.page.remove(&g);
                    }
                    match res {
                        Ok(Err((mx_rows, mx_versions))) => {
                            let ident = b2.group("Matrix Homeserver Discovery", "");
                            rg2.borrow_mut().push(ident.clone());
                            for (k, v) in mx_rows {
                                ident.add(
                                    &adw::ActionRow::builder()
                                        .title(widgets::escape(&k))
                                        .subtitle(widgets::escape(&v))
                                        .subtitle_selectable(true)
                                        .build(),
                                );
                            }
                            if !mx_versions.is_empty() {
                                let feat_grp = b2.group("Supported Matrix Versions", "");
                                rg2.borrow_mut().push(feat_grp.clone());
                                for v in mx_versions {
                                    feat_grp.add(&adw::ActionRow::builder().title(widgets::escape(&v)).build());
                                }
                            }
                        }
                        Ok(Ok((info, items))) => {
                            let ident = b2.group("Identities", "");
                            rg2.borrow_mut().push(ident.clone());
                            for id in &info.identities {
                                let title = if id.name.is_empty() {
                                    format!("{}/{}", id.category, id.kind)
                                } else {
                                    id.name.clone()
                                };
                                ident.add(
                                    &adw::ActionRow::builder()
                                        .title(widgets::escape(&title))
                                        .subtitle(widgets::escape(&format!(
                                            "{}/{}",
                                            id.category, id.kind
                                        )))
                                        .build(),
                                );
                            }

                            if !items.is_empty() {
                                let ig = b2.group("Items", "");
                                rg2.borrow_mut().push(ig.clone());
                                for it in items.into_iter().take(300) {
                                    let title = if it.name.is_empty() {
                                        it.jid.clone()
                                    } else {
                                        it.name.clone()
                                    };
                                    let sub = if it.node.is_empty() {
                                        it.jid.clone()
                                    } else {
                                        format!("{} · {}", it.jid, it.node)
                                    };
                                    let row = adw::ActionRow::builder()
                                        .title(widgets::escape(&title))
                                        .subtitle(widgets::escape(&sub))
                                        .activatable(true)
                                        .build();
                                    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                                    let j3 = jr2.clone();
                                    let n3 = nr2.clone();
                                    let b3 = Rc::clone(&bc2);
                                    row.connect_activated(move |_| {
                                        j3.set_text(&it.jid);
                                        n3.set_text(&it.node);
                                        if let Some(f) = b3.borrow().as_ref() {
                                            f();
                                        }
                                    });
                                    ig.add(&row);
                                }
                            }

                            let fg = b2.group("Features", "");
                            rg2.borrow_mut().push(fg.clone());
                            let exp = adw::ExpanderRow::builder()
                                .title(&format!("{} features", info.features.len()))
                                .build();
                            for f in &info.features {
                                let r = adw::ActionRow::builder()
                                    .title(widgets::escape(f))
                                    .title_selectable(true)
                                    .build();
                                exp.add_row(&r);
                            }
                            fg.add(&exp);

                            for form in &info.forms {
                                let g = b2.group("Extended information", "");
                                rg2.borrow_mut().push(g.clone());
                                let fv = FormView::new(form, &[]);
                                g.add(fv.widget());
                            }
                        }
                        Err(e) => b2.toast(&e.to_string()),
                    }
                },
            );
        })
    };

    *browse_cell.borrow_mut() = Some(Rc::clone(&browse));

    let br1 = Rc::clone(&browse);
    jid_row.connect_apply(move |_| br1());
    let br2 = Rc::clone(&browse);
    node_row.connect_apply(move |_| br2());

    let hist_b = Rc::clone(&history);
    let jr_b = jid_row.clone();
    let nr_b = node_row.clone();
    let br3 = Rc::clone(&browse);
    back_btn.connect_clicked(move |_| {
        let mut h = hist_b.borrow_mut();
        if h.len() > 1 {
            h.pop();
            if let Some((j, n)) = h.pop() {
                drop(h);
                jr_b.set_text(&j);
                nr_b.set_text(&n);
                br3();
            }
        }
    });

    browse();
    base.present(parent);
}
