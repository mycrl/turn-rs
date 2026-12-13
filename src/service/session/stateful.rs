//! Random operations on several sessions, checked after every step against the invariants of the
//! session tables and of delivery between allocations.

use std::{collections::HashSet, net::SocketAddr};

use pollster::block_on;
use proptest::{collection::vec, option, prelude::*};

use super::*;
use crate::codec::crypto::generate_password;

const CLIENTS: usize = 4;
// Fewer ports than clients: allocations run out and ports are handed on to other sessions.
const FIRST_PORT: u16 = 49152;
const PORT_COUNT: u16 = 3;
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
        Some(generate_password(username, "pass", "realm", algorithm))
    }
}

#[derive(Debug, Clone, Copy)]
enum Target {
    // The relayed address of the allocation on this port of the range, held by someone or not.
    Relayed(u16),
    Foreign,
}

impl Target {
    fn addr(self) -> SocketAddr {
        match self {
            Target::Relayed(port) => SocketAddr::new(
                SERVER.parse::<SocketAddr>().unwrap().ip(),
                FIRST_PORT + port,
            ),
            Target::Foreign => "192.0.2.1:49152".parse().unwrap(),
        }
    }
}

#[derive(Debug, Clone)]
enum Op {
    Login(usize),
    Allocate(usize, Option<u32>),
    Permit(usize, Vec<Target>),
    Bind(usize, Target, u16),
    Relay(usize, Target),
    RelayChannel(usize, u16),
    // Some(0) deletes the allocation.
    Refresh(usize, Option<u32>),
    Advance(u64),
}

fn client() -> impl Strategy<Value = usize> {
    0..CLIENTS
}

fn target() -> impl Strategy<Value = Target> {
    prop_oneof![
        (0..PORT_COUNT).prop_map(Target::Relayed),
        Just(Target::Foreign),
    ]
}

fn channel() -> impl Strategy<Value = u16> {
    (0x4000u16..0x4003).boxed()
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => client().prop_map(Op::Login),
        3 => (client(), option::of(600u32..3600)).prop_map(|(c, l)| Op::Allocate(c, l)),
        3 => (client(), vec(target(), 1..3)).prop_map(|(c, t)| Op::Permit(c, t)),
        3 => (client(), target(), channel()).prop_map(|(c, t, n)| Op::Bind(c, t, n)),
        6 => (client(), target()).prop_map(|(c, t)| Op::Relay(c, t)),
        3 => (client(), channel()).prop_map(|(c, n)| Op::RelayChannel(c, n)),
        2 => (
            client(),
            prop_oneof![Just(Some(0)), Just(None), (600u32..3600).prop_map(Some)],
        )
            .prop_map(|(c, l)| Op::Refresh(c, l)),
        2 => prop_oneof![Just(1u64), Just(60), Just(299), Just(301), Just(599), Just(601)]
            .prop_map(Op::Advance),
    ]
}

// The end of a `PortRange` is inclusive.
fn port_range() -> PortRange {
    (FIRST_PORT..FIRST_PORT + PORT_COUNT - 1).into()
}

fn identifier(client: usize) -> Identifier {
    let server: SocketAddr = SERVER.parse().unwrap();

    Identifier {
        source: SocketAddr::new(server.ip(), 6000 + client as u16),
        external: server,
        interface: server,
        transport: Transport::Udp,
    }
}

// What the tables must satisfy whatever was done to them.
fn check_tables(manager: &SessionManager<Handler>) {
    let sessions = manager.sessions.read();
    let mapping = manager.port_mapping_table.read();
    let allocator = manager.port_allocator.lock();

    let mut held = HashSet::new();
    for (id, session) in sessions.iter() {
        if let Session::Authenticated {
            allocated_port: Some(port),
            ..
        } = session
        {
            assert!(
                port_range().contains(*port),
                "port {port} is outside the range"
            );
            assert!(held.insert(*port), "port {port} is held twice");
            assert_eq!(mapping.get(port), Some(id), "the owner of port {port}");
        }
    }

    assert_eq!(mapping.len(), held.len(), "a mapped port nobody holds");
    assert_eq!(
        allocator.len(),
        held.len(),
        "the allocator and the holders disagree"
    );

    // `port_relay_table` and `channel_relay_table` keep the owner a port had when it was named,
    // for the management API, so they may name a session that is gone; delivery never reads them.
}

enum Via {
    Peer(SocketAddr),
    Channel(u16),
}

// Whether the receiver of `relay` is entitled to the data, and whether data that is entitled to
// reach a receiver did. `before` and `after` bracket the call on the clock, which the expiry
// thread may advance meanwhile; the checks only rely on a time inside that bracket.
fn check_delivery(
    manager: &SessionManager<Handler>,
    sender: &Identifier,
    via: Via,
    relay: Option<Relay>,
    before: u64,
    after: u64,
) {
    let sessions = manager.sessions.read();
    let mapping = manager.port_mapping_table.read();

    let Some(Session::Authenticated {
        allocated_port: Some(local_port),
        permissions,
        channels,
        expires: sender_expires,
        ..
    }) = sessions.get(sender)
    else {
        assert!(
            relay.is_none(),
            "delivery from a sender without an allocation"
        );
        return;
    };

    // The peer the sender names, and the time until which the sender may name it.
    let named = match via {
        Via::Peer(peer) => permissions.get(&peer.ip()).map(|until| (peer, *until)),
        Via::Channel(number) => channels.get(&number).map(|(peer, until)| (*peer, *until)),
    };

    let Some(relay) = relay else {
        // Everything on the way is valid beyond the call, so the data had to be delivered.
        let Some((peer, until)) = named else { return };
        let Some(receiver) = mapping.get(&peer.port()) else {
            return;
        };

        if until <= after || *sender_expires <= after || receiver == sender {
            return;
        }

        let Some(Session::Authenticated {
            permissions: receiver_permissions,
            expires: receiver_expires,
            ..
        }) = sessions.get(receiver)
        else {
            return;
        };

        let source = sender.external.ip();
        let permitted = receiver_permissions
            .get(&source)
            .is_some_and(|until| *until > after);

        assert!(
            !(permitted && *receiver_expires > after),
            "data from {sender:?} to {peer} was dropped though both sides permit it"
        );
        return;
    };

    let (peer, until) = named.expect("delivered without a permission or a channel of the sender");
    assert!(
        until > before,
        "delivered on an expired permission or channel of the sender"
    );
    assert_eq!(
        mapping.get(&peer.port()),
        Some(&relay.peer),
        "delivered to a session that does not hold the port"
    );
    assert_ne!(&relay.peer, sender, "delivered to the sender itself");
    assert_eq!(
        relay.source,
        SocketAddr::new(sender.external.ip(), *local_port)
    );

    let Some(Session::Authenticated {
        permissions: receiver_permissions,
        channels: receiver_channels,
        ..
    }) = sessions.get(&relay.peer)
    else {
        panic!("delivered to a session without an allocation");
    };

    // The receiver's permission for the sender, before delivery (RFC 8656 section 11.3).
    assert!(
        receiver_permissions
            .get(&relay.source.ip())
            .is_some_and(|until| *until > before),
        "delivered without a live permission of the receiver"
    );

    if let Some(number) = relay.channel {
        assert!(
            receiver_channels
                .get(&number)
                .is_some_and(|(bound, until)| *bound == relay.source && *until > before),
            "delivered on a channel the receiver has not bound to the sender"
        );
    }
}

fn run(ops: &[Op]) {
    let manager = SessionManager::new(SessionManagerOptions {
        port_range: port_range(),
        handler: Handler,
    });
    let ids = (0..CLIENTS).map(identifier).collect::<Vec<_>>();

    for op in ops {
        match op {
            Op::Login(c) => {
                block_on(manager.get_password(
                    &ids[*c],
                    &format!("user{c}"),
                    PasswordAlgorithm::Md5,
                ));
            }
            Op::Allocate(c, lifetime) => {
                let _ = manager.try_allocate(&ids[*c], *lifetime);
            }
            Op::Permit(c, targets) => {
                let peers = targets.iter().map(|it| it.addr()).collect::<Vec<_>>();
                let _ = manager.create_permission(&ids[*c], &peers);
            }
            Op::Bind(c, target, number) => {
                let _ = manager.bind_channel(&ids[*c], target.addr(), *number);
            }
            Op::Relay(c, target) => {
                let before = manager.timer.get();
                let relay = manager.relay(&ids[*c], target.addr());
                let after = manager.timer.get();

                check_delivery(
                    &manager,
                    &ids[*c],
                    Via::Peer(target.addr()),
                    relay,
                    before,
                    after,
                );
            }
            Op::RelayChannel(c, number) => {
                let before = manager.timer.get();
                let relay = manager.relay_channel(&ids[*c], *number);
                let after = manager.timer.get();

                check_delivery(
                    &manager,
                    &ids[*c],
                    Via::Channel(*number),
                    relay,
                    before,
                    after,
                );
            }
            Op::Refresh(c, lifetime) => {
                let _ = manager.refresh_allocation(&ids[*c], *lifetime);
            }
            Op::Advance(seconds) => manager.advance_clock(*seconds),
        }

        check_tables(&manager);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn session_tables_and_delivery_hold_under_random_operations(ops in vec(op(), 1..80)) {
        run(&ops);
    }
}
