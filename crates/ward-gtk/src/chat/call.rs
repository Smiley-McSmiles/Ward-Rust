//! Incoming/active audio & video call controller and window (`ward/gui/call.py` parity).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gtk4 as gtk;
use gtk::{gdk, gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_calls::service::call_summary;
use ward_core::{CallEndReason, CallInfo, CallState, CoreEvent};

use super::video::VideoSurface;
use crate::context::AppContext;
use crate::widgets;

#[derive(Clone)]
pub struct CallController {
    ctx: Arc<AppContext>,
    inner: Rc<RefCell<CallStateInner>>,
}

struct CallStateInner {
    windows: HashMap<(i64, String), Rc<CallWindow>>,
    ring_source: Option<glib::SourceId>,
    actions_registered: bool,
}

impl CallController {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        let inner = Rc::new(RefCell::new(CallStateInner {
            windows: HashMap::new(),
            ring_source: None,
            actions_registered: false,
        }));
        let ctrl = Self { ctx, inner };
        ctrl.register_app_actions();
        ctrl
    }

    fn register_app_actions(&self) {
        let Some(app) = self.ctx.app.upgrade() else {
            return;
        };
        if self.inner.borrow().actions_registered {
            return;
        }
        self.inner.borrow_mut().actions_registered = true;

        for (name, mode) in [
            ("call-accept", 0u8),
            ("call-accept-video", 1u8),
            ("call-decline", 2u8),
        ] {
            if app.lookup_action(name).is_some() {
                continue;
            }
            let act = gio::SimpleAction::new(name, Some(&glib::VariantType::new("s").unwrap()));
            let this = self.clone();
            act.connect_activate(move |_, param| {
                if let Some(key) = param.and_then(|v| v.str())
                    && let Some((aid_s, sid)) = key.split_once(':')
                    && let Ok(aid) = aid_s.parse::<i64>()
                {
                    match mode {
                        0 => this.accept(aid, sid, false),
                        1 => this.accept(aid, sid, true),
                        _ => this.decline(aid, sid),
                    }
                }
            });
            app.add_action(&act);
        }
    }

    pub fn open_call(&self, chat_id: i64, video: bool) {
        self.start_call(chat_id, video);
    }

    pub fn start_call(&self, chat_id: i64, video: bool) {
        let Some(chat) = self.ctx.core.chats.get(chat_id) else {
            return;
        };
        let existing_win = self.inner.borrow().windows.values().next().cloned();
        if let Some(win) = existing_win {
            win.window.present();
            return;
        }
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let jid = chat.row.jid.clone();
        let aid = chat.row.account_id;
        ctx.spawn_bg_res(
            async move { core.calls.start_call(aid, &jid, video).await },
            |_| {},
        );
    }

    pub fn present_call(&self, call_id: &str) {
        if let Some((aid_s, sid)) = call_id.split_once(':')
            && let Ok(aid) = aid_s.parse::<i64>()
            && let Some(w) = self.inner.borrow().windows.get(&(aid, sid.to_string())).cloned()
        {
            w.window.present();
        }
    }

    pub fn on_core_event(&self, ev: &CoreEvent) {
        if let CoreEvent::CallUpdated(info) = ev {
            self.handle_call_updated(info);
        }
    }

    fn call_key(info: &CallInfo) -> String {
        format!("{}:{}", info.account_id, info.sid)
    }

    fn handle_call_updated(&self, info: &CallInfo) {
        let key = (info.account_id, info.sid.clone());
        if info.state == CallState::Ended {
            if let Some(app) = self.ctx.app.upgrade() {
                app.withdraw_notification(&format!("call-{}", Self::call_key(info)));
            }
            self.update_ring_state();
            let win = self.inner.borrow_mut().windows.remove(&key);
            if let Some(w) = win {
                w.ended(info);
            }
            return;
        }

        let existing = self.inner.borrow().windows.get(&key).cloned();
        let win = if let Some(w) = existing {
            w.update(info);
            w
        } else {
            let w = CallWindow::new(self.clone(), info);
            self.inner.borrow_mut().windows.insert(key.clone(), Rc::clone(&w));
            if info.outgoing || info.state == CallState::Incoming {
                w.window.present();
            }
            w
        };

        if info.state == CallState::Incoming {
            self.send_incoming_notification(info);
            win.window.present();
        }
        self.update_ring_state();
    }

    fn send_incoming_notification(&self, info: &CallInfo) {
        let Some(app) = self.ctx.app.upgrade() else {
            return;
        };
        let name = self
            .ctx
            .core
            .roster
            .contacts
            .get(info.account_id, &info.peer_jid)
            .map(|c| c.display_name)
            .unwrap_or_else(|| info.peer_jid.clone());
        let n = gio::Notification::new(&format!("{name} is calling"));
        let has_video = info.media.contains("video");
        n.set_body(Some(if has_video { "Video call" } else { "Audio call" }));
        n.set_priority(gio::NotificationPriority::Urgent);
        let target = glib::Variant::from(Self::call_key(info));
        n.set_default_action("app.show");
        n.add_button_with_target_value("Decline", "app.call-decline", Some(&target));
        if has_video {
            n.add_button_with_target_value("Video", "app.call-accept-video", Some(&target));
        }
        n.add_button_with_target_value("Accept", "app.call-accept", Some(&target));
        app.send_notification(Some(&format!("call-{}", Self::call_key(info))), &n);
    }

    fn update_ring_state(&self) {
        let any_incoming = self.inner.borrow().windows.values().any(|w| {
            let st = w.info.borrow().state;
            st == CallState::Incoming
        });
        let any_outgoing_ring = self.inner.borrow().windows.values().any(|w| {
            let i = w.info.borrow();
            i.outgoing && matches!(i.state, CallState::Proposing | CallState::Ringing)
        });
        if any_incoming {
            self.set_ring(true, false);
        } else if any_outgoing_ring {
            self.set_ring(true, true);
        } else {
            self.set_ring(false, false);
        }
    }

    fn set_ring(&self, on: bool, outgoing: bool) {
        let mut guard = self.inner.borrow_mut();
        if on {
            if guard.ring_source.is_some() {
                return;
            }
            let key = if outgoing {
                "calls.ringback"
            } else {
                "calls.ringtone"
            };
            let default_snd = if outgoing {
                "phone-outgoing-calling"
            } else {
                "phone-incoming-call"
            };
            let play = {
                let ctx = Arc::clone(&self.ctx);
                move || {
                    if ctx.core.settings.get_bool("notify.sounds") {
                        let snd = ctx.core.settings.get_str(key);
                        ctx.play_sound(if snd.is_empty() { default_snd } else { &snd });
                    }
                }
            };
            play();
            let src = glib::timeout_add_seconds_local(3, move || {
                play();
                glib::ControlFlow::Continue
            });
            guard.ring_source = Some(src);
        } else if let Some(src) = guard.ring_source.take() {
            crate::widgets::remove_source(src);
        }
    }

    pub fn accept(&self, account_id: i64, sid: &str, video: bool) {
        self.set_ring(false, false);
        if let Some(app) = self.ctx.app.upgrade() {
            app.withdraw_notification(&format!("call-{account_id}:{sid}"));
        }
        if let Some(w) = self.inner.borrow().windows.get(&(account_id, sid.to_string())).cloned() {
            w.window.present();
        }
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let sid_owned = sid.to_string();
        ctx.spawn_bg_res(
            async move { core.calls.accept(account_id, &sid_owned, Some(video)).await },
            |_| {},
        );
    }

    pub fn decline(&self, account_id: i64, sid: &str) {
        self.set_ring(false, false);
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let sid_owned = sid.to_string();
        ctx.spawn_bg_res(
            async move { core.calls.decline(account_id, &sid_owned).await },
            |_| {},
        );
    }

    pub fn hang_up(&self, account_id: i64, sid: &str) {
        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let sid_owned = sid.to_string();
        ctx.spawn_bg_res(
            async move { core.calls.hang_up(account_id, &sid_owned).await },
            |_| {},
        );
    }
}

struct CallWindow {
    ctrl: CallController,
    window: adw::Window,
    info: RefCell<CallInfo>,
    stack: gtk::Stack,
    status: gtk::Label,
    video_status: gtk::Label,
    remote_surface: VideoSurface,
    local_surface: VideoSurface,
    local_box: adw::Clamp,
    buttons: gtk::Box,
    mute_btn: RefCell<Option<gtk::ToggleButton>>,
    started_at: RefCell<Option<Instant>>,
    timer_id: RefCell<Option<glib::SourceId>>,
    close_timer: RefCell<Option<glib::SourceId>>,
    cleaned: Cell<bool>,
}

impl CallWindow {
    fn new(ctrl: CallController, info: &CallInfo) -> Rc<Self> {
        let has_video = info.media.contains("video");
        let contact = ctrl
            .ctx
            .core
            .roster
            .contacts
            .get(info.account_id, &info.peer_jid);
        let name = contact
            .as_ref()
            .map(|c| c.display_name.clone())
            .unwrap_or_else(|| info.peer_jid.clone());
        let avatar_path = contact.map(|c| c.avatar).unwrap_or_default();

        let window = adw::Window::builder()
            .title(&name)
            .default_width(if has_video { 720 } else { 380 })
            .default_height(if has_video { 540 } else { 520 })
            .css_classes(["call-window"])
            .build();
        if let Some(app) = ctrl.ctx.app.upgrade() {
            window.set_application(Some(&app));
        }
        if let Some(main_win) = ctrl.ctx.window() {
            window.set_transient_for(Some(&main_win));
        }

        let toolbar = adw::ToolbarView::new();
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        header.set_title_widget(Some(&adw::WindowTitle::new(&name, "")));

        let min_btn = gtk::Button::builder()
            .icon_name("window-minimize-symbolic")
            .tooltip_text("Minimize")
            .css_classes(["flat"])
            .build();
        {
            let win_weak = window.downgrade();
            min_btn.connect_clicked(move |_| {
                if let Some(w) = win_weak.upgrade() {
                    w.minimize();
                }
            });
        }
        header.pack_end(&min_btn);

        let close_btn = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text("Close")
            .css_classes(["flat"])
            .build();
        {
            let win_weak = window.downgrade();
            close_btn.connect_clicked(move |_| {
                if let Some(w) = win_weak.upgrade() {
                    w.close();
                }
            });
        }
        header.pack_end(&close_btn);
        toolbar.add_top_bar(&header);

        let overlay = gtk::Overlay::new();
        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .vexpand(true)
            .hexpand(true)
            .build();

        let who = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .valign(gtk::Align::Center)
            .build();
        let av = widgets::Avatar::new(128, &name, &avatar_path, None);
        av.widget().set_halign(gtk::Align::Center);
        who.append(av.widget());
        let name_lbl = gtk::Label::builder()
            .label(&name)
            .css_classes(["title-1"])
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        who.append(&name_lbl);
        let status = gtk::Label::builder().css_classes(["dim-label"]).build();
        who.append(&status);
        stack.add_named(&who, Some("who"));

        let remote_surface = VideoSurface::new(gtk::ContentFit::Contain, "call-remote");
        stack.add_named(remote_surface.widget(), Some("video"));
        overlay.set_child(Some(&stack));

        let local_surface = VideoSurface::new(gtk::ContentFit::Cover, "call-local");
        let local_box = adw::Clamp::builder()
            .maximum_size(180)
            .tightening_threshold(180)
            .child(local_surface.widget())
            .visible(false)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(12)
            .margin_end(12)
            .build();
        overlay.add_overlay(&local_box);

        let video_status = gtk::Label::builder()
            .css_classes(["osd", "call-video-status"])
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .margin_top(12)
            .margin_start(12)
            .visible(false)
            .build();
        overlay.add_overlay(&video_status);

        let buttons = gtk::Box::builder()
            .spacing(18)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .margin_bottom(24)
            .build();
        overlay.add_overlay(&buttons);
        toolbar.set_content(Some(&overlay));
        window.set_content(Some(&toolbar));

        let cw = Rc::new(Self {
            ctrl,
            window: window.clone(),
            info: RefCell::new(info.clone()),
            stack,
            status,
            video_status,
            remote_surface,
            local_surface,
            local_box,
            buttons,
            mute_btn: RefCell::new(None),
            started_at: RefCell::new(None),
            timer_id: RefCell::new(None),
            close_timer: RefCell::new(None),
            cleaned: Cell::new(false),
        });

        let keys = gtk::EventControllerKey::new();
        {
            let cw_weak = Rc::downgrade(&cw);
            keys.connect_key_pressed(move |_, keyval, _, _| {
                if matches!(keyval, gdk::Key::m | gdk::Key::M)
                    && let Some(w) = cw_weak.upgrade()
                    && let Some(ref mb) = *w.mute_btn.borrow()
                {
                    mb.set_active(!mb.is_active());
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        window.add_controller(keys);

        {
            let cw_weak = Rc::downgrade(&cw);
            window.connect_close_request(move |_| {
                if let Some(w) = cw_weak.upgrade() {
                    w.on_close();
                }
                glib::Propagation::Proceed
            });
        }

        cw.update(info);
        cw
    }

    fn update(self: &Rc<Self>, info: &CallInfo) {
        if self.cleaned.get() {
            return;
        }
        *self.info.borrow_mut() = info.clone();
        if info.state == CallState::Active && self.started_at.borrow().is_none() {
            *self.started_at.borrow_mut() = Some(Instant::now());
        }

        while let Some(ch) = self.buttons.first_child() {
            self.buttons.remove(&ch);
        }
        *self.mute_btn.borrow_mut() = None;

        let aid = info.account_id;
        let sid = info.sid.clone();
        match info.state {
            CallState::Incoming => {
                let decline = self.action_btn("call-stop-symbolic", "Decline", Some("destructive-action"));
                {
                    let ctrl = self.ctrl.clone();
                    let sid_c = sid.clone();
                    decline.connect_clicked(move |_| ctrl.decline(aid, &sid_c));
                }
                self.buttons.append(&decline);

                if info.media.contains("video") {
                    let ans_v =
                        self.action_btn("camera-video-symbolic", "Answer with video", Some("suggested-action"));
                    let ctrl = self.ctrl.clone();
                    let sid_c = sid.clone();
                    ans_v.connect_clicked(move |_| ctrl.accept(aid, &sid_c, true));
                    self.buttons.append(&ans_v);
                }

                let ans = self.action_btn("call-start-symbolic", "Answer", Some("success"));
                {
                    let ctrl = self.ctrl.clone();
                    let sid_c = sid;
                    ans.connect_clicked(move |_| ctrl.accept(aid, &sid_c, false));
                }
                self.buttons.append(&ans);
            }
            CallState::Ended => {}
            _ => {
                let mute = self.toggle_btn(
                    if info.muted {
                        "microphone-disabled-symbolic"
                    } else {
                        "audio-input-microphone-symbolic"
                    },
                    if info.muted { "Unmute" } else { "Mute" },
                    info.muted,
                );
                {
                    let ctx = Arc::clone(&self.ctrl.ctx);
                    let sid_c = sid.clone();
                    mute.connect_toggled(move |b| {
                        let m = b.is_active();
                        b.set_icon_name(if m {
                            "microphone-disabled-symbolic"
                        } else {
                            "audio-input-microphone-symbolic"
                        });
                        b.set_tooltip_text(Some(if m { "Unmute" } else { "Mute" }));
                        let core = Arc::clone(&ctx.core);
                        let s2 = sid_c.clone();
                        ctx.spawn_detached(async move {
                            core.calls.set_muted(aid, &s2, m).await;
                        });
                    });
                }
                *self.mute_btn.borrow_mut() = Some(mute.clone());
                self.buttons.append(&mute);

                if info.media.contains("video") {
                    let cam = self.toggle_btn(
                        if info.camera_enabled {
                            "camera-video-symbolic"
                        } else {
                            "camera-disabled-symbolic"
                        },
                        if info.camera_enabled {
                            "Turn off camera"
                        } else {
                            "Turn on camera"
                        },
                        !info.camera_enabled,
                    );
                    {
                        let cw_weak = Rc::downgrade(self);
                        let sid_c = sid.clone();
                        cam.connect_toggled(move |b| {
                            let off = b.is_active();
                            b.set_icon_name(if off {
                                "camera-disabled-symbolic"
                            } else {
                                "camera-video-symbolic"
                            });
                            b.set_tooltip_text(Some(if off {
                                "Turn on camera"
                            } else {
                                "Turn off camera"
                            }));
                            if let Some(w) = cw_weak.upgrade() {
                                let ctx = Arc::clone(&w.ctrl.ctx);
                                let core = Arc::clone(&ctx.core);
                                let s2 = sid_c.clone();
                                ctx.spawn_detached(async move {
                                    core.calls.set_camera(aid, &s2, !off).await;
                                });
                                w.refresh_video();
                            }
                        });
                    }
                    self.buttons.append(&cam);
                }

                let hang = self.action_btn("call-stop-symbolic", "Hang up", Some("destructive-action"));
                {
                    let ctrl = self.ctrl.clone();
                    let sid_c = sid;
                    hang.connect_clicked(move |_| ctrl.hang_up(aid, &sid_c));
                }
                self.buttons.append(&hang);
            }
        }

        if info.state == CallState::Active && self.timer_id.borrow().is_none() {
            let cw_weak = Rc::downgrade(self);
            let tid = glib::timeout_add_seconds_local(1, move || {
                let Some(w) = cw_weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if w.cleaned.get() || w.info.borrow().state != CallState::Active {
                    *w.timer_id.borrow_mut() = None;
                    return glib::ControlFlow::Break;
                }
                w.tick();
                glib::ControlFlow::Continue
            });
            *self.timer_id.borrow_mut() = Some(tid);
        }

        self.refresh_video();
        self.tick();
    }

    fn action_btn(&self, icon: &str, tip: &str, css: Option<&str>) -> gtk::Button {
        let mut classes = vec!["circular", "call-button"];
        if let Some(c) = css {
            classes.push(c);
        }
        gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tip)
            .css_classes(classes)
            .build()
    }

    fn toggle_btn(&self, icon: &str, tip: &str, active: bool) -> gtk::ToggleButton {
        gtk::ToggleButton::builder()
            .icon_name(icon)
            .tooltip_text(tip)
            .active(active)
            .css_classes(["circular", "call-button"])
            .build()
    }

    fn status_text(&self) -> String {
        let info = self.info.borrow();
        match info.state {
            CallState::Proposing => "Calling…".to_string(),
            CallState::Ringing => "Ringing…".to_string(),
            CallState::Connecting => "Connecting…".to_string(),
            CallState::Incoming => {
                if info.media.contains("video") {
                    "Incoming video call".to_string()
                } else {
                    "Incoming call".to_string()
                }
            }
            CallState::Active => {
                let d = self
                    .started_at
                    .borrow()
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0);
                if d >= 3600 {
                    format!("{}:{:02}:{:02}", d / 3600, (d / 60) % 60, d % 60)
                } else {
                    format!("{}:{:02}", d / 60, d % 60)
                }
            }
            CallState::Ended => String::new(),
        }
    }

    fn tick(&self) {
        if self.cleaned.get() {
            return;
        }
        let txt = self.status_text();
        self.status.set_text(&txt);
        self.video_status.set_text(&txt);
    }

    fn refresh_video(&self) {
        if self.cleaned.get() {
            return;
        }
        let info = self.info.borrow();
        let show_remote = self.remote_surface.has_frame() && info.state == CallState::Active;
        self.stack
            .set_visible_child_name(if show_remote { "video" } else { "who" });
        self.video_status.set_visible(show_remote);
        self.local_box.set_visible(
            self.local_surface.has_frame() && info.camera_enabled && info.state != CallState::Ended,
        );
    }

    fn ended(self: &Rc<Self>, info: &CallInfo) {
        if self.cleaned.get() {
            return;
        }
        if let Some(id) = self.timer_id.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        let dur = if info.end_reason == Some(CallEndReason::Ended) {
            self.started_at
                .borrow()
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(0)
        } else {
            0
        };
        *self.info.borrow_mut() = info.clone();
        self.status.set_text(&call_summary(info, dur));
        self.stack.set_visible_child_name("who");
        self.local_box.set_visible(false);
        self.video_status.set_visible(false);
        while let Some(ch) = self.buttons.first_child() {
            self.buttons.remove(&ch);
        }

        if let Some(id) = self.close_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        let cw_weak = Rc::downgrade(self);
        let cid = glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
            if let Some(w) = cw_weak.upgrade()
                && !w.cleaned.get()
            {
                *w.close_timer.borrow_mut() = None;
                w.window.close();
            }
        });
        *self.close_timer.borrow_mut() = Some(cid);
    }

    fn on_close(&self) {
        if self.cleaned.get() {
            return;
        }
        let info = self.info.borrow().clone();
        let key = (info.account_id, info.sid.clone());
        let mut inner = self.ctrl.inner.borrow_mut();
        if inner
            .windows
            .get(&key)
            .is_some_and(|w| std::ptr::eq(Rc::as_ptr(w), self as *const Self))
        {
            inner.windows.remove(&key);
        }
        drop(inner);
        if info.state != CallState::Ended {
            self.ctrl.hang_up(info.account_id, &info.sid);
        }
        self.cleanup();
    }

    fn cleanup(&self) {
        if self.cleaned.get() {
            return;
        }
        self.cleaned.set(true);
        if let Some(id) = self.timer_id.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        if let Some(id) = self.close_timer.borrow_mut().take() {
            crate::widgets::remove_source(id);
        }
        self.remote_surface.clear();
        self.local_surface.clear();
        while let Some(ch) = self.buttons.first_child() {
            self.buttons.remove(&ch);
        }
    }
}
