//! Device & encryption key trust dialog (`DevicesDialog`), QR share dialog, and trust/device backup export/import.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk::{gio, pango};
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::{DeviceItem, Protocol};
use ward_omemo::TrustLevel;
use ward_storage::util::bare_jid;
use ward_xmpp::uri as xmpp_uri;

use crate::context::AppContext;
use crate::dialogs::BaseDialog;
use crate::widgets;

const TRUST_CHOICES: &[(&str, &str, &str, &str)] = &[
    ("verified", "VERIFIED", "Verified", "You compared the fingerprint"),
    ("trusted", "TRUSTED", "Trusted", "Messages go to this device"),
    ("distrusted", "DISTRUSTED", "Distrusted", "This device gets no messages"),
];

fn format_device_versions(raw: &str) -> String {
    let mut labels = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let lbl = match part {
            "pq" | "pqxdh" | "spqr" => "Ward PQ",
            "omemo2" => "OMEMO 2",
            "omemo" | "omemo-legacy" => "OMEMO (legacy)",
            other => other,
        };
        if !labels.contains(&lbl) {
            labels.push(lbl);
        }
    }
    if labels.is_empty() {
        raw.to_string()
    } else {
        labels.join(", ")
    }
}

pub fn show_share_dialog(
    parent: Option<&gtk::Widget>,
    title: &str,
    link: &str,
    description: &str,
) {
    let dlg = adw::Dialog::builder()
        .title(title)
        .content_width(420)
        .build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());

    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 12);
    box_.set_margin_start(24);
    box_.set_margin_end(24);
    box_.set_margin_top(12);
    box_.set_margin_bottom(24);

    if let Some(tex) = widgets::qr_texture(link, 6) {
        let pic = gtk::Picture::for_paintable(&tex);
        pic.set_size_request(240, 240);
        pic.set_can_shrink(false);
        pic.add_css_class("qr-code");
        pic.set_halign(gtk::Align::Center);
        box_.append(&pic);
    } else {
        let lbl = widgets::wrap_label("This link is too long for a QR code", &["dim-label"], 0.5);
        box_.append(&lbl);
    }

    if !description.is_empty() {
        box_.append(&widgets::wrap_label(description, &["dim-label"], 0.5));
    }

    let lbl = gtk::Label::new(Some(link));
    lbl.set_selectable(true);
    lbl.set_wrap(true);
    lbl.set_wrap_mode(pango::WrapMode::Char);
    lbl.add_css_class("fingerprint");
    lbl.add_css_class("caption");
    box_.append(&lbl);

    let copy = gtk::Button::with_label("Copy link");
    copy.add_css_class("pill");
    copy.set_halign(gtk::Align::Center);
    let l_c = link.to_string();
    let toasts = adw::ToastOverlay::new();
    let tw = toasts.downgrade();
    copy.connect_clicked(move |b| {
        widgets::copy_text(b, None, &l_c, None);
        if let Some(t) = tw.upgrade() {
            t.add_toast(adw::Toast::new("Copied"));
        }
    });
    box_.append(&copy);

    tv.set_content(Some(&box_));
    toasts.set_child(Some(&tv));
    dlg.set_child(Some(&toasts));
    dlg.present(parent);
}

#[derive(Clone)]
pub struct DevicesDialog {
    base: BaseDialog,
    account_id: i64,
    own_jid: String,
    jid: String,
    pq_group: adw::PreferencesGroup,
    pq_rows: Rc<RefCell<Vec<gtk::Widget>>>,
    omemo_group: adw::PreferencesGroup,
    omemo_rows: Rc<RefCell<Vec<gtk::Widget>>>,
    status_revealer: gtk::Revealer,
    status_spinner: adw::Spinner,
    status_label: gtk::Label,
    ref_btn: gtk::Button,
    busy_flag: Rc<Cell<bool>>,
}

pub fn show_devices_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    jid: &str,
    parent: Option<&gtk::Widget>,
) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        return;
    };
    if acc.row.protocol == Protocol::Matrix {
        show_matrix_devices_dialog(ctx, account_id, jid, parent);
        return;
    }
    let bare = bare_jid(jid);
    let own = bare == bare_jid(&acc.row.jid);
    let title = if own {
        "Your devices".to_string()
    } else {
        ctx.core
            .roster
            .contacts
            .get(account_id, &bare)
            .map(|c| c.display_name)
            .unwrap_or_else(|| bare.clone())
    };

    let base = BaseDialog::new(Arc::clone(&ctx), &title, None, 560, 640, false);

    // Status pill revealer (.status-pill + adw::Spinner)
    let status_revealer = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .build();
    let wrap = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    wrap.set_halign(gtk::Align::Center);
    wrap.set_margin_top(8);
    wrap.set_margin_bottom(6);
    let pill = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pill.add_css_class("status-pill");
    let status_spinner = adw::Spinner::new();
    let status_label = gtk::Label::new(None);
    status_label.add_css_class("caption");
    pill.append(&status_spinner);
    pill.append(&status_label);
    wrap.append(&pill);
    status_revealer.set_child(Some(&wrap));
    if let Some(tv) = base
        .toasts
        .child()
        .and_then(|w| w.downcast::<adw::ToolbarView>().ok())
    {
        tv.add_top_bar(&status_revealer);
    }

    let ref_btn = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Refresh device list from server")
        .build();
    base.header.pack_end(&ref_btn);

    let pq_group = base.group(
        "Ward PQ devices (PQXDH + SPQR)",
        "Post-quantum encrypted devices; compare fingerprints then mark the device as verified",
    );
    let omemo_group = base.group(
        "OMEMO devices",
        "Compare fingerprints with what the other person's app shows, in person or on a call, then mark the device as verified",
    );

    let verify_group = base.group("Verify with a link", "");
    let link_entry = adw::EntryRow::builder()
        .title("Paste an xmpp: link with fingerprints")
        .show_apply_button(true)
        .build();
    verify_group.add(&link_entry);

    if own {
        let share = adw::ActionRow::builder()
            .title("Show this device's QR code")
            .subtitle("Scan it with your other devices to verify this one")
            .activatable(true)
            .build();
        share.add_suffix(&gtk::Image::from_icon_name("ward-qr-symbolic"));
        let ctx_s = Arc::clone(&ctx);
        let own_j = acc.row.jid.clone();
        let b_s = base.clone();
        share.connect_activated(move |_| {
            let core = Arc::clone(&ctx_s.core);
            let j = own_j.clone();
            let b2 = b_s.clone();
            ctx_s.spawn_bg(
                async move {
                    let mut om = std::collections::BTreeMap::new();
                    let mut pq_m = std::collections::BTreeMap::new();
                    if let Ok(u) = core.omemo.verification_uri(account_id, &j).await
                        && let Some(parsed) = xmpp_uri::parse_xmpp(&u)
                    {
                        om = parsed.omemo;
                    }
                    if let Ok(u) = core.pq.verification_uri(account_id, &j).await
                        && let Some(parsed) = xmpp_uri::parse_xmpp(&u)
                    {
                        pq_m = parsed.pq;
                    }
                    xmpp_uri::build_xmpp(
                        &j,
                        "",
                        &std::collections::BTreeMap::new(),
                        &om,
                        &pq_m,
                    )
                },
                move |uri| {
                    show_share_dialog(
                        Some(b2.toasts.upcast_ref::<gtk::Widget>()),
                        "Verify this device",
                        &uri,
                        "",
                    );
                },
            );
        });
        verify_group.add(&share);
    }

    let dlg = DevicesDialog {
        base: base.clone(),
        account_id,
        own_jid: acc.row.jid.clone(),
        jid: bare.clone(),
        pq_group,
        pq_rows: Rc::new(RefCell::new(Vec::new())),
        omemo_group,
        omemo_rows: Rc::new(RefCell::new(Vec::new())),
        status_revealer,
        status_spinner,
        status_label,
        ref_btn: ref_btn.clone(),
        busy_flag: Rc::new(Cell::new(false)),
    };

    if own {
        let backup = base.group(
            "Backup &amp; Restore",
            "Back up this device's encryption keys before reinstalling Ward or moving to another computer",
        );
        let expd = adw::ActionRow::builder()
            .title("Export this device…")
            .subtitle("Its OMEMO identity and sessions, in a passphrase-protected file")
            .activatable(true)
            .build();
        expd.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let d1 = dlg.clone();
        expd.connect_activated(move |_| d1.export_device());
        backup.add(&expd);

        let impd = adw::ActionRow::builder()
            .title("Import a device…")
            .subtitle("Restore an exported device; use it on one computer only")
            .activatable(true)
            .build();
        impd.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let d2 = dlg.clone();
        impd.connect_activated(move |_| d2.import_device());
        backup.add(&impd);

        let exp = adw::ActionRow::builder()
            .title("Export trust decisions…")
            .subtitle("A passphrase-protected file to move them to another computer")
            .activatable(true)
            .build();
        exp.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let d6 = dlg.clone();
        exp.connect_activated(move |_| d6.export_trust());
        backup.add(&exp);

        let imp = adw::ActionRow::builder()
            .title("Import trust decisions…")
            .subtitle("Restore verified and trusted device decisions from a backup")
            .activatable(true)
            .build();
        imp.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let d7 = dlg.clone();
        imp.connect_activated(move |_| d7.import_trust());
        backup.add(&imp);

        let reset_grp = base.group(
            "Reset keys",
            "Destructive actions that remove or replace this device's encryption keys",
        );
        let cleg = adw::ActionRow::builder()
            .title("Remove legacy OMEMO…")
            .subtitle("Delete this device's legacy (0.3) keys, bundle and device list entry")
            .activatable(true)
            .build();
        cleg.add_css_class("error");
        let d3 = dlg.clone();
        cleg.connect_activated(move |_| d3.forget_legacy());
        reset_grp.add(&cleg);

        let rst = adw::ActionRow::builder()
            .title("Reset OMEMO identity…")
            .subtitle("Start over with a new identity; contacts must verify this device again")
            .activatable(true)
            .build();
        rst.add_css_class("error");
        let d4 = dlg.clone();
        rst.connect_activated(move |_| d4.reset_omemo_identity());
        reset_grp.add(&rst);

        let rst_pq = adw::ActionRow::builder()
            .title("Reset Ward PQ identity…")
            .subtitle("Start over with a new post-quantum identity")
            .activatable(true)
            .build();
        rst_pq.add_css_class("error");
        let d5 = dlg.clone();
        rst_pq.connect_activated(move |_| d5.reset_pq_identity());
        reset_grp.add(&rst_pq);
    } else {
        let tools = base.group("Manage", "");
        let forget = adw::ActionRow::builder()
            .title("Forget encryption keys…")
            .subtitle("Delete the local devices, trust decisions and sessions for this contact")
            .activatable(true)
            .build();
        forget.add_css_class("error");
        let d8 = dlg.clone();
        forget.connect_activated(move |_| d8.forget_contact());
        tools.add(&forget);
    }

    let d_ref = dlg.clone();
    ref_btn.connect_clicked(move |_| d_ref.force_refresh());

    let d_ver = dlg.clone();
    link_entry.connect_apply(move |e| d_ver.verify_link(&e.text()));

    dlg.refresh();
    base.present(parent);
}

fn show_matrix_devices_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    jid: &str,
    parent: Option<&gtk::Widget>,
) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        return;
    };
    let own = jid.trim().eq_ignore_ascii_case(acc.row.jid.trim());
    let title = if own {
        "Your Matrix Devices &amp; Keys".to_string()
    } else {
        format!("Devices of {}", widgets::escape(jid))
    };
    let base = BaseDialog::new(Arc::clone(&ctx), &title, None, 560, 640, false);

    let ref_btn = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Refresh Matrix device list")
        .build();
    base.header.pack_end(&ref_btn);

    let cur_device_id = ctx
        .core
        .backends
        .get_matrix(account_id)
        .and_then(|m| m.client())
        .and_then(|c| c.config.device_id.clone())
        .or_else(|| {
            (!acc.row.matrix_device_id.is_empty()).then(|| acc.row.matrix_device_id.clone())
        })
        .unwrap_or_else(|| "Unknown".to_string());

    if own {
        let this_grp = base.group("This Device &amp; Keys", "");
        let dev_row = adw::ActionRow::builder()
            .title("Device ID")
            .subtitle(widgets::escape(&cur_device_id))
            .subtitle_selectable(true)
            .build();
        dev_row.add_css_class("property");
        this_grp.add(&dev_row);

        let qr_ver = adw::ActionRow::builder()
            .title("Show this device's QR / SAS Verification")
            .subtitle("Verify with your other Matrix sessions using emoji or QR")
            .activatable(true)
            .build();
        qr_ver.add_suffix(&gtk::Image::from_icon_name("ward-qr-symbolic"));
        {
            let ctx_v = Arc::clone(&ctx);
            qr_ver.connect_activated(move |_| {
                crate::matrix_verify::show_verify_dialog(&ctx_v, account_id, None);
            });
        }
        this_grp.add(&qr_ver);

        let share_addr = adw::ActionRow::builder()
            .title("Share Matrix address QR")
            .subtitle(widgets::escape(&format!("https://matrix.to/#/{}", acc.row.jid)))
            .activatable(true)
            .build();
        share_addr.add_suffix(&gtk::Image::from_icon_name("ward-qr-symbolic"));
        {
            let b_s = base.clone();
            let link = format!("https://matrix.to/#/{}", acc.row.jid);
            share_addr.connect_activated(move |_| {
                show_share_dialog(
                    Some(b_s.toasts.upcast_ref::<gtk::Widget>()),
                    "Your Matrix address",
                    &link,
                    "Scan with any Matrix client to message you",
                );
            });
        }
        this_grp.add(&share_addr);

        let rec_row = adw::ActionRow::builder()
            .title("Cross-Signing &amp; Recovery Key…")
            .subtitle("Manage SSSS recovery key and Megolm room key backup")
            .activatable(true)
            .build();
        rec_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        {
            let ctx_r = Arc::clone(&ctx);
            rec_row.connect_activated(move |_| {
                crate::matrix_recovery::show_recovery_dialog(&ctx_r, account_id);
            });
        }
        this_grp.add(&rec_row);
    }

    let devs_grp = base.group(
        "Matrix Devices",
        if own {
            "Signed-in sessions on your Matrix account"
        } else {
            "Known Matrix devices for this user"
        },
    );
    let dev_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let load_devices: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let load_fn = {
        let b = base.clone();
        let g = devs_grp.clone();
        let dr = Rc::clone(&dev_rows);
        let target_jid = jid.to_string();
        let cd = cur_device_id.clone();
        Rc::new(move || {
            for r in dr.borrow_mut().drain(..) {
                g.remove(&r);
            }
            let sp = adw::Spinner::new();
            g.add(&sp);
            dr.borrow_mut().push(sp.upcast());

            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let g2 = g.clone();
            let dr2 = Rc::clone(&dr);
            let tj = target_jid.clone();
            let tj_cb = target_jid.clone();
            let cd2 = cd.clone();
            b.ctx.spawn_bg(
                async move {
                    if own {
                        let mx = core
                            .backends
                            .get_matrix(account_id)
                            .filter(|m| m.online())
                            .ok_or_else(|| {
                                ward_core::CoreError::NotConnected("Not connected".into())
                            })?;
                        let devs = mx.list_devices().await?;
                        let items: Vec<(String, String, String, bool)> = devs
                            .into_iter()
                            .map(|d| {
                                let is_cur = d.device_id == cd2;
                                let name = d
                                    .display_name
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| d.device_id.clone());
                                (d.device_id, name, String::new(), is_cur)
                            })
                            .collect();
                        Ok::<_, ward_core::CoreError>(items)
                    } else {
                        let rows = core
                            .db
                            .run(move |db| db.list_matrix_devices(account_id, &tj))
                            .await?;
                        let items: Vec<(String, String, String, bool)> = rows
                            .into_iter()
                            .map(|d| {
                                let name = if d.display_name.is_empty() {
                                    d.device_id.clone()
                                } else {
                                    d.display_name
                                };
                                (d.device_id, name, d.ed25519_key, d.trust == "verified")
                            })
                            .collect();
                        Ok::<_, ward_core::CoreError>(items)
                    }
                },
                move |res| {
                    for r in dr2.borrow_mut().drain(..) {
                        g2.remove(&r);
                    }
                    match res {
                        Ok(items) if items.is_empty() => {
                            let r = adw::ActionRow::builder()
                                .title("No Matrix devices found")
                                .build();
                            g2.add(&r);
                            dr2.borrow_mut().push(r.upcast());
                        }
                        Ok(items) => {
                            for (did, name, ed_key, flag) in items {
                                let sub = if own {
                                    if flag {
                                        format!("{did} · This device")
                                    } else {
                                        did.clone()
                                    }
                                } else {
                                    let fp = if ed_key.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" · {}", &ed_key[..ed_key.len().min(16)])
                                    };
                                    if flag {
                                        format!("{did}{fp} · Verified")
                                    } else {
                                        format!("{did}{fp} · Unverified")
                                    }
                                };
                                let row = adw::ActionRow::builder()
                                    .title(widgets::escape(&name))
                                    .subtitle(widgets::escape(&sub))
                                    .build();
                                let ver_btn = gtk::Button::builder()
                                    .label("Verify")
                                    .valign(gtk::Align::Center)
                                    .build();
                                let ctx_v = Arc::clone(&b2.ctx);
                                let tj_v = if own {
                                    None
                                } else {
                                    Some(tj_cb.clone())
                                };
                                ver_btn.connect_clicked(move |_| {
                                    crate::matrix_verify::show_verify_dialog(
                                        &ctx_v,
                                        account_id,
                                        tj_v.as_deref(),
                                    );
                                });
                                row.add_suffix(&ver_btn);
                                g2.add(&row);
                                dr2.borrow_mut().push(row.upcast());
                            }
                        }
                        Err(e) => b2.toast(&e.to_string()),
                    }
                },
            );
        })
    };
    *load_devices.borrow_mut() = Some(Rc::clone(&load_fn) as Rc<dyn Fn()>);
    load_fn();
    {
        let ld = Rc::clone(&load_devices);
        ref_btn.connect_clicked(move |_| {
            if let Some(f) = ld.borrow().as_ref() {
                f();
            }
        });
    }

    let ver_grp = base.group("Verification", "");
    let sas_row = adw::ActionRow::builder()
        .title("Interactive SAS Emoji / QR Verification…")
        .subtitle("Start an interactive verification session")
        .activatable(true)
        .build();
    sas_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let ctx_v = Arc::clone(&ctx);
        let j_v = jid.to_string();
        sas_row.connect_activated(move |_| {
            crate::matrix_verify::show_verify_dialog(&ctx_v, account_id, Some(&j_v));
        });
    }
    ver_grp.add(&sas_row);

    base.present(parent);
}

impl DevicesDialog {
    fn set_busy(&self, busy: bool, text: &str) {
        self.busy_flag.set(busy);
        self.ref_btn.set_sensitive(!busy);
        if busy {
            self.status_label.set_text(text);
            let _ = &self.status_spinner;
            self.status_revealer.set_reveal_child(true);
        } else {
            self.status_revealer.set_reveal_child(false);
        }
    }

    fn force_refresh(&self) {
        if self.busy_flag.get() {
            return;
        }
        self.set_busy(true, "Refreshing device lists from server…");
        let core = Arc::clone(&self.base.ctx.core);
        let aid = self.account_id;
        let own_j = self.own_jid.clone();
        let peer_j = self.jid.clone();
        let this = self.clone();
        self.base.ctx.spawn_bg(
            async move {
                let sess = core
                    .sessions
                    .get(aid)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                core.omemo.refresh(&sess, &peer_j, true).await?;
                let _ = core.pq.refresh_devices(&sess, &peer_j, true).await;
                let om_n = core
                    .omemo
                    .list_devices(aid, &own_j, &peer_j)
                    .await
                    .map(|v| v.len())
                    .unwrap_or(0);
                let pq_n = core
                    .pq
                    .list_devices(&sess, &peer_j, false)
                    .await
                    .map(|v| v.len())
                    .unwrap_or(0);
                Ok::<(usize, usize), ward_core::CoreError>((om_n, pq_n))
            },
            move |res| {
                this.set_busy(false, "");
                match res {
                    Ok((om_n, pq_n)) => {
                        this.base
                            .toast(&format!("Refreshed: {pq_n} Ward PQ, {om_n} OMEMO"));
                        this.refresh();
                    }
                    Err(e) => this.base.toast(&format!("Refresh failed: {e}")),
                }
            },
        );
    }

    fn refresh(&self) {
        let core = Arc::clone(&self.base.ctx.core);
        let aid = self.account_id;
        let own_j = self.own_jid.clone();
        let peer_j = self.jid.clone();
        let this = self.clone();
        self.base.ctx.spawn_bg(
            async move {
                let omemo_devs = core
                    .omemo
                    .list_devices(aid, &own_j, &peer_j)
                    .await
                    .unwrap_or_default();
                let pq_devs = if let Some(sess) = core.sessions.get(aid) {
                    let refresh = sess.online();
                    core.pq
                        .list_devices(&sess, &peer_j, refresh)
                        .await
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                (pq_devs, omemo_devs)
            },
            move |(mut pq_devs, mut om_devs)| {
                for r in this.pq_rows.borrow_mut().drain(..) {
                    this.pq_group.remove(&r);
                }
                pq_devs.sort_by_key(|d| (!d.this_device, d.inactive, d.device_id));
                if pq_devs.is_empty() {
                    let row = adw::ActionRow::builder()
                        .title("No Ward PQ devices")
                        .subtitle("No PQ devices advertised")
                        .build();
                    this.pq_group.add(&row);
                    this.pq_rows.borrow_mut().push(row.upcast());
                } else {
                    for d in &pq_devs {
                        let row = this.build_device_row(d);
                        this.pq_group.add(&row);
                        this.pq_rows.borrow_mut().push(row);
                    }
                }

                for r in this.omemo_rows.borrow_mut().drain(..) {
                    this.omemo_group.remove(&r);
                }
                om_devs.sort_by_key(|d| (!d.this_device, d.inactive, d.device_id));
                if om_devs.is_empty() {
                    let row = adw::ActionRow::builder()
                        .title("No OMEMO devices")
                        .subtitle("Their app doesn't support OMEMO, or they never used it")
                        .build();
                    this.omemo_group.add(&row);
                    this.omemo_rows.borrow_mut().push(row.upcast());
                } else {
                    for d in &om_devs {
                        let row = this.build_device_row(d);
                        this.omemo_group.add(&row);
                        this.omemo_rows.borrow_mut().push(row);
                    }
                }
            },
        );
    }

    fn build_device_row(&self, d: &DeviceItem) -> gtk::Widget {
        let title = if !d.label.is_empty() {
            d.label.clone()
        } else if d.this_device {
            "This device".to_string()
        } else {
            format!("Device {}", d.device_id)
        };
        let mut sub = Vec::new();
        if !d.versions.is_empty() {
            sub.push(format_device_versions(&d.versions));
        }
        if d.fingerprint.is_empty() {
            sub.push("invalid identity key".to_string());
        }
        if d.this_device {
            sub.push("this device".to_string());
        } else if d.inactive {
            sub.push("inactive".to_string());
        }
        if d.last_used > 0 {
            sub.push(format!("last used {}", widgets::relative_seen(d.last_used)));
        }

        let row = adw::ExpanderRow::builder()
            .title(widgets::escape(&title))
            .subtitle(widgets::escape(&sub.join(" · ")))
            .build();
        if !d.this_device {
            row.add_suffix(&widgets::trust_badge(&d.trust));
        }

        let fp_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        fp_box.set_margin_start(12);
        fp_box.set_margin_end(12);
        fp_box.set_margin_top(8);
        fp_box.set_margin_bottom(8);

        if d.fingerprint.is_empty() {
            fp_box.append(&widgets::wrap_label(
                "This device published an identity key that cannot be used.",
                &["dim-label", "error"],
                0.0,
            ));
        } else {
            fp_box.append(&widgets::fingerprint_widget(&d.fingerprint, 8));
            if !d.this_device {
                let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                buttons.set_halign(gtk::Align::End);
                for (key, level, label, tip) in TRUST_CHOICES {
                    let b = gtk::ToggleButton::builder()
                        .label(*label)
                        .active(d.trust == *key)
                        .tooltip_text(*tip)
                        .build();
                    let this = self.clone();
                    let dev = d.clone();
                    let lv = (*level).to_string();
                    b.connect_clicked(move |_| this.set_trust(&dev, &lv));
                    buttons.append(&b);
                }
                fp_box.append(&buttons);
            }
        }

        let holder = gtk::ListBoxRow::builder()
            .activatable(false)
            .child(&fp_box)
            .build();
        row.add_row(&holder);
        row.set_expanded(d.this_device || d.trust == "undecided");
        row.upcast()
    }

    fn set_trust(&self, d: &DeviceItem, level: &str) {
        let core = Arc::clone(&self.base.ctx.core);
        let aid = self.account_id;
        let own_j = self.own_jid.clone();
        let peer_j = self.jid.clone();
        let kind = d.kind.clone();
        let did = d.device_id as u32;
        let lv = level.to_string();
        let this = self.clone();
        self.base.ctx.spawn_bg(
            async move {
                if kind == "pq" {
                    core.pq.trust_device(aid, &peer_j, did, &lv).await?;
                } else {
                    let tl = match lv.as_str() {
                        "VERIFIED" => TrustLevel::Verified,
                        "TRUSTED" => TrustLevel::Trusted,
                        "DISTRUSTED" => TrustLevel::Distrusted,
                        _ => TrustLevel::Undecided,
                    };
                    core.omemo.set_trust(aid, &own_j, &peer_j, did, tl).await?;
                }
                for c in core.chats.for_account(aid) {
                    core.e2e.refresh(c.row.id);
                }
                Ok::<(), ward_core::CoreError>(())
            },
            move |res| match res {
                Ok(()) => this.refresh(),
                Err(e) => this.base.toast(&e.to_string()),
            },
        );
    }

    fn verify_link(&self, text: &str) {
        let Some(u) = xmpp_uri::parse_xmpp(text.trim()) else {
            self.base.toast("This link has no fingerprints");
            return;
        };
        if u.omemo.is_empty() && u.pq.is_empty() {
            self.base.toast("This link has no fingerprints");
            return;
        }
        let raw = text.trim().to_string();
        let core = Arc::clone(&self.base.ctx.core);
        let aid = self.account_id;
        let own_j = self.own_jid.clone();
        let this = self.clone();
        self.base.ctx.spawn_bg(
            async move {
                let (o1, t1) = core
                    .omemo
                    .verify_uri(aid, &own_j, &raw)
                    .await
                    .unwrap_or((0, 0));
                let (o2, t2) = core.pq.verify_uri(aid, &raw).await.unwrap_or((0, 0));
                (o1 + o2, (t1 + t2).saturating_sub(o1 + o2))
            },
            move |(ok, bad)| {
                if bad > 0 {
                    this.base.toast(&format!(
                        "{bad} fingerprints did not match! Someone may be pretending to be this person."
                    ));
                } else {
                    this.base.toast(&format!("Verified {ok} devices"));
                }
                this.refresh();
            },
        );
    }

    fn forget_contact(&self) {
        let this = self.clone();
        let peer_j = self.jid.clone();
        widgets::alert(
            Some(&self.base.toasts),
            "Forget encryption keys?",
            &format!("The local devices, trust decisions and sessions for {peer_j} are deleted."),
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("forget", "Forget", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "forget" {
                    let core = Arc::clone(&this.base.ctx.core);
                    let aid = this.account_id;
                    let own_j = this.own_jid.clone();
                    let p = peer_j.clone();
                    let t2 = this.clone();
                    this.base.ctx.spawn_bg(
                        async move {
                            let _ = core.omemo.forget_contact(aid, &own_j, &p).await;
                            let _ = core.pq.forget_contact(aid, &p).await;
                            Ok::<(), ward_core::CoreError>(())
                        },
                        move |_| {
                            t2.base.toast("Encryption keys forgotten");
                            t2.refresh();
                        },
                    );
                }
            },
        );
    }

    fn forget_legacy(&self) {
        let this = self.clone();
        widgets::alert(
            Some(&self.base.toasts),
            "Remove legacy OMEMO?",
            "Your legacy (OMEMO 0.3) keys, sessions and bundle are deleted.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("remove", "Remove", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "remove" {
                    let core = Arc::clone(&this.base.ctx.core);
                    let aid = this.account_id;
                    let own_j = this.own_jid.clone();
                    let t2 = this.clone();
                    this.base.ctx.spawn_bg(
                        async move { core.omemo.forget_legacy(aid, &own_j).await },
                        move |_| {
                            t2.base.toast("Legacy OMEMO removed");
                            t2.refresh();
                        },
                    );
                }
            },
        );
    }

    fn reset_omemo_identity(&self) {
        let this = self.clone();
        widgets::alert(
            Some(&self.base.toasts),
            "Reset OMEMO identity?",
            "This deletes this device's encryption keys and sessions and creates a new identity.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("reset", "Reset", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "reset" {
                    let core = Arc::clone(&this.base.ctx.core);
                    let aid = this.account_id;
                    let own_j = this.own_jid.clone();
                    let t2 = this.clone();
                    this.base.ctx.spawn_bg(
                        async move {
                            let sess = core.sessions.get(aid);
                            core.omemo
                                .reset_identity(aid, &own_j, sess.as_deref())
                                .await
                        },
                        move |res| match res {
                            Ok(()) => {
                                t2.base.toast("New OMEMO identity created");
                                t2.refresh();
                            }
                            Err(e) => t2.base.toast(&e.to_string()),
                        },
                    );
                }
            },
        );
    }

    fn reset_pq_identity(&self) {
        let this = self.clone();
        widgets::alert(
            Some(&self.base.toasts),
            "Reset Ward PQ identity?",
            "This deletes this device's post-quantum keys and sessions and creates a new identity.",
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("reset", "Reset", adw::ResponseAppearance::Destructive),
            ],
            None::<&gtk::Widget>,
            move |resp| {
                if resp == "reset" {
                    let core = Arc::clone(&this.base.ctx.core);
                    let aid = this.account_id;
                    let own_j = this.own_jid.clone();
                    let t2 = this.clone();
                    this.base.ctx.spawn_bg(
                        async move {
                            let sess = core.sessions.get(aid);
                            core.pq.reset_identity(aid, &own_j, sess.as_deref()).await
                        },
                        move |res| match res {
                            Ok(()) => {
                                t2.base.toast("New Ward PQ identity created");
                                t2.refresh();
                            }
                            Err(e) => t2.base.toast(&e.to_string()),
                        },
                    );
                }
            },
        );
    }

    fn export_device(&self) {
        self.prompt_passphrase_save(
            "Export this device",
            "This file holds this device's OMEMO identity and sessions.",
            "Export",
            "ward-device.warddevice",
            |core, aid, own_j, pw| async move { core.omemo.export_device(aid, &own_j, &pw).await },
        );
    }

    fn export_trust(&self) {
        self.prompt_passphrase_save(
            "Export trust decisions",
            "Choose a passphrase for the file",
            "Export",
            "ward-trust.wardtrust",
            |core, aid, own_j, pw| async move { core.omemo.export_trust(aid, &own_j, &pw).await },
        );
    }

    fn prompt_passphrase_save<F, Fut>(
        &self,
        heading: &str,
        body: &str,
        action_label: &str,
        default_name: &'static str,
        job: F,
    ) where
        F: FnOnce(Arc<ward_core::Core>, i64, String, String) -> Fut + 'static,
        Fut: std::future::Future<Output = ward_core::Result<Vec<u8>>> + Send + 'static,
    {
        let pw = adw::PasswordEntryRow::builder().title("Passphrase").build();
        let lb = gtk::ListBox::new();
        lb.add_css_class("boxed-list");
        lb.append(&pw);

        let this = self.clone();
        let job_cell = Rc::new(RefCell::new(Some(job)));
        widgets::alert(
            Some(&self.base.toasts),
            heading,
            body,
            &[
                ("cancel", "Cancel", adw::ResponseAppearance::Default),
                ("go", action_label, adw::ResponseAppearance::Suggested),
            ],
            Some(&lb),
            move |resp| {
                if resp != "go" {
                    return;
                }
                let pass = pw.text().to_string();
                if pass.is_empty() {
                    this.base.toast("Choose a passphrase");
                    return;
                }
                let Some(f) = job_cell.borrow_mut().take() else {
                    return;
                };
                let core = Arc::clone(&this.base.ctx.core);
                let aid = this.account_id;
                let own_j = this.own_jid.clone();
                let t2 = this.clone();
                this.base.ctx.spawn_bg(f(core, aid, own_j, pass), move |res| match res {
                    Ok(blob) => {
                        let fd = gtk::FileDialog::builder().initial_name(default_name).build();
                        let t3 = t2.clone();
                        fd.save(
                            t2.base.ctx.window().as_ref(),
                            None::<&gio::Cancellable>,
                            move |r| {
                                if let Ok(file) = r
                                    && let Some(path) = file.path()
                                {
                                    match widgets::write_private(&path, &blob) {
                                        Ok(()) => t3.base.toast("Exported"),
                                        Err(e) => t3.base.toast(&e.to_string()),
                                    }
                                }
                            },
                        );
                    }
                    Err(e) => t2.base.toast(&e.to_string()),
                });
            },
        );
    }

    fn import_device(&self) {
        let fd = gtk::FileDialog::builder().title("Import a device").build();
        let this = self.clone();
        fd.open(
            self.base.ctx.window().as_ref(),
            None::<&gio::Cancellable>,
            move |res| {
                let Ok(file) = res else { return };
                let Some(path) = file.path() else { return };
                let Ok(blob) = std::fs::read(&path) else {
                    this.base.toast("Could not read file");
                    return;
                };
                let pw = adw::PasswordEntryRow::builder().title("Passphrase").build();
                let lb = gtk::ListBox::new();
                lb.add_css_class("boxed-list");
                lb.append(&pw);
                let t2 = this.clone();
                widgets::alert(
                    Some(&this.base.toasts),
                    "Import a device",
                    "This replaces this device's current OMEMO identity and sessions.",
                    &[
                        ("cancel", "Cancel", adw::ResponseAppearance::Default),
                        ("import", "Import", adw::ResponseAppearance::Destructive),
                    ],
                    Some(&lb),
                    move |resp| {
                        if resp != "import" {
                            return;
                        }
                        let pass = pw.text().to_string();
                        let core = Arc::clone(&t2.base.ctx.core);
                        let aid = t2.account_id;
                        let own_j = t2.own_jid.clone();
                        let t3 = t2.clone();
                        t2.base.ctx.spawn_bg(
                            async move { core.omemo.import_device(aid, &own_j, &blob, &pass).await },
                            move |r| match r {
                                Ok(()) => {
                                    t3.base.toast("Device imported");
                                    t3.refresh();
                                }
                                Err(e) => t3.base.toast(&e.to_string()),
                            },
                        );
                    },
                );
            },
        );
    }

    fn import_trust(&self) {
        let fd = gtk::FileDialog::builder()
            .title("Import trust decisions")
            .build();
        let this = self.clone();
        fd.open(
            self.base.ctx.window().as_ref(),
            None::<&gio::Cancellable>,
            move |res| {
                let Ok(file) = res else { return };
                let Some(path) = file.path() else { return };
                let Ok(blob) = std::fs::read(&path) else {
                    this.base.toast("Could not read file");
                    return;
                };
                let pw = adw::PasswordEntryRow::builder().title("Passphrase").build();
                let lb = gtk::ListBox::new();
                lb.add_css_class("boxed-list");
                lb.append(&pw);
                let t2 = this.clone();
                widgets::alert(
                    Some(&this.base.toasts),
                    "Import trust decisions",
                    "Enter the file's passphrase",
                    &[
                        ("cancel", "Cancel", adw::ResponseAppearance::Default),
                        ("import", "Import", adw::ResponseAppearance::Suggested),
                    ],
                    Some(&lb),
                    move |resp| {
                        if resp != "import" {
                            return;
                        }
                        let pass = pw.text().to_string();
                        let core = Arc::clone(&t2.base.ctx.core);
                        let aid = t2.account_id;
                        let own_j = t2.own_jid.clone();
                        let t3 = t2.clone();
                        t2.base.ctx.spawn_bg(
                            async move { core.omemo.import_trust(aid, &own_j, &blob, &pass).await },
                            move |r| match r {
                                Ok(n) => {
                                    t3.base.toast(&format!("Imported {n} decisions"));
                                    t3.refresh();
                                }
                                Err(e) => t3.base.toast(&e.to_string()),
                            },
                        );
                    },
                );
            },
        );
    }
}
