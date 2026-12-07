//! Bridge between the multi-threaded Tokio runtime (`ward-core`) and the GLib main loop (`ward-gtk`).

use std::future::Future;

use gtk4::glib;
use tokio::sync::{broadcast, mpsc, oneshot};

/// Owns the multi-threaded Tokio runtime for `ward-core` background tasks.
pub struct AsyncRuntime {
    rt: tokio::runtime::Runtime,
}

impl AsyncRuntime {
    /// Create a multi-threaded Tokio runtime for Ward's core and network tasks.
    pub fn new() -> anyhow::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(4)
            .thread_name("ward-tokio")
            .build()?;
        Ok(Self { rt })
    }

    pub fn handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        self.rt.block_on(fut)
    }
}

/// Spawn `fut` on the Tokio runtime and invoke `on_ui` with its result on `glib::MainContext::default()`.
pub fn spawn_bg<F, T, C>(rt: &tokio::runtime::Handle, fut: F, on_ui: C)
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
    C: FnOnce(T) + 'static,
{
    let (tx, rx) = oneshot::channel();
    rt.spawn(async move {
        let out = fut.await;
        let _ = tx.send(out);
    });
    glib::MainContext::default().spawn_local(async move {
        if let Ok(out) = rx.await {
            on_ui(out);
        }
    });
}

/// Forward a `tokio::sync::broadcast::Receiver<E>` onto the GLib main context, invoking `on_event` for each item.
/// Stops automatically when the broadcast channel closes or `on_event` returns `glib::ControlFlow::Break`.
pub fn subscribe_events<E, C>(rt: &tokio::runtime::Handle, mut rx: broadcast::Receiver<E>, mut on_event: C)
where
    E: Clone + Send + 'static,
    C: FnMut(E) -> glib::ControlFlow + 'static,
{
    let (tx, mut local_rx) = mpsc::unbounded_channel();
    rt.spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    if tx.send(ev).is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!("UI event subscriber lagged by {skipped} events");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    glib::MainContext::default().spawn_local(async move {
        while let Some(ev) = local_rx.recv().await {
            if on_event(ev) == glib::ControlFlow::Break {
                break;
            }
        }
    });
}

/// Forward `ward_storage::Settings` changes onto the GLib main context.
pub fn subscribe_settings(
    rt: &tokio::runtime::Handle,
    settings: &ward_core::Settings,
    mut on_change: impl FnMut(ward_storage::SettingChange) -> glib::ControlFlow + 'static,
) {
    subscribe_events(rt, settings.subscribe(), move |chg| on_change(chg));
}
