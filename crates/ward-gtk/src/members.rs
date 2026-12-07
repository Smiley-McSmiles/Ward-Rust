//! MUC occupant panel (`MembersPanel`) sorted by role/affiliation, with kick/ban/role/affiliation actions.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::{gio, glib, pango};
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::{ChatRuntime, CoreEvent, MucOccupant};
use ward_storage::colors;

use crate::context::AppContext;
use crate::style;
use crate::widgets::{self, Avatar};

fn role_title(role: &str) -> &'static str {
    match role {
        "moderator" => "Moderators",
        "participant" => "Members",
        "visitor" => "Visitors",
        _ => "Others",
    }
}

#[derive(Clone)]
pub struct MembersPanel {
    ctx: Arc<AppContext>,
    root: gtk::Box,
    count: gtk::Label,
    filter: gtk::SearchEntry,
    list: gtk::ListBox,
    chat_id: Rc<RefCell<Option<i64>>>,
    occupants: Rc<RefCell<Vec<MucOccupant>>>,
    selected: Rc<RefCell<Option<MucOccupant>>>,
    on_mention: Rc<RefCell<Option<Rc<dyn Fn(&str)>>>>,
}

impl MembersPanel {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("members-panel");

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        head.set_margin_start(12);
        head.set_margin_end(6);
        head.set_margin_top(8);
        head.set_margin_bottom(4);
        let count = gtk::Label::new(None);
        count.set_xalign(0.0);
        count.set_hexpand(true);
        count.add_css_class("heading");
        head.append(&count);
        root.append(&head);

        let filter = gtk::SearchEntry::builder()
            .placeholder_text("Filter")
            .margin_start(8)
            .margin_end(8)
            .margin_bottom(4)
            .build();
        root.append(&filter);

        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .build();
        list.add_css_class("navigation-sidebar");
        let sc = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build();
        root.append(&sc);

        let panel = Self {
            ctx,
            root,
            count,
            filter,
            list,
            chat_id: Rc::new(RefCell::new(None)),
            occupants: Rc::new(RefCell::new(Vec::new())),
            selected: Rc::new(RefCell::new(None)),
            on_mention: Rc::new(RefCell::new(None)),
        };
        panel.setup_actions();
        let p = panel.clone();
        panel.filter.connect_search_changed(move |_| p.refresh());
        let p = panel.clone();
        panel.list.connect_row_activated(move |_, row| p.on_activated(row));
        panel
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn set_on_mention(&self, cb: impl Fn(&str) + 'static) {
        *self.on_mention.borrow_mut() = Some(Rc::new(cb));
    }

    pub fn set_chat(&self, chat_id: Option<i64>) {
        *self.chat_id.borrow_mut() = chat_id;
        if !self.filter.text().is_empty() {
            self.filter.set_text("");
        }
        self.refresh();
    }

    pub fn on_core_event(&self, ev: &CoreEvent) {
        if let CoreEvent::OccupantsChanged { chat_id } = ev
            && *self.chat_id.borrow() == Some(*chat_id)
        {
            self.refresh();
        }
    }

    pub fn refresh(&self) {
        widgets::clear_listbox(&self.list);
        self.occupants.borrow_mut().clear();

        let Some(cid) = *self.chat_id.borrow() else {
            self.count.set_text("");
            return;
        };
        let Some(chat) = self.ctx.core.chats.get(cid) else {
            self.count.set_text("");
            return;
        };
        let mut occs = self
            .ctx
            .core
            .muc
            .list_occupants(chat.row.account_id, &chat.row.jid);
        self.count.set_text(&format!("{} here", occs.len()));

        let q = self.filter.text().trim().to_lowercase();
        if !q.is_empty() {
            occs.retain(|o| {
                o.nick.to_lowercase().contains(&q) || o.real_jid.to_lowercase().contains(&q)
            });
        }

        let mut last_role = String::new();
        let nick_colors = self.ctx.core.settings.get_bool("appearance.nick_colors");
        let dark = style::is_dark();

        for o in occs {
            if o.role != last_role {
                last_role = o.role.clone();
                let header = gtk::ListBoxRow::builder()
                    .activatable(false)
                    .selectable(false)
                    .build();
                let lbl = gtk::Label::new(Some(role_title(&o.role)));
                lbl.set_xalign(0.0);
                lbl.add_css_class("role-header");
                header.set_child(Some(&lbl));
                self.list.append(&header);
            }

            let row = self.build_row(&o, nick_colors, dark);
            let idx = self.occupants.borrow().len();
            unsafe {
                row.set_data("ward_occ_idx", idx);
            }
            self.occupants.borrow_mut().push(o);
            self.list.append(&row);
        }
    }

    fn build_row(&self, o: &MucOccupant, nick_colors: bool, dark: bool) -> gtk::ListBoxRow {
        let row = gtk::ListBoxRow::new();
        let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        box_.set_margin_start(4);
        box_.set_margin_end(4);
        box_.set_margin_top(2);
        box_.set_margin_bottom(2);

        let av = Avatar::new(28, &o.nick, &o.avatar, Some(&o.show));
        box_.append(av.widget());

        let texts = gtk::Box::new(gtk::Orientation::Vertical, 0);
        texts.set_hexpand(true);
        texts.set_valign(gtk::Align::Center);

        let name = gtk::Label::new(None);
        name.set_xalign(0.0);
        name.set_ellipsize(pango::EllipsizeMode::End);
        let disp = if o.is_self {
            format!("{} (you)", widgets::escape(&o.nick))
        } else {
            widgets::escape(&o.nick)
        };
        if nick_colors {
            let hex = colors::hex_color(&o.nick, dark);
            name.set_markup(&format!("<span foreground='{hex}'>{disp}</span>"));
        } else {
            name.set_markup(&disp);
        }
        texts.append(&name);

        if !o.status.is_empty() {
            let st = gtk::Label::new(Some(&o.status));
            st.set_xalign(0.0);
            st.add_css_class("dim-label");
            st.add_css_class("caption");
            st.set_ellipsize(pango::EllipsizeMode::End);
            texts.append(&st);
        }
        box_.append(&texts);

        if matches!(o.affiliation.as_str(), "owner" | "admin") {
            let hat = gtk::Label::new(Some(if o.affiliation == "owner" {
                "Owner"
            } else {
                "Admin"
            }));
            hat.add_css_class("hat");
            hat.set_valign(gtk::Align::Center);
            box_.append(&hat);
        }
        for h in o.hats.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let hat = gtk::Label::new(Some(h));
            hat.add_css_class("hat");
            hat.set_valign(gtk::Align::Center);
            box_.append(&hat);
        }
        row.set_child(Some(&box_));
        if !o.real_jid.is_empty() {
            row.set_tooltip_text(Some(&o.real_jid));
        }
        row
    }

    fn setup_actions(&self) {
        let group = gio::SimpleActionGroup::new();
        let add_act = |name: &str, f: Box<dyn Fn(&Self, &MucOccupant)>| {
            let a = gio::SimpleAction::new(name, None);
            let p = self.clone();
            a.connect_activate(move |_, _| {
                if let Some(occ) = p.selected.borrow().clone() {
                    f(&p, &occ);
                }
            });
            group.add_action(&a);
        };

        add_act(
            "mention",
            Box::new(|p, o| {
                if let Some(cb) = p.on_mention.borrow().as_ref() {
                    cb(&format!("{}: ", o.nick));
                }
            }),
        );
        add_act(
            "message",
            Box::new(|p, o| {
                if let Some(chat) = p.current_chat() {
                    let core = Arc::clone(&p.ctx.core);
                    let ctx = Arc::clone(&p.ctx);
                    let pm_jid = format!("{}/{}", chat.row.jid, o.nick);
                    let pm_name = format!(
                        "{} ({})",
                        o.nick,
                        if chat.row.name.is_empty() {
                            &chat.row.jid
                        } else {
                            &chat.row.name
                        }
                    );
                    let aid = chat.row.account_id;
                    p.ctx.spawn_bg_res(
                        async move {
                            core.chats
                                .get_or_create(aid, &pm_jid, "pm", &pm_name, true, false)
                                .await
                        },
                        move |pm| ctx.open_chat(pm.row.id, None),
                    );
                }
            }),
        );
        add_act(
            "details",
            Box::new(|p, o| {
                if let Some(chat) = p.current_chat()
                    && !o.real_jid.is_empty()
                {
                    let core = Arc::clone(&p.ctx.core);
                    let ctx = Arc::clone(&p.ctx);
                    let aid = chat.row.account_id;
                    let rj = o.real_jid.clone();
                    p.ctx.spawn_bg_res(
                        async move { core.chats.get_or_create(aid, &rj, "chat", "", true, false).await },
                        move |c| ctx.open_details(c.row.id),
                    );
                }
            }),
        );
        add_act("voice", Box::new(|p, o| p.set_role(o, "participant")));
        add_act("mute", Box::new(|p, o| p.set_role(o, "visitor")));
        add_act("moderator", Box::new(|p, o| p.set_role(o, "moderator")));
        add_act("member", Box::new(|p, o| p.set_affiliation(o, "member")));
        add_act("unmember", Box::new(|p, o| p.set_affiliation(o, "none")));
        add_act("admin", Box::new(|p, o| p.set_affiliation(o, "admin")));
        add_act("owner", Box::new(|p, o| p.set_affiliation(o, "owner")));
        add_act("kick", Box::new(|p, o| p.kick(o)));
        add_act("ban", Box::new(|p, o| p.ban(o)));

        self.root.insert_action_group("member", Some(&group));
    }

    fn current_chat(&self) -> Option<ChatRuntime> {
        let cid = (*self.chat_id.borrow())?;
        self.ctx.core.chats.get(cid)
    }

    fn on_activated(&self, row: &gtk::ListBoxRow) {
        let Some(idx) = (unsafe { row.data::<usize>("ward_occ_idx").map(|p| *p.as_ref()) }) else {
            return;
        };
        let Some(o) = self.occupants.borrow().get(idx).cloned() else {
            return;
        };
        let Some(chat) = self.current_chat() else {
            return;
        };
        *self.selected.borrow_mut() = Some(o.clone());

        let menu = gio::Menu::new();
        let sec1 = gio::Menu::new();
        if !o.is_self {
            sec1.append(Some("Mention"), Some("member.mention"));
            sec1.append(Some("Message privately"), Some("member.message"));
        }
        if !o.real_jid.is_empty() {
            sec1.append(Some("Details"), Some("member.details"));
        }
        menu.append_section(None, &sec1);

        let sec2 = gio::Menu::new();
        let mine_role = chat.our_role.as_str();
        let mine_aff = chat.our_affiliation.as_str();
        if !o.is_self
            && mine_role == "moderator"
            && !matches!(o.affiliation.as_str(), "owner" | "admin")
        {
            if o.role == "visitor" {
                sec2.append(Some("Allow to write"), Some("member.voice"));
            } else if o.role == "participant" {
                sec2.append(Some("Mute"), Some("member.mute"));
                if matches!(mine_aff, "owner" | "admin") {
                    sec2.append(Some("Make moderator"), Some("member.moderator"));
                }
            }
            sec2.append(Some("Remove from group…"), Some("member.kick"));
        }
        if !o.is_self && !o.real_jid.is_empty() && matches!(mine_aff, "owner" | "admin") {
            if o.affiliation == "none" || o.affiliation.is_empty() {
                sec2.append(Some("Make member"), Some("member.member"));
            } else if o.affiliation == "member" {
                sec2.append(Some("Remove membership"), Some("member.unmember"));
            }
            if mine_aff == "owner" && o.affiliation != "admin" {
                sec2.append(Some("Make admin"), Some("member.admin"));
            }
            if mine_aff == "owner" && o.affiliation != "owner" {
                sec2.append(Some("Make owner"), Some("member.owner"));
            }
            if o.affiliation != "owner" || mine_aff == "owner" {
                sec2.append(Some("Ban…"), Some("member.ban"));
            }
        }
        menu.append_section(None, &sec2);

        let pop = gtk::PopoverMenu::from_model(Some(&menu));
        pop.set_parent(row);
        pop.connect_closed(|p| {
            let p_c = p.clone();
            glib::idle_add_local_once(move || {
                if p_c.parent().is_some() {
                    p_c.unparent();
                }
            });
        });
        pop.popup();
    }

    fn set_role(&self, o: &MucOccupant, role: &str) {
        let Some(chat) = self.current_chat() else {
            return;
        };
        let core = Arc::clone(&self.ctx.core);
        let aid = chat.row.account_id;
        let rj = chat.row.jid.clone();
        let nick = o.nick.clone();
        let role_s = role.to_string();
        self.ctx.spawn_bg_res(
            async move {
                let sess = core
                    .sessions
                    .get(aid)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                core.muc.set_role(&sess, &rj, &nick, &role_s, "").await
            },
            |_| {},
        );
    }

    fn set_affiliation(&self, o: &MucOccupant, aff: &str) {
        let Some(chat) = self.current_chat() else {
            return;
        };
        if o.real_jid.is_empty() {
            return;
        }
        let core = Arc::clone(&self.ctx.core);
        let aid = chat.row.account_id;
        let rj = chat.row.jid.clone();
        let rjid = o.real_jid.clone();
        let aff_s = aff.to_string();
        self.ctx.spawn_bg_res(
            async move {
                let sess = core
                    .sessions
                    .get(aid)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                core.muc
                    .set_affiliation(&sess, &rj, &rjid, &aff_s, "")
                    .await
            },
            |_| {},
        );
    }

    fn kick(&self, o: &MucOccupant) {
        let Some(chat) = self.current_chat() else {
            return;
        };
        let entry = gtk::Entry::builder()
            .placeholder_text("Reason (optional)")
            .build();
        let ctx = Arc::clone(&self.ctx);
        let nick = o.nick.clone();
        let aid = chat.row.account_id;
        let rj = chat.row.jid.clone();
        widgets::alert(
            Some(&self.root),
            &format!("Remove {}?", o.nick),
            "They can join again unless you ban them.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("go", "Remove", adw::ResponseAppearance::Destructive),
            ],
            Some(&entry.clone()),
            move |resp| {
                if resp == "go" {
                    let reason = entry.text().to_string();
                    let core = Arc::clone(&ctx.core);
                    ctx.spawn_bg_res(
                        async move {
                            let sess = core
                                .sessions
                                .get(aid)
                                .filter(|s| s.online())
                                .ok_or_else(|| {
                                    ward_core::CoreError::NotConnected("Not connected".into())
                                })?;
                            core.muc.kick(&sess, &rj, &nick, &reason).await
                        },
                        |_| {},
                    );
                }
            },
        );
    }

    fn ban(&self, o: &MucOccupant) {
        let Some(chat) = self.current_chat() else {
            return;
        };
        if o.real_jid.is_empty() {
            return;
        }
        let entry = gtk::Entry::builder()
            .placeholder_text("Reason (optional)")
            .build();
        let ctx = Arc::clone(&self.ctx);
        let rjid = o.real_jid.clone();
        let aid = chat.row.account_id;
        let rj = chat.row.jid.clone();
        widgets::alert(
            Some(&self.root),
            &format!("Ban {}?", o.nick),
            "They can't join again until you lift the ban.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("go", "Ban", adw::ResponseAppearance::Destructive),
            ],
            Some(&entry.clone()),
            move |resp| {
                if resp == "go" {
                    let reason = entry.text().to_string();
                    let core = Arc::clone(&ctx.core);
                    ctx.spawn_bg_res(
                        async move {
                            let sess = core
                                .sessions
                                .get(aid)
                                .filter(|s| s.online())
                                .ok_or_else(|| {
                                    ward_core::CoreError::NotConnected("Not connected".into())
                                })?;
                            core.muc
                                .set_affiliation(&sess, &rj, &rjid, "outcast", &reason)
                                .await
                        },
                        |_| {},
                    );
                }
            },
        );
    }
}

pub fn show_members_dialog(ctx: Arc<AppContext>, chat_id: i64) {
    let dlg = adw::Dialog::builder()
        .title("Members")
        .content_width(360)
        .content_height(560)
        .build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    let panel = MembersPanel::new(Arc::clone(&ctx));
    panel.set_chat(Some(chat_id));
    tv.set_content(Some(panel.widget()));
    dlg.set_child(Some(&tv));
    dlg.present(ctx.window().as_ref());
}
