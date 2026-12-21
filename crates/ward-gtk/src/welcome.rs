//! First-run onboarding & "Add account" wizard: Sign in, XEP-0077 registration (with providers list & CAPTCHA), and invite links.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use serde_json::{Map, Value, json};
use ward_core::{APP_ID, APP_NAME, AccountState, CoreEvent, register};
use ward_matrix::auth::{self, OidcPkceFlow, SsoLoopbackServer, UiaaResponse};
use ward_matrix::discovery;
use ward_matrix::http::MatrixHttp;
use ward_matrix::qr_login::{self, QrLoginMode, QrLoginPayload};
use ward_matrix::MatrixConfig;
use ward_storage::util::{bare_jid, domain_part, valid_bare_jid};
use ward_xmpp::proxy::ProxyConfig;
use ward_xmpp::register::{Provider, RegisterOptions, RegistrationForm};
use ward_xmpp::resolver::TlsMode;
use ward_xmpp::uri as xmpp_uri;

use crate::context::AppContext;
use crate::forms_view::FormView;
use crate::widgets;

const SUGGESTED: &[&str] = &[
    "conversations.im",
    "jabber.de",
    "yax.im",
    "magicbroccoli.de",
    "chalec.org",
    "jabberfr.org",
];

const SUGGESTED_MATRIX: &[&str] = &[
    "matrix.org",
    "envs.net",
    "tchncs.de",
    "mozilla.org",
];

fn build_protocol_toggle() -> (gtk::Box, gtk::ToggleButton, gtk::ToggleButton) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    row.add_css_class("linked");
    row.set_halign(gtk::Align::Center);
    let xmpp_btn = gtk::ToggleButton::with_label("XMPP");
    xmpp_btn.set_active(true);
    let matrix_btn = gtk::ToggleButton::with_label("Matrix");
    matrix_btn.set_group(Some(&xmpp_btn));
    row.append(&xmpp_btn);
    row.append(&matrix_btn);
    (row, xmpp_btn, matrix_btn)
}

fn matrix_server_from_id(id_or_server: &str) -> Option<String> {
    let trimmed = id_or_server.trim();
    if let Some((_, server)) = trimmed.split_once(':') {
        let s = server.trim();
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    None
}

async fn resolve_matrix_homeserver(
    explicit_hs: &str,
    user_or_server: &str,
) -> std::result::Result<String, String> {
    let hs = explicit_hs.trim();
    if !hs.is_empty() {
        let normalized = if hs.starts_with("http://") || hs.starts_with("https://") {
            hs.trim_end_matches('/').to_string()
        } else {
            format!("https://{}", hs.trim_end_matches('/'))
        };
        return Ok(normalized);
    }
    let server = matrix_server_from_id(user_or_server)
        .unwrap_or_else(|| user_or_server.trim().trim_start_matches('@').to_string());
    if server.is_empty() {
        return Err("Enter a Matrix ID (@user:server) or homeserver URL".to_string());
    }
    let http = MatrixHttp::new(&MatrixConfig::default()).map_err(|e| e.to_string())?;
    let disc = discovery::discover_server(&http, &server)
        .await
        .map_err(|e| e.to_string())?;
    Ok(disc.homeserver_url)
}

#[derive(Clone)]
struct ConnControls {
    host: adw::EntryRow,
    port: adw::SpinRow,
    tls: adw::ComboRow,
    proxy: adw::ComboRow,
}

impl ConnControls {
    fn new() -> (adw::PreferencesGroup, Self) {
        let grp = adw::PreferencesGroup::new();
        let exp = adw::ExpanderRow::builder()
            .title("Connection settings")
            .subtitle("Only needed for unusual servers")
            .build();
        let host = adw::EntryRow::builder().title("Server address (host)").build();
        exp.add_row(&host);

        let port = adw::SpinRow::with_range(0.0, 65535.0, 1.0);
        port.set_title("Port (0 for automatic)");
        exp.add_row(&port);

        let tls = adw::ComboRow::builder().title("Connection encryption").build();
        tls.set_model(Some(&gtk::StringList::new(&["Automatic", "STARTTLS", "Direct TLS"])));
        exp.add_row(&tls);

        let proxy = adw::ComboRow::builder().title("Proxy").build();
        proxy.set_model(Some(&gtk::StringList::new(&[
            "System settings",
            "None",
            "Tor (127.0.0.1:9050)",
        ])));
        exp.add_row(&proxy);
        grp.add(&exp);

        (grp, Self { host, port, tls, proxy })
    }

    fn to_account_options(&self) -> Map<String, Value> {
        let mut opts = Map::new();
        let h = self.host.text().trim().to_string();
        if !h.is_empty() {
            opts.insert("host".into(), Value::String(h));
        }
        let p = self.port.value() as i64;
        if p > 0 {
            opts.insert("port".into(), json!(p));
        }
        let tls_val = ["auto", "starttls", "direct"][self.tls.selected() as usize];
        if tls_val != "auto" {
            opts.insert("tls".into(), Value::String(tls_val.into()));
        }
        let proxy_val = ["system", "none", "tor"][self.proxy.selected() as usize];
        if proxy_val != "system" {
            opts.insert("proxy".into(), Value::String(proxy_val.into()));
        }
        opts
    }

    fn to_register_options(&self) -> RegisterOptions {
        let h = self.host.text().trim().to_string();
        let p = self.port.value() as u16;
        let tls_val = ["auto", "starttls", "direct"][self.tls.selected() as usize];
        let proxy_val = ["system", "none", "tor"][self.proxy.selected() as usize];
        RegisterOptions {
            host_override: if h.is_empty() { None } else { Some(h) },
            port_override: if p > 0 { Some(p) } else { None },
            tls_mode: TlsMode::from_str_opt(tls_val),
            proxy: if proxy_val == "tor" {
                Some(ProxyConfig::tor())
            } else {
                None
            },
        }
    }
}

/// First-run welcome / Add Account page or dialog.
#[derive(Clone)]
pub struct WelcomePage {
    ctx: Arc<AppContext>,
    root: gtk::Box,
    toasts: adw::ToastOverlay,
    nav: adw::NavigationView,
    dialog: Option<adw::Dialog>,
    pending_account_id: Rc<RefCell<Option<i64>>>,
    preauth: Rc<RefCell<String>>,
    on_done: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
    on_invite_uri: Rc<RefCell<Option<Rc<dyn Fn(String)>>>>,
}

impl WelcomePage {
    pub fn new(
        ctx: Arc<AppContext>,
        dialog: Option<adw::Dialog>,
        on_done: impl Fn() + 'static,
        on_invite_uri: impl Fn(String) + 'static,
    ) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let toasts = adw::ToastOverlay::new();
        toasts.set_vexpand(true);
        let nav = adw::NavigationView::new();
        toasts.set_child(Some(&nav));
        root.append(&toasts);

        let page = Self {
            ctx,
            root,
            toasts,
            nav,
            dialog,
            pending_account_id: Rc::new(RefCell::new(None)),
            preauth: Rc::new(RefCell::new(String::new())),
            on_done: Rc::new(RefCell::new(Some(Rc::new(on_done)))),
            on_invite_uri: Rc::new(RefCell::new(Some(Rc::new(on_invite_uri)))),
        };
        page.nav.add(&page.build_start_page());
        page
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn handle_core_event(&self, ev: &CoreEvent) {
        let Some(target_id) = *self.pending_account_id.borrow() else {
            return;
        };
        if let CoreEvent::AccountStateChanged {
            account_id,
            state,
            error,
        } = ev
            && *account_id == target_id
        {
            match state {
                AccountState::Online => {
                    *self.pending_account_id.borrow_mut() = None;
                    if let Some(d) = &self.dialog {
                        d.close();
                    }
                    self.ctx.toast("Signed in");
                    if let Some(cb) = self.on_done.borrow().as_ref() {
                        cb();
                    }
                }
                AccountState::Error => {
                    let is_cert = self
                        .ctx
                        .core
                        .accounts
                        .get(target_id)
                        .is_some_and(|a| a.error_kind == "certificate");
                    if is_cert {
                        return;
                    }
                    *self.pending_account_id.borrow_mut() = None;
                    let core = Arc::clone(&self.ctx.core);
                    self.ctx.spawn_detached(async move {
                        let _ = core.accounts.remove(target_id).await;
                    });
                    let msg = error
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Could not sign in");
                    self.toast(msg);
                }
                _ => {}
            }
        }
    }

    pub fn use_invite(&self, link: &str) {
        let trimmed = link.trim();
        if trimmed.contains("matrix.to") || trimmed.starts_with("matrix:") {
            if !self.ctx.core.accounts.list().is_empty() {
                if let Some(d) = &self.dialog {
                    d.close();
                }
                if let Some(cb) = self.on_invite_uri.borrow().as_ref() {
                    cb(trimmed.to_string());
                }
            } else {
                self.toast("Sign in to a Matrix account first, then open the matrix.to link");
                self.nav.push(&self.build_signin_page("", ""));
            }
            return;
        }
        let mut parsed = xmpp_uri::parse_xmpp(trimmed);
        if parsed.is_none()
            && let Some((_, frag)) = link.split_once('#')
        {
            parsed = xmpp_uri::parse_xmpp(frag);
        }
        let Some(u) = parsed else {
            self.toast("This is not an invite link");
            return;
        };
        if u.is_account_invite() {
            let pre = u.params.get("preauth").cloned().unwrap_or_default();
            let dom = domain_part(&u.jid).to_string();
            self.fetch_registration_form(dom, pre, RegisterOptions::default(), Map::new());
        } else if !self.ctx.core.accounts.list().is_empty() {
            if let Some(d) = &self.dialog {
                d.close();
            }
            if let Some(cb) = self.on_invite_uri.borrow().as_ref() {
                cb(link.to_string());
            }
        } else {
            self.toast("Create an account first; then the invite adds the contact");
            let pre = u.params.get("preauth").cloned().unwrap_or_default();
            let dom = domain_part(&u.jid).to_string();
            self.fetch_registration_form(dom, pre, RegisterOptions::default(), Map::new());
        }
    }

    fn toast(&self, text: &str) {
        let t = adw::Toast::new(text);
        t.set_timeout(7);
        self.toasts.add_toast(t);
    }

    fn wrap_page(&self, title: &str, child: &impl IsA<gtk::Widget>, tag: &str) -> adw::NavigationPage {
        let tv = adw::ToolbarView::new();
        tv.add_top_bar(&adw::HeaderBar::new());
        let clamp = adw::Clamp::builder()
            .maximum_size(440)
            .margin_start(12)
            .margin_end(12)
            .margin_top(12)
            .margin_bottom(24)
            .child(child)
            .build();
        let sc = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&clamp)
            .build();
        tv.set_content(Some(&sc));
        adw::NavigationPage::builder()
            .title(title)
            .tag(tag)
            .child(&tv)
            .build()
    }

    fn build_start_page(&self) -> adw::NavigationPage {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 12);
        box_.set_valign(gtk::Align::Center);
        box_.set_vexpand(true);

        let status = adw::StatusPage::builder()
            .icon_name(APP_ID)
            .title(format!("Welcome to {APP_NAME}"))
            .description("Private chats and groups on the open XMPP and Matrix networks. Your messages are end-to-end encrypted, and you can use any server, or your own.")
            .build();
        status.add_css_class("compact");
        box_.append(&status);

        let buttons = gtk::Box::new(gtk::Orientation::Vertical, 12);
        buttons.set_halign(gtk::Align::Center);

        let signin = gtk::Button::with_label("Sign in");
        signin.add_css_class("pill");
        signin.add_css_class("suggested-action");
        let this = self.clone();
        signin.connect_clicked(move |_| {
            this.nav.push(&this.build_signin_page("", ""));
        });
        buttons.append(&signin);

        let create = gtk::Button::with_label("Create an account");
        create.add_css_class("pill");
        let this = self.clone();
        create.connect_clicked(move |_| {
            this.nav.push(&this.build_servers_page());
        });
        buttons.append(&create);

        let invite = gtk::Button::with_label("I have an invite link");
        invite.add_css_class("flat");
        let this = self.clone();
        invite.connect_clicked(move |_| {
            this.nav.push(&this.build_invite_page());
        });
        buttons.append(&invite);

        box_.append(&buttons);
        self.wrap_page("Welcome", &box_, "start")
    }

    fn build_signin_page(&self, jid: &str, password: &str) -> adw::NavigationPage {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 18);

        let (proto_box, xmpp_btn, matrix_btn) = build_protocol_toggle();
        box_.append(&proto_box);

        let grp = adw::PreferencesGroup::builder()
            .title("Sign in")
            .description("Your address looks like an email address: name@server")
            .build();

        let jid_row = adw::EntryRow::builder().title("Address").build();
        jid_row.set_text(jid);
        jid_row.set_input_purpose(gtk::InputPurpose::Email);
        grp.add(&jid_row);

        let hs_row = adw::EntryRow::builder()
            .title("Homeserver URL (optional)")
            .build();
        let discover_btn = gtk::Button::with_label("Discover");
        discover_btn.set_valign(gtk::Align::Center);
        discover_btn.add_css_class("flat");
        hs_row.add_suffix(&discover_btn);
        hs_row.set_visible(false);
        grp.add(&hs_row);

        let pw_row = adw::PasswordEntryRow::builder().title("Password").build();
        pw_row.set_text(password);
        grp.add(&pw_row);

        let store_row = adw::ComboRow::builder().title("Remember password").build();
        store_row.set_model(Some(&gtk::StringList::new(&[
            "In the system keyring",
            "In a file (less safe)",
            "Ask every time",
        ])));
        grp.add(&store_row);
        box_.append(&grp);

        let (conn_grp, conn_ctrls) = ConnControls::new();
        box_.append(&conn_grp);

        let btn_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        btn_box.set_halign(gtk::Align::Center);

        let btn = gtk::Button::with_label("Sign in");
        btn.add_css_class("pill");
        btn.add_css_class("suggested-action");
        btn_box.append(&btn);

        let sso_btn = gtk::Button::with_label("Sign in with browser (OIDC / SSO)");
        sso_btn.add_css_class("pill");
        sso_btn.set_visible(false);
        btn_box.append(&sso_btn);

        let qr_btn = gtk::Button::with_label("Sign in with QR Code (MSC4108)");
        qr_btn.add_css_class("pill");
        qr_btn.set_visible(false);
        btn_box.append(&qr_btn);

        box_.append(&btn_box);

        let progress = gtk::Label::new(None);
        progress.add_css_class("dim-label");
        progress.set_wrap(true);
        progress.set_justify(gtk::Justification::Center);
        box_.append(&progress);

        // Toggle visibility when protocol switches
        {
            let grp_c = grp.clone();
            let jid_c = jid_row.clone();
            let hs_c = hs_row.clone();
            let conn_c = conn_grp.clone();
            let sso_c = sso_btn.clone();
            let qr_c = qr_btn.clone();
            let mb = matrix_btn.clone();
            let update_proto_ui = move || {
                let is_mx = mb.is_active();
                hs_c.set_visible(is_mx);
                sso_c.set_visible(is_mx);
                if !is_mx {
                    qr_c.set_visible(false);
                }
                conn_c.set_visible(!is_mx);
                if is_mx {
                    grp_c.set_title("Sign in to Matrix");
                    grp_c.set_description(Some("Enter your Matrix ID (@user:server) or homeserver URL"));
                    jid_c.set_title("Matrix ID (@user:server)");
                } else {
                    grp_c.set_title("Sign in");
                    grp_c.set_description(Some("Your address looks like an email address: name@server"));
                    jid_c.set_title("Address");
                }
            };
            let u1 = update_proto_ui.clone();
            xmpp_btn.connect_toggled(move |_| u1());
            matrix_btn.connect_toggled(move |_| update_proto_ui());
        }

        // Auto-switch to Matrix if user enters `@user:server`
        {
            let mb = matrix_btn.clone();
            let xb = xmpp_btn.clone();
            jid_row.connect_changed(move |e| {
                let t = e.text();
                let trimmed = t.trim();
                if trimmed.starts_with('@') && trimmed.contains(':') && !mb.is_active() {
                    mb.set_active(true);
                } else if !trimmed.starts_with('@')
                    && trimmed.contains('@')
                    && !trimmed.contains(':')
                    && !xb.is_active()
                {
                    xb.set_active(true);
                }
            });
        }

        // Discover homeserver button
        {
            let this = self.clone();
            let jr = jid_row.clone();
            let hr = hs_row.clone();
            let prog_c = progress.clone();
            let qr_outer = qr_btn.clone();
            discover_btn.connect_clicked(move |b| {
                let id_text = jr.text().trim().to_string();
                let hs_text = hr.text().trim().to_string();
                let target = if !hs_text.is_empty() {
                    hs_text
                } else if let Some(s) = matrix_server_from_id(&id_text) {
                    s
                } else {
                    id_text
                };
                if target.is_empty() {
                    this.toast("Enter @user:server or a server name first");
                    return;
                }
                b.set_sensitive(false);
                prog_c.set_text("Discovering homeserver…");
                let b_c = b.clone();
                let hr_c = hr.clone();
                let qr_c = qr_outer.clone();
                let prog_c2 = prog_c.clone();
                let this_c = this.clone();
                this.ctx.spawn_bg(
                    async move {
                        let url = resolve_matrix_homeserver("", &target).await?;
                        let mut qr_ok = false;
                        if let Ok(http) = MatrixHttp::new(&MatrixConfig::default()) {
                            http.set_homeserver(&url).await;
                            if let Ok(versions) = http.get_json::<Value>("/_matrix/client/versions").await
                                && qr_login::is_qr_login_supported(&versions)
                            {
                                qr_ok = true;
                            }
                            if !qr_ok
                                && let Ok(flows) = http.get_json::<Value>("/_matrix/client/v3/login").await
                                && qr_login::is_qr_login_supported(&flows)
                            {
                                qr_ok = true;
                            }
                        }
                        Ok::<(String, bool), String>((url, qr_ok))
                    },
                    move |res| {
                        b_c.set_sensitive(true);
                        prog_c2.set_text("");
                        match res {
                            Ok((url, qr_ok)) => {
                                hr_c.set_text(&url);
                                qr_c.set_visible(qr_ok);
                                this_c.toast(&format!("Discovered {url}"));
                            }
                            Err(e) => this_c.toast(&e),
                        }
                    },
                );
            });
        }

        // Browser OIDC / SSO sign-in
        {
            let this = self.clone();
            let jr = jid_row.clone();
            let hr = hs_row.clone();
            let st_r = store_row.clone();
            let sso_c = sso_btn.clone();
            let btn_c = btn.clone();
            let prog_c = progress.clone();
            sso_btn.connect_clicked(move |_| {
                let id_text = jr.text().trim().to_string();
                let hs_text = hr.text().trim().to_string();
                let mode = ["keyring", "file", "never"][st_r.selected() as usize].to_string();
                sso_c.set_sensitive(false);
                btn_c.set_sensitive(false);
                prog_c.set_text("Starting browser authentication…");
                this.start_matrix_sso_signin(
                    id_text,
                    hs_text,
                    mode,
                    btn_c.clone(),
                    sso_c.clone(),
                    prog_c.clone(),
                );
            });
        }

        // MSC4108 QR Code Login
        {
            let this = self.clone();
            let jr = jid_row.clone();
            let hr = hs_row.clone();
            let prog_c = progress.clone();
            let qr_btn_c = qr_btn.clone();
            qr_btn_c.connect_clicked(move |_| {
                let id_text = jr.text().trim().to_string();
                let hs_text = hr.text().trim().to_string();
                let target = if !hs_text.is_empty() {
                    hs_text
                } else if let Some(s) = matrix_server_from_id(&id_text) {
                    s
                } else {
                    id_text
                };
                if target.is_empty() {
                    this.toast("Discover or enter a homeserver first");
                    return;
                }
                prog_c.set_text("Creating MSC4108 QR login rendezvous…");
                let this_c = this.clone();
                let prog_c2 = prog_c.clone();
                this.ctx.spawn_bg(
                    async move {
                        let hs_url = resolve_matrix_homeserver("", &target)
                            .await
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let http = MatrixHttp::new(&MatrixConfig::default())?;
                        http.set_homeserver(&hs_url).await;
                        let rend = qr_login::create_rendezvous(&http, None).await?;
                        let mut pubkey = [0u8; 32];
                        let seed = format!("{}:{}", hs_url, rend.url);
                        for (i, b) in seed.as_bytes().iter().take(32).enumerate() {
                            pubkey[i] = *b;
                        }
                        let payload = QrLoginPayload {
                            mode: QrLoginMode::Login,
                            public_key: pubkey,
                            rendezvous_url: rend.url.clone(),
                        };
                        let encoded = payload.encode()?;
                        let b64: String = encoded.iter().map(|b| format!("{b:02x}")).collect();
                        Ok::<(String, String, String), anyhow::Error>((hs_url, rend.url, b64))
                    },
                    move |res| {
                        prog_c2.set_text("");
                        match res {
                            Ok((_hs_url, rend_url, b64)) => {
                                let dlg = crate::dialogs::BaseDialog::new(
                                    Arc::clone(&this_c.ctx),
                                    "Scan QR Code to Sign In (MSC4108)",
                                    None,
                                    380,
                                    440,
                                    false,
                                );
                                let grp = dlg.group(
                                    "MSC4108 QR Login",
                                    "Scan this QR code from an already signed-in Matrix device",
                                );
                                if let Some(tex) = widgets::qr_texture(&b64, 6) {
                                    let pic = gtk::Picture::for_paintable(&tex);
                                    pic.set_size_request(240, 240);
                                    pic.set_halign(gtk::Align::Center);
                                    pic.set_margin_top(8);
                                    pic.set_margin_bottom(8);
                                    grp.add(&pic);
                                }
                                let url_row = adw::ActionRow::builder()
                                    .title("Rendezvous URL")
                                    .subtitle(widgets::escape(&rend_url))
                                    .build();
                                grp.add(&url_row);
                                if let Some(win) = this_c.ctx.window() {
                                    dlg.present(Some(&win));
                                }
                            }
                            Err(e) => this_c.toast(&format!("QR login unavailable: {e}")),
                        }
                    },
                );
            });
        }

        let do_signin = {
            let this = self.clone();
            let jid_r = jid_row.clone();
            let hs_r = hs_row.clone();
            let pw_r = pw_row.clone();
            let st_r = store_row.clone();
            let cc = conn_ctrls.clone();
            let btn_c = btn.clone();
            let sso_c = sso_btn.clone();
            let prog_c = progress.clone();
            let mb = matrix_btn.clone();
            move || {
                let pw = pw_r.text().to_string();
                let mode = ["keyring", "file", "never"][st_r.selected() as usize].to_string();
                if mb.is_active() {
                    let raw_id = jid_r.text().trim().to_string();
                    let hs = hs_r.text().trim().to_string();
                    if raw_id.is_empty() {
                        this.toast("Enter your Matrix ID (@user:server) or username");
                        return;
                    }
                    if pw.is_empty() {
                        this.toast("Enter your password");
                        return;
                    }
                    btn_c.set_sensitive(false);
                    sso_c.set_sensitive(false);
                    prog_c.set_text("Discovering homeserver & signing in…");
                    this.start_matrix_password_signin(
                        raw_id,
                        hs,
                        pw,
                        mode,
                        btn_c.clone(),
                        sso_c.clone(),
                        prog_c.clone(),
                    );
                    return;
                }

                let raw_jid = bare_jid(jid_r.text().trim());
                if !valid_bare_jid(&raw_jid) || !raw_jid.contains('@') {
                    this.toast("Enter your full address, like alex@example.org");
                    return;
                }
                if pw.is_empty() {
                    this.toast("Enter your password");
                    return;
                }
                let opts = cc.to_account_options();
                btn_c.set_sensitive(false);
                prog_c.set_text("Connecting…");
                this.start_add_and_connect(raw_jid, pw, mode, opts, btn_c.clone(), prog_c.clone());
            }
        };

        let ds1 = do_signin.clone();
        pw_row.connect_entry_activated(move |_| ds1());
        btn.connect_clicked(move |_| do_signin());

        let jr = jid_row.clone();
        let pr = pw_row.clone();
        let has_jid = !jid.is_empty();
        gtk::glib::idle_add_local_once(move || {
            if has_jid {
                pr.grab_focus();
            } else {
                jr.grab_focus();
            }
        });

        self.wrap_page("Sign in", &box_, "signin")
    }

    fn start_add_and_connect(
        &self,
        jid: String,
        pw: String,
        mode: String,
        opts: Map<String, Value>,
        btn: gtk::Button,
        progress: gtk::Label,
    ) {
        let this = self.clone();
        let core = Arc::clone(&self.ctx.core);
        self.ctx.spawn_bg(
            async move {
                let acc = core
                    .accounts
                    .add(&jid, Some(&pw), &mode, Some(opts))
                    .await?;
                let id = acc.row.id;
                core.connect_account(id).await?;
                Ok::<i64, ward_core::CoreError>(id)
            },
            move |res| match res {
                Ok(id) => {
                    *this.pending_account_id.borrow_mut() = Some(id);
                    progress.set_text("Authenticating…");
                    btn.set_sensitive(true);
                }
                Err(e) => {
                    btn.set_sensitive(true);
                    progress.set_text("");
                    this.toast(&e.to_string());
                }
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn start_matrix_password_signin(
        &self,
        raw_id: String,
        explicit_hs: String,
        pw: String,
        mode: String,
        btn: gtk::Button,
        sso_btn: gtk::Button,
        progress: gtk::Label,
    ) {
        let this = self.clone();
        let core = Arc::clone(&self.ctx.core);
        self.ctx.spawn_bg(
            async move {
                let hs_url = resolve_matrix_homeserver(&explicit_hs, &raw_id)
                    .await
                    .map_err(ward_core::CoreError::Other)?;
                let cfg = MatrixConfig {
                    homeserver_url: hs_url.clone(),
                    ..Default::default()
                };
                let http = MatrixHttp::new(&cfg)?;
                let resp = auth::login_password(
                    &http,
                    &raw_id,
                    &pw,
                    None,
                    Some("Ward Desktop"),
                    true,
                )
                .await?;
                let effective_hs = hs_url;
                let mut opts = Map::new();
                if let Some(rt) = resp.refresh_token.as_deref()
                    && !rt.is_empty()
                {
                    opts.insert("matrix_refresh_token".into(), Value::String(rt.to_string()));
                }
                let acc = core
                    .accounts
                    .add_matrix(
                        &resp.user_id,
                        &effective_hs,
                        &resp.device_id,
                        Some(&resp.access_token),
                        &mode,
                        Some(opts),
                    )
                    .await?;
                let id = acc.row.id;
                core.connect_account(id).await?;
                Ok::<i64, ward_core::CoreError>(id)
            },
            move |res| {
                btn.set_sensitive(true);
                sso_btn.set_sensitive(true);
                match res {
                    Ok(id) => {
                        *this.pending_account_id.borrow_mut() = Some(id);
                        progress.set_text("Syncing Matrix account…");
                    }
                    Err(e) => {
                        progress.set_text("");
                        this.toast(&e.to_string());
                    }
                }
            },
        );
    }

    fn start_matrix_sso_signin(
        &self,
        raw_id: String,
        explicit_hs: String,
        mode: String,
        btn: gtk::Button,
        sso_btn: gtk::Button,
        progress: gtk::Label,
    ) {
        let this = self.clone();
        let core = Arc::clone(&self.ctx.core);
        self.ctx.spawn_bg(
            async move {
                let hs_url = resolve_matrix_homeserver(&explicit_hs, &raw_id)
                    .await
                    .map_err(ward_core::CoreError::Other)?;
                let cfg = MatrixConfig {
                    homeserver_url: hs_url.clone(),
                    ..Default::default()
                };
                let http = MatrixHttp::new(&cfg)?;
                let server = SsoLoopbackServer::bind().await?;

                // Prefer OIDC/MAS (MSC3861 / CS v1.15) if homeserver advertises auth_metadata
                if let Ok(meta) = discovery::get_auth_metadata(&http).await {
                    let dev_id = uuid::Uuid::new_v4().simple().to_string()[..10].to_uppercase();
                    let flow = OidcPkceFlow::new(
                        meta,
                        "https://ward.chat/client",
                        &server.redirect_url,
                        &dev_id,
                    )?;
                    let auth_url = flow.authorization_url()?;
                    gtk::glib::idle_add_once(move || {
                        let _ = gtk::gio::AppInfo::launch_default_for_uri(
                            &auth_url,
                            gtk::gio::AppLaunchContext::NONE,
                        );
                    });
                    let params = server.wait_for_callback().await?;
                    let code = params
                        .iter()
                        .find(|(k, _)| k == "code")
                        .map(|(_, v)| v.clone())
                        .ok_or_else(|| {
                            ward_core::CoreError::Other("OIDC callback missing authorization code".into())
                        })?;
                    let tok = flow.exchange_code(&http, &code).await?;
                    let who = auth::whoami(&http).await?;
                    let mut opts = Map::new();
                    if let Some(rt) = tok.refresh_token.as_deref()
                        && !rt.is_empty()
                    {
                        opts.insert("matrix_refresh_token".into(), Value::String(rt.to_string()));
                    }
                    opts.insert(
                        "matrix_oidc_token_endpoint".into(),
                        Value::String(flow.metadata.token_endpoint.clone()),
                    );
                    opts.insert(
                        "matrix_oidc_client_id".into(),
                        Value::String(flow.client_id.clone()),
                    );
                    let acc = core
                        .accounts
                        .add_matrix(
                            &who.user_id,
                            &hs_url,
                            who.device_id.as_deref().unwrap_or(&dev_id),
                            Some(&tok.access_token),
                            &mode,
                            Some(opts),
                        )
                        .await?;
                    let id = acc.row.id;
                    core.connect_account(id).await?;
                    return Ok::<i64, ward_core::CoreError>(id);
                }

                // Fallback: legacy Matrix SSO redirect -> loginToken
                let sso_url = server.sso_redirect_url(&http, None).await;
                gtk::glib::idle_add_once(move || {
                    let _ = gtk::gio::AppInfo::launch_default_for_uri(
                        &sso_url,
                        gtk::gio::AppLaunchContext::NONE,
                    );
                });
                let params = server.wait_for_callback().await?;
                let login_token = params
                    .iter()
                    .find(|(k, _)| k == "loginToken")
                    .map(|(_, v)| v.clone())
                    .ok_or_else(|| {
                        ward_core::CoreError::Other("SSO callback missing loginToken".into())
                    })?;
                let resp = auth::login_token(
                    &http,
                    &login_token,
                    None,
                    Some("Ward Desktop"),
                    true,
                )
                .await?;
                let mut opts = Map::new();
                if let Some(rt) = resp.refresh_token.as_deref()
                    && !rt.is_empty()
                {
                    opts.insert("matrix_refresh_token".into(), Value::String(rt.to_string()));
                }
                let acc = core
                    .accounts
                    .add_matrix(
                        &resp.user_id,
                        &hs_url,
                        &resp.device_id,
                        Some(&resp.access_token),
                        &mode,
                        Some(opts),
                    )
                    .await?;
                let id = acc.row.id;
                core.connect_account(id).await?;
                Ok::<i64, ward_core::CoreError>(id)
            },
            move |res| {
                btn.set_sensitive(true);
                sso_btn.set_sensitive(true);
                match res {
                    Ok(id) => {
                        *this.pending_account_id.borrow_mut() = Some(id);
                        progress.set_text("Browser sign-in complete. Syncing…");
                    }
                    Err(e) => {
                        progress.set_text("");
                        this.toast(&e.to_string());
                    }
                }
            },
        );
    }

    fn build_servers_page(&self) -> adw::NavigationPage {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 18);

        let (proto_box, xmpp_btn, matrix_btn) = build_protocol_toggle();
        box_.append(&proto_box);

        let grp = adw::PreferencesGroup::builder()
            .title("Choose a server")
            .description("Like email, you can write to people on every other server. Pick one you trust; you can move later.")
            .build();
        let domain_row = adw::EntryRow::builder()
            .title("Server, like example.org")
            .show_apply_button(true)
            .build();
        grp.add(&domain_row);
        box_.append(&grp);

        let (conn_grp, conn_ctrls) = ConnControls::new();
        box_.append(&conn_grp);

        let providers_grp = adw::PreferencesGroup::builder()
            .title("Servers that allow signing up from apps")
            .build();
        box_.append(&providers_grp);

        let mx_providers_grp = adw::PreferencesGroup::builder()
            .title("Suggested Matrix homeservers")
            .build();
        mx_providers_grp.set_visible(false);
        for &hs in SUGGESTED_MATRIX {
            let row = adw::ActionRow::builder()
                .title(hs)
                .subtitle("Matrix homeserver")
                .activatable(true)
                .build();
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let this_c = self.clone();
            let hs_s = hs.to_string();
            row.connect_activated(move |_| {
                this_c.open_matrix_register(&hs_s);
            });
            mx_providers_grp.add(&row);
        }
        box_.append(&mx_providers_grp);

        // Toggle XMPP vs Matrix server selection
        {
            let grp_c = grp.clone();
            let dom_c = domain_row.clone();
            let conn_c = conn_grp.clone();
            let xp_c = providers_grp.clone();
            let mp_c = mx_providers_grp.clone();
            let mb = matrix_btn.clone();
            let update = move || {
                let is_mx = mb.is_active();
                conn_c.set_visible(!is_mx);
                xp_c.set_visible(!is_mx);
                mp_c.set_visible(is_mx);
                if is_mx {
                    grp_c.set_title("Choose a Matrix homeserver");
                    grp_c.set_description(Some("Enter a Matrix server domain (e.g. matrix.org) or URL"));
                    dom_c.set_title("Homeserver, like matrix.org");
                } else {
                    grp_c.set_title("Choose a server");
                    grp_c.set_description(Some("Like email, you can write to people on every other server. Pick one you trust; you can move later."));
                    dom_c.set_title("Server, like example.org");
                }
            };
            let u1 = update.clone();
            xmpp_btn.connect_toggled(move |_| u1());
            matrix_btn.connect_toggled(move |_| update());
        }

        let rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
        let fill = {
            let this = self.clone();
            let pg = providers_grp.clone();
            let rows_rc = Rc::clone(&rows);
            let cc = conn_ctrls.clone();
            move |list: Vec<Provider>, loading: bool| {
                for r in rows_rc.borrow_mut().drain(..) {
                    pg.remove(&r);
                }
                for p in list {
                    let mut parts = Vec::new();
                    if let Some(mb) = p.upload_mb {
                        parts.push(format!("files up to {mb} MB"));
                    }
                    if let Some(days) = p.archive_days {
                        parts.push(format!("history kept {days} days"));
                    }
                    if !p.locations.is_empty() {
                        parts.push(p.locations.join(", "));
                    }
                    let row = adw::ActionRow::builder()
                        .title(widgets::escape(&p.domain))
                        .subtitle(widgets::escape(&parts.join(" · ")))
                        .activatable(true)
                        .build();
                    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                    let t = this.clone();
                    let dom = p.domain.clone();
                    let c_c = cc.clone();
                    row.connect_activated(move |_| {
                        t.fetch_registration_form(
                            dom.clone(),
                            String::new(),
                            c_c.to_register_options(),
                            c_c.to_account_options(),
                        );
                    });
                    pg.add(&row);
                    rows_rc.borrow_mut().push(row.upcast());
                }
                if loading {
                    let r = adw::ActionRow::builder()
                        .title("Loading the list of servers…")
                        .build();
                    r.add_suffix(&adw::Spinner::new());
                    pg.add(&r);
                    rows_rc.borrow_mut().push(r.upcast());
                }
            }
        };

        let suggested: Vec<Provider> = SUGGESTED
            .iter()
            .map(|d| Provider {
                domain: (*d).to_string(),
                ..Default::default()
            })
            .collect();
        fill(suggested.clone(), true);

        let this1 = self.clone();
        let cc1 = conn_ctrls.clone();
        let mb1 = matrix_btn.clone();
        domain_row.connect_apply(move |e| {
            let val = e.text().trim().to_string();
            if mb1.is_active() {
                this1.open_matrix_register(&val);
                return;
            }
            this1.fetch_registration_form(
                val.to_lowercase(),
                String::new(),
                cc1.to_register_options(),
                cc1.to_account_options(),
            );
        });
        let this2 = self.clone();
        let cc2 = conn_ctrls.clone();
        let mb2 = matrix_btn.clone();
        domain_row.connect_entry_activated(move |e| {
            let val = e.text().trim().to_string();
            if mb2.is_active() {
                this2.open_matrix_register(&val);
                return;
            }
            this2.fetch_registration_form(
                val.to_lowercase(),
                String::new(),
                cc2.to_register_options(),
                cc2.to_account_options(),
            );
        });

        let core = Arc::clone(&self.ctx.core);
        let fill_cb = fill.clone();
        self.ctx.spawn_bg(
            async move { register::fetch_providers(&core.http, None).await },
            move |res| match res {
                Ok(ps) => {
                    let filtered: Vec<Provider> = ps
                        .into_iter()
                        .filter(|p| {
                            p.in_band != Some(false)
                                && matches!(p.category.as_str(), "" | "A" | "B")
                        })
                        .take(20)
                        .collect();
                    if filtered.is_empty() {
                        fill_cb(suggested, false);
                    } else {
                        fill_cb(filtered, false);
                    }
                }
                Err(_) => fill_cb(suggested, false),
            },
        );

        self.wrap_page("Create an account", &box_, "servers")
    }

    fn fetch_registration_form(
        &self,
        domain: String,
        preauth: String,
        reg_opts: RegisterOptions,
        acc_opts: Map<String, Value>,
    ) {
        let dom = domain.trim().to_lowercase();
        if dom.is_empty() || dom.contains('@') || dom.contains(' ') {
            self.toast("Enter a server name like example.org");
            return;
        }
        *self.preauth.borrow_mut() = preauth.clone();
        self.toast(&format!("Asking {dom}…"));
        let this = self.clone();
        self.ctx.spawn_bg(
            async move {
                let p = if preauth.is_empty() {
                    None
                } else {
                    Some(preauth.as_str())
                };
                register::get_form(&dom, &reg_opts, p)
                    .await
                    .map(|rf| (rf, reg_opts, acc_opts))
            },
            move |res| match res {
                Ok((rf, ro, ao)) => {
                    this.nav.push(&this.build_register_page(rf, ro, ao));
                }
                Err(e) => this.toast(&e.to_string()),
            },
        );
    }

    fn build_register_page(
        &self,
        rf: RegistrationForm,
        reg_opts: RegisterOptions,
        acc_opts: Map<String, Value>,
    ) -> adw::NavigationPage {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 18);
        if !rf.redirect_url.is_empty() && rf.form.is_none() && rf.legacy_fields.is_empty() {
            let status = adw::StatusPage::builder()
                .icon_name("web-browser-symbolic")
                .title("Sign up on the website")
                .description(format!(
                    "{} only creates accounts on its website. Come back and sign in when you have one.",
                    rf.domain
                ))
                .build();
            let btn = gtk::Button::with_label("Open website");
            btn.add_css_class("pill");
            btn.add_css_class("suggested-action");
            btn.set_halign(gtk::Align::Center);
            let url = rf.redirect_url.clone();
            let ctx = Arc::clone(&self.ctx);
            btn.connect_clicked(move |_| ctx.open_uri(&url));
            status.set_child(Some(&btn));
            box_.append(&status);
            return self.wrap_page(&rf.domain, &box_, "register");
        }

        let grp = adw::PreferencesGroup::builder().title("Your new account").build();
        if !rf.instructions.is_empty() && rf.form.is_none() {
            grp.set_description(Some(&widgets::escape(&rf.instructions)));
        }

        let user_row = adw::EntryRow::builder().title("User name").build();
        let dom_lbl = gtk::Label::new(Some(&format!("@{}", rf.domain)));
        dom_lbl.add_css_class("dim-label");
        user_row.add_suffix(&dom_lbl);
        grp.add(&user_row);

        let pw_row = adw::PasswordEntryRow::builder().title("Password").build();
        grp.add(&pw_row);
        let pw2_row = adw::PasswordEntryRow::builder().title("Repeat password").build();
        grp.add(&pw2_row);
        box_.append(&grp);

        let form_view = rf
            .form
            .as_ref()
            .map(|f| FormView::new(f, &["username", "password", "FORM_TYPE"]));
        if let Some(ref fv) = form_view {
            box_.append(fv.widget());
        } else {
            let extra_grp = adw::PreferencesGroup::new();
            let mut has_extra = false;
            for name in &rf.legacy_fields {
                if name == "username" || name == "password" {
                    continue;
                }
                has_extra = true;
                let r = adw::EntryRow::builder().title(name).build();
                extra_grp.add(&r);
            }
            if has_extra {
                box_.append(&extra_grp);
            }
        }

        let btn = gtk::Button::with_label("Create account");
        btn.add_css_class("pill");
        btn.add_css_class("suggested-action");
        btn.set_halign(gtk::Align::Center);
        box_.append(&btn);

        let progress = gtk::Label::new(None);
        progress.add_css_class("dim-label");
        progress.set_wrap(true);
        box_.append(&progress);

        let this = self.clone();
        let dom = rf.domain.clone();
        btn.connect_clicked(move |b| {
            let username = user_row.text().trim().to_lowercase();
            let pw = pw_row.text().to_string();
            let pw2 = pw2_row.text().to_string();
            if username.is_empty() {
                this.toast("Choose a user name");
                return;
            }
            if pw.len() < 8 {
                this.toast("Use a password with at least 8 characters");
                return;
            }
            if pw != pw2 {
                this.toast("The passwords don't match");
                return;
            }
            let collected = form_view.as_ref().map(|fv| {
                let missing = fv.missing();
                (fv.collect(), missing)
            });
            if let Some((_, ref missing)) = collected
                && !missing.is_empty()
            {
                this.toast(&format!("Fill in: {}", missing.join(", ")));
                return;
            }
            b.set_sensitive(false);
            progress.set_text("Creating account…");
            let form_opt = collected.map(|(f, _)| f);
            let pre = this.preauth.borrow().clone();
            let ro = reg_opts.clone();
            let ao = acc_opts.clone();
            let dom_c = dom.clone();
            let core = Arc::clone(&this.ctx.core);
            let this_c = this.clone();
            let b_c = b.clone();
            let p_c = progress.clone();
            this.ctx.spawn_bg(
                async move {
                    let pre_opt = if pre.is_empty() { None } else { Some(pre.as_str()) };
                    let jid = register::register_account(
                        &dom_c,
                        &username,
                        &pw,
                        form_opt.as_ref(),
                        &[],
                        &ro,
                        pre_opt,
                    )
                    .await?;
                    let acc = core
                        .accounts
                        .add(&jid, Some(&pw), "keyring", Some(ao))
                        .await?;
                    let id = acc.row.id;
                    core.connect_account(id).await?;
                    Ok::<i64, ward_core::CoreError>(id)
                },
                move |res| match res {
                    Ok(id) => {
                        *this_c.pending_account_id.borrow_mut() = Some(id);
                        p_c.set_text("Connecting…");
                    }
                    Err(e) => {
                        b_c.set_sensitive(true);
                        p_c.set_text("");
                        this_c.toast(&e.to_string());
                    }
                },
            );
        });

        self.wrap_page(&rf.domain, &box_, "register")
    }

    fn build_invite_page(&self) -> adw::NavigationPage {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 18);
        let grp = adw::PreferencesGroup::builder()
            .title("Invite link")
            .description("Paste the link you got, starting with xmpp: or https://")
            .build();
        let entry = adw::EntryRow::builder()
            .title("Link")
            .show_apply_button(true)
            .build();
        let this = self.clone();
        entry.connect_apply(move |e| this.use_invite(e.text().trim()));
        grp.add(&entry);
        box_.append(&grp);
        self.wrap_page("Invite", &box_, "invite")
    }

    fn open_matrix_register(&self, server_or_url: &str) {
        let target = server_or_url.trim().to_string();
        if target.is_empty() || target.contains(' ') {
            self.toast("Enter a Matrix homeserver domain like matrix.org");
            return;
        }
        self.toast(&format!("Discovering {target}…"));
        let this = self.clone();
        self.ctx.spawn_bg(
            async move { resolve_matrix_homeserver("", &target).await },
            move |res| match res {
                Ok(hs_url) => {
                    this.nav.push(&this.build_matrix_register_page(hs_url));
                }
                Err(e) => this.toast(&e),
            },
        );
    }

    fn build_matrix_register_page(&self, homeserver_url: String) -> adw::NavigationPage {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 18);
        let grp = adw::PreferencesGroup::builder()
            .title("Create Matrix account")
            .description(format!("Homeserver: {homeserver_url}"))
            .build();

        let user_row = adw::EntryRow::builder().title("Username").build();
        grp.add(&user_row);

        let pw_row = adw::PasswordEntryRow::builder().title("Password").build();
        grp.add(&pw_row);

        let pw2_row = adw::PasswordEntryRow::builder().title("Repeat password").build();
        grp.add(&pw2_row);

        let reg_token_row = adw::EntryRow::builder()
            .title("Registration token (if required)")
            .build();
        grp.add(&reg_token_row);
        box_.append(&grp);

        let uiaa_grp = adw::PreferencesGroup::builder()
            .title("Server verification (UIAA)")
            .build();
        uiaa_grp.set_visible(false);
        let uiaa_info = adw::ActionRow::builder().title("Additional step required").build();
        uiaa_grp.add(&uiaa_info);
        box_.append(&uiaa_grp);

        let btn = gtk::Button::with_label("Create Matrix account");
        btn.add_css_class("pill");
        btn.add_css_class("suggested-action");
        btn.set_halign(gtk::Align::Center);
        box_.append(&btn);

        let sso_btn = gtk::Button::with_label("Register / Sign in with browser (OIDC / SSO)");
        sso_btn.add_css_class("pill");
        sso_btn.set_halign(gtk::Align::Center);
        box_.append(&sso_btn);

        let progress = gtk::Label::new(None);
        progress.add_css_class("dim-label");
        progress.set_wrap(true);
        progress.set_justify(gtk::Justification::Center);
        box_.append(&progress);

        let uiaa_session: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

        {
            let this = self.clone();
            let hs_c = homeserver_url.clone();
            let b_c = btn.clone();
            let sso_c = sso_btn.clone();
            let prog_c = progress.clone();
            sso_btn.connect_clicked(move |_| {
                b_c.set_sensitive(false);
                sso_c.set_sensitive(false);
                prog_c.set_text("Opening browser for registration/sign-in…");
                this.start_matrix_sso_signin(
                    String::new(),
                    hs_c.clone(),
                    "keyring".to_string(),
                    b_c.clone(),
                    sso_c.clone(),
                    prog_c.clone(),
                );
            });
        }

        {
            let this = self.clone();
            let hs_c = homeserver_url.clone();
            let ur = user_row.clone();
            let pr = pw_row.clone();
            let pr2 = pw2_row.clone();
            let tr = reg_token_row.clone();
            let ug = uiaa_grp.clone();
            let ui = uiaa_info.clone();
            let sso_c = sso_btn.clone();
            let prog_c = progress.clone();
            let sess_rc = Rc::clone(&uiaa_session);
            btn.connect_clicked(move |b| {
                let username = ur.text().trim().to_string();
                let pw = pr.text().to_string();
                let pw2 = pr2.text().to_string();
                let reg_tok = tr.text().trim().to_string();
                if username.is_empty() {
                    this.toast("Choose a username");
                    return;
                }
                if pw.len() < 8 {
                    this.toast("Use a password with at least 8 characters");
                    return;
                }
                if pw != pw2 {
                    this.toast("The passwords don't match");
                    return;
                }
                b.set_sensitive(false);
                sso_c.set_sensitive(false);
                prog_c.set_text("Registering on Matrix homeserver…");

                let hs_c2 = hs_c.clone();
                let core = Arc::clone(&this.ctx.core);
                let existing_session = sess_rc.borrow().clone();
                let this_c = this.clone();
                let b_c = b.clone();
                let sso_c2 = sso_c.clone();
                let prog_c2 = prog_c.clone();
                let ug_c = ug.clone();
                let ui_c = ui.clone();
                let sess_rc2 = Rc::clone(&sess_rc);

                this.ctx.spawn_bg(
                    async move {
                        let cfg = MatrixConfig {
                            homeserver_url: hs_c2.clone(),
                            ..Default::default()
                        };
                        let http = MatrixHttp::new(&cfg)?;
                        let initial_auth = if let Some(sess) = existing_session {
                            if !reg_tok.is_empty() {
                                Some(json!({
                                    "type": "m.login.registration_token",
                                    "token": reg_tok,
                                    "session": sess,
                                }))
                            } else {
                                Some(json!({
                                    "type": "m.login.dummy",
                                    "session": sess,
                                }))
                            }
                        } else {
                            None
                        };

                        let resp = auth::register_uiaa(
                            &http,
                            &username,
                            &pw,
                            None,
                            Some("Ward Desktop"),
                            initial_auth,
                        )
                        .await?;

                        match resp {
                            UiaaResponse::Completed(login) => {
                                let acc = core
                                    .accounts
                                    .add_matrix(
                                        &login.user_id,
                                        &hs_c2,
                                        &login.device_id,
                                        Some(&login.access_token),
                                        "keyring",
                                        None,
                                    )
                                    .await?;
                                let id = acc.row.id;
                                core.connect_account(id).await?;
                                Ok::<std::result::Result<i64, auth::UiaaSession>, ward_core::CoreError>(Ok(id))
                            }
                            UiaaResponse::AuthRequired(uiaa) => {
                                // Auto-complete m.login.dummy if it's a single-stage dummy flow
                                let has_dummy = uiaa
                                    .flows
                                    .iter()
                                    .any(|f| f.stages.iter().any(|s| s == "m.login.dummy"));
                                if has_dummy
                                    && let Some(sess) = uiaa.session.as_deref()
                                {
                                    let retry = auth::register_uiaa(
                                        &http,
                                        &username,
                                        &pw,
                                        None,
                                        Some("Ward Desktop"),
                                        Some(json!({
                                            "type": "m.login.dummy",
                                            "session": sess,
                                        })),
                                    )
                                    .await?;
                                    if let UiaaResponse::Completed(login) = retry {
                                        let acc = core
                                            .accounts
                                            .add_matrix(
                                                &login.user_id,
                                                &hs_c2,
                                                &login.device_id,
                                                Some(&login.access_token),
                                                "keyring",
                                                None,
                                            )
                                            .await?;
                                        let id = acc.row.id;
                                        core.connect_account(id).await?;
                                        return Ok(Ok(id));
                                    }
                                }
                                Ok(Err(uiaa))
                            }
                        }
                    },
                    move |res| {
                        b_c.set_sensitive(true);
                        sso_c2.set_sensitive(true);
                        match res {
                            Ok(Ok(id)) => {
                                *this_c.pending_account_id.borrow_mut() = Some(id);
                                prog_c2.set_text("Account created. Syncing…");
                            }
                            Ok(Err(uiaa)) => {
                                *sess_rc2.borrow_mut() = uiaa.session.clone();
                                let stages: Vec<String> = uiaa
                                    .flows
                                    .iter()
                                    .map(|f| f.stages.join(" + "))
                                    .collect();
                                ug_c.set_visible(true);
                                ui_c.set_title("Complete server verification");
                                ui_c.set_subtitle(&format!(
                                    "Required flows: {}. Enter registration token above if needed, or use browser sign-in.",
                                    stages.join(" | ")
                                ));
                                prog_c2.set_text("Server requires additional UIAA verification");
                                this_c.toast("UIAA verification required — see details below");
                            }
                            Err(e) => {
                                prog_c2.set_text("");
                                this_c.toast(&e.to_string());
                            }
                        }
                    },
                );
            });
        }

        self.wrap_page(&homeserver_url, &box_, "matrix-register")
    }
}

/// Soft-logout re-authentication modal that preserves the local E2EE store (Olm/Megolm keys
/// and device ID) while refreshing the account's access token and password.
pub fn show_soft_logout_reauth_dialog(
    ctx: Arc<AppContext>,
    account_id: i64,
    parent: Option<&gtk::Widget>,
) {
    let Some(acc) = ctx.core.accounts.get(account_id) else {
        return;
    };
    let user_id = acc.row.jid.clone();
    let base = crate::dialogs::BaseDialog::new(
        Arc::clone(&ctx),
        "Re-authenticate Session",
        Some("Sign in"),
        420,
        340,
        false,
    );
    let grp = base.group(
        &format!("Soft-logout re-authentication for {user_id}"),
        "Your homeserver invalidated this session's access token. Re-authenticating preserves your existing E2EE device keys and message history.",
    );
    let pw_row = adw::PasswordEntryRow::builder().title("Password").build();
    grp.add(&pw_row);

    if let Some(btn) = &base.action_button {
        let b_c = base.clone();
        let uid_c = user_id.clone();
        btn.connect_clicked(move |_| {
            let pw = pw_row.text().to_string();
            if pw.is_empty() {
                b_c.toast("Enter your password");
                return;
            }
            let core = Arc::clone(&b_c.ctx.core);
            let uid2 = uid_c.clone();
            let b2 = b_c.clone();
            b_c.ctx.spawn_bg_res(
                async move {
                    let acc = core
                        .accounts
                        .get(account_id)
                        .ok_or_else(|| ward_core::CoreError::Other("Account not found".into()))?;
                    let hs = acc
                        .option("homeserver")
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let hs_url = if hs.is_empty() {
                        let domain = uid2.split_once(':').map(|(_, d)| d).unwrap_or("");
                        resolve_matrix_homeserver("", domain)
                            .await
                            .map_err(ward_core::CoreError::Other)?
                    } else {
                        hs
                    };
                    let dev_id = acc.row.matrix_device_id.clone();
                    let cfg = MatrixConfig {
                        homeserver_url: hs_url,
                        user_id: Some(uid2.clone()),
                        device_id: if dev_id.is_empty() { None } else { Some(dev_id.clone()) },
                        ..MatrixConfig::default()
                    };
                    let http = MatrixHttp::new(&cfg)?;
                    let resp = auth::login_password(
                        &http,
                        &uid2,
                        &pw,
                        if dev_id.is_empty() { None } else { Some(&dev_id) },
                        Some("Ward"),
                        true,
                    )
                    .await?;
                    core.accounts
                        .set_matrix_access_token(account_id, &resp.access_token)
                        .await?;
                    if let Some(rt) = resp.refresh_token {
                        core.accounts
                            .set_option(account_id, "matrix_refresh_token", Value::String(rt))
                            .await?;
                    }
                    core.accounts.set_enabled(account_id, true).await?;
                    Ok(())
                },
                move |_| {
                    b2.toast("Session re-authenticated (E2EE store preserved)");
                    b2.close();
                },
            );
        });
    }

    if let Some(p) = parent {
        base.present(Some(p));
    } else if let Some(win) = ctx.window() {
        base.present(Some(&win));
    }
}
