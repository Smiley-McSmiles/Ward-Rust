//! StatusNotifierItem + com.canonical.dbusmenu tray icon over pure-Rust D-Bus (`zbus`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use gtk4::{gdk_pixbuf, gio, glib};
use tokio::sync::mpsc;
use ward_core::{APP_ID, APP_NAME};
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::{ObjectPath, OwnedVariant as OwnedValue, Variant as Value};

#[derive(Debug, Clone)]
pub enum TrayAction {
    ToggleWindow,
    ShowWindow,
    ShowPreferences,
    SetStatus(String),
    ToggleMuteSounds,
    Quit,
}

#[derive(Debug, Clone, Default)]
struct TraySnapshot {
    state: String,
    show: String,
    unread: i64,
    common_show: String,
    sounds_muted: bool,
    icon_theme_path: String,
    revision: u32,
}

struct SharedState {
    snap: RwLock<TraySnapshot>,
    tx: mpsc::UnboundedSender<TrayAction>,
    pixmap_cache: RwLock<HashMap<String, Vec<(i32, i32, Vec<u8>)>>>,
}

impl SharedState {
    fn icon_name(&self, attention: bool) -> String {
        let s = self.snap.read().unwrap();
        if s.state == "offline" {
            return format!("{APP_ID}-offline");
        }
        if s.state == "connecting" {
            return format!("{APP_ID}-connecting");
        }
        let show = match s.show.as_str() {
            "away" | "dnd" | "xa" | "offline" => s.show.as_str(),
            _ => "available",
        };
        let base = if show == "available" {
            APP_ID.to_string()
        } else {
            format!("{APP_ID}-{show}")
        };
        if (attention || s.unread > 0) && show != "offline" {
            format!("{base}-unread")
        } else {
            base
        }
    }

    fn pixmaps_for(&self, name: &str) -> Vec<(i32, i32, Vec<u8>)> {
        if let Some(cached) = self.pixmap_cache.read().unwrap().get(name) {
            return cached.clone();
        }
        let theme_dir = self.snap.read().unwrap().icon_theme_path.clone();
        let mut candidates = Vec::new();
        if !theme_dir.is_empty() {
            candidates.push(
                PathBuf::from(&theme_dir)
                    .join("hicolor/scalable/apps")
                    .join(format!("{name}.svg")),
            );
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(
                dir.join("../../data/icons/hicolor/scalable/apps")
                    .join(format!("{name}.svg")),
            );
            candidates.push(
                dir.join("../share/icons/hicolor/scalable/apps")
                    .join(format!("{name}.svg")),
            );
        }
        if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
            candidates.push(
                PathBuf::from(manifest)
                    .join("../../data/icons/hicolor/scalable/apps")
                    .join(format!("{name}.svg")),
            );
        }

        let mut out = Vec::new();
        let disk_svg = candidates.into_iter().find(|p| p.is_file());
        let embedded = embedded_tray_svg(name);

        for size in [22, 32, 48, 64] {
            let pb = if let Some(ref path) = disk_svg {
                gdk_pixbuf::Pixbuf::from_file_at_size(path, size, size).ok()
            } else {
                None
            }
            .or_else(|| {
                let bytes = embedded?;
                let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_static(bytes));
                gdk_pixbuf::Pixbuf::from_stream_at_scale(
                    &stream,
                    size,
                    size,
                    true,
                    None::<&gio::Cancellable>,
                )
                .ok()
            });

            let Some(mut pb) = pb else {
                continue;
            };
            if !pb.has_alpha() {
                if let Ok(alpha_pb) = pb.add_alpha(false, 0, 0, 0) {
                    pb = alpha_pb;
                } else {
                    continue;
                }
            }
            let w = pb.width();
            let h = pb.height();
            let stride = pb.rowstride() as usize;
            let raw = pb.read_pixel_bytes();
            let pixels = raw.as_ref();
            let mut argb = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for y in 0..(h as usize) {
                let row_start = y * stride;
                let row_end = row_start + (w as usize) * 4;
                if row_end > pixels.len() {
                    break;
                }
                for px in pixels[row_start..row_end].chunks_exact(4) {
                    // StatusNotifierItem expects network byte order (big-endian ARGB32).
                    argb.push(px[3]);
                    argb.push(px[0]);
                    argb.push(px[1]);
                    argb.push(px[2]);
                }
            }
            if argb.len() == (w as usize) * (h as usize) * 4 {
                out.push((w, h, argb));
            }
        }

        tracing::debug!(
            icon = %name,
            sizes = out.len(),
            from_disk = disk_svg.is_some(),
            "rendered tray icon ARGB32 pixmaps"
        );
        self.pixmap_cache
            .write()
            .unwrap()
            .insert(name.to_string(), out.clone());
        out
    }
}

fn embedded_tray_svg(name: &str) -> Option<&'static [u8]> {
    let suffix = name.strip_prefix(APP_ID)?;
    match suffix {
        "" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward.svg"
        )),
        "-unread" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward-unread.svg"
        )),
        "-offline" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward-offline.svg"
        )),
        "-connecting" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward-connecting.svg"
        )),
        "-away" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward-away.svg"
        )),
        "-away-unread" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward-away-unread.svg"
        )),
        "-dnd" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward-dnd.svg"
        )),
        "-dnd-unread" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward-dnd-unread.svg"
        )),
        "-xa" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward-xa.svg"
        )),
        "-xa-unread" => Some(include_bytes!(
            "../../../data/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward-xa-unread.svg"
        )),
        _ => None,
    }
}

struct StatusNotifierItem {
    shared: Arc<SharedState>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    #[zbus(property)]
    async fn category(&self) -> &str {
        "Communications"
    }

    #[zbus(property)]
    async fn id(&self) -> &str {
        APP_ID
    }

    #[zbus(property)]
    async fn title(&self) -> &str {
        APP_NAME
    }

    #[zbus(property)]
    async fn status(&self) -> &str {
        if self.shared.snap.read().unwrap().unread > 0 {
            "NeedsAttention"
        } else {
            "Active"
        }
    }

    #[zbus(property)]
    async fn icon_name(&self) -> String {
        self.shared.icon_name(false)
    }

    #[zbus(property)]
    async fn attention_icon_name(&self) -> String {
        self.shared.icon_name(true)
    }

    #[zbus(property)]
    async fn icon_theme_path(&self) -> String {
        self.shared.snap.read().unwrap().icon_theme_path.clone()
    }

    #[zbus(property)]
    async fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    async fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str_unchecked("/MenuBar")
    }

    #[zbus(property)]
    async fn overlay_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    async fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property)]
    async fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let name = self.shared.icon_name(false);
        self.shared.pixmaps_for(&name)
    }

    #[zbus(property)]
    async fn attention_icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let name = self.shared.icon_name(true);
        self.shared.pixmaps_for(&name)
    }

    #[zbus(property)]
    async fn tool_tip(&self) -> (String, Vec<(i32, i32, Vec<u8>)>, String, String) {
        let s = self.shared.snap.read().unwrap().clone();
        let state_label = match s.state.as_str() {
            "online" => match s.show.as_str() {
                "away" => "Away",
                "dnd" => "Busy",
                "xa" => "Away for a while",
                "offline" => "Offline",
                _ => "Connected",
            },
            "connecting" => "Connecting…",
            _ => "Offline",
        };
        let tip = if s.unread > 0 {
            format!("{state_label} · {} unread", s.unread)
        } else {
            state_label.to_string()
        };
        (
            self.shared.icon_name(false),
            Vec::new(),
            APP_NAME.to_string(),
            tip,
        )
    }

    async fn activate(&self, _x: i32, _y: i32) {
        let _ = self.shared.tx.send(TrayAction::ToggleWindow);
    }

    async fn secondary_activate(&self, _x: i32, _y: i32) {
        let _ = self.shared.tx.send(TrayAction::ToggleWindow);
    }

    async fn context_menu(&self, _x: i32, _y: i32) {}

    async fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_attention_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

const ID_SHOW: i32 = 1;
const ID_SEP1: i32 = 2;
const ID_QUIT: i32 = 3;
const ID_PREFS: i32 = 4;
const ID_STATUS: i32 = 5;
const ID_MUTE: i32 = 6;
const ID_SEP2: i32 = 7;

const STATUSES: &[(&str, &str)] = &[
    ("available", "Available"),
    ("away", "Away"),
    ("dnd", "Busy"),
    ("xa", "Away for a while"),
    ("offline", "Offline"),
];

type MenuItemTuple = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

struct DbusMenu {
    shared: Arc<SharedState>,
}

fn owned_str(s: &str) -> OwnedValue {
    OwnedValue::try_from(Value::from(s)).unwrap()
}

fn owned_i32(v: i32) -> OwnedValue {
    OwnedValue::try_from(Value::from(v)).unwrap()
}

fn make_item(id: i32, props: Vec<(&str, OwnedValue)>, children: Vec<OwnedValue>) -> MenuItemTuple {
    let mut map = HashMap::new();
    for (k, v) in props {
        map.insert(k.to_string(), v);
    }
    (id, map, children)
}

fn item_to_owned_value(item: MenuItemTuple) -> OwnedValue {
    OwnedValue::try_from(Value::from(item)).unwrap()
}

impl DbusMenu {
    fn build_tree(&self) -> Vec<MenuItemTuple> {
        let s = self.shared.snap.read().unwrap().clone();
        let status_children: Vec<OwnedValue> = STATUSES
            .iter()
            .enumerate()
            .map(|(i, (code, label))| {
                let checked = if *code == s.common_show { 1 } else { 0 };
                item_to_owned_value(make_item(
                    10 + i as i32,
                    vec![
                        ("label", owned_str(label)),
                        ("toggle-type", owned_str("radio")),
                        ("toggle-state", owned_i32(checked)),
                    ],
                    Vec::new(),
                ))
            })
            .collect();

        vec![
            make_item(ID_SHOW, vec![("label", owned_str("Show Ward"))], Vec::new()),
            make_item(ID_SEP1, vec![("type", owned_str("separator"))], Vec::new()),
            make_item(
                ID_STATUS,
                vec![
                    ("label", owned_str("Status")),
                    ("children-display", owned_str("submenu")),
                ],
                status_children,
            ),
            make_item(
                ID_MUTE,
                vec![
                    ("label", owned_str("Mute sounds")),
                    ("toggle-type", owned_str("checkmark")),
                    ("toggle-state", owned_i32(if s.sounds_muted { 1 } else { 0 })),
                ],
                Vec::new(),
            ),
            make_item(ID_SEP2, vec![("type", owned_str("separator"))], Vec::new()),
            make_item(ID_PREFS, vec![("label", owned_str("Preferences"))], Vec::new()),
            make_item(ID_QUIT, vec![("label", owned_str("Quit"))], Vec::new()),
        ]
    }

    fn handle_click(&self, id: i32) {
        let action = match id {
            ID_SHOW => Some(TrayAction::ShowWindow),
            ID_PREFS => Some(TrayAction::ShowPreferences),
            ID_QUIT => Some(TrayAction::Quit),
            ID_MUTE => Some(TrayAction::ToggleMuteSounds),
            10..=14 => Some(TrayAction::SetStatus(STATUSES[(id - 10) as usize].0.to_string())),
            _ => None,
        };
        if let Some(a) = action {
            let _ = self.shared.tx.send(a);
        }
    }
}

#[interface(name = "com.canonical.dbusmenu")]
impl DbusMenu {
    #[zbus(property)]
    async fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    async fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property)]
    async fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    async fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    async fn get_layout(
        &self,
        _parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, MenuItemTuple) {
        let rev = self.shared.snap.read().unwrap().revision;
        let children: Vec<OwnedValue> = self
            .build_tree()
            .into_iter()
            .map(item_to_owned_value)
            .collect();
        let root = make_item(0, vec![("children-display", owned_str("submenu"))], children);
        (rev, root)
    }

    async fn get_group_properties(
        &self,
        ids: Vec<i32>,
        _property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let tree = self.build_tree();
        let mut out = Vec::new();
        for (id, props, _) in tree {
            if ids.is_empty() || ids.contains(&id) {
                out.push((id, props));
            }
        }
        out
    }

    async fn get_property(&self, _id: i32, _name: &str) -> OwnedValue {
        owned_str("")
    }

    async fn event(&self, id: i32, event_id: &str, _data: Value<'_>, _timestamp: u32) {
        if event_id == "clicked" {
            self.handle_click(id);
        }
    }

    async fn event_group(&self, events: Vec<(i32, String, Value<'_>, u32)>) -> Vec<i32> {
        for (id, ev, _, _) in events {
            if ev == "clicked" {
                self.handle_click(id);
            }
        }
        Vec::new()
    }

    async fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    async fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(signal)]
    async fn layout_updated(emitter: &SignalEmitter<'_>, revision: u32, parent: i32) -> zbus::Result<()>;
}

/// Handle to the running StatusNotifierItem D-Bus service.
pub struct TrayHandle {
    shared: Arc<SharedState>,
    conn: Option<zbus::Connection>,
    rt: tokio::runtime::Handle,
    bus_name: String,
}

impl TrayHandle {
    /// Start the StatusNotifierItem tray icon if `setting` wants it (`"always"` or `"auto"` when watcher exists).
    pub fn start(
        rt: &tokio::runtime::Handle,
        setting: &str,
        icon_theme_path: PathBuf,
        on_action: impl FnMut(TrayAction) + 'static,
    ) -> Option<Self> {
        if setting == "never" {
            return None;
        }
        let want_auto = setting != "always";
        let (tx, mut rx) = mpsc::unbounded_channel();

        let shared = Arc::new(SharedState {
            snap: RwLock::new(TraySnapshot {
                state: "offline".to_string(),
                show: "available".to_string(),
                unread: 0,
                common_show: String::new(),
                sounds_muted: false,
                icon_theme_path: icon_theme_path.to_string_lossy().into_owned(),
                revision: 1,
            }),
            tx,
            pixmap_cache: RwLock::new(HashMap::new()),
        });

        let bus_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
        let shared_bg = Arc::clone(&shared);
        let bus_name_bg = bus_name.clone();

        let conn_res = rt.block_on(async move {
            let conn = zbus::Connection::session().await?;
            if want_auto {
                let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
                let has_watcher = dbus
                    .name_has_owner("org.kde.StatusNotifierWatcher".try_into().unwrap())
                    .await
                    .unwrap_or(false);
                if !has_watcher {
                    return Err(zbus::Error::Failure("no StatusNotifierWatcher".into()));
                }
            }
            conn.object_server()
                .at(
                    "/StatusNotifierItem",
                    StatusNotifierItem {
                        shared: Arc::clone(&shared_bg),
                    },
                )
                .await?;
            conn.object_server()
                .at("/MenuBar", DbusMenu { shared: shared_bg })
                .await?;
            conn.request_name(bus_name_bg.as_str()).await?;
            let watcher = zbus::Proxy::new(
                &conn,
                "org.kde.StatusNotifierWatcher",
                "/StatusNotifierWatcher",
                "org.kde.StatusNotifierWatcher",
            )
            .await?;
            let _ = watcher
                .call::<_, _, ()>("RegisterStatusNotifierItem", &(bus_name_bg.as_str(),))
                .await;
            Ok(conn)
        });

        let conn = match conn_res {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("tray disabled: {e}");
                return None;
            }
        };

        let mut cb = on_action;
        glib::MainContext::default().spawn_local(async move {
            while let Some(act) = rx.recv().await {
                cb(act);
            }
        });

        Some(Self {
            shared,
            conn: Some(conn),
            rt: rt.clone(),
            bus_name,
        })
    }

    pub fn update(&self, state: &str, show: &str, common_show: &str, unread: i64, sounds_muted: bool) {
        let (state_changed, menu_changed, status_str, rev) = {
            let mut s = self.shared.snap.write().unwrap();
            let show_norm = if show.is_empty() { "available" } else { show };
            let sc = s.state != state || s.show != show_norm || s.unread != unread;
            let mc = s.common_show != common_show || s.sounds_muted != sounds_muted;
            s.state = state.to_string();
            s.show = show_norm.to_string();
            s.unread = unread;
            s.common_show = common_show.to_string();
            s.sounds_muted = sounds_muted;
            if mc {
                s.revision = s.revision.wrapping_add(1);
            }
            let st = if unread > 0 { "NeedsAttention" } else { "Active" };
            (sc, mc, st.to_string(), s.revision)
        };

        if let Some(conn) = self.conn.clone() {
            if state_changed {
                self.rt.spawn(async move {
                    if let Ok(iface) = conn
                        .object_server()
                        .interface::<_, StatusNotifierItem>("/StatusNotifierItem")
                        .await
                    {
                        let ctx = iface.signal_emitter();
                        let _ = StatusNotifierItem::new_status(ctx, &status_str).await;
                        let _ = StatusNotifierItem::new_tool_tip(ctx).await;
                        let _ = StatusNotifierItem::new_icon(ctx).await;
                        let _ = StatusNotifierItem::new_attention_icon(ctx).await;
                    }
                    if menu_changed
                        && let Ok(iface) = conn
                            .object_server()
                            .interface::<_, DbusMenu>("/MenuBar")
                            .await
                    {
                        let _ = DbusMenu::layout_updated(iface.signal_emitter(), rev, 0).await;
                    }
                });
            } else if menu_changed {
                self.rt.spawn(async move {
                    if let Ok(iface) = conn
                        .object_server()
                        .interface::<_, DbusMenu>("/MenuBar")
                        .await
                    {
                        let _ = DbusMenu::layout_updated(iface.signal_emitter(), rev, 0).await;
                    }
                });
            }
        }
    }

    pub fn close(&mut self) {
        if let Some(conn) = self.conn.take() {
            let bus_name = self.bus_name.clone();
            self.rt.spawn(async move {
                let _ = conn.release_name(bus_name.as_str()).await;
            });
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.close();
    }
}
