use std::{
    io::ErrorKind,
    net::SocketAddr,
    ops::DerefMut,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
};

use ahash::{HashMap, HashMapExt};
use anyhow::{Result, anyhow};
use tokio::{
    net::UdpSocket,
    sync::mpsc::{
        Receiver, Sender, UnboundedReceiver, UnboundedSender, channel, error::TrySendError,
        unbounded_channel,
    },
};

use crate::server::{
    buffer::Buffer,
    provider::{ProviderServer, ProviderStream, ServerOptions},
};

// The most a UDP datagram carries: 65535 less the IP and UDP headers.
const MAX_DATAGRAM_SIZE: usize = 65507;

// A closing session's address and the packets it queued but never read.
type CloseSignal = (SocketAddr, Vec<Buffer>);

pub struct UdpSession {
    close_signal_sender: UnboundedSender<CloseSignal>,
    bytes_receiver: Receiver<Buffer>,
    socket: Arc<UdpSocket>,
    addr: SocketAddr,
    // Counted against the unauthenticated limit until the session authenticates or ends.
    unauthenticated: Option<Arc<AtomicUsize>>,
}

impl Drop for UdpSession {
    fn drop(&mut self) {
        self.authenticated();
    }
}

impl ProviderStream for UdpSession {
    fn authenticated(&mut self) {
        if let Some(count) = self.unauthenticated.take() {
            count.fetch_sub(1, Ordering::Relaxed);
        }
    }

    async fn read(&mut self) -> Result<Buffer> {
        self.bytes_receiver
            .recv()
            .await
            .ok_or_else(|| anyhow!("channel closed"))
    }

    async fn write(&mut self, buffer: &[u8]) -> Result<()> {
        // A bigger datagram, relayed from a TCP client, cannot be sent. Dropping it costs only
        // that packet, whereas the error would end the session.
        if buffer.len() > MAX_DATAGRAM_SIZE {
            #[cfg(feature = "prometheus")]
            crate::prometheus::METRICS.dropped.udp_oversized.inc();

            return Ok(());
        }

        if let Err(e) = self.socket.send_to(buffer, self.addr).await {
            // Note: An error will also be reported when the remote host is
            // shut down, which is not processed yet, but a
            // warning will be issued.
            if e.kind() != ErrorKind::ConnectionReset {
                return Err(e.into());
            }
        }

        Ok(())
    }

    async fn close(&mut self) {
        self.bytes_receiver.close();

        // Packets queued after the session stopped reading belong to the peer's next session.
        let mut pending = Vec::new();
        while let Ok(buffer) = self.bytes_receiver.try_recv() {
            pending.push(buffer);
        }

        let _ = self.close_signal_sender.send((self.addr, pending));
    }
}

pub struct UdpServer {
    receiver: UnboundedReceiver<UdpSession>,
    socket: Arc<UdpSocket>,
}

impl ProviderServer for UdpServer {
    type Stream = UdpSession;

    async fn bind(options: &ServerOptions) -> Result<Self> {
        let socket = Arc::new(UdpSocket::bind(options.listen).await?);
        let (socket_sender, socket_receiver) = unbounded_channel::<UdpSession>();
        let (close_signal_sender, mut close_signal_receiver) = unbounded_channel::<CloseSignal>();
        let max_unauthenticated = options.max_unauthenticated;

        {
            let socket = socket.clone();
            let unauthenticated = Arc::new(AtomicUsize::new(0));

            tokio::spawn(async move {
                let mut sockets = HashMap::<SocketAddr, Sender<Buffer>>::with_capacity(1024);

                // Queues a packet for the peer's session, starting one if it has none.
                // Returns false once the accept side is gone.
                let dispatch = |sockets: &mut HashMap<SocketAddr, Sender<Buffer>>,
                                addr: SocketAddr,
                                buffer: Buffer| {
                    let buffer = match sockets.get(&addr) {
                        Some(stream) => match stream.try_send(buffer) {
                            // The session stopped reading, so this packet starts the next one.
                            Err(TrySendError::Closed(buffer)) => {
                                sockets.remove(&addr);
                                buffer
                            }
                            // A full queue only drops this packet; removing the entry would
                            // spawn a second session for the same peer.
                            Err(TrySendError::Full(_)) => {
                                #[cfg(feature = "prometheus")]
                                crate::prometheus::METRICS
                                    .dropped
                                    .udp_source_queue_full
                                    .inc();

                                return true;
                            }
                            Ok(()) => return true,
                        },
                        None => buffer,
                    };

                    // A new source holds a task, a queue and a Switch entry before it proves
                    // anything, so beyond the limit its packets are dropped.
                    if max_unauthenticated > 0
                        && unauthenticated.load(Ordering::Relaxed) >= max_unauthenticated
                    {
                        #[cfg(feature = "prometheus")]
                        crate::prometheus::METRICS
                            .dropped
                            .udp_unauthenticated_limit
                            .inc();

                        return true;
                    }

                    let (tx, bytes_receiver) = channel::<Buffer>(100);

                    // Send the first packet to the new socket
                    if tx.try_send(buffer).is_err() {
                        return true;
                    }

                    sockets.insert(addr, tx);
                    unauthenticated.fetch_add(1, Ordering::Relaxed);

                    socket_sender
                        .send(UdpSession {
                            unauthenticated: Some(unauthenticated.clone()),
                            close_signal_sender: close_signal_sender.clone(),
                            socket: socket.clone(),
                            bytes_receiver,
                            addr,
                        })
                        .is_ok()
                };

                loop {
                    let mut buffer = Buffer::new();

                    tokio::select! {
                        ret = socket.recv_buf_from(buffer.deref_mut()) => {
                            let (size, addr) = match ret {
                                Ok(it) => it,
                                // Note: An error will also be reported when the remote host is
                                // shut down, which is not processed yet, but a
                                // warning will be issued.
                                Err(e) => {
                                    if e.kind() != ErrorKind::ConnectionReset && !is_message_too_long(&e) {
                                        log::error!("udp server recv_from error={e}");

                                        break;
                                    } else {
                                        continue;
                                    }
                                }
                            };

                            if size < 4 {
                                continue;
                            }

                            if !dispatch(&mut sockets, addr, buffer) {
                                break;
                            }
                        }
                        Some((addr, pending)) = close_signal_receiver.recv() => {
                            // The entry may already belong to a newer session for this peer; the
                            // pending packets then follow that session's first packet.
                            if sockets.get(&addr).is_some_and(|tx| tx.is_closed()) {
                                sockets.remove(&addr);
                            }

                            if !pending.into_iter().all(|buffer| dispatch(&mut sockets, addr, buffer)) {
                                break;
                            }
                        }
                        else => {
                            break;
                        }
                    }
                }
            });
        }

        Ok(Self {
            receiver: socket_receiver,
            socket,
        })
    }

    async fn accept(&mut self) -> Result<Poll<(UdpSession, SocketAddr)>> {
        let socket = self
            .receiver
            .recv()
            .await
            .ok_or_else(|| anyhow!("channel closed"))?;

        let addr = socket.addr;

        Ok(Poll::Ready((socket, addr)))
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }
}

// Windows reports a datagram larger than the receive buffer as WSAEMSGSIZE instead of
// truncating it; only that datagram is lost.
fn is_message_too_long(e: &std::io::Error) -> bool {
    cfg!(windows) && e.raw_os_error() == Some(10040)
}

#[cfg(all(test, feature = "prometheus"))]
mod tests {
    use super::*;

    use std::time::Duration;

    use tokio::time::sleep;

    use crate::{prometheus::METRICS, service::Transport};

    fn dropped(reason: &str) -> u64 {
        METRICS.dropped_packets.with_label_values(&[reason]).get()
    }

    async fn bind() -> (UdpServer, SocketAddr) {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let server = UdpServer::bind(&ServerOptions {
            transport: Transport::Udp,
            idle_timeout: 20,
            max_unauthenticated: 0,
            reload: None,
            listen: addr,
            external: addr,
            ssl: None,
            mtu: 1500,
        })
        .await
        .unwrap();

        let local = server.local_addr().unwrap();
        (server, local)
    }

    // The session is never accepted, so nothing reads its queue of 100 packets and the rest of
    // a burst is dropped; each one is counted. No other test fills a source queue.
    #[tokio::test]
    async fn a_full_source_queue_is_counted() {
        let (_server, target) = bind().await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let before = dropped("udp-source-queue-full");

        for _ in 0..150 {
            client.send_to(&[0u8; 20], target).await.unwrap();
        }

        sleep(Duration::from_millis(300)).await;

        assert_eq!(dropped("udp-source-queue-full") - before, 50);
    }

    #[tokio::test]
    async fn an_oversized_datagram_is_counted() {
        let (mut server, target) = bind().await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        client.send_to(&[0u8; 20], target).await.unwrap();
        let Poll::Ready((mut session, _)) = server.accept().await.unwrap() else {
            panic!("a session is expected");
        };

        let before = dropped("udp-oversized");
        session
            .write(&vec![0u8; MAX_DATAGRAM_SIZE + 1])
            .await
            .unwrap();

        assert!(dropped("udp-oversized") - before >= 1);
    }
}
