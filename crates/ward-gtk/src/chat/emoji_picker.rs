//! Virtualized emoji picker popover (`WardEmojiGrid` + `EmojiPicker`).
//!
//! Only creates Pango layouts for emoji cells currently visible in the viewport,
//! avoiding GTK4's `GtkEmojiChooser` memory spike with COLRv1 emoji fonts.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use gtk4 as gtk;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib, graphene, pango};
use serde_json::json;
use ward_core::Core;

const RECENT: i32 = -1;
const MAX_RECENT: usize = 30;
const COLUMNS: i32 = 8;
const ROWS: i32 = 7;
const CELL: i32 = 40;
const TONES: [u32; 5] = [0x1F3FB, 0x1F3FC, 0x1F3FD, 0x1F3FE, 0x1F3FF];
const HAND: [u32; 2] = [0x270B, 0];

const GROUPS: &[(i32, &str, &str)] = &[
    (0, "emoji-people-symbolic", "Smileys & People"),
    (1, "emoji-body-symbolic", "Body & Clothing"),
    (3, "emoji-nature-symbolic", "Animals & Nature"),
    (4, "emoji-food-symbolic", "Food & Drink"),
    (5, "emoji-travel-symbolic", "Travel & Places"),
    (6, "emoji-activities-symbolic", "Activities"),
    (7, "emoji-objects-symbolic", "Objects"),
    (8, "emoji-symbols-symbolic", "Symbols"),
    (9, "emoji-flags-symbolic", "Flags"),
];

const TONE_NAMES: &[&str] = &[
    "Default skin tone",
    "Light skin tone",
    "Medium-light skin tone",
    "Medium skin tone",
    "Medium-dark skin tone",
    "Dark skin tone",
];

#[derive(Clone, Debug)]
struct EmojiEntry {
    codes: Vec<u32>,
    name: String,
    words: String,
    group: i32,
}

struct EmojiTable {
    entries: Vec<EmojiEntry>,
    by_base: HashMap<String, Vec<u32>>,
    names_by_base: HashMap<String, String>,
}

fn format_emoji(codes: &[u32], tone: usize) -> String {
    let mut out = String::new();
    for &c in codes {
        if c == 0 {
            if tone > 0 && tone <= TONES.len()
                && let Some(ch) = char::from_u32(TONES[tone - 1])
            {
                out.push(ch);
            }
        } else if let Some(ch) = char::from_u32(c) {
            out.push(ch);
        }
    }
    out
}

fn load_table() -> &'static EmojiTable {
    static TABLE: OnceLock<EmojiTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut entries = Vec::new();
        let mut by_base = HashMap::new();
        let mut names_by_base = HashMap::new();

        if let Ok(data) =
            gio::resources_lookup_data("/org/gtk/libgtk/emoji/en.data", gio::ResourceLookupFlags::NONE)
            && let Ok(ty) = glib::VariantTy::new("a(aussasasu)")
        {
            let var = glib::Variant::from_bytes_with_type(&data, ty);
            let n = var.n_children();
            for i in 0..n {
                let child = var.child_value(i);
                let raw_codes = child.child_value(0).get::<Vec<u32>>().unwrap_or_default();
                let name = child.child_value(1).get::<String>().unwrap_or_default();
                let local = child.child_value(2).get::<String>().unwrap_or_default();
                let keywords = child.child_value(3).get::<Vec<String>>().unwrap_or_default();
                let group = child.child_value(5).get::<u32>().unwrap_or(0) as i32;

                let codes: Vec<u32> = raw_codes
                    .into_iter()
                    .map(|c| if c == TONES[0] { 0 } else { c })
                    .collect();
                if codes.iter().any(|&c| c != 0) && !name.is_empty() {
                    let display = if local.is_empty() {
                        name.clone()
                    } else {
                        local.clone()
                    };
                    let mut kw = vec![name.clone(), local];
                    kw.extend(keywords);
                    let words = format!(
                        " {}",
                        kw.join(" ").to_ascii_lowercase().replace(':', " ")
                    );
                    let base = format_emoji(&codes, 0);
                    names_by_base.insert(base.clone(), display.clone());
                    if codes.contains(&0) {
                        by_base.insert(base, codes.clone());
                    }
                    entries.push(EmojiEntry {
                        codes,
                        name: display,
                        words,
                        group,
                    });
                }
            }
        }

        // Fallback to ward-markup's shortcode list if GTK's internal resource isn't present.
        if entries.is_empty() {
            for (sc, em) in ward_markup::SHORTCODE_ENTRIES {
                let codes: Vec<u32> = em.chars().map(|c| c as u32).collect();
                let name = sc.replace('_', " ");
                let words = format!(" {sc} {name}");
                names_by_base.insert((*em).to_string(), name.clone());
                entries.push(EmojiEntry {
                    codes,
                    name,
                    words,
                    group: 0,
                });
            }
        }

        EmojiTable {
            entries,
            by_base,
            names_by_base,
        }
    })
}

fn takes_tone(emoji: &str) -> Option<&'static Vec<u32>> {
    let stripped: String = emoji
        .chars()
        .filter(|ch| !TONES.contains(&(*ch as u32)))
        .collect();
    load_table().by_base.get(&stripped)
}

#[allow(dead_code)]
pub fn available() -> bool {
    !load_table().entries.is_empty()
}

mod imp {
    use super::*;

    pub type PickCb = Rc<dyn Fn(&str)>;
    pub type VariantCb = Rc<dyn Fn(usize)>;

    pub struct EmojiGrid {
        pub items: RefCell<Vec<(String, String)>>,
        pub adjustment: gtk::Adjustment,
        pub cursor: Cell<i32>,
        pub layouts: RefCell<(HashMap<String, pango::Layout>, VecDeque<String>)>,
        pub on_picked: RefCell<Option<PickCb>>,
        pub on_variants: RefCell<Option<VariantCb>>,
    }

    impl Default for EmojiGrid {
        fn default() -> Self {
            Self {
                items: RefCell::new(Vec::new()),
                adjustment: gtk::Adjustment::new(
                    0.0,
                    0.0,
                    (CELL * ROWS) as f64,
                    CELL as f64,
                    (CELL * ROWS) as f64,
                    (CELL * ROWS) as f64,
                ),
                cursor: Cell::new(-1),
                layouts: RefCell::new((HashMap::new(), VecDeque::new())),
                on_picked: RefCell::new(None),
                on_variants: RefCell::new(None),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for EmojiGrid {
        const NAME: &'static str = "WardEmojiGrid";
        type Type = super::EmojiGrid;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for EmojiGrid {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_focusable(true);
            obj.set_can_focus(true);
            obj.set_has_tooltip(true);
            obj.set_overflow(gtk::Overflow::Hidden);
            obj.add_css_class("emoji-grid");
            obj.set_size_request(COLUMNS * CELL, ROWS * CELL);

            let obj_weak = obj.downgrade();
            self.adjustment.connect_value_changed(move |_| {
                if let Some(g) = obj_weak.upgrade() {
                    g.queue_draw();
                }
            });

            let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
            {
                let obj_weak = obj.downgrade();
                scroll.connect_scroll(move |_, _, dy| {
                    if let Some(g) = obj_weak.upgrade() {
                        let a = &g.imp().adjustment;
                        let max_v = (a.upper() - a.page_size()).max(0.0);
                        a.set_value((a.value() + dy * CELL as f64).clamp(0.0, max_v));
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                });
            }
            obj.add_controller(scroll);

            let motion = gtk::EventControllerMotion::new();
            {
                let obj_weak = obj.downgrade();
                motion.connect_motion(move |_, x, y| {
                    if let Some(g) = obj_weak.upgrade() {
                        let idx = g.index_at(x, y);
                        g.move_to(idx, false);
                    }
                });
                let obj_weak = obj.downgrade();
                motion.connect_leave(move |_| {
                    if let Some(g) = obj_weak.upgrade() {
                        g.move_to(-1, false);
                    }
                });
            }
            obj.add_controller(motion);

            let click = gtk::GestureClick::new();
            {
                let obj_weak = obj.downgrade();
                click.connect_released(move |_, _, x, y| {
                    if let Some(g) = obj_weak.upgrade() {
                        let idx = g.index_at(x, y);
                        g.pick(idx);
                    }
                });
            }
            obj.add_controller(click);

            let right = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
            {
                let obj_weak = obj.downgrade();
                right.connect_pressed(move |_, _, x, y| {
                    if let Some(g) = obj_weak.upgrade() {
                        let idx = g.index_at(x, y);
                        g.trigger_variants(idx);
                    }
                });
            }
            obj.add_controller(right);

            let hold = gtk::GestureLongPress::new();
            {
                let obj_weak = obj.downgrade();
                hold.connect_pressed(move |_, x, y| {
                    if let Some(g) = obj_weak.upgrade() {
                        let idx = g.index_at(x, y);
                        g.trigger_variants(idx);
                    }
                });
            }
            obj.add_controller(hold);

            let keys = gtk::EventControllerKey::new();
            {
                let obj_weak = obj.downgrade();
                keys.connect_key_pressed(move |_, keyval, _, _| {
                    let Some(g) = obj_weak.upgrade() else {
                        return glib::Propagation::Proceed;
                    };
                    let count = g.imp().items.borrow().len() as i32;
                    if count == 0 {
                        return glib::Propagation::Proceed;
                    }
                    let step = match keyval {
                        gdk::Key::Left => Some(-1),
                        gdk::Key::Right => Some(1),
                        gdk::Key::Up => Some(-COLUMNS),
                        gdk::Key::Down => Some(COLUMNS),
                        gdk::Key::Page_Up => Some(-COLUMNS * ROWS),
                        gdk::Key::Page_Down => Some(COLUMNS * ROWS),
                        _ => None,
                    };
                    if let Some(d) = step {
                        let cur = g.imp().cursor.get();
                        let next = if cur >= 0 {
                            (cur + d).clamp(0, count - 1)
                        } else {
                            0
                        };
                        g.move_to(next, true);
                        return glib::Propagation::Stop;
                    }
                    let cur = g.imp().cursor.get();
                    if matches!(keyval, gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::space)
                        && cur >= 0
                    {
                        g.pick(cur);
                        return glib::Propagation::Stop;
                    }
                    if matches!(keyval, gdk::Key::Menu | gdk::Key::F10) && cur >= 0 {
                        g.trigger_variants(cur);
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                });
            }
            obj.add_controller(keys);

            let obj_weak = obj.downgrade();
            obj.connect_query_tooltip(move |_, x, y, keyboard, tooltip| {
                let Some(g) = obj_weak.upgrade() else {
                    return false;
                };
                let idx = if keyboard {
                    g.imp().cursor.get()
                } else {
                    g.index_at(x as f64, y as f64)
                };
                if idx < 0 {
                    return false;
                }
                let items = g.imp().items.borrow();
                if let Some((_, name)) = items.get(idx as usize) {
                    tooltip.set_text(Some(name));
                    return true;
                }
                false
            });

            let obj_weak = obj.downgrade();
            obj.connect_unmap(move |_| {
                if let Some(g) = obj_weak.upgrade() {
                    let mut cache = g.imp().layouts.borrow_mut();
                    cache.0.clear();
                    cache.1.clear();
                }
            });
        }
    }

    impl WidgetImpl for EmojiGrid {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let height = obj.height() as f64;
            let v = self.adjustment.value();
            let items = self.items.borrow();
            let total_rows = (items.len() as i32 + COLUMNS - 1) / COLUMNS;
            let first = (v / CELL as f64).floor().max(0.0) as i32;
            let last = total_rows.min(((v + height) / CELL as f64).floor() as i32 + 1);

            let cursor = self.cursor.get();
            if cursor >= 0 && (cursor as usize) < items.len() {
                let crow = cursor / COLUMNS;
                if crow >= first && crow < last {
                    let mut color = obj.color();
                    color.set_alpha(0.12);
                    let x = ((cursor % COLUMNS) * CELL) as f32 + 2.0;
                    let y = ((crow * CELL) as f64 - v) as f32 + 2.0;
                    snapshot.append_color(
                        &color,
                        &graphene::Rect::new(x, y, (CELL - 4) as f32, (CELL - 4) as f32),
                    );
                }
            }

            let fg = obj.color();
            for row in first..last {
                for col in 0..COLUMNS {
                    let i = (row * COLUMNS + col) as usize;
                    if i >= items.len() {
                        break;
                    }
                    let layout = obj.get_or_make_layout(&items[i].0);
                    let (_, logical) = layout.pixel_extents();
                    let px = (col * CELL) as f32 + (CELL as f32 - logical.width() as f32) / 2.0;
                    let py = (row * CELL) as f32 - v as f32
                        + (CELL as f32 - logical.height() as f32) / 2.0;
                    snapshot.save();
                    snapshot.translate(&graphene::Point::new(px, py));
                    snapshot.append_layout(&layout, &fg);
                    snapshot.restore();
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct EmojiGrid(ObjectSubclass<imp::EmojiGrid>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for EmojiGrid {
    fn default() -> Self {
        Self::new()
    }
}

impl EmojiGrid {
    pub fn new() -> Self {
        glib::Object::new()
    }

    pub fn adjustment(&self) -> gtk::Adjustment {
        self.imp().adjustment.clone()
    }

    pub fn set_items(&self, items: Vec<(String, String)>) {
        let rows = (items.len() as i32 + COLUMNS - 1) / COLUMNS;
        *self.imp().items.borrow_mut() = items;
        {
            let mut cache = self.imp().layouts.borrow_mut();
            cache.0.clear();
            cache.1.clear();
        }
        let upper = ((rows * CELL) as f64).max((CELL * ROWS) as f64);
        self.imp().adjustment.set_upper(upper);
        self.imp().adjustment.set_value(0.0);
        self.imp().cursor.set(-1);
        self.queue_draw();
    }

    pub fn item_count(&self) -> usize {
        self.imp().items.borrow().len()
    }

    pub fn item_emoji(&self, idx: usize) -> Option<String> {
        self.imp().items.borrow().get(idx).map(|(e, _)| e.clone())
    }

    pub fn set_on_picked(&self, cb: Rc<dyn Fn(&str)>) {
        *self.imp().on_picked.borrow_mut() = Some(cb);
    }

    pub fn set_on_variants(&self, cb: Rc<dyn Fn(usize)>) {
        *self.imp().on_variants.borrow_mut() = Some(cb);
    }

    fn index_at(&self, x: f64, y: f64) -> i32 {
        let col = (x / CELL as f64).floor() as i32;
        let row = ((y + self.imp().adjustment.value()) / CELL as f64).floor() as i32;
        let i = row * COLUMNS + col;
        let len = self.imp().items.borrow().len() as i32;
        if (0..COLUMNS).contains(&col) && i >= 0 && i < len {
            i
        } else {
            -1
        }
    }

    pub fn move_to(&self, i: i32, scroll_to: bool) {
        if i == self.imp().cursor.get() {
            return;
        }
        self.imp().cursor.set(i);
        if scroll_to && i >= 0 {
            let top = ((i / COLUMNS) * CELL) as f64;
            let a = &self.imp().adjustment;
            let v = a.value();
            let page = (CELL * ROWS) as f64;
            if top < v {
                a.set_value(top);
            } else if top + CELL as f64 > v + page {
                a.set_value(top + CELL as f64 - page);
            }
        }
        self.queue_draw();
    }

    pub fn pick(&self, i: i32) {
        if i < 0 {
            return;
        }
        let emoji = self
            .imp()
            .items
            .borrow()
            .get(i as usize)
            .map(|(e, _)| e.clone());
        if let Some(e) = emoji
            && let Some(cb) = self.imp().on_picked.borrow().as_ref().cloned()
        {
            cb(&e);
        }
    }

    fn trigger_variants(&self, i: i32) {
        if i < 0 {
            return;
        }
        if (i as usize) < self.imp().items.borrow().len() {
            self.move_to(i, false);
            if let Some(cb) = self.imp().on_variants.borrow().as_ref().cloned() {
                cb(i as usize);
            }
        }
    }

    pub fn cell_rect(&self, i: usize) -> gdk::Rectangle {
        let row = (i as i32) / COLUMNS;
        let col = (i as i32) % COLUMNS;
        let v = self.imp().adjustment.value();
        gdk::Rectangle::new(col * CELL, (row * CELL) - v as i32, CELL, CELL)
    }

    fn get_or_make_layout(&self, emoji: &str) -> pango::Layout {
        let max_cached = (2 * COLUMNS * ROWS) as usize;
        let mut cache = self.imp().layouts.borrow_mut();
        if let Some(layout) = cache.0.get(emoji).cloned() {
            cache.1.retain(|k| k != emoji);
            cache.1.push_back(emoji.to_string());
            return layout;
        }
        let layout = self.create_pango_layout(Some(emoji));
        let attrs = pango::AttrList::new();
        attrs.insert(pango::AttrFloat::new_scale(1.6));
        layout.set_attributes(Some(&attrs));
        while cache.0.len() >= max_cached {
            if let Some(old) = cache.1.pop_front() {
                cache.0.remove(&old);
            } else {
                break;
            }
        }
        cache.0.insert(emoji.to_string(), layout.clone());
        cache.1.push_back(emoji.to_string());
        layout
    }
}

/// Build the searchable, categorized `EmojiPicker` popover.
pub fn create_emoji_picker(
    core: Arc<Core>,
    on_pick: Rc<dyn Fn(&str)>,
    on_close: Option<Rc<dyn Fn()>>,
) -> gtk::Popover {
    let pop = gtk::Popover::builder().css_classes(["emoji-picker"]).build();
    let root_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .build();

    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search emoji")
        .hexpand(true)
        .build();
    let tone_button = gtk::MenuButton::builder()
        .css_classes(["flat"])
        .tooltip_text("Skin tone")
        .build();

    let tones_box = gtk::Box::builder()
        .spacing(2)
        .margin_start(4)
        .margin_end(4)
        .margin_top(4)
        .margin_bottom(4)
        .build();
    let tone_pop = gtk::Popover::builder().child(&tones_box).build();
    tone_button.set_popover(Some(&tone_pop));

    let top = gtk::Box::builder().spacing(6).build();
    top.append(&search);
    top.append(&tone_button);
    root_box.append(&top);

    let grid = EmojiGrid::new();
    let pane = gtk::Box::builder().build();
    pane.append(&grid);
    pane.append(
        &gtk::Scrollbar::builder()
            .orientation(gtk::Orientation::Vertical)
            .adjustment(&grid.adjustment())
            .build(),
    );
    root_box.append(&pane);

    let empty = gtk::Label::builder()
        .label("No emoji found")
        .css_classes(["dim-label"])
        .visible(false)
        .height_request(ROWS * CELL)
        .build();
    root_box.append(&empty);

    let tabs_box = gtk::Box::builder().spacing(0).homogeneous(true).build();
    let mut tabs: Vec<(i32, gtk::ToggleButton)> = Vec::new();
    let mut first_tab: Option<gtk::ToggleButton> = None;

    for &(group, icon, title) in &[(RECENT, "emoji-recent-symbolic", "Recent")]
        .iter()
        .chain(GROUPS.iter())
        .copied()
        .collect::<Vec<_>>()
    {
        let b = gtk::ToggleButton::builder()
            .icon_name(icon)
            .tooltip_text(title)
            .css_classes(["flat"])
            .build();
        if let Some(ref ft) = first_tab {
            b.set_group(Some(ft));
        } else {
            first_tab = Some(b.clone());
        }
        tabs_box.append(&b);
        tabs.push((group, b));
    }
    root_box.append(&tabs_box);
    pop.set_child(Some(&root_box));

    let variant_pop: Rc<RefCell<Option<gtk::Popover>>> = Rc::new(RefCell::new(None));

    let get_recent = {
        let core = Arc::clone(&core);
        move || -> Vec<String> {
            core.settings
                .get("chats.recent_emoji")
                .as_ref()
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        }
    };

    let get_tone = {
        let core = Arc::clone(&core);
        move || -> usize {
            (core
                .settings
                .get_i64("chats.emoji_skin_tone")
                .clamp(0, TONES.len() as i64)) as usize
        }
    };

    let update_tone_btn = {
        let tone_button = tone_button.clone();
        let get_tone = get_tone.clone();
        move || {
            tone_button.set_label(&format_emoji(&HAND, get_tone()));
        }
    };
    update_tone_btn();

    let set_grid_items = {
        let grid = grid.clone();
        let pane = pane.clone();
        let empty = empty.clone();
        move |items: Vec<(String, String)>| {
            let has_items = !items.is_empty();
            grid.set_items(items);
            pane.set_visible(has_items);
            empty.set_visible(!has_items);
        }
    };

    let show_group = {
        let search = search.clone();
        let set_grid_items = set_grid_items.clone();
        let get_recent = get_recent.clone();
        let get_tone = get_tone.clone();
        move |group: i32| {
            if !search.text().is_empty() {
                search.set_text("");
                return;
            }
            let tbl = load_table();
            if group == RECENT {
                let items = get_recent()
                    .into_iter()
                    .map(|e| {
                        let name = tbl
                            .names_by_base
                            .get(&e)
                            .cloned()
                            .or_else(|| {
                                takes_tone(&e).and_then(|c| {
                                    tbl.names_by_base.get(&format_emoji(c, 0)).cloned()
                                })
                            })
                            .unwrap_or_default();
                        (e, name)
                    })
                    .collect();
                set_grid_items(items);
            } else {
                let tone = get_tone();
                let items = tbl
                    .entries
                    .iter()
                    .filter(|entry| entry.group == group)
                    .map(|entry| (format_emoji(&entry.codes, tone), entry.name.clone()))
                    .collect();
                set_grid_items(items);
            }
        }
    };

    let tabs_rc = Rc::new(tabs);
    let show_search = {
        let search = search.clone();
        let tabs_rc = Rc::clone(&tabs_rc);
        let show_group = show_group.clone();
        let set_grid_items = set_grid_items.clone();
        let get_tone = get_tone.clone();
        move || {
            let q = search.text().to_ascii_lowercase();
            let words: Vec<String> = q.split_whitespace().map(|w| format!(" {w}")).collect();
            if words.is_empty() {
                let active = tabs_rc
                    .iter()
                    .find(|(_, b)| b.is_active())
                    .map(|(g, _)| *g)
                    .unwrap_or(GROUPS[0].0);
                show_group(active);
                return;
            }
            let tone = get_tone();
            let tbl = load_table();
            let items = tbl
                .entries
                .iter()
                .filter(|e| words.iter().all(|w| e.words.contains(w)))
                .map(|e| (format_emoji(&e.codes, tone), e.name.clone()))
                .collect();
            set_grid_items(items);
        }
    };

    for (idx, &tone_name) in TONE_NAMES.iter().enumerate() {
        let b = gtk::Button::builder()
            .label(format_emoji(&HAND, idx))
            .css_classes(["flat"])
            .tooltip_text(tone_name)
            .build();
        let core = Arc::clone(&core);
        let tone_button = tone_button.clone();
        let update_tone_btn = update_tone_btn.clone();
        let show_search = show_search.clone();
        b.connect_clicked(move |_| {
            let _ = core.settings.set("chats.emoji_skin_tone", json!(idx as i64));
            tone_button.popdown();
            update_tone_btn();
            show_search();
        });
        tones_box.append(&b);
    }

    for (group, btn) in tabs_rc.iter() {
        let g = *group;
        let show_group = show_group.clone();
        btn.connect_toggled(move |b| {
            if b.is_active() {
                show_group(g);
            }
        });
    }

    {
        let show_search = show_search.clone();
        search.connect_search_changed(move |_| show_search());
    }
    {
        let grid = grid.clone();
        search.connect_activate(move |_| grid.pick(0));
    }
    {
        let down = gtk::EventControllerKey::new();
        let grid = grid.clone();
        down.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gdk::Key::Down && grid.item_count() > 0 {
                grid.grab_focus();
                grid.move_to(0, true);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        search.add_controller(down);
    }

    let handle_picked: Rc<dyn Fn(&str)> = {
        let core = Arc::clone(&core);
        let get_recent = get_recent.clone();
        let pop_weak = pop.downgrade();
        let on_pick = Rc::clone(&on_pick);
        Rc::new(move |emoji: &str| {
            let mut recent = vec![emoji.to_string()];
            for e in get_recent() {
                if e != emoji {
                    recent.push(e);
                }
            }
            recent.truncate(MAX_RECENT);
            let _ = core.settings.set(
                "chats.recent_emoji",
                serde_json::Value::Array(recent.into_iter().map(serde_json::Value::String).collect()),
            );
            if let Some(p) = pop_weak.upgrade() {
                p.popdown();
            }
            on_pick(emoji);
        })
    };

    grid.set_on_picked(Rc::clone(&handle_picked));

    {
        let grid_weak = grid.downgrade();
        let variant_pop = Rc::clone(&variant_pop);
        let handle_picked = Rc::clone(&handle_picked);
        grid.set_on_variants(Rc::new(move |i| {
            let Some(g) = grid_weak.upgrade() else {
                return;
            };
            let Some(emoji) = g.item_emoji(i) else {
                return;
            };
            let Some(codes) = takes_tone(&emoji) else {
                return;
            };
            if let Some(old) = variant_pop.borrow_mut().take() {
                old.popdown();
                if old.parent().is_some() {
                    old.unparent();
                }
            }
            let vp = gtk::Popover::builder()
                .position(gtk::PositionType::Top)
                .build();
            vp.set_parent(&g);
            vp.set_pointing_to(Some(&g.cell_rect(i)));
            let row = gtk::Box::builder().spacing(2).build();
            for (tone, &tname) in TONE_NAMES.iter().enumerate() {
                let em = format_emoji(codes, tone);
                let b = gtk::Button::builder()
                    .label(&em)
                    .css_classes(["flat", "emoji-variant"])
                    .tooltip_text(tname)
                    .build();
                let vp_weak = vp.downgrade();
                let hp = Rc::clone(&handle_picked);
                b.connect_clicked(move |_| {
                    if let Some(p) = vp_weak.upgrade() {
                        p.popdown();
                    }
                    hp(&em);
                });
                row.append(&b);
            }
            vp.set_child(Some(&row));
            let vp_cell = Rc::clone(&variant_pop);
            vp.connect_closed(move |p| {
                if vp_cell
                    .borrow()
                    .as_ref()
                    .is_some_and(|cur| cur == p)
                {
                    *vp_cell.borrow_mut() = None;
                }
                let p_clone = p.clone();
                glib::idle_add_local_once(move || {
                    if p_clone.parent().is_some() {
                        p_clone.unparent();
                    }
                });
            });
            *variant_pop.borrow_mut() = Some(vp.clone());
            vp.popup();
        }));
    }

    {
        let search = search.clone();
        let tabs_rc = Rc::clone(&tabs_rc);
        let get_recent = get_recent.clone();
        let show_group = show_group.clone();
        pop.connect_show(move |_| {
            search.set_text("");
            let target = if get_recent().is_empty() {
                GROUPS[0].0
            } else {
                RECENT
            };
            if let Some((_, btn)) = tabs_rc.iter().find(|(g, _)| *g == target) {
                if btn.is_active() {
                    show_group(target);
                } else {
                    btn.set_active(true);
                }
            }
            search.grab_focus();
        });
    }

    {
        let variant_pop = Rc::clone(&variant_pop);
        pop.connect_closed(move |_| {
            if let Some(old) = variant_pop.borrow_mut().take() {
                old.popdown();
                if old.parent().is_some() {
                    old.unparent();
                }
            }
            if let Some(ref cb) = on_close {
                cb();
            }
        });
    }

    pop
}

/// Wire a `gtk::MenuButton` to create our virtualized `EmojiPicker` lazily on popup
/// and release it when closed.
pub fn attach_emoji_button(
    button: &gtk::MenuButton,
    core: Arc<Core>,
    on_pick: Rc<dyn Fn(&str)>,
    on_close: Option<Rc<dyn Fn()>>,
) {
    button.set_create_popup_func(move |btn| {
        if btn.popover().is_some() {
            return;
        }
        let btn_weak = btn.downgrade();
        let on_close_inner = on_close.clone();
        let pop = create_emoji_picker(
            Arc::clone(&core),
            Rc::clone(&on_pick),
            Some(Rc::new(move || {
                if let Some(cb) = &on_close_inner {
                    cb();
                }
                let bw = btn_weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(b) = bw.upgrade()
                        && b.parent().is_some()
                        && !b.is_active()
                    {
                        b.set_popover(None::<&gtk::Popover>);
                    }
                });
            })),
        );
        btn.set_popover(Some(&pop));
    });
}

pub type StickerPickFn = Rc<dyn Fn(&str, &str, Option<&str>)>;

/// Composer emoji & Matrix custom-emote/sticker picker.
pub fn attach_composer_emoji_button(
    button: &gtk::MenuButton,
    ctx: Arc<crate::context::AppContext>,
    chat_id_fn: Rc<dyn Fn() -> Option<(i64, String)>>,
    on_pick: Rc<dyn Fn(&str)>,
    on_pick_sticker: StickerPickFn,
    on_close: Option<Rc<dyn Fn()>>,
) {
    button.set_create_popup_func(move |btn| {
        if btn.popover().is_some() {
            return;
        }
        let btn_weak = btn.downgrade();
        let on_close_inner = on_close.clone();
        let pop = create_emoji_picker(
            Arc::clone(&ctx.core),
            Rc::clone(&on_pick),
            Some(Rc::new(move || {
                if let Some(cb) = &on_close_inner {
                    cb();
                }
                let bw = btn_weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(b) = bw.upgrade()
                        && b.parent().is_some()
                        && !b.is_active()
                    {
                        b.set_popover(None::<&gtk::Popover>);
                    }
                });
            })),
        );

        // If the active chat is a Matrix room, append a "Custom & Stickers" section at the bottom
        if let Some((account_id, room_id)) = chat_id_fn()
            && let Some(mx) = ctx.core.backends.get_matrix(account_id)
            && let Some(vbox) = pop.child().and_downcast::<gtk::Box>()
        {
            let exp = gtk::Expander::builder()
                .label("Custom Emoji & Stickers")
                .margin_top(4)
                .build();
            let flow = gtk::FlowBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .max_children_per_line(6)
                .build();
            let sc = gtk::ScrolledWindow::builder()
                .max_content_height(140)
                .propagate_natural_height(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&flow)
                .build();
            exp.set_child(Some(&sc));
            vbox.append(&exp);

            let pop_w = pop.downgrade();
            let on_pick_c = Rc::clone(&on_pick);
            let on_sticker_c = Rc::clone(&on_pick_sticker);
            let loaded = Rc::new(Cell::new(false));
            let ctx_c = Arc::clone(&ctx);
            exp.connect_expanded_notify(move |e| {
                if !e.is_expanded() || loaded.get() {
                    return;
                }
                loaded.set(true);
                let mx_c = Arc::clone(&mx);
                let rid = room_id.clone();
                let flow_w = flow.downgrade();
                let pop_w2 = pop_w.clone();
                let on_pick_c2 = Rc::clone(&on_pick_c);
                let on_sticker_c2 = Rc::clone(&on_sticker_c);
                ctx_c.spawn_bg(
                    async move {
                        let mut entries: Vec<(String, ward_matrix::emotes::EmoteImage)> = Vec::new();
                        if let Ok(user_pack) = mx_c.get_user_emotes().await {
                            entries.extend(user_pack.images);
                        }
                        if let Ok(room_pack) = mx_c.get_room_emotes(&rid, "").await {
                            entries.extend(room_pack.images);
                        }
                        entries
                    },
                    move |entries| {
                        let Some(fl) = flow_w.upgrade() else {
                            return;
                        };
                        if entries.is_empty() {
                            fl.insert(
                                &gtk::Label::builder()
                                    .label("No custom emoji or stickers configured.")
                                    .css_classes(["dim-label", "caption"])
                                    .build(),
                                -1,
                            );
                            return;
                        }
                        for (shortcode, img) in entries {
                            let is_sticker = img.usage.iter().any(|x| x == "sticker");
                            let label = if is_sticker {
                                format!("🏷 :{shortcode}:")
                            } else {
                                format!(":{shortcode}:")
                            };
                            let tip = img.body.as_deref().unwrap_or(&shortcode).to_string();
                            let b = gtk::Button::builder()
                                .label(&label)
                                .css_classes(["flat", "caption"])
                                .tooltip_text(&tip)
                                .build();
                            let pop_w3 = pop_w2.clone();
                            let on_p = Rc::clone(&on_pick_c2);
                            let on_s = Rc::clone(&on_sticker_c2);
                            let sc_c = shortcode.clone();
                            let url_c = img.url.clone();
                            let mime_c = img.info.as_ref().and_then(|i| i.mimetype.clone());
                            b.connect_clicked(move |_| {
                                if is_sticker {
                                    on_s(&sc_c, &url_c, mime_c.as_deref());
                                } else {
                                    on_p(&format!(":{sc_c}:"));
                                }
                                if let Some(p) = pop_w3.upgrade() {
                                    p.popdown();
                                }
                            });
                            fl.insert(&b, -1);
                        }
                    },
                );
            });
        }

        btn.set_popover(Some(&pop));
    });
}
