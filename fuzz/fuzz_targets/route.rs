#![no_main]

use std::sync::LazyLock;

use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use turn_server::{config::Config, handler::Handler, prelude::*, statistics::Statistics};

const REALM: &str = "fuzz";
const USER: &str = "user";
const PASS: &str = "pass";

// Binding, Allocate, Refresh, CreatePermission, ChannelBind and Send.
const METHODS: [u16; 6] = [0x0001, 0x0003, 0x0004, 0x0008, 0x0009, 0x0016];

struct Env {
    service: Service<Handler>,
    // A client that is authenticated and holds an allocation, and one that never authenticated.
    clients: [Identifier; 2],
}

fn identifier(port: u16) -> Identifier {
    let server = ([127, 0, 0, 1], 3478).into();

    Identifier {
        source: ([127, 0, 0, 1], port).into(),
        external: server,
        interface: server,
        transport: Transport::Udp,
    }
}

static ENV: LazyLock<Env> = LazyLock::new(|| {
    let mut config = Config::default();
    config.server.realm = REALM.to_string();
    config
        .auth
        .static_credentials
        .insert(USER.to_string(), PASS.to_string());

    let server = ([127, 0, 0, 1], 3478).into();
    let service = Service::new(ServiceOptions {
        realm: REALM.to_string(),
        port_range: PortRange::default(),
        interfaces: vec![InterfaceAddr {
            addr: server,
            external: server,
            transport: Transport::Udp,
        }],
        handler: pollster::block_on(Handler::new(config, Statistics::default())).unwrap(),
    });

    let clients = [identifier(40000), identifier(40001)];
    let manager = service.get_session_manager();

    pollster::block_on(manager.get_password(&clients[0], USER, PasswordAlgorithm::Md5)).unwrap();
    manager.try_allocate(&clients[0], None).unwrap();

    Env { service, clients }
});

fn attribute(bytes: &mut Vec<u8>, kind: u16, value: &[u8]) {
    bytes.extend_from_slice(&kind.to_be_bytes());
    bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
    bytes.extend_from_slice(value);
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}

// A request carrying the fuzzer's bytes as its first attributes, then the credentials and a
// valid MESSAGE-INTEGRITY, so it gets past authentication into the method handlers.
fn signed_request(env: &Env, client: &Identifier, method: u16, attributes: &[u8]) -> Vec<u8> {
    let nonce = env
        .service
        .get_session_manager()
        .get_session_or_default(client)
        .get_ref()
        .map(|it| it.nonce().to_string())
        .unwrap_or_default();

    let mut body = attributes.to_vec();
    body.resize(body.len().next_multiple_of(4), 0);
    attribute(&mut body, 0x0006, USER.as_bytes());
    attribute(&mut body, 0x0014, REALM.as_bytes());
    attribute(&mut body, 0x0015, nonce.as_bytes());

    let mut header = Vec::new();
    header.extend_from_slice(&method.to_be_bytes());
    header.extend_from_slice(&((body.len() + 24) as u16).to_be_bytes());
    header.extend_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
    header.extend_from_slice(&[7; 12]);

    let key = generate_password(USER, PASS, REALM, PasswordAlgorithm::Md5);
    let mac = hmac_sha1(&key, &[&header, &body]);

    let mut request = header;
    request.extend_from_slice(&body);
    request.extend_from_slice(&[0x00, 0x08, 0x00, 0x14]);
    request.extend_from_slice(&mac);
    request
}

// Packets from an authenticated and an unauthenticated client, raw or signed, through the
// router: nothing may panic, and the state it leaves must still serve the next packet.
fuzz_target!(|data: &[u8]| {
    let [selector, flags, rest @ ..] = data else {
        return;
    };

    let env = &*ENV;
    let client = env.clients[(*flags & 1) as usize];

    let packet = if *flags & 2 == 0 {
        data[1..].to_vec()
    } else {
        let method = METHODS[*selector as usize % METHODS.len()];

        signed_request(env, &client, method, rest)
    };

    let mut response = BytesMut::new();
    let _ = pollster::block_on(env.service.make_router(client).route(&packet, &mut response));
});
