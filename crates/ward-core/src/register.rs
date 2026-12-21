//! In-Band Registration (XEP-0077), password change/deletion, and XMPP Providers list
//! (mirrors `ward/core/register.py`).

use std::time::Duration;

use ward_xmpp::XmppError;
use ward_xmpp::forms::DataForm;
pub use ward_xmpp::register::{PROVIDERS_URL, Provider, RegisterOptions, RegistrationForm};

use crate::http::{HttpClient, HttpRequestOptions};
use crate::session::AccountSession;
use crate::{CoreError, Result};

fn map_registration_err(err: XmppError) -> CoreError {
    match err {
        XmppError::Stanza { condition, text } => CoreError::Registration {
            message: if text.is_empty() {
                condition.clone()
            } else {
                text
            },
            condition,
        },
        other => CoreError::Registration {
            condition: String::new(),
            message: other.to_string(),
        },
    }
}

/// Fetch the server's XEP-0077 registration form.
pub async fn get_form(
    domain: &str,
    opts: &RegisterOptions,
    preauth: Option<&str>,
) -> Result<RegistrationForm> {
    ward_xmpp::register::get_form(domain, opts, preauth)
        .await
        .map_err(map_registration_err)
}

/// Register a new account via XEP-0077. Returns the new bare JID.
pub async fn register_account(
    domain: &str,
    username: &str,
    password: &str,
    form: Option<&DataForm>,
    legacy_extra: &[(&str, &str)],
    opts: &RegisterOptions,
    preauth: Option<&str>,
) -> Result<String> {
    ward_xmpp::register::register_account(domain, username, password, form, legacy_extra, opts, preauth)
        .await
        .map_err(map_registration_err)
}

/// Change account password on the server (XEP-0077).
pub async fn change_password(session: &AccountSession, new_password: &str) -> Result<()> {
    let client = session.need_client()?;
    ward_xmpp::register::change_password(&client, new_password, Duration::from_secs(30)).await?;
    Ok(())
}

/// Delete the account from the server (XEP-0077 cancellation).
pub async fn delete_account(session: &AccountSession) -> Result<()> {
    let client = session.need_client()?;
    ward_xmpp::register::delete_account(&client, Duration::from_secs(20)).await?;
    Ok(())
}

/// Fetch and parse the XMPP Providers JSON directory (`providers.xmpp.net`).
pub async fn fetch_providers(http: &HttpClient, proxy_url: Option<String>) -> Result<Vec<Provider>> {
    let mut opts = HttpRequestOptions::new();
    opts.proxy_url = proxy_url;
    opts.timeout = Duration::from_secs(10);
    opts.max_bytes = Some(2 * 1024 * 1024);
    let resp = http.get_bytes(PROVIDERS_URL, opts).await?;
    if resp.status != 200 {
        return Err(CoreError::Registration {
            condition: "http-error".to_string(),
            message: format!("Could not load the list of servers (HTTP {})", resp.status),
        });
    }
    let text = String::from_utf8(resp.body)
        .map_err(|e| CoreError::Registration {
            condition: "invalid-utf8".to_string(),
            message: e.to_string(),
        })?;
    ward_xmpp::register::parse_providers_json(&text).map_err(|e| CoreError::Registration {
        condition: "parse-error".to_string(),
        message: e.to_string(),
    })
}
