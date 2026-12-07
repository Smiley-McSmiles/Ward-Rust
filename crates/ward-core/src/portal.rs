//! XDG Desktop Portal helpers via pure-Rust `zbus` (`OpenURI`, `Background` autostart)
//! plus D-Bus network (`org.freedesktop.portal.NetworkMonitor`, `NetworkManager`) and
//! sleep (`org.freedesktop.login1.Manager::PrepareForSleep`) monitoring.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Weak};

use tracing::debug;
use zbus::{OwnedObjectPath, Variant};

use crate::Core;
use crate::{CoreError, Result};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE_OPEN_URI: &str = "org.freedesktop.portal.OpenURI";
const IFACE_BACKGROUND: &str = "org.freedesktop.portal.Background";
const IFACE_NETMON: &str = "org.freedesktop.portal.NetworkMonitor";

async fn next_signal(stream: &mut zbus::proxy::SignalStream<'_>) -> Option<zbus::Message> {
    use zbus::export::futures_core::Stream;
    let mut pinned = Pin::new(stream);
    std::future::poll_fn(|cx| pinned.as_mut().poll_next(cx)).await
}

pub struct PortalService {
    core: Weak<Core>,
}

impl PortalService {
    pub fn new(core: Weak<Core>) -> Self {
        Self { core }
    }

    /// Open an external URI via `org.freedesktop.portal.OpenURI.OpenURI`.
    pub async fn open_uri(&self, uri: &str, parent_window: &str) -> Result<()> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| CoreError::Other(format!("D-Bus session unavailable: {e}")))?;
        let proxy = zbus::Proxy::new(&conn, PORTAL_BUS, PORTAL_PATH, IFACE_OPEN_URI)
            .await
            .map_err(|e| CoreError::Other(format!("OpenURI portal unavailable: {e}")))?;
        let options: HashMap<&str, Variant<'_>> = HashMap::new();
        let _: OwnedObjectPath = proxy
            .call("OpenURI", &(parent_window, uri, options))
            .await
            .map_err(|e| CoreError::Other(format!("OpenURI failed: {e}")))?;
        Ok(())
    }

    /// Request background / autostart permission via `org.freedesktop.portal.Background.RequestBackground`.
    pub async fn request_background(
        &self,
        parent_window: &str,
        reason: &str,
        autostart: bool,
        commandline: &[&str],
    ) -> Result<()> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| CoreError::Other(format!("D-Bus session unavailable: {e}")))?;
        let proxy = zbus::Proxy::new(&conn, PORTAL_BUS, PORTAL_PATH, IFACE_BACKGROUND)
            .await
            .map_err(|e| CoreError::Other(format!("Background portal unavailable: {e}")))?;
        let mut options: HashMap<&str, Variant<'_>> = HashMap::new();
        options.insert("reason", Variant::new(reason));
        options.insert("autostart", Variant::new(autostart));
        if !commandline.is_empty() {
            let cmd: Vec<String> = commandline.iter().map(|s| (*s).to_string()).collect();
            options.insert("commandline", Variant::new(cmd));
        }
        let _: OwnedObjectPath = proxy
            .call("RequestBackground", &(parent_window, options))
            .await
            .map_err(|e| CoreError::Other(format!("RequestBackground failed: {e}")))?;
        Ok(())
    }

    /// Check network connectivity via `org.freedesktop.portal.NetworkMonitor` or `NetworkManager`.
    pub async fn network_available(&self) -> bool {
        if let Ok(conn) = zbus::Connection::session().await
            && let Ok(proxy) = zbus::Proxy::new(&conn, PORTAL_BUS, PORTAL_PATH, IFACE_NETMON).await
            && let Ok(avail) = proxy.call::<_, _, bool>("GetAvailable", &()).await
        {
            return avail;
        }
        if let Ok(conn) = zbus::Connection::system().await
            && let Ok(proxy) = zbus::Proxy::new(
                &conn,
                "org.freedesktop.NetworkManager",
                "/org/freedesktop/NetworkManager",
                "org.freedesktop.NetworkManager",
            )
            .await
            && let Ok(state) = proxy.get_property::<u32>("State").await
        {
            return state >= 50;
        }
        true
    }

    /// Spawn background D-Bus listeners for network changes and system resume (`PrepareForSleep`).
    pub fn spawn_monitors(&self, core: Arc<Core>) -> Vec<tokio::task::JoinHandle<()>> {
        let mut handles = Vec::new();
        let _ = &self.core;

        // 1. Portal NetworkMonitor `changed` signal (session bus)
        let c1 = core.clone();
        handles.push(tokio::spawn(async move {
            let Ok(conn) = zbus::Connection::session().await else {
                debug!("session D-Bus unavailable; portal NetworkMonitor disabled");
                return;
            };
            let Ok(proxy) = zbus::Proxy::new(&conn, PORTAL_BUS, PORTAL_PATH, IFACE_NETMON).await else {
                return;
            };
            let Ok(mut stream) = proxy.receive_signal("changed").await else {
                return;
            };
            while let Some(msg) = next_signal(&mut stream).await {
                if let Ok(avail) = msg.body().deserialize::<bool>() {
                    if avail {
                        c1.sessions.retry_all();
                    }
                } else if proxy.call::<_, _, bool>("GetAvailable", &()).await.unwrap_or(true) {
                    c1.sessions.retry_all();
                }
            }
        }));

        // 2. NetworkManager `StateChanged` (system bus)
        let c2 = core.clone();
        handles.push(tokio::spawn(async move {
            let Ok(conn) = zbus::Connection::system().await else {
                return;
            };
            let Ok(proxy) = zbus::Proxy::new(
                &conn,
                "org.freedesktop.NetworkManager",
                "/org/freedesktop/NetworkManager",
                "org.freedesktop.NetworkManager",
            )
            .await
            else {
                return;
            };
            let Ok(mut stream) = proxy.receive_signal("StateChanged").await else {
                return;
            };
            while let Some(msg) = next_signal(&mut stream).await {
                if let Ok(state) = msg.body().deserialize::<u32>()
                    && state >= 50
                {
                    c2.sessions.retry_all();
                }
            }
        }));

        // 3. logind / elogind `PrepareForSleep` (system bus)
        let c3 = core;
        handles.push(tokio::spawn(async move {
            let Ok(conn) = zbus::Connection::system().await else {
                return;
            };
            let Ok(proxy) = zbus::Proxy::new(
                &conn,
                "org.freedesktop.login1",
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
            )
            .await
            else {
                return;
            };
            let Ok(mut stream) = proxy.receive_signal("PrepareForSleep").await else {
                return;
            };
            while let Some(msg) = next_signal(&mut stream).await {
                if let Ok(going_to_sleep) = msg.body().deserialize::<bool>()
                    && !going_to_sleep
                {
                    let c_wake = c3.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        c_wake.sessions.retry_all();
                    });
                }
            }
        }));

        handles
    }
}
