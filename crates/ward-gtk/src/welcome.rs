//! First-run onboarding & "Add account" wizard: Sign in, XEP-0077 registration (with providers list & CAPTCHA), and invite links.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use serde_json::{Map, Value, json};
use ward_core::{APP_ID, APP_NAME, AccountState, CoreEvent, register};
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
        let mut parsed = xmpp_uri::parse_xmpp(link.trim());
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
            .description("Private chats and groups on the open XMPP network. Your messages are end-to-end encrypted, and you can use any server, or your own.")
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
        let grp = adw::PreferencesGroup::builder()
            .title("Sign in")
            .description("Your address looks like an email address: name@server")
            .build();

        let jid_row = adw::EntryRow::builder().title("Address").build();
        jid_row.set_text(jid);
        jid_row.set_input_purpose(gtk::InputPurpose::Email);
        grp.add(&jid_row);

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

        let btn = gtk::Button::with_label("Sign in");
        btn.add_css_class("pill");
        btn.add_css_class("suggested-action");
        btn.set_halign(gtk::Align::Center);
        box_.append(&btn);

        let progress = gtk::Label::new(None);
        progress.add_css_class("dim-label");
        progress.set_wrap(true);
        progress.set_justify(gtk::Justification::Center);
        box_.append(&progress);

        let do_signin = {
            let this = self.clone();
            let jid_r = jid_row.clone();
            let pw_r = pw_row.clone();
            let st_r = store_row.clone();
            let cc = conn_ctrls.clone();
            let btn_c = btn.clone();
            let prog_c = progress.clone();
            move || {
                let raw_jid = bare_jid(jid_r.text().trim());
                let pw = pw_r.text().to_string();
                if !valid_bare_jid(&raw_jid) || !raw_jid.contains('@') {
                    this.toast("Enter your full address, like alex@example.org");
                    return;
                }
                if pw.is_empty() {
                    this.toast("Enter your password");
                    return;
                }
                let mode = ["keyring", "file", "never"][st_r.selected() as usize].to_string();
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

    fn build_servers_page(&self) -> adw::NavigationPage {
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 18);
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
        domain_row.connect_apply(move |e| {
            this1.fetch_registration_form(
                e.text().trim().to_lowercase(),
                String::new(),
                cc1.to_register_options(),
                cc1.to_account_options(),
            );
        });
        let this2 = self.clone();
        let cc2 = conn_ctrls.clone();
        domain_row.connect_entry_activated(move |e| {
            this2.fetch_registration_form(
                e.text().trim().to_lowercase(),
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
}
