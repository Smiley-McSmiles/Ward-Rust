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
use ward_core::ChatRuntime;
use ward_core::muc::Bookmark;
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

fn populate_shared_media(ctx: &Arc<AppContext>, grp: &adw::PreferencesGroup, chat_id: i64) {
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
                    .activatable(!att.local_path.is_empty())
                    .build();
                if !att.local_path.is_empty() {
                    let p = PathBuf::from(&att.local_path);
                    let is_img = att.mime.starts_with("image/");
                    let ctx_o = Arc::clone(&ctx_c);
                    row.connect_activated(move |_| {
                        if is_img {
                            ctx_o.open_lightbox(&p);
                        } else {
                            widgets::open_file(ctx_o.window().as_ref(), &p);
                        }
                    });
                }
                grp_c.add(&row);
            }
            grp_c.set_visible(true);
        },
    );
}

fn show_contact_details(ctx: Arc<AppContext>, chat: ChatRuntime) {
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
    populate_shared_media(&ctx, &media_grp, cid);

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
    let base = BaseDialog::new(Arc::clone(&ctx), "Group", None, 480, 700, false);
    let aid = chat.row.account_id;
    let room_jid = chat.row.jid.clone();
    let cid = chat.row.id;
    let room = ctx.core.muc.room(aid, &room_jid);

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
    let inv_link = ward_core::muc::MucService::room_address(&room_jid);
    let b_cp = base.clone();
    copy_btn.connect_clicked(move |b| {
        widgets::copy_text(b, Some(&b_cp.ctx), &inv_link, Some("Copied"));
    });
    g.add(&copy_btn);

    let info = base.group("", "");
    let can_topic = chat.our_role == "moderator"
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
        b_tp.ctx.spawn_bg_res(
            async move {
                let sess = core
                    .sessions
                    .get(aid)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                core.muc.set_subject(&sess, &rj, &subj).await
            },
            |_| {},
        );
    });
    info.add(&topic_row);

    let nick_row = adw::EntryRow::builder()
        .title("Your nickname here")
        .text(&chat.our_nick)
        .show_apply_button(true)
        .build();
    let b_nk = base.clone();
    let rj_nk = room_jid.clone();
    nick_row.connect_apply(move |e| {
        let nk = e.text().trim().to_string();
        let core = Arc::clone(&b_nk.ctx.core);
        let rj = rj_nk.clone();
        b_nk.ctx.spawn_bg_res(
            async move {
                let sess = core
                    .sessions
                    .get(aid)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                core.muc.change_nick(&sess, &rj, &nk).await
            },
            |_| {},
        );
    });
    info.add(&nick_row);

    let mut kind_parts = Vec::new();
    if let Some(ref r) = room {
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
    } else if matches!(
        chat.encryption_state.as_str(),
        "pq" | "omemo" | "omemo-legacy"
    ) {
        "End-to-end encrypted".to_string()
    } else {
        "Not encrypted".to_string()
    };
    prefs.add(&adw::ActionRow::builder().title("Encryption").subtitle(&enc_sub).build());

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

    if matches!(chat.our_affiliation.as_str(), "owner" | "admin") {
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

    let media_grp = base.group("Shared media", "");
    media_grp.set_visible(false);
    populate_shared_media(&ctx, &media_grp, cid);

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
                if let Some(sess) = core.sessions.get(aid) {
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
                .subtitle(&jid)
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
