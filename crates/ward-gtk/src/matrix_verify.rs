//! Interactive Matrix cross-device & user SAS Emoji verification dialog.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use gtk4::glib;
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::{CoreEvent, MatrixVerificationEvent};

use crate::context::AppContext;
use crate::dialogs::BaseDialog;

/// Open the interactive Matrix SAS Emoji verification dialog (outgoing).
pub fn show_verify_dialog(ctx: &Arc<AppContext>, account_id: i64, peer_user_id: Option<&str>) {
    show_verify_dialog_inner(ctx, account_id, peer_user_id, None, None, false);
}

/// Open the interactive Matrix SAS Emoji verification dialog targeting a specific device
/// (e.g. from the "New login. Was this you?" sidebar card), optionally auto-starting SAS.
pub fn show_verify_dialog_for_device(
    ctx: &Arc<AppContext>,
    account_id: i64,
    peer_user_id: &str,
    peer_device_id: &str,
    auto_start: bool,
) {
    show_verify_dialog_inner(
        ctx,
        account_id,
        Some(peer_user_id),
        Some(peer_device_id),
        None,
        auto_start,
    );
}

/// Automatically open the verification dialog when another device (e.g. Element X)
/// sends an incoming `m.key.verification.request`.
pub fn show_incoming_verify_dialog(ctx: &Arc<AppContext>, incoming: MatrixVerificationEvent) {
    let account_id = incoming.account_id;
    let peer = incoming.user_id.clone();
    show_verify_dialog_inner(ctx, account_id, Some(&peer), None, Some(incoming), false);
}

fn show_verify_dialog_inner(
    ctx: &Arc<AppContext>,
    account_id: i64,
    peer_user_id: Option<&str>,
    peer_device_id: Option<&str>,
    incoming: Option<MatrixVerificationEvent>,
    auto_start: bool,
) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        ctx.toast("Matrix account not found");
        return;
    };
    let target_user = incoming
        .as_ref()
        .map(|e| e.user_id.clone())
        .or_else(|| peer_user_id.filter(|s| !s.is_empty()).map(ToOwned::to_owned))
        .unwrap_or_else(|| acc.row.jid.clone());
    let target_dev_init = incoming
        .as_ref()
        .map(|e| e.device_id.clone())
        .or_else(|| peer_device_id.filter(|s| !s.is_empty()).map(ToOwned::to_owned))
        .unwrap_or_else(|| "*".to_string());

    let title = if incoming.is_some() {
        "Incoming Verification Request".to_string()
    } else if target_user == acc.row.jid {
        "Verify Another Device".to_string()
    } else {
        format!("Verify {target_user}")
    };

    let base = BaseDialog::new(Arc::clone(ctx), &title, None, 500, 560, false);

    let root = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(14)
        .margin_start(16)
        .margin_end(16)
        .margin_top(12)
        .margin_bottom(16)
        .build();

    let target_grp = adw::PreferencesGroup::builder()
        .title("Target User &amp; Device")
        .description("Verify with your own other Matrix device (e.g. Element X, Ward Android) or a contact using SAS emojis. Verified own devices are automatically cross-signed and receive encryption secrets.")
        .build();

    let user_row = adw::EntryRow::builder()
        .title("Matrix User ID")
        .text(&target_user)
        .editable(incoming.is_none())
        .build();
    target_grp.add(&user_row);

    let device_row = adw::EntryRow::builder()
        .title("Target Device ID (* for all other devices)")
        .text(&target_dev_init)
        .editable(incoming.is_none())
        .build();
    target_grp.add(&device_row);
    root.append(&target_grp);

    let sas_grp = adw::PreferencesGroup::builder()
        .title("Interactive SAS Emoji Verification")
        .build();

    let incoming_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .halign(gtk::Align::Center)
        .margin_top(6)
        .margin_bottom(6)
        .visible(incoming.is_some())
        .build();
    let incoming_lbl = gtk::Label::builder()
        .label(&if let Some(ref ev) = incoming {
            format!(
                "Device {} ({}) wants to verify this session.",
                ev.device_id, ev.user_id
            )
        } else {
            String::new()
        })
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    let incoming_btns = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();
    let decline_btn = gtk::Button::builder()
        .label("Decline")
        .css_classes(["destructive-action", "pill"])
        .build();
    let accept_btn = gtk::Button::builder()
        .label("Accept & Compare Emojis")
        .css_classes(["suggested-action", "pill"])
        .build();
    incoming_btns.append(&decline_btn);
    incoming_btns.append(&accept_btn);
    incoming_box.append(&incoming_lbl);
    incoming_box.append(&incoming_btns);
    sas_grp.add(&incoming_box);

    let start_sas_btn = gtk::Button::builder()
        .label("Start SAS Emoji Verification")
        .css_classes(["suggested-action", "pill"])
        .halign(gtk::Align::Center)
        .margin_top(6)
        .margin_bottom(6)
        .visible(incoming.is_none())
        .build();
    sas_grp.add(&start_sas_btn);

    let emoji_flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .min_children_per_line(3)
        .max_children_per_line(7)
        .row_spacing(8)
        .column_spacing(8)
        .homogeneous(true)
        .visible(false)
        .margin_top(8)
        .margin_bottom(8)
        .build();
    sas_grp.add(&emoji_flow);

    let decimal_lbl = gtk::Label::builder()
        .css_classes(["title-3", "monospace"])
        .halign(gtk::Align::Center)
        .visible(false)
        .build();
    sas_grp.add(&decimal_lbl);

    let action_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .halign(gtk::Align::Center)
        .margin_top(8)
        .visible(false)
        .build();
    let mismatch_btn = gtk::Button::builder()
        .label("They Don't Match")
        .css_classes(["destructive-action", "pill"])
        .build();
    let match_btn = gtk::Button::builder()
        .label("They Match")
        .css_classes(["suggested-action", "pill"])
        .build();
    action_box.append(&mismatch_btn);
    action_box.append(&match_btn);
    sas_grp.add(&action_box);

    let status_lbl = gtk::Label::builder()
        .css_classes(["dim-label", "caption"])
        .wrap(true)
        .halign(gtk::Align::Center)
        .justify(gtk::Justification::Center)
        .build();
    sas_grp.add(&status_lbl);

    let done_close_btn = gtk::Button::builder()
        .label("Done")
        .css_classes(["suggested-action", "pill"])
        .halign(gtk::Align::Center)
        .margin_top(6)
        .visible(false)
        .build();
    {
        let dlg_weak = base.dialog.downgrade();
        done_close_btn.connect_clicked(move |_| {
            if let Some(d) = dlg_weak.upgrade() {
                d.close();
            }
        });
    }
    sas_grp.add(&done_close_btn);
    root.append(&sas_grp);

    let root_grp = base.group("", "");
    root_grp.add(&root);

    let active_tx: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(
        incoming.as_ref().map(|e| e.transaction_id.clone()),
    ));

    // Accept incoming request
    {
        let ctx_c = Arc::clone(ctx);
        let tx_rc = Rc::clone(&active_tx);
        let in_box = incoming_box.clone();
        let sl = status_lbl.clone();
        accept_btn.connect_clicked(move |btn| {
            let Some(tx_id) = tx_rc.borrow().clone() else {
                return;
            };
            btn.set_sensitive(false);
            sl.set_text("Accepting request and exchanging ephemeral keys…");
            let core = Arc::clone(&ctx_c.core);
            let in_box_c = in_box.clone();
            let sl_c = sl.clone();
            let btn_c = btn.clone();
            ctx_c.spawn_bg(
                async move {
                    let Some(mx) = core.backends.get_matrix(account_id) else {
                        return Err("Matrix session offline".to_string());
                    };
                    mx.accept_sas_verification(&tx_id)
                        .await
                        .map_err(|e| e.to_string())
                },
                move |res| match res {
                    Ok(_) => {
                        in_box_c.set_visible(false);
                        sl_c.set_text("Waiting for the other device to exchange keys…");
                    }
                    Err(err) => {
                        btn_c.set_sensitive(true);
                        sl_c.set_text(&format!("Failed to accept: {err}"));
                    }
                },
            );
        });
    }

    // Decline incoming request
    {
        let ctx_c = Arc::clone(ctx);
        let tx_rc = Rc::clone(&active_tx);
        let dlg_weak = base.dialog.downgrade();
        decline_btn.connect_clicked(move |_| {
            if let Some(tx_id) = tx_rc.borrow_mut().take() {
                let core = Arc::clone(&ctx_c.core);
                ctx_c.spawn_bg(
                    async move {
                        if let Some(mx) = core.backends.get_matrix(account_id) {
                            let _ = mx.cancel_sas_verification(&tx_id, "m.user").await;
                        }
                    },
                    |_| {},
                );
            }
            if let Some(d) = dlg_weak.upgrade() {
                d.close();
            }
        });
    }

    // Start outgoing SAS verification
    {
        let ctx_c = Arc::clone(ctx);
        let ur = user_row.clone();
        let dr = device_row.clone();
        let sl = status_lbl.clone();
        let tx_rc = Rc::clone(&active_tx);
        start_sas_btn.connect_clicked(move |btn| {
            let target_u = ur.text().trim().to_string();
            let target_d = dr.text().trim().to_string();
            if target_u.is_empty() {
                ctx_c.toast("Enter a Matrix user ID");
                return;
            }
            btn.set_sensitive(false);
            sl.set_text("Sending verification request to peer device(s)…");
            let core = Arc::clone(&ctx_c.core);
            let btn_c = btn.clone();
            let sl_c = sl.clone();
            let tx_c = Rc::clone(&tx_rc);
            ctx_c.spawn_bg(
                async move {
                    let Some(mx) = core.backends.get_matrix(account_id) else {
                        return Err("Matrix session offline".to_string());
                    };
                    mx.start_sas_verification(&target_u, &target_d)
                        .await
                        .map_err(|e| e.to_string())
                },
                move |res| match res {
                    Ok(ev) => {
                        *tx_c.borrow_mut() = Some(ev.transaction_id);
                        sl_c.set_text("Verification request sent. Accept it on the other device to display emojis.");
                    }
                    Err(err) => {
                        btn_c.set_sensitive(true);
                        sl_c.set_text(&format!("Failed to send request: {err}"));
                    }
                },
            );
        });
    }

    // Confirm ("They Match")
    {
        let ctx_c = Arc::clone(ctx);
        let tx_rc = Rc::clone(&active_tx);
        let sl = status_lbl.clone();
        let mb = match_btn.clone();
        let mmb = mismatch_btn.clone();
        let done_btn_confirm = done_close_btn.clone();
        match_btn.connect_clicked(move |_| {
            let Some(tx_id) = tx_rc.borrow().clone() else {
                return;
            };
            mb.set_sensitive(false);
            mmb.set_sensitive(false);
            sl.set_text("Sending cryptographic MAC confirmation…");
            let core = Arc::clone(&ctx_c.core);
            let sl_c = sl.clone();
            let mb_c = mb.clone();
            let mmb_c = mmb.clone();
            let ctx_c_done = Arc::clone(&ctx_c);
            let done_c = done_btn_confirm.clone();
            ctx_c.spawn_bg(
                async move {
                    let Some(mx) = core.backends.get_matrix(account_id) else {
                        return Err("Matrix session offline".to_string());
                    };
                    mx.confirm_sas_verification(&tx_id)
                        .await
                        .map_err(|e| e.to_string())
                },
                move |res| match res {
                    Ok(ev) => {
                        if ev.phase == "VERIFIED" {
                            let has_ssk = ctx_c_done
                                .core
                                .backends
                                .get_matrix(account_id)
                                .is_some_and(|mx| mx.has_self_signing_private_key());
                            if has_ssk {
                                sl_c.set_text("Verified! Device is now trusted and cross-signed.");
                            } else {
                                sl_c.set_text("Verified locally. Unlock your Recovery Key (with Secret Storage enabled) to cross-sign new devices on your homeserver.");
                            }
                            done_c.set_visible(true);
                        } else {
                            sl_c.set_text("Confirmed! Waiting for the other device to tap 'They Match'…");
                        }
                    }
                    Err(err) => {
                        mb_c.set_sensitive(true);
                        mmb_c.set_sensitive(true);
                        sl_c.set_text(&format!("Confirmation failed: {err}"));
                    }
                },
            );
        });
    }

    // Mismatch ("They Don't Match")
    {
        let ctx_c = Arc::clone(ctx);
        let tx_rc = Rc::clone(&active_tx);
        let ab = action_box.clone();
        let sl = status_lbl.clone();
        mismatch_btn.connect_clicked(move |_| {
            if let Some(tx_id) = tx_rc.borrow_mut().take() {
                let core = Arc::clone(&ctx_c.core);
                ctx_c.spawn_bg(
                    async move {
                        if let Some(mx) = core.backends.get_matrix(account_id) {
                            let _ = mx.cancel_sas_verification(&tx_id, "m.mismatched_sas").await;
                        }
                    },
                    |_| {},
                );
            }
            ab.set_visible(false);
            sl.set_text("Verification cancelled (SAS mismatch).");
        });
    }

    // Live updates from CoreEvent::MatrixVerificationUpdated
    {
        let dlg_weak = base.dialog.downgrade();
        let tx_rc = Rc::clone(&active_tx);
        let dr = device_row.clone();
        let in_box = incoming_box.clone();
        let start_btn = start_sas_btn.clone();
        let ef = emoji_flow.clone();
        let dl = decimal_lbl.clone();
        let ab = action_box.clone();
        let mb = match_btn.clone();
        let mmb = mismatch_btn.clone();
        let sl = status_lbl.clone();
        let ctx_toast = Arc::clone(ctx);
        let done_ev = done_close_btn.clone();
        crate::runtime::subscribe_events(&ctx.rt, ctx.core.subscribe(), move |ev| {
            if dlg_weak.upgrade().is_none() {
                return glib::ControlFlow::Break;
            }
            if let CoreEvent::MatrixVerificationUpdated(vev) = ev
                && vev.account_id == account_id
                && tx_rc.borrow().as_deref() == Some(vev.transaction_id.as_str())
            {
                if !vev.device_id.is_empty() && vev.device_id != "*" {
                    dr.set_text(&vev.device_id);
                }
                match vev.phase.as_str() {
                    "STARTED" => {
                        in_box.set_visible(false);
                        start_btn.set_visible(false);
                        sl.set_text("Key exchange in progress…");
                    }
                    "EMOJIS_READY" => {
                        in_box.set_visible(false);
                        start_btn.set_visible(false);
                        while let Some(ch) = ef.first_child() {
                            ef.remove(&ch);
                        }
                        for (sym_str, desc_str) in &vev.emojis {
                            let tile = gtk::Box::builder()
                                .orientation(gtk::Orientation::Vertical)
                                .spacing(4)
                                .halign(gtk::Align::Center)
                                .margin_start(6)
                                .margin_end(6)
                                .margin_top(6)
                                .margin_bottom(6)
                                .build();
                            let sym = gtk::Label::builder()
                                .label(sym_str)
                                .css_classes(["title-1"])
                                .build();
                            let name = gtk::Label::builder()
                                .label(desc_str)
                                .css_classes(["caption"])
                                .build();
                            tile.append(&sym);
                            tile.append(&name);
                            ef.insert(&tile, -1);
                        }
                        if let Some((d1, d2, d3)) = vev.decimals {
                            dl.set_text(&format!("{d1}  {d2}  {d3}"));
                            dl.set_visible(true);
                        }
                        ef.set_visible(true);
                        mb.set_sensitive(true);
                        mmb.set_sensitive(true);
                        ab.set_visible(true);
                        sl.set_text("Verify that all 7 emojis match on the other device.");
                    }
                    "CONFIRMED" => {
                        mb.set_sensitive(false);
                        mmb.set_sensitive(false);
                        sl.set_text("Confirmed! Waiting for the other device…");
                    }
                    "VERIFIED" => {
                        ab.set_visible(false);
                        let has_ssk = ctx_toast
                            .core
                            .backends
                            .get_matrix(account_id)
                            .is_some_and(|mx| mx.has_self_signing_private_key());
                        if has_ssk {
                            sl.set_text("Verified! Device is now trusted and cross-signed.");
                        } else {
                            sl.set_text("Verified locally. Unlock your Recovery Key (with Secret Storage enabled) to cross-sign new devices on your homeserver.");
                        }
                        done_ev.set_visible(true);
                        ctx_toast.toast("Matrix device verified!");
                    }
                    "CANCELLED" => {
                        in_box.set_visible(false);
                        ab.set_visible(false);
                        start_btn.set_visible(true);
                        start_btn.set_sensitive(true);
                        done_ev.set_visible(true);
                        sl.set_text("Verification was cancelled by the other device.");
                    }
                    _ => {}
                }
            }
            glib::ControlFlow::Continue
        });
    }

    if auto_start && incoming.is_none() {
        start_sas_btn.emit_clicked();
    }

    base.present(ctx.window().as_ref());
}
