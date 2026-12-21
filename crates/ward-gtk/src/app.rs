//! `adw::Application` lifecycle, single-instance command-line activation, `xmpp:` / `matrix:` URI handling,
//! desktop notifications + sounds, Unity launcher badge, tray integration, and clean shutdown.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::{gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::{APP_ID, APP_NAME, AccountState, Core, CoreEvent, Notification, Protocol, WardPaths};
use ward_matrix::discovery::{MatrixTarget, MatrixUri};
use ward_storage::util::bare_jid;
use ward_xmpp::uri as xmpp_uri;

use crate::about;
use crate::chat::CallController;
use crate::context::AppContext;
use crate::dialogs;
use crate::memreport;
use crate::prefs;
use crate::runtime::{self, AsyncRuntime};
use crate::style;
use crate::tray::{TrayAction, TrayHandle};
use crate::widgets;
use crate::window::MainWindow;

pub struct WardApp {
    app: adw::Application,
    ctx: Arc<AppContext>,
    calls: CallController,
    window: Rc<RefCell<Option<Rc<MainWindow>>>>,
    tray: Rc<RefCell<Option<TrayHandle>>>,
    hold_guard: Rc<RefCell<Option<gio::ApplicationHoldGuard>>>,
    quitting: Rc<Cell<bool>>,
    pending_uri: Rc<RefCell<String>>,
    badge_count: Rc<Cell<i64>>,
    core_started: Rc<Cell<bool>>,
}

pub fn run(
    paths: WardPaths,
    background: bool,
    quit_flag: bool,
    uris: Vec<String>,
) -> anyhow::Result<i32> {
    let rt = AsyncRuntime::new()?;
    let core = Core::new(paths.clone())?;

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    let ctx = AppContext::new(Arc::clone(&core), rt.handle(), Some(&app));
    let calls = CallController::new(Arc::clone(&ctx));

    let state = Rc::new(WardApp {
        app: app.clone(),
        ctx: Arc::clone(&ctx),
        calls,
        window: Rc::new(RefCell::new(None)),
        tray: Rc::new(RefCell::new(None)),
        hold_guard: Rc::new(RefCell::new(None)),
        quitting: Rc::new(Cell::new(false)),
        pending_uri: Rc::new(RefCell::new(String::new())),
        badge_count: Rc::new(Cell::new(-1)),
        core_started: Rc::new(Cell::new(false)),
    });

    // Startup
    let st_su = Rc::clone(&state);
    app.connect_startup(move |a| {
        st_su.on_startup(a);
    });

    // Activate
    let st_act = Rc::clone(&state);
    app.connect_activate(move |_| {
        st_act.on_activate();
    });

    // Command line (primary or remote instance)
    let st_cl = Rc::clone(&state);
    app.connect_command_line(move |_, cmdline| st_cl.on_command_line(cmdline));

    // Build forwarded args for GioApplication command line dispatch
    let mut forwarded = vec!["ward".to_string()];
    if background {
        forwarded.push("--background".to_string());
    }
    if quit_flag {
        forwarded.push("--quit".to_string());
    }
    forwarded.extend(uris);

    let arg_refs: Vec<&str> = forwarded.iter().map(|s| s.as_str()).collect();
    let code = app.run_with_args(&arg_refs);
    Ok(code.into())
}

impl WardApp {
    fn on_startup(self: &Rc<Self>, app: &adw::Application) {
        glib::set_application_name(APP_NAME);
        style::ensure_icon_search_paths(&self.ctx.core.paths);
        style::install();
        style::set_appearance(&self.ctx.core.settings);
        let custom_err = style::load_custom(
            &self.ctx.core.paths,
            self.ctx.core.settings.get_bool("advanced.custom_css"),
        );
        if !custom_err.is_empty() {
            tracing::warn!("custom.css: {custom_err}");
        }
        gtk::Window::set_default_icon_name(APP_ID);

        self.install_actions(app);
        self.wire_global_context_hooks();

        if self.ctx.core.settings.get_bool("general.background") {
            self.set_hold(true);
        }

        self.setup_tray();
        self.start_core();
        self.subscribe_events();
        self.setup_unix_signals();
    }

    fn wire_global_context_hooks(self: &Rc<Self>) {
        let st_p = Rc::downgrade(self);
        self.ctx.set_play_sound_hook(Some(Rc::new(move |s| {
            if let Some(st) = st_p.upgrade() {
                st.play_sound(s);
            }
        })));

        let st_u = Rc::downgrade(self);
        self.ctx.set_open_uri_hook(Some(Rc::new(move |u| {
            if let Some(st) = st_u.upgrade() {
                st.open_uri(u);
            }
        })));

        let st_pr = Rc::downgrade(self);
        self.ctx.set_show_prefs_hook(Some(Rc::new(move |page| {
            if let Some(st) = st_pr.upgrade() {
                st.show_preferences(page);
            }
        })));

        let ctx_ab = Arc::clone(&self.ctx);
        self.ctx.set_show_about_hook(Some(Rc::new(move || {
            about::show_about(&ctx_ab);
        })));
    }

    fn install_actions(self: &Rc<Self>, app: &adw::Application) {
        {
            let a = gio::SimpleAction::new("quit", None);
            let st = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(s) = st.upgrade() {
                    s.quit_app(false);
                }
            });
            app.add_action(&a);
            app.set_accels_for_action("app.quit", &["<Ctrl>q"]);
        }
        {
            let a = gio::SimpleAction::new("close-window", None);
            let st = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(s) = st.upgrade() {
                    if let Some(w) = s.app.active_window() {
                        w.close();
                    } else if let Some(mw) = s.window.borrow().as_ref() {
                        mw.window.close();
                    }
                }
            });
            app.add_action(&a);
            app.set_accels_for_action("app.close-window", &["<Ctrl>w"]);
        }
        {
            let a = gio::SimpleAction::new("preferences", None);
            let st = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(s) = st.upgrade() {
                    s.show_preferences("");
                }
            });
            app.add_action(&a);
            app.set_accels_for_action("app.preferences", &["<Ctrl>comma"]);
        }
        {
            let a = gio::SimpleAction::new("about", None);
            let st = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(s) = st.upgrade() {
                    s.on_activate();
                    about::show_about(&s.ctx);
                }
            });
            app.add_action(&a);
        }
        {
            let a = gio::SimpleAction::new("show", None);
            let st = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(s) = st.upgrade() {
                    s.on_activate();
                }
            });
            app.add_action(&a);
        }
        {
            let a = gio::SimpleAction::new("open-chat", Some(glib::VariantTy::STRING));
            let st = Rc::downgrade(self);
            a.connect_activate(move |_, param| {
                if let Some(s) = st.upgrade()
                    && let Some(id_str) = param.and_then(|v| v.str())
                    && let Ok(cid) = id_str.parse::<i64>()
                {
                    s.on_activate();
                    if let Some(mw) = s.window.borrow().as_ref() {
                        mw.show_chat(Some(cid), None, false);
                    }
                }
            });
            app.add_action(&a);
        }
        {
            let a = gio::SimpleAction::new("mark-read", Some(glib::VariantTy::STRING));
            let st = Rc::downgrade(self);
            a.connect_activate(move |_, param| {
                if let Some(s) = st.upgrade()
                    && let Some(id_str) = param.and_then(|v| v.str())
                    && let Ok(cid) = id_str.parse::<i64>()
                {
                    let core = Arc::clone(&s.ctx.core);
                    s.ctx.spawn_bg_res(
                        async move { core.messaging.mark_read(cid).await },
                        |_| {},
                    );
                    s.ctx.core.notifier.chat_read(cid);
                }
            });
            app.add_action(&a);
        }
        {
            let a = gio::SimpleAction::new("open-uri", Some(glib::VariantTy::STRING));
            let st = Rc::downgrade(self);
            a.connect_activate(move |_, param| {
                if let Some(s) = st.upgrade()
                    && let Some(u) = param.and_then(|v| v.str())
                {
                    s.open_uri(u);
                }
            });
            app.add_action(&a);
        }
    }

    fn on_command_line(self: &Rc<Self>, cmdline: &gio::ApplicationCommandLine) -> glib::ExitCode {
        let args = cmdline.arguments();
        let mut background = false;
        let mut uris = Vec::new();
        for os in args.into_iter().skip(1) {
            let a = os.to_string_lossy().into_owned();
            if a == "--background" || a == "-b" || a == "--hidden" {
                background = true;
            } else if a == "--quit" || a == "-q" {
                self.quit_app(true);
                return glib::ExitCode::SUCCESS;
            } else if !a.starts_with('-') {
                uris.push(a);
            }
        }
        if background && self.window.borrow().is_none() {
            self.set_hold(true);
        } else {
            self.on_activate();
        }
        for u in uris {
            self.open_uri(&u);
        }
        glib::ExitCode::SUCCESS
    }

    fn on_activate(self: &Rc<Self>) {
        if self.window.borrow().is_none() {
            let st = Rc::downgrade(self);
            let mw = MainWindow::new(
                &self.app,
                Arc::clone(&self.ctx),
                self.calls.clone(),
                move |force| {
                    if let Some(s) = st.upgrade() {
                        s.quit_app(force);
                    }
                },
            );
            *self.window.borrow_mut() = Some(mw);
        }
        if let Some(mw) = self.window.borrow().as_ref() {
            mw.window.present();
            self.ctx.core.set_window_focused(mw.window.is_active());
        }
    }

    fn start_core(self: &Rc<Self>) {
        let core = Arc::clone(&self.ctx.core);
        let st = Rc::downgrade(self);
        self.ctx.spawn_bg(
            async move { core.start().await },
            move |res| {
                let Some(s) = st.upgrade() else { return };
                if let Err(e) = res {
                    tracing::error!("core start failed: {e}");
                    s.on_activate();
                    if let Some(mw) = s.window.borrow().as_ref() {
                        let st2 = Rc::downgrade(&s);
                        crate::widgets::alert(
                            Some(&mw.window),
                            "Ward could not start",
                            &e.to_string(),
                            &[("quit", "Quit", adw::ResponseAppearance::Default)],
                            None::<&gtk::Widget>,
                            move |_| {
                                if let Some(s2) = st2.upgrade() {
                                    s2.quit_app(true);
                                }
                            },
                        );
                    }
                    return;
                }
                s.core_started.set(true);
                if let Some(mw) = s.window.borrow().as_ref() {
                    mw.ready();
                }
                s.update_tray_and_badge();
                let pending = std::mem::take(&mut *s.pending_uri.borrow_mut());
                if !pending.is_empty() && !s.ctx.core.accounts.list().is_empty() {
                    s.open_uri(&pending);
                }
            },
        );
    }

    fn subscribe_events(self: &Rc<Self>) {
        let st_ev = Rc::downgrade(self);
        runtime::subscribe_events(&self.ctx.rt, self.ctx.core.subscribe(), move |ev| {
            let Some(s) = st_ev.upgrade() else {
                return glib::ControlFlow::Break;
            };
            s.handle_core_event(&ev);
            glib::ControlFlow::Continue
        });

        let st_set = Rc::downgrade(self);
        runtime::subscribe_settings(&self.ctx.rt, &self.ctx.core.settings, move |chg| {
            let Some(s) = st_set.upgrade() else {
                return glib::ControlFlow::Break;
            };
            s.on_setting_changed(&chg.key);
            glib::ControlFlow::Continue
        });
    }

    fn handle_core_event(self: &Rc<Self>, ev: &CoreEvent) {
        if let Some(mw) = self.window.borrow().as_ref() {
            mw.handle_core_event(ev);
        } else {
            self.calls.on_core_event(ev);
        }

        match ev {
            CoreEvent::NotificationShown(note) => self.show_desktop_notification(note),
            CoreEvent::NotificationWithdrawn(nid) => self.app.withdraw_notification(nid),
            CoreEvent::MatrixVerificationUpdated(vev) if vev.phase == "INCOMING_REQUEST" => {
                crate::matrix_verify::show_incoming_verify_dialog(&self.ctx, vev.clone());
            }
            CoreEvent::UnreadChanged
            | CoreEvent::ChatUpdated(_)
            | CoreEvent::AccountStateChanged { .. }
            | CoreEvent::AccountUpdated(_)
            | CoreEvent::AccountRemoved(_) => self.update_tray_and_badge(),
            _ => {}
        }
    }

    fn on_setting_changed(self: &Rc<Self>, key: &str) {
        let settings = &self.ctx.core.settings;
        if key == "general.background" {
            self.set_hold(settings.get_bool("general.background"));
        } else if key == "general.autostart" {
            self.set_autostart(settings.get_bool("general.autostart"));
        } else if key.starts_with("appearance.") {
            style::set_appearance(settings);
        } else if key == "advanced.custom_css" {
            let err = style::load_custom(&self.ctx.core.paths, settings.get_bool(key));
            if !err.is_empty() {
                self.ctx.toast(&format!("custom.css: {err}"));
            }
        } else if key == "notify.badge" || key == "notify.sounds" {
            self.update_tray_and_badge();
        } else if key == "general.tray" {
            if settings.get_str("general.tray") == "never" {
                if let Some(mut t) = self.tray.borrow_mut().take() {
                    t.close();
                }
            } else if self.tray.borrow().is_none() {
                self.setup_tray();
            }
        }
        if let Some(mw) = self.window.borrow().as_ref() {
            mw.on_setting_changed(key);
        }
    }

    fn set_hold(&self, on: bool) {
        let mut guard = self.hold_guard.borrow_mut();
        if on && guard.is_none() {
            *guard = Some(self.app.hold());
        } else if !on && guard.is_some() {
            *guard = None;
        }
    }

    fn setup_tray(self: &Rc<Self>) {
        let setting = self.ctx.core.settings.get_str("general.tray");
        if setting == "never" {
            return;
        }
        let icon_dir = self.ctx.core.paths.cache_dir.join("icons");
        let st = Rc::downgrade(self);
        let handle = TrayHandle::start(&self.ctx.rt, &setting, icon_dir, move |act| {
            let Some(s) = st.upgrade() else { return };
            match act {
                TrayAction::ToggleWindow => {
                    let vis_active = s
                        .window
                        .borrow()
                        .as_ref()
                        .is_some_and(|w| w.window.is_visible() && w.window.is_active());
                    if vis_active {
                        if let Some(mw) = s.window.borrow().as_ref() {
                            mw.window.close();
                        }
                    } else {
                        s.on_activate();
                    }
                }
                TrayAction::ShowWindow => s.on_activate(),
                TrayAction::ShowPreferences => s.show_preferences(""),
                TrayAction::SetStatus(show) => s.set_all_presence(&show),
                TrayAction::ToggleMuteSounds => {
                    let cur = s.ctx.core.settings.get_bool("notify.sounds");
                    let _ = s
                        .ctx
                        .core
                        .settings
                        .set("notify.sounds", serde_json::Value::Bool(!cur));
                }
                TrayAction::Quit => s.quit_app(true),
            }
        });
        *self.tray.borrow_mut() = handle;
        self.update_tray_and_badge();
    }

    fn set_all_presence(&self, show: &str) {
        let core = Arc::clone(&self.ctx.core);
        let show_s = show.to_string();
        self.ctx.spawn_detached(async move {
            for acc in core.accounts.list() {
                if !acc.row.enabled {
                    continue;
                }
                if show_s == "offline" {
                    core.disconnect_account(acc.row.id, true).await;
                } else {
                    let _ = core
                        .accounts
                        .set_option(
                            acc.row.id,
                            "_show",
                            serde_json::Value::String(show_s.clone()),
                        )
                        .await;
                    if let Some(mx) = core.backends.get_matrix(acc.row.id) {
                        if mx.online() {
                            let _ = mx.set_presence(&show_s, &acc.status).await;
                        } else {
                            let _ = core.connect_account(acc.row.id).await;
                        }
                    } else if let Some(sess) = core.sessions.get(acc.row.id)
                        && sess.online()
                    {
                        let _ = sess.send_presence(&show_s, &acc.status, None, None, &[]);
                    } else {
                        let _ = core.connect_account(acc.row.id).await;
                    }
                }
            }
        });
    }

    fn update_tray_and_badge(&self) {
        let total = if self.core_started.get() {
            let (u, _) = self.ctx.core.chats.total_unread();
            u
        } else {
            0
        };
        let badge_n = if self.ctx.core.settings.get_bool("notify.badge") {
            total
        } else {
            0
        };
        self.set_launcher_badge(badge_n);

        if let Some(ref tray) = *self.tray.borrow() {
            let accounts = self.ctx.core.accounts.list();
            let mut has_online = false;
            let mut has_connecting = false;
            let mut shows = std::collections::HashSet::new();
            for a in &accounts {
                if !a.row.enabled {
                    continue;
                }
                match a.state {
                    AccountState::Online => {
                        has_online = true;
                        shows.insert(a.show.clone());
                    }
                    AccountState::Connecting => {
                        has_connecting = true;
                        shows.insert("offline".to_string());
                    }
                    _ => {
                        shows.insert("offline".to_string());
                    }
                }
            }
            let conn_state = if has_online {
                "online"
            } else if has_connecting {
                "connecting"
            } else {
                "offline"
            };
            let common_show = if shows.len() == 1 {
                shows.into_iter().next().unwrap_or_default()
            } else {
                String::new()
            };
            let sounds_muted = !self.ctx.core.settings.get_bool("notify.sounds");
            tray.update(conn_state, &common_show, &common_show, badge_n, sounds_muted);
        }
    }

    fn set_launcher_badge(&self, n: i64) {
        if n == self.badge_count.get() {
            return;
        }
        self.badge_count.set(n);
        let Some(conn) = self.app.dbus_connection() else {
            return;
        };
        let mut dict = std::collections::HashMap::new();
        dict.insert("count", glib::Variant::from(n));
        dict.insert("count-visible", glib::Variant::from(n > 0));
        let desktop_uri = format!("application://{APP_ID}.desktop");
        let tuple = (desktop_uri, dict);
        let _ = conn.emit_signal(
            None,
            "/com/canonical/unity/launcherentry/1",
            "com.canonical.Unity.LauncherEntry",
            "Update",
            Some(&tuple.to_variant()),
        );
    }

    fn show_desktop_notification(&self, note: &Notification) {
        let n = gio::Notification::new(&note.title);
        n.set_body(Some(&note.body));
        n.set_priority(if note.priority == "high" {
            gio::NotificationPriority::High
        } else {
            gio::NotificationPriority::Normal
        });
        if !note.icon.is_empty() && std::path::Path::new(&note.icon).is_file() {
            let icon = gio::FileIcon::new(&gio::File::for_path(&note.icon));
            n.set_icon(&icon);
        }
        n.set_default_action_and_target_value(
            "app.open-chat",
            Some(&note.chat_id.to_string().to_variant()),
        );
        if !note.is_request {
            n.add_button_with_target_value(
                "Mark as read",
                "app.mark-read",
                Some(&note.chat_id.to_string().to_variant()),
            );
        }
        self.app.send_notification(Some(&note.id), &n);
        if !note.sound.is_empty() {
            let val = self.ctx.core.settings.get_str(&note.sound);
            self.play_sound(if val.is_empty() { &note.sound } else { &val });
        }
    }

    fn play_sound(&self, name: &str) {
        if name.is_empty() {
            return;
        }
        let path = PathBuf::from(name);
        if path.is_absolute() && path.is_file() {
            spawn_sound_file(&path);
            return;
        }
        // Check bundled sound in data/sounds/
        let mut candidates = Vec::new();
        if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
            let p = PathBuf::from(manifest).join("../../data/sounds");
            candidates.push(p);
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(dir.join("../share/ward/sounds"));
            candidates.push(dir.join("../../data/sounds"));
        }
        for base in candidates {
            for ext in ["oga", "ogg", "wav"] {
                let f = base.join(format!("{name}.{ext}"));
                if f.is_file() {
                    spawn_sound_file(&f);
                    return;
                }
                let fallback = base.join(format!("message-new-instant.{ext}"));
                if fallback.is_file() {
                    spawn_sound_file(&fallback);
                    return;
                }
            }
        }
        let _ = Command::new("canberra-gtk-play")
            .args(["-i", name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    fn set_autostart(&self, on: bool) {
        if std::path::Path::new("/.flatpak-info").exists() {
            let core = Arc::clone(&self.ctx.core);
            self.ctx.spawn_detached(async move {
                let _ = core
                    .portal
                    .request_background(
                        "",
                        "Receive messages in the background",
                        on,
                        &["ward", "--background"],
                    )
                    .await;
            });
            return;
        }
        let path = self.ctx.core.paths.autostart_file();
        if on {
            let exe = std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "ward".to_string());
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let content = format!(
                "[Desktop Entry]\nType=Application\nName={APP_NAME}\nExec=\"{exe}\" --background\nIcon={APP_ID}\nX-GNOME-Autostart-enabled=true\nNoDisplay=true\n"
            );
            let _ = std::fs::write(&path, content);
        } else if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
    }

    fn show_preferences(self: &Rc<Self>, page: &str) {
        self.on_activate();
        prefs::show_preferences(Arc::clone(&self.ctx), page);
    }

    fn open_matrix_uri(self: &Rc<Self>, text: &str) {
        let Ok(parsed) = MatrixUri::parse(text) else {
            self.ctx.toast("Invalid Matrix link");
            return;
        };
        if self.window.borrow().is_none() {
            self.on_activate();
        }
        if !self.core_started.get() {
            *self.pending_uri.borrow_mut() = text.to_string();
            return;
        }
        let accounts: Vec<_> = self
            .ctx
            .core
            .accounts
            .list()
            .into_iter()
            .filter(|a| a.row.enabled && a.row.protocol == Protocol::Matrix)
            .collect();
        if accounts.is_empty() {
            self.ctx.toast("Sign in to a Matrix account first");
            return;
        }
        let acc = accounts
            .iter()
            .find(|a| {
                self.ctx
                    .core
                    .backends
                    .get_matrix(a.row.id)
                    .is_some_and(|m| m.online())
            })
            .cloned()
            .unwrap_or_else(|| accounts[0].clone());
        let aid = acc.row.id;
        let own_jid = acc.row.jid.clone();
        let via = parsed.via;

        match parsed.target {
            MatrixTarget::User(user_id) => {
                let ctx_c = Arc::clone(&self.ctx);
                let core = Arc::clone(&self.ctx.core);
                self.ctx.spawn_bg(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected(
                                    "Matrix account is offline".into(),
                                )
                            })?;
                        let client = mx.require_client()?;
                        let own_uid = mx.own_user_id().unwrap_or(own_jid);
                        let room_id = ward_matrix::rooms::create_dm(
                            &client.http,
                            &own_uid,
                            &user_id,
                            true,
                        )
                        .await?;
                        let chat = mx.hydrate_room(&room_id).await?;
                        Ok::<i64, ward_core::CoreError>(chat.row.id)
                    },
                    move |res| match res {
                        Ok(cid) => ctx_c.open_chat(cid, None),
                        Err(e) => ctx_c.toast(&e.to_string()),
                    },
                );
            }
            MatrixTarget::RoomId(room)
            | MatrixTarget::RoomAlias(room)
            | MatrixTarget::Event { room, .. } => {
                if let Some(existing) = self.ctx.core.chats.find_matrix_room(aid, &room) {
                    self.ctx.open_chat(existing.row.id, None);
                    return;
                }
                let ctx_c = Arc::clone(&self.ctx);
                let core = Arc::clone(&self.ctx.core);
                self.ctx.spawn_bg(
                    async move {
                        let mx = core
                            .backends
                            .get_matrix(aid)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected(
                                    "Matrix account is offline".into(),
                                )
                            })?;
                        let (_rid, chat) = mx.join_room_with_via(&room, &via).await?;
                        Ok::<i64, ward_core::CoreError>(chat.row.id)
                    },
                    move |res| match res {
                        Ok(cid) => ctx_c.open_chat(cid, None),
                        Err(e) => ctx_c.toast(&e.to_string()),
                    },
                );
            }
        }
    }

    fn open_uri(self: &Rc<Self>, raw: &str) {
        let mut text = raw.trim().to_string();
        let low = text.to_ascii_lowercase();
        if low.starts_with("matrix:")
            || low.starts_with("https://matrix.to/#/")
            || low.starts_with("http://matrix.to/#/")
        {
            self.open_matrix_uri(&text);
            return;
        }
        if !low.starts_with("xmpp:")
            && let Some((_, after)) = text.split_once("#xmpp:")
        {
            text = format!("xmpp:{after}");
        }
        let Some(u) = xmpp_uri::parse_xmpp(&text) else {
            if low.starts_with("http://")
                || low.starts_with("https://")
                || low.starts_with("mailto:")
            {
                let win = self.ctx.window();
                widgets::open_uri(
                    win.as_ref().map(|w| w.upcast_ref::<gtk::Window>()),
                    &text,
                );
            } else {
                tracing::info!("ignoring unrecognized link: {text}");
            }
            return;
        };
        if self.window.borrow().is_none() {
            self.on_activate();
        }
        if !self.core_started.get() {
            *self.pending_uri.borrow_mut() = text;
            return;
        }

        let accounts: Vec<_> = self
            .ctx
            .core
            .accounts
            .list()
            .into_iter()
            .filter(|a| a.row.enabled && a.row.protocol == Protocol::Xmpp)
            .collect();
        if u.is_account_invite() || accounts.is_empty() {
            if let Some(mw) = self.window.borrow().as_ref() {
                mw.show_welcome(!accounts.is_empty());
                if u.is_account_invite() || u.is_invite() {
                    mw.use_invite_uri(&text);
                } else {
                    *self.pending_uri.borrow_mut() = text;
                }
            }
            return;
        }

        let acc = accounts
            .iter()
            .find(|a| {
                self.ctx
                    .core
                    .roster
                    .contacts
                    .get(a.row.id, &u.jid)
                    .is_some()
            })
            .cloned()
            .unwrap_or_else(|| accounts[0].clone());

        if !u.omemo.is_empty() || !u.pq.is_empty() {
            let core = Arc::clone(&self.ctx.core);
            let aid = acc.row.id;
            let own_j = acc.row.jid.clone();
            let raw_c = text.clone();
            let has_om = !u.omemo.is_empty();
            let has_pq = !u.pq.is_empty();
            let ctx_v = Arc::clone(&self.ctx);
            self.ctx.spawn_bg(
                async move {
                    let mut ok = 0usize;
                    let mut tot = 0usize;
                    if has_om
                        && let Ok((o, t)) = core.omemo.verify_uri(aid, &own_j, &raw_c).await
                    {
                        ok += o;
                        tot += t;
                    }
                    if has_pq
                        && let Ok((o, t)) = core.pq.verify_uri(aid, &raw_c).await
                    {
                        ok += o;
                        tot += t;
                    }
                    (ok, tot.saturating_sub(ok))
                },
                move |(ok, bad)| {
                    if bad > 0 {
                        ctx_v.toast("Some fingerprints in the link did not match");
                    } else if ok > 0 {
                        ctx_v.toast(&format!("Verified {ok} devices"));
                    }
                },
            );
        }

        let bare = bare_jid(&u.jid);
        if bare == bare_jid(&acc.row.jid) {
            return;
        }
        if u.action == "join"
            || (u.action.is_empty() && self.ctx.core.muc.has_room(acc.row.id, &bare))
        {
            if let Some(chat) = self.ctx.core.chats.find(acc.row.id, &bare, "groupchat")
                && chat.joined
            {
                if let Some(mw) = self.window.borrow().as_ref() {
                    mw.show_chat(Some(chat.row.id), None, false);
                }
            } else {
                let pw = u.params.get("password").map(|s| s.as_str()).unwrap_or("");
                dialogs::show_join_group(Arc::clone(&self.ctx), Some(acc.row.id), &bare, pw);
            }
        } else if matches!(u.action.as_str(), "roster" | "subscribe")
            || (u.is_invite()
                && self
                    .ctx
                    .core
                    .roster
                    .contacts
                    .get(acc.row.id, &bare)
                    .is_none())
        {
            let name = u.params.get("name").map(|s| s.as_str()).unwrap_or("");
            dialogs::show_add_contact(Arc::clone(&self.ctx), Some(acc.row.id), &bare, name);
        } else {
            let core = Arc::clone(&self.ctx.core);
            let ctx_o = Arc::clone(&self.ctx);
            let aid = acc.row.id;
            self.ctx.spawn_bg_res(
                async move {
                    core.chats
                        .get_or_create(aid, &bare, "chat", "", true, false)
                        .await
                },
                move |chat| ctx_o.open_chat(chat.row.id, None),
            );
        }
    }

    fn quit_app(self: &Rc<Self>, force: bool) {
        if self.quitting.get() {
            return;
        }
        if !force
            && self.ctx.core.settings.get_bool("general.confirm_quit")
            && let Some(mw) = self.window.borrow().as_ref()
        {
            let st = Rc::downgrade(self);
            crate::widgets::alert(
                Some(&mw.window),
                "Quit Ward?",
                "You won't get messages until you start it again.",
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("quit", "Quit", adw::ResponseAppearance::Destructive),
                ],
                None::<&gtk::Widget>,
                move |resp| {
                    if resp == "quit"
                        && let Some(s) = st.upgrade()
                    {
                        s.quit_app(true);
                    }
                },
            );
            return;
        }
        self.quitting.set(true);
        if let Some(mw) = self.window.borrow().as_ref() {
            mw.set_quitting();
        }
        let st = Rc::downgrade(self);
        let core = Arc::clone(&self.ctx.core);
        self.ctx.spawn_bg(
            async move {
                core.shutdown().await;
            },
            move |_| {
                if let Some(s) = st.upgrade() {
                    s.set_launcher_badge(0);
                    if let Some(mut t) = s.tray.borrow_mut().take() {
                        t.close();
                    }
                    crate::widgets::clear_texture_cache();
                    s.set_hold(false);
                    if let Some(mw) = s.window.borrow_mut().take() {
                        mw.window.destroy();
                    }
                    s.app.quit();
                }
            },
        );
    }

    fn setup_unix_signals(self: &Rc<Self>) {
        // SIGTERM / SIGINT / SIGHUP -> clean shutdown
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            for kind in [
                SignalKind::terminate(),
                SignalKind::interrupt(),
                SignalKind::hangup(),
            ] {
                let (tx, rx) = tokio::sync::oneshot::channel::<()>();
                self.ctx.rt.spawn(async move {
                    if let Ok(mut sig) = signal(kind) {
                        sig.recv().await;
                        let _ = tx.send(());
                    }
                });
                let st = Rc::downgrade(self);
                glib::MainContext::default().spawn_local(async move {
                    if rx.await.is_ok()
                        && let Some(s) = st.upgrade()
                    {
                        s.quit_app(true);
                    }
                });
            }

            // SIGUSR1 -> write memory report
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
            self.ctx.rt.spawn(async move {
                if let Ok(mut sig) = signal(SignalKind::user_defined1()) {
                    while sig.recv().await.is_some() {
                        if tx.send(()).is_err() {
                            break;
                        }
                    }
                }
            });
            let paths = self.ctx.core.paths.clone();
            glib::MainContext::default().spawn_local(async move {
                while rx.recv().await.is_some() {
                    memreport::write_report(&paths);
                }
            });
        }
    }
}

fn spawn_sound_file(path: &std::path::Path) {
    let cmds: &[(&str, &[&str])] = &[
        ("pw-play", &[]),
        ("paplay", &[]),
        ("canberra-gtk-play", &["-f"]),
        ("gst-play-1.0", &["--no-interactive", "-q"]),
        ("ogg123", &["-q"]),
    ];
    for (bin, args) in cmds {
        if Command::new(bin)
            .args(*args)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
}
