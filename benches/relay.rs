use std::{hint::black_box, net::SocketAddr, sync::Arc};

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use pollster::block_on;
use turn_server::{
    codec::{crypto::generate_password, message::attributes::PasswordAlgorithm},
    prelude::*,
    server::bench::{Buffer, Switch},
    service::session::{Identifier, SessionManager, SessionManagerOptions},
};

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

fn identifier(port: u16) -> Identifier {
    let server = "127.0.0.1:3478".parse().unwrap();

    Identifier {
        source: SocketAddr::from(([127, 0, 0, 1], port)),
        external: server,
        interface: server,
        transport: Transport::Udp,
    }
}

fn manager() -> (Arc<SessionManager<Handler>>, Identifier) {
    let manager = SessionManager::new(SessionManagerOptions {
        port_range: (49152..65535).into(),
        handler: Handler,
    });
    let first = identifier(6000);
    let second = identifier(6001);

    for id in [&first, &second] {
        block_on(manager.get_password(id, "user", PasswordAlgorithm::Md5)).unwrap();
        manager.allocate(id, None).unwrap();
    }

    let first_port = match manager.get_session(&first).get_ref().unwrap() {
        turn_server::service::session::Session::Authenticated {
            allocated_port: Some(port),
            ..
        } => *port,
        _ => unreachable!(),
    };
    let second_port = match manager.get_session(&second).get_ref().unwrap() {
        turn_server::service::session::Session::Authenticated {
            allocated_port: Some(port),
            ..
        } => *port,
        _ => unreachable!(),
    };
    let server = first.interface.ip();

    manager
        .bind_channel(&first, SocketAddr::new(server, second_port), 0x4000)
        .unwrap();
    manager
        .bind_channel(&second, SocketAddr::new(server, first_port), 0x4000)
        .unwrap();

    (manager, first)
}

fn relay(c: &mut Criterion) {
    let (manager, first) = manager();
    let mut group = c.benchmark_group("relay");
    group.throughput(Throughput::Elements(1));
    group.bench_function("channel_lookup", |bencher| {
        bencher.iter(|| {
            black_box(manager.relay_channel(&first, 0x4000).unwrap());
        })
    });
    group.finish();
}

fn switch(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let mut group = c.benchmark_group("switch");
    let id = identifier(7000);

    for size in [1_200, 16_384] {
        let switch = Switch::default();
        let mut receiver = switch.get_receiver(id);
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(format!("roundtrip_{size}"), |bencher| {
            bencher.iter_batched(
                || {
                    let mut buffer = Buffer::new();
                    buffer.resize(size, 0);
                    buffer
                },
                |buffer| {
                    switch.send(&id, buffer);
                    black_box(runtime.block_on(receiver.recv()).unwrap());
                },
                BatchSize::SmallInput,
            )
        });
    }

    group.finish();
}

criterion_group!(benches, relay, switch);
criterion_main!(benches);
