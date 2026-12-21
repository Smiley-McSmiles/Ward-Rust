//! Recycled message timeline row widget (`MessageRow`) supporting Bubbles, Cozy,
//! and Compact (IRC) layouts, encryption tinting + 2.5s fade-out flash, attachments,
//! reactions, edit history, status overlays, and CAPTURE-phase context menus.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::prelude::*;
use gtk::{glib, pango};
use ward_core::{AttachmentRow, ChatRuntime, MessageView, message_status};
use ward_markup::{Block, is_jumbo_emoji, is_me_action};
use ward_storage::colors;

use super::render::{self, Renderer};
use super::video;
use crate::context::AppContext;
use crate::style;
use crate::widgets;

const GROUP_WINDOW_MS: i64 = 5 * 60 * 1000;

fn status_icon_spec(st: i32) -> Option<(&'static str, &'static str)> {
    match st {
        message_status::PENDING => Some(("ward-clock-symbolic", "Sending")),
        message_status::SENT => Some(("ward-check-symbolic", "Sent")),
        message_status::DELIVERED => Some(("ward-check-double-symbolic", "Delivered")),
        message_status::READ => Some(("ward-check-double-symbolic", "Read")),
        message_status::FAILED => Some(("ward-error-symbolic", "Failed")),
        _ => None,
    }
}

fn enc_display_name(enc: &str) -> &str {
    match enc {
        "pq" => "PQ",
        "matrix_e2ee" => "Matrix E2EE",
        "omemo2" => "OMEMO 2",
        "omemo" => "OMEMO",
        "pgp" => "OpenPGP",
        _ => enc,
    }
}

pub fn continues(prev: Option<&MessageView>, m: &MessageView) -> bool {
    let Some(p) = prev else {
        return false;
    };
    if matches!(p.row.kind.as_str(), "status" | "system" | "call")
        || matches!(m.row.kind.as_str(), "status" | "system" | "call")
    {
        return false;
    }
    p.row.direction == m.row.direction
        && p.row.sender == m.row.sender
        && m.row.timestamp >= p.row.timestamp
        && (m.row.timestamp - p.row.timestamp) < GROUP_WINDOW_MS
        && widgets::same_day(p.row.timestamp, m.row.timestamp)
        && m.row.reply_to.is_empty()
}

pub trait RowHost: 'static {
    fn ctx(&self) -> &Arc<AppContext>;
    fn chat(&self) -> Option<ChatRuntime>;
    fn first_unread_id(&self) -> i64;
    fn highlight_id(&self) -> i64;
    fn is_selected(&self, msg_id: i64) -> bool;
    fn mention_names(&self) -> HashSet<String>;
    fn display_name(&self, m: &MessageView) -> String;
    fn avatar_path(&self, m: &MessageView) -> String;
    fn previous(&self, msg_id: i64) -> Option<MessageView>;
    fn on_row_hover(&self, row: &Rc<MessageRow>, inside: bool);
    fn on_right_click(&self, row: &Rc<MessageRow>, m: &MessageView, x: f64, y: f64);
    fn on_link(&self, uri: &str, text: &str) -> bool;
    fn on_code_copy(&self, code: &str);
    fn on_task_toggle(&self, m: &MessageView, task_idx: usize);
    fn on_react(&self, m: &MessageView, emoji: &str);
    fn on_retry(&self, m: &MessageView);
    fn on_jump_to(&self, msg_id: i64, reply_ref: &str);
    fn on_show_edit_history(&self, m: &MessageView);
    fn on_open_attachment(&self, m: &MessageView, att: &AttachmentRow);
    fn on_save_attachment(&self, m: &MessageView, att: &AttachmentRow);
    fn on_download_attachment(&self, m: &MessageView, att: &AttachmentRow);
    fn on_start_call(&self, video: bool);
    fn on_layout_changing(&self);
    fn on_queue_settle_bottom(&self);
    fn is_sticking(&self) -> bool;
    fn on_open_thread(&self, thread_root_id: &str);
    fn on_vote_poll(&self, m: &MessageView, answer_id: &str);
    fn on_close_poll(&self, m: &MessageView);
    fn read_receipts_for(&self, event_id: &str) -> Vec<ward_storage::MatrixReadReceiptRow>;
}

pub struct MessageRow {
    host: Rc<dyn RowHost>,
    root: gtk::Box,
    separator: gtk::Box,
    pub row: gtk::Box,
    msg: RefCell<Option<MessageView>>,
    expanded: Cell<bool>,
    avatar: RefCell<Option<widgets::Avatar>>,
    time_hover: RefCell<Option<gtk::Label>>,
    lock_icon: RefCell<Option<gtk::Image>>,
    status_icons: RefCell<HashMap<i32, gtk::Image>>,
    file_cards: RefCell<HashMap<i64, widgets::FileCard>>,
    flash_timer: RefCell<Option<glib::SourceId>>,
    anim_timer: RefCell<Option<glib::SourceId>>,
    animating: Cell<bool>,
    pending_rebuild: RefCell<Option<(MessageView, Option<MessageView>)>>,
}

impl MessageRow {
    pub fn new(host: Rc<dyn RowHost>) -> Rc<Self> {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let separator = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let row = gtk::Box::builder()
            .spacing(10)
            .css_classes(["message-row"])
            .build();
        root.append(&separator);
        root.append(&row);

        let inst = Rc::new(Self {
            host,
            root: root.clone(),
            separator,
            row: row.clone(),
            msg: RefCell::new(None),
            expanded: Cell::new(false),
            avatar: RefCell::new(None),
            time_hover: RefCell::new(None),
            lock_icon: RefCell::new(None),
            status_icons: RefCell::new(HashMap::new()),
            file_cards: RefCell::new(HashMap::new()),
            flash_timer: RefCell::new(None),
            anim_timer: RefCell::new(None),
            animating: Cell::new(false),
            pending_rebuild: RefCell::new(None),
        });

        let motion = gtk::EventControllerMotion::new();
        {
            let rw = Rc::downgrade(&inst);
            motion.connect_enter(move |_, _, _| {
                if let Some(r) = rw.upgrade() {
                    r.hover(true);
                }
            });
            let rw = Rc::downgrade(&inst);
            motion.connect_leave(move |_| {
                if let Some(r) = rw.upgrade() {
                    r.hover(false);
                }
            });
        }
        root.add_controller(motion);

        // CAPTURE phase right-click so child selectable labels / code blocks don't swallow it.
        let click = gtk::GestureClick::builder().button(3).build();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let rw = Rc::downgrade(&inst);
            click.connect_pressed(move |g, _, x, y| {
                if let Some(r) = rw.upgrade()
                    && let Some(m) = r.msg.borrow().clone()
                    && m.row.kind != "status"
                {
                    g.set_state(gtk::EventSequenceState::Claimed);
                    r.host.on_right_click(&r, &m, x, y);
                }
            });
        }
        root.add_controller(click);

        let press = gtk::GestureLongPress::new();
        {
            let rw = Rc::downgrade(&inst);
            press.connect_pressed(move |_, x, y| {
                if let Some(r) = rw.upgrade()
                    && let Some(m) = r.msg.borrow().clone()
                    && m.row.kind != "status"
                {
                    r.host.on_right_click(&r, &m, x, y);
                }
            });
        }
        root.add_controller(press);

        inst
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn message(&self) -> Option<MessageView> {
        self.msg.borrow().clone()
    }

    pub fn message_id(&self) -> Option<i64> {
        self.msg.borrow().as_ref().map(|m| m.row.id)
    }

    pub fn bind(self: &Rc<Self>, m: &MessageView, prev: Option<&MessageView>) {
        self.unbind();
        *self.msg.borrow_mut() = Some(m.clone());
        self.build(m, prev);
    }

    fn clear_focus_if_inside(&self) {
        if let Some(root) = self.root.root()
            && let Some(focus) = gtk::prelude::RootExt::focus(&root)
            && (&focus == self.root.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&self.root))
        {
            gtk::prelude::RootExt::set_focus(&root, None::<&gtk::Widget>);
        }
    }

    pub fn unbind(&self) {
        self.clear_focus_if_inside();
        self.expanded.set(false);
        *self.avatar.borrow_mut() = None;
        *self.time_hover.borrow_mut() = None;
        *self.lock_icon.borrow_mut() = None;
        self.status_icons.borrow_mut().clear();
        self.file_cards.borrow_mut().clear();
        if let Some(id) = self.flash_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.anim_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        self.animating.set(false);
        *self.pending_rebuild.borrow_mut() = None;
        self.row.remove_css_class("animate-enter");
        self.row.remove_css_class("enc-flash");
        *self.msg.borrow_mut() = None;
    }

    fn can_update_meta_in_place(&self, old: &MessageView, new: &MessageView) -> bool {
        if self.status_icons.borrow().is_empty() && self.lock_icon.borrow().is_none() {
            return false;
        }
        let old_unenc = old
            .row
            .extra
            .get("unencrypted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let new_unenc = new
            .row
            .extra
            .get("unencrypted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if old_unenc != new_unenc {
            return false;
        }
        if old.row.id != new.row.id
            || old.row.kind != new.row.kind
            || old.row.body != new.row.body
            || old.row.retracted != new.row.retracted
            || old.row.edited != new.row.edited
            || old.row.error != new.row.error
            || old.row.reply_to != new.row.reply_to
            || old.attachments.len() != new.attachments.len()
            || old.attachments.iter().zip(new.attachments.iter()).any(|(a, b)| {
                a.id != b.id
                    || a.state != b.state
                    || a.local_path != b.local_path
                    || a.thumbnail != b.thumbnail
                    || a.url != b.url
                    || a.size != b.size
            })
            || old.reactions != new.reactions
        {
            return false;
        }
        (old.row.status == message_status::FAILED) == (new.row.status == message_status::FAILED)
    }

    fn apply_lock_icon(&self, icon: &gtk::Image, m: &MessageView) {
        let unencrypted = m
            .row
            .extra
            .get("unencrypted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let local_only = m
            .row
            .extra
            .get("local_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        for cls in [
            "message-meta",
            "lock-off",
            "trust-undecided",
            "trust-distrusted",
        ] {
            icon.remove_css_class(cls);
        }
        if !m.row.encryption.is_empty() {
            icon.set_icon_name(Some("ward-lock-symbolic"));
            icon.set_opacity(1.0);
            icon.add_css_class("message-meta");
            if m.row.trust_at_receipt == "undecided" {
                icon.add_css_class("trust-undecided");
            } else if m.row.trust_at_receipt == "distrusted" {
                icon.add_css_class("trust-distrusted");
            }
            let tip = if local_only {
                "Kept on this device only: you have no other device that can read it".to_string()
            } else {
                let trust_desc = match m.row.trust_at_receipt.as_str() {
                    "verified" => " from a verified device",
                    "trusted" | "blind" => " from a trusted device",
                    "undecided" => " from a device you haven't decided about",
                    "distrusted" => " from a distrusted device",
                    _ => "",
                };
                format!(
                    "Encrypted with {}{trust_desc}",
                    enc_display_name(&m.row.encryption)
                )
            };
            icon.set_tooltip_text(Some(&tip));
        } else if unencrypted {
            icon.set_icon_name(Some("ward-lock-open-symbolic"));
            icon.set_opacity(1.0);
            icon.add_css_class("lock-off");
            icon.set_tooltip_text(Some("Not encrypted"));
        } else {
            icon.set_icon_name(Some("ward-lock-symbolic"));
            icon.add_css_class("message-meta");
            icon.set_opacity(0.0);
            icon.set_tooltip_text(None);
        }
    }

    fn update_meta_in_place(&self, m: &MessageView) {
        self.apply_enc_css_class(m);
        if let Some(ref icon) = *self.lock_icon.borrow() {
            self.apply_lock_icon(icon, m);
        }
        let status = m.row.status;
        let icons = self.status_icons.borrow();
        let mut parent_overlay: Option<gtk::Widget> = None;
        for (&st, img) in icons.iter() {
            img.set_opacity(if st == status { 1.0 } else { 0.0 });
            if parent_overlay.is_none() {
                parent_overlay = img.parent();
            }
        }
        if let Some(overlay) = parent_overlay
            && let Some((_, tip)) = status_icon_spec(status)
        {
            overlay.set_tooltip_text(Some(tip));
        }
    }

    pub fn rebuild(self: &Rc<Self>, m: &MessageView, prev: Option<&MessageView>) {
        // Clone and drop the RefCell borrow before mutating `self.msg` below;
        // `if let Some(old) = self.msg.borrow().clone()` would keep the `Ref`
        // guard alive across `self.msg.borrow_mut()` and panic.
        let old = self.msg.borrow().clone();
        if let Some(old) = old
            && self.can_update_meta_in_place(&old, m)
        {
            *self.msg.borrow_mut() = Some(m.clone());
            self.update_meta_in_place(m);
            return;
        }
        if self.animating.get() {
            *self.msg.borrow_mut() = Some(m.clone());
            *self.pending_rebuild.borrow_mut() = Some((m.clone(), prev.cloned()));
            return;
        }
        self.force_rebuild(m, prev);
    }

    pub fn force_rebuild(self: &Rc<Self>, m: &MessageView, prev: Option<&MessageView>) {
        self.host.on_layout_changing();
        *self.msg.borrow_mut() = Some(m.clone());
        self.build(m, prev);
    }

    pub fn update_selection(&self) {
        let Some(m) = self.msg.borrow().clone() else {
            return;
        };
        if matches!(m.row.kind.as_str(), "status" | "call") {
            return;
        }
        if self.host.is_selected(m.row.id) {
            self.row.add_css_class("selected");
        } else {
            self.row.remove_css_class("selected");
        }
    }

    pub fn update_highlight(&self) {
        let Some(m) = self.msg.borrow().clone() else {
            return;
        };
        if matches!(m.row.kind.as_str(), "status" | "call") {
            return;
        }
        if self.host.highlight_id() == m.row.id {
            self.row.add_css_class("highlight");
        } else {
            self.row.remove_css_class("highlight");
        }
    }

    pub fn update_transfer_progress(&self, attachment_id: i64, progress: f64) {
        if let Some(card) = self.file_cards.borrow().get(&attachment_id) {
            card.set_progress(Some(progress));
        }
    }

    pub fn animate_in(self: &Rc<Self>) {
        let settings = &self.host.ctx().core.settings;
        let mut enabled = settings.get_bool("appearance.message_animations");
        if let Some(gtk_set) = gtk::Settings::default()
            && !gtk_set.is_gtk_enable_animations()
        {
            enabled = false;
        }
        if !enabled {
            self.animating.set(false);
            self.row.remove_css_class("animate-enter");
            return;
        }
        if self.animating.get() {
            return;
        }
        if let Some(id) = self.anim_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.flash_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }

        self.animating.set(true);
        self.row.remove_css_class("animate-enter");
        self.row.add_css_class("animate-enter");

        let layout = settings.get_str("appearance.layout");
        let is_outgoing = self.msg.borrow().as_ref().is_some_and(|m| m.row.direction == 1);
        if is_outgoing || matches!(layout.as_str(), "cozy" | "compact") {
            self.row.remove_css_class("enc-flash");
            self.row.add_css_class("enc-flash");
            let rw = Rc::downgrade(self);
            let fid = glib::timeout_add_local_once(
                std::time::Duration::from_millis(2600),
                move || {
                    if let Some(r) = rw.upgrade() {
                        *r.flash_timer.borrow_mut() = None;
                        r.row.remove_css_class("enc-flash");
                        r.row.remove_css_class("animate-enter");
                    }
                },
            );
            *self.flash_timer.borrow_mut() = Some(fid);
        }

        let rw = Rc::downgrade(self);
        let aid = glib::timeout_add_local_once(
            std::time::Duration::from_millis(250),
            move || {
                if let Some(r) = rw.upgrade() {
                    *r.anim_timer.borrow_mut() = None;
                    r.animating.set(false);
                    if !r.row.has_css_class("enc-flash") {
                        r.row.remove_css_class("animate-enter");
                    }
                    let pending = r.pending_rebuild.borrow_mut().take();
                    if let Some((m, prev)) = pending {
                        r.force_rebuild(&m, prev.as_ref());
                    }
                }
            },
        );
        *self.anim_timer.borrow_mut() = Some(aid);
    }

    fn enc_css_class(&self, m: &MessageView) -> &'static str {
        let mut enc = m.row.encryption.as_str();
        let unencrypted = m
            .row
            .extra
            .get("unencrypted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let chat_opt = self.host.chat();
        let fallback_enc;
        if enc.is_empty() && m.row.direction == 1 && !unencrypted
            && let Some(ref chat) = chat_opt
        {
            fallback_enc = self.host.ctx().core.e2e.method(chat);
            enc = fallback_enc;
        }
        match enc {
            "pq" | "pqxdh" | "spqr" | "matrix_e2ee" => "enc-pq",
            "omemo" | "omemo2" | "omemo-legacy" => "enc-omemo",
            _ => "enc-plain",
        }
    }

    fn apply_enc_css_class(&self, m: &MessageView) {
        let want = self.enc_css_class(m);
        for cls in ["enc-plain", "enc-omemo", "enc-pq"] {
            if cls == want {
                self.row.add_css_class(cls);
            } else {
                self.row.remove_css_class(cls);
            }
        }
    }

    pub fn refresh_avatar(&self) {
        let Some(ref av) = *self.avatar.borrow() else {
            return;
        };
        let Some(ref m) = *self.msg.borrow() else {
            return;
        };
        let name = self.host.display_name(m);
        let av_path = self.host.avatar_path(m);
        av.update(&name, &av_path, None);
    }

    fn clear_box(bx: &gtk::Box) {
        while let Some(ch) = bx.first_child() {
            bx.remove(&ch);
        }
    }

    fn build(self: &Rc<Self>, m: &MessageView, prev: Option<&MessageView>) {
        // Clear root focus before removing focused selectable labels inside GtkListView,
        // preventing `gtk_widget_is_ancestor` criticals and auto-selecting replacement labels.
        self.clear_focus_if_inside();
        Self::clear_box(&self.separator);
        Self::clear_box(&self.row);
        *self.avatar.borrow_mut() = None;
        *self.time_hover.borrow_mut() = None;
        *self.lock_icon.borrow_mut() = None;
        self.status_icons.borrow_mut().clear();
        self.file_cards.borrow_mut().clear();

        let settings = &self.host.ctx().core.settings;
        let layout = settings.get_str("appearance.layout");
        for cls in ["first", "outgoing", "selected", "highlight", "mention", "hovered"] {
            self.row.remove_css_class(cls);
        }

        // Date separator & "New messages" line
        if prev.is_none_or(|p| !widgets::same_day(p.row.timestamp, m.row.timestamp)) {
            self.separator.append(
                &gtk::Label::builder()
                    .label(widgets::day_label(m.row.timestamp))
                    .css_classes(["date-separator"])
                    .build(),
            );
        }
        let first_unread = self.host.first_unread_id();
        if first_unread != 0 && m.row.id == first_unread {
            let line = gtk::Box::builder()
                .spacing(8)
                .css_classes(["new-messages"])
                .margin_start(12)
                .margin_end(12)
                .build();
            line.append(&gtk::Separator::builder().hexpand(true).valign(gtk::Align::Center).build());
            line.append(&gtk::Label::new(Some("New messages")));
            line.append(&gtk::Separator::builder().hexpand(true).valign(gtk::Align::Center).build());
            self.separator.append(&line);
        }

        if m.row.kind == "status" || m.row.kind == "system" {
            let show_state = self
                .host
                .ctx()
                .core
                .settings
                .get_bool("chats.show_matrix_state_events");
            if m.row.kind == "system" && !show_state {
                let exp = gtk::Expander::builder()
                    .label("Room state event (hidden)")
                    .css_classes(["caption", "dim-label"])
                    .hexpand(true)
                    .build();
                exp.set_child(Some(
                    &gtk::Label::builder()
                        .label(&m.row.body)
                        .css_classes(["status-line"])
                        .wrap(true)
                        .build(),
                ));
                self.row.append(&exp);
            } else {
                self.row.append(
                    &gtk::Label::builder()
                        .label(&m.row.body)
                        .css_classes(["status-line"])
                        .hexpand(true)
                        .wrap(true)
                        .build(),
                );
            }
            return;
        }
        if m.row.kind == "call" {
            self.row.append(&self.build_call_line(m));
            return;
        }

        let cont = continues(prev, m);
        if !cont {
            self.row.add_css_class("first");
        }
        if m.row.direction == 1 {
            self.row.add_css_class("outgoing");
        }
        if self.host.is_selected(m.row.id) {
            self.row.add_css_class("selected");
        }
        if m.mentions_me {
            self.row.add_css_class("mention");
        }
        if self.host.highlight_id() == m.row.id {
            self.row.add_css_class("highlight");
        }
        self.apply_enc_css_class(m);

        let dark = style::is_dark();
        if layout == "compact" {
            self.build_compact(m, dark);
            return;
        }

        let chat_opt = self.host.chat();
        let is_group = chat_opt.as_ref().is_some_and(|c| c.is_group());
        let av_pref = settings.get_str("appearance.avatars");
        let show_avatar = av_pref == "always" || (av_pref == "groups" && is_group);
        let bubbles = layout == "bubbles" || layout.is_empty();
        let outgoing = m.row.direction == 1;

        if (show_avatar || bubbles) && !(bubbles && outgoing) && show_avatar {
            if !cont {
                let name = self.host.display_name(m);
                let av_path = self.host.avatar_path(m);
                let av = widgets::Avatar::new(36, &name, &av_path, None);
                av.widget().set_valign(gtk::Align::Start);
                av.widget().set_margin_top(2);
                self.row.append(av.widget());
                *self.avatar.borrow_mut() = Some(av);
            } else {
                let ts_pref = settings.get_str("appearance.timestamps");
                let spacer = gtk::Label::builder()
                    .css_classes(["message-time"])
                    .width_chars(6)
                    .xalign(0.5)
                    .valign(gtk::Align::Start)
                    .width_request(36)
                    .build();
                if ts_pref != "off" {
                    spacer.set_text(&widgets::clock(m.row.timestamp, settings, None));
                    spacer.set_opacity(if ts_pref == "hover" { 0.0 } else { 1.0 });
                }
                *self.time_hover.borrow_mut() = Some(spacer.clone());
                self.row.append(&spacer);
            }
        }

        let col = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .hexpand(!bubbles)
            .build();
        if bubbles {
            col.add_css_class("message-content");
            col.set_halign(if outgoing {
                gtk::Align::End
            } else {
                gtk::Align::Start
            });
            self.row.set_halign(gtk::Align::Fill);
            let wrap = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .hexpand(true)
                .halign(gtk::Align::Fill)
                .build();
            if outgoing {
                wrap.set_margin_start(48);
            } else {
                wrap.set_margin_end(48);
            }
            wrap.append(&col);
            self.row.append(&wrap);
        } else {
            self.row.append(&col);
        }

        if !cont && (!bubbles || (is_group && !outgoing)) {
            col.append(&self.build_header(m, !bubbles, dark));
        }
        if !m.row.reply_to.is_empty() && m.row.retracted == 0 {
            col.append(&self.build_reply_preview(m));
        }
        if let Some(content) = self.build_content_opt(m, dark) {
            col.append(&content);
        }

        if m.row.retracted == 0 {
            for att in &m.attachments {
                col.append(&self.build_attachment(m, att));
            }
            if let Some(loc_card) = self.build_location_card(m) {
                col.append(&loc_card);
            }
            if let Some(url_card) = self.build_url_preview_card(m) {
                col.append(&url_card);
            }
        }
        if let Some(thread_bar) = self.build_thread_summary_bar(m) {
            col.append(&thread_bar);
        }
        if !m.reactions.is_empty() {
            col.append(&self.build_reactions(m));
        }
        if let Some(receipts_row) = self.build_read_receipts_row(m) {
            col.append(&receipts_row);
        }
        if m.row.status == message_status::FAILED && outgoing {
            col.append(&self.build_failed(m));
        }
        if bubbles {
            let meta = gtk::Box::builder()
                .spacing(4)
                .halign(gtk::Align::End)
                .build();
            let clock_lbl = gtk::Label::builder()
                .label(widgets::clock(m.row.timestamp, settings, None))
                .css_classes(["message-time"])
                .build();
            meta.append(&clock_lbl);
            self.append_meta_icons(&meta, m);
            col.append(&meta);
        }
    }

    fn build_compact(self: &Rc<Self>, m: &MessageView, dark: bool) {
        let settings = &self.host.ctx().core.settings;
        let line = gtk::Box::builder().spacing(6).hexpand(true).build();
        if settings.get_str("appearance.timestamps") != "off" {
            line.append(
                &gtk::Label::builder()
                    .label(widgets::clock(m.row.timestamp, settings, None))
                    .css_classes(["message-time"])
                    .valign(gtk::Align::Start)
                    .build(),
            );
        }
        let name = gtk::Label::builder()
            .css_classes(["message-sender"])
            .valign(gtk::Align::Start)
            .build();
        let suffix = if is_me_action(&m.row.body).is_some() || m.row.kind == "me" {
            ""
        } else {
            ":"
        };
        name.set_markup(&format!("{}{suffix}", self.name_markup(m, dark)));
        line.append(&name);
        line.append(&self.build_content(m, dark));
        self.row.append(&line);
        if m.row.retracted == 0 {
            for att in &m.attachments {
                self.row.append(&self.build_attachment(m, att));
            }
        }
        if m.row.status == message_status::FAILED && m.row.direction == 1 {
            self.row.append(&self.build_failed(m));
        }
    }

    fn name_markup(&self, m: &MessageView, dark: bool) -> String {
        let name = self.host.display_name(m);
        if self.host.ctx().core.settings.get_bool("appearance.nick_colors") {
            let is_group = self.host.chat().is_some_and(|c| c.is_group());
            let key = if !is_group && !m.row.sender_jid.is_empty() {
                m.row.sender_jid.as_str()
            } else if !m.row.sender.is_empty() {
                m.row.sender.as_str()
            } else {
                name.as_str()
            };
            let col = colors::hex_color(key, dark);
            format!("<span foreground='{col}'>{}</span>", widgets::escape(&name))
        } else {
            widgets::escape(&name)
        }
    }

    fn build_header(self: &Rc<Self>, m: &MessageView, with_meta: bool, dark: bool) -> gtk::Widget {
        let settings = &self.host.ctx().core.settings;
        let head = gtk::Box::builder().spacing(6).build();
        let name = gtk::Label::builder()
            .css_classes(["message-sender"])
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        name.set_markup(&self.name_markup(m, dark));
        head.append(&name);
        if !with_meta {
            return head.upcast();
        }
        if settings.get_str("appearance.timestamps") != "off" {
            let t = gtk::Label::builder()
                .label(widgets::clock(m.row.timestamp, settings, None))
                .css_classes(["message-time"])
                .build();
            if let Some(dt) = glib::DateTime::from_unix_local(m.row.timestamp / 1000).ok()
                && let Ok(fmt) = dt.format("%c")
            {
                t.set_tooltip_text(Some(&fmt));
            }
            head.append(&t);
        }
        self.append_meta_icons(&head, m);
        head.upcast()
    }

    fn append_meta_icons(self: &Rc<Self>, bx: &gtk::Box, m: &MessageView) {
        let unencrypted = m
            .row
            .extra
            .get("unencrypted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let silent = m
            .row
            .extra
            .get("silent")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if !m.row.encryption.is_empty() || unencrypted || m.row.direction == 1 {
            let icon = gtk::Image::builder().pixel_size(14).build();
            self.apply_lock_icon(&icon, m);
            *self.lock_icon.borrow_mut() = Some(icon.clone());
            bx.append(&icon);
        }

        if m.row.encryption == "matrix_e2ee" && !m.row.trust_at_receipt.is_empty() {
            let (s_icon, s_css, s_tip) = match m.row.trust_at_receipt.as_str() {
                "verified" => (
                    "ward-shield-verified-symbolic",
                    "trust-verified",
                    "Sender verified (MSC4153)",
                ),
                "identity_changed" | "distrusted" => (
                    "ward-shield-off-symbolic",
                    "trust-distrusted",
                    "Sender identity changed / untrusted",
                ),
                _ => (
                    "ward-shield-warning-symbolic",
                    "trust-undecided",
                    "Sender unverified",
                ),
            };
            bx.append(
                &gtk::Image::builder()
                    .icon_name(s_icon)
                    .pixel_size(13)
                    .css_classes([s_css])
                    .tooltip_text(s_tip)
                    .build(),
            );
        }

        if silent {
            bx.append(
                &gtk::Image::builder()
                    .icon_name("notifications-disabled-symbolic")
                    .pixel_size(12)
                    .css_classes(["message-meta"])
                    .tooltip_text("Sent silently")
                    .build(),
            );
        }

        if m.row.edited {
            let ed = gtk::Button::builder()
                .label("edited")
                .css_classes(["flat", "message-meta"])
                .valign(gtk::Align::Center)
                .build();
            let host = Rc::clone(&self.host);
            let m_c = m.clone();
            ed.connect_clicked(move |_| host.on_show_edit_history(&m_c));
            bx.append(&ed);
        }

        if m.row.direction == 1 && status_icon_spec(m.row.status).is_some() {
            let overlay = self.build_status_stack(m.row.status);
            bx.append(&overlay);
        }
    }

    fn build_status_stack(&self, status: i32) -> gtk::Overlay {
        let overlay = gtk::Overlay::new();
        overlay.set_size_request(14, 14);
        let base = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        base.set_size_request(14, 14);
        overlay.set_child(Some(&base));

        let mut map = self.status_icons.borrow_mut();
        for st in [
            message_status::PENDING,
            message_status::SENT,
            message_status::DELIVERED,
            message_status::READ,
            message_status::FAILED,
        ] {
            if let Some((icon_name, _tip)) = status_icon_spec(st) {
                let img = gtk::Image::from_icon_name(icon_name);
                img.set_pixel_size(14);
                img.add_css_class("message-meta");
                if st == message_status::READ {
                    img.add_css_class("trust-trusted");
                } else if st == message_status::FAILED {
                    img.add_css_class("trust-distrusted");
                }
                img.set_opacity(if st == status { 1.0 } else { 0.0 });
                overlay.add_overlay(&img);
                map.insert(st, img);
            }
        }
        if let Some((_, tip)) = status_icon_spec(status) {
            overlay.set_tooltip_text(Some(tip));
        }
        overlay
    }

    fn build_reply_preview(&self, m: &MessageView) -> gtk::Widget {
        let btn = gtk::Button::builder()
            .css_classes(["flat", "reply-preview"])
            .halign(gtk::Align::Start)
            .tooltip_text("Go to the original message")
            .build();
        let bx = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(0)
            .build();
        let author = if m.reply_author.is_empty() {
            "Reply"
        } else {
            &m.reply_author
        };
        let preview = if m.reply_preview.is_empty() {
            "…"
        } else {
            &m.reply_preview
        };
        bx.append(
            &gtk::Label::builder()
                .label(author)
                .css_classes(["author"])
                .xalign(0.0)
                .build(),
        );
        bx.append(
            &gtk::Label::builder()
                .label(preview)
                .css_classes(["text"])
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .max_width_chars(60)
                .build(),
        );
        btn.set_child(Some(&bx));
        let host = Rc::clone(&self.host);
        let target = m.reply_target;
        let r_ref = m.row.reply_to.clone();
        if m.reply_preview.is_empty()
            && target == 0
            && !r_ref.is_empty()
            && let Some(ch) = self.host.chat()
            && let Some(mx) = self.host.ctx().core.backends.get_matrix(ch.row.account_id)
        {
            let rid = ch.row.jid.clone();
            let eid = r_ref.clone();
            self.host.ctx().spawn_detached(async move {
                let _ = mx.fetch_room_event_into_chat(&rid, &eid).await;
            });
        }
        btn.connect_clicked(move |_| host.on_jump_to(target, &r_ref));
        btn.upcast()
    }

    fn build_call_line(&self, m: &MessageView) -> gtk::Widget {
        let call = m.row.extra.get("call");
        let media = call
            .and_then(|c| c.get("media"))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>())
            .unwrap_or_default();
        let video = media.contains(&"video");
        let end = call.and_then(|c| c.get("end")).and_then(|v| v.as_str()).unwrap_or("");
        let outgoing = call
            .and_then(|c| c.get("outgoing"))
            .and_then(|v| v.as_bool())
            .unwrap_or(m.row.direction == 1);
        let missed = end == "missed" && !outgoing;

        let bx = gtk::Box::builder()
            .spacing(8)
            .halign(gtk::Align::Center)
            .hexpand(true)
            .build();
        bx.add_css_class("call-line");
        if missed {
            bx.add_css_class("missed");
        }
        let icon = if video {
            "camera-video-symbolic"
        } else if missed {
            "call-missed-symbolic"
        } else if outgoing {
            "call-outgoing-symbolic"
        } else {
            "call-incoming-symbolic"
        };
        bx.append(&gtk::Image::from_icon_name(icon));

        let summary = if !m.row.body.is_empty() {
            m.row.body.clone()
        } else {
            call.and_then(|c| c.get("summary"))
                .and_then(|v| v.as_str())
                .unwrap_or("Call")
                .to_string()
        };
        bx.append(&gtk::Label::new(Some(&summary)));
        bx.append(
            &gtk::Label::builder()
                .label(widgets::clock(
                    m.row.timestamp,
                    &self.host.ctx().core.settings,
                    None,
                ))
                .css_classes(["message-time"])
                .build(),
        );
        if self.host.chat().is_some_and(|c| !c.is_group()) {
            let back = gtk::Button::builder()
                .icon_name(if video {
                    "camera-video-symbolic"
                } else {
                    "call-start-symbolic"
                })
                .css_classes(["flat", "circular"])
                .tooltip_text("Call back")
                .build();
            let host = Rc::clone(&self.host);
            back.connect_clicked(move |_| host.on_start_call(video));
            bx.append(&back);
        }
        bx.upcast()
    }

    fn build_content(self: &Rc<Self>, m: &MessageView, dark: bool) -> gtk::Widget {
        self.build_content_opt(m, dark)
            .unwrap_or_else(|| gtk::Box::new(gtk::Orientation::Horizontal, 0).upcast())
    }

    fn build_content_opt(self: &Rc<Self>, m: &MessageView, dark: bool) -> Option<gtk::Widget> {
        if m.row.retracted > 0 {
            let mut text = match m.row.retracted {
                1 => "This message was deleted".to_string(),
                2 => "You deleted this message".to_string(),
                3 => "Removed by a moderator".to_string(),
                _ => "Deleted".to_string(),
            };
            if m.row.retracted == 3
                && let Some(reason) = m
                    .row
                    .extra
                    .get("moderation_reason")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            {
                text.push_str(": ");
                text.push_str(reason);
            }
            return Some(
                gtk::Label::builder()
                    .label(&text)
                    .css_classes(["message-deleted"])
                    .xalign(0.0)
                    .build()
                    .upcast(),
            );
        }

        // Outgoing failed messages/attachments already render `m.row.error` once next
        // to the Retry button via `build_failed`, so avoid duplicating it above the card.
        let outgoing_failed = m.row.status == message_status::FAILED && m.row.direction == 1;
        let decrypt_err = if !m.row.error.is_empty() && m.row.body.is_empty() && !outgoing_failed {
            m.row.error.clone()
        } else {
            m.row
                .extra
                .get("decrypt_error")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        if !decrypt_err.is_empty() {
            return Some(
                gtk::Label::builder()
                    .label(&decrypt_err)
                    .css_classes(["message-error"])
                    .xalign(0.0)
                    .wrap(true)
                    .build()
                    .upcast(),
            );
        }

        // Strip redundant attachment URLs (e.g. `aesgcm://...` or upload URLs from
        // older DB rows) so media bubbles show only the preview + optional caption.
        let visible_body = display_body_for_message(m);
        if visible_body.trim().is_empty() && m.row.extra.get("poll").is_none() {
            return None;
        }

        // Thread badge if this message belongs to a Matrix thread
        let wrap_with_thread = |inner: gtk::Widget| -> gtk::Widget {
            if m.row.thread_root_id.is_empty() {
                return inner;
            }
            let bx = gtk::Box::new(gtk::Orientation::Vertical, 3);
            let pill = gtk::Label::builder()
                .label("Thread reply")
                .xalign(0.0)
                .css_classes(["caption", "dim-label"])
                .build();
            bx.append(&pill);
            bx.append(&inner);
            bx.upcast()
        };

        // Matrix Poll widget (MSC3381)
        if let Some(poll) = m.row.extra.get("poll") {
            let question = poll
                .get("question")
                .and_then(|v| v.as_str())
                .unwrap_or("Poll");
            let kind = poll
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("disclosed");
            let tally = poll.get("tally");
            let closed = poll
                .get("closed")
                .and_then(|v| v.as_bool())
                .or_else(|| tally.and_then(|t| t.get("closed")).and_then(|v| v.as_bool()))
                .unwrap_or(false);
            let total_voters = tally
                .and_then(|t| t.get("total_voters"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let counts = tally.and_then(|t| t.get("counts")).and_then(|v| v.as_object());
            let own_uid = self
                .host
                .chat()
                .and_then(|c| self.host.ctx().core.backends.get_matrix(c.row.account_id))
                .and_then(|mx| mx.own_user_id())
                .unwrap_or_default();
            let own_votes: Vec<String> = tally
                .and_then(|t| t.get("voter_selections"))
                .and_then(|v| v.get(&own_uid))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();

            let card = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(6)
                .css_classes(["card"])
                .margin_top(2)
                .margin_bottom(2)
                .build();
            let q_lbl = gtk::Label::builder()
                .label(question)
                .xalign(0.0)
                .wrap(true)
                .css_classes(["heading"])
                .margin_start(8)
                .margin_end(8)
                .margin_top(8)
                .build();
            card.append(&q_lbl);

            let show_counts = kind != "undisclosed" || closed;

            if let Some(answers) = poll.get("answers").and_then(|v| v.as_array()) {
                for ans in answers {
                    let ans_id = ans.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let ans_text = ans.get("text").and_then(|v| v.as_str()).unwrap_or(ans_id);
                    let cnt = counts
                        .and_then(|c| c.get(ans_id))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize;
                    let is_mine = own_votes.iter().any(|v| v == ans_id);

                    let opt_box = gtk::Box::builder()
                        .orientation(gtk::Orientation::Vertical)
                        .spacing(2)
                        .margin_start(8)
                        .margin_end(8)
                        .build();
                    let btn_lbl = if show_counts {
                        let check = if is_mine { "✓ " } else { "" };
                        format!("{check}{ans_text}  ({cnt})")
                    } else {
                        let check = if is_mine { "✓ " } else { "" };
                        format!("{check}{ans_text}")
                    };
                    let btn = gtk::Button::builder()
                        .label(&btn_lbl)
                        .sensitive(!closed)
                        .css_classes(if is_mine {
                            vec!["suggested-action"]
                        } else {
                            vec!["flat"]
                        })
                        .build();
                    let host_c = Rc::clone(&self.host);
                    let msg_c = m.clone();
                    let aid_s = ans_id.to_string();
                    btn.connect_clicked(move |_| {
                        host_c.on_vote_poll(&msg_c, &aid_s);
                    });
                    opt_box.append(&btn);

                    if show_counts {
                        let frac = if total_voters > 0 {
                            (cnt as f64 / total_voters as f64).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let bar = gtk::ProgressBar::builder()
                            .fraction(frac)
                            .show_text(false)
                            .build();
                        opt_box.append(&bar);
                    }
                    card.append(&opt_box);
                }
            }

            let footer = gtk::Box::builder()
                .spacing(8)
                .margin_start(8)
                .margin_end(8)
                .margin_bottom(6)
                .build();
            let status_txt = if closed {
                format!("Poll ended · {total_voters} votes")
            } else if kind == "undisclosed" {
                format!("Undisclosed poll · {total_voters} votes")
            } else {
                format!("{total_voters} votes")
            };
            footer.append(
                &gtk::Label::builder()
                    .label(&status_txt)
                    .xalign(0.0)
                    .hexpand(true)
                    .css_classes(["caption", "dim-label"])
                    .build(),
            );
            if !closed && m.row.direction == 1 {
                let close_btn = gtk::Button::builder()
                    .label("Close Poll")
                    .css_classes(["flat", "destructive-action", "caption"])
                    .build();
                let host_c = Rc::clone(&self.host);
                let msg_c = m.clone();
                close_btn.connect_clicked(move |_| {
                    host_c.on_close_poll(&msg_c);
                });
                footer.append(&close_btn);
            }
            card.append(&footer);
            return Some(wrap_with_thread(card.upcast()));
        }

        // Matrix rich HTML (`formatted_body`)
        if let Some(fmt_html) = m.row.extra.get("formatted_body").and_then(|v| v.as_str())
            && !fmt_html.trim().is_empty()
        {
            let bx = gtk::Box::new(gtk::Orientation::Vertical, 4);
            let renderer = Renderer::new(
                dark,
                false,
                Some({
                    let host = Rc::clone(&self.host);
                    Rc::new(move |uri, txt| host.on_link(uri, txt))
                }),
                Some({
                    let host = Rc::clone(&self.host);
                    Rc::new(move |code| host.on_code_copy(code))
                }),
                None,
            );
            renderer.render_matrix_html_into(&bx, fmt_html);
            if bx.first_child().is_some() {
                return Some(wrap_with_thread(bx.upcast()));
            }
        }

        // Matrix Spoiler reveal (`||spoiler||` or `[spoiler]...[/spoiler]` or `data-mx-spoiler`)
        if let Some((reason, hidden)) = parse_spoiler(&visible_body) {
            let bx = gtk::Box::new(gtk::Orientation::Vertical, 4);
            let rev = gtk::Revealer::builder()
                .transition_type(gtk::RevealerTransitionType::SlideDown)
                .reveal_child(false)
                .build();
            let hidden_lbl = gtk::Label::builder()
                .label(&hidden)
                .xalign(0.0)
                .wrap(true)
                .selectable(true)
                .css_classes(["message-text"])
                .build();
            rev.set_child(Some(&hidden_lbl));
            let btn_label = if reason.is_empty() {
                "Reveal spoiler".to_string()
            } else {
                format!("Reveal spoiler ({reason})")
            };
            let btn = gtk::Button::builder()
                .label(&btn_label)
                .halign(gtk::Align::Start)
                .css_classes(["pill"])
                .build();
            let rev_c = rev.clone();
            let btn_c = btn.clone();
            btn.connect_clicked(move |_| {
                let next = !rev_c.reveals_child();
                rev_c.set_reveal_child(next);
                btn_c.set_label(if next { "Hide spoiler" } else { &btn_label });
            });
            bx.append(&btn);
            bx.append(&rev);
            return Some(wrap_with_thread(bx.upcast()));
        }

        let action = m.row.kind == "me" || is_me_action(&visible_body).is_some();
        let body = if action && visible_body.starts_with("/me ") {
            format!("{} {}", self.host.display_name(m), &visible_body[4..])
        } else {
            visible_body.clone()
        };

        let settings = &self.host.ctx().core.settings;
        if is_jumbo_emoji(&visible_body) && settings.get_bool("appearance.large_emoji") {
            return Some(
                gtk::Label::builder()
                    .label(&body)
                    .xalign(0.0)
                    .css_classes(["message-text", "emoji-only"])
                    .selectable(true)
                    .build()
                    .upcast(),
            );
        }

        let nicks = if body.contains('@') {
            Some(self.host.mention_names())
        } else {
            None
        };
        let doc = render::parsed(
            m.row.id,
            &body,
            m.row.is_markdown,
            nicks.as_ref(),
            settings.get_bool("chats.markdown_others"),
        );

        let renderer = Renderer::new(
            dark,
            action,
            Some({
                let host = Rc::clone(&self.host);
                Rc::new(move |uri, txt| host.on_link(uri, txt))
            }),
            Some({
                let host = Rc::clone(&self.host);
                Rc::new(move |code| host.on_code_copy(code))
            }),
            Some({
                let host = Rc::clone(&self.host);
                let msg_c = m.clone();
                Rc::new(move |task_idx| host.on_task_toggle(&msg_c, task_idx))
            }),
        );
        let w = if doc.blocks.len() == 1 && matches!(doc.blocks[0], Block::Paragraph(_)) {
            renderer
                .block(&doc.blocks[0])
                .unwrap_or_else(|| renderer.build(&doc))
        } else {
            renderer.build(&doc)
        };

        if m.row
            .extra
            .get("unencrypted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            w.add_css_class("message-unencrypted");
            w.set_tooltip_text(Some("This message was not encrypted, although this chat is"));
        }

        if let Some(spoiler_val) = m.row.extra.get("spoiler")
            && !spoiler_val.is_null()
        {
            let hint = spoiler_val
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("Spoiler");
            let exp = gtk::Expander::builder()
                .label(hint)
                .css_classes(["spoiler-hint"])
                .child(&w)
                .build();
            return Some(wrap_with_thread(exp.upcast()));
        }

        let limit = settings.get_i64("chats.collapse_after").max(0) as usize;
        let line_count = body.bytes().filter(|&b| b == b'\n').count();
        if limit > 0 && line_count > limit {
            let bx = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .build();
            if !self.expanded.get() {
                let sc = gtk::ScrolledWindow::builder()
                    .vscrollbar_policy(gtk::PolicyType::External)
                    .hscrollbar_policy(gtk::PolicyType::Never)
                    .propagate_natural_width(true)
                    .propagate_natural_height(true)
                    .max_content_height((limit as i32) * 22)
                    .min_content_height((limit as i32) * 22)
                    .child(&w)
                    .build();
                bx.append(&sc);
                let more = gtk::Button::builder()
                    .label("Show more")
                    .css_classes(["flat"])
                    .halign(gtk::Align::Start)
                    .build();
                let rw = Rc::downgrade(self);
                let m_c = m.clone();
                more.connect_clicked(move |_| {
                    if let Some(r) = rw.upgrade() {
                        r.expanded.set(true);
                        let prev = r.host.previous(m_c.row.id);
                        r.force_rebuild(&m_c, prev.as_ref());
                    }
                });
                bx.append(&more);
            } else {
                bx.append(&w);
                let less = gtk::Button::builder()
                    .label("Show less")
                    .css_classes(["flat"])
                    .halign(gtk::Align::Start)
                    .build();
                let rw = Rc::downgrade(self);
                let m_c = m.clone();
                less.connect_clicked(move |_| {
                    if let Some(r) = rw.upgrade() {
                        r.expanded.set(false);
                        let prev = r.host.previous(m_c.row.id);
                        r.force_rebuild(&m_c, prev.as_ref());
                    }
                });
                bx.append(&less);
            }
            return Some(wrap_with_thread(bx.upcast()));
        }

        Some(wrap_with_thread(w))
    }

    fn build_attachment(self: &Rc<Self>, m: &MessageView, att: &AttachmentRow) -> gtk::Widget {
        let is_image = att.mime.starts_with("image/");
        let is_audio = att.mime.starts_with("audio/");
        let is_video = att.mime.starts_with("video/");

        let thumb = (!att.thumbnail.is_empty() && Path::new(&att.thumbnail).exists())
            .then(|| PathBuf::from(&att.thumbnail));
        let local = (!att.local_path.is_empty() && Path::new(&att.local_path).exists())
            .then(|| PathBuf::from(&att.local_path));

        if is_image && (local.is_some() || thumb.is_some()) {
            let is_sticker = m.row.kind == "sticker"
                || m.row
                    .extra
                    .get("sticker")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let img_path = local.clone().or_else(|| thumb.clone()).unwrap();
            let cached = widgets::cached_texture(&img_path, widgets::IMAGE_PIXELS);
            let pic = gtk::Picture::new();
            pic.set_can_shrink(true);
            pic.set_content_fit(gtk::ContentFit::Contain);
            let w = att.width.unwrap_or(if is_sticker { 180 } else { 360 }).max(1) as f64;
            let h = att.height.unwrap_or(if is_sticker { 180 } else { 240 }).max(1) as f64;
            let max_w = if is_sticker { 200.0 } else { 440.0 };
            let max_h = if is_sticker { 200.0 } else { 320.0 };
            let scale = (max_w / w).min(max_h / h).min(1.0);
            pic.set_size_request((w * scale).max(80.0) as i32, (h * scale).max(60.0) as i32);
            if !is_sticker {
                pic.add_css_class("attachment-image");
            }

            if let Some(ref tex) = cached {
                pic.set_paintable(Some(tex));
            } else {
                if let Some(bh) = att
                    .thumbnail
                    .strip_prefix("blurhash:")
                    .or_else(|| m.row.extra.get("blurhash").and_then(|v| v.as_str()))
                    && let Some(bh_tex) = widgets::decode_blurhash_texture(bh, 32, 32)
                {
                    pic.set_paintable(Some(&bh_tex));
                }
                let rw = Rc::downgrade(self);
                let pw = pic.downgrade();
                let expected_id = m.row.id;
                let fallback = if local.is_some() { thumb.clone() } else { None };
                widgets::texture_async(&img_path, widgets::IMAGE_PIXELS, move |loaded| {
                    let Some(r) = rw.upgrade() else {
                        return;
                    };
                    let Some(p) = pw.upgrade() else {
                        return;
                    };
                    if r.message_id() != Some(expected_id) || p.parent().is_none() {
                        return;
                    }
                    if let Some(tex) = loaded {
                        if r.host.is_sticking() {
                            r.host.on_layout_changing();
                        }
                        p.set_paintable(Some(&tex));
                        if r.host.is_sticking() {
                            r.host.on_queue_settle_bottom();
                        }
                    } else if let Some(fb) = fallback {
                        let pw2 = p.downgrade();
                        let rw2 = Rc::downgrade(&r);
                        widgets::texture_async(&fb, widgets::IMAGE_PIXELS, move |tex2| {
                            if let (Some(r2), Some(p2), Some(t2)) =
                                (rw2.upgrade(), pw2.upgrade(), tex2)
                                && r2.message_id() == Some(expected_id)
                            {
                                p2.set_paintable(Some(&t2));
                            }
                        });
                    }
                });
            }

            let btn = gtk::Button::builder()
                .css_classes(["flat"])
                .halign(gtk::Align::Start)
                .tooltip_text(&att.name)
                .child(&pic)
                .build();
            let host = Rc::clone(&self.host);
            let m_c = m.clone();
            let att_c = att.clone();
            btn.connect_clicked(move |_| host.on_open_attachment(&m_c, &att_c));
            return btn.upcast();
        }

        if let Some(ref local_p) = local {
            if is_audio {
                let player = widgets::AudioPlayer::new(
                    local_p,
                    if att.name.is_empty() {
                        "Audio message"
                    } else {
                        &att.name
                    },
                    att.duration,
                );
                let sv = gtk::Button::builder()
                    .icon_name("document-save-symbolic")
                    .css_classes(["flat", "circular"])
                    .tooltip_text("Save as…")
                    .build();
                let host = Rc::clone(&self.host);
                let m_c = m.clone();
                let att_c = att.clone();
                sv.connect_clicked(move |_| host.on_save_attachment(&m_c, &att_c));
                player.widget().append(&sv);
                return player.widget().clone().upcast();
            }
            if is_video {
                let host = Rc::clone(&self.host);
                let m_c = m.clone();
                let att_c = att.clone();
                return video::attachment_widget(
                    local_p,
                    true,
                    Some(Rc::new(move || host.on_save_attachment(&m_c, &att_c))),
                );
            }
        }

        let card = widgets::FileCard::new(&att.name, att.size, &att.mime);
        card.widget().set_halign(gtk::Align::Start);
        let mut sub_parts = Vec::new();
        if let Some(sz) = att.size
            && sz > 0
        {
            sub_parts.push(widgets::human_size(sz as u64));
        }
        if !att.aes_key.is_empty() || att.url.starts_with("aesgcm://") {
            sub_parts.push("encrypted".to_string());
        }
        if att.state == "failed" {
            card.set_status_text("Failed");
        } else if !sub_parts.is_empty() {
            card.set_status_text(&sub_parts.join(" · "));
        }

        if matches!(att.state.as_str(), "downloading" | "uploading") {
            card.set_progress(Some(0.0));
            self.file_cards.borrow_mut().insert(att.id, card.clone());
            let cancel = gtk::Button::builder()
                .icon_name("window-close-symbolic")
                .css_classes(["flat", "circular"])
                .tooltip_text("Cancel")
                .build();
            let ctx = Arc::clone(self.host.ctx());
            let att_id = att.id;
            cancel.connect_clicked(move |_| ctx.core.files.cancel_transfer(att_id));
            card.add_action_button(&cancel);
        } else if let Some(local_p) = local {
            let op = gtk::Button::builder()
                .icon_name("document-open-symbolic")
                .css_classes(["flat", "circular"])
                .tooltip_text("Open")
                .build();
            let ctx = Arc::clone(self.host.ctx());
            op.connect_clicked(move |_| {
                widgets::open_file(ctx.window().as_ref(), &local_p);
            });
            card.add_action_button(&op);

            let sv = gtk::Button::builder()
                .icon_name("document-save-symbolic")
                .css_classes(["flat", "circular"])
                .tooltip_text("Save as…")
                .build();
            let host = Rc::clone(&self.host);
            let m_c = m.clone();
            let att_c = att.clone();
            sv.connect_clicked(move |_| host.on_save_attachment(&m_c, &att_c));
            card.add_action_button(&sv);
        } else if !att.url.is_empty() {
            let dl = gtk::Button::builder()
                .icon_name("folder-download-symbolic")
                .css_classes(["flat", "circular"])
                .tooltip_text("Download")
                .build();
            let host = Rc::clone(&self.host);
            let m_c = m.clone();
            let att_c = att.clone();
            dl.connect_clicked(move |_| host.on_download_attachment(&m_c, &att_c));
            card.add_action_button(&dl);
        }

        card.widget().clone().upcast()
    }

    fn build_reactions(&self, m: &MessageView) -> gtk::Widget {
        let flow = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .column_spacing(4)
            .row_spacing(4)
            .max_children_per_line(12)
            .homogeneous(false)
            .build();
        for rx in &m.reactions {
            let mut classes = vec!["reaction"];
            if rx.includes_me {
                classes.push("mine");
            }
            let b = gtk::ToggleButton::builder()
                .label(format!("{} {}", rx.emoji, rx.senders.len()))
                .active(rx.includes_me)
                .css_classes(classes)
                .tooltip_text(rx.senders.join(", "))
                .build();
            let host = Rc::clone(&self.host);
            let m_c = m.clone();
            let emoji = rx.emoji.clone();
            b.connect_clicked(move |_| host.on_react(&m_c, &emoji));
            flow.insert(&b, -1);
        }
        flow.upcast()
    }

    fn build_failed(&self, m: &MessageView) -> gtk::Widget {
        let bx = gtk::Box::builder().spacing(6).build();
        let err = if m.row.error.is_empty() {
            "Not sent"
        } else {
            &m.row.error
        };
        bx.append(
            &gtk::Label::builder()
                .label(err)
                .css_classes(["message-error"])
                .wrap(true)
                .xalign(0.0)
                .hexpand(true)
                .build(),
        );
        let retry = gtk::Button::builder()
            .label("Retry")
            .css_classes(["flat"])
            .build();
        let host = Rc::clone(&self.host);
        let m_c = m.clone();
        retry.connect_clicked(move |_| host.on_retry(&m_c));
        bx.append(&retry);
        bx.upcast()
    }

    fn build_thread_summary_bar(&self, m: &MessageView) -> Option<gtk::Widget> {
        let count = m
            .row
            .extra
            .get("thread_reply_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if count == 0 {
            return None;
        }
        let root_id = m.row.stanza_id.as_deref().or(m.row.msg_id.as_deref())?;
        let label = format!(
            "{count} {} →",
            if count == 1 { "reply" } else { "replies" }
        );
        let btn = gtk::Button::builder()
            .label(&label)
            .halign(gtk::Align::Start)
            .css_classes(["flat", "pill", "caption", "accent"])
            .build();
        let host = Rc::clone(&self.host);
        let rid = root_id.to_string();
        btn.connect_clicked(move |_| host.on_open_thread(&rid));
        Some(btn.upcast())
    }

    fn build_read_receipts_row(&self, m: &MessageView) -> Option<gtk::Widget> {
        let ev_id = m.row.stanza_id.as_deref()?;
        let receipts = self.host.read_receipts_for(ev_id);
        if receipts.is_empty() {
            return None;
        }
        let bx = gtk::Box::builder()
            .spacing(3)
            .halign(gtk::Align::End)
            .margin_top(2)
            .build();
        for r in receipts.iter().take(6) {
            let av = widgets::Avatar::new(16, &r.user_id, "", None);
            av.widget()
                .set_tooltip_text(Some(&format!("Read by {}", r.user_id)));
            bx.append(av.widget());
        }
        if receipts.len() > 6 {
            bx.append(
                &gtk::Label::builder()
                    .label(&format!("+{}", receipts.len() - 6))
                    .css_classes(["caption", "dim-label"])
                    .build(),
            );
        }
        Some(bx.upcast())
    }

    fn build_location_card(&self, m: &MessageView) -> Option<gtk::Widget> {
        let geo = m
            .row
            .extra
            .get("location")
            .and_then(|v| v.get("geo_uri"))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| {
                m.row
                    .body
                    .split_whitespace()
                    .find(|w| w.starts_with("geo:"))
                    .map(|w| w.trim_matches(|c| c == '(' || c == ')').to_string())
            })?;
        let coords = geo.strip_prefix("geo:")?;
        let coords_only = coords.split(';').next().unwrap_or(coords);
        let (lat_s, lon_s) = coords_only.split_once(',')?;
        let lat: f64 = lat_s.trim().parse().ok()?;
        let lon: f64 = lon_s.trim().parse().ok()?;

        let card = gtk::Box::builder()
            .spacing(8)
            .css_classes(["card"])
            .margin_top(2)
            .margin_bottom(2)
            .build();
        let inner = gtk::Box::builder()
            .spacing(8)
            .margin_start(10)
            .margin_end(10)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        inner.append(&gtk::Image::from_icon_name("mark-location-symbolic"));
        let txt = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .build();
        txt.append(
            &gtk::Label::builder()
                .label("Shared Location")
                .xalign(0.0)
                .css_classes(["heading", "caption"])
                .build(),
        );
        txt.append(
            &gtk::Label::builder()
                .label(&format!("{lat:.5}, {lon:.5}"))
                .xalign(0.0)
                .css_classes(["dim-label", "caption"])
                .build(),
        );
        inner.append(&txt);
        let open = gtk::Button::builder()
            .label("Open Map")
            .css_classes(["flat", "caption"])
            .build();
        let map_url = format!(
            "https://www.openstreetmap.org/?mlat={lat}&mlon={lon}#map=16/{lat}/{lon}"
        );
        let host = Rc::clone(&self.host);
        open.connect_clicked(move |_| {
            let _ = host.on_link(&map_url, "Open Map");
        });
        inner.append(&open);
        card.append(&inner);
        Some(card.upcast())
    }

    fn build_url_preview_card(self: &Rc<Self>, m: &MessageView) -> Option<gtk::Widget> {
        if !self
            .host
            .ctx()
            .core
            .settings
            .get_bool("chats.matrix_url_previews")
        {
            return None;
        }
        let chat = self.host.chat()?;
        let mx = self.host.ctx().core.backends.get_matrix(chat.row.account_id)?;
        let url = m
            .row
            .body
            .split_whitespace()
            .find(|w| w.starts_with("https://") || w.starts_with("http://"))?
            .trim_end_matches(|c: char| matches!(c, ')' | ']' | ',' | '.'))
            .to_string();

        let cached = URL_PREVIEW_CACHE.with(|c| c.borrow().get(&url).cloned());
        if let Some(None) = cached {
            return None;
        }

        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .css_classes(["card"])
            .margin_top(4)
            .build();
        let inner = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .margin_start(10)
            .margin_end(10)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        card.append(&inner);

        let populate = |bx: &gtk::Box, p: &ward_matrix::media::UrlPreviewResponse| {
            if let Some(ref title) = p.title
                && !title.is_empty()
            {
                bx.append(
                    &gtk::Label::builder()
                        .label(title)
                        .xalign(0.0)
                        .css_classes(["heading", "caption"])
                        .wrap(true)
                        .lines(2)
                        .ellipsize(pango::EllipsizeMode::End)
                        .build(),
                );
            }
            if let Some(ref desc) = p.description
                && !desc.is_empty()
            {
                bx.append(
                    &gtk::Label::builder()
                        .label(desc)
                        .xalign(0.0)
                        .css_classes(["caption", "dim-label"])
                        .wrap(true)
                        .lines(2)
                        .ellipsize(pango::EllipsizeMode::End)
                        .build(),
                );
            }
        };

        if let Some(Some(prev)) = cached {
            if prev.title.is_none() && prev.description.is_none() {
                return None;
            }
            populate(&inner, &prev);
            return Some(card.upcast());
        }

        card.set_visible(false);
        let card_w = card.downgrade();
        let inner_w = inner.downgrade();
        let url_c = url.clone();
        self.host.ctx().spawn_bg(
            async move {
                let res = mx.preview_url(&url_c, None).await.ok();
                (url_c, res)
            },
            move |(url_c, res)| {
                URL_PREVIEW_CACHE.with(|c| {
                    c.borrow_mut().insert(url_c, res.clone());
                });
                if let (Some(p), Some(cw), Some(iw)) = (res, card_w.upgrade(), inner_w.upgrade())
                    && (p.title.is_some() || p.description.is_some())
                {
                    if let Some(ref title) = p.title
                        && !title.is_empty()
                    {
                        iw.append(
                            &gtk::Label::builder()
                                .label(title)
                                .xalign(0.0)
                                .css_classes(["heading", "caption"])
                                .wrap(true)
                                .lines(2)
                                .ellipsize(pango::EllipsizeMode::End)
                                .build(),
                        );
                    }
                    if let Some(ref desc) = p.description
                        && !desc.is_empty()
                    {
                        iw.append(
                            &gtk::Label::builder()
                                .label(desc)
                                .xalign(0.0)
                                .css_classes(["caption", "dim-label"])
                                .wrap(true)
                                .lines(2)
                                .ellipsize(pango::EllipsizeMode::End)
                                .build(),
                        );
                    }
                    cw.set_visible(true);
                }
            },
        );
        Some(card.upcast())
    }

    fn hover(self: &Rc<Self>, inside: bool) {
        self.host.on_row_hover(self, inside);
        if let Some(ref lbl) = *self.time_hover.borrow()
            && self.host.ctx().core.settings.get_str("appearance.timestamps") == "hover"
        {
            lbl.set_opacity(if inside { 1.0 } else { 0.0 });
        }
    }
}

thread_local! {
    static URL_PREVIEW_CACHE: RefCell<HashMap<String, Option<ward_matrix::media::UrlPreviewResponse>>> =
        RefCell::new(HashMap::new());
}

/// Extract selected text from any `gtk::Label` or `gtk::TextView` inside `widget`
/// for the "Copy selection" right-click menu item.
pub fn selected_text(widget: &gtk::Widget) -> String {
    if let Ok(lbl) = widget.clone().downcast::<gtk::Label>()
        && lbl.is_selectable()
        && let Some((start, end)) = lbl.selection_bounds()
        && end > start
    {
        let txt = lbl.text();
        return txt
            .chars()
            .skip(start as usize)
            .take((end - start) as usize)
            .collect();
    }
    if let Ok(tv) = widget.clone().downcast::<gtk::TextView>() {
        let buf = tv.buffer();
        if let Some((start, end)) = buf.selection_bounds() {
            return buf.text(&start, &end, false).to_string();
        }
        return String::new();
    }
    let mut parts = Vec::new();
    let mut child = widget.first_child();
    while let Some(c) = child {
        let t = selected_text(&c);
        if !t.is_empty() {
            parts.push(t);
        }
        child = c.next_sibling();
    }
    parts.join("\n")
}

fn parse_spoiler(body: &str) -> Option<(String, String)> {
    let trimmed = body.trim();
    if let Some(rest) = trimmed.strip_prefix("||")
        && let Some(inner) = rest.strip_suffix("||")
        && !inner.is_empty()
    {
        return Some((String::new(), inner.to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("[spoiler]")
        && let Some(inner) = rest.strip_suffix("[/spoiler]")
        && !inner.is_empty()
    {
        return Some((String::new(), inner.to_string()));
    }
    if trimmed.contains("data-mx-spoiler") {
        let stripped = trimmed
            .replace("<span data-mx-spoiler>", "")
            .replace("</span>", "");
        return Some(("Matrix spoiler".to_string(), stripped));
    }
    None
}

fn display_body_for_message(m: &MessageView) -> String {
    if m.attachments.is_empty() || m.row.body.trim().is_empty() {
        return m.row.body.clone();
    }
    let att_urls: std::collections::HashSet<&str> = m
        .attachments
        .iter()
        .map(|a| a.url.trim())
        .filter(|u| !u.is_empty())
        .collect();
    if att_urls.is_empty() {
        return m.row.body.clone();
    }
    let kept: Vec<&str> = m
        .row
        .body
        .lines()
        .filter(|line| {
            let t = line.trim();
            !att_urls.contains(t)
        })
        .collect();
    kept.join("\n").trim().to_string()
}
