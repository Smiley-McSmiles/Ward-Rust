//! Main application window: `adw::OverlaySplitView`, toast overlay, welcome flow,
//! embedded `ConversationView`, keyboard shortcuts, and core prompt dialogs.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::{gdk, gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use serde_json::{Value, json};
use ward_core::{APP_NAME, AccountState, CoreEvent};

use crate::chat::{CallController, ConversationView};
use crate::context::AppContext;
use crate::details;
use crate::dialogs;
use crate::sidebar::{Sidebar, SidebarCallbacks};
use crate::tools;
use crate::trust;
use crate::welcome::WelcomePage;
use crate::widgets;

pub struct MainWindow {
    pub ctx: Arc<AppContext>,
    pub window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    top_stack: gtk::Stack,
    split: adw::OverlaySplitView,
    content_stack: gtk::Stack,
    pub sidebar: Sidebar,
    pub conversation: ConversationView,
    pub calls: CallController,
    welcome: Rc<RefCell<Option<WelcomePage>>>,
    current_chat_id: Rc<Cell<Option<i64>>>,
    narrow: Rc<Cell<bool>>,
    asked_password: Rc<RefCell<HashSet<i64>>>,
    quitting: Rc<Cell<bool>>,
    on_quit: Rc<RefCell<Option<Rc<dyn Fn(bool)>>>>,
}

impl MainWindow {
    pub fn new(
        app: &adw::Application,
        ctx: Arc<AppContext>,
        calls: CallController,
        on_quit: impl Fn(bool) + 'static,
    ) -> Rc<Self> {
        let settings = &ctx.core.settings;
        let width = settings.get_i64("window.width").clamp(360, 4096) as i32;
        let height = settings.get_i64("window.height").clamp(294, 4096) as i32;

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title(APP_NAME)
            .default_width(width)
            .default_height(height)
            .build();
        window.set_size_request(360, 294);
        if settings.get_bool("window.maximized") {
            window.maximize();
        }
        ctx.set_window(Some(&window));

        let toasts = adw::ToastOverlay::new();
        window.set_content(Some(&toasts));

        let top_stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        toasts.set_child(Some(&top_stack));

        // Loading page
        let loading = adw::StatusPage::builder()
            .title(APP_NAME)
            .icon_name(ward_core::APP_ID)
            .child(&adw::Spinner::new())
            .build();
        top_stack.add_named(&loading, Some("loading"));

        // Split view
        let split = adw::OverlaySplitView::builder()
            .min_sidebar_width(280.0)
            .max_sidebar_width(380.0)
            .sidebar_width_fraction(0.3)
            .pin_sidebar(false)
            .show_sidebar(true)
            .build();

        let sidebar = Sidebar::new(Arc::clone(&ctx));
        split.set_sidebar(Some(sidebar.widget()));

        let content_stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();

        let empty_view = adw::ToolbarView::new();
        let empty_header = adw::HeaderBar::builder().show_title(false).build();
        let empty_sidebar_btn = gtk::Button::builder()
            .icon_name("sidebar-show-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Toggle chat list")
            .build();
        {
            let ctx_es = Arc::clone(&ctx);
            empty_sidebar_btn.connect_clicked(move |_| ctx_es.toggle_sidebar());
        }
        empty_header.pack_start(&empty_sidebar_btn);
        empty_view.add_top_bar(&empty_header);
        let empty = adw::StatusPage::builder()
            .icon_name("ward-chat-symbolic")
            .title("No chat selected")
            .description("Pick a chat on the left, or start a new one")
            .build();
        let start_btn = gtk::Button::builder()
            .label("New chat")
            .action_name("win.start-chat")
            .halign(gtk::Align::Center)
            .build();
        start_btn.add_css_class("pill");
        empty.set_child(Some(&start_btn));
        empty_view.set_content(Some(&empty));
        content_stack.add_named(&empty_view, Some("empty"));

        let conversation = ConversationView::new(Arc::clone(&ctx));
        content_stack.add_named(conversation.widget(), Some("chat"));

        split.set_content(Some(&content_stack));

        top_stack.add_named(&split, Some("main"));

        let mw = Rc::new(Self {
            ctx: Arc::clone(&ctx),
            window: window.clone(),
            toasts: toasts.clone(),
            top_stack,
            split: split.clone(),
            content_stack,
            sidebar,
            conversation,
            calls,
            welcome: Rc::new(RefCell::new(None)),
            current_chat_id: Rc::new(Cell::new(None)),
            narrow: Rc::new(Cell::new(false)),
            asked_password: Rc::new(RefCell::new(HashSet::new())),
            quitting: Rc::new(Cell::new(false)),
            on_quit: Rc::new(RefCell::new(Some(Rc::new(on_quit)))),
        });

        // Breakpoint for responsive collapse
        if let Ok(cond) = adw::BreakpointCondition::parse("max-width: 640sp") {
            let bp = adw::Breakpoint::new(cond);
            bp.add_setter(&split, "collapsed", Some(&true.to_value()));
            let mw_a = Rc::clone(&mw);
            bp.connect_apply(move |_| mw_a.set_narrow(true));
            let mw_u = Rc::clone(&mw);
            bp.connect_unapply(move |_| mw_u.set_narrow(false));
            window.add_breakpoint(bp);
        }

        mw.wire_context_hooks();
        mw.wire_sidebar();
        mw.install_actions(app);
        mw.wire_window_signals();
        mw.ready();
        mw
    }

    fn wire_context_hooks(self: &Rc<Self>) {
        let toasts_w = self.toasts.downgrade();
        self.ctx.set_toast_hook(Some(Rc::new(move |msg| {
            if let Some(t) = toasts_w.upgrade() {
                let toast = adw::Toast::new(msg);
                toast.set_timeout(4);
                t.add_toast(toast);
            }
        })));

        let mw_w = Rc::downgrade(self);
        self.ctx.set_open_chat_hook(Some(Rc::new(move |cid, center| {
            if let Some(mw) = mw_w.upgrade() {
                mw.show_chat(Some(cid), center, false);
            }
        })));

        let ctx_d = Arc::clone(&self.ctx);
        self.ctx.set_open_details_hook(Some(Rc::new(move |cid| {
            details::show_details_dialog(Arc::clone(&ctx_d), cid);
        })));

        let ctx_t = Arc::clone(&self.ctx);
        self.ctx.set_open_trust_hook(Some(Rc::new(move |aid, jid| {
            trust::show_devices_dialog(
                Arc::clone(&ctx_t),
                aid,
                jid,
                ctx_t.window().as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
            );
        })));

        let ctx_lb = Arc::clone(&self.ctx);
        self.ctx.set_open_lightbox_hook(Some(Rc::new(move |path| {
            widgets::open_lightbox(ctx_lb.window().as_ref(), path);
        })));

        let ctx_fwd = Arc::clone(&self.ctx);
        self.ctx.set_open_forward_hook(Some(Rc::new(move |cid, mid| {
            dialogs::show_forward_dialog(Arc::clone(&ctx_fwd), cid, mid);
        })));

        let ctx_md = Arc::clone(&self.ctx);
        self.ctx.set_open_message_details_hook(Some(Rc::new(move |cid, mid| {
            dialogs::show_message_details(Arc::clone(&ctx_md), cid, mid);
        })));

        let split_w = self.split.downgrade();
        self.ctx.set_show_sidebar_hook(Some(Rc::new(move |show| {
            if let Some(sp) = split_w.upgrade() {
                sp.set_show_sidebar(show);
            }
        })));

        let split_t = self.split.downgrade();
        self.ctx.set_toggle_sidebar_hook(Some(Rc::new(move || {
            if let Some(sp) = split_t.upgrade() {
                sp.set_show_sidebar(!sp.shows_sidebar());
            }
        })));

        let calls_c = self.calls.clone();
        self.ctx.set_start_call_hook(Some(Rc::new(move |cid, video| {
            calls_c.start_call(cid, video);
        })));

        let calls_o = self.calls.clone();
        self.ctx.set_open_call_hook(Some(Rc::new(move |call_id| {
            calls_o.present_call(call_id);
        })));
    }

    fn wire_sidebar(self: &Rc<Self>) {
        let mw1 = Rc::downgrade(self);
        let mw2 = Rc::downgrade(self);
        let mw3 = Rc::downgrade(self);
        let mw4 = Rc::downgrade(self);
        let mw5 = Rc::downgrade(self);
        let mw6 = Rc::downgrade(self);

        self.sidebar.set_callbacks(SidebarCallbacks {
            on_select_chat: Rc::new(move |cid| {
                if let Some(mw) = mw1.upgrade() {
                    mw.show_chat(Some(cid), None, false);
                }
            }),
            on_show_requests: Rc::new(move || {
                if let Some(mw) = mw2.upgrade() {
                    dialogs::show_requests_dialog(Arc::clone(&mw.ctx));
                }
            }),
            on_show_welcome_add: Rc::new(move || {
                if let Some(mw) = mw3.upgrade() {
                    mw.show_welcome(true);
                }
            }),
            on_show_profile: Rc::new(move |aid| {
                if let Some(mw) = mw4.upgrade() {
                    dialogs::show_profile_dialog(Arc::clone(&mw.ctx), aid);
                }
            }),
            on_ask_password: Rc::new(move |aid| {
                if let Some(mw) = mw5.upgrade() {
                    dialogs::show_password_dialog(Arc::clone(&mw.ctx), aid);
                }
            }),
            on_show_certificate: Rc::new(move |aid| {
                if let Some(mw) = mw6.upgrade() {
                    mw.ctx.toast("Reconnect to inspect the server certificate");
                    let core = Arc::clone(&mw.ctx.core);
                    mw.ctx
                        .spawn_bg_res(async move { core.connect_account(aid).await }, |_| {});
                }
            }),
        });
    }

    fn install_actions(self: &Rc<Self>, app: &adw::Application) {
        let add_act = |name: &str, accels: &[&str], cb: Box<dyn Fn(&Self)>| {
            let a = gio::SimpleAction::new(name, None);
            let mw_w = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(mw) = mw_w.upgrade() {
                    cb(&mw);
                }
            });
            self.window.add_action(&a);
            if !accels.is_empty() {
                let full = format!("win.{name}");
                app.set_accels_for_action(&full, accels);
            }
        };

        add_act(
            "start-chat",
            &["<Ctrl>n"],
            Box::new(|mw| {
                if mw.need_account() {
                    let aid = mw.sidebar.main_account().map(|a| a.row.id);
                    dialogs::show_start_chat(Arc::clone(&mw.ctx), aid, "");
                }
            }),
        );
        add_act(
            "sync-all",
            &["<Ctrl><Shift>r"],
            Box::new(|mw| {
                let ctx = Arc::clone(&mw.ctx);
                let core = Arc::clone(&ctx.core);
                let c2 = Arc::clone(&ctx);
                let sb = mw.sidebar.clone();
                let conv = mw.conversation.clone();
                ctx.toast("Syncing XMPP and Matrix accounts…");
                ctx.spawn_bg(
                    async move { core.resync_history(None).await },
                    move |rep| {
                        sb.refresh_all();
                        if let Some(cid) = conv.current_chat_id() {
                            conv.open_chat(cid, None);
                        }
                        if !rep.errors.is_empty() {
                            c2.toast(&format!(
                                "Sync completed with errors: {}",
                                rep.errors.join("; ")
                            ));
                        } else {
                            c2.toast(&format!(
                                "Synced: {} XMPP pages, {} Matrix messages, {} keys",
                                rep.xmpp_messages, rep.matrix_messages, rep.restored_keys
                            ));
                        }
                    },
                );
            }),
        );
        add_act(
            "saved-messages",
            &["<Ctrl><Shift>s"],
            Box::new(|mw| mw.open_saved_messages()),
        );
        add_act(
            "new-group",
            &["<Ctrl><Shift>n"],
            Box::new(|mw| {
                if mw.need_account() {
                    let aid = mw.sidebar.main_account().map(|a| a.row.id);
                    dialogs::show_new_group(Arc::clone(&mw.ctx), aid);
                }
            }),
        );
        add_act(
            "join-group",
            &["<Ctrl>j"],
            Box::new(|mw| {
                if mw.need_account() {
                    let aid = mw.sidebar.main_account().map(|a| a.row.id);
                    dialogs::show_join_group(Arc::clone(&mw.ctx), aid, "", "");
                }
            }),
        );
        add_act(
            "add-contact",
            &["<Ctrl><Shift>a"],
            Box::new(|mw| {
                if mw.need_account() {
                    let aid = mw.sidebar.main_account().map(|a| a.row.id);
                    dialogs::show_add_contact(Arc::clone(&mw.ctx), aid, "", "");
                }
            }),
        );
        add_act(
            "quick-switcher",
            &["<Ctrl>k"],
            Box::new(|mw| dialogs::show_quick_switcher(Arc::clone(&mw.ctx))),
        );
        add_act(
            "search-chats",
            &["<Ctrl><Shift>f"],
            Box::new(|mw| mw.sidebar.focus_search()),
        );
        add_act(
            "search-chat",
            &["<Ctrl>f"],
            Box::new(|mw| {
                if mw.current_chat_id.get().is_some() {
                    mw.conversation.show_search();
                }
            }),
        );
        add_act(
            "next-chat",
            &["<Alt>Down", "<Ctrl>Page_Down"],
            Box::new(|mw| mw.sidebar.select_relative(1)),
        );
        add_act(
            "prev-chat",
            &["<Alt>Up", "<Ctrl>Page_Up"],
            Box::new(|mw| mw.sidebar.select_relative(-1)),
        );
        add_act(
            "next-unread",
            &["<Ctrl>Tab"],
            Box::new(|mw| mw.sidebar.select_unread(1)),
        );
        add_act(
            "prev-unread",
            &["<Ctrl><Shift>Tab", "<Ctrl><Shift>ISO_Left_Tab"],
            Box::new(|mw| mw.sidebar.select_unread(-1)),
        );
        add_act(
            "chat-details",
            &["<Ctrl><Shift>i"],
            Box::new(|mw| {
                if let Some(cid) = mw.current_chat_id.get() {
                    details::show_details_dialog(Arc::clone(&mw.ctx), cid);
                }
            }),
        );
        add_act(
            "mark-read",
            &["<Ctrl><Shift>r"],
            Box::new(|mw| {
                if let Some(cid) = mw.current_chat_id.get() {
                    let core = Arc::clone(&mw.ctx.core);
                    mw.ctx.spawn_bg_res(
                        async move { core.messaging.mark_read(cid).await },
                        |_| {},
                    );
                }
            }),
        );
        add_act(
            "toggle-mute",
            &["<Ctrl><Shift>m"],
            Box::new(|mw| {
                if let Some(cid) = mw.current_chat_id.get()
                    && let Some(chat) = mw.ctx.core.chats.get(cid)
                {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let next = if chat.is_muted(now_ms) { 0 } else { -1 };
                    let core = Arc::clone(&mw.ctx.core);
                    mw.ctx
                        .spawn_bg_res(async move { core.chats.set_muted(cid, next).await }, |_| {});
                }
            }),
        );
        add_act(
            "toggle-pin",
            &["<Ctrl><Shift>p"],
            Box::new(|mw| {
                if let Some(cid) = mw.current_chat_id.get()
                    && let Some(chat) = mw.ctx.core.chats.get(cid)
                {
                    let next = !chat.row.pinned;
                    let core = Arc::clone(&mw.ctx.core);
                    mw.ctx.spawn_bg_res(
                        async move { core.chats.set_pinned(cid, next).await },
                        |_| {},
                    );
                }
            }),
        );
        add_act(
            "reply-last",
            &["<Ctrl>r"],
            Box::new(|mw| {
                if mw.current_chat_id.get().is_some() {
                    mw.conversation.reply_last();
                }
            }),
        );
        add_act(
            "focus-composer",
            &["<Ctrl>l"],
            Box::new(|mw| {
                if mw.current_chat_id.get().is_some() {
                    mw.conversation.focus_composer();
                }
            }),
        );
        add_act(
            "zoom-in",
            &["<Ctrl>plus", "<Ctrl>equal", "<Ctrl>KP_Add"],
            Box::new(|mw| mw.zoom(10)),
        );
        add_act(
            "zoom-out",
            &["<Ctrl>minus", "<Ctrl>KP_Subtract"],
            Box::new(|mw| mw.zoom(-10)),
        );
        add_act(
            "zoom-reset",
            &["<Ctrl>0", "<Ctrl>KP_0"],
            Box::new(|mw| mw.zoom(0)),
        );
        add_act(
            "admin",
            &[],
            Box::new(|mw| {
                mw.pick_enabled_account(|ctx, aid| {
                    crate::admin::show_admin_dialog(
                        Arc::clone(&ctx),
                        aid,
                        ctx.window().as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
                    );
                });
            }),
        );
        add_act(
            "xml-console",
            &[],
            Box::new(|mw| {
                if mw.ctx.core.settings.get_bool("advanced.devtools") {
                    tools::show_xml_console(Arc::clone(&mw.ctx));
                } else {
                    let ctx_c = Arc::clone(&mw.ctx);
                    widgets::alert(
                        Some(&mw.window),
                        "Turn on developer tools?",
                        "The Protocol console shows the raw protocol, including message contents.",
                        &[
                            ("cancel", "Cancel", adw::ResponseAppearance::Default),
                            ("on", "Turn on", adw::ResponseAppearance::Suggested),
                        ],
                        None::<&gtk::Widget>,
                        move |resp| {
                            if resp == "on" {
                                let _ = ctx_c
                                    .core
                                    .settings
                                    .set("advanced.devtools", Value::Bool(true));
                                tools::show_xml_console(Arc::clone(&ctx_c));
                            }
                        },
                    );
                }
            }),
        );
        add_act(
            "disco",
            &[],
            Box::new(|mw| {
                mw.pick_enabled_account(|ctx, aid| {
                    tools::show_disco_browser(
                        Arc::clone(&ctx),
                        aid,
                        ctx.window().as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
                    );
                });
            }),
        );
        for i in 1..=9u32 {
            let act_name = format!("chat-{i}");
            let accel = format!("<Alt>{i}");
            add_act(
                &act_name,
                &[&accel],
                Box::new(move |mw| mw.sidebar.select_index(i - 1)),
            );
        }
        add_act(
            "toggle-sidebar",
            &["F9"],
            Box::new(|mw| mw.ctx.toggle_sidebar()),
        );
        add_act(
            "show-help-overlay",
            &["<Ctrl>question", "<Ctrl>slash", "F1"],
            Box::new(|mw| show_shortcuts_dialog(&mw.window)),
        );
        add_act("close", &[], Box::new(|mw| mw.window.close()));
    }

    fn wire_window_signals(self: &Rc<Self>) {
        let mw_c = Rc::downgrade(self);
        self.window.connect_close_request(move |w| {
            let Some(mw) = mw_c.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let (width, height) = w.default_size();
            if !w.is_maximized() && width > 0 && height > 0 {
                let _ = mw.ctx.core.settings.set("window.width", json!(width));
                let _ = mw.ctx.core.settings.set("window.height", json!(height));
            }
            let _ = mw
                .ctx
                .core
                .settings
                .set("window.maximized", Value::Bool(w.is_maximized()));
            let _ = mw.ctx.core.settings.flush();

            if mw.quitting.get() {
                return glib::Propagation::Proceed;
            }
            if mw.ctx.core.settings.get_bool("general.background") {
                w.set_visible(false);
                mw.ctx.core.set_window_focused(false);
                return glib::Propagation::Stop;
            }
            if let Some(cb) = mw.on_quit.borrow().as_ref() {
                cb(false);
            }
            glib::Propagation::Stop
        });

        let mw_f1 = Rc::downgrade(self);
        self.window.connect_is_active_notify(move |_| {
            if let Some(mw) = mw_f1.upgrade() {
                mw.update_focus();
            }
        });
        let mw_f2 = Rc::downgrade(self);
        self.window.connect_visible_notify(move |_| {
            if let Some(mw) = mw_f2.upgrade() {
                mw.update_focus();
            }
        });

        let mw_nav = Rc::downgrade(self);
        self.split.connect_show_sidebar_notify(move |sp| {
            if let Some(mw) = mw_nav.upgrade()
                && mw.narrow.get()
                && sp.shows_sidebar()
            {
                mw.ctx.core.set_viewing(None);
            }
        });

        // Ctrl+W capture
        let close_keys = gtk::EventControllerKey::new();
        close_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w_c = self.window.clone();
        close_keys.connect_key_pressed(move |_, kv, _, state| {
            if (kv == gdk::Key::w || kv == gdk::Key::W)
                && state.contains(gdk::ModifierType::CONTROL_MASK)
            {
                w_c.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.window.add_controller(close_keys);
    }

    pub fn set_quitting(&self) {
        self.quitting.set(true);
    }

    fn update_focus(&self) {
        let active = self.window.is_active() && self.window.is_visible();
        self.ctx.core.set_window_focused(active);
        if active && let Some(cid) = self.current_chat_id.get() {
            if self.conversation.is_at_bottom() {
                self.ctx.core.set_viewing(Some(cid));
                self.ctx.core.notifier.chat_read(cid);
                if self
                    .ctx
                    .core
                    .chats
                    .get(cid)
                    .is_some_and(|c| c.row.unread > 0 || c.row.mentions > 0)
                {
                    let core = Arc::clone(&self.ctx.core);
                    self.ctx.spawn_detached(async move {
                        let _ = core.messaging.mark_read(cid).await;
                    });
                }
            } else {
                self.ctx.core.set_viewing(None);
            }
        } else if !active {
            self.ctx.core.set_viewing(None);
        }
    }

    pub fn ready(&self) {
        self.sync_accounts_view();
        self.sidebar.refresh_all();
        let last = self.ctx.core.settings.get_str("ui.last_chat");
        if let Ok(cid) = last.parse::<i64>()
            && !self.ctx.core.accounts.list().is_empty()
            && let Some(chat) = self.ctx.core.chats.get(cid)
            && chat.row.open
            && !self.narrow.get()
        {
            self.show_chat(Some(cid), None, false);
        }
    }

    fn sync_accounts_view(&self) {
        if self.ctx.core.accounts.list().is_empty() {
            self.show_chat(None, None, false);
            self.show_welcome(false);
        } else {
            self.top_stack.set_visible_child_name("main");
            if let Some(w) = self.welcome.borrow_mut().take()
                && w.widget().parent().as_ref() == Some(self.top_stack.upcast_ref::<gtk::Widget>())
            {
                self.top_stack.remove(w.widget());
            }
        }
    }

    pub fn show_welcome(&self, adding: bool) {
        if adding {
            let dlg = adw::Dialog::builder()
                .title("Add account")
                .content_width(460)
                .content_height(640)
                .build();
            let wp = WelcomePage::new(
                Arc::clone(&self.ctx),
                Some(dlg.clone()),
                || {},
                {
                    let c = Arc::clone(&self.ctx);
                    move |uri| c.open_uri(&uri)
                },
            );
            *self.welcome.borrow_mut() = Some(wp.clone());
            dlg.set_child(Some(wp.widget()));
            dlg.present(Some(&self.window));
            return;
        }
        if self.welcome.borrow().is_none() {
            let wp = WelcomePage::new(
                Arc::clone(&self.ctx),
                None,
                || {},
                {
                    let c = Arc::clone(&self.ctx);
                    move |uri| c.open_uri(&uri)
                },
            );
            self.top_stack.add_named(wp.widget(), Some("welcome"));
            *self.welcome.borrow_mut() = Some(wp);
        }
        self.top_stack.set_visible_child_name("welcome");
    }

    pub fn use_invite_uri(&self, uri: &str) {
        if let Some(wp) = self.welcome.borrow().as_ref() {
            wp.use_invite(uri);
        }
    }

    pub fn show_chat(&self, chat_id: Option<i64>, center_msg_id: Option<i64>, force: bool) {
        if chat_id == self.current_chat_id.get() && center_msg_id.is_none() && !force {
            if chat_id.is_some() && self.narrow.get() {
                self.split.set_show_sidebar(false);
            }
            return;
        }
        self.current_chat_id.set(chat_id);
        self.sidebar.set_current_chat(chat_id);

        let Some(cid) = chat_id else {
            self.conversation.clear();
            self.content_stack.set_visible_child_name("empty");
            self.ctx.core.set_viewing(None);
            self.split.set_show_sidebar(true);
            return;
        };

        if let Some(chat) = self.ctx.core.chats.get(cid) {
            if !chat.row.open {
                let mut row = chat.row;
                row.open = true;
                let core = Arc::clone(&self.ctx.core);
                self.ctx
                    .spawn_bg_res(async move { core.chats.save(&row).await }, |_| {});
            }
        }

        if self.content_stack.visible_child_name().as_deref() != Some("chat") {
            let old_type = self.content_stack.transition_type();
            self.content_stack
                .set_transition_type(gtk::StackTransitionType::None);
            self.content_stack.set_visible_child_name("chat");
            self.content_stack.set_transition_type(old_type);
        }
        self.conversation.open_chat(cid, center_msg_id);
        self.ctx.core.set_viewing(Some(cid));
        self.ctx.core.notifier.chat_read(cid);
        if self.narrow.get() {
            self.split.set_show_sidebar(false);
        }
        let _ = self
            .ctx
            .core
            .settings
            .set("ui.last_chat", Value::String(cid.to_string()));
    }

    fn set_narrow(&self, narrow: bool) {
        self.narrow.set(narrow);
        self.ctx.set_narrow(narrow);
        self.conversation.set_narrow(narrow);
        self.split.set_collapsed(narrow);
        if narrow {
            self.split
                .set_show_sidebar(self.current_chat_id.get().is_none());
        } else {
            self.split.set_show_sidebar(true);
        }
    }

    fn need_account(&self) -> bool {
        if self.ctx.core.accounts.list().is_empty() {
            self.show_welcome(false);
            false
        } else {
            true
        }
    }

    pub fn open_saved_messages(&self) {
        if !self.need_account() {
            return;
        }
        let acc_filter = self.sidebar.account_filter();
        if !acc_filter.is_empty()
            && let Some(acc) = self.sidebar.main_account()
        {
            let aid = acc.row.id;
            let core = Arc::clone(&self.ctx.core);
            let ctx = Arc::clone(&self.ctx);
            self.ctx.spawn_bg_res(
                async move { core.chats.open_saved_messages(aid).await },
                move |chat| ctx.open_chat(chat.row.id, None),
            );
            return;
        }
        self.pick_enabled_account(|ctx, aid| {
            let core = Arc::clone(&ctx.core);
            let ctx_c = Arc::clone(&ctx);
            ctx.spawn_bg_res(
                async move { core.chats.open_saved_messages(aid).await },
                move |chat| ctx_c.open_chat(chat.row.id, None),
            );
        });
    }

    fn zoom(&self, delta: i64) {
        let cur = self.ctx.core.settings.get_i64("appearance.text_scale");
        let next = if delta == 0 {
            100
        } else {
            (cur + delta).clamp(80, 200)
        };
        let _ = self
            .ctx
            .core
            .settings
            .set("appearance.text_scale", json!(next));
    }

    fn pick_enabled_account(&self, cb: impl Fn(Arc<AppContext>, i64) + 'static) {
        let accounts: Vec<_> = self
            .ctx
            .core
            .accounts
            .list()
            .into_iter()
            .filter(|a| a.row.enabled)
            .collect();
        if accounts.is_empty() {
            self.ctx.toast("No account is enabled");
            return;
        }
        if accounts.len() == 1 {
            cb(Arc::clone(&self.ctx), accounts[0].row.id);
            return;
        }
        let ctx_c = Arc::clone(&self.ctx);
        dialogs::show_account_picker(
            Arc::clone(&self.ctx),
            Some(self.window.upcast_ref::<gtk::Widget>()),
            move |acc| cb(Arc::clone(&ctx_c), acc.row.id),
        );
    }

    pub fn handle_core_event(&self, ev: &CoreEvent) {
        if let Some(wp) = self.welcome.borrow().as_ref() {
            wp.handle_core_event(ev);
        }
        self.sidebar.handle_core_event(ev);
        self.conversation.on_core_event(ev);
        self.calls.on_core_event(ev);

        match ev {
            CoreEvent::AccountUpdated(_) | CoreEvent::AccountRemoved(_) => {
                self.sync_accounts_view();
            }
            CoreEvent::AccountStateChanged {
                account_id, state, ..
            } => {
                if let Some(acc) = self.ctx.core.accounts.get(*account_id) {
                    if *state == AccountState::Locked
                        || (*state == AccountState::Error && acc.error_kind == "password-needed")
                    {
                        if self.asked_password.borrow_mut().insert(*account_id) {
                            dialogs::show_password_dialog(Arc::clone(&self.ctx), *account_id);
                        }
                    } else if *state == AccountState::Error && acc.error_kind == "auth" {
                        self.ctx
                            .toast(&format!("{}: the password was not accepted", acc.row.jid));
                    }
                }
            }
            CoreEvent::CertProblem {
                account_id,
                host,
                sha256,
                reason,
            } => {
                dialogs::show_certificate_dialog(
                    Arc::clone(&self.ctx),
                    *account_id,
                    host,
                    sha256,
                    reason,
                );
            }
            CoreEvent::PreQuantumWarning {
                chat_id,
                jid,
                protocol,
            } => {
                let proto_label = if protocol == "omemo2" {
                    "OMEMO 2"
                } else {
                    "OMEMO (0.3)"
                };
                let body = format!(
                    "This newly initiated chat with {jid} is using {proto_label}, a pre-quantum encryption protocol. \
                     Unlike PQ, messages encrypted with {proto_label} are not protected against future quantum decryption."
                );
                let ctx_c = Arc::clone(&self.ctx);
                let cid_opt = *chat_id;
                let responses: Vec<(&str, &str, adw::ResponseAppearance)> = if cid_opt.is_some() {
                    vec![
                        ("devices", "Devices & Keys", adw::ResponseAppearance::Default),
                        ("ok", "OK", adw::ResponseAppearance::Suggested),
                    ]
                } else {
                    vec![("ok", "OK", adw::ResponseAppearance::Suggested)]
                };
                widgets::alert(
                    Some(&self.window),
                    "Pre-Quantum Encryption Warning",
                    &body,
                    &responses,
                    None::<&gtk::Widget>,
                    move |resp| {
                        if resp == "devices"
                            && let Some(cid) = cid_opt
                            && let Some(ch) = ctx_c.core.chats.get(cid)
                        {
                            trust::show_devices_dialog(
                                Arc::clone(&ctx_c),
                                ch.row.account_id,
                                &ch.row.jid,
                                ctx_c.window().as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
                            );
                        }
                    },
                );
            }
            CoreEvent::MucInvite {
                account_id,
                room,
                from,
                reason,
                password,
            } => {
                dialogs::show_invitation_dialog(
                    Arc::clone(&self.ctx),
                    *account_id,
                    room,
                    from,
                    reason,
                    password,
                );
            }
            CoreEvent::ChatRemoved(cid) => {
                if self.current_chat_id.get() == Some(*cid) {
                    self.show_chat(None, None, false);
                }
            }
            _ => {}
        }
    }

    pub fn on_setting_changed(&self, key: &str) {
        self.sidebar.on_setting_changed(key);
        if key.starts_with("appearance.") {
            self.conversation.refresh_style();
        }
    }
}

fn show_shortcuts_dialog(parent: &adw::ApplicationWindow) {
    let sections: &[(&str, &[(&str, &str)])] = &[
        (
            "General",
            &[
                ("<Ctrl>k", "Find a chat or contact"),
                ("<Ctrl>n", "New chat"),
                ("<Ctrl><Shift>s", "Saved Messages"),
                ("<Ctrl><Shift>n", "New group"),
                ("<Ctrl>j", "Join a group"),
                ("<Ctrl><Shift>a", "Add a contact"),
                ("<Ctrl>comma", "Preferences"),
                ("<Ctrl>question <Ctrl>slash F1", "Keyboard shortcuts"),
                ("F9", "Toggle chat list"),
                ("F10", "Main menu"),
                ("<Ctrl>w", "Close the window (Ward keeps running in the background)"),
                ("<Ctrl>q", "Quit Ward, including the background service"),
            ],
        ),
        (
            "Chats",
            &[
                ("<Alt>Down <Ctrl>Page_Down", "Next chat"),
                ("<Alt>Up <Ctrl>Page_Up", "Previous chat"),
                ("<Ctrl>Tab", "Next chat with unread messages"),
                ("<Ctrl><Shift>Tab", "Previous chat with unread messages"),
                ("<Alt>1...9", "Go to chat 1 to 9"),
                ("<Ctrl>f", "Search in the chat"),
                ("<Ctrl><Shift>f", "Search chats"),
                ("<Ctrl><Shift>i", "Chat details"),
                ("<Ctrl><Shift>r", "Mark as read"),
                ("<Ctrl><Shift>m", "Mute or unmute"),
                ("<Ctrl><Shift>p", "Pin or unpin"),
                ("Escape", "Back to the chat list (on small screens)"),
            ],
        ),
        (
            "Messages",
            &[
                ("<Ctrl>r", "Reply to the last message"),
                ("<Ctrl>e Up", "Edit your last message"),
                ("Page_Up Page_Down", "Scroll the messages"),
                ("<Ctrl>End", "Jump to the latest message"),
                ("<Ctrl>l", "Write a message"),
            ],
        ),
        (
            "Writing",
            &[
                ("Return", "Send"),
                ("<Shift>Return", "New line"),
                ("Escape", "Cancel reply or edit"),
                ("<Ctrl>b", "Bold"),
                ("<Ctrl>i", "Italic"),
                ("<Ctrl>u <Ctrl>o", "Send a file"),
                ("<Ctrl>z", "Undo"),
                ("<Ctrl><Shift>z", "Redo"),
                ("Tab", "Complete a nickname"),
            ],
        ),
        (
            "Text size",
            &[
                ("<Ctrl>plus", "Larger"),
                ("<Ctrl>minus", "Smaller"),
                ("<Ctrl>0", "Normal"),
            ],
        ),
    ];

    let mut xml = String::from(
        r#"<interface><object class="GtkShortcutsWindow" id="w"><property name="modal">1</property><child><object class="GtkShortcutsSection"><property name="section-name">main</property>"#,
    );
    for (title, items) in sections {
        xml.push_str(r#"<child><object class="GtkShortcutsGroup"><property name="title">"#);
        xml.push_str(&glib::markup_escape_text(title));
        xml.push_str("</property>");
        for (accel, label) in *items {
            xml.push_str(
                r#"<child><object class="GtkShortcutsShortcut"><property name="accelerator">"#,
            );
            xml.push_str(&glib::markup_escape_text(accel));
            xml.push_str(r#"</property><property name="title">"#);
            xml.push_str(&glib::markup_escape_text(label));
            xml.push_str("</property></object></child>");
        }
        xml.push_str("</object></child>");
    }
    xml.push_str("</object></child></object></interface>");

    let builder = gtk::Builder::from_string(&xml);
    if let Some(win) = builder.object::<gtk::Window>("w") {
        win.set_transient_for(Some(parent));
        win.present();
    }
}
