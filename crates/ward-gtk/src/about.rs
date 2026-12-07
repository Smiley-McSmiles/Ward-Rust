//! About dialog, credits, legal notices, and donation page (mirrors `ward/credits.py` + `app.py`).

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::{APP_ID, APP_NAME};

use crate::context::AppContext;
use crate::widgets;

pub const WEBSITE: &str = "https://github.com/Smiley-McSmiles/Ward";
pub const ISSUE_URL: &str = "https://github.com/Smiley-McSmiles/Ward/issues";
pub const SUPPORT_URL: &str = WEBSITE;
pub const DEVELOPER_NAME: &str = "Ward contributors";
pub const COPYRIGHT_MARKUP: &str = "\u{00a9} 2026 WOOSAH &amp; contributors";
pub const COMMENTS: &str = "A private, modern XMPP client";

pub const DONATION_OPTIONS: &[(&str, &str)] = &[
    ("BTC", "bc1qy2gtdhnfxp9dcs6v9jda748npmsjx3jgwp99mx"),
    (
        "XMR",
        "82xtMVSmesuLjPtgHfBCEhM5Fpqh1SLLNf9pzHRRNPqQZsvrnmoM1ZGC7AiLyPfsufdyrMWHrWYV2hsC8jc5rEBVLMHWTLy",
    ),
    ("CashApp", "$SmileyMcSmiles"),
];

pub fn show_about(ctx: &AppContext) {
    let win = ctx.window();
    let d = adw::AboutDialog::builder()
        .application_name(APP_NAME)
        .application_icon(APP_ID)
        .version(format!("v{}", env!("CARGO_PKG_VERSION")))
        .website(WEBSITE)
        .issue_url(ISSUE_URL)
        .support_url(SUPPORT_URL)
        .license_type(gtk::License::MitX11)
        .developer_name(DEVELOPER_NAME)
        .developers([DEVELOPER_NAME])
        .comments(COMMENTS)
        .copyright(COPYRIGHT_MARKUP)
        .build();

    d.add_legal_section(
        "OMEMO",
        None,
        gtk::License::Custom,
        Some("OMEMO 2 &amp; Legacy OMEMO 0.3 are implemented in pure Rust (ward-omemo); Ward PQ uses PQXDH + SPQR (ward_pq)."),
    );

    // Also offer a quick Donate dialog button inside a compact link or footer
    let donate_btn = gtk::Button::with_label("Donate");
    donate_btn.add_css_class("pill");
    let d_weak = d.downgrade();
    let ctx_win = win.clone();
    donate_btn.connect_clicked(move |_| {
        if let Some(parent) = d_weak.upgrade() {
            show_donation_dialog(Some(parent.upcast_ref::<gtk::Widget>()));
        } else if let Some(ref w) = ctx_win {
            show_donation_dialog(Some(w.upcast_ref::<gtk::Widget>()));
        }
    });
    // Try to insert a Donate row into the AboutDialog's internal list (matching Python Ward)
    d.present(win.as_ref().map(|w| w.upcast_ref::<gtk::Widget>()));
    let d_weak2 = d.downgrade();
    gtk::glib::timeout_add_local(std::time::Duration::from_millis(120), move || {
        let Some(dlg) = d_weak2.upgrade() else {
            return gtk::glib::ControlFlow::Break;
        };
        if insert_donate_row(&dlg) {
            return gtk::glib::ControlFlow::Break;
        }
        gtk::glib::ControlFlow::Continue
    });
}

fn insert_donate_row(dialog: &adw::AboutDialog) -> bool {
    let mut listboxes = Vec::new();
    collect_listboxes(dialog.upcast_ref::<gtk::Widget>(), &mut listboxes);
    let best = listboxes
        .into_iter()
        .filter_map(|lb| {
            let mut count = 0i32;
            while lb.row_at_index(count).is_some() {
                count += 1;
            }
            (count >= 2).then_some((lb, count))
        })
        .max_by_key(|(_, c)| *c);
    let Some((listbox, count)) = best else {
        return false;
    };
    let row = adw::ActionRow::builder()
        .title("Donate")
        .activatable(true)
        .build();
    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let dlg_weak = dialog.downgrade();
    row.connect_activated(move |_| {
        if let Some(dlg) = dlg_weak.upgrade() {
            show_donation_dialog(Some(dlg.upcast_ref::<gtk::Widget>()));
        }
    });
    listbox.insert(&row, (count - 1).max(0));
    true
}

fn collect_listboxes(root: &gtk::Widget, out: &mut Vec<gtk::ListBox>) {
    let mut child = root.first_child();
    while let Some(w) = child {
        if let Ok(lb) = w.clone().downcast::<gtk::ListBox>() {
            out.push(lb);
        }
        collect_listboxes(&w, out);
        child = w.next_sibling();
    }
}

pub fn show_donation_dialog(parent: Option<&gtk::Widget>) {
    let dlg = adw::Dialog::builder()
        .title("Donate")
        .content_width(420)
        .content_height(320)
        .build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    let toasts = adw::ToastOverlay::new();

    let group = adw::PreferencesGroup::builder()
        .description("Tap an option to copy it to the clipboard.")
        .build();
    let toasts_weak = toasts.downgrade();
    for (title, text) in DONATION_OPTIONS {
        let sub = if text.len() < 40 {
            (*text).to_string()
        } else {
            format!("{}…{}", &text[..18], &text[text.len() - 10..])
        };
        let row = adw::ActionRow::builder()
            .title(*title)
            .subtitle(&sub)
            .activatable(true)
            .build();
        row.add_suffix(&gtk::Image::from_icon_name("edit-copy-symbolic"));
        let tw = toasts_weak.clone();
        let val = (*text).to_string();
        let lbl = (*title).to_string();
        row.connect_activated(move |r| {
            widgets::copy_text(r, None, &val, None);
            if let Some(t) = tw.upgrade() {
                t.add_toast(adw::Toast::new(&format!("Copied {lbl}")));
            }
        });
        group.add(&row);
    }

    let clamp = adw::Clamp::builder()
        .maximum_size(480)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(12)
        .margin_end(12)
        .child(&group)
        .build();
    let sc = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .build();
    tv.set_content(Some(&sc));
    toasts.set_child(Some(&tv));
    dlg.set_child(Some(&toasts));
    dlg.present(parent);
}
