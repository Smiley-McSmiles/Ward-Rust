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
use ward_core::{AccountRuntime, CoreEvent, Protocol, message_status, register};
use ward_matrix::auth as mx_auth;
use ward_matrix::discovery::{MatrixTarget, MatrixUri};
use ward_matrix::media as mx_media;
use ward_matrix::rooms::{self as mx_rooms, CreateRoomRequest};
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
        let has_xmpp = accounts.iter().any(|a| a.row.protocol == Protocol::Xmpp);
        let has_matrix = accounts.iter().any(|a| a.row.protocol == Protocol::Matrix);
        let both = has_xmpp && has_matrix;
        let labels: Vec<String> = accounts
            .iter()
            .map(|a| {
                if both {
                    let p = match a.row.protocol {
                        Protocol::Matrix => "Matrix",
                        Protocol::Xmpp => "XMPP",
                    };
                    format!("{} ({p})", a.display_name())
                } else {
                    a.display_name()
                }
            })
            .collect();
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
    let base = BaseDialog::new(Arc::clone(&ctx), "New chat", Some("Chat"), 480, 520, false);
    let grp = base.group("", "Enter an address like alex@example.org, or pick a contact");
    let chooser = Rc::new(AccountChooser::new(&ctx, &grp, preselect_account_id));

    let addr = adw::EntryRow::builder()
        .title("Address")
        .text(initial_jid)
        .build();
    let dir_btn = gtk::Button::builder()
        .icon_name("system-search-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Search Matrix user directory")
        .visible(false)
        .build();
    dir_btn.add_css_class("flat");
    addr.add_suffix(&dir_btn);
    grp.add(&addr);

    let update_start_labels = {
        let ch = Rc::clone(&chooser);
        let g = grp.clone();
        let a = addr.clone();
        let db = dir_btn.clone();
        move || {
            let is_mx = ch.account().is_some_and(|acc| acc.row.protocol == Protocol::Matrix);
            db.set_visible(is_mx);
            if is_mx {
                g.set_description(Some("Enter @user:server, a matrix.to URI, or search the Matrix User Directory"));
                a.set_title("Matrix ID (@user:server) or name");
            } else {
                g.set_description(Some("Enter an address like alex@example.org, or pick a contact"));
                a.set_title("Address");
            }
        }
    };
    update_start_labels();
    {
        let u = update_start_labels.clone();
        chooser.row.connect_selected_notify(move |_| u());
    }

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
                    if acc.row.protocol == Protocol::Matrix {
                        let mx = core
                            .backends
                            .get_matrix(acc.row.id)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected(format!(
                                    "{} is not connected",
                                    acc.row.jid
                                ))
                            })?;
                        let client = mx.client().ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Matrix client offline".into())
                        })?;
                        let room_id = if jid.starts_with('!') || jid.starts_with('#') {
                            mx.join_room(&jid).await?
                        } else {
                            mx_rooms::create_dm(&client.http, &acc.row.jid, &jid, true).await?
                        };
                        let chat_type = if jid.starts_with('!') || jid.starts_with('#') {
                            "groupchat"
                        } else {
                            "chat"
                        };
                        return core
                            .chats
                            .get_or_create(acc.row.id, &room_id, chat_type, "", true, false)
                            .await;
                    }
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

    // Matrix User Directory search
    {
        let b = base.clone();
        let ch = Rc::clone(&chooser);
        let addr_s = addr.clone();
        let sug_grp = suggestions.clone();
        let rows_rc = Rc::clone(&rows);
        let open_fn = open_jid.clone();
        dir_btn.connect_clicked(move |_| {
            let q = addr_s.text().trim().to_string();
            if q.is_empty() {
                b.toast("Enter a name or @user:server to search");
                return;
            }
            let Some(acc) = ch.account() else {
                return;
            };
            let aid_s = acc.row.id;
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            let sg = sug_grp.clone();
            let rr = Rc::clone(&rows_rc);
            let of = open_fn.clone();
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(acc.row.id)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    let client = mx.client().ok_or_else(|| {
                        ward_core::CoreError::NotConnected("Matrix client offline".into())
                    })?;
                    let resp = mx_rooms::search_user_directory(&client.http, &q, 15).await?;
                    Ok::<Vec<mx_rooms::UserDirectoryEntry>, ward_core::CoreError>(resp.results)
                },
                move |res| {
                    b_c.busy(false);
                    for r in rr.borrow_mut().drain(..) {
                        sg.remove(&r);
                    }
                    match res {
                        Ok(users) => {
                            for u in users {
                                let title = u.display_name.as_deref().unwrap_or(&u.user_id).to_string();
                                let row = adw::ActionRow::builder()
                                    .title(widgets::escape(&title))
                                    .subtitle(widgets::escape(&u.user_id))
                                    .activatable(true)
                                    .build();
                                let av = Avatar::new(32, &title, "", None);
                                av.widget().set_valign(gtk::Align::Center);
                                row.add_prefix(av.widget());
                                if let Some(mxc) = u.avatar_url.filter(|s| s.starts_with("mxc://"))
                                    && let Some(mx) = b_c.ctx.core.backends.get_matrix(aid_s)
                                {
                                    if let Some(cached) = mx.cached_avatar_path(&mxc, 64) {
                                        av.update(&title, &cached.to_string_lossy(), None);
                                    } else {
                                        let av_c = av.clone();
                                        let title_c = title.clone();
                                        b_c.ctx.spawn_bg(
                                            async move { mx.fetch_avatar(&mxc, 64).await.ok() },
                                            move |path_opt| {
                                                if let Some(p) = path_opt {
                                                    av_c.update(&title_c, &p.to_string_lossy(), None);
                                                }
                                            },
                                        );
                                    }
                                }
                                let of2 = of.clone();
                                let uid = u.user_id.clone();
                                row.connect_activated(move |_| of2(uid.clone()));
                                sg.add(&row);
                                rr.borrow_mut().push(row.upcast());
                            }
                            sg.set_visible(!rr.borrow().is_empty());
                        }
                        Err(e) => b_c.toast(&e.to_string()),
                    }
                },
            );
        });
    }

    let submit = {
        let b = base.clone();
        let a = addr.clone();
        let ch = Rc::clone(&chooser);
        let o = open_jid.clone();
        move || {
            let raw = a.text().trim().to_string();
            if raw.to_lowercase().starts_with("xmpp:") {
                b.close();
                b.ctx.open_uri(&raw);
                return;
            }
            if raw.contains("matrix.to") || raw.starts_with("matrix:") {
                match MatrixUri::parse_matrix_to(&raw) {
                    Ok(uri) => match uri.target {
                        MatrixTarget::User(u) => {
                            o(u);
                            return;
                        }
                        MatrixTarget::RoomAlias(al) => {
                            o(al);
                            return;
                        }
                        MatrixTarget::RoomId(rid) => {
                            o(rid);
                            return;
                        }
                        MatrixTarget::Event { room, .. } => {
                            o(room);
                            return;
                        }
                    },
                    Err(e) => {
                        b.toast(&format!("Invalid matrix.to URI: {e}"));
                        return;
                    }
                }
            }
            let is_mx = ch.account().is_some_and(|acc| acc.row.protocol == Protocol::Matrix);
            if is_mx {
                if (raw.starts_with('@') && raw.contains(':'))
                    || raw.starts_with('!')
                    || raw.starts_with('#')
                {
                    o(raw);
                } else {
                    b.toast("Enter a Matrix ID (@user:server) or room (#alias:server)");
                }
                return;
            }
            if !valid_bare_jid(&raw) {
                b.toast(&format!("“{raw}” is not a valid address"));
                return;
            }
            o(bare_jid(&raw));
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
    let base = BaseDialog::new(Arc::clone(&ctx), "Add contact", Some("Add"), 480, 480, false);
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

    {
        let ch = Rc::clone(&chooser);
        let g = grp.clone();
        let a = addr.clone();
        let mr = msg_row.clone();
        let update_add_labels = move || {
            let is_mx = ch.account().is_some_and(|acc| acc.row.protocol == Protocol::Matrix);
            mr.set_visible(!is_mx);
            if is_mx {
                g.set_description(Some(
                    "Enter @user:server or a matrix.to URI to start an encrypted DM invite",
                ));
                a.set_title("Matrix ID (@user:server)");
            } else {
                g.set_description(Some("They get a request to share their status with you"));
                a.set_title("Address (user@example.org)");
            }
        };
        update_add_labels();
        chooser.row.connect_selected_notify(move |_| update_add_labels());
    }

    let b = base.clone();
    if let Some(ref btn) = base.action_button {
        btn.connect_clicked(move |_| {
            let Some(acc) = chooser.account() else {
                b.toast("No account available");
                return;
            };
            let mut raw_addr = addr.text().trim().to_string();
            if (raw_addr.contains("matrix.to") || raw_addr.starts_with("matrix:"))
                && let Ok(uri) = MatrixUri::parse_matrix_to(&raw_addr)
                && let MatrixTarget::User(u) = uri.target
            {
                raw_addr = u;
            }
            let is_mx = acc.row.protocol == Protocol::Matrix;
            let jid_str = if is_mx {
                if !raw_addr.starts_with('@') || !raw_addr.contains(':') {
                    b.toast("Enter a Matrix ID like @user:server");
                    return;
                }
                raw_addr
            } else {
                let j = bare_jid(&raw_addr);
                if !valid_bare_jid(&j) {
                    b.toast(&format!("“{j}” is not a valid address"));
                    return;
                }
                j
            };
            let cname = name_row.text().trim().to_string();
            let cmsg = msg_row.text().to_string();
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            let j_c = jid_str.clone();
            b.ctx.spawn_bg(
                async move {
                    if is_mx {
                        let mx = core
                            .backends
                            .get_matrix(acc.row.id)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected(format!(
                                    "{} is not connected",
                                    acc.row.jid
                                ))
                            })?;
                        let client = mx.client().ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Matrix client offline".into())
                        })?;
                        let room_id =
                            mx_rooms::create_dm(&client.http, &acc.row.jid, &j_c, true).await?;
                        return core
                            .chats
                            .get_or_create(acc.row.id, &room_id, "chat", &cname, true, false)
                            .await;
                    }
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

fn normalize_matrix_room_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if (trimmed.starts_with('#') || trimmed.starts_with('!')) && trimmed.contains(':') {
        return Some(trimmed.to_string());
    }
    if (trimmed.contains("matrix.to") || trimmed.starts_with("matrix:"))
        && let Ok(uri) = MatrixUri::parse_matrix_to(trimmed)
    {
        return match uri.target {
            MatrixTarget::RoomAlias(al) => Some(al),
            MatrixTarget::RoomId(rid) => Some(rid),
            MatrixTarget::Event { room, .. } => Some(room),
            MatrixTarget::User(u) => Some(u),
        };
    }
    if !trimmed.contains(char::is_whitespace)
        && !trimmed.starts_with('@')
        && let Some((local, server)) = trimmed.split_once(':')
        && !local.is_empty()
        && (server.contains('.') || server.eq_ignore_ascii_case("localhost") || server.contains(':'))
    {
        return Some(format!("#{local}:{server}"));
    }
    None
}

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
        540,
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

    let mx_actions_row = adw::ActionRow::builder()
        .title("Preview or Knock")
        .subtitle("Peek at world-readable rooms or ask to join restricted rooms")
        .build();
    let mx_acts_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    mx_acts_box.set_valign(gtk::Align::Center);
    let peek_btn = gtk::Button::with_label("Peek…");
    let knock_btn = gtk::Button::with_label("Ask to Join…");
    mx_acts_box.append(&peek_btn);
    mx_acts_box.append(&knock_btn);
    mx_actions_row.add_suffix(&mx_acts_box);
    grp.add(&mx_actions_row);

    {
        let ch = Rc::clone(&chooser);
        let ar = addr.clone();
        let ctx_p = Arc::clone(&ctx);
        peek_btn.connect_clicked(move |_| {
            let target = ar.text().trim().to_string();
            if target.is_empty() {
                return;
            }
            if let Some(acc) = ch.account() {
                show_room_peek_dialog(Arc::clone(&ctx_p), acc.row.id, target);
            }
        });
    }
    {
        let ch = Rc::clone(&chooser);
        let ar = addr.clone();
        let ctx_k = Arc::clone(&ctx);
        knock_btn.connect_clicked(move |_| {
            let target = ar.text().trim().to_string();
            if target.is_empty() {
                return;
            }
            if let Some(acc) = ch.account() {
                show_knock_room_dialog(Arc::clone(&ctx_k), acc.row.id, target);
            }
        });
    }

    let results_grp = base.group("Public channels", "");
    results_grp.set_visible(false);
    let res_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));

    {
        let ch = Rc::clone(&chooser);
        let nr = nick_row.clone();
        let pr = pw_row.clone();
        let g = grp.clone();
        let ar = addr.clone();
        let sb = search_btn.clone();
        let mx_act = mx_actions_row.clone();
        let rg = results_grp.clone();
        let rr = Rc::clone(&res_rows);
        let update_join_proto = move || {
            let is_mx = ch.account().is_some_and(|a| a.row.protocol == Protocol::Matrix);
            nr.set_visible(!is_mx);
            pr.set_visible(!is_mx);
            mx_act.set_visible(is_mx);
            for r in rr.borrow_mut().drain(..) {
                rg.remove(&r);
            }
            rg.set_visible(false);
            if is_mx {
                g.set_description(Some(
                    "Enter #alias:server, !room_id:server, matrix.to URI, or search Public Rooms",
                ));
                ar.set_title("Room (#alias:server, !id:server) or search words");
                sb.set_tooltip_text(Some("Search Matrix public rooms"));
                rg.set_title("Public rooms");
            } else {
                g.set_description(Some("Enter a group's address, or search public channels"));
                ar.set_title("Address or search words");
                sb.set_tooltip_text(Some("Search public channels"));
                rg.set_title("Public channels");
            }
        };
        update_join_proto();
        chooser.row.connect_selected_notify(move |_| update_join_proto());
    }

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
            } else if (jid.contains("matrix.to") || jid.starts_with("matrix:"))
                && let Ok(uri) = MatrixUri::parse_matrix_to(&jid)
            {
                jid = match uri.target {
                    MatrixTarget::RoomAlias(al) => al,
                    MatrixTarget::RoomId(rid) => rid,
                    MatrixTarget::Event { room, .. } => room,
                    MatrixTarget::User(u) => u,
                };
            }
            let Some(acc) = ch.account() else {
                b.toast("No account available");
                return;
            };
            let is_mx = acc.row.protocol == Protocol::Matrix;
            let bare = if is_mx {
                normalize_matrix_room_input(&jid).unwrap_or(jid)
            } else {
                bare_jid(&jid)
            };
            let nick = n_r.text().trim().to_string();
            let pw = p_r.text().to_string();
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            b.ctx.spawn_bg(
                async move {
                    if is_mx {
                        let mx = core
                            .backends
                            .get_matrix(acc.row.id)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected(format!(
                                    "{} is not connected",
                                    acc.row.jid
                                ))
                            })?;
                        let via: Vec<String> = bare
                            .split_once(':')
                            .map(|(_, s)| s.trim())
                            .filter(|s| !s.is_empty())
                            .map(|s| vec![s.to_string()])
                            .unwrap_or_default();
                        let (_room_id, chat) = mx.join_room_with_via(&bare, &via).await?;
                        return Ok(chat);
                    }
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
                    if acc.row.protocol == Protocol::Matrix {
                        let mx = core
                            .backends
                            .get_matrix(acc.row.id)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        let client = mx.client().ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Matrix client offline".into())
                        })?;
                        let (term, server) = if let Some((l, s)) = q.trim_start_matches('#').split_once(':')
                            && (s.contains('.') || s.eq_ignore_ascii_case("localhost"))
                        {
                            (l.to_string(), Some(s.to_string()))
                        } else {
                            (q.clone(), None)
                        };
                        let resp = mx_rooms::get_public_rooms(
                            &client.http,
                            server.as_deref(),
                            (!term.is_empty()).then_some(term.as_str()),
                            25,
                            None,
                        )
                        .await?;
                        let items: Vec<ward_core::muc::ChannelResult> = resp
                            .chunk
                            .into_iter()
                            .map(|r| ward_core::muc::ChannelResult {
                                jid: r.canonical_alias.unwrap_or(r.room_id),
                                name: r.name.unwrap_or_default(),
                                description: r.topic.unwrap_or_default(),
                                is_open: r.world_readable,
                                users: r.num_joined_members,
                            })
                            .collect();
                        return Ok(items);
                    }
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
        let ch = Rc::clone(&chooser);
        let dj = do_join.clone();
        let ds = do_search.clone();
        move || {
            let txt = a_r.text().trim().to_string();
            let is_mx = ch.account().is_some_and(|a| a.row.protocol == Protocol::Matrix);
            let looks_like_addr = if is_mx {
                normalize_matrix_room_input(&txt).is_some()
            } else {
                valid_bare_jid(&bare_jid(&txt)) && txt.contains('@')
            };
            if !looks_like_addr {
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
    let base = BaseDialog::new(Arc::clone(&ctx), "New group", Some("Create"), 480, 580, false);
    let grp = base.group("", "");
    let chooser = Rc::new(AccountChooser::new(&ctx, &grp, preselect_account_id));

    let name_row = adw::EntryRow::builder().title("Name").build();
    grp.add(&name_row);

    let kind_row = adw::ComboRow::builder().title("Kind").build();
    grp.add(&kind_row);

    let space_public_row = adw::SwitchRow::builder()
        .title("Public Space")
        .subtitle("Allow anyone to find and join this Space")
        .active(false)
        .visible(false)
        .build();
    grp.add(&space_public_row);

    let parent_spaces: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let parent_space_row = adw::ComboRow::builder()
        .title("Parent Space (optional)")
        .visible(false)
        .build();
    grp.add(&parent_space_row);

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

    let sync_ui = {
        let ch = Rc::clone(&chooser);
        let dlg = base.dialog.clone();
        let k = kind_row.clone();
        let sp = space_public_row.clone();
        let ps = parent_space_row.clone();
        let ar = addr_row.clone();
        move || {
            let is_mx = ch.account().is_some_and(|a| a.row.protocol == Protocol::Matrix);
            let sel = k.selected();
            if is_mx {
                let title = if sel == 2 {
                    "New Matrix Space"
                } else {
                    "New Matrix Room"
                };
                dlg.set_title(title);
                let sub = match sel {
                    0 => "Only invited members; messages are end-to-end encrypted",
                    1 => "Anyone can find and join; not encrypted",
                    2 => "Organize related Matrix rooms under a shared Space",
                    _ => "",
                };
                k.set_subtitle(sub);
                sp.set_visible(sel == 2);
                ps.set_visible(sel != 2);
                ar.set_title("Address (optional, e.g. #local-alias:server)");
            } else {
                dlg.set_title("New XMPP Group");
                let sub = if sel == 0 {
                    "Only invited members; messages can be end-to-end encrypted"
                } else {
                    "Anyone can find and join; not encrypted"
                };
                k.set_subtitle(sub);
                sp.set_visible(false);
                ps.set_visible(false);
                ar.set_title("Address (optional, e.g. room@conference.domain)");
            }
        }
    };

    let refresh_parent_spaces = {
        let ctx_ps = Arc::clone(&ctx);
        let ch = Rc::clone(&chooser);
        let ps = parent_space_row.clone();
        let ps_ids = Rc::clone(&parent_spaces);
        move || {
            ps_ids.borrow_mut().clear();
            let mut labels = vec!["None".to_string()];
            if let Some(acc) = ch.account()
                && acc.row.protocol == Protocol::Matrix
            {
                let aid = acc.row.id;
                let spaces = ctx_ps
                    .core
                    .db
                    .with_db(|db| {
                        let rooms = db.list_matrix_rooms(aid)?;
                        Ok(rooms
                            .into_iter()
                            .filter(|r| r.room_type == "m.space")
                            .collect::<Vec<_>>())
                    })
                    .unwrap_or_default();
                for r in spaces {
                    let chat_opt = ctx_ps.core.chats.find(aid, &r.room_id, "groupchat");
                    if chat_opt.as_ref().is_some_and(|c| c.row.is_request) {
                        continue;
                    }
                    let space_name = chat_opt
                        .map(|c| c.row.name)
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| {
                            if r.canonical_alias.is_empty() {
                                r.room_id.clone()
                            } else {
                                r.canonical_alias.clone()
                            }
                        });
                    let lbl = if space_name == r.room_id {
                        r.room_id.clone()
                    } else {
                        format!("{space_name} ({})", r.room_id)
                    };
                    labels.push(lbl);
                    ps_ids.borrow_mut().push(r.room_id);
                }
            }
            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            ps.set_model(Some(&gtk::StringList::new(&refs)));
            ps.set_selected(0);
        }
    };

    let update_kind_model = {
        let ch = Rc::clone(&chooser);
        let k = kind_row.clone();
        let su = sync_ui.clone();
        let rps = refresh_parent_spaces.clone();
        let inv_set = Rc::clone(&invitees);
        let inv_r = invitees_row.clone();
        move |clear_invitees: bool| {
            if clear_invitees {
                inv_set.borrow_mut().clear();
                inv_r.set_subtitle("Choose contacts to invite");
            }
            let is_mx = ch.account().is_some_and(|a| a.row.protocol == Protocol::Matrix);
            if is_mx {
                k.set_model(Some(&gtk::StringList::new(&[
                    "Private group (encrypted)",
                    "Public room",
                    "Space (m.space)",
                ])));
            } else {
                k.set_model(Some(&gtk::StringList::new(&["Private group", "Public channel"])));
            }
            rps();
            su();
        }
    };
    update_kind_model(false);
    {
        let ukm = update_kind_model.clone();
        chooser.row.connect_selected_notify(move |_| ukm(true));
    }
    {
        let su = sync_ui.clone();
        kind_row.connect_selected_notify(move |_| su());
    }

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
                    inv_r2.set_subtitle(&widgets::escape(&sub));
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
            let preset = match kind_row.selected() {
                0 => "private",
                2 => "space",
                _ => "public",
            };
            let space_is_public = space_public_row.is_active();
            let parent_space_id = {
                let sel = parent_space_row.selected();
                if sel > 0 {
                    parent_spaces.borrow().get((sel - 1) as usize).cloned()
                } else {
                    None
                }
            };
            let desc = desc_row.text().trim().to_string();
            let custom_addr = addr_row.text().trim().to_string();
            let inv_list: Vec<String> = invitees.borrow().iter().cloned().collect();
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            b.ctx.spawn_bg(
                async move {
                    if acc.row.protocol == Protocol::Matrix {
                        let mx = core
                            .backends
                            .get_matrix(acc.row.id)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        let client = mx.client().ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Matrix client offline".into())
                        })?;
                        let sel = preset;
                        let alias_local = (!custom_addr.is_empty()).then(|| {
                            custom_addr
                                .trim_start_matches('#')
                                .split(':')
                                .next()
                                .unwrap_or(&custom_addr)
                                .to_string()
                        });
                        let room_id = if sel == "space" {
                            let req = CreateRoomRequest {
                                name: Some(name.clone()),
                                topic: (!desc.is_empty()).then_some(desc.clone()),
                                room_alias_name: alias_local,
                                preset: Some(
                                    if space_is_public {
                                        "public_chat"
                                    } else {
                                        "private_chat"
                                    }
                                    .to_string(),
                                ),
                                visibility: Some(
                                    if space_is_public { "public" } else { "private" }.to_string(),
                                ),
                                invite: inv_list.clone(),
                                creation_content: Some(serde_json::json!({ "type": "m.space" })),
                                ..Default::default()
                            };
                            mx_rooms::create_room(&client.http, &req).await?
                        } else {
                            let is_public = sel == "public";
                            let initial_state = if !is_public {
                                vec![serde_json::json!({
                                    "type": "m.room.encryption",
                                    "state_key": "",
                                    "content": { "algorithm": "m.megolm.v1.aes-sha2" }
                                })]
                            } else {
                                Vec::new()
                            };
                            let req = CreateRoomRequest {
                                name: Some(name.clone()),
                                topic: (!desc.is_empty()).then_some(desc.clone()),
                                room_alias_name: alias_local,
                                preset: Some(
                                    if is_public {
                                        "public_chat"
                                    } else {
                                        "private_chat"
                                    }
                                    .to_string(),
                                ),
                                visibility: Some(
                                    if is_public { "public" } else { "private" }.to_string(),
                                ),
                                invite: inv_list.clone(),
                                initial_state,
                                ..Default::default()
                            };
                            let rid = mx_rooms::create_room(&client.http, &req).await?;
                            if let Some(ref ps_id) = parent_space_id {
                                let via_server = acc
                                    .row
                                    .jid
                                    .split_once(':')
                                    .map(|(_, s)| s.to_string())
                                    .unwrap_or_default();
                                let via = if via_server.is_empty() {
                                    vec![]
                                } else {
                                    vec![via_server]
                                };
                                let _ = mx_rooms::set_room_state(
                                    &client.http,
                                    ps_id,
                                    "m.space.child",
                                    &rid,
                                    &serde_json::json!({ "via": via, "suggested": false }),
                                )
                                .await;
                                let _ = mx_rooms::set_room_state(
                                    &client.http,
                                    &rid,
                                    "m.space.parent",
                                    ps_id,
                                    &serde_json::json!({ "via": via, "canonical": true }),
                                )
                                .await;
                            }
                            rid
                        };
                        let mut chat = core
                            .chats
                            .get_or_create(acc.row.id, &room_id, "groupchat", &name, true, false)
                            .await?;
                        if sel == "space" {
                            if let Some(obj) = chat.row.options.as_object_mut() {
                                obj.insert("room_type".into(), Value::String("m.space".into()));
                            }
                            let _ = core.chats.save(&chat.row).await;
                        }
                        return Ok::<ward_core::ChatRuntime, ward_core::CoreError>(chat);
                    }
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
    let is_matrix_chat = ctx
        .core
        .accounts
        .get(chat.row.account_id)
        .is_some_and(|a| a.row.protocol == Protocol::Matrix);
    let own_jid = ctx
        .core
        .accounts
        .get(chat.row.account_id)
        .map(|a| a.row.jid)
        .unwrap_or_default();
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
        480,
        false,
    );
    let grp = base.group(
        "",
        if is_matrix_chat {
            "Enter @user:server, search the User Directory, or pick a DM peer"
        } else {
            ""
        },
    );
    let addr = adw::EntryRow::builder()
        .title(if is_matrix_chat {
            "Matrix ID (@user:server) or search"
        } else {
            "Address"
        })
        .build();
    let dir_btn = gtk::Button::builder()
        .icon_name("system-search-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Search Matrix user directory")
        .visible(is_matrix_chat)
        .build();
    dir_btn.add_css_class("flat");
    addr.add_suffix(&dir_btn);
    grp.add(&addr);
    let reason = adw::EntryRow::builder()
        .title("Message (optional)")
        .visible(!is_matrix_chat)
        .build();
    grp.add(&reason);

    let dir_grp = base.group("Directory results", "");
    dir_grp.set_visible(false);
    let dir_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    if is_matrix_chat {
        let b = base.clone();
        let a_r = addr.clone();
        let dg = dir_grp.clone();
        let dr = Rc::clone(&dir_rows);
        let aid_s = chat.row.account_id;
        dir_btn.connect_clicked(move |_| {
            let q = a_r.text().trim().to_string();
            if q.is_empty() {
                b.toast("Enter a name or @user:server to search");
                return;
            }
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            let dg_c = dg.clone();
            let dr_c = Rc::clone(&dr);
            let a_c = a_r.clone();
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(aid_s)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    let client = mx.client().ok_or_else(|| {
                        ward_core::CoreError::NotConnected("Matrix client offline".into())
                    })?;
                    let resp = mx_rooms::search_user_directory(&client.http, &q, 15).await?;
                    Ok::<Vec<mx_rooms::UserDirectoryEntry>, ward_core::CoreError>(resp.results)
                },
                move |res| {
                    b_c.busy(false);
                    for r in dr_c.borrow_mut().drain(..) {
                        dg_c.remove(&r);
                    }
                    match res {
                        Ok(users) => {
                            for u in users {
                                let title = u.display_name.as_deref().unwrap_or(&u.user_id).to_string();
                                let row = adw::ActionRow::builder()
                                    .title(widgets::escape(&title))
                                    .subtitle(widgets::escape(&u.user_id))
                                    .activatable(true)
                                    .build();
                                let av = Avatar::new(32, &title, "", None);
                                av.widget().set_valign(gtk::Align::Center);
                                row.add_prefix(av.widget());
                                if let Some(mxc) = u.avatar_url.filter(|s| s.starts_with("mxc://"))
                                    && let Some(mx) = b_c.ctx.core.backends.get_matrix(aid_s)
                                {
                                    if let Some(cached) = mx.cached_avatar_path(&mxc, 64) {
                                        av.update(&title, &cached.to_string_lossy(), None);
                                    } else {
                                        let av_c = av.clone();
                                        let title_c = title.clone();
                                        b_c.ctx.spawn_bg(
                                            async move { mx.fetch_avatar(&mxc, 64).await.ok() },
                                            move |path_opt| {
                                                if let Some(p) = path_opt {
                                                    av_c.update(&title_c, &p.to_string_lossy(), None);
                                                }
                                            },
                                        );
                                    }
                                }
                                let a2 = a_c.clone();
                                let uid = u.user_id.clone();
                                row.connect_activated(move |_| a2.set_text(&uid));
                                dg_c.add(&row);
                                dr_c.borrow_mut().push(row.upcast());
                            }
                            dg_c.set_visible(!dr_c.borrow().is_empty());
                            if dr_c.borrow().is_empty() {
                                b_c.toast("No users found");
                            }
                        }
                        Err(e) => b_c.toast(&e.to_string()),
                    }
                },
            );
        });
    }

    let cgrp = base.group(
        if is_matrix_chat {
            "Contacts &amp; DM Peers"
        } else {
            "Contacts"
        },
        "",
    );
    let mut seen_jids = HashSet::new();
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
        if !seen_jids.insert(c.row.jid.clone()) {
            continue;
        }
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
    if is_matrix_chat {
        for dm in ctx
            .core
            .chats
            .list()
            .into_iter()
            .filter(|c| {
                c.row.account_id == chat.row.account_id
                    && !c.is_group()
                    && c.row.jid.starts_with('@')
                    && c.row.jid != own_jid
            })
            .take(30)
        {
            if !seen_jids.insert(dm.row.jid.clone()) {
                continue;
            }
            let title = if dm.row.name.is_empty() {
                dm.row.jid.as_str()
            } else {
                dm.row.name.as_str()
            };
            let row = adw::ActionRow::builder()
                .title(widgets::escape(title))
                .subtitle(widgets::escape(&dm.row.jid))
                .activatable(true)
                .build();
            let av = Avatar::new(32, title, &dm.avatar, None);
            av.widget().set_valign(gtk::Align::Center);
            row.add_prefix(av.widget());
            let a_c = addr.clone();
            let j_c = dm.row.jid.clone();
            row.connect_activated(move |_| a_c.set_text(&j_c));
            cgrp.add(&row);
        }
    }

    let lgrp = base.group("Link", "");
    let link = if is_matrix_chat {
        format!("https://matrix.to/#/{}", chat.row.jid)
    } else {
        ward_core::muc::MucService::room_address(&chat.row.jid)
    };
    let lrow = adw::ActionRow::builder()
        .title(widgets::escape(&link))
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
            let raw_addr = addr.text().trim().to_string();
            let jid = if is_matrix_chat {
                if !raw_addr.starts_with('@') || !raw_addr.contains(':') {
                    b.toast("Enter a Matrix ID like @user:server");
                    return;
                }
                raw_addr
            } else {
                let j = bare_jid(&raw_addr);
                if !valid_bare_jid(&j) {
                    b.toast(&format!("“{j}” is not a valid address"));
                    return;
                }
                j
            };
            let r_txt = reason.text().to_string();
            let r_jid = room_jid.clone();
            b.busy(true);
            let core = Arc::clone(&b.ctx.core);
            let b_c = b.clone();
            let j_c = jid.clone();
            b.ctx.spawn_bg(
                async move {
                    if is_matrix_chat {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        return mx.invite_user(&r_jid, &j_c).await;
                    }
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
    let base = BaseDialog::new(Arc::clone(&ctx), "Invitation", Some("Join"), 460, 360, false);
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
    show_account_picker_for_protocol(ctx, None, parent, on_pick);
}

pub fn show_account_picker_for_protocol(
    ctx: Arc<AppContext>,
    protocol: Option<Protocol>,
    parent: Option<&gtk::Widget>,
    on_pick: impl Fn(AccountRuntime) + 'static,
) {
    let base = BaseDialog::new(Arc::clone(&ctx), "Choose an account", None, 440, 480, false);
    let grp = base.group("", "");
    let cb = Rc::new(on_pick);
    for acc in ctx
        .core
        .accounts
        .list()
        .into_iter()
        .filter(|a| protocol.is_none_or(|p| a.row.protocol == p))
    {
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
        420,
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
        "Pending contact requests and Matrix room invitations",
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
            let mut seen_mx_invites: HashSet<(i64, String)> = HashSet::new();
            for req in b.ctx.core.requests.list() {
                let is_mx = b
                    .ctx
                    .core
                    .accounts
                    .get(req.account_id)
                    .is_some_and(|a| a.row.protocol == Protocol::Matrix);
                if is_mx {
                    seen_mx_invites.insert((req.account_id, req.jid.clone()));
                }
                let sub = if !req.text.is_empty() {
                    req.text.clone()
                } else if is_mx {
                    "Matrix room invitation".to_string()
                } else if req.kind == "subscription" {
                    "Wants to share status with you".to_string()
                } else if req.kind == "muc_invite" {
                    "Invited you to a group".to_string()
                } else {
                    "Sent you a message".to_string()
                };
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(&req.jid))
                    .subtitle(widgets::escape(&sub))
                    .build();
                let av = Avatar::new(36, &req.jid, "", None);
                av.widget().set_valign(gtk::Align::Center);
                row.add_prefix(av.widget());

                let badge = gtk::Label::new(Some(if is_mx { "Matrix" } else { "XMPP" }));
                badge.add_css_class("dim-label");
                badge.add_css_class("caption");
                badge.set_valign(gtk::Align::Center);
                row.add_suffix(&badge);

                if !is_mx {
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
                }

                let decline = gtk::Button::builder()
                    .icon_name("window-close-symbolic")
                    .valign(gtk::Align::Center)
                    .tooltip_text(if is_mx { "Decline (Leave)" } else { "Decline" })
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
                    .tooltip_text(if is_mx { "Accept (Join)" } else { "Accept" })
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

            // Also surface any Matrix request chats not already in core.requests.
            let invited_rooms: Vec<(i64, String, String)> = b
                .ctx
                .core
                .chats
                .list()
                .into_iter()
                .filter(|c| {
                    c.row.is_request
                        && b.ctx
                            .core
                            .accounts
                            .get(c.row.account_id)
                            .is_some_and(|a| a.row.protocol == Protocol::Matrix)
                })
                .map(|c| (c.row.account_id, c.row.jid, c.row.name))
                .collect();
            for (aid, room_id, name) in invited_rooms {
                if !seen_mx_invites.insert((aid, room_id.clone())) {
                    continue;
                }
                let title = if name.is_empty() { &room_id } else { &name };
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(title))
                    .subtitle(widgets::escape(&format!("Matrix room invite · {room_id}")))
                    .build();
                let av = Avatar::new(36, title, "", None);
                av.widget().set_valign(gtk::Align::Center);
                row.add_prefix(av.widget());

                let badge = gtk::Label::new(Some("Matrix"));
                badge.add_css_class("dim-label");
                badge.add_css_class("caption");
                badge.set_valign(gtk::Align::Center);
                row.add_suffix(&badge);

                let decline = gtk::Button::builder()
                    .icon_name("window-close-symbolic")
                    .valign(gtk::Align::Center)
                    .tooltip_text("Decline (Leave)")
                    .build();
                decline.add_css_class("flat");
                let b2 = b.clone();
                let rid2 = room_id.clone();
                let f2 = r_rc.clone();
                let g2 = g.clone();
                let row_w = row.clone();
                decline.connect_clicked(move |_| {
                    let core = Arc::clone(&b2.ctx.core);
                    let r = rid2.clone();
                    let b_c = b2.clone();
                    let rw = row_w.clone();
                    let gg = g2.clone();
                    let rr = f2.clone();
                    b2.ctx.spawn_bg(
                        async move { core.decline_request(aid, &r, false).await },
                        move |res| match res {
                            Ok(()) => {
                                gg.remove(&rw);
                                rr.borrow_mut().retain(|w| w != rw.upcast_ref::<gtk::Widget>());
                            }
                            Err(e) => b_c.toast(&e.to_string()),
                        },
                    );
                });
                row.add_suffix(&decline);

                let accept = gtk::Button::builder()
                    .icon_name("object-select-symbolic")
                    .valign(gtk::Align::Center)
                    .tooltip_text("Accept (Join)")
                    .build();
                accept.add_css_class("suggested-action");
                accept.add_css_class("circular");
                let b3 = b.clone();
                let rid3 = room_id.clone();
                let row_w2 = row.clone();
                let g3 = g.clone();
                let f3 = r_rc.clone();
                accept.connect_clicked(move |_| {
                    let core = Arc::clone(&b3.ctx.core);
                    let r = rid3.clone();
                    let b_c = b3.clone();
                    let rw = row_w2.clone();
                    let gg = g3.clone();
                    let rr = f3.clone();
                    b3.ctx.spawn_bg(
                        async move { core.accept_request(aid, &r).await },
                        move |res| match res {
                            Ok(()) => {
                                gg.remove(&rw);
                                rr.borrow_mut().retain(|w| w != rw.upcast_ref::<gtk::Widget>());
                            }
                            Err(e) => b_c.toast(&e.to_string()),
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
                        let png_bytes = png.into_inner();
                        if let Some(mx) = core.backends.get_matrix(account_id)
                            && mx.online()
                            && let Some(client) = mx.client()
                            && let Some(acc) = core.accounts.get(account_id)
                        {
                            let mxc = mx_media::upload_media(
                                &client.http,
                                png_bytes,
                                "image/png",
                                Some("avatar.png"),
                            )
                            .await?;
                            mx_rooms::set_avatar_url(&client.http, &acc.row.jid, &mxc).await?;
                            let new_av = mx
                                .cache_and_set_own_avatar(&mxc)
                                .await
                                .unwrap_or_default();
                            return Ok::<String, ward_core::CoreError>(new_av);
                        }
                        let sess = core
                            .sessions
                            .get(account_id)
                            .filter(|s| s.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        core.roster
                            .set_own_avatar(&sess, Some(&png_bytes))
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
                if let Some(mx) = core.backends.get_matrix(account_id)
                    && mx.online()
                    && let Some(client) = mx.client()
                    && let Some(acc) = core.accounts.get(account_id)
                {
                    mx_rooms::set_displayname(&client.http, &acc.row.jid, &nick).await?;
                } else if let Some(sess) = core.sessions.get(account_id)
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
    let is_matrix_acc = acc.row.protocol == Protocol::Matrix;
    share.connect_activated(move |_| {
        if is_matrix_acc {
            let link = format!("https://matrix.to/#/{own_jid}");
            crate::trust::show_share_dialog(
                Some(b_sh.toasts.upcast_ref::<gtk::Widget>()),
                "Your Matrix address",
                &link,
                "Scan with any Matrix client to message you",
            );
            return;
        }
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
        .title(if is_matrix_acc {
            "Deactivate Matrix account…"
        } else {
            "Delete account on the server…"
        })
        .activatable(true)
        .build();
    del.add_css_class("error");
    let ctx_del = Arc::clone(&ctx);
    let dlg_c = base.dialog.clone();
    let tw_del = base.toasts.downgrade();
    del.connect_activated(move |_| {
        if is_matrix_acc {
            crate::prefs::show_matrix_deactivate_uiaa_dialog(
                Arc::clone(&ctx_del),
                account_id,
                tw_del.upgrade().as_ref().map(|t| t.upcast_ref::<gtk::Widget>()),
            );
        } else {
            show_delete_account(Arc::clone(&ctx_del), account_id, Some(&dlg_c));
        }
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
        480,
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
                    if let Some(mx) = core.backends.get_matrix(account_id)
                        && mx.online()
                        && let Some(client) = mx.client()
                    {
                        mx_auth::change_password(&client.http, &p1, true, None).await?;
                        return Ok::<(), ward_core::CoreError>(());
                    }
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
        480,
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

/// Nested Sub-Spaces tree breadcrumbs + Space Home overview (avatar, description,
/// suggested rooms, search-in-space, `m.space.parent` toggle).
pub fn show_space_home_dialog(ctx: Arc<AppContext>, account_id: i64, root_space_id: String) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Space Home",
        None,
        620,
        580,
        false,
    );

    // Breadcrumb trail: Vec<(space_id, display_name)>
    let trail: Rc<RefCell<Vec<(String, String)>>> =
        Rc::new(RefCell::new(vec![(root_space_id.clone(), root_space_id.clone())]));

    let crumbs_grp = base.group("", "");
    let crumbs_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    crumbs_box.set_margin_bottom(4);
    crumbs_grp.add(&crumbs_box);

    let overview_grp = base.group("Space Overview", "");
    let header_box = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    header_box.set_margin_top(4);
    header_box.set_margin_bottom(4);
    let av_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let meta_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    meta_box.set_hexpand(true);
    let title_lbl = gtk::Label::new(Some(&root_space_id));
    title_lbl.add_css_class("title-2");
    title_lbl.set_xalign(0.0);
    let topic_lbl = gtk::Label::new(None);
    topic_lbl.add_css_class("dim-label");
    topic_lbl.set_xalign(0.0);
    topic_lbl.set_wrap(true);
    meta_box.append(&title_lbl);
    meta_box.append(&topic_lbl);
    header_box.append(&av_box);
    header_box.append(&meta_box);
    overview_grp.add(&header_box);

    let search_entry = gtk::SearchEntry::builder()
        .placeholder_text("Search rooms and sub-spaces in this Space…")
        .build();
    overview_grp.add(&search_entry);

    let rooms_grp = base.group("Rooms &amp; Sub-Spaces", "");
    let room_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let cached_children: Rc<RefCell<Vec<ward_matrix::types::SpaceChildInfo>>> =
        Rc::new(RefCell::new(Vec::new()));

    let load_space: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));

    let render_children = {
        let b = base.clone();
        let rg = rooms_grp.clone();
        let rr = Rc::clone(&room_rows);
        let cc = Rc::clone(&cached_children);
        let se = search_entry.clone();
        let tr = Rc::clone(&trail);
        let ls = Rc::clone(&load_space);
        Rc::new(move || {
            for w in rr.borrow_mut().drain(..) {
                rg.remove(&w);
            }
            let cur_space_id = tr
                .borrow()
                .last()
                .map(|(id, _)| id.clone())
                .unwrap_or_default();
            let q = se.text().trim().to_lowercase();
            let items = cc.borrow();
            let mut count = 0usize;
            for ch in items.iter() {
                if ch.room_id == cur_space_id {
                    continue;
                }
                let name = ch
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&ch.room_id);
                let topic = ch.topic.as_deref().unwrap_or("");
                if !q.is_empty()
                    && !name.to_lowercase().contains(&q)
                    && !topic.to_lowercase().contains(&q)
                    && !ch.room_id.to_lowercase().contains(&q)
                {
                    continue;
                }
                count += 1;
                let is_subspace = ch.room_type.as_deref() == Some("m.space");
                let mut sub_parts = Vec::new();
                if is_subspace {
                    sub_parts.push("Sub-Space".to_string());
                } else {
                    sub_parts.push(format!("{} members", ch.num_joined_members));
                }
                if ch.suggested {
                    sub_parts.push("Suggested".to_string());
                }
                if !topic.is_empty() {
                    sub_parts.push(topic.to_string());
                }
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(name))
                    .subtitle(widgets::escape(&sub_parts.join(" · ")))
                    .build();

                let btns = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                btns.set_valign(gtk::Align::Center);

                // m.space.parent toggle
                let parent_btn = gtk::ToggleButton::with_label("Parent");
                parent_btn.set_tooltip_text(Some("Toggle m.space.parent link to this Space"));
                {
                    let b2 = b.clone();
                    let ch_id = ch.room_id.clone();
                    let sp_id = cur_space_id.clone();
                    let via = ch.via.clone();
                    parent_btn.connect_toggled(move |tb| {
                        let active = tb.is_active();
                        let core = Arc::clone(&b2.ctx.core);
                        let ch_id2 = ch_id.clone();
                        let sp_id2 = sp_id.clone();
                        let via2 = via.clone();
                        let b3 = b2.clone();
                        b2.ctx.spawn_bg_res(
                            async move {
                                let mx = core
                                    .backends
                                    .get_matrix(account_id)
                                    .filter(|m| m.online())
                                    .ok_or_else(|| {
                                        ward_core::CoreError::NotConnected("Not connected".into())
                                    })?;
                                let client = mx.client().ok_or_else(|| {
                                    ward_core::CoreError::NotConnected(
                                        "Matrix client offline".into(),
                                    )
                                })?;
                                let content = if active {
                                    serde_json::json!({ "via": via2, "canonical": true })
                                } else {
                                    serde_json::json!({})
                                };
                                mx_rooms::set_room_state(
                                    &client.http,
                                    &ch_id2,
                                    "m.space.parent",
                                    &sp_id2,
                                    &content,
                                )
                                .await?;
                                Ok(())
                            },
                            move |_| {
                                b3.toast(if active {
                                    "m.space.parent linked"
                                } else {
                                    "m.space.parent unlinked"
                                });
                            },
                        );
                    });
                }
                btns.append(&parent_btn);

                if is_subspace {
                    let open_sub = gtk::Button::with_label("Open →");
                    open_sub.add_css_class("suggested-action");
                    let tr2 = Rc::clone(&tr);
                    let ch_id = ch.room_id.clone();
                    let ch_name = name.to_string();
                    let ls2 = Rc::clone(&ls);
                    open_sub.connect_clicked(move |_| {
                        tr2.borrow_mut().push((ch_id.clone(), ch_name.clone()));
                        if let Some(f) = ls2.borrow().as_ref() {
                            f();
                        }
                    });
                    btns.append(&open_sub);
                } else {
                    let peek_btn = gtk::Button::with_label("Peek");
                    let ctx_p = Arc::clone(&b.ctx);
                    let ch_id_p = ch.room_id.clone();
                    peek_btn.connect_clicked(move |_| {
                        show_room_peek_dialog(Arc::clone(&ctx_p), account_id, ch_id_p.clone());
                    });
                    btns.append(&peek_btn);

                    let join_btn = gtk::Button::with_label("Join");
                    join_btn.add_css_class("suggested-action");
                    let b2 = b.clone();
                    let ch_id_j = ch.room_id.clone();
                    let via_j = ch.via.clone();
                    join_btn.connect_clicked(move |_| {
                        let core = Arc::clone(&b2.ctx.core);
                        let ch_id2 = ch_id_j.clone();
                        let via2 = via_j.clone();
                        let b3 = b2.clone();
                        b2.ctx.spawn_bg_res(
                            async move {
                                let mx = core
                                    .backends
                                    .get_matrix(account_id)
                                    .filter(|m| m.online())
                                    .ok_or_else(|| {
                                        ward_core::CoreError::NotConnected("Not connected".into())
                                    })?;
                                let (rid, _chat) = mx.join_room_with_via(&ch_id2, &via2).await?;
                                Ok::<_, ward_core::CoreError>(rid)
                            },
                            move |_| b3.toast("Joined room"),
                        );
                    });
                    btns.append(&join_btn);
                }

                row.add_suffix(&btns);
                rg.add(&row);
                rr.borrow_mut().push(row.upcast());
            }
            if count == 0 {
                let empty = adw::ActionRow::builder()
                    .title("No matching rooms in this Space")
                    .build();
                rg.add(&empty);
                rr.borrow_mut().push(empty.upcast());
            }
        })
    };

    let load_fn = {
        let b = base.clone();
        let tr = Rc::clone(&trail);
        let cb = crumbs_box.clone();
        let tl = title_lbl.clone();
        let tpl = topic_lbl.clone();
        let ab = av_box.clone();
        let cc = Rc::clone(&cached_children);
        let rc = Rc::clone(&render_children);
        let ls = Rc::clone(&load_space);
        Rc::new(move || {
            while let Some(c) = cb.first_child() {
                cb.remove(&c);
            }
            let trail_snap = tr.borrow().clone();
            for (idx, (sid, sname)) in trail_snap.iter().enumerate() {
                if idx > 0 {
                    cb.append(&gtk::Label::new(Some("›")));
                }
                let btn = gtk::Button::with_label(sname);
                btn.add_css_class("flat");
                if idx + 1 == trail_snap.len() {
                    btn.set_sensitive(false);
                }
                let tr2 = Rc::clone(&tr);
                let ls2 = Rc::clone(&ls);
                let target_len = idx + 1;
                btn.connect_clicked(move |_| {
                    tr2.borrow_mut().truncate(target_len);
                    if let Some(f) = ls2.borrow().as_ref() {
                        f();
                    }
                });
                cb.append(&btn);
                let _ = sid;
            }

            let cur_id = trail_snap
                .last()
                .map(|(id, _)| id.clone())
                .unwrap_or_default();
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let tl2 = tl.clone();
            let tpl2 = tpl.clone();
            let ab2 = ab.clone();
            let cc2 = Rc::clone(&cc);
            let rc2 = Rc::clone(&rc);
            let cur_id_cb = cur_id.clone();
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(account_id)
                        .filter(|m| m.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    let client = mx.client().ok_or_else(|| {
                        ward_core::CoreError::NotConnected("Matrix client offline".into())
                    })?;
                    let hier =
                        mx_rooms::get_space_hierarchy(&client.http, &cur_id, Some(1), Some(50), None)
                            .await?;
                    Ok::<_, ward_core::CoreError>(hier.rooms)
                },
                move |res| match res {
                    Ok(rooms) => {
                        if let Some(root_info) =
                            rooms.iter().find(|r| r.room_id == cur_id_cb)
                        {
                            let rname = root_info
                                .name
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&cur_id_cb);
                            tl2.set_text(rname);
                            tpl2.set_text(root_info.topic.as_deref().unwrap_or(""));
                            while let Some(c) = ab2.first_child() {
                                ab2.remove(&c);
                            }
                            let av = Avatar::new(56, rname, "", None);
                            ab2.append(av.widget());
                        }
                        *cc2.borrow_mut() = rooms;
                        rc2();
                    }
                    Err(e) => b2.toast(&e.to_string()),
                },
            );
        })
    };
    *load_space.borrow_mut() = Some(Rc::clone(&load_fn) as Rc<dyn Fn()>);
    {
        let rc = Rc::clone(&render_children);
        search_entry.connect_search_changed(move |_| rc());
    }
    load_fn();

    if let Some(win) = ctx.window() {
        base.present(Some(&win));
    }
}

/// Preview a `world_readable` Matrix room without joining (`peek_room_state` + `peek_room_messages`).
pub fn show_room_peek_dialog(ctx: Arc<AppContext>, account_id: i64, room_id_or_alias: String) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        &format!("Peek Room — {room_id_or_alias}"),
        Some("Join Room"),
        540,
        520,
        false,
    );

    let info_grp = base.group("Room Preview (World Readable)", "");
    let name_row = adw::ActionRow::builder()
        .title("Loading room state…")
        .build();
    info_grp.add(&name_row);

    let msg_grp = base.group("Recent Messages", "");
    let resolved_room_id: Rc<RefCell<String>> = Rc::new(RefCell::new(room_id_or_alias.clone()));

    {
        let core = Arc::clone(&ctx.core);
        let nr = name_row.clone();
        let mg = msg_grp.clone();
        let r_ref = Rc::clone(&resolved_room_id);
        let target = room_id_or_alias.clone();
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
                let rid = if target.starts_with('#') {
                    mx_rooms::resolve_room_alias(&client.http, &target)
                        .await?
                        .room_id
                } else {
                    target
                };
                let state = mx.peek_room_state(&rid).await.unwrap_or_default();
                let msgs = mx
                    .peek_room_messages(&rid, None, None, "b", Some(25), None)
                    .await?;
                Ok::<_, ward_core::CoreError>((rid, state, msgs.chunk))
            },
            move |res| match res {
                Ok((rid, state, chunk)) => {
                    *r_ref.borrow_mut() = rid.clone();
                    let mut rname = rid.clone();
                    let mut rtopic = String::new();
                    for ev in &state {
                        match ev.event_type.as_str() {
                            "m.room.name" => {
                                if let Some(n) = ev
                                    .content
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                {
                                    rname = n.to_string();
                                }
                            }
                            "m.room.topic" => {
                                if let Some(t) = ev
                                    .content
                                    .get("topic")
                                    .and_then(|v| v.as_str())
                                {
                                    rtopic = t.to_string();
                                }
                            }
                            _ => {}
                        }
                    }
                    nr.set_title(&widgets::escape(&rname));
                    nr.set_subtitle(&widgets::escape(&rtopic));

                    if chunk.is_empty() {
                        let empty = adw::ActionRow::builder()
                            .title("No readable messages")
                            .build();
                        mg.add(&empty);
                    } else {
                        for ev in chunk.into_iter().rev() {
                            if ev.event_type != "m.room.message" {
                                continue;
                            }
                            let sender = ev.sender.as_deref().unwrap_or("unknown");
                            let body = ev
                                .content
                                .get("body")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let row = adw::ActionRow::builder()
                                .title(widgets::escape(sender))
                                .subtitle(widgets::escape(body))
                                .build();
                            mg.add(&row);
                        }
                    }
                }
                Err(e) => {
                    nr.set_title("Cannot peek room");
                    nr.set_subtitle(&widgets::escape(&e.to_string()));
                }
            },
        );
    }

    if let Some(btn) = &base.action_button {
        let b_c = base.clone();
        let r_ref = Rc::clone(&resolved_room_id);
        btn.connect_clicked(move |_| {
            let rid = r_ref.borrow().clone();
            let core = Arc::clone(&b_c.ctx.core);
            let b2 = b_c.clone();
            b_c.ctx.spawn_bg_res(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(account_id)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    let joined = mx.join_room(&rid).await?;
                    let _ = mx.hydrate_room(&joined).await?;
                    Ok(())
                },
                move |_| {
                    b2.toast("Joined room");
                    b2.close();
                },
            );
        });
    }

    if let Some(win) = ctx.window() {
        base.present(Some(&win));
    }
}

/// Knock ("Ask to Join") dialog for restricted/knock Matrix rooms.
pub fn show_knock_room_dialog(ctx: Arc<AppContext>, account_id: i64, room_id_or_alias: String) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Ask to Join Room (Knock)",
        Some("Ask to Join"),
        420,
        280,
        false,
    );
    let grp = base.group(
        &format!("Request access to {room_id_or_alias}"),
        "Send a knock request to the room moderators with an optional reason",
    );
    let reason_row = adw::EntryRow::builder()
        .title("Reason (optional)")
        .build();
    grp.add(&reason_row);

    if let Some(btn) = &base.action_button {
        let b_c = base.clone();
        let target = room_id_or_alias.clone();
        btn.connect_clicked(move |_| {
            let reason = reason_row.text().trim().to_string();
            let core = Arc::clone(&b_c.ctx.core);
            let t2 = target.clone();
            let b2 = b_c.clone();
            b_c.ctx.spawn_bg_res(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(account_id)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    let client = mx.client().ok_or_else(|| {
                        ward_core::CoreError::NotConnected("Matrix client offline".into())
                    })?;
                    let r_opt = if reason.is_empty() {
                        None
                    } else {
                        Some(reason.as_str())
                    };
                    mx_rooms::knock_room(&client.http, &t2, &[], r_opt).await?;
                    Ok(())
                },
                move |_| {
                    b2.toast("Knock request sent");
                    b2.close();
                },
            );
        });
    }

    if let Some(win) = ctx.window() {
        base.present(Some(&win));
    }
}
