//! Sidebar: account switcher + presence popover, chat list (pinned/filter/folders/archived/requests), and contacts list.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk4 as gtk;
use gtk::{gio, glib, pango};
use libadwaita as adw;
use libadwaita::prelude::*;
use serde_json::Value;
use ward_core::models::show_order;
use ward_core::{AccountRuntime, AccountState, ChatRuntime, ContactRuntime, CoreEvent};

use crate::chatrow::{ChatRow, ContactRow};
use crate::context::AppContext;
use crate::models::{ChatObject, ContactObject};
use crate::widgets::{self, Avatar};

const FILTERS: &[(&str, &str)] = &[
    ("all", "All"),
    ("unread", "Unread"),
    ("people", "People"),
    ("groups", "Groups"),
];

const SHOWS: &[(&str, &str, &str)] = &[
    ("available", "Available", "user-available-symbolic"),
    ("away", "Away", "user-away-symbolic"),
    ("dnd", "Busy", "user-busy-symbolic"),
    ("xa", "Away for a while", "user-idle-symbolic"),
    ("offline", "Offline", "user-offline-symbolic"),
];

pub struct SidebarCallbacks {
    pub on_select_chat: Rc<dyn Fn(i64)>,
    pub on_show_requests: Rc<dyn Fn()>,
    pub on_show_welcome_add: Rc<dyn Fn()>,
    pub on_show_profile: Rc<dyn Fn(i64)>,
    pub on_ask_password: Rc<dyn Fn(i64)>,
    pub on_show_certificate: Rc<dyn Fn(i64)>,
}

#[derive(Clone)]
pub struct Sidebar {
    ctx: Arc<AppContext>,
    root: gtk::Box,
    title: adw::WindowTitle,
    account_avatar: Avatar,
    account_popover: gtk::Popover,
    main_menu_button: gtk::MenuButton,
    status_rev: gtk::Revealer,
    status_label: gtk::Label,
    status_button: gtk::Button,
    status_account_id: Rc<RefCell<Option<i64>>>,
    stack: adw::ViewStack,

    // Chats list
    search: gtk::SearchEntry,
    chat_filter: Rc<RefCell<String>>,
    account_filter: Rc<RefCell<String>>,
    show_archived: Rc<Cell<bool>>,
    requests_button: gtk::Button,
    requests_label: gtk::Label,
    chat_store: gio::ListStore,
    chat_selection: gtk::SingleSelection,
    chat_list: gtk::ListView,
    chats_stack: gtk::Stack,
    current_chat_id: Rc<Cell<Option<i64>>>,
    selecting_guard: Rc<Cell<bool>>,
    bound_chat_rows: Rc<RefCell<HashMap<u64, ChatRow>>>,

    // Contacts list
    contact_search: gtk::SearchEntry,
    contact_store: gio::ListStore,
    contacts_stack: gtk::Stack,

    callbacks: Rc<RefCell<Option<SidebarCallbacks>>>,
}

fn build_main_menu(devtools: bool) -> gio::Menu {
    let main_menu = gio::Menu::new();
    let sec1 = gio::Menu::new();
    sec1.append(Some("Preferences"), Some("app.preferences"));
    sec1.append(Some("Keyboard Shortcuts"), Some("win.show-help-overlay"));
    sec1.append(Some("About Ward"), Some("app.about"));
    main_menu.append_section(None, &sec1);

    let tools = gio::Menu::new();
    tools.append(Some("Server administration"), Some("win.admin"));
    if devtools {
        tools.append(Some("XML console"), Some("win.xml-console"));
        tools.append(Some("Service discovery"), Some("win.disco"));
    }
    main_menu.append_section(None, &tools);

    let sec3 = gio::Menu::new();
    sec3.append(Some("Quit"), Some("app.quit"));
    main_menu.append_section(None, &sec3);
    main_menu
}

impl Sidebar {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let view = adw::ToolbarView::new();
        view.set_vexpand(true);
        root.append(&view);

        let header = adw::HeaderBar::new();
        view.add_top_bar(&header);
        let title = adw::WindowTitle::new("Ward", "");
        header.set_title_widget(Some(&title));

        let account_avatar = Avatar::new(24, "?", "", None);
        let account_popover = gtk::Popover::new();
        let account_button = gtk::MenuButton::builder()
            .tooltip_text("Accounts and status")
            .child(account_avatar.widget())
            .popover(&account_popover)
            .build();
        account_button.add_css_class("flat");
        header.pack_start(&account_button);

        // Main menu
        let main_menu = build_main_menu(ctx.core.settings.get_bool("advanced.devtools"));
        let main_menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&main_menu)
            .tooltip_text("Main menu")
            .primary(true)
            .build();
        header.pack_end(&main_menu_button);

        let new_menu = gio::Menu::new();
        new_menu.append(Some("New chat"), Some("win.start-chat"));
        new_menu.append(Some("Saved Messages"), Some("win.saved-messages"));
        new_menu.append(Some("New group"), Some("win.new-group"));
        new_menu.append(Some("Join group or channel"), Some("win.join-group"));
        new_menu.append(Some("Add contact"), Some("win.add-contact"));
        let new_button = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .menu_model(&new_menu)
            .tooltip_text("New chat, group, or contact")
            .build();
        header.pack_end(&new_button);

        // Status banner
        let status_rev = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .build();
        let sbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        sbox.add_css_class("conversation-banner");
        let status_label = gtk::Label::new(None);
        status_label.set_xalign(0.0);
        status_label.set_hexpand(true);
        status_label.set_wrap(true);
        status_label.set_wrap_mode(pango::WrapMode::WordChar);
        status_label.add_css_class("caption");
        sbox.append(&status_label);
        let status_button = gtk::Button::new();
        status_button.set_valign(gtk::Align::Center);
        status_button.add_css_class("flat");
        sbox.append(&status_button);
        status_rev.set_child(Some(&sbox));
        view.add_top_bar(&status_rev);

        let stack = adw::ViewStack::new();
        stack.set_vexpand(true);
        view.set_content(Some(&stack));

        let bar = adw::ViewSwitcherBar::builder().stack(&stack).reveal(true).build();
        view.add_bottom_bar(&bar);

        // Build chats tab
        let chat_filter_str = ctx.core.settings.get_str("ui.chat_filter");
        let chat_filter = Rc::new(RefCell::new(if chat_filter_str.is_empty() {
            "all".to_string()
        } else {
            chat_filter_str
        }));
        let account_filter = Rc::new(RefCell::new(ctx.core.settings.get_str("ui.account_filter")));
        let show_archived = Rc::new(Cell::new(false));
        let current_chat_id = Rc::new(Cell::new(None));
        let selecting_guard = Rc::new(Cell::new(false));
        let bound_chat_rows = Rc::new(RefCell::new(HashMap::new()));
        let callbacks: Rc<RefCell<Option<SidebarCallbacks>>> = Rc::new(RefCell::new(None));

        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search chats")
            .margin_start(8)
            .margin_end(8)
            .margin_top(6)
            .margin_bottom(4)
            .build();

        let requests_button = gtk::Button::builder()
            .visible(false)
            .margin_start(6)
            .margin_end(6)
            .build();
        requests_button.add_css_class("flat");
        requests_button.add_css_class("request-row");
        let rb = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        rb.set_margin_start(6);
        rb.append(&gtk::Image::from_icon_name("mail-unread-symbolic"));
        let requests_label = gtk::Label::new(None);
        requests_label.set_xalign(0.0);
        requests_label.set_hexpand(true);
        rb.append(&requests_label);
        requests_button.set_child(Some(&rb));

        let chat_store = gio::ListStore::new::<ChatObject>();
        let chat_selection = gtk::SingleSelection::builder()
            .model(&chat_store)
            .autoselect(false)
            .can_unselect(true)
            .build();

        let chat_factory = gtk::SignalListItemFactory::new();
        let chat_list = gtk::ListView::builder()
            .model(&chat_selection)
            .factory(&chat_factory)
            .build();
        chat_list.add_css_class("navigation-sidebar");
        chat_list.add_css_class("chat-list");
        if ctx.core.settings.get_str("appearance.list_density") == "compact" {
            chat_list.add_css_class("compact");
        }

        let chats_stack = gtk::Stack::new();
        let chats_sc = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&chat_list)
            .build();
        chats_stack.add_named(&chats_sc, Some("list"));
        let chats_empty = adw::StatusPage::builder()
            .icon_name("ward-chat-symbolic")
            .title("No chats")
            .description("Start a chat or join a group with the + button")
            .build();
        chats_empty.add_css_class("compact");
        chats_stack.add_named(&chats_empty, Some("empty"));

        let contact_search = gtk::SearchEntry::builder()
            .placeholder_text("Search contacts")
            .hexpand(true)
            .build();
        let contact_store = gio::ListStore::new::<ContactObject>();
        let contacts_stack = gtk::Stack::new();

        let sidebar = Self {
            ctx: Arc::clone(&ctx),
            root,
            title,
            account_avatar,
            account_popover,
            main_menu_button,
            status_rev,
            status_label,
            status_button,
            status_account_id: Rc::new(RefCell::new(None)),
            stack,
            search,
            chat_filter,
            account_filter,
            show_archived,
            requests_button,
            requests_label,
            chat_store,
            chat_selection,
            chat_list,
            chats_stack,
            current_chat_id,
            selecting_guard,
            bound_chat_rows,
            contact_search,
            contact_store,
            contacts_stack,
            callbacks,
        };

        sidebar.setup_chats_tab(&chat_factory);
        sidebar.setup_contacts_tab();
        sidebar.setup_signals();
        sidebar.refresh_all();
        sidebar
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn set_callbacks(&self, cb: SidebarCallbacks) {
        *self.callbacks.borrow_mut() = Some(cb);
    }

    pub fn account_filter(&self) -> String {
        self.account_filter.borrow().clone()
    }

    pub fn main_account(&self) -> Option<AccountRuntime> {
        let af = self.account_filter.borrow().clone();
        if let Ok(id) = af.parse::<i64>()
            && let Some(a) = self.ctx.core.accounts.get(id)
        {
            return Some(a);
        }
        self.ctx.core.accounts.list().into_iter().next()
    }

    fn setup_chats_tab(&self, factory: &gtk::SignalListItemFactory) {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 0);
        box_.append(&self.search);

        let chips = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        chips.add_css_class("filter-chips");
        chips.set_margin_start(8);
        chips.set_margin_end(8);
        chips.set_margin_bottom(4);

        let cur_filter = self.chat_filter.borrow().clone();
        let mut first_btn: Option<gtk::ToggleButton> = None;
        for (key, label) in FILTERS {
            let b = gtk::ToggleButton::builder()
                .label(*label)
                .active(cur_filter == *key)
                .build();
            if let Some(ref g) = first_btn {
                b.set_group(Some(g));
            } else {
                first_btn = Some(b.clone());
            }
            let s = self.clone();
            let k = (*key).to_string();
            b.connect_toggled(move |btn| {
                if btn.is_active() {
                    *s.chat_filter.borrow_mut() = k.clone();
                    let _ = s.ctx.core.settings.set("ui.chat_filter", Value::String(k.clone()));
                    s.rebuild_chats();
                }
            });
            chips.append(&b);
        }

        let archive_btn = gtk::ToggleButton::builder()
            .icon_name("folder-symbolic")
            .tooltip_text("Archived chats")
            .halign(gtk::Align::End)
            .hexpand(true)
            .build();
        archive_btn.add_css_class("flat");
        let s_arch = self.clone();
        archive_btn.connect_toggled(move |b| {
            let active = b.is_active();
            s_arch.show_archived.set(active);
            s_arch.update_subtitle();
            s_arch.rebuild_chats();
        });
        chips.append(&archive_btn);
        box_.append(&chips);
        box_.append(&self.requests_button);
        box_.append(&self.chats_stack);

        let page = self.stack.add_titled_with_icon(&box_, Some("chats"), "Chats", "ward-chat-symbolic");
        let _ = page;

        // Factory setup/bind/unbind
        let ctx_f = Arc::clone(&self.ctx);
        let rows_map = Rc::clone(&self.bound_chat_rows);
        let next_key: Rc<Cell<u64>> = Rc::new(Cell::new(1));
        let cur_chat = Rc::clone(&self.current_chat_id);
        let acc_filter = Rc::clone(&self.account_filter);

        factory.connect_setup(move |_, obj| {
            if let Some(li) = obj.downcast_ref::<gtk::ListItem>() {
                let row = ChatRow::new(Arc::clone(&ctx_f));
                let id = next_key.get();
                next_key.set(id + 1);
                unsafe {
                    li.set_data("ward_row_id", id);
                }
                rows_map.borrow_mut().insert(id, row.clone());
                li.set_child(Some(row.widget()));
            }
        });

        let rows_bind = Rc::clone(&self.bound_chat_rows);
        factory.connect_bind(move |_, obj| {
            if let Some(li) = obj.downcast_ref::<gtk::ListItem>()
                && let Some(item) = li.item().and_downcast::<ChatObject>()
            {
                let id = unsafe { li.data::<u64>("ward_row_id").map(|p| *p.as_ref()) };
                if let Some(id) = id
                    && let Some(row) = rows_bind.borrow().get(&id).cloned()
                {
                    row.bind(&item.get(), cur_chat.get(), &acc_filter.borrow());
                }
            }
        });

        let rows_unbind = Rc::clone(&self.bound_chat_rows);
        factory.connect_unbind(move |_, obj| {
            if let Some(li) = obj.downcast_ref::<gtk::ListItem>() {
                let id = unsafe { li.data::<u64>("ward_row_id").map(|p| *p.as_ref()) };
                if let Some(id) = id
                    && let Some(row) = rows_unbind.borrow().get(&id)
                {
                    row.unbind();
                }
            }
        });

        let rows_td = Rc::clone(&self.bound_chat_rows);
        factory.connect_teardown(move |_, obj| {
            if let Some(li) = obj.downcast_ref::<gtk::ListItem>() {
                let id = unsafe { li.data::<u64>("ward_row_id").map(|p| *p.as_ref()) };
                if let Some(id) = id {
                    rows_td.borrow_mut().remove(&id);
                }
                li.set_child(None::<&gtk::Widget>);
            }
        });
    }

    fn setup_contacts_tab(&self) {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        top.set_margin_start(8);
        top.set_margin_end(8);
        top.set_margin_top(6);
        top.set_margin_bottom(4);
        top.append(&self.contact_search);
        let add = gtk::Button::builder()
            .icon_name("contact-new-symbolic")
            .tooltip_text("Add contact")
            .action_name("win.add-contact")
            .build();
        top.append(&add);
        box_.append(&top);

        let sel = gtk::NoSelection::new(Some(self.contact_store.clone()));
        let factory = gtk::SignalListItemFactory::new();
        let map: Rc<RefCell<HashMap<u64, ContactRow>>> = Rc::new(RefCell::new(HashMap::new()));
        let next_key = Rc::new(Cell::new(1u64));

        let m1 = Rc::clone(&map);
        let nk = Rc::clone(&next_key);
        factory.connect_setup(move |_, obj| {
            if let Some(li) = obj.downcast_ref::<gtk::ListItem>() {
                let row = ContactRow::new();
                let id = nk.get();
                nk.set(id + 1);
                unsafe {
                    li.set_data("ward_crow_id", id);
                }
                m1.borrow_mut().insert(id, row.clone());
                li.set_child(Some(row.widget()));
            }
        });

        let m2 = Rc::clone(&map);
        factory.connect_bind(move |_, obj| {
            if let Some(li) = obj.downcast_ref::<gtk::ListItem>()
                && let Some(item) = li.item().and_downcast::<ContactObject>()
                && let Some(id) = unsafe { li.data::<u64>("ward_crow_id").map(|p| *p.as_ref()) }
                && let Some(row) = m2.borrow().get(&id).cloned()
            {
                row.bind(&item.get());
            }
        });

        let m3 = Rc::clone(&map);
        factory.connect_teardown(move |_, obj| {
            if let Some(li) = obj.downcast_ref::<gtk::ListItem>() {
                if let Some(id) = unsafe { li.data::<u64>("ward_crow_id").map(|p| *p.as_ref()) } {
                    m3.borrow_mut().remove(&id);
                }
                li.set_child(None::<&gtk::Widget>);
            }
        });

        let lv = gtk::ListView::builder()
            .model(&sel)
            .factory(&factory)
            .single_click_activate(true)
            .build();
        lv.add_css_class("navigation-sidebar");
        lv.add_css_class("chat-list");

        let s_act = self.clone();
        lv.connect_activate(move |_, pos| {
            if let Some(item) = s_act.contact_store.item(pos).and_downcast::<ContactObject>() {
                s_act.open_contact(item.get());
            }
        });

        let sc = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&lv)
            .build();
        self.contacts_stack.add_named(&sc, Some("list"));

        let empty = adw::StatusPage::builder()
            .icon_name("ward-contacts-symbolic")
            .title("No contacts yet")
            .description("Add people by their address, like alex@example.org")
            .build();
        empty.add_css_class("compact");
        let add_btn = gtk::Button::builder()
            .label("Add contact")
            .action_name("win.add-contact")
            .halign(gtk::Align::Center)
            .build();
        add_btn.add_css_class("pill");
        add_btn.add_css_class("suggested-action");
        empty.set_child(Some(&add_btn));
        self.contacts_stack.add_named(&empty, Some("empty"));

        box_.append(&self.contacts_stack);
        self.stack
            .add_titled_with_icon(&box_, Some("contacts"), "Contacts", "ward-contacts-symbolic");
    }

    fn setup_signals(&self) {
        let s = self.clone();
        self.search.connect_search_changed(move |_| s.rebuild_chats());
        let s = self.clone();
        self.search.connect_activate(move |_| {
            if let Some(first) = s.chat_store.item(0).and_downcast::<ChatObject>() {
                s.emit_select_chat(first.id());
            }
        });

        let s = self.clone();
        self.contact_search
            .connect_search_changed(move |_| s.rebuild_contacts());

        let s = self.clone();
        self.chat_selection
            .connect_selected_item_notify(move |sel| {
                if s.selecting_guard.get() {
                    return;
                }
                if let Some(item) = sel.selected_item().and_downcast::<ChatObject>() {
                    let id = item.id();
                    if s.current_chat_id.get() != Some(id) {
                        s.emit_select_chat(id);
                    }
                }
            });

        let s = self.clone();
        self.chat_list.connect_activate(move |_, pos| {
            if let Some(item) = s.chat_store.item(pos).and_downcast::<ChatObject>() {
                s.emit_select_chat(item.id());
            }
        });

        let click = gtk::GestureClick::builder().button(3).build();
        let s = self.clone();
        click.connect_pressed(move |_, _, x, y| {
            if let Some(picked) = s.chat_list.pick(x, y, gtk::PickFlags::DEFAULT) {
                let mut cur: Option<gtk::Widget> = Some(picked);
                while let Some(w) = cur {
                    if w.has_css_class("chat-row") {
                        // Find chat by matching widget pointer against bound_chat_rows
                        let found_id = s
                            .bound_chat_rows
                            .borrow()
                            .values()
                            .find(|r| r.widget().upcast_ref::<gtk::Widget>() == &w)
                            .and_then(|r| r.chat_id());
                        if let Some(cid) = found_id
                            && let Some(chat) = s.ctx.core.chats.get(cid)
                        {
                            s.show_chat_menu(&w, chat);
                        }
                        break;
                    }
                    cur = w.parent();
                }
            }
        });
        self.chat_list.add_controller(click);

        let s = self.clone();
        self.requests_button.connect_clicked(move |_| {
            if let Some(cb) = s.callbacks.borrow().as_ref() {
                (cb.on_show_requests)();
            }
        });

        let s = self.clone();
        self.status_button.connect_clicked(move |_| s.on_status_action());

        let s = self.clone();
        self.account_popover.connect_show(move |_| s.fill_accounts_popover());

        // Periodic refresh of relative times
        let s_weak = Rc::downgrade(&Rc::new(self.clone()));
        let s_tick = self.clone();
        glib::timeout_add_local(Duration::from_secs(60), move || {
            let _ = &s_weak;
            if s_tick.root.root().is_none() {
                return glib::ControlFlow::Break;
            }
            s_tick.rebuild_chats();
            s_tick.rebuild_contacts();
            glib::ControlFlow::Continue
        });
    }

    pub fn refresh_all(&self) {
        self.update_account_header();
        self.update_requests();
        self.rebuild_chats();
        self.rebuild_contacts();
    }

    pub fn handle_core_event(&self, ev: &CoreEvent) {
        match ev {
            CoreEvent::AccountUpdated(_)
            | CoreEvent::AccountRemoved(_)
            | CoreEvent::AccountStateChanged { .. } => {
                self.update_account_header();
                self.rebuild_chats();
            }
            CoreEvent::ChatUpdated(_)
            | CoreEvent::ChatRemoved(_)
            | CoreEvent::MessageReceived(_)
            | CoreEvent::MessageUpdated(_)
            | CoreEvent::TypingChanged { .. }
            | CoreEvent::UnreadChanged => {
                self.rebuild_chats();
            }
            CoreEvent::ContactUpdated(_) => {
                self.rebuild_contacts();
                self.rebuild_chats();
            }
            CoreEvent::RequestsChanged => {
                self.update_requests();
                self.rebuild_chats();
            }
            _ => {}
        }
    }

    pub fn on_setting_changed(&self, key: &str) {
        if key == "appearance.list_density" {
            if self.ctx.core.settings.get_str("appearance.list_density") == "compact" {
                self.chat_list.add_css_class("compact");
            } else {
                self.chat_list.remove_css_class("compact");
            }
        } else if key == "advanced.devtools" {
            let menu = build_main_menu(self.ctx.core.settings.get_bool("advanced.devtools"));
            self.main_menu_button.set_menu_model(Some(&menu));
        } else if key.starts_with("appearance.") || key == "chats.show_typing" {
            self.rebuild_chats();
        }
    }

    pub fn set_current_chat(&self, chat_id: Option<i64>) {
        self.current_chat_id.set(chat_id);
        self.select_in_list(chat_id);
        if *self.chat_filter.borrow() == "unread" {
            self.rebuild_chats();
        }
    }

    fn select_in_list(&self, chat_id: Option<i64>) {
        self.selecting_guard.set(true);
        let mut target = gtk::INVALID_LIST_POSITION;
        if let Some(cid) = chat_id {
            for i in 0..self.chat_store.n_items() {
                if let Some(obj) = self.chat_store.item(i).and_downcast::<ChatObject>()
                    && obj.id() == cid
                {
                    target = i;
                    break;
                }
            }
        }
        self.chat_selection.set_selected(target);
        self.selecting_guard.set(false);
    }

    fn emit_select_chat(&self, chat_id: i64) {
        if let Some(cb) = self.callbacks.borrow().as_ref() {
            (cb.on_select_chat)(chat_id);
        }
    }

    fn rebuild_chats(&self) {
        let text = self.search.text().trim().to_lowercase();
        let filter = self.chat_filter.borrow().clone();
        let acc_filter = self.account_filter.borrow().clone();
        let archived = self.show_archived.get();
        let cur_id = self.current_chat_id.get();

        let mut chats = self.ctx.core.chats.list();
        chats.retain(|c| {
            if !c.row.open || c.row.is_request || c.row.archived != archived {
                return false;
            }
            if !acc_filter.is_empty() && c.row.account_id.to_string() != acc_filter {
                return false;
            }
            match filter.as_str() {
                "unread" => {
                    if c.row.unread <= 0 && c.row.mentions <= 0 && cur_id != Some(c.row.id) {
                        return false;
                    }
                }
                "people" => {
                    if c.is_group() {
                        return false;
                    }
                }
                "groups" => {
                    if !c.is_group() {
                        return false;
                    }
                }
                _ => {}
            }
            if !text.is_empty() {
                let n = c.row.name.to_lowercase();
                let j = c.row.jid.to_lowercase();
                if !n.contains(&text) && !j.contains(&text) {
                    return false;
                }
            }
            true
        });

        chats.sort_by(|a, b| {
            b.row
                .pinned
                .cmp(&a.row.pinned)
                .then_with(|| b.row.last_activity.cmp(&a.row.last_activity))
                .then_with(|| a.row.id.cmp(&b.row.id))
        });

        let old_len = self.chat_store.n_items();
        let same_order = old_len as usize == chats.len()
            && chats.iter().enumerate().all(|(idx, c)| {
                self.chat_store
                    .item(idx as u32)
                    .and_downcast::<ChatObject>()
                    .is_some_and(|obj| obj.id() == c.row.id)
            });

        self.selecting_guard.set(true);
        if same_order {
            let mut by_id: HashMap<i64, ChatRuntime> = HashMap::with_capacity(chats.len());
            for (idx, c) in chats.iter().enumerate() {
                if let Some(obj) = self.chat_store.item(idx as u32).and_downcast::<ChatObject>() {
                    obj.set(c.clone());
                }
                by_id.insert(c.row.id, c.clone());
            }
            for row in self.bound_chat_rows.borrow().values() {
                if let Some(cid) = row.chat_id()
                    && let Some(c) = by_id.get(&cid)
                {
                    row.bind(c, cur_id, &acc_filter);
                }
            }
        } else {
            let new_objs: Vec<ChatObject> = chats.iter().cloned().map(ChatObject::new).collect();
            self.chat_store.splice(0, old_len, &new_objs);
        }
        self.selecting_guard.set(false);
        self.select_in_list(cur_id);
        self.chats_stack
            .set_visible_child_name(if chats.is_empty() { "empty" } else { "list" });
    }

    fn rebuild_contacts(&self) {
        let text = self.contact_search.text().trim().to_lowercase();
        let acc_filter = self.account_filter.borrow().clone();

        let mut contacts = self.ctx.core.roster.contacts.all();
        contacts.retain(|c| {
            if !c.row.in_roster {
                return false;
            }
            if !acc_filter.is_empty() && c.row.account_id.to_string() != acc_filter {
                return false;
            }
            if !text.is_empty()
                && !c.display_name.to_lowercase().contains(&text)
                && !c.row.jid.to_lowercase().contains(&text)
            {
                return false;
            }
            true
        });

        contacts.sort_by(|a, b| {
            let oa = a.show == "offline";
            let ob = b.show == "offline";
            oa.cmp(&ob)
                .then_with(|| show_order(&a.show).cmp(&show_order(&b.show)))
                .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
        });

        self.contact_store.remove_all();
        for c in &contacts {
            self.contact_store.append(&ContactObject::new(c.clone()));
        }
        self.contacts_stack
            .set_visible_child_name(if contacts.is_empty() { "empty" } else { "list" });
    }

    fn update_requests(&self) {
        let n = self.ctx.core.requests.list().len();
        self.requests_button.set_visible(n > 0);
        if n == 1 {
            self.requests_label.set_text("1 request");
        } else {
            self.requests_label.set_text(&format!("{n} requests"));
        }
    }

    fn update_subtitle(&self) {
        if self.show_archived.get() {
            self.title.set_subtitle("Archived");
            return;
        }
        let accounts = self.ctx.core.accounts.list();
        let acc = self.main_account();
        if let Some(a) = acc {
            if !self.account_filter.borrow().is_empty() || accounts.len() == 1 {
                self.title.set_subtitle(&a.display_name());
            } else {
                self.title.set_subtitle(&format!("{} accounts", accounts.len()));
            }
        } else {
            self.title.set_subtitle("");
        }
    }

    fn update_account_header(&self) {
        if let Some(acc) = self.main_account() {
            let show = if acc.state == AccountState::Online {
                acc.show.as_str()
            } else {
                "offline"
            };
            self.account_avatar
                .update(&acc.display_name(), &acc.avatar, Some(show));
        } else {
            self.account_avatar.update("?", "", None);
        }
        self.update_subtitle();

        let accounts = self.ctx.core.accounts.list();
        let mut urgent: Option<AccountRuntime> = None;
        for a in &accounts {
            if !a.row.enabled {
                continue;
            }
            if matches!(a.state, AccountState::Error | AccountState::Locked)
                || (a.state == AccountState::Connecting && !a.step.is_empty())
            {
                let is_err = a.state != AccountState::Connecting;
                urgent = Some(a.clone());
                if is_err {
                    break;
                }
            }
        }
        let Some(a) = urgent else {
            *self.status_account_id.borrow_mut() = None;
            self.status_rev.set_reveal_child(false);
            return;
        };
        *self.status_account_id.borrow_mut() = Some(a.row.id);
        let prefix = if accounts.len() > 1 {
            format!("{}: ", a.display_name())
        } else {
            String::new()
        };
        match a.state {
            AccountState::Locked => {
                self.status_label.set_text(&format!("{prefix}Password needed"));
                self.status_button.set_label("Enter");
                self.status_button.set_visible(true);
            }
            AccountState::Error => {
                let err = if a.error.is_empty() {
                    "Not connected"
                } else {
                    &a.error
                };
                self.status_label.set_text(&format!("{prefix}{err}"));
                self.status_button.set_label("Retry");
                self.status_button.set_visible(true);
            }
            _ => {
                let step_txt = match a.step.as_str() {
                    "resolving" => "Looking up the server…",
                    "connecting" => "Connecting…",
                    "tls" => "Securing the connection…",
                    "auth" => "Signing in…",
                    "syncing" => "Syncing…",
                    _ => "Connecting…",
                };
                self.status_label.set_text(&format!("{prefix}{step_txt}"));
                self.status_button.set_visible(false);
            }
        }
        self.status_rev.set_reveal_child(true);
    }

    fn on_status_action(&self) {
        let Some(aid) = *self.status_account_id.borrow() else {
            return;
        };
        let Some(acc) = self.ctx.core.accounts.get(aid) else {
            return;
        };
        if acc.state == AccountState::Locked
            || matches!(acc.error_kind.as_str(), "auth" | "password-needed")
        {
            if let Some(cb) = self.callbacks.borrow().as_ref() {
                (cb.on_ask_password)(aid);
            }
        } else if acc.error_kind == "certificate" {
            if let Some(cb) = self.callbacks.borrow().as_ref() {
                (cb.on_show_certificate)(aid);
            }
        } else {
            let core = Arc::clone(&self.ctx.core);
            self.ctx.spawn_bg_res(
                async move { core.connect_account(aid).await },
                |_| {},
            );
        }
    }

    fn fill_accounts_popover(&self) {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 6);
        box_.set_margin_start(6);
        box_.set_margin_end(6);
        box_.set_margin_top(6);
        box_.set_margin_bottom(6);
        box_.set_size_request(280, -1);

        let accounts = self.ctx.core.accounts.list();
        let lb = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .build();
        lb.add_css_class("boxed-list");

        let cur_filter = self.account_filter.borrow().clone();
        if accounts.len() > 1 {
            let all_row = adw::ActionRow::builder()
                .title("All accounts")
                .activatable(true)
                .build();
            if cur_filter.is_empty() {
                all_row.add_suffix(&gtk::Image::from_icon_name("object-select-symbolic"));
            }
            let s = self.clone();
            all_row.connect_activated(move |_| s.filter_account(""));
            lb.append(&all_row);
        }

        for acc in &accounts {
            let row = adw::ExpanderRow::builder()
                .title(widgets::escape(&acc.display_name()))
                .subtitle(widgets::escape(&account_state_text(acc)))
                .build();
            let av = Avatar::new(
                32,
                &acc.display_name(),
                &acc.avatar,
                Some(if acc.state == AccountState::Online {
                    acc.show.as_str()
                } else {
                    "offline"
                }),
            );
            av.widget().set_valign(gtk::Align::Center);
            row.add_prefix(av.widget());

            if accounts.len() > 1 {
                let only_icon = if cur_filter == acc.row.id.to_string() {
                    "object-select-symbolic"
                } else {
                    "view-list-symbolic"
                };
                let only = gtk::Button::builder()
                    .icon_name(only_icon)
                    .valign(gtk::Align::Center)
                    .tooltip_text("Show only this account's chats")
                    .build();
                only.add_css_class("flat");
                let s = self.clone();
                let aid_str = acc.row.id.to_string();
                only.connect_clicked(move |_| s.filter_account(&aid_str));
                row.add_suffix(&only);
            }

            for (show, label, icon) in SHOWS {
                let r = adw::ActionRow::builder()
                    .title(*label)
                    .activatable(true)
                    .build();
                r.add_prefix(&gtk::Image::from_icon_name(icon));
                if acc.show == *show && (acc.state == AccountState::Online || *show == "offline") {
                    r.add_suffix(&gtk::Image::from_icon_name("object-select-symbolic"));
                }
                let s = self.clone();
                let aid = acc.row.id;
                let sh = (*show).to_string();
                r.connect_activated(move |_| s.set_presence(aid, &sh, None));
                row.add_row(&r);
            }

            let status_entry = adw::EntryRow::builder()
                .title("Status message")
                .text(&acc.status)
                .show_apply_button(true)
                .build();
            status_entry.add_prefix(&gtk::Image::from_icon_name("document-edit-symbolic"));
            let s = self.clone();
            let aid = acc.row.id;
            let cur_show = if acc.show == "offline" {
                "available".to_string()
            } else {
                acc.show.clone()
            };
            status_entry.connect_apply(move |e| {
                s.set_presence(aid, &cur_show, Some(e.text().to_string()));
            });
            row.add_row(&status_entry);

            let note = adw::ActionRow::builder()
                .title("Note to self")
                .subtitle("Notes, links and files for yourself, on all your devices")
                .activatable(true)
                .build();
            note.add_prefix(&gtk::Image::from_icon_name("user-bookmarks-symbolic"));
            let s = self.clone();
            let aid = acc.row.id;
            note.connect_activated(move |_| s.open_saved_messages(aid));
            row.add_row(&note);

            let prof = adw::ActionRow::builder()
                .title("Profile…")
                .activatable(true)
                .build();
            prof.add_prefix(&gtk::Image::from_icon_name("avatar-default-symbolic"));
            let s = self.clone();
            let aid = acc.row.id;
            prof.connect_activated(move |_| {
                s.account_popover.popdown();
                if let Some(cb) = s.callbacks.borrow().as_ref() {
                    (cb.on_show_profile)(aid);
                }
            });
            row.add_row(&prof);

            row.set_expanded(accounts.len() == 1);
            lb.append(&row);
        }
        box_.append(&lb);

        let add_btn = gtk::Button::with_label("Add account…");
        add_btn.add_css_class("flat");
        let s = self.clone();
        add_btn.connect_clicked(move |_| {
            s.account_popover.popdown();
            if let Some(cb) = s.callbacks.borrow().as_ref() {
                (cb.on_show_welcome_add)();
            }
        });
        box_.append(&add_btn);

        let manage_btn = gtk::Button::with_label("Manage accounts…");
        manage_btn.add_css_class("flat");
        let s = self.clone();
        manage_btn.connect_clicked(move |_| {
            s.account_popover.popdown();
            s.ctx.show_preferences("accounts");
        });
        box_.append(&manage_btn);

        let sc = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(520)
            .child(&box_)
            .build();
        self.account_popover.set_child(Some(&sc));
    }

    fn filter_account(&self, value: &str) {
        self.account_popover.popdown();
        *self.account_filter.borrow_mut() = value.to_string();
        let _ = self
            .ctx
            .core
            .settings
            .set("ui.account_filter", Value::String(value.to_string()));
        self.update_account_header();
        self.rebuild_chats();
        self.rebuild_contacts();
    }

    fn set_presence(&self, account_id: i64, show: &str, status: Option<String>) {
        self.account_popover.popdown();
        let core = Arc::clone(&self.ctx.core);
        let show_s = show.to_string();
        self.ctx.spawn_bg_res(
            async move {
                if show_s == "offline" {
                    core.disconnect_account(account_id, true).await;
                    return Ok(());
                }
                let st = status.unwrap_or_else(|| {
                    core.accounts
                        .get(account_id)
                        .map(|a| a.status)
                        .unwrap_or_default()
                });
                let _ = core
                    .accounts
                    .set_option(account_id, "_show", Value::String(show_s.clone()))
                    .await;
                let _ = core
                    .accounts
                    .set_option(account_id, "_status", Value::String(st.clone()))
                    .await;
                if let Some(sess) = core.sessions.get(account_id)
                    && sess.online()
                {
                    let _ = sess.send_presence(&show_s, &st, None, None, &[]);
                } else {
                    core.connect_account(account_id).await?;
                }
                Ok(())
            },
            |_| {},
        );
    }

    fn open_saved_messages(&self, account_id: i64) {
        self.account_popover.popdown();
        let s = self.clone();
        let core = Arc::clone(&self.ctx.core);
        self.ctx.spawn_bg_res(
            async move { core.chats.open_saved_messages(account_id).await },
            move |chat| {
                s.stack.set_visible_child_name("chats");
                s.emit_select_chat(chat.row.id);
            },
        );
    }

    fn open_contact(&self, c: ContactRuntime) {
        let s = self.clone();
        let core = Arc::clone(&self.ctx.core);
        self.ctx.spawn_bg_res(
            async move {
                core.chats
                    .get_or_create(c.row.account_id, &c.row.jid, "chat", &c.display_name, true, false)
                    .await
            },
            move |chat| {
                s.stack.set_visible_child_name("chats");
                s.emit_select_chat(chat.row.id);
            },
        );
    }

    fn show_chat_menu(&self, target: &gtk::Widget, chat: ChatRuntime) {
        let group = gio::SimpleActionGroup::new();
        let cid = chat.row.id;

        {
            let ctx = Arc::clone(&self.ctx);
            let pinned = chat.row.pinned;
            let a = gio::SimpleAction::new("pin", None);
            a.connect_activate(move |_, _| {
                let core = Arc::clone(&ctx.core);
                ctx.spawn_bg_res(
                    async move { core.chats.set_pinned(cid, !pinned).await },
                    |_| {},
                );
            });
            group.add_action(&a);
        }
        {
            let s = self.clone();
            let ch = chat.clone();
            let a = gio::SimpleAction::new("rename", None);
            a.connect_activate(move |_, _| s.prompt_rename(&ch));
            group.add_action(&a);
        }
        {
            let ctx = Arc::clone(&self.ctx);
            let archived = chat.row.archived;
            let a = gio::SimpleAction::new("archive", None);
            a.connect_activate(move |_, _| {
                let core = Arc::clone(&ctx.core);
                ctx.spawn_bg_res(
                    async move { core.chats.set_archived(cid, !archived).await },
                    |_| {},
                );
            });
            group.add_action(&a);
        }
        {
            let ctx = Arc::clone(&self.ctx);
            let a = gio::SimpleAction::new("read", None);
            a.connect_activate(move |_, _| {
                let core = Arc::clone(&ctx.core);
                ctx.spawn_bg_res(
                    async move { core.messaging.mark_read(cid).await },
                    |_| {},
                );
            });
            group.add_action(&a);
        }
        {
            let ctx = Arc::clone(&self.ctx);
            let now_ms = chrono::Utc::now().timestamp_millis();
            let next_muted = if chat.is_muted(now_ms) { 0 } else { -1 };
            let a = gio::SimpleAction::new("mute", None);
            a.connect_activate(move |_, _| {
                let core = Arc::clone(&ctx.core);
                ctx.spawn_bg_res(
                    async move { core.chats.set_muted(cid, next_muted).await },
                    |_| {},
                );
            });
            group.add_action(&a);
        }
        {
            let s = self.clone();
            let ch = chat.clone();
            let a = gio::SimpleAction::new("close", None);
            a.connect_activate(move |_, _| s.close_chat(&ch));
            group.add_action(&a);
        }

        target.insert_action_group("row", Some(&group));
        let menu = gio::Menu::new();
        menu.append(
            Some(if chat.row.pinned { "Unpin" } else { "Pin" }),
            Some("row.pin"),
        );
        menu.append(Some("Rename…"), Some("row.rename"));
        if chat.row.unread > 0 {
            menu.append(Some("Mark as read"), Some("row.read"));
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        menu.append(
            Some(if chat.is_muted(now_ms) { "Unmute" } else { "Mute" }),
            Some("row.mute"),
        );
        menu.append(
            Some(if chat.row.archived {
                "Unarchive"
            } else {
                "Archive"
            }),
            Some("row.archive"),
        );
        menu.append(
            Some(if chat.is_group() {
                "Leave group"
            } else {
                "Close chat"
            }),
            Some("row.close"),
        );

        let pop = gtk::PopoverMenu::from_model(Some(&menu));
        pop.set_parent(target);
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

    fn prompt_rename(&self, chat: &ChatRuntime) {
        let dlg = adw::Dialog::builder()
            .title("Rename chat")
            .content_width(360)
            .content_height(180)
            .build();
        let tv = adw::ToolbarView::new();
        tv.add_top_bar(&adw::HeaderBar::new());
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(12);
        body.set_margin_bottom(16);
        body.set_margin_start(16);
        body.set_margin_end(16);
        let grp = adw::PreferencesGroup::new();
        let entry = adw::EntryRow::builder()
            .title("Name")
            .text(&chat.row.name)
            .build();
        grp.add(&entry);
        body.append(&grp);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let save = gtk::Button::with_label("Save");
        save.add_css_class("suggested-action");
        actions.append(&cancel);
        actions.append(&save);
        body.append(&actions);
        tv.set_content(Some(&body));
        dlg.set_child(Some(&tv));

        let d1 = dlg.clone();
        cancel.connect_clicked(move |_| {
            d1.close();
        });

        let do_save: Rc<dyn Fn()> = {
            let ctx = Arc::clone(&self.ctx);
            let row = chat.row.clone();
            let e = entry.clone();
            let d2 = dlg.clone();
            Rc::new(move || {
                let mut r = row.clone();
                r.name = e.text().trim().to_string();
                d2.close();
                let core = Arc::clone(&ctx.core);
                ctx.spawn_bg_res(async move { core.chats.save(&r).await }, |_| {});
            })
        };
        let ds1 = Rc::clone(&do_save);
        entry.connect_entry_activated(move |_| ds1());
        save.connect_clicked(move |_| do_save());

        if let Some(w) = self.ctx.window() {
            dlg.present(Some(&w));
        } else {
            dlg.present(None::<&gtk::Widget>);
        }
        entry.grab_focus();
    }

    fn close_chat(&self, chat: &ChatRuntime) {
        let cid = chat.row.id;
        let core = Arc::clone(&self.ctx.core);
        if chat.is_group() {
            let aid = chat.row.account_id;
            let jid = chat.row.jid.clone();
            self.ctx.spawn_bg_res(
                async move {
                    if let Some(sess) = core.sessions.get(aid) {
                        core.muc.leave(&sess, &jid, true).await
                    } else {
                        core.chats.close(cid).await
                    }
                },
                |_| {},
            );
        } else {
            self.ctx
                .spawn_bg_res(async move { core.chats.close(cid).await }, |_| {});
        }
    }

    pub fn focus_search(&self) {
        self.stack.set_visible_child_name("chats");
        self.search.grab_focus();
    }

    pub fn select_relative(&self, delta: i32) {
        let n = self.chat_store.n_items() as i32;
        if n <= 0 {
            return;
        }
        let cur = self.chat_selection.selected();
        let idx = if cur == gtk::INVALID_LIST_POSITION {
            0
        } else {
            ((cur as i32) + delta).rem_euclid(n) as u32
        };
        if let Some(item) = self.chat_store.item(idx).and_downcast::<ChatObject>() {
            self.emit_select_chat(item.id());
        }
    }

    pub fn select_unread(&self, delta: i32) {
        let n = self.chat_store.n_items() as i32;
        if n <= 0 {
            return;
        }
        let cur = self.chat_selection.selected();
        let start = if cur == gtk::INVALID_LIST_POSITION {
            0
        } else {
            cur as i32
        };
        let cur_id = self.current_chat_id.get();
        for step in 1..=n {
            let idx = (start + delta * step).rem_euclid(n) as u32;
            if let Some(item) = self.chat_store.item(idx).and_downcast::<ChatObject>() {
                let c = item.get();
                if (c.row.unread > 0 || c.row.mentions > 0) && cur_id != Some(c.row.id) {
                    self.emit_select_chat(c.row.id);
                    return;
                }
            }
        }
        self.select_relative(delta);
    }

    pub fn select_index(&self, idx: u32) {
        if let Some(item) = self.chat_store.item(idx).and_downcast::<ChatObject>() {
            self.emit_select_chat(item.id());
        }
    }
}

pub fn account_state_text(acc: &AccountRuntime) -> String {
    if !acc.row.enabled {
        return "Disabled".to_string();
    }
    match acc.state {
        AccountState::Online => widgets::presence_text(&acc.show, &acc.status),
        AccountState::Error => {
            if acc.error.is_empty() {
                "Not connected".to_string()
            } else {
                acc.error.clone()
            }
        }
        AccountState::Connecting => "Connecting…".to_string(),
        AccountState::Locked => "Password needed".to_string(),
        AccountState::Disabled => "Disabled".to_string(),
        AccountState::Offline => "Offline".to_string(),
    }
}
