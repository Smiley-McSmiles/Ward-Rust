//! Lean Matrix HTTP client wrapping `reqwest` with rate-limit backoff,
//! bearer token injection, automatic `M_UNKNOWN_TOKEN` refresh, and DevTools tracing.

use crate::{MatrixConfig, MatrixError, Result};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};

/// Raw HTTP trace event emitted for Ward's Developer Tools Protocol Console.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpTrace {
    pub method: String,
    pub path: String,
    pub status: u16,
    pub duration_ms: u64,
    pub request_body: Option<String>,
    pub response_body: Option<String>,
}

pub type TraceHook = Arc<dyn Fn(HttpTrace) + Send + Sync>;

/// Callback invoked when the server returns `M_UNKNOWN_TOKEN` (`soft_logout: true` or expired)
/// and a refresh token is available. Returns `(new_access_token, Option<new_refresh_token>)`.
pub type TokenRefreshHook = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(String, Option<String>)>> + Send>>
        + Send
        + Sync,
>;

#[derive(Debug, Deserialize)]
struct MatrixApiErrorBody {
    errcode: Option<String>,
    error: Option<String>,
    retry_after_ms: Option<u64>,
    #[serde(default)]
    soft_logout: bool,
}

pub fn normalize_homeserver_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    }
}

fn format_reqwest_error(e: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut msg = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    msg
}

#[derive(Clone)]
pub struct MatrixHttp {
    client: Client,
    homeserver: Arc<RwLock<String>>,
    access_token: Arc<RwLock<Option<String>>>,
    refresh_token: Arc<RwLock<Option<String>>>,
    trace_hook: Arc<RwLock<Option<TraceHook>>>,
    refresh_hook: Arc<RwLock<Option<TokenRefreshHook>>>,
    refresh_lock: Arc<Mutex<()>>,
    max_retries: u32,
}

impl MatrixHttp {
    pub fn new(config: &MatrixConfig) -> Result<Self> {
        let mut builder = Client::builder()
            .user_agent(&config.user_agent)
            .timeout(Duration::from_secs(config.timeout_secs));

        #[cfg(target_os = "android")]
        {
            let root_store = rustls::RootCertStore::from_iter(
                webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
            );
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| MatrixError::Http(format!("TLS protocol setup failed: {e}")))?
            .with_root_certificates(root_store)
            .with_no_client_auth();
            tls_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            builder = builder.use_preconfigured_tls(tls_cfg);
        }

        #[cfg(not(target_os = "android"))]
        {
            builder = builder.use_rustls_tls();
        }

        if let Some(proxy_url) = &config.proxy_url
            && !proxy_url.is_empty()
        {
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|e| MatrixError::Http(format!("invalid proxy URL: {e}")))?;
            builder = builder.proxy(proxy);
        }

        let client = builder.build().map_err(|e| {
            MatrixError::Http(format!(
                "failed to build HTTP client: {}",
                format_reqwest_error(&e)
            ))
        })?;

        let hs = normalize_homeserver_url(&config.homeserver_url);

        Ok(Self {
            client,
            homeserver: Arc::new(RwLock::new(hs)),
            access_token: Arc::new(RwLock::new(config.access_token.clone())),
            refresh_token: Arc::new(RwLock::new(config.refresh_token.clone())),
            trace_hook: Arc::new(RwLock::new(None)),
            refresh_hook: Arc::new(RwLock::new(None)),
            refresh_lock: Arc::new(Mutex::new(())),
            max_retries: 4,
        })
    }

    pub async fn set_homeserver(&self, url: impl Into<String>) {
        let mut hs = self.homeserver.write().await;
        *hs = normalize_homeserver_url(&url.into());
    }

    pub async fn homeserver(&self) -> String {
        self.homeserver.read().await.clone()
    }

    pub async fn set_tokens(&self, access: Option<String>, refresh: Option<String>) {
        *self.access_token.write().await = access;
        if refresh.is_some() {
            *self.refresh_token.write().await = refresh;
        }
    }

    pub async fn access_token(&self) -> Option<String> {
        self.access_token.read().await.clone()
    }

    pub async fn refresh_token(&self) -> Option<String> {
        self.refresh_token.read().await.clone()
    }

    pub async fn set_trace_hook(&self, hook: Option<TraceHook>) {
        *self.trace_hook.write().await = hook;
    }

    pub async fn set_refresh_hook(&self, hook: Option<TokenRefreshHook>) {
        *self.refresh_hook.write().await = hook;
    }

    pub fn raw_client(&self) -> &Client {
        &self.client
    }

    pub async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request_json(Method::GET, path, Option::<&Value>::None, true)
            .await
    }

    pub async fn get_json_unauth<T: DeserializeOwned>(&self, full_url: &str) -> Result<T> {
        let started = std::time::Instant::now();
        let resp = self
            .client
            .get(full_url)
            .send()
            .await
            .map_err(|e| MatrixError::Http(format_reqwest_error(&e)))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| MatrixError::Http(format_reqwest_error(&e)))?;
        self.emit_trace("GET", full_url, status, started, None, Some(&text))
            .await;
        Self::decode_response(status, &text)
    }

    pub async fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.request_json(Method::POST, path, Some(body), true)
            .await
    }

    pub async fn post_json_unauth<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.request_json(Method::POST, path, Some(body), false)
            .await
    }

    pub async fn put_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.request_json(Method::PUT, path, Some(body), true)
            .await
    }

    pub async fn delete_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<&B>,
    ) -> Result<T> {
        self.request_json(Method::DELETE, path, body, true).await
    }

    async fn try_refresh_token(&self, used_token: Option<&str>) -> bool {
        let _guard = self.refresh_lock.lock().await;
        let current = self.access_token.read().await.clone();
        if current.is_some() && current.as_deref() != used_token {
            // Another concurrent request already rotated the token while we waited.
            return true;
        }
        let Some(rt) = self.refresh_token.read().await.clone() else {
            return false;
        };
        let Some(hook) = self.refresh_hook.read().await.clone() else {
            return false;
        };
        match hook(rt).await {
            Ok((new_access, new_refresh)) => {
                self.set_tokens(Some(new_access), new_refresh).await;
                true
            }
            Err(e) => {
                tracing::warn!("Matrix access token refresh failed: {e}");
                false
            }
        }
    }

    pub async fn request_json<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
        auth: bool,
    ) -> Result<T> {
        let body_str = body
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;

        let mut refreshed_once = false;
        let mut attempt = 0u32;

        loop {
            attempt += 1;
            let base = self.homeserver.read().await.clone();
            let url = if path.starts_with("http://") || path.starts_with("https://") {
                path.to_string()
            } else {
                format!("{base}{path}")
            };

            let used_token = if auth {
                self.access_token.read().await.clone()
            } else {
                None
            };
            let mut req: RequestBuilder = self.client.request(method.clone(), &url);
            if let Some(ref tok) = used_token {
                req = req.bearer_auth(tok);
            }
            if let Some(ref json_str) = body_str {
                req = req
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(json_str.clone());
            }

            let started = std::time::Instant::now();
            let resp = req
                .send()
                .await
                .map_err(|e| MatrixError::Http(format_reqwest_error(&e)))?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .map_err(|e| MatrixError::Http(format_reqwest_error(&e)))?;

            self.emit_trace(
                method.as_str(),
                path,
                status,
                started,
                body_str.as_deref(),
                Some(&text),
            )
            .await;

            if status == StatusCode::TOO_MANY_REQUESTS && attempt <= self.max_retries {
                let retry_ms = serde_json::from_str::<MatrixApiErrorBody>(&text)
                    .ok()
                    .and_then(|b| b.retry_after_ms)
                    .unwrap_or(1000 * u64::from(attempt));
                tokio::time::sleep(Duration::from_millis(retry_ms.min(30_000))).await;
                continue;
            }

            if status == StatusCode::UNAUTHORIZED
                && auth
                && !refreshed_once
                && let Ok(err_body) = serde_json::from_str::<MatrixApiErrorBody>(&text)
                && err_body.errcode.as_deref() == Some("M_UNKNOWN_TOKEN")
                && self.try_refresh_token(used_token.as_deref()).await
            {
                refreshed_once = true;
                continue;
            }

            return Self::decode_response(status, &text);
        }
    }

    pub async fn get_bytes(&self, path: &str, auth: bool) -> Result<(Vec<u8>, Option<String>)> {
        let mut refreshed_once = false;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let base = self.homeserver.read().await.clone();
            let url = if path.starts_with("http://") || path.starts_with("https://") {
                path.to_string()
            } else {
                format!("{base}{path}")
            };
            let used_token = if auth {
                self.access_token.read().await.clone()
            } else {
                None
            };
            let mut req = self.client.get(&url);
            if let Some(ref tok) = used_token {
                req = req.bearer_auth(tok);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| MatrixError::Http(format_reqwest_error(&e)))?;
            let status = resp.status();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(ToOwned::to_owned);
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| MatrixError::Http(format_reqwest_error(&e)))?;
            if !status.is_success() {
                let text = String::from_utf8_lossy(&bytes);
                if status == StatusCode::TOO_MANY_REQUESTS && attempt <= self.max_retries {
                    let retry_ms = serde_json::from_str::<MatrixApiErrorBody>(&text)
                        .ok()
                        .and_then(|b| b.retry_after_ms)
                        .unwrap_or(1000 * u64::from(attempt));
                    tokio::time::sleep(Duration::from_millis(retry_ms.min(30_000))).await;
                    continue;
                }
                if status == StatusCode::UNAUTHORIZED
                    && auth
                    && !refreshed_once
                    && let Ok(err_body) = serde_json::from_str::<MatrixApiErrorBody>(&text)
                    && err_body.errcode.as_deref() == Some("M_UNKNOWN_TOKEN")
                    && self.try_refresh_token(used_token.as_deref()).await
                {
                    refreshed_once = true;
                    continue;
                }
                return Self::decode_response::<()>(status, &text).map(|_| unreachable!());
            }
            return Ok((bytes.to_vec(), content_type));
        }
    }

    pub async fn post_bytes<T: DeserializeOwned>(
        &self,
        path: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<T> {
        let mut refreshed_once = false;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let base = self.homeserver.read().await.clone();
            let url = format!("{base}{path}");
            let used_token = self.access_token.read().await.clone();
            let mut req = self
                .client
                .post(&url)
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(bytes.clone());
            if let Some(ref tok) = used_token {
                req = req.bearer_auth(tok);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| MatrixError::Http(format_reqwest_error(&e)))?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .map_err(|e| MatrixError::Http(format_reqwest_error(&e)))?;
            if status == StatusCode::TOO_MANY_REQUESTS && attempt <= self.max_retries {
                let retry_ms = serde_json::from_str::<MatrixApiErrorBody>(&text)
                    .ok()
                    .and_then(|b| b.retry_after_ms)
                    .unwrap_or(1000 * u64::from(attempt));
                tokio::time::sleep(Duration::from_millis(retry_ms.min(30_000))).await;
                continue;
            }
            if status == StatusCode::UNAUTHORIZED
                && !refreshed_once
                && let Ok(err_body) = serde_json::from_str::<MatrixApiErrorBody>(&text)
                && err_body.errcode.as_deref() == Some("M_UNKNOWN_TOKEN")
                && self.try_refresh_token(used_token.as_deref()).await
            {
                refreshed_once = true;
                continue;
            }
            return Self::decode_response(status, &text);
        }
    }

    fn decode_response<T: DeserializeOwned>(status: StatusCode, text: &str) -> Result<T> {
        if status.is_success() {
            let body = if text.trim().is_empty() { "{}" } else { text };
            return serde_json::from_str(body)
                .map_err(|e| MatrixError::Serialization(format!("{e}: {text}")));
        }

        if let Ok(err_body) = serde_json::from_str::<MatrixApiErrorBody>(text)
            && let Some(errcode) = err_body.errcode
        {
            return Err(MatrixError::Api {
                status: status.as_u16(),
                errcode,
                error: err_body.error.unwrap_or_default(),
                retry_after_ms: err_body.retry_after_ms,
                soft_logout: err_body.soft_logout,
            });
        }

        Err(MatrixError::Http(format!("HTTP {}: {text}", status.as_u16())))
    }

    async fn emit_trace(
        &self,
        method: &str,
        path: &str,
        status: StatusCode,
        started: std::time::Instant,
        request_body: Option<&str>,
        response_body: Option<&str>,
    ) {
        if let Some(hook) = self.trace_hook.read().await.as_ref() {
            let truncate = |s: &str| {
                if s.len() > 2048 {
                    let mut end = 2048;
                    while end > 0 && !s.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}…", &s[..end])
                } else {
                    s.to_string()
                }
            };
            hook(HttpTrace {
                method: method.to_string(),
                path: path.to_string(),
                status: status.as_u16(),
                duration_ms: started.elapsed().as_millis() as u64,
                request_body: request_body.map(truncate),
                response_body: response_body.map(truncate),
            });
        }
    }
}

/// Percent-encode a Matrix path segment (room ID, event ID, user ID, media ID, etc.).
pub fn encode_path_segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn concurrent_unknown_token_refreshes_once_and_retries() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (status, body) = if req.contains("Bearer new_tok") {
                        ("200 OK", r#"{"ok":true}"#)
                    } else {
                        (
                            "401 Unauthorized",
                            r#"{"errcode":"M_UNKNOWN_TOKEN","error":"Token is not active"}"#,
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cfg = MatrixConfig {
            homeserver_url: format!("http://{addr}"),
            access_token: Some("expired_tok".to_string()),
            refresh_token: Some("rt_1".to_string()),
            ..Default::default()
        };
        let http = MatrixHttp::new(&cfg).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        http.set_refresh_hook(Some(Arc::new(move |_rt| {
            let c = Arc::clone(&calls_c);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                Ok(("new_tok".to_string(), Some("rt_2".to_string())))
            })
        })))
        .await;

        let (r1, r2) = tokio::join!(
            http.get_json::<Value>("/_matrix/client/v3/joined_rooms"),
            http.get_json::<Value>("/_matrix/client/v3/joined_rooms"),
        );
        assert_eq!(r1.unwrap()["ok"], true);
        assert_eq!(r2.unwrap()["ok"], true);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(http.refresh_token().await.as_deref(), Some("rt_2"));
    }

    #[test]
    fn normalize_homeserver_url_adds_https_and_strips_slashes() {
        assert_eq!(normalize_homeserver_url("matrix.org/"), "https://matrix.org");
        assert_eq!(
            normalize_homeserver_url("  https://matrix-client.matrix.org/// "),
            "https://matrix-client.matrix.org"
        );
        assert_eq!(
            normalize_homeserver_url("http://localhost:8008/"),
            "http://localhost:8008"
        );
        assert_eq!(normalize_homeserver_url("   "), "");
    }
}
