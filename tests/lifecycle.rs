use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use bytes::{BufMut, BytesMut};
use turn_server::{
    Control,
    codec::{Error, message::attributes::address::IpFamily},
    config::{Auth, Config, Server},
    handler::Handler,
    prelude::*,
    statistics::Statistics,
};

// REQUESTED-TRANSPORT values: the protocol number in the first byte.
const UDP: u32 = 17 << 24;
const TCP: u32 = 6 << 24;
const ICMP: u32 = 1 << 24;

// REQUESTED-TRANSPORT with any protocol number, which the library's enum cannot encode.
struct RawTransport;

impl<'a> Attribute<'a> for RawTransport {
    type Error = Error;
    type Item = u32;

    const TYPE: AttributeType = AttributeType::RequestedTransport;

    fn serialize<B: BufMut>(value: u32, bytes: &mut B, _: &'a [u8]) {
        bytes.put_u32(value)
    }

    fn deserialize(bytes: &'a [u8], _: &'a [u8]) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(bytes.try_into()?))
    }
}

// REQUESTED-ADDRESS-FAMILY with any family byte, which the library's enum cannot encode.
struct RawFamily;

impl<'a> Attribute<'a> for RawFamily {
    type Error = Error;
    type Item = u8;

    const TYPE: AttributeType = AttributeType::RequestedAddressFamily;

    fn serialize<B: BufMut>(value: u8, bytes: &mut B, _: &'a [u8]) {
        bytes.put_u8(value);
        bytes.put_slice(&[0; 3]);
    }

    fn deserialize(bytes: &'a [u8], _: &'a [u8]) -> Result<u8, Error> {
        bytes.first().copied().ok_or(Error::InvalidInput)
    }
}

const REALM: &str = "test";
const USER: &str = "user";
const OTHER: &str = "other";
const PASS: &str = "pass";

fn config() -> Config {
    Config {
        server: Server {
            realm: REALM.to_string(),
            ..Default::default()
        },
        auth: Auth {
            static_credentials: HashMap::from([
                (USER.to_string(), PASS.to_string()),
                (OTHER.to_string(), PASS.to_string()),
            ]),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn service(config: Config) -> Service<Handler> {
    service_with(config, Vec::new(), PortRange::default()).await
}

async fn service_with(
    config: Config,
    interfaces: Vec<InterfaceAddr>,
    port_range: PortRange,
) -> Service<Handler> {
    Service::new(ServiceOptions {
        realm: REALM.to_string(),
        handler: Handler::new(config, Statistics::default()).await.unwrap(),
        interfaces,
        port_range,
    })
}

fn interface(external: &str) -> InterfaceAddr {
    InterfaceAddr {
        addr: external.parse().unwrap(),
        external: external.parse().unwrap(),
        transport: Transport::Udp,
    }
}

// A client on `transport` whose connection is served from `external`.
fn identifier_on(external: &str, transport: Transport, port: u16) -> Identifier {
    Identifier {
        source: SocketAddr::from(([127, 0, 0, 1], port)),
        external: external.parse().unwrap(),
        interface: external.parse().unwrap(),
        transport,
    }
}

fn identifier(port: u16) -> Identifier {
    identifier_from([127, 0, 0, 1], port)
}

fn identifier_from(ip: [u8; 4], port: u16) -> Identifier {
    Identifier {
        source: SocketAddr::from((ip, port)),
        external: "127.0.0.1:3478".parse().unwrap(),
        interface: "127.0.0.1:3478".parse().unwrap(),
        transport: Transport::Udp,
    }
}

#[derive(Default, Clone, Copy)]
struct Params {
    transport: Option<u32>,
    family: Option<IpFamily>,
    raw_family: Option<u8>,
    lifetime: Option<u32>,
    // Reuse this transaction ID, as a retransmission does.
    txid: Option<u8>,
    peer: Option<SocketAddr>,
    channel: Option<u16>,
}

struct Reply {
    method: Method,
    error: Option<ErrorType>,
    lifetime: Option<u32>,
    relayed: Option<SocketAddr>,
    nonce: Option<String>,
    raw: Vec<u8>,
}

/// A client on one 5-tuple that logs in through a real 401 challenge.
struct Client<'a, T: ServiceHandler = Handler> {
    service: &'a Service<T>,
    id: Identifier,
    user: &'static str,
    realm: &'static str,
    nonce: String,
    password: Password,
    next_txid: u8,
}

impl<'a, T: ServiceHandler + Clone> Client<'a, T> {
    async fn login(service: &'a Service<T>, id: Identifier) -> Client<'a, T> {
        Self::login_as(service, id, USER).await
    }

    async fn login_as(
        service: &'a Service<T>,
        id: Identifier,
        user: &'static str,
    ) -> Client<'a, T> {
        let mut client = Self {
            password: generate_password(user, PASS, REALM, PasswordAlgorithm::Md5),
            nonce: String::new(),
            next_txid: 0,
            realm: REALM,
            service,
            user,
            id,
        };

        let challenge = client
            .exchange(
                ALLOCATE_REQUEST,
                Params {
                    transport: Some(UDP),
                    ..Default::default()
                },
                false,
            )
            .await;

        assert_eq!(challenge.error, Some(ErrorType::Unauthorized));
        client.nonce = challenge.nonce.expect("401 carries a nonce");
        client
    }

    // Like a real client, retries once with the fresh nonce of a 438.
    async fn send(&mut self, method: Method, params: Params) -> Reply {
        let reply = self.exchange(method, params, true).await;

        if reply.error != Some(ErrorType::StaleNonce) {
            return reply;
        }

        self.nonce = reply.nonce.expect("438 carries a nonce");
        self.exchange(method, params, true).await
    }

    async fn exchange(&mut self, method: Method, params: Params, signed: bool) -> Reply {
        let txid = match params.txid {
            Some(it) => it,
            None => {
                self.next_txid += 1;
                self.next_txid
            }
        };
        let txid = [txid; 12];

        let mut request = BytesMut::new();
        {
            let mut message = MessageEncoder::new(method, &txid, &mut request);

            if let Some(transport) = params.transport {
                message.append::<RawTransport>(transport);
            }

            if let Some(family) = params.family {
                message.append::<RequestedAddressFamily>(family);
            }

            if let Some(family) = params.raw_family {
                message.append::<RawFamily>(family);
            }

            if let Some(channel) = params.channel {
                message.append::<ChannelNumber>(channel);
            }

            if let Some(lifetime) = params.lifetime {
                message.append::<Lifetime>(lifetime);
            }

            if let Some(peer) = params.peer {
                message.append::<XorPeerAddress>(peer);
            }

            if signed {
                message.append::<UserName>(self.user);
                message.append::<Realm>(self.realm);
                message.append::<Nonce>(&self.nonce);
            }

            message.flush(signed.then_some(&self.password)).unwrap();
        }

        let mut response = BytesMut::new();
        self.service
            .make_router(self.id)
            .route(&request, &mut response)
            .await
            .unwrap()
            .expect("the router answers");

        let mut decoder = Decoder::default();
        let message = decoder.decode(&response).unwrap().into_message().unwrap();

        Reply {
            method: message.method(),
            error: message
                .get::<ErrorCode>()
                .map(|it| ErrorType::try_from(it.code).unwrap()),
            lifetime: message.get::<Lifetime>(),
            relayed: message.get::<XorRelayedAddress>(),
            nonce: message.get::<Nonce>().map(str::to_string),
            raw: response.to_vec(),
        }
    }

    async fn allocate(&mut self, lifetime: Option<u32>) -> Reply {
        self.send(
            ALLOCATE_REQUEST,
            Params {
                transport: Some(UDP),
                lifetime,
                ..Default::default()
            },
        )
        .await
    }

    // The Allocate request again with the transaction ID of the previous one.
    async fn retransmit_allocate(&mut self) -> Reply {
        let txid = self.next_txid;

        self.send(
            ALLOCATE_REQUEST,
            Params {
                transport: Some(UDP),
                txid: Some(txid),
                ..Default::default()
            },
        )
        .await
    }

    async fn allocate_with(&mut self, transport: Option<u32>, family: Option<IpFamily>) -> Reply {
        self.send(
            ALLOCATE_REQUEST,
            Params {
                transport,
                family,
                ..Default::default()
            },
        )
        .await
    }

    async fn allocate_raw_family(&mut self, family: u8) -> Reply {
        self.send(
            ALLOCATE_REQUEST,
            Params {
                transport: Some(UDP),
                raw_family: Some(family),
                ..Default::default()
            },
        )
        .await
    }

    async fn create_permission(&mut self, peer: SocketAddr) -> Reply {
        self.send(
            CREATE_PERMISSION_REQUEST,
            Params {
                peer: Some(peer),
                ..Default::default()
            },
        )
        .await
    }

    async fn refresh(&mut self, lifetime: Option<u32>) -> Reply {
        self.send(
            REFRESH_REQUEST,
            Params {
                lifetime,
                ..Default::default()
            },
        )
        .await
    }
}

fn assert_refresh_mismatch(reply: &Reply) {
    assert_eq!(reply.method, REFRESH_ERROR);
    assert_eq!(reply.error, Some(ErrorType::AllocationMismatch));
}

// A client whose allocation is gone must hear 437, not a success that keeps it
// believing the allocation is alive.
#[tokio::test]
async fn refresh_without_allocation_is_437() {
    let service = service(config()).await;
    let mut client = Client::login(&service, identifier(9001)).await;

    assert_refresh_mismatch(&client.refresh(Some(600)).await);
    assert_refresh_mismatch(&client.refresh(None).await);
    assert_refresh_mismatch(&client.refresh(Some(0)).await);
}

#[tokio::test]
async fn refresh_after_delete_is_437() {
    let service = service(config()).await;
    let mut client = Client::login(&service, identifier(9002)).await;

    assert_eq!(client.allocate(None).await.method, ALLOCATE_RESPONSE);

    let deleted = client.refresh(Some(0)).await;
    assert_eq!(deleted.method, REFRESH_RESPONSE);
    assert_eq!(deleted.lifetime, Some(0));

    // The same delete again, as a retransmission would send it.
    assert_refresh_mismatch(&client.refresh(Some(0)).await);
    assert_refresh_mismatch(&client.refresh(Some(600)).await);
}

#[tokio::test]
async fn allocate_lifetime_is_clamped() {
    let service = service(config()).await;

    // (requested, granted): never below the 600 s default, never above 3600 s.
    for (port, requested, granted) in [
        (9010, None, 600),
        (9011, Some(0), 600),
        (9012, Some(30), 600),
        (9013, Some(1800), 1800),
        (9014, Some(3600), 3600),
        (9015, Some(7200), 3600),
        (9016, Some(u32::MAX), 3600),
    ] {
        let id = identifier(port);
        let mut client = Client::login(&service, id).await;

        let reply = client.allocate(requested).await;
        assert_eq!(reply.method, ALLOCATE_RESPONSE, "requested {requested:?}");
        assert_eq!(reply.lifetime, Some(granted), "requested {requested:?}");

        // The stored expiry follows the granted value, not the requested one.
        let lock = service.get_session_manager().get_session(&id);
        let Some(Session::Authenticated { expires, .. }) = lock.get_ref() else {
            panic!("expected an authenticated session");
        };
        let granted = granted as u64;
        assert!(
            (granted..granted + 5).contains(expires),
            "requested {requested:?}: expires={expires}"
        );
    }
}

#[tokio::test]
async fn refresh_lifetime_is_clamped() {
    let service = service(config()).await;

    // (requested, granted); 0 deletes and is covered by the delete test.
    for (port, requested, granted) in [
        (9020, None, 600),
        (9021, Some(1), 600),
        (9022, Some(1800), 1800),
        (9023, Some(3600), 3600),
        (9024, Some(7200), 3600),
        (9025, Some(u32::MAX), 3600),
    ] {
        let id = identifier(port);
        let mut client = Client::login(&service, id).await;
        assert_eq!(client.allocate(None).await.method, ALLOCATE_RESPONSE);

        let reply = client.refresh(requested).await;
        assert_eq!(reply.method, REFRESH_RESPONSE, "requested {requested:?}");
        assert_eq!(reply.lifetime, Some(granted), "requested {requested:?}");

        let lock = service.get_session_manager().get_session(&id);
        let Some(Session::Authenticated { expires, .. }) = lock.get_ref() else {
            panic!("expected an authenticated session");
        };
        let granted = granted as u64;
        assert!(
            (granted..granted + 5).contains(expires),
            "requested {requested:?}: expires={expires}"
        );
    }
}

// A lower `max-lifetime` caps both Allocate and Refresh, though never below the 600 s default.
#[tokio::test]
async fn max_lifetime_caps_the_granted_lifetime() {
    let mut config = config();
    config.server.max_lifetime = 1200;
    let service = service(config).await;

    for (port, requested, granted) in [
        (9030, None, 600),
        (9031, Some(900), 900),
        (9032, Some(1200), 1200),
        (9033, Some(3600), 1200),
        (9034, Some(u32::MAX), 1200),
    ] {
        let mut client = Client::login(&service, identifier(port)).await;

        let reply = client.allocate(requested).await;
        assert_eq!(reply.lifetime, Some(granted), "allocate {requested:?}");

        let reply = client.refresh(requested).await;
        assert_eq!(reply.lifetime, Some(granted), "refresh {requested:?}");
    }
}

#[test]
fn max_lifetime_outside_600_to_3600_is_rejected() {
    for (max_lifetime, valid) in [(599, false), (600, true), (3600, true), (3601, false)] {
        let mut config = config();
        config.server.max_lifetime = max_lifetime;

        assert_eq!(
            config.validate().is_ok(),
            valid,
            "max-lifetime {max_lifetime}"
        );
    }
}

#[test]
fn relay_queue_size_outside_1_to_4096_is_rejected() {
    for (size, valid) in [(0, false), (1, true), (4096, true), (4097, false)] {
        let mut config = config();
        config.server.relay_queue_size = size;

        assert_eq!(config.validate().is_ok(), valid, "relay-queue-size {size}");
    }
}

// A static password that is not in the form RFC 8265 gives (OpaqueString) authenticates with the
// key from its raw bytes, as the browsers compute it, and with the key from the processed form.
#[tokio::test]
async fn password_not_in_normal_form_works_raw_and_processed() {
    // "é" as "e" and a combining accent; a no-break space.
    const DECOMPOSED: &str = "pe\u{301}";
    const NBSP: &str = "a\u{a0}b";

    let mut config = config();
    config
        .auth
        .static_credentials
        .insert("nfd".to_string(), DECOMPOSED.to_string());
    config
        .auth
        .static_credentials
        .insert("nbsp".to_string(), NBSP.to_string());
    let service = service(config).await;

    for (port, user, password, accepted) in [
        (9540, "nfd", DECOMPOSED, true),
        (9541, "nfd", "p\u{e9}", true),
        (9542, "nfd", "pe", false),
        (9543, "nbsp", NBSP, true),
        (9544, "nbsp", "a b", true),
        (9545, "nbsp", "ab", false),
    ] {
        let mut client = Client::login_as(&service, identifier(port), user).await;
        client.password = generate_password(user, password, REALM, PasswordAlgorithm::Md5);

        let reply = client.allocate(None).await;
        assert_eq!(
            reply.method == ALLOCATE_RESPONSE,
            accepted,
            "{user} with {password:?}"
        );
    }
}

// A draining server refuses only new allocations; the running one is renewed as always.
#[tokio::test]
async fn draining_refuses_new_allocations_only() {
    let control = Control::default();
    let service = Service::new(ServiceOptions {
        realm: REALM.to_string(),
        handler: Handler::new(config(), Statistics::default())
            .await
            .unwrap()
            .with_control(&control),
        interfaces: Vec::new(),
        port_range: PortRange::default(),
    });

    let mut running = Client::login(&service, identifier(9520)).await;
    assert_eq!(running.allocate(None).await.method, ALLOCATE_RESPONSE);

    control.drain();

    let mut late = Client::login(&service, identifier(9521)).await;
    let reply = late.allocate(None).await;
    assert_eq!(reply.method, ALLOCATE_ERROR);
    assert_eq!(reply.error, Some(ErrorType::InsufficientCapacity));

    assert_eq!(running.refresh(None).await.method, REFRESH_RESPONSE);
    assert_eq!(running.allocate(None).await.method, ALLOCATE_RESPONSE);
    assert_eq!(service.get_session_manager().allocated(), 1);
}

fn assert_quota_reached(reply: &Reply) {
    assert_eq!(reply.method, ALLOCATE_ERROR);
    assert_eq!(reply.error, Some(ErrorType::AllocationQuotaReached));
}

fn strict() -> Config {
    let mut config = config();
    config.server.strict_allocate_mismatch = true;
    config
}

fn limits(per_user: usize, per_ip: usize) -> Config {
    let mut config = config();
    config.server.max_allocations_per_user = per_user;
    config.server.max_allocations_per_ip = per_ip;
    config
}

#[tokio::test]
async fn per_user_quota_refuses_the_next_allocation() {
    let service = service(limits(2, 0)).await;

    let mut first = Client::login(&service, identifier(9101)).await;
    let mut second = Client::login(&service, identifier(9102)).await;
    let mut third = Client::login(&service, identifier(9103)).await;
    let mut other = Client::login_as(&service, identifier(9104), OTHER).await;

    assert_eq!(first.allocate(None).await.method, ALLOCATE_RESPONSE);
    assert_eq!(second.allocate(None).await.method, ALLOCATE_RESPONSE);
    assert_quota_reached(&third.allocate(None).await);

    // The quota is per user.
    assert_eq!(other.allocate(None).await.method, ALLOCATE_RESPONSE);

    // A released allocation frees a slot.
    assert_eq!(first.refresh(Some(0)).await.method, REFRESH_RESPONSE);
    assert_eq!(third.allocate(None).await.method, ALLOCATE_RESPONSE);
}

#[tokio::test]
async fn per_ip_quota_refuses_the_next_allocation() {
    let service = service(limits(0, 1)).await;

    let mut first = Client::login(&service, identifier_from([127, 0, 0, 1], 9201)).await;
    let mut second = Client::login_as(&service, identifier_from([127, 0, 0, 1], 9202), OTHER).await;
    let mut elsewhere = Client::login(&service, identifier_from([127, 0, 0, 2], 9203)).await;

    assert_eq!(first.allocate(None).await.method, ALLOCATE_RESPONSE);
    assert_quota_reached(&second.allocate(None).await);

    // The quota is per client address.
    assert_eq!(elsewhere.allocate(None).await.method, ALLOCATE_RESPONSE);

    assert_eq!(first.refresh(Some(0)).await.method, REFRESH_RESPONSE);
    assert_eq!(second.allocate(None).await.method, ALLOCATE_RESPONSE);
}

// A client that already holds an allocation is not a new one for the quota.
#[tokio::test]
async fn quota_ignores_an_allocation_already_held() {
    let service = service(limits(1, 1)).await;
    let id = identifier(9301);
    let mut client = Client::login(&service, id).await;

    assert_eq!(client.allocate(None).await.method, ALLOCATE_RESPONSE);

    let manager = service.get_session_manager();
    let port = manager.allocate(&id, None).expect("allocation held");
    assert_eq!(manager.try_allocate(&id, None), Ok(port));
}

#[tokio::test]
async fn allocations_are_unlimited_by_default() {
    let service = service(config()).await;

    for port in 9401..9409 {
        let mut client = Client::login(&service, identifier(port)).await;

        assert_eq!(client.allocate(None).await.method, ALLOCATE_RESPONSE);
    }
}

// A retransmission of the Allocate that made the allocation gets that response again, not a
// second allocation and not an error.
#[tokio::test]
async fn allocate_retransmission_replays_the_response() {
    for (config, port) in [(config(), 9501), (strict(), 9505)] {
        let service = service(config).await;
        let id = identifier(port);
        let mut client = Client::login(&service, id).await;

        let first = client.allocate(None).await;
        assert_eq!(first.method, ALLOCATE_RESPONSE);

        let again = client.retransmit_allocate().await;
        assert_eq!(again.method, ALLOCATE_RESPONSE);
        assert_eq!(again.raw, first.raw);
        assert_eq!(again.relayed, first.relayed);
        assert_eq!(service.get_session_manager().allocated(), 1);
    }
}

// A lost response makes the client send the same request again. The server must answer it with a
// success too, because any error there makes the client give up on the relay.
#[tokio::test]
async fn lost_response_retransmissions_succeed() {
    let service = service_with(
        config(),
        vec![interface("127.0.0.1:3478")],
        PortRange::default(),
    )
    .await;
    let mut a = Client::login(&service, identifier(9801)).await;
    let mut b = Client::login_as(&service, identifier(9802), OTHER).await;

    a.allocate(None).await;
    let b_relayed = b.allocate(None).await.relayed.unwrap();

    let requests = [
        (
            CREATE_PERMISSION_REQUEST,
            CREATE_PERMISSION_RESPONSE,
            Params {
                peer: Some(b_relayed),
                txid: Some(50),
                ..Default::default()
            },
        ),
        (
            CHANNEL_BIND_REQUEST,
            CHANNEL_BIND_RESPONSE,
            Params {
                peer: Some(b_relayed),
                channel: Some(0x4000),
                txid: Some(51),
                ..Default::default()
            },
        ),
        (
            REFRESH_REQUEST,
            REFRESH_RESPONSE,
            Params {
                lifetime: Some(600),
                txid: Some(52),
                ..Default::default()
            },
        ),
    ];

    for (request, response, params) in requests {
        for attempt in 0..3 {
            let reply = a.send(request, params).await;

            assert_eq!(reply.error, None, "{request:?} attempt {attempt}");
            assert_eq!(reply.method, response, "{request:?} attempt {attempt}");
        }
    }
}

// The real handler, recording why requests were refused.
#[derive(Clone)]
struct Recording {
    inner: Handler,
    failures: Arc<Mutex<Vec<AuthFailure>>>,
    errors: Arc<Mutex<Vec<ErrorType>>>,
}

impl ServiceHandler for Recording {
    fn get_password(
        &self,
        id: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> impl Future<Output = Option<Password>> + Send {
        self.inner.get_password(id, username, algorithm)
    }

    fn on_auth_failure(&self, failure: AuthFailure) {
        self.failures.lock().unwrap().push(failure);
    }

    fn on_error_response(&self, error: ErrorType) {
        self.errors.lock().unwrap().push(error);
    }
}

impl Recording {
    // What was recorded since the last call.
    fn take(&self) -> (Vec<AuthFailure>, Vec<ErrorType>) {
        (
            std::mem::take(&mut *self.failures.lock().unwrap()),
            std::mem::take(&mut *self.errors.lock().unwrap()),
        )
    }
}

// The reason behind each refusal is reported, apart from the error code the client sees.
#[tokio::test]
async fn refused_requests_are_reported_by_reason() {
    let recording = Recording {
        inner: Handler::new(config(), Statistics::default()).await.unwrap(),
        failures: Default::default(),
        errors: Default::default(),
    };
    let service = Service::new(ServiceOptions {
        realm: REALM.to_string(),
        handler: recording.clone(),
        interfaces: Vec::new(),
        port_range: PortRange::default(),
    });

    async fn refused(client: &mut Client<'_, Recording>) -> Reply {
        let params = Params {
            transport: Some(UDP),
            ..Default::default()
        };

        client.exchange(ALLOCATE_REQUEST, params, true).await
    }

    // The first request of every client is a plain challenge.
    let mut client = Client::login(&service, identifier(9510)).await;
    assert_eq!(
        recording.take(),
        (
            vec![AuthFailure::NoIntegrity],
            vec![ErrorType::Unauthorized]
        )
    );

    let good = client.password;
    client.password = generate_password(USER, "wrong", REALM, PasswordAlgorithm::Md5);
    refused(&mut client).await;
    client.password = good;
    assert_eq!(
        recording.take(),
        (
            vec![AuthFailure::BadIntegrity],
            vec![ErrorType::Unauthorized]
        )
    );

    client.realm = "elsewhere";
    refused(&mut client).await;
    client.realm = REALM;
    assert_eq!(
        recording.take(),
        (vec![AuthFailure::WrongRealm], vec![ErrorType::Unauthorized])
    );

    let nonce = std::mem::replace(&mut client.nonce, "stale".to_string());
    refused(&mut client).await;
    client.nonce = nonce;
    assert_eq!(
        recording.take(),
        (
            vec![AuthFailure::InvalidNonce],
            vec![ErrorType::Unauthorized]
        )
    );

    let mut nobody = Client::login_as(&service, identifier(9511), "nobody").await;
    recording.take();
    refused(&mut nobody).await;
    assert_eq!(
        recording.take(),
        (
            vec![AuthFailure::UnknownUser],
            vec![ErrorType::Unauthorized]
        )
    );

    // Another username on a 5-tuple that is allocated.
    let mut holder = Client::login(&service, identifier(9512)).await;
    assert_eq!(holder.allocate(None).await.method, ALLOCATE_RESPONSE);
    let mut other = Client::login_as(&service, identifier(9512), OTHER).await;
    recording.take();
    refused(&mut other).await;
    assert_eq!(
        recording.take(),
        (
            vec![AuthFailure::WrongCredentials],
            vec![ErrorType::WrongCredentials]
        )
    );
}

// The real handler, counting how often an allocation is announced.
#[derive(Clone)]
struct Counting {
    inner: Handler,
    announced: Arc<AtomicUsize>,
}

impl ServiceHandler for Counting {
    fn get_password(
        &self,
        id: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> impl Future<Output = Option<Password>> + Send {
        self.inner.get_password(id, username, algorithm)
    }

    fn on_allocated(&self, _: &Identifier, _: &str, _: u16) {
        self.announced.fetch_add(1, Ordering::Relaxed);
    }
}

// Announcing an allocation again would reset its statistics and count it twice, though it is
// destroyed once.
#[tokio::test]
async fn repeated_allocate_is_announced_once() {
    let announced = Arc::new(AtomicUsize::new(0));
    let service = Service::new(ServiceOptions {
        realm: REALM.to_string(),
        handler: Counting {
            inner: Handler::new(config(), Statistics::default()).await.unwrap(),
            announced: announced.clone(),
        },
        interfaces: Vec::new(),
        port_range: PortRange::default(),
    });
    let mut client = Client::login(&service, identifier(9507)).await;

    assert_eq!(client.allocate(None).await.method, ALLOCATE_RESPONSE);
    assert_eq!(client.allocate(None).await.method, ALLOCATE_RESPONSE);
    assert_eq!(announced.load(Ordering::Relaxed), 1);
}

// By default a new Allocate on a held allocation is answered with the allocation as it is, so a
// client restarting on the same 5-tuple is not locked out until the old LIFETIME runs out.
#[tokio::test]
async fn allocate_with_a_new_transaction_id_returns_the_allocation_by_default() {
    let service = service(config()).await;
    let id = identifier(9504);
    let mut client = Client::login(&service, id).await;

    let first = client.allocate(None).await;
    assert_eq!(first.method, ALLOCATE_RESPONSE);

    let second = client.allocate(None).await;
    assert_eq!(second.method, ALLOCATE_RESPONSE);
    assert_eq!(second.relayed, first.relayed);
    assert_eq!(service.get_session_manager().allocated(), 1);
    assert_eq!(client.refresh(None).await.method, REFRESH_RESPONSE);
}

#[tokio::test]
async fn allocate_with_a_new_transaction_id_is_437_when_strict() {
    let service = service(strict()).await;
    let id = identifier(9502);
    let mut client = Client::login(&service, id).await;

    assert_eq!(client.allocate(None).await.method, ALLOCATE_RESPONSE);

    let second = client.allocate(None).await;
    assert_eq!(second.method, ALLOCATE_ERROR);
    assert_eq!(second.error, Some(ErrorType::AllocationMismatch));

    // The allocation is untouched.
    assert_eq!(service.get_session_manager().allocated(), 1);
    assert_eq!(client.refresh(None).await.method, REFRESH_RESPONSE);
}

// Once the allocation is gone, Allocate starts afresh, even with an old transaction ID.
#[tokio::test]
async fn allocate_after_delete_is_fresh() {
    let service = service(strict()).await;
    let id = identifier(9503);
    let mut client = Client::login(&service, id).await;

    assert_eq!(client.allocate(None).await.method, ALLOCATE_RESPONSE);
    assert_eq!(client.refresh(Some(0)).await.method, REFRESH_RESPONSE);

    let fresh = client.allocate(None).await;
    assert_eq!(fresh.method, ALLOCATE_RESPONSE);
    assert_eq!(service.get_session_manager().allocated(), 1);

    // Only the request that made this allocation is replayed now.
    assert_eq!(
        client.allocate(None).await.error,
        Some(ErrorType::AllocationMismatch)
    );
}

// The relay is UDP whatever the client's connection is, so a TURNS-only server must allocate.
#[tokio::test]
async fn udp_relay_is_allocated_over_a_tcp_connection() {
    let service = service(config()).await;

    for (port, transport) in [(9601, Transport::Tcp), (9602, Transport::Udp)] {
        let id = identifier_on("127.0.0.1:3478", transport, port);
        let mut client = Client::login(&service, id).await;

        let reply = client.allocate_with(Some(UDP), None).await;
        assert_eq!(reply.method, ALLOCATE_RESPONSE, "{transport:?}");
        assert_eq!(reply.relayed.map(|it| it.ip()), Some(id.external.ip()));
    }
}

// The three bytes after the protocol number are reserved and ignored on receipt.
#[tokio::test]
async fn requested_transport_ignores_reserved_bytes() {
    let service = service(config()).await;

    for (port, transport, ok) in [(9631, UDP | 0xABCDEF, true), (9632, TCP | 0x000001, false)] {
        let mut client = Client::login(&service, identifier(port)).await;

        let reply = client.allocate_with(Some(transport), None).await;
        assert_eq!(
            reply.method == ALLOCATE_RESPONSE,
            ok,
            "transport {transport:#x}"
        );
        if !ok {
            assert_eq!(reply.error, Some(ErrorType::UnsupportedTransportAddress));
        }
    }
}

#[tokio::test]
async fn requested_transport_other_than_udp_is_442() {
    let service = service(config()).await;

    for (port, transport) in [(9611, TCP), (9612, ICMP), (9613, 0)] {
        let mut client = Client::login(&service, identifier(port)).await;

        let reply = client.allocate_with(Some(transport), None).await;
        assert_eq!(reply.method, ALLOCATE_ERROR, "transport {transport:#x}");
        assert_eq!(
            reply.error,
            Some(ErrorType::UnsupportedTransportAddress),
            "transport {transport:#x}"
        );
    }

    assert_eq!(service.get_session_manager().allocated(), 0);
}

// 442 follows authentication, and a missing REQUESTED-TRANSPORT stays a 400.
#[tokio::test]
async fn requested_transport_is_checked_after_authentication() {
    let service = service(config()).await;
    let mut client = Client::login(&service, identifier(9621)).await;

    let unsigned = client
        .exchange(
            ALLOCATE_REQUEST,
            Params {
                transport: Some(TCP),
                ..Default::default()
            },
            false,
        )
        .await;
    assert_eq!(unsigned.error, Some(ErrorType::Unauthorized));

    let missing = client.allocate_with(None, None).await;
    assert_eq!(missing.error, Some(ErrorType::BadRequest));
}

fn dual_stack() -> Vec<InterfaceAddr> {
    vec![interface("127.0.0.1:3478"), interface("[::1]:3478")]
}

// Without REQUESTED-ADDRESS-FAMILY the relayed address is IPv4, even over an IPv6 connection.
#[tokio::test]
async fn default_relay_family_is_ipv4() {
    let service = service_with(config(), dual_stack(), PortRange::default()).await;

    for (port, external, family, expected) in [
        (9701, "[::1]:3478", None, "127.0.0.1"),
        (9702, "127.0.0.1:3478", None, "127.0.0.1"),
        (9703, "[::1]:3478", Some(IpFamily::V6), "::1"),
        (9704, "127.0.0.1:3478", Some(IpFamily::V6), "::1"),
        (9705, "[::1]:3478", Some(IpFamily::V4), "127.0.0.1"),
    ] {
        let id = identifier_on(external, Transport::Udp, port);
        let mut client = Client::login(&service, id).await;

        let reply = client.allocate_with(Some(UDP), family).await;
        assert_eq!(reply.method, ALLOCATE_RESPONSE, "{external} {family:?}");
        assert_eq!(
            reply.relayed.map(|it| it.ip().to_string()),
            Some(expected.to_string()),
            "{external} {family:?}"
        );
    }
}

// The address a peer permits is the one the sender was told is its relayed address.
#[tokio::test]
async fn relay_between_families_uses_the_advertised_relayed_address() {
    let service = service_with(config(), dual_stack(), PortRange::default()).await;
    let a_id = identifier_on("[::1]:3478", Transport::Udp, 9721);
    let b_id = identifier_on("127.0.0.1:3478", Transport::Udp, 9722);

    let mut a = Client::login(&service, a_id).await;
    let mut b = Client::login_as(&service, b_id, OTHER).await;
    let a_relayed = a.allocate(None).await.relayed.unwrap();
    let b_relayed = b.allocate(None).await.relayed.unwrap();

    // A is on IPv6 and gets an IPv4 relayed address by default.
    assert!(a_relayed.is_ipv4());

    assert_eq!(
        a.create_permission(b_relayed).await.method,
        CREATE_PERMISSION_RESPONSE
    );
    assert_eq!(
        b.create_permission(a_relayed).await.method,
        CREATE_PERMISSION_RESPONSE
    );

    let mut request = BytesMut::new();
    {
        let mut message = MessageEncoder::new(SEND_INDICATION, &[9; 12], &mut request);
        message.append::<XorPeerAddress>(b_relayed);
        message.append::<Data>(b"hello");
        message.flush(None).unwrap();
    }

    let mut response = BytesMut::new();
    let result = service
        .make_router(a_id)
        .route(&request, &mut response)
        .await
        .unwrap()
        .expect("B has permitted A's relayed address");
    assert_eq!(result.relay, Some(b_id));

    let mut decoder = Decoder::default();
    let message = decoder.decode(&response).unwrap().into_message().unwrap();
    assert_eq!(message.get::<XorPeerAddress>(), Some(a_relayed));
}

// A family byte other than IPv4 or IPv6 names a family the server does not support (RFC 6156
// §4.1.1); it must not be read as an absent attribute and answered with an IPv4 relay.
#[tokio::test]
async fn unknown_address_family_is_440() {
    let service = service_with(config(), dual_stack(), PortRange::default()).await;

    for (port, family) in [(9731, 0u8), (9732, 3), (9733, 255)] {
        let id = identifier_on("127.0.0.1:3478", Transport::Udp, port);
        let mut client = Client::login(&service, id).await;

        let reply = client.allocate_raw_family(family).await;
        assert_eq!(reply.method, ALLOCATE_ERROR, "family byte {family}");
        assert_eq!(
            reply.error,
            Some(ErrorType::AddressFamilyNotSupported),
            "family byte {family}"
        );
    }

    assert_eq!(service.get_session_manager().allocated(), 0);
}

// A server with no IPv4 address has nothing to hand out for the IPv4 default, so it falls
// back to its own family; an explicit IPv4 request is still refused with 440.
#[tokio::test]
async fn ipv6_only_server_falls_back_for_the_default_family() {
    let service = service_with(
        config(),
        vec![interface("[::1]:3478")],
        PortRange::default(),
    )
    .await;
    let id = identifier_on("[::1]:3478", Transport::Udp, 9711);

    let mut client = Client::login(&service, id).await;
    let reply = client.allocate_with(Some(UDP), None).await;
    assert_eq!(reply.method, ALLOCATE_RESPONSE);
    assert_eq!(
        reply.relayed.map(|it| it.ip().to_string()),
        Some("::1".to_string())
    );

    let mut explicit =
        Client::login(&service, identifier_on("[::1]:3478", Transport::Udp, 9712)).await;
    let refused = explicit.allocate_with(Some(UDP), Some(IpFamily::V4)).await;
    assert_eq!(refused.error, Some(ErrorType::AddressFamilyNotSupported));
}

// No free relay port is a capacity problem, not a quota one.
#[tokio::test]
async fn port_exhaustion_is_508() {
    let service = service_with(config(), Vec::new(), (50000..50002).into()).await;

    let mut granted = 0;
    let mut last = None;
    for port in 9801..9810 {
        let mut client = Client::login(&service, identifier(port)).await;
        let reply = client.allocate(None).await;

        if reply.method == ALLOCATE_RESPONSE {
            granted += 1;
        } else {
            last = Some(reply);
            break;
        }
    }

    assert!(granted >= 1);
    let last = last.expect("the ports run out");
    assert_eq!(last.error, Some(ErrorType::InsufficientCapacity));
}

// TCP and TLS carry ChannelData of 65535 bytes, which a Data indication cannot wrap: its 16-bit
// length would wrap around and put the receiver's stream out of step.
#[tokio::test]
async fn data_too_big_for_a_data_indication_is_dropped() {
    let service = service(config()).await;
    let manager = service.get_session_manager();
    let (a, b) = (identifier(9801), identifier(9802));

    let mut relays = Vec::new();
    for id in [&a, &b] {
        manager
            .get_password(id, USER, PasswordAlgorithm::Md5)
            .await
            .unwrap();

        relays.push(SocketAddr::new(
            id.external.ip(),
            manager.allocate(id, None).unwrap(),
        ));
    }

    manager.bind_channel(&a, relays[1], 0x4000).unwrap();
    manager.create_permission(&b, &[relays[0]]).unwrap();

    for (size, relayed) in [(1000, true), (65000, true), (65535, false)] {
        let mut packet = BytesMut::new();
        ChannelData::new(0x4000, &vec![7; size]).encode(&mut packet);

        let mut response = BytesMut::new();
        let result = service
            .make_router(a)
            .route(&packet, &mut response)
            .await
            .unwrap();

        assert_eq!(result.is_some(), relayed, "{size} bytes");
        if relayed {
            let length = u16::from_be_bytes([response[2], response[3]]) as usize;
            assert_eq!(response.len(), 20 + length, "{size} bytes");
        }
    }
}
