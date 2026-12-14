use std::net::SocketAddr;

use bytes::BytesMut;
use turn_server::{
    codec::{crypto::hmac_sha1, message::attributes::address::IpFamily},
    prelude::*,
    service::routing::RouteResult,
};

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

    fn credentials_expired(&self, username: &str) -> bool {
        username.starts_with("expired")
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
    signed_as(service, id, "user", "user", None, method, build)
}

fn current_nonce(service: &Service<Handler>, id: &Identifier) -> String {
    service
        .get_session_manager()
        .get_session_or_default(id)
        .get_ref()
        .unwrap()
        .nonce()
        .to_string()
}

// Claims `username` but signs with the key of `key_owner`, using `nonce` or the current one.
fn signed_as(
    service: &Service<Handler>,
    id: &Identifier,
    username: &str,
    key_owner: &str,
    nonce: Option<&str>,
    method: Method,
    build: impl FnOnce(&mut MessageEncoder<'_>),
) -> BytesMut {
    let nonce = nonce
        .map(str::to_string)
        .unwrap_or_else(|| current_nonce(service, id));

    let password = generate_password(key_owner, "test", REALM, PasswordAlgorithm::Md5);
    let transaction_id: [u8; 12] = rand::random();
    let mut bytes = BytesMut::new();

    {
        let mut message = MessageEncoder::new(method, &transaction_id, &mut bytes);

        message.append::<UserName>(username);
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
async fn unauthorized_response_offers_password_algorithms() {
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
    assert!(message.get::<Nonce>().unwrap().starts_with("obMatJos2gAAA"));
    assert_eq!(
        message.get::<PasswordAlgorithms>(),
        Some(vec![PasswordAlgorithm::Sha256, PasswordAlgorithm::Md5])
    );
}

#[tokio::test]
async fn permission_without_peer_address_is_bad_request() {
    let service = service();
    let id = identifier(8080);

    let request = signed(&service, &id, CREATE_PERMISSION_REQUEST, |_| {});

    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(400));
}

#[tokio::test]
async fn permission_and_channel_without_allocation_are_mismatched() {
    let service = service();
    let id = identifier(8080);
    let peer: SocketAddr = "127.0.0.1:50000".parse().unwrap();

    let request = signed(&service, &id, CREATE_PERMISSION_REQUEST, |message| {
        message.append::<XorPeerAddress>(peer);
    });
    assert_eq!(route(&service, id, &request).await.error(), Some(437));

    let request = signed(&service, &id, CHANNEL_BIND_REQUEST, |message| {
        message.append::<ChannelNumber>(0x4000);
        message.append::<XorPeerAddress>(peer);
    });
    assert_eq!(route(&service, id, &request).await.error(), Some(437));
}

#[tokio::test]
async fn channel_number_outside_rfc_5766_range_is_bad_request() {
    let service = service();
    let id = identifier(8080);
    let peer: SocketAddr = "127.0.0.1:50000".parse().unwrap();

    for (number, code) in [(0x3FFF, Some(400)), (0x8000, Some(400)), (0x7FFF, None)] {
        service
            .get_session_manager()
            .get_password(&id, "user", PasswordAlgorithm::Md5)
            .await;
        service.get_session_manager().allocate(&id, None);

        let request = signed(&service, &id, CHANNEL_BIND_REQUEST, |message| {
            message.append::<ChannelNumber>(number);
            message.append::<XorPeerAddress>(peer);
        });

        assert_eq!(
            route(&service, id, &request).await.error(),
            code,
            "{number:#x}"
        );
    }
}

fn allocate_request(service: &Service<Handler>, id: &Identifier) -> BytesMut {
    signed(service, id, ALLOCATE_REQUEST, |message| {
        message.append::<RequestedTransport>(RequestedTransport::Udp);
    })
}

#[tokio::test]
async fn signed_request_without_nonce_is_bad_request() {
    let service = service();
    let id = identifier(8080);
    let password = generate_password("user", "test", REALM, PasswordAlgorithm::Md5);

    let transaction_id: [u8; 12] = rand::random();
    let mut request = BytesMut::new();

    {
        let mut message = MessageEncoder::new(ALLOCATE_REQUEST, &transaction_id, &mut request);
        message.append::<RequestedTransport>(RequestedTransport::Udp);
        message.append::<UserName>("user");
        message.append::<Realm>(REALM);
        message.flush(Some(&password)).unwrap();
    }

    assert_eq!(route(&service, id, &request).await.error(), Some(400));
}

#[tokio::test]
async fn stale_nonce_gets_438_with_a_fresh_nonce() {
    let service = service();
    let id = identifier(8080);

    assert_eq!(
        route(&service, id, &allocate_request(&service, &id))
            .await
            .error(),
        None
    );

    // Keep the allocation alive across the jump, so the reaper cannot remove it meanwhile.
    let old = current_nonce(&service, &id);
    let manager = service.get_session_manager();
    for step in [NONCE_LIFETIME / 2, NONCE_LIFETIME / 2 + 1] {
        manager.refresh(&id, 3600);
        manager.advance_clock(step);
    }

    // The client still holds the old nonce.
    let request = signed_as(
        &service,
        &id,
        "user",
        "user",
        Some(&old),
        REFRESH_REQUEST,
        |_| {},
    );

    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(438));

    let mut decoder = Decoder::default();
    let message = decoder
        .decode(&response.bytes)
        .unwrap()
        .into_message()
        .unwrap();
    let fresh = message.get::<Nonce>().unwrap().to_string();
    assert_eq!(message.get::<Realm>(), Some(REALM));
    assert_ne!(fresh, old);

    // A request sent with the old nonce can arrive after the first one rotated it; Chromium does
    // that with CreatePermission and ChannelBind, and a 401 there fails the whole call.
    let request = signed_as(
        &service,
        &id,
        "user",
        "user",
        Some(&old),
        REFRESH_REQUEST,
        |_| {},
    );
    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(438));
    let message = decoder
        .decode(&response.bytes)
        .unwrap()
        .into_message()
        .unwrap();
    assert_eq!(message.get::<Nonce>().unwrap(), fresh);

    // A nonce the session never held is still refused outright.
    let request = signed_as(
        &service,
        &id,
        "user",
        "user",
        Some("never issued"),
        REFRESH_REQUEST,
        |_| {},
    );
    assert_eq!(route(&service, id, &request).await.error(), Some(401));

    // Chrome and Firefox retry with the new nonce.
    let request = signed_as(
        &service,
        &id,
        "user",
        "user",
        Some(&fresh),
        REFRESH_REQUEST,
        |_| {},
    );
    assert_eq!(route(&service, id, &request).await.error(), None);

    // Only the last replaced nonce is remembered: after a second rotation the first gets 401.
    for step in [NONCE_LIFETIME / 2, NONCE_LIFETIME / 2 + 1] {
        manager.refresh(&id, 3600);
        manager.advance_clock(step);
    }
    for (nonce, error) in [(&fresh, 438), (&old, 401), (&fresh, 438)] {
        let request = signed_as(
            &service,
            &id,
            "user",
            "user",
            Some(nonce),
            REFRESH_REQUEST,
            |_| {},
        );
        assert_eq!(route(&service, id, &request).await.error(), Some(error));
    }
}

#[tokio::test]
async fn request_replayed_from_another_address_is_refused() {
    let service = service();
    let (id, other) = (identifier(8080), identifier(9090));

    let request = allocate_request(&service, &id);
    assert_eq!(route(&service, id, &request).await.error(), None);

    // The nonce belongs to the first 5-tuple.
    let response = route(&service, other, &request).await;
    assert_eq!(response.error(), Some(438));
}

#[tokio::test]
async fn failed_integrity_keeps_no_state() {
    let service = service();
    let id = identifier(8080);

    // A spoofed request claims another username and cannot sign for it.
    let spoofed = signed_as(
        &service,
        &id,
        "evil",
        "user",
        None,
        ALLOCATE_REQUEST,
        |message| {
            message.append::<RequestedTransport>(RequestedTransport::Udp);
        },
    );
    assert_eq!(route(&service, id, &spoofed).await.error(), Some(401));

    // The real client at that address is not locked out.
    assert_eq!(
        route(&service, id, &allocate_request(&service, &id))
            .await
            .error(),
        None
    );
}

#[tokio::test]
async fn other_username_after_allocation_is_wrong_credentials() {
    let service = service();
    let id = identifier(8080);

    assert_eq!(
        route(&service, id, &allocate_request(&service, &id))
            .await
            .error(),
        None
    );

    let request = signed_as(
        &service,
        &id,
        "other",
        "other",
        None,
        REFRESH_REQUEST,
        |_| {},
    );
    assert_eq!(route(&service, id, &request).await.error(), Some(441));
}

#[tokio::test]
async fn attributes_after_message_integrity_are_ignored() {
    let service = service();
    let id = identifier(8080);

    assert_eq!(
        route(&service, id, &allocate_request(&service, &id))
            .await
            .error(),
        None
    );

    let mut request = signed(&service, &id, CREATE_PERMISSION_REQUEST, |message| {
        message.append::<XorPeerAddress>(SERVER.parse().unwrap());
    });

    // Replace the FINGERPRINT with a foreign XOR-PEER-ADDRESS that the integrity does not cover.
    request.truncate(request.len() - 8);
    let transaction_id = request[8..20].to_vec();
    let mut extra = BytesMut::new();
    {
        let mut message = MessageEncoder::new(BINDING_REQUEST, &transaction_id, &mut extra);
        message.append::<XorPeerAddress>("10.0.0.1:1234".parse().unwrap());
        message.flush(None).unwrap();
    }

    request.extend_from_slice(&extra[20..]);
    let len = (request.len() - 20) as u16;
    request[2..4].copy_from_slice(&len.to_be_bytes());

    assert_eq!(route(&service, id, &request).await.error(), None);
}

#[tokio::test]
async fn errors_after_authentication_are_signed() {
    let service = service();
    let id = identifier(8080);
    let password = generate_password("user", "test", REALM, PasswordAlgorithm::Md5);

    // CreatePermission without a peer passes the integrity check and then fails with 400.
    let request = signed(&service, &id, CREATE_PERMISSION_REQUEST, |_| {});
    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(400));

    let mut decoder = Decoder::default();
    let message = decoder
        .decode(&response.bytes)
        .unwrap()
        .into_message()
        .unwrap();
    assert!(message.verify(&password).is_ok());

    // The challenge stays unsigned: the client has no key the server accepted yet.
    let request = unsigned(REFRESH_REQUEST, |_| {});
    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(401));

    let message = decoder
        .decode(&response.bytes)
        .unwrap()
        .into_message()
        .unwrap();
    assert!(message.get::<MessageIntegrity>().is_none());
}

// A signed request with a raw attribute that MessageEncoder cannot write.
fn signed_with_raw(
    service: &Service<Handler>,
    id: &Identifier,
    method: Method,
    raw: &[(u16, &[u8])],
    build: impl FnOnce(&mut MessageEncoder<'_>),
) -> BytesMut {
    let nonce = current_nonce(service, id);
    let password = generate_password("user", "test", REALM, PasswordAlgorithm::Md5);
    let transaction_id: [u8; 12] = rand::random();
    let mut bytes = BytesMut::new();

    {
        let mut message = MessageEncoder::new(method, &transaction_id, &mut bytes);

        message.append::<UserName>("user");
        message.append::<Realm>(REALM);
        message.append::<Nonce>(&nonce);
        build(&mut message);
        message.flush(None).unwrap();
    }

    for (kind, value) in raw {
        bytes.extend_from_slice(&kind.to_be_bytes());
        bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
        bytes.extend_from_slice(value);
        bytes.extend_from_slice(&[0, 0, 0][..(4 - value.len() % 4) % 4]);
    }

    let len = (bytes.len() - 20 + 24) as u16;
    bytes[2..4].copy_from_slice(&len.to_be_bytes());

    let integrity = hmac_sha1(&password, &[&bytes]);
    bytes.extend_from_slice(&0x0008u16.to_be_bytes());
    bytes.extend_from_slice(&20u16.to_be_bytes());
    bytes.extend_from_slice(&integrity);

    bytes
}

fn allocate_with_raw(
    service: &Service<Handler>,
    id: &Identifier,
    raw: &[(u16, &[u8])],
) -> BytesMut {
    signed_with_raw(service, id, ALLOCATE_REQUEST, raw, |message| {
        message.append::<RequestedTransport>(RequestedTransport::Udp);
    })
}

#[tokio::test]
async fn unknown_required_attribute_is_420() {
    let service = service();
    let id = identifier(8080);
    let password = generate_password("user", "test", REALM, PasswordAlgorithm::Md5);

    for (kind, value) in [(0x7FAA, &[1, 2, 3][..]), (0x0003, &[0; 4][..])] {
        let request = allocate_with_raw(&service, &id, &[(kind, value)]);
        let response = route(&service, id, &request).await;
        assert_eq!(response.error(), Some(420), "{kind:#06x}");

        let mut decoder = Decoder::default();
        let message = decoder
            .decode(&response.bytes)
            .unwrap()
            .into_message()
            .unwrap();
        assert_eq!(message.get::<UnknownAttributes>(), Some(vec![kind]));
        assert!(message.verify(&password).is_ok());
    }

    // Nothing was allocated.
    assert_eq!(service.get_session_manager().allocated(), 0);
}

#[tokio::test]
async fn unknown_optional_and_unimplemented_known_attributes_are_accepted() {
    let service = service();
    let id = identifier(8080);

    // EVEN-PORT with R=1 and an all-zero RESERVATION-TOKEN, as coturn's turnutils_uclient sends.
    let request = allocate_with_raw(
        &service,
        &id,
        &[
            (0xC0DE, &[1, 2]),
            (0x001A, &[]),
            (0x0018, &[0x80]),
            (0x0022, &[0; 8]),
        ],
    );
    assert_eq!(route(&service, id, &request).await.error(), None);
}

#[tokio::test]
async fn binding_returns_420_for_unknown_required_attributes() {
    let service = service();
    let id = identifier(8080);

    // CHANGE-REQUEST is reserved by modern STUN but remains a classic compatibility exception.
    let request = signed_with_raw(&service, &id, BINDING_REQUEST, &[(0x0003, &[0; 4])], |_| {});
    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(420));

    let request = signed_with_raw(&service, &id, BINDING_REQUEST, &[(0x7FAA, &[1, 2])], |_| {});
    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), Some(420));

    let mut decoder = Decoder::default();
    let message = decoder
        .decode(&response.bytes)
        .unwrap()
        .into_message()
        .unwrap();
    assert_eq!(message.get::<UnknownAttributes>(), Some(vec![0x7FAA]));
}

#[tokio::test]
async fn classic_binding_keeps_change_request_compatibility() {
    let service = service();
    let mut request = classic(0x0001);
    request.extend_from_slice(&[0x00, 0x03, 0x00, 0x04, 0, 0, 0, 0]);
    request[2..4].copy_from_slice(&8u16.to_be_bytes());

    let response = route(&service, identifier(8080), &request).await;
    assert_eq!(response.error(), None);
    assert!(response.result.is_some());
}

// An RFC 3489 request: no magic cookie, a 16-byte transaction ID.
fn classic(method: u16) -> Vec<u8> {
    let mut bytes = method.to_be_bytes().to_vec();
    bytes.extend_from_slice(&[0, 0]);
    bytes.extend_from_slice(b"classic-stun-tid");
    bytes
}

#[tokio::test]
async fn rfc3489_binding_gets_mapped_address_only() {
    let service = service();
    let id = identifier(8080);

    let response = route(&service, id, &classic(0x0001)).await;
    assert_eq!(&response.bytes[4..20], b"classic-stun-tid");

    let mut decoder = Decoder::default();
    let message = decoder
        .decode(&response.bytes)
        .unwrap()
        .into_message()
        .unwrap();
    assert_eq!(message.method(), BINDING_RESPONSE);
    assert_eq!(message.get::<MappedAddress>(), Some(id.source));
    assert_eq!(message.get::<XorMappedAddress>(), None);
    assert_eq!(message.get::<ResponseOrigin>(), None);
}

#[tokio::test]
async fn rfc3489_turn_request_is_dropped() {
    let service = service();
    let id = identifier(8080);

    let response = route(&service, id, &classic(0x0003)).await;
    assert!(response.result.is_none());
    assert!(response.bytes.is_empty());
}

#[tokio::test]
async fn wrong_fingerprint_is_dropped() {
    let service = service();
    let id = identifier(8080);

    let mut request = signed(&service, &id, BINDING_REQUEST, |_| {});
    let last = request.len() - 1;
    request[last] ^= 1;

    let mut buffer = BytesMut::new();
    let result = service.make_router(id).route(&request, &mut buffer).await;
    assert!(result.is_err());

    request[last] ^= 1;
    assert!(route(&service, id, &request).await.result.is_some());
}

#[tokio::test]
async fn expired_credentials_cannot_allocate_but_keep_their_allocation() {
    let service = service();
    let (id, other) = (identifier(8080), identifier(8081));

    let request = signed_as(
        &service,
        &id,
        "expired",
        "expired",
        None,
        ALLOCATE_REQUEST,
        |message| {
            message.append::<RequestedTransport>(RequestedTransport::Udp);
        },
    );
    assert_eq!(route(&service, id, &request).await.error(), Some(401));
    assert_eq!(service.get_session_manager().allocated(), 0);

    // Requests on an allocation made before expiry are not checked.
    let request = signed_as(
        &service,
        &other,
        "expired",
        "expired",
        None,
        REFRESH_REQUEST,
        |_| {},
    );
    assert_eq!(route(&service, other, &request).await.error(), Some(437));

    let request = signed_as(
        &service,
        &other,
        "expired",
        "expired",
        None,
        CREATE_PERMISSION_REQUEST,
        |message| {
            message.append::<XorPeerAddress>(SERVER.parse().unwrap());
        },
    );
    assert_eq!(route(&service, other, &request).await.error(), Some(437));
}

// An RFC 8489 request that echoes `algorithms` and picks `algorithm`, keyed for that algorithm.
fn signed_rfc8489(
    service: &Service<Handler>,
    id: &Identifier,
    algorithms: Option<Vec<PasswordAlgorithm>>,
    algorithm: Option<PasswordAlgorithm>,
    method: Method,
    build: impl FnOnce(&mut MessageEncoder<'_>),
) -> BytesMut {
    let nonce = current_nonce(service, id);
    let key = generate_password(
        "user",
        "test",
        REALM,
        algorithm.unwrap_or(PasswordAlgorithm::Md5),
    );

    let transaction_id: [u8; 12] = rand::random();
    let mut bytes = BytesMut::new();

    {
        let mut message = MessageEncoder::new(method, &transaction_id, &mut bytes);

        message.append::<UserName>("user");
        message.append::<Realm>(REALM);
        message.append::<Nonce>(&nonce);

        if let Some(it) = algorithms {
            message.append::<PasswordAlgorithms>(it);
        }

        if let Some(it) = algorithm {
            message.append::<PasswordAlgorithm>(it);
        }

        build(&mut message);
        message.flush(Some(&key)).unwrap();
    }

    bytes
}

const BOTH: [PasswordAlgorithm; 2] = [PasswordAlgorithm::Sha256, PasswordAlgorithm::Md5];

#[tokio::test]
async fn sha256_request_gets_sha256_signed_response() {
    let service = service();
    let id = identifier(8080);
    let key = generate_password("user", "test", REALM, PasswordAlgorithm::Sha256);

    let request = signed_rfc8489(
        &service,
        &id,
        Some(BOTH.to_vec()),
        Some(PasswordAlgorithm::Sha256),
        ALLOCATE_REQUEST,
        |message| message.append::<RequestedTransport>(RequestedTransport::Udp),
    );

    let response = route(&service, id, &request).await;
    assert_eq!(response.error(), None);

    let mut decoder = Decoder::default();
    let message = decoder
        .decode(&response.bytes)
        .unwrap()
        .into_message()
        .unwrap();
    assert!(message.get::<MessageIntegritySha256>().is_some());
    assert!(message.get::<MessageIntegrity>().is_none());
    assert!(message.verify(&key).is_ok());
}

#[tokio::test]
async fn md5_picked_from_the_list_is_accepted() {
    let service = service();
    let id = identifier(8080);

    let request = signed_rfc8489(
        &service,
        &id,
        Some(BOTH.to_vec()),
        Some(PasswordAlgorithm::Md5),
        ALLOCATE_REQUEST,
        |message| message.append::<RequestedTransport>(RequestedTransport::Udp),
    );

    assert_eq!(route(&service, id, &request).await.error(), None);
}

#[tokio::test]
async fn password_algorithm_negotiation_errors_are_400() {
    let service = service();
    let id = identifier(8080);
    let sha256 = Some(PasswordAlgorithm::Sha256);

    for (algorithms, algorithm) in [
        // PASSWORD-ALGORITHM without the echoed list.
        (None, sha256),
        // The list without a choice.
        (Some(BOTH.to_vec()), None),
        // A list other than the one the server sent.
        (Some(vec![PasswordAlgorithm::Sha256]), sha256),
    ] {
        let request = signed_rfc8489(
            &service,
            &id,
            algorithms,
            algorithm,
            REFRESH_REQUEST,
            |_| {},
        );
        assert_eq!(route(&service, id, &request).await.error(), Some(400));
    }
}

#[tokio::test]
async fn attributes_after_message_integrity_sha256_are_ignored() {
    let service = service();
    let id = identifier(8080);

    let request = signed_rfc8489(
        &service,
        &id,
        Some(BOTH.to_vec()),
        Some(PasswordAlgorithm::Sha256),
        CREATE_PERMISSION_REQUEST,
        |_| {},
    );

    // Swap the FINGERPRINT for a peer address the integrity does not cover.
    let mut request = request[..request.len() - 8].to_vec();
    request.extend_from_slice(&[
        0x00, 0x12, 0x00, 0x08, 0x00, 0x01, 0x12, 0x34, 0x2b, 0x12, 0xa4, 0x43,
    ]);
    let len = (request.len() - 20) as u16;
    request[2..4].copy_from_slice(&len.to_be_bytes());

    // Without an allocation, a counted peer would give 437; an ignored one leaves none, so 400.
    assert_eq!(route(&service, id, &request).await.error(), Some(400));
}

#[tokio::test]
async fn relayed_data_comes_from_the_advertised_relayed_address() {
    const SERVER6: &str = "[::1]:3478";

    let service = Service::new(ServiceOptions {
        port_range: PortRange::default(),
        realm: REALM.to_string(),
        interfaces: [SERVER, SERVER6]
            .map(|it| InterfaceAddr {
                addr: it.parse().unwrap(),
                external: it.parse().unwrap(),
                transport: Transport::Udp,
            })
            .to_vec(),
        handler: Handler,
    });

    // A reaches the server over IPv6 and asks for an IPv4 relayed address.
    let a = Identifier {
        source: "[::1]:9000".parse().unwrap(),
        external: SERVER6.parse().unwrap(),
        interface: SERVER6.parse().unwrap(),
        transport: Transport::Udp,
    };
    let b = identifier(8081);

    let mut relayed = Vec::new();
    for (id, family) in [(a, IpFamily::V4), (b, IpFamily::V4)] {
        let request = signed(&service, &id, ALLOCATE_REQUEST, |message| {
            message.append::<RequestedTransport>(RequestedTransport::Udp);
            message.append::<RequestedAddressFamily>(family);
        });

        let response = route(&service, id, &request).await;
        let mut decoder = Decoder::default();
        let message = decoder
            .decode(&response.bytes)
            .unwrap()
            .into_message()
            .unwrap();
        relayed.push(message.get::<XorRelayedAddress>().unwrap());
    }

    let (a_relay, b_relay) = (relayed[0], relayed[1]);
    assert!(a_relay.is_ipv4());

    let manager = service.get_session_manager();
    manager.create_permission(&a, &[b_relay]).unwrap();
    manager.create_permission(&b, &[a_relay]).unwrap();

    let transaction_id: [u8; 12] = rand::random();
    let mut request = BytesMut::new();
    {
        let mut message = MessageEncoder::new(SEND_INDICATION, &transaction_id, &mut request);
        message.append::<XorPeerAddress>(b_relay);
        message.append::<Data>(&[1, 2, 3]);
        message.flush(None).unwrap();
    }

    let response = route(&service, a, &request).await;
    assert_eq!(response.result.and_then(|it| it.relay), Some(b));

    let mut decoder = Decoder::default();
    let message = decoder
        .decode(&response.bytes)
        .unwrap()
        .into_message()
        .unwrap();
    assert_eq!(message.get::<XorPeerAddress>(), Some(a_relay));
}

#[tokio::test]
async fn repeated_allocate_extends_the_allocation_it_returns() {
    let service = service();
    let id = identifier(8080);
    let manager = service.get_session_manager();

    let expires = || match manager.get_session(&id).get_ref() {
        Some(Session::Authenticated { expires, .. }) => *expires,
        _ => 0,
    };

    assert_eq!(
        route(&service, id, &allocate_request(&service, &id))
            .await
            .error(),
        None
    );
    let first = expires();

    manager.advance_clock(500);

    // A new transaction, as from a restarted client; not strict, so it gets the allocation.
    assert_eq!(
        route(&service, id, &allocate_request(&service, &id))
            .await
            .error(),
        None
    );
    assert!(expires() >= first + 500, "{first} -> {}", expires());
}
