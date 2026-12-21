//! Main conversation view: header with E2E shield/banner, virtualized sliding-window
//! `gtk::ListView`, sticky bottom-snap, jump-to-bottom, date separators, typing banner,
//! scheduled-message bubbles, drag-and-drop files, FTS5 in-chat search, hover
//! quick-reaction bar, and Overlay-anchored right-click context menu.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, TimeZone};
use gtk4 as gtk;
use gtk::{gdk, gio, glib, graphene, pango};
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::{
    AccountBackend, AccountState, AttachmentRow, ChatRuntime, CoreEvent, MessageView, Protocol,
    ScheduledRow, SearchHit,
};
use ward_markup::is_jumbo_emoji;

use super::composer::{Composer, ComposerCallbacks};
use super::emoji_picker;
use super::message_row::{MessageRow, RowHost, selected_text};
use super::render;
use crate::context::AppContext;
use crate::models::MessageObject;
use crate::widgets;

const VIEW_WINDOW: usize = 150;
const VIEW_WINDOW_COMPACT: usize = 260;
const PREWARM_RADIUS: usize = 200;
const PREWARM_BATCH: usize = 16;
const PREWARM_MAX_IMAGES: usize = 24;

fn enc_badge(state: &str) -> (&'static str, &'static str, &'static str) {
    match state {
        "pq" => ("ward-lock-symbolic", "", "Encrypted with PQ (PQXDH + SPQR)"),
        "matrix_e2ee" => (
            "ward-lock-symbolic",
            "",
            "Encrypted with Matrix Megolm (E2EE)",
        ),
        "omemo" | "encrypted" => ("ward-lock-symbolic", "", "Encrypted with OMEMO"),
        "omemo-legacy" => (
            "ward-lock-symbolic",
            "trust-undecided",
            "Encrypted with legacy OMEMO",
        ),
        "pgp" => ("ward-key-symbolic", "", "Encrypted with OpenPGP"),
        "blocked" => (
            "ward-shield-warning-symbolic",
            "trust-distrusted",
            "Can't send encrypted",
        ),
        _ => ("ward-lock-open-symbolic", "lock-off", "Not encrypted"),
    }
}

fn via_from_room(room: &str) -> Vec<String> {
    room.split_once(':')
        .map(|(_, s)| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| vec![s.to_string()])
        .unwrap_or_default()
}

fn is_matrix_space(core: &ward_core::Core, chat: &ChatRuntime) -> bool {
    if chat
        .row
        .options
        .get("room_type")
        .and_then(|v| v.as_str())
        == Some("m.space")
    {
        return true;
    }
    if core
        .accounts
        .get(chat.row.account_id)
        .is_some_and(|a| a.row.protocol == Protocol::Matrix)
    {
        let aid = chat.row.account_id;
        let rj = chat.row.jid.clone();
        return core
            .db
            .with_db(|db| {
                Ok(db
                    .list_matrix_rooms(aid)?
                    .into_iter()
                    .any(|r| r.room_id == rj && r.room_type == "m.space"))
            })
            .unwrap_or(false);
    }
    false
}

#[derive(Clone)]
pub struct ConversationView {
    inner: Rc<ConvInner>,
}

struct ConvInner {
    self_weak: RefCell<Weak<ConvInner>>,
    ctx: Arc<AppContext>,
    root: gtk::Box,
    title_avatar: widgets::Avatar,
    title_label: gtk::Label,
    subtitle_label: gtk::Label,
    call_button: gtk::Button,
    video_call_button: gtk::Button,
    enc_button: gtk::MenuButton,
    enc_popover: gtk::Popover,
    search_button: gtk::ToggleButton,
    invite_button: gtk::Button,
    members_button: gtk::ToggleButton,
    menu_button: gtk::MenuButton,

    banner: gtk::Revealer,
    banner_icon: gtk::Image,
    banner_label: gtk::Label,
    banner_buttons: gtk::Box,

    typing_banner: gtk::Revealer,
    typing_label: gtk::Label,

    search_bar: gtk::SearchBar,
    search_entry: gtk::SearchEntry,
    server_search_btn: gtk::ToggleButton,
    jump_date_btn: gtk::MenuButton,
    results_list: gtk::ListBox,
    space_subtitle: gtk::Label,
    space_spinner: adw::Spinner,
    space_list: gtk::ListBox,

    pinned_bar: gtk::Revealer,
    pinned_label: gtk::Label,
    pinned_jump_id: RefCell<Option<String>>,
    tombstone_banner: gtk::Revealer,
    tombstone_room_id: RefCell<Option<String>>,
    read_receipts: RefCell<HashMap<String, Vec<ward_storage::MatrixReadReceiptRow>>>,

    split: adw::OverlaySplitView,
    inspector: super::room_inspector::RoomInspector,
    stack: gtk::Stack,
    list_overlay: gtk::Overlay,
    scroller: gtk::ScrolledWindow,
    vadj: gtk::Adjustment,
    list_view: gtk::ListView,
    reveal: gtk::Revealer,
    reveal_idle: RefCell<Option<glib::SourceId>>,
    view_store: gio::ListStore,
    jump_button: gtk::Button,
    new_msg_revealer: gtk::Revealer,
    new_msg_label: gtk::Label,
    loading_spinner: adw::Spinner,
    hover_bar: gtk::Box,
    hover_react_btn: RefCell<Option<gtk::MenuButton>>,
    hover_quick: RefCell<Vec<String>>,
    hover_row: RefCell<Option<Rc<MessageRow>>>,
    hover_msg: RefCell<Option<MessageView>>,
    row_hovered: Cell<bool>,
    pill_hovered: Cell<bool>,
    hover_hide_timer: RefCell<Option<glib::SourceId>>,

    scheduled_box: gtk::Box,
    composer: RefCell<Option<Rc<Composer>>>,

    chat: RefCell<Option<ChatRuntime>>,
    all_messages: RefCell<Vec<MessageView>>,
    view_offset: Cell<usize>,
    bound_rows: RefCell<HashMap<usize, Rc<MessageRow>>>,
    rows_by_msg_id: RefCell<HashMap<i64, Rc<MessageRow>>>,
    animate_ids: RefCell<HashSet<i64>>,
    selected_ids: RefCell<HashSet<i64>>,
    first_unread_id: Cell<i64>,
    highlight_id: Cell<i64>,
    highlight_timer: RefCell<Option<glib::SourceId>>,
    open_seq: Cell<u64>,
    loading_older: Cell<bool>,

    stick: Cell<bool>,
    unseen_below: Cell<usize>,
    last_value: Cell<f64>,
    last_upper: Cell<f64>,
    last_page_size: Cell<f64>,
    user_scroll_until: Cell<i64>,
    auto_until: Cell<i64>,
    layout_until: Cell<i64>,
    shift_cooldown_until: Cell<i64>,
    programmatic_scroll: Cell<bool>,
    unstick_timer: RefCell<Option<glib::SourceId>>,
    settle_idle: RefCell<Option<glib::SourceId>>,
    settle_timer: RefCell<Option<glib::SourceId>>,

    prewarm_indices: RefCell<Vec<usize>>,
    prewarm_images: Cell<usize>,
    prewarm_idle: RefCell<Option<glib::SourceId>>,

    search_timer: RefCell<Option<glib::SourceId>>,
    search_seq: Cell<u64>,

    menu_msg: RefCell<Option<MessageView>>,
    menu_selection: RefCell<String>,
    resizing_split: Cell<bool>,
    last_banner_key: RefCell<Option<String>>,
}

impl ConversationView {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let toolbar = adw::ToolbarView::new();
        toolbar.set_vexpand(true);
        root.append(&toolbar);

        // Header
        let header = adw::HeaderBar::new();
        toolbar.add_top_bar(&header);

        let sidebar_button = gtk::Button::builder()
            .icon_name("sidebar-show-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Toggle chat list")
            .build();
        {
            let ctx_c = Arc::clone(&ctx);
            sidebar_button.connect_clicked(move |_| ctx_c.toggle_sidebar());
        }
        header.pack_start(&sidebar_button);

        let title_button = gtk::Button::builder()
            .css_classes(["flat"])
            .tooltip_text("Chat details")
            .build();
        let tb = gtk::Box::builder().spacing(8).build();
        let title_avatar = widgets::Avatar::new(28, "?", "", None);
        tb.append(title_avatar.widget());
        let texts = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .build();
        let title_label = gtk::Label::builder()
            .css_classes(["title"])
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let subtitle_label = gtk::Label::builder()
            .css_classes(["subtitle"])
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        texts.append(&title_label);
        texts.append(&subtitle_label);
        tb.append(&texts);
        title_button.set_child(Some(&tb));
        header.set_title_widget(Some(&title_button));

        let menu_button = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("Chat menu")
            .build();
        header.pack_end(&menu_button);

        let members_button = gtk::ToggleButton::builder()
            .icon_name("ward-members-symbolic")
            .tooltip_text("Members")
            .visible(false)
            .build();
        header.pack_end(&members_button);

        let invite_button = gtk::Button::builder()
            .icon_name("contact-new-symbolic")
            .tooltip_text("Invite to this group…")
            .action_name("chat.invite")
            .visible(false)
            .build();
        header.pack_end(&invite_button);

        let search_button = gtk::ToggleButton::builder()
            .icon_name("system-search-symbolic")
            .tooltip_text("Search (Ctrl+F)")
            .build();
        header.pack_end(&search_button);

        let enc_popover = gtk::Popover::new();
        let enc_button = gtk::MenuButton::builder()
            .tooltip_text("Encryption")
            .popover(&enc_popover)
            .build();
        header.pack_end(&enc_button);

        let video_call_button = gtk::Button::builder()
            .icon_name("camera-video-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Start a video call")
            .visible(false)
            .build();
        header.pack_end(&video_call_button);

        let call_button = gtk::Button::builder()
            .icon_name("call-start-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Start an audio call")
            .visible(false)
            .build();
        header.pack_end(&call_button);

        // Conversation banner
        let banner = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .build();
        let banner_box = gtk::Box::builder()
            .spacing(12)
            .css_classes(["conversation-banner"])
            .build();
        let banner_icon = gtk::Image::new();
        banner_box.append(&banner_icon);
        let banner_label = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .hexpand(true)
            .build();
        banner_box.append(&banner_label);
        let banner_buttons = gtk::Box::builder()
            .spacing(6)
            .valign(gtk::Align::Center)
            .build();
        banner_box.append(&banner_buttons);
        banner.set_child(Some(&banner_box));
        toolbar.add_top_bar(&banner);

        // Pinned-message header bar
        let pinned_bar = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .build();
        let pinned_box = gtk::Box::builder()
            .spacing(8)
            .margin_start(12)
            .margin_end(12)
            .margin_top(4)
            .margin_bottom(4)
            .css_classes(["banner"])
            .build();
        pinned_box.append(&gtk::Image::from_icon_name("ward-pin-symbolic"));
        let pinned_label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["caption"])
            .build();
        let pinned_jump_btn = gtk::Button::builder()
            .label("Jump")
            .css_classes(["flat", "caption"])
            .build();
        let pinned_all_btn = gtk::Button::builder()
            .label("View All")
            .css_classes(["flat", "caption"])
            .build();
        pinned_box.append(&pinned_label);
        pinned_box.append(&pinned_jump_btn);
        pinned_box.append(&pinned_all_btn);
        pinned_bar.set_child(Some(&pinned_box));
        toolbar.add_top_bar(&pinned_bar);

        // Non-dismissible Tombstone upgrade banner
        let tombstone_banner = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .build();
        let tomb_box = gtk::Box::builder()
            .spacing(8)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(6)
            .css_classes(["banner", "warning"])
            .build();
        tomb_box.append(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
        tomb_box.append(
            &gtk::Label::builder()
                .label("This room has been upgraded to a newer version.")
                .xalign(0.0)
                .hexpand(true)
                .css_classes(["heading", "caption"])
                .build(),
        );
        let tomb_go_btn = gtk::Button::builder()
            .label("Go to New Room")
            .css_classes(["suggested-action", "pill", "caption"])
            .build();
        tomb_box.append(&tomb_go_btn);
        tombstone_banner.set_child(Some(&tomb_box));
        toolbar.add_top_bar(&tombstone_banner);

        // Search bar + Server Search toggle + Jump-to-Date calendar picker
        let search_bar = gtk::SearchBar::builder().show_close_button(true).build();
        let search_box = gtk::Box::builder().spacing(6).hexpand(true).build();
        let search_entry = gtk::SearchEntry::builder()
            .hexpand(true)
            .placeholder_text("Search this chat (from: has:file before: after:)")
            .build();
        search_entry.set_search_delay(80);
        let server_search_btn = gtk::ToggleButton::builder()
            .label("Server")
            .tooltip_text("Search on Matrix homeserver")
            .css_classes(["flat", "caption"])
            .visible(false)
            .build();
        let jump_date_btn = gtk::MenuButton::builder()
            .icon_name("x-office-calendar-symbolic")
            .tooltip_text("Jump to date…")
            .css_classes(["flat", "circular"])
            .visible(false)
            .build();
        search_box.append(&search_entry);
        search_box.append(&server_search_btn);
        search_box.append(&jump_date_btn);
        search_bar.set_child(Some(&search_box));
        search_bar.connect_entry(&search_entry);
        search_button
            .bind_property("active", &search_bar, "search-mode-enabled")
            .bidirectional()
            .build();
        toolbar.add_top_bar(&search_bar);

        // Message list + overlays
        let view_store = gio::ListStore::new::<MessageObject>();
        let selection = gtk::NoSelection::new(Some(view_store.clone()));
        let factory = gtk::SignalListItemFactory::new();
        let list_view = gtk::ListView::builder()
            .model(&selection)
            .factory(&factory)
            .css_classes(["message-list"])
            .single_click_activate(false)
            .build();

        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&list_view)
            .build();
        let vadj = scroller.vadjustment();

        let list_overlay = gtk::Overlay::new();
        list_overlay.set_child(Some(&scroller));

        let hover_bar = gtk::Box::builder()
            .spacing(0)
            .css_classes(["hover-bar"])
            .opacity(0.0)
            .sensitive(false)
            .visible(false)
            .build();
        list_overlay.add_overlay(&hover_bar);
        list_overlay.set_measure_overlay(&hover_bar, false);

        let jump_button = gtk::Button::builder()
            .icon_name("go-bottom-symbolic")
            .css_classes(["circular", "osd", "jump-button"])
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .visible(false)
            .tooltip_text("Jump to the latest message")
            .build();
        list_overlay.add_overlay(&jump_button);

        let pill_box = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        pill_box.append(&gtk::Image::from_icon_name("go-down-symbolic"));
        let new_msg_label = gtk::Label::new(Some("New message"));
        pill_box.append(&new_msg_label);
        let new_msg_button = gtk::Button::builder()
            .child(&pill_box)
            .css_classes(["pill", "suggested-action", "new-message-pill"])
            .tooltip_text("Jump to the newest message")
            .build();
        let new_msg_revealer = gtk::Revealer::builder()
            .child(&new_msg_button)
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .transition_duration(160)
            .reveal_child(false)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Start)
            .build();
        list_overlay.add_overlay(&new_msg_revealer);
        list_overlay.set_measure_overlay(&new_msg_revealer, false);

        let loading_spinner = adw::Spinner::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Start)
            .margin_top(12)
            .width_request(24)
            .height_request(24)
            .visible(false)
            .build();
        list_overlay.add_overlay(&loading_spinner);

        let empty_page = adw::StatusPage::builder()
            .icon_name("ward-chat-symbolic")
            .title("No messages yet")
            .description("Say hello!")
            .css_classes(["compact"])
            .build();

        let results_list = gtk::ListBox::builder()
            .css_classes(["boxed-list"])
            .selection_mode(gtk::SelectionMode::None)
            .margin_start(12)
            .margin_end(12)
            .margin_top(12)
            .margin_bottom(12)
            .build();
        let results_clamp = adw::Clamp::builder()
            .maximum_size(720)
            .child(&results_list)
            .build();
        let results_sc = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&results_clamp)
            .build();

        let reveal = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .transition_duration(160)
            .reveal_child(true)
            .vexpand(true)
            .child(&list_overlay)
            .build();

        let space_header = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(10)
            .build();
        space_header.append(
            &gtk::Image::builder()
                .icon_name("folder-symbolic")
                .pixel_size(22)
                .build(),
        );
        let space_title = gtk::Label::builder()
            .label("Space Rooms")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["title-2"])
            .build();
        space_header.append(&space_title);
        let space_spinner = adw::Spinner::builder()
            .width_request(20)
            .height_request(20)
            .visible(false)
            .build();
        space_header.append(&space_spinner);
        let space_refresh = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Refresh Space rooms")
            .build();
        space_header.append(&space_refresh);
        let space_subtitle = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .css_classes(["dim-label"])
            .build();
        let space_list = gtk::ListBox::builder()
            .css_classes(["boxed-list"])
            .selection_mode(gtk::SelectionMode::None)
            .build();
        let space_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_start(16)
            .margin_end(16)
            .margin_top(16)
            .margin_bottom(16)
            .build();
        space_box.append(&space_header);
        space_box.append(&space_subtitle);
        space_box.append(&space_list);
        let space_clamp = adw::Clamp::builder()
            .maximum_size(720)
            .child(&space_box)
            .build();
        let space_sc = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&space_clamp)
            .build();

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .vexpand(true)
            .build();
        stack.add_named(&reveal, Some("messages"));
        stack.add_named(&empty_page, Some("empty"));
        stack.add_named(&results_sc, Some("results"));
        stack.add_named(&space_sc, Some("space"));

        // Unified RoomInspector sidebar
        let inspector = super::room_inspector::RoomInspector::new(Arc::clone(&ctx));

        let split = adw::OverlaySplitView::builder()
            .sidebar_position(gtk::PackType::End)
            .show_sidebar(false)
            .max_sidebar_width(320.0)
            .min_sidebar_width(240.0)
            .content(&stack)
            .sidebar(inspector.widget())
            .build();
        toolbar.set_content(Some(&split));

        // Typing banner above scheduled/composer
        let typing_banner = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .reveal_child(false)
            .build();
        let typing_label = gtk::Label::builder()
            .xalign(0.0)
            .margin_start(14)
            .margin_end(14)
            .margin_top(2)
            .margin_bottom(2)
            .css_classes(["caption", "dim-label"])
            .build();
        typing_banner.set_child(Some(&typing_label));
        root.append(&typing_banner);

        let scheduled_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .visible(false)
            .margin_start(12)
            .margin_end(12)
            .margin_top(4)
            .margin_bottom(6)
            .build();
        root.append(&scheduled_box);

        let inner = Rc::new(ConvInner {
            self_weak: RefCell::new(Weak::new()),
            ctx: Arc::clone(&ctx),
            root: root.clone(),
            title_avatar,
            title_label,
            subtitle_label,
            call_button: call_button.clone(),
            video_call_button: video_call_button.clone(),
            enc_button: enc_button.clone(),
            enc_popover: enc_popover.clone(),
            search_button: search_button.clone(),
            invite_button,
            members_button: members_button.clone(),
            menu_button,
            banner,
            banner_icon,
            banner_label,
            banner_buttons,
            typing_banner,
            typing_label,
            search_bar: search_bar.clone(),
            search_entry: search_entry.clone(),
            server_search_btn: server_search_btn.clone(),
            jump_date_btn: jump_date_btn.clone(),
            results_list: results_list.clone(),
            space_subtitle,
            space_spinner,
            space_list,
            pinned_bar,
            pinned_label,
            pinned_jump_id: RefCell::new(None),
            tombstone_banner,
            tombstone_room_id: RefCell::new(None),
            read_receipts: RefCell::new(HashMap::new()),
            split: split.clone(),
            inspector: inspector.clone(),
            stack,
            list_overlay: list_overlay.clone(),
            scroller: scroller.clone(),
            vadj: vadj.clone(),
            list_view: list_view.clone(),
            reveal: reveal.clone(),
            reveal_idle: RefCell::new(None),
            view_store,
            jump_button: jump_button.clone(),
            new_msg_revealer,
            new_msg_label,
            loading_spinner,
            hover_bar: hover_bar.clone(),
            hover_react_btn: RefCell::new(None),
            hover_quick: RefCell::new(Vec::new()),
            hover_row: RefCell::new(None),
            hover_msg: RefCell::new(None),
            row_hovered: Cell::new(false),
            pill_hovered: Cell::new(false),
            hover_hide_timer: RefCell::new(None),
            scheduled_box,
            composer: RefCell::new(None),
            chat: RefCell::new(None),
            all_messages: RefCell::new(Vec::new()),
            view_offset: Cell::new(0),
            bound_rows: RefCell::new(HashMap::new()),
            rows_by_msg_id: RefCell::new(HashMap::new()),
            animate_ids: RefCell::new(HashSet::new()),
            selected_ids: RefCell::new(HashSet::new()),
            first_unread_id: Cell::new(0),
            highlight_id: Cell::new(0),
            highlight_timer: RefCell::new(None),
            open_seq: Cell::new(0),
            loading_older: Cell::new(false),
            stick: Cell::new(true),
            unseen_below: Cell::new(0),
            last_value: Cell::new(0.0),
            last_upper: Cell::new(0.0),
            last_page_size: Cell::new(0.0),
            user_scroll_until: Cell::new(0),
            auto_until: Cell::new(0),
            layout_until: Cell::new(0),
            shift_cooldown_until: Cell::new(0),
            programmatic_scroll: Cell::new(false),
            unstick_timer: RefCell::new(None),
            settle_idle: RefCell::new(None),
            settle_timer: RefCell::new(None),
            prewarm_indices: RefCell::new(Vec::new()),
            prewarm_images: Cell::new(0),
            prewarm_idle: RefCell::new(None),
            search_timer: RefCell::new(None),
            search_seq: Cell::new(0),
            menu_msg: RefCell::new(None),
            menu_selection: RefCell::new(String::new()),
            resizing_split: Cell::new(false),
            last_banner_key: RefCell::new(None),
        });
        *inner.self_weak.borrow_mut() = Rc::downgrade(&inner);
        {
            let iw = Rc::downgrade(&inner);
            space_refresh.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade()
                    && let Some(ch) = i.chat.borrow().clone()
                {
                    i.refresh_space_children(&ch);
                }
            });
        }

        // Build composer wired to ConvInner
        let composer = Composer::new(
            Arc::clone(&ctx),
            ComposerCallbacks {
                mention_names: {
                    let iw = Rc::downgrade(&inner);
                    Rc::new(move || {
                        iw.upgrade()
                            .map(|i| i.mention_names().into_iter().collect())
                            .unwrap_or_default()
                    })
                },
                scroll_to_bottom: {
                    let iw = Rc::downgrade(&inner);
                    Rc::new(move || {
                        if let Some(i) = iw.upgrade() {
                            i.scroll_to_bottom(true);
                        }
                    })
                },
                scroll_pages: {
                    let iw = Rc::downgrade(&inner);
                    Rc::new(move |pages| {
                        if let Some(i) = iw.upgrade() {
                            let val = i.vadj.value() + pages * i.vadj.page_size() * 0.9;
                            let max_v = (i.vadj.upper() - i.vadj.page_size()).max(0.0);
                            i.vadj.set_value(val.clamp(0.0, max_v));
                        }
                    })
                },
                edit_last: {
                    let iw = Rc::downgrade(&inner);
                    Rc::new(move || {
                        if let Some(i) = iw.upgrade()
                            && let Some(m) = i.last_own_message()
                            && let Some(ref c) = *i.composer.borrow()
                        {
                            c.start_edit(&m);
                        }
                    })
                },
                close_chat: {
                    let iw = Rc::downgrade(&inner);
                    Rc::new(move || {
                        if let Some(i) = iw.upgrade() {
                            i.clear_view();
                        }
                    })
                },
            },
        );
        root.append(composer.widget());
        *inner.composer.borrow_mut() = Some(composer);
        {
            let iw = Rc::downgrade(&inner);
            inspector.set_on_mention(move |txt| {
                if let Some(i) = iw.upgrade()
                    && let Some(ref c) = *i.composer.borrow()
                {
                    c.insert_text(txt);
                }
            });
            let iw = Rc::downgrade(&inner);
            inspector.set_on_jump_to(move |ev_id| {
                if let Some(i) = iw.upgrade() {
                    if let Some(id_str) = ev_id.strip_prefix("#id:")
                        && let Ok(mid) = id_str.parse::<i64>()
                    {
                        i.on_jump_to(mid, "");
                    } else {
                        i.on_jump_to(0, ev_id);
                    }
                }
            });
            let iw = Rc::downgrade(&inner);
            inspector.set_on_pinned_changed(move || {
                if let Some(i) = iw.upgrade() {
                    i.refresh_pinned_bar();
                }
            });
            let iw = Rc::downgrade(&inner);
            pinned_jump_btn.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade()
                    && let Some(ref eid) = *i.pinned_jump_id.borrow()
                {
                    i.on_jump_to(0, eid);
                }
            });
            let iw = Rc::downgrade(&inner);
            pinned_all_btn.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.split.set_show_sidebar(true);
                    i.inspector.open_pinned();
                }
            });
            let iw = Rc::downgrade(&inner);
            tomb_go_btn.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.go_to_upgraded_room();
                }
            });
            // Jump-to-date calendar popover
            {
                let pop = gtk::Popover::new();
                let cal = gtk::Calendar::new();
                let apply_btn = gtk::Button::builder()
                    .label("Jump to Date")
                    .css_classes(["suggested-action"])
                    .margin_top(6)
                    .build();
                let bx = gtk::Box::builder()
                    .orientation(gtk::Orientation::Vertical)
                    .spacing(4)
                    .margin_start(6)
                    .margin_end(6)
                    .margin_top(6)
                    .margin_bottom(6)
                    .build();
                bx.append(&cal);
                bx.append(&apply_btn);
                pop.set_child(Some(&bx));
                jump_date_btn.set_popover(Some(&pop));

                let iw = Rc::downgrade(&inner);
                let pop_w = pop.downgrade();
                apply_btn.connect_clicked(move |_| {
                    if let Some(p) = pop_w.upgrade() {
                        p.popdown();
                    }
                    if let Some(i) = iw.upgrade() {
                        let dt = cal.date();
                        let ts_ms = (dt.to_unix().max(0) as u64) * 1000;
                        i.jump_to_timestamp(ts_ms);
                    }
                });
            }
        }

        // Setup factory
        {
            let iw = Rc::downgrade(&inner);
            factory.connect_setup(move |_, obj| {
                let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                item.set_activatable(false);
                item.set_selectable(false);
                item.set_focusable(false);
                if let Some(i) = iw.upgrade() {
                    let row = MessageRow::new(i.clone() as Rc<dyn RowHost>);
                    item.set_child(Some(row.widget()));
                    let key = item.as_ptr() as usize;
                    i.bound_rows.borrow_mut().insert(key, row);
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            factory.connect_bind(move |_, obj| {
                let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let Some(i) = iw.upgrade() else {
                    return;
                };
                let Some(msg_obj) = item.item().and_then(|o| o.downcast::<MessageObject>().ok())
                else {
                    return;
                };
                let key = item.as_ptr() as usize;
                let Some(row) = i.bound_rows.borrow().get(&key).cloned() else {
                    return;
                };
                let m = msg_obj.get();
                let pos = item.position();
                let prev = if pos != gtk::INVALID_LIST_POSITION {
                    let abs_pos = i.view_offset.get() + pos as usize;
                    if abs_pos > 0 {
                        i.all_messages.borrow().get(abs_pos - 1).cloned()
                    } else {
                        None
                    }
                } else {
                    i.previous(m.row.id)
                };
                row.bind(&m, prev.as_ref());
                i.rows_by_msg_id.borrow_mut().insert(m.row.id, row.clone());
                if i.animate_ids.borrow_mut().remove(&m.row.id) {
                    row.animate_in();
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            factory.connect_unbind(move |_, obj| {
                let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let Some(i) = iw.upgrade() else {
                    return;
                };
                let key = item.as_ptr() as usize;
                let row = i.bound_rows.borrow().get(&key).cloned();
                if let Some(row) = row {
                    if i.hover_row
                        .borrow()
                        .as_ref()
                        .is_some_and(|hr| Rc::ptr_eq(hr, &row))
                    {
                        i.hide_hover_bar();
                    }
                    if let Some(mid) = row.message_id() {
                        let mut map = i.rows_by_msg_id.borrow_mut();
                        if map.get(&mid).is_some_and(|r| Rc::ptr_eq(r, &row)) {
                            map.remove(&mid);
                        }
                    }
                    row.unbind();
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            factory.connect_teardown(move |_, obj| {
                let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                if let Some(i) = iw.upgrade() {
                    let key = item.as_ptr() as usize;
                    i.bound_rows.borrow_mut().remove(&key);
                }
                item.set_child(None::<&gtk::Widget>);
            });
        }

        // Scroll & kinetic wall listeners
        {
            let iw = Rc::downgrade(&inner);
            vadj.connect_value_changed(move |adj| {
                if let Some(i) = iw.upgrade() {
                    i.on_scrolled(adj);
                }
            });
            let iw = Rc::downgrade(&inner);
            vadj.connect_upper_notify(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.on_upper();
                }
            });
            let iw = Rc::downgrade(&inner);
            vadj.connect_page_size_notify(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.on_upper();
                }
            });
        }

        {
            let scroll_ctrl = gtk::EventControllerScroll::new(
                gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::KINETIC,
            );
            scroll_ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
            let iw = Rc::downgrade(&inner);
            scroll_ctrl.connect_scroll(move |_, _, dy| {
                if let Some(i) = iw.upgrade() {
                    if dy < 0.0 {
                        i.mark_user_scroll();
                        if i.vadj.value() <= 2.0 {
                            if i.vadj.upper() <= i.vadj.page_size() + 1.0 {
                                if !i.loading_older.get()
                                    && let Some(ref ch) = *i.chat.borrow()
                                    && i.ctx.core.chats.has_more_history(ch.row.id)
                                {
                                    i.load_older(true);
                                }
                            } else {
                                i.try_scroll_up_wall();
                            }
                        }
                    } else if dy > 0.0
                        && !i.at_tail()
                        && i.vadj.upper() > i.vadj.page_size()
                        && i.vadj.value() + i.vadj.page_size() >= i.vadj.upper() - 2.0
                        && glib::monotonic_time() > i.shift_cooldown_until.get()
                    {
                        i.shift_window_down();
                    }
                }
                glib::Propagation::Proceed
            });
            let iw2 = Rc::downgrade(&inner);
            scroll_ctrl.connect_decelerate(move |_, _, vy| {
                if vy < 0.0
                    && let Some(i) = iw2.upgrade()
                {
                    i.mark_user_scroll();
                }
            });
            scroller.add_controller(scroll_ctrl);
        }

        {
            let touch_drag = gtk::GestureDrag::new();
            touch_drag.set_touch_only(true);
            touch_drag.set_propagation_phase(gtk::PropagationPhase::Capture);
            let iw = Rc::downgrade(&inner);
            touch_drag.connect_drag_begin(move |_, _, _| {
                if let Some(i) = iw.upgrade() {
                    i.mark_user_scroll();
                }
            });
            scroller.add_controller(touch_drag);
        }

        // Hover bar motion & overlay positioning
        {
            let pill_motion = gtk::EventControllerMotion::new();
            let iw = Rc::downgrade(&inner);
            pill_motion.connect_enter(move |_, _, _| {
                if let Some(i) = iw.upgrade() {
                    i.on_pill_hover(true);
                }
            });
            let iw2 = Rc::downgrade(&inner);
            pill_motion.connect_leave(move |_| {
                if let Some(i) = iw2.upgrade() {
                    i.on_pill_hover(false);
                }
            });
            hover_bar.add_controller(pill_motion);

            let iw3 = Rc::downgrade(&inner);
            list_overlay.connect_get_child_position(move |_, widget| {
                let i = iw3.upgrade()?;
                if widget != i.hover_bar.upcast_ref::<gtk::Widget>() {
                    return None;
                }
                let hr = i.hover_row.borrow().clone()?;
                if !hr.row.is_mapped()
                    || hr.row.root().is_none()
                    || hr.row.root() != i.list_overlay.root()
                {
                    return None;
                }
                let pt = hr
                    .row
                    .compute_point(&i.list_overlay, &graphene::Point::zero())?;
                let (_, nat) = i.hover_bar.preferred_size();
                let w = nat.width().max(1);
                let h = nat.height().max(28);
                let ow = i.list_overlay.width().max(w);
                Some(gdk::Rectangle::new(
                    ((ow - w) / 2).max(4),
                    (pt.y().round() as i32 - h + 5).max(2),
                    w,
                    h,
                ))
            });
        }

        {
            let iw = Rc::downgrade(&inner);
            jump_button.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.scroll_to_bottom(true);
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            new_msg_button.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.set_new_msg_pill(0);
                    i.scroll_to_bottom(true);
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            reveal.connect_child_revealed_notify(move |r| {
                if r.is_child_revealed()
                    && let Some(i) = iw.upgrade()
                    && i.stick.get()
                    && !i.at_bottom()
                {
                    i.settle_bottom();
                }
            });
        }

        // Header actions
        {
            let iw = Rc::downgrade(&inner);
            title_button.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade()
                    && let Some(ref c) = *i.chat.borrow()
                {
                    i.ctx.open_details(c.row.id);
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            call_button.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade()
                    && let Some(ref c) = *i.chat.borrow()
                {
                    i.ctx.start_call(c.row.id, false);
                }
            });
            let iw2 = Rc::downgrade(&inner);
            video_call_button.connect_clicked(move |_| {
                if let Some(i) = iw2.upgrade()
                    && let Some(ref c) = *i.chat.borrow()
                {
                    i.ctx.start_call(c.row.id, true);
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            enc_popover.connect_show(move |_| {
                if let Some(i) = iw.upgrade() {
                    i.fill_encryption_popover();
                }
            });
        }
        {
            let iw = Rc::downgrade(&inner);
            members_button.connect_toggled(move |b| {
                if let Some(i) = iw.upgrade() {
                    let active = b.is_active();
                    if i.split.shows_sidebar() != active {
                        i.split.set_show_sidebar(active);
                    }
                    if !i.resizing_split.get()
                        && !i.ctx.is_narrow()
                        && i.chat.borrow().as_ref().is_some_and(|c| c.is_group())
                    {
                        let _ = i
                            .ctx
                            .core
                            .settings
                            .set("ui.members_panel", serde_json::json!(active));
                    }
                }
            });
            let iw2 = Rc::downgrade(&inner);
            split.connect_show_sidebar_notify(move |s| {
                if let Some(i) = iw2.upgrade() {
                    i.members_button.set_active(s.shows_sidebar());
                }
            });
        }

        // Search signals
        {
            let iw = Rc::downgrade(&inner);
            search_entry.connect_search_changed(move |entry| {
                if let Some(i) = iw.upgrade() {
                    i.on_search_changed(entry.text().as_str());
                }
            });
            let iw2 = Rc::downgrade(&inner);
            search_entry.connect_activate(move |_| {
                if let Some(i) = iw2.upgrade() {
                    i.run_search_now();
                }
            });
            let sb = search_button.clone();
            search_entry.connect_stop_search(move |_| sb.set_active(false));
            let iw3 = Rc::downgrade(&inner);
            search_bar.connect_search_mode_enabled_notify(move |bar| {
                if let Some(i) = iw3.upgrade()
                    && !bar.is_search_mode()
                {
                    i.on_search_closed();
                }
            });
            let iw4 = Rc::downgrade(&inner);
            results_list.connect_row_activated(move |_, row| {
                if let Some(i) = iw4.upgrade() {
                    let mid_str = row.widget_name();
                    if let Ok(mid) = mid_str.parse::<i64>()
                        && mid > 0
                    {
                        i.stack.set_visible_child_name("messages");
                        i.on_jump_to(mid, "");
                    }
                }
            });
        }

        // Drag-and-drop file/image target
        {
            let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
            let iw = Rc::downgrade(&inner);
            drop.connect_drop(move |_, val, _, _| {
                let Some(i) = iw.upgrade() else {
                    return false;
                };
                if i.chat.borrow().is_none() {
                    return false;
                }
                if let Ok(fl) = val.get::<gdk::FileList>() {
                    let paths: Vec<PathBuf> = fl.files().into_iter().filter_map(|f| f.path()).collect();
                    if !paths.is_empty()
                        && let Some(ref c) = *i.composer.borrow()
                    {
                        c.stage_files(paths);
                        return true;
                    }
                }
                false
            });
            root.add_controller(drop);
        }

        // Action groups (`msg.*`, `chat.*`)
        inner.build_actions();
        inner.apply_layout_css();

        Self { inner }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.inner.root
    }

    pub fn open_chat(&self, chat_id: i64, center_msg_id: Option<i64>) {
        self.inner.open_chat(chat_id, center_msg_id);
    }

    pub fn current_chat_id(&self) -> Option<i64> {
        self.inner.chat.borrow().as_ref().map(|c| c.row.id)
    }

    pub fn is_at_bottom(&self) -> bool {
        self.inner.stick.get() || self.inner.at_bottom()
    }

    pub fn on_core_event(&self, ev: &CoreEvent) {
        self.inner.on_core_event(ev);
    }

    pub fn refresh_style(&self) {
        self.inner.refresh_style();
    }

    pub fn show_search(&self) {
        self.inner.search_button.set_active(true);
        self.inner.search_entry.grab_focus();
    }

    pub fn clear(&self) {
        self.inner.clear_view();
    }

    pub fn reply_last(&self) {
        let msgs = self.inner.all_messages.borrow();
        if let Some(m) = msgs.iter().rev().find(|m| {
            m.row.direction == 0
                && m.row.retracted == 0
                && matches!(m.row.kind.as_str(), "text" | "me" | "file")
        }) && let Some(ref c) = *self.inner.composer.borrow()
        {
            c.start_reply(m);
        }
    }

    pub fn focus_composer(&self) {
        if let Some(ref c) = *self.inner.composer.borrow() {
            c.grab_focus();
        }
    }

    pub fn set_narrow(&self, narrow: bool) {
        let is_group = self
            .inner
            .chat
            .borrow()
            .as_ref()
            .is_some_and(|c| c.is_group());
        self.inner.resizing_split.set(true);
        self.inner.split.set_collapsed(narrow);
        let want_sidebar =
            !narrow && is_group && self.inner.ctx.core.settings.get_bool("ui.members_panel");
        self.inner.split.set_show_sidebar(want_sidebar);
        self.inner.resizing_split.set(false);
        self.inner.search_button.set_visible(!narrow);
        self.inner.invite_button.set_visible(is_group && !narrow);
    }
}

impl ConvInner {
    fn window_size(&self) -> usize {
        if self.ctx.core.settings.get_str("appearance.layout") == "compact" {
            VIEW_WINDOW_COMPACT
        } else {
            VIEW_WINDOW
        }
    }

    fn window_step(&self) -> usize {
        (self.window_size() / 2).max(1)
    }

    fn apply_layout_css(&self) {
        for cls in ["bubbles", "cozy", "compact"] {
            self.list_view.remove_css_class(cls);
        }
        let layout = self.ctx.core.settings.get_str("appearance.layout");
        let cls = match layout.as_str() {
            "cozy" => "cozy",
            "compact" => "compact",
            _ => "bubbles",
        };
        self.list_view.add_css_class(cls);
    }

    fn refresh_style(self: &Rc<Self>) {
        self.apply_layout_css();
        if let Some(ref c) = *self.composer.borrow() {
            c.refresh_toolbar();
        }
        let rows: Vec<(Rc<MessageRow>, MessageView)> = self
            .rows_by_msg_id
            .borrow()
            .values()
            .filter_map(|r| r.message().map(|m| (Rc::clone(r), m)))
            .collect();
        for (r, m) in rows {
            let prev = self.previous(m.row.id);
            r.force_rebuild(&m, prev.as_ref());
        }
    }

    fn last_own_message(&self) -> Option<MessageView> {
        let msgs = self.all_messages.borrow();
        msgs.iter()
            .rev()
            .find(|m| {
                m.row.direction == 1
                    && m.row.retracted == 0
                    && matches!(m.row.kind.as_str(), "text" | "me")
                    && !m.row.body.is_empty()
            })
            .cloned()
    }

    fn build_actions(self: &Rc<Self>) {
        let msg_group = gio::SimpleActionGroup::new();

        macro_rules! add_msg_act {
            ($name:expr, $cb:expr) => {{
                let act = gio::SimpleAction::new($name, None);
                let iw = Rc::downgrade(self);
                act.connect_activate(move |_, _| {
                    if let Some(i) = iw.upgrade()
                        && let Some(m) = i.menu_msg.borrow().clone()
                    {
                        $cb(&i, &m);
                    }
                });
                msg_group.add_action(&act);
            }};
        }

        add_msg_act!("reply", |i: &Rc<ConvInner>, m: &MessageView| {
            if let Some(ref c) = *i.composer.borrow() {
                c.start_reply(m);
            }
        });
        add_msg_act!("reply-thread", |i: &Rc<ConvInner>, m: &MessageView| {
            if let Some(ref c) = *i.composer.borrow() {
                c.start_thread(m);
            }
        });
        add_msg_act!("copy", |i: &Rc<ConvInner>, m: &MessageView| {
            let sel = i.menu_selection.borrow().clone();
            let text = if sel.is_empty() { &m.row.body } else { &sel };
            widgets::copy_text(&i.root, Some(&i.ctx), text, None);
        });
        add_msg_act!("copy-message", |i: &Rc<ConvInner>, m: &MessageView| {
            widgets::copy_text(&i.root, Some(&i.ctx), &m.row.body, None);
        });
        add_msg_act!("quote", |i: &Rc<ConvInner>, m: &MessageView| {
            if let Some(ref c) = *i.composer.borrow() {
                c.quote(m);
            }
        });
        add_msg_act!("edit", |i: &Rc<ConvInner>, m: &MessageView| {
            if let Some(ref c) = *i.composer.borrow() {
                c.start_edit(m);
            }
        });
        add_msg_act!("delete-me", |i: &Rc<ConvInner>, m: &MessageView| {
            if let Some(ref ch) = *i.chat.borrow() {
                let ctx = Arc::clone(&i.ctx);
                let cid = ch.row.id;
                let mid = m.row.id;
                let core = Arc::clone(&ctx.core);
                ctx.spawn_bg_res(
                    async move { core.chats.delete_for_me(cid, mid).await },
                    |_| {},
                );
            }
        });
        add_msg_act!("delete-all", |i: &Rc<ConvInner>, m: &MessageView| {
            i.delete_for_all(m);
        });
        add_msg_act!("moderate", |i: &Rc<ConvInner>, m: &MessageView| {
            i.moderate_message(m);
        });
        add_msg_act!("forward", |i: &Rc<ConvInner>, m: &MessageView| {
            i.forward_message_dialog(m);
        });
        add_msg_act!("details", |i: &Rc<ConvInner>, m: &MessageView| {
            i.show_message_details_dialog(m);
        });
        add_msg_act!("select", |i: &Rc<ConvInner>, m: &MessageView| {
            {
                let mut sel = i.selected_ids.borrow_mut();
                if !sel.remove(&m.row.id) {
                    sel.insert(m.row.id);
                }
            }
            if let Some(row) = i.rows_by_msg_id.borrow().get(&m.row.id).cloned() {
                row.update_selection();
            }
        });
        add_msg_act!("copy-link", |i: &Rc<ConvInner>, m: &MessageView| {
            if let Some(ref ch) = *i.chat.borrow()
                && let Some(ref sid) = m.row.stanza_id
            {
                let is_matrix = i
                    .ctx
                    .core
                    .accounts
                    .get(ch.row.account_id)
                    .is_some_and(|a| a.row.protocol == Protocol::Matrix);
                let uri = if is_matrix {
                    format!("https://matrix.to/#/{}/{}", ch.row.jid, sid)
                } else {
                    format!("xmpp:{}?join;id={sid}", ch.row.jid)
                };
                widgets::copy_text(&i.root, Some(&i.ctx), &uri, Some("Link copied"));
            }
        });
        add_msg_act!("toggle-pin", |i: &Rc<ConvInner>, m: &MessageView| {
            i.toggle_pin_message(&m);
        });
        add_msg_act!("view-source", |i: &Rc<ConvInner>, m: &MessageView| {
            i.show_event_source_dialog(&m);
        });
        add_msg_act!("report", |i: &Rc<ConvInner>, m: &MessageView| {
            i.show_report_message_dialog(&m);
        });

        for (name, is_save) in [("save-attachment", true), ("open-attachment", false)] {
            let act = gio::SimpleAction::new(name, Some(&glib::VariantType::new("i").unwrap()));
            let iw = Rc::downgrade(self);
            act.connect_activate(move |_, param| {
                if let Some(i) = iw.upgrade()
                    && let Some(idx) = param.and_then(|v| v.get::<i32>())
                    && let Some(m) = i.menu_msg.borrow().clone()
                    && idx >= 0
                    && let Some(att) = m.attachments.get(idx as usize)
                {
                    if is_save {
                        i.on_save_attachment(&m, att);
                    } else {
                        i.on_open_attachment(&m, att);
                    }
                }
            });
            msg_group.add_action(&act);
        }
        self.root.insert_action_group("msg", Some(&msg_group));

        let chat_group = gio::SimpleActionGroup::new();
        macro_rules! add_chat_act {
            ($name:expr, $cb:expr) => {{
                let act = gio::SimpleAction::new($name, None);
                let iw = Rc::downgrade(self);
                act.connect_activate(move |_, _| {
                    if let Some(i) = iw.upgrade()
                        && let Some(ch) = i.chat.borrow().clone()
                    {
                        $cb(&i, ch);
                    }
                });
                chat_group.add_action(&act);
            }};
        }

        add_chat_act!("details", |i: &Rc<ConvInner>, ch: ChatRuntime| {
            i.ctx.open_details(ch.row.id);
        });
        add_chat_act!("devtools", |i: &Rc<ConvInner>, ch: ChatRuntime| {
            crate::devtools::show_devtools_dialog(Arc::clone(&i.ctx), ch.row.id);
        });
        add_chat_act!("devices", |i: &Rc<ConvInner>, ch: ChatRuntime| {
            i.ctx.open_trust(ch.row.account_id, &ch.row.jid);
        });
        add_chat_act!("search", |i: &Rc<ConvInner>, _| {
            i.search_button.set_active(true);
            i.search_entry.grab_focus();
        });
        add_chat_act!("resync", |i: &Rc<ConvInner>, _| {
            i.resync_history();
        });
        add_chat_act!("pin", |i: &Rc<ConvInner>, ch: ChatRuntime| {
            let ctx = Arc::clone(&i.ctx);
            let cid = ch.row.id;
            let next = !ch.row.pinned;
            let core = Arc::clone(&ctx.core);
            ctx.spawn_bg_res(
                async move { core.chats.set_pinned(cid, next).await },
                |_| {},
            );
        });
        add_chat_act!("archive", |i: &Rc<ConvInner>, ch: ChatRuntime| {
            let ctx = Arc::clone(&i.ctx);
            let cid = ch.row.id;
            let next = !ch.row.archived;
            let core = Arc::clone(&ctx.core);
            ctx.spawn_bg_res(
                async move { core.chats.set_archived(cid, next).await },
                |_| {},
            );
        });
        add_chat_act!("mute", |i: &Rc<ConvInner>, ch: ChatRuntime| i.mute_chat(ch.row.id, -1));
        add_chat_act!("mute-hour", |i: &Rc<ConvInner>, ch: ChatRuntime| {
            i.mute_chat(ch.row.id, 3600)
        });
        add_chat_act!("mute-day", |i: &Rc<ConvInner>, ch: ChatRuntime| {
            i.mute_chat(ch.row.id, 86400)
        });
        add_chat_act!("unmute", |i: &Rc<ConvInner>, ch: ChatRuntime| i.mute_chat(ch.row.id, 0));
        add_chat_act!("clear", |i: &Rc<ConvInner>, ch: ChatRuntime| i.clear_history(&ch));
        add_chat_act!("close", |i: &Rc<ConvInner>, ch: ChatRuntime| {
            let ctx = Arc::clone(&i.ctx);
            let cid = ch.row.id;
            let core = Arc::clone(&ctx.core);
            ctx.spawn_bg_res(async move { core.chats.close(cid).await }, |_| {});
            i.clear_view();
        });
        add_chat_act!("leave", |i: &Rc<ConvInner>, ch: ChatRuntime| i.leave_group(&ch));
        add_chat_act!("invite", |i: &Rc<ConvInner>, ch: ChatRuntime| i.invite_dialog(&ch));
        add_chat_act!("rejoin", |i: &Rc<ConvInner>, ch: ChatRuntime| i.rejoin_group(&ch));

        self.root.insert_action_group("chat", Some(&chat_group));
    }

    // ------------------------------------------------------------------ open & clear

    fn clear_view(self: &Rc<Self>) {
        self.hide_hover_bar();
        if let Some(ref ch) = *self.chat.borrow()
            && let Some(ref comp) = *self.composer.borrow()
        {
            comp.save_draft();
            let _ = ch;
        }
        self.open_seq.set(self.open_seq.get().wrapping_add(1));
        self.cancel_timers();
        *self.chat.borrow_mut() = None;
        self.all_messages.borrow_mut().clear();
        self.view_store.remove_all();
        self.view_offset.set(0);
        self.rows_by_msg_id.borrow_mut().clear();
        self.animate_ids.borrow_mut().clear();
        self.selected_ids.borrow_mut().clear();
        self.first_unread_id.set(0);
        self.highlight_id.set(0);
        *self.last_banner_key.borrow_mut() = None;
        self.ctx.core.set_viewing(None);
        if let Some(ref comp) = *self.composer.borrow() {
            comp.set_chat(None);
        }
        self.refresh_scheduled();
        self.typing_banner.set_reveal_child(false);
        self.banner.set_reveal_child(false);
        self.pinned_bar.set_reveal_child(false);
        *self.pinned_jump_id.borrow_mut() = None;
        self.tombstone_banner.set_reveal_child(false);
        *self.tombstone_room_id.borrow_mut() = None;
        self.read_receipts.borrow_mut().clear();
        self.server_search_btn.set_visible(false);
        self.jump_date_btn.set_visible(false);
        *self.last_banner_key.borrow_mut() = None;
        self.call_button.set_visible(false);
        self.video_call_button.set_visible(false);
        self.members_button.set_visible(false);
        self.invite_button.set_visible(false);
        self.split.set_show_sidebar(false);
        self.inspector.set_chat(None);
    }

    fn cancel_timers(&self) {
        if let Some(id) = self.unstick_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.settle_idle.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.settle_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.prewarm_idle.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        self.prewarm_indices.borrow_mut().clear();
        if let Some(id) = self.highlight_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.search_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.reveal_idle.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
    }

    fn chat_animations_enabled(&self) -> bool {
        if !self.ctx.core.settings.get_bool("appearance.chat_animations") {
            return false;
        }
        gtk::Settings::default().is_none_or(|s| s.is_gtk_enable_animations())
    }

    fn prepare_animate_in(&self) {
        self.reveal.set_reveal_child(true);
        if !self.chat_animations_enabled() {
            self.stack.set_opacity(1.0);
            return;
        }
        // Fade via opacity instead of collapsing `GtkRevealer` to `reveal_child(false)`,
        // which allocates `list_view` at width=0 and triggers negative-width GTK warnings.
        self.stack.set_opacity(0.0);
    }

    fn animate_chat_in(self: &Rc<Self>, seq: u64) {
        if let Some(id) = self.reveal_idle.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        self.reveal.set_reveal_child(true);
        if !self.chat_animations_enabled() {
            self.stack.set_opacity(1.0);
            return;
        }
        let iw = Rc::downgrade(self);
        let id = glib::idle_add_local_once(move || {
            if let Some(i) = iw.upgrade() {
                *i.reveal_idle.borrow_mut() = None;
                if i.open_seq.get() == seq {
                    let target = adw::PropertyAnimationTarget::new(&i.stack, "opacity");
                    let anim = adw::TimedAnimation::new(&i.stack, i.stack.opacity(), 1.0, 120, target);
                    anim.play();
                }
            }
        });
        *self.reveal_idle.borrow_mut() = Some(id);
    }

    fn open_chat(self: &Rc<Self>, chat_id: i64, center_msg_id: Option<i64>) {
        if self.chat.borrow().as_ref().is_some_and(|c| c.row.id == chat_id) && center_msg_id.is_none()
        {
            return;
        }
        let Some(chat) = self.ctx.core.chats.get(chat_id) else {
            tracing::debug!(chat_id, "open_chat: chat not found");
            return;
        };
        tracing::info!(
            chat_id = chat.row.id,
            account_id = chat.row.account_id,
            jid = %chat.row.jid,
            name = %chat.row.name,
            joined = chat.joined,
            is_group = chat.is_group(),
            "open_chat"
        );

        self.hide_hover_bar();
        if let Some(ref comp) = *self.composer.borrow() {
            comp.save_draft();
        }
        self.cancel_timers();
        let seq = self.open_seq.get().wrapping_add(1);
        self.open_seq.set(seq);

        *self.chat.borrow_mut() = Some(chat.clone());
        self.all_messages.borrow_mut().clear();
        self.view_store.remove_all();
        self.view_offset.set(0);
        self.rows_by_msg_id.borrow_mut().clear();
        self.animate_ids.borrow_mut().clear();
        self.selected_ids.borrow_mut().clear();
        self.first_unread_id.set(0);
        self.highlight_id.set(0);
        *self.last_banner_key.borrow_mut() = None;
        self.last_value.set(0.0);
        self.auto_until.set(0);
        self.layout_until.set(0);
        self.shift_cooldown_until.set(0);
        self.set_new_msg_pill(0);
        self.ctx.core.chats.reset_remote_exhausted(chat_id);

        self.update_header();
        self.update_banner();
        self.update_menu();
        self.update_call_buttons();
        self.update_typing_banner();
        self.inspector.set_chat(Some(chat.clone()));

        let is_matrix = self
            .ctx
            .core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix);
        let is_group = chat.is_group();
        self.members_button.set_visible(is_group || is_matrix);
        self.server_search_btn.set_visible(is_matrix);
        self.jump_date_btn.set_visible(is_matrix);
        self.invite_button
            .set_visible(is_group && !self.ctx.is_narrow());
        self.resizing_split.set(true);
        self.split.set_show_sidebar(
            (is_group || is_matrix)
                && self.ctx.core.settings.get_bool("ui.members_panel")
                && !self.ctx.is_narrow(),
        );
        self.resizing_split.set(false);

        if let Some(ref comp) = *self.composer.borrow() {
            comp.set_chat(Some(chat.clone()));
        }
        self.refresh_pinned_bar();
        self.refresh_tombstone_banner();
        self.refresh_read_receipts();
        self.refresh_scheduled();
        self.search_button.set_active(false);
        self.prepare_animate_in();
        let is_space = is_matrix_space(&self.ctx.core, &chat);
        if is_space {
            self.stack.set_visible_child_name("space");
            self.refresh_space_children(&chat);
        } else {
            self.stack.set_visible_child_name("messages");
        }

        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let iw = Rc::downgrade(self);
        let limit = self.window_size().max(80);
        ctx.spawn_bg(
            async move {
                let cached = core.chats.cached_messages(chat_id);
                if cached.is_empty() || !core.chats.has_loaded_page(chat_id) {
                    core.chats.load_page(chat_id, limit).await.unwrap_or_default()
                } else {
                    cached
                }
            },
            move |views| {
                let Some(i) = iw.upgrade() else {
                    return;
                };
                if i.open_seq.get() != seq {
                    return;
                }
                let views_empty = views.is_empty();
                i.finish_open_chat(chat.clone(), views, center_msg_id);
                i.animate_chat_in(seq);

                if i.ctx
                    .core
                    .accounts
                    .get(chat.row.account_id)
                    .is_some_and(|a| a.row.protocol == Protocol::Matrix)
                {
                    let raw_name = chat.row.name.is_empty()
                        || chat.row.name.starts_with('!')
                        || chat.row.name == chat.row.jid;
                    let missing_dm_avatar = !chat.is_group() && chat.avatar.is_empty();
                    if raw_name || !chat.joined || views_empty || missing_dm_avatar {
                        i.trigger_matrix_hydration(
                            chat.row.id,
                            chat.row.account_id,
                            chat.row.jid.clone(),
                            seq,
                        );
                    }
                }
            },
        );
    }

    fn trigger_matrix_hydration(
        self: &Rc<Self>,
        chat_id: i64,
        account_id: i64,
        room_id: String,
        seq: u64,
    ) {
        let Some(mx) = self
            .ctx
            .core
            .backends
            .get_matrix(account_id)
            .filter(|m| m.online())
        else {
            tracing::debug!(chat_id, account_id, room_id = %room_id, "trigger_matrix_hydration skipped (offline)");
            return;
        };
        tracing::debug!(chat_id, account_id, room_id = %room_id, seq, "trigger_matrix_hydration starting");
        let core = Arc::clone(&self.ctx.core);
        let iw = Rc::downgrade(self);
        let limit = self.window_size().max(80);
        self.ctx.spawn_bg(
            async move {
                let _ = mx.hydrate_room(&room_id).await;
                let fresh_chat = core.chats.get(chat_id);
                let cached = core.chats.cached_messages(chat_id);
                let msgs = if cached.is_empty() {
                    core.chats.load_page(chat_id, limit).await.unwrap_or_default()
                } else {
                    cached
                };
                (fresh_chat, msgs)
            },
            move |(fresh_chat, msgs)| {
                let Some(i) = iw.upgrade() else {
                    return;
                };
                if i.open_seq.get() != seq {
                    return;
                }
                tracing::debug!(chat_id, msg_count = msgs.len(), "trigger_matrix_hydration finished");
                if let Some(fresh) = fresh_chat {
                    let was_space = i
                        .chat
                        .borrow()
                        .as_ref()
                        .is_some_and(|c| is_matrix_space(&i.ctx.core, c));
                    *i.chat.borrow_mut() = Some(fresh.clone());
                    i.update_header();
                    i.update_banner();
                    i.update_menu();
                    i.inspector.refresh();
                    if is_matrix_space(&i.ctx.core, &fresh) && !was_space {
                        i.stack.set_visible_child_name("space");
                        i.refresh_space_children(&fresh);
                    }
                }
                if i.all_messages.borrow().is_empty() && !msgs.is_empty() {
                    *i.all_messages.borrow_mut() = msgs;
                    i.reset_view_window(true, None);
                    i.update_empty();
                    i.scroll_to_bottom(true);
                }
            },
        );
    }

    fn refresh_space_children(self: &Rc<Self>, chat: &ChatRuntime) {
        while let Some(ch) = self.space_list.first_child() {
            self.space_list.remove(&ch);
        }
        let subtitle = if chat.subject.trim().is_empty() {
            "Browse and join rooms in this Matrix Space.".to_string()
        } else {
            chat.subject.trim().to_string()
        };
        self.space_subtitle.set_text(&subtitle);
        self.space_spinner.set_visible(true);

        let seq = self.open_seq.get();
        let aid = chat.row.account_id;
        let space_id = chat.row.jid.clone();
        let core = Arc::clone(&self.ctx.core);
        let iw = Rc::downgrade(self);
        self.ctx.spawn_bg(
            async move {
                let mut children: Vec<ward_matrix::types::SpaceChildInfo> = Vec::new();
                if let Some(mx) = core.backends.get_matrix(aid).filter(|m| m.online())
                    && let Ok(list) = mx.get_space_children(&space_id).await
                {
                    children = list;
                }
                if children.is_empty() {
                    let sp_id = space_id.clone();
                    if let Ok(rows) = core
                        .db
                        .run(move |db| db.list_matrix_space_children(aid, &sp_id))
                        .await
                    {
                        for r in rows {
                            if r.child_room_id != space_id {
                                children.push(ward_matrix::types::SpaceChildInfo {
                                    room_id: r.child_room_id,
                                    via: Vec::new(),
                                    order: Some(r.order_key),
                                    suggested: r.suggested,
                                    room_type: None,
                                    name: None,
                                    topic: None,
                                    num_joined_members: 0,
                                    children_state: Vec::new(),
                                });
                            }
                        }
                    }
                }
                let chats = core.chats.list();
                children
                    .into_iter()
                    .filter(|c| c.room_id != space_id)
                    .map(|c| {
                        let existing = chats.iter().find(|ch| {
                            ch.row.account_id == aid && ch.row.jid == c.room_id && ch.joined
                        });
                        let existing_id = existing.map(|ch| ch.row.id);
                        (c, existing_id)
                    })
                    .collect::<Vec<_>>()
            },
            move |items| {
                let Some(i) = iw.upgrade() else {
                    return;
                };
                if i.open_seq.get() != seq {
                    return;
                }
                i.space_spinner.set_visible(false);
                while let Some(ch) = i.space_list.first_child() {
                    i.space_list.remove(&ch);
                }
                if items.is_empty() {
                    let row = adw::ActionRow::builder()
                        .title("No child rooms found")
                        .subtitle("This Space has no listed rooms yet.")
                        .build();
                    i.space_list.append(&row);
                    return;
                }
                for (info, existing_id) in items {
                    let raw_title = info
                        .name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&info.room_id);
                    let mut sub_parts = Vec::new();
                    if info.room_type.as_deref() == Some("m.space") {
                        sub_parts.push("Space".to_string());
                    }
                    if info.num_joined_members > 0 {
                        sub_parts.push(format!("{} members", info.num_joined_members));
                    }
                    if let Some(ref topic) = info.topic
                        && !topic.trim().is_empty()
                    {
                        sub_parts.push(topic.trim().to_string());
                    }
                    let sub_text = sub_parts.join(" · ");
                    let row = adw::ActionRow::builder()
                        .title(widgets::escape(raw_title))
                        .subtitle(widgets::escape(&sub_text))
                        .build();
                    if let Some(cid) = existing_id {
                        let btn = gtk::Button::builder()
                            .label("Open")
                            .valign(gtk::Align::Center)
                            .build();
                        let ctx = Arc::clone(&i.ctx);
                        btn.connect_clicked(move |_| {
                            ctx.open_chat(cid, None);
                        });
                        row.add_suffix(&btn);
                    } else {
                        let btn = gtk::Button::builder()
                            .label("Join")
                            .css_classes(["suggested-action"])
                            .valign(gtk::Align::Center)
                            .build();
                        let ctx = Arc::clone(&i.ctx);
                        let rid = info.room_id.clone();
                        let via = if info.via.is_empty() {
                            via_from_room(&rid)
                        } else {
                            info.via.clone()
                        };
                        btn.connect_clicked(move |b| {
                            let Some(mx) = ctx
                                .core
                                .backends
                                .get_matrix(aid)
                                .filter(|m| m.online())
                            else {
                                ctx.toast("Not connected");
                                return;
                            };
                            b.set_sensitive(false);
                            let b_c = b.clone();
                            let ctx_c = Arc::clone(&ctx);
                            let rid_c = rid.clone();
                            let via_c = via.clone();
                            ctx.spawn_bg(
                                async move { mx.join_room_with_via(&rid_c, &via_c).await },
                                move |res| {
                                    b_c.set_sensitive(true);
                                    match res {
                                        Ok((_, joined_chat)) => {
                                            ctx_c.open_chat(joined_chat.row.id, None);
                                        }
                                        Err(e) => ctx_c.toast(&e.to_string()),
                                    }
                                },
                            );
                        });
                        row.add_suffix(&btn);
                    }
                    i.space_list.append(&row);
                }
            },
        );
    }

    fn finish_open_chat(
        self: &Rc<Self>,
        chat: ChatRuntime,
        views: Vec<MessageView>,
        center_msg_id: Option<i64>,
    ) {
        let mut unread_idx: Option<usize> = None;
        if chat.row.unread > 0 && !views.is_empty() {
            let last_read = chat.row.last_read_id;
            for (idx, m) in views.iter().enumerate() {
                if m.row.id > last_read && m.row.direction == 0 && m.row.kind != "status" {
                    self.first_unread_id.set(m.row.id);
                    unread_idx = Some(idx);
                    break;
                }
            }
        }

        let center_idx = center_msg_id
            .and_then(|cid| views.iter().position(|m| m.row.id == cid))
            .or(unread_idx);

        *self.all_messages.borrow_mut() = views;
        self.reset_view_window(center_idx.is_none(), center_idx);
        self.update_empty();

        if let Some(cidx) = center_idx {
            self.stick.set(false);
            let rel = cidx.saturating_sub(self.view_offset.get()) as u32;
            self.list_view
                .scroll_to(rel, gtk::ListScrollFlags::NONE, None);
            if let Some(target_id) = center_msg_id {
                self.highlight_msg(target_id);
            }
        } else {
            self.stick.set(true);
            self.scroll_to_bottom(true);
        }

        self.ctx.core.set_viewing(Some(chat.row.id));
        if chat.row.unread > 0 && self.ctx.core.window_focused() && self.stick.get() {
            let ctx = Arc::clone(&self.ctx);
            let core = Arc::clone(&ctx.core);
            let cid = chat.row.id;
            ctx.spawn_detached(async move {
                let _ = core.messaging.mark_read(cid).await;
            });
        }

        // If fewer than 30 messages loaded and server/local history may have more, load older.
        if self.all_messages.borrow().len() < 30
            && self.ctx.core.chats.has_more_history(chat.row.id)
        {
            self.load_older(false);
        }
    }

    // ------------------------------------------------------------------ sliding window & prewarm

    fn at_tail(&self) -> bool {
        let total = self.all_messages.borrow().len();
        self.view_offset.get() + self.view_store.n_items() as usize >= total
    }

    fn reset_view_window(self: &Rc<Self>, at_end: bool, center: Option<usize>) {
        let msgs = self.all_messages.borrow();
        let n = msgs.len();
        let cap = self.window_size();
        let (start, end) = if n <= cap {
            (0, n)
        } else if at_end || center.is_none() {
            (n - cap, n)
        } else {
            let c = center.unwrap();
            let s = c.saturating_sub(cap / 2).min(n - cap);
            (s, s + cap)
        };
        self.view_offset.set(start);
        let objs: Vec<MessageObject> = msgs[start..end].iter().cloned().map(MessageObject::new).collect();
        drop(msgs);
        self.view_store.splice(0, self.view_store.n_items(), &objs);
        self.schedule_prewarm(false);
    }

    fn cancel_kinetic(&self) {
        if self.scroller.is_kinetic_scrolling() {
            self.scroller.set_kinetic_scrolling(false);
            self.scroller.set_kinetic_scrolling(true);
        }
    }

    fn shift_window_up(self: &Rc<Self>) -> bool {
        let offset = self.view_offset.get();
        if offset == 0 {
            return false;
        }
        self.cancel_kinetic();
        let win_size = self.window_size();
        let take = self.window_step().min(offset);
        let new_offset = offset - take;
        let cur_len = self.view_store.n_items() as usize;
        let drop_cnt = (cur_len + take).saturating_sub(win_size);
        if drop_cnt > 0 {
            self.view_store
                .splice((cur_len - drop_cnt) as u32, drop_cnt as u32, &[] as &[MessageObject]);
        }
        self.view_offset.set(new_offset);
        let items: Vec<MessageObject> = {
            let msgs = self.all_messages.borrow();
            msgs[new_offset..new_offset + take]
                .iter()
                .cloned()
                .map(MessageObject::new)
                .collect()
        };
        self.view_store.splice(0, 0, &items);
        self.shift_cooldown_until.set(glib::monotonic_time() + 200_000);
        self.schedule_prewarm(true);
        true
    }

    fn shift_window_down(self: &Rc<Self>) -> bool {
        let total = self.all_messages.borrow().len();
        let cur_len = self.view_store.n_items() as usize;
        let cur_end = self.view_offset.get() + cur_len;
        if cur_end >= total {
            return false;
        }
        let win_size = self.window_size();
        let take = self.window_step().min(total - cur_end);
        if take == 0 {
            return false;
        }
        self.cancel_kinetic();
        let drop_cnt = (cur_len + take).saturating_sub(win_size);
        if drop_cnt > 0 {
            self.view_offset.set(self.view_offset.get() + drop_cnt);
            self.view_store
                .splice(0, drop_cnt as u32, &[] as &[MessageObject]);
        }
        let items: Vec<MessageObject> = {
            let msgs = self.all_messages.borrow();
            msgs[cur_end..cur_end + take]
                .iter()
                .cloned()
                .map(MessageObject::new)
                .collect()
        };
        self.view_store
            .splice(self.view_store.n_items(), 0, &items);
        self.shift_cooldown_until.set(glib::monotonic_time() + 200_000);
        self.schedule_prewarm(false);
        true
    }

    fn try_scroll_up_wall(self: &Rc<Self>) {
        let now = glib::monotonic_time();
        if self.stick.get()
            || now <= self.auto_until.get()
            || now <= self.shift_cooldown_until.get()
        {
            return;
        }
        if !self.shift_window_up()
            && !self.loading_older.get()
            && let Some(ref ch) = *self.chat.borrow()
            && self.ctx.core.chats.has_more_history(ch.row.id)
        {
            self.cancel_kinetic();
            self.load_older(true);
        }
    }

    fn schedule_prewarm(self: &Rc<Self>, prefetch: bool) {
        if let Some(id) = self.prewarm_idle.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        self.prewarm_indices.borrow_mut().clear();

        let n = self.all_messages.borrow().len();
        let start = self.view_offset.get();
        let end = start + self.view_store.n_items() as usize;
        let mut indices = Vec::new();
        for d in 1..=PREWARM_RADIUS {
            if let Some(idx) = start.checked_sub(d) {
                indices.push(idx);
            }
            if end > 0 && end - 1 + d < n {
                indices.push(end - 1 + d);
            }
        }
        if !indices.is_empty() {
            *self.prewarm_indices.borrow_mut() = indices;
            self.prewarm_images.set(0);
            let iw = Rc::downgrade(self);
            let id = glib::idle_add_local_full(glib::Priority::LOW, move || {
                if let Some(i) = iw.upgrade() {
                    i.run_prewarm_batch()
                } else {
                    glib::ControlFlow::Break
                }
            });
            *self.prewarm_idle.borrow_mut() = Some(id);
        }

        if prefetch
            && !self.stick.get()
            && start < self.window_step()
            && !self.loading_older.get()
            && let Some(ref ch) = *self.chat.borrow()
            && self.ctx.core.chats.has_more_history(ch.row.id)
        {
            self.load_older(false);
        }
    }

    fn run_prewarm_batch(&self) -> glib::ControlFlow {
        let batch: Vec<usize> = {
            let mut idx_list = self.prewarm_indices.borrow_mut();
            if idx_list.is_empty() {
                *self.prewarm_idle.borrow_mut() = None;
                return glib::ControlFlow::Break;
            }
            let take = PREWARM_BATCH.min(idx_list.len());
            idx_list.drain(..take).collect()
        };

        let large_emoji = self.ctx.core.settings.get_bool("appearance.large_emoji");
        let others_md = self.ctx.core.settings.get_bool("chats.markdown_others");
        let msgs = self.all_messages.borrow();
        let mut nicks_opt: Option<HashSet<String>> = None;

        for idx in batch {
            let Some(m) = msgs.get(idx) else {
                continue;
            };
            if m.row.retracted > 0
                || matches!(m.row.kind.as_str(), "status" | "call")
                || !m.row.error.is_empty()
            {
                continue;
            }
            if !m.row.body.is_empty()
                && m.row.body.len() <= 4000
                && !m.row.body.trim().is_empty()
                && !(large_emoji && is_jumbo_emoji(&m.row.body))
            {
                let body = if (m.row.kind == "me" || ward_markup::is_me_action(&m.row.body).is_some())
                    && m.row.body.starts_with("/me ")
                {
                    format!("{} {}", self.display_name(m), &m.row.body[4..])
                } else {
                    m.row.body.clone()
                };
                let nicks = if body.contains('@') {
                    if nicks_opt.is_none() {
                        nicks_opt = Some(self.mention_names());
                    }
                    nicks_opt.as_ref()
                } else {
                    None
                };
                let _ = render::parsed(m.row.id, &body, m.row.is_markdown, nicks, others_md);
            }
            if !m.attachments.is_empty() && self.prewarm_images.get() < PREWARM_MAX_IMAGES {
                for att in &m.attachments {
                    if self.prewarm_images.get() >= PREWARM_MAX_IMAGES {
                        break;
                    }
                    let thumb = (!att.thumbnail.is_empty() && std::path::Path::new(&att.thumbnail).exists())
                        .then_some(att.thumbnail.as_str());
                    let img = if att.mime.starts_with("image/") {
                        thumb.or_else(|| {
                            (!att.local_path.is_empty()
                                && std::path::Path::new(&att.local_path).exists())
                            .then_some(att.local_path.as_str())
                        })
                    } else {
                        thumb
                    };
                    if let Some(p) = img {
                        let path = std::path::Path::new(p);
                        if widgets::cached_texture(path, widgets::IMAGE_PIXELS).is_none() {
                            self.prewarm_images.set(self.prewarm_images.get() + 1);
                            widgets::texture_async(path, widgets::IMAGE_PIXELS, |_| {});
                        }
                    }
                }
            }
        }

        if self.prewarm_indices.borrow().is_empty() {
            *self.prewarm_idle.borrow_mut() = None;
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    }

    fn load_older(self: &Rc<Self>, shift_up: bool) {
        if self.loading_older.get() {
            return;
        }
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        self.loading_older.set(true);
        self.loading_spinner.set_visible(true);
        let was_stuck = self.stick.get();
        let seq = self.open_seq.get();
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let iw = Rc::downgrade(self);
        let cid = chat.row.id;
        let win_sz = self.window_size();

        ctx.spawn_bg(
            async move {
                let mut loaded = core
                    .chats
                    .load_older(cid, win_sz)
                    .await
                    .unwrap_or_default();
                if loaded.is_empty() {
                    if core.history.fetch_older(&chat).await {
                        loaded = core
                            .chats
                            .load_older(cid, win_sz)
                            .await
                            .unwrap_or_default();
                    }
                    if loaded.is_empty() {
                        core.chats.mark_remote_exhausted(cid);
                    }
                }
                loaded
            },
            move |older| {
                let Some(i) = iw.upgrade() else {
                    return;
                };
                i.loading_older.set(false);
                i.loading_spinner.set_visible(false);
                if i.open_seq.get() != seq {
                    return;
                }
                let loaded_len = older.len();
                if loaded_len > 0 {
                    {
                        let mut msgs = i.all_messages.borrow_mut();
                        let existing: HashSet<i64> = msgs.iter().map(|m| m.row.id).collect();
                        let fresh: Vec<MessageView> = older
                            .into_iter()
                            .filter(|m| !existing.contains(&m.row.id))
                            .collect();
                        let add_count = fresh.len();
                        if add_count > 0 {
                            let mut combined = fresh;
                            combined.append(&mut *msgs);
                            *msgs = combined;
                            i.view_offset.set(i.view_offset.get() + add_count);
                        }
                    }
                }
                i.update_empty();
                if was_stuck && i.stick.get() {
                    i.scroll_to_bottom(true);
                } else if shift_up && loaded_len > 0 {
                    i.shift_window_up();
                } else {
                    i.schedule_prewarm(false);
                }
            },
        );
    }

    // ------------------------------------------------------------------ scrolling & bottom snap

    fn at_bottom(&self) -> bool {
        self.at_tail()
            && self.vadj.value() + self.vadj.page_size() >= self.vadj.upper() - 40.0
    }

    fn mark_user_scroll(&self) {
        self.user_scroll_until
            .set(glib::monotonic_time() + 600_000);
        self.auto_until.set(0);
        self.layout_until.set(0);
        if let Some(id) = self.settle_idle.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.settle_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
    }

    fn set_vadj(&self, target: f64) {
        if (self.vadj.value() - target).abs() <= 0.5 {
            return;
        }
        self.programmatic_scroll.set(true);
        self.vadj.set_value(target);
        self.programmatic_scroll.set(false);
    }

    fn on_scrolled(self: &Rc<Self>, adj: &gtk::Adjustment) {
        self.hide_hover_bar();
        let value = adj.value();
        let upper = adj.upper();
        let page_size = adj.page_size();
        let previous = self.last_value.get();
        let upper_changed = (upper - self.last_upper.get()).abs() > 0.5
            || (page_size - self.last_page_size.get()).abs() > 0.5;
        self.last_value.set(value);
        self.last_upper.set(upper);
        self.last_page_size.set(page_size);
        let now = glib::monotonic_time();

        if self.at_bottom() {
            self.stick.set(true);
            self.set_new_msg_pill(0);
            if let Some(id) = self.unstick_timer.borrow_mut().take() {
                crate::widgets::remove_source(id);
            }
        } else if now <= self.user_scroll_until.get()
            && !self.programmatic_scroll.get()
            && value < previous - 1.0
        {
            let was_stuck = self.stick.get();
            self.stick.set(false);
            self.animate_ids.borrow_mut().clear();
            if let Some(id) = self.unstick_timer.borrow_mut().take() {
                crate::widgets::remove_source(id);
            }
            if was_stuck {
                self.schedule_prewarm(false);
            }
        } else if self.stick.get()
            && (now <= self.layout_until.get() || now <= self.auto_until.get() || upper_changed)
        {
            if let Some(id) = self.unstick_timer.borrow_mut().take() {
                crate::widgets::remove_source(id);
            }
            self.queue_settle_bottom();
        } else if !self.programmatic_scroll.get()
            && value < previous - 1.0
            && now > self.auto_until.get()
            && now > self.layout_until.get()
            && self.unstick_timer.borrow().is_none()
        {
            let iw = Rc::downgrade(self);
            let id = glib::timeout_add_local_once(Duration::from_millis(120), move || {
                if let Some(i) = iw.upgrade() {
                    *i.unstick_timer.borrow_mut() = None;
                    let now2 = glib::monotonic_time();
                    if !i.at_bottom()
                        && now2 > i.auto_until.get()
                        && now2 > i.layout_until.get()
                    {
                        i.stick.set(false);
                        i.animate_ids.borrow_mut().clear();
                        i.jump_button.set_visible(true);
                    }
                }
            });
            *self.unstick_timer.borrow_mut() = Some(id);
        }

        self.jump_button.set_visible(!self.stick.get());

        if let Some(ref ch) = *self.chat.borrow() {
            if self.stick.get() && self.ctx.core.window_focused() {
                self.ctx.core.set_viewing(Some(ch.row.id));
                if ch.row.unread > 0 {
                    let ctx = Arc::clone(&self.ctx);
                    let core = Arc::clone(&ctx.core);
                    let cid = ch.row.id;
                    ctx.spawn_detached(async move {
                        let _ = core.messaging.mark_read(cid).await;
                    });
                }
            } else if !self.stick.get() && self.ctx.core.is_viewing(ch.row.id) {
                self.ctx.core.set_viewing(None);
            }
        }

        // Scroll-wall window shifting
        if !self.stick.get()
            && upper > page_size
            && value <= 120.0
            && value < previous
        {
            self.try_scroll_up_wall();
        } else if !self.at_tail()
            && upper > page_size
            && value + page_size >= upper - 120.0
            && value > previous
            && now > self.shift_cooldown_until.get()
        {
            self.shift_window_down();
        }
    }

    fn on_upper(self: &Rc<Self>) {
        self.last_upper.set(self.vadj.upper());
        self.last_page_size.set(self.vadj.page_size());
        self.layout_until
            .set(self.layout_until.get().max(glib::monotonic_time() + 400_000));
        if self.stick.get() {
            if let Some(id) = self.unstick_timer.borrow_mut().take() {
                crate::widgets::remove_source(id);
            }
            let target = (self.vadj.upper() - self.vadj.page_size()).max(0.0);
            if (self.vadj.value() - target).abs() > 0.5 {
                self.set_vadj(target);
                self.queue_settle_bottom();
            }
        } else {
            self.jump_button.set_visible(!self.at_bottom());
        }
    }

    fn queue_settle_bottom(self: &Rc<Self>) {
        if self.settle_idle.borrow().is_some() {
            return;
        }
        let iw = Rc::downgrade(self);
        let id = glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
            if let Some(i) = iw.upgrade() {
                *i.settle_idle.borrow_mut() = None;
                i.settle_bottom();
            }
            glib::ControlFlow::Break
        });
        *self.settle_idle.borrow_mut() = Some(id);
    }

    fn settle_bottom(self: &Rc<Self>) {
        if !self.stick.get() {
            return;
        }
        let target = (self.vadj.upper() - self.vadj.page_size()).max(0.0);
        if (self.vadj.value() - target).abs() > 0.5 {
            self.layout_until
                .set(self.layout_until.get().max(glib::monotonic_time() + 300_000));
            self.set_vadj(target);
        }
        if !self.at_tail() {
            self.reset_view_window(true, None);
        }
        let n = self.view_store.n_items();
        if n > 0 && (self.vadj.upper() <= 0.0 || !self.at_bottom()) {
            self.list_view
                .scroll_to(n - 1, gtk::ListScrollFlags::NONE, None);
        }
        self.jump_button.set_visible(false);
    }

    fn scroll_to_bottom(self: &Rc<Self>, _force: bool) {
        if let Some(id) = self.unstick_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.settle_idle.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.settle_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        self.stick.set(true);
        self.set_new_msg_pill(0);
        self.auto_until.set(glib::monotonic_time() + 600_000);
        if !self.at_tail() {
            self.reset_view_window(true, None);
        }
        let target = (self.vadj.upper() - self.vadj.page_size()).max(0.0);
        self.set_vadj(target);
        let n = self.view_store.n_items();
        if n > 0 {
            self.list_view
                .scroll_to(n - 1, gtk::ListScrollFlags::NONE, None);
        }
        self.jump_button.set_visible(false);
        self.queue_settle_bottom();

        let iw = Rc::downgrade(self);
        let tid = glib::timeout_add_local_once(Duration::from_millis(400), move || {
            if let Some(i) = iw.upgrade() {
                *i.settle_timer.borrow_mut() = None;
                i.settle_bottom();
            }
        });
        *self.settle_timer.borrow_mut() = Some(tid);
    }

    fn set_new_msg_pill(&self, count: usize) {
        self.unseen_below.set(count);
        if count > 0 {
            let txt = if count == 1 {
                "New message".to_string()
            } else {
                format!("{count} new messages")
            };
            self.new_msg_label.set_text(&txt);
            self.new_msg_revealer.set_reveal_child(true);
        } else {
            self.new_msg_revealer.set_reveal_child(false);
        }
    }

    fn update_empty(&self) {
        if self.stack.visible_child_name().as_deref() == Some("results") {
            return;
        }
        if self
            .chat
            .borrow()
            .as_ref()
            .is_some_and(|c| is_matrix_space(&self.ctx.core, c))
        {
            self.stack.set_visible_child_name("space");
            return;
        }
        let empty = self.all_messages.borrow().is_empty()
            && self
                .chat
                .borrow()
                .as_ref()
                .is_none_or(|c| !self.ctx.core.chats.has_more_history(c.row.id));
        self.stack
            .set_visible_child_name(if empty { "empty" } else { "messages" });
    }

    // ------------------------------------------------------------------ core events

    fn refresh_visible_avatars(&self) {
        for r in self.rows_by_msg_id.borrow().values() {
            r.refresh_avatar();
        }
    }

    fn on_core_event(self: &Rc<Self>, ev: &CoreEvent) {
        match ev {
            CoreEvent::ChatUpdated(row) => {
                let cur_id = self.chat.borrow().as_ref().map(|c| c.row.id);
                if cur_id == Some(row.id)
                    && let Some(fresh) = self.ctx.core.chats.get(row.id)
                {
                    *self.chat.borrow_mut() = Some(fresh.clone());
                    if let Some(ref comp) = *self.composer.borrow() {
                        comp.update_chat(fresh);
                    }
                    self.update_header();
                    self.update_banner();
                    self.update_menu();
                    self.update_call_buttons();
                    self.update_typing_banner();
                    self.refresh_visible_avatars();
                }
            }
            CoreEvent::ChatRemoved(cid) => {
                let is_current = self.chat.borrow().as_ref().is_some_and(|c| c.row.id == *cid);
                if is_current {
                    self.clear_view();
                }
            }
            CoreEvent::AccountStateChanged { account_id, .. }
            | CoreEvent::AccountUpdated(ward_core::AccountRow { id: account_id, .. }) => {
                let is_current_acc = self
                    .chat
                    .borrow()
                    .as_ref()
                    .is_some_and(|c| c.row.account_id == *account_id);
                if is_current_acc {
                    *self.last_banner_key.borrow_mut() = None;
                    self.update_header();
                    self.update_banner();
                    self.refresh_visible_avatars();
                }
                self.inspector.on_core_event(ev);
            }
            CoreEvent::ContactUpdated(c) => {
                let matching_id = self
                    .chat
                    .borrow()
                    .as_ref()
                    .filter(|ch| ch.row.account_id == c.account_id && ch.row.jid == c.jid)
                    .map(|ch| ch.row.id);
                if let Some(chat_id) = matching_id {
                    if let Some(fresh) = self.ctx.core.chats.get(chat_id) {
                        *self.chat.borrow_mut() = Some(fresh);
                    }
                    self.update_header();
                    self.update_call_buttons();
                    self.refresh_visible_avatars();
                }
            }
            CoreEvent::TypingChanged { chat_id, .. } => {
                let is_current = self.chat.borrow().as_ref().is_some_and(|c| c.row.id == *chat_id);
                if is_current {
                    if let Some(fresh) = self.ctx.core.chats.get(*chat_id) {
                        *self.chat.borrow_mut() = Some(fresh);
                    }
                    self.update_header();
                    self.update_typing_banner();
                }
            }
            CoreEvent::OccupantsChanged { chat_id }
            | CoreEvent::MucJoined { chat_id }
            | CoreEvent::MucLeft { chat_id, .. } => {
                let is_current = self.chat.borrow().as_ref().is_some_and(|c| c.row.id == *chat_id);
                if is_current {
                    if let Some(fresh) = self.ctx.core.chats.get(*chat_id) {
                        *self.chat.borrow_mut() = Some(fresh);
                    }
                    self.update_header();
                    self.update_banner();
                    self.refresh_visible_avatars();
                    self.inspector.on_core_event(ev);
                }
            }
            CoreEvent::ScheduledChanged => {
                self.refresh_scheduled();
            }
            CoreEvent::TransferProgress {
                attachment_id,
                progress,
            } => {
                for r in self.rows_by_msg_id.borrow().values() {
                    r.update_transfer_progress(*attachment_id, *progress);
                }
            }
            CoreEvent::MessageReceived(row) => {
                let Some(cur) = self.chat.borrow().as_ref().map(|c| c.row.id) else {
                    return;
                };
                if row.chat_id != cur {
                    return;
                }
                if let Some(view) = self.ctx.core.chats.get_cached_message(cur, row.id) {
                    self.on_message_received(view);
                } else {
                    let ctx = Arc::clone(&self.ctx);
                    let iw = Rc::downgrade(self);
                    let mid = row.id;
                    let core = Arc::clone(&ctx.core);
                    ctx.spawn_bg(
                        async move { core.chats.reload_message(cur, mid).await.ok().flatten() },
                        move |opt| {
                            if let (Some(i), Some(v)) = (iw.upgrade(), opt) {
                                i.on_message_received(v);
                            }
                        },
                    );
                }
            }
            CoreEvent::MessageUpdated(row) => {
                let Some(cur) = self.chat.borrow().as_ref().map(|c| c.row.id) else {
                    return;
                };
                if row.chat_id != cur {
                    return;
                }
                if let Some(view) = self.ctx.core.chats.get_cached_message(cur, row.id) {
                    self.on_message_updated(view);
                } else {
                    let ctx = Arc::clone(&self.ctx);
                    let iw = Rc::downgrade(self);
                    let mid = row.id;
                    let core = Arc::clone(&ctx.core);
                    ctx.spawn_bg(
                        async move { core.chats.reload_message(cur, mid).await.ok().flatten() },
                        move |opt| {
                            if let (Some(i), Some(v)) = (iw.upgrade(), opt) {
                                i.on_message_updated(v);
                            }
                        },
                    );
                }
            }
            CoreEvent::DevicesChanged { account_id, jid }
                if self
                    .chat
                    .borrow()
                    .as_ref()
                    .is_some_and(|c| c.row.account_id == *account_id && c.row.jid == *jid) =>
            {
                self.ctx.core.e2e.refresh(
                    self.chat.borrow().as_ref().map(|c| c.row.id).unwrap_or(0),
                );
            }
            _ => {}
        }
    }

    fn on_message_received(self: &Rc<Self>, view: MessageView) {
        if self.chat.borrow().as_ref().is_none_or(|c| c.row.id != view.row.chat_id) {
            return;
        }
        {
            let msgs = self.all_messages.borrow();
            if msgs.iter().any(|m| m.row.id == view.row.id) {
                drop(msgs);
                self.on_message_updated(view);
                return;
            }
        }

        let is_outgoing = view.row.direction == 1;
        let is_status = view.row.kind == "status";
        let mid = view.row.id;

        let appended_at_end = {
            let mut msgs = self.all_messages.borrow_mut();
            let at_end = msgs.last().is_none_or(|last| {
                (view.row.timestamp, view.row.id) >= (last.row.timestamp, last.row.id)
            });
            if at_end {
                msgs.push(view.clone());
                true
            } else {
                let pos = msgs
                    .binary_search_by_key(&(view.row.timestamp, view.row.id), |m| {
                        (m.row.timestamp, m.row.id)
                    })
                    .unwrap_or_else(|e| e);
                msgs.insert(pos, view.clone());
                false
            }
        };

        self.update_empty();

        if appended_at_end {
            let will_stick = is_outgoing || self.stick.get() || self.at_bottom();
            let want_anim =
                will_stick && self.ctx.core.settings.get_bool("appearance.message_animations");
            if want_anim {
                self.animate_ids.borrow_mut().insert(mid);
            }

            let total = self.all_messages.borrow().len();
            let old_len = self.view_store.n_items() as usize;
            let win_size = self.window_size();
            if self.view_offset.get() + old_len == total - 1 {
                self.view_store.append(&MessageObject::new(view));
                let cur_len = self.view_store.n_items() as usize;
                if cur_len > win_size {
                    let extra = cur_len - win_size;
                    self.view_offset.set(self.view_offset.get() + extra);
                    self.view_store
                        .splice(0, extra as u32, &[] as &[MessageObject]);
                }
            }

            if will_stick {
                self.stick.set(true);
            }
            if self.stick.get() {
                self.auto_until
                    .set(self.auto_until.get().max(glib::monotonic_time() + 600_000));
                if let Some(id) = self.unstick_timer.borrow_mut().take() {
                    crate::widgets::remove_source(id);
                }
                if want_anim
                    && self.animate_ids.borrow_mut().remove(&mid)
                    && let Some(row) = self.rows_by_msg_id.borrow().get(&mid).cloned()
                {
                    row.animate_in();
                }
                self.scroll_to_bottom(false);
            } else {
                self.animate_ids.borrow_mut().clear();
                self.jump_button.set_visible(true);
                if !is_outgoing && !is_status {
                    self.set_new_msg_pill(self.unseen_below.get() + 1);
                }
            }
        } else {
            self.reset_view_window(self.stick.get(), None);
        }
    }

    fn on_message_updated(self: &Rc<Self>, view: MessageView) {
        let mid = view.row.id;
        {
            let mut msgs = self.all_messages.borrow_mut();
            if let Some(slot) = msgs.iter_mut().find(|m| m.row.id == mid) {
                *slot = view.clone();
            } else {
                return;
            }
        }
        // Update MessageObject in view_store if present
        let n = self.view_store.n_items();
        for idx in 0..n {
            if let Some(obj) = self
                .view_store
                .item(idx)
                .and_then(|o| o.downcast::<MessageObject>().ok())
                && obj.get().row.id == mid
            {
                obj.set(view.clone());
                break;
            }
        }
        let row = self.rows_by_msg_id.borrow().get(&mid).cloned();
        if let Some(row) = row {
            let prev = self.previous(mid);
            row.rebuild(&view, prev.as_ref());
        }
    }

    // ------------------------------------------------------------------ header, banner, scheduled, members

    fn update_header(&self) {
        let Some(ref chat) = *self.chat.borrow() else {
            return;
        };
        let title = if chat.row.name.is_empty() {
            &chat.row.jid
        } else {
            &chat.row.name
        };
        self.title_label.set_text(title);
        let group = chat.is_group();
        let mut sub = if !chat.typing.is_empty() && self.ctx.core.settings.get_bool("chats.show_typing") {
            if chat.typing.contains(',') {
                format!("{} are typing…", chat.typing)
            } else {
                format!("{} is typing…", chat.typing)
            }
        } else if group {
            if !chat.joined {
                if chat.join_error.is_empty() {
                    "Not joined".to_string()
                } else {
                    chat.join_error.clone()
                }
            } else if !chat.subject.is_empty() {
                chat.subject.lines().next().unwrap_or("").to_string()
            } else if chat.member_count == 1 {
                "1 member".to_string()
            } else {
                format!("{} members", chat.member_count)
            }
        } else if let Some(c) = self
            .ctx
            .core
            .roster
            .contacts
            .get(chat.row.account_id, &chat.row.jid)
        {
            if c.show == "offline" && let Some(ls) = c.row.last_seen {
                format!("Last seen {}", widgets::relative_seen(ls * 1000))
            } else {
                widgets::presence_text(&c.show, &c.status)
            }
        } else {
            chat.row.jid.clone()
        };

        let accounts = self.ctx.core.accounts.list();
        if accounts.len() > 1
            && let Some(acc) = self.ctx.core.accounts.get(chat.row.account_id)
        {
            sub = format!("{sub} · {}", acc.display_name());
        }
        self.subtitle_label.set_text(&sub);
        self.subtitle_label.set_tooltip_text(
            (group && !chat.subject.is_empty()).then_some(chat.subject.as_str()),
        );
        self.title_avatar.update(
            title,
            &chat.avatar,
            if group { None } else { Some(&chat.show) },
        );

        let enc_state = if chat.encryption_state.is_empty() {
            "omemo"
        } else {
            chat.encryption_state.as_str()
        };
        let (icon, css, enc_title) = enc_badge(enc_state);
        self.enc_button.set_icon_name(icon);
        for c in ["trust-undecided", "trust-distrusted", "lock-off"] {
            self.enc_button.remove_css_class(c);
        }
        if !css.is_empty() {
            self.enc_button.add_css_class(css);
        }
        let tip = if chat.encryption_reason.is_empty() {
            enc_title.to_string()
        } else {
            format!("{enc_title}\n{}", chat.encryption_reason)
        };
        self.enc_button.set_tooltip_text(Some(&tip));

        // MSC4153 trust shield on Matrix DM headers
        if !group
            && enc_state == "matrix_e2ee"
            && let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id)
        {
            let eb_w = self.enc_button.downgrade();
            let room_id = chat.row.jid.clone();
            self.ctx.spawn_bg(
                async move {
                    let peer = mx
                        .members_for_room(&room_id)
                        .into_iter()
                        .find(|m| Some(m.real_jid.as_str()) != mx.own_user_id().as_deref())
                        .map(|m| m.real_jid)
                        .unwrap_or_else(|| room_id.clone());
                    mx.evaluate_user_trust(&peer).await.ok()
                },
                move |res| {
                    if let Some(trust) = res
                        && let Some(eb) = eb_w.upgrade()
                    {
                        match trust {
                            ward_matrix::crypto::cross_signing::UserTrustLevel::Verified => {
                                eb.set_icon_name("ward-shield-verified-symbolic");
                                eb.set_tooltip_text(Some(
                                    "Encrypted with Matrix E2EE · Verified (MSC4153)",
                                ));
                            }
                            ward_matrix::crypto::cross_signing::UserTrustLevel::IdentityChanged => {
                                eb.set_icon_name("ward-shield-off-symbolic");
                                eb.add_css_class("trust-distrusted");
                                eb.set_tooltip_text(Some(
                                    "Encrypted with Matrix E2EE · Identity Changed!",
                                ));
                            }
                            ward_matrix::crypto::cross_signing::UserTrustLevel::Unverified => {
                                eb.set_icon_name("ward-shield-warning-symbolic");
                                eb.add_css_class("trust-undecided");
                                eb.set_tooltip_text(Some(
                                    "Encrypted with Matrix E2EE · Unverified",
                                ));
                            }
                        }
                    }
                },
            );
        }

        let meth = self.ctx.core.e2e.method(chat);
        let enc_cls = if meth == "none" || enc_state == "plain" {
            "enc-plain"
        } else if meth == "pq" || meth == "matrix_e2ee" || enc_state == "matrix_e2ee" {
            "enc-pq"
        } else {
            "enc-omemo"
        };
        if let Some(ref comp) = *self.composer.borrow() {
            comp.set_encryption_class(enc_cls);
        }
    }

    fn update_typing_banner(&self) {
        let Some(ref chat) = *self.chat.borrow() else {
            self.typing_banner.set_reveal_child(false);
            return;
        };
        if !chat.typing.is_empty() && self.ctx.core.settings.get_bool("chats.show_typing") {
            let txt = if chat.typing.contains(',') {
                format!("{} are typing…", chat.typing)
            } else {
                format!("{} is typing…", chat.typing)
            };
            self.typing_label.set_text(&txt);
            self.typing_banner.set_reveal_child(true);
        } else {
            self.typing_banner.set_reveal_child(false);
        }
    }

    fn update_call_buttons(&self) {
        let Some(ref chat) = *self.chat.borrow() else {
            self.call_button.set_visible(false);
            self.video_call_button.set_visible(false);
            return;
        };
        let is_matrix = self
            .ctx
            .core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix);
        let contact = self
            .ctx
            .core
            .roster
            .contacts
            .get(chat.row.account_id, &chat.row.jid);
        let calls_enabled = self.ctx.core.settings.get_bool("calls.enabled");
        let show = calls_enabled && (is_matrix || (!chat.is_group() && contact.is_some()));
        self.call_button.set_visible(show);
        self.video_call_button.set_visible(show);
        if show {
            let online = if is_matrix {
                self.ctx
                    .core
                    .accounts
                    .get(chat.row.account_id)
                    .is_some_and(|a| a.state == AccountState::Online)
            } else {
                contact.as_ref().is_some_and(|c| c.show != "offline")
            };
            self.call_button.set_sensitive(online);
            self.video_call_button.set_sensitive(online);
            let name = if chat.row.name.is_empty() {
                &chat.row.jid
            } else {
                &chat.row.name
            };
            let call_tip = if online {
                if is_matrix && chat.is_group() {
                    "Join MatrixRTC audio call".to_string()
                } else {
                    "Start an audio call".to_string()
                }
            } else if is_matrix {
                "Account is offline".to_string()
            } else {
                format!("{name} is offline")
            };
            let vcall_tip = if online {
                if is_matrix && chat.is_group() {
                    "Join MatrixRTC video call".to_string()
                } else {
                    "Start a video call".to_string()
                }
            } else if is_matrix {
                "Account is offline".to_string()
            } else {
                format!("{name} is offline")
            };
            self.call_button.set_tooltip_text(Some(&call_tip));
            self.video_call_button.set_tooltip_text(Some(&vcall_tip));
        }
    }

    fn clear_banner_buttons(&self) {
        if let Some(root) = self.banner_buttons.root()
            && let Some(focus) = gtk::prelude::RootExt::focus(&root)
            && (&focus == self.banner_buttons.upcast_ref::<gtk::Widget>()
                || focus.is_ancestor(&self.banner_buttons))
        {
            gtk::prelude::RootExt::set_focus(&root, None::<&gtk::Widget>);
        }
        while let Some(ch) = self.banner_buttons.first_child() {
            self.banner_buttons.remove(&ch);
        }
    }

    fn update_banner(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            if self.last_banner_key.borrow().as_deref() != Some("") {
                *self.last_banner_key.borrow_mut() = Some(String::new());
                self.clear_banner_buttons();
            }
            self.banner.set_reveal_child(false);
            return;
        };
        let acc = self.ctx.core.accounts.get(chat.row.account_id);

        let is_saved_messages = acc.as_ref().is_some_and(|a| {
            ward_storage::util::bare_jid(&chat.row.jid)
                .eq_ignore_ascii_case(&ward_storage::util::bare_jid(&a.row.jid))
        });

        let is_matrix = acc
            .as_ref()
            .is_some_and(|a| a.row.protocol == Protocol::Matrix);
        let active_rtc_call = is_matrix
            && chat
                .row
                .options
                .get("active_rtc_call")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        let matrix_unverified = is_matrix
            && acc.as_ref().is_some_and(|a| {
                a.option_bool("matrix_unverified_session")
                    || (!a.option_bool("matrix_recovery_unlocked")
                        && self.ctx.core.e2e.is_matrix_encrypted_room(&chat))
            });
        let matrix_enc_lock_banner = is_matrix
            && self.ctx.core.e2e.is_matrix_encrypted_room(&chat)
            && !chat
                .row
                .options
                .get("matrix_enc_lock_acknowledged")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

        let new_key = if chat.row.is_request && !is_saved_messages {
            format!("req:{}:{}", chat.row.id, chat.row.name)
        } else if let Some(ref a) = acc
            && a.state != AccountState::Online
        {
            format!("acc:{}:{:?}:{}", a.row.id, a.state, a.error)
        } else if chat.is_group() && !chat.joined {
            format!("notjoined:{}:{}", chat.row.id, chat.join_error)
        } else if active_rtc_call {
            format!("mxrtc:{}", chat.row.id)
        } else if chat.encryption_state == "blocked" {
            format!("blocked:{}:{}", chat.row.id, chat.encryption_reason)
        } else if matrix_unverified {
            format!("mxunverified:{}:{}", chat.row.id, acc.as_ref().map(|a| a.row.id).unwrap_or(0))
        } else if matrix_enc_lock_banner {
            format!("mxenclock:{}", chat.row.id)
        } else if chat.new_devices > 0 {
            format!("newdev:{}:{}", chat.row.id, chat.new_devices)
        } else {
            String::new()
        };
        if self.last_banner_key.borrow().as_deref() == Some(new_key.as_str()) {
            return;
        }
        *self.last_banner_key.borrow_mut() = Some(new_key);
        self.clear_banner_buttons();

        type BannerBtn<'a> = (&'a str, Rc<dyn Fn()>, &'a str);
        let show_banner = |icon: &str, text: &str, btns: Vec<BannerBtn<'_>>| {
            self.banner_icon.set_icon_name(Some(icon));
            self.banner_label.set_text(text);
            for (label, cb, style_cls) in btns {
                let b = gtk::Button::builder().label(label).build();
                if !style_cls.is_empty() {
                    b.add_css_class(style_cls);
                }
                b.connect_clicked(move |_| cb());
                self.banner_buttons.append(&b);
            }
            self.banner.set_reveal_child(true);
        };

        if chat.row.is_request && !is_saved_messages {
            let name = if chat.row.name.is_empty() {
                &chat.row.jid
            } else {
                &chat.row.name
            };
            let mut text = format!(
                "{name} is not in your contacts. Messages from strangers can be spam."
            );
            let mut enc = self
                .ctx
                .core
                .requests
                .find(chat.row.account_id, &chat.row.jid)
                .map(|r| r.encryption)
                .unwrap_or_default();
            if enc.is_empty() {
                let msgs = self.all_messages.borrow();
                for m in msgs.iter().rev() {
                    if m.row.direction == 0
                        && (m.row.encryption == "omemo" || m.row.encryption == "omemo2")
                    {
                        enc = m.row.encryption.clone();
                        break;
                    }
                }
            }
            if enc == "omemo2" {
                text.push_str(" · OMEMO 2 (pre-quantum)");
            } else if enc == "omemo" {
                text.push_str(" · OMEMO (pre-quantum)");
            }
            let iw = Rc::downgrade(self);
            let iw2 = Rc::downgrade(self);
            show_banner(
                "dialog-question-symbolic",
                &text,
                vec![
                    (
                        "Block",
                        Rc::new(move || {
                            if let Some(i) = iw.upgrade() {
                                i.block_request();
                            }
                        }),
                        "destructive-action",
                    ),
                    (
                        "Accept",
                        Rc::new(move || {
                            if let Some(i) = iw2.upgrade() {
                                i.accept_request();
                            }
                        }),
                        "suggested-action",
                    ),
                ],
            );
        } else if let Some(ref a) = acc
            && a.state != AccountState::Online
        {
            let base = match a.state {
                AccountState::Connecting => "Connecting…".to_string(),
                AccountState::Error if !a.error.is_empty() => a.error.clone(),
                AccountState::Locked => "Enter your password to connect.".to_string(),
                _ => "You are offline.".to_string(),
            };
            let text = if a.state != AccountState::Locked {
                format!(
                    "{}. Messages you write are sent when you are back online.",
                    base.trim_end_matches('.')
                )
            } else {
                base
            };
            let mut btns: Vec<BannerBtn<'_>> = Vec::new();
            if matches!(a.state, AccountState::Offline | AccountState::Error) && a.row.enabled {
                let ctx = Arc::clone(&self.ctx);
                let aid = a.row.id;
                btns.push((
                    "Connect",
                    Rc::new(move || {
                        let core = Arc::clone(&ctx.core);
                        ctx.spawn_bg_res(
                            async move { core.connect_account(aid).await },
                            |_| {},
                        );
                    }),
                    "",
                ));
            }
            show_banner("network-offline-symbolic", &text, btns);
        } else if chat.is_group() && !chat.joined {
            let msg = if chat.join_error.is_empty() {
                "You are not in this group right now"
            } else {
                &chat.join_error
            };
            let iw = Rc::downgrade(self);
            let ch = chat.clone();
            show_banner(
                "dialog-warning-symbolic",
                msg,
                vec![(
                    "Join",
                    Rc::new(move || {
                        if let Some(i) = iw.upgrade() {
                            i.rejoin_group(&ch);
                        }
                    }),
                    "suggested-action",
                )],
            );
        } else if active_rtc_call {
            let ctx = Arc::clone(&self.ctx);
            let cid = chat.row.id;
            let ctx_v = Arc::clone(&self.ctx);
            show_banner(
                "audio-headphones-symbolic",
                "Ongoing MatrixRTC call in this room.",
                vec![
                    (
                        "Join audio",
                        Rc::new(move || ctx.start_call(cid, false)),
                        "suggested-action",
                    ),
                    (
                        "Join video",
                        Rc::new(move || ctx_v.start_call(cid, true)),
                        "",
                    ),
                ],
            );
        } else if chat.encryption_state == "blocked" {
            let iw = Rc::downgrade(self);
            let cid = chat.row.id;
            let aid = chat.row.account_id;
            let jid = chat.row.jid.clone();
            let mut btns: Vec<BannerBtn<'_>> = Vec::new();
            if !chat.is_group() || chat.encryptable {
                let ctx = Arc::clone(&self.ctx);
                btns.push((
                    "Devices",
                    Rc::new(move || ctx.open_trust(aid, &jid)),
                    "",
                ));
                let ctx2 = Arc::clone(&self.ctx);
                btns.push((
                    "Send unencrypted",
                    Rc::new(move || {
                        let core = Arc::clone(&ctx2.core);
                        ctx2.spawn_bg_res(
                            async move { core.chats.set_encryption(cid, "plain").await },
                            |_| {},
                        );
                    }),
                    "destructive-action",
                ));
            } else {
                let ctx2 = Arc::clone(&self.ctx);
                btns.push((
                    "Turn off encryption",
                    Rc::new(move || {
                        let core = Arc::clone(&ctx2.core);
                        ctx2.spawn_bg_res(
                            async move { core.chats.set_encryption(cid, "plain").await },
                            |_| {},
                        );
                    }),
                    "",
                ));
            }
            let _ = iw;
            show_banner("ward-shield-warning-symbolic", &chat.encryption_reason, btns);
        } else if matrix_unverified {
            let aid = acc.as_ref().map(|a| a.row.id).unwrap_or(chat.row.account_id);
            let ctx_v = Arc::clone(&self.ctx);
            let ctx_r = Arc::clone(&self.ctx);
            show_banner(
                "ward-shield-warning-symbolic",
                "Unverified Matrix session — verify with another device or unlock with your recovery key.",
                vec![
                    (
                        "Verify",
                        Rc::new(move || {
                            crate::matrix_verify::show_verify_dialog(&ctx_v, aid, None);
                        }),
                        "suggested-action",
                    ),
                    (
                        "Recovery Key",
                        Rc::new(move || {
                            crate::matrix_recovery::show_recovery_dialog(&ctx_r, aid);
                        }),
                        "",
                    ),
                ],
            );
        } else if matrix_enc_lock_banner {
            let ctx = Arc::clone(&self.ctx);
            let aid = chat.row.account_id;
            let jid = chat.row.jid.clone();
            let ctx2 = Arc::clone(&self.ctx);
            let cid = chat.row.id;
            let iw = Rc::downgrade(self);
            show_banner(
                "channel-secure-symbolic",
                "Matrix end-to-end encryption is enabled in this room and cannot be turned off once enabled.",
                vec![
                    (
                        "Devices",
                        Rc::new(move || ctx.open_trust(aid, &jid)),
                        "",
                    ),
                    (
                        "Got it",
                        Rc::new(move || {
                            let core = Arc::clone(&ctx2.core);
                            let iw2 = iw.clone();
                            ctx2.spawn_bg(
                                async move {
                                    let _ = core
                                        .chats
                                        .set_option(
                                            cid,
                                            "matrix_enc_lock_acknowledged",
                                            serde_json::Value::Bool(true),
                                        )
                                        .await;
                                },
                                move |_| {
                                    if let Some(i) = iw2.upgrade() {
                                        if let Some(fresh) = i.ctx.core.chats.get(cid)
                                            && i.chat.borrow().as_ref().is_some_and(|c| c.row.id == cid)
                                        {
                                            *i.chat.borrow_mut() = Some(fresh);
                                        }
                                        *i.last_banner_key.borrow_mut() = None;
                                        i.update_banner();
                                    }
                                },
                            );
                        }),
                        "",
                    ),
                ],
            );
        } else if chat.new_devices > 0 {
            let name = if chat.row.name.is_empty() {
                &chat.row.jid
            } else {
                &chat.row.name
            };
            let text = if chat.new_devices == 1 {
                format!("{name} has a new device. Check it if you want to be sure who reads your messages.")
            } else {
                format!(
                    "{name} has {} new devices. Check them if you want to be sure who reads your messages.",
                    chat.new_devices
                )
            };
            let ctx = Arc::clone(&self.ctx);
            let aid = chat.row.account_id;
            let jid = chat.row.jid.clone();
            show_banner(
                "ward-shield-warning-symbolic",
                &text,
                vec![(
                    "Review",
                    Rc::new(move || ctx.open_trust(aid, &jid)),
                    "suggested-action",
                )],
            );
        } else {
            self.banner.set_reveal_child(false);
        }
    }

    fn update_menu(&self) {
        let Some(ref chat) = *self.chat.borrow() else {
            return;
        };
        let menu = gio::Menu::new();
        let sec = gio::Menu::new();
        sec.append(Some("Details"), Some("chat.details"));
        sec.append(Some("Search"), Some("chat.search"));
        sec.append(Some("Re-sync history"), Some("chat.resync"));
        if chat.is_group() {
            sec.append(Some("Invite…"), Some("chat.invite"));
        }
        menu.append_section(None, &sec);

        let sec2 = gio::Menu::new();
        sec2.append(
            Some(if chat.row.pinned { "Unpin" } else { "Pin" }),
            Some("chat.pin"),
        );
        let now_ms = Local::now().timestamp_millis();
        if chat.is_muted(now_ms) {
            sec2.append(Some("Unmute"), Some("chat.unmute"));
        } else {
            let mute = gio::Menu::new();
            mute.append(Some("For an hour"), Some("chat.mute-hour"));
            mute.append(Some("For a day"), Some("chat.mute-day"));
            mute.append(Some("Until I unmute"), Some("chat.mute"));
            sec2.append_submenu(Some("Mute"), &mute);
        }
        sec2.append(
            Some(if chat.row.archived { "Unarchive" } else { "Archive" }),
            Some("chat.archive"),
        );
        menu.append_section(None, &sec2);

        let sec3 = gio::Menu::new();
        sec3.append(Some("Clear history…"), Some("chat.clear"));
        if chat.is_group() {
            sec3.append(Some("Leave group"), Some("chat.leave"));
        } else {
            sec3.append(Some("Close chat"), Some("chat.close"));
        }
        menu.append_section(None, &sec3);
        self.menu_button.set_menu_model(Some(&menu));
    }

    fn fill_encryption_popover(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let bx = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .margin_start(12)
            .margin_end(12)
            .margin_top(12)
            .margin_bottom(12)
            .width_request(300)
            .build();

        let state = if chat.encryption_state.is_empty() {
            "omemo"
        } else {
            chat.encryption_state.as_str()
        };
        let (_, _, title) = enc_badge(state);
        bx.append(
            &gtk::Label::builder()
                .label(title)
                .xalign(0.0)
                .css_classes(["heading"])
                .build(),
        );
        if !chat.encryption_reason.is_empty() {
            bx.append(
                &gtk::Label::builder()
                    .label(&chat.encryption_reason)
                    .xalign(0.0)
                    .wrap(true)
                    .css_classes(["dim-label"])
                    .build(),
            );
        } else if matches!(state, "pq" | "omemo" | "pgp" | "encrypted") {
            bx.append(
                &gtk::Label::builder()
                    .label("Only the people in this chat can read the messages, not the servers.")
                    .xalign(0.0)
                    .wrap(true)
                    .css_classes(["dim-label"])
                    .build(),
            );
        }

        let is_matrix = self
            .ctx
            .core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix);

        if is_matrix {
            let mx_enc = self.ctx.core.e2e.is_matrix_encrypted_room(&chat);
            if mx_enc {
                bx.append(
                    &gtk::Label::builder()
                        .label("Matrix E2EE (Megolm) is permanently enabled in this room and cannot be disabled.")
                        .xalign(0.0)
                        .wrap(true)
                        .css_classes(["dim-label"])
                        .build(),
                );
            } else {
                bx.append(
                    &gtk::Label::builder()
                        .label("This Matrix room is not encrypted. Enabling encryption is permanent and cannot be undone.")
                        .xalign(0.0)
                        .wrap(true)
                        .css_classes(["dim-label"])
                        .build(),
                );
                let enable_btn = gtk::Button::builder()
                    .label("Enable Room Encryption (Permanent)")
                    .css_classes(["suggested-action"])
                    .build();
                let ctx = Arc::clone(&self.ctx);
                let aid = chat.row.account_id;
                let room_id = chat.row.jid.clone();
                let cid = chat.row.id;
                let pop_w = self.enc_popover.downgrade();
                enable_btn.connect_clicked(move |_| {
                    if let Some(p) = pop_w.upgrade() {
                        p.popdown();
                    }
                    let core = Arc::clone(&ctx.core);
                    let rid = room_id.clone();
                    ctx.spawn_bg_res(
                        async move {
                            if let Some(mx) = core.backends.get_matrix(aid) {
                                mx.enable_room_encryption(&rid).await?;
                            }
                            core.chats.set_encryption(cid, "matrix_e2ee").await
                        },
                        |_| {},
                    );
                });
                bx.append(&enable_btn);
            }
        } else {
            let mut default_chat = chat.clone();
            default_chat.row.encryption = "default".to_string();
            let effective = self.ctx.core.e2e.effective_protocol(&default_chat);
            let eff_lbl = match effective {
                "pq" => "Ward PQ",
                "omemo2" => "OMEMO 2",
                "omemo-legacy" => "OMEMO (legacy)",
                "pgp" => "GPG/PGP",
                _ => "Off",
            };
            let def_label = format!("Default (Auto — {eff_lbl})");
            let mut choices: Vec<(&str, String)> = vec![("default", def_label)];
            if self.ctx.core.pq.available() || chat.row.encryption == "pq" {
                choices.push(("pq", "Ward PQ".to_string()));
            }
            if self.ctx.core.omemo.available() || chat.row.encryption == "omemo2" {
                choices.push(("omemo2", "OMEMO 2".to_string()));
            }
            if (self.ctx.core.omemo.available() && self.ctx.core.omemo.legacy_enabled())
                || matches!(chat.row.encryption.as_str(), "omemo" | "omemo-legacy")
            {
                choices.push(("omemo-legacy", "OMEMO (legacy)".to_string()));
            }
            if self.ctx.core.settings.get_bool("pgp.enabled") && !chat.is_group() {
                choices.push(("pgp", "GPG/PGP".to_string()));
            }
            choices.push(("plain", "Off".to_string()));

            let current = match chat.row.encryption.as_str() {
                "" => "default",
                "omemo" | "omemo-legacy" => "omemo-legacy",
                "pqxdh" | "spqr" => "pq",
                "off" => "plain",
                other => other,
            };

            let mut group: Option<gtk::CheckButton> = None;
            for (val, label) in choices {
                let b = gtk::CheckButton::builder().label(&label).build();
                if let Some(ref g) = group {
                    b.set_group(Some(g));
                } else {
                    group = Some(b.clone());
                }
                if current == val {
                    b.set_active(true);
                }
                let ctx = Arc::clone(&self.ctx);
                let cid = chat.row.id;
                let val_s = val.to_string();
                let pop_w = self.enc_popover.downgrade();
                b.connect_toggled(move |btn| {
                    if btn.is_active() {
                        let core = Arc::clone(&ctx.core);
                        let v = val_s.clone();
                        if let Some(p) = pop_w.upgrade() {
                            p.popdown();
                        }
                        ctx.spawn_bg_res(
                            async move { core.chats.set_encryption(cid, &v).await },
                            |_| {},
                        );
                    }
                });
                bx.append(&b);
            }
        }

        let dev = gtk::Button::builder()
            .label("Devices and keys…")
            .css_classes(["flat"])
            .build();
        {
            let pop_w = self.enc_popover.downgrade();
            let ctx = Arc::clone(&self.ctx);
            let aid = chat.row.account_id;
            let jid = chat.row.jid.clone();
            dev.connect_clicked(move |_| {
                if let Some(p) = pop_w.upgrade() {
                    p.popdown();
                }
                ctx.open_trust(aid, &jid);
            });
        }
        bx.append(&dev);
        self.enc_popover.set_child(Some(&bx));
    }

    fn refresh_scheduled(&self) {
        while let Some(ch) = self.scheduled_box.first_child() {
            self.scheduled_box.remove(&ch);
        }
        let Some(ref chat) = *self.chat.borrow() else {
            self.scheduled_box.set_visible(false);
            return;
        };
        let items: Vec<ScheduledRow> = self.ctx.core.messaging.scheduled_for(chat.row.id);
        if items.is_empty() {
            self.scheduled_box.set_visible(false);
            return;
        }
        for item in items {
            let btn = gtk::Button::builder()
                .css_classes(["flat", "scheduled-bubble"])
                .halign(gtk::Align::End)
                .tooltip_text("Click to edit, send now, or delete")
                .build();
            let col = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(3)
                .build();
            let hdr = gtk::Box::builder().spacing(5).build();
            hdr.append(&gtk::Image::builder().icon_name("alarm-symbolic").pixel_size(12).build());
            let when_str = Local
                .timestamp_millis_opt(item.send_at)
                .single()
                .map(|dt| dt.format("%b %d, %H:%M").to_string())
                .unwrap_or_default();
            hdr.append(
                &gtk::Label::builder()
                    .label(format!("Scheduled · {when_str}"))
                    .xalign(0.0)
                    .css_classes(["caption", "dim-label"])
                    .build(),
            );
            col.append(&hdr);
            col.append(
                &gtk::Label::builder()
                    .label(&item.text)
                    .xalign(0.0)
                    .wrap(true)
                    .wrap_mode(pango::WrapMode::WordChar)
                    .max_width_chars(60)
                    .css_classes(["message-text"])
                    .build(),
            );
            btn.set_child(Some(&col));
            let comp_opt = self.composer.borrow().clone();
            let it_clone = item.clone();
            btn.connect_clicked(move |_| {
                if let Some(ref comp) = comp_opt {
                    comp.edit_scheduled_dialog(&it_clone);
                }
            });
            self.scheduled_box.append(&btn);
        }
        self.scheduled_box.set_visible(true);
    }

    // ------------------------------------------------------------------ hover bar

    fn cancel_hover_timer(&self) {
        if let Some(id) = self.hover_hide_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
    }

    fn ensure_hover_bar(self: &Rc<Self>) {
        let mut quick: Vec<String> = self
            .ctx
            .core
            .settings
            .get("chats.quick_reactions")
            .as_ref()
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .take(3)
                    .collect()
            })
            .unwrap_or_default();
        if quick.is_empty() {
            quick = vec!["👍".into(), "❤️".into(), "😂".into()];
        }
        if *self.hover_quick.borrow() == quick {
            return;
        }
        while let Some(ch) = self.hover_bar.first_child() {
            self.hover_bar.remove(&ch);
        }

        for e in &quick {
            let b = gtk::Button::builder()
                .label(e)
                .css_classes(["flat"])
                .tooltip_text(format!("React with {e}"))
                .build();
            let iw = Rc::downgrade(self);
            let em = e.clone();
            b.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade()
                    && let Some(m) = i.hover_msg.borrow().clone()
                {
                    i.on_react(&m, &em);
                }
            });
            self.hover_bar.append(&b);
        }

        let more = gtk::MenuButton::builder()
            .icon_name("ward-react-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Add reaction")
            .build();
        {
            let iw = Rc::downgrade(self);
            let iw_close = Rc::downgrade(self);
            emoji_picker::attach_emoji_button(
                &more,
                Arc::clone(&self.ctx.core),
                Rc::new(move |e| {
                    if let Some(i) = iw.upgrade()
                        && let Some(m) = i.hover_msg.borrow().clone()
                    {
                        i.on_react(&m, e);
                    }
                }),
                Some(Rc::new(move || {
                    if let Some(i) = iw_close.upgrade() {
                        i.schedule_hover_hide();
                    }
                })),
            );
        }
        *self.hover_react_btn.borrow_mut() = Some(more.clone());
        self.hover_bar.append(&more);

        let reply = gtk::Button::builder()
            .icon_name("ward-reply-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Reply")
            .build();
        {
            let iw = Rc::downgrade(self);
            reply.connect_clicked(move |_| {
                if let Some(i) = iw.upgrade()
                    && let Some(m) = i.hover_msg.borrow().clone()
                    && let Some(ref c) = *i.composer.borrow()
                {
                    c.start_reply(&m);
                }
            });
        }
        self.hover_bar.append(&reply);
        *self.hover_quick.borrow_mut() = quick;
    }

    fn hover_picker_open(&self) -> bool {
        self.hover_react_btn
            .borrow()
            .as_ref()
            .is_some_and(|b| b.is_active())
    }

    fn on_pill_hover(self: &Rc<Self>, inside: bool) {
        self.pill_hovered.set(inside);
        if inside {
            self.cancel_hover_timer();
        } else {
            self.schedule_hover_hide();
        }
    }

    fn schedule_hover_hide(self: &Rc<Self>) {
        self.cancel_hover_timer();
        let iw = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(30), move || {
            if let Some(i) = iw.upgrade() {
                *i.hover_hide_timer.borrow_mut() = None;
                if i.row_hovered.get() || i.pill_hovered.get() || i.hover_picker_open() {
                    return;
                }
                i.hide_hover_bar();
            }
        });
        *self.hover_hide_timer.borrow_mut() = Some(id);
    }

    fn hide_hover_bar(&self) {
        self.cancel_hover_timer();
        if let Some(btn) = self.hover_react_btn.borrow().as_ref()
            && btn.is_active()
        {
            btn.popdown();
        }
        self.row_hovered.set(false);
        self.pill_hovered.set(false);
        if let Some(prev) = self.hover_row.borrow_mut().take() {
            prev.row.remove_css_class("hovered");
        }
        *self.hover_msg.borrow_mut() = None;
        self.hover_bar.set_opacity(0.0);
        self.hover_bar.set_sensitive(false);
        self.hover_bar.set_can_target(false);
        self.hover_bar.set_visible(false);
    }

    // ------------------------------------------------------------------ search

    fn on_search_closed(self: &Rc<Self>) {
        self.search_seq.set(self.search_seq.get().wrapping_add(1));
        if let Some(id) = self.search_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if !self.search_entry.text().is_empty() {
            self.search_entry.set_text("");
        }
        while let Some(ch) = self.results_list.first_child() {
            self.results_list.remove(&ch);
        }
        self.stack.set_visible_child_name("messages");
        self.update_empty();
    }

    fn on_search_changed(self: &Rc<Self>, text: &str) {
        if let Some(id) = self.search_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if text.trim().is_empty() || self.chat.borrow().is_none() {
            self.search_seq.set(self.search_seq.get().wrapping_add(1));
            self.stack.set_visible_child_name("messages");
            self.update_empty();
            return;
        }
        let iw = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(120), move || {
            if let Some(i) = iw.upgrade() {
                *i.search_timer.borrow_mut() = None;
                i.run_search_now();
            }
        });
        *self.search_timer.borrow_mut() = Some(id);
    }

    fn run_search_now(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let chat_id = chat.row.id;
        let query = self.search_entry.text().trim().to_string();
        if query.is_empty() {
            return;
        }
        let seq = self.search_seq.get().wrapping_add(1);
        self.search_seq.set(seq);

        if self.server_search_btn.is_active()
            && let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id)
        {
            let room_id = chat.row.jid.clone();
            let account_id = chat.row.account_id;
            let iw = Rc::downgrade(self);
            let core_c = Arc::clone(&self.ctx.core);
            self.ctx.spawn_bg(
                async move {
                    let req = ward_matrix::rooms::SearchRoomEventsRequest {
                        search_term: query,
                        keys: Vec::new(),
                        filter: Some(serde_json::json!({
                            "rooms": [room_id],
                            "limit": 30,
                        })),
                        order_by: Some("recent".to_string()),
                        next_batch: None,
                    };
                    let val = mx.search_room_events(&req).await.ok();
                    let mut hits = Vec::new();
                    if let Some(v) = val
                        && let Some(arr) = v["search_categories"]["room_events"]["results"].as_array()
                    {
                        for item in arr {
                            let ev = &item["result"];
                            let body = ev["content"]["body"].as_str().unwrap_or_default().to_string();
                            let sender = ev["sender"].as_str().unwrap_or_default().to_string();
                            let ts = ev["origin_server_ts"].as_i64().unwrap_or(0);
                            let eid = ev["event_id"].as_str().unwrap_or_default().to_string();
                            let local_id = core_c
                                .db
                                .run(move |db| db.find_message_by_ref(chat_id, &eid, None, None))
                                .await
                                .ok()
                                .flatten()
                                .map(|m| m.id)
                                .unwrap_or(0);
                            hits.push(SearchHit {
                                message_id: local_id,
                                chat_id,
                                sender,
                                direction: 0,
                                timestamp: ts,
                                body: body.clone(),
                                is_markdown: false,
                                snippet: body,
                                chat_name: String::new(),
                                chat_jid: String::new(),
                                chat_type: String::new(),
                                account_id,
                            });
                        }
                    }
                    hits
                },
                move |hits| {
                    if let Some(i) = iw.upgrade()
                        && i.search_seq.get() == seq
                        && i.search_bar.is_search_mode()
                    {
                        i.apply_search_results(hits);
                    }
                },
            );
            return;
        }

        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let iw = Rc::downgrade(self);
        ctx.spawn_bg(
            async move {
                core
                    .search
                    .search(&query, Some(chat_id), 100)
                    .await
                    .unwrap_or_default()
            },
            move |hits| {
                if let Some(i) = iw.upgrade()
                    && i.search_seq.get() == seq
                    && i.search_bar.is_search_mode()
                {
                    i.apply_search_results(hits);
                }
            },
        );
    }

    fn apply_search_results(&self, hits: Vec<SearchHit>) {
        while let Some(ch) = self.results_list.first_child() {
            self.results_list.remove(&ch);
        }
        if hits.is_empty() {
            let row = adw::ActionRow::builder()
                .title("Nothing found")
                .sensitive(false)
                .build();
            self.results_list.append(&row);
            self.stack.set_visible_child_name("results");
            return;
        }
        let settings = &self.ctx.core.settings;
        for h in hits {
            let esc = widgets::escape(&h.snippet)
                .replace('\u{0002}', "<b>")
                .replace('\u{0003}', "</b>");
            let who = if h.direction == 1 { "You" } else { &h.sender };
            let sub = format!(
                "{} · {} {}",
                widgets::escape(who),
                widgets::day_label(h.timestamp),
                widgets::clock(h.timestamp, settings, None)
            );
            let row = adw::ActionRow::builder()
                .title(&esc)
                .subtitle(&sub)
                .activatable(true)
                .title_lines(3)
                .name(h.message_id.to_string())
                .build();
            self.results_list.append(&row);
        }
        self.stack.set_visible_child_name("results");
    }

    // ------------------------------------------------------------------ chat & message actions

    fn resync_history(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        tracing::info!(
            chat_id = chat.row.id,
            account_id = chat.row.account_id,
            jid = %chat.row.jid,
            "resync_history clicked"
        );
        let Some(backend) = self.ctx.core.backends.get(chat.row.account_id) else {
            self.ctx.toast("Not connected");
            return;
        };
        if !backend.online() {
            self.ctx.toast("Not connected");
            return;
        }
        match backend {
            AccountBackend::Xmpp(sess) => {
                let archive = chat.is_group().then_some(chat.row.jid.as_str());
                if !self.ctx.core.history.supported(&sess, archive) {
                    self.ctx.toast("This server has no message archive");
                    return;
                }
                let ctx = Arc::clone(&self.ctx);
                let core = Arc::clone(&ctx.core);
                let c2 = Arc::clone(&ctx);
                let cid = chat.row.id;
                let iw = Rc::downgrade(self);
                ctx.spawn_bg_res(
                    async move { core.history.resync_chat(&sess, &chat).await },
                    move |pages| {
                        tracing::info!(pages, "resync_history (XMPP) finished");
                        if let Some(inner) = iw.upgrade()
                            && inner.chat.borrow().as_ref().is_some_and(|c| c.row.id == cid)
                        {
                            inner.open_chat(cid, None);
                        }
                        c2.toast(&format!("XMPP history re-synced ({pages} page(s))"));
                    },
                );
            }
            AccountBackend::Matrix(mx) => {
                let ctx = Arc::clone(&self.ctx);
                let core = Arc::clone(&ctx.core);
                let aid = chat.row.account_id;
                let cid = chat.row.id;
                let room_id = chat.row.jid.clone();
                let c2 = Arc::clone(&ctx);
                let iw = Rc::downgrade(self);
                core.chats.reset_remote_exhausted(cid);
                ctx.spawn_bg(
                    async move {
                        let room_res = mx.resync_room(&room_id, 100).await;
                        let mut rep = core.resync_history(Some(aid)).await;
                        match room_res {
                            Ok((room_msgs, room_keys)) => {
                                rep.matrix_messages += room_msgs;
                                rep.restored_keys += room_keys;
                            }
                            Err(e) => rep.errors.push(format!("Room sync: {e}")),
                        }
                        rep
                    },
                    move |rep| {
                        tracing::info!(
                            account_id = aid,
                            matrix_messages = rep.matrix_messages,
                            restored_keys = rep.restored_keys,
                            errors = ?rep.errors,
                            "resync_history (Matrix) finished"
                        );
                        if let Some(inner) = iw.upgrade()
                            && inner.chat.borrow().as_ref().is_some_and(|c| c.row.id == cid)
                        {
                            inner.open_chat(cid, None);
                        }
                        if !rep.errors.is_empty() {
                            c2.toast(&format!(
                                "Matrix sync finished with errors: {}",
                                rep.errors.join("; ")
                            ));
                        } else {
                            c2.toast(&format!(
                                "Matrix history synced ({} messages, {} keys)",
                                rep.matrix_messages, rep.restored_keys
                            ));
                        }
                    },
                );
            }
        }
    }

    fn mute_chat(&self, chat_id: i64, seconds: i64) {
        let until = if seconds < 0 {
            -1
        } else if seconds == 0 {
            0
        } else {
            Local::now().timestamp_millis() + seconds * 1000
        };
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        ctx.spawn_bg_res(
            async move { core.chats.set_muted(chat_id, until).await },
            |_| {},
        );
    }

    fn clear_history(self: &Rc<Self>, chat: &ChatRuntime) {
        let check = gtk::CheckButton::builder()
            .label("Also forget this contact's encryption keys")
            .visible(!chat.is_group())
            .build();
        let bx = gtk::ListBox::builder().css_classes(["boxed-list"]).build();
        bx.append(&check);

        let ctx = Arc::clone(&self.ctx);
        let ch = chat.clone();
        let iw = Rc::downgrade(self);
        widgets::alert(
            Some(&self.root),
            "Clear history?",
            "Messages are deleted from this computer only.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("clear", "Clear", adw::ResponseAppearance::Destructive),
            ],
            Some(&bx),
            move |resp| {
                if resp == "clear" {
                    let forget_keys = check.is_active() && !ch.is_group();
                    let core = Arc::clone(&ctx.core);
                    let cid = ch.row.id;
                    let aid = ch.row.account_id;
                    let jid = ch.row.jid.clone();
                    ctx.spawn_bg_res(
                        async move {
                            core.chats.clear_history(cid).await?;
                            if forget_keys {
                                if let Some(acc) = core.accounts.get(aid) {
                                    let own = ward_storage::util::bare_jid(&acc.row.jid);
                                    let _ = core.omemo.forget_contact(aid, &own, &jid).await;
                                }
                                let _ = core.pq.forget_contact(aid, &jid).await;
                                let jid_c = jid.clone();
                                let _ = core
                                    .db
                                    .run(move |db| db.pgp_delete_keys_for_jid(aid, &jid_c))
                                    .await;
                            }
                            Ok(())
                        },
                        move |_| {
                            if let Some(i) = iw.upgrade() {
                                i.all_messages.borrow_mut().clear();
                                i.view_store.remove_all();
                                i.view_offset.set(0);
                                i.update_empty();
                            }
                        },
                    );
                }
            },
        );
    }

    fn leave_group(self: &Rc<Self>, chat: &ChatRuntime) {
        let name = if chat.row.name.is_empty() {
            &chat.row.jid
        } else {
            &chat.row.name
        };
        let ctx = Arc::clone(&self.ctx);
        let ch = chat.clone();
        let iw = Rc::downgrade(self);
        widgets::alert(
            Some(&self.root),
            &format!("Leave {name}?"),
            "You stop getting its messages. You can join again later if the group allows it.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("leave", "Leave", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "leave" {
                    let room = ch.row.jid.clone();
                    let core = Arc::clone(&ctx.core);
                    if core
                        .accounts
                        .get(ch.row.account_id)
                        .is_some_and(|a| a.row.protocol == Protocol::Matrix)
                    {
                        if let Some(mx) = core.backends.get_matrix(ch.row.account_id).filter(|m| m.online()) {
                            ctx.spawn_bg_res(
                                async move { mx.leave_room(&room).await },
                                move |_| {
                                    if let Some(i) = iw.upgrade() {
                                        i.clear_view();
                                    }
                                },
                            );
                        } else {
                            ctx.toast("Not connected");
                        }
                    } else if let Some(sess) = ctx.core.sessions.get(ch.row.account_id) {
                        ctx.spawn_bg_res(
                            async move { core.muc.leave(&sess, &room, true).await },
                            move |_| {
                                if let Some(i) = iw.upgrade() {
                                    i.clear_view();
                                }
                            },
                        );
                    }
                }
            },
        );
    }

    fn rejoin_group(self: &Rc<Self>, chat: &ChatRuntime) {
        tracing::info!(
            chat_id = chat.row.id,
            account_id = chat.row.account_id,
            jid = %chat.row.jid,
            "rejoin_group clicked"
        );
        if self
            .ctx
            .core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix)
        {
            if let Some(mx) = self
                .ctx
                .core
                .backends
                .get_matrix(chat.row.account_id)
                .filter(|m| m.online())
            {
                let room = chat.row.jid.clone();
                let via = via_from_room(&room);
                let chat_id = chat.row.id;
                let ctx = Arc::clone(&self.ctx);
                let iw = Rc::downgrade(self);
                self.ctx.spawn_bg(
                    async move { mx.join_room_with_via(&room, &via).await },
                    move |res| match res {
                        Ok((joined_id, _)) => {
                            tracing::info!(chat_id, room_id = %joined_id, "rejoin_group succeeded");
                            ctx.toast("Joined room");
                            if let Some(i) = iw.upgrade() {
                                if let Some(fresh) = i.ctx.core.chats.get(chat_id)
                                    && i.chat.borrow().as_ref().is_some_and(|c| c.row.id == chat_id)
                                {
                                    *i.chat.borrow_mut() = Some(fresh);
                                }
                                *i.last_banner_key.borrow_mut() = None;
                                i.update_header();
                                i.update_banner();
                            }
                        }
                        Err(e) => {
                            tracing::warn!(chat_id, error = %e, "rejoin_group failed");
                            ctx.toast(&e.to_string());
                        }
                    },
                );
            } else {
                self.ctx.toast("Not connected");
            }
            return;
        }
        if let Some(sess) = self.ctx.core.sessions.get(chat.row.account_id) {
            let room = chat.row.jid.clone();
            let nick = chat.our_nick.clone();
            let chat_id = chat.row.id;
            let ctx = Arc::clone(&self.ctx);
            let core = Arc::clone(&ctx.core);
            let iw = Rc::downgrade(self);
            self.ctx.spawn_bg(
                async move { core.muc.join(&sess, &room, &nick, "", true).await },
                move |res| match res {
                    Ok(_) => {
                        tracing::info!(chat_id, "rejoin_group (XMPP) succeeded");
                        ctx.toast("Joined room");
                        if let Some(i) = iw.upgrade() {
                            if let Some(fresh) = i.ctx.core.chats.get(chat_id)
                                && i.chat.borrow().as_ref().is_some_and(|c| c.row.id == chat_id)
                            {
                                *i.chat.borrow_mut() = Some(fresh);
                            }
                            *i.last_banner_key.borrow_mut() = None;
                            i.update_header();
                            i.update_banner();
                        }
                    }
                    Err(e) => {
                        tracing::warn!(chat_id, error = %e, "rejoin_group (XMPP) failed");
                        ctx.toast(&e.to_string());
                    }
                },
            );
        } else {
            self.ctx.toast("Not connected");
        }
    }

    fn invite_dialog(&self, chat: &ChatRuntime) {
        let entry = gtk::Entry::builder()
            .placeholder_text("user@example.org")
            .build();
        let ctx = Arc::clone(&self.ctx);
        let ch = chat.clone();
        let entry_c = entry.clone();
        widgets::alert(
            Some(&self.root),
            "Invite to group",
            "Enter the JID of the contact to invite:",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("invite", "Invite", adw::ResponseAppearance::Suggested),
            ],
            Some(&entry),
            move |resp| {
                let jid = entry_c.text().trim().to_string();
                if resp == "invite" && !jid.is_empty()
                    && let Some(sess) = ctx.core.sessions.get(ch.row.account_id)
                {
                    let room = ch.row.jid.clone();
                    let c2 = Arc::clone(&ctx);
                    let core = Arc::clone(&ctx.core);
                    let j_lbl = jid.clone();
                    ctx.spawn_bg_res(
                        async move { core.muc.invite(&sess, &room, &jid, "", true).await },
                        move |_| c2.toast(&format!("Invited {j_lbl}")),
                    );
                }
            },
        );
    }

    fn accept_request(&self) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        ctx.spawn_bg_res(
            async move { core.accept_request(chat.row.account_id, &chat.row.jid).await },
            |_| {},
        );
    }

    fn block_request(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let check = gtk::CheckButton::builder().label("Report as spam").build();
        let ctx = Arc::clone(&self.ctx);
        let iw = Rc::downgrade(self);
        widgets::alert(
            Some(&self.root),
            &format!("Block {}?", chat.row.jid),
            "You won't get messages or requests from them.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("block", "Block", adw::ResponseAppearance::Destructive),
            ],
            Some(&check),
            move |resp| {
                if resp == "block" {
                    let core = Arc::clone(&ctx.core);
                    let aid = chat.row.account_id;
                    let jid = chat.row.jid.clone();
                    ctx.spawn_bg_res(
                        async move { core.decline_request(aid, &jid, true).await },
                        move |_| {
                            if let Some(i) = iw.upgrade() {
                                i.clear_view();
                            }
                        },
                    );
                }
            },
        );
    }

    fn delete_for_all(&self, m: &MessageView) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let do_retract = {
            let ctx = Arc::clone(&self.ctx);
            let ch = chat.clone();
            let msg = m.clone();
            move || {
                let core = Arc::clone(&ctx.core);
                let ch2 = ch.clone();
                let m2 = msg.clone();
                ctx.spawn_bg_res(
                    async move { core.messaging.retract(&ch2, &m2).await },
                    |_| {},
                );
            }
        };
        if !self.ctx.core.settings.get_bool("chats.confirm_delete") {
            do_retract();
            return;
        }
        widgets::alert(
            Some(&self.root),
            "Delete for everyone?",
            "The message is deleted on all devices. Apps that don't support deleting keep showing it.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("delete", "Delete", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "delete" {
                    do_retract();
                }
            },
        );
    }

    fn moderate_message(&self, m: &MessageView) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(sid) = m.row.stanza_id.clone() else {
            self.ctx.toast("Message has no stanza ID to moderate");
            return;
        };
        let entry = gtk::Entry::builder()
            .placeholder_text("Reason (optional)")
            .build();
        let ctx = Arc::clone(&self.ctx);
        let entry_c = entry.clone();
        widgets::alert(
            Some(&self.root),
            "Remove this message?",
            "It is removed for everyone in the group.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("remove", "Remove", adw::ResponseAppearance::Destructive),
            ],
            Some(&entry),
            move |resp| {
                if resp == "remove"
                    && let Some(sess) = ctx.core.sessions.get(chat.row.account_id)
                {
                    let reason = entry_c.text().trim().to_string();
                    let room = chat.row.jid.clone();
                    let core = Arc::clone(&ctx.core);
                    ctx.spawn_bg_res(
                        async move { core.muc.moderate(&sess, &room, &sid, &reason).await },
                        |_| {},
                    );
                }
            },
        );
    }

    fn forward_message_dialog(&self, m: &MessageView) {
        let Some(src_chat) = self.chat.borrow().clone() else {
            return;
        };
        // Built-in chat picker that forwards attachments as real encrypted HTTP uploads!
        let chats: Vec<ChatRuntime> = self
            .ctx
            .core
            .chats
            .list()
            .into_iter()
            .filter(|c| !c.row.is_request && !c.row.archived)
            .collect();
        let dlg = adw::Dialog::builder()
            .title("Forward to…")
            .content_width(360)
            .content_height(420)
            .build();
        let tv = adw::ToolbarView::new();
        tv.add_top_bar(&adw::HeaderBar::new());
        let lb = gtk::ListBox::builder()
            .css_classes(["boxed-list"])
            .selection_mode(gtk::SelectionMode::None)
            .margin_start(12)
            .margin_end(12)
            .margin_top(12)
            .margin_bottom(12)
            .build();
        for dest in chats {
            let name = if dest.row.name.is_empty() {
                &dest.row.jid
            } else {
                &dest.row.name
            };
            let row = adw::ActionRow::builder()
                .title(widgets::escape(name))
                .subtitle(widgets::escape(&dest.row.jid))
                .activatable(true)
                .build();
            let ctx = Arc::clone(&self.ctx);
            let msg = m.clone();
            let src_aid = src_chat.row.account_id;
            let dlg_w = dlg.downgrade();
            let dest_c = dest.clone();
            let dest_label = name.to_string();
            row.connect_activated(move |_| {
                if let Some(d) = dlg_w.upgrade() {
                    d.close();
                }
                let c2 = Arc::clone(&ctx);
                let c3 = Arc::clone(&ctx);
                let core = Arc::clone(&ctx.core);
                let m2 = msg.clone();
                let dc = dest_c.clone();
                let lbl = dest_label.clone();
                c2.spawn_bg_res(
                    async move {
                        if !m2.attachments.is_empty() {
                            let urls: HashSet<&str> = m2
                                .attachments
                                .iter()
                                .filter(|a| !a.url.is_empty())
                                .map(|a| a.url.as_str())
                                .collect();
                            let caption = if urls.contains(m2.row.body.trim()) {
                                String::new()
                            } else {
                                m2.row.body.clone()
                            };
                            let mut sent_any = false;
                            for (i, att) in m2.attachments.iter().enumerate() {
                                let local = (!att.local_path.is_empty()
                                    && std::path::Path::new(&att.local_path).exists())
                                .then(|| PathBuf::from(&att.local_path));
                                let path = match local {
                                    Some(p) => Some(p),
                                    None if !att.url.is_empty() => {
                                        core.files.download_attachment(att, src_aid).await.ok()
                                    }
                                    None => None,
                                };
                                if let Some(p) = path {
                                    let cap = if i == 0 { caption.as_str() } else { "" };
                                    core.files.send_file(&dc, &p, cap, false).await?;
                                    sent_any = true;
                                }
                            }
                            if sent_any {
                                return Ok(());
                            }
                        }
                        let text = if !m2.row.body.is_empty() {
                            m2.row.body.clone()
                        } else {
                            m2.attachments
                                .iter()
                                .filter(|a| !a.url.is_empty())
                                .map(|a| a.url.as_str())
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                        if !text.is_empty() {
                            core
                                .messaging
                                .send_text(&dc, &text, None, false)
                                .await?;
                        }
                        Ok(())
                    },
                    move |_| c3.toast(&format!("Forwarded to {lbl}")),
                );
            });
            lb.append(&row);
        }
        let sc = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&lb)
            .build();
        tv.set_content(Some(&sc));
        dlg.set_child(Some(&tv));
        dlg.present(Some(&self.root));
    }

    fn show_message_details_dialog(&self, m: &MessageView) {
        let Some(ref ch) = *self.chat.borrow() else {
            return;
        };
        self.ctx.open_message_details(ch.row.id, m.row.id);
    }

    fn highlight_msg(self: &Rc<Self>, target_id: i64) {
        if let Some(id) = self.highlight_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        let old = self.highlight_id.get();
        self.highlight_id.set(target_id);
        for mid in [old, target_id] {
            if let Some(r) = self.rows_by_msg_id.borrow().get(&mid).cloned() {
                r.update_highlight();
            }
        }
        let idx_opt = self
            .all_messages
            .borrow()
            .iter()
            .position(|m| m.row.id == target_id);
        if let Some(idx) = idx_opt {
            self.stick.set(false);
            let cur_off = self.view_offset.get();
            let cur_end = cur_off + self.view_store.n_items() as usize;
            if idx < cur_off || idx >= cur_end {
                self.reset_view_window(false, Some(idx));
            }
            let rel = idx.saturating_sub(self.view_offset.get()) as u32;
            self.list_view
                .scroll_to(rel, gtk::ListScrollFlags::FOCUS, None);
        }

        let iw = Rc::downgrade(self);
        let tid = glib::timeout_add_local_once(Duration::from_millis(2500), move || {
            if let Some(i) = iw.upgrade() {
                *i.highlight_timer.borrow_mut() = None;
                if i.highlight_id.get() == target_id {
                    i.highlight_id.set(0);
                    if let Some(r) = i.rows_by_msg_id.borrow().get(&target_id).cloned() {
                        r.update_highlight();
                    }
                }
            }
        });
        *self.highlight_timer.borrow_mut() = Some(tid);
    }
}

impl RowHost for ConvInner {
    fn ctx(&self) -> &Arc<AppContext> {
        &self.ctx
    }

    fn chat(&self) -> Option<ChatRuntime> {
        self.chat.borrow().clone()
    }

    fn first_unread_id(&self) -> i64 {
        self.first_unread_id.get()
    }

    fn highlight_id(&self) -> i64 {
        self.highlight_id.get()
    }

    fn is_selected(&self, msg_id: i64) -> bool {
        self.selected_ids.borrow().contains(&msg_id)
    }

    fn mention_names(&self) -> HashSet<String> {
        let Some(ref chat) = *self.chat.borrow() else {
            return HashSet::new();
        };
        if !chat.is_group() {
            return HashSet::new();
        }
        self.ctx
            .core
            .muc
            .list_occupants(chat.row.account_id, &chat.row.jid)
            .into_iter()
            .map(|o| o.nick)
            .collect()
    }

    fn display_name(&self, m: &MessageView) -> String {
        if m.row.direction == 1
            && let Some(ref chat) = *self.chat.borrow()
            && !chat.is_group()
        {
            return self
                .ctx
                .core
                .accounts
                .get(chat.row.account_id)
                .map(|a| a.display_name())
                .unwrap_or_else(|| "Me".to_string());
        }
        if !m.sender_name.is_empty() {
            m.sender_name.clone()
        } else {
            m.row.sender.clone()
        }
    }

    fn avatar_path(&self, m: &MessageView) -> String {
        let Some(ref chat) = *self.chat.borrow() else {
            return String::new();
        };
        if m.row.direction == 1 {
            if let Some(acc) = self.ctx.core.accounts.get(chat.row.account_id) {
                if !acc.avatar.is_empty() {
                    return acc.avatar;
                }
                if acc.row.protocol == Protocol::Matrix
                    && let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id)
                {
                    return mx.member_avatar_for_ui(chat.row.id, &chat.row.jid, &acc.row.jid);
                }
            }
            return String::new();
        }
        if let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) {
            if !chat.is_group() && !chat.avatar.is_empty() {
                return chat.avatar.clone();
            }
            let sender_uid = if !m.row.sender_jid.is_empty() {
                m.row.sender_jid.as_str()
            } else if m.row.sender.starts_with('@') {
                m.row.sender.as_str()
            } else {
                ""
            };
            if !sender_uid.is_empty() {
                let av = mx.member_avatar_for_ui(chat.row.id, &chat.row.jid, sender_uid);
                if !av.is_empty() {
                    return av;
                }
            }
            return chat.avatar.clone();
        }
        if chat.is_group() {
            if let Some(occ) = self
                .ctx
                .core
                .muc
                .room(chat.row.account_id, &chat.row.jid)
                .and_then(|r| r.by_nick.get(&m.row.sender).cloned())
                && !occ.avatar.is_empty()
            {
                return occ.avatar;
            }
            if !m.row.sender_jid.is_empty() {
                return self
                    .ctx
                    .core
                    .roster
                    .contacts
                    .get(chat.row.account_id, &m.row.sender_jid)
                    .map(|c| c.avatar)
                    .unwrap_or_default();
            }
            return String::new();
        }
        chat.avatar.clone()
    }

    fn previous(&self, msg_id: i64) -> Option<MessageView> {
        let msgs = self.all_messages.borrow();
        let idx = msgs.iter().position(|m| m.row.id == msg_id)?;
        if idx > 0 {
            Some(msgs[idx - 1].clone())
        } else {
            None
        }
    }

    fn on_row_hover(&self, row: &Rc<MessageRow>, inside: bool) {
        if !inside {
            if self
                .hover_row
                .borrow()
                .as_ref()
                .is_some_and(|hr| Rc::ptr_eq(hr, row))
            {
                self.row_hovered.set(false);
                if let Some(i) = self.self_weak.borrow().upgrade() {
                    i.schedule_hover_hide();
                }
            }
            return;
        }
        // Lock quick-reaction bar to the active message while its emoji picker is open.
        if self.hover_picker_open()
            && self
                .hover_row
                .borrow()
                .as_ref()
                .is_some_and(|hr| !Rc::ptr_eq(hr, row))
        {
            return;
        }
        let Some(msg) = row.message() else {
            self.hide_hover_bar();
            return;
        };
        if msg.row.retracted > 0 || msg.row.kind == "status" {
            self.hide_hover_bar();
            return;
        }
        self.cancel_hover_timer();
        let prev = self.hover_row.borrow().clone();
        if let Some(prev) = prev
            && !Rc::ptr_eq(&prev, row)
        {
            prev.row.remove_css_class("hovered");
        }
        *self.hover_row.borrow_mut() = Some(Rc::clone(row));
        *self.hover_msg.borrow_mut() = Some(msg);
        self.row_hovered.set(true);
        row.row.add_css_class("hovered");

        if let Some(i) = self.self_weak.borrow().upgrade() {
            i.ensure_hover_bar();
        }
        self.hover_bar.set_can_target(true);
        self.hover_bar.set_visible(true);
        self.hover_bar.set_opacity(1.0);
        self.hover_bar.set_sensitive(true);
        self.list_overlay.queue_allocate();
    }

    fn on_right_click(&self, row: &Rc<MessageRow>, m: &MessageView, x: f64, y: f64) {
        if m.row.kind == "status" {
            return;
        }
        let Some(ref chat) = *self.chat.borrow() else {
            return;
        };
        *self.menu_msg.borrow_mut() = Some(m.clone());
        let sel = selected_text(row.widget().upcast_ref());
        *self.menu_selection.borrow_mut() = sel.clone();

        let menu = gio::Menu::new();
        let sec = gio::Menu::new();
        if m.row.retracted == 0 {
            sec.append(Some("Reply"), Some("msg.reply"));
            if let Some(ref ch) = *self.chat.borrow()
                && self
                    .ctx
                    .core
                    .accounts
                    .get(ch.row.account_id)
                    .is_some_and(|a| a.row.protocol == Protocol::Matrix)
            {
                sec.append(Some("Reply in thread"), Some("msg.reply-thread"));
            }
            if !m.row.body.is_empty() {
                if !sel.is_empty() {
                    sec.append(Some("Copy selection"), Some("msg.copy"));
                    sec.append(Some("Copy message"), Some("msg.copy-message"));
                } else {
                    sec.append(Some("Copy text"), Some("msg.copy"));
                }
                sec.append(Some("Quote"), Some("msg.quote"));
            }
            sec.append(Some("Forward…"), Some("msg.forward"));
            if chat.is_group() && m.row.stanza_id.is_some() {
                sec.append(Some("Copy link"), Some("msg.copy-link"));
            }
        }
        menu.append_section(None, &sec);

        if !m.attachments.is_empty() && m.row.retracted == 0 {
            let att_sec = gio::Menu::new();
            let many = m.attachments.len() > 1;
            for (i, att) in m.attachments.iter().enumerate() {
                let name = if att.name.is_empty() { "file" } else { &att.name };
                let save_lbl = if many {
                    format!("Save “{name}” as…")
                } else {
                    "Save as…".to_string()
                };
                let open_lbl = if many {
                    format!("Open “{name}”")
                } else {
                    "Open".to_string()
                };
                att_sec.append(Some(&save_lbl), Some(&format!("msg.save-attachment({i})")));
                att_sec.append(Some(&open_lbl), Some(&format!("msg.open-attachment({i})")));
            }
            menu.append_section(None, &att_sec);
        }

        let sec2 = gio::Menu::new();
        if m.row.direction == 1
            && m.row.retracted == 0
            && matches!(m.row.kind.as_str(), "text" | "me")
        {
            sec2.append(Some("Edit"), Some("msg.edit"));
        }
        sec2.append(Some("Delete for me"), Some("msg.delete-me"));
        if m.row.direction == 1 && m.row.retracted == 0 {
            sec2.append(Some("Delete for everyone"), Some("msg.delete-all"));
        } else if chat.is_group() && m.row.retracted == 0 && chat.our_role == "moderator" {
            sec2.append(Some("Remove as moderator…"), Some("msg.moderate"));
        }
        menu.append_section(None, &sec2);

        let sec3 = gio::Menu::new();
        let is_matrix = self
            .ctx
            .core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix);
        if is_matrix && m.row.stanza_id.is_some() {
            sec3.append(Some("Pin / Unpin message"), Some("msg.toggle-pin"));
            sec3.append(Some("View event source…"), Some("msg.view-source"));
            if m.row.direction == 0 {
                sec3.append(Some("Report message…"), Some("msg.report"));
            }
        }
        sec3.append(Some("Select"), Some("msg.select"));
        sec3.append(Some("Message details"), Some("msg.details"));
        menu.append_section(None, &sec3);

        let pop = gtk::PopoverMenu::from_model(Some(&menu));
        pop.set_has_arrow(false);
        if let Some(pt) = row
            .widget()
            .compute_point(&self.list_overlay, &graphene::Point::new(x as f32, y as f32))
        {
            pop.set_parent(&self.list_overlay);
            pop.set_pointing_to(Some(&gdk::Rectangle::new(
                pt.x().round() as i32,
                pt.y().round() as i32,
                1,
                1,
            )));
        } else {
            pop.set_parent(row.widget());
            pop.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        }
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

    fn on_link(&self, uri: &str, text: &str) -> bool {
        let low = uri.to_ascii_lowercase();
        if low.starts_with("xmpp:")
            || low.starts_with("matrix:")
            || low.starts_with("https://matrix.to/#/")
            || low.starts_with("http://matrix.to/#/")
        {
            self.ctx.open_uri(uri);
            return true;
        }
        let shown = text.trim();
        if !shown.is_empty()
            && shown.contains('.')
            && !shown.contains(' ')
            && !uri.to_ascii_lowercase().contains(&shown.to_ascii_lowercase())
        {
            let ctx = Arc::clone(&self.ctx);
            let uri_owned = uri.to_string();
            widgets::alert(
                Some(&self.root),
                "Open this link?",
                &format!("The link text says “{shown}” but it opens\n{uri}"),
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("open", "Open", adw::ResponseAppearance::Suggested),
                ],
                None::<&gtk::Widget>,
                move |resp| {
                    if resp == "open" {
                        ctx.open_uri(&uri_owned);
                    }
                },
            );
            return true;
        }
        false
    }

    fn on_code_copy(&self, _code: &str) {
        self.ctx.toast("Code Copied!");
    }

    fn on_task_toggle(&self, m: &MessageView, task_idx: usize) {
        if m.row.retracted > 0 {
            return;
        }
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let cid = m.row.chat_id;
        let mid = m.row.id;
        ctx.spawn_bg_res(
            async move {
                core
                    .messaging
                    .toggle_task_checkbox(cid, mid, task_idx)
                    .await
            },
            |_| {},
        );
    }

    fn on_react(&self, m: &MessageView, emoji: &str) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let msg = m.clone();
        let em = emoji.to_string();
        ctx.spawn_bg_res(
            async move { core.messaging.react(&chat, &msg, &em).await },
            |_| {},
        );
    }

    fn on_retry(&self, m: &MessageView) {
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let cid = m.row.chat_id;
        let mid = m.row.id;
        ctx.spawn_bg_res(
            async move { core.messaging.retry(cid, mid).await },
            |_| {},
        );
    }

    fn on_jump_to(&self, msg_id: i64, reply_ref: &str) {
        let found = {
            let msgs = self.all_messages.borrow();
            msgs.iter()
                .find(|m| {
                    (msg_id > 0 && m.row.id == msg_id)
                        || (!reply_ref.is_empty()
                            && (m.row.stanza_id.as_deref() == Some(reply_ref)
                                || m.row.origin_id.as_deref() == Some(reply_ref)
                                || m.row.msg_id.as_deref() == Some(reply_ref)))
                })
                .map(|m| m.row.id)
        };
        if let Some(target_id) = found {
            if let Some(i) = self.self_weak.borrow().upgrade() {
                i.highlight_msg(target_id);
            }
            return;
        }
        let Some(chat) = self.chat.borrow().clone() else {
            self.ctx.toast("The original message is not available");
            return;
        };
        let cid = chat.row.id;
        let seq = self.open_seq.get();
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let iw = self.self_weak.borrow().clone();
        let reply_s = reply_ref.to_string();
        ctx.spawn_bg(
            async move { core.chats.load_page(cid, 300).await },
            move |res| {
                let Some(i) = iw.upgrade() else {
                    return;
                };
                if i.open_seq.get() != seq {
                    return;
                }
                let Ok(msgs) = res else {
                    i.ctx.toast("The original message is not available");
                    return;
                };
                let idx = msgs.iter().position(|m| {
                    (msg_id > 0 && m.row.id == msg_id)
                        || (!reply_s.is_empty()
                            && (m.row.stanza_id.as_deref() == Some(reply_s.as_str())
                                || m.row.origin_id.as_deref() == Some(reply_s.as_str())
                                || m.row.msg_id.as_deref() == Some(reply_s.as_str())))
                });
                let Some(cidx) = idx else {
                    i.ctx.toast("The original message is not available");
                    return;
                };
                let target_id = msgs[cidx].row.id;
                *i.all_messages.borrow_mut() = msgs;
                i.reset_view_window(false, Some(cidx));
                i.update_empty();
                i.highlight_msg(target_id);
            },
        );
    }

    fn on_show_edit_history(&self, m: &MessageView) {
        let ctx = Arc::clone(&self.ctx);
        let c2 = Arc::clone(&ctx);
        let mid = m.row.id;
        let current_body = m.row.body.clone();
        let root_w = self.root.downgrade();
        let core = Arc::clone(&ctx.core);
        let matrix_info = self.chat.borrow().as_ref().and_then(|ch| {
            let sid = m.row.stanza_id.clone()?;
            ctx.core
                .backends
                .get_matrix(ch.row.account_id)
                .map(|mx| (mx, ch.row.jid.clone(), sid))
        });
        ctx.spawn_bg(
            async move {
                let mut edits = core.db.run(move |db| db.list_message_edits(mid)).await?;
                if let Some((mx, rid, eid)) = matrix_info
                    && let Ok(rels) = mx.get_edit_history(&rid, &eid, None, 30).await
                {
                    for ev in rels.chunk {
                        let b = ev.content["m.new_content"]["body"]
                            .as_str()
                            .or_else(|| ev.content["body"].as_str())
                            .unwrap_or_default()
                            .to_string();
                        if !b.is_empty() && !edits.iter().any(|x| x.body == b) {
                            edits.push(ward_storage::MessageEditRow {
                                id: 0,
                                message_id: mid,
                                body: b,
                                timestamp: ev.origin_server_ts.unwrap_or(0) as i64,
                            });
                        }
                    }
                    edits.sort_by_key(|e| e.timestamp);
                }
                Ok::<_, ward_core::CoreError>(edits)
            },
            move |res| {
                let Ok(edits) = res else {
                    return;
                };
                let Some(root) = root_w.upgrade() else {
                    return;
                };
                let dlg = adw::Dialog::builder()
                    .title("Edit history")
                    .content_width(460)
                    .content_height(420)
                    .build();
                let tv = adw::ToolbarView::new();
                tv.add_top_bar(&adw::HeaderBar::new());
                let lb = gtk::ListBox::builder()
                    .css_classes(["boxed-list"])
                    .selection_mode(gtk::SelectionMode::None)
                    .build();
                for e in &edits {
                    let sub = format!(
                        "{} {}",
                        widgets::day_label(e.timestamp),
                        widgets::clock(e.timestamp, &c2.core.settings, None)
                    );
                    let r = adw::ActionRow::builder()
                        .title(widgets::escape(&e.body))
                        .subtitle(&sub)
                        .title_lines(0)
                        .build();
                    lb.append(&r);
                }
                let cur_row = adw::ActionRow::builder()
                    .title(widgets::escape(&current_body))
                    .subtitle("Current")
                    .title_lines(0)
                    .build();
                lb.append(&cur_row);

                let clamp = adw::Clamp::builder()
                    .margin_start(12)
                    .margin_end(12)
                    .margin_top(12)
                    .margin_bottom(12)
                    .child(&lb)
                    .build();
                let sc = gtk::ScrolledWindow::builder()
                    .vexpand(true)
                    .child(&clamp)
                    .build();
                tv.set_content(Some(&sc));
                dlg.set_child(Some(&tv));
                dlg.present(Some(&root));
            },
        );
    }

    fn on_open_attachment(&self, m: &MessageView, att: &AttachmentRow) {
        let local = (!att.local_path.is_empty() && std::path::Path::new(&att.local_path).exists())
            .then(|| PathBuf::from(&att.local_path));
        if let Some(p) = local {
            tracing::debug!(
                att_id = att.id,
                mime = %att.mime,
                path = %p.display(),
                "opening local attachment in desktop viewer"
            );
            // Open images, videos, and files in the user's chosen desktop app
            // (matching Python Ward: native window controls, zoom, pan, playback).
            widgets::open_file(self.ctx.window().as_ref(), &p);
            return;
        }
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        tracing::debug!(
            att_id = att.id,
            mime = %att.mime,
            name = %att.name,
            "downloading remote attachment before opening"
        );
        let ctx = Arc::clone(&self.ctx);
        let att_c = att.clone();
        let aid = chat.row.account_id;
        let mid = m.row.id;
        let cid = chat.row.id;
        let c2 = Arc::clone(&ctx);
        let core = Arc::clone(&ctx.core);
        ctx.spawn_bg_res(
            async move {
                let p = core.files.download_attachment(&att_c, aid).await?;
                let _ = core.chats.reload_message(cid, mid).await;
                Ok(p)
            },
            move |p| {
                widgets::open_file(c2.window().as_ref(), &p);
            },
        );
    }

    fn on_save_attachment(&self, m: &MessageView, att: &AttachmentRow) {
        let local = (!att.local_path.is_empty() && std::path::Path::new(&att.local_path).exists())
            .then(|| PathBuf::from(&att.local_path));
        let initial_name = if att.name.is_empty() {
            "file".to_string()
        } else {
            att.name.clone()
        };
        if let Some(p) = local {
            let ctx = Arc::clone(&self.ctx);
            widgets::save_file_dialog(
                ctx.window().as_ref(),
                &p,
                &initial_name,
                move |err| ctx.toast(&err),
            );
            return;
        }
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let ctx = Arc::clone(&self.ctx);
        let c2 = Arc::clone(&ctx);
        let core = Arc::clone(&ctx.core);
        let att_c = att.clone();
        let aid = chat.row.account_id;
        let cid = chat.row.id;
        let mid = m.row.id;
        ctx.spawn_bg_res(
            async move {
                let p = core.files.download_attachment(&att_c, aid).await?;
                let _ = core.chats.reload_message(cid, mid).await;
                Ok(p)
            },
            move |p| {
                let c3 = Arc::clone(&c2);
                widgets::save_file_dialog(
                    c2.window().as_ref(),
                    &p,
                    &initial_name,
                    move |err| c3.toast(&err),
                );
            },
        );
    }

    fn on_download_attachment(&self, m: &MessageView, att: &AttachmentRow) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let ctx = Arc::clone(&self.ctx);
        let att_c = att.clone();
        let aid = chat.row.account_id;
        let cid = chat.row.id;
        let mid = m.row.id;
        let core = Arc::clone(&ctx.core);
        ctx.spawn_bg_res(
            async move {
                core.files.download_attachment(&att_c, aid).await?;
                if let Ok(Some(updated)) = core.chats.reload_message(cid, mid).await {
                    core.emit(CoreEvent::MessageUpdated(updated.row));
                }
                Ok(())
            },
            |_| {},
        );
    }

    fn on_start_call(&self, video: bool) {
        if let Some(ref ch) = *self.chat.borrow() {
            self.ctx.start_call(ch.row.id, video);
        }
    }

    fn on_layout_changing(&self) {
        self.layout_until.set(glib::monotonic_time() + 250_000);
    }

    fn on_queue_settle_bottom(&self) {
        if self.settle_idle.borrow().is_some() {
            return;
        }
        let vadj = self.vadj.clone();
        let stick = self.stick.get();
        let id = glib::idle_add_local_once(move || {
            if stick {
                let target = (vadj.upper() - vadj.page_size()).max(0.0);
                if (vadj.value() - target).abs() > 0.5 {
                    vadj.set_value(target);
                }
            }
        });
        *self.settle_idle.borrow_mut() = Some(id);
    }

    fn is_sticking(&self) -> bool {
        self.stick.get()
    }

    fn on_open_thread(&self, thread_root_id: &str) {
        self.split.set_show_sidebar(true);
        self.inspector.open_thread(thread_root_id);
    }

    fn on_vote_poll(&self, m: &MessageView, answer_id: &str) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let Some(poll_ev_id) = m
            .row
            .stanza_id
            .clone()
            .or_else(|| m.row.msg_id.clone())
        else {
            return;
        };
        let aid = answer_id.to_string();
        let ctx = Arc::clone(&self.ctx);
        self.ctx.spawn_bg(
            async move {
                mx.send_poll_response(&chat, &poll_ev_id, &[aid], false)
                    .await
                    .map_err(|e| format!("Poll vote failed: {e}"))
            },
            move |res| {
                if let Err(msg) = res {
                    ctx.toast(&msg);
                }
            },
        );
    }

    fn on_close_poll(&self, m: &MessageView) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let Some(poll_ev_id) = m
            .row
            .stanza_id
            .clone()
            .or_else(|| m.row.msg_id.clone())
        else {
            return;
        };
        let ctx = Arc::clone(&self.ctx);
        self.ctx.spawn_bg(
            async move {
                mx.send_poll_end(&chat, &poll_ev_id, "Poll closed", false)
                    .await
                    .map_err(|e| format!("Close poll failed: {e}"))
            },
            move |res| {
                if let Err(msg) = res {
                    ctx.toast(&msg);
                }
            },
        );
    }

    fn read_receipts_for(&self, event_id: &str) -> Vec<ward_storage::MatrixReadReceiptRow> {
        self.read_receipts
            .borrow()
            .get(event_id)
            .cloned()
            .unwrap_or_default()
    }
}

impl ConvInner {
    fn refresh_pinned_bar(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            self.pinned_bar.set_reveal_child(false);
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            self.pinned_bar.set_reveal_child(false);
            return;
        };
        let room_id = chat.row.jid.clone();
        let cid = chat.row.id;
        let iw = Rc::downgrade(self);
        self.ctx.spawn_bg(
            async move {
                let ids = mx.get_pinned_events(&room_id).await.unwrap_or_default();
                (room_id, ids)
            },
            move |(room_id, ids)| {
                let Some(i) = iw.upgrade() else {
                    return;
                };
                if i.chat.borrow().as_ref().map(|c| c.row.jid.as_str()) != Some(room_id.as_str()) {
                    return;
                }
                if let Some(latest_id) = ids.last().cloned() {
                    let snippet = i
                        .ctx
                        .core
                        .db
                        .with_db(|db| db.find_message_by_ref(cid, &latest_id, None, None))
                        .ok()
                        .flatten()
                        .map(|m| {
                            let b = if m.body.is_empty() {
                                "[Attachment]"
                            } else {
                                m.body.as_str()
                            };
                            format!("Pinned ({}): {}: {}", ids.len(), m.sender, b)
                        })
                        .unwrap_or_else(|| format!("Pinned ({} messages)", ids.len()));
                    i.pinned_label.set_text(&snippet);
                    *i.pinned_jump_id.borrow_mut() = Some(latest_id);
                    i.pinned_bar.set_reveal_child(true);
                } else {
                    *i.pinned_jump_id.borrow_mut() = None;
                    i.pinned_bar.set_reveal_child(false);
                }
            },
        );
    }

    fn refresh_tombstone_banner(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            self.tombstone_banner.set_reveal_child(false);
            return;
        };
        let is_matrix = self
            .ctx
            .core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix);
        if !is_matrix {
            self.tombstone_banner.set_reveal_child(false);
            return;
        }
        let aid = chat.row.account_id;
        let rid = chat.row.jid.clone();
        let tomb = self
            .ctx
            .core
            .db
            .with_db(|db| db.get_matrix_room(aid, &rid))
            .ok()
            .flatten()
            .map(|r| r.tombstone_room_id)
            .unwrap_or_default();
        if !tomb.is_empty() {
            *self.tombstone_room_id.borrow_mut() = Some(tomb);
            self.tombstone_banner.set_reveal_child(true);
            if let Some(ref comp) = *self.composer.borrow() {
                comp.set_disabled(true, Some("This room has been upgraded. Use the new room."));
            }
        } else {
            *self.tombstone_room_id.borrow_mut() = None;
            self.tombstone_banner.set_reveal_child(false);
            if let Some(ref comp) = *self.composer.borrow() {
                comp.set_disabled(false, None);
            }
        }
    }

    fn go_to_upgraded_room(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(new_rid) = self.tombstone_room_id.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let aid = chat.row.account_id;
        let ctx = Arc::clone(&self.ctx);
        self.ctx.spawn_bg(
            async move { mx.join_room(&new_rid).await.unwrap_or(new_rid) },
            move |target_rid| {
                if let Some(c) = ctx.core.chats.find_matrix_room(aid, &target_rid) {
                    ctx.open_chat(c.row.id, None);
                } else {
                    ctx.toast(&format!("Joined upgraded room {target_rid}"));
                }
            },
        );
    }

    fn refresh_read_receipts(self: &Rc<Self>) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let cid = chat.row.id;
        let iw = Rc::downgrade(self);
        self.ctx.spawn_bg(
            async move { mx.get_read_receipts(cid).await.ok() },
            move |res| {
                let Some(list) = res else {
                    return;
                };
                let Some(i) = iw.upgrade() else {
                    return;
                };
                if i.chat.borrow().as_ref().map(|c| c.row.id) != Some(cid) {
                    return;
                }
                let mut map: HashMap<String, Vec<ward_storage::MatrixReadReceiptRow>> =
                    HashMap::new();
                for r in list {
                    map.entry(r.event_id.clone()).or_default().push(r);
                }
                *i.read_receipts.borrow_mut() = map;
            },
        );
    }

    fn jump_to_timestamp(self: &Rc<Self>, ts_ms: u64) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let room_id = chat.row.jid.clone();
        let iw = Rc::downgrade(self);
        let ctx = Arc::clone(&self.ctx);
        self.ctx.spawn_bg(
            async move {
                let resp = mx
                    .timestamp_to_event(&room_id, ts_ms, "f")
                    .await
                    .map_err(|e| format!("Jump to date failed: {e}"))?;
                let _ = mx
                    .get_event_context(&room_id, &resp.event_id, Some(20), None)
                    .await;
                let _ = mx.fetch_room_event_into_chat(&room_id, &resp.event_id).await;
                Ok::<String, String>(resp.event_id)
            },
            move |res| match res {
                Ok(event_id) => {
                    if let Some(i) = iw.upgrade() {
                        i.on_jump_to(0, &event_id);
                    }
                }
                Err(msg) => ctx.toast(&msg),
            },
        );
    }

    fn toggle_pin_message(self: &Rc<Self>, m: &MessageView) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let Some(ev_id) = m.row.stanza_id.clone() else {
            return;
        };
        let room_id = chat.row.jid.clone();
        let iw = Rc::downgrade(self);
        let ctx = Arc::clone(&self.ctx);
        self.ctx.spawn_bg(
            async move {
                let pinned = mx.get_pinned_events(&room_id).await.unwrap_or_default();
                let res = if pinned.iter().any(|id| id == &ev_id) {
                    mx.unpin_event(&room_id, &ev_id).await
                } else {
                    mx.pin_event(&room_id, &ev_id).await
                };
                res.map(|_| ()).map_err(|e| format!("Pin failed: {e}"))
            },
            move |res| match res {
                Ok(_) => {
                    if let Some(i) = iw.upgrade() {
                        i.refresh_pinned_bar();
                        i.inspector.refresh();
                    }
                }
                Err(msg) => ctx.toast(&msg),
            },
        );
    }

    fn show_event_source_dialog(self: &Rc<Self>, m: &MessageView) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let Some(ev_id) = m.row.stanza_id.clone() else {
            return;
        };
        let room_id = chat.row.jid.clone();
        let root_w = self.root.downgrade();
        let ctx = Arc::clone(&self.ctx);
        self.ctx.spawn_bg(
            async move {
                let ev = mx
                    .fetch_room_event(&room_id, &ev_id)
                    .await
                    .map_err(|e| format!("Fetch event failed: {e}"))?;
                Ok::<String, String>(
                    serde_json::to_string_pretty(&ev).unwrap_or_else(|_| "{}".into()),
                )
            },
            move |res| {
                let pretty = match res {
                    Ok(p) => p,
                    Err(msg) => {
                        ctx.toast(&msg);
                        return;
                    }
                };
                let Some(root) = root_w.upgrade() else {
                    return;
                };
                let dlg = adw::Dialog::builder()
                    .title("Event Source")
                    .content_width(520)
                    .content_height(460)
                    .build();
                let tv = adw::ToolbarView::new();
                tv.add_top_bar(&adw::HeaderBar::new());
                let tv_text = gtk::TextView::builder()
                    .editable(false)
                    .monospace(true)
                    .wrap_mode(gtk::WrapMode::WordChar)
                    .top_margin(12)
                    .bottom_margin(12)
                    .left_margin(12)
                    .right_margin(12)
                    .build();
                tv_text.buffer().set_text(&pretty);
                let sc = gtk::ScrolledWindow::builder()
                    .vexpand(true)
                    .child(&tv_text)
                    .build();
                tv.set_content(Some(&sc));
                dlg.set_child(Some(&tv));
                dlg.present(Some(&root));
            },
        );
    }

    fn show_report_message_dialog(self: &Rc<Self>, m: &MessageView) {
        let Some(chat) = self.chat.borrow().clone() else {
            return;
        };
        let Some(mx) = self.ctx.core.backends.get_matrix(chat.row.account_id) else {
            return;
        };
        let Some(ev_id) = m.row.stanza_id.clone() else {
            return;
        };
        let room_id = chat.row.jid.clone();
        let win = self.root.root().and_downcast::<gtk::Window>();
        let dlg = adw::AlertDialog::builder()
            .heading("Report Message")
            .body("Report this message to your homeserver administrators.")
            .build();
        dlg.add_response("cancel", "Cancel");
        dlg.add_response("report", "Report");
        dlg.set_response_appearance("report", adw::ResponseAppearance::Destructive);
        dlg.set_default_response(Some("cancel"));

        let reason_e = gtk::Entry::builder()
            .placeholder_text("Reason (optional)")
            .build();
        dlg.set_extra_child(Some(&reason_e));

        let ctx = Arc::clone(&self.ctx);
        dlg.connect_response(None, move |_, resp| {
            if resp != "report" {
                return;
            }
            let reason = reason_e.text().trim().to_string();
            let mx_c = Arc::clone(&mx);
            let rid = room_id.clone();
            let eid = ev_id.clone();
            let ctx2 = Arc::clone(&ctx);
            ctx.spawn_bg(
                async move {
                    if let Ok(client) = mx_c.require_client() {
                        ward_matrix::rooms::report_event(
                            &client.http,
                            &rid,
                            &eid,
                            -50,
                            &reason,
                        )
                        .await
                        .map(|_| "Message reported".to_string())
                        .map_err(|e| format!("Report failed: {e}"))
                    } else {
                        Err("Not connected".to_string())
                    }
                },
                move |res| match res {
                    Ok(msg) | Err(msg) => ctx2.toast(&msg),
                },
            );
        });
        dlg.present(win.as_ref());
    }
}
