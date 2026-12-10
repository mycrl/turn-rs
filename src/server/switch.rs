use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use ahash::{HashMap, HashMapExt};
use parking_lot::RwLock;
use tokio::sync::mpsc::{Receiver, Sender, channel, error::TrySendError};

use crate::{server::buffer::Buffer, service::session::Identifier};

/// Packets queued for one connection before further ones are dropped.
pub const QUEUE_SIZE: usize = 512;

/// Bytes queued for one connection before further packets are dropped: a TCP frame is up to
/// 64 KiB, so the packet count alone would allow tens of MiB.
pub const QUEUE_BYTES: usize = 1024 * 1024;

pub struct SwitchSender {
    sender: Sender<Buffer>,
    queued: Arc<AtomicUsize>,
}

pub struct SwitchReceiver {
    receiver: Receiver<Buffer>,
    queued: Arc<AtomicUsize>,
}

impl SwitchReceiver {
    pub async fn recv(&mut self) -> Option<Buffer> {
        let bytes = self.receiver.recv().await?;
        self.queued.fetch_sub(bytes.len(), Ordering::Relaxed);

        Some(bytes)
    }

    #[cfg(test)]
    fn try_recv(&mut self) -> Result<Buffer, tokio::sync::mpsc::error::TryRecvError> {
        let bytes = self.receiver.try_recv()?;
        self.queued.fetch_sub(bytes.len(), Ordering::Relaxed);

        Ok(bytes)
    }
}

/// Handles packet forwarding between transport protocols.
#[derive(Clone)]
pub struct Switch(Arc<RwLock<HashMap<Identifier, SwitchSender>>>);

impl Default for Switch {
    fn default() -> Self {
        Self(Arc::new(RwLock::new(HashMap::with_capacity(1024))))
    }
}

impl Switch {
    /// Get the socket reader for the route.
    ///
    /// Each transport protocol is layered according to its own socket, and
    /// the data forwarded to this socket can be obtained by routing.
    pub fn get_receiver(&self, id: Identifier) -> SwitchReceiver {
        let (sender, receiver) = channel(QUEUE_SIZE);
        let queued = Arc::new(AtomicUsize::new(0));

        self.0.write().insert(
            id,
            SwitchSender {
                queued: queued.clone(),
                sender,
            },
        );

        SwitchReceiver { receiver, queued }
    }

    /// Send data to dispatcher.
    ///
    /// By specifying the socket identifier and destination address, the route
    /// is forwarded to the corresponding socket. However, it should be noted
    /// that calling this function will not notify whether the socket exists.
    /// If it does not exist, the data will be discarded by default. So will it be when the
    /// socket's queue is full (in packets or bytes), because it cannot keep up (for instance a
    /// TCP client that stopped reading) and memory must not grow with it.
    pub fn send(&self, id: &Identifier, bytes: Buffer) {
        let mut is_destroy = false;

        {
            if let Some(queue) = self.0.read().get(id) {
                let size = bytes.len();

                // Reserve before sending so that concurrent senders cannot overshoot.
                if queue.queued.fetch_add(size, Ordering::Relaxed) + size > QUEUE_BYTES {
                    queue.queued.fetch_sub(size, Ordering::Relaxed);

                    #[cfg(feature = "prometheus")]
                    crate::prometheus::METRICS.dropped.switch_bytes_full.inc();
                } else if let Err(e) = queue.sender.try_send(bytes) {
                    queue.queued.fetch_sub(size, Ordering::Relaxed);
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
        drop(self.0.write().remove(id))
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

    // A TCP frame is up to 64 KiB, so a count limit alone would let a non-reading connection
    // hold tens of MiB.
    #[tokio::test]
    async fn full_queue_is_bounded_in_bytes() {
        let switch = Switch::default();
        let mut receiver = switch.get_receiver(id(2));

        #[cfg(feature = "prometheus")]
        let before = dropped("switch-bytes-full");

        for _ in 0..100 {
            let mut buffer = Buffer::new();
            buffer.extend_from_slice(&[0u8; 60_000]);
            switch.send(&id(2), buffer);
        }

        let mut bytes = 0;
        let mut queued = 0;
        while let Ok(buffer) = receiver.try_recv() {
            bytes += buffer.len();
            queued += 1;
        }

        #[cfg(feature = "prometheus")]
        assert_eq!(dropped("switch-bytes-full") - before, (100 - queued) as u64);

        assert!(
            bytes > 0 && bytes <= QUEUE_BYTES,
            "queued {queued} packets, {bytes} bytes"
        );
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
}
