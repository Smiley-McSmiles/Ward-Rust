//! Dialogs: StartChat, AddContact, JoinGroup, NewGroup, Invite, Invitation, ContactPicker,
//! AccountPicker, ChatPicker (Forward Message), QuickSwitcher, MessageDetails, Password,
//! Certificate, Requests, Profile, ChangePassword, DeleteAccount.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::{gdk, gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use serde_json::Value;
use ward_core::{AccountRuntime, CoreEvent, message_status, register};
use ward_storage::secrets::SecretMode;
use ward_storage::util::{bare_jid, valid_bare_jid};
use ward_xmpp::uri as xmpp_uri;

use crate::context::AppContext;
use crate::widgets::{self, Avatar};

// ----------------------------------------------------------------------------- BaseDialog

#[derive(Clone)]
pub struct BaseDialog {
    pub ctx: Arc<AppContext>,
    pub dialog: adw::Dialog,
    pub toasts: adw::ToastOverlay,
    pub header: adw::HeaderBar,
    pub page: adw::PreferencesPage,
    pub action_button: Option<gtk::Button>,
    spinner: Rc<RefCell<Option<adw::Spinner>>>,
}

impl BaseDialog {
    pub fn new(
        ctx: Arc<AppContext>,
        title: &str,
        action: Option<&str>,
        width: i32,
        height: i32,
        destructive: bool,
    ) -> Self {
        let dialog = adw::Dialog::builder()
            .title(title)
            .content_width(width)
            .content_height(height)
            .build();
        let toasts = adw::ToastOverlay::new();
        let tv = adw::ToolbarView::new();
        let header = adw::HeaderBar::new();
        tv.add_top_bar(&header);

        let mut action_button = None;
        if let Some(act_label) = action {
            header.set_show_start_title_buttons(false);
            header.set_show_end_title_buttons(false);
            let cancel = gtk::Button::with_label("Cancel");
            let d_c = dialog.clone();
            cancel.connect_clicked(move |_| {
                d_c.close();
            });
            header.pack_start(&cancel);

            let btn = gtk::Button::with_label(act_label);
            btn.add_css_class(if destructive {
                "destructive-action"
            } else {
                "suggested-action"
            });
            header.pack_end(&btn);
            dialog.set_default_widget(Some(&btn));
            action_button = Some(btn);
        }

        let page = adw::PreferencesPage::new();
        tv.set_content(Some(&page));
        toasts.set_child(Some(&tv));
        dialog.set_child(Some(&toasts));

        Self {
            ctx,
            dialog,
            toasts,
            header,
            page,
            action_button,
            spinner: Rc::new(RefCell::new(None)),
        }
    }

    pub fn group(&self, title: &str, desc: &str) -> adw::PreferencesGroup {
        let g = adw::PreferencesGroup::new();
        if !title.is_empty() {
            g.set_title(title);
        }
        if !desc.is_empty() {
            g.set_description(Some(desc));
        }
        self.page.add(&g);
        g
    }

    pub fn present(&self, parent: Option<&impl IsA<gtk::Widget>>) {
        self.dialog.present(parent.map(|w| w.upcast_ref::<gtk::Widget>()));
    }

    pub fn close(&self) {
        self.dialog.close();
    }

    pub fn toast(&self, msg: &str) {
        let t = adw::Toast::new(msg);
        t.set_timeout(6);
        self.toasts.add_toast(t);
    }

    pub fn busy(&self, on: bool) {
        if let Some(ref btn) = self.action_button {
            btn.set_sensitive(!on);
        }
        let mut sp_slot = self.spinner.borrow_mut();
        if on && sp_slot.is_none() {
            let sp = adw::Spinner::new();
            self.header.pack_end(&sp);
            *sp_slot = Some(sp);
        } else if !on && let Some(sp) = sp_slot.take() {
            self.header.remove(&sp);
        }
    }
}

pub struct AccountChooser {
    accounts: Vec<AccountRuntime>,
    pub row: adw::ComboRow,
}

impl AccountChooser {
    pub fn new(ctx: &AppContext, group: &adw::PreferencesGroup, preselect_id: Option<i64>) -> Self {
        let all = ctx.core.accounts.list();
        let enabled: Vec<AccountRuntime> = all.iter().filter(|a| a.row.enabled).cloned().collect();
        let accounts = if enabled.is_empty() { all } else { enabled };

        let row = adw::ComboRow::builder().title("Account").build();
        let labels: Vec<String> = accounts.iter().map(|a| a.display_name()).collect();
        let strs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
        row.set_model(Some(&gtk::StringList::new(&strs)));
        if let Some(pid) = preselect_id
            && let Some(pos) = accounts.iter().position(|a| a.row.id == pid)
        {
            row.set_selected(pos as u32);
        }
        row.set_visible(accounts.len() > 1);
        group.add(&row);
        Self { accounts, row }
    }

    pub fn account(&self) -> Option<AccountRuntime> {
        let idx = self.row.selected() as usize;
        self.accounts.get(idx).cloned()
    }
}

// ----------------------------------------------------------------------------- StartChatDialog

pub fn show_start_chat(ctx: Arc<AppContext>, preselect_account_id: Option<i64>, initial_jid: &str) {
    let base = BaseDialog::new(Arc::clone(&ctx), "New chat", Some("Chat"), 480, -1, false);
    let grp = base.group("", "Enter an address like alex@example.org, or pick a contact");
    let chooser = Rc::new(AccountChooser::new(&ctx, &grp, preselect_account_id));

    let addr = adw::EntryRow::builder()
        .title("Address")
        .text(initial_jid)
        .build();
    grp.add(&addr);

    let suggestions = base.group("Contacts", "");
    let rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));

    let open_jid = {
        let b = base.clone();
        let ch = Rc::clone(&chooser);
        move |jid: String| {
            let Some(acc) = ch.account() else {
                b.toast("No account available");
                return;
            };
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            b.ctx.spawn_bg(
                async move {
                    if let Some(sess) = core.sessions.get(acc.row.id)
                        && sess.online()
                        && let Ok(info) = core.disco.info(&sess, Some(&jid), "").await
                        && info.has_identity("conference", None)
                    {
                        return core.muc.join(&sess, &jid, "", "", true).await;
                    }
                    core.chats
                        .get_or_create(acc.row.id, &jid, "chat", "", true, false)
                        .await
                },
                move |res| {
                    b_c.busy(false);
                    match res {
                        Ok(chat) => {
                            b_c.close();
                            b_c.ctx.open_chat(chat.row.id, None);
                        }
                        Err(e) => b_c.toast(&e.to_string()),
                    }
                },
            );
        }
    };

    let suggest = {
        let ctx_s = Arc::clone(&ctx);
        let ch = Rc::clone(&chooser);
        let addr_s = addr.clone();
        let sug_grp = suggestions.clone();
        let rows_rc = Rc::clone(&rows);
        let open_fn = open_jid.clone();
        move || {
            for r in rows_rc.borrow_mut().drain(..) {
                sug_grp.remove(&r);
            }
            let text = addr_s.text().trim().to_lowercase();
            let Some(acc) = ch.account() else {
                sug_grp.set_visible(false);
                return;
            };
            let mut items: Vec<_> = ctx_s
                .core
                .roster
                .contacts
                .for_account(acc.row.id)
                .into_iter()
                .filter(|c| c.row.in_roster)
                .collect();
            if !text.is_empty() {
                items.retain(|c| {
                    c.display_name.to_lowercase().contains(&text)
                        || c.row.jid.to_lowercase().contains(&text)
                });
            }
            items.sort_by(|a, b| {
                (a.show == "offline")
                    .cmp(&(b.show == "offline"))
                    .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
            });
            for c in items.into_iter().take(8) {
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(&c.display_name))
                    .subtitle(widgets::escape(&c.row.jid))
                    .activatable(true)
                    .build();
                let av = Avatar::new(32, &c.display_name, &c.avatar, Some(&c.show));
                av.widget().set_valign(gtk::Align::Center);
                row.add_prefix(av.widget());
                let open_c = open_fn.clone();
                let jid_c = c.row.jid.clone();
                row.connect_activated(move |_| open_c(jid_c.clone()));
                sug_grp.add(&row);
                rows_rc.borrow_mut().push(row.upcast());
            }
            sug_grp.set_visible(!rows_rc.borrow().is_empty());
        }
    };

    let s1 = suggest.clone();
    chooser.row.connect_selected_notify(move |_| s1());
    let s2 = suggest.clone();
    addr.connect_changed(move |_| s2());
    suggest();

    let submit = {
        let b = base.clone();
        let a = addr.clone();
        let o = open_jid.clone();
        move || {
            let jid = a.text().trim().to_string();
            if jid.to_lowercase().starts_with("xmpp:") {
                b.close();
                b.ctx.open_uri(&jid);
                return;
            }
            if !valid_bare_jid(&jid) {
                b.toast(&format!("“{jid}” is not a valid address"));
                return;
            }
            o(bare_jid(&jid));
        }
    };
    let sub1 = submit.clone();
    addr.connect_entry_activated(move |_| sub1());
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| submit());
    }
    base.present(ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- AddContactDialog

pub fn show_add_contact(ctx: Arc<AppContext>, preselect_account_id: Option<i64>, jid: &str, name: &str) {
    let base = BaseDialog::new(Arc::clone(&ctx), "Add contact", Some("Add"), 480, -1, false);
    let grp = base.group("", "They get a request to share their status with you");
    let chooser = Rc::new(AccountChooser::new(&ctx, &grp, preselect_account_id));

    let addr = adw::EntryRow::builder().title("Address").text(jid).build();
    grp.add(&addr);
    let name_row = adw::EntryRow::builder()
        .title("Name (optional)")
        .text(name)
        .build();
    grp.add(&name_row);
    let msg_row = adw::EntryRow::builder().title("Message (optional)").build();
    grp.add(&msg_row);

    let b = base.clone();
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            let jid_str = bare_jid(addr.text().trim());
            if !valid_bare_jid(&jid_str) {
                b.toast(&format!("“{jid_str}” is not a valid address"));
                return;
            }
            let Some(acc) = chooser.account() else {
                b.toast("No account available");
                return;
            };
            let cname = name_row.text().trim().to_string();
            let cmsg = msg_row.text().to_string();
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            let j_c = jid_str.clone();
            b.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(acc.row.id)
                        .filter(|s| s.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected(format!(
                                "{} is not connected",
                                acc.row.jid
                            ))
                        })?;
                    core.roster
                        .add_contact(&sess, &j_c, &cname, &[], true, &cmsg)
                        .await?;
                    core.chats
                        .get_or_create(acc.row.id, &j_c, "chat", "", true, false)
                        .await
                },
                move |res| {
                    b_c.busy(false);
                    match res {
                        Ok(chat) => {
                            b_c.close();
                            b_c.ctx.open_chat(chat.row.id, None);
                            b_c.ctx.toast(&format!("Request sent to {jid_str}"));
                        }
                        Err(e) => b_c.toast(&e.to_string()),
                    }
                },
            );
        });
    }
    base.present(ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- JoinGroupDialog

pub fn show_join_group(
    ctx: Arc<AppContext>,
    preselect_account_id: Option<i64>,
    address: &str,
    password: &str,
) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Join group or channel",
        Some("Join"),
        480,
        560,
        false,
    );
    let grp = base.group("", "Enter a group's address, or search public channels");
    let chooser = Rc::new(AccountChooser::new(&ctx, &grp, preselect_account_id));

    let addr = adw::EntryRow::builder()
        .title("Address or search words")
        .text(address)
        .build();
    let search_btn = gtk::Button::builder()
        .icon_name("system-search-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Search public channels")
        .build();
    search_btn.add_css_class("flat");
    addr.add_suffix(&search_btn);
    grp.add(&addr);

    let default_nick = chooser
        .account()
        .map(|a| {
            if a.nickname.is_empty() {
                ward_storage::util::localpart(&a.row.jid).to_string()
            } else {
                a.nickname
            }
        })
        .unwrap_or_default();
    let nick_row = adw::EntryRow::builder()
        .title("Your nickname")
        .text(&default_nick)
        .build();
    grp.add(&nick_row);

    let pw_row = adw::PasswordEntryRow::builder()
        .title("Password (if the group has one)")
        .text(password)
        .build();
    grp.add(&pw_row);

    let results_grp = base.group("Public channels", "");
    results_grp.set_visible(false);
    let res_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));

    let do_join = {
        let b = base.clone();
        let ch = Rc::clone(&chooser);
        let a_r = addr.clone();
        let n_r = nick_row.clone();
        let p_r = pw_row.clone();
        move |override_jid: Option<String>| {
            let mut jid = override_jid.unwrap_or_else(|| a_r.text().trim().to_string());
            if jid.to_lowercase().starts_with("xmpp:")
                && let Some(u) = xmpp_uri::parse_xmpp(&jid)
            {
                jid = u.jid;
            }
            let bare = bare_jid(&jid);
            let Some(acc) = ch.account() else {
                b.toast("No account available");
                return;
            };
            let nick = n_r.text().trim().to_string();
            let pw = p_r.text().to_string();
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            b.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(acc.row.id)
                        .filter(|s| s.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected(format!(
                                "{} is not connected",
                                acc.row.jid
                            ))
                        })?;
                    core.muc.join(&sess, &bare, &nick, &pw, true).await
                },
                move |res| {
                    b_c.busy(false);
                    match res {
                        Ok(chat) => {
                            b_c.close();
                            b_c.ctx.open_chat(chat.row.id, None);
                        }
                        Err(e) => b_c.toast(&e.to_string()),
                    }
                },
            );
        }
    };

    let do_search = {
        let b = base.clone();
        let ch = Rc::clone(&chooser);
        let a_r = addr.clone();
        let rg = results_grp.clone();
        let rr = Rc::clone(&res_rows);
        let join_cb = do_join.clone();
        move || {
            let q = a_r.text().trim().to_string();
            if q.is_empty() {
                return;
            }
            let Some(acc) = ch.account() else {
                return;
            };
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            let rg_c = rg.clone();
            let rr_c = Rc::clone(&rr);
            let a_rc = a_r.clone();
            let j_cb = join_cb.clone();
            b.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(acc.row.id)
                        .filter(|s| s.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    let svc = ward_core::disco::DiscoService::channel_search_service(&sess)
                        .unwrap_or_else(|| "search.jabber.network".to_string());
                    core.muc.search_channels(&sess, &svc, &q).await
                },
                move |res| {
                    b_c.busy(false);
                    for r in rr_c.borrow_mut().drain(..) {
                        rg_c.remove(&r);
                    }
                    match res {
                        Ok(items) => {
                            if items.is_empty() {
                                let row = adw::ActionRow::builder()
                                    .title("No channels found")
                                    .build();
                                rg_c.add(&row);
                                rr_c.borrow_mut().push(row.upcast());
                            } else {
                                for it in items.into_iter().take(30) {
                                    let sub = if it.users > 0 {
                                        format!("{} · {}", it.jid, it.users)
                                    } else {
                                        it.jid.clone()
                                    };
                                    let row = adw::ActionRow::builder()
                                        .title(widgets::escape(if it.name.is_empty() {
                                            &it.jid
                                        } else {
                                            &it.name
                                        }))
                                        .subtitle(widgets::escape(&sub))
                                        .activatable(true)
                                        .build();
                                    if !it.description.is_empty() {
                                        row.set_tooltip_text(Some(&it.description));
                                    }
                                    let a2 = a_rc.clone();
                                    let j2 = j_cb.clone();
                                    let jid_s = it.jid.clone();
                                    row.connect_activated(move |_| {
                                        a2.set_text(&jid_s);
                                        j2(Some(jid_s.clone()));
                                    });
                                    rg_c.add(&row);
                                    rr_c.borrow_mut().push(row.upcast());
                                }
                            }
                            rg_c.set_visible(true);
                        }
                        Err(e) => b_c.toast(&e.to_string()),
                    }
                },
            );
        }
    };

    let ds1 = do_search.clone();
    search_btn.connect_clicked(move |_| ds1());

    let submit = {
        let a_r = addr.clone();
        let dj = do_join.clone();
        let ds = do_search.clone();
        move || {
            let txt = a_r.text().trim().to_string();
            if !valid_bare_jid(&bare_jid(&txt)) || !txt.contains('@') {
                ds();
            } else {
                dj(None);
            }
        }
    };
    let sub1 = submit.clone();
    addr.connect_entry_activated(move |_| sub1());
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| submit());
    }
    base.present(ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- NewGroupDialog

pub fn show_new_group(ctx: Arc<AppContext>, preselect_account_id: Option<i64>) {
    let base = BaseDialog::new(Arc::clone(&ctx), "New group", Some("Create"), 480, 560, false);
    let grp = base.group("", "");
    let chooser = Rc::new(AccountChooser::new(&ctx, &grp, preselect_account_id));

    let name_row = adw::EntryRow::builder().title("Name").build();
    grp.add(&name_row);

    let kind_row = adw::ComboRow::builder().title("Kind").build();
    kind_row.set_model(Some(&gtk::StringList::new(&["Private group", "Public channel"])));
    grp.add(&kind_row);

    let desc_row = adw::EntryRow::builder()
        .title("Description (optional)")
        .build();
    grp.add(&desc_row);

    let invitees: Rc<RefCell<HashSet<String>>> = Rc::new(RefCell::new(HashSet::new()));
    let invitees_row = adw::ActionRow::builder()
        .title("Invite contacts")
        .subtitle("Choose contacts to invite")
        .activatable(true)
        .build();
    invitees_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    grp.add(&invitees_row);

    let adv = base.group("Advanced", "");
    let addr_row = adw::EntryRow::builder()
        .title("Address (optional)")
        .build();
    adv.add(&addr_row);

    let update_kind = {
        let k = kind_row.clone();
        move || {
            if k.selected() == 0 {
                k.set_subtitle("Only invited members; messages can be end-to-end encrypted");
            } else {
                k.set_subtitle("Anyone can find and join; not encrypted");
            }
        }
    };
    update_kind();
    let uk = update_kind.clone();
    kind_row.connect_selected_notify(move |_| uk());

    let ctx_i = Arc::clone(&ctx);
    let ch_i = Rc::clone(&chooser);
    let inv_set = Rc::clone(&invitees);
    let inv_r = invitees_row.clone();
    let dlg_w = base.dialog.downgrade();
    invitees_row.connect_activated(move |_| {
        let Some(acc) = ch_i.account() else {
            return;
        };
        let parent = dlg_w.upgrade();
        let inv_set2 = Rc::clone(&inv_set);
        let inv_r2 = inv_r.clone();
        let ctx2 = Arc::clone(&ctx_i);
        show_contact_picker(
            Arc::clone(&ctx_i),
            acc.row.id,
            &inv_set.borrow(),
            parent.as_ref().map(|d| d.upcast_ref::<gtk::Widget>()),
            move |picked| {
                *inv_set2.borrow_mut() = picked.clone();
                if picked.is_empty() {
                    inv_r2.set_subtitle("Choose contacts to invite");
                } else {
                    let mut names: Vec<String> = picked
                        .iter()
                        .map(|j| {
                            ctx2.core
                                .roster
                                .contacts
                                .get(acc.row.id, j)
                                .map(|c| c.display_name)
                                .unwrap_or_else(|| j.clone())
                        })
                        .collect();
                    names.sort();
                    let sub = if names.len() <= 3 {
                        names.join(", ")
                    } else {
                        format!("{} and {} more", names[..2].join(", "), names.len() - 2)
                    };
                    inv_r2.set_subtitle(&sub);
                }
            },
        );
    });

    let b = base.clone();
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            let name = name_row.text().trim().to_string();
            if name.is_empty() {
                b.toast("Give the group a name");
                return;
            }
            let Some(acc) = chooser.account() else {
                b.toast("No account available");
                return;
            };
            let preset = if kind_row.selected() == 0 {
                "private"
            } else {
                "public"
            };
            let desc = desc_row.text().trim().to_string();
            let custom_addr = addr_row.text().trim().to_string();
            let inv_list: Vec<String> = invitees.borrow().iter().cloned().collect();
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            b.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(acc.row.id)
                        .filter(|s| s.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    let muc_svc = ward_core::disco::DiscoService::muc_service(&sess)
                        .unwrap_or_else(|| format!("conference.{}", sess.domain()));
                    let room_jid = if !custom_addr.is_empty() {
                        bare_jid(&custom_addr)
                    } else {
                        let slug: String = name
                            .to_lowercase()
                            .chars()
                            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                            .collect();
                        let slug = slug.trim_matches('-');
                        let rnd = ward_core::util::random_hex(3);
                        let local = if slug.is_empty() {
                            rnd
                        } else {
                            format!("{slug}-{rnd}")
                        };
                        format!("{local}@{muc_svc}")
                    };
                    let chat = core
                        .muc
                        .create_room(&sess, &room_jid, &name, preset, "")
                        .await?;
                    if !desc.is_empty() {
                        let _ = core
                            .muc
                            .configure_room(
                                &sess,
                                &room_jid,
                                &[("muc#roomconfig_roomdesc", vec![desc])],
                            )
                            .await;
                    }
                    for jid in inv_list {
                        let _ = core
                            .muc
                            .invite(&sess, &room_jid, &jid, "", preset == "private")
                            .await;
                    }
                    Ok::<ward_core::ChatRuntime, ward_core::CoreError>(chat)
                },
                move |res| {
                    b_c.busy(false);
                    match res {
                        Ok(chat) => {
                            b_c.close();
                            b_c.ctx.open_chat(chat.row.id, None);
                        }
                        Err(e) => b_c.toast(&e.to_string()),
                    }
                },
            );
        });
    }
    base.present(ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- InviteDialog

pub fn show_invite_dialog(ctx: Arc<AppContext>, chat_id: i64) {
    let Some(chat) = ctx.core.chats.get(chat_id) else {
        return;
    };
    let title_name = if chat.row.name.is_empty() {
        &chat.row.jid
    } else {
        &chat.row.name
    };
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        &format!("Invite to {title_name}"),
        Some("Invite"),
        480,
        -1,
        false,
    );
    let grp = base.group("", "");
    let addr = adw::EntryRow::builder().title("Address").build();
    grp.add(&addr);
    let reason = adw::EntryRow::builder()
        .title("Message (optional)")
        .build();
    grp.add(&reason);

    let cgrp = base.group("Contacts", "");
    let mut contacts: Vec<_> = ctx
        .core
        .roster
        .contacts
        .for_account(chat.row.account_id)
        .into_iter()
        .filter(|c| c.row.in_roster)
        .collect();
    contacts.sort_by(|a, b| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()));
    for c in contacts.into_iter().take(30) {
        let row = adw::ActionRow::builder()
            .title(widgets::escape(&c.display_name))
            .subtitle(&c.row.jid)
            .activatable(true)
            .build();
        let av = Avatar::new(32, &c.display_name, &c.avatar, Some(&c.show));
        av.widget().set_valign(gtk::Align::Center);
        row.add_prefix(av.widget());
        let a_c = addr.clone();
        let j_c = c.row.jid.clone();
        row.connect_activated(move |_| a_c.set_text(&j_c));
        cgrp.add(&row);
    }

    let lgrp = base.group("Link", "");
    let link = ward_core::muc::MucService::room_address(&chat.row.jid);
    let lrow = adw::ActionRow::builder()
        .title(&link)
        .subtitle("Anyone with this link can ask to join")
        .subtitle_selectable(true)
        .build();
    let copy_btn = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .valign(gtk::Align::Center)
        .build();
    copy_btn.add_css_class("flat");
    let l_c = link.clone();
    let b_c = base.clone();
    copy_btn.connect_clicked(move |btn| {
        widgets::copy_text(btn, Some(&b_c.ctx), &l_c, Some("Copied"));
    });
    lrow.add_suffix(&copy_btn);
    lgrp.add(&lrow);

    let b = base.clone();
    let room_jid = chat.row.jid.clone();
    let aid = chat.row.account_id;
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            let jid = bare_jid(addr.text().trim());
            if !valid_bare_jid(&jid) {
                b.toast(&format!("“{jid}” is not a valid address"));
                return;
            }
            let r_txt = reason.text().to_string();
            let r_jid = room_jid.clone();
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            let j_c = jid.clone();
            b.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(aid)
                        .filter(|s| s.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    core.muc.invite(&sess, &r_jid, &j_c, &r_txt, false).await
                },
                move |res| {
                    b_c.busy(false);
                    match res {
                        Ok(()) => {
                            b_c.close();
                            b_c.ctx.toast(&format!("Invited {jid}"));
                        }
                        Err(e) => b_c.toast(&e.to_string()),
                    }
                },
            );
        });
    }
    base.present(ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- InvitationDialog

pub fn show_invitation_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    room: &str,
    from: &str,
    reason: &str,
    password: &str,
) {
    let base = BaseDialog::new(Arc::clone(&ctx), "Invitation", Some("Join"), 460, -1, false);
    let who = ctx
        .core
        .roster
        .contacts
        .get(account_id, from)
        .map(|c| c.display_name)
        .unwrap_or_else(|| from.to_string());
    let grp = base.group("", &format!("{who} invites you to the group {room}"));
    if !reason.is_empty() {
        grp.add(
            &adw::ActionRow::builder()
                .title(widgets::escape(reason))
                .subtitle("Message")
                .build(),
        );
    }

    let b = base.clone();
    let rm = room.to_string();
    let pw = password.to_string();
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let rm_c = rm.clone();
            let pw_c = pw.clone();
            let b_c = b.clone();
            b.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(account_id)
                        .filter(|s| s.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    core.muc.join(&sess, &rm_c, "", &pw_c, true).await
                },
                move |res| {
                    b_c.busy(false);
                    match res {
                        Ok(chat) => {
                            b_c.close();
                            b_c.ctx.open_chat(chat.row.id, None);
                        }
                        Err(e) => b_c.toast(&e.to_string()),
                    }
                },
            );
        });
    }
    base.present(ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- Pickers & Forward

pub fn show_contact_picker(
    ctx: Arc<AppContext>,
    account_id: i64,
    initial: &HashSet<String>,
    parent: Option<&gtk::Widget>,
    on_done: impl FnOnce(HashSet<String>) + 'static,
) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Invite contacts",
        Some("Done"),
        480,
        560,
        false,
    );
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search contacts")
        .build();
    let sgrp = base.group("", "");
    sgrp.add(&search);
    let list_grp = base.group("", "");

    let selected = Rc::new(RefCell::new(initial.clone()));
    let rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));

    let fill = {
        let ctx_f = Arc::clone(&ctx);
        let lg = list_grp.clone();
        let rows_rc = Rc::clone(&rows);
        let sel_rc = Rc::clone(&selected);
        let se = search.clone();
        move || {
            for r in rows_rc.borrow_mut().drain(..) {
                lg.remove(&r);
            }
            let text = se.text().trim().to_lowercase();
            let mut contacts: Vec<_> = ctx_f
                .core
                .roster
                .contacts
                .for_account(account_id)
                .into_iter()
                .filter(|c| c.row.in_roster)
                .collect();
            if !text.is_empty() {
                contacts.retain(|c| {
                    c.display_name.to_lowercase().contains(&text)
                        || c.row.jid.to_lowercase().contains(&text)
                });
            }
            contacts.sort_by(|a, b| {
                (a.show == "offline")
                    .cmp(&(b.show == "offline"))
                    .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
            });
            if contacts.is_empty() {
                let row = adw::ActionRow::builder().title("No contacts found").build();
                lg.add(&row);
                rows_rc.borrow_mut().push(row.upcast());
                return;
            }
            for c in contacts {
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(&c.display_name))
                    .subtitle(&c.row.jid)
                    .activatable(true)
                    .build();
                let av = Avatar::new(32, &c.display_name, &c.avatar, Some(&c.show));
                av.widget().set_valign(gtk::Align::Center);
                row.add_prefix(av.widget());
                let check = gtk::CheckButton::builder()
                    .active(sel_rc.borrow().contains(&c.row.jid))
                    .valign(gtk::Align::Center)
                    .build();
                let s_c = Rc::clone(&sel_rc);
                let jid_c = c.row.jid.clone();
                check.connect_toggled(move |b| {
                    if b.is_active() {
                        s_c.borrow_mut().insert(jid_c.clone());
                    } else {
                        s_c.borrow_mut().remove(&jid_c);
                    }
                });
                let chk_c = check.clone();
                row.connect_activated(move |_| chk_c.set_active(!chk_c.is_active()));
                row.add_suffix(&check);
                lg.add(&row);
                rows_rc.borrow_mut().push(row.upcast());
            }
        }
    };

    let f1 = fill.clone();
    search.connect_search_changed(move |_| f1());
    fill();

    let cb_cell = Rc::new(RefCell::new(Some(on_done)));
    let b = base.clone();
    let sel_done = Rc::clone(&selected);
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            if let Some(cb) = cb_cell.borrow_mut().take() {
                cb(sel_done.borrow().clone());
            }
            b.close();
        });
    }
    base.present(parent);
}

pub fn show_account_picker(
    ctx: Arc<AppContext>,
    parent: Option<&gtk::Widget>,
    on_pick: impl Fn(AccountRuntime) + 'static,
) {
    let base = BaseDialog::new(Arc::clone(&ctx), "Choose an account", None, 440, -1, false);
    let grp = base.group("", "");
    let cb = Rc::new(on_pick);
    for acc in ctx.core.accounts.list() {
        let row = adw::ActionRow::builder()
            .title(widgets::escape(&acc.display_name()))
            .subtitle(&acc.row.jid)
            .activatable(true)
            .build();
        let av = Avatar::new(32, &acc.display_name(), &acc.avatar, None);
        av.widget().set_valign(gtk::Align::Center);
        row.add_prefix(av.widget());
        let b = base.clone();
        let cb_c = Rc::clone(&cb);
        let a_c = acc.clone();
        row.connect_activated(move |_| {
            b.close();
            cb_c(a_c.clone());
        });
        grp.add(&row);
    }
    base.present(parent);
}

pub fn show_forward_dialog(ctx: Arc<AppContext>, from_chat_id: i64, msg_id: i64) {
    let Some(msg) = ctx.core.chats.get_cached_message(from_chat_id, msg_id) else {
        ctx.toast("Message not found");
        return;
    };
    let base = BaseDialog::new(Arc::clone(&ctx), "Forward message", None, 460, 520, false);
    let search = gtk::SearchEntry::builder().placeholder_text("Search").build();
    let sg = base.group("", "");
    sg.add(&search);
    let lg = base.group("", "");
    let rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));

    let fill = {
        let b = base.clone();
        let se = search.clone();
        let lg_c = lg.clone();
        let rows_rc = Rc::clone(&rows);
        let msg_c = msg.clone();
        move || {
            for r in rows_rc.borrow_mut().drain(..) {
                lg_c.remove(&r);
            }
            let text = se.text().trim().to_lowercase();
            let mut chats: Vec<_> = b
                .ctx
                .core
                .chats
                .list()
                .into_iter()
                .filter(|c| c.row.open && !c.row.is_request)
                .collect();
            if !text.is_empty() {
                chats.retain(|c| {
                    c.row.name.to_lowercase().contains(&text)
                        || c.row.jid.to_lowercase().contains(&text)
                });
            }
            chats.sort_by(|a, b| b.row.last_activity.cmp(&a.row.last_activity));
            for c in chats.into_iter().take(40) {
                let title = if c.row.name.is_empty() {
                    &c.row.jid
                } else {
                    &c.row.name
                };
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(title))
                    .subtitle(&c.row.jid)
                    .activatable(true)
                    .build();
                let av = Avatar::new(32, title, &c.avatar, None);
                av.widget().set_valign(gtk::Align::Center);
                row.add_prefix(av.widget());
                let b2 = b.clone();
                let target_cid = c.row.id;
                let mv = msg_c.clone();
                row.connect_activated(move |_| {
                    b2.close();
                    let core = Arc::clone(&b2.ctx.core);
                    let ctx2 = Arc::clone(&b2.ctx);
                    let body = mv.row.body.clone();
                    let paths: Vec<std::path::PathBuf> = mv
                        .attachments
                        .iter()
                        .filter(|a| !a.local_path.is_empty())
                        .map(|a| std::path::PathBuf::from(&a.local_path))
                        .collect();
                    ctx2.clone().spawn_bg_res(
                        async move {
                            let chat = core
                                .chats
                                .get(target_cid)
                                .ok_or_else(|| ward_core::CoreError::Other("Chat not found".into()))?;
                            if !paths.is_empty() {
                                for p in &paths {
                                    if p.is_file() {
                                        let _ = core
                                            .files
                                            .send_file(&chat, p, &body, false)
                                            .await?;
                                    }
                                }
                                Ok(())
                            } else {
                                core.messaging
                                    .send_text(&chat, &body, None, false)
                                    .await
                                    .map(|_| ())
                            }
                        },
                        move |_| {
                            ctx2.open_chat(target_cid, None);
                            ctx2.toast("Message forwarded");
                        },
                    );
                });
                lg_c.add(&row);
                rows_rc.borrow_mut().push(row.upcast());
            }
        }
    };

    let f1 = fill.clone();
    search.connect_search_changed(move |_| f1());
    fill();
    base.present(ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- QuickSwitcher

pub fn show_quick_switcher(ctx: Arc<AppContext>) {
    let dialog = adw::Dialog::builder()
        .title("Go to")
        .content_width(460)
        .content_height(460)
        .build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());

    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
    box_.set_margin_start(12);
    box_.set_margin_end(12);
    box_.set_margin_top(12);
    box_.set_margin_bottom(12);

    let entry = gtk::SearchEntry::builder()
        .placeholder_text("Chats and contacts")
        .build();
    box_.append(&entry);

    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    let sc = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&list)
        .build();
    box_.append(&sc);
    tv.set_content(Some(&box_));
    dialog.set_child(Some(&tv));

    #[derive(Clone)]
    enum Target {
        Chat(i64),
        Contact(i64, String),
    }

    let targets: Rc<RefCell<Vec<Target>>> = Rc::new(RefCell::new(Vec::new()));

    let fill = {
        let ctx_f = Arc::clone(&ctx);
        let lb = list.clone();
        let e = entry.clone();
        let tg = Rc::clone(&targets);
        move || {
            widgets::clear_listbox(&lb);
            tg.borrow_mut().clear();
            let text = e.text().trim().to_lowercase();
            let mut seen: HashSet<(i64, String)> = HashSet::new();

            let mut chats = ctx_f.core.chats.list();
            chats.sort_by(|a, b| {
                b.row
                    .pinned
                    .cmp(&a.row.pinned)
                    .then_with(|| b.row.last_activity.cmp(&a.row.last_activity))
            });
            for c in chats {
                if c.row.is_request {
                    continue;
                }
                seen.insert((c.row.account_id, c.row.jid.clone()));
                let name = if c.row.name.is_empty() {
                    c.row.jid.clone()
                } else {
                    c.row.name.clone()
                };
                if !text.is_empty()
                    && !name.to_lowercase().contains(&text)
                    && !c.row.jid.to_lowercase().contains(&text)
                {
                    continue;
                }
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(&name))
                    .subtitle(&c.row.jid)
                    .activatable(true)
                    .build();
                let av = Avatar::new(32, &name, &c.avatar, None);
                av.widget().set_valign(gtk::Align::Center);
                row.add_prefix(av.widget());
                lb.append(&row);
                tg.borrow_mut().push(Target::Chat(c.row.id));
                if tg.borrow().len() >= 30 {
                    break;
                }
            }

            if tg.borrow().len() < 30 {
                for c in ctx_f.core.roster.contacts.all() {
                    if !c.row.in_roster || seen.contains(&(c.row.account_id, c.row.jid.clone())) {
                        continue;
                    }
                    if !text.is_empty()
                        && !c.display_name.to_lowercase().contains(&text)
                        && !c.row.jid.to_lowercase().contains(&text)
                    {
                        continue;
                    }
                    let row = adw::ActionRow::builder()
                        .title(widgets::escape(&c.display_name))
                        .subtitle(&c.row.jid)
                        .activatable(true)
                        .build();
                    let av = Avatar::new(32, &c.display_name, &c.avatar, None);
                    av.widget().set_valign(gtk::Align::Center);
                    row.add_prefix(av.widget());
                    lb.append(&row);
                    tg.borrow_mut()
                        .push(Target::Contact(c.row.account_id, c.row.jid.clone()));
                    if tg.borrow().len() >= 30 {
                        break;
                    }
                }
            }

            if let Some(first) = lb.row_at_index(0) {
                lb.select_row(Some(&first));
            }
        }
    };

    let f1 = fill.clone();
    entry.connect_search_changed(move |_| f1());
    fill();

    let activate_row = {
        let ctx_a = Arc::clone(&ctx);
        let dlg = dialog.clone();
        let tg = Rc::clone(&targets);
        move |row: Option<gtk::ListBoxRow>| {
            let Some(r) = row else {
                return;
            };
            let idx = r.index() as usize;
            let Some(t) = tg.borrow().get(idx).cloned() else {
                return;
            };
            dlg.close();
            match t {
                Target::Chat(cid) => ctx_a.open_chat(cid, None),
                Target::Contact(aid, jid) => {
                    let core = Arc::clone(&ctx_a.core);
                    let ctx2 = Arc::clone(&ctx_a);
                    ctx_a.spawn_bg_res(
                        async move { core.chats.get_or_create(aid, &jid, "chat", "", true, false).await },
                        move |chat| ctx2.open_chat(chat.row.id, None),
                    );
                }
            }
        }
    };

    let act1 = activate_row.clone();
    list.connect_row_activated(move |_, row| act1(Some(row.clone())));

    let act2 = activate_row.clone();
    let lb2 = list.clone();
    entry.connect_activate(move |_| act2(lb2.selected_row()));

    let keys = gtk::EventControllerKey::new();
    let lb3 = list.clone();
    keys.connect_key_pressed(move |_, kv, _, _| {
        if kv == gdk::Key::Down || kv == gdk::Key::Up {
            let cur = lb3.selected_row().map(|r| r.index()).unwrap_or(-1);
            let next_i = (cur + if kv == gdk::Key::Down { 1 } else { -1 }).max(0);
            if let Some(nxt) = lb3.row_at_index(next_i) {
                lb3.select_row(Some(&nxt));
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    entry.add_controller(keys);

    dialog.present(ctx.window().as_ref());
    entry.grab_focus();
}

// ----------------------------------------------------------------------------- MessageDetails

pub fn show_message_details(ctx: Arc<AppContext>, chat_id: i64, msg_id: i64) {
    let Some(m) = ctx.core.chats.get_cached_message(chat_id, msg_id) else {
        ctx.toast("Message details unavailable");
        return;
    };
    let base = BaseDialog::new(Arc::clone(&ctx), "Message details", None, 480, 560, false);
    let grp = base.group("", "");

    let add_prop = |g: &adw::PreferencesGroup, title: &str, val: &str, copy: bool| {
        if val.is_empty() {
            return;
        }
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(widgets::escape(val))
            .build();
        row.add_css_class("property");
        if copy {
            let b = gtk::Button::builder()
                .icon_name("edit-copy-symbolic")
                .valign(gtk::Align::Center)
                .build();
            b.add_css_class("flat");
            let v = val.to_string();
            let c_c = Arc::clone(&ctx);
            b.connect_clicked(move |btn| widgets::copy_text(btn, Some(&c_c), &v, Some("Copied")));
            row.add_suffix(&b);
        }
        g.add(&row);
    };

    let outgoing = m.row.direction == 1;
    let time_str = widgets::clock(m.row.timestamp, &ctx.core.settings, Some(true));
    add_prop(&grp, if outgoing { "Sent" } else { "Received" }, &time_str, false);
    add_prop(
        &grp,
        "From",
        if m.row.sender_jid.is_empty() {
            &m.row.sender
        } else {
            &m.row.sender_jid
        },
        false,
    );
    let enc = match m.row.encryption.as_str() {
        "pq" => "Ward PQ (PQXDH+SPQR)",
        "omemo2" => "OMEMO 2",
        "omemo" => "OMEMO (legacy)",
        "pgp" => "OpenPGP",
        _ => "Not encrypted",
    };
    add_prop(&grp, "Encryption", enc, false);
    if let Some(dev) = m.row.sender_device {
        add_prop(&grp, "Device", &dev.to_string(), false);
    }
    if !m.row.trust_at_receipt.is_empty() {
        add_prop(&grp, "Device trust", &m.row.trust_at_receipt, false);
    }
    if outgoing {
        let st = match m.row.status {
            message_status::FAILED => "Failed",
            message_status::PENDING => "Sending",
            message_status::SENT => "Sent to the server",
            message_status::DELIVERED => "Delivered",
            message_status::READ => "Read",
            _ => "",
        };
        add_prop(&grp, "Status", st, false);
    }
    add_prop(&grp, "Error", &m.row.error, false);

    let ids = base.group("Identifiers", "");
    if let Some(ref sid) = m.row.stanza_id {
        add_prop(&ids, "Server id", sid, true);
    }
    if let Some(ref oid) = m.row.origin_id {
        add_prop(&ids, "Origin id", oid, true);
    }
    if let Some(ref mid) = m.row.msg_id {
        add_prop(&ids, "Message id", mid, true);
    }

    let receipts_grp = base.group("Receipts", "");
    receipts_grp.set_visible(false);
    let core = Arc::clone(&ctx.core);
    let rg = receipts_grp.clone();
    let ctx_r = Arc::clone(&ctx);
    ctx.spawn_bg(
        async move { core.db.run(move |db| db.list_receipts(msg_id)).await },
        move |res| {
            if let Ok(rows) = res && !rows.is_empty() {
                for r in rows {
                    let mut parts = Vec::new();
                    if let Some(d) = r.delivered_at {
                        parts.push(format!("delivered {}", widgets::clock(d, &ctx_r.core.settings, None)));
                    }
                    if let Some(d) = r.displayed_at {
                        parts.push(format!("read {}", widgets::clock(d, &ctx_r.core.settings, None)));
                    }
                    rg.add(
                        &adw::ActionRow::builder()
                            .title(widgets::escape(&r.recipient))
                            .subtitle(parts.join(", "))
                            .build(),
                    );
                }
                rg.set_visible(true);
            }
        },
    );

    base.present(ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- Password & Cert

pub fn show_password_dialog(ctx: Arc<AppContext>, account_id: i64) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        return;
    };
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Password",
        Some("Connect"),
        440,
        -1,
        false,
    );
    let grp = base.group("", &format!("Enter the password of {}", acc.row.jid));
    let pw_row = adw::PasswordEntryRow::builder().title("Password").build();
    grp.add(&pw_row);
    let remember = adw::SwitchRow::builder()
        .title("Remember")
        .active(acc.option_str("store_password") != "never")
        .build();
    grp.add(&remember);

    let submit: Rc<dyn Fn()> = {
        let b = base.clone();
        let pw_r = pw_row.clone();
        let rem = remember.clone();
        let jid = acc.row.jid.clone();
        let cur_mode = acc.option_str("store_password");
        Rc::new(move || {
            let pw = pw_r.text().to_string();
            if pw.is_empty() {
                return;
            }
            let keep = rem.is_active();
            b.close();
            let core = Arc::clone(&b.ctx.core);
            let ctx2 = Arc::clone(&b.ctx);
            let jid = jid.clone();
            let cur_mode = cur_mode.clone();
            b.ctx.spawn_bg(
                async move {
                    if keep {
                        let mode = SecretMode::from_str_lossy(if cur_mode == "never" {
                            "keyring"
                        } else {
                            &cur_mode
                        });
                        let _ = core.secrets.store(&jid, &pw, mode, "password").await;
                    } else {
                        core.secrets.remember_for_session(&jid, &pw, "password");
                    }
                    core.connect_account(account_id).await
                },
                move |res| {
                    if let Err(e) = res {
                        ctx2.toast(&format!("Could not connect: {e}"));
                    }
                },
            );
        })
    };

    let s1 = Rc::clone(&submit);
    pw_row.connect_entry_activated(move |_| s1());
    if let Some(ref btn) = base.action_button {
        let s2 = Rc::clone(&submit);
        btn.connect_clicked(move |_| s2());
    }
    base.present(ctx.window().as_ref());
    pw_row.grab_focus();
}

pub fn show_certificate_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    host: &str,
    sha256: &str,
    reason: &str,
) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Untrusted certificate",
        Some("Trust and connect"),
        480,
        540,
        true,
    );
    let desc = format!(
        "The server {host} showed a certificate that could not be verified: {reason}.\n\n\
         This happens with self-hosted servers, but it can also mean someone is intercepting your connection. \
         Only continue if you know the fingerprint is right."
    );
    let grp = base.group("", &desc);

    let host_row = adw::ActionRow::builder()
        .title("Server")
        .subtitle(widgets::escape(host))
        .build();
    host_row.add_css_class("property");
    grp.add(&host_row);

    let pretty_fp: String = sha256
        .as_bytes()
        .chunks(2)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join(":");
    let fp_row = adw::ActionRow::builder()
        .title("SHA-256 fingerprint")
        .subtitle(&pretty_fp)
        .subtitle_lines(0)
        .build();
    fp_row.add_css_class("property");
    grp.add(&fp_row);

    let b = base.clone();
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            let core = Arc::clone(&b.ctx.core);
            b.close();
            b.ctx.spawn_bg_res(
                async move {
                    if let Some(sess) = core.sessions.get(account_id) {
                        sess.resolve_cert_problem(true, true).await?;
                    }
                    Ok(())
                },
                |_| {},
            );
        });
    }

    let core_cancel = Arc::clone(&ctx.core);
    let accepted = Rc::new(RefCell::new(false));
    if let Some(ref btn) = base.action_button {
        let acc_c = Rc::clone(&accepted);
        btn.connect_clicked(move |_| *acc_c.borrow_mut() = true);
    }
    base.dialog.connect_closed(move |_| {
        if !*accepted.borrow() {
            let c = Arc::clone(&core_cancel);
            ctx.spawn_detached(async move {
                if let Some(sess) = c.sessions.get(account_id) {
                    let _ = sess.resolve_cert_problem(false, false).await;
                }
            });
        }
    });

    base.present(base.ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- RequestsDialog

pub fn show_requests_dialog(ctx: Arc<AppContext>) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Requests",
        None,
        480,
        520,
        false,
    );
    let grp = base.group(
        "",
        "People who want to share status with you or wrote to you without being a contact",
    );
    let rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));

    let fill = {
        let b = base.clone();
        let g = grp.clone();
        let r_rc = Rc::clone(&rows);
        move || {
            for r in r_rc.borrow_mut().drain(..) {
                g.remove(&r);
            }
            for req in b.ctx.core.requests.list() {
                let sub = if !req.text.is_empty() {
                    req.text.clone()
                } else if req.kind == "subscription" {
                    "Wants to share status with you".to_string()
                } else {
                    "Sent you a message".to_string()
                };
                let row = adw::ActionRow::builder()
                    .title(&req.jid)
                    .subtitle(widgets::escape(&sub))
                    .build();
                let av = Avatar::new(36, &req.jid, "", None);
                av.widget().set_valign(gtk::Align::Center);
                row.add_prefix(av.widget());

                let block = gtk::Button::builder()
                    .icon_name("action-unavailable-symbolic")
                    .valign(gtk::Align::Center)
                    .tooltip_text("Block")
                    .build();
                block.add_css_class("flat");
                let b1 = b.clone();
                let aid1 = req.account_id;
                let jid1 = req.jid.clone();
                block.connect_clicked(move |_| {
                    let core = Arc::clone(&b1.ctx.core);
                    let j = jid1.clone();
                    let b_c = b1.clone();
                    b1.ctx.spawn_bg(
                        async move { core.decline_request(aid1, &j, true).await },
                        move |res| {
                            if let Err(e) = res {
                                b_c.toast(&e.to_string());
                            }
                        },
                    );
                });
                row.add_suffix(&block);

                let decline = gtk::Button::builder()
                    .icon_name("window-close-symbolic")
                    .valign(gtk::Align::Center)
                    .tooltip_text("Decline")
                    .build();
                decline.add_css_class("flat");
                let b2 = b.clone();
                let aid2 = req.account_id;
                let jid2 = req.jid.clone();
                decline.connect_clicked(move |_| {
                    let core = Arc::clone(&b2.ctx.core);
                    let j = jid2.clone();
                    let b_c = b2.clone();
                    b2.ctx.spawn_bg(
                        async move { core.decline_request(aid2, &j, false).await },
                        move |res| {
                            if let Err(e) = res {
                                b_c.toast(&e.to_string());
                            }
                        },
                    );
                });
                row.add_suffix(&decline);

                let accept = gtk::Button::builder()
                    .icon_name("object-select-symbolic")
                    .valign(gtk::Align::Center)
                    .tooltip_text("Accept")
                    .build();
                accept.add_css_class("suggested-action");
                accept.add_css_class("circular");
                let b3 = b.clone();
                let aid3 = req.account_id;
                let jid3 = req.jid.clone();
                accept.connect_clicked(move |_| {
                    let core = Arc::clone(&b3.ctx.core);
                    let j = jid3.clone();
                    let b_c = b3.clone();
                    b3.ctx.spawn_bg(
                        async move { core.accept_request(aid3, &j).await },
                        move |res| {
                            if let Err(e) = res {
                                b_c.toast(&e.to_string());
                            }
                        },
                    );
                });
                row.add_suffix(&accept);

                g.add(&row);
                r_rc.borrow_mut().push(row.upcast());
            }
            if r_rc.borrow().is_empty() {
                let row = adw::ActionRow::builder().title("No requests").build();
                g.add(&row);
                r_rc.borrow_mut().push(row.upcast());
            }
        }
    };

    fill();
    let f_ev = fill.clone();
    let dlg_weak = base.dialog.downgrade();
    crate::runtime::subscribe_events(&ctx.rt, ctx.core.subscribe(), move |ev| {
        if dlg_weak.upgrade().is_none() {
            return glib::ControlFlow::Break;
        }
        if matches!(ev, CoreEvent::RequestsChanged) {
            f_ev();
        }
        glib::ControlFlow::Continue
    });

    base.present(ctx.window().as_ref());
}

// ----------------------------------------------------------------------------- ProfileDialog

pub fn show_profile_dialog(ctx: Arc<AppContext>, account_id: i64) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        return;
    };
    let base = BaseDialog::new(Arc::clone(&ctx), "Profile", None, 480, 640, false);

    let top = gtk::Box::new(gtk::Orientation::Vertical, 8);
    top.set_halign(gtk::Align::Center);
    let av = Avatar::new(96, &acc.display_name(), &acc.avatar, None);
    av.widget().set_halign(gtk::Align::Center);
    top.append(av.widget());

    let change_btn = gtk::Button::with_label("Change picture…");
    change_btn.add_css_class("pill");
    let b_av = base.clone();
    let av_c = av.clone();
    change_btn.connect_clicked(move |_| {
        let fd = gtk::FileDialog::builder().title("Choose a picture").build();
        let f = gtk::FileFilter::new();
        f.set_name(Some("Images"));
        f.add_mime_type("image/*");
        let store = gio::ListStore::new::<gtk::FileFilter>();
        store.append(&f);
        fd.set_filters(Some(&store));

        let b2 = b_av.clone();
        let av2 = av_c.clone();
        let win = b_av.ctx.window();
        fd.open(win.as_ref(), None::<&gio::Cancellable>, move |res| {
            if let Ok(file) = res
                && let Some(path) = file.path()
            {
                let core = Arc::clone(&b2.ctx.core);
                let b3 = b2.clone();
                let av3 = av2.clone();
                b2.ctx.spawn_bg(
                    async move {
                        let img = image::open(&path)
                            .map_err(|e| ward_core::CoreError::Other(e.to_string()))?;
                        let thumb = img.thumbnail(256, 256);
                        let mut png = std::io::Cursor::new(Vec::new());
                        thumb
                            .write_to(&mut png, image::ImageFormat::Png)
                            .map_err(|e| ward_core::CoreError::Other(e.to_string()))?;
                        let sess = core
                            .sessions
                            .get(account_id)
                            .filter(|s| s.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        core.roster
                            .set_own_avatar(&sess, Some(&png.into_inner()))
                            .await?;
                        Ok::<String, ward_core::CoreError>(
                            core.accounts
                                .get(account_id)
                                .map(|a| a.avatar)
                                .unwrap_or_default(),
                        )
                    },
                    move |r| match r {
                        Ok(new_path) => {
                            if let Some(a) = b3.ctx.core.accounts.get(account_id) {
                                av3.update(&a.display_name(), &new_path, None);
                            }
                            b3.toast("Avatar updated");
                        }
                        Err(e) => b3.toast(&e.to_string()),
                    },
                );
            }
        });
    });
    top.append(&change_btn);
    let g_top = base.group("", "");
    g_top.add(&top);

    let info = base.group("", "");
    let nick_row = adw::EntryRow::builder()
        .title("Name")
        .text(&acc.nickname)
        .show_apply_button(true)
        .build();
    let b_nk = base.clone();
    nick_row.connect_apply(move |e| {
        let nick = e.text().trim().to_string();
        let core = Arc::clone(&b_nk.ctx.core);
        let b2 = b_nk.clone();
        b_nk.ctx.spawn_bg(
            async move {
                core.accounts
                    .set_option(account_id, "nickname", Value::String(nick.clone()))
                    .await?;
                if let Some(sess) = core.sessions.get(account_id)
                    && sess.online()
                {
                    core.roster.set_own_nickname(&sess, &nick).await?;
                }
                Ok::<(), ward_core::CoreError>(())
            },
            move |res| match res {
                Ok(()) => b2.toast("Name saved"),
                Err(e) => b2.toast(&e.to_string()),
            },
        );
    });
    info.add(&nick_row);

    let addr_row = adw::ActionRow::builder()
        .title("Address")
        .subtitle(&acc.row.jid)
        .build();
    addr_row.add_css_class("property");
    let copy_b = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .valign(gtk::Align::Center)
        .build();
    copy_b.add_css_class("flat");
    let jid_c = acc.row.jid.clone();
    let ctx_c = Arc::clone(&ctx);
    copy_b.connect_clicked(move |btn| widgets::copy_text(btn, Some(&ctx_c), &jid_c, Some("Copied")));
    addr_row.add_suffix(&copy_b);
    info.add(&addr_row);

    let share = adw::ActionRow::builder()
        .title("Share your address")
        .subtitle("A link others can open to add you")
        .activatable(true)
        .build();
    share.add_suffix(&gtk::Image::from_icon_name("ward-qr-symbolic"));
    let b_sh = base.clone();
    let own_jid = acc.row.jid.clone();
    share.connect_activated(move |_| {
        let core = Arc::clone(&b_sh.ctx.core);
        let j = own_jid.clone();
        let b2 = b_sh.clone();
        b_sh.ctx.spawn_bg(
            async move {
                core.omemo
                    .verification_uri(account_id, &j)
                    .await
                    .unwrap_or_else(|_| format!("xmpp:{j}"))
            },
            move |link| {
                crate::trust::show_share_dialog(
                    Some(b2.toasts.upcast_ref::<gtk::Widget>()),
                    "Your address",
                    &link,
                    "Scan with Conversations, Monal, Dino or another Ward to add you and verify your devices",
                );
            },
        );
    });
    info.add(&share);

    let sec = base.group("Security", "");
    let dev = adw::ActionRow::builder()
        .title("Your devices and encryption keys")
        .activatable(true)
        .build();
    dev.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let ctx_d = Arc::clone(&ctx);
    let own_j = acc.row.jid.clone();
    let toasts_w = base.toasts.downgrade();
    dev.connect_activated(move |_| {
        let parent = toasts_w.upgrade();
        crate::trust::show_devices_dialog(
            Arc::clone(&ctx_d),
            account_id,
            &own_j,
            parent.as_ref().map(|t| t.upcast_ref::<gtk::Widget>()),
        );
    });
    sec.add(&dev);

    let ch_pw = adw::ActionRow::builder()
        .title("Change password…")
        .activatable(true)
        .build();
    ch_pw.connect_activated({
        let ctx_p = Arc::clone(&ctx);
        let tw = base.toasts.downgrade();
        move |_| {
            show_change_password(
                Arc::clone(&ctx_p),
                account_id,
                tw.upgrade().as_ref().map(|t| t.upcast_ref::<gtk::Widget>()),
            );
        }
    });
    sec.add(&ch_pw);

    let danger = base.group("", "");
    let rm = adw::ActionRow::builder()
        .title("Remove account from Ward…")
        .activatable(true)
        .build();
    rm.add_css_class("error");
    let b_rm = base.clone();
    let jid_rm = acc.row.jid.clone();
    rm.connect_activated(move |_| {
        let b2 = b_rm.clone();
        widgets::alert(
            Some(&b_rm.toasts),
            &format!("Remove {jid_rm}?"),
            "Ward forgets this account and its local history. The account keeps existing on the server.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("remove", "Remove", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "remove" {
                    b2.close();
                    let core = Arc::clone(&b2.ctx.core);
                    b2.ctx
                        .spawn_bg_res(async move { core.accounts.remove(account_id).await }, |_| {});
                }
            },
        );
    });
    danger.add(&rm);

    let del = adw::ActionRow::builder()
        .title("Delete account on the server…")
        .activatable(true)
        .build();
    del.add_css_class("error");
    let ctx_del = Arc::clone(&ctx);
    let dlg_c = base.dialog.clone();
    del.connect_activated(move |_| {
        show_delete_account(Arc::clone(&ctx_del), account_id, Some(&dlg_c));
    });
    danger.add(&del);

    base.present(ctx.window().as_ref());
}

pub fn show_change_password(
    ctx: Arc<AppContext>,
    account_id: i64,
    parent: Option<&gtk::Widget>,
) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        return;
    };
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Change password",
        Some("Change"),
        440,
        -1,
        false,
    );
    let grp = base.group("", &acc.row.jid);
    let pw1 = adw::PasswordEntryRow::builder().title("New password").build();
    let pw2 = adw::PasswordEntryRow::builder().title("Repeat").build();
    grp.add(&pw1);
    grp.add(&pw2);

    let b = base.clone();
    let jid = acc.row.jid.clone();
    let store_mode = acc.option_str("store_password");
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            let p1 = pw1.text().to_string();
            let p2 = pw2.text().to_string();
            if p1.len() < 6 {
                b.toast("Use at least 6 characters");
                return;
            }
            if p1 != p2 {
                b.toast("The passwords don't match");
                return;
            }
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let j_c = jid.clone();
            let sm = store_mode.clone();
            b.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(account_id)
                        .filter(|s| s.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    register::change_password(&sess, &p1).await?;
                    sess.set_password(&p1);
                    if sm != "never" {
                        let mode = SecretMode::from_str_lossy(&sm);
                        let _ = core.secrets.store(&j_c, &p1, mode, "password").await;
                    }
                    Ok::<(), ward_core::CoreError>(())
                },
                move |res| {
                    b2.busy(false);
                    match res {
                        Ok(()) => {
                            b2.close();
                            b2.ctx.toast("Password changed");
                        }
                        Err(e) => b2.toast(&e.to_string()),
                    }
                },
            );
        });
    }
    base.present(parent);
}

pub fn show_delete_account(
    ctx: Arc<AppContext>,
    account_id: i64,
    profile_dialog: Option<&adw::Dialog>,
) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        return;
    };
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Delete account",
        Some("Delete"),
        460,
        -1,
        true,
    );
    let grp = base.group(
        "",
        &format!(
            "This deletes {} on the server, with its contacts and stored messages. It cannot be undone. Type the address to confirm.",
            acc.row.jid
        ),
    );
    let confirm = adw::EntryRow::builder().title("Address").build();
    grp.add(&confirm);

    let b = base.clone();
    let jid = acc.row.jid.clone();
    let prof_weak = profile_dialog.map(|d| d.downgrade());
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            if confirm.text().trim().to_lowercase() != jid.to_lowercase() {
                b.toast(&format!("Type {jid} to confirm"));
                return;
            }
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let pw = prof_weak.clone();
            b.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(account_id)
                        .filter(|s| s.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    register::delete_account(&sess).await?;
                    core.accounts.remove(account_id).await?;
                    Ok::<(), ward_core::CoreError>(())
                },
                move |res| {
                    b2.busy(false);
                    match res {
                        Ok(()) => {
                            b2.close();
                            if let Some(ref p) = pw
                                && let Some(d) = p.upgrade()
                            {
                                d.close();
                            }
                            b2.ctx.toast("Account deleted");
                        }
                        Err(e) => b2.toast(&e.to_string()),
                    }
                },
            );
        });
    }
    base.present(profile_dialog.map(|d| d.upcast_ref::<gtk::Widget>()));
}

pub fn text_view_dialog(parent: Option<&gtk::Widget>, title: &str, text: &str) {
    let dlg = adw::Dialog::builder()
        .title(title)
        .content_width(560)
        .content_height(480)
        .build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    let view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(12)
        .right_margin(12)
        .build();
    view.buffer().set_text(text);
    let sc = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&view)
        .build();
    tv.set_content(Some(&sc));
    dlg.set_child(Some(&tv));
    dlg.present(parent);
}
