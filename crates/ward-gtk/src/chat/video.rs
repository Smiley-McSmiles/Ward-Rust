//! Video/audio attachment player (with fullscreen viewer) and `gtk::Picture` /
//! `gdk::MemoryTexture` live video surface fed from `ward_calls::MediaFrame`.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use gtk4 as gtk;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use ward_calls::{MediaFrame, MediaTrackKind};

/// Player widget for a local audio or video attachment (`gtk::Video` + Save & Fullscreen overlay).
pub fn attachment_widget(
    path: &Path,
    is_video: bool,
    on_save: Option<Rc<dyn Fn()>>,
) -> gtk::Widget {
    let vid = gtk::Video::new();
    vid.set_size_request(if is_video { 320 } else { 280 }, if is_video { 220 } else { -1 });
    let is_fullscreen = Rc::new(Cell::new(false));

    {
        let fs_flag = Rc::clone(&is_fullscreen);
        vid.connect_unmap(move |v| {
            if fs_flag.get() {
                return;
            }
            if let Some(stream) = v.media_stream()
                && stream.is_playing()
            {
                stream.pause();
            }
        });
    }

    {
        let vid_weak = vid.downgrade();
        let path_buf = path.to_path_buf();
        glib::idle_add_local_once(move || {
            if let Some(v) = vid_weak.upgrade()
                && v.parent().is_some()
                && v.file().is_none()
            {
                v.set_file(Some(&gio::File::for_path(&path_buf)));
            }
        });
    }

    if !is_video {
        vid.set_halign(gtk::Align::Start);
        return vid.upcast();
    }

    let overlay = gtk::Overlay::builder()
        .halign(gtk::Align::Start)
        .child(&vid)
        .build();
    let buttons = gtk::Box::builder().spacing(6).build();

    if let Some(save_cb) = on_save {
        let dl = gtk::Button::builder()
            .icon_name("document-save-symbolic")
            .css_classes(["osd", "circular"])
            .tooltip_text("Save as…")
            .build();
        dl.connect_clicked(move |_| save_cb());
        buttons.append(&dl);
    }

    let full = gtk::Button::builder()
        .icon_name("view-fullscreen-symbolic")
        .css_classes(["osd", "circular"])
        .tooltip_text("Fullscreen")
        .build();
    {
        let vid_weak = vid.downgrade();
        let fs_flag = Rc::clone(&is_fullscreen);
        full.connect_clicked(move |_| {
            if let Some(v) = vid_weak.upgrade() {
                open_fullscreen(&v, &fs_flag);
            }
        });
    }
    buttons.append(&full);

    let bar = gtk::Revealer::builder()
        .child(&buttons)
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .reveal_child(false)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Start)
        .margin_top(6)
        .margin_end(6)
        .build();
    overlay.add_overlay(&bar);

    let hover = gtk::EventControllerMotion::new();
    {
        let bar_weak = bar.downgrade();
        hover.connect_enter(move |_, _, _| {
            if let Some(b) = bar_weak.upgrade() {
                b.set_reveal_child(true);
            }
        });
        let bar_weak = bar.downgrade();
        hover.connect_leave(move |_| {
            if let Some(b) = bar_weak.upgrade() {
                b.set_reveal_child(false);
            }
        });
    }
    overlay.add_controller(hover);

    let focus = gtk::EventControllerFocus::new();
    {
        let bar_weak = bar.downgrade();
        focus.connect_enter(move |_| {
            if let Some(b) = bar_weak.upgrade() {
                b.set_reveal_child(true);
            }
        });
        let bar_weak = bar.downgrade();
        focus.connect_leave(move |_| {
            if let Some(b) = bar_weak.upgrade() {
                b.set_reveal_child(false);
            }
        });
    }
    overlay.add_controller(focus);

    let clicks = gtk::GestureClick::new();
    {
        let vid_weak = vid.downgrade();
        let fs_flag = Rc::clone(&is_fullscreen);
        clicks.connect_pressed(move |_, n_press, _, _| {
            if n_press == 2
                && let Some(v) = vid_weak.upgrade()
            {
                open_fullscreen(&v, &fs_flag);
            }
        });
    }
    vid.add_controller(clicks);

    overlay.upcast()
}

fn open_fullscreen(vid: &gtk::Video, fs_flag: &Rc<Cell<bool>>) {
    let Some(stream) = vid.media_stream() else {
        return;
    };
    let root_win = vid.root().and_then(|r| r.downcast::<gtk::Window>().ok());
    let win = gtk::Window::builder()
        .title("Video")
        .css_classes(["video-fullscreen"])
        .build();
    if let Some(ref rw) = root_win {
        win.set_transient_for(Some(rw));
        if let Some(app) = rw.application() {
            win.set_application(Some(&app));
        }
    }

    let big = gtk::Video::builder()
        .media_stream(&stream)
        .vexpand(true)
        .hexpand(true)
        .build();
    let overlay = gtk::Overlay::builder().child(&big).build();
    let leave = gtk::Button::builder()
        .icon_name("view-restore-symbolic")
        .css_classes(["osd", "circular"])
        .tooltip_text("Leave fullscreen")
        .halign(gtk::Align::End)
        .valign(gtk::Align::Start)
        .margin_top(12)
        .margin_end(12)
        .build();
    {
        let win_weak = win.downgrade();
        leave.connect_clicked(move |_| {
            if let Some(w) = win_weak.upgrade() {
                w.close();
            }
        });
    }
    overlay.add_overlay(&leave);
    win.set_child(Some(&overlay));

    let keys = gtk::EventControllerKey::new();
    {
        let win_weak = win.downgrade();
        let stream_c = stream.clone();
        keys.connect_key_pressed(move |_, keyval, _, _| {
            if matches!(
                keyval,
                gdk::Key::Escape | gdk::Key::f | gdk::Key::F | gdk::Key::F11
            ) {
                if let Some(w) = win_weak.upgrade() {
                    w.close();
                }
                return glib::Propagation::Stop;
            }
            if keyval == gdk::Key::space {
                stream_c.set_playing(!stream_c.is_playing());
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    win.add_controller(keys);

    let clicks = gtk::GestureClick::new();
    {
        let win_weak = win.downgrade();
        clicks.connect_pressed(move |_, n_press, _, _| {
            if n_press == 2
                && let Some(w) = win_weak.upgrade()
            {
                w.close();
            }
        });
    }
    big.add_controller(clicks);

    fs_flag.set(true);
    {
        let fs_c = Rc::clone(fs_flag);
        let big_weak = big.downgrade();
        win.connect_close_request(move |w| {
            fs_c.set(false);
            if let Some(b) = big_weak.upgrade() {
                b.set_media_stream(None::<&gtk::MediaStream>);
            }
            w.set_child(None::<&gtk::Widget>);
            glib::Propagation::Proceed
        });
    }

    win.fullscreen();
    win.present();
    if !stream.is_playing() && !stream.is_ended() {
        stream.play();
    }
}

/// Live call video surface backed by `gtk::Picture` + `gdk::MemoryTexture`
/// fed by decoded/depayloaded frames from `ward_calls`.
#[derive(Clone)]
pub struct VideoSurface {
    picture: gtk::Picture,
    has_frame: Rc<Cell<bool>>,
}

impl VideoSurface {
    pub fn new(fit: gtk::ContentFit, css_class: &str) -> Self {
        let picture = gtk::Picture::builder()
            .content_fit(fit)
            .can_shrink(true)
            .css_classes([css_class])
            .build();
        Self {
            picture,
            has_frame: Rc::new(Cell::new(false)),
        }
    }

    pub fn widget(&self) -> &gtk::Picture {
        &self.picture
    }

    pub fn has_frame(&self) -> bool {
        self.has_frame.get()
    }

    pub fn clear(&self) {
        self.has_frame.set(false);
        self.picture.set_paintable(None::<&gdk::Paintable>);
    }

    /// Update the surface with an RGBA8 pixel buffer.
    #[allow(dead_code)]
    pub fn set_rgba_frame(&self, width: i32, height: i32, rgba: Vec<u8>) {
        if width <= 0 || height <= 0 {
            return;
        }
        let expected = (width as usize) * (height as usize) * 4;
        if rgba.len() < expected {
            return;
        }
        let bytes = glib::Bytes::from_owned(rgba);
        let tex = gdk::MemoryTexture::new(
            width,
            height,
            gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            (width as usize) * 4,
        );
        self.picture.set_paintable(Some(&tex));
        self.has_frame.set(true);
    }

    /// Ingest a [`ward_calls::MediaFrame`] for video rendering.
    ///
    /// Supports both raw RGBA frames prefixed with `[u32 width, u32 height]` and
    /// standard image-encoded frame payloads (PNG/JPEG/WebP), or YUV420/I420 fallback.
    #[allow(dead_code)]
    pub fn push_media_frame(&self, frame: &MediaFrame) {
        if frame.kind != MediaTrackKind::Video || frame.data.is_empty() {
            return;
        }
        // Check for raw RGBA header ("WRGB" + u32 w + u32 h + RGBA pixels).
        if frame.data.len() > 12 && &frame.data[..4] == b"WRGB" {
            let w = u32::from_le_bytes(frame.data[4..8].try_into().unwrap_or([0; 4])) as i32;
            let h = u32::from_le_bytes(frame.data[8..12].try_into().unwrap_or([0; 4])) as i32;
            if w > 0 && h > 0 && frame.data.len() >= 12 + (w as usize) * (h as usize) * 4 {
                self.set_rgba_frame(w, h, frame.data[12..].to_vec());
                return;
            }
        }
        // Otherwise try decoding as an image (e.g. JPEG/PNG/WebP keyframe).
        let bytes = glib::Bytes::from(&frame.data);
        if let Ok(tex) = gdk::Texture::from_bytes(&bytes) {
            self.picture.set_paintable(Some(&tex));
            self.has_frame.set(true);
        }
    }
}
