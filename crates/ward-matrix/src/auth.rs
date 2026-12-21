//! Matrix authentication: Password, SSO loopback, OIDC/MAS (MSC3861) PKCE +
//! refresh token rotation, UIAA registration, logout, and device management.

use crate::discovery::AuthMetadata;
use crate::http::{MatrixHttp, encode_path_segment};
use crate::{MatrixError, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginFlowsResponse {
    pub flows: Vec<LoginFlow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginFlow {
    #[serde(rename = "type")]
    pub flow_type: String,
    #[serde(default)]
    pub identity_providers: Vec<SsoIdentityProvider>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SsoIdentityProvider {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub brand: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginResponse {
    pub user_id: String,
    pub access_token: String,
    pub device_id: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in_ms: Option<u64>,
    #[serde(default)]
    pub home_server: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoamiResponse {
    pub user_id: String,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub is_guest: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub last_seen_ip: Option<String>,
    #[serde(default)]
    pub last_seen_ts: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicesListResponse {
    pub devices: Vec<DeviceInfo>,
}

/// User-Interactive Authentication API (UIAA) challenge returned on HTTP 401.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaaSession {
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub flows: Vec<UiaaFlow>,
    #[serde(default)]
    pub completed: Vec<String>,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub errcode: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaaFlow {
    pub stages: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum UiaaResponse {
    Completed(LoginResponse),
    AuthRequired(UiaaSession),
}

pub async fn get_login_flows(http: &MatrixHttp) -> Result<LoginFlowsResponse> {
    http.get_json("/_matrix/client/v3/login").await
}

pub async fn login_password(
    http: &MatrixHttp,
    user: &str,
    password: &str,
    device_id: Option<&str>,
    initial_device_display_name: Option<&str>,
    request_refresh_token: bool,
) -> Result<LoginResponse> {
    let mut body = json!({
        "type": "m.login.password",
        "identifier": {
            "type": "m.id.user",
            "user": user,
        },
        "password": password,
        "refresh_token": request_refresh_token,
    });
    if let Some(did) = device_id {
        body["device_id"] = json!(did);
    }
    if let Some(name) = initial_device_display_name {
        body["initial_device_display_name"] = json!(name);
    }

    let resp: LoginResponse = http.post_json_unauth("/_matrix/client/v3/login", &body).await?;
    http.set_tokens(Some(resp.access_token.clone()), resp.refresh_token.clone())
        .await;
    Ok(resp)
}

pub async fn login_token(
    http: &MatrixHttp,
    token: &str,
    device_id: Option<&str>,
    initial_device_display_name: Option<&str>,
    request_refresh_token: bool,
) -> Result<LoginResponse> {
    let mut body = json!({
        "type": "m.login.token",
        "token": token,
        "refresh_token": request_refresh_token,
    });
    if let Some(did) = device_id {
        body["device_id"] = json!(did);
    }
    if let Some(name) = initial_device_display_name {
        body["initial_device_display_name"] = json!(name);
    }
    let resp: LoginResponse = http.post_json_unauth("/_matrix/client/v3/login", &body).await?;
    http.set_tokens(Some(resp.access_token.clone()), resp.refresh_token.clone())
        .await;
    Ok(resp)
}

pub async fn refresh_legacy_token(http: &MatrixHttp, refresh_token: &str) -> Result<RefreshResponse> {
    let body = json!({ "refresh_token": refresh_token });
    let resp: RefreshResponse = http.post_json_unauth("/_matrix/client/v3/refresh", &body).await?;
    http.set_tokens(Some(resp.access_token.clone()), resp.refresh_token.clone())
        .await;
    Ok(resp)
}

/// Loopback HTTP server for Matrix SSO (`m.login.sso`) and OIDC callbacks.
pub struct SsoLoopbackServer {
    listener: TcpListener,
    pub port: u16,
    pub redirect_url: String,
}

impl SsoLoopbackServer {
    pub async fn bind() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| MatrixError::Auth(format!("failed to bind loopback callback: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| MatrixError::Auth(e.to_string()))?
            .port();
        let redirect_url = format!("http://127.0.0.1:{port}/callback");
        Ok(Self {
            listener,
            port,
            redirect_url,
        })
    }

    pub async fn sso_redirect_url(&self, http: &MatrixHttp, idp_id: Option<&str>) -> String {
        let base = http.homeserver().await;
        let enc_redirect: String =
            url::form_urlencoded::byte_serialize(self.redirect_url.as_bytes()).collect();
        match idp_id {
            Some(id) if !id.is_empty() => format!(
                "{base}/_matrix/client/v3/login/sso/redirect/{}?redirectUrl={enc_redirect}",
                encode_path_segment(id)
            ),
            _ => format!("{base}/_matrix/client/v3/login/sso/redirect?redirectUrl={enc_redirect}"),
        }
    }

    /// Wait for the browser redirect callback and return all query parameters.
    pub async fn wait_for_callback(self) -> Result<Vec<(String, String)>> {
        let (mut stream, _) = self
            .listener
            .accept()
            .await
            .map_err(|e| MatrixError::Auth(format!("loopback accept failed: {e}")))?;

        let mut buf = vec![0u8; 8192];
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| MatrixError::Auth(format!("loopback read failed: {e}")))?;
        let req_str = String::from_utf8_lossy(&buf[..n]);
        let first_line = req_str.lines().next().unwrap_or("");
        let path_and_query = first_line.split_whitespace().nth(1).unwrap_or("/");

        let html = "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n\
            <!doctype html><html><body><h2>Authentication complete</h2>\
            <p>You can close this window and return to Ward.</p></body></html>";
        let _ = stream.write_all(html.as_bytes()).await;
        let _ = stream.shutdown().await;

        let (_, query) = path_and_query.split_once('?').unwrap_or((path_and_query, ""));
        let params: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        Ok(params)
    }
}

/// OIDC / Matrix Authentication Service (MSC3861 / CS v1.15) PKCE S256 flow.
#[derive(Debug, Clone)]
pub struct OidcPkceFlow {
    pub metadata: AuthMetadata,
    pub client_id: String,
    pub redirect_uri: String,
    pub device_id: String,
    pub code_verifier: String,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcTokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub scope: Option<String>,
}

impl OidcPkceFlow {
    pub fn new(
        metadata: AuthMetadata,
        client_id: impl Into<String>,
        redirect_uri: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Result<Self> {
        let mut verifier_bytes = [0u8; 32];
        getrandom::fill(&mut verifier_bytes)
            .map_err(|e| MatrixError::Crypto(format!("RNG failed: {e}")))?;
        let code_verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
        let state = uuid::Uuid::new_v4().to_string();

        Ok(Self {
            metadata,
            client_id: client_id.into(),
            redirect_uri: redirect_uri.into(),
            device_id: device_id.into(),
            code_verifier,
            state,
        })
    }

    pub fn code_challenge(&self) -> String {
        let hash = Sha256::digest(self.code_verifier.as_bytes());
        URL_SAFE_NO_PAD.encode(hash)
    }

    pub fn authorization_url(&self) -> Result<String> {
        let mut parsed = url::Url::parse(&self.metadata.authorization_endpoint)
            .map_err(|e| MatrixError::Auth(format!("invalid authorization_endpoint: {e}")))?;
        let scope = format!(
            "openid urn:matrix:org.matrix.msc2967.client:api:* urn:matrix:org.matrix.msc2967.client:device:{}",
            self.device_id
        );
        parsed
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", &scope)
            .append_pair("state", &self.state)
            .append_pair("code_challenge", &self.code_challenge())
            .append_pair("code_challenge_method", "S256");
        Ok(parsed.to_string())
    }

    pub async fn exchange_code(&self, http: &MatrixHttp, code: &str) -> Result<OidcTokenResponse> {
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &self.redirect_uri),
            ("client_id", &self.client_id),
            ("code_verifier", &self.code_verifier),
        ];
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let resp = http
            .raw_client()
            .post(&self.metadata.token_endpoint)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_err(|e| MatrixError::Auth(e.to_string()))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| MatrixError::Auth(e.to_string()))?;
        if !status.is_success() {
            return Err(MatrixError::Auth(format!(
                "OIDC token exchange failed ({}): {text}",
                status.as_u16()
            )));
        }
        let tok: OidcTokenResponse = serde_json::from_str(&text)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;
        http.set_tokens(Some(tok.access_token.clone()), tok.refresh_token.clone())
            .await;
        Ok(tok)
    }

    pub async fn refresh_access_token(
        http: &MatrixHttp,
        token_endpoint: &str,
        client_id: &str,
        refresh_token: &str,
    ) -> Result<OidcTokenResponse> {
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
        ];
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let resp = http
            .raw_client()
            .post(token_endpoint)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_err(|e| MatrixError::Auth(e.to_string()))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| MatrixError::Auth(e.to_string()))?;
        if !status.is_success() {
            return Err(MatrixError::Auth(format!(
                "OIDC refresh failed ({}): {text}",
                status.as_u16()
            )));
        }
        let tok: OidcTokenResponse = serde_json::from_str(&text)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;
        http.set_tokens(Some(tok.access_token.clone()), tok.refresh_token.clone())
            .await;
        Ok(tok)
    }
}

/// Interactive UIAA registration (`POST /_matrix/client/v3/register`).
pub async fn register_uiaa(
    http: &MatrixHttp,
    username: &str,
    password: &str,
    device_id: Option<&str>,
    initial_device_display_name: Option<&str>,
    auth: Option<Value>,
) -> Result<UiaaResponse> {
    let mut body = json!({
        "username": username,
        "password": password,
    });
    if let Some(did) = device_id {
        body["device_id"] = json!(did);
    }
    if let Some(name) = initial_device_display_name {
        body["initial_device_display_name"] = json!(name);
    }
    if let Some(a) = auth {
        body["auth"] = a;
    }

    let base = http.homeserver().await;
    let url = format!("{base}/_matrix/client/v3/register");
    let resp = http
        .raw_client()
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| MatrixError::Http(e.to_string()))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| MatrixError::Http(e.to_string()))?;

    if status == reqwest::StatusCode::UNAUTHORIZED {
        let session: UiaaSession = serde_json::from_str(&text)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;
        return Ok(UiaaResponse::AuthRequired(session));
    }
    if status.is_success() {
        let login: LoginResponse = serde_json::from_str(&text)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;
        http.set_tokens(Some(login.access_token.clone()), login.refresh_token.clone())
            .await;
        return Ok(UiaaResponse::Completed(login));
    }
    Err(MatrixError::Auth(format!(
        "registration failed ({}): {text}",
        status.as_u16()
    )))
}

pub async fn logout(http: &MatrixHttp) -> Result<()> {
    let _: Value = http.post_json("/_matrix/client/v3/logout", &json!({})).await?;
    http.set_tokens(None, None).await;
    Ok(())
}

pub async fn logout_all(http: &MatrixHttp) -> Result<()> {
    let _: Value = http
        .post_json("/_matrix/client/v3/logout/all", &json!({}))
        .await?;
    http.set_tokens(None, None).await;
    Ok(())
}

pub async fn whoami(http: &MatrixHttp) -> Result<WhoamiResponse> {
    http.get_json("/_matrix/client/v3/account/whoami").await
}

pub async fn list_devices(http: &MatrixHttp) -> Result<DevicesListResponse> {
    http.get_json("/_matrix/client/v3/devices").await
}

pub async fn get_device(http: &MatrixHttp, device_id: &str) -> Result<DeviceInfo> {
    let path = format!("/_matrix/client/v3/devices/{}", encode_path_segment(device_id));
    http.get_json(&path).await
}

pub async fn update_device_display_name(
    http: &MatrixHttp,
    device_id: &str,
    display_name: &str,
) -> Result<()> {
    let path = format!("/_matrix/client/v3/devices/{}", encode_path_segment(device_id));
    let _: Value = http
        .put_json(&path, &json!({ "display_name": display_name }))
        .await?;
    Ok(())
}

pub async fn delete_device(
    http: &MatrixHttp,
    device_id: &str,
    auth: Option<Value>,
) -> Result<Option<UiaaSession>> {
    let path = format!("/_matrix/client/v3/devices/{}", encode_path_segment(device_id));
    let body = match auth {
        Some(a) => json!({ "auth": a }),
        None => json!({}),
    };
    request_uiaa_json(http, reqwest::Method::DELETE, &path, &body).await
}

/// Build a Matrix UIAA `m.login.password` auth payload (or pass through raw JSON auth object).
pub fn build_uiaa_password_auth(
    user_id: &str,
    password: &str,
    session: Option<&str>,
) -> Option<Value> {
    let trimmed = password.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{')
        && let Ok(mut val) = serde_json::from_str::<Value>(trimmed)
    {
        if let Some(sess) = session.filter(|s| !s.is_empty())
            && val.get("session").is_none()
            && let Some(obj) = val.as_object_mut()
        {
            obj.insert("session".to_string(), json!(sess));
        }
        return Some(val);
    }
    let mut auth = json!({
        "type": "m.login.password",
        "identifier": {
            "type": "m.id.user",
            "user": user_id,
        },
        "password": password,
    });
    if let Some(sess) = session.filter(|s| !s.is_empty()) {
        auth["session"] = json!(sess);
    }
    Some(auth)
}

pub async fn change_password(
    http: &MatrixHttp,
    new_password: &str,
    logout_devices: bool,
    auth: Option<Value>,
) -> Result<()> {
    let mut body = json!({
        "new_password": new_password,
        "logout_devices": logout_devices,
    });
    if let Some(a) = auth {
        body["auth"] = a;
    }
    let _: Value = http
        .post_json("/_matrix/client/v3/account/password", &body)
        .await?;
    Ok(())
}

pub async fn deactivate_account(
    http: &MatrixHttp,
    erase: bool,
    auth: Option<Value>,
) -> Result<()> {
    let mut body = json!({ "erase": erase });
    if let Some(a) = auth {
        body["auth"] = a;
    }
    let _: Value = http
        .post_json("/_matrix/client/v3/account/deactivate", &body)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThirdPartyIdentifier {
    pub medium: String,
    pub address: String,
    #[serde(default)]
    pub validated_at: Option<u64>,
    #[serde(default)]
    pub added_at: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ThreePidsResponse {
    #[serde(default)]
    pub threepids: Vec<ThirdPartyIdentifier>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RequestTokenResponse {
    pub sid: String,
    #[serde(default)]
    pub submit_url: Option<String>,
}

pub(crate) async fn request_uiaa_json(
    http: &MatrixHttp,
    method: reqwest::Method,
    path: &str,
    body: &Value,
) -> Result<Option<UiaaSession>> {
    let base = http.homeserver().await;
    let url = format!("{base}{path}");
    let mut req = http.raw_client().request(method, &url).json(body);
    if let Some(tok) = http.access_token().await {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| MatrixError::Http(e.to_string()))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| MatrixError::Http(e.to_string()))?;

    if status == reqwest::StatusCode::UNAUTHORIZED {
        let session: UiaaSession = serde_json::from_str(&text)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;
        return Ok(Some(session));
    }
    if status.is_success() {
        return Ok(None);
    }
    Err(MatrixError::Auth(format!(
        "request to {path} failed ({}): {text}",
        status.as_u16()
    )))
}

async fn post_uiaa_json(
    http: &MatrixHttp,
    path: &str,
    body: &Value,
) -> Result<Option<UiaaSession>> {
    request_uiaa_json(http, reqwest::Method::POST, path, body).await
}

pub async fn change_password_uiaa(
    http: &MatrixHttp,
    new_password: &str,
    logout_devices: bool,
    auth: Option<Value>,
) -> Result<Option<UiaaSession>> {
    let mut body = json!({
        "new_password": new_password,
        "logout_devices": logout_devices,
    });
    if let Some(a) = auth {
        body["auth"] = a;
    }
    post_uiaa_json(http, "/_matrix/client/v3/account/password", &body).await
}

pub async fn deactivate_account_uiaa(
    http: &MatrixHttp,
    erase: bool,
    auth: Option<Value>,
) -> Result<Option<UiaaSession>> {
    let mut body = json!({ "erase": erase });
    if let Some(a) = auth {
        body["auth"] = a;
    }
    post_uiaa_json(http, "/_matrix/client/v3/account/deactivate", &body).await
}

pub async fn list_3pids(http: &MatrixHttp) -> Result<Vec<ThirdPartyIdentifier>> {
    let resp: ThreePidsResponse = http.get_json("/_matrix/client/v3/account/3pid").await?;
    Ok(resp.threepids)
}

pub async fn request_email_token(
    http: &MatrixHttp,
    client_secret: &str,
    email: &str,
    send_attempt: u32,
    next_link: Option<&str>,
) -> Result<RequestTokenResponse> {
    let mut body = json!({
        "client_secret": client_secret,
        "email": email,
        "send_attempt": send_attempt,
    });
    if let Some(nl) = next_link {
        body["next_link"] = json!(nl);
    }
    http.post_json("/_matrix/client/v3/account/3pid/email/requestToken", &body)
        .await
}

pub async fn add_3pid(
    http: &MatrixHttp,
    client_secret: &str,
    sid: &str,
    auth: Option<Value>,
) -> Result<Option<UiaaSession>> {
    let mut body = json!({
        "client_secret": client_secret,
        "sid": sid,
    });
    if let Some(a) = auth {
        body["auth"] = a;
    }
    post_uiaa_json(http, "/_matrix/client/v3/account/3pid/add", &body).await
}

pub async fn delete_3pid(
    http: &MatrixHttp,
    medium: &str,
    address: &str,
) -> Result<String> {
    #[derive(Deserialize)]
    struct UnbindResp {
        #[serde(default)]
        id_server_unbind_result: String,
    }
    let resp: UnbindResp = http
        .post_json(
            "/_matrix/client/v3/account/3pid/delete",
            &json!({ "medium": medium, "address": address }),
        )
        .await?;
    Ok(resp.id_server_unbind_result)
}
