//! Unified right-hand RoomInspector side pane:
//! - XMPP: Members + Files
//! - Matrix: Members (with Knock approval queue) + Threads + Pinned + Files + Widgets

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::pango;
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::{AttachmentRow, ChatRuntime, CoreEvent, MessageRow, Protocol};

use super::threads_panel::ThreadsPanel;
use crate::context::AppContext;
use crate::members::MembersPanel;
use crate::widgets;

#[derive(Clone)]
pub struct RoomInspector {
    inner: Rc<InspectorInner>,
}

struct InspectorInner {
    ctx: Arc<AppContext>,
    root: gtk::Box,
    tab_bar: gtk::Box,
    stack: gtk::Stack,
    btn_members: gtk::ToggleButton,
    btn_threads: gtk::ToggleButton,
    btn_pinned: gtk::ToggleButton,
    btn_files: gtk::ToggleButton,
    btn_widgets: gtk::ToggleButton,

    knock_box: gtk::Box,
    knock_list: gtk::ListBox,
    members_panel: MembersPanel,
    threads_panel: ThreadsPanel,
    pinned_list: gtk::ListBox,
    pinned_empty: gtk::Label,
    files_list: gtk::ListBox,
    files_empty: gtk::Label,
    files_items: RefCell<Vec<(i64, i64, i64, AttachmentRow)>>,
    widgets_list: gtk::ListBox,
    widgets_empty: gtk::Label,

    chat: RefCell<Option<ChatRuntime>>,
    on_jump_to: RefCell<Option<Rc<dyn Fn(&str)>>>,
    on_pinned_changed: RefCell<Option<Rc<dyn Fn()>>>,
}

impl RoomInspector {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .width_request(260)
            .vexpand(true)
            .build();

        let tab_bar = gtk::Box::builder()
            .spacing(2)
            .margin_start(6)
            .margin_end(6)
            .margin_top(6)
            .margin_bottom(4)
            .halign(gtk::Align::Center)
            .css_classes(["linked"])
            .build();

        let mk_tab = |icon: &str, tip: &str| {
            gtk::ToggleButton::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .css_classes(["flat"])
                .build()
        };
        let btn_members = mk_tab("ward-members-symbolic", "Members");
        let btn_threads = mk_tab("ward-chat-symbolic", "Threads");
        let btn_pinned = mk_tab("ward-pin-symbolic", "Pinned messages");
        let btn_files = mk_tab("folder-documents-symbolic", "Files & Media");
        let btn_widgets = mk_tab("applications-system-symbolic", "Widgets");

        btn_threads.set_group(Some(&btn_members));
        btn_pinned.set_group(Some(&btn_members));
        btn_files.set_group(Some(&btn_members));
        btn_widgets.set_group(Some(&btn_members));
        btn_members.set_active(true);

        tab_bar.append(&btn_members);
        tab_bar.append(&btn_threads);
        tab_bar.append(&btn_pinned);
        tab_bar.append(&btn_files);
        tab_bar.append(&btn_widgets);
        root.append(&tab_bar);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .vexpand(true)
            .hexpand(true)
            .build();
        root.append(&stack);

        // 1. Members tab (Knock approval queue + MembersPanel)
        let members_page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .vexpand(true)
            .build();
        let knock_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .margin_start(8)
            .margin_end(8)
            .margin_top(6)
            .visible(false)
            .build();
        let knock_hdr = gtk::Label::builder()
            .label("Knock Requests")
            .xalign(0.0)
            .css_classes(["heading", "caption"])
            .build();
        let knock_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        knock_box.append(&knock_hdr);
        knock_box.append(&knock_list);
        members_page.append(&knock_box);

        let members_panel = MembersPanel::new(Arc::clone(&ctx));
        members_panel.widget().set_vexpand(true);
        members_page.append(members_panel.widget());
        stack.add_named(&members_page, Some("members"));

        // 2. Threads tab
        let threads_panel = ThreadsPanel::new(Arc::clone(&ctx));
        stack.add_named(threads_panel.widget(), Some("threads"));

        // 3. Pinned tab
        let pinned_page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        let pinned_hdr_box = gtk::Box::builder().spacing(6).build();
        let pinned_hdr = gtk::Label::builder()
            .label("Pinned Messages")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();
        let pinned_refresh = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .css_classes(["flat", "circular"])
            .tooltip_text("Refresh pinned messages")
            .build();
        pinned_hdr_box.append(&pinned_hdr);
        pinned_hdr_box.append(&pinned_refresh);
        pinned_page.append(&pinned_hdr_box);
        let pinned_empty = gtk::Label::builder()
            .label("No pinned messages.")
            .css_classes(["dim-label", "caption"])
            .margin_top(20)
            .visible(false)
            .build();
        pinned_page.append(&pinned_empty);
        let pinned_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let pinned_sc = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&pinned_list)
            .build();
        pinned_page.append(&pinned_sc);
        stack.add_named(&pinned_page, Some("pinned"));

        // 4. Files tab
        let files_page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        let files_hdr = gtk::Label::builder()
            .label("Files & Media")
            .xalign(0.0)
            .css_classes(["heading"])
            .build();
        files_page.append(&files_hdr);
        let files_empty = gtk::Label::builder()
            .label("No files shared in this conversation.")
            .css_classes(["dim-label", "caption"])
            .margin_top(20)
            .visible(false)
            .build();
        files_page.append(&files_empty);
        let files_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .activate_on_single_click(true)
            .css_classes(["boxed-list"])
            .build();
        let files_sc = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&files_list)
            .build();
        files_page.append(&files_sc);
        stack.add_named(&files_page, Some("files"));

        // 5. Widgets tab
        let widgets_page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        let wid_hdr_box = gtk::Box::builder().spacing(6).build();
        let wid_hdr = gtk::Label::builder()
            .label("Room Widgets")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();
        let add_widget_btn = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .css_classes(["flat", "circular"])
            .tooltip_text("Add widget…")
            .build();
        wid_hdr_box.append(&wid_hdr);
        wid_hdr_box.append(&add_widget_btn);
        widgets_page.append(&wid_hdr_box);
        let widgets_empty = gtk::Label::builder()
            .label("No widgets configured in this room.")
            .css_classes(["dim-label", "caption"])
            .margin_top(20)
            .visible(false)
            .build();
        widgets_page.append(&widgets_empty);
        let widgets_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let widgets_sc = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&widgets_list)
            .build();
        widgets_page.append(&widgets_sc);
        stack.add_named(&widgets_page, Some("widgets"));

        stack.set_visible_child_name("members");

        let inner = Rc::new(InspectorInner {
            ctx,
            root,
            tab_bar,
            stack: stack.clone(),
            btn_members: btn_members.clone(),
            btn_threads: btn_threads.clone(),
            btn_pinned: btn_pinned.clone(),
            btn_files: btn_files.clone(),
            btn_widgets: btn_widgets.clone(),
            knock_box,
            knock_list,
            members_panel,
            threads_panel,
            pinned_list,
            pinned_empty,
            files_list: files_list.clone(),
            files_empty,
            files_items: RefCell::new(Vec::new()),
            widgets_list,
            widgets_empty,
            chat: RefCell::new(None),
            on_jump_to: RefCell::new(None),
            on_pinned_changed: RefCell::new(None),
        });

        for (btn, name) in [
            (&btn_members, "members"),
            (&btn_threads, "threads"),
            (&btn_pinned, "pinned"),
            (&btn_files, "files"),
            (&btn_widgets, "widgets"),
        ] {
            let iw = Rc::downgrade(&inner);
            let tab = name.to_string();
            btn.connect_toggled(move |b| {
                if b.is_active()
                    && let Some(i) = iw.upgrade()
                {
                    i.stack.set_visible_child_name(&tab);
                    match tab.as_str() {
                        "members" => i.refresh_knocks(),
                        "threads" => i.threads_panel.refresh(),
                        "pinned" => i.refresh_pinned(),
                        "files" => i.refresh_files(),
                        "widgets" => i.refresh_widgets(),
                        _ => {}
                    }
                }
            });
        }

        {
            let iw = Rc::downgrade(&inner);
            pinned_refresh.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.refresh_pinned();
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            files_list.connect_row_activated(move |_, row| {
                let idx = row.index();
                if idx >= 0
                    && let Some(i) = iw.upgrade()
                    && let Some((aid, cid, mid, att)) =
                        i.files_items.borrow().get(idx as usize).cloned()
                {
                    i.open_or_download_attachment(aid, cid, mid, att);
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            add_widget_btn.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.show_add_widget_dialog();
                }
            });
        }

        Self { inner }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.inner.root
    }

    pub fn set_on_mention(&self, cb: impl Fn(&str) + 'static) {
        self.inner.members_panel.set_on_mention(cb);
    }

    pub fn set_on_jump_to(&self, cb: impl Fn(&str) + 'static) {
        let rc: Rc<dyn Fn(&str)> = Rc::new(cb);
        *self.inner.on_jump_to.borrow_mut() = Some(Rc::clone(&rc));
        self.inner.threads_panel.set_on_jump_to(move |id| rc(id));
    }

    pub fn set_on_pinned_changed(&self, cb: impl Fn() + 'static) {
        *self.inner.on_pinned_changed.borrow_mut() = Some(Rc::new(cb));
    }

    pub fn set_chat(&self, chat: Option<ChatRuntime>) {
        *self.inner.chat.borrow_mut() = chat.clone();
        self.inner
            .members_panel
            .set_chat(chat.as_ref().filter(|c| c.is_group()).map(|c| c.row.id));
        self.inner.threads_panel.set_chat(chat.clone());

        let is_matrix = chat.as_ref().is_some_and(|c| {
            self.inner
                .ctx
                .core
                .accounts
                .get(c.row.account_id)
                .is_some_and(|a| a.row.protocol == Protocol::Matrix)
        });
        let is_group = chat.as_ref().is_some_and(|c| c.is_group());

        self.inner.btn_members.set_visible(is_group);
        self.inner.btn_threads.set_visible(is_matrix);
        self.inner.btn_pinned.set_visible(is_matrix);
        self.inner.btn_files.set_visible(true);
        self.inner.btn_widgets.set_visible(is_matrix);
        self.inner.tab_bar.set_visible(chat.is_some());

        if !is_group && is_matrix {
            self.inner.btn_threads.set_active(true);
        } else if is_group {
            self.inner.btn_members.set_active(true);
        } else {
            self.inner.btn_files.set_active(true);
        }

        self.inner.refresh_knocks();
        self.inner.refresh_pinned();
        self.inner.refresh_files();
        self.inner.refresh_widgets();
    }

    pub fn open_thread(&self, thread_root_id: &str) {
        self.inner.btn_threads.set_active(true);
        self.inner.stack.set_visible_child_name("threads");
        self.inner.threads_panel.open_thread(thread_root_id);
    }

    pub fn open_pinned(&self) {
        self.inner.btn_pinned.set_active(true);
        self.inner.stack.set_visible_child_name("pinned");
        self.inner.refresh_pinned();
    }

    pub fn refresh(&self) {
        self.inner.members_panel.refresh();
        self.inner.threads_panel.refresh();
        self.inner.refresh_knocks();
        self.inner.refresh_pinned();
        self.inner.refresh_files();
        self.inner.refresh_widgets();
    }

    pub fn on_core_event(&self, ev: &CoreEvent) {
        self.inner.members_panel.on_core_event(ev);
        self.inner.threads_panel.on_core_event(ev);
        if let Some(cid) = self.inner.chat.borrow().as_ref().map(|c| c.row.id) {
            match ev {
                CoreEvent::MessageReceived(m) | CoreEvent::MessageUpdated(m)
                    if m.chat_id == cid =>
                {
                    if self.inner.stack.visible_child_name().as_deref() == Some("files") {
                        self.inner.refresh_files();
                    }
                }
                CoreEvent::OccupantsChanged { chat_id } if *chat_id == cid => {
                    self.inner.refresh_knocks();
                }
                _ => {}
            }
        }
    }
}

impl InspectorInner {
    fn refresh_knocks(self: &Rc<Self>) {
        widgets::clear_listbox(&self.knock_list);
        self.knock_box.set_visible(false);
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        if !chat.is_group() {
            return;
        }
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let room_id = chat.row.jid.clone();
        let iw = Rc::downgrade(self);
        let ctx_c = Arc::clone(&self.ctx);
        self.ctx.spawn_bg(
            async move {
                let knocks = mx.get_knocking_members(&room_id).await.ok()?;
                Some((mx, room_id, knocks))
            },
            move |res| {
                let Some((mx, room_id, knocks)) = res else {
                    return;
                };
                let Some(i) = iw.upgrade() else {
                    return;
                };
                if i.chat.borrow().as_ref().map(|c| c.row.jid.as_str()) != Some(room_id.as_str()) {
                    return;
                }
                widgets::clear_listbox(&i.knock_list);
                if knocks.is_empty() {
                    i.knock_box.set_visible(false);
                    return;
                }
                i.knock_box.set_visible(true);
                for ev in knocks {
                    let uid = ev.state_key.unwrap_or_default();
                    if uid.is_empty() {
                        continue;
                    }
                    let display = ev.content["displayname"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&uid)
                        .to_string();
                    let reason = ev.content["reason"].as_str().unwrap_or_default();

                    let row = gtk::Box::builder()
                        .spacing(6)
                        .margin_start(8)
                        .margin_end(8)
                        .margin_top(6)
                        .margin_bottom(6)
                        .build();
                    let txt = gtk::Box::builder()
                        .orientation(gtk::Orientation::Vertical)
                        .hexpand(true)
                        .build();
                    txt.append(
                        &gtk::Label::builder()
                            .label(&display)
                            .xalign(0.0)
                            .ellipsize(pango::EllipsizeMode::End)
                            .css_classes(["heading", "caption"])
                            .build(),
                    );
                    if !reason.is_empty() {
                        txt.append(
                            &gtk::Label::builder()
                                .label(reason)
                                .xalign(0.0)
                                .ellipsize(pango::EllipsizeMode::End)
                                .css_classes(["dim-label", "caption"])
                                .build(),
                        );
                    }
                    row.append(&txt);

                    let approve = gtk::Button::builder()
                        .label("Approve")
                        .css_classes(["suggested-action", "pill", "caption"])
                        .build();
                    let decline = gtk::Button::builder()
                        .label("Decline")
                        .css_classes(["destructive-action", "pill", "caption"])
                        .build();

                    {
                        let mx_c = Arc::clone(&mx);
                        let rid = room_id.clone();
                        let u = uid.clone();
                        let iw2 = Rc::downgrade(&i);
                        let ctx2 = Arc::clone(&ctx_c);
                        approve.connect_clicked(move |b| {
                            b.set_sensitive(false);
                            let mx_c = Arc::clone(&mx_c);
                            let rid = rid.clone();
                            let u = u.clone();
                            let iw2 = iw2.clone();
                            ctx2.spawn_bg(
                                async move {
                                    let _ = mx_c.invite_user(&rid, &u).await;
                                },
                                move |_| {
                                    if let Some(i2) = iw2.upgrade() {
                                        i2.refresh_knocks();
                                    }
                                },
                            );
                        });
                    }
                    {
                        let mx_c = Arc::clone(&mx);
                        let rid = room_id.clone();
                        let u = uid.clone();
                        let iw2 = Rc::downgrade(&i);
                        let ctx2 = Arc::clone(&ctx_c);
                        decline.connect_clicked(move |b| {
                            b.set_sensitive(false);
                            let mx_c = Arc::clone(&mx_c);
                            let rid = rid.clone();
                            let u = u.clone();
                            let iw2 = iw2.clone();
                            ctx2.spawn_bg(
                                async move {
                                    let _ = mx_c.kick_user(&rid, &u, Some("Knock declined")).await;
                                },
                                move |_| {
                                    if let Some(i2) = iw2.upgrade() {
                                        i2.refresh_knocks();
                                    }
                                },
                            );
                        });
                    }

                    row.append(&approve);
                    row.append(&decline);
                    i.knock_list.append(&row);
                }
            },
        );
    }

    fn refresh_pinned(self: &Rc<Self>) {
        widgets::clear_listbox(&self.pinned_list);
        let Some(chat) = self.chat.borrow().clone() else {
            self.pinned_empty.set_visible(true);
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            self.pinned_empty.set_visible(true);
            return;
        };
        let room_id = chat.row.jid.clone();
        let cid = chat.row.id;
        let iw = Rc::downgrade(self);
        let ctx_c = Arc::clone(&self.ctx);
        self.ctx.spawn_bg(
            async move {
                let ids = mx.get_pinned_events(&room_id).await.unwrap_or_default();
                (mx, room_id, ids)
            },
            move |(mx, room_id, ids)| {
                let Some(i) = iw.upgrade() else {
                    return;
                };
                if i.chat.borrow().as_ref().map(|c| c.row.jid.as_str()) != Some(room_id.as_str()) {
                    return;
                }
                widgets::clear_listbox(&i.pinned_list);
                i.pinned_empty.set_visible(ids.is_empty());

                for eid in ids {
                    let msg = i
                        .ctx
                        .core
                        .db
                        .with_db(|db| db.find_message_by_ref(cid, &eid, None, None))
                        .ok()
                        .flatten();

                    let card = gtk::Box::builder()
                        .orientation(gtk::Orientation::Vertical)
                        .spacing(4)
                        .margin_start(8)
                        .margin_end(8)
                        .margin_top(6)
                        .margin_bottom(6)
                        .build();

                    let sender = msg
                        .as_ref()
                        .map(|m| m.sender.clone())
                        .unwrap_or_else(|| "Pinned event".to_string());
                    let body = msg
                        .as_ref()
                        .map(|m| {
                            if m.body.is_empty() {
                                "[Attachment]".to_string()
                            } else {
                                m.body.clone()
                            }
                        })
                        .unwrap_or_else(|| eid.clone());

                    card.append(
                        &gtk::Label::builder()
                            .label(&sender)
                            .xalign(0.0)
                            .ellipsize(pango::EllipsizeMode::End)
                            .css_classes(["heading", "caption"])
                            .build(),
                    );
                    card.append(
                        &gtk::Label::builder()
                            .label(&body)
                            .xalign(0.0)
                            .wrap(true)
                            .lines(3)
                            .ellipsize(pango::EllipsizeMode::End)
                            .css_classes(["dim-label", "caption"])
                            .build(),
                    );

                    let actions = gtk::Box::builder().spacing(6).build();
                    let jump = gtk::Button::builder()
                        .label("Jump")
                        .css_classes(["flat", "caption"])
                        .build();
                    let unpin = gtk::Button::builder()
                        .label("Unpin")
                        .css_classes(["flat", "destructive-action", "caption"])
                        .build();

                    {
                        let iw2 = Rc::downgrade(&i);
                        let e = eid.clone();
                        jump.connect_clicked(move |_| {
                            if let Some(i2) = iw2.upgrade()
                                && let Some(ref cb) = *i2.on_jump_to.borrow()
                            {
                                cb(&e);
                            }
                        });
                    }
                    {
                        let mx_c = Arc::clone(&mx);
                        let rid = room_id.clone();
                        let e = eid.clone();
                        let iw2 = Rc::downgrade(&i);
                        let ctx2 = Arc::clone(&ctx_c);
                        unpin.connect_clicked(move |_| {
                            let mx_c = Arc::clone(&mx_c);
                            let rid = rid.clone();
                            let e = e.clone();
                            let iw2 = iw2.clone();
                            ctx2.spawn_bg(
                                async move {
                                    let _ = mx_c.unpin_event(&rid, &e).await;
                                },
                                move |_| {
                                    if let Some(i2) = iw2.upgrade() {
                                        i2.refresh_pinned();
                                        if let Some(ref cb) = *i2.on_pinned_changed.borrow() {
                                            cb();
                                        }
                                    }
                                },
                            );
                        });
                    }

                    actions.append(&jump);
                    actions.append(&unpin);
                    card.append(&actions);
                    i.pinned_list.append(&card);
                }
            },
        );
    }

    fn open_or_download_attachment(
        self: &Rc<Self>,
        aid: i64,
        cid: i64,
        mid: i64,
        att: AttachmentRow,
    ) {
        if !att.local_path.is_empty() && std::path::Path::new(&att.local_path).exists() {
            let p = PathBuf::from(&att.local_path);
            let win = self.root.root().and_downcast::<gtk::Window>();
            widgets::open_file(win.as_ref(), &p);
            return;
        }
        let name = if att.name.is_empty() {
            "attachment".to_string()
        } else {
            att.name.clone()
        };
        self.ctx.toast(&format!("Downloading {name}…"));
        let ctx = Arc::clone(&self.ctx);
        let c2 = Arc::clone(&ctx);
        let core = Arc::clone(&ctx.core);
        let iw = Rc::downgrade(self);
        ctx.spawn_bg_res(
            async move {
                let p = core.files.download_attachment(&att, aid).await?;
                if let Ok(Some(updated)) = core.chats.reload_message(cid, mid).await {
                    core.emit(CoreEvent::MessageUpdated(updated.row));
                }
                Ok(p)
            },
            move |p| {
                widgets::open_file(c2.window().as_ref(), &p);
                if let Some(i) = iw.upgrade()
                    && i.stack.visible_child_name().as_deref() == Some("files")
                {
                    i.refresh_files();
                }
            },
        );
    }

    fn refresh_files(self: &Rc<Self>) {
        widgets::clear_listbox(&self.files_list);
        self.files_items.borrow_mut().clear();
        let Some(chat) = self.chat.borrow().clone() else {
            self.files_empty.set_visible(true);
            return;
        };
        let aid = chat.row.account_id;
        let cid = chat.row.id;
        let items: Vec<(MessageRow, AttachmentRow)> = self
            .ctx
            .core
            .db
            .with_db(|db| {
                let msgs = db.load_messages_page(cid, None, 300)?;
                let ids: Vec<i64> = msgs.iter().filter(|m| m.retracted == 0).map(|m| m.id).collect();
                let mut att_map = db.load_attachments_for_messages(&ids)?;
                let mut out = Vec::new();
                for m in msgs {
                    if m.retracted != 0 {
                        continue;
                    }
                    if let Some(atts) = att_map.remove(&m.id) {
                        for att in atts {
                            out.push((m.clone(), att));
                        }
                    }
                }
                Ok(out)
            })
            .unwrap_or_default();

        self.files_empty.set_visible(items.is_empty());
        for (m, att) in items.into_iter().rev().take(100) {
            let row = gtk::Box::builder()
                .spacing(6)
                .margin_start(8)
                .margin_end(8)
                .margin_top(6)
                .margin_bottom(6)
                .build();
            let txt = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .hexpand(true)
                .build();
            let name = if att.name.is_empty() {
                "Attachment"
            } else {
                &att.name
            };
            txt.append(
                &gtk::Label::builder()
                    .label(name)
                    .xalign(0.0)
                    .ellipsize(pango::EllipsizeMode::End)
                    .css_classes(["heading", "caption"])
                    .build(),
            );
            let sub = format!(
                "{} · {}",
                m.sender,
                att.size
                    .map(|s| widgets::human_size(s.max(0) as u64))
                    .unwrap_or_else(|| att.mime.clone())
            );
            txt.append(
                &gtk::Label::builder()
                    .label(&sub)
                    .xalign(0.0)
                    .ellipsize(pango::EllipsizeMode::End)
                    .css_classes(["dim-label", "caption"])
                    .build(),
            );
            row.append(&txt);

            let jump_btn = gtk::Button::builder()
                .icon_name("go-jump-symbolic")
                .css_classes(["flat", "circular"])
                .tooltip_text("Show in chat")
                .build();
            {
                let iw = Rc::downgrade(self);
                let jump_ref = format!("#id:{}", m.id);
                jump_btn.connect_clicked(move |_| {
                    if let Some(i) = iw.upgrade()
                        && let Some(ref cb) = *i.on_jump_to.borrow()
                    {
                        cb(&jump_ref);
                    }
                });
            }
            row.append(&jump_btn);

            let is_local =
                !att.local_path.is_empty() && std::path::Path::new(&att.local_path).exists();
            let open_btn = gtk::Button::builder()
                .icon_name(if is_local {
                    "document-open-symbolic"
                } else {
                    "folder-download-symbolic"
                })
                .css_classes(["flat", "circular"])
                .tooltip_text(if is_local {
                    "Open file"
                } else {
                    "Download & open"
                })
                .build();
            {
                let iw = Rc::downgrade(self);
                let att_c = att.clone();
                let mid = m.id;
                open_btn.connect_clicked(move |_| {
                    if let Some(i) = iw.upgrade() {
                        i.open_or_download_attachment(aid, cid, mid, att_c.clone());
                    }
                });
            }
            row.append(&open_btn);

            self.files_items
                .borrow_mut()
                .push((aid, cid, m.id, att));
            let lrow = gtk::ListBoxRow::builder()
                .activatable(true)
                .child(&row)
                .build();
            self.files_list.append(&lrow);
        }
    }

    fn refresh_widgets(self: &Rc<Self>) {
        widgets::clear_listbox(&self.widgets_list);
        let Some(chat) = self.chat.borrow().clone() else {
            self.widgets_empty.set_visible(true);
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            self.widgets_empty.set_visible(true);
            return;
        };
        let cid = chat.row.id;
        let room_id = chat.row.jid.clone();
        let iw = Rc::downgrade(self);
        let ctx_c = Arc::clone(&self.ctx);
        self.ctx.spawn_bg(
            async move {
                let list = mx.list_room_widgets(cid).await.unwrap_or_default();
                (mx, room_id, list)
            },
            move |(mx, room_id, list)| {
                let Some(i) = iw.upgrade() else {
                    return;
                };
                widgets::clear_listbox(&i.widgets_list);
                i.widgets_empty.set_visible(list.is_empty());

                for w in list {
                    let row = gtk::Box::builder()
                        .spacing(6)
                        .margin_start(8)
                        .margin_end(8)
                        .margin_top(6)
                        .margin_bottom(6)
                        .build();
                    let txt = gtk::Box::builder()
                        .orientation(gtk::Orientation::Vertical)
                        .hexpand(true)
                        .build();
                    let title = if w.name.is_empty() {
                        w.widget_id.clone()
                    } else {
                        w.name.clone()
                    };
                    txt.append(
                        &gtk::Label::builder()
                            .label(&title)
                            .xalign(0.0)
                            .ellipsize(pango::EllipsizeMode::End)
                            .css_classes(["heading", "caption"])
                            .build(),
                    );
                    txt.append(
                        &gtk::Label::builder()
                            .label(&w.url)
                            .xalign(0.0)
                            .ellipsize(pango::EllipsizeMode::End)
                            .css_classes(["dim-label", "caption"])
                            .build(),
                    );
                    row.append(&txt);

                    let open_btn = gtk::Button::builder()
                        .icon_name("adw-external-link-symbolic")
                        .css_classes(["flat", "circular"])
                        .tooltip_text("Open widget URL")
                        .build();
                    let url = w.url.clone();
                    let rw = i.root.clone();
                    open_btn.connect_clicked(move |_| {
                        let win = rw.root().and_downcast::<gtk::Window>();
                        widgets::open_uri(win.as_ref(), &url);
                    });
                    row.append(&open_btn);

                    let rm_btn = gtk::Button::builder()
                        .icon_name("user-trash-symbolic")
                        .css_classes(["flat", "circular", "destructive-action"])
                        .tooltip_text("Remove widget")
                        .build();
                    let mx_c = Arc::clone(&mx);
                    let rid = room_id.clone();
                    let wid = w.widget_id.clone();
                    let iw2 = Rc::downgrade(&i);
                    let ctx2 = Arc::clone(&ctx_c);
                    rm_btn.connect_clicked(move |_| {
                        let mx_c = Arc::clone(&mx_c);
                        let rid = rid.clone();
                        let wid = wid.clone();
                        let iw2 = iw2.clone();
                        ctx2.spawn_bg(
                            async move {
                                let _ = mx_c.remove_room_widget(&rid, &wid, false).await;
                            },
                            move |_| {
                                if let Some(i2) = iw2.upgrade() {
                                    i2.refresh_widgets();
                                }
                            },
                        );
                    });
                    row.append(&rm_btn);
                    i.widgets_list.append(&row);
                }
            },
        );
    }

    fn show_add_widget_dialog(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let win = self.root.root().and_downcast::<gtk::Window>();
        let dlg = adw::AlertDialog::builder()
            .heading("Add Room Widget")
            .body("Enter widget name, type, and URL.")
            .build();
        dlg.add_response("cancel", "Cancel");
        dlg.add_response("add", "Add Widget");
        dlg.set_response_appearance("add", adw::ResponseAppearance::Suggested);
        dlg.set_default_response(Some("add"));

        let box_v = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .build();
        let name_e = gtk::Entry::builder().placeholder_text("Widget Name").build();
        let type_e = gtk::Entry::builder()
            .text("m.custom")
            .placeholder_text("Type (e.g. m.custom, jitsi)")
            .build();
        let url_e = gtk::Entry::builder()
            .placeholder_text("https://...")
            .build();
        box_v.append(&name_e);
        box_v.append(&type_e);
        box_v.append(&url_e);
        dlg.set_extra_child(Some(&box_v));

        let iw = Rc::downgrade(self);
        let room_id = chat.row.jid.clone();
        let ctx_c = Arc::clone(&self.ctx);
        dlg.connect_response(None, move |_, resp| {
            if resp != "add" {
                return;
            }
            let name = name_e.text().trim().to_string();
            let wtype = type_e.text().trim().to_string();
            let url = url_e.text().trim().to_string();
            if url.is_empty() {
                return;
            }
            let wid = format!("ward-{}", ward_storage::util::now_ms());
            let info = ward_matrix::widgets::WidgetInfo {
                id: wid,
                widget_type: if wtype.is_empty() {
                    "m.custom".to_string()
                } else {
                    wtype
                },
                url,
                name: Some(if name.is_empty() {
                    "Widget".to_string()
                } else {
                    name
                }),
                title: None,
                creator_user_id: mx.own_user_id(),
                wait_for_iframe_load: None,
                data: std::collections::BTreeMap::new(),
            };
            let mx_c = Arc::clone(&mx);
            let rid = room_id.clone();
            let iw2 = iw.clone();
            ctx_c.spawn_bg(
                async move {
                    let _ = mx_c.set_room_widget(&rid, &info, false).await;
                },
                move |_| {
                    if let Some(i2) = iw2.upgrade() {
                        i2.refresh_widgets();
                    }
                },
            );
        });
        dlg.present(win.as_ref());
    }
}
