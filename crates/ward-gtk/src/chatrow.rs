//! Recycled row widgets for the sidebar's chat list and contacts list.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::pango;
use gtk::prelude::*;
use ward_core::{ChatRuntime, ContactRuntime, Protocol};
use ward_storage::colors;

use crate::context::AppContext;
use crate::widgets::{self, Avatar};

/// Sidebar chat list item widget.
#[derive(Clone)]
pub struct ChatRow {
    ctx: Arc<AppContext>,
    root: gtk::Box,
    stripe: gtk::Box,
    avatar: Avatar,
    title: gtk::Label,
    proto_badge: gtk::Label,
    pin_icon: gtk::Image,
    muted_icon: gtk::Image,
    time: gtk::Label,
    preview: gtk::Label,
    badge: gtk::Label,
    chat_id: Rc<RefCell<Option<i64>>>,
}

impl ChatRow {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        root.add_css_class("chat-row");

        let stripe = gtk::Box::new(gtk::Orientation::Vertical, 0);
        stripe.add_css_class("account-stripe");
        stripe.set_visible(false);
        root.append(&stripe);

        let avatar = Avatar::new(42, "", "", None);
        avatar.widget().set_valign(gtk::Align::Center);
        root.append(avatar.widget());

        let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
        col.set_hexpand(true);
        col.set_valign(gtk::Align::Center);

        let top = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(pango::EllipsizeMode::End);
        title.add_css_class("chat-row-title");
        top.append(&title);

        let proto_badge = gtk::Label::new(None);
        proto_badge.add_css_class("caption");
        proto_badge.add_css_class("dim-label");
        proto_badge.set_visible(false);
        top.append(&proto_badge);

        let pin_icon = gtk::Image::from_icon_name("ward-pin-symbolic");
        pin_icon.add_css_class("dim-label");
        top.append(&pin_icon);

        let muted_icon = gtk::Image::from_icon_name("ward-muted-symbolic");
        muted_icon.add_css_class("dim-label");
        top.append(&muted_icon);

        let time = gtk::Label::new(None);
        time.add_css_class("chat-row-time");
        top.append(&time);
        col.append(&top);

        let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let preview = gtk::Label::new(None);
        preview.set_xalign(0.0);
        preview.set_hexpand(true);
        preview.set_ellipsize(pango::EllipsizeMode::End);
        preview.set_single_line_mode(true);
        preview.add_css_class("chat-row-preview");
        bottom.append(&preview);

        let badge = gtk::Label::new(None);
        badge.add_css_class("unread-badge");
        badge.set_valign(gtk::Align::Center);
        bottom.append(&badge);
        col.append(&bottom);

        root.append(&col);

        Self {
            ctx,
            root,
            stripe,
            avatar,
            title,
            proto_badge,
            pin_icon,
            muted_icon,
            time,
            preview,
            badge,
            chat_id: Rc::new(RefCell::new(None)),
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn chat_id(&self) -> Option<i64> {
        *self.chat_id.borrow()
    }

    pub fn bind(&self, chat: &ChatRuntime, current_chat_id: Option<i64>, account_filter: &str) {
        *self.chat_id.borrow_mut() = Some(chat.row.id);
        let settings = &self.ctx.core.settings;
        let title_str = if chat.row.name.is_empty() {
            chat.row.jid.as_str()
        } else {
            chat.row.name.as_str()
        };
        self.title.set_text(title_str);

        let group = chat.is_group();
        self.avatar.update(
            title_str,
            &chat.avatar,
            if group { None } else { Some(chat.show.as_str()) },
        );

        self.time
            .set_text(&widgets::short_time(chat.row.last_activity, settings));
        self.pin_icon.set_visible(chat.row.pinned);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let muted = chat.is_muted(now_ms);
        self.muted_icon.set_visible(muted);

        self.preview.remove_css_class("typing");
        self.preview.remove_css_class("draft");
        let show_typing = settings.get_bool("chats.show_typing");
        let typing = if show_typing { &chat.typing } else { "" };
        let show_draft =
            typing.is_empty() && !chat.row.draft.is_empty() && current_chat_id != Some(chat.row.id);

        if !typing.is_empty() {
            if group {
                self.preview.set_text(&format!("{typing} is typing…"));
            } else {
                self.preview.set_text("typing…");
            }
            self.preview.add_css_class("typing");
        } else if show_draft {
            let line = chat.row.draft.lines().next().unwrap_or("");
            self.preview.set_markup(&format!(
                "<span>{}</span> {}",
                widgets::escape("Draft:"),
                widgets::escape(line)
            ));
            self.preview.add_css_class("draft");
        } else if chat.row.is_request {
            self.preview.set_text("Message request");
        } else if settings.get_bool("appearance.list_previews") {
            let text = if chat.preview_sender == "me" {
                format!("You: {}", chat.preview)
            } else if group && !chat.preview_sender.is_empty() {
                format!("{}: {}", chat.preview_sender, chat.preview)
            } else {
                chat.preview.clone()
            };
            self.preview.set_text(&text);
        } else {
            self.preview.set_text("");
        }

        let unread = chat.row.unread;
        let mentions = chat.row.mentions;
        let show_badge = unread > 0 || mentions > 0;
        self.badge.set_visible(show_badge);
        if show_badge {
            let badge_txt = if mentions > 0 && unread == 0 {
                "@".to_string()
            } else if unread < 1000 {
                unread.to_string()
            } else {
                "999+".to_string()
            };
            self.badge.set_text(&badge_txt);
        }
        let accounts = self.ctx.core.accounts.list();
        let acc_opt = self.ctx.core.accounts.get(chat.row.account_id);
        let acc_color = acc_opt.as_ref().map(|acc| {
            if acc.row.color.is_empty() {
                colors::hex_color(&acc.row.jid, false)
            } else {
                acc.row.color.clone()
            }
        });

        self.badge.remove_css_class("muted");
        self.badge.remove_css_class("mention");
        if mentions > 0 {
            self.badge.add_css_class("mention");
        } else if muted {
            self.badge.add_css_class("muted");
        }
        apply_badge_color(
            &self.badge,
            (mentions == 0 && !muted)
                .then_some(acc_color.as_deref())
                .flatten(),
        );

        if unread > 0 || mentions > 0 {
            self.root.add_css_class("unread");
        } else {
            self.root.remove_css_class("unread");
        }

        let has_xmpp = accounts.iter().any(|a| a.row.protocol == Protocol::Xmpp);
        let has_matrix = accounts.iter().any(|a| a.row.protocol == Protocol::Matrix);
        if has_xmpp && has_matrix {
            if let Some(ref acc) = acc_opt {
                let tag = match acc.row.protocol {
                    Protocol::Matrix => "MX",
                    Protocol::Xmpp => "XMPP",
                };
                self.proto_badge.set_text(tag);
                self.proto_badge.set_visible(true);
            } else {
                self.proto_badge.set_visible(false);
            }
        } else {
            self.proto_badge.set_visible(false);
        }

        if accounts.len() > 1 && account_filter.is_empty() {
            if let (Some(acc), Some(color)) = (&acc_opt, &acc_color) {
                self.stripe.set_visible(true);
                apply_stripe_color(&self.stripe, color);
                self.root.set_tooltip_text(Some(&acc.display_name()));
            } else {
                self.stripe.set_visible(false);
                self.root.set_tooltip_text(None);
            }
        } else {
            self.stripe.set_visible(false);
            self.root.set_tooltip_text(None);
        }
    }

    pub fn unbind(&self) {
        *self.chat_id.borrow_mut() = None;
    }
}

fn sanitize_hex_suffix(color: &str) -> String {
    color
        .trim_start_matches('#')
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect()
}

fn apply_badge_color(widget: &gtk::Label, color: Option<&str>) {
    let Some(hex) = color else {
        for c in widget.css_classes() {
            if c.starts_with("badge-acc-") {
                widget.remove_css_class(&c);
            }
        }
        return;
    };
    let suffix = sanitize_hex_suffix(hex);
    if suffix.is_empty() {
        return;
    }
    let cls = format!("badge-acc-{suffix}");
    if widget.has_css_class(&cls) {
        return;
    }
    for c in widget.css_classes() {
        if c.starts_with("badge-acc-") {
            widget.remove_css_class(&c);
        }
    }
    if let Some(display) = gtk::gdk::Display::default() {
        thread_local! {
            static PROVIDERS: RefCell<std::collections::HashSet<String>> = RefCell::new(Default::default());
        }
        let need = PROVIDERS.with(|p| p.borrow_mut().insert(cls.clone()));
        if need {
            let fg = if let Ok(rgba) = gtk::gdk::RGBA::parse(hex) {
                let luma = 0.299 * (rgba.red() as f64 * 255.0)
                    + 0.587 * (rgba.green() as f64 * 255.0)
                    + 0.114 * (rgba.blue() as f64 * 255.0);
                if luma > 165.0 { "#000000" } else { "#ffffff" }
            } else {
                "#ffffff"
            };
            let prov = gtk::CssProvider::new();
            prov.load_from_string(&format!(
                ".unread-badge.{cls} {{ background-color: {hex}; color: {fg}; }}"
            ));
            gtk::style_context_add_provider_for_display(
                &display,
                &prov,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    }
    widget.add_css_class(&cls);
}

fn apply_stripe_color(widget: &gtk::Box, color: &str) {
    let suffix = sanitize_hex_suffix(color);
    if suffix.is_empty() {
        return;
    }
    let cls = format!("stripe-{suffix}");
    if widget.has_css_class(&cls) {
        return;
    }
    for c in widget.css_classes() {
        if c.starts_with("stripe-") {
            widget.remove_css_class(&c);
        }
    }
    if let Some(display) = gtk::gdk::Display::default() {
        thread_local! {
            static PROVIDERS: RefCell<std::collections::HashSet<String>> = RefCell::new(Default::default());
        }
        let need = PROVIDERS.with(|p| p.borrow_mut().insert(cls.clone()));
        if need {
            let prov = gtk::CssProvider::new();
            prov.load_from_string(&format!(".{cls} {{ background-color: {color}; }}"));
            gtk::style_context_add_provider_for_display(
                &display,
                &prov,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    }
    widget.add_css_class(&cls);
}

/// Sidebar contact list item widget.
#[derive(Clone)]
pub struct ContactRow {
    root: gtk::Box,
    avatar: Avatar,
    title: gtk::Label,
    subtitle: gtk::Label,
    pending: gtk::Image,
    contact: Rc<RefCell<Option<ContactRuntime>>>,
}

impl ContactRow {
    pub fn new() -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        root.add_css_class("chat-row");

        let avatar = Avatar::new(36, "", "", None);
        avatar.widget().set_valign(gtk::Align::Center);
        root.append(avatar.widget());

        let col = gtk::Box::new(gtk::Orientation::Vertical, 1);
        col.set_hexpand(true);
        col.set_valign(gtk::Align::Center);

        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_ellipsize(pango::EllipsizeMode::End);
        title.add_css_class("chat-row-title");
        col.append(&title);

        let subtitle = gtk::Label::new(None);
        subtitle.set_xalign(0.0);
        subtitle.set_ellipsize(pango::EllipsizeMode::End);
        subtitle.add_css_class("chat-row-preview");
        col.append(&subtitle);
        root.append(&col);

        let pending = gtk::Image::from_icon_name("ward-clock-symbolic");
        pending.set_tooltip_text(Some("Waiting for them to accept"));
        pending.add_css_class("dim-label");
        root.append(&pending);

        Self {
            root,
            avatar,
            title,
            subtitle,
            pending,
            contact: Rc::new(RefCell::new(None)),
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn contact(&self) -> Option<ContactRuntime> {
        self.contact.borrow().clone()
    }

    pub fn unbind(&self) {
        *self.contact.borrow_mut() = None;
    }

    pub fn bind(&self, c: &ContactRuntime) {
        *self.contact.borrow_mut() = Some(c.clone());
        self.title.set_text(&c.display_name);
        self.avatar.update(
            &c.display_name,
            &c.avatar,
            if c.we_see() { Some(c.show.as_str()) } else { None },
        );
        let sub = if c.row.blocked {
            "Blocked".to_string()
        } else if c.show != "offline" {
            widgets::presence_text(&c.show, &c.status)
        } else if let Some(seen) = c.row.last_seen {
            format!("Last seen {}", widgets::relative_seen(seen))
        } else {
            c.row.jid.clone()
        };
        self.subtitle.set_text(&sub);
        self.pending
            .set_visible(c.row.ask == "subscribe" && !c.we_see());
    }
}
