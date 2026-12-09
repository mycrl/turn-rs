use std::net::SocketAddr;

use bytes::BytesMut;
use turn_server::{prelude::*, service::routing::RouteResult};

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

fn identifier(port: u16) -> Identifier {
    Identifier {
        source: SocketAddr::from(([127, 0, 0, 1], port)),
        external: "127.0.0.1:3478".parse().unwrap(),
        interface: "127.0.0.1:3478".parse().unwrap(),
        transport: Transport::Udp,
    }
}

struct Pair {
    service: Service<Handler>,
    a: Identifier,
    b: Identifier,
    a_port: u16,
}

// A and B both allocate, and A binds channel 0x4000 to B's relay port.
async fn pair() -> Pair {
    let service = Service::new(ServiceOptions {
        port_range: PortRange::default(),
        realm: "test".to_string(),
        interfaces: Vec::new(),
        handler: Handler,
    });

    let (a, b) = (identifier(8080), identifier(8081));
    let manager = service.get_session_manager();

    manager.get_password(&a, "a", PasswordAlgorithm::Md5).await;
    manager.get_password(&b, "b", PasswordAlgorithm::Md5).await;

    let a_port = manager.allocate(&a, None).unwrap();
    let b_port = manager.allocate(&b, None).unwrap();

    assert!(manager.bind_channel(&a, b_port, 0x4000));

    Pair {
        service,
        a,
        b,
        a_port,
    }
}

// 5 bytes of payload plus the 3 padding bytes a TCP/TLS sender adds.
const CHANNEL_DATA: [u8; 12] = [0x40, 0x00, 0x00, 0x05, 1, 2, 3, 4, 5, 0, 0, 0];

async fn route_from_a(pair: &Pair, packet: &[u8], buffer: &mut BytesMut) -> Option<RouteResult> {
    pair.service
        .make_router(pair.a)
        .route(packet, buffer)
        .await
        .unwrap()
}

#[tokio::test]
async fn channel_data_reaches_peer_with_permission_as_data_indication() {
    let pair = pair().await;

    assert!(
        pair.service
            .get_session_manager()
            .create_permission(&pair.b, &[pair.a_port])
    );

    let mut buffer = BytesMut::new();
    let res = route_from_a(&pair, &CHANNEL_DATA, &mut buffer)
        .await
        .unwrap();

    assert_eq!(res.method, Some(DATA_INDICATION));
    assert_eq!(res.relay, Some(pair.b));
    // A STUN message is 4-byte aligned, so TCP receivers need no channel padding.
    assert_eq!(buffer.len() % 4, 0);

    let mut decoder = Decoder::default();
    let message = decoder.decode(&buffer).unwrap().into_message().unwrap();

    assert_eq!(message.method(), DATA_INDICATION);
    assert_eq!(
        message.get::<XorPeerAddress>(),
        Some(SocketAddr::new(pair.a.external.ip(), pair.a_port))
    );
    assert_eq!(message.get::<Data>(), Some(&[1u8, 2, 3, 4, 5][..]));
}

#[tokio::test]
async fn channel_data_uses_peer_channel_when_bound_back() {
    let pair = pair().await;

    assert!(
        pair.service
            .get_session_manager()
            .bind_channel(&pair.b, pair.a_port, 0x4001)
    );

    let mut buffer = BytesMut::new();
    let res = route_from_a(&pair, &CHANNEL_DATA, &mut buffer)
        .await
        .unwrap();

    assert_eq!(res.method, None);
    assert_eq!(res.relay, Some(pair.b));
    assert_eq!(&buffer[..], &[0x40, 0x01, 0x00, 0x05, 1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn channel_data_is_dropped_without_peer_permission() {
    let pair = pair().await;
    let mut buffer = BytesMut::new();

    assert!(
        route_from_a(&pair, &CHANNEL_DATA, &mut buffer)
            .await
            .is_none()
    );

    // A permission for some other relay port does not count.
    let manager = pair.service.get_session_manager();
    let c = identifier(8082);

    manager.get_password(&c, "c", PasswordAlgorithm::Md5).await;
    let c_port = manager.allocate(&c, None).unwrap();

    assert!(manager.create_permission(&pair.b, &[c_port]));
    assert!(
        route_from_a(&pair, &CHANNEL_DATA, &mut buffer)
            .await
            .is_none()
    );
    assert_ne!(c_port, pair.a_port);
}

#[tokio::test]
async fn channel_data_on_unbound_channel_is_dropped() {
    let pair = pair().await;

    assert!(
        pair.service
            .get_session_manager()
            .create_permission(&pair.b, &[pair.a_port])
    );

    let mut packet = CHANNEL_DATA;
    packet[1] = 0x05;

    let mut buffer = BytesMut::new();
    assert!(route_from_a(&pair, &packet, &mut buffer).await.is_none());
}
