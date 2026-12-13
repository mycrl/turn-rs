#[cfg(feature = "ssl")]
mod certificate;
pub mod tcp;
pub mod udp;

use std::{net::SocketAddr, task::Poll, time::Duration};

use anyhow::{Result, anyhow};
use tokio::{sync::watch, time::interval};

use crate::{
    Service,
    config::Ssl,
    server::{Switch, buffer::Buffer},
    service::{
        Transport,
        session::{Identifier, Session},
    },
    statistics::{Statistics, Stats},
};

pub trait ProviderStream: Send + 'static {
    fn read(&mut self) -> impl Future<Output = Result<Buffer>> + Send;
    fn write(&mut self, buffer: &[u8]) -> impl Future<Output = Result<()>> + Send;
    fn close(&mut self) -> impl Future<Output = ()> + Send;

    /// The stream's 5-tuple has authenticated.
    fn authenticated(&mut self) {}
}

#[allow(unused)]
pub struct ServerOptions {
    pub transport: Transport,
    pub idle_timeout: u32,
    pub listen: SocketAddr,
    pub external: SocketAddr,
    pub ssl: Option<Ssl>,
    pub mtu: usize,
    /// Most UDP sources that have not authenticated yet; packets of new sources beyond it are
    /// dropped. 0 means no limit.
    pub max_unauthenticated: usize,
    /// Reloads the TLS certificate whenever it changes (TCP interfaces with `ssl`).
    pub reload: Option<watch::Receiver<u64>>,
}

pub trait ProviderServer: Sized + Send {
    type Stream: ProviderStream;

    /// Bind the server to the specified address.
    fn bind(options: &ServerOptions) -> impl Future<Output = Result<Self>> + Send;

    /// Accept a new connection.
    fn accept(&mut self) -> impl Future<Output = Result<Poll<(Self::Stream, SocketAddr)>>> + Send;

    /// Get the local address of the listener.
    fn local_addr(&self) -> Result<SocketAddr>;

    /// Start the server.
    fn start(
        options: ServerOptions,
        service: Service,
        statistics: Statistics,
        switch: Switch,
    ) -> impl Future<Output = Result<()>> + Send {
        let transport = options.transport;
        let idle_timeout = options.idle_timeout as u64;

        async move {
            let mut listener = Self::bind(&options).await?;
            let local_addr = listener.local_addr()?;

            log::info!(
                "server listening: listen={}, external={}, local addr={local_addr}, transport={transport:?}",
                options.listen,
                options.external,
            );

            // The gauge reads 0 from the start instead of being absent until an allocation.
            #[cfg(feature = "prometheus")]
            crate::prometheus::METRICS.allocations(&Identifier {
                source: local_addr,
                interface: local_addr,
                external: options.external,
                transport,
            });

            while let Ok(poll) = listener.accept().await {
                let Poll::Ready((mut socket, address)) = poll else {
                    continue;
                };

                let id = Identifier {
                    source: address,
                    interface: local_addr,
                    external: options.external,
                    transport: options.transport,
                };

                let mut authenticated = false;
                let mut router = service.make_router(id);
                let mut receiver = switch.get_receiver(id);
                let reporter = statistics.get_reporter(transport);

                let service = service.clone();
                let switch = switch.clone();

                tokio::spawn(async move {
                    let mut interval = interval(Duration::from_secs(1));
                    let mut read_delay = 0;

                    loop {
                        let mut response_buffer = Buffer::new();

                        tokio::select! {
                            ret = socket.read() => {
                                // A failed read never recovers (EOF, closed queue, bad framing).
                                let Ok(buffer) = ret else {
                                    break;
                                };

                                read_delay = 0;

                                let routed = router.route(&buffer, &mut response_buffer).await;

                                if !authenticated
                                    && matches!(
                                        service.get_session_manager().get_session(&id).get_ref(),
                                        Some(Session::Authenticated { .. })
                                    )
                                {
                                    authenticated = true;
                                    socket.authenticated();
                                }

                                if let Ok(Some(res)) = routed {

                                    if let Some(relay) = res.relay {
                                        // The channel data needs to be aligned in multiples of 4 in
                                        // tcp. If the channel data is forwarded to tcp, the alignment
                                        // bit needs to be filled, because if the channel data comes
                                        // from udp, it is not guaranteed to be aligned and needs to be
                                        // checked.
                                        if relay.transport == Transport::Tcp && res.method.is_none() {
                                            let pad = response_buffer.len() % 4;
                                            if pad > 0 {
                                                response_buffer.extend_from_slice(&[0u8; 8][..(4 - pad)]);
                                            }
                                        }

                                        switch.send(&relay, response_buffer);
                                    } else {
                                        if socket.write(&response_buffer).await.is_err() {
                                            break;
                                        }

                                        reporter.send(
                                            &id,
                                            &[Stats::SendBytes(response_buffer.len()), Stats::SendPkts(1)],
                                        );

                                        if let Some(method) = res.method && method.is_error() {
                                            reporter.send(&id, &[Stats::ErrorPkts(1)]);
                                        }
                                    }
                                }
                            }
                            Some(bytes) = receiver.recv() => {
                                if socket.write(&bytes).await.is_err() {
                                    break;
                                } else {
                                    reporter.send(&id, &[Stats::SendBytes(bytes.len()), Stats::SendPkts(1)]);
                                }
                            }
                            _ = interval.tick() => {
                                read_delay += 1;

                                // Only a 5-tuple without an allocation is reaped for idleness; an
                                // allocation lives by its LIFETIME, and this task owns its
                                // Switch receiver.
                                if read_delay >= idle_timeout {
                                    if service.get_session_manager().has_allocation(&id) {
                                        read_delay = 0;
                                    } else {
                                        break;
                                    }
                                }
                            }
                            else => {
                                break;
                            }
                        }
                    }

                    // When the socket connection is closed, the procedure to close the session is
                    // process directly once, avoiding the connection being disconnected
                    // directly without going through the closing
                    // process.
                    service.get_session_manager().refresh(&id, 0);

                    switch.remove(&id);

                    // Close last: once closed, a new UDP session for the same peer may start on
                    // another worker, and the cleanup above must not tear it down.
                    socket.close().await;

                    log::info!(
                        "socket disconnect: addr={address:?}, interface={local_addr:?}, transport={transport:?}"
                    );
                });
            }

            log::error!("server shutdown: interface={local_addr:?}, transport={transport:?}");

            // An error, so the process exits non-zero and a supervisor restarts it.
            Err(anyhow!(
                "server shutdown: interface={local_addr:?}, transport={transport:?}"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        config::Config,
        handler::Handler,
        service::{Service as TurnService, ServiceOptions},
    };

    // A listener whose accept loop ends at once.
    struct ClosedServer;

    struct NoStream;

    impl ProviderStream for NoStream {
        async fn read(&mut self) -> Result<Buffer> {
            unreachable!()
        }

        async fn write(&mut self, _: &[u8]) -> Result<()> {
            unreachable!()
        }

        async fn close(&mut self) {}
    }

    impl ProviderServer for ClosedServer {
        type Stream = NoStream;

        async fn bind(_: &ServerOptions) -> Result<Self> {
            Ok(Self)
        }

        async fn accept(&mut self) -> Result<Poll<(NoStream, SocketAddr)>> {
            Err(anyhow!("closed"))
        }

        fn local_addr(&self) -> Result<SocketAddr> {
            Ok("127.0.0.1:0".parse()?)
        }
    }

    // A stopped listener must surface as an error so the process exits non-zero.
    #[tokio::test]
    async fn stopped_listener_returns_error() -> Result<()> {
        let config = Config::default();
        let statistics = Statistics::default();
        let service = TurnService::new(ServiceOptions {
            realm: "test".to_string(),
            port_range: config.server.port_range,
            interfaces: Vec::new(),
            handler: Handler::new(config, statistics.clone()).await?,
        });

        let addr = "127.0.0.1:0".parse()?;
        let ret = ClosedServer::start(
            ServerOptions {
                transport: Transport::Udp,
                idle_timeout: 20,
                max_unauthenticated: 0,
                reload: None,
                listen: addr,
                external: addr,
                ssl: None,
                mtu: 1500,
            },
            service,
            statistics,
            Switch::default(),
        )
        .await;

        assert!(ret.is_err());

        Ok(())
    }

    // Idle timeout: it reaps a 5-tuple without an allocation; an allocation lives by
    // LIFETIME, so its connection (and, for UDP, its Switch receiver) stays up.
    mod idle {
        use super::*;

        use std::sync::atomic::{AtomicU16, Ordering};

        use bytes::BytesMut;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpStream, UdpSocket},
            time::{sleep, timeout},
        };

        use crate::{
            codec::{
                Decoder,
                crypto::generate_password,
                message::{
                    MessageEncoder,
                    attributes::{
                        Lifetime, Nonce, PasswordAlgorithm, Realm, RequestedTransport, UserName,
                    },
                    methods::{
                        ALLOCATE_REQUEST, ALLOCATE_RESPONSE, Method, REFRESH_REQUEST,
                        REFRESH_RESPONSE,
                    },
                },
            },
            server::provider::{tcp::TcpServer, udp::UdpServer},
        };

        const REALM: &str = "test";
        const USER: &str = "user";
        const PASS: &str = "pass";

        // The first tick fires at once, so a limit of 2 reaps after about a second of silence;
        // the wait spans a few ticks past that.
        const IDLE_LIMIT: u32 = 2;
        const IDLE_WAIT: Duration = Duration::from_millis(3500);

        fn request(method: Method, nonce: Option<&str>, lifetime: Option<u32>) -> BytesMut {
            let password = generate_password(USER, PASS, REALM, PasswordAlgorithm::Md5);
            let transaction_id = [7u8; 12];
            let mut bytes = BytesMut::new();

            {
                let mut message = MessageEncoder::new(method, &transaction_id, &mut bytes);

                if method == ALLOCATE_REQUEST {
                    message.append::<RequestedTransport>(RequestedTransport::Udp);
                }

                if let Some(lifetime) = lifetime {
                    message.append::<Lifetime>(lifetime);
                }

                if let Some(nonce) = nonce {
                    message.append::<UserName>(USER);
                    message.append::<Realm>(REALM);
                    message.append::<Nonce>(nonce);
                }

                message.flush(nonce.map(|_| &password)).unwrap();
            }

            bytes
        }

        fn decode(reply: &[u8]) -> (Method, Option<String>) {
            let mut decoder = Decoder::default();
            let message = decoder.decode(reply).unwrap().into_message().unwrap();

            (message.method(), message.get::<Nonce>().map(str::to_string))
        }

        enum Link {
            Udp(UdpSocket),
            Tcp(TcpStream),
        }

        struct Client {
            link: Link,
            server: SocketAddr,
            nonce: String,
        }

        impl Client {
            async fn udp(server: SocketAddr) -> Self {
                let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                socket.connect(server).await.unwrap();

                Self {
                    link: Link::Udp(socket),
                    nonce: String::new(),
                    server,
                }
            }

            async fn tcp(server: SocketAddr) -> Self {
                Self {
                    link: Link::Tcp(TcpStream::connect(server).await.unwrap()),
                    nonce: String::new(),
                    server,
                }
            }

            async fn exchange(&mut self, request: &[u8]) -> Vec<u8> {
                match &mut self.link {
                    Link::Udp(socket) => {
                        socket.send(request).await.unwrap();

                        let mut buffer = vec![0u8; 1500];
                        let size = timeout(Duration::from_secs(2), socket.recv(&mut buffer))
                            .await
                            .unwrap()
                            .unwrap();

                        buffer.truncate(size);
                        buffer
                    }
                    Link::Tcp(stream) => {
                        stream.write_all(request).await.unwrap();

                        let mut reply = vec![0u8; 20];
                        timeout(Duration::from_secs(2), stream.read_exact(&mut reply))
                            .await
                            .unwrap()
                            .unwrap();

                        let body = u16::from_be_bytes([reply[2], reply[3]]) as usize;
                        reply.resize(20 + body, 0);
                        stream.read_exact(&mut reply[20..]).await.unwrap();
                        reply
                    }
                }
            }

            fn id(&self) -> Identifier {
                Identifier {
                    source: match &self.link {
                        Link::Udp(socket) => socket.local_addr().unwrap(),
                        Link::Tcp(stream) => stream.local_addr().unwrap(),
                    },
                    transport: match self.link {
                        Link::Udp(_) => Transport::Udp,
                        Link::Tcp(_) => Transport::Tcp,
                    },
                    interface: self.server,
                    external: self.server,
                }
            }

            // The 401 challenge, which leaves a session without an allocation.
            async fn challenge(&mut self) {
                let reply = self.exchange(&request(ALLOCATE_REQUEST, None, None)).await;

                self.nonce = decode(&reply).1.expect("401 carries a nonce");
            }

            async fn allocate(&mut self) {
                self.challenge().await;

                let nonce = self.nonce.clone();
                let reply = self
                    .exchange(&request(ALLOCATE_REQUEST, Some(&nonce), None))
                    .await;

                assert_eq!(decode(&reply).0, ALLOCATE_RESPONSE);
            }

            async fn delete_allocation(&mut self) {
                let nonce = self.nonce.clone();
                let reply = self
                    .exchange(&request(REFRESH_REQUEST, Some(&nonce), Some(0)))
                    .await;

                assert_eq!(decode(&reply).0, REFRESH_RESPONSE);
            }

            // Whether data pushed through the Switch reaches the client, i.e. whether
            // its connection task still owns the Switch receiver.
            async fn receives_relayed(&mut self, switch: &Switch) -> bool {
                let mut buffer = Buffer::new();
                buffer.extend_from_slice(&[0x40, 0x00, 0x00, 0x00]);
                switch.send(&self.id(), buffer);

                let mut received = [0u8; 4];
                let wait = Duration::from_secs(1);

                match &mut self.link {
                    Link::Udp(socket) => {
                        matches!(timeout(wait, socket.recv(&mut received)).await, Ok(Ok(4)))
                    }
                    Link::Tcp(stream) => matches!(
                        timeout(wait, stream.read_exact(&mut received)).await,
                        Ok(Ok(_))
                    ),
                }
            }

            // Whether the server answers within a moment (UDP only).
            async fn answered(&mut self, request: &[u8]) -> bool {
                let Link::Udp(socket) = &self.link else {
                    unreachable!()
                };

                socket.send(request).await.unwrap();

                let mut buffer = vec![0u8; 1500];
                let wait = Duration::from_millis(500);

                matches!(timeout(wait, socket.recv(&mut buffer)).await, Ok(Ok(_)))
            }

            // The server closed the connection (TCP only).
            async fn is_closed(&mut self) -> bool {
                let Link::Tcp(stream) = &mut self.link else {
                    unreachable!()
                };

                matches!(
                    timeout(Duration::from_secs(1), stream.read(&mut [0u8; 1])).await,
                    Ok(Ok(0) | Err(_))
                )
            }
        }

        // Each test gets its own port; the range stays clear of the ports other tests use.
        fn next_addr() -> SocketAddr {
            static NEXT_PORT: AtomicU16 = AtomicU16::new(35100);

            SocketAddr::from(([127, 0, 0, 1], NEXT_PORT.fetch_add(1, Ordering::Relaxed)))
        }

        async fn start<S: ProviderServer + 'static>(
            transport: Transport,
        ) -> (SocketAddr, Service, Switch) {
            start_limited::<S>(transport, 0).await
        }

        async fn start_limited<S: ProviderServer + 'static>(
            transport: Transport,
            max_unauthenticated: usize,
        ) -> (SocketAddr, Service, Switch) {
            let mut config = Config::default();
            config.server.realm = REALM.to_string();
            config
                .auth
                .static_credentials
                .insert(USER.to_string(), PASS.to_string());

            let addr = next_addr();
            let statistics = Statistics::default();
            let service = TurnService::new(ServiceOptions {
                realm: REALM.to_string(),
                port_range: config.server.port_range,
                interfaces: Vec::new(),
                handler: Handler::new(config, statistics.clone()).await.unwrap(),
            });

            let switch = Switch::default();

            tokio::spawn(S::start(
                ServerOptions {
                    idle_timeout: IDLE_LIMIT,
                    max_unauthenticated,
                    reload: None,
                    external: addr,
                    listen: addr,
                    ssl: None,
                    mtu: 1500,
                    transport,
                },
                service.clone(),
                statistics,
                switch.clone(),
            ));

            // Let the listener bind.
            sleep(Duration::from_millis(300)).await;

            (addr, service, switch)
        }

        fn has_session(service: &Service, id: &Identifier) -> bool {
            service
                .get_session_manager()
                .get_session(id)
                .get_ref()
                .is_some()
        }

        #[tokio::test]
        async fn udp_allocation_outlives_idle_timeout() {
            let (addr, service, switch) = start::<UdpServer>(Transport::Udp).await;
            let mut client = Client::udp(addr).await;

            client.allocate().await;
            sleep(IDLE_WAIT).await;

            assert!(service.get_session_manager().has_allocation(&client.id()));
            assert!(client.receives_relayed(&switch).await);
        }

        #[tokio::test]
        async fn tcp_allocation_outlives_idle_timeout() {
            let (addr, service, switch) = start::<TcpServer>(Transport::Tcp).await;
            let mut client = Client::tcp(addr).await;

            client.allocate().await;
            sleep(IDLE_WAIT).await;

            assert!(service.get_session_manager().has_allocation(&client.id()));
            assert!(client.receives_relayed(&switch).await);
        }

        #[tokio::test]
        async fn udp_without_allocation_is_reaped() {
            let (addr, service, switch) = start::<UdpServer>(Transport::Udp).await;
            let mut client = Client::udp(addr).await;

            client.challenge().await;
            assert!(has_session(&service, &client.id()));

            sleep(IDLE_WAIT).await;

            assert!(!has_session(&service, &client.id()));
            assert!(!client.receives_relayed(&switch).await);
        }

        #[tokio::test]
        async fn tcp_without_allocation_is_closed() {
            let (addr, service, _) = start::<TcpServer>(Transport::Tcp).await;
            let mut client = Client::tcp(addr).await;

            client.challenge().await;
            sleep(IDLE_WAIT).await;

            assert!(client.is_closed().await);
            assert!(!has_session(&service, &client.id()));
        }

        // A source past the limit is dropped without an answer; authenticating, or being reaped
        // as idle, frees its slot, and a source already authenticated is never refused.
        #[tokio::test]
        async fn udp_sources_past_the_unauthenticated_limit_are_dropped() {
            let (addr, _, switch) = start_limited::<UdpServer>(Transport::Udp, 2).await;
            let challenge = request(ALLOCATE_REQUEST, None, None);

            let mut a = Client::udp(addr).await;
            let mut b = Client::udp(addr).await;
            let mut c = Client::udp(addr).await;
            let mut d = Client::udp(addr).await;

            #[cfg(feature = "prometheus")]
            let dropped = || {
                crate::prometheus::METRICS
                    .dropped_packets
                    .with_label_values(&["udp-unauthenticated-limit"])
                    .get()
            };
            #[cfg(feature = "prometheus")]
            let before = dropped();

            assert!(a.answered(&challenge).await);
            assert!(b.answered(&challenge).await);
            assert!(!c.answered(&challenge).await);

            // Only this test sets a limit, so the one refused packet is the whole increase.
            #[cfg(feature = "prometheus")]
            assert_eq!(dropped() - before, 1);

            a.allocate().await;
            assert!(c.answered(&challenge).await);
            assert!(!d.answered(&challenge).await);
            assert!(a.receives_relayed(&switch).await);

            sleep(IDLE_WAIT).await;
            assert!(d.answered(&challenge).await);
        }

        // Once the allocation is gone the idle limit applies again.
        #[tokio::test]
        async fn udp_is_reaped_once_allocation_is_deleted() {
            let (addr, _, switch) = start::<UdpServer>(Transport::Udp).await;
            let mut client = Client::udp(addr).await;

            client.allocate().await;
            client.delete_allocation().await;
            sleep(IDLE_WAIT).await;

            assert!(!client.receives_relayed(&switch).await);
        }

        #[tokio::test]
        async fn tcp_is_closed_once_allocation_is_deleted() {
            let (addr, _, _) = start::<TcpServer>(Transport::Tcp).await;
            let mut client = Client::tcp(addr).await;

            client.allocate().await;
            client.delete_allocation().await;
            sleep(IDLE_WAIT).await;

            assert!(client.is_closed().await);
        }
    }
}
