//! Server administration dialog: XEP-0050 Ad-Hoc Commands for XMPP and
//! Synapse Admin / Conduwuit `#admins:` / CS API administration for Matrix.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use ward_core::Protocol;
use ward_matrix::admin::{
    AdminCapabilities, CreateRegistrationTokenRequest, DeleteRoomRequest, UpsertSynapseUserRequest,
};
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

fn clear_groups(page: &adw::PreferencesPage, groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>) {
    for g in groups.borrow_mut().drain(..) {
        page.remove(&g);
    }
}

fn add_group(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    title: &str,
    description: &str,
) -> adw::PreferencesGroup {
    let g = base.group(title, description);
    groups.borrow_mut().push(g.clone());
    g
}

pub fn show_admin_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    parent: Option<&gtk::Widget>,
) {
    let accounts = ctx.core.accounts.list();
    let Some(initial_acc) = ctx
        .core
        .accounts
        .get(account_id)
        .or_else(|| accounts.first().cloned())
    else {
        return;
    };

    let base = BaseDialog::new(
        Arc::clone(&ctx),
        "Server Administration",
        None,
        620,
        720,
        false,
    );
    let dyn_groups: Rc<RefCell<Vec<adw::PreferencesGroup>>> = Rc::new(RefCell::new(Vec::new()));

    let load_account = {
        let b = base.clone();
        let dg = Rc::clone(&dyn_groups);
        move |aid: i64| {
            clear_groups(&b.page, &dg);
            let Some(acc) = b.ctx.core.accounts.get(aid) else {
                return;
            };
            if acc.row.protocol == Protocol::Matrix {
                let srv = acc
                    .row
                    .jid
                    .split_once(':')
                    .map(|(_, d)| d.to_string())
                    .unwrap_or_else(|| acc.row.jid.clone());
                b.dialog.set_title(&format!("Administration of {srv}"));
                build_matrix_admin(&b, &dg, aid, &srv);
            } else {
                let domain = domain_part(&acc.row.jid).to_string();
                b.dialog.set_title(&format!("Administration of {domain}"));
                build_xmpp_admin(&b, &dg, aid);
            }
        }
    };

    if accounts.len() > 1 {
        let sw_grp = base.group("", "");
        let labels: Vec<String> = accounts
            .iter()
            .map(|a| {
                let p = match a.row.protocol {
                    Protocol::Matrix => "Matrix",
                    Protocol::Xmpp => "XMPP",
                };
                format!("{} ({p})", a.display_name())
            })
            .collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let acc_row = adw::ComboRow::builder()
            .title("Account")
            .model(&gtk::StringList::new(&refs))
            .build();
        let init_pos = accounts
            .iter()
            .position(|a| a.row.id == initial_acc.row.id)
            .unwrap_or(0);
        acc_row.set_selected(init_pos as u32);
        let acc_ids: Vec<i64> = accounts.iter().map(|a| a.row.id).collect();
        let la = load_account.clone();
        acc_row.connect_selected_notify(move |r| {
            if let Some(&aid) = acc_ids.get(r.selected() as usize) {
                la(aid);
            }
        });
        sw_grp.add(&acc_row);
    }

    load_account(initial_acc.row.id);
    base.present(parent);
}

fn build_xmpp_admin(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    account_id: i64,
) {
    let stats_grp = add_group(base, groups, "Overview", "");
    let inv_grp = add_group(
        base,
        groups,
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

    let users_grp = add_group(base, groups, "Users", "");
    let cmds_grp = add_group(
        base,
        groups,
        "Commands",
        "Everything the server lets administrators do",
    );

    let core = Arc::clone(&base.ctx.core);
    let b_l = base.clone();
    let sg = stats_grp.clone();
    let ug = users_grp.clone();
    let cg = cmds_grp.clone();
    base.ctx.spawn_bg(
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
                            .title(widgets::escape(&stat_title(&k)))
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
                            .subtitle(widgets::escape(&node))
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
}

fn build_matrix_admin(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    account_id: i64,
    server_name: &str,
) {
    let ver_grp = add_group(
        base,
        groups,
        "Server Version &amp; Capabilities",
        &format!("Detecting capabilities for {server_name}…"),
    );
    let sp = adw::Spinner::new();
    ver_grp.add(&sp);

    let core = Arc::clone(&base.ctx.core);
    let b_l = base.clone();
    let dg_l = Rc::clone(groups);
    let vg = ver_grp.clone();
    let srv_c = server_name.to_string();
    base.ctx.spawn_bg(
        async move {
            let mx = core
                .backends
                .get_matrix(account_id)
                .filter(|m| m.online())
                .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
            let caps = mx.detect_admin_capabilities().await?;
            Ok::<AdminCapabilities, ward_core::CoreError>(caps)
        },
        move |res| {
            vg.remove(&sp);
            match res {
                Ok(caps) => {
                    populate_matrix_admin(&b_l, &dg_l, &vg, account_id, &srv_c, caps);
                }
                Err(e) => {
                    vg.set_description(Some(&e.to_string()));
                    b_l.toast(&e.to_string());
                }
            }
        },
    );
}

fn populate_matrix_admin(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    ver_grp: &adw::PreferencesGroup,
    account_id: i64,
    server_name: &str,
    caps: AdminCapabilities,
) {
    let mut modes = Vec::new();
    if caps.synapse_admin {
        modes.push("Synapse Admin API");
    }
    if caps.conduwuit_admin_room.is_some() {
        modes.push("Conduwuit/Tuwunel #admins: room");
    }
    if modes.is_empty() {
        modes.push("Matrix Client-Server API");
    }
    ver_grp.set_description(Some(&format!("{server_name} · {}", modes.join(" + "))));

    let mode_row = adw::ActionRow::builder()
        .title("Admin Mode")
        .subtitle(widgets::escape(&modes.join(", ")))
        .build();
    mode_row.add_css_class("property");
    ver_grp.add(&mode_row);

    if let Some(ref sv) = caps.synapse_server_version {
        let sub = match caps.synapse_python_version.as_deref() {
            Some(pv) if !pv.is_empty() => format!("Synapse {sv} (Python {pv})"),
            _ => format!("Synapse {sv}"),
        };
        let r = adw::ActionRow::builder()
            .title("Server Version")
            .subtitle(widgets::escape(&sub))
            .build();
        r.add_css_class("property");
        ver_grp.add(&r);
    }

    if let Some(ref vers) = caps.versions
        && !vers.versions.is_empty()
    {
        let r = adw::ActionRow::builder()
            .title("Matrix Spec Versions")
            .subtitle(widgets::escape(&vers.versions.join(", ")))
            .build();
        r.add_css_class("property");
        ver_grp.add(&r);
    }

    if let Some(ref mc) = caps.media_config
        && let Some(sz) = mc.upload_size
    {
        let r = adw::ActionRow::builder()
            .title("Max Media Upload")
            .subtitle(widgets::human_size(sz))
            .build();
        r.add_css_class("property");
        ver_grp.add(&r);
    }

    if let Some(ref cb) = caps.capabilities
        && let Some(def) = cb
            .capabilities
            .get("m.room_versions")
            .and_then(|v| v.get("default"))
            .and_then(|v| v.as_str())
    {
        let r = adw::ActionRow::builder()
            .title("Default Room Version")
            .subtitle(widgets::escape(def))
            .build();
        r.add_css_class("property");
        ver_grp.add(&r);
    }

    // 1. Conduwuit / Tuwunel #admins: interactive command runner
    if let Some(ref admin_room_id) = caps.conduwuit_admin_room {
        build_admin_room_runner(base, groups, account_id, admin_room_id);
    }

    // 2. Synapse Registration Tokens
    if caps.synapse_admin {
        build_registration_tokens_section(base, groups, account_id);
    }

    // 3. Users & Whois (Whois works on CS API; list/create/reset/deactivate on Synapse Admin)
    build_matrix_users_section(base, groups, account_id, caps.synapse_admin);

    // 4. Synapse Rooms, Server Notice, Media Cache & Federation
    if caps.synapse_admin {
        build_matrix_rooms_section(base, groups, account_id);
        build_matrix_maintenance_section(base, groups, account_id);
        build_matrix_federation_section(base, groups, account_id);
    }
}

fn build_admin_room_runner(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    account_id: i64,
    admin_room_id: &str,
) {
    let grp = add_group(
        base,
        groups,
        "#admins: Command Runner",
        &format!("Interactive admin commands in {admin_room_id}"),
    );

    let cmd_entry = adw::EntryRow::builder().title("Command (e.g. !admin server uptime)").build();
    let run_btn = gtk::Button::builder()
        .label("Run")
        .valign(gtk::Align::Center)
        .build();
    run_btn.add_css_class("suggested-action");
    cmd_entry.add_suffix(&run_btn);
    grp.add(&cmd_entry);

    let quick_box = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(4)
        .row_spacing(4)
        .column_spacing(4)
        .margin_top(6)
        .margin_bottom(6)
        .build();
    for quick in [
        "!admin server uptime",
        "!admin users list-users",
        "!admin rooms list-rooms",
        "!admin registration-tokens list",
        "!help",
    ] {
        let btn = gtk::Button::with_label(quick);
        btn.add_css_class("pill");
        let ce = cmd_entry.clone();
        btn.connect_clicked(move |_| ce.set_text(quick));
        quick_box.insert(&btn, -1);
    }
    grp.add(&quick_box);

    let out_view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    out_view.buffer().set_text("Command output will appear here.");
    let sc = gtk::ScrolledWindow::builder()
        .min_content_height(120)
        .max_content_height(240)
        .child(&out_view)
        .build();
    grp.add(&sc);

    let exec_cmd = {
        let b = base.clone();
        let ce = cmd_entry.clone();
        let ov = out_view.clone();
        let rid = admin_room_id.to_string();
        move || {
            let cmd = ce.text().trim().to_string();
            if cmd.is_empty() {
                return;
            }
            ov.buffer().set_text("Running command…");
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let rid2 = rid.clone();
            let ov2 = ov.clone();
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(account_id)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.send_admin_room_command(&rid2, &cmd).await
                },
                move |res| match res {
                    Ok(r) => {
                        let txt = r
                            .response_body
                            .unwrap_or_else(|| format!("Sent (event {}), no reply within timeout.", r.request_event_id));
                        ov2.buffer().set_text(&txt);
                    }
                    Err(e) => {
                        ov2.buffer().set_text(&e.to_string());
                        b2.toast(&e.to_string());
                    }
                },
            );
        }
    };
    let ec1 = exec_cmd.clone();
    run_btn.connect_clicked(move |_| ec1());
    cmd_entry.connect_entry_activated(move |_| exec_cmd());
}

fn build_registration_tokens_section(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    account_id: i64,
) {
    let grp = add_group(
        base,
        groups,
        "Registration Tokens",
        "Create, share, or revoke Synapse registration tokens",
    );
    let create_row = adw::ButtonRow::builder()
        .title("Create Registration Token")
        .start_icon_name("list-add-symbolic")
        .build();
    grp.add(&create_row);

    let token_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let reload: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let reload_fn = {
        let b = base.clone();
        let g = grp.clone();
        let tr = Rc::clone(&token_rows);
        let rl_ref = Rc::clone(&reload);
        Rc::new(move || {
            for r in tr.borrow_mut().drain(..) {
                g.remove(&r);
            }
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let g2 = g.clone();
            let tr2 = Rc::clone(&tr);
            let rl2 = Rc::clone(&rl_ref);
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(account_id)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.synapse_list_registration_tokens(Some(true)).await
                },
                move |res| match res {
                    Ok(resp) => {
                        for tok in resp.registration_tokens {
                            let uses = match tok.uses_allowed {
                                Some(max) => format!("{}/{max} uses", tok.completed),
                                None => format!("{} uses (unlimited)", tok.completed),
                            };
                            let row = adw::ActionRow::builder()
                                .title(widgets::escape(&tok.token))
                                .subtitle(widgets::escape(&uses))
                                .build();

                            let share_btn = gtk::Button::builder()
                                .icon_name("emblem-shared-symbolic")
                                .valign(gtk::Align::Center)
                                .tooltip_text("Share token")
                                .build();
                            share_btn.add_css_class("flat");
                            let b3 = b2.clone();
                            let t_s = tok.token.clone();
                            share_btn.connect_clicked(move |_| {
                                show_share_dialog(
                                    Some(b3.toasts.upcast_ref::<gtk::Widget>()),
                                    "Registration Token",
                                    &t_s,
                                    "Share this token to allow registration on your Matrix homeserver.",
                                );
                            });
                            row.add_suffix(&share_btn);

                            let rev_btn = gtk::Button::builder()
                                .icon_name("user-trash-symbolic")
                                .valign(gtk::Align::Center)
                                .tooltip_text("Revoke token")
                                .build();
                            rev_btn.add_css_class("flat");
                            rev_btn.add_css_class("error");
                            let b4 = b2.clone();
                            let t_d = tok.token.clone();
                            let rl3 = Rc::clone(&rl2);
                            rev_btn.connect_clicked(move |_| {
                                let core = Arc::clone(&b4.ctx.core);
                                let td = t_d.clone();
                                let b5 = b4.clone();
                                let rl4 = Rc::clone(&rl3);
                                b4.ctx.spawn_bg(
                                    async move {
                                        let mx = core
                                            .backends
                                            .get_matrix(account_id)
                                            .filter(|m| m.online())
                                            .ok_or_else(|| {
                                                ward_core::CoreError::NotConnected("Not connected".into())
                                            })?;
                                        mx.synapse_delete_registration_token(&td).await
                                    },
                                    move |r| match r {
                                        Ok(()) => {
                                            b5.toast("Token revoked");
                                            if let Some(f) = rl4.borrow().as_ref() {
                                                f();
                                            }
                                        }
                                        Err(e) => b5.toast(&e.to_string()),
                                    },
                                );
                            });
                            row.add_suffix(&rev_btn);
                            g2.add(&row);
                            tr2.borrow_mut().push(row.upcast());
                        }
                    }
                    Err(e) => b2.toast(&e.to_string()),
                },
            );
        })
    };
    *reload.borrow_mut() = Some(Rc::clone(&reload_fn) as Rc<dyn Fn()>);
    reload_fn();

    {
        let b = base.clone();
        let rl = Rc::clone(&reload);
        create_row.connect_activated(move |_| {
            let uses_entry = gtk::Entry::builder()
                .placeholder_text("Max uses (e.g. 1, blank = unlimited)")
                .build();
            let uses_c = uses_entry.clone();
            let b2 = b.clone();
            let rl2 = Rc::clone(&rl);
            widgets::alert(
                Some(b.toasts.upcast_ref::<gtk::Widget>()),
                "Create Registration Token",
                "Optionally limit how many times this token can be used.",
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("create", "Create", adw::ResponseAppearance::Suggested),
                ],
                Some(uses_entry.upcast_ref::<gtk::Widget>()),
                move |resp| {
                    if resp == "create" {
                        let uses_allowed = uses_c.text().trim().parse::<u64>().ok();
                        let core = Arc::clone(&b2.ctx.core);
                        let b3 = b2.clone();
                        let rl3 = Rc::clone(&rl2);
                        b2.ctx.spawn_bg(
                            async move {
                                let mx = core
                                    .backends
                                    .get_matrix(account_id)
                                    .filter(|m| m.online())
                                    .ok_or_else(|| {
                                        ward_core::CoreError::NotConnected("Not connected".into())
                                    })?;
                                let req = CreateRegistrationTokenRequest {
                                    token: None,
                                    uses_allowed,
                                    expiry_time: None,
                                    length: Some(16),
                                };
                                mx.synapse_create_registration_token(&req).await
                            },
                            move |r| match r {
                                Ok(tok) => {
                                    show_share_dialog(
                                        Some(b3.toasts.upcast_ref::<gtk::Widget>()),
                                        "Registration Token",
                                        &tok.token,
                                        "Share this token to allow registration.",
                                    );
                                    if let Some(f) = rl3.borrow().as_ref() {
                                        f();
                                    }
                                }
                                Err(e) => b3.toast(&e.to_string()),
                            },
                        );
                    }
                },
            );
        });
    }
}

fn show_whois_popup(base: &BaseDialog, account_id: i64, user_id: &str) {
    let core = Arc::clone(&base.ctx.core);
    let b2 = base.clone();
    let uid = user_id.to_string();
    base.ctx.spawn_bg(
        async move {
            let mx = core
                .backends
                .get_matrix(account_id)
                .filter(|m| m.online())
                .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
            mx.whois(&uid).await
        },
        move |res| match res {
            Ok(w) => {
                let mut lines = Vec::new();
                for (dev, info) in w.devices {
                    for s in info.sessions {
                        for c in s.connections {
                            let ip = c.ip.as_deref().unwrap_or("?");
                            let ua = c.user_agent.as_deref().unwrap_or("?");
                            lines.push(format!("{dev}: {ip} · {ua}"));
                        }
                    }
                }
                let body = if lines.is_empty() {
                    "No active sessions reported.".to_string()
                } else {
                    lines.join("\n")
                };
                widgets::alert(
                    Some(b2.toasts.upcast_ref::<gtk::Widget>()),
                    "Whois",
                    &body,
                    &[("ok", "OK", adw::ResponseAppearance::Default)],
                    None::<&gtk::Widget>,
                    |_| {},
                );
            }
            Err(e) => b2.toast(&e.to_string()),
        },
    );
}

fn build_matrix_users_section(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    account_id: i64,
    synapse_admin: bool,
) {
    let grp = add_group(base, groups, "Users", "");

    let whois_row = adw::EntryRow::builder()
        .title("Whois User (@user:server)")
        .build();
    let whois_btn = gtk::Button::builder()
        .label("Lookup")
        .valign(gtk::Align::Center)
        .build();
    whois_row.add_suffix(&whois_btn);
    {
        let b = base.clone();
        let wr = whois_row.clone();
        whois_btn.connect_clicked(move |_| {
            let u = wr.text().trim().to_string();
            if u.is_empty() {
                return;
            }
            show_whois_popup(&b, account_id, &u);
        });
    }
    grp.add(&whois_row);

    if !synapse_admin {
        return;
    }

    let create_user_btn = adw::ButtonRow::builder()
        .title("Create / Update User")
        .start_icon_name("contact-new-symbolic")
        .build();
    grp.add(&create_user_btn);

    let search_row = adw::EntryRow::builder()
        .title("Search Users")
        .build();
    let search_btn = gtk::Button::builder()
        .icon_name("system-search-symbolic")
        .valign(gtk::Align::Center)
        .build();
    search_btn.add_css_class("flat");
    search_row.add_suffix(&search_btn);
    grp.add(&search_row);

    let user_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let load_users: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let load_users_fn = {
        let b = base.clone();
        let g = grp.clone();
        let sr = search_row.clone();
        let ur = Rc::clone(&user_rows);
        let lu_ref = Rc::clone(&load_users);
        Rc::new(move || {
            for r in ur.borrow_mut().drain(..) {
                g.remove(&r);
            }
            let q = sr.text().trim().to_string();
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let g2 = g.clone();
            let ur2 = Rc::clone(&ur);
            let lu2 = Rc::clone(&lu_ref);
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(account_id)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.synapse_list_users((!q.is_empty()).then_some(q.as_str()), Some(30), None, None, None)
                        .await
                },
                move |res| match res {
                    Ok(resp) => {
                        for u in resp.users {
                            let mut tags = Vec::new();
                            if u.admin != 0 {
                                tags.push("admin");
                            }
                            if u.deactivated != 0 {
                                tags.push("deactivated");
                            }
                            let sub = match u.displayname.as_deref() {
                                Some(dn) if !dn.is_empty() => {
                                    if tags.is_empty() {
                                        dn.to_string()
                                    } else {
                                        format!("{dn} · {}", tags.join(", "))
                                    }
                                }
                                _ => tags.join(", "),
                            };
                            let row = adw::ActionRow::builder()
                                .title(widgets::escape(&u.name))
                                .subtitle(widgets::escape(&sub))
                                .build();

                            let w_btn = gtk::Button::builder()
                                .icon_name("dialog-information-symbolic")
                                .valign(gtk::Align::Center)
                                .tooltip_text("Whois")
                                .build();
                            w_btn.add_css_class("flat");
                            let bw = b2.clone();
                            let uw = u.name.clone();
                            w_btn.connect_clicked(move |_| show_whois_popup(&bw, account_id, &uw));
                            row.add_suffix(&w_btn);

                            let pw_btn = gtk::Button::builder()
                                .icon_name("dialog-password-symbolic")
                                .valign(gtk::Align::Center)
                                .tooltip_text("Reset Password")
                                .build();
                            pw_btn.add_css_class("flat");
                            {
                                let bp = b2.clone();
                                let up = u.name.clone();
                                pw_btn.connect_clicked(move |_| {
                                    let pw_e = gtk::PasswordEntry::builder()
                                        .placeholder_text("New password")
                                        .show_peek_icon(true)
                                        .build();
                                    let pw_c = pw_e.clone();
                                    let bp2 = bp.clone();
                                    let up2 = up.clone();
                                    widgets::alert(
                                        Some(bp.toasts.upcast_ref::<gtk::Widget>()),
                                        "Reset Password",
                                        &format!("Set a new password for {up}."),
                                        &[
                                            ("cancel", "Cancel", adw::ResponseAppearance::Default),
                                            ("reset", "Reset", adw::ResponseAppearance::Suggested),
                                        ],
                                        Some(pw_e.upcast_ref::<gtk::Widget>()),
                                        move |resp| {
                                            if resp == "reset" {
                                                let np = pw_c.text().to_string();
                                                if np.is_empty() {
                                                    return;
                                                }
                                                let core = Arc::clone(&bp2.ctx.core);
                                                let bp3 = bp2.clone();
                                                let up3 = up2.clone();
                                                bp2.ctx.spawn_bg(
                                                    async move {
                                                        let mx = core
                                                            .backends
                                                            .get_matrix(account_id)
                                                            .filter(|m| m.online())
                                                            .ok_or_else(|| {
                                                                ward_core::CoreError::NotConnected(
                                                                    "Not connected".into(),
                                                                )
                                                            })?;
                                                        mx.synapse_reset_password(&up3, &np, true).await
                                                    },
                                                    move |r| match r {
                                                        Ok(()) => bp3.toast("Password reset"),
                                                        Err(e) => bp3.toast(&e.to_string()),
                                                    },
                                                );
                                            }
                                        },
                                    );
                                });
                            }
                            row.add_suffix(&pw_btn);

                            let deact_btn = gtk::Button::builder()
                                .icon_name("user-trash-symbolic")
                                .valign(gtk::Align::Center)
                                .tooltip_text("Deactivate user")
                                .build();
                            deact_btn.add_css_class("flat");
                            deact_btn.add_css_class("error");
                            {
                                let bd = b2.clone();
                                let ud = u.name.clone();
                                let lu3 = Rc::clone(&lu2);
                                deact_btn.connect_clicked(move |_| {
                                    let bd2 = bd.clone();
                                    let ud2 = ud.clone();
                                    let lu4 = Rc::clone(&lu3);
                                    widgets::alert(
                                        Some(bd.toasts.upcast_ref::<gtk::Widget>()),
                                        "Deactivate User?",
                                        &format!("Deactivate {ud}? This cannot be undone."),
                                        &[
                                            ("cancel", "Cancel", adw::ResponseAppearance::Default),
                                            ("deact", "Deactivate", adw::ResponseAppearance::Destructive),
                                        ],
                                        None::<&gtk::Widget>,
                                        move |resp| {
                                            if resp == "deact" {
                                                let core = Arc::clone(&bd2.ctx.core);
                                                let bd3 = bd2.clone();
                                                let ud3 = ud2.clone();
                                                let lu5 = Rc::clone(&lu4);
                                                bd2.ctx.spawn_bg(
                                                    async move {
                                                        let mx = core
                                                            .backends
                                                            .get_matrix(account_id)
                                                            .filter(|m| m.online())
                                                            .ok_or_else(|| {
                                                                ward_core::CoreError::NotConnected(
                                                                    "Not connected".into(),
                                                                )
                                                            })?;
                                                        mx.synapse_deactivate_user(&ud3, false).await
                                                    },
                                                    move |r| match r {
                                                        Ok(()) => {
                                                            bd3.toast("User deactivated");
                                                            if let Some(f) = lu5.borrow().as_ref() {
                                                                f();
                                                            }
                                                        }
                                                        Err(e) => bd3.toast(&e.to_string()),
                                                    },
                                                );
                                            }
                                        },
                                    );
                                });
                            }
                            row.add_suffix(&deact_btn);
                            g2.add(&row);
                            ur2.borrow_mut().push(row.upcast());
                        }
                    }
                    Err(e) => b2.toast(&e.to_string()),
                },
            );
        })
    };
    *load_users.borrow_mut() = Some(Rc::clone(&load_users_fn) as Rc<dyn Fn()>);
    load_users_fn();

    {
        let lu = Rc::clone(&load_users);
        search_btn.connect_clicked(move |_| {
            if let Some(f) = lu.borrow().as_ref() {
                f();
            }
        });
        let lu2 = Rc::clone(&load_users);
        search_row.connect_entry_activated(move |_| {
            if let Some(f) = lu2.borrow().as_ref() {
                f();
            }
        });
    }

    {
        let b = base.clone();
        let lu = Rc::clone(&load_users);
        create_user_btn.connect_activated(move |_| {
            let box_ = gtk::Box::new(gtk::Orientation::Vertical, 6);
            let uid_e = gtk::Entry::builder().placeholder_text("@user:server").build();
            let pw_e = gtk::PasswordEntry::builder()
                .placeholder_text("Password")
                .show_peek_icon(true)
                .build();
            let dn_e = gtk::Entry::builder()
                .placeholder_text("Display name (optional)")
                .build();
            let adm_c = gtk::CheckButton::with_label("Server administrator");
            box_.append(&uid_e);
            box_.append(&pw_e);
            box_.append(&dn_e);
            box_.append(&adm_c);

            let uid_c = uid_e.clone();
            let pw_c = pw_e.clone();
            let dn_c = dn_e.clone();
            let adm_cc = adm_c.clone();
            let b2 = b.clone();
            let lu2 = Rc::clone(&lu);
            widgets::alert(
                Some(b.toasts.upcast_ref::<gtk::Widget>()),
                "Create / Update User",
                "Enter the Matrix user ID and account details.",
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("save", "Save", adw::ResponseAppearance::Suggested),
                ],
                Some(box_.upcast_ref::<gtk::Widget>()),
                move |resp| {
                    if resp == "save" {
                        let uid = uid_c.text().trim().to_string();
                        if !uid.starts_with('@') || !uid.contains(':') {
                            b2.toast("Enter @user:server");
                            return;
                        }
                        let pw = pw_c.text().to_string();
                        let dn = dn_c.text().trim().to_string();
                        let is_adm = adm_cc.is_active();
                        let core = Arc::clone(&b2.ctx.core);
                        let b3 = b2.clone();
                        let lu3 = Rc::clone(&lu2);
                        b2.ctx.spawn_bg(
                            async move {
                                let mx = core
                                    .backends
                                    .get_matrix(account_id)
                                    .filter(|m| m.online())
                                    .ok_or_else(|| {
                                        ward_core::CoreError::NotConnected("Not connected".into())
                                    })?;
                                let req = UpsertSynapseUserRequest {
                                    password: (!pw.is_empty()).then_some(pw),
                                    displayname: (!dn.is_empty()).then_some(dn),
                                    avatar_url: None,
                                    admin: Some(is_adm),
                                    deactivated: Some(false),
                                    user_type: None,
                                    threepids: None,
                                };
                                mx.synapse_upsert_user(&uid, &req).await
                            },
                            move |r| match r {
                                Ok(_) => {
                                    b3.toast("User saved");
                                    if let Some(f) = lu3.borrow().as_ref() {
                                        f();
                                    }
                                }
                                Err(e) => b3.toast(&e.to_string()),
                            },
                        );
                    }
                },
            );
        });
    }
}

fn build_matrix_rooms_section(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    account_id: i64,
) {
    let grp = add_group(base, groups, "Rooms", "List, promote room admin, or delete rooms");
    let search_row = adw::EntryRow::builder().title("Search Rooms").build();
    let search_btn = gtk::Button::builder()
        .icon_name("system-search-symbolic")
        .valign(gtk::Align::Center)
        .build();
    search_btn.add_css_class("flat");
    search_row.add_suffix(&search_btn);
    grp.add(&search_row);

    let room_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let load_rooms: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let load_rooms_fn = {
        let b = base.clone();
        let g = grp.clone();
        let sr = search_row.clone();
        let rr = Rc::clone(&room_rows);
        let lr_ref = Rc::clone(&load_rooms);
        Rc::new(move || {
            for r in rr.borrow_mut().drain(..) {
                g.remove(&r);
            }
            let q = sr.text().trim().to_string();
            let core = Arc::clone(&b.ctx.core);
            let b2 = b.clone();
            let g2 = g.clone();
            let rr2 = Rc::clone(&rr);
            let lr2 = Rc::clone(&lr_ref);
            b.ctx.spawn_bg(
                async move {
                    let mx = core
                        .backends
                        .get_matrix(account_id)
                        .filter(|m| m.online())
                        .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                    mx.synapse_list_rooms((!q.is_empty()).then_some(q.as_str()), Some(30), None)
                        .await
                },
                move |res| match res {
                    Ok(resp) => {
                        for rm in resp.rooms {
                            let title = rm
                                .name
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .or(rm.canonical_alias.as_deref())
                                .unwrap_or(&rm.room_id);
                            let sub = format!("{} · {} members", rm.room_id, rm.joined_members);
                            let row = adw::ActionRow::builder()
                                .title(widgets::escape(title))
                                .subtitle(widgets::escape(&sub))
                                .build();

                            let adm_btn = gtk::Button::builder()
                                .icon_name("avatar-default-symbolic")
                                .valign(gtk::Align::Center)
                                .tooltip_text("Make Room Admin")
                                .build();
                            adm_btn.add_css_class("flat");
                            {
                                let ba = b2.clone();
                                let rid = rm.room_id.clone();
                                adm_btn.connect_clicked(move |_| {
                                    let ue = gtk::Entry::builder()
                                        .placeholder_text("@user:server")
                                        .build();
                                    let ue_c = ue.clone();
                                    let ba2 = ba.clone();
                                    let rid2 = rid.clone();
                                    widgets::alert(
                                        Some(ba.toasts.upcast_ref::<gtk::Widget>()),
                                        "Make Room Admin",
                                        &format!("Grant admin power level in {rid}."),
                                        &[
                                            ("cancel", "Cancel", adw::ResponseAppearance::Default),
                                            ("ok", "Promote", adw::ResponseAppearance::Suggested),
                                        ],
                                        Some(ue.upcast_ref::<gtk::Widget>()),
                                        move |resp| {
                                            if resp == "ok" {
                                                let uid = ue_c.text().trim().to_string();
                                                if uid.is_empty() {
                                                    return;
                                                }
                                                let core = Arc::clone(&ba2.ctx.core);
                                                let ba3 = ba2.clone();
                                                let rid3 = rid2.clone();
                                                ba2.ctx.spawn_bg(
                                                    async move {
                                                        let mx = core
                                                            .backends
                                                            .get_matrix(account_id)
                                                            .filter(|m| m.online())
                                                            .ok_or_else(|| {
                                                                ward_core::CoreError::NotConnected(
                                                                    "Not connected".into(),
                                                                )
                                                            })?;
                                                        mx.synapse_make_room_admin(&rid3, &uid).await
                                                    },
                                                    move |r| match r {
                                                        Ok(()) => ba3.toast("User promoted to room admin"),
                                                        Err(e) => ba3.toast(&e.to_string()),
                                                    },
                                                );
                                            }
                                        },
                                    );
                                });
                            }
                            row.add_suffix(&adm_btn);

                            let del_btn = gtk::Button::builder()
                                .icon_name("user-trash-symbolic")
                                .valign(gtk::Align::Center)
                                .tooltip_text("Delete Room")
                                .build();
                            del_btn.add_css_class("flat");
                            del_btn.add_css_class("error");
                            {
                                let bd = b2.clone();
                                let rid = rm.room_id.clone();
                                let lr3 = Rc::clone(&lr2);
                                del_btn.connect_clicked(move |_| {
                                    let bd2 = bd.clone();
                                    let rid2 = rid.clone();
                                    let lr4 = Rc::clone(&lr3);
                                    widgets::alert(
                                        Some(bd.toasts.upcast_ref::<gtk::Widget>()),
                                        "Delete Room?",
                                        &format!("Purge and shut down {rid}?"),
                                        &[
                                            ("cancel", "Cancel", adw::ResponseAppearance::Default),
                                            ("del", "Delete", adw::ResponseAppearance::Destructive),
                                        ],
                                        None::<&gtk::Widget>,
                                        move |resp| {
                                            if resp == "del" {
                                                let core = Arc::clone(&bd2.ctx.core);
                                                let bd3 = bd2.clone();
                                                let rid3 = rid2.clone();
                                                let lr5 = Rc::clone(&lr4);
                                                bd2.ctx.spawn_bg(
                                                    async move {
                                                        let mx = core
                                                            .backends
                                                            .get_matrix(account_id)
                                                            .filter(|m| m.online())
                                                            .ok_or_else(|| {
                                                                ward_core::CoreError::NotConnected(
                                                                    "Not connected".into(),
                                                                )
                                                            })?;
                                                        let req = DeleteRoomRequest {
                                                            new_room_user_id: None,
                                                            room_name: None,
                                                            message: Some("Room deleted by administrator".into()),
                                                            block: false,
                                                            purge: true,
                                                        };
                                                        mx.synapse_delete_room(&rid3, &req).await
                                                    },
                                                    move |r| match r {
                                                        Ok(_) => {
                                                            bd3.toast("Room deleted");
                                                            if let Some(f) = lr5.borrow().as_ref() {
                                                                f();
                                                            }
                                                        }
                                                        Err(e) => bd3.toast(&e.to_string()),
                                                    },
                                                );
                                            }
                                        },
                                    );
                                });
                            }
                            row.add_suffix(&del_btn);
                            g2.add(&row);
                            rr2.borrow_mut().push(row.upcast());
                        }
                    }
                    Err(e) => b2.toast(&e.to_string()),
                },
            );
        })
    };
    *load_rooms.borrow_mut() = Some(Rc::clone(&load_rooms_fn) as Rc<dyn Fn()>);
    load_rooms_fn();

    {
        let lr = Rc::clone(&load_rooms);
        search_btn.connect_clicked(move |_| {
            if let Some(f) = lr.borrow().as_ref() {
                f();
            }
        });
        let lr2 = Rc::clone(&load_rooms);
        search_row.connect_entry_activated(move |_| {
            if let Some(f) = lr2.borrow().as_ref() {
                f();
            }
        });
    }
}

fn build_matrix_maintenance_section(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    account_id: i64,
) {
    let grp = add_group(base, groups, "Server Notice &amp; Media Cache", "");

    let notice_row = adw::ButtonRow::builder()
        .title("Send Server Notice…")
        .start_icon_name("mail-send-symbolic")
        .build();
    {
        let b = base.clone();
        notice_row.connect_activated(move |_| {
            let box_ = gtk::Box::new(gtk::Orientation::Vertical, 6);
            let ue = gtk::Entry::builder()
                .placeholder_text("Recipient (@user:server)")
                .build();
            let be = gtk::Entry::builder()
                .placeholder_text("Notice message")
                .build();
            box_.append(&ue);
            box_.append(&be);
            let ue_c = ue.clone();
            let be_c = be.clone();
            let b2 = b.clone();
            widgets::alert(
                Some(b.toasts.upcast_ref::<gtk::Widget>()),
                "Send Server Notice",
                "Deliver an official server notice to a local user.",
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("send", "Send", adw::ResponseAppearance::Suggested),
                ],
                Some(box_.upcast_ref::<gtk::Widget>()),
                move |resp| {
                    if resp == "send" {
                        let uid = ue_c.text().trim().to_string();
                        let body = be_c.text().trim().to_string();
                        if uid.is_empty() || body.is_empty() {
                            return;
                        }
                        let core = Arc::clone(&b2.ctx.core);
                        let b3 = b2.clone();
                        b2.ctx.spawn_bg(
                            async move {
                                let mx = core
                                    .backends
                                    .get_matrix(account_id)
                                    .filter(|m| m.online())
                                    .ok_or_else(|| {
                                        ward_core::CoreError::NotConnected("Not connected".into())
                                    })?;
                                mx.synapse_send_server_notice(&uid, &body).await
                            },
                            move |r| match r {
                                Ok(eid) => b3.toast(&format!("Server notice sent ({eid})")),
                                Err(e) => b3.toast(&e.to_string()),
                            },
                        );
                    }
                },
            );
        });
    }
    grp.add(&notice_row);

    let purge_row = adw::ButtonRow::builder()
        .title("Purge Remote Media Cache…")
        .start_icon_name("user-trash-symbolic")
        .build();
    {
        let b = base.clone();
        purge_row.connect_activated(move |_| {
            let days_e = gtk::Entry::builder()
                .text("30")
                .placeholder_text("Delete cached remote media older than N days")
                .build();
            let days_c = days_e.clone();
            let b2 = b.clone();
            widgets::alert(
                Some(b.toasts.upcast_ref::<gtk::Widget>()),
                "Purge Remote Media Cache",
                "Delete cached remote media older than the specified number of days.",
                &[
                    ("cancel", "Cancel", adw::ResponseAppearance::Default),
                    ("purge", "Purge", adw::ResponseAppearance::Destructive),
                ],
                Some(days_e.upcast_ref::<gtk::Widget>()),
                move |resp| {
                    if resp == "purge" {
                        let days = days_c.text().trim().parse::<u64>().unwrap_or(30);
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        let before_ts_ms = now_ms.saturating_sub(days * 86_400 * 1000);
                        let core = Arc::clone(&b2.ctx.core);
                        let b3 = b2.clone();
                        b2.ctx.spawn_bg(
                            async move {
                                let mx = core
                                    .backends
                                    .get_matrix(account_id)
                                    .filter(|m| m.online())
                                    .ok_or_else(|| {
                                        ward_core::CoreError::NotConnected("Not connected".into())
                                    })?;
                                mx.synapse_purge_media_cache(before_ts_ms).await
                            },
                            move |r| match r {
                                Ok(res) => b3.toast(&format!("Purged {} cached media items", res.deleted)),
                                Err(e) => b3.toast(&e.to_string()),
                            },
                        );
                    }
                },
            );
        });
    }
    grp.add(&purge_row);
}

fn build_matrix_federation_section(
    base: &BaseDialog,
    groups: &Rc<RefCell<Vec<adw::PreferencesGroup>>>,
    account_id: i64,
) {
    let grp = add_group(base, groups, "Federation Destinations", "");
    let load_btn = adw::ButtonRow::builder()
        .title("Load Federation Destinations")
        .start_icon_name("network-server-symbolic")
        .build();
    grp.add(&load_btn);

    let dest_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let b = base.clone();
    load_btn.connect_activated(move |_| {
        for r in dest_rows.borrow_mut().drain(..) {
            grp.remove(&r);
        }
        let core = Arc::clone(&b.ctx.core);
        let b2 = b.clone();
        let g2 = grp.clone();
        let dr2 = Rc::clone(&dest_rows);
        b.ctx.spawn_bg(
            async move {
                let mx = core
                    .backends
                    .get_matrix(account_id)
                    .filter(|m| m.online())
                    .ok_or_else(|| ward_core::CoreError::NotConnected("Not connected".into()))?;
                mx.synapse_list_federation_destinations(Some(30), None).await
            },
            move |res| match res {
                Ok(resp) => {
                    for d in resp.destinations {
                        let sub = if d.failure_ts.is_some() {
                            format!(
                                "Failing · retry interval {}s",
                                d.retry_interval.unwrap_or(0) / 1000
                            )
                        } else {
                            "Healthy".to_string()
                        };
                        let row = adw::ActionRow::builder()
                            .title(widgets::escape(&d.destination))
                            .subtitle(widgets::escape(&sub))
                            .build();
                        g2.add(&row);
                        dr2.borrow_mut().push(row.upcast());
                    }
                }
                Err(e) => b2.toast(&e.to_string()),
            },
        );
    });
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
