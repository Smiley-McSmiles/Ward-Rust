//! Async HTTP(S) client built on `reqwest` (rustls ring provider, SOCKS5/HTTP proxy,
//! streaming file upload/download, redirect safety, size limits, cancellation).

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use reqwest::{Client, Method, Proxy, redirect::Policy};
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};
use url::Url;

use crate::{APP_NAME, CoreError, Result};

pub const CHUNK_SIZE: usize = 64 * 1024;
pub const MAX_REDIRECTS: usize = 5;

static RUSTLS_INIT: Once = Once::new();

#[allow(deprecated)]
pub fn ensure_rustls_provider() {
    RUSTLS_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub url: String,
}

pub type ProgressCallback = Arc<dyn Fn(u64, u64) + Send + Sync>;

#[derive(Clone)]
pub struct Transfer {
    pub total: Arc<AtomicU64>,
    pub done: Arc<AtomicU64>,
    pub cancelled: Arc<AtomicBool>,
    pub on_progress: Option<ProgressCallback>,
}

impl Transfer {
    pub fn new(total: u64, on_progress: Option<ProgressCallback>) -> Self {
        Self {
            total: Arc::new(AtomicU64::new(total)),
            done: Arc::new(AtomicU64::new(0)),
            cancelled: Arc::new(AtomicBool::new(false)),
            on_progress,
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::SeqCst);
    }

    pub fn reset_done(&self) {
        self.done.store(0, Ordering::SeqCst);
    }

    pub fn tick(&self, delta: u64) -> Result<()> {
        if self.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let d = self.done.fetch_add(delta, Ordering::SeqCst) + delta;
        if let Some(ref cb) = self.on_progress {
            cb(d, self.total.load(Ordering::SeqCst));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct HttpRequestOptions {
    pub headers: HashMap<String, String>,
    pub proxy_url: Option<String>,
    pub timeout: Duration,
    pub max_bytes: Option<u64>,
    pub allow_http: bool,
    pub redirects: usize,
}

impl HttpRequestOptions {
    pub fn new() -> Self {
        Self {
            headers: HashMap::new(),
            proxy_url: None,
            timeout: Duration::from_secs(30),
            max_bytes: None,
            allow_http: std::env::var("WARD_ALLOW_HTTP").is_ok_and(|v| !v.is_empty()),
            redirects: MAX_REDIRECTS,
        }
    }
}

#[derive(Clone, Default)]
pub struct HttpClient {
    _private: (),
}

struct UploadFileStream {
    file: tokio::fs::File,
    transfer: Option<Transfer>,
    buf: Vec<u8>,
}

impl Stream for UploadFileStream {
    type Item = std::io::Result<Vec<u8>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.transfer.as_ref().is_some_and(Transfer::is_cancelled) {
            return Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ))));
        }
        let mut rb = ReadBuf::new(&mut this.buf);
        match Pin::new(&mut this.file).poll_read(cx, &mut rb) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Ready(Ok(())) => {
                let n = rb.filled().len();
                if n == 0 {
                    return Poll::Ready(None);
                }
                if let Some(ref tr) = this.transfer
                    && tr.tick(n as u64).is_err()
                {
                    return Poll::Ready(Some(Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cancelled",
                    ))));
                }
                Poll::Ready(Some(Ok(rb.filled().to_vec())))
            }
        }
    }
}

impl HttpClient {
    pub fn new() -> Self {
        ensure_rustls_provider();
        Self { _private: () }
    }

    fn build_client(&self, opts: &HttpRequestOptions) -> Result<Client> {
        ensure_rustls_provider();
        let ua = format!("{APP_NAME}/{}", env!("CARGO_PKG_VERSION"));
        let mut builder = Client::builder()
            .user_agent(ua)
            .timeout(opts.timeout)
            .redirect(Policy::none());

        if let Some(ref purl) = opts.proxy_url
            && !purl.trim().is_empty()
        {
            let proxy = Proxy::all(purl.trim())
                .map_err(|e| CoreError::Other(format!("invalid proxy URL: {e}")))?;
            builder = builder.proxy(proxy);
        }

        if let Ok(extra) = std::env::var("WARD_EXTRA_CA")
            && !extra.is_empty()
            && Path::new(&extra).is_file()
            && let Ok(pem) = std::fs::read(&extra)
            && let Ok(cert) = reqwest::Certificate::from_pem(&pem)
        {
            builder = builder.add_root_certificate(cert);
        }

        builder
            .build()
            .map_err(|e| CoreError::Other(format!("HTTP client build failed: {e}")))
    }

    pub async fn get_bytes(&self, url: &str, opts: HttpRequestOptions) -> Result<HttpResponse> {
        self.request(Method::GET, url, None, None, None, None, opts)
            .await
    }

    pub async fn put_file(
        &self,
        url: &str,
        file_path: &Path,
        transfer: Option<Transfer>,
        opts: HttpRequestOptions,
    ) -> Result<HttpResponse> {
        self.request(Method::PUT, url, None, Some(file_path), None, transfer, opts)
            .await
    }

    pub async fn download_file(
        &self,
        url: &str,
        out_path: &Path,
        transfer: Option<Transfer>,
        opts: HttpRequestOptions,
    ) -> Result<HttpResponse> {
        self.request(Method::GET, url, None, None, Some(out_path), transfer, opts)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn request(
        &self,
        method: Method,
        url: &str,
        body: Option<Vec<u8>>,
        body_file: Option<&Path>,
        out_file: Option<&Path>,
        transfer: Option<Transfer>,
        opts: HttpRequestOptions,
    ) -> Result<HttpResponse> {
        let client = self.build_client(&opts)?;
        let mut current = Url::parse(url).map_err(|e| CoreError::Http {
            status: 0,
            message: format!("invalid URL: {e}"),
        })?;

        for _ in 0..=opts.redirects {
            match current.scheme() {
                "https" => {}
                "http" => {
                    if !opts.allow_http {
                        return Err(CoreError::Http {
                            status: 0,
                            message: "refusing an unencrypted http:// address".into(),
                        });
                    }
                }
                other => {
                    return Err(CoreError::Http {
                        status: 0,
                        message: format!("unsupported URL scheme: {other}"),
                    });
                }
            }

            let mut req = client.request(method.clone(), current.clone());
            for (k, v) in &opts.headers {
                req = req.header(k.as_str(), v.as_str());
            }

            if let Some(src_path) = body_file {
                let meta = tokio::fs::metadata(src_path)
                    .await
                    .map_err(|e| CoreError::Other(format!("upload file stat failed: {e}")))?;
                let file_len = meta.len();
                if let Some(ref tr) = transfer {
                    tr.set_total(file_len);
                    tr.reset_done();
                    if tr.is_cancelled() {
                        return Err(CoreError::Cancelled);
                    }
                }
                let file = tokio::fs::File::open(src_path)
                    .await
                    .map_err(|e| CoreError::Other(format!("upload file open failed: {e}")))?;
                let body_stream = UploadFileStream {
                    file,
                    transfer: transfer.clone(),
                    buf: vec![0u8; CHUNK_SIZE],
                };
                req = req
                    .header("Content-Length", file_len.to_string())
                    .body(reqwest::Body::wrap_stream(body_stream));
            } else if let Some(ref bytes) = body {
                req = req.body(bytes.clone());
            }

            let mut resp = req.send().await.map_err(|e| {
                if transfer.as_ref().is_some_and(Transfer::is_cancelled) {
                    CoreError::Cancelled
                } else {
                    CoreError::Http {
                        status: e.status().map(|s| s.as_u16()).unwrap_or(0),
                        message: e.to_string(),
                    }
                }
            })?;

            let status = resp.status().as_u16();
            if body_file.is_some()
                && (200..300).contains(&status)
                && let Some(ref tr) = transfer
            {
                let total = tr.total.load(Ordering::SeqCst);
                let done = tr.done.load(Ordering::SeqCst);
                if total > done {
                    let _ = tr.tick(total - done);
                }
            }
            let mut rh = HashMap::new();
            for (k, v) in resp.headers() {
                if let Ok(val) = v.to_str() {
                    rh.insert(k.as_str().to_ascii_lowercase(), val.to_string());
                }
            }

            if matches!(status, 301 | 302 | 303 | 307 | 308)
                && matches!(method, Method::GET | Method::HEAD)
                && let Some(loc) = rh.get("location")
            {
                let next = current.join(loc).map_err(|e| CoreError::Http {
                    status,
                    message: format!("invalid redirect URL: {e}"),
                })?;
                if current.scheme() == "https" && next.scheme() != "https" {
                    return Err(CoreError::Http {
                        status,
                        message: "redirect to an unencrypted address refused".into(),
                    });
                }
                current = next;
                continue;
            }

            let content_len = rh
                .get("content-length")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            if let Some(max_b) = opts.max_bytes
                && content_len > max_b
            {
                return Err(CoreError::Http {
                    status,
                    message: format!("the file is larger than allowed ({content_len} bytes)"),
                });
            }

            if let Some(dest_path) = out_file
                && status < 300
            {
                if let Some(ref tr) = transfer {
                    if content_len > 0 {
                        tr.set_total(content_len);
                    }
                    tr.reset_done();
                }
                let part_path = dest_path.with_extension("part");
                let mut out_fh = tokio::fs::File::create(&part_path)
                    .await
                    .map_err(|e| CoreError::Other(format!("create download file: {e}")))?;
                let mut total_read = 0u64;
                let res = async {
                    while let Some(chunk) = resp.chunk().await.map_err(|e| CoreError::Http {
                        status,
                        message: e.to_string(),
                    })? {
                        total_read += chunk.len() as u64;
                        if let Some(max_b) = opts.max_bytes
                            && total_read > max_b
                        {
                            return Err(CoreError::Http {
                                status,
                                message: "the file is larger than allowed".into(),
                            });
                        }
                        out_fh
                            .write_all(&chunk)
                            .await
                            .map_err(|e| CoreError::Other(format!("write download: {e}")))?;
                        if let Some(ref tr) = transfer {
                            tr.tick(chunk.len() as u64)?;
                        }
                    }
                    out_fh
                        .flush()
                        .await
                        .map_err(|e| CoreError::Other(format!("flush download: {e}")))?;
                    Ok(())
                }
                .await;

                if let Err(e) = res {
                    drop(out_fh);
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return Err(e);
                }
                drop(out_fh);
                tokio::fs::rename(&part_path, dest_path)
                    .await
                    .map_err(|e| CoreError::Other(format!("rename download: {e}")))?;
                return Ok(HttpResponse {
                    status,
                    headers: rh,
                    body: Vec::new(),
                    url: current.to_string(),
                });
            }

            let err_cap = opts
                .max_bytes
                .unwrap_or(if status >= 300 { 1024 * 1024 } else { 16 * 1024 * 1024 });
            let mut buf = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(|e| CoreError::Http {
                status,
                message: e.to_string(),
            })? {
                if (buf.len() + chunk.len()) as u64 > err_cap {
                    if status >= 300 {
                        let take = (err_cap as usize).saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..take]);
                        break;
                    }
                    return Err(CoreError::Http {
                        status,
                        message: "response exceeds maximum allowed size".into(),
                    });
                }
                buf.extend_from_slice(&chunk);
            }

            return Ok(HttpResponse {
                status,
                headers: rh,
                body: buf,
                url: current.to_string(),
            });
        }

        Err(CoreError::Http {
            status: 0,
            message: "too many redirects".into(),
        })
    }
}
