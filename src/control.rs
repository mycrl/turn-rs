use std::sync::Arc;

use tokio::sync::watch;

/// Handles to operate a running server, for `start_server_with`.
#[derive(Clone)]
pub struct Control {
    reload: Arc<watch::Sender<u64>>,
    drain: Arc<watch::Sender<bool>>,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            reload: Arc::new(watch::channel(0).0),
            drain: Arc::new(watch::channel(false).0),
        }
    }
}

impl Control {
    /// Load the TLS certificates of the TCP interfaces again. One that fails to load is
    /// logged and the interface keeps the one it has.
    pub fn reload_certificates(&self) {
        self.reload.send_modify(|generation| *generation += 1);
    }

    /// Stop accepting new allocations; the server then stops once the running ones have ended
    /// or `server.drain-timeout` has passed.
    pub fn drain(&self) {
        self.drain.send_replace(true);
    }

    pub(crate) fn reload_receiver(&self) -> watch::Receiver<u64> {
        self.reload.subscribe()
    }

    pub(crate) fn drain_receiver(&self) -> watch::Receiver<bool> {
        self.drain.subscribe()
    }
}
