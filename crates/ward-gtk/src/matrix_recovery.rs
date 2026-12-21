//! Matrix SSSS Recovery Key setup, unlock, and Megolm backup restore dialog.

use std::sync::Arc;

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::context::AppContext;
use crate::dialogs::BaseDialog;
use crate::widgets;

/// Open the Matrix SSSS Recovery Key setup / unlock dialog.
pub fn show_recovery_dialog(ctx: &Arc<AppContext>, account_id: i64) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        ctx.toast("Matrix account not found");
        return;
    };
    let base = BaseDialog::new(
        Arc::clone(ctx),
        &format!("Matrix Recovery Key · {}", acc.display_name()),
        None,
        500,
        540,
        false,
    );

    let root = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .margin_start(16)
        .margin_end(16)
        .margin_top(12)
        .margin_bottom(16)
        .build();

    // Unlock existing SSSS / key backup
    let unlock_grp = adw::PreferencesGroup::builder()
        .title("Unlock with Recovery Key")
        .description("Enter your 48-character SSSS Recovery Key (starts with Es…) or Security Passphrase to cross-sign this device and restore encrypted message history.")
        .build();

    let key_entry = adw::PasswordEntryRow::builder()
        .title("Recovery Key or Passphrase")
        .build();
    unlock_grp.add(&key_entry);

    let unlock_btn = gtk::Button::builder()
        .label("Unlock & Restore Keys")
        .css_classes(["suggested-action", "pill"])
        .halign(gtk::Align::Center)
        .margin_top(8)
        .build();
    unlock_grp.add(&unlock_btn);
    root.append(&unlock_grp);

    // Generate / set up new Recovery Key + Cross-Signing
    let setup_grp = adw::PreferencesGroup::builder()
        .title("Set Up New Recovery Key")
        .description("Generate a new SSSS Recovery Key, bootstrap cross-signing, and create a server-side encrypted key backup.")
        .build();

    let generated_lbl = gtk::Label::builder()
        .css_classes(["monospace", "caption"])
        .selectable(true)
        .wrap(true)
        .xalign(0.0)
        .visible(false)
        .margin_top(6)
        .margin_bottom(6)
        .build();
    setup_grp.add(&generated_lbl);

    let btn_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::Center)
        .margin_top(6)
        .build();
    let gen_btn = gtk::Button::builder()
        .label("Generate Recovery Key")
        .css_classes(["pill"])
        .build();
    let copy_btn = gtk::Button::builder()
        .label("Copy Key")
        .css_classes(["flat"])
        .visible(false)
        .build();
    btn_row.append(&gen_btn);
    btn_row.append(&copy_btn);
    setup_grp.add(&btn_row);
    root.append(&setup_grp);

    let status_lbl = gtk::Label::builder()
        .css_classes(["dim-label", "caption"])
        .wrap(true)
        .halign(gtk::Align::Center)
        .build();
    root.append(&status_lbl);

    let root_grp = base.group("", "");
    root_grp.add(&root);

    // Unlock handler
    {
        let ctx_c = Arc::clone(ctx);
        let ke = key_entry.clone();
        let sl = status_lbl.clone();
        let base_c = base.clone();
        unlock_btn.connect_clicked(move |btn| {
            let raw = ke.text().trim().to_string();
            if raw.is_empty() {
                ctx_c.toast("Enter your SSSS Recovery Key or passphrase");
                return;
            }
            btn.set_sensitive(false);
            sl.set_text("Unlocking SSSS, cross-signing this device & restoring room keys…");
            let core = Arc::clone(&ctx_c.core);
            let btn_c = btn.clone();
            let sl_c = sl.clone();
            let base_c2 = base_c.clone();
            let ctx_toast = Arc::clone(&ctx_c);

            ctx_c.spawn_bg(
                async move {
                    let Some(mx) = core.backends.get_matrix(account_id) else {
                        return Err("Matrix session is not active".to_string());
                    };
                    mx.unlock_recovery_key(&raw)
                        .await
                        .map_err(|e| e.to_string())
                },
                move |res| {
                    btn_c.set_sensitive(true);
                    match res {
                        Ok((restored, cross_signing_unlocked)) => {
                            tracing::info!(
                                account_id,
                                restored,
                                cross_signing_unlocked,
                                "Matrix recovery key unlocked"
                            );
                            let cs_status = if cross_signing_unlocked {
                                "cross-signing verified"
                            } else {
                                "backup keys only"
                            };
                            ctx_toast.toast(&format!(
                                "Recovery unlocked ({restored} room keys restored, {cs_status})"
                            ));
                            base_c2.close();
                        }
                        Err(e) => {
                            tracing::warn!(account_id, error = %e, "Matrix recovery key unlock failed");
                            sl_c.set_text(&format!("Failed to unlock: {e}"));
                        }
                    }
                },
            );
        });
    }

    // Generate & setup handler
    {
        let ctx_c = Arc::clone(ctx);
        let gl = generated_lbl.clone();
        let cb = copy_btn.clone();
        let sl = status_lbl.clone();
        gen_btn.connect_clicked(move |btn| {
            gl.set_visible(false);
            cb.set_visible(false);
            btn.set_sensitive(false);
            sl.set_text("Setting up Secret Storage & uploading encrypted keys…");

            let core = Arc::clone(&ctx_c.core);
            let btn_c = btn.clone();
            let sl_c = sl.clone();
            let gl_c = gl.clone();
            let cb_c = cb.clone();
            ctx_c.spawn_bg(
                async move {
                    let Some(mx) = core.backends.get_matrix(account_id) else {
                        return Err("Matrix session is not active".to_string());
                    };
                    mx.setup_recovery_key(None)
                        .await
                        .map(|r| r.recovery_key)
                        .map_err(|e| e.to_string())
                },
                move |res| {
                    btn_c.set_sensitive(true);
                    match res {
                        Ok(b58) => {
                            gl_c.set_text(&b58);
                            gl_c.set_visible(true);
                            cb_c.set_visible(true);
                            sl_c.set_text("Recovery key created & uploaded to Secret Storage. Save it somewhere safe!");
                        }
                        Err(e) => {
                            gl_c.set_visible(false);
                            cb_c.set_visible(false);
                            sl_c.set_text(&format!("Setup failed: {e}"));
                        }
                    }
                },
            );
        });
    }

    // Copy generated key
    {
        let gl = generated_lbl.clone();
        let ctx_c = Arc::clone(ctx);
        let root_c = root.clone();
        copy_btn.connect_clicked(move |_| {
            let txt = gl.text().to_string();
            if !txt.is_empty() {
                widgets::copy_text(&root_c, Some(&ctx_c), &txt, Some("Recovery key copied"));
            }
        });
    }

    base.present(ctx.window().as_ref());
}
