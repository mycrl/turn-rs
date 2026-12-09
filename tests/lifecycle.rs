use std::{collections::HashMap, net::SocketAddr};

use bytes::BytesMut;
use turn_server::{
    config::{Auth, Config, Server},
    handler::Handler,
    prelude::*,
    statistics::Statistics,
};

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
    Service::new(ServiceOptions {
        port_range: PortRange::default(),
        realm: REALM.to_string(),
        interfaces: Vec::new(),
        handler: Handler::new(config, Statistics::default()).await.unwrap(),
    })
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
    transport: Option<RequestedTransport>,
    lifetime: Option<u32>,
}

struct Reply {
    method: Method,
    error: Option<ErrorType>,
    lifetime: Option<u32>,
    nonce: Option<String>,
}

/// A client on one 5-tuple that logs in through a real 401 challenge.
struct Client<'a> {
    service: &'a Service<Handler>,
    id: Identifier,
    user: &'static str,
    nonce: String,
    password: Password,
    next_txid: u8,
}

impl<'a> Client<'a> {
    async fn login(service: &'a Service<Handler>, id: Identifier) -> Client<'a> {
        Self::login_as(service, id, USER).await
    }

    async fn login_as(
        service: &'a Service<Handler>,
        id: Identifier,
        user: &'static str,
    ) -> Client<'a> {
        let mut client = Self {
            password: generate_password(user, PASS, REALM, PasswordAlgorithm::Md5),
            nonce: String::new(),
            next_txid: 0,
            service,
            user,
            id,
        };

        let challenge = client
            .exchange(
                ALLOCATE_REQUEST,
                Params {
                    transport: Some(RequestedTransport::Udp),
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
        self.next_txid += 1;
        let txid = [self.next_txid; 12];

        let mut request = BytesMut::new();
        {
            let mut message = MessageEncoder::new(method, &txid, &mut request);

            if let Some(transport) = params.transport {
                message.append::<RequestedTransport>(transport);
            }

            if let Some(lifetime) = params.lifetime {
                message.append::<Lifetime>(lifetime);
            }

            if signed {
                message.append::<UserName>(self.user);
                message.append::<Realm>(REALM);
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
            nonce: message.get::<Nonce>().map(str::to_string),
        }
    }

    async fn allocate(&mut self, lifetime: Option<u32>) -> Reply {
        self.send(
            ALLOCATE_REQUEST,
            Params {
                transport: Some(RequestedTransport::Udp),
                lifetime,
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

fn assert_quota_reached(reply: &Reply) {
    assert_eq!(reply.method, ALLOCATE_ERROR);
    assert_eq!(reply.error, Some(ErrorType::AllocationQuotaReached));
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
