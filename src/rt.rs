//! GTK's main loop is single-threaded; tokio's is not. One tokio runtime runs on a
//! background thread for the app's lifetime, and results are bridged back to the
//! GTK thread with `async-channel` + `glib::spawn_future_local`. Running GTK inside
//! tokio or blocking GTK's thread on async work freezes the UI.
//!
//! Usage from a GTK callback:
//!
//! ```ignore
//! let (tx, rx) = async_channel::bounded(1);
//! crate::rt::handle().spawn(async move {
//!     let result = do_some_async_work().await;
//!     let _ = tx.send(result).await;
//! });
//! glib::spawn_future_local(async move {
//!     if let Ok(result) = rx.recv().await {
//!         // update widgets here, this closure runs on the GTK thread
//!     }
//! });
//! ```

use std::sync::OnceLock;
use tokio::runtime::Runtime;

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

pub fn handle() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("failed to build tokio runtime")
    })
}
