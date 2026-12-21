//! Multi-line message composer with formatting toolbar, reply/edit banner,
//! attachment staging & clipboard paste, `/commands`, `@mention` & `:emoji:`
//! autocomplete, emoji picker, silent send, and scheduled message dialogs.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, TimeDelta};
use gtk4 as gtk;
use gtk::{gdk, gio, glib, pango};
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::{ChatRuntime, MessageView, Protocol, ScheduledRow};
use ward_markup::emoji;

use super::emoji_picker;
use crate::context::AppContext;
use crate::widgets;

const TYPING_PAUSE_MS: u64 = 5000;
const MAX_HEIGHT: i32 = 200;

#[derive(Clone)]
pub struct ComposerCallbacks {
    pub mention_names: Rc<dyn Fn() -> Vec<String>>,
    pub scroll_to_bottom: Rc<dyn Fn()>,
    pub scroll_pages: Rc<dyn Fn(f64)>,
    pub edit_last: Rc<dyn Fn()>,
    pub close_chat: Rc<dyn Fn()>,
}

#[derive(Clone)]
pub struct Composer {
    ctx: Arc<AppContext>,
    root: gtk::Box,
    banner: gtk::Revealer,
    banner_box: gtk::Box,
    banner_icon: gtk::Image,
    banner_title: gtk::Label,
    banner_text: gtk::Label,
    toolbar: gtk::Box,
    staging_box: gtk::Box,
    staged_files: Rc<RefCell<Vec<PathBuf>>>,
    scroller: gtk::ScrolledWindow,
    text_view: gtk::TextView,
    buffer: gtk::TextBuffer,
    placeholder: gtk::Label,
    send_button: gtk::Button,
    voice_button: gtk::ToggleButton,
    voice_recorder: Rc<RefCell<Option<widgets::VoiceRecorder>>>,
    voice_timer: Rc<RefCell<Option<glib::SourceId>>>,
    matrix_more_btn: gtk::MenuButton,
    disabled_label: gtk::Label,
    input_row: gtk::Box,
    send_menu_popover: Rc<RefCell<Option<gtk::Popover>>>,
    completion_popover: gtk::Popover,
    completion_list: gtk::ListBox,
    completions: Rc<RefCell<Vec<(String, String)>>>,
    completion_word: Rc<RefCell<String>>,
    chat: Rc<RefCell<Option<ChatRuntime>>>,
    reply_to: Rc<RefCell<Option<MessageView>>>,
    thread_root_id: Rc<RefCell<Option<String>>>,
    editing: Rc<RefCell<Option<MessageView>>>,
    loading: Rc<Cell<bool>>,
    pause_timer: Rc<RefCell<Option<glib::SourceId>>>,
    last_typed_us: Rc<Cell<i64>>,
    fit_queued: Rc<Cell<bool>>,
    last_fit: Rc<Cell<(i32, bool)>>,
    callbacks: ComposerCallbacks,
}

impl Composer {
    pub fn new(ctx: Arc<AppContext>, callbacks: ComposerCallbacks) -> Rc<Self> {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .css_classes(["composer"])
            .build();

        // Reply / edit banner
        let banner = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .build();
        let banner_box = gtk::Box::builder()
            .spacing(8)
            .css_classes(["composer-banner"])
            .build();
        let banner_icon = gtk::Image::new();
        banner_box.append(&banner_icon);
        let texts = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .build();
        let banner_title = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["heading"])
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let banner_text = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["dim-label"])
            .build();
        texts.append(&banner_title);
        texts.append(&banner_text);
        banner_box.append(&texts);
        let close_banner = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .css_classes(["flat", "circular"])
            .valign(gtk::Align::Center)
            .tooltip_text("Cancel (Escape)")
            .build();
        banner_box.append(&close_banner);
        banner.set_child(Some(&banner_box));
        root.append(&banner);

        // Optional formatting toolbar
        let toolbar = gtk::Box::builder()
            .spacing(2)
            .margin_start(8)
            .visible(ctx.core.settings.get_bool("chats.toolbar"))
            .build();
        root.append(&toolbar);

        // Staged attachments strip
        let staging_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .margin_start(8)
            .margin_end(8)
            .visible(false)
            .build();
        root.append(&staging_box);

        // Disabled banner (e.g. Tombstone upgraded room)
        let disabled_label = gtk::Label::builder()
            .xalign(0.5)
            .css_classes(["dim-label", "caption"])
            .margin_top(6)
            .margin_bottom(6)
            .visible(false)
            .build();
        root.append(&disabled_label);

        // Input row
        let row = gtk::Box::builder().spacing(6).build();
        root.append(&row);

        let attach_button = gtk::Button::builder()
            .icon_name("ward-attach-symbolic")
            .css_classes(["flat", "circular"])
            .valign(gtk::Align::Center)
            .tooltip_text("Send a file")
            .build();
        row.append(&attach_button);

        let matrix_more_btn = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .css_classes(["flat", "circular"])
            .valign(gtk::Align::Center)
            .tooltip_text("Poll, Location…")
            .visible(false)
            .build();
        row.append(&matrix_more_btn);

        let voice_button = gtk::ToggleButton::builder()
            .icon_name("ward-mic-symbolic")
            .css_classes(["flat", "circular"])
            .valign(gtk::Align::Center)
            .tooltip_text("Record voice message")
            .build();
        row.append(&voice_button);

        let box_wrap = gtk::Box::builder()
            .css_classes(["composer-box"])
            .hexpand(true)
            .build();
        row.append(&box_wrap);

        let overlay = gtk::Overlay::builder().hexpand(true).build();
        let text_view = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::WordChar)
            .accepts_tab(false)
            .top_margin(6)
            .bottom_margin(6)
            .left_margin(4)
            .right_margin(4)
            .hexpand(true)
            .build();
        let buffer = text_view.buffer();
        buffer.set_enable_undo(true);

        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::External)
            .child(&text_view)
            .build();
        overlay.set_child(Some(&scroller));

        let placeholder = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["dim-label"])
            .can_target(false)
            .margin_start(4)
            .margin_top(6)
            .valign(gtk::Align::Start)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        overlay.add_overlay(&placeholder);
        box_wrap.append(&overlay);

        let emoji_button = gtk::MenuButton::builder()
            .icon_name("ward-emoji-symbolic")
            .css_classes(["flat", "circular"])
            .valign(gtk::Align::Center)
            .tooltip_text("Emoji")
            .build();
        box_wrap.append(&emoji_button);

        let send_button = gtk::Button::builder()
            .icon_name("ward-send-symbolic")
            .css_classes(["suggested-action", "circular", "send-button"])
            .valign(gtk::Align::Center)
            .sensitive(false)
            .tooltip_text("Send (right-click or Ctrl+Shift+Enter for options)")
            .build();
        row.append(&send_button);

        let completion_popover = gtk::Popover::builder()
            .autohide(false)
            .has_arrow(false)
            .position(gtk::PositionType::Top)
            .build();
        completion_popover.set_parent(&text_view);
        let completion_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["navigation-sidebar"])
            .build();
        completion_popover.set_child(Some(&completion_list));

        let comp = Rc::new(Self {
            ctx: Arc::clone(&ctx),
            root: root.clone(),
            banner,
            banner_box,
            banner_icon,
            banner_title,
            banner_text,
            toolbar: toolbar.clone(),
            staging_box,
            staged_files: Rc::new(RefCell::new(Vec::new())),
            scroller: scroller.clone(),
            text_view: text_view.clone(),
            buffer: buffer.clone(),
            placeholder,
            send_button: send_button.clone(),
            voice_button: voice_button.clone(),
            voice_recorder: Rc::new(RefCell::new(None)),
            voice_timer: Rc::new(RefCell::new(None)),
            matrix_more_btn: matrix_more_btn.clone(),
            disabled_label,
            input_row: row.clone(),
            send_menu_popover: Rc::new(RefCell::new(None)),
            completion_popover: completion_popover.clone(),
            completion_list: completion_list.clone(),
            completions: Rc::new(RefCell::new(Vec::new())),
            completion_word: Rc::new(RefCell::new(String::new())),
            chat: Rc::new(RefCell::new(None)),
            reply_to: Rc::new(RefCell::new(None)),
            thread_root_id: Rc::new(RefCell::new(None)),
            editing: Rc::new(RefCell::new(None)),
            loading: Rc::new(Cell::new(false)),
            pause_timer: Rc::new(RefCell::new(None)),
            last_typed_us: Rc::new(Cell::new(0)),
            fit_queued: Rc::new(Cell::new(false)),
            last_fit: Rc::new(Cell::new((0, false))),
            callbacks,
        });

        // Formatting buttons
        for (icon, tip, before, after) in [
            ("format-text-bold-symbolic", "Bold (Ctrl+B)", "**", "**"),
            ("format-text-italic-symbolic", "Italic (Ctrl+I)", "_", "_"),
            ("format-text-strikethrough-symbolic", "Strikethrough", "~~", "~~"),
            ("ward-markdown-symbolic", "Code", "`", "`"),
            ("format-indent-more-symbolic", "Quote", "> ", ""),
        ] {
            let b = gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .css_classes(["flat"])
                .build();
            let comp_w = Rc::downgrade(&comp);
            b.connect_clicked(move |_| {
                if let Some(c) = comp_w.upgrade() {
                    c.wrap_selection(before, after);
                }
            });
            toolbar.append(&b);
        }

        // Emoji & Sticker picker button
        {
            let comp_w = Rc::downgrade(&comp);
            let comp_w2 = Rc::downgrade(&comp);
            let comp_w3 = Rc::downgrade(&comp);
            emoji_picker::attach_composer_emoji_button(
                &emoji_button,
                Arc::clone(&ctx),
                Rc::new(move || {
                    comp_w2.upgrade().and_then(|c| {
                        c.chat
                            .borrow()
                            .as_ref()
                            .map(|ch| (ch.row.account_id, ch.row.jid.clone()))
                    })
                }),
                Rc::new(move |emoji_str| {
                    if let Some(c) = comp_w.upgrade() {
                        c.insert_text(emoji_str);
                    }
                }),
                Rc::new(move |body, mxc_url, mime| {
                    if let Some(c) = comp_w3.upgrade() {
                        c.send_sticker_url(body, mxc_url, mime);
                    }
                }),
                None,
            );
        }

        // Matrix "+" menu (Create Poll, Share Location)
        {
            let pop = gtk::Popover::new();
            let bx = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(2)
                .margin_top(4)
                .margin_bottom(4)
                .margin_start(4)
                .margin_end(4)
                .build();
            let poll_btn = gtk::Button::builder()
                .label("Create Poll…")
                .css_classes(["flat"])
                .build();
            let loc_btn = gtk::Button::builder()
                .label("Share Location…")
                .css_classes(["flat"])
                .build();
            bx.append(&poll_btn);
            bx.append(&loc_btn);
            pop.set_child(Some(&bx));
            matrix_more_btn.set_popover(Some(&pop));

            let comp_w = Rc::downgrade(&comp);
            let pop_w = pop.downgrade();
            poll_btn.connect_clicked(move |_| {
                if let Some(p) = pop_w.upgrade() {
                    p.popdown();
                }
                if let Some(c) = comp_w.upgrade() {
                    c.show_create_poll_dialog();
                }
            });
            let comp_w = Rc::downgrade(&comp);
            let pop_w = pop.downgrade();
            loc_btn.connect_clicked(move |_| {
                if let Some(p) = pop_w.upgrade() {
                    p.popdown();
                }
                if let Some(c) = comp_w.upgrade() {
                    c.show_location_dialog();
                }
            });
        }

        // Voice message recorder button
        {
            let comp_w = Rc::downgrade(&comp);
            voice_button.connect_toggled(move |b| {
                if let Some(c) = comp_w.upgrade() {
                    c.toggle_voice_recording(b.is_active());
                }
            });
        }

        {
            let comp_w = Rc::downgrade(&comp);
            close_banner.connect_clicked(move |_| {
                if let Some(c) = comp_w.upgrade() {
                    c.cancel(true);
                }
            });
        }
        {
            let comp_w = Rc::downgrade(&comp);
            attach_button.connect_clicked(move |_| {
                if let Some(c) = comp_w.upgrade() {
                    c.choose_files();
                }
            });
        }
        {
            let comp_w = Rc::downgrade(&comp);
            send_button.connect_clicked(move |_| {
                if let Some(c) = comp_w.upgrade() {
                    c.send(false);
                }
            });
        }
        {
            let send_rc = gtk::GestureClick::builder().button(3).build();
            let comp_w = Rc::downgrade(&comp);
            send_rc.connect_pressed(move |g, _, _, _| {
                g.set_state(gtk::EventSequenceState::Claimed);
                if let Some(c) = comp_w.upgrade() {
                    c.show_send_menu();
                }
            });
            send_button.add_controller(send_rc);
        }

        {
            let comp_w = Rc::downgrade(&comp);
            buffer.connect_changed(move |_| {
                if let Some(c) = comp_w.upgrade() {
                    c.on_changed();
                }
            });
        }

        {
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let comp_w = Rc::downgrade(&comp);
            keys.connect_key_pressed(move |_, keyval, _, state| {
                if let Some(c) = comp_w.upgrade() {
                    c.on_key(keyval, state)
                } else {
                    glib::Propagation::Proceed
                }
            });
            text_view.add_controller(keys);
        }

        {
            let comp_w = Rc::downgrade(&comp);
            text_view.connect_paste_clipboard(move |tv| {
                if let Some(c) = comp_w.upgrade() {
                    c.on_paste(tv);
                }
            });
        }

        {
            let focus = gtk::EventControllerFocus::new();
            let comp_w = Rc::downgrade(&comp);
            focus.connect_leave(move |_| {
                if let Some(c) = comp_w.upgrade()
                    && c.buffer.char_count() > 0
                {
                    c.set_chat_state("paused");
                }
            });
            text_view.add_controller(focus);
        }

        {
            let comp_w = Rc::downgrade(&comp);
            completion_list.connect_row_activated(move |_, row| {
                if let Some(c) = comp_w.upgrade() {
                    c.complete(row.index());
                }
            });
        }

        {
            let comp_w = Rc::downgrade(&comp);
            let hadj = scroller.hadjustment();
            hadj.connect_page_size_notify(move |_| {
                if let Some(c) = comp_w.upgrade() {
                    c.queue_fit();
                }
            });
            let comp_w2 = Rc::downgrade(&comp);
            text_view.connect_map(move |_| {
                if let Some(c) = comp_w2.upgrade() {
                    c.queue_fit();
                }
            });
        }

        // Pop down popovers on unmap and unparent on destroy so GtkTextView never loops during disposal.
        {
            let pop = completion_popover.clone();
            let send_pop = Rc::clone(&comp.send_menu_popover);
            let pause = Rc::clone(&comp.pause_timer);
            root.connect_unmap(move |_| {
                if let Some(id) = pause.borrow_mut().take() {
                    crate::widgets::remove_source(id);
                }
                if pop.is_visible() {
                    pop.popdown();
                }
                if let Some(sp) = send_pop.borrow_mut().take() {
                    if sp.is_visible() {
                        sp.popdown();
                    }
                    if sp.parent().is_some() {
                        sp.unparent();
                    }
                }
            });
            let pop2 = completion_popover;
            text_view.connect_destroy(move |_| {
                if pop2.parent().is_some() {
                    pop2.unparent();
                }
            });
        }

        comp.update_placeholder(true);
        comp.set_sensitive(false);
        comp
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn set_sensitive(&self, sensitive: bool) {
        self.root.set_sensitive(sensitive);
    }

    pub fn refresh_toolbar(&self) {
        self.toolbar
            .set_visible(self.ctx.core.settings.get_bool("chats.toolbar"));
    }

    pub fn set_chat(self: &Rc<Self>, chat: Option<ChatRuntime>) {
        if let Some(id) = self.pause_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        self.cancel(false);
        self.clear_staged_files();
        *self.chat.borrow_mut() = chat.clone();
        let is_matrix = chat.as_ref().is_some_and(|c| {
            self.ctx
                .core
                .accounts
                .get(c.row.account_id)
                .is_some_and(|a| a.row.protocol == Protocol::Matrix)
        });
        self.matrix_more_btn.set_visible(is_matrix);
        self.set_disabled(false, None);
        if chat.is_none() {
            self.set_encryption_class("enc-omemo");
        }
        self.loading.set(true);
        self.buffer
            .set_text(chat.as_ref().map(|c| c.row.draft.as_str()).unwrap_or(""));
        self.loading.set(false);
        self.update_placeholder(true);
        self.set_sensitive(chat.is_some());
        if chat.is_some() {
            let tv_weak = self.text_view.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(tv) = tv_weak.upgrade()
                    && tv.root().is_some()
                {
                    tv.grab_focus();
                }
            });
        }
    }

    pub fn set_disabled(&self, disabled: bool, reason: Option<&str>) {
        self.input_row.set_visible(!disabled);
        self.disabled_label.set_visible(disabled);
        if let Some(r) = reason {
            self.disabled_label.set_text(r);
        }
    }

    /// Refresh the composer's cached `ChatRuntime` (e.g. after encryption or title changes)
    /// without clearing the user's draft text or staged attachments.
    pub fn update_chat(&self, chat: ChatRuntime) {
        *self.chat.borrow_mut() = Some(chat);
        self.update_placeholder(true);
    }

    pub fn grab_focus(&self) {
        if self.chat.borrow().is_some() && self.root.root().is_some() {
            self.text_view.grab_focus();
        }
    }

    pub fn save_draft(&self) {
        if self.editing.borrow().is_some() {
            return;
        }
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let text = self.text();
        if chat.row.draft == text {
            return;
        }
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let cid = chat.row.id;
        ctx.spawn_detached(async move {
            let _ = core.chats.set_draft(cid, &text).await;
        });
    }

    pub fn set_encryption_class(&self, enc_cls: &str) {
        for c in ["enc-plain", "enc-omemo", "enc-pq"] {
            self.send_button.remove_css_class(c);
        }
        if matches!(enc_cls, "enc-plain" | "enc-omemo" | "enc-pq") {
            self.send_button.add_css_class(enc_cls);
        }
    }

    fn text(&self) -> String {
        self.buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), false)
            .to_string()
    }

    fn has_sendable_content(&self) -> bool {
        self.buffer.char_count() > 0 || !self.staged_files.borrow().is_empty()
    }

    fn update_placeholder(&self, force: bool) {
        let empty = self.buffer.char_count() == 0;
        self.placeholder.set_visible(empty);
        self.send_button.set_sensitive(self.has_sendable_content());
        let chat_guard = self.chat.borrow();
        let Some(chat) = chat_guard.as_ref() else {
            return;
        };
        if !force && !empty {
            return;
        }
        let txt = if self.editing.borrow().is_some() {
            "Edit message".to_string()
        } else if !self.staged_files.borrow().is_empty() {
            "Add a caption…".to_string()
        } else if matches!(
            chat.encryption_state.as_str(),
            "pq" | "omemo" | "omemo-legacy" | "pgp" | "encrypted"
        ) {
            "Encrypted message".to_string()
        } else if chat.is_group() {
            let label = if chat.row.name.is_empty() {
                &chat.row.jid
            } else {
                &chat.row.name
            };
            format!("Message {label}")
        } else {
            "Message".to_string()
        };
        if self.placeholder.text().as_str() != txt {
            self.placeholder.set_text(&txt);
        }
    }

    fn queue_fit(self: &Rc<Self>) {
        if self.fit_queued.get() {
            return;
        }
        self.fit_queued.set(true);
        let comp_w = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(c) = comp_w.upgrade() {
                c.fit_queued.set(false);
                let width = c.scroller.width();
                if width <= 0 {
                    return;
                }
                let (_, natural, _, _) = c.text_view.measure(gtk::Orientation::Vertical, width);
                let height = natural.clamp(1, MAX_HEIGHT);
                let overflow = natural > MAX_HEIGHT;
                let key = (height, overflow);
                if key == c.last_fit.get() {
                    return;
                }
                c.last_fit.set(key);
                c.scroller.set_min_content_height(height);
                c.scroller.set_max_content_height(MAX_HEIGHT);
                c.scroller.set_policy(
                    gtk::PolicyType::Never,
                    if overflow {
                        gtk::PolicyType::Automatic
                    } else {
                        gtk::PolicyType::External
                    },
                );
            }
        });
    }

    fn on_changed(self: &Rc<Self>) {
        self.queue_fit();
        self.update_placeholder(false);
        if self.loading.get() || self.chat.borrow().is_none() {
            return;
        }
        let text = if self.buffer.char_count() == 0 {
            String::new()
        } else {
            self.text()
        };
        if self.editing.borrow().is_none()
            && let Some(ref chat) = *self.chat.borrow()
        {
            let ctx = Arc::clone(&self.ctx);
            let core = Arc::clone(&ctx.core);
            let cid = chat.row.id;
            let t = text.clone();
            ctx.spawn_detached(async move {
                let _ = core.chats.set_draft(cid, &t).await;
            });
        }
        self.set_chat_state(if text.is_empty() { "active" } else { "composing" });
        if !text.is_empty() {
            self.last_typed_us.set(glib::monotonic_time());
            if self.pause_timer.borrow().is_none() {
                let comp_w = Rc::downgrade(self);
                let sid = glib::timeout_add_local(
                    Duration::from_millis(TYPING_PAUSE_MS),
                    move || {
                        if let Some(c) = comp_w.upgrade() {
                            c.on_pause_tick()
                        } else {
                            glib::ControlFlow::Break
                        }
                    },
                );
                *self.pause_timer.borrow_mut() = Some(sid);
            }
        } else if let Some(id) = self.pause_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        self.update_completion();
    }

    fn on_pause_tick(self: &Rc<Self>) -> glib::ControlFlow {
        *self.pause_timer.borrow_mut() = None;
        if self.chat.borrow().is_none() || self.buffer.char_count() == 0 {
            return glib::ControlFlow::Break;
        }
        let elapsed_ms = (glib::monotonic_time() - self.last_typed_us.get()) / 1000;
        let remaining = TYPING_PAUSE_MS as i64 - elapsed_ms;
        if remaining > 50 {
            let comp_w = Rc::downgrade(self);
            let sid = glib::timeout_add_local(
                Duration::from_millis(remaining as u64),
                move || {
                    if let Some(c) = comp_w.upgrade() {
                        c.on_pause_tick()
                    } else {
                        glib::ControlFlow::Break
                    }
                },
            );
            *self.pause_timer.borrow_mut() = Some(sid);
            return glib::ControlFlow::Break;
        }
        self.set_chat_state("paused");
        glib::ControlFlow::Break
    }

    fn set_chat_state(&self, state: &str) {
        let Some(cid) = self.chat.borrow().as_ref().map(|c| c.row.id) else {
            return;
        };
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let st = state.to_string();
        ctx.spawn_detached(async move {
            core.messaging.set_chat_state(cid, &st, false).await;
        });
    }

    fn on_key(self: &Rc<Self>, keyval: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);

        if self.completion_popover.is_visible() {
            if matches!(keyval, gdk::Key::Down | gdk::Key::Up) {
                self.move_completion(if keyval == gdk::Key::Down { 1 } else { -1 });
                return glib::Propagation::Stop;
            }
            if matches!(keyval, gdk::Key::Tab | gdk::Key::Return | gdk::Key::KP_Enter) {
                let idx = self
                    .completion_list
                    .selected_row()
                    .map(|r| r.index())
                    .unwrap_or(0);
                self.complete(idx);
                return glib::Propagation::Stop;
            }
            if keyval == gdk::Key::Escape {
                self.completion_popover.popdown();
                return glib::Propagation::Stop;
            }
        }

        if matches!(keyval, gdk::Key::Return | gdk::Key::KP_Enter) {
            if ctrl && shift {
                self.show_send_menu();
                return glib::Propagation::Stop;
            }
            let send_with_ctrl = self.ctx.core.settings.get_str("chats.send_with") == "ctrl_enter";
            if shift || (ctrl != send_with_ctrl) {
                if send_with_ctrl && !ctrl {
                    return glib::Propagation::Proceed;
                }
                self.buffer.insert_at_cursor("\n");
                return glib::Propagation::Stop;
            }
            self.send(false);
            return glib::Propagation::Stop;
        }

        if keyval == gdk::Key::Escape {
            if self.reply_to.borrow().is_some() || self.editing.borrow().is_some() {
                self.cancel(true);
                return glib::Propagation::Stop;
            }
            return glib::Propagation::Proceed;
        }

        if matches!(keyval, gdk::Key::Page_Up | gdk::Key::Page_Down) && !ctrl {
            (self.callbacks.scroll_pages)(if keyval == gdk::Key::Page_Up { -1.0 } else { 1.0 });
            return glib::Propagation::Stop;
        }

        if keyval == gdk::Key::Up && self.buffer.char_count() == 0 && !ctrl {
            (self.callbacks.edit_last)();
            return glib::Propagation::Stop;
        }

        if ctrl && matches!(keyval, gdk::Key::b | gdk::Key::B) {
            self.wrap_selection("**", "**");
            return glib::Propagation::Stop;
        }
        if ctrl && matches!(keyval, gdk::Key::i | gdk::Key::I) {
            self.wrap_selection("_", "_");
            return glib::Propagation::Stop;
        }

        if keyval == gdk::Key::Tab
            && !ctrl
            && self.chat.borrow().as_ref().is_some_and(|c| c.is_group())
            && self.tab_nick()
        {
            return glib::Propagation::Stop;
        }

        glib::Propagation::Proceed
    }

    pub fn wrap_selection(&self, before: &str, after: &str) {
        if let Some((mut start, mut end)) = self.buffer.selection_bounds() {
            let txt = self.buffer.text(&start, &end, false).to_string();
            self.buffer.begin_user_action();
            self.buffer.delete(&mut start, &mut end);
            self.buffer.insert(&mut start, &format!("{before}{txt}{after}"));
            self.buffer.end_user_action();
        } else {
            self.buffer.insert_at_cursor(&format!("{before}{after}"));
            let mut it = self.buffer.iter_at_mark(&self.buffer.get_insert());
            it.backward_chars(after.chars().count() as i32);
            self.buffer.place_cursor(&it);
        }
        self.text_view.grab_focus();
    }

    pub fn insert_text(&self, txt: &str) {
        self.buffer.insert_at_cursor(txt);
        self.text_view.grab_focus();
    }

    // ------------------------------------------------------------------ completion

    fn word_before_cursor(&self) -> String {
        let it = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let offset = it.line_offset();
        if offset == 0 {
            return String::new();
        }
        let mut start = it;
        if offset > 45 {
            start.backward_chars(45);
        } else {
            start.set_line_offset(0);
        }
        let slice = self.buffer.text(&start, &it, false);
        let token = slice
            .rsplit(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("");
        if token.len() < 2 {
            return String::new();
        }
        if token.starts_with(':') || token.starts_with('@') {
            if token[1..].contains([':', '@']) {
                return String::new();
            }
            return token.to_string();
        }
        String::new()
    }

    fn update_completion(&self) {
        let word = self.word_before_cursor();
        if word.is_empty() {
            self.completions.borrow_mut().clear();
            self.completion_word.borrow_mut().clear();
            if self.completion_popover.is_visible() {
                self.completion_popover.popdown();
            }
            return;
        }

        let mut items: Vec<(String, String)> = Vec::new();
        if word.starts_with(':')
            && word.chars().count() >= 3
            && self.ctx.core.settings.get_bool("chats.shortcodes")
        {
            items = emoji::complete(&word, 8)
                .into_iter()
                .map(|(name, em)| (format!("{em}  :{name}:"), em.to_string()))
                .collect();
        } else if word.starts_with('/')
            && self.text().starts_with('/')
            && let Some(ref chat) = *self.chat.borrow()
        {
            let is_matrix = self
                .ctx
                .core
                .accounts
                .get(chat.row.account_id)
                .is_some_and(|a| a.row.protocol == Protocol::Matrix);
            let prefix = word[1..].to_ascii_lowercase();
            let cmds: &[(&str, &str)] = if is_matrix {
                &[
                    ("/me ", "/me <action> — Send an emote"),
                    ("/nick ", "/nick <name> — Change display name"),
                    ("/myroomnick ", "/myroomnick <name> — Change room nick"),
                    ("/roomname ", "/roomname <name> — Set room name"),
                    ("/topic ", "/topic <text> — Set room topic"),
                    ("/invite ", "/invite <@user:server> — Invite user"),
                    ("/join ", "/join <#room:server> — Join room"),
                    ("/part", "/part — Leave room"),
                    ("/kick ", "/kick <@user:server> [reason]"),
                    ("/ban ", "/ban <@user:server> [reason]"),
                    ("/unban ", "/unban <@user:server>"),
                    ("/op ", "/op <@user:server> [level]"),
                    ("/deop ", "/deop <@user:server>"),
                    ("/ignore ", "/ignore <@user:server>"),
                    ("/unignore ", "/unignore <@user:server>"),
                    ("/spoiler ", "/spoiler <text> — Send spoiler"),
                    ("/plain ", "/plain <text> — Send plain text"),
                    ("/html ", "/html <body> — Send raw HTML"),
                    ("/rainbow ", "/rainbow <text> — Rainbow text"),
                    ("/shrug ", "/shrug [text] — ¯\\_(ツ)_/¯"),
                    ("/tableflip ", "/tableflip [text] — (╯°□°）╯︵ ┻━┻"),
                    ("/upgraderoom ", "/upgraderoom <version> — Upgrade room"),
                    ("/devtools", "/devtools — Open Room DevTools"),
                ]
            } else {
                &[
                    ("/me ", "/me <action>"),
                    ("/nick ", "/nick <name>"),
                    ("/topic ", "/topic <text>"),
                    ("/invite ", "/invite <jid>"),
                    ("/kick ", "/kick <nick>"),
                    ("/ban ", "/ban <jid>"),
                    ("/part", "/part — Leave room"),
                ]
            };
            items = cmds
                .iter()
                .filter(|(cmd, _)| cmd[1..].starts_with(&prefix))
                .take(10)
                .map(|(cmd, desc)| (desc.to_string(), cmd.to_string()))
                .collect();
        } else if word.starts_with('@')
            && let Some(ref chat) = *self.chat.borrow()
            && chat.is_group()
        {
            let prefix = word[1..].to_ascii_lowercase();
            let mut matches: Vec<String> = (self.callbacks.mention_names)()
                .into_iter()
                .filter(|n| n != &chat.our_nick && n.to_ascii_lowercase().starts_with(&prefix))
                .collect();
            matches.sort_by_key(|a| a.to_ascii_lowercase());
            matches.truncate(8);
            items = matches.into_iter().map(|n| (n.clone(), n)).collect();
        }

        if items.is_empty() {
            self.completions.borrow_mut().clear();
            *self.completion_word.borrow_mut() = word;
            if self.completion_popover.is_visible() {
                self.completion_popover.popdown();
            }
            return;
        }

        if *self.completions.borrow() != items {
            while let Some(ch) = self.completion_list.first_child() {
                self.completion_list.remove(&ch);
            }
            for (label, _) in &items {
                let lbl = gtk::Label::builder()
                    .label(label)
                    .xalign(0.0)
                    .margin_start(6)
                    .margin_end(6)
                    .build();
                self.completion_list.append(&lbl);
            }
            if let Some(row0) = self.completion_list.row_at_index(0) {
                self.completion_list.select_row(Some(&row0));
            }
            *self.completions.borrow_mut() = items;
        }

        if !self.text_view.is_realized() || self.root.root().is_none() {
            *self.completion_word.borrow_mut() = word;
            return;
        }
        if *self.completion_word.borrow() != word || !self.completion_popover.is_visible() {
            *self.completion_word.borrow_mut() = word;
            let it = self.buffer.iter_at_mark(&self.buffer.get_insert());
            let rect = self.text_view.iter_location(&it);
            let (wx, wy) = self.text_view.buffer_to_window_coords(
                gtk::TextWindowType::Widget,
                rect.x(),
                rect.y(),
            );
            self.completion_popover
                .set_pointing_to(Some(&gdk::Rectangle::new(wx, wy, 1, rect.height())));
        }
        if self.completion_popover.parent().is_none() {
            self.completion_popover.set_parent(&self.text_view);
        }
        if !self.completion_popover.is_visible() {
            self.completion_popover.popup();
        }
    }

    fn move_completion(&self, delta: i32) {
        let len = self.completions.borrow().len() as i32;
        if len <= 0 {
            return;
        }
        let cur = self
            .completion_list
            .selected_row()
            .map(|r| r.index())
            .unwrap_or(-1);
        let next = (cur + delta).clamp(0, len - 1);
        if let Some(row) = self.completion_list.row_at_index(next) {
            self.completion_list.select_row(Some(&row));
        }
    }

    fn complete(&self, index: i32) {
        if index < 0 {
            return;
        }
        let val = {
            let comps = self.completions.borrow();
            comps.get(index as usize).map(|(_, v)| v.clone())
        };
        let Some(mut value) = val else {
            return;
        };
        let word = self.completion_word.borrow().clone();
        let mut it = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let mut start = it;
        start.backward_chars(word.chars().count() as i32);
        if word.starts_with('@') {
            let suffix = if start.offset() == 0 { ": " } else { " " };
            value.push_str(suffix);
        }
        self.buffer.begin_user_action();
        self.buffer.delete(&mut start, &mut it);
        self.buffer.insert(&mut start, &value);
        self.buffer.end_user_action();
        self.completion_popover.popdown();
    }

    fn tab_nick(&self) -> bool {
        let mut it = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let mut start = it;
        start.set_line_offset(0);
        let before = self.buffer.text(&start, &it, false);
        let Some(token) = before.split_whitespace().last() else {
            return false;
        };
        let prefix = token.to_ascii_lowercase();
        let mut names: Vec<String> = (self.callbacks.mention_names)()
            .into_iter()
            .filter(|n| n.to_ascii_lowercase().starts_with(&prefix))
            .collect();
        names.sort_by_key(|a| a.to_ascii_lowercase());
        let Some(name) = names.into_iter().next() else {
            return false;
        };
        let mut s = it;
        s.backward_chars(token.chars().count() as i32);
        let suffix = if s.offset() == 0 { ": " } else { " " };
        self.buffer.delete(&mut s, &mut it);
        self.buffer.insert(&mut s, &format!("{name}{suffix}"));
        true
    }

    // ------------------------------------------------------------------ reply & edit

    pub fn start_reply(&self, msg: &MessageView) {
        *self.editing.borrow_mut() = None;
        *self.thread_root_id.borrow_mut() = None;
        *self.reply_to.borrow_mut() = Some(msg.clone());
        self.banner_icon.set_icon_name(Some("ward-reply-symbolic"));
        let who = if msg.sender_name.is_empty() {
            &msg.row.sender
        } else {
            &msg.sender_name
        };
        self.banner_title.set_text(&format!("Reply to {who}"));
        let preview = if !msg.row.body.is_empty() {
            msg.row.body.lines().next().unwrap_or("").to_string()
        } else {
            msg.attachments
                .first()
                .map(|a| a.name.clone())
                .unwrap_or_default()
        };
        self.banner_text.set_text(&preview);
        self.banner_box.remove_css_class("editing");
        self.banner.set_reveal_child(true);
        self.update_placeholder(true);
        self.text_view.grab_focus();
    }

    pub fn start_thread(&self, msg: &MessageView) {
        *self.editing.borrow_mut() = None;
        let root_id = if !msg.row.thread_root_id.is_empty() {
            msg.row.thread_root_id.clone()
        } else {
            msg.row
                .stanza_id
                .clone()
                .or_else(|| msg.row.msg_id.clone())
                .unwrap_or_default()
        };
        *self.thread_root_id.borrow_mut() = (!root_id.is_empty()).then_some(root_id);
        *self.reply_to.borrow_mut() = Some(msg.clone());
        self.banner_icon.set_icon_name(Some("ward-reply-symbolic"));
        let who = if msg.sender_name.is_empty() {
            &msg.row.sender
        } else {
            &msg.sender_name
        };
        self.banner_title.set_text(&format!("Reply in thread · {who}"));
        let preview = msg.row.body.lines().next().unwrap_or("").to_string();
        self.banner_text.set_text(&preview);
        self.banner_box.remove_css_class("editing");
        self.banner.set_reveal_child(true);
        self.update_placeholder(true);
        self.text_view.grab_focus();
    }

    pub fn start_edit(&self, msg: &MessageView) {
        self.save_draft();
        *self.reply_to.borrow_mut() = None;
        *self.editing.borrow_mut() = Some(msg.clone());
        self.banner_icon.set_icon_name(Some("document-edit-symbolic"));
        self.banner_title.set_text("Edit message");
        self.banner_text
            .set_text(msg.row.body.lines().next().unwrap_or(""));
        self.banner_box.add_css_class("editing");
        self.banner.set_reveal_child(true);
        self.loading.set(true);
        self.buffer.set_text(&msg.row.body);
        self.loading.set(false);
        self.update_placeholder(true);
        self.text_view.grab_focus();
    }

    pub fn quote(&self, msg: &MessageView) {
        let quoted: String = msg
            .row
            .body
            .lines()
            .map(|l| format!("> {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        if !quoted.is_empty() {
            let mut start = self.buffer.start_iter();
            self.buffer.insert(&mut start, &format!("{quoted}\n"));
        }
        self.text_view.grab_focus();
    }

    pub fn cancel(&self, clear_edit_buf: bool) {
        let was_editing = self.editing.borrow().is_some();
        *self.reply_to.borrow_mut() = None;
        *self.thread_root_id.borrow_mut() = None;
        *self.editing.borrow_mut() = None;
        self.banner.set_reveal_child(false);
        if was_editing && clear_edit_buf {
            let draft = self
                .chat
                .borrow()
                .as_ref()
                .map(|c| c.row.draft.clone())
                .unwrap_or_default();
            self.loading.set(true);
            self.buffer.set_text(&draft);
            self.loading.set(false);
        }
        self.update_placeholder(true);
    }

    // ------------------------------------------------------------------ staging & files

    pub fn stage_files(&self, paths: Vec<PathBuf>) {
        if self.chat.borrow().is_none() {
            return;
        }
        let valid: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if valid.is_empty() {
            self.ctx.toast("Only files can be sent, not folders");
            return;
        }
        {
            let mut staged = self.staged_files.borrow_mut();
            for p in valid {
                if !staged.contains(&p) {
                    staged.push(p);
                }
            }
        }
        self.refresh_staging_ui();
        self.update_placeholder(true);
        self.text_view.grab_focus();
    }

    fn clear_staged_files(&self) {
        self.staged_files.borrow_mut().clear();
        self.refresh_staging_ui();
    }

    fn refresh_staging_ui(&self) {
        while let Some(ch) = self.staging_box.first_child() {
            self.staging_box.remove(&ch);
        }
        let files = self.staged_files.borrow().clone();
        if files.is_empty() {
            self.staging_box.set_visible(false);
            return;
        }
        for path in files {
            let pill = gtk::Box::builder()
                .spacing(6)
                .css_classes(["attachment-card"])
                .build();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file");
            pill.append(&gtk::Image::from_icon_name("text-x-generic-symbolic"));
            pill.append(
                &gtk::Label::builder()
                    .label(name)
                    .ellipsize(pango::EllipsizeMode::Middle)
                    .max_width_chars(24)
                    .build(),
            );
            let rm = gtk::Button::builder()
                .icon_name("window-close-symbolic")
                .css_classes(["flat", "circular"])
                .tooltip_text("Remove")
                .build();
            let staged_ref = Rc::clone(&self.staged_files);
            let staging_box = self.staging_box.clone();
            let send_btn = self.send_button.clone();
            let buf = self.buffer.clone();
            let p_rm = path.clone();
            let ph = self.placeholder.clone();
            let rm_w = rm.downgrade();
            rm.connect_clicked(move |_| {
                staged_ref.borrow_mut().retain(|x| x != &p_rm);
                if let Some(rm_btn) = rm_w.upgrade()
                    && let Some(parent_pill) = rm_btn.parent()
                {
                    staging_box.remove(&parent_pill);
                }
                let empty_files = staged_ref.borrow().is_empty();
                staging_box.set_visible(!empty_files);
                send_btn.set_sensitive(buf.char_count() > 0 || !empty_files);
                if empty_files && buf.char_count() == 0 {
                    ph.set_text("Message");
                }
            });
            pill.append(&rm);
            self.staging_box.append(&pill);
        }
        self.staging_box.set_visible(true);
    }

    pub fn choose_files(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Send files")
            .modal(true)
            .build();
        let root_win = self
            .root
            .root()
            .and_then(|r| r.downcast::<gtk::Window>().ok());
        let comp_w = Rc::downgrade(self);

        dialog.open_multiple(
            root_win.as_ref(),
            None::<&gio::Cancellable>,
            move |res| match res {
                Ok(list) => {
                    let Some(c) = comp_w.upgrade() else {
                        return;
                    };
                    let mut picked = Vec::new();
                    for i in 0..list.n_items() {
                        if let Some(obj) = list.item(i)
                            && let Ok(file) = obj.downcast::<gio::File>()
                        {
                            if let Some(path) = file.path() {
                                if path.is_file() {
                                    picked.push(path);
                                }
                            } else {
                                tracing::warn!(uri = %file.uri(), "choose_files: selected file has no local path");
                            }
                        }
                    }
                    tracing::debug!(count = picked.len(), "choose_files: staging selected files");
                    if !picked.is_empty() {
                        c.stage_files(picked);
                    }
                }
                Err(e) => {
                    // Dismissal ("Dismissed by user") is normal; log anything else.
                    tracing::debug!(error = %e, "choose_files dialog closed");
                }
            },
        );
    }

    pub fn send_files_now(&self, paths: Vec<PathBuf>, caption: &str) {
        let Some(cached) = self.chat.borrow().clone() else {
            return;
        };
        let chat = self
            .ctx
            .core
            .chats
            .get(cached.row.id)
            .unwrap_or(cached);
        let cap = caption.trim().to_string();
        for (i, path) in paths.into_iter().enumerate() {
            let ctx = Arc::clone(&self.ctx);
            let core = Arc::clone(&ctx.core);
            let ch = chat.clone();
            let c_str = if i == 0 { cap.clone() } else { String::new() };
            ctx.spawn_bg_res(
                async move { core.files.send_file(&ch, &path, &c_str, false).await },
                |_| {},
            );
        }
        (self.callbacks.scroll_to_bottom)();
    }

    fn on_paste(self: &Rc<Self>, view: &gtk::TextView) {
        let clip = view.clipboard();
        let formats = clip.formats();

        if formats.contains_type(gdk::FileList::static_type()) {
            glib::object::ObjectExt::stop_signal_emission_by_name(view, "paste-clipboard");
            let comp_w = Rc::downgrade(self);
            clip.read_value_async(
                gdk::FileList::static_type(),
                glib::Priority::DEFAULT,
                None::<&gio::Cancellable>,
                move |res| {
                    if let Ok(val) = res
                        && let Ok(fl) = val.get::<gdk::FileList>()
                        && let Some(c) = comp_w.upgrade()
                    {
                        let paths: Vec<PathBuf> = fl
                            .files()
                            .into_iter()
                            .filter_map(|f| f.path())
                            .filter(|p| p.is_file())
                            .collect();
                        c.confirm_pasted_files(paths);
                    }
                },
            );
            return;
        }

        if formats.contains_type(gdk::Texture::static_type())
            && !formats.contain_mime_type("text/plain")
        {
            glib::object::ObjectExt::stop_signal_emission_by_name(view, "paste-clipboard");
            let comp_w = Rc::downgrade(self);
            clip.read_texture_async(None::<&gio::Cancellable>, move |res| {
                if let Ok(Some(tex)) = res
                    && let Some(c) = comp_w.upgrade()
                {
                    let dir = c.ctx.core.paths.files_cache().join("pasted");
                    let _ = std::fs::create_dir_all(&dir);
                    let path = dir.join(format!("pasted-{}.png", glib::uuid_string_random()));
                    if tex.save_to_png(&path).is_ok() {
                        c.confirm_pasted_image(path, true);
                    }
                }
            });
        }
    }

    fn confirm_pasted_files(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            if self.chat.borrow().is_some() {
                self.ctx.toast("Only files can be sent, not folders");
            }
            return;
        }
        if paths.len() == 1 && is_image_path(&paths[0]) {
            self.confirm_pasted_image(paths[0].clone(), false);
            return;
        }
        let mut names: Vec<String> = paths
            .iter()
            .take(8)
            .map(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_string()
            })
            .collect();
        if paths.len() > 8 {
            names.push("…".to_string());
        }
        let title = if paths.len() > 1 {
            format!("Send these {} files?", paths.len())
        } else {
            "Send this file?".to_string()
        };
        let comp_w = Rc::downgrade(self);
        widgets::alert(
            Some(&self.root),
            &title,
            &names.join("\n"),
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("stage", "Stage", adw::ResponseAppearance::Default),
                ("send", "Send", adw::ResponseAppearance::Suggested),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if let Some(c) = comp_w.upgrade() {
                    if resp == "send" {
                        c.send_files_now(paths, "");
                    } else if resp == "stage" {
                        c.stage_files(paths);
                    }
                }
            },
        );
    }

    fn confirm_pasted_image(self: &Rc<Self>, path: PathBuf, _temporary: bool) {
        // Stage directly into the composer so the user can immediately type a
        // caption or press Enter to send as-is (standard modern chat UX).
        self.stage_files(vec![path]);
        self.text_view.grab_focus();
    }

    // ------------------------------------------------------------------ sending & scheduling

    fn normalize_outgoing_text(&self, raw: &str) -> String {
        let mut text = raw.to_string();
        if self.ctx.core.settings.get_bool("chats.shortcodes") {
            text = emoji::replace_shortcodes(&text);
        }
        if self.ctx.core.settings.get_bool("chats.ascii_smileys") {
            text = emoji::replace_smileys(&text);
        }
        text
    }

    pub fn send(&self, silent: bool) {
        let Some(cached) = self.chat.borrow().clone() else {
            return;
        };
        let chat = self
            .ctx
            .core
            .chats
            .get(cached.row.id)
            .unwrap_or(cached);
        let staged = self.staged_files.borrow().clone();
        let raw_text = self.text();

        if staged.is_empty() && raw_text.trim().is_empty() {
            return;
        }

        let mut text = self.normalize_outgoing_text(&raw_text);

        let editing = self.editing.borrow_mut().take();
        if let Some(msg) = editing {
            self.cancel(false);
            self.clear();
            let ctx = Arc::clone(&self.ctx);
            let core = Arc::clone(&ctx.core);
            ctx.spawn_bg_res(
                async move { core.messaging.correct(&chat, &msg, &text).await },
                |_| {},
            );
            return;
        }

        if !staged.is_empty() {
            self.clear_staged_files();
            self.cancel(false);
            self.clear();
            self.send_files_now(staged, &text);
            return;
        }

        if text.starts_with('/') && !text.starts_with("//") && self.run_command(&chat, &text) {
            self.clear();
            return;
        }
        if let Some(stripped) = text.strip_prefix("//") {
            text = stripped.to_string();
        }

        let mut reply = self.reply_to.borrow_mut().take();
        let thread_root = self.thread_root_id.borrow_mut().take();
        if let (Some(r), Some(tr)) = (reply.as_mut(), thread_root.as_ref()) {
            r.row.thread_root_id = tr.clone();
        }
        self.cancel(false);
        self.clear();

        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        ctx.spawn_bg_res(
            async move {
                let view = core
                    .messaging
                    .send_text(&chat, &text, reply.as_ref(), silent)
                    .await?;
                if let Some(tr) = thread_root
                    && let Some(mx) = core.backends.get_matrix(chat.row.account_id)
                    && mx.online()
                {
                    let encrypted = core.e2e.method(&chat) == "matrix_e2ee";
                    let reply_id = reply
                        .as_ref()
                        .and_then(|r| r.row.stanza_id.as_deref().or(r.row.msg_id.as_deref()));
                    let _ = mx
                        .send_text(&chat, &text, reply_id, Some(&tr), encrypted)
                        .await;
                }
                Ok(view)
            },
            |_| {},
        );
        (self.callbacks.scroll_to_bottom)();
    }

    fn show_send_menu(self: &Rc<Self>) {
        if self.chat.borrow().is_none() || self.text().trim().is_empty() {
            return;
        }
        let old_pop = self.send_menu_popover.borrow_mut().take();
        if let Some(old) = old_pop {
            if old.is_visible() {
                old.popdown();
            }
            if old.parent().is_some() {
                old.unparent();
            }
        }
        let pop = gtk::Popover::new();
        pop.set_parent(&self.send_button);
        let bx = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .margin_top(4)
            .margin_bottom(4)
            .margin_start(4)
            .margin_end(4)
            .build();

        let mk_item = |icon: &str, label: &str| -> gtk::Button {
            let b = gtk::Button::builder().css_classes(["flat"]).build();
            let r = gtk::Box::builder().spacing(8).build();
            r.append(&gtk::Image::from_icon_name(icon));
            r.append(&gtk::Label::builder().label(label).xalign(0.0).build());
            b.set_child(Some(&r));
            b
        };

        let silent_btn = mk_item("notifications-disabled-symbolic", "Send silently");
        {
            let pop_weak = pop.downgrade();
            let comp_w = Rc::downgrade(self);
            silent_btn.connect_clicked(move |_| {
                if let Some(p) = pop_weak.upgrade() {
                    p.popdown();
                }
                if let Some(c) = comp_w.upgrade() {
                    c.send(true);
                }
            });
        }
        bx.append(&silent_btn);

        let sched_btn = mk_item("alarm-symbolic", "Schedule send…");
        {
            let pop_weak = pop.downgrade();
            let comp_w = Rc::downgrade(self);
            sched_btn.connect_clicked(move |_| {
                if let Some(p) = pop_weak.upgrade() {
                    p.popdown();
                }
                if let Some(c) = comp_w.upgrade() {
                    c.show_schedule_dialog();
                }
            });
        }
        bx.append(&sched_btn);

        pop.set_child(Some(&bx));
        let send_pop_cell = Rc::clone(&self.send_menu_popover);
        pop.connect_closed(move |p| {
            if send_pop_cell.borrow().as_ref().is_some_and(|cur| cur == p) {
                *send_pop_cell.borrow_mut() = None;
            }
            let p_c = p.clone();
            glib::idle_add_local_once(move || {
                if p_c.parent().is_some() {
                    p_c.unparent();
                }
            });
        });
        *self.send_menu_popover.borrow_mut() = Some(pop.clone());
        pop.popup();
    }

    pub fn show_schedule_dialog(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let raw_text = self.text();
        if raw_text.trim().is_empty() {
            return;
        }
        let text = self.normalize_outgoing_text(&raw_text);
        let reply_ref = self.reply_to.borrow().as_ref().and_then(|r| {
            r.row
                .stanza_id
                .clone()
                .or_else(|| r.row.msg_id.clone())
                .or_else(|| r.row.origin_id.clone())
        });

        let dlg = adw::Dialog::builder()
            .title("Schedule message")
            .content_width(360)
            .content_height(320)
            .build();
        let tv = adw::ToolbarView::new();
        tv.add_top_bar(&adw::HeaderBar::new());
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(16)
            .margin_start(16)
            .margin_end(16)
            .build();

        let silent_row = adw::SwitchRow::builder()
            .title("Send silently")
            .subtitle("Deliver without notification sound")
            .build();
        let grp = adw::PreferencesGroup::new();
        grp.add(&silent_row);
        body.append(&grp);

        type ScheduleCommit = Rc<dyn Fn(i64, &str)>;
        let commit: ScheduleCommit = {
            let ctx = Arc::clone(&self.ctx);
            let comp_w = Rc::downgrade(self);
            let dlg_w = dlg.downgrade();
            let silent_row = silent_row.clone();
            let text = text.clone();
            let reply_ref = reply_ref.clone();
            let chat_id = chat.row.id;
            Rc::new(move |send_at_ms: i64, label: &str| {
                ctx.core.messaging.schedule_message(
                    chat_id,
                    &text,
                    send_at_ms,
                    reply_ref.as_deref(),
                    silent_row.is_active(),
                );
                if let Some(c) = comp_w.upgrade() {
                    c.cancel(false);
                    c.clear();
                }
                if let Some(d) = dlg_w.upgrade() {
                    d.close();
                }
                ctx.toast(&format!("Scheduled: {label}"));
            })
        };

        let now = Local::now();
        let tomorrow_9 = (now.date_naive() + TimeDelta::days(1))
            .and_hms_opt(9, 0, 0)
            .and_then(|ndt| ndt.and_local_timezone(Local).single())
            .map(|dt| dt.timestamp_millis())
            .unwrap_or_else(|| now.timestamp_millis() + 86_400_000);
        let now_ms = now.timestamp_millis();

        let pbox = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .build();
        for (label, ts) in [
            ("In 15 minutes", now_ms + 15 * 60_000),
            ("In 1 hour", now_ms + 60 * 60_000),
            ("In 3 hours", now_ms + 3 * 60 * 60_000),
            ("Tomorrow at 9:00 AM", tomorrow_9),
        ] {
            let btn = gtk::Button::builder()
                .label(label)
                .css_classes(["pill"])
                .build();
            let cb = Rc::clone(&commit);
            btn.connect_clicked(move |_| cb(ts, label));
            pbox.append(&btn);
        }
        body.append(&pbox);

        let custom_row = gtk::Box::builder()
            .spacing(8)
            .halign(gtk::Align::Center)
            .margin_top(4)
            .build();
        let hrs = gtk::SpinButton::with_range(0.0, 168.0, 1.0);
        hrs.set_value(0.0);
        let mins = gtk::SpinButton::with_range(1.0, 59.0, 5.0);
        mins.set_value(30.0);
        custom_row.append(&gtk::Label::new(Some("In")));
        custom_row.append(&hrs);
        custom_row.append(&gtk::Label::new(Some("h")));
        custom_row.append(&mins);
        custom_row.append(&gtk::Label::new(Some("m")));
        let custom_btn = gtk::Button::builder()
            .label("Schedule")
            .css_classes(["suggested-action"])
            .build();
        {
            let cb = Rc::clone(&commit);
            let hrs = hrs.clone();
            let mins = mins.clone();
            custom_btn.connect_clicked(move |_| {
                let delta_ms =
                    (hrs.value() as i64) * 3_600_000 + (mins.value() as i64) * 60_000;
                if delta_ms <= 0 {
                    return;
                }
                let ts = Local::now().timestamp_millis() + delta_ms;
                let lbl = chrono::DateTime::from_timestamp_millis(ts)
                    .map(|dt| dt.with_timezone(&Local).format("%b %d, %H:%M").to_string())
                    .unwrap_or_else(|| "later".to_string());
                cb(ts, &lbl);
            });
        }
        custom_row.append(&custom_btn);
        body.append(&custom_row);

        tv.set_content(Some(&body));
        dlg.set_child(Some(&tv));
        dlg.present(Some(&self.root));
    }

    pub fn edit_scheduled_dialog(&self, item: &ScheduledRow) {
        let item_id = item.id.clone();
        let selected_ts = Rc::new(Cell::new(item.send_at));

        let dlg = adw::Dialog::builder()
            .title("Edit scheduled message")
            .content_width(400)
            .content_height(420)
            .build();
        let tv = adw::ToolbarView::new();
        tv.add_top_bar(&adw::HeaderBar::new());
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(16)
            .margin_start(16)
            .margin_end(16)
            .build();

        let tv_edit = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(8)
            .bottom_margin(8)
            .left_margin(8)
            .right_margin(8)
            .css_classes(["card"])
            .build();
        tv_edit.buffer().set_text(&item.text);
        let sc = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .min_content_height(80)
            .max_content_height(140)
            .child(&tv_edit)
            .build();
        body.append(&sc);

        let fmt_when = |ts_ms: i64| -> String {
            let s = chrono::DateTime::from_timestamp_millis(ts_ms)
                .map(|dt| dt.with_timezone(&Local).format("%b %d, %H:%M").to_string())
                .unwrap_or_default();
            format!("Scheduled for {s}")
        };
        let when_lbl = gtk::Label::builder()
            .label(fmt_when(selected_ts.get()))
            .xalign(0.0)
            .css_classes(["caption", "dim-label"])
            .build();
        body.append(&when_lbl);

        let set_when = {
            let selected_ts = Rc::clone(&selected_ts);
            let when_lbl = when_lbl.clone();
            move |ts_ms: i64| {
                selected_ts.set(ts_ms);
                when_lbl.set_text(&fmt_when(ts_ms));
            }
        };

        let now = Local::now();
        let now_ms = now.timestamp_millis();
        let tomorrow_9 = (now.date_naive() + TimeDelta::days(1))
            .and_hms_opt(9, 0, 0)
            .and_then(|ndt| ndt.and_local_timezone(Local).single())
            .map(|dt| dt.timestamp_millis())
            .unwrap_or(now_ms + 86_400_000);

        let prow = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::Center)
            .build();
        for (label, ts) in [
            ("+15m", now_ms + 15 * 60_000),
            ("+1h", now_ms + 60 * 60_000),
            ("+3h", now_ms + 3 * 60 * 60_000),
            ("Tomorrow 9:00", tomorrow_9),
        ] {
            let b = gtk::Button::builder()
                .label(label)
                .css_classes(["pill"])
                .build();
            let sw = set_when.clone();
            b.connect_clicked(move |_| sw(ts));
            prow.append(&b);
        }
        body.append(&prow);

        let custom_row = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::Center)
            .build();
        let hrs = gtk::SpinButton::with_range(0.0, 168.0, 1.0);
        let mins = gtk::SpinButton::with_range(1.0, 59.0, 5.0);
        mins.set_value(30.0);
        custom_row.append(&gtk::Label::new(Some("In")));
        custom_row.append(&hrs);
        custom_row.append(&gtk::Label::new(Some("h")));
        custom_row.append(&mins);
        custom_row.append(&gtk::Label::new(Some("m")));
        let apply_t = gtk::Button::builder().label("Set time").build();
        {
            let sw = set_when;
            let hrs = hrs.clone();
            let mins = mins.clone();
            apply_t.connect_clicked(move |_| {
                let ts = Local::now().timestamp_millis()
                    + (hrs.value() as i64) * 3_600_000
                    + (mins.value() as i64) * 60_000;
                sw(ts);
            });
        }
        custom_row.append(&apply_t);
        body.append(&custom_row);

        let silent_row = adw::SwitchRow::builder().title("Send silently").build();
        let grp = adw::PreferencesGroup::new();
        grp.add(&silent_row);
        body.append(&grp);

        let actions = gtk::Box::builder()
            .spacing(8)
            .halign(gtk::Align::End)
            .margin_top(4)
            .build();

        let del_btn = gtk::Button::builder()
            .label("Delete")
            .css_classes(["destructive-action"])
            .build();
        {
            let ctx = Arc::clone(&self.ctx);
            let id = item_id.clone();
            let dlg_w = dlg.downgrade();
            del_btn.connect_clicked(move |_| {
                ctx.core.messaging.cancel_scheduled(&id);
                if let Some(d) = dlg_w.upgrade() {
                    d.close();
                }
            });
        }
        actions.append(&del_btn);

        let now_btn = gtk::Button::builder().label("Send now").build();
        {
            let ctx = Arc::clone(&self.ctx);
            let id = item_id.clone();
            let dlg_w = dlg.downgrade();
            let buf = tv_edit.buffer();
            let silent_row = silent_row.clone();
            now_btn.connect_clicked(move |_| {
                let txt = buf.text(&buf.start_iter(), &buf.end_iter(), false).to_string();
                let clean = (!txt.trim().is_empty()).then_some(txt.as_str());
                ctx.core.messaging.update_scheduled(
                    &id,
                    clean,
                    Some(0),
                    Some(silent_row.is_active()),
                );
                if let Some(d) = dlg_w.upgrade() {
                    d.close();
                }
                let core = Arc::clone(&ctx.core);
                ctx.spawn_bg(
                    async move {
                        let _ = core.messaging.dispatch_due_scheduled().await;
                    },
                    |_| {},
                );
            });
        }
        actions.append(&now_btn);

        let save_btn = gtk::Button::builder()
            .label("Save")
            .css_classes(["suggested-action"])
            .build();
        {
            let ctx = Arc::clone(&self.ctx);
            let id = item_id;
            let dlg_w = dlg.downgrade();
            let buf = tv_edit.buffer();
            save_btn.connect_clicked(move |_| {
                let txt = buf.text(&buf.start_iter(), &buf.end_iter(), false).to_string();
                if !txt.trim().is_empty() {
                    ctx.core.messaging.update_scheduled(
                        &id,
                        Some(&txt),
                        Some(selected_ts.get()),
                        Some(silent_row.is_active()),
                    );
                }
                if let Some(d) = dlg_w.upgrade() {
                    d.close();
                }
            });
        }
        actions.append(&save_btn);
        body.append(&actions);

        tv.set_content(Some(&body));
        dlg.set_child(Some(&tv));
        dlg.present(Some(&self.root));
    }

    fn clear(&self) {
        self.loading.set(true);
        self.buffer.set_text("");
        self.loading.set(false);
        self.update_placeholder(true);
        self.completions.borrow_mut().clear();
        self.completion_word.borrow_mut().clear();
        if self.completion_popover.is_visible() {
            self.completion_popover.popdown();
        }
        if let Some(id) = self.pause_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(ref chat) = *self.chat.borrow() {
            let ctx = Arc::clone(&self.ctx);
            let core = Arc::clone(&ctx.core);
            let cid = chat.row.id;
            ctx.spawn_detached(async move {
                let _ = core.chats.set_draft(cid, "").await;
            });
        }
    }

    fn toggle_voice_recording(self: &Rc<Self>, active: bool) {
        if let Some(id) = self.voice_timer.borrow_mut().take() {
            widgets::remove_source(id);
        }
        if active {
            if let Some(rec) = widgets::VoiceRecorder::start() {
                *self.voice_recorder.borrow_mut() = Some(rec);
                self.voice_button.add_css_class("destructive-action");
                self.voice_button.set_tooltip_text(Some("Stop & send voice message (0s)"));
                let vb_w = self.voice_button.downgrade();
                let rec_rc = Rc::clone(&self.voice_recorder);
                let id = glib::timeout_add_local(Duration::from_secs(1), move || {
                    if let (Some(vb), Some(r)) = (vb_w.upgrade(), rec_rc.borrow().as_ref()) {
                        vb.set_tooltip_text(Some(&format!(
                            "Recording voice… {}s (click to send)",
                            r.elapsed_secs()
                        )));
                        glib::ControlFlow::Continue
                    } else {
                        glib::ControlFlow::Break
                    }
                });
                *self.voice_timer.borrow_mut() = Some(id);
            } else {
                self.voice_button.set_active(false);
                self.ctx.toast("No audio recorder found (install pw-record, parecord, or arecord)");
            }
        } else {
            self.voice_button.remove_css_class("destructive-action");
            self.voice_button.set_tooltip_text(Some("Record voice message"));
            if let Some(rec) = self.voice_recorder.borrow_mut().take()
                && let Some((path, _secs)) = rec.stop_and_save()
            {
                self.send_files_now(vec![path], "");
            }
        }
    }

    fn send_sticker_url(self: &Rc<Self>, body: &str, mxc_url: &str, mime: Option<&str>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let body_s = body.to_string();
        let url_s = mxc_url.to_string();
        let mime_s = mime.map(ToOwned::to_owned);
        let ctx = Arc::clone(&self.ctx);
        let c2 = Arc::clone(&ctx);
        ctx.spawn_bg(
            async move {
                let info = ward_matrix::types::MediaInfo {
                    mimetype: mime_s,
                    ..Default::default()
                };
                mx.send_sticker(&chat, &body_s, Some(&url_s), None, &info, false)
                    .await
                    .map_err(|e| format!("Sticker send failed: {e}"))
            },
            move |res| {
                if let Err(msg) = res {
                    c2.toast(&msg);
                }
            },
        );
    }

    fn show_create_poll_dialog(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let win = self.root.root().and_downcast::<gtk::Window>();
        let dlg = adw::AlertDialog::builder()
            .heading("Create Poll")
            .body("Ask a question and provide up to 6 options.")
            .build();
        dlg.add_response("cancel", "Cancel");
        dlg.add_response("create", "Create Poll");
        dlg.set_response_appearance("create", adw::ResponseAppearance::Suggested);
        dlg.set_default_response(Some("create"));

        let box_v = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .build();
        let question_e = gtk::Entry::builder()
            .placeholder_text("Poll question…")
            .build();
        box_v.append(&question_e);

        let opt_entries: Vec<gtk::Entry> = (1..=4)
            .map(|idx| {
                let e = gtk::Entry::builder()
                    .placeholder_text(&format!("Option {idx}"))
                    .build();
                box_v.append(&e);
                e
            })
            .collect();

        let disclosed_sw = gtk::CheckButton::builder()
            .label("Show live results (disclosed)")
            .active(true)
            .build();
        box_v.append(&disclosed_sw);
        dlg.set_extra_child(Some(&box_v));

        let ctx = Arc::clone(&self.ctx);
        dlg.connect_response(None, move |_, resp| {
            if resp != "create" {
                return;
            }
            let question = question_e.text().trim().to_string();
            if question.is_empty() {
                return;
            }
            let answers: Vec<(String, String)> = opt_entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| {
                    let t = e.text().trim().to_string();
                    (!t.is_empty()).then(|| (format!("opt_{i}"), t))
                })
                .collect();
            if answers.len() < 2 {
                ctx.toast("Enter at least 2 poll options");
                return;
            }
            let disclosed = disclosed_sw.is_active();
            let mx_c = Arc::clone(&mx);
            let ch = chat.clone();
            let ctx2 = Arc::clone(&ctx);
            ctx.spawn_bg(
                async move {
                    mx_c.send_poll_start(&ch, &question, &answers, disclosed, 1, false)
                        .await
                        .map_err(|e| format!("Poll failed: {e}"))
                },
                move |res| {
                    if let Err(msg) = res {
                        ctx2.toast(&msg);
                    }
                },
            );
        });
        dlg.present(win.as_ref());
    }

    fn show_location_dialog(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let win = self.root.root().and_downcast::<gtk::Window>();
        let dlg = adw::AlertDialog::builder()
            .heading("Share Location")
            .body("Enter latitude, longitude, and optional description.")
            .build();
        dlg.add_response("cancel", "Cancel");
        dlg.add_response("send", "Share Location");
        dlg.set_response_appearance("send", adw::ResponseAppearance::Suggested);
        dlg.set_default_response(Some("send"));

        let box_v = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .build();
        let lat_e = gtk::Entry::builder()
            .placeholder_text("Latitude (e.g. 37.7749)")
            .build();
        let lon_e = gtk::Entry::builder()
            .placeholder_text("Longitude (e.g. -122.4194)")
            .build();
        let desc_e = gtk::Entry::builder()
            .placeholder_text("Description (optional)")
            .build();
        box_v.append(&lat_e);
        box_v.append(&lon_e);
        box_v.append(&desc_e);
        dlg.set_extra_child(Some(&box_v));

        let ctx = Arc::clone(&self.ctx);
        dlg.connect_response(None, move |_, resp| {
            if resp != "send" {
                return;
            }
            let Ok(lat) = lat_e.text().trim().parse::<f64>() else {
                ctx.toast("Invalid latitude");
                return;
            };
            let Ok(lon) = lon_e.text().trim().parse::<f64>() else {
                ctx.toast("Invalid longitude");
                return;
            };
            let desc = desc_e.text().trim().to_string();
            let body = if desc.is_empty() {
                format!("geo:{lat},{lon}")
            } else {
                format!("{desc} (geo:{lat},{lon})")
            };
            let mx_c = Arc::clone(&mx);
            let ch = chat.clone();
            let ctx2 = Arc::clone(&ctx);
            ctx.spawn_bg(
                async move {
                    let desc_opt = (!desc.is_empty()).then_some(desc.as_str());
                    mx_c.send_location(&ch, &body, lat, lon, None, desc_opt, false)
                        .await
                        .map_err(|e| format!("Location send failed: {e}"))
                },
                move |res| {
                    if let Err(msg) = res {
                        ctx2.toast(&msg);
                    }
                },
            );
        });
        dlg.present(win.as_ref());
    }

    fn run_command(&self, chat: &ChatRuntime, text: &str) -> bool {
        let rest = &text[1..];
        let (name_raw, arg_raw) = rest.split_once(' ').unwrap_or((rest, ""));
        let name = name_raw.to_ascii_lowercase();
        let arg = arg_raw.trim();

        let is_matrix = self
            .ctx
            .core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix);

        if is_matrix {
            return self.run_matrix_command(chat, &name, arg);
        }

        match name.as_str() {
            "nick" | "topic" | "invite" | "kick" | "ban" | "part" => {
                if !chat.is_group() {
                    self.ctx.toast(&format!("/{name} only works in groups"));
                    return true;
                }
            }
            _ => return false,
        }

        let Some(sess) = self.ctx.core.sessions.get(chat.row.account_id) else {
            self.ctx.toast("Not connected");
            return true;
        };
        let room_jid = chat.row.jid.clone();
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);

        match name.as_str() {
            "nick" if !arg.is_empty() => {
                let nick = arg.to_string();
                ctx.spawn_bg_res(
                    async move { core.muc.change_nick(&sess, &room_jid, &nick).await },
                    |_| {},
                );
            }
            "topic" => {
                let subj = arg.to_string();
                ctx.spawn_bg_res(
                    async move { core.muc.set_subject(&sess, &room_jid, &subj).await },
                    |_| {},
                );
            }
            "invite" if !arg.is_empty() => {
                let mut parts = arg.splitn(2, ' ');
                let invitee = parts.next().unwrap_or("").to_string();
                let reason = parts.next().unwrap_or("").trim().to_string();
                let inv_label = invitee.clone();
                let c2 = Arc::clone(&ctx);
                ctx.spawn_bg_res(
                    async move {
                        core
                            .muc
                            .invite(&sess, &room_jid, &invitee, &reason, true)
                            .await
                    },
                    move |_| c2.toast(&format!("Invited {inv_label}")),
                );
            }
            "kick" if !arg.is_empty() => {
                let (nick, reason) = arg.split_once(' ').unwrap_or((arg, ""));
                let nick_s = nick.to_string();
                let reason_s = reason.trim().to_string();
                ctx.spawn_bg_res(
                    async move {
                        core
                            .muc
                            .kick(&sess, &room_jid, &nick_s, &reason_s)
                            .await
                    },
                    |_| {},
                );
            }
            "ban" if !arg.is_empty() => {
                let (jid, reason) = arg.split_once(' ').unwrap_or((arg, ""));
                let jid_s = jid.to_string();
                let reason_s = reason.trim().to_string();
                ctx.spawn_bg_res(
                    async move {
                        core
                            .muc
                            .set_affiliation(&sess, &room_jid, &jid_s, "outcast", &reason_s)
                            .await
                    },
                    |_| {},
                );
            }
            "part" => {
                let close_cb = Rc::clone(&self.callbacks.close_chat);
                ctx.spawn_bg_res(
                    async move { core.muc.leave(&sess, &room_jid, true).await },
                    move |_| close_cb(),
                );
            }
            _ => {
                self.ctx.toast(&format!("Usage: /{name} …"));
            }
        }
        true
    }

    fn run_matrix_command(&self, chat: &ChatRuntime, name: &str, arg: &str) -> bool {
        if name == "devtools" {
            let _ = self.root.activate_action("chat.devtools", None);
            return true;
        }
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            self.ctx.toast("Matrix session not connected");
            return true;
        };
        let room_id = chat.row.jid.clone();
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let ch = chat.clone();

        match name {
            "me" if !arg.is_empty() => {
                let body = format!("/me {arg}");
                ctx.spawn_bg_res(
                    async move { core.messaging.send_text(&ch, &body, None, false).await },
                    |_| {},
                );
            }
            "nick" | "myroomnick" if !arg.is_empty() => {
                let nick = arg.to_string();
                let c2 = Arc::clone(&ctx);
                ctx.spawn_bg(
                    async move {
                        let res = mx
                            .set_room_member_profile(&room_id, Some(&nick), None)
                            .await;
                        (res, nick)
                    },
                    move |(res, nick)| match res {
                        Ok(_) => c2.toast(&format!("Room nickname set to {nick}")),
                        Err(e) => c2.toast(&format!("Failed: {e}")),
                    },
                );
            }
            "roomname" if !arg.is_empty() => {
                let rname = arg.to_string();
                ctx.spawn_bg_res(async move { mx.set_room_name(&room_id, &rname).await }, |_| {});
            }
            "topic" => {
                let topic = arg.to_string();
                ctx.spawn_bg_res(async move { mx.set_room_topic(&room_id, &topic).await }, |_| {});
            }
            "invite" if !arg.is_empty() => {
                let uid = arg.split_whitespace().next().unwrap_or("").to_string();
                let c2 = Arc::clone(&ctx);
                ctx.spawn_bg(
                    async move {
                        let res = mx.invite_user(&room_id, &uid).await;
                        (res, uid)
                    },
                    move |(res, uid)| match res {
                        Ok(_) => c2.toast(&format!("Invited {uid}")),
                        Err(e) => c2.toast(&format!("Invite failed: {e}")),
                    },
                );
            }
            "join" if !arg.is_empty() => {
                let target = arg.split_whitespace().next().unwrap_or("").to_string();
                let c2 = Arc::clone(&ctx);
                ctx.spawn_bg(
                    async move { mx.join_room(&target).await },
                    move |res| match res {
                        Ok(rid) => c2.toast(&format!("Joined {rid}")),
                        Err(e) => c2.toast(&format!("Join failed: {e}")),
                    },
                );
            }
            "part" => {
                let close_cb = Rc::clone(&self.callbacks.close_chat);
                ctx.spawn_bg(
                    async move { mx.leave_room(&room_id).await.is_ok() },
                    move |ok| {
                        if ok {
                            close_cb();
                        }
                    },
                );
            }
            "kick" if !arg.is_empty() => {
                let (uid, reason) = arg.split_once(' ').unwrap_or((arg, ""));
                let uid_s = uid.trim().to_string();
                let reason_s = reason.trim().to_string();
                ctx.spawn_detached(async move {
                    let r = (!reason_s.is_empty()).then_some(reason_s.as_str());
                    let _ = mx.kick_user(&room_id, &uid_s, r).await;
                });
            }
            "ban" if !arg.is_empty() => {
                let (uid, reason) = arg.split_once(' ').unwrap_or((arg, ""));
                let uid_s = uid.trim().to_string();
                let reason_s = reason.trim().to_string();
                ctx.spawn_detached(async move {
                    let r = (!reason_s.is_empty()).then_some(reason_s.as_str());
                    let _ = mx.ban_user(&room_id, &uid_s, r).await;
                });
            }
            "unban" if !arg.is_empty() => {
                let uid = arg.split_whitespace().next().unwrap_or("").to_string();
                ctx.spawn_detached(async move {
                    if let Ok(client) = mx.require_client() {
                        let _ = ward_matrix::rooms::unban_user(&client.http, &room_id, &uid).await;
                    }
                });
            }
            "op" if !arg.is_empty() => {
                let mut parts = arg.split_whitespace();
                let uid = parts.next().unwrap_or("").to_string();
                let level: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(50);
                ctx.spawn_detached(async move {
                    let _ = mx
                        .update_power_levels(&room_id, |pl| {
                            pl["users"][&uid] = serde_json::json!(level);
                        })
                        .await;
                });
            }
            "deop" if !arg.is_empty() => {
                let uid = arg.split_whitespace().next().unwrap_or("").to_string();
                ctx.spawn_detached(async move {
                    let _ = mx
                        .update_power_levels(&room_id, |pl| {
                            pl["users"][&uid] = serde_json::json!(0);
                        })
                        .await;
                });
            }
            "ignore" if !arg.is_empty() => {
                let uid = arg.split_whitespace().next().unwrap_or("").to_string();
                let c2 = Arc::clone(&ctx);
                ctx.spawn_bg(
                    async move {
                        let mut list = mx.get_ignored_users().await.unwrap_or_default();
                        if !list.contains(&uid) {
                            list.push(uid.clone());
                            if mx.set_ignored_users(&list).await.is_ok() {
                                return Some(uid);
                            }
                        }
                        None
                    },
                    move |ignored| {
                        if let Some(u) = ignored {
                            c2.toast(&format!("Ignored {u}"));
                        }
                    },
                );
            }
            "unignore" if !arg.is_empty() => {
                let uid = arg.split_whitespace().next().unwrap_or("").to_string();
                let c2 = Arc::clone(&ctx);
                ctx.spawn_bg(
                    async move {
                        let mut list = mx.get_ignored_users().await.unwrap_or_default();
                        list.retain(|u| u != &uid);
                        mx.set_ignored_users(&list).await.is_ok().then_some(uid)
                    },
                    move |unignored| {
                        if let Some(u) = unignored {
                            c2.toast(&format!("Unignored {u}"));
                        }
                    },
                );
            }
            "spoiler" if !arg.is_empty() => {
                let body = format!("||{arg}||");
                ctx.spawn_bg_res(
                    async move { core.messaging.send_text(&ch, &body, None, false).await },
                    |_| {},
                );
            }
            "plain" if !arg.is_empty() => {
                let body = arg.to_string();
                ctx.spawn_detached(async move {
                    let _ = mx.send_text(&ch, &body, None, None, false).await;
                });
            }
            "html" if !arg.is_empty() => {
                let html_body = arg.to_string();
                let plain = arg.to_string();
                ctx.spawn_detached(async move {
                    if let Ok(client) = mx.require_client()
                        && !mx.is_room_encrypted(&ch).await
                    {
                        let content = serde_json::json!({
                            "msgtype": "m.text",
                            "body": plain,
                            "format": "org.matrix.custom.html",
                            "formatted_body": html_body,
                        });
                        let _ = ward_matrix::messaging::send_room_event(
                            &client.http,
                            &room_id,
                            "m.room.message",
                            &content,
                            false,
                            None,
                        )
                        .await;
                    } else {
                        let _ = mx.send_text(&ch, &plain, None, None, false).await;
                    }
                });
            }
            "rainbow" if !arg.is_empty() => {
                const PALETTE: &[&str] = &[
                    "#ff4b4b", "#ff9f43", "#feca57", "#1dd1a1", "#48dbfb", "#5f27cd",
                ];
                let mut html = String::new();
                for (i, ch_c) in arg.chars().enumerate() {
                    let col = PALETTE[i % PALETTE.len()];
                    html.push_str(&format!("<font color=\"{col}\">{ch_c}</font>"));
                }
                let plain = arg.to_string();
                ctx.spawn_detached(async move {
                    if let Ok(client) = mx.require_client()
                        && !mx.is_room_encrypted(&ch).await
                    {
                        let content = serde_json::json!({
                            "msgtype": "m.text",
                            "body": plain,
                            "format": "org.matrix.custom.html",
                            "formatted_body": html,
                        });
                        let _ = ward_matrix::messaging::send_room_event(
                            &client.http,
                            &room_id,
                            "m.room.message",
                            &content,
                            false,
                            None,
                        )
                        .await;
                    } else {
                        let _ = mx.send_text(&ch, &plain, None, None, false).await;
                    }
                });
            }
            "shrug" => {
                let body = if arg.is_empty() {
                    "¯\\_(ツ)_/¯".to_string()
                } else {
                    format!("{arg} ¯\\_(ツ)_/¯")
                };
                ctx.spawn_bg_res(
                    async move { core.messaging.send_text(&ch, &body, None, false).await },
                    |_| {},
                );
            }
            "tableflip" => {
                let body = if arg.is_empty() {
                    "(╯°□°）╯︵ ┻━┻".to_string()
                } else {
                    format!("{arg} (╯°□°）╯︵ ┻━┻")
                };
                ctx.spawn_bg_res(
                    async move { core.messaging.send_text(&ch, &body, None, false).await },
                    |_| {},
                );
            }
            "upgraderoom" if !arg.is_empty() => {
                let ver = arg.split_whitespace().next().unwrap_or("").to_string();
                let c2 = Arc::clone(&ctx);
                ctx.spawn_bg(
                    async move {
                        if let Ok(client) = mx.require_client() {
                            Some(
                                ward_matrix::rooms::upgrade_room(&client.http, &room_id, &ver)
                                    .await,
                            )
                        } else {
                            None
                        }
                    },
                    move |res| match res {
                        Some(Ok(new_rid)) => c2.toast(&format!("Room upgraded to {new_rid}")),
                        Some(Err(e)) => c2.toast(&format!("Upgrade failed: {e}")),
                        None => {}
                    },
                );
            }
            "me" | "nick" | "myroomnick" | "roomname" | "invite" | "join" | "kick" | "ban"
            | "unban" | "op" | "deop" | "ignore" | "unignore" | "spoiler" | "plain" | "html"
            | "rainbow" | "upgraderoom" => {
                self.ctx.toast(&format!("Usage: /{name} <args>"));
            }
            _ => return false,
        }
        true
    }
}

fn is_image_path(p: &Path) -> bool {
    matches!(
        p.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "svg")
    )
}
