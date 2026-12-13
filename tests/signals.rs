#![cfg(unix)]

mod common;

use std::{
    fs,
    net::SocketAddr,
    process::{ExitStatus, Stdio},
    time::{Duration, Instant},
};

use bytes::BytesMut;
use tokio::{
    net::UdpSocket,
    process::{Child, Command},
    time::{sleep, timeout},
};
use turn_server::prelude::*;

const REALM: &str = "test";
const USER: &str = "user";
const PASS: &str = "pass";

// The server binary with one UDP interface and a static user, as a child process.
struct Server {
    child: Child,
    addr: SocketAddr,
    _dir: common::TempDir,
}

impl Server {
    async fn start(name: &str, port: u16, drain_timeout: Option<u32>) -> Self {
        let dir = common::TempDir::new(name).unwrap();
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        let drain = drain_timeout
            .map(|it| format!("drain-timeout = {it}\n"))
            .unwrap_or_default();

        let config = dir.path().join("config.toml");
        fs::write(
            &config,
            format!(
                "[server]\nrealm = \"{REALM}\"\n{drain}\n[[server.interfaces]]\ntransport = \"udp\"\nlisten = \"{addr}\"\nexternal = \"{addr}\"\n\n[auth.static-credentials]\n{USER} = \"{PASS}\"\n\n[log]\nlevel = \"error\"\n"
            ),
        )
        .unwrap();

        let child = Command::new(env!("CARGO_BIN_EXE_turn-server"))
            .arg("--config")
            .arg(&config)
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let mut server = Self {
            _dir: dir,
            child,
            addr,
        };

        // Until it answers a Binding request.
        timeout(Duration::from_secs(10), async {
            loop {
                if Client::new(addr).await.binding().await {
                    break;
                }
            }
        })
        .await
        .expect("the server starts");

        assert!(server.child.try_wait().unwrap().is_none());
        server
    }

    fn signal(&self, name: &str) {
        let status = std::process::Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().unwrap().to_string())
            .status()
            .unwrap();

        assert!(status.success());
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    async fn exit(&mut self, within: Duration) -> ExitStatus {
        timeout(within, self.child.wait())
            .await
            .expect("the server exits")
            .unwrap()
    }
}

struct Client {
    socket: UdpSocket,
    nonce: String,
    next: u8,
}

impl Client {
    async fn new(server: SocketAddr) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.connect(server).await.unwrap();

        Self {
            nonce: String::new(),
            next: 0,
            socket,
        }
    }

    async fn exchange(
        &self,
        request: &[u8],
    ) -> Option<(Method, Option<ErrorType>, Option<String>)> {
        self.socket.send(request).await.unwrap();

        let mut buffer = vec![0u8; 1500];
        let size = timeout(Duration::from_millis(300), self.socket.recv(&mut buffer))
            .await
            .ok()?
            .ok()?;

        let mut decoder = Decoder::default();
        let message = decoder.decode(&buffer[..size]).ok()?.into_message()?;

        Some((
            message.method(),
            message
                .get::<ErrorCode>()
                .map(|it| ErrorType::try_from(it.code).unwrap()),
            message.get::<Nonce>().map(str::to_string),
        ))
    }

    async fn binding(&self) -> bool {
        let mut request = BytesMut::new();
        let txid = [1; 12];
        MessageEncoder::new(BINDING_REQUEST, &txid, &mut request)
            .flush(None)
            .unwrap();

        self.exchange(&request).await.is_some()
    }

    async fn send(
        &mut self,
        method: Method,
        signed: bool,
        lifetime: Option<u32>,
    ) -> (Method, Option<ErrorType>, Option<String>) {
        self.next += 1;

        let password = generate_password(USER, PASS, REALM, PasswordAlgorithm::Md5);
        let txid = [self.next; 12];
        let mut request = BytesMut::new();
        {
            let mut message = MessageEncoder::new(method, &txid, &mut request);

            if method == ALLOCATE_REQUEST {
                message.append::<RequestedTransport>(RequestedTransport::Udp);
            }

            if let Some(lifetime) = lifetime {
                message.append::<Lifetime>(lifetime);
            }

            if signed {
                message.append::<UserName>(USER);
                message.append::<Realm>(REALM);
                message.append::<Nonce>(&self.nonce);
            }

            message.flush(signed.then_some(&password)).unwrap();
        }

        self.exchange(&request).await.expect("the server answers")
    }

    // Logs in through the 401 challenge.
    async fn login(server: SocketAddr) -> Self {
        let mut client = Self::new(server).await;
        let (_, error, nonce) = client.send(ALLOCATE_REQUEST, false, None).await;

        assert_eq!(error, Some(ErrorType::Unauthorized));
        client.nonce = nonce.unwrap();
        client
    }

    async fn allocate(&mut self) -> (Method, Option<ErrorType>) {
        let (method, error, _) = self.send(ALLOCATE_REQUEST, true, None).await;

        (method, error)
    }

    async fn delete_allocation(&mut self) -> Method {
        self.send(REFRESH_REQUEST, true, Some(0)).await.0
    }
}

// SIGTERM stops new allocations and ends the process once the running ones are gone.
#[tokio::test]
async fn sigterm_waits_for_allocations_then_exits() {
    let mut server = Server::start("drain-wait", 35201, Some(30)).await;

    let mut call = Client::login(server.addr).await;
    assert_eq!(call.allocate().await, (ALLOCATE_RESPONSE, None));

    server.signal("TERM");
    sleep(Duration::from_millis(1500)).await;
    assert!(server.running(), "the server left with an allocation");

    // A new call gets 508, the running one carries on.
    let mut late = Client::login(server.addr).await;
    assert_eq!(
        late.allocate().await,
        (ALLOCATE_ERROR, Some(ErrorType::InsufficientCapacity))
    );
    assert_eq!(call.allocate().await, (ALLOCATE_RESPONSE, None));

    assert_eq!(call.delete_allocation().await, REFRESH_RESPONSE);
    assert!(server.exit(Duration::from_secs(5)).await.success());
}

// Without a drain timeout the server leaves at once, as it always did on SIGTERM.
#[tokio::test]
async fn sigterm_exits_at_once_by_default() {
    let mut server = Server::start("drain-default", 35202, None).await;

    let mut call = Client::login(server.addr).await;
    assert_eq!(call.allocate().await, (ALLOCATE_RESPONSE, None));

    server.signal("TERM");
    assert!(server.exit(Duration::from_secs(3)).await.success());
}

#[tokio::test]
async fn drain_ends_at_the_timeout() {
    let mut server = Server::start("drain-timeout", 35203, Some(2)).await;

    let mut call = Client::login(server.addr).await;
    assert_eq!(call.allocate().await, (ALLOCATE_RESPONSE, None));

    let signalled = Instant::now();
    server.signal("TERM");
    assert!(server.exit(Duration::from_secs(6)).await.success());
    assert!(signalled.elapsed() >= Duration::from_secs(1));
}

// A second signal gives up on waiting.
#[tokio::test]
async fn a_second_signal_leaves_at_once() {
    let mut server = Server::start("drain-twice", 35204, Some(60)).await;

    let mut call = Client::login(server.addr).await;
    assert_eq!(call.allocate().await, (ALLOCATE_RESPONSE, None));

    server.signal("TERM");
    sleep(Duration::from_millis(500)).await;
    assert!(server.running());

    server.signal("TERM");
    server.exit(Duration::from_secs(3)).await;
}
