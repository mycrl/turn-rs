#![cfg(all(unix, feature = "prometheus", feature = "ssl"))]

mod common;

use std::{
    fs,
    net::SocketAddr,
    path::Path,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::BytesMut;
use rcgen::{CertificateParams, KeyPair, date_time_ymd};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpStream, UdpSocket},
    process::{Child, Command},
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        ClientConfig, RootCertStore,
        pki_types::{CertificateDer, ServerName},
    },
};
use turn_server::prelude::*;

const REALM: &str = "test";
const USER: &str = "user";
const PASS: &str = "pass";

// Writes a self-signed certificate that expires on the given day; returns its DER.
fn write_cert(dir: &Path, year: i32, month: u8, day: u8) -> CertificateDer<'static> {
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params.not_after = date_time_ymd(year, month, day);

    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();

    fs::write(dir.join("server.key"), key.serialize_pem()).unwrap();
    fs::write(dir.join("server.pem"), cert.pem()).unwrap();

    cert.der().clone()
}

fn unix(year: i32, month: u8, day: u8) -> f64 {
    date_time_ymd(year, month, day).unix_timestamp() as f64
}

// The server binary with a UDP interface, a TLS interface, a static user and the exporter.
struct Server {
    child: Child,
    dir: common::TempDir,
    udp: SocketAddr,
    tls: SocketAddr,
    metrics: SocketAddr,
    cert: CertificateDer<'static>,
    // The lines the server prints, when it was started with its stdout piped.
    lines: mpsc::UnboundedReceiver<String>,
}

impl Server {
    // Three consecutive ports from `port`: UDP, TLS, exporter.
    async fn start(name: &str, port: u16) -> Self {
        Self::start_with(name, port, "level = \"error\"", Stdio::null()).await
    }

    // `start` with the body of the `[log]` section and the stdout of the server process.
    async fn start_with(name: &str, port: u16, log: &str, stdout: Stdio) -> Self {
        let dir = common::TempDir::new(name).unwrap();
        let (udp, tls, metrics): (SocketAddr, SocketAddr, SocketAddr) = (
            ([127, 0, 0, 1], port).into(),
            ([127, 0, 0, 1], port + 1).into(),
            ([127, 0, 0, 1], port + 2).into(),
        );

        let cert = write_cert(dir.path(), 2031, 6, 15);
        let (key, chain) = (dir.path().join("server.key"), dir.path().join("server.pem"));
        let config = dir.path().join("config.toml");

        fs::write(
            &config,
            format!(
                "[server]\nrealm = \"{REALM}\"\nmax-allocations-per-user = 1\n\n\
                 [[server.interfaces]]\ntransport = \"udp\"\nlisten = \"{udp}\"\nexternal = \"{udp}\"\nidle-timeout = 2\n\n\
                 [[server.interfaces]]\ntransport = \"tcp\"\nlisten = \"{tls}\"\nexternal = \"{tls}\"\n\n\
                 [server.interfaces.ssl]\nprivate-key = {key:?}\ncertificate-chain = {chain:?}\n\n\
                 [auth.static-credentials]\n{USER} = \"{PASS}\"\n\n\
                 [prometheus]\nlisten = \"{metrics}\"\n\n\
                 [log]\n{log}\n"
            ),
        )
        .unwrap();

        let mut child = Command::new(env!("CARGO_BIN_EXE_turn-server"))
            .arg("--config")
            .arg(&config)
            .stdout(stdout)
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let (sender, lines) = mpsc::unbounded_channel();

        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout).lines();

                while let Ok(Some(line)) = reader.next_line().await {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            });
        }

        let server = Self {
            child,
            dir,
            udp,
            tls,
            metrics,
            cert,
            lines,
        };

        timeout(Duration::from_secs(10), async {
            loop {
                if !server.scrape().await.is_empty() {
                    break;
                }

                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the exporter starts");

        server
    }

    async fn scrape(&self) -> String {
        let Ok(mut stream) = TcpStream::connect(self.metrics).await else {
            return String::new();
        };

        let mut body = String::new();
        let _ = stream
            .write_all(b"GET /metrics HTTP/1.0\r\nHost: localhost\r\n\r\n")
            .await;
        let _ = stream.read_to_string(&mut body).await;
        body
    }

    // The value of the sample whose name and labels match.
    async fn sample(&self, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        sample(&self.scrape().await, name, labels)
    }

    // Waits for a sample to reach a value; returns what it last read.
    async fn wait_for(&self, name: &str, labels: &[(&str, &str)], value: f64) -> Option<f64> {
        let until = Instant::now() + Duration::from_secs(5);

        loop {
            let current = self.sample(name, labels).await;

            if current == Some(value) || Instant::now() > until {
                return current;
            }

            sleep(Duration::from_millis(50)).await;
        }
    }

    // The next `stats` line the server logs that `until` accepts; earlier ones are skipped.
    async fn stats_line(&mut self, until: impl Fn(&str) -> bool) -> String {
        timeout(Duration::from_secs(10), async {
            loop {
                let line = self.lines.recv().await.expect("the server is running");

                if line.contains(" - stats ") && until(&line) {
                    return line;
                }
            }
        })
        .await
        .expect("the server logs the stats line")
    }

    fn sighup(&self) {
        let status = std::process::Command::new("kill")
            .arg("-HUP")
            .arg(self.child.id().unwrap().to_string())
            .status()
            .unwrap();

        assert!(status.success());
    }
}

fn sample(body: &str, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
    body.lines()
        .filter(|line| {
            line.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('{') || rest.starts_with(' '))
        })
        .find(|line| {
            labels
                .iter()
                .all(|(key, value)| line.contains(&format!("{key}=\"{value}\"")))
        })?
        .rsplit(' ')
        .next()?
        .parse()
        .ok()
}

// A client of the UDP interface: logs in through the 401 challenge, allocates, deletes.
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

    async fn send(
        &mut self,
        method: Method,
        signed: bool,
        lifetime: Option<u32>,
    ) -> (Option<ErrorType>, Option<String>) {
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

        self.socket.send(&request).await.unwrap();

        let mut buffer = vec![0u8; 1500];
        let size = timeout(Duration::from_secs(2), self.socket.recv(&mut buffer))
            .await
            .expect("the server answers")
            .unwrap();

        let mut decoder = Decoder::default();
        let message = decoder
            .decode(&buffer[..size])
            .unwrap()
            .into_message()
            .unwrap();

        (
            message
                .get::<ErrorCode>()
                .map(|it| ErrorType::try_from(it.code).unwrap()),
            message.get::<Nonce>().map(str::to_string),
        )
    }

    async fn allocate(&mut self) {
        let (error, nonce) = self.send(ALLOCATE_REQUEST, false, None).await;
        assert_eq!(error, Some(ErrorType::Unauthorized));
        self.nonce = nonce.unwrap();

        let (error, _) = self.send(ALLOCATE_REQUEST, true, None).await;
        assert_eq!(error, None);
    }

    async fn delete(&mut self) {
        let (error, _) = self.send(REFRESH_REQUEST, true, Some(0)).await;
        assert_eq!(error, None);
    }
}

// Waits for the expiry gauge of the TLS interface to read `value`; returns what it last read.
async fn expiry(server: &Server, value: f64) -> Option<f64> {
    server
        .wait_for(
            "tls_certificate_not_after_seconds",
            &[("interface", &server.tls.to_string())],
            value,
        )
        .await
}

async fn tls_handshake(addr: SocketAddr, cert: &CertificateDer<'static>) {
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).unwrap();

    let connector = TlsConnector::from(Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ));

    connector
        .connect(
            ServerName::try_from("localhost").unwrap(),
            TcpStream::connect(addr).await.unwrap(),
        )
        .await
        .unwrap();
}

// Every series a dashboard or an alert reads exists before the first event, at 0, and an
// allocation moves the gauges of its own interface only.
#[tokio::test]
async fn metrics_start_at_zero_and_follow_an_allocation() {
    let server = Server::start("metrics-allocation", 36101).await;
    let body = server.scrape().await;
    let (udp, tls) = (server.udp.to_string(), server.tls.to_string());

    assert_eq!(sample(&body, "allocated", &[]), Some(0.0));
    for (transport, interface) in [("udp", &udp), ("tcp", &tls)] {
        assert_eq!(
            sample(
                &body,
                "active_allocations",
                &[("transport", transport), ("interface", interface)]
            ),
            Some(0.0),
            "{transport} {interface}"
        );
    }

    for reason in [
        "udp-unauthenticated-limit",
        "udp-source-queue-full",
        "udp-oversized",
        "switch-queue-full",
        "switch-bytes-full",
        "switch-no-receiver",
    ] {
        assert_eq!(
            sample(&body, "dropped_packets", &[("reason", reason)]),
            Some(0.0),
            "{reason}"
        );
    }

    for result in ["ok", "failed", "timeout"] {
        assert_eq!(
            sample(&body, "tls_handshakes", &[("result", result)]),
            Some(0.0)
        );
    }

    for result in ["ok", "error"] {
        assert_eq!(
            sample(&body, "tls_certificate_reloads", &[("result", result)]),
            Some(0.0)
        );
    }

    assert_eq!(
        sample(
            &body,
            "tls_certificate_not_after_seconds",
            &[("interface", &tls)]
        ),
        Some(unix(2031, 6, 15))
    );

    let mut client = Client::new(server.udp).await;
    client.allocate().await;

    assert_eq!(
        server
            .wait_for(
                "active_allocations",
                &[("transport", "udp"), ("interface", &udp)],
                1.0
            )
            .await,
        Some(1.0)
    );
    assert_eq!(
        server
            .sample(
                "active_allocations",
                &[("transport", "tcp"), ("interface", &tls)]
            )
            .await,
        Some(0.0)
    );
    assert_eq!(server.sample("allocated", &[]).await, Some(1.0));

    // The gauge never goes below what is allocated, whatever sessions end.
    client.delete().await;

    assert_eq!(
        server
            .wait_for(
                "active_allocations",
                &[("transport", "udp"), ("interface", &udp)],
                0.0
            )
            .await,
        Some(0.0)
    );
    assert_eq!(server.sample("allocated", &[]).await, Some(0.0));
}

// SIGHUP puts the expiry of the new certificate in the gauge; one that fails to load is
// counted and leaves the gauge, like the certificate, as it was.
#[tokio::test]
async fn sighup_updates_the_expiry_and_counts_a_failed_reload() {
    let server = Server::start("metrics-reload", 36111).await;
    let interface = server.tls.to_string();

    assert_eq!(
        expiry(&server, unix(2031, 6, 15)).await,
        Some(unix(2031, 6, 15))
    );

    write_cert(server.dir.path(), 2032, 1, 2);
    server.sighup();

    assert_eq!(
        expiry(&server, unix(2032, 1, 2)).await,
        Some(unix(2032, 1, 2))
    );
    assert_eq!(
        server
            .wait_for("tls_certificate_reloads", &[("result", "ok")], 1.0)
            .await,
        Some(1.0)
    );

    fs::write(server.dir.path().join("server.pem"), "not a certificate").unwrap();
    server.sighup();

    assert_eq!(
        server
            .wait_for("tls_certificate_reloads", &[("result", "error")], 1.0)
            .await,
        Some(1.0)
    );
    assert_eq!(
        server
            .sample(
                "tls_certificate_not_after_seconds",
                &[("interface", &interface)]
            )
            .await,
        Some(unix(2032, 1, 2))
    );
}

#[tokio::test]
async fn tls_handshakes_are_counted_by_result() {
    let server = Server::start("metrics-handshake", 36121).await;

    tls_handshake(server.tls, &server.cert).await;
    assert_eq!(
        server
            .wait_for("tls_handshakes", &[("result", "ok")], 1.0)
            .await,
        Some(1.0)
    );

    // A client that speaks something else than TLS.
    let mut stream = TcpStream::connect(server.tls).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    assert_eq!(
        server
            .wait_for("tls_handshakes", &[("result", "failed")], 1.0)
            .await,
        Some(1.0)
    );
    assert_eq!(
        server.sample("tls_handshakes", &[("result", "ok")]).await,
        Some(1.0)
    );
}

// A client the quota refuses stays authenticated without an allocation and is reaped when idle.
// Ending that session must not take away the gauge of the allocation that exists.
#[tokio::test]
async fn a_refused_allocation_does_not_lower_the_gauges() {
    let server = Server::start("metrics-refused", 36131).await;
    let udp = server.udp.to_string();
    let labels = [("transport", "udp"), ("interface", udp.as_str())];

    let mut first = Client::new(server.udp).await;
    first.allocate().await;
    assert_eq!(
        server.wait_for("active_allocations", &labels, 1.0).await,
        Some(1.0)
    );

    let mut second = Client::new(server.udp).await;
    let (_, nonce) = second.send(ALLOCATE_REQUEST, false, None).await;
    second.nonce = nonce.unwrap();
    let (error, _) = second.send(ALLOCATE_REQUEST, true, None).await;
    assert_eq!(error, Some(ErrorType::AllocationQuotaReached));

    // The idle limit is 2 s; wait past it.
    sleep(Duration::from_secs(5)).await;

    assert_eq!(server.sample("allocated", &[]).await, Some(1.0));
    assert_eq!(
        server.sample("active_allocations", &labels).await,
        Some(1.0)
    );
}

// The exporter is optional: a port that is taken must not take the TURN server down with it.
#[tokio::test]
async fn an_exporter_that_cannot_bind_leaves_the_server_running() {
    let dir = common::TempDir::new("metrics-busy").unwrap();
    let udp: SocketAddr = ([127, 0, 0, 1], 36160).into();
    let taken = std::net::TcpListener::bind("127.0.0.1:36161").unwrap();
    let config = dir.path().join("config.toml");

    fs::write(
        &config,
        format!(
            "[server]\nrealm = \"{REALM}\"\n\n\
             [[server.interfaces]]\ntransport = \"udp\"\nlisten = \"{udp}\"\nexternal = \"{udp}\"\n\n\
             [auth.static-credentials]\n{USER} = \"{PASS}\"\n\n\
             [prometheus]\nlisten = \"{}\"\n\n\
             [log]\nlevel = \"error\"\n",
            taken.local_addr().unwrap()
        ),
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_turn-server"))
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // A Binding request, which the server answers as soon as it listens.
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let request = [
        0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
    ];
    let mut buffer = [0u8; 1500];
    let until = Instant::now() + Duration::from_secs(10);
    let mut answered = false;

    while !answered && Instant::now() < until {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("the server exited: {status}");
        }

        let _ = socket.send_to(&request, udp).await;
        answered = matches!(
            timeout(Duration::from_millis(200), socket.recv_from(&mut buffer)).await,
            Ok(Ok(_))
        );
    }

    assert!(answered, "the server never answered");

    let mut client = Client::new(udp).await;
    client.allocate().await;

    assert!(child.try_wait().unwrap().is_none());
}

// Seconds from now to the day the test certificates expire, in whole days.
fn days_to_expiry() -> f64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();

    ((unix(2031, 6, 15) - now) / 86400.0).floor()
}

#[tokio::test]
async fn stats_lines_show_gauges_and_the_change_of_counters() {
    let mut server = Server::start_with(
        "metrics-stats",
        36151,
        "level = \"info\"\nstats-interval = 1",
        Stdio::piped(),
    )
    .await;

    let mut first = Client::new(server.udp).await;
    first.allocate().await;

    // The user may hold one allocation, so this is refused with 486.
    let mut second = Client::new(server.udp).await;
    let (_, nonce) = second.send(ALLOCATE_REQUEST, false, None).await;
    second.nonce = nonce.unwrap();
    let (error, _) = second.send(ALLOCATE_REQUEST, true, None).await;
    assert_eq!(error, Some(ErrorType::AllocationQuotaReached));

    let (udp, tls) = (server.udp, server.tls);
    let line = server
        .stats_line(|line| line.contains("error_responses{code=\"486\"}=+1"))
        .await;

    assert!(line.contains(" allocated=1"), "{line}");
    assert!(
        line.contains(&format!(
            "active_allocations{{interface=\"{udp}\",transport=\"udp\"}}=1"
        )),
        "{line}"
    );
    assert!(
        line.contains("auth_failures{reason=\"no-integrity\"}=+2"),
        "{line}"
    );

    // The certificate shows as the days it has left, not as the unix time it expires at.
    let key = format!("tls_certificate_days_left{{interface=\"{tls}\"}}=");
    let days = line
        .split_once(&key)
        .unwrap_or_else(|| panic!("no days left in {line}"))
        .1
        .split(' ')
        .next()
        .unwrap()
        .parse::<f64>()
        .unwrap();
    assert!((days - days_to_expiry()).abs() <= 1.0, "{days} in {line}");
    assert!(!line.contains("not_after"), "{line}");

    // Nothing was refused since: the gauge stays, the counter is left out.
    let next = server.stats_line(|_| true).await;

    assert!(next.contains(" allocated=1"), "{next}");
    assert!(!next.contains("error_responses{code=\"486\"}"), "{next}");
}

#[tokio::test]
async fn no_stats_lines_are_logged_unless_the_interval_is_set() {
    let mut server = Server::start_with(
        "metrics-no-stats",
        36171,
        "level = \"info\"",
        Stdio::piped(),
    )
    .await;

    sleep(Duration::from_secs(3)).await;

    while let Ok(line) = server.lines.try_recv() {
        assert!(!line.contains(" - stats "), "{line}");
    }
}
