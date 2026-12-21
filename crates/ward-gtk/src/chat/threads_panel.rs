//! Matrix Threads Panel (MSC3440): thread list and inline Thread Viewer with
//! thread-scoped composer and `mark_thread_read` support.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::prelude::*;
use gtk::{glib, pango};
use libadwaita as adw;
use ward_core::{ChatRuntime, CoreEvent, MessageRow, Protocol};

use crate::context::AppContext;
use crate::widgets;

#[derive(Clone)]
pub struct ThreadsPanel {
    inner: Rc<ThreadsInner>,
}

struct ThreadsInner {
    ctx: Arc<AppContext>,
    root: gtk::Box,
    stack: gtk::Stack,
    list_box: gtk::ListBox,
    empty_label: gtk::Label,
    thread_title: gtk::Label,
    thread_messages_box: gtk::Box,
    thread_scroller: gtk::ScrolledWindow,
    thread_entry: gtk::Entry,
    send_btn: gtk::Button,
    spinner: adw::Spinner,
    chat: RefCell<Option<ChatRuntime>>,
    active_root_id: RefCell<Option<String>>,
    latest_event_id: RefCell<Option<String>>,
    on_jump_to: RefCell<Option<Rc<dyn Fn(&str)>>>,
}

impl ThreadsPanel {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .vexpand(true)
            .hexpand(true)
            .build();

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::SlideLeftRight)
            .vexpand(true)
            .hexpand(true)
            .build();
        root.append(&stack);

        // --- List view ---
        let list_page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .margin_bottom(8)
            .build();

        let list_hdr = gtk::Box::builder().spacing(6).build();
        let hdr_lbl = gtk::Label::builder()
            .label("Threads")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();
        let spinner = adw::Spinner::builder().visible(false).build();
        let refresh_btn = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .css_classes(["flat", "circular"])
            .tooltip_text("Fetch threads from server")
            .build();
        list_hdr.append(&hdr_lbl);
        list_hdr.append(&spinner);
        list_hdr.append(&refresh_btn);
        list_page.append(&list_hdr);

        let empty_label = gtk::Label::builder()
            .label("No threads yet.\nRight-click a message and choose “Reply in thread”.")
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["dim-label", "caption"])
            .margin_top(24)
            .visible(false)
            .build();
        list_page.append(&empty_label);

        let list_box = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let list_sc = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list_box)
            .build();
        list_page.append(&list_sc);
        stack.add_named(&list_page, Some("list"));

        // --- Thread viewer ---
        let thread_page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .margin_bottom(8)
            .build();

        let th_hdr = gtk::Box::builder().spacing(6).build();
        let back_btn = gtk::Button::builder()
            .icon_name("go-previous-symbolic")
            .css_classes(["flat", "circular"])
            .tooltip_text("All threads")
            .build();
        let thread_title = gtk::Label::builder()
            .label("Thread")
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build();
        let mark_read_btn = gtk::Button::builder()
            .icon_name("ward-check-double-symbolic")
            .css_classes(["flat", "circular"])
            .tooltip_text("Mark thread read")
            .build();
        th_hdr.append(&back_btn);
        th_hdr.append(&thread_title);
        th_hdr.append(&mark_read_btn);
        thread_page.append(&th_hdr);

        let thread_messages_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .build();
        let thread_scroller = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&thread_messages_box)
            .build();
        thread_page.append(&thread_scroller);

        let comp_row = gtk::Box::builder().spacing(6).margin_top(4).build();
        let thread_entry = gtk::Entry::builder()
            .placeholder_text("Reply in thread…")
            .hexpand(true)
            .build();
        let send_btn = gtk::Button::builder()
            .icon_name("ward-send-symbolic")
            .css_classes(["suggested-action", "circular"])
            .tooltip_text("Send thread reply")
            .build();
        comp_row.append(&thread_entry);
        comp_row.append(&send_btn);
        thread_page.append(&comp_row);
        stack.add_named(&thread_page, Some("thread"));

        stack.set_visible_child_name("list");

        let inner = Rc::new(ThreadsInner {
            ctx,
            root,
            stack,
            list_box,
            empty_label,
            thread_title,
            thread_messages_box,
            thread_scroller,
            thread_entry: thread_entry.clone(),
            send_btn: send_btn.clone(),
            spinner,
            chat: RefCell::new(None),
            active_root_id: RefCell::new(None),
            latest_event_id: RefCell::new(None),
            on_jump_to: RefCell::new(None),
        });

        {
            let iw = Rc::downgrade(&inner);
            refresh_btn.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.fetch_from_server();
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            back_btn.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    *i.active_root_id.borrow_mut() = None;
                    i.stack.set_visible_child_name("list");
                    i.reload_list();
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            mark_read_btn.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.mark_active_thread_read();
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            send_btn.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.send_thread_reply();
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            thread_entry.connect_activate(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.send_thread_reply();
                }
            });
        }

        Self { inner }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.inner.root
    }

    pub fn set_on_jump_to(&self, cb: impl Fn(&str) + 'static) {
        *self.inner.on_jump_to.borrow_mut() = Some(Rc::new(cb));
    }

    pub fn set_chat(&self, chat: Option<ChatRuntime>) {
        let changed = self
            .inner
            .chat
            .borrow()
            .as_ref()
            .map(|c| c.row.id)
            != chat.as_ref().map(|c| c.row.id);
        *self.inner.chat.borrow_mut() = chat;
        if changed {
            *self.inner.active_root_id.borrow_mut() = None;
            self.inner.stack.set_visible_child_name("list");
            self.inner.reload_list();
        }
    }

    pub fn open_thread(&self, thread_root_id: &str) {
        if thread_root_id.trim().is_empty() {
            return;
        }
        *self.inner.active_root_id.borrow_mut() = Some(thread_root_id.to_string());
        self.inner.stack.set_visible_child_name("thread");
        self.inner.reload_thread();
        self.inner.mark_active_thread_read();
        self.inner.thread_entry.grab_focus();
    }

    pub fn refresh(&self) {
        if self.inner.active_root_id.borrow().is_some() {
            self.inner.reload_thread();
        } else {
            self.inner.reload_list();
        }
    }

    pub fn on_core_event(&self, ev: &CoreEvent) {
        let Some(cid) = self.inner.chat.borrow().as_ref().map(|c| c.row.id) else {
            return;
        };
        match ev {
            CoreEvent::MessageReceived(m) | CoreEvent::MessageUpdated(m) if m.chat_id == cid => {
                if self.inner.active_root_id.borrow().is_some() {
                    self.inner.reload_thread();
                } else {
                    self.inner.reload_list();
                }
            }
            _ => {}
        }
    }
}

impl ThreadsInner {
    fn is_matrix_chat(&self, chat: &ChatRuntime) -> bool {
        self.ctx
            .core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix)
    }

    fn fetch_from_server(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        if !self.is_matrix_chat(&chat) {
            return;
        }
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        self.spinner.set_visible(true);
        let iw = Rc::downgrade(self);
        let room_id = chat.row.jid.clone();
        self.ctx.spawn_bg(
            async move {
                let _ = mx.fetch_room_threads(&room_id, None, 30).await;
            },
            move |_| {
                if let Some(i) = iw.upgrade() {
                    i.spinner.set_visible(false);
                    i.reload_list();
                }
            },
        );
    }

    fn reload_list(self: &Rc<Self>) {
        widgets::clear_listbox(&self.list_box);
        let Some(chat) = self.chat.borrow().clone() else {
            self.empty_label.set_visible(true);
            return;
        };
        let cid = chat.row.id;
        let rows: Vec<MessageRow> = self
            .ctx
            .core
            .db
            .with_db(|db| db.load_messages_page(cid, None, 500))
            .unwrap_or_default();

        let mut by_ref: HashMap<String, MessageRow> = HashMap::new();
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut latest_ts: HashMap<String, i64> = HashMap::new();

        for m in &rows {
            if let Some(ref sid) = m.stanza_id {
                by_ref.insert(sid.clone(), m.clone());
            }
            if !m.thread_root_id.is_empty() && m.retracted == 0 {
                *counts.entry(m.thread_root_id.clone()).or_insert(0) += 1;
                let entry = latest_ts.entry(m.thread_root_id.clone()).or_insert(m.timestamp);
                if m.timestamp > *entry {
                    *entry = m.timestamp;
                }
            }
            if let Some(c) = m.extra.get("thread_reply_count").and_then(|v| v.as_u64())
                && c > 0
                && let Some(ref sid) = m.stanza_id
            {
                let cur = counts.entry(sid.clone()).or_insert(0);
                *cur = (*cur).max(c as usize);
                latest_ts.entry(sid.clone()).or_insert(m.timestamp);
            }
        }

        let mut roots: Vec<(String, usize, i64, Option<MessageRow>)> = counts
            .into_iter()
            .map(|(rid, count)| {
                let ts = latest_ts.get(&rid).copied().unwrap_or(0);
                let root_msg = by_ref.get(&rid).cloned();
                (rid, count, ts, root_msg)
            })
            .collect();
        roots.sort_by(|a, b| b.2.cmp(&a.2));

        self.empty_label.set_visible(roots.is_empty());

        for (rid, count, _, root_msg) in roots {
            let row_box = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(2)
                .margin_start(8)
                .margin_end(8)
                .margin_top(6)
                .margin_bottom(6)
                .build();

            let top = gtk::Box::builder().spacing(6).build();
            let sender_txt = root_msg
                .as_ref()
                .map(|m| m.sender.clone())
                .unwrap_or_else(|| "Thread".to_string());
            let sender_lbl = gtk::Label::builder()
                .label(&sender_txt)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["heading"])
                .build();
            let badge = gtk::Label::builder()
                .label(format!(
                    "{count} {}",
                    if count == 1 { "reply" } else { "replies" }
                ))
                .css_classes(["caption", "accent"])
                .build();
            top.append(&sender_lbl);
            top.append(&badge);
            row_box.append(&top);

            let snippet = root_msg
                .as_ref()
                .map(|m| {
                    if m.body.is_empty() {
                        "[Attachment]".to_string()
                    } else {
                        m.body.clone()
                    }
                })
                .unwrap_or_else(|| rid.clone());
            let body_lbl = gtk::Label::builder()
                .label(&snippet)
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .lines(2)
                .wrap(true)
                .css_classes(["dim-label", "caption"])
                .build();
            row_box.append(&body_lbl);

            let list_row = gtk::ListBoxRow::builder().child(&row_box).build();
            let iw = Rc::downgrade(self);
            let rid_c = rid.clone();
            let click = gtk::GestureClick::new();
            click.connect_released(move |_, _, _, _| {
                if let Some(i) = iw.upgrade() {
                    *i.active_root_id.borrow_mut() = Some(rid_c.clone());
                    i.stack.set_visible_child_name("thread");
                    i.reload_thread();
                    i.mark_active_thread_read();
                }
            });
            list_row.add_controller(click);
            self.list_box.append(&list_row);
        }
    }

    fn reload_thread(self: &Rc<Self>) {
        widgets::clear_box(&self.thread_messages_box);
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(root_id) = self.active_root_id.borrow().clone() else {
            return;
        };

        let rows: Vec<MessageRow> = self
            .ctx
            .core
            .db
            .with_db(|db| db.load_messages_page(chat.row.id, None, 500))
            .unwrap_or_default();

        let root_msg = rows
            .iter()
            .find(|m| m.stanza_id.as_deref() == Some(root_id.as_str()))
            .cloned();
        let mut replies: Vec<MessageRow> = rows
            .into_iter()
            .filter(|m| m.thread_root_id == root_id && m.retracted == 0)
            .collect();
        replies.sort_by_key(|m| m.timestamp);

        self.thread_title.set_text(
            &root_msg
                .as_ref()
                .map(|m| format!("Thread · {}", m.sender))
                .unwrap_or_else(|| "Thread".to_string()),
        );

        let mut latest_ev = root_id.clone();
        if let Some(ref rm) = root_msg {
            self.thread_messages_box
                .append(&self.build_thread_msg_card(rm, true));
            if let Some(ref sid) = rm.stanza_id {
                latest_ev = sid.clone();
            }
        }
        for m in &replies {
            self.thread_messages_box
                .append(&self.build_thread_msg_card(m, false));
            if let Some(ref sid) = m.stanza_id {
                latest_ev = sid.clone();
            }
        }
        *self.latest_event_id.borrow_mut() = Some(latest_ev);

        let sc = self.thread_scroller.clone();
        glib::idle_add_local_once(move || {
            let vadj = sc.vadjustment();
            vadj.set_value((vadj.upper() - vadj.page_size()).max(0.0));
        });
    }

    fn build_thread_msg_card(&self, m: &MessageRow, is_root: bool) -> gtk::Box {
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(3)
            .margin_start(4)
            .margin_end(4)
            .css_classes(if is_root {
                vec!["card"]
            } else {
                vec!["thread-reply-card"]
            })
            .build();
        if is_root {
            card.set_margin_bottom(4);
        }

        let hdr = gtk::Box::builder().spacing(6).build();
        let sender = gtk::Label::builder()
            .label(&m.sender)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["heading", "caption"])
            .build();
        let ts = gtk::Label::builder()
            .label(&widgets::short_time(m.timestamp, &self.ctx.core.settings))
            .css_classes(["dim-label", "caption"])
            .build();
        hdr.append(&sender);
        hdr.append(&ts);
        card.append(&hdr);

        let body_text = if m.body.is_empty() {
            "[Attachment]".to_string()
        } else {
            m.body.clone()
        };
        let body = gtk::Label::builder()
            .label(&body_text)
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .selectable(true)
            .build();
        card.append(&body);

        if is_root {
            let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
            sep.set_margin_top(4);
            card.append(&sep);
        }
        card
    }

    fn mark_active_thread_read(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(root_id) = self.active_root_id.borrow().clone() else {
            return;
        };
        let Some(ev_id) = self.latest_event_id.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let room_id = chat.row.jid.clone();
        self.ctx.spawn_detached(async move {
            let _ = mx.mark_thread_read(&room_id, &ev_id, Some(&root_id)).await;
        });
    }

    fn send_thread_reply(self: &Rc<Self>) {
        let text = self.thread_entry.text().trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(root_id) = self.active_root_id.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        self.thread_entry.set_sensitive(false);
        self.send_btn.set_sensitive(false);
        let iw = Rc::downgrade(self);
        self.ctx.spawn_bg(
            async move { mx.send_text(&chat, &text, None, Some(&root_id), false).await },
            move |res| {
                if let Some(i) = iw.upgrade() {
                    i.thread_entry.set_sensitive(true);
                    i.send_btn.set_sensitive(true);
                    if res.is_ok() {
                        i.thread_entry.set_text("");
                        i.reload_thread();
                    } else if let Err(e) = res {
                        i.ctx.toast(&format!("Thread reply failed: {e}"));
                    }
                }
            },
        );
    }
}
