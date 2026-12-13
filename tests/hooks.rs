#![cfg(feature = "api")]

use std::{
    net::{SocketAddr, TcpListener},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use sdk::{
    Credential, TurnHooksServer,
    protos::{Identifier, PasswordAlgorithm},
};
use tokio::time::sleep;
use tonic::{Status, transport::Server};
use turn_server::{config::Config, handler::Handler, prelude::*, statistics::Statistics};

// A hooks backend that counts the lookups it is asked for.
struct Backend {
    lookups: Arc<AtomicUsize>,
}

#[tonic::async_trait]
impl TurnHooksServer for Backend {
    async fn get_password(
        &self,
        _: Identifier,
        realm: &str,
        username: &str,
        _: PasswordAlgorithm,
    ) -> Result<Credential, Status> {
        self.lookups.fetch_add(1, Ordering::Relaxed);

        match username {
            "alice" => Ok(Credential {
                password: "secret".to_string(),
                realm: realm.to_string(),
            }),
            _ => Err(Status::not_found("no such user")),
        }
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

// Starts a backend on `port`, returning how many lookups it is asked for.
async fn start_backend(port: u16) -> Arc<AtomicUsize> {
    let lookups = Arc::new(AtomicUsize::new(0));
    let backend = Backend {
        lookups: lookups.clone(),
    };

    tokio::spawn(async move {
        let mut server = Server::builder();

        backend
            .start_with_server(&mut server, SocketAddr::from(([127, 0, 0, 1], port)))
            .await
    });

    // Let the backend listen.
    sleep(Duration::from_millis(300)).await;

    lookups
}

// Starts a backend and a handler asking it, with the guard settings in the config.
async fn start(unknown_user_ttl: u32, max_lookups_per_ip: u32) -> (Handler, Arc<AtomicUsize>) {
    let port = free_port();
    let lookups = start_backend(port).await;

    (
        handler(port, unknown_user_ttl, max_lookups_per_ip).await,
        lookups,
    )
}

async fn handler(port: u16, unknown_user_ttl: u32, max_lookups_per_ip: u32) -> Handler {
    let config: Config = toml::from_str(&format!(
        r#"
        [server]
        realm = "test"

        [auth]
        enable-hooks-auth = true

        [hooks]
        endpoint = "http://127.0.0.1:{port}"
        unknown-user-ttl = {unknown_user_ttl}
        max-lookups-per-ip = {max_lookups_per_ip}
        "#
    ))
    .unwrap();

    Handler::new(config, Statistics::default()).await.unwrap()
}

fn identifier(ip: [u8; 4]) -> turn_server::service::session::Identifier {
    turn_server::service::session::Identifier {
        source: SocketAddr::from((ip, 40000)),
        external: "127.0.0.1:3478".parse().unwrap(),
        interface: "127.0.0.1:3478".parse().unwrap(),
        transport: Transport::Udp,
    }
}

async fn password(handler: &Handler, ip: [u8; 4], username: &str) -> bool {
    handler
        .get_password(
            &identifier(ip),
            username,
            turn_server::prelude::PasswordAlgorithm::Md5,
        )
        .await
        .is_some()
}

// A refused username is remembered; a user the backend knows is asked about every time.
#[tokio::test]
async fn refused_usernames_are_not_asked_about_again() {
    let (handler, lookups) = start(30, 0).await;
    let asked = || lookups.load(Ordering::Relaxed);

    assert!(!password(&handler, [10, 0, 0, 1], "ghost").await);
    assert!(!password(&handler, [10, 0, 0, 2], "ghost").await);
    assert_eq!(asked(), 1);

    assert!(password(&handler, [10, 0, 0, 1], "alice").await);
    assert!(password(&handler, [10, 0, 0, 1], "alice").await);
    assert_eq!(asked(), 3);
}

// No answer from the backend says nothing about the user, so it is asked again.
#[tokio::test]
async fn an_outage_is_not_remembered() {
    let port = free_port();
    let handler = handler(port, 30, 0).await;

    assert!(!password(&handler, [10, 0, 0, 1], "ghost").await);

    let lookups = start_backend(port).await;
    assert!(!password(&handler, [10, 0, 0, 1], "ghost").await);
    assert_eq!(lookups.load(Ordering::Relaxed), 1);

    assert!(!password(&handler, [10, 0, 0, 1], "ghost").await);
    assert_eq!(lookups.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn everything_is_asked_by_default() {
    let (handler, lookups) = start(0, 0).await;

    for _ in 0..5 {
        assert!(!password(&handler, [10, 0, 0, 1], "ghost").await);
    }

    assert_eq!(lookups.load(Ordering::Relaxed), 5);
}

// One address cannot send more than its lookups per second to the backend, whoever it asks
// about; another address is not held back by it.
#[tokio::test]
async fn lookups_per_address_are_limited() {
    let (handler, lookups) = start(0, 3).await;

    for _ in 0..20 {
        password(&handler, [10, 0, 0, 1], "alice").await;
    }

    // A stall of a second in this loop would start a new window, hence the slack.
    let asked = lookups.load(Ordering::Relaxed);
    assert!((3..20).contains(&asked), "asked {asked} times");

    assert!(password(&handler, [10, 0, 0, 2], "alice").await);
}
