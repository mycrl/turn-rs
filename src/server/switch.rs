use std::sync::Arc;

use ahash::{HashMap, HashMapExt};
use parking_lot::RwLock;
use tokio::sync::mpsc::{Receiver, Sender, channel, error::TrySendError};

use crate::{server::buffer::Buffer, service::session::Identifier};

/// Default packets queued for one connection before further ones are dropped. With the maximum
/// 64 KiB STUN frame this bounds one connection to about 2 MiB.
pub const QUEUE_SIZE: usize = 32;

pub struct SwitchSender {
    sender: Sender<Buffer>,
}

pub struct SwitchReceiver {
    receiver: Receiver<Buffer>,
}

impl SwitchReceiver {
    pub async fn recv(&mut self) -> Option<Buffer> {
        self.receiver.recv().await
    }

    #[cfg(test)]
    fn try_recv(&mut self) -> Result<Buffer, tokio::sync::mpsc::error::TryRecvError> {
        self.receiver.try_recv()
    }
}

/// Handles packet forwarding between transport protocols.
#[derive(Clone)]
pub struct Switch {
    routes: Arc<RwLock<HashMap<Identifier, SwitchSender>>>,
    queue_size: usize,
}

impl Default for Switch {
    fn default() -> Self {
        Self::new(QUEUE_SIZE)
    }
}

impl Switch {
    /// A switch queueing up to `queue_size` packets per connection, at least 1.
    pub fn new(queue_size: usize) -> Self {
        Self {
            routes: Arc::new(RwLock::new(HashMap::with_capacity(1024))),
            queue_size: queue_size.max(1),
        }
    }

    /// Get the socket reader for the route.
    ///
    /// Each transport protocol is layered according to its own socket, and
    /// the data forwarded to this socket can be obtained by routing.
    pub fn get_receiver(&self, id: Identifier) -> SwitchReceiver {
        let (sender, receiver) = channel(self.queue_size);
        self.routes.write().insert(id, SwitchSender { sender });

        SwitchReceiver { receiver }
    }

    /// Send data to dispatcher.
    ///
    /// By specifying the socket identifier and destination address, the route
    /// is forwarded to the corresponding socket. However, it should be noted
    /// that calling this function will not notify whether the socket exists.
    /// If it does not exist, the data will be discarded by default. So will it be when the
    /// socket's queue is full, because it cannot keep up (for instance a TCP client that stopped
    /// reading) and memory must not grow with it.
    pub fn send(&self, id: &Identifier, bytes: Buffer) {
        let mut is_destroy = false;

        {
            if let Some(queue) = self.routes.read().get(id) {
                if let Err(e) = queue.sender.try_send(bytes) {
                    is_destroy = matches!(e, TrySendError::Closed(_));

                    #[cfg(feature = "prometheus")]
                    if is_destroy {
                        crate::prometheus::METRICS.dropped.switch_no_receiver.inc();
                    } else {
                        crate::prometheus::METRICS.dropped.switch_queue_full.inc();
                    }
                }
            } else {
                #[cfg(feature = "prometheus")]
                crate::prometheus::METRICS.dropped.switch_no_receiver.inc();
            }
        }

        if is_destroy {
            self.remove(id);
        }
    }

    /// delete socket.
    pub fn remove(&self, id: &Identifier) {
        drop(self.routes.write().remove(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "prometheus")]
    fn dropped(reason: &str) -> u64 {
        crate::prometheus::METRICS
            .dropped_packets
            .with_label_values(&[reason])
            .get()
    }

    fn id(port: u16) -> Identifier {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));

        Identifier {
            source: addr,
            external: addr,
            interface: addr,
            transport: crate::service::Transport::Tcp,
        }
    }

    // A receiver that stops reading (a TCP client that stopped reading) must not make the
    // queue, and so memory, grow without bound.
    #[tokio::test]
    async fn full_queue_drops_instead_of_growing() {
        let switch = Switch::default();
        let mut receiver = switch.get_receiver(id(1));

        #[cfg(feature = "prometheus")]
        let before = dropped("switch-queue-full");

        for _ in 0..5000 {
            switch.send(&id(1), Buffer::with_capacity(8));
        }

        // Every packet that did not fit is counted, and no other test fills a queue by count.
        #[cfg(feature = "prometheus")]
        assert_eq!(
            dropped("switch-queue-full") - before,
            (5000 - QUEUE_SIZE) as u64
        );

        let mut queued = 0;
        while receiver.try_recv().is_ok() {
            queued += 1;
        }

        assert_eq!(queued, QUEUE_SIZE);

        // Reading makes room again.
        switch.send(&id(1), Buffer::with_capacity(8));
        assert!(receiver.try_recv().is_ok());
    }

    // A packet for a connection that is gone is dropped, and says so. Other tests send to
    // missing receivers too, so only a lower bound holds.
    #[cfg(feature = "prometheus")]
    #[tokio::test]
    async fn a_missing_or_closed_receiver_is_counted() {
        let switch = Switch::default();
        let before = dropped("switch-no-receiver");

        switch.send(&id(3), Buffer::with_capacity(8));
        assert!(dropped("switch-no-receiver") - before >= 1);

        drop(switch.get_receiver(id(4)));
        switch.send(&id(4), Buffer::with_capacity(8));
        assert!(dropped("switch-no-receiver") - before >= 2);
    }

    // Overflowing here would break the exact drop count of the test above, so read the bound.
    #[test]
    fn queue_size_is_configurable_and_never_zero() {
        for (asked, queued) in [(256, 256), (1, 1), (0, 1)] {
            let switch = Switch::new(asked);
            let _receiver = switch.get_receiver(id(5));

            let routes = switch.routes.read();
            assert_eq!(routes[&id(5)].sender.max_capacity(), queued, "{asked}");
        }
    }
}
