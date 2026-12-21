//! Shared GTK 4 / Libadwaita building blocks: async image/texture cache, `Avatar`,
//! `ImageLightbox`, `AudioPlayer`, `FileCard`, time/presence formatters, trust badges,
//! fingerprints, QR textures, and file/clipboard helpers.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, NaiveDate, TimeZone};
use gtk4 as gtk;
use gtk::{gdk, gio, glib, pango};
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::Settings;
use ward_storage::colors;

use crate::context::AppContext;

pub const AVATAR_PIXELS: i32 = 192;
pub const IMAGE_PIXELS: i32 = 1024;
const MAX_TEXTURE_COUNT: usize = 200;
const MAX_TEXTURE_BYTES: usize = 48 * 1024 * 1024;
const NEGATIVE_TTL: Duration = Duration::from_secs(2);
const MAX_NEGATIVE_COUNT: usize = 512;
const MAX_RAW_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

type TexKey = (String, i32);

struct TextureCache {
    map: HashMap<TexKey, gdk::Texture>,
    order: VecDeque<TexKey>,
    bytes: usize,
    negative: HashMap<TexKey, Instant>,
    neg_order: VecDeque<TexKey>,
    pending: HashMap<TexKey, Vec<Box<dyn FnOnce(Option<gdk::Texture>)>>>,
}

impl Default for TextureCache {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            negative: HashMap::new(),
            neg_order: VecDeque::new(),
            pending: HashMap::new(),
        }
    }
}

thread_local! {
    static TEX_CACHE: RefCell<TextureCache> = RefCell::new(TextureCache::default());
}

fn texture_bytes(t: &gdk::Texture) -> usize {
    (t.width().max(0) as usize) * (t.height().max(0) as usize) * 4
}

pub fn cached_texture(path: &Path, max_side: i32) -> Option<gdk::Texture> {
    let key = (path.to_string_lossy().into_owned(), max_side);
    if key.0.is_empty() || max_side <= 0 {
        return None;
    }
    TEX_CACHE.with(|cell| {
        let mut c = cell.borrow_mut();
        if let Some(tex) = c.map.get(&key).cloned() {
            c.order.retain(|k| k != &key);
            c.order.push_back(key);
            Some(tex)
        } else {
            None
        }
    })
}

fn cache_put(key: TexKey, tex: gdk::Texture) {
    let sz = texture_bytes(&tex);
    if sz > MAX_TEXTURE_BYTES {
        return;
    }
    TEX_CACHE.with(|cell| {
        let mut c = cell.borrow_mut();
        c.negative.remove(&key);
        if let Some(old) = c.map.remove(&key) {
            c.bytes = c.bytes.saturating_sub(texture_bytes(&old));
            c.order.retain(|k| k != &key);
        }
        c.map.insert(key.clone(), tex);
        c.order.push_back(key);
        c.bytes += sz;
        while c.map.len() > MAX_TEXTURE_COUNT || c.bytes > MAX_TEXTURE_BYTES {
            if let Some(oldest) = c.order.pop_front() {
                if let Some(evicted) = c.map.remove(&oldest) {
                    c.bytes = c.bytes.saturating_sub(texture_bytes(&evicted));
                }
            } else {
                break;
            }
        }
    });
}

fn is_negative(key: &TexKey) -> bool {
    TEX_CACHE.with(|cell| {
        let mut c = cell.borrow_mut();
        if let Some(ts) = c.negative.get(key).copied() {
            if ts.elapsed() < NEGATIVE_TTL {
                return true;
            }
            c.negative.remove(key);
        }
        false
    })
}

fn record_negative(key: TexKey) {
    TEX_CACHE.with(|cell| {
        let mut c = cell.borrow_mut();
        c.negative.insert(key.clone(), Instant::now());
        c.neg_order.retain(|k| k != &key);
        c.neg_order.push_back(key);
        while c.negative.len() > MAX_NEGATIVE_COUNT {
            if let Some(old) = c.neg_order.pop_front() {
                c.negative.remove(&old);
            } else {
                break;
            }
        }
    });
}

pub fn invalidate_texture(path: &Path) {
    let p = path.to_string_lossy().into_owned();
    if p.is_empty() {
        return;
    }
    TEX_CACHE.with(|cell| {
        let mut c = cell.borrow_mut();
        let keys: Vec<TexKey> = c.map.keys().filter(|k| k.0 == p).cloned().collect();
        for k in keys {
            if let Some(ev) = c.map.remove(&k) {
                c.bytes = c.bytes.saturating_sub(texture_bytes(&ev));
            }
            c.order.retain(|x| x != &k);
        }
        c.negative.retain(|k, _| k.0 != p);
    });
}

pub fn clear_texture_cache() {
    TEX_CACHE.with(|cell| {
        let mut c = cell.borrow_mut();
        c.map.clear();
        c.order.clear();
        c.bytes = 0;
        c.negative.clear();
        c.neg_order.clear();
    });
}

pub fn texture_cache_stats() -> (usize, usize, usize, usize, usize) {
    TEX_CACHE.with(|cell| {
        let c = cell.borrow();
        (
            c.map.len(),
            MAX_TEXTURE_COUNT,
            c.bytes / (1024 * 1024),
            MAX_TEXTURE_BYTES / (1024 * 1024),
            c.negative.len(),
        )
    })
}

enum DecodedImage {
    Rgba { w: i32, h: i32, data: Vec<u8> },
    RawBytes(Vec<u8>),
    Missing,
}

fn decode_worker(path: &Path, max_side: i32) -> DecodedImage {
    let Ok(meta) = std::fs::metadata(path) else {
        return DecodedImage::Missing;
    };
    if !meta.is_file() || meta.len() > MAX_RAW_IMAGE_BYTES {
        return DecodedImage::Missing;
    }
    if let Ok(reader) = image::ImageReader::open(path)
        && let Ok(reader) = reader.with_guessed_format()
        && let Ok(mut img) = reader.decode()
    {
        if max_side > 0 {
            let m = max_side as u32;
            if img.width() > m || img.height() > m {
                img = img.thumbnail(m, m);
            }
        }
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        if w > 0 && h > 0 {
            return DecodedImage::Rgba {
                w: w as i32,
                h: h as i32,
                data: rgba.into_raw(),
            };
        }
    }
    match std::fs::read(path) {
        Ok(bytes) => DecodedImage::RawBytes(bytes),
        Err(_) => DecodedImage::Missing,
    }
}

/// Decode an image off the main thread and invoke `callback` on `glib::MainContext::default()`.
/// Returns cached texture immediately (and also calls `callback` synchronously if already cached).
pub fn texture_async(
    path: &Path,
    max_side: i32,
    callback: impl FnOnce(Option<gdk::Texture>) + 'static,
) -> Option<gdk::Texture> {
    let path_str = path.to_string_lossy().into_owned();
    if path_str.is_empty() || path_str.contains("://") {
        callback(None);
        return None;
    }
    let key = (path_str.clone(), max_side);
    if max_side > 0
        && let Some(tex) = cached_texture(path, max_side)
    {
        callback(Some(tex.clone()));
        return Some(tex);
    }
    if is_negative(&key) {
        callback(None);
        return None;
    }

    let should_spawn = TEX_CACHE.with(|cell| {
        let mut c = cell.borrow_mut();
        if let Some(waiters) = c.pending.get_mut(&key) {
            waiters.push(Box::new(callback));
            false
        } else {
            c.pending.insert(key.clone(), vec![Box::new(callback)]);
            true
        }
    });

    if !should_spawn {
        return None;
    }

    let path_buf = path.to_path_buf();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("ward-img".into())
        .spawn(move || {
            let decoded = decode_worker(&path_buf, max_side);
            let _ = tx.send(decoded);
        })
        .ok();

    glib::MainContext::default().spawn_local(async move {
        let decoded = rx.await.unwrap_or(DecodedImage::Missing);
        let tex = match decoded {
            DecodedImage::Rgba { w, h, data } => {
                let bytes = glib::Bytes::from_owned(data);
                Some(
                    gdk::MemoryTexture::new(
                        w,
                        h,
                        gdk::MemoryFormat::R8g8b8a8,
                        &bytes,
                        (w as usize) * 4,
                    )
                    .upcast::<gdk::Texture>(),
                )
            }
            DecodedImage::RawBytes(blob) => {
                let bytes = glib::Bytes::from_owned(blob);
                gdk::Texture::from_bytes(&bytes).ok()
            }
            DecodedImage::Missing => None,
        };
        if let Some(ref t) = tex {
            if max_side > 0 {
                cache_put(key.clone(), t.clone());
            }
        } else {
            record_negative(key.clone());
        }
        let waiters = TEX_CACHE.with(|cell| cell.borrow_mut().pending.remove(&key).unwrap_or_default());
        for cb in waiters {
            cb(tex.clone());
        }
    });

    None
}

/// `adw::Avatar` with async image loading and optional presence dot overlay.
#[derive(Clone)]
pub struct Avatar {
    overlay: gtk::Overlay,
    avatar: adw::Avatar,
    dot: gtk::Box,
    state: Rc<RefCell<AvatarState>>,
}

struct AvatarState {
    text: String,
    path: String,
    show: Option<String>,
}

fn avatar_display_text(text: &str) -> &str {
    let stripped = text.trim().trim_start_matches(['@', '#', '!']);
    if stripped.is_empty() {
        "?"
    } else {
        stripped
    }
}

impl Avatar {
    pub fn new(size: i32, text: &str, path: &str, show: Option<&str>) -> Self {
        let avatar = adw::Avatar::new(size, Some(avatar_display_text(text)), true);
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&avatar));
        overlay.set_valign(gtk::Align::Start);

        let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        dot.add_css_class("presence-dot");
        dot.set_halign(gtk::Align::End);
        dot.set_valign(gtk::Align::End);
        dot.set_visible(false);
        overlay.add_overlay(&dot);

        let inst = Self {
            overlay,
            avatar,
            dot,
            state: Rc::new(RefCell::new(AvatarState {
                text: String::new(),
                path: String::new(),
                show: None,
            })),
        };
        inst.update(text, path, show);
        inst
    }

    pub fn widget(&self) -> &gtk::Overlay {
        &self.overlay
    }

    pub fn set_size(&self, size: i32) {
        self.avatar.set_size(size);
    }

    pub fn update(&self, text: &str, path: &str, show: Option<&str>) {
        let label = avatar_display_text(text);
        let (need_text, need_path, need_show) = {
            let mut st = self.state.borrow_mut();
            let nt = st.text != label;
            if nt {
                st.text = label.to_string();
            }
            let np = st.path != path;
            if np {
                st.path = path.to_string();
            }
            let show_owned = show.map(ToOwned::to_owned);
            let ns = st.show != show_owned;
            if ns {
                st.show = show_owned;
            }
            (nt, np, ns)
        };

        if need_text {
            self.avatar.set_text(Some(label));
        }

        if need_path {
            if path.is_empty() || path.contains("://") {
                self.avatar.set_custom_image(None::<&gdk::Paintable>);
            } else {
                let p = PathBuf::from(path);
                if let Some(tex) = cached_texture(&p, AVATAR_PIXELS) {
                    self.avatar.set_custom_image(Some(&tex));
                } else {
                    self.avatar.set_custom_image(None::<&gdk::Paintable>);
                    let avatar_weak = self.avatar.downgrade();
                    let state_rc = Rc::clone(&self.state);
                    let wanted = path.to_string();
                    texture_async(&p, AVATAR_PIXELS, move |loaded| {
                        if let Some(av) = avatar_weak.upgrade()
                            && state_rc.borrow().path == wanted
                        {
                            av.set_custom_image(loaded.as_ref().map(|t| t.upcast_ref::<gdk::Paintable>()));
                        }
                    });
                }
            }
        }

        if need_show {
            for cls in ["available", "chat", "away", "xa", "dnd", "offline"] {
                self.dot.remove_css_class(cls);
            }
            match show {
                None => self.dot.set_visible(false),
                Some(s) => {
                    self.dot.add_css_class(s);
                    self.dot.set_visible(s != "offline");
                }
            }
        }
    }
}

/// Modal image viewer dialog with zoom/fit, Copy, Open, and Save As actions.
pub fn open_lightbox(parent: Option<&impl IsA<gtk::Window>>, path: &Path) {
    let dialog = adw::Dialog::builder()
        .title(
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Image"),
        )
        .content_width(820)
        .content_height(640)
        .build();

    let tv = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();

    let save_btn = gtk::Button::from_icon_name("document-save-symbolic");
    save_btn.set_tooltip_text(Some("Save as…"));
    let open_btn = gtk::Button::from_icon_name("document-open-symbolic");
    open_btn.set_tooltip_text(Some("Open with default application"));
    header.pack_end(&save_btn);
    header.pack_end(&open_btn);
    tv.add_top_bar(&header);

    let picture = gtk::Picture::new();
    picture.set_can_shrink(true);
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_hexpand(true);
    picture.set_vexpand(true);

    let scroller = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(&picture)
        .build();
    tv.set_content(Some(&scroller));

    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&tv));
    dialog.set_child(Some(&toast_overlay));

    let pic_weak = picture.downgrade();
    texture_async(path, 0, move |tex| {
        if let Some(p) = pic_weak.upgrade() {
            p.set_paintable(tex.as_ref().map(|t| t.upcast_ref::<gdk::Paintable>()));
        }
    });

    let p_save = path.to_path_buf();
    let dlg_weak = dialog.downgrade();
    let toast_weak = toast_overlay.downgrade();
    save_btn.connect_clicked(move |_| {
        let name = p_save
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image")
            .to_string();
        let tw = toast_weak.clone();
        let win = dlg_weak
            .upgrade()
            .and_then(|d| d.root())
            .and_then(|r| r.downcast::<gtk::Window>().ok());
        save_file_dialog(win.as_ref(), &p_save, &name, move |err| {
            if let Some(t) = tw.upgrade() {
                t.add_toast(adw::Toast::new(&err));
            }
        });
    });

    let p_open = path.to_path_buf();
    let dlg_weak2 = dialog.downgrade();
    open_btn.connect_clicked(move |_| {
        let win = dlg_weak2
            .upgrade()
            .and_then(|d| d.root())
            .and_then(|r| r.downcast::<gtk::Window>().ok());
        open_file(win.as_ref(), &p_open);
    });

    let p_unmap = picture.downgrade();
    dialog.connect_closed(move |_| {
        if let Some(p) = p_unmap.upgrade() {
            p.set_paintable(None::<&gdk::Paintable>);
        }
    });

    if let Some(p) = parent {
        dialog.present(Some(p.upcast_ref::<gtk::Window>().upcast_ref::<gtk::Widget>()));
    } else {
        dialog.present(None::<&gtk::Widget>);
    }
}

/// Compact inline audio player widget using `pw-play` / `paplay` / `gst-play-1.0`.
#[derive(Clone)]
pub struct AudioPlayer {
    root: gtk::Box,
    child: Rc<RefCell<Option<Child>>>,
}

impl AudioPlayer {
    pub fn new(path: &Path, title: &str, duration_secs: Option<i32>) -> Self {
        Self::with_waveform(path, title, duration_secs, None)
    }

    pub fn with_waveform(
        path: &Path,
        title: &str,
        duration_secs: Option<i32>,
        waveform: Option<&[f64]>,
    ) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        root.add_css_class("attachment-card");

        let btn = gtk::ToggleButton::new();
        btn.set_icon_name("media-playback-start-symbolic");
        btn.add_css_class("circular");
        btn.set_valign(gtk::Align::Center);
        root.append(&btn);

        let info = gtk::Box::new(gtk::Orientation::Vertical, 4);
        info.set_hexpand(true);
        let name_lbl = gtk::Label::new(Some(title));
        name_lbl.set_xalign(0.0);
        name_lbl.set_ellipsize(pango::EllipsizeMode::End);
        info.append(&name_lbl);

        let total_secs = duration_secs.filter(|&s| s > 0).unwrap_or(0) as f64;
        let progress = Rc::new(Cell::new(0.0_f64));
        let start_offset_secs = Rc::new(Cell::new(0.0_f64));
        let play_started_at: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));

        let bars: Vec<f64> = if let Some(wf) = waveform.filter(|w| !w.is_empty()) {
            let target = 32;
            (0..target)
                .map(|i| {
                    let idx = i * wf.len() / target;
                    wf[idx.min(wf.len() - 1)].clamp(0.15, 1.0)
                })
                .collect()
        } else {
            // Deterministic pseudo-waveform bars when waveform metadata isn't provided
            let mut seed = title.bytes().fold(0x9E37_79B9_u32, |acc, b| {
                acc.wrapping_mul(31).wrapping_add(b as u32)
            });
            (0..32)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    0.22 + (((seed >> 16) % 78) as f64 / 100.0)
                })
                .collect()
        };

        let wave_area = gtk::DrawingArea::builder()
            .content_height(24)
            .hexpand(true)
            .build();
        {
            let bars_c = bars.clone();
            let prog_c = Rc::clone(&progress);
            wave_area.set_draw_func(move |area, cr, w, h| {
                let n = bars_c.len().max(1) as f64;
                let step = (w as f64) / n;
                let bar_w = (step * 0.62).max(2.0);
                let frac = prog_c.get().clamp(0.0, 1.0);
                let color_fg = area.color();
                for (idx, &amp) in bars_c.iter().enumerate() {
                    let x = idx as f64 * step + (step - bar_w) * 0.5;
                    let bh = (h as f64 * amp).max(3.0);
                    let y = ((h as f64) - bh) * 0.5;
                    let bar_pos = (idx as f64 + 0.5) / n;
                    if bar_pos <= frac {
                        cr.set_source_rgba(
                            color_fg.red() as f64,
                            color_fg.green() as f64,
                            color_fg.blue() as f64,
                            0.92,
                        );
                    } else {
                        cr.set_source_rgba(
                            color_fg.red() as f64,
                            color_fg.green() as f64,
                            color_fg.blue() as f64,
                            0.28,
                        );
                    }
                    cr.rectangle(x, y, bar_w, bh);
                    let _ = cr.fill();
                }
            });
        }
        info.append(&wave_area);

        let dur_lbl = gtk::Label::new(Some(&if total_secs > 0.0 {
            let s = total_secs as i32;
            format!("0:00 / {}:{:02}", s / 60, s % 60)
        } else {
            "Audio".to_string()
        }));
        dur_lbl.set_xalign(0.0);
        dur_lbl.add_css_class("dim-label");
        dur_lbl.add_css_class("caption");
        info.append(&dur_lbl);
        root.append(&info);

        let child_rc: Rc<RefCell<Option<Child>>> = Rc::new(RefCell::new(None));
        let child_for_toggle = Rc::clone(&child_rc);
        let path_owned = path.to_path_buf();
        let timer_id: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let timer_clone = Rc::clone(&timer_id);

        // Waveform click-to-scrub
        {
            let click = gtk::GestureClick::new();
            let wave_w = wave_area.downgrade();
            let prog_c = Rc::clone(&progress);
            let off_c = Rc::clone(&start_offset_secs);
            let started_c = Rc::clone(&play_started_at);
            let dur_w = dur_lbl.downgrade();
            let btn_w = btn.downgrade();
            let path_c = path_owned.clone();
            let child_c = Rc::clone(&child_rc);
            click.connect_pressed(move |_, _, x, _| {
                let Some(wave) = wave_w.upgrade() else {
                    return;
                };
                let w = wave.width().max(1) as f64;
                let frac = (x / w).clamp(0.0, 1.0);
                prog_c.set(frac);
                let seek_secs = if total_secs > 0.0 {
                    frac * total_secs
                } else {
                    0.0
                };
                off_c.set(seek_secs);
                *started_c.borrow_mut() = Some(Instant::now());
                wave.queue_draw();
                if let Some(dl) = dur_w.upgrade() && total_secs > 0.0 {
                    let cur = seek_secs as i32;
                    let tot = total_secs as i32;
                    dl.set_text(&format!("{}:{:02} / {}:{:02}", cur / 60, cur % 60, tot / 60, tot % 60));
                }
                if let Some(b) = btn_w.upgrade() && b.is_active() {
                    if let Some(mut ch) = child_c.borrow_mut().take() {
                        let _ = ch.kill();
                        let _ = ch.wait();
                    }
                    if let Some(ch) = spawn_audio_player_at(&path_c, seek_secs) {
                        *child_c.borrow_mut() = Some(ch);
                    }
                }
            });
            wave_area.add_controller(click);
        }

        let prog_t = Rc::clone(&progress);
        let off_t = Rc::clone(&start_offset_secs);
        let started_t = Rc::clone(&play_started_at);
        let wave_t = wave_area.downgrade();
        let dur_t = dur_lbl.downgrade();
        btn.connect_toggled(move |b| {
            if b.is_active() {
                b.set_icon_name("media-playback-stop-symbolic");
                let seek = off_t.get();
                if let Some(c) = spawn_audio_player_at(&path_owned, seek) {
                    *child_for_toggle.borrow_mut() = Some(c);
                    *started_t.borrow_mut() = Some(Instant::now());
                    let b_weak = b.downgrade();
                    let c_ref = Rc::clone(&child_for_toggle);
                    let t_ref = Rc::clone(&timer_clone);
                    let prog_u = Rc::clone(&prog_t);
                    let off_u = Rc::clone(&off_t);
                    let started_u = Rc::clone(&started_t);
                    let wave_u = wave_t.clone();
                    let dur_u = dur_t.clone();
                    let id = glib::timeout_add_local(Duration::from_millis(120), move || {
                        let mut guard = c_ref.borrow_mut();
                        let finished = match guard.as_mut() {
                            Some(ch) => matches!(ch.try_wait(), Ok(Some(_)) | Err(_)),
                            None => true,
                        };
                        if finished {
                            *guard = None;
                            *t_ref.borrow_mut() = None;
                            *started_u.borrow_mut() = None;
                            off_u.set(0.0);
                            prog_u.set(0.0);
                            if let Some(w) = wave_u.upgrade() {
                                w.queue_draw();
                            }
                            if let Some(dl) = dur_u.upgrade() && total_secs > 0.0 {
                                let tot = total_secs as i32;
                                dl.set_text(&format!("0:00 / {}:{:02}", tot / 60, tot % 60));
                            }
                            if let Some(btn) = b_weak.upgrade() {
                                btn.set_active(false);
                            }
                            glib::ControlFlow::Break
                        } else {
                            if total_secs > 0.0
                                && let Some(st) = *started_u.borrow()
                            {
                                let cur = (off_u.get() + st.elapsed().as_secs_f64()).min(total_secs);
                                prog_u.set((cur / total_secs).clamp(0.0, 1.0));
                                if let Some(w) = wave_u.upgrade() {
                                    w.queue_draw();
                                }
                                if let Some(dl) = dur_u.upgrade() {
                                    let cs = cur as i32;
                                    let ts = total_secs as i32;
                                    dl.set_text(&format!("{}:{:02} / {}:{:02}", cs / 60, cs % 60, ts / 60, ts % 60));
                                }
                            }
                            glib::ControlFlow::Continue
                        }
                    });
                    *timer_clone.borrow_mut() = Some(id);
                } else {
                    b.set_active(false);
                }
            } else {
                b.set_icon_name("media-playback-start-symbolic");
                if let Some(id) = timer_clone.borrow_mut().take() {
                    remove_source(id);
                }
                if let Some(mut ch) = child_for_toggle.borrow_mut().take() {
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
                *started_t.borrow_mut() = None;
            }
        });

        let child_drop = Rc::clone(&child_rc);
        let timer_drop = Rc::clone(&timer_id);
        root.connect_destroy(move |_| {
            if let Some(id) = timer_drop.borrow_mut().take() {
                remove_source(id);
            }
            if let Some(mut ch) = child_drop.borrow_mut().take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        });

        Self {
            root,
            child: child_rc,
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn stop(&self) {
        if let Some(mut ch) = self.child.borrow_mut().take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }
}

fn spawn_audio_player_at(path: &Path, start_secs: f64) -> Option<Child> {
    if start_secs > 0.5 {
        let ss = format!("{start_secs:.2}");
        if let Ok(ch) = Command::new("ffplay")
            .args(["-nodisp", "-autoexit", "-loglevel", "quiet", "-ss", &ss])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            return Some(ch);
        }
    }
    spawn_audio_player(path)
}

fn spawn_audio_player(path: &Path) -> Option<Child> {
    let candidates: &[(&str, &[&str])] = &[
        ("pw-play", &[]),
        ("paplay", &[]),
        ("gst-play-1.0", &["--no-interactive", "-q"]),
        ("ffplay", &["-nodisp", "-autoexit", "-loglevel", "quiet"]),
        ("ogg123", &["-q"]),
    ];
    for (bin, args) in candidates {
        let mut cmd = Command::new(bin);
        cmd.args(*args)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(ch) = cmd.spawn() {
            return Some(ch);
        }
    }
    None
}

/// Simple voice message recorder spawning `pw-record`, `parecord`, `arecord`, or `ffmpeg`.
pub struct VoiceRecorder {
    child: Option<Child>,
    out_path: PathBuf,
    started_at: Instant,
}

impl VoiceRecorder {
    pub fn start() -> Option<Self> {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let dir = std::env::temp_dir();
        let ogg_path = dir.join(format!("ward-voice-{ts}.ogg"));
        if let Ok(ch) = Command::new("pw-record")
            .arg(&ogg_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            return Some(Self {
                child: Some(ch),
                out_path: ogg_path,
                started_at: Instant::now(),
            });
        }
        let wav_path = dir.join(format!("ward-voice-{ts}.wav"));
        for (bin, args) in [
            ("parecord", vec!["--file-format=wav"]),
            ("arecord", vec!["-f", "cd"]),
        ] {
            if let Ok(ch) = Command::new(bin)
                .args(&args)
                .arg(&wav_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                return Some(Self {
                    child: Some(ch),
                    out_path: wav_path,
                    started_at: Instant::now(),
                });
            }
        }
        None
    }

    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    pub fn stop_and_save(mut self) -> Option<(PathBuf, i32)> {
        let secs = self.started_at.elapsed().as_secs().max(1) as i32;
        if let Some(mut ch) = self.child.take() {
            #[cfg(unix)]
            {
                let pid = ch.id().to_string();
                let _ = Command::new("kill")
                    .args(["-INT", &pid])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = ch.wait();
        }
        if self.out_path.exists()
            && std::fs::metadata(&self.out_path)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
            Some((self.out_path, secs))
        } else {
            let _ = std::fs::remove_file(&self.out_path);
            None
        }
    }

    pub fn cancel(mut self) {
        if let Some(mut ch) = self.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        let _ = std::fs::remove_file(&self.out_path);
    }
}

/// Decode a BlurHash string into a `gdk::Texture` placeholder.
pub fn decode_blurhash_texture(blurhash: &str, width: u32, height: u32) -> Option<gdk::Texture> {
    let w = width.clamp(8, 64);
    let h = height.clamp(8, 64);
    let rgba = ward_matrix::blurhash::decode_blurhash(blurhash, w, h, 1.0).ok()?;
    let bytes = glib::Bytes::from_owned(rgba);
    let tex = gdk::MemoryTexture::new(
        w as i32,
        h as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        (w * 4) as usize,
    );
    Some(tex.upcast())
}

/// Reusable attachment file card with progress bar and open/save/download actions.
#[derive(Clone)]
pub struct FileCard {
    root: gtk::Box,
    progress: gtk::ProgressBar,
    status_label: gtk::Label,
}

impl FileCard {
    pub fn new(name: &str, size_bytes: Option<i64>, mime: &str) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.add_css_class("attachment-card");

        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let icon_name = if mime.starts_with("audio/") {
            "audio-x-generic-symbolic"
        } else if mime.starts_with("video/") {
            "video-x-generic-symbolic"
        } else if mime.starts_with("image/") {
            "image-x-generic-symbolic"
        } else {
            "text-x-generic-symbolic"
        };
        top.append(&gtk::Image::from_icon_name(icon_name));

        let text_col = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text_col.set_hexpand(true);
        let name_lbl = gtk::Label::new(Some(if name.is_empty() { "Attachment" } else { name }));
        name_lbl.set_xalign(0.0);
        name_lbl.set_ellipsize(pango::EllipsizeMode::Middle);
        text_col.append(&name_lbl);

        let sub = match size_bytes {
            Some(s) if s > 0 => format!("{} · {}", human_size(s as u64), mime),
            _ => mime.to_string(),
        };
        let status_label = gtk::Label::new(Some(&sub));
        status_label.set_xalign(0.0);
        status_label.add_css_class("dim-label");
        status_label.add_css_class("caption");
        text_col.append(&status_label);

        top.append(&text_col);
        root.append(&top);

        let progress = gtk::ProgressBar::new();
        progress.set_visible(false);
        root.append(&progress);

        Self {
            root,
            progress,
            status_label,
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn set_progress(&self, fraction: Option<f64>) {
        match fraction {
            Some(f) => {
                self.progress.set_visible(true);
                self.progress.set_fraction(f.clamp(0.0, 1.0));
            }
            None => self.progress.set_visible(false),
        }
    }

    pub fn set_status_text(&self, text: &str) {
        self.status_label.set_text(text);
    }

    pub fn add_action_button(&self, btn: &impl IsA<gtk::Widget>) {
        if let Some(first) = self.root.first_child()
            && let Ok(top) = first.downcast::<gtk::Box>()
        {
            top.append(btn);
        }
    }
}

// ----------------------------------------------------------------------------- time & presence

pub fn clock(ms: i64, settings: &Settings, seconds: Option<bool>) -> String {
    let Some(dt) = Local.timestamp_millis_opt(ms).single() else {
        return String::new();
    };
    let fmt = settings.get_str("appearance.time_format");
    let secs = seconds.unwrap_or_else(|| settings.get_bool("appearance.time_seconds"));
    if fmt == "12" {
        let s = dt
            .format(if secs { "%I:%M:%S %p" } else { "%I:%M %p" })
            .to_string();
        s.trim_start_matches('0').to_string()
    } else {
        dt.format(if secs { "%H:%M:%S" } else { "%H:%M" })
            .to_string()
    }
}

pub fn day_label(ms: i64) -> String {
    let Some(dt) = Local.timestamp_millis_opt(ms).single() else {
        return String::new();
    };
    let d: NaiveDate = dt.date_naive();
    let today = Local::now().date_naive();
    if d == today {
        return "Today".to_string();
    }
    if today.pred_opt() == Some(d) {
        return "Yesterday".to_string();
    }
    let diff = (today - d).num_days();
    if (0..7).contains(&diff) {
        return dt.format("%A").to_string();
    }
    if d.year() == today.year() {
        dt.format("%B %-d").to_string()
    } else {
        dt.format("%B %-d, %Y").to_string()
    }
}

pub fn short_time(ms: i64, settings: &Settings) -> String {
    if ms <= 0 {
        return String::new();
    }
    let Some(dt) = Local.timestamp_millis_opt(ms).single() else {
        return String::new();
    };
    let today = Local::now().date_naive();
    let d = dt.date_naive();
    if d == today {
        return clock(ms, settings, Some(false));
    }
    let diff = (today - d).num_days();
    if (0..7).contains(&diff) {
        return dt.format("%a").to_string();
    }
    dt.format("%Y-%m-%d").to_string()
}

pub fn same_day(a: i64, b: i64) -> bool {
    match (
        Local.timestamp_millis_opt(a).single(),
        Local.timestamp_millis_opt(b).single(),
    ) {
        (Some(da), Some(db)) => da.date_naive() == db.date_naive(),
        _ => false,
    }
}

pub fn relative_seen(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    let now = Local::now().timestamp_millis();
    let delta_secs = ((now - ms).max(0)) / 1000;
    if delta_secs < 120 {
        "just now".to_string()
    } else if delta_secs < 3600 {
        format!("{} minutes ago", delta_secs / 60)
    } else if delta_secs < 86400 {
        format!("{} hours ago", delta_secs / 3600)
    } else if let Some(dt) = Local.timestamp_millis_opt(ms).single() {
        dt.format("%Y-%m-%d").to_string()
    } else {
        String::new()
    }
}

pub fn presence_text(show: &str, status: &str) -> String {
    let base = match show {
        "available" | "chat" | "" => "Available",
        "away" => "Away",
        "xa" => "Away for a while",
        "dnd" => "Busy",
        "offline" => "Offline",
        _ => "Available",
    };
    if status.is_empty() {
        base.to_string()
    } else {
        format!("{base} — {status}")
    }
}

pub fn human_size(n: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut val = n as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{n} B")
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

// ----------------------------------------------------------------------------- trust & QR

pub fn trust_meta(trust: &str) -> (&'static str, &'static str, &'static str) {
    match trust.to_ascii_lowercase().as_str() {
        "verified" => ("ward-shield-verified-symbolic", "trust-verified", "Verified"),
        "trusted" | "blind" => ("ward-shield-symbolic", "trust-trusted", "Trusted"),
        "distrusted" => ("ward-shield-off-symbolic", "trust-distrusted", "Distrusted"),
        "inactive" => ("ward-shield-symbolic", "trust-inactive", "Inactive"),
        _ => ("ward-shield-warning-symbolic", "trust-undecided", "New device"),
    }
}

pub fn trust_badge(trust: &str) -> gtk::Box {
    let (icon, css, label) = trust_meta(trust);
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    b.add_css_class(css);
    b.append(&gtk::Image::from_icon_name(icon));
    b.append(&gtk::Label::new(Some(label)));
    b.set_tooltip_text(Some(label));
    b
}

pub fn fingerprint_widget(fp: &str, group_size: usize) -> gtk::FlowBox {
    let flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(4)
        .min_children_per_line(2)
        .column_spacing(8)
        .row_spacing(2)
        .homogeneous(true)
        .build();
    let dark = crate::style::is_dark();
    let step = group_size.max(1);
    let chars: Vec<char> = fp.chars().collect();
    for chunk in chars.chunks(step) {
        let g: String = chunk.iter().collect();
        let lbl = gtk::Label::new(None);
        lbl.add_css_class("fingerprint-group");
        lbl.set_selectable(true);
        let hex = colors::hex_color(&g, dark);
        lbl.set_markup(&format!(
            "<span foreground='{hex}'>{}</span>",
            escape(&g)
        ));
        flow.append(&lbl);
    }
    flow
}

pub fn qr_texture(text: &str, scale: u32) -> Option<gdk::Texture> {
    let matrix = ward_core::qr::qr_matrix(text).ok()?;
    let border: usize = 4;
    let sc = scale.max(1) as usize;
    let n = matrix.len() + border * 2;
    let size = n * sc;
    let mut rgb = Vec::with_capacity(size * size * 3);
    for y in 0..n {
        let mut line = Vec::with_capacity(size * 3);
        for x in 0..n {
            let dark = y >= border
                && x >= border
                && y - border < matrix.len()
                && x - border < matrix.len()
                && matrix[y - border][x - border];
            let px = if dark { [0u8, 0, 0] } else { [255u8, 255, 255] };
            for _ in 0..sc {
                line.extend_from_slice(&px);
            }
        }
        for _ in 0..sc {
            rgb.extend_from_slice(&line);
        }
    }
    let bytes = glib::Bytes::from_owned(rgb);
    Some(
        gdk::MemoryTexture::new(
            size as i32,
            size as i32,
            gdk::MemoryFormat::R8g8b8,
            &bytes,
            size * 3,
        )
        .upcast::<gdk::Texture>(),
    )
}

// ----------------------------------------------------------------------------- misc helpers

pub fn escape(text: &str) -> String {
    glib::markup_escape_text(text).to_string()
}

pub fn copy_text(widget: &impl IsA<gtk::Widget>, ctx: Option<&AppContext>, text: &str, toast: Option<&str>) {
    widget.clipboard().set_text(text);
    let msg = toast.unwrap_or("Copied");
    if let Some(c) = ctx {
        c.toast(msg);
    }
}

pub fn open_uri(parent: Option<&impl IsA<gtk::Window>>, uri: &str) {
    let launcher = gtk::UriLauncher::new(uri);
    launcher.launch(parent.map(|w| w.upcast_ref::<gtk::Window>()), None::<&gio::Cancellable>, |_| {});
}

fn launch_with_default(path: &Path) -> bool {
    let (mut content_type, uncertain) = gio::content_type_guess(Some(path), None);
    if uncertain
        && let Ok(mut f) = std::fs::File::open(path)
    {
        use std::io::Read;
        let mut buf = [0u8; 4096];
        if let Ok(n) = f.read(&mut buf)
            && n > 0
        {
            let (sniffed, _) = gio::content_type_guess(Some(path), Some(&buf[..n]));
            content_type = sniffed;
        }
    }
    let Some(app) = gio::AppInfo::default_for_type(&content_type, false) else {
        return false;
    };
    let ctx = gdk::Display::default().map(|d| d.app_launch_context());
    let file = gio::File::for_path(path);
    if app.supports_uris() {
        let uri = file.uri();
        if app.launch_uris(&[uri.as_str()], ctx.as_ref()).is_ok() {
            return true;
        }
    }
    if app.supports_files() && app.launch(&[file], ctx.as_ref()).is_ok() {
        return true;
    }
    false
}

pub fn open_file(parent: Option<&impl IsA<gtk::Window>>, path: &Path) {
    // Launch directly with the desktop's default app for this content type
    // (matching Python Ward's `widgets._launch_with_default`) so GTK's
    // OpenURI portal doesn't pop up an "Open With" chooser every time.
    if launch_with_default(path) {
        return;
    }
    let file = gio::File::for_path(path);
    let launcher = gtk::FileLauncher::new(Some(&file));
    launcher.set_always_ask(false);
    launcher.launch(
        parent.map(|w| w.upcast_ref::<gtk::Window>()),
        None::<&gio::Cancellable>,
        |_| {},
    );
}

pub fn save_file_dialog(
    parent: Option<&impl IsA<gtk::Window>>,
    source: &Path,
    initial_name: &str,
    on_err: impl FnOnce(String) + 'static,
) {
    let dialog = gtk::FileDialog::builder()
        .initial_name(initial_name)
        .build();
    let src = source.to_path_buf();
    dialog.save(
        parent.map(|w| w.upcast_ref::<gtk::Window>()),
        None::<&gio::Cancellable>,
        move |res| {
            if let Ok(file) = res
                && let Some(dest) = file.path()
                && let Err(e) = std::fs::copy(&src, &dest)
            {
                on_err(e.to_string());
            }
        },
    );
}

pub fn alert(
    parent: Option<&impl IsA<gtk::Widget>>,
    heading: &str,
    body: &str,
    responses: &[(&str, &str, adw::ResponseAppearance)],
    extra: Option<&impl IsA<gtk::Widget>>,
    on_response: impl FnOnce(String) + 'static,
) {
    let d = adw::AlertDialog::new(Some(heading), Some(body));
    let mut default_id: Option<&str> = None;
    let mut close_id: Option<&str> = None;
    for (id, label, app) in responses {
        d.add_response(id, label);
        if *app != adw::ResponseAppearance::Default {
            d.set_response_appearance(id, *app);
        }
        if *app == adw::ResponseAppearance::Suggested && default_id.is_none() {
            default_id = Some(id);
        }
        if matches!(*id, "cancel" | "close") && close_id.is_none() {
            close_id = Some(id);
        }
    }
    if let Some(cid) = close_id {
        d.set_close_response(cid);
    }
    if let Some(did) = default_id {
        d.set_default_response(Some(did));
    } else if responses.len() == 1 {
        d.set_default_response(Some(responses[0].0));
    }
    if let Some(w) = extra {
        d.set_extra_child(Some(w));
    }
    let cb = Rc::new(RefCell::new(Some(on_response)));
    d.choose(
        parent.map(|w| w.upcast_ref::<gtk::Widget>()),
        None::<&gio::Cancellable>,
        move |resp| {
            let f = cb.borrow_mut().take();
            if let Some(f) = f {
                f(resp.to_string());
            }
        },
    );
}

pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)?;
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)
    }
}

pub fn clear_box(b: &gtk::Box) {
    while let Some(ch) = b.first_child() {
        b.remove(&ch);
    }
}

pub fn clear_listbox(lb: &gtk::ListBox) {
    while let Some(ch) = lb.first_child() {
        lb.remove(&ch);
    }
}

pub fn wrap_label(text: &str, css: &[&str], xalign: f32) -> gtk::Label {
    let lbl = gtk::Label::new(Some(text));
    lbl.set_xalign(xalign);
    lbl.set_wrap(true);
    lbl.set_wrap_mode(pango::WrapMode::WordChar);
    for c in css {
        lbl.add_css_class(c);
    }
    lbl
}

/// Safely remove a GLib `SourceId` without panicking if the source has already fired.
pub fn remove_source(id: glib::SourceId) {
    if glib::MainContext::default().find_source_by_id(&id).is_some() {
        id.remove();
    }
}
