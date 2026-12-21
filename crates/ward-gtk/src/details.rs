//! Contact & group details dialogs (profile, presence, shared media, encryption settings, MUC config & affiliations).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use serde_json::Value;
use ward_core::{ChatRuntime, Protocol};
use ward_core::export::{ExportFormat, ExportOptions, export_chat_history};
use ward_core::muc::Bookmark;
use ward_matrix::media as mx_media;
use ward_matrix::rooms::{
    self as mx_rooms, DirectoryVisibility, GuestAccess, HistoryVisibility, JoinAllowRule, JoinRule,
};
use ward_storage::util::bare_jid;

use crate::context::AppContext;
use crate::dialogs::BaseDialog;
use crate::forms_view::FormView;
use crate::trust::show_devices_dialog;
use crate::widgets::{self, Avatar};

const NOTIFY_CHOICES: &[(&str, &str)] = &[
    ("default", "Default"),
    ("all", "All messages"),
    ("mentions", "Mentions and replies"),
    ("none", "None"),
];

const ENCRYPTION_CHOICES: &[(&str, &str)] = &[
    ("default", "Default (Auto)"),
    ("pq", "Ward PQ"),
    ("omemo2", "OMEMO 2"),
    ("omemo-legacy", "OMEMO (legacy)"),
    ("pgp", "GPG/PGP"),
    ("off", "Off"),
];

pub fn show_details_dialog(ctx: Arc<AppContext>, chat_id: i64) {
    let Some(chat) = ctx.core.chats.get(chat_id) else {
        return;
    };
    if chat.is_group() {
        show_group_details(ctx, chat);
    } else {
        show_contact_details(ctx, chat);
    }
}

fn build_combo(
    title: &str,
    choices: &[(&str, &str)],
    current: &str,
    on_change: impl Fn(&str) + 'static,
) -> adw::ComboRow {
    let row = adw::ComboRow::builder().title(title).build();
    let labels: Vec<&str> = choices.iter().map(|(_, l)| *l).collect();
    row.set_model(Some(&gtk::StringList::new(&labels)));
    let values: Vec<String> = choices.iter().map(|(v, _)| (*v).to_string()).collect();
    let pos = values.iter().position(|v| v == current).unwrap_or(0);
    row.set_selected(pos as u32);
    row.connect_selected_notify(move |r| {
        if let Some(val) = values.get(r.selected() as usize) {
            on_change(val);
        }
    });
    row
}

fn build_header(name: &str, sub: &str, avatar: &str, show: Option<&str>) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 6);
    box_.set_halign(gtk::Align::Center);
    box_.set_margin_bottom(6);
    let av = Avatar::new(96, name, avatar, show);
    av.widget().set_halign(gtk::Align::Center);
    box_.append(av.widget());

    let title = gtk::Label::new(Some(name));
    title.add_css_class("title-2");
    title.set_wrap(true);
    title.set_justify(gtk::Justification::Center);
    box_.append(&title);

    let sub_lbl = gtk::Label::new(Some(sub));
    sub_lbl.add_css_class("dim-label");
    sub_lbl.set_selectable(true);
    sub_lbl.set_wrap(true);
    sub_lbl.set_justify(gtk::Justification::Center);
    sub_lbl.set_can_focus(false);
    box_.append(&sub_lbl);
    box_
}

fn populate_shared_media(
    ctx: &Arc<AppContext>,
    grp: &adw::PreferencesGroup,
    account_id: i64,
    chat_id: i64,
) {
    let core = Arc::clone(&ctx.core);
    let grp_c = grp.clone();
    let ctx_c = Arc::clone(ctx);
    ctx.spawn_bg(
        async move {
            core.db
                .run(move |db| {
                    let msgs = db.load_messages_page(chat_id, None, 200)?;
                    let ids: Vec<i64> = msgs.into_iter().map(|m| m.id).collect();
                    let atts_map = db.load_attachments_for_messages(&ids)?;
                    let mut list = Vec::new();
                    for id in ids {
                        if let Some(v) = atts_map.get(&id) {
                            list.extend(v.clone());
                        }
                    }
                    Ok(list)
                })
                .await
        },
        move |res| {
            let Ok(atts) = res else { return };
            if atts.is_empty() {
                grp_c.set_visible(false);
                return;
            }
            for att in atts.into_iter().take(12) {
                let name = if att.name.is_empty() {
                    "Attachment".to_string()
                } else {
                    att.name.clone()
                };
                let size_str = att
                    .size
                    .filter(|&s| s > 0)
                    .map(|s| widgets::human_size(s as u64))
                    .unwrap_or_default();
                let sub = if size_str.is_empty() {
                    att.mime.clone()
                } else {
                    format!("{size_str} · {}", att.mime)
                };
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(&name))
                    .subtitle(widgets::escape(&sub))
                    .activatable(true)
                    .build();
                let is_img = att.mime.starts_with("image/");
                let ctx_o = Arc::clone(&ctx_c);
                let att_c = att.clone();
                let name_c = name.clone();
                row.connect_activated(move |_| {
                    if !att_c.local_path.is_empty()
                        && std::path::Path::new(&att_c.local_path).exists()
                    {
                        let p = PathBuf::from(&att_c.local_path);
                        if is_img {
                            ctx_o.open_lightbox(&p);
                        } else {
                            widgets::open_file(ctx_o.window().as_ref(), &p);
                        }
                        return;
                    }
                    ctx_o.toast(&format!("Downloading {name_c}…"));
                    let c2 = Arc::clone(&ctx_o);
                    let core = Arc::clone(&ctx_o.core);
                    let a = att_c.clone();
                    let mid = a.message_id;
                    ctx_o.spawn_bg_res(
                        async move {
                            let p = core.files.download_attachment(&a, account_id).await?;
                            if let Ok(Some(updated)) = core.chats.reload_message(chat_id, mid).await
                            {
                                core.emit(ward_core::CoreEvent::MessageUpdated(updated.row));
                            }
                            Ok(p)
                        },
                        move |p| {
                            if is_img {
                                c2.open_lightbox(&p);
                            } else {
                                widgets::open_file(c2.window().as_ref(), &p);
                            }
                        },
                    );
                });
                grp_c.add(&row);
            }
            grp_c.set_visible(true);
        },
    );
}

fn show_matrix_dm_details(ctx: Arc<AppContext>, chat: ChatRuntime) {
    let base = BaseDialog::new(Arc::clone(&ctx), "Direct Message", None, 480, 660, false);
    let aid = chat.row.account_id;
    let room_id = chat.row.jid.clone();
    let cid = chat.row.id;

    let own_uid = ctx
        .core
        .backends
        .get_matrix(aid)
        .and_then(|mx| mx.own_user_id())
        .or_else(|| ctx.core.accounts.get(aid).map(|a| a.row.jid))
        .unwrap_or_default();
    let dm_peer = ctx
        .core
        .backends
        .get_matrix(aid)
        .and_then(|mx| {
            mx.members_for_room(&room_id)
                .into_iter()
                .find(|m| m.real_jid.starts_with('@') && m.real_jid != own_uid)
                .map(|m| m.real_jid)
        })
        .unwrap_or_else(|| room_id.clone());

    let g = base.group("", "");
    let title_name = if chat.row.name.is_empty() {
        &dm_peer
    } else {
        &chat.row.name
    };
    g.add(&build_header(
        title_name,
        &dm_peer,
        &chat.avatar,
        Some(&chat.show),
    ));
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.set_halign(gtk::Align::Center);
    let copy_btn = gtk::Button::with_label("Copy Matrix ID");
    copy_btn.add_css_class("pill");
    {
        let p_c = dm_peer.clone();
        let b_c = base.clone();
        copy_btn.connect_clicked(move |btn| {
            widgets::copy_text(btn, Some(&b_c.ctx), &p_c, Some("Copied"));
        });
    }
    actions.append(&copy_btn);
    if dm_peer.starts_with('@') {
        let link_btn = gtk::Button::with_label("Copy matrix.to link");
        link_btn.add_css_class("pill");
        let link = format!("https://matrix.to/#/{dm_peer}");
        let b_c = base.clone();
        link_btn.connect_clicked(move |btn| {
            widgets::copy_text(btn, Some(&b_c.ctx), &link, Some("Link copied"));
        });
        actions.append(&link_btn);
    }
    g.add(&actions);

    let sec = base.group("Privacy &amp; Encryption", "");
    let enc_sub = if !chat.encryption_reason.is_empty() {
        chat.encryption_reason.clone()
    } else if chat.encryption_state == "matrix_e2ee" || chat.row.encryption == "matrix_e2ee" {
        "End-to-end encrypted (Olm / Megolm)".to_string()
    } else {
        "Not encrypted".to_string()
    };
    let enc_row = adw::ActionRow::builder()
        .title("Encryption")
        .subtitle(widgets::escape(&enc_sub))
        .build();
    enc_row.add_css_class("property");
    sec.add(&enc_row);

    let room_row = adw::ActionRow::builder()
        .title("Room ID")
        .subtitle(widgets::escape(&room_id))
        .build();
    room_row.add_css_class("property");
    sec.add(&room_row);

    let dev = adw::ActionRow::builder()
        .title("Devices &amp; verification")
        .subtitle("Compare Ed25519 keys or verify with SAS / QR")
        .activatable(true)
        .build();
    dev.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_d = Arc::clone(&ctx);
        let peer_d = dm_peer.clone();
        let tw_d = base.toasts.downgrade();
        dev.connect_activated(move |_| {
            show_devices_dialog(
                Arc::clone(&ctx_d),
                aid,
                &peer_d,
                tw_d.upgrade().as_ref().map(|t| t.upcast_ref::<gtk::Widget>()),
            );
        });
    }
    sec.add(&dev);

    let cur_notif = if chat.row.notify.is_empty() {
        "default"
    } else {
        chat.row.notify.as_str()
    };
    let b_not = base.clone();
    sec.add(&build_combo("Notifications", NOTIFY_CHOICES, cur_notif, move |val| {
        let core = Arc::clone(&b_not.ctx.core);
        let v = val.to_string();
        b_not
            .ctx
            .spawn_bg_res(async move { core.chats.set_notify(cid, &v).await }, |_| {});
    }));

    let media_grp = base.group("Shared media", "");
    media_grp.set_visible(false);
    populate_shared_media(&ctx, &media_grp, aid, cid);

    let export_grp = base.group("Data", "");
    let export_row = adw::ActionRow::builder()
        .title("Export Chat History…")
        .subtitle("Save messages as HTML, Plain Text, or JSON")
        .activatable(true)
        .build();
    export_row.add_suffix(&gtk::Image::from_icon_name("document-save-as-symbolic"));
    {
        let ctx_exp = Arc::clone(&ctx);
        let cname = if chat.row.name.is_empty() {
            dm_peer.clone()
        } else {
            chat.row.name.clone()
        };
        export_row.connect_activated(move |_| {
            show_export_chat_dialog(Arc::clone(&ctx_exp), cid, cname.clone());
        });
    }
    export_grp.add(&export_row);

    let danger = base.group("", "");
    let clear_row = adw::ActionRow::builder()
        .title("Clear history…")
        .activatable(true)
        .build();
    clear_row.add_css_class("error");
    {
        let b_clr = base.clone();
        clear_row.connect_activated(move |_| {
            let b2 = b_clr.clone();
            widgets::alert(
                Some(&b_clr.toasts),
                "Clear chat history?",
                "All messages stored locally for this chat will be deleted.",
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("clear", "Clear", adw::ResponseAppearance::Destructive),
                ],
                None::<&gtk::Widget>,
                move |resp| {
                    if resp == "clear" {
                        let core = Arc::clone(&b2.ctx.core);
                        b2.ctx.spawn_bg_res(
                            async move { core.chats.clear_history(cid).await },
                            |_| {},
                        );
                    }
                },
            );
        });
    }
    danger.add(&clear_row);

    let leave_row = adw::ActionRow::builder()
        .title("Leave chat")
        .activatable(true)
        .build();
    leave_row.add_css_class("error");
    {
        let b_lv = base.clone();
        let rid_lv = room_id.clone();
        leave_row.connect_activated(move |_| {
            b_lv.close();
            let core = Arc::clone(&b_lv.ctx.core);
            let rid = rid_lv.clone();
            b_lv.ctx.spawn_bg_res(
                async move {
                    if let Some(mx) = core.backends.get_matrix(aid) {
                        let _ = mx.leave_room(&rid).await;
                    }
                    core.chats.close(cid).await
                },
                |_| {},
            );
        });
    }
    danger.add(&leave_row);

    base.present(ctx.window().as_ref());
}

fn show_contact_details(ctx: Arc<AppContext>, chat: ChatRuntime) {
    if ctx
        .core
        .accounts
        .get(chat.row.account_id)
        .is_some_and(|a| a.row.protocol == Protocol::Matrix)
    {
        show_matrix_dm_details(ctx, chat);
        return;
    }
    let base = BaseDialog::new(Arc::clone(&ctx), "Contact", None, 480, 680, false);
    let aid = chat.row.account_id;
    let peer_jid = chat.row.jid.clone();
    let cid = chat.row.id;
    let contact = ctx.core.roster.contacts.get(aid, &peer_jid);

    let g = base.group("", "");
    let title_name = if chat.row.name.is_empty() {
        &peer_jid
    } else {
        &chat.row.name
    };
    g.add(&build_header(
        title_name,
        &peer_jid,
        &chat.avatar,
        Some(&chat.show),
    ));
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.set_halign(gtk::Align::Center);
    let copy_btn = gtk::Button::with_label("Copy address");
    copy_btn.add_css_class("pill");
    let j_c = peer_jid.clone();
    let b_c = base.clone();
    copy_btn.connect_clicked(move |btn| {
        widgets::copy_text(btn, Some(&b_c.ctx), &j_c, Some("Copied"));
    });
    actions.append(&copy_btn);
    g.add(&actions);

    let info = base.group("", "");
    if let Some(ref c) = contact {
        let pres_sub = if c.show != "offline" {
            widgets::presence_text(&c.show, &c.status)
        } else if let Some(seen) = c.row.last_seen {
            format!("Last seen {}", widgets::relative_seen(seen))
        } else {
            "Offline".to_string()
        };
        let pres_row = adw::ActionRow::builder()
            .title("Status")
            .subtitle(widgets::escape(&pres_sub))
            .build();
        pres_row.add_css_class("property");
        info.add(&pres_row);
    }

    let name_entry = adw::EntryRow::builder()
        .title("Name")
        .text(contact.as_ref().map(|c| c.row.name.as_str()).unwrap_or(""))
        .show_apply_button(true)
        .build();
    let b_rn = base.clone();
    let pj_rn = peer_jid.clone();
    name_entry.connect_apply(move |e| {
        let new_name = e.text().trim().to_string();
        let core = Arc::clone(&b_rn.ctx.core);
        let pj = pj_rn.clone();
        let b2 = b_rn.clone();
        b_rn.ctx.spawn_bg(
            async move {
                let sess = core
                    .sessions
                    .get(aid)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                let c = core.roster.contacts.ensure(aid, &pj, false).await?;
                core.roster.rename(&sess, &c, &new_name).await?;
                Ok::<(), ward_core::CoreError>(())
            },
            move |res| match res {
                Ok(()) => b2.toast("Saved"),
                Err(e) => b2.toast(&e.to_string()),
            },
        );
    });
    info.add(&name_entry);

    if let Some(ref c) = contact
        && c.row.in_roster
    {
        let groups_row = adw::EntryRow::builder()
            .title("Groups (separated by commas)")
            .text(&c.row.groups.join(", "))
            .show_apply_button(true)
            .build();
        let b_gr = base.clone();
        let c_gr = c.clone();
        groups_row.connect_apply(move |e| {
            let groups: Vec<String> = e
                .text()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let core = Arc::clone(&b_gr.ctx.core);
            let c2 = c_gr.clone();
            let b2 = b_gr.clone();
            b_gr.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(aid)
                        .filter(|s| s.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    core.roster.set_groups(&sess, &c2, &groups).await?;
                    Ok::<(), ward_core::CoreError>(())
                },
                move |res| {
                    if let Err(e) = res {
                        b2.toast(&e.to_string());
                    }
                },
            );
        });
        info.add(&groups_row);
    }

    let sw_row = adw::ActionRow::builder()
        .title("App")
        .subtitle("…")
        .visible(false)
        .build();
    sw_row.add_css_class("property");
    info.add(&sw_row);

    if let Some(ref c) = contact
        && !c.resources.is_empty()
    {
        let resources: Vec<String> = c.resources.keys().take(4).cloned().collect();
        let core = Arc::clone(&ctx.core);
        let pj = peer_jid.clone();
        let sw_c = sw_row.clone();
        ctx.spawn_bg(
            async move {
                let Some(sess) = core.sessions.get(aid).filter(|s| s.online()) else {
                    return Vec::new();
                };
                let mut parts = Vec::new();
                for res in resources {
                    if let Some(sw) = core.disco.software(&sess, &format!("{pj}/{res}")).await {
                        let mut s = [sw.name, sw.version]
                            .into_iter()
                            .filter(|x| !x.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        if !sw.os.is_empty() {
                            s.push_str(&format!(" ({})", sw.os));
                        }
                        if !s.is_empty() {
                            parts.push(s);
                        }
                    }
                }
                parts
            },
            move |parts| {
                if !parts.is_empty() {
                    sw_c.set_subtitle(&widgets::escape(&parts.join(", ")));
                    sw_c.set_visible(true);
                }
            },
        );
    }

    let sharing = base.group("Sharing status", "");
    if let Some(ref c) = contact {
        let mine = adw::SwitchRow::builder()
            .title("They see when you are online")
            .active(c.sees_us())
            .build();
        let b_m = base.clone();
        let pj_m = peer_jid.clone();
        mine.connect_active_notify(move |r| {
            let core = Arc::clone(&b_m.ctx.core);
            if let Some(sess) = core.sessions.get(aid).filter(|s| s.online()) {
                core.roster
                    .set_sharing(&sess, &pj_m, Some(r.is_active()), None);
            } else {
                b_m.toast("Not connected");
            }
        });
        sharing.add(&mine);

        let sub = if c.row.ask == "subscribe" && !c.we_see() {
            "Waiting for them to accept"
        } else {
            ""
        };
        let theirs = adw::SwitchRow::builder()
            .title("You see when they are online")
            .subtitle(sub)
            .active(c.we_see() || c.row.ask == "subscribe")
            .build();
        let b_t = base.clone();
        let pj_t = peer_jid.clone();
        theirs.connect_active_notify(move |r| {
            let core = Arc::clone(&b_t.ctx.core);
            if let Some(sess) = core.sessions.get(aid).filter(|s| s.online()) {
                core.roster
                    .set_sharing(&sess, &pj_t, None, Some(r.is_active()));
            } else {
                b_t.toast("Not connected");
            }
        });
        sharing.add(&theirs);
    } else {
        let add = adw::ButtonRow::builder()
            .title("Add to contacts")
            .start_icon_name("contact-new-symbolic")
            .build();
        let b_add = base.clone();
        let pj_add = peer_jid.clone();
        add.connect_activated(move |_| {
            let core = Arc::clone(&b_add.ctx.core);
            let pj = pj_add.clone();
            let b2 = b_add.clone();
            b_add.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(aid)
                        .filter(|s| s.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    core.roster.add_contact(&sess, &pj, "", &[], true, "").await
                },
                move |res| match res {
                    Ok(_) => b2.toast("Request sent"),
                    Err(e) => b2.toast(&e.to_string()),
                },
            );
        });
        sharing.add(&add);
    }

    let sec = base.group("Privacy and encryption", "");
    let cur_enc = match chat.row.encryption.as_str() {
        "" => "default",
        "omemo" | "omemo-legacy" => "omemo-legacy",
        "pqxdh" | "spqr" => "pq",
        other => other,
    };
    let b_enc = base.clone();
    sec.add(&build_combo("Encryption", ENCRYPTION_CHOICES, cur_enc, move |val| {
        let core = Arc::clone(&b_enc.ctx.core);
        let v = val.to_string();
        b_enc.ctx.spawn_bg_res(
            async move {
                core.chats.set_encryption(cid, &v).await?;
                core.e2e.refresh(cid);
                Ok(())
            },
            |_| {},
        );
    }));

    let dev = adw::ActionRow::builder()
        .title("Devices and keys")
        .subtitle("Fingerprints and verification")
        .activatable(true)
        .build();
    dev.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let ctx_d = Arc::clone(&ctx);
    let pj_d = peer_jid.clone();
    let tw_d = base.toasts.downgrade();
    dev.connect_activated(move |_| {
        show_devices_dialog(
            Arc::clone(&ctx_d),
            aid,
            &pj_d,
            tw_d.upgrade().as_ref().map(|t| t.upcast_ref::<gtk::Widget>()),
        );
    });
    sec.add(&dev);

    let cur_notif = if chat.row.notify.is_empty() {
        "default"
    } else {
        chat.row.notify.as_str()
    };
    let b_not = base.clone();
    sec.add(&build_combo("Notifications", NOTIFY_CHOICES, cur_notif, move |val| {
        let core = Arc::clone(&b_not.ctx.core);
        let v = val.to_string();
        b_not
            .ctx
            .spawn_bg_res(async move { core.chats.set_notify(cid, &v).await }, |_| {});
    }));

    let media_grp = base.group("Shared media", "");
    media_grp.set_visible(false);
    populate_shared_media(&ctx, &media_grp, aid, cid);

    let export_grp = base.group("Data", "");
    let export_row = adw::ActionRow::builder()
        .title("Export Chat History…")
        .subtitle("Save messages as HTML, Plain Text, or JSON")
        .activatable(true)
        .build();
    export_row.add_suffix(&gtk::Image::from_icon_name("document-save-as-symbolic"));
    {
        let ctx_exp = Arc::clone(&ctx);
        let cname = if chat.row.name.is_empty() {
            peer_jid.clone()
        } else {
            chat.row.name.clone()
        };
        export_row.connect_activated(move |_| {
            show_export_chat_dialog(Arc::clone(&ctx_exp), cid, cname.clone());
        });
    }
    export_grp.add(&export_row);

    let danger = base.group("", "");
    let blocked = contact.as_ref().is_some_and(|c| c.row.blocked);
    let block_row = adw::ActionRow::builder()
        .title(if blocked { "Unblock" } else { "Block…" })
        .activatable(true)
        .build();
    if !blocked {
        block_row.add_css_class("error");
    }
    let b_blk = base.clone();
    let pj_blk = peer_jid.clone();
    block_row.connect_activated(move |_| {
        let do_blk = !blocked;
        let run_block = {
            let b2 = b_blk.clone();
            let pj = pj_blk.clone();
            move || {
                let core = Arc::clone(&b2.ctx.core);
                let b3 = b2.clone();
                b2.ctx.spawn_bg(
                    async move {
                        let sess = core
                            .sessions
                            .get(aid)
                            .filter(|s| s.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        if do_blk {
                            core.roster.block(&sess, &pj, false).await
                        } else {
                            core.roster.unblock(&sess, &pj).await
                        }
                    },
                    move |res| match res {
                        Ok(()) => b3.close(),
                        Err(e) => b3.toast(&e.to_string()),
                    },
                );
            }
        };
        if !do_blk {
            run_block();
        } else {
            widgets::alert(
                Some(&b_blk.toasts),
                &format!("Block {pj_blk}?"),
                "You won't get messages, calls or requests from them, and they don't see your status.",
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("block", "Block", adw::ResponseAppearance::Destructive),
                ],
                None::<&gtk::Widget>,
                move |resp| {
                    if resp == "block" {
                        run_block();
                    }
                },
            );
        }
    });
    danger.add(&block_row);

    let clear_row = adw::ActionRow::builder()
        .title("Clear history…")
        .activatable(true)
        .build();
    clear_row.add_css_class("error");
    let b_clr = base.clone();
    clear_row.connect_activated(move |_| {
        let b2 = b_clr.clone();
        widgets::alert(
            Some(&b_clr.toasts),
            "Clear chat history?",
            "All messages stored locally for this chat will be deleted.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("clear", "Clear", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "clear" {
                    let core = Arc::clone(&b2.ctx.core);
                    b2.ctx.spawn_bg_res(
                        async move { core.chats.clear_history(cid).await },
                        |_| {},
                    );
                }
            },
        );
    });
    danger.add(&clear_row);

    let forget_row = adw::ActionRow::builder()
        .title("Forget encryption keys…")
        .activatable(true)
        .build();
    forget_row.add_css_class("error");
    let b_fg = base.clone();
    let pj_fg = peer_jid.clone();
    forget_row.connect_activated(move |_| {
        let b2 = b_fg.clone();
        let pj = pj_fg.clone();
        widgets::alert(
            Some(&b_fg.toasts),
            "Forget encryption keys?",
            &format!("The local devices, trust decisions and sessions for {pj_fg} are deleted."),
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("forget", "Forget", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "forget" {
                    let core = Arc::clone(&b2.ctx.core);
                    let own_j = core
                        .accounts
                        .get(aid)
                        .map(|a| a.row.jid)
                        .unwrap_or_default();
                    let pj2 = pj.clone();
                    let b3 = b2.clone();
                    b2.ctx.spawn_bg(
                        async move {
                            let _ = core.omemo.forget_contact(aid, &own_j, &pj2).await;
                            let _ = core.pq.forget_contact(aid, &pj2).await;
                            Ok::<(), ward_core::CoreError>(())
                        },
                        move |_| b3.close(),
                    );
                }
            },
        );
    });
    danger.add(&forget_row);

    if let Some(ref c) = contact
        && c.row.in_roster
    {
        let rm = adw::ActionRow::builder()
            .title("Remove from contacts…")
            .activatable(true)
            .build();
        rm.add_css_class("error");
        let b_rm = base.clone();
        let pj_rm = peer_jid.clone();
        rm.connect_activated(move |_| {
            let check = gtk::CheckButton::with_label("Also forget the encryption keys for this contact");
            let lb = gtk::ListBox::new();
            lb.add_css_class("boxed-list");
            lb.append(&check);
            let b2 = b_rm.clone();
            let pj = pj_rm.clone();
            widgets::alert(
                Some(&b_rm.toasts),
                &format!("Remove {pj_rm} from your contacts?"),
                "You stop sharing your status with each other. The chat stays.",
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("remove", "Remove", adw::ResponseAppearance::Destructive),
                ],
                Some(&lb),
                move |resp| {
                    if resp == "remove" {
                        let also_forget = check.is_active();
                        let core = Arc::clone(&b2.ctx.core);
                        let own_j = core
                            .accounts
                            .get(aid)
                            .map(|a| a.row.jid)
                            .unwrap_or_default();
                        let pj2 = pj.clone();
                        let b3 = b2.clone();
                        b2.ctx.spawn_bg(
                            async move {
                                let sess = core
                                    .sessions
                                    .get(aid)
                                    .filter(|s| s.online())
                                    .ok_or_else(|| {
                                        ward_core::CoreError::NotConnected("Not connected".into())
                                    })?;
                                core.roster.remove_contact(&sess, &pj2).await?;
                                if also_forget {
                                    let _ = core.omemo.forget_contact(aid, &own_j, &pj2).await;
                                    let _ = core.pq.forget_contact(aid, &pj2).await;
                                }
                                Ok::<(), ward_core::CoreError>(())
                            },
                            move |res| match res {
                                Ok(()) => b3.close(),
                                Err(e) => b3.toast(&e.to_string()),
                            },
                        );
                    }
                },
            );
        });
        danger.add(&rm);
    }

    base.present(ctx.window().as_ref());
}

fn show_group_details(ctx: Arc<AppContext>, chat: ChatRuntime) {
    let aid = chat.row.account_id;
    let room_jid = chat.row.jid.clone();
    let cid = chat.row.id;
    let is_matrix = ctx
        .core
        .accounts
        .get(aid)
        .is_some_and(|a| a.row.protocol == Protocol::Matrix);
    let mx_room = if is_matrix {
        ctx.core
            .db
            .with_db(|db| db.get_matrix_room(aid, &room_jid))
            .ok()
            .flatten()
    } else {
        None
    };
    let dlg_title = if is_matrix {
        if mx_room.as_ref().is_some_and(|r| r.room_type == "m.space") {
            "Space"
        } else {
            "Room"
        }
    } else {
        "Group"
    };
    let base = BaseDialog::new(Arc::clone(&ctx), dlg_title, None, 480, 700, false);
    let room = if is_matrix {
        None
    } else {
        ctx.core.muc.room(aid, &room_jid)
    };

    let g = base.group("", "");
    let title_name = if chat.row.name.is_empty() {
        &room_jid
    } else {
        &chat.row.name
    };
    g.add(&build_header(title_name, &room_jid, &chat.avatar, None));
    let copy_btn = gtk::Button::with_label("Copy invite link");
    copy_btn.add_css_class("pill");
    copy_btn.set_halign(gtk::Align::Center);
    let inv_link = if is_matrix {
        let target = mx_room
            .as_ref()
            .filter(|r| !r.canonical_alias.is_empty())
            .map(|r| r.canonical_alias.as_str())
            .unwrap_or(&room_jid);
        format!("https://matrix.to/#/{target}")
    } else {
        ward_core::muc::MucService::room_address(&room_jid)
    };
    let b_cp = base.clone();
    copy_btn.connect_clicked(move |b| {
        widgets::copy_text(b, Some(&b_cp.ctx), &inv_link, Some("Copied"));
    });
    g.add(&copy_btn);

    let info = base.group("", "");
    let can_topic = is_matrix
        || chat.our_role == "moderator"
        || room
            .as_ref()
            .is_some_and(|r| r.features.contains("muc#roominfo_changesubject"));
    let topic_row = adw::EntryRow::builder()
        .title("Topic")
        .text(&chat.subject)
        .show_apply_button(true)
        .editable(can_topic && chat.joined)
        .build();
    let b_tp = base.clone();
    let rj_tp = room_jid.clone();
    topic_row.connect_apply(move |e| {
        let subj = e.text().to_string();
        let core = Arc::clone(&b_tp.ctx.core);
        let rj = rj_tp.clone();
        let b2 = b_tp.clone();
        b_tp.ctx.spawn_bg(
            async move {
                if is_matrix {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    return mx.set_room_topic(&rj, &subj).await;
                }
                let sess = core
                    .sessions
                    .get(aid)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                core.muc.set_subject(&sess, &rj, &subj).await
            },
            move |res| match res {
                Ok(()) => b2.toast("Topic updated"),
                Err(e) => b2.toast(&e.to_string()),
            },
        );
    });
    info.add(&topic_row);

    let nick_row = adw::EntryRow::builder()
        .title(if is_matrix {
            "Your display name here"
        } else {
            "Your nickname here"
        })
        .text(&chat.our_nick)
        .show_apply_button(true)
        .build();
    let b_nk = base.clone();
    let rj_nk = room_jid.clone();
    nick_row.connect_apply(move |e| {
        let nk = e.text().trim().to_string();
        let core = Arc::clone(&b_nk.ctx.core);
        let rj = rj_nk.clone();
        let b2 = b_nk.clone();
        b_nk.ctx.spawn_bg(
            async move {
                if is_matrix {
                    let mx = core
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.set_room_member_profile(&rj, Some(&nk), None).await?;
                    return Ok(());
                }
                let sess = core
                    .sessions
                    .get(aid)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                core.muc.change_nick(&sess, &rj, &nk).await
            },
            move |res| match res {
                Ok(()) => b2.toast("Saved"),
                Err(e) => b2.toast(&e.to_string()),
            },
        );
    });
    info.add(&nick_row);

    let mut kind_parts = Vec::new();
    if is_matrix {
        if let Some(ref mr) = mx_room {
            if mr.room_type == "m.space" {
                kind_parts.push("Matrix Space");
            } else {
                kind_parts.push("Matrix Room");
            }
            if !mr.join_rule.is_empty() {
                kind_parts.push(match mr.join_rule.as_str() {
                    "public" => "public",
                    "knock" => "knock to join",
                    "restricted" => "Space restricted",
                    "knock_restricted" => "knock or Space restricted",
                    _ => "invite only",
                });
            }
            if mr.encrypted {
                kind_parts.push("E2EE");
            }
        }
    } else if let Some(ref r) = room {
        kind_parts.push(if r.features.contains("muc_membersonly") {
            "members only"
        } else {
            "open to everyone"
        });
        kind_parts.push(if r.is_anonymous() {
            "addresses hidden"
        } else {
            "addresses visible"
        });
        if r.supports_mam() {
            kind_parts.push("history on the server");
        }
    }
    let about_row = adw::ActionRow::builder()
        .title("Kind")
        .subtitle(if kind_parts.is_empty() {
            "…".to_string()
        } else {
            kind_parts.join(", ")
        })
        .build();
    about_row.add_css_class("property");
    info.add(&about_row);

    let capitalize = |s: &str| -> String {
        let mut chars = s.chars();
        match chars.next() {
            Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        }
    };
    let mut roles = Vec::new();
    if !chat.our_affiliation.is_empty() && chat.our_affiliation != "none" {
        roles.push(capitalize(&chat.our_affiliation));
    }
    if !chat.our_role.is_empty() {
        roles.push(capitalize(&chat.our_role));
    }
    if !roles.is_empty() {
        let you_row = adw::ActionRow::builder()
            .title("You are")
            .subtitle(roles.join(", "))
            .build();
        you_row.add_css_class("property");
        info.add(&you_row);
    }

    let prefs = base.group("Settings", "");
    let cur_notif = if chat.row.notify.is_empty() {
        "default"
    } else {
        chat.row.notify.as_str()
    };
    let b_not = base.clone();
    prefs.add(&build_combo("Notifications", NOTIFY_CHOICES, cur_notif, move |val| {
        let core = Arc::clone(&b_not.ctx.core);
        let v = val.to_string();
        b_not
            .ctx
            .spawn_bg_res(async move { core.chats.set_notify(cid, &v).await }, |_| {});
    }));

    let enc_sub = if !chat.encryption_reason.is_empty() {
        chat.encryption_reason.clone()
    } else if chat.encryption_state == "matrix_e2ee" || chat.row.encryption == "matrix_e2ee" {
        "End-to-end encrypted (Olm / Megolm)".to_string()
    } else if matches!(
        chat.encryption_state.as_str(),
        "pq" | "omemo" | "omemo-legacy"
    ) {
        "End-to-end encrypted".to_string()
    } else {
        "Not encrypted".to_string()
    };
    prefs.add(&adw::ActionRow::builder().title("Encryption").subtitle(widgets::escape(&enc_sub)).build());

    if !is_matrix {
        let autojoin_val = chat
            .row
            .options
            .get("autojoin")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let autojoin = adw::SwitchRow::builder()
            .title("Join automatically")
            .subtitle("Bookmarked on your server")
            .active(autojoin_val)
            .build();
        let b_bm = base.clone();
        let rj_bm = room_jid.clone();
        let r_name = chat.row.name.clone();
        let r_nick = chat.our_nick.clone();
        autojoin.connect_active_notify(move |sw| {
            let active = sw.is_active();
            let core = Arc::clone(&b_bm.ctx.core);
            let rj = rj_bm.clone();
            let rn = r_name.clone();
            let nk = r_nick.clone();
            b_bm.ctx.spawn_bg_res(
                async move {
                    core.chats
                        .set_option(cid, "autojoin", Value::Bool(active))
                        .await?;
                    if let Some(sess) = core.sessions.get(aid).filter(|s| s.online()) {
                        core.muc
                            .add_bookmark(
                                &sess,
                                Bookmark {
                                    jid: rj,
                                    name: rn,
                                    nick: nk,
                                    password: String::new(),
                                    autojoin: active,
                                },
                            )
                            .await?;
                    }
                    Ok(())
                },
                |_| {},
            );
        });
        prefs.add(&autojoin);
    }

    if chat.encryptable {
        let dev = adw::ActionRow::builder()
            .title("Members' devices")
            .activatable(true)
            .build();
        dev.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let ctx_gd = Arc::clone(&ctx);
        let ch_gd = chat.clone();
        let tw_gd = base.toasts.downgrade();
        dev.connect_activated(move |_| {
            show_group_devices_dialog(
                Arc::clone(&ctx_gd),
                &ch_gd,
                tw_gd.upgrade().as_ref().map(|t| t.upcast_ref::<gtk::Widget>()),
            );
        });
        prefs.add(&dev);
    }

    if !is_matrix && matches!(chat.our_affiliation.as_str(), "owner" | "admin") {
        let admin = base.group("Administration", "");
        if chat.our_affiliation == "owner" {
            let conf = adw::ActionRow::builder()
                .title("Group settings…")
                .subtitle("Name, description, who can join, history")
                .activatable(true)
                .build();
            conf.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let ctx_rc = Arc::clone(&ctx);
            let rj_rc = room_jid.clone();
            let tw_rc = base.toasts.downgrade();
            conf.connect_activated(move |_| {
                show_room_config_dialog(
                    Arc::clone(&ctx_rc),
                    aid,
                    &rj_rc,
                    tw_rc.upgrade().as_ref().map(|t| t.upcast_ref::<gtk::Widget>()),
                );
            });
            admin.add(&conf);
        }
        let members = adw::ActionRow::builder()
            .title("Members and bans…")
            .subtitle("Manage owners, admins, members, and banned users")
            .activatable(true)
            .build();
        members.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let ctx_af = Arc::clone(&ctx);
        let rj_af = room_jid.clone();
        let tw_af = base.toasts.downgrade();
        members.connect_activated(move |_| {
            show_affiliations_dialog(
                Arc::clone(&ctx_af),
                aid,
                &rj_af,
                tw_af.upgrade().as_ref().map(|t| t.upcast_ref::<gtk::Widget>()),
            );
        });
        admin.add(&members);
    }

    if is_matrix {
        let mx_mod = base.group(
            "Matrix Room Moderation",
            "Manage power levels, room aliases, kick/ban, and room upgrades (tombstone)",
        );
        let mod_user = adw::EntryRow::builder()
            .title("User ID (@user:server)")
            .build();
        mx_mod.add(&mod_user);

        let pl_row = adw::SpinRow::with_range(0.0, 100.0, 10.0);
        pl_row.set_title("Power level (0=user, 50=mod, 100=admin)");
        pl_row.set_value(50.0);
        mx_mod.add(&pl_row);

        let mod_btns = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        let kick_btn = gtk::Button::with_label("Kick");
        let ban_btn = gtk::Button::with_label("Ban");
        ban_btn.add_css_class("destructive-action");
        let pl_btn = gtk::Button::with_label("Set Power Level");
        pl_btn.add_css_class("suggested-action");
        mod_btns.append(&kick_btn);
        mod_btns.append(&ban_btn);
        mod_btns.append(&pl_btn);
        mx_mod.add(&mod_btns);

        {
            let b_c = base.clone();
            let mu = mod_user.clone();
            let rj = room_jid.clone();
            kick_btn.connect_clicked(move |_| {
                let u = mu.text().trim().to_string();
                if u.is_empty() {
                    b_c.toast("Enter @user:server");
                    return;
                }
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                        mx.kick_user(&rj2, &u, None).await
                    },
                    move |_| b2.toast("User kicked"),
                );
            });
        }
        {
            let b_c = base.clone();
            let mu = mod_user.clone();
            let rj = room_jid.clone();
            ban_btn.connect_clicked(move |_| {
                let u = mu.text().trim().to_string();
                if u.is_empty() {
                    b_c.toast("Enter @user:server");
                    return;
                }
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                        mx.ban_user(&rj2, &u, None).await
                    },
                    move |_| b2.toast("User banned"),
                );
            });
        }
        {
            let b_c = base.clone();
            let mu = mod_user.clone();
            let pr = pl_row.clone();
            let rj = room_jid.clone();
            pl_btn.connect_clicked(move |_| {
                let u = mu.text().trim().to_string();
                if u.is_empty() {
                    b_c.toast("Enter @user:server");
                    return;
                }
                let level = pr.value() as i64;
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                        mx.update_power_levels(&rj2, move |pl| {
                            let obj = pl.as_object_mut();
                            if let Some(map) = obj {
                                let users = map
                                    .entry("users")
                                    .or_insert_with(|| serde_json::json!({}));
                                if let Some(u_map) = users.as_object_mut() {
                                    u_map.insert(u, serde_json::json!(level));
                                }
                            }
                        })
                        .await?;
                        Ok(())
                    },
                    move |_| b2.toast("Power level updated (RMW)"),
                );
            });
        }

        let full_pl_row = adw::ActionRow::builder()
            .title("Power Levels Editor…")
            .subtitle("Edit default user, event, state, kick, ban, invite, and redact levels")
            .activatable(true)
            .build();
        full_pl_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        {
            let ctx_pl = Arc::clone(&ctx);
            let rj_pl = room_jid.clone();
            full_pl_row.connect_activated(move |_| {
                show_power_levels_dialog(Arc::clone(&ctx_pl), aid, rj_pl.clone());
            });
        }
        mx_mod.add(&full_pl_row);

        // ── Room Avatar Upload / Clear ──
        let avatar_row = adw::ActionRow::builder()
            .title("Room Avatar")
            .subtitle("Upload a new room icon or clear the current one")
            .build();
        let av_btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        av_btns.set_valign(gtk::Align::Center);
        let av_upload_btn = gtk::Button::with_label("Upload…");
        let av_clear_btn = gtk::Button::with_label("Clear");
        av_clear_btn.add_css_class("destructive-action");
        av_btns.append(&av_upload_btn);
        av_btns.append(&av_clear_btn);
        avatar_row.add_suffix(&av_btns);
        mx_mod.add(&avatar_row);

        {
            let b_c = base.clone();
            let rj = room_jid.clone();
            av_upload_btn.connect_clicked(move |_| {
                let b2 = b_c.clone();
                let rj2 = rj.clone();
                let fd = gtk::FileDialog::builder()
                    .title("Select Room Avatar")
                    .build();
                let filter = gtk::FileFilter::new();
                filter.add_mime_type("image/*");
                filter.set_name(Some("Images"));
                let filters = gtk::gio::ListStore::new::<gtk::FileFilter>();
                filters.append(&filter);
                fd.set_filters(Some(&filters));
                let parent_win = b_c.ctx.window();
                fd.open(parent_win.as_ref(), gtk::gio::Cancellable::NONE, move |res| {
                    let Ok(file) = res else { return };
                    let Some(path) = file.path() else { return };
                    let core = Arc::clone(&b2.ctx.core);
                    let rj3 = rj2.clone();
                    let b3 = b2.clone();
                    b2.ctx.spawn_bg_res(
                        async move {
                            let bytes = tokio::fs::read(&path)
                                .await
                                .map_err(|e| ward_core::CoreError::Other(e.to_string()))?;
                            let fname = path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("avatar.png")
                                .to_string();
                            let mime = match path.extension().and_then(|s| s.to_str()) {
                                Some("jpg") | Some("jpeg") => "image/jpeg",
                                Some("webp") => "image/webp",
                                Some("gif") => "image/gif",
                                _ => "image/png",
                            };
                            let mx = core
                                .backends
                                .get_matrix(aid)
                                .filter(|m| m.online())
                                .ok_or_else(|| {
                                    ward_core::CoreError::NotConnected("Not connected".into())
                                })?;
                            let client = mx.client().ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Matrix client offline".into())
                            })?;
                            let mxc = mx_media::upload_media(&client.http, bytes, mime, Some(&fname))
                                .await?;
                            mx.set_room_avatar(&rj3, Some(&mxc)).await?;
                            Ok(())
                        },
                        move |_| b3.toast("Room avatar updated"),
                    );
                });
            });
        }
        {
            let b_c = base.clone();
            let rj = room_jid.clone();
            av_clear_btn.connect_clicked(move |_| {
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        mx.set_room_avatar(&rj2, None).await?;
                        Ok(())
                    },
                    move |_| b2.toast("Room avatar cleared"),
                );
            });
        }

        // ── Join Rules, History Visibility, Guest Access ──
        let access_grp = base.group(
            "Access &amp; Visibility",
            "Configure how users join, view history, and discover this room",
        );
        let join_combo = adw::ComboRow::builder()
            .title("Join Rule")
            .model(&gtk::StringList::new(&[
                "Invite only",
                "Public",
                "Knock (ask to join)",
                "Restricted (Space members)",
                "Knock & Restricted",
            ]))
            .build();
        let allow_spaces_row = adw::EntryRow::builder()
            .title("Allowed Space IDs (comma-separated !space:server)")
            .build();
        allow_spaces_row.set_visible(false);
        {
            let allow_c = allow_spaces_row.clone();
            join_combo.connect_selected_notify(move |c| {
                let idx = c.selected();
                allow_c.set_visible(idx == 3 || idx == 4);
            });
        }
        let apply_join_btn = gtk::Button::builder()
            .label("Apply")
            .valign(gtk::Align::Center)
            .build();
        apply_join_btn.add_css_class("suggested-action");
        join_combo.add_suffix(&apply_join_btn);
        {
            let b_c = base.clone();
            let jc = join_combo.clone();
            let al = allow_spaces_row.clone();
            let rj = room_jid.clone();
            apply_join_btn.connect_clicked(move |_| {
                let rule = match jc.selected() {
                    1 => JoinRule::Public,
                    2 => JoinRule::Knock,
                    3 => JoinRule::Restricted,
                    4 => JoinRule::KnockRestricted,
                    _ => JoinRule::Invite,
                };
                let allow: Vec<JoinAllowRule> = if matches!(rule, JoinRule::Restricted | JoinRule::KnockRestricted) {
                    al.text()
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .map(|room_id| JoinAllowRule {
                            rule_type: "m.room_membership".to_string(),
                            room_id,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        mx.set_join_rules(&rj2, rule, allow).await?;
                        Ok(())
                    },
                    move |_| b2.toast("Join rules updated"),
                );
            });
        }
        access_grp.add(&join_combo);
        access_grp.add(&allow_spaces_row);

        let hist_combo = adw::ComboRow::builder()
            .title("History Visibility")
            .model(&gtk::StringList::new(&[
                "Shared (since room creation / join)",
                "Invited (since invited)",
                "Joined (only while joined)",
                "World readable (anyone can peek)",
            ]))
            .build();
        let apply_hist_btn = gtk::Button::builder()
            .label("Apply")
            .valign(gtk::Align::Center)
            .build();
        hist_combo.add_suffix(&apply_hist_btn);
        {
            let b_c = base.clone();
            let hc = hist_combo.clone();
            let rj = room_jid.clone();
            apply_hist_btn.connect_clicked(move |_| {
                let vis = match hc.selected() {
                    1 => HistoryVisibility::Invited,
                    2 => HistoryVisibility::Joined,
                    3 => HistoryVisibility::WorldReadable,
                    _ => HistoryVisibility::Shared,
                };
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        mx.set_history_visibility(&rj2, vis).await?;
                        Ok(())
                    },
                    move |_| b2.toast("History visibility updated"),
                );
            });
        }
        access_grp.add(&hist_combo);

        let guest_switch = adw::SwitchRow::builder()
            .title("Allow Guest Access")
            .subtitle("Allow unregistered guest users to join this room")
            .build();
        {
            let b_c = base.clone();
            let rj = room_jid.clone();
            let hydrating_guest = Rc::new(RefCell::new(false));
            let hg_init = Rc::clone(&hydrating_guest);
            let gs_init = guest_switch.clone();
            let core_init = Arc::clone(&ctx.core);
            let rj_init = room_jid.clone();
            ctx.spawn_bg(
                async move {
                    let row = core_init
                        .db
                        .run(move |db| db.get_matrix_room(aid, &rj_init))
                        .await?;
                    Ok::<_, ward_core::CoreError>(
                        row.map(|r| r.guest_access == "can_join").unwrap_or(false),
                    )
                },
                move |res| {
                    if let Ok(can_join) = res {
                        *hg_init.borrow_mut() = true;
                        gs_init.set_active(can_join);
                        *hg_init.borrow_mut() = false;
                    }
                },
            );
            guest_switch.connect_active_notify(move |sw| {
                if *hydrating_guest.borrow() {
                    return;
                }
                let access = if sw.is_active() {
                    GuestAccess::CanJoin
                } else {
                    GuestAccess::Forbidden
                };
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        mx.set_guest_access(&rj2, access).await?;
                        Ok(())
                    },
                    move |_| b2.toast("Guest access updated"),
                );
            });
        }
        access_grp.add(&guest_switch);

        let dir_switch = adw::SwitchRow::builder()
            .title("Publish in Public Room Directory")
            .subtitle("List this room in your homeserver's public room directory")
            .build();
        {
            let hydrating_dir = Rc::new(RefCell::new(false));
            let hd_init = Rc::clone(&hydrating_dir);
            let ds_init = dir_switch.clone();
            let core_init = Arc::clone(&ctx.core);
            let rj_init = room_jid.clone();
            ctx.spawn_bg(
                async move {
                    let mx = core_init
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    mx.get_room_directory_visibility(&rj_init).await
                },
                move |res| {
                    if let Ok(vis) = res {
                        *hd_init.borrow_mut() = true;
                        ds_init.set_active(vis == DirectoryVisibility::Public);
                        *hd_init.borrow_mut() = false;
                    }
                },
            );
            let b_c = base.clone();
            let rj = room_jid.clone();
            dir_switch.connect_active_notify(move |sw| {
                if *hydrating_dir.borrow() {
                    return;
                }
                let vis = if sw.is_active() {
                    DirectoryVisibility::Public
                } else {
                    DirectoryVisibility::Private
                };
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        mx.set_room_directory_visibility(&rj2, vis).await
                    },
                    move |_| b2.toast("Directory visibility updated"),
                );
            });
        }
        access_grp.add(&dir_switch);

        // ── Published & Alt Aliases ──
        let alias_row = adw::EntryRow::builder()
            .title("Canonical Alias (#alias:server)")
            .build();
        let alt_aliases_row = adw::EntryRow::builder()
            .title("Alternative Aliases (comma-separated)")
            .build();
        let save_aliases_row = adw::ActionRow::builder()
            .title("Save Canonical &amp; Alt Aliases")
            .activatable(true)
            .build();
        save_aliases_row.add_suffix(&gtk::Image::from_icon_name("document-save-symbolic"));
        {
            let b_c = base.clone();
            let ar = alias_row.clone();
            let aar = alt_aliases_row.clone();
            let rj = room_jid.clone();
            save_aliases_row.connect_activated(move |_| {
                let canon = ar.text().trim().to_string();
                let alts: Vec<String> = aar
                    .text()
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        let canon_opt = if canon.is_empty() { None } else { Some(canon.as_str()) };
                        mx.set_canonical_and_alt_aliases(&rj2, canon_opt, &alts)
                            .await?;
                        Ok(())
                    },
                    move |_| b2.toast("Room aliases updated"),
                );
            });
        }
        let local_alias_row = adw::EntryRow::builder()
            .title("Register / Delete Local Alias (#name:server)")
            .build();
        let la_btns = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        la_btns.set_valign(gtk::Align::Center);
        let la_add = gtk::Button::with_label("Register");
        let la_del = gtk::Button::with_label("Delete");
        la_del.add_css_class("destructive-action");
        la_btns.append(&la_add);
        la_btns.append(&la_del);
        local_alias_row.add_suffix(&la_btns);
        {
            let b_c = base.clone();
            let la = local_alias_row.clone();
            let rj = room_jid.clone();
            la_add.connect_clicked(move |_| {
                let alias = la.text().trim().to_string();
                if alias.is_empty() {
                    b_c.toast("Enter #alias:server");
                    return;
                }
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        mx.put_room_alias(&alias, &rj2).await
                    },
                    move |_| b2.toast("Local alias registered"),
                );
            });
        }
        {
            let b_c = base.clone();
            let la = local_alias_row.clone();
            la_del.connect_clicked(move |_| {
                let alias = la.text().trim().to_string();
                if alias.is_empty() {
                    b_c.toast("Enter #alias:server");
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
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        mx.delete_room_alias(&alias).await
                    },
                    move |_| b2.toast("Local alias deleted"),
                );
            });
        }
        access_grp.add(&alias_row);
        access_grp.add(&alt_aliases_row);
        access_grp.add(&save_aliases_row);
        access_grp.add(&local_alias_row);

        // ── Banned Users + Unban ──
        let banned_grp = base.group("Banned Users", "Users currently banned from this room");
        let banned_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
        let reload_banned: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        let reload_banned_fn = {
            let b = base.clone();
            let bg = banned_grp.clone();
            let br = Rc::clone(&banned_rows);
            let rj = room_jid.clone();
            let rb_ref = Rc::clone(&reload_banned);
            Rc::new(move || {
                for w in br.borrow_mut().drain(..) {
                    bg.remove(&w);
                }
                let core = Arc::clone(&b.ctx.core);
                let rj2 = rj.clone();
                let rj_cb = rj.clone();
                let b2 = b.clone();
                let bg2 = bg.clone();
                let br2 = Rc::clone(&br);
                let rb2 = Rc::clone(&rb_ref);
                b.ctx.spawn_bg(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        mx.get_banned_members(&rj2).await
                    },
                    move |res| {
                        let Ok(events) = res else { return };
                        if events.is_empty() {
                            let r = adw::ActionRow::builder().title("No banned users").build();
                            bg2.add(&r);
                            br2.borrow_mut().push(r.upcast());
                        } else {
                            for ev in events {
                                let uid = ev.state_key.clone().unwrap_or_default();
                                if uid.is_empty() {
                                    continue;
                                }
                                let reason = ev
                                    .content
                                    .get("reason")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let row = adw::ActionRow::builder()
                                    .title(widgets::escape(&uid))
                                    .subtitle(widgets::escape(reason))
                                    .build();
                                let unban_btn = gtk::Button::with_label("Unban");
                                unban_btn.set_valign(gtk::Align::Center);
                                let b3 = b2.clone();
                                let rj3 = rj_cb.clone();
                                let uid3 = uid.clone();
                                let rb3 = Rc::clone(&rb2);
                                unban_btn.connect_clicked(move |_| {
                                    let core = Arc::clone(&b3.ctx.core);
                                    let rj4 = rj3.clone();
                                    let uid4 = uid3.clone();
                                    let b4 = b3.clone();
                                    let rb4 = Rc::clone(&rb3);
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
                                            let client = mx.client().ok_or_else(|| {
                                                ward_core::CoreError::NotConnected(
                                                    "Matrix client offline".into(),
                                                )
                                            })?;
                                            mx_rooms::unban_user(&client.http, &rj4, &uid4).await?;
                                            Ok(())
                                        },
                                        move |_| {
                                            b4.toast("User unbanned");
                                            if let Some(f) = rb4.borrow().as_ref() {
                                                f();
                                            }
                                        },
                                    );
                                });
                                row.add_suffix(&unban_btn);
                                bg2.add(&row);
                                br2.borrow_mut().push(row.upcast());
                            }
                        }
                    },
                );
            })
        };
        *reload_banned.borrow_mut() = Some(Rc::clone(&reload_banned_fn) as Rc<dyn Fn()>);
        reload_banned_fn();

        // ── Server ACLs (m.room.server_acl) ──
        let acl_grp = base.group(
            "Server ACLs (m.room.server_acl)",
            "Control which homeservers may participate in this room",
        );
        let acl_allow = adw::EntryRow::builder()
            .title("Allow patterns (comma-separated, e.g. *)")
            .build();
        acl_allow.set_text("*");
        let acl_deny = adw::EntryRow::builder()
            .title("Deny patterns (comma-separated)")
            .build();
        let acl_ip = adw::SwitchRow::builder()
            .title("Allow IP literals")
            .active(false)
            .build();
        let acl_save = adw::ActionRow::builder()
            .title("Save Server ACL")
            .activatable(true)
            .build();
        acl_save.add_suffix(&gtk::Image::from_icon_name("document-save-symbolic"));
        {
            let b_c = base.clone();
            let aa = acl_allow.clone();
            let ad = acl_deny.clone();
            let aip = acl_ip.clone();
            let rj = room_jid.clone();
            acl_save.connect_activated(move |_| {
                let allow: Vec<String> = aa
                    .text()
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let deny: Vec<String> = ad
                    .text()
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let allow_ip = aip.is_active();
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        mx.set_server_acl(&rj2, &allow, &deny, allow_ip).await?;
                        Ok(())
                    },
                    move |_| b2.toast("Server ACL updated"),
                );
            });
        }
        acl_grp.add(&acl_allow);
        acl_grp.add(&acl_deny);
        acl_grp.add(&acl_ip);
        acl_grp.add(&acl_save);

        // ── Room Version Badge & Upgrade + Developer Tools ──
        let version_grp = base.group("Room Version &amp; Developer Tools", "");
        let ver_row = adw::ActionRow::builder().title("Room Version").build();
        let ver_badge = gtk::Label::new(Some("v?"));
        ver_badge.add_css_class("pill");
        ver_badge.add_css_class("dim-label");
        ver_badge.set_valign(gtk::Align::Center);
        ver_row.add_suffix(&ver_badge);
        {
            let core_v = Arc::clone(&ctx.core);
            let rj_v = room_jid.clone();
            let vb = ver_badge.clone();
            ctx.spawn_bg(
                async move {
                    let mx = core_v
                        .backends
                        .get_matrix(aid)
                        .filter(|m| m.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    let client = mx.client().ok_or_else(|| {
                        ward_core::CoreError::NotConnected("Matrix client offline".into())
                    })?;
                    let create = mx_rooms::get_room_state_event(
                        &client.http,
                        &rj_v,
                        "m.room.create",
                        "",
                    )
                    .await?;
                    let ver = create
                        .get("room_version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("1")
                        .to_string();
                    Ok::<_, ward_core::CoreError>(ver)
                },
                move |res| {
                    if let Ok(v) = res {
                        vb.set_text(&format!("v{v}"));
                    }
                },
            );
        }
        version_grp.add(&ver_row);

        let upgrade_row = adw::ActionRow::builder()
            .title("Upgrade room (Tombstone)")
            .subtitle("Upgrade room to version 11 and tombstone this room")
            .activatable(true)
            .build();
        upgrade_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        {
            let b_c = base.clone();
            let rj = room_jid.clone();
            upgrade_row.connect_activated(move |_| {
                let core = Arc::clone(&b_c.ctx.core);
                let rj2 = rj.clone();
                let b2 = b_c.clone();
                b_c.ctx.spawn_bg_res(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                        let client = mx.client().ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Matrix client offline".into())
                        })?;
                        let new_rid = mx_rooms::upgrade_room(&client.http, &rj2, "11").await?;
                        Ok(new_rid)
                    },
                    move |new_rid| b2.toast(&format!("Room upgraded to {new_rid}")),
                );
            });
        }
        version_grp.add(&upgrade_row);

        let devtools_row = adw::ActionRow::builder()
            .title("Developer Tools…")
            .subtitle("Browse room state events, account data, and send custom events")
            .activatable(true)
            .build();
        devtools_row.add_suffix(&gtk::Image::from_icon_name("applications-engineering-symbolic"));
        {
            let ctx_dt = Arc::clone(&ctx);
            devtools_row.connect_activated(move |_| {
                crate::devtools::show_devtools_dialog(Arc::clone(&ctx_dt), cid);
            });
        }
        version_grp.add(&devtools_row);

        let is_space = chat
            .row
            .options
            .get("room_type")
            .and_then(|v| v.as_str())
            == Some("m.space")
            || ctx
                .core
                .db
                .with_db(|db| {
                    Ok(db
                        .list_matrix_rooms(aid)
                        .unwrap_or_default()
                        .into_iter()
                        .any(|r| r.room_id == room_jid && r.room_type == "m.space"))
                })
                .unwrap_or(false);
        if is_space {
            let space_grp = base.group(
                "Space Rooms",
                "Manage rooms belonging to this Matrix Space",
            );
            let add_room_entry = adw::EntryRow::builder()
                .title("Add Room ID (!room:server)")
                .build();
            let add_room_btn = gtk::Button::builder()
                .label("Add")
                .valign(gtk::Align::Center)
                .build();
            add_room_btn.add_css_class("suggested-action");
            add_room_entry.add_suffix(&add_room_btn);
            space_grp.add(&add_room_entry);

            let child_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
            let reload_children: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
            let via_server = ctx
                .core
                .accounts
                .get(aid)
                .and_then(|a| a.row.jid.split_once(':').map(|(_, s)| s.to_string()))
                .unwrap_or_default();

            let reload_fn = {
                let b = base.clone();
                let sg = space_grp.clone();
                let cr = Rc::clone(&child_rows);
                let rj = room_jid.clone();
                let rl_ref = Rc::clone(&reload_children);
                Rc::new(move || {
                    for r in cr.borrow_mut().drain(..) {
                        sg.remove(&r);
                    }
                    let core = Arc::clone(&b.ctx.core);
                    let rj2 = rj.clone();
                    let rj_cb = rj.clone();
                    let b2 = b.clone();
                    let sg2 = sg.clone();
                    let cr2 = Rc::clone(&cr);
                    let rl2 = Rc::clone(&rl_ref);
                    b.ctx.spawn_bg(
                        async move {
                            let mx = core
                                .backends
                                .get_matrix(aid)
                                .filter(|m| m.online())
                                .ok_or_else(|| {
                                    ward_core::CoreError::NotConnected("Not connected".into())
                                })?;
                            let client = mx.client().ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Matrix client offline".into())
                            })?;
                            let hier =
                                mx_rooms::get_space_hierarchy(&client.http, &rj2, Some(30), None, None)
                                    .await?;
                            Ok::<_, ward_core::CoreError>(hier.rooms)
                        },
                        move |res| match res {
                            Ok(rooms) => {
                                let children: Vec<_> =
                                    rooms.into_iter().filter(|r| r.room_id != rj_cb).collect();
                                if children.is_empty() {
                                    let r = adw::ActionRow::builder()
                                        .title("No child rooms in this Space")
                                        .build();
                                    sg2.add(&r);
                                    cr2.borrow_mut().push(r.upcast());
                                } else {
                                    for ch in children {
                                        let title = ch
                                            .name
                                            .as_deref()
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or(&ch.room_id);
                                        let row = adw::ActionRow::builder()
                                            .title(widgets::escape(title))
                                            .subtitle(widgets::escape(&ch.room_id))
                                            .build();
                                        let rm_btn = gtk::Button::builder()
                                            .icon_name("list-remove-symbolic")
                                            .valign(gtk::Align::Center)
                                            .tooltip_text("Remove from Space")
                                            .build();
                                        rm_btn.add_css_class("flat");
                                        rm_btn.add_css_class("error");
                                        let b3 = b2.clone();
                                        let sp_id = rj_cb.clone();
                                        let ch_id = ch.room_id.clone();
                                        let rl3 = Rc::clone(&rl2);
                                        rm_btn.connect_clicked(move |_| {
                                            let core = Arc::clone(&b3.ctx.core);
                                            let s_id = sp_id.clone();
                                            let c_id = ch_id.clone();
                                            let b4 = b3.clone();
                                            let rl4 = Rc::clone(&rl3);
                                            b3.ctx.spawn_bg(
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
                                                    mx.remove_space_child(&s_id, &c_id).await
                                                },
                                                move |r| match r {
                                                    Ok(_) => {
                                                        b4.toast("Room removed from Space");
                                                        if let Some(f) = rl4.borrow().as_ref() {
                                                            f();
                                                        }
                                                    }
                                                    Err(e) => b4.toast(&e.to_string()),
                                                },
                                            );
                                        });
                                        row.add_suffix(&rm_btn);
                                        sg2.add(&row);
                                        cr2.borrow_mut().push(row.upcast());
                                    }
                                }
                            }
                            Err(e) => b2.toast(&e.to_string()),
                        },
                    );
                })
            };
            *reload_children.borrow_mut() = Some(Rc::clone(&reload_fn) as Rc<dyn Fn()>);
            reload_fn();

            {
                let b = base.clone();
                let ae = add_room_entry.clone();
                let rj = room_jid.clone();
                let vs = via_server.clone();
                let rl = Rc::clone(&reload_children);
                add_room_btn.connect_clicked(move |_| {
                    let child_id = ae.text().trim().to_string();
                    if !child_id.starts_with('!') || !child_id.contains(':') {
                        b.toast("Enter a Room ID like !room:server");
                        return;
                    }
                    let core = Arc::clone(&b.ctx.core);
                    let rj2 = rj.clone();
                    let vs2 = vs.clone();
                    let b2 = b.clone();
                    let ae2 = ae.clone();
                    let rl2 = Rc::clone(&rl);
                    b.ctx.spawn_bg(
                        async move {
                            let mx = core
                                .backends
                                .get_matrix(aid)
                                .filter(|m| m.online())
                                .ok_or_else(|| {
                                    ward_core::CoreError::NotConnected("Not connected".into())
                                })?;
                            let via = if vs2.is_empty() { vec![] } else { vec![vs2] };
                            mx.add_space_child(&rj2, &child_id, &via, None, false).await
                        },
                        move |r| match r {
                            Ok(_) => {
                                ae2.set_text("");
                                b2.toast("Room added to Space");
                                if let Some(f) = rl2.borrow().as_ref() {
                                    f();
                                }
                            }
                            Err(e) => b2.toast(&e.to_string()),
                        },
                    );
                });
            }
        }
    }

    let media_grp = base.group("Shared media", "");
    media_grp.set_visible(false);
    populate_shared_media(&ctx, &media_grp, aid, cid);

    let export_grp = base.group("Data", "");
    let export_row = adw::ActionRow::builder()
        .title("Export Chat History…")
        .subtitle("Save messages as HTML, Plain Text, or JSON")
        .activatable(true)
        .build();
    export_row.add_suffix(&gtk::Image::from_icon_name("document-save-as-symbolic"));
    {
        let ctx_exp = Arc::clone(&ctx);
        let rname = if chat.row.name.is_empty() {
            room_jid.clone()
        } else {
            chat.row.name.clone()
        };
        export_row.connect_activated(move |_| {
            show_export_chat_dialog(Arc::clone(&ctx_exp), cid, rname.clone());
        });
    }
    export_grp.add(&export_row);

    let danger = base.group("", "");
    let leave = adw::ActionRow::builder()
        .title("Leave group")
        .activatable(true)
        .build();
    leave.add_css_class("error");
    let b_lv = base.clone();
    let rj_lv = room_jid.clone();
    leave.connect_activated(move |_| {
        b_lv.close();
        let core = Arc::clone(&b_lv.ctx.core);
        let rj = rj_lv.clone();
        b_lv.ctx.spawn_bg_res(
            async move {
                if let Some(mx) = core.backends.get_matrix(aid) {
                    let _ = mx.leave_room(&rj).await;
                    core.chats.close(cid).await
                } else if let Some(sess) = core.sessions.get(aid) {
                    core.muc.leave(&sess, &rj, true).await
                } else {
                    core.chats.close(cid).await
                }
            },
            |_| {},
        );
    });
    danger.add(&leave);

    base.present(ctx.window().as_ref());
}

fn show_group_devices_dialog(
    ctx: Arc<AppContext>,
    chat: &ChatRuntime,
    parent: Option<&gtk::Widget>,
) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Members' devices",
        None,
        480,
        560,
        false,
    );
    let grp = base.group(
        "",
        "Messages in this group are encrypted for each member's trusted devices",
    );
    let mut members = ctx.core.muc.encryption_recipients(chat);
    members.sort();
    let aid = chat.row.account_id;
    if members.is_empty() {
        grp.add(&adw::ActionRow::builder().title("No members with visible addresses").build());
    } else {
        for jid in members {
            let name = ctx
                .core
                .roster
                .contacts
                .get(aid, &jid)
                .map(|c| c.display_name)
                .unwrap_or_else(|| jid.clone());
            let row = adw::ActionRow::builder()
                .title(widgets::escape(&name))
                .subtitle(widgets::escape(&jid))
                .activatable(true)
                .build();
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let ctx_d = Arc::clone(&ctx);
            let tw = base.toasts.downgrade();
            row.connect_activated(move |_| {
                show_devices_dialog(
                    Arc::clone(&ctx_d),
                    aid,
                    &jid,
                    tw.upgrade().as_ref().map(|t| t.upcast_ref::<gtk::Widget>()),
                );
            });
            grp.add(&row);
        }
    }
    base.present(parent);
}

fn show_room_config_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    room_jid: &str,
    parent: Option<&gtk::Widget>,
) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Group settings",
        Some("Save"),
        560,
        680,
        false,
    );
    let spin_grp = base.group("", "");
    spin_grp.add(&adw::Spinner::new());
    let form_holder: Rc<RefCell<Option<FormView>>> = Rc::new(RefCell::new(None));

    let core = Arc::clone(&ctx.core);
    let rj = room_jid.to_string();
    let b_l = base.clone();
    let fh_l = Rc::clone(&form_holder);
    let sg_l = spin_grp.clone();
    ctx.spawn_bg(
        async move {
            let sess = core
                .sessions
                .get(account_id)
                .filter(|s| s.online())
                .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
            core.muc.get_config(&sess, &rj).await
        },
        move |res| match res {
            Ok(Some(form)) => {
                b_l.page.remove(&sg_l);
                let fv = FormView::new(&form, &[]);
                let g = b_l.group("", "");
                g.add(fv.widget());
                *fh_l.borrow_mut() = Some(fv);
            }
            Ok(None) => {
                b_l.page.remove(&sg_l);
                b_l.group("", "No configuration form provided by server");
            }
            Err(e) => {
                b_l.page.remove(&sg_l);
                b_l.toast(&e.to_string());
            }
        },
    );

    let b_s = base.clone();
    let rj_s = room_jid.to_string();
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            let Some(fv) = form_holder.borrow().clone() else {
                return;
            };
            let form = fv.collect();
            let updates: Vec<(String, Vec<String>)> = form
                .fields
                .into_iter()
                .map(|f| (f.var, f.values))
                .collect();
            b_s.busy(true);
            let core = Arc::clone(&b_s.ctx.core);
            let rj = rj_s.clone();
            let b2 = b_s.clone();
            b_s.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(account_id)
                        .filter(|s| s.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    let refs: Vec<(&str, Vec<String>)> =
                        updates.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                    core.muc.configure_room(&sess, &rj, &refs).await
                },
                move |res| {
                    b2.busy(false);
                    match res {
                        Ok(()) => {
                            b2.close();
                            b2.ctx.toast("Group settings saved");
                        }
                        Err(e) => b2.toast(&e.to_string()),
                    }
                },
            );
        });
    }
    base.present(parent);
}

fn show_affiliations_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    room_jid: &str,
    parent: Option<&gtk::Widget>,
) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Members and bans",
        None,
        520,
        640,
        false,
    );
    let add_grp = base.group("Add", "");
    let jid_row = adw::EntryRow::builder().title("Address").build();
    add_grp.add(&jid_row);
    let aff_row = adw::ComboRow::builder().title("As").build();
    aff_row.set_model(Some(&gtk::StringList::new(&["Member", "Admin", "Owner", "Banned"])));
    add_grp.add(&aff_row);
    let add_btn = adw::ButtonRow::builder()
        .title("Add")
        .start_icon_name("list-add-symbolic")
        .build();
    add_grp.add(&add_btn);

    let owner_g = base.group("Owners", "");
    let admin_g = base.group("Admins", "");
    let member_g = base.group("Members", "");
    let outcast_g = base.group("Banned", "");
    let mut groups_map: HashMap<&'static str, adw::PreferencesGroup> = HashMap::new();
    groups_map.insert("owner", owner_g);
    groups_map.insert("admin", admin_g);
    groups_map.insert("member", member_g);
    groups_map.insert("outcast", outcast_g);

    let rows: Rc<RefCell<Vec<(adw::PreferencesGroup, gtk::Widget)>>> =
        Rc::new(RefCell::new(Vec::new()));

    let refresh_slot: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let refresh: Rc<dyn Fn()> = {
        let b = base.clone();
        let gm = groups_map.clone();
        let rows_rc = Rc::clone(&rows);
        let rj = room_jid.to_string();
        let rs = Rc::clone(&refresh_slot);
        Rc::new(move || {
            let core = Arc::clone(&b.ctx.core);
            let rj_c = rj.clone();
            let rj_res = rj.clone();
            let b2 = b.clone();
            let gm2 = gm.clone();
            let rr = Rc::clone(&rows_rc);
            let rs2 = Rc::clone(&rs);
            b.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(account_id)
                        .filter(|s| s.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    core.muc.fetch_members(&sess, &rj_c).await
                },
                move |res| {
                    for (g, r) in rr.borrow_mut().drain(..) {
                        g.remove(&r);
                    }
                    match res {
                        Ok(members) => {
                            for m in members {
                                let Some(g) = gm2.get(m.affiliation.as_str()) else {
                                    continue;
                                };
                                let row = adw::ActionRow::builder()
                                    .title(widgets::escape(&m.jid))
                                    .subtitle(widgets::escape(&m.nick))
                                    .build();
                                let rm = gtk::Button::builder()
                                    .icon_name("user-trash-symbolic")
                                    .valign(gtk::Align::Center)
                                    .tooltip_text("Remove")
                                    .build();
                                rm.add_css_class("flat");
                                let b3 = b2.clone();
                                let rj3 = rj_res.clone();
                                let j_rm = m.jid.clone();
                                let rs3 = Rc::clone(&rs2);
                                rm.connect_clicked(move |_| {
                                    let core = Arc::clone(&b3.ctx.core);
                                    let rj4 = rj3.clone();
                                    let j4 = j_rm.clone();
                                    let b4 = b3.clone();
                                    let rs4 = Rc::clone(&rs3);
                                    b3.ctx.spawn_bg_res(
                                        async move {
                                            let sess = core
                                                .sessions
                                                .get(account_id)
                                                .filter(|s| s.online())
                                                .ok_or_else(|| {
                                                    ward_core::CoreError::NotConnected(
                                                        "Not connected".into(),
                                                    )
                                                })?;
                                            core.muc
                                                .set_affiliation(&sess, &rj4, &j4, "none", "")
                                                .await
                                        },
                                        move |_| {
                                            b4.toast("Removed");
                                            if let Some(rf) = rs4.borrow().as_ref() {
                                                rf();
                                            }
                                        },
                                    );
                                });
                                row.add_suffix(&rm);
                                g.add(&row);
                                rr.borrow_mut().push((g.clone(), row.upcast()));
                            }
                        }
                        Err(e) => b2.toast(&e.to_string()),
                    }
                },
            );
        })
    };
    *refresh_slot.borrow_mut() = Some(Rc::clone(&refresh));

    refresh();
    let ref_c = Rc::clone(&refresh);
    let b_a = base.clone();
    let rj_a = room_jid.to_string();
    add_btn.connect_activated(move |_| {
        let j = bare_jid(jid_row.text().trim());
        if j.is_empty() {
            return;
        }
        let aff = ["member", "admin", "owner", "outcast"][aff_row.selected() as usize].to_string();
        let core = Arc::clone(&b_a.ctx.core);
        let rj = rj_a.clone();
        let jr = jid_row.clone();
        let rf = ref_c.clone();
        b_a.ctx.spawn_bg_res(
            async move {
                let sess = core
                    .sessions
                    .get(account_id)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                core.muc.set_affiliation(&sess, &rj, &j, &aff, "").await
            },
            move |_| {
                jr.set_text("");
                rf();
            },
        );
    });

    base.present(parent);
}

fn show_power_levels_dialog(ctx: Arc<AppContext>, account_id: i64, room_id: String) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Power Levels (RMW)",
        Some("Save"),
        480,
        540,
        false,
    );

    let grp = base.group(
        "Default &amp; Action Power Levels",
        "Reads current m.room.power_levels and updates via read-modify-write",
    );

    let users_default = adw::SpinRow::with_range(-100.0, 100.0, 5.0);
    users_default.set_title("Default user level");
    let events_default = adw::SpinRow::with_range(0.0, 100.0, 5.0);
    events_default.set_title("Send messages (events_default)");
    let state_default = adw::SpinRow::with_range(0.0, 100.0, 5.0);
    state_default.set_title("Send state events (state_default)");
    state_default.set_value(50.0);
    let invite_lvl = adw::SpinRow::with_range(0.0, 100.0, 5.0);
    invite_lvl.set_title("Invite users");
    let kick_lvl = adw::SpinRow::with_range(0.0, 100.0, 5.0);
    kick_lvl.set_title("Kick users");
    kick_lvl.set_value(50.0);
    let ban_lvl = adw::SpinRow::with_range(0.0, 100.0, 5.0);
    ban_lvl.set_title("Ban users");
    ban_lvl.set_value(50.0);
    let redact_lvl = adw::SpinRow::with_range(0.0, 100.0, 5.0);
    redact_lvl.set_title("Redact messages");
    redact_lvl.set_value(50.0);

    grp.add(&users_default);
    grp.add(&events_default);
    grp.add(&state_default);
    grp.add(&invite_lvl);
    grp.add(&kick_lvl);
    grp.add(&ban_lvl);
    grp.add(&redact_lvl);

    let user_grp = base.group("Override User Level (optional)", "");
    let target_user = adw::EntryRow::builder()
        .title("User ID (@user:server)")
        .build();
    let target_lvl = adw::SpinRow::with_range(0.0, 100.0, 10.0);
    target_lvl.set_title("User power level");
    target_lvl.set_value(50.0);
    user_grp.add(&target_user);
    user_grp.add(&target_lvl);

    {
        let core = Arc::clone(&ctx.core);
        let rj = room_id.clone();
        let ud = users_default.clone();
        let ed = events_default.clone();
        let sd = state_default.clone();
        let inv = invite_lvl.clone();
        let kk = kick_lvl.clone();
        let bn = ban_lvl.clone();
        let rd = redact_lvl.clone();
        ctx.spawn_bg(
            async move {
                let mx = core
                    .backends
                    .get_matrix(account_id)
                    .filter(|m| m.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                let client = mx.client().ok_or_else(|| {
                    ward_core::CoreError::NotConnected("Matrix client offline".into())
                })?;
                let val = mx_rooms::get_room_state_event(
                    &client.http,
                    &rj,
                    "m.room.power_levels",
                    "",
                )
                .await?;
                Ok::<_, ward_core::CoreError>(val)
            },
            move |res| {
                if let Ok(pl) = res {
                    let get_i = |k: &str, def: f64| {
                        pl.get(k).and_then(|v| v.as_i64()).map(|n| n as f64).unwrap_or(def)
                    };
                    ud.set_value(get_i("users_default", 0.0));
                    ed.set_value(get_i("events_default", 0.0));
                    sd.set_value(get_i("state_default", 50.0));
                    inv.set_value(get_i("invite", 0.0));
                    kk.set_value(get_i("kick", 50.0));
                    bn.set_value(get_i("ban", 50.0));
                    rd.set_value(get_i("redact", 50.0));
                }
            },
        );
    }

    if let Some(save_btn) = &base.action_button {
        let b_c = base.clone();
        let rj = room_id.clone();
        save_btn.connect_clicked(move |_| {
            let ud = users_default.value() as i64;
            let ed = events_default.value() as i64;
            let sd = state_default.value() as i64;
            let inv = invite_lvl.value() as i64;
            let kk = kick_lvl.value() as i64;
            let bn = ban_lvl.value() as i64;
            let rd = redact_lvl.value() as i64;
            let tu = target_user.text().trim().to_string();
            let tl = target_lvl.value() as i64;
            let core = Arc::clone(&b_c.ctx.core);
            let rj2 = rj.clone();
            let b2 = b_c.clone();
            b_c.ctx.spawn_bg_res(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(account_id)
                        .filter(|m| m.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    mx.update_power_levels(&rj2, move |pl| {
                        if let Some(map) = pl.as_object_mut() {
                            map.insert("users_default".into(), serde_json::json!(ud));
                            map.insert("events_default".into(), serde_json::json!(ed));
                            map.insert("state_default".into(), serde_json::json!(sd));
                            map.insert("invite".into(), serde_json::json!(inv));
                            map.insert("kick".into(), serde_json::json!(kk));
                            map.insert("ban".into(), serde_json::json!(bn));
                            map.insert("redact".into(), serde_json::json!(rd));
                            if !tu.is_empty() {
                                let users = map
                                    .entry("users")
                                    .or_insert_with(|| serde_json::json!({}));
                                if let Some(u_map) = users.as_object_mut() {
                                    u_map.insert(tu, serde_json::json!(tl));
                                }
                            }
                        }
                    })
                    .await?;
                    Ok(())
                },
                move |_| {
                    b2.toast("Power levels saved");
                    b2.close();
                },
            );
        });
    }

    if let Some(win) = ctx.window() {
        base.present(Some(&win));
    }
}

fn show_export_chat_dialog(ctx: Arc<AppContext>, chat_id: i64, chat_title: String) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Export Chat History",
        Some("Export…"),
        440,
        320,
        false,
    );
    let grp = base.group(
        &format!("Export \"{chat_title}\""),
        "Choose export format and whether to copy media attachments",
    );
    let fmt_combo = adw::ComboRow::builder()
        .title("Format")
        .model(&gtk::StringList::new(&["HTML", "Plain Text", "JSON"]))
        .selected(0)
        .build();
    let copy_att = adw::SwitchRow::builder()
        .title("Copy Attachments")
        .subtitle("Copy downloaded media alongside the exported file")
        .active(true)
        .build();
    grp.add(&fmt_combo);
    grp.add(&copy_att);

    if let Some(btn) = &base.action_button {
        let b_c = base.clone();
        let title_c = chat_title.clone();
        btn.connect_clicked(move |_| {
            let (fmt, ext) = match fmt_combo.selected() {
                1 => (ExportFormat::PlainText, "txt"),
                2 => (ExportFormat::Json, "json"),
                _ => (ExportFormat::Html, "html"),
            };
            let copy_attachments = copy_att.is_active();
            let safe_name: String = title_c
                .chars()
                .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .collect();
            let default_name = format!("{safe_name}_history.{ext}");
            let fd = gtk::FileDialog::builder()
                .title("Save Exported Chat History")
                .initial_name(&default_name)
                .build();
            let parent_win = b_c.ctx.window();
            let b2 = b_c.clone();
            fd.save(parent_win.as_ref(), gtk::gio::Cancellable::NONE, move |res| {
                let Ok(file) = res else { return };
                let Some(path) = file.path() else { return };
                let core = Arc::clone(&b2.ctx.core);
                let b3 = b2.clone();
                let opts = ExportOptions {
                    format: fmt,
                    copy_attachments,
                    attachments_dir_name: format!("{safe_name}_attachments"),
                };
                b2.ctx.spawn_bg(
                    async move {
                        let report = core
                            .db
                            .with_db(move |db| Ok(export_chat_history(db, chat_id, &path, &opts)))??;
                        Ok::<_, ward_core::CoreError>(report)
                    },
                    move |res| match res {
                        Ok(rep) => {
                            b3.toast(&format!(
                                "Exported {} messages ({} attachments)",
                                rep.message_count, rep.attachments_copied
                            ));
                            b3.close();
                        }
                        Err(e) => b3.toast(&format!("Export failed: {e}")),
                    },
                );
            });
        });
    }

    if let Some(win) = ctx.window() {
        base.present(Some(&win));
    }
}
