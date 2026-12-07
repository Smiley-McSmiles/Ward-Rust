//! Shared GTK/Tokio application context passed to `ConversationView`, `CallController`, and shell dialogs.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use ward_core::{Core, CoreError};

use crate::runtime;

pub type ToastHook = Rc<dyn Fn(&str)>;
pub type OpenChatHook = Rc<dyn Fn(i64, Option<i64>)>;
pub type OpenDetailsHook = Rc<dyn Fn(i64)>;
pub type OpenTrustHook = Rc<dyn Fn(i64, &str)>;
pub type OpenLightboxHook = Rc<dyn Fn(&Path)>;
pub type OpenCallHook = Rc<dyn Fn(&str)>;
pub type StartCallHook = Rc<dyn Fn(i64, bool)>;
pub type OpenForwardHook = Rc<dyn Fn(i64, i64)>;
pub type OpenMessageDetailsHook = Rc<dyn Fn(i64, i64)>;
pub type ShowSidebarHook = Rc<dyn Fn(bool)>;
pub type ToggleSidebarHook = Rc<dyn Fn()>;
pub type PlaySoundHook = Rc<dyn Fn(&str)>;
pub type OpenUriHook = Rc<dyn Fn(&str)>;
pub type ShowPrefsHook = Rc<dyn Fn(&str)>;
pub type ShowAboutHook = Rc<dyn Fn()>;

/// Shared UI context bridging `ward_core::Core`, `tokio::runtime::Handle`, and the active `adw::ApplicationWindow`.
pub struct AppContext {
    pub core: Arc<Core>,
    pub rt: tokio::runtime::Handle,
    pub app: glib::WeakRef<adw::Application>,
    window: RefCell<glib::WeakRef<adw::ApplicationWindow>>,
    narrow: Cell<bool>,
    on_toast: RefCell<Option<ToastHook>>,
    on_open_chat: RefCell<Option<OpenChatHook>>,
    on_open_details: RefCell<Option<OpenDetailsHook>>,
    on_open_trust: RefCell<Option<OpenTrustHook>>,
    on_open_lightbox: RefCell<Option<OpenLightboxHook>>,
    on_open_call: RefCell<Option<OpenCallHook>>,
    on_start_call: RefCell<Option<StartCallHook>>,
    on_open_forward: RefCell<Option<OpenForwardHook>>,
    on_open_message_details: RefCell<Option<OpenMessageDetailsHook>>,
    on_show_sidebar: RefCell<Option<ShowSidebarHook>>,
    on_toggle_sidebar: RefCell<Option<ToggleSidebarHook>>,
    on_play_sound: RefCell<Option<PlaySoundHook>>,
    on_open_uri: RefCell<Option<OpenUriHook>>,
    on_show_prefs: RefCell<Option<ShowPrefsHook>>,
    on_show_about: RefCell<Option<ShowAboutHook>>,
}

impl AppContext {
    pub fn new(core: Arc<Core>, rt: tokio::runtime::Handle, app: Option<&adw::Application>) -> Arc<Self> {
        core.set_runtime_handle(rt.clone());
        let app_weak = glib::WeakRef::new();
        if let Some(a) = app {
            app_weak.set(Some(a));
        }
        Arc::new(Self {
            core,
            rt,
            app: app_weak,
            window: RefCell::new(glib::WeakRef::new()),
            narrow: Cell::new(false),
            on_toast: RefCell::new(None),
            on_open_chat: RefCell::new(None),
            on_open_details: RefCell::new(None),
            on_open_trust: RefCell::new(None),
            on_open_lightbox: RefCell::new(None),
            on_open_call: RefCell::new(None),
            on_start_call: RefCell::new(None),
            on_open_forward: RefCell::new(None),
            on_open_message_details: RefCell::new(None),
            on_show_sidebar: RefCell::new(None),
            on_toggle_sidebar: RefCell::new(None),
            on_play_sound: RefCell::new(None),
            on_open_uri: RefCell::new(None),
            on_show_prefs: RefCell::new(None),
            on_show_about: RefCell::new(None),
        })
    }

    pub fn window(&self) -> Option<adw::ApplicationWindow> {
        self.window.borrow().upgrade()
    }

    pub fn set_window(&self, win: Option<&adw::ApplicationWindow>) {
        self.window.borrow().set(win);
    }

    pub fn is_narrow(&self) -> bool {
        self.narrow.get()
    }

    pub fn set_narrow(&self, narrow: bool) {
        self.narrow.set(narrow);
    }

    /// Run an async `Future` on Tokio and deliver its result to `on_ui` on `glib::MainContext::default()`.
    pub fn spawn_bg<F, T, C>(&self, fut: F, on_ui: C)
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
        C: FnOnce(T) + 'static,
    {
        runtime::spawn_bg(&self.rt, fut, on_ui);
    }

    /// Run a fallible async task on Tokio; show a toast on `Err`, or call `on_ok` on `Ok`.
    pub fn spawn_bg_res<F, T, C>(self: &Arc<Self>, fut: F, on_ok: C)
    where
        F: Future<Output = Result<T, CoreError>> + Send + 'static,
        T: Send + 'static,
        C: FnOnce(T) + 'static,
    {
        let ctx = Arc::clone(self);
        runtime::spawn_bg(&self.rt, fut, move |res| match res {
            Ok(v) => on_ok(v),
            Err(e) => ctx.toast(&e.to_string()),
        });
    }

    /// Fire-and-forget async task on Tokio (logs errors at debug/warn level).
    pub fn spawn_detached<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.rt.spawn(fut);
    }

    pub fn toast(&self, msg: &str) {
        let hook = self.on_toast.borrow().clone();
        if let Some(cb) = hook {
            cb(msg);
        } else {
            tracing::info!(toast = %msg, "toast (no window)");
        }
    }

    pub fn open_details(&self, chat_id: i64) {
        let hook = self.on_open_details.borrow().clone();
        if let Some(cb) = hook {
            cb(chat_id);
        }
    }

    pub fn open_trust(&self, account_id: i64, jid: &str) {
        let hook = self.on_open_trust.borrow().clone();
        if let Some(cb) = hook {
            cb(account_id, jid);
        }
    }

    pub fn open_lightbox(&self, path: &Path) {
        let hook = self.on_open_lightbox.borrow().clone();
        if let Some(cb) = hook {
            cb(path);
        } else if let Some(win) = self.window() {
            crate::widgets::open_lightbox(Some(&win), path);
        }
    }

    pub fn open_chat(&self, chat_id: i64, center_msg_id: Option<i64>) {
        let hook = self.on_open_chat.borrow().clone();
        if let Some(cb) = hook {
            cb(chat_id, center_msg_id);
        }
    }

    pub fn open_call_window(&self, call_id: &str) {
        let hook = self.on_open_call.borrow().clone();
        if let Some(cb) = hook {
            cb(call_id);
        }
    }

    pub fn start_call(&self, chat_id: i64, video: bool) {
        let hook = self.on_start_call.borrow().clone();
        if let Some(cb) = hook {
            cb(chat_id, video);
        }
    }

    pub fn open_forward(&self, from_chat_id: i64, msg_id: i64) {
        let hook = self.on_open_forward.borrow().clone();
        if let Some(cb) = hook {
            cb(from_chat_id, msg_id);
        }
    }

    pub fn open_message_details(&self, chat_id: i64, msg_id: i64) {
        let hook = self.on_open_message_details.borrow().clone();
        if let Some(cb) = hook {
            cb(chat_id, msg_id);
        }
    }

    pub fn set_show_sidebar(&self, show: bool) {
        let hook = self.on_show_sidebar.borrow().clone();
        if let Some(cb) = hook {
            cb(show);
        }
    }

    pub fn toggle_sidebar(&self) {
        let hook = self.on_toggle_sidebar.borrow().clone();
        if let Some(cb) = hook {
            cb();
        }
    }

    pub fn play_sound(&self, name_or_key: &str) {
        let hook = self.on_play_sound.borrow().clone();
        if let Some(cb) = hook {
            cb(name_or_key);
        }
    }

    pub fn open_uri(&self, uri: &str) {
        let hook = self.on_open_uri.borrow().clone();
        if let Some(cb) = hook {
            cb(uri);
        } else {
            crate::widgets::open_uri(self.window().as_ref().map(|w| w.upcast_ref::<gtk4::Window>()), uri);
        }
    }

    pub fn show_preferences(&self, page: &str) {
        let hook = self.on_show_prefs.borrow().clone();
        if let Some(cb) = hook {
            cb(page);
        }
    }

    pub fn show_about(&self) {
        let hook = self.on_show_about.borrow().clone();
        if let Some(cb) = hook {
            cb();
        }
    }

    // Hook registration for `App` and `MainWindow`
    pub fn set_toast_hook(&self, hook: Option<ToastHook>) {
        *self.on_toast.borrow_mut() = hook;
    }

    pub fn set_open_chat_hook(&self, hook: Option<OpenChatHook>) {
        *self.on_open_chat.borrow_mut() = hook;
    }

    pub fn set_open_details_hook(&self, hook: Option<OpenDetailsHook>) {
        *self.on_open_details.borrow_mut() = hook;
    }

    pub fn set_open_trust_hook(&self, hook: Option<OpenTrustHook>) {
        *self.on_open_trust.borrow_mut() = hook;
    }

    pub fn set_open_lightbox_hook(&self, hook: Option<OpenLightboxHook>) {
        *self.on_open_lightbox.borrow_mut() = hook;
    }

    pub fn set_open_call_hook(&self, hook: Option<OpenCallHook>) {
        *self.on_open_call.borrow_mut() = hook;
    }

    pub fn set_start_call_hook(&self, hook: Option<StartCallHook>) {
        *self.on_start_call.borrow_mut() = hook;
    }

    pub fn set_open_forward_hook(&self, hook: Option<OpenForwardHook>) {
        *self.on_open_forward.borrow_mut() = hook;
    }

    pub fn set_open_message_details_hook(&self, hook: Option<OpenMessageDetailsHook>) {
        *self.on_open_message_details.borrow_mut() = hook;
    }

    pub fn set_show_sidebar_hook(&self, hook: Option<ShowSidebarHook>) {
        *self.on_show_sidebar.borrow_mut() = hook;
    }

    pub fn set_toggle_sidebar_hook(&self, hook: Option<ToggleSidebarHook>) {
        *self.on_toggle_sidebar.borrow_mut() = hook;
    }

    pub fn set_play_sound_hook(&self, hook: Option<PlaySoundHook>) {
        *self.on_play_sound.borrow_mut() = hook;
    }

    pub fn set_open_uri_hook(&self, hook: Option<OpenUriHook>) {
        *self.on_open_uri.borrow_mut() = hook;
    }

    pub fn set_show_prefs_hook(&self, hook: Option<ShowPrefsHook>) {
        *self.on_show_prefs.borrow_mut() = hook;
    }

    pub fn set_show_about_hook(&self, hook: Option<ShowAboutHook>) {
        *self.on_show_about.borrow_mut() = hook;
    }
}
