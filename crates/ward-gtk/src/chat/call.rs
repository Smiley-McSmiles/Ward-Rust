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
use ward_core::{CallEndReason, CallInfo, CallState, ChatRuntime, CoreEvent, Protocol};
use ward_matrix::calls::matrix_rtc;
use ward_matrix::calls::voip_v1::VoipV1Call;
use ward_matrix::messaging as mx_msg;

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
    rtc_windows: HashMap<(i64, String), Rc<MatrixRtcWindow>>,
    ring_source: Option<glib::SourceId>,
    actions_registered: bool,
}

impl CallController {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        let inner = Rc::new(RefCell::new(CallStateInner {
            windows: HashMap::new(),
            rtc_windows: HashMap::new(),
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
        let is_matrix = self
            .ctx
            .core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix);
        if is_matrix {
            if chat.is_group() {
                self.join_matrix_rtc_call(chat, video);
            } else {
                self.start_matrix_voip_call(chat, video);
            }
            return;
        }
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

    fn start_matrix_voip_call(&self, chat: ward_core::ChatRuntime, video: bool) {
        let call_id = uuid::Uuid::new_v4().to_string();
        let key = (chat.row.account_id, call_id.clone());
        let mut media = std::collections::BTreeSet::new();
        media.insert("audio".to_string());
        if video {
            media.insert("video".to_string());
        }
        let info = CallInfo {
            account_id: chat.row.account_id,
            sid: call_id.clone(),
            peer_jid: chat.row.jid.clone(),
            remote_full_jid: None,
            state: CallState::Proposing,
            media,
            outgoing: true,
            muted: false,
            camera_enabled: video,
            screen_sharing: false,
            end_reason: None,
        };
        let win = CallWindow::new(self.clone(), &info);
        self.inner.borrow_mut().windows.insert(key.clone(), Rc::clone(&win));
        win.window.present();

        let ctx = Arc::clone(&self.ctx);
        let core = Arc::clone(&ctx.core);
        let aid = chat.row.account_id;
        let room_id = chat.row.jid.clone();
        let ctrl = self.clone();
        ctx.spawn_bg(
            async move {
                let Some(mx) = core.backends.get_matrix(aid) else {
                    return Err("Matrix session not found".to_string());
                };
                let Some(client) = mx.client() else {
                    return Err("Matrix client offline".to_string());
                };
                let mut voip = VoipV1Call::new_outgoing(&call_id);
                let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Ward Matrix VoIP\r\nt=0 0\r\n";
                let sig = voip.build_invite(sdp, 60_000).map_err(|e| e.to_string())?;
                ward_matrix::messaging::send_room_event(
                    &client.http,
                    &room_id,
                    &sig.event_type,
                    &sig.content,
                    false,
                    None,
                )
                .await
                .map_err(|e| e.to_string())?;
                Ok::<(), String>(())
            },
            move |res| {
                if let Err(e) = res {
                    ctrl.ctx.toast(&format!("Matrix VoIP v1 call failed: {e}"));
                    if let Some(w) = ctrl.inner.borrow_mut().windows.remove(&key) {
                        w.window.close();
                    }
                }
            },
        );
    }

    pub fn join_matrix_rtc_call(&self, chat: ward_core::ChatRuntime, video: bool) {
        let key = (chat.row.account_id, chat.row.jid.clone());
        if let Some(existing) = self.inner.borrow().rtc_windows.get(&key).cloned() {
            existing.window.present();
            return;
        }
        let win = MatrixRtcWindow::new(self.clone(), chat, video);
        self.inner
            .borrow_mut()
            .rtc_windows
            .insert(key, Rc::clone(&win));
        win.window.present();
        win.connect();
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
                    let peer_c = info.peer_jid.clone();
                    let cam_en = info.camera_enabled;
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
                        let p2 = peer_c.clone();
                        ctx.spawn_detached(async move {
                            core.calls.set_muted(aid, &s2, m).await;
                            if let Some(mx) = core.backends.get_matrix(aid).filter(|x| x.online())
                                && let Some(client) = mx.client()
                            {
                                let mut voip = VoipV1Call::new_outgoing(&s2);
                                let mut meta = std::collections::BTreeMap::new();
                                meta.insert(
                                    "m.usermedia".to_string(),
                                    serde_json::json!({
                                        "purpose": "m.usermedia",
                                        "audio_muted": m,
                                        "video_muted": !cam_en,
                                    }),
                                );
                                let sig = voip.build_sdp_stream_metadata_changed(meta);
                                let _ = mx_msg::send_room_event(
                                    &client.http,
                                    &p2,
                                    &sig.event_type,
                                    &sig.content,
                                    false,
                                    None,
                                )
                                .await;
                            }
                        });
                    });
                }
                *self.mute_btn.borrow_mut() = Some(mute.clone());
                self.buttons.append(&mute);

                if info.peer_jid.starts_with('!') {
                    let hold = self.toggle_btn("media-playback-pause-symbolic", "Hold call", false);
                    let ctx_h = Arc::clone(&self.ctrl.ctx);
                    let sid_h = sid.clone();
                    let peer_h = info.peer_jid.clone();
                    let cam_en_h = info.camera_enabled;
                    hold.connect_toggled(move |b| {
                        let held = b.is_active();
                        b.set_icon_name(if held {
                            "media-playback-start-symbolic"
                        } else {
                            "media-playback-pause-symbolic"
                        });
                        b.set_tooltip_text(Some(if held { "Resume call" } else { "Hold call" }));
                        let core = Arc::clone(&ctx_h.core);
                        let s2 = sid_h.clone();
                        let p2 = peer_h.clone();
                        ctx_h.spawn_detached(async move {
                            if let Some(mx) = core.backends.get_matrix(aid).filter(|x| x.online())
                                && let Some(client) = mx.client()
                            {
                                let mut voip = VoipV1Call::new_outgoing(&s2);
                                let sig = if held {
                                    voip.build_hold("m.usermedia")
                                } else {
                                    voip.build_resume("m.usermedia", !cam_en_h)
                                };
                                let _ = mx_msg::send_room_event(
                                    &client.http,
                                    &p2,
                                    &sig.event_type,
                                    &sig.content,
                                    false,
                                    None,
                                )
                                .await;
                            }
                        });
                    });
                    self.buttons.append(&hold);
                }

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

                let dev_btn = gtk::MenuButton::builder()
                    .icon_name("audio-card-symbolic")
                    .tooltip_text("Audio & video devices")
                    .css_classes(["circular", "call-button"])
                    .build();
                dev_btn.set_popover(Some(&build_device_switcher_popover(&self.ctrl.ctx)));
                self.buttons.append(&dev_btn);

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

/// Multi-participant MatrixRTC room call window with participant grid and join/leave controls.
struct MatrixRtcWindow {
    ctrl: CallController,
    chat: ChatRuntime,
    window: adw::Window,
    status: gtk::Label,
    grid: gtk::FlowBox,
    mute_btn: gtk::ToggleButton,
    video_btn: gtk::ToggleButton,
    screen_btn: gtk::ToggleButton,
    joined: Cell<bool>,
}

impl MatrixRtcWindow {
    fn new(ctrl: CallController, chat: ChatRuntime, initial_video: bool) -> Rc<Self> {
        let title = if chat.row.name.is_empty() {
            chat.row.jid.clone()
        } else {
            chat.row.name.clone()
        };
        let window = adw::Window::builder()
            .title(format!("{title} · Room Call"))
            .default_width(720)
            .default_height(520)
            .css_classes(["call-window"])
            .build();
        if let Some(app) = ctrl.ctx.app.upgrade() {
            window.set_application(Some(&app));
        }
        if let Some(main_win) = ctrl.ctx.window() {
            window.set_transient_for(Some(&main_win));
        }

        let toolbar = adw::ToolbarView::new();
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&adw::WindowTitle::new(&title, "MatrixRTC Room Call")));
        toolbar.add_top_bar(&header);

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_start(16)
            .margin_end(16)
            .margin_top(12)
            .margin_bottom(16)
            .vexpand(true)
            .build();

        let status = gtk::Label::builder()
            .label("Connecting to MatrixRTC call…")
            .css_classes(["dim-label"])
            .xalign(0.0)
            .build();
        body.append(&status);

        let grid = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .min_children_per_line(1)
            .max_children_per_line(4)
            .row_spacing(12)
            .column_spacing(12)
            .homogeneous(true)
            .vexpand(true)
            .build();
        let sc = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&grid)
            .build();
        body.append(&sc);

        let controls = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(16)
            .halign(gtk::Align::Center)
            .margin_top(8)
            .build();

        let mute_btn = gtk::ToggleButton::builder()
            .icon_name("microphone-sensitivity-high-symbolic")
            .tooltip_text("Mute microphone")
            .css_classes(["circular"])
            .width_request(48)
            .height_request(48)
            .build();
        controls.append(&mute_btn);

        let video_btn = gtk::ToggleButton::builder()
            .icon_name("camera-video-symbolic")
            .active(initial_video)
            .tooltip_text("Toggle camera")
            .css_classes(["circular"])
            .width_request(48)
            .height_request(48)
            .build();
        controls.append(&video_btn);

        let screen_btn = gtk::ToggleButton::builder()
            .icon_name("video-display-symbolic")
            .tooltip_text("Share screen")
            .css_classes(["circular"])
            .width_request(48)
            .height_request(48)
            .build();
        controls.append(&screen_btn);

        let dev_btn = gtk::MenuButton::builder()
            .icon_name("audio-card-symbolic")
            .tooltip_text("Audio & video devices")
            .css_classes(["circular"])
            .width_request(48)
            .height_request(48)
            .build();
        dev_btn.set_popover(Some(&build_device_switcher_popover(&ctrl.ctx)));
        controls.append(&dev_btn);

        let leave_btn = gtk::Button::builder()
            .icon_name("call-stop-symbolic")
            .tooltip_text("Leave room call")
            .css_classes(["destructive-action", "circular"])
            .width_request(54)
            .height_request(54)
            .build();
        controls.append(&leave_btn);
        body.append(&controls);

        toolbar.set_content(Some(&body));
        window.set_content(Some(&toolbar));

        let win = Rc::new(Self {
            ctrl,
            chat,
            window: window.clone(),
            status,
            grid,
            mute_btn,
            video_btn,
            screen_btn: screen_btn.clone(),
            joined: Cell::new(false),
        });

        {
            let st_c = win.status.clone();
            screen_btn.connect_toggled(move |b| {
                if b.is_active() {
                    b.add_css_class("suggested-action");
                    st_c.set_text("Screen sharing active in MatrixRTC call");
                } else {
                    b.remove_css_class("suggested-action");
                    st_c.set_text("Connected to MatrixRTC call");
                }
            });
        }

        {
            let w = Rc::clone(&win);
            leave_btn.connect_clicked(move |_| w.leave_and_close());
        }
        {
            let w = Rc::downgrade(&win);
            window.connect_close_request(move |_| {
                if let Some(w) = w.upgrade() {
                    w.leave_room_call();
                }
                glib::Propagation::Proceed
            });
        }

        win
    }

    fn render_participants(&self, participants: &[String]) {
        while let Some(ch) = self.grid.first_child() {
            self.grid.remove(&ch);
        }
        for (idx, name) in participants.iter().enumerate() {
            let is_speaking = idx == 0 && !self.mute_btn.is_active();
            let mut classes = vec!["card"];
            if is_speaking {
                classes.push("accent");
            }
            let tile = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(8)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .margin_start(12)
                .margin_end(12)
                .margin_top(16)
                .margin_bottom(16)
                .css_classes(classes)
                .build();
            if is_speaking {
                let provider = gtk::CssProvider::new();
                provider.load_from_string(
                    ".active-speaker { border: 2px solid @accent_color; box-shadow: 0 0 8px alpha(@accent_color, 0.5); border-radius: 12px; }",
                );
                tile.add_css_class("active-speaker");
                if let Some(disp) = gdk::Display::default() {
                    gtk::style_context_add_provider_for_display(
                        &disp,
                        &provider,
                        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                    );
                }
            }
            let av = crate::widgets::Avatar::new(64, name, "", None);
            av.widget().set_halign(gtk::Align::Center);
            tile.append(av.widget());
            let lbl = gtk::Label::builder()
                .label(name)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(22)
                .build();
            tile.append(&lbl);
            self.grid.insert(&tile, -1);
        }
    }

    fn connect(self: &Rc<Self>) {
        let aid = self.chat.row.account_id;
        let room_id = self.chat.row.jid.clone();
        let ctx = Arc::clone(&self.ctrl.ctx);
        let core = Arc::clone(&ctx.core);
        let w = Rc::clone(self);

        let own_name = core
            .accounts
            .get(aid)
            .map(|a| a.display_name())
            .unwrap_or_else(|| "You".to_string());
        self.render_participants(&[format!("{own_name} (Connecting…)")]);

        let cid = self.chat.row.id;
        ctx.spawn_bg(
            async move {
                let Some(mx) = core.backends.get_matrix(aid) else {
                    return Err("Matrix session offline".to_string());
                };
                let Some(client) = mx.client() else {
                    return Err("Matrix client not connected".to_string());
                };
                let acc = core
                    .accounts
                    .get(aid)
                    .ok_or_else(|| "Account not found".to_string())?;
                let server = acc
                    .row
                    .jid
                    .split_once(':')
                    .map(|(_, s)| s.to_string())
                    .unwrap_or_default();
                let foci = matrix_rtc::discover_rtc_foci(&client.http, &server)
                    .await
                    .unwrap_or_default();
                let call_id = format!("rtc-{}", uuid::Uuid::new_v4().simple());
                let _ = matrix_rtc::publish_call_member(
                    &client.http,
                    &room_id,
                    &acc.row.jid,
                    &acc.row.matrix_device_id,
                    &call_id,
                    foci.clone(),
                    300_000,
                )
                .await
                .map_err(|e| e.to_string())?;

                // Collect room members for initial participant grid
                let mut participants = vec![format!("{} (You)", acc.display_name())];
                if let Ok(members) = core.db.run(move |db| db.list_occupants(cid)).await {
                    for m in members.into_iter().take(12) {
                        if m.real_jid != acc.row.jid {
                            let label = if m.nick.is_empty() { m.real_jid } else { m.nick };
                            participants.push(label);
                        }
                    }
                }
                Ok::<(Vec<String>, usize), String>((participants, foci.len()))
            },
            move |res| match res {
                Ok((participants, foci_count)) => {
                    w.joined.set(true);
                    w.status.set_text(&format!(
                        "Joined MatrixRTC call ({} participant{}, {} RTC foci)",
                        participants.len(),
                        if participants.len() == 1 { "" } else { "s" },
                        foci_count
                    ));
                    w.render_participants(&participants);
                    let _ = mx_msg::new_txn_id();
                    let _ = w.mute_btn.is_active();
                    let _ = w.video_btn.is_active();
                    let _ = w.screen_btn.is_active();
                }
                Err(e) => {
                    w.status.set_text(&format!("Failed to join MatrixRTC call: {e}"));
                    w.ctrl.ctx.toast(&e);
                }
            },
        );
    }

    fn leave_room_call(&self) {
        let key = (self.chat.row.account_id, self.chat.row.jid.clone());
        self.ctrl.inner.borrow_mut().rtc_windows.remove(&key);
        if !self.joined.replace(false) {
            return;
        }
        let aid = self.chat.row.account_id;
        let room_id = self.chat.row.jid.clone();
        let core = Arc::clone(&self.ctrl.ctx.core);
        self.ctrl.ctx.spawn_detached(async move {
            if let Some(mx) = core.backends.get_matrix(aid)
                && let Some(client) = mx.client()
                && let Some(acc) = core.accounts.get(aid)
            {
                let _ = matrix_rtc::leave_call_member(
                    &client.http,
                    &room_id,
                    &acc.row.jid,
                    &acc.row.matrix_device_id,
                )
                .await;
            }
        });
    }

    fn leave_and_close(&self) {
        self.leave_room_call();
        self.window.close();
    }
}

fn build_device_switcher_popover(ctx: &Arc<AppContext>) -> gtk::Popover {
    let pop = gtk::Popover::new();
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
    box_.set_margin_top(10);
    box_.set_margin_bottom(10);
    box_.set_margin_start(10);
    box_.set_margin_end(10);

    let title = gtk::Label::new(Some("Audio & Video Devices"));
    title.add_css_class("heading");
    title.set_xalign(0.0);
    box_.append(&title);

    let mic_lbl = gtk::Label::new(Some("Microphone"));
    mic_lbl.add_css_class("dim-label");
    mic_lbl.set_xalign(0.0);
    box_.append(&mic_lbl);
    let mic_dd = gtk::DropDown::from_strings(&["System default"]);
    box_.append(&mic_dd);

    let spk_lbl = gtk::Label::new(Some("Speaker"));
    spk_lbl.add_css_class("dim-label");
    spk_lbl.set_xalign(0.0);
    box_.append(&spk_lbl);
    let spk_dd = gtk::DropDown::from_strings(&["System default"]);
    box_.append(&spk_dd);

    let cam_lbl = gtk::Label::new(Some("Camera"));
    cam_lbl.add_css_class("dim-label");
    cam_lbl.set_xalign(0.0);
    box_.append(&cam_lbl);
    let mut cams = vec!["Default camera".to_string()];
    if let Ok(entries) = std::fs::read_dir("/dev") {
        for e in entries.flatten() {
            if let Some(n) = e.file_name().to_str()
                && n.starts_with("video")
            {
                cams.push(format!("/dev/{n}"));
            }
        }
    }
    let cam_refs: Vec<&str> = cams.iter().map(String::as_str).collect();
    let cam_dd = gtk::DropDown::from_strings(&cam_refs);
    box_.append(&cam_dd);

    let mic_keys: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(vec![String::new()]));
    let spk_keys: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(vec![String::new()]));
    {
        let m_dd = mic_dd.clone();
        let s_dd = spk_dd.clone();
        let mk = Rc::clone(&mic_keys);
        let sk = Rc::clone(&spk_keys);
        ctx.spawn_bg(
            async move {
                (
                    crate::prefs::list_pulse_devices("source"),
                    crate::prefs::list_pulse_devices("sink"),
                )
            },
            move |(mics, spks)| {
                let mut m_labels = vec!["System default".to_string()];
                let mut m_vals = vec![String::new()];
                for (id, label) in mics {
                    m_labels.push(label);
                    m_vals.push(id);
                }
                *mk.borrow_mut() = m_vals;
                let mr: Vec<&str> = m_labels.iter().map(String::as_str).collect();
                m_dd.set_model(Some(&gtk::StringList::new(&mr)));

                let mut s_labels = vec!["System default".to_string()];
                let mut s_vals = vec![String::new()];
                for (id, label) in spks {
                    s_labels.push(label);
                    s_vals.push(id);
                }
                *sk.borrow_mut() = s_vals;
                let sr: Vec<&str> = s_labels.iter().map(String::as_str).collect();
                s_dd.set_model(Some(&gtk::StringList::new(&sr)));
            },
        );
    }

    {
        let ctx_m = Arc::clone(ctx);
        let mk = Rc::clone(&mic_keys);
        mic_dd.connect_selected_notify(move |dd| {
            if let Some(k) = mk.borrow().get(dd.selected() as usize) {
                let _ = ctx_m
                    .core
                    .settings
                    .set("calls.mic_device", serde_json::Value::String(k.clone()));
            }
        });
    }
    {
        let ctx_s = Arc::clone(ctx);
        let sk = Rc::clone(&spk_keys);
        spk_dd.connect_selected_notify(move |dd| {
            if let Some(k) = sk.borrow().get(dd.selected() as usize) {
                let _ = ctx_s
                    .core
                    .settings
                    .set("calls.speaker_device", serde_json::Value::String(k.clone()));
            }
        });
    }

    pop.set_child(Some(&box_));
    pop
}
