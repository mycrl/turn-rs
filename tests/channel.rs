//! Permissions, channels and relaying between allocations (RFC 8656 §9, §11, §12).

use std::net::SocketAddr;

use bytes::BytesMut;
use turn_server::prelude::*;

const SERVER: &str = "127.0.0.1:3478";

#[derive(Clone)]
struct Handler;

impl ServiceHandler for Handler {
    async fn get_password(
        &self,
        _: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> Option<Password> {
        Some(generate_password(username, "test", "test", algorithm))
    }
}

struct Server {
    service: Service<Handler>,
}

#[derive(Clone, Copy)]
struct Client {
    id: Identifier,
    relay: SocketAddr,
}

#[derive(Debug, PartialEq)]
enum Got {
    Channel(u16, Vec<u8>),
    Indication(SocketAddr, Vec<u8>),
}

impl Server {
    fn new() -> Self {
        Self {
            service: Service::new(ServiceOptions {
                port_range: PortRange::default(),
                realm: "test".to_string(),
                interfaces: vec![InterfaceAddr {
                    addr: SERVER.parse().unwrap(),
                    external: SERVER.parse().unwrap(),
                    transport: Transport::Udp,
                }],
                handler: Handler,
            }),
        }
    }

    fn manager(&self) -> &SessionManager<Handler> {
        self.service.get_session_manager()
    }

    async fn client(&self, port: u16) -> Client {
        let id = Identifier {
            source: SocketAddr::from(([127, 0, 0, 1], port)),
            external: SERVER.parse().unwrap(),
            interface: SERVER.parse().unwrap(),
            transport: Transport::Udp,
        };

        self.manager()
            .get_password(&id, "user", PasswordAlgorithm::Md5)
            .await
            .unwrap();

        let port = self.manager().allocate(&id, None).unwrap();

        Client {
            id,
            relay: SocketAddr::new(id.external.ip(), port),
        }
    }

    async fn route(&self, from: &Client, packet: &[u8]) -> Option<(Identifier, Got)> {
        let mut buffer = BytesMut::new();
        let res = self
            .service
            .make_router(from.id)
            .route(packet, &mut buffer)
            .await
            .unwrap()?;

        let got = match Decoder::default().decode(&buffer).unwrap() {
            DecodeResult::ChannelData(it) => {
                assert_eq!(res.method, None);
                Got::Channel(it.number(), it.bytes().to_vec())
            }
            DecodeResult::Message(it) => {
                assert_eq!(res.method, Some(DATA_INDICATION));
                assert_eq!(it.method(), DATA_INDICATION);
                // A STUN message is 4-byte aligned, so TCP receivers need no channel padding.
                assert_eq!(buffer.len() % 4, 0);

                Got::Indication(
                    it.get::<XorPeerAddress>().unwrap(),
                    it.get::<Data>().unwrap().to_vec(),
                )
            }
        };

        Some((res.relay.unwrap(), got))
    }

    async fn send(&self, from: &Client, to: SocketAddr, data: &[u8]) -> Option<(Identifier, Got)> {
        let transaction_id: [u8; 12] = rand::random();
        let mut packet = BytesMut::new();

        {
            let mut message = MessageEncoder::new(SEND_INDICATION, &transaction_id, &mut packet);
            message.append::<XorPeerAddress>(to);
            message.append::<Data>(data);
            message.flush(None).unwrap();
        }

        self.route(from, &packet).await
    }

    async fn channel(&self, from: &Client, number: u16, data: &[u8]) -> Option<(Identifier, Got)> {
        // Padded as a TCP/TLS sender would.
        let mut packet = BytesMut::new();
        ChannelData::new(number, data).encode(&mut packet);
        packet.extend_from_slice(&[0, 0, 0][..(4 - packet.len() % 4) % 4]);

        self.route(from, &packet).await
    }
}

const DATA: &[u8] = &[1, 2, 3, 4, 5];

#[tokio::test]
async fn channel_data_reaches_peer_with_permission_as_data_indication() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .bind_channel(&a.id, b.relay, 0x4000)
        .unwrap();
    server
        .manager()
        .create_permission(&b.id, &[a.relay])
        .unwrap();

    assert_eq!(
        server.channel(&a, 0x4000, DATA).await,
        Some((b.id, Got::Indication(a.relay, DATA.to_vec())))
    );
}

#[tokio::test]
async fn channel_data_uses_peer_channel_when_bound_back() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .bind_channel(&a.id, b.relay, 0x4000)
        .unwrap();
    server
        .manager()
        .bind_channel(&b.id, a.relay, 0x4001)
        .unwrap();

    assert_eq!(
        server.channel(&a, 0x4000, DATA).await,
        Some((b.id, Got::Channel(0x4001, DATA.to_vec())))
    );
}

#[tokio::test]
async fn channel_data_is_dropped_without_peer_permission() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .bind_channel(&a.id, b.relay, 0x4000)
        .unwrap();
    assert_eq!(server.channel(&a, 0x4000, DATA).await, None);

    // A permission for another IP address does not count.
    server
        .manager()
        .create_permission(&b.id, &["10.0.0.9:1".parse().unwrap()])
        .unwrap();

    assert_eq!(server.channel(&a, 0x4000, DATA).await, None);
}

#[tokio::test]
async fn channel_data_on_unbound_channel_is_dropped() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .bind_channel(&a.id, b.relay, 0x4000)
        .unwrap();
    server
        .manager()
        .create_permission(&b.id, &[a.relay])
        .unwrap();

    assert_eq!(server.channel(&a, 0x4005, DATA).await, None);
}

#[tokio::test]
async fn send_indication_needs_receiver_permission() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .create_permission(&a.id, &[b.relay])
        .unwrap();
    assert_eq!(server.send(&a, b.relay, DATA).await, None);

    server
        .manager()
        .create_permission(&b.id, &[a.relay])
        .unwrap();
    assert_eq!(
        server.send(&a, b.relay, DATA).await,
        Some((b.id, Got::Indication(a.relay, DATA.to_vec())))
    );
}

#[tokio::test]
async fn send_indication_needs_sender_permission() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .create_permission(&b.id, &[a.relay])
        .unwrap();
    assert_eq!(server.send(&a, b.relay, DATA).await, None);
}

#[tokio::test]
async fn send_indication_uses_receiver_channel() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .create_permission(&a.id, &[b.relay])
        .unwrap();
    server
        .manager()
        .bind_channel(&b.id, a.relay, 0x4009)
        .unwrap();

    assert_eq!(
        server.send(&a, b.relay, DATA).await,
        Some((b.id, Got::Channel(0x4009, DATA.to_vec())))
    );
}

#[tokio::test]
async fn permission_covers_every_port_of_the_ip() {
    let server = Server::new();
    let (a1, a2, b) = (
        server.client(8080).await,
        server.client(8082).await,
        server.client(8081).await,
    );

    // Firefox permits the IP once, for the first relayed address it talks to.
    server
        .manager()
        .create_permission(&b.id, &[a1.relay])
        .unwrap();

    for a in [a1, a2] {
        server
            .manager()
            .create_permission(&a.id, &[b.relay])
            .unwrap();

        assert_eq!(
            server.send(&a, b.relay, DATA).await,
            Some((b.id, Got::Indication(a.relay, DATA.to_vec())))
        );
    }
}

#[tokio::test]
async fn send_to_unallocated_port_is_dropped() {
    let server = Server::new();
    let a = server.client(8080).await;

    let nobody = SocketAddr::new(a.relay.ip(), 1);
    server
        .manager()
        .create_permission(&a.id, &[nobody])
        .unwrap();

    assert_eq!(server.send(&a, nobody, DATA).await, None);
    assert_eq!(server.send(&a, a.relay, DATA).await, None);
}

#[tokio::test]
async fn permission_expires_after_five_minutes() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .create_permission(&a.id, &[b.relay])
        .unwrap();
    server
        .manager()
        .create_permission(&b.id, &[a.relay])
        .unwrap();

    // One second of slack for the real clock ticking during the test.
    server.manager().advance_clock(298);
    assert!(server.send(&a, b.relay, DATA).await.is_some());

    server.manager().advance_clock(3);
    assert_eq!(server.send(&a, b.relay, DATA).await, None);

    // Refreshing both permissions restores the path.
    server
        .manager()
        .create_permission(&a.id, &[b.relay])
        .unwrap();
    server
        .manager()
        .create_permission(&b.id, &[a.relay])
        .unwrap();
    assert!(server.send(&a, b.relay, DATA).await.is_some());
}

#[tokio::test]
async fn channel_bind_refreshes_the_permission() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .bind_channel(&a.id, b.relay, 0x4000)
        .unwrap();
    server
        .manager()
        .bind_channel(&b.id, a.relay, 0x4000)
        .unwrap();

    // Chrome rebinds channels every 4 minutes.
    for _ in 0..3 {
        server.manager().advance_clock(240);
        server.manager().refresh(&a.id, 600);
        server.manager().refresh(&b.id, 600);
        server
            .manager()
            .bind_channel(&a.id, b.relay, 0x4000)
            .unwrap();
        server
            .manager()
            .bind_channel(&b.id, a.relay, 0x4000)
            .unwrap();

        assert_eq!(
            server.channel(&a, 0x4000, DATA).await,
            Some((b.id, Got::Channel(0x4000, DATA.to_vec())))
        );
    }
}

#[tokio::test]
async fn channel_expires_after_ten_minutes() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    server
        .manager()
        .bind_channel(&a.id, b.relay, 0x4000)
        .unwrap();
    server.manager().refresh(&a.id, 3600);
    server.manager().refresh(&b.id, 3600);

    // Keep only B's permission alive; A's channel is not refreshed.
    for _ in 0..2 {
        server.manager().advance_clock(290);
        server
            .manager()
            .create_permission(&b.id, &[a.relay])
            .unwrap();
    }

    assert!(server.channel(&a, 0x4000, DATA).await.is_some());

    server.manager().advance_clock(21);
    server
        .manager()
        .create_permission(&b.id, &[a.relay])
        .unwrap();
    assert_eq!(server.channel(&a, 0x4000, DATA).await, None);

    // An expired channel number can be bound to another peer.
    let c = server.client(8083).await;
    server
        .manager()
        .bind_channel(&a.id, c.relay, 0x4000)
        .unwrap();
}

#[tokio::test]
async fn conflicting_channel_bind_is_refused() {
    let server = Server::new();
    let (a, b, c) = (
        server.client(8080).await,
        server.client(8081).await,
        server.client(8082).await,
    );

    let manager = server.manager();
    manager.bind_channel(&a.id, b.relay, 0x4000).unwrap();

    // Rebinding the same pair refreshes it.
    manager.bind_channel(&a.id, b.relay, 0x4000).unwrap();

    assert_eq!(
        manager.bind_channel(&a.id, c.relay, 0x4000),
        Err(BindError::Conflict)
    );

    assert_eq!(
        manager.bind_channel(&a.id, b.relay, 0x4001),
        Err(BindError::Conflict)
    );
}

#[tokio::test]
async fn permission_and_channel_need_an_allocation() {
    let server = Server::new();
    let b = server.client(8081).await;

    let id = Identifier {
        source: "127.0.0.1:9000".parse().unwrap(),
        external: SERVER.parse().unwrap(),
        interface: SERVER.parse().unwrap(),
        transport: Transport::Udp,
    };

    server
        .manager()
        .get_password(&id, "user", PasswordAlgorithm::Md5)
        .await
        .unwrap();

    assert_eq!(
        server.manager().create_permission(&id, &[b.relay]),
        Err(BindError::NoAllocation)
    );

    assert_eq!(
        server.manager().bind_channel(&id, b.relay, 0x4000),
        Err(BindError::NoAllocation)
    );
}

#[tokio::test]
async fn permission_survives_the_peer_session() {
    let server = Server::new();
    let (a, b) = (server.client(8080).await, server.client(8081).await);

    // Permissions name addresses, not sessions, so a gone peer never makes them fail.
    server
        .manager()
        .create_permission(&b.id, &[a.relay])
        .unwrap();
    server.manager().refresh(&a.id, 0);

    server
        .manager()
        .create_permission(&b.id, &[a.relay])
        .unwrap();
    server
        .manager()
        .bind_channel(&b.id, a.relay, 0x4000)
        .unwrap();
}
