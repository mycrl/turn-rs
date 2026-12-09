use std::net::SocketAddr;

use bytes::BytesMut;
use turn_server::{prelude::*, service::routing::RouteResult};

const REALM: &str = "test";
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
        Some(generate_password(username, "test", REALM, algorithm))
    }
}

fn service() -> Service<Handler> {
    Service::new(ServiceOptions {
        port_range: PortRange::default(),
        realm: REALM.to_string(),
        interfaces: vec![InterfaceAddr {
            addr: SERVER.parse().unwrap(),
            external: SERVER.parse().unwrap(),
            transport: Transport::Udp,
        }],
        handler: Handler,
    })
}

fn identifier(port: u16) -> Identifier {
    Identifier {
        source: SocketAddr::from(([127, 0, 0, 1], port)),
        external: SERVER.parse().unwrap(),
        interface: SERVER.parse().unwrap(),
        transport: Transport::Udp,
    }
}

struct Response {
    result: Option<RouteResult>,
    bytes: BytesMut,
}

impl Response {
    fn error(&self) -> Option<u16> {
        let mut decoder = Decoder::default();
        let message = decoder.decode(&self.bytes).ok()?.into_message()?;

        // The wire format keeps the class and the number in separate bytes.
        message
            .get::<ErrorCode>()
            .map(|it| (it.code >> 8) * 100 + (it.code & 0xff))
    }
}

async fn route(service: &Service<Handler>, id: Identifier, bytes: &[u8]) -> Response {
    let mut buffer = BytesMut::new();
    let result = service
        .make_router(id)
        .route(bytes, &mut buffer)
        .await
        .unwrap();

    Response {
        result,
        bytes: buffer,
    }
}

// A request signed with the long-term credentials of user "user".
fn signed(
    service: &Service<Handler>,
    id: &Identifier,
    method: Method,
    build: impl FnOnce(&mut MessageEncoder<'_>),
) -> BytesMut {
    let nonce = service
        .get_session_manager()
        .get_session_or_default(id)
        .get_ref()
        .unwrap()
        .nonce()
        .to_string();

    let password = generate_password("user", "test", REALM, PasswordAlgorithm::Md5);
    let transaction_id: [u8; 12] = rand::random();
    let mut bytes = BytesMut::new();

    {
        let mut message = MessageEncoder::new(method, &transaction_id, &mut bytes);

        message.append::<UserName>("user");
        message.append::<Realm>(REALM);
        message.append::<Nonce>(&nonce);
        build(&mut message);
        message.flush(Some(&password)).unwrap();
    }

    bytes
}

fn unsigned(method: Method, build: impl FnOnce(&mut MessageEncoder<'_>)) -> BytesMut {
    let transaction_id: [u8; 12] = rand::random();
    let mut bytes = BytesMut::new();

    {
        let mut message = MessageEncoder::new(method, &transaction_id, &mut bytes);

        build(&mut message);
        message.flush(None).unwrap();
    }

    bytes
}

#[tokio::test]
async fn permission_for_foreign_peer_is_forbidden() {
    let service = service();
    let id = identifier(8080);

    let request = signed(&service, &id, CREATE_PERMISSION_REQUEST, |message| {
        message.append::<XorPeerAddress>("10.0.0.1:1234".parse().unwrap());
    });

    // Firefox gives up on the whole TURN server for any error but 403.
    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(403));
}

#[tokio::test]
async fn channel_bind_to_foreign_peer_is_forbidden() {
    let service = service();
    let id = identifier(8080);

    let request = signed(&service, &id, CHANNEL_BIND_REQUEST, |message| {
        message.append::<ChannelNumber>(0x4000);
        message.append::<XorPeerAddress>("10.0.0.1:1234".parse().unwrap());
    });

    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(403));
}

#[tokio::test]
async fn unauthorized_response_does_not_offer_password_algorithms() {
    let service = service();
    let id = identifier(8080);

    let request = unsigned(ALLOCATE_REQUEST, |message| {
        message.append::<RequestedTransport>(RequestedTransport::Udp);
    });

    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(401));
    assert!(response.result.is_some());

    let mut decoder = Decoder::default();
    let message = decoder
        .decode(&response.bytes)
        .unwrap()
        .into_message()
        .unwrap();

    assert_eq!(message.get::<Realm>(), Some(REALM));
    assert!(message.get::<Nonce>().is_some());
    assert!(message.get::<PasswordAlgorithms>().is_none());
}
