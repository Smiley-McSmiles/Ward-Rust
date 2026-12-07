//! Server administration dialog and step-by-step XEP-0050 Ad-Hoc Command runner.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_storage::util::domain_part;
use ward_xmpp::admin::{CommandStep, NoteKind};

use crate::context::AppContext;
use crate::dialogs::BaseDialog;
use crate::forms_view::FormView;
use crate::trust::show_share_dialog;
use crate::widgets;

fn stat_title(key: &str) -> &str {
    match key {
        "registeredusersnum" => "Registered users",
        "onlineusersnum" => "Online users",
        "activeusersnum" => "Active users",
        "uptime" => "Uptime",
        _ => key,
    }
}

pub fn show_admin_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    parent: Option<&gtk::Widget>,
) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        return;
    };
    let domain = domain_part(&acc.row.jid).to_string();
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        &format!("Administration of {domain}"),
        None,
        560,
        680,
        false,
    );

    let stats_grp = base.group("Overview", "");
    let inv_grp = base.group(
        "Invites",
        "Links that let someone create an account on this server",
    );
    let create_inv = adw::ButtonRow::builder()
        .title("Create an account invite")
        .start_icon_name("contact-new-symbolic")
        .build();
    let b_inv = base.clone();
    create_inv.connect_activated(move |_| {
        let core = Arc::clone(&b_inv.ctx.core);
        let b2 = b_inv.clone();
        b_inv.ctx.spawn_bg(
            async move {
                let sess = core
                    .sessions
                    .get(account_id)
                    .filter(|s| s.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                core.admin.create_invite(&sess, false).await
            },
            move |res| match res {
                Ok(link) => show_share_dialog(
                    Some(b2.toasts.upcast_ref::<gtk::Widget>()),
                    "Invite",
                    &link,
                    "Send this link to the person you invite. It works once.",
                ),
                Err(e) => b2.toast(&e.to_string()),
            },
        );
    });
    inv_grp.add(&create_inv);

    let users_grp = base.group("Users", "");
    let cmds_grp = base.group("Commands", "Everything the server lets administrators do");

    let core = Arc::clone(&ctx.core);
    let b_l = base.clone();
    let sg = stats_grp.clone();
    let ug = users_grp.clone();
    let cg = cmds_grp.clone();
    ctx.spawn_bg(
        async move {
            let sess = core
                .sessions
                .get(account_id)
                .filter(|s| s.online())
                .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
            let stats = core.admin.stats(&sess).await;
            let (users, kind) = core.admin.users(&sess).await;
            let cmds = core.admin.list_commands(&sess, None).await.unwrap_or_default();
            Ok::<_, ward_core::CoreError>((stats, users, kind, cmds))
        },
        move |res| match res {
            Ok((stats, users, kind, cmds)) => {
                if stats.is_empty() {
                    sg.set_description(Some(
                        "The server shares no numbers, or this account is not an admin",
                    ));
                } else {
                    for (k, v) in stats {
                        let r = adw::ActionRow::builder()
                            .title(stat_title(&k))
                            .subtitle(widgets::escape(&v))
                            .build();
                        r.add_css_class("property");
                        sg.add(&r);
                    }
                }
                if users.is_empty() {
                    ug.set_visible(false);
                } else {
                    if kind == "online" {
                        ug.set_description(Some("Online now"));
                    }
                    for jid in users.into_iter().take(200) {
                        ug.add(&adw::ActionRow::builder().title(widgets::escape(&jid)).build());
                    }
                }
                if cmds.is_empty() {
                    cg.set_description(Some("No commands are available to this account"));
                } else {
                    for (jid, node, name) in cmds {
                        let t = if name.is_empty() { &node } else { &name };
                        let row = adw::ActionRow::builder()
                            .title(widgets::escape(t))
                            .subtitle(&node)
                            .activatable(true)
                            .build();
                        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                        let b2 = b_l.clone();
                        let j_c = jid.clone();
                        let n_c = node.clone();
                        let t_c = t.to_string();
                        row.connect_activated(move |_| {
                            show_command_dialog(
                                Arc::clone(&b2.ctx),
                                account_id,
                                &j_c,
                                &n_c,
                                &t_c,
                                Some(b2.toasts.upcast_ref::<gtk::Widget>()),
                            );
                        });
                        cg.add(&row);
                    }
                }
            }
            Err(e) => b_l.toast(&e.to_string()),
        },
    );

    base.present(parent);
}

pub fn show_command_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    jid: &str,
    node: &str,
    title: &str,
    parent: Option<&gtk::Widget>,
) {
    let base = BaseDialog::new(
        Arc::clone(&ctx),
        if title.is_empty() { node } else { title },
        Some("Run"),
        560,
        640,
        false,
    );
    let content_grp: Rc<RefCell<adw::PreferencesGroup>> =
        Rc::new(RefCell::new(base.group("", "")));
    content_grp.borrow().add(&adw::Spinner::new());

    let step_rc: Rc<RefCell<Option<CommandStep>>> = Rc::new(RefCell::new(None));
    let form_rc: Rc<RefCell<Option<FormView>>> = Rc::new(RefCell::new(None));

    let render_step = {
        let b = base.clone();
        let cg = Rc::clone(&content_grp);
        let sr = Rc::clone(&step_rc);
        let fr = Rc::clone(&form_rc);
        move |step: CommandStep| {
            b.page.remove(&*cg.borrow());
            let new_g = b.group("", "");
            for n in &step.notes {
                let row = adw::ActionRow::builder()
                    .title(widgets::escape(&n.text))
                    .title_lines(0)
                    .build();
                if n.kind == NoteKind::Error {
                    row.add_css_class("error");
                }
                new_g.add(&row);
            }
            *fr.borrow_mut() = None;
            if let Some(ref form) = step.form {
                let fv = FormView::new(form, &[]);
                new_g.add(fv.widget());
                *fr.borrow_mut() = Some(fv);
            }
            if step.finished() {
                if let Some(ref btn) = b.action_button {
                    btn.set_label("Done");
                }
                if step.notes.is_empty() && step.form.is_none() {
                    new_g.add(&adw::ActionRow::builder().title("Done").build());
                }
            } else if let Some(ref btn) = b.action_button {
                let lbl = match step.default_action.as_str() {
                    "next" => "Next",
                    "complete" => "Finish",
                    _ => "Run",
                };
                btn.set_label(lbl);
            }
            *cg.borrow_mut() = new_g;
            *sr.borrow_mut() = Some(step);
        }
    };

    let core = Arc::clone(&ctx.core);
    let j_c = jid.to_string();
    let n_c = node.to_string();
    let b_s = base.clone();
    let rs1 = render_step.clone();
    ctx.spawn_bg(
        async move {
            let sess = core
                .sessions
                .get(account_id)
                .filter(|s| s.online())
                .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
            core.admin.execute(&sess, &j_c, &n_c).await
        },
        move |res| match res {
            Ok(step) => rs1(step),
            Err(e) => b_s.toast(&e.to_string()),
        },
    );

    if let Some(ref btn) = base.action_button {
        let b_a = base.clone();
        let sr = Rc::clone(&step_rc);
        let fr = Rc::clone(&form_rc);
        let rs2 = render_step.clone();
        btn.connect_clicked(move |_| {
            let Some(step) = sr.borrow().clone() else {
                return;
            };
            if step.finished() {
                b_a.close();
                return;
            }
            let form = fr.borrow().as_ref().map(|fv| fv.collect());
            b_a.busy(true);
            let core = Arc::clone(&b_a.ctx.core);
            let b2 = b_a.clone();
            let rs3 = rs2.clone();
            let act = if step.default_action.is_empty() {
                "execute".to_string()
            } else {
                step.default_action.clone()
            };
            b_a.ctx.spawn_bg(
                async move {
                    let sess = core
                        .sessions
                        .get(account_id)
                        .filter(|s| s.online())
                        .ok_or_else(|| {
                            ward_core::CoreError::NotConnected("Not connected".into())
                        })?;
                    core.admin
                        .advance(&sess, &step, &act, form.as_ref())
                        .await
                },
                move |res| {
                    b2.busy(false);
                    match res {
                        Ok(next) => rs3(next),
                        Err(e) => b2.toast(&e.to_string()),
                    }
                },
            );
        });
    }

    base.present(parent);
}
