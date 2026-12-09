#![cfg(feature = "ssl")]

mod common;

use std::{fs, path::Path, sync::Arc, time::Duration};

use anyhow::Result;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{sleep, timeout},
};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        ClientConfig, ProtocolVersion, RootCertStore, SupportedProtocolVersion,
        pki_types::{CertificateDer, ServerName},
        version::{TLS12, TLS13},
    },
};
use turn_server::{
    config::{Config, Interface, Log, Server, Ssl},
    start_server,
};

// Writes a fresh self-signed certificate for `localhost`; returns it for the client
// to trust. Generated per run so no key material lives in the repository.
fn write_cert(dir: &Path) -> Result<(CertificateDer<'static>, String, String)> {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let private_key = dir.join("server.key");
    let certificate_chain = dir.join("server.pem");
    fs::write(&private_key, certified.key_pair.serialize_pem())?;
    fs::write(&certificate_chain, certified.cert.pem())?;

    Ok((
        certified.cert.der().clone(),
        private_key.to_string_lossy().into_owned(),
        certificate_chain.to_string_lossy().into_owned(),
    ))
}

async fn tls_handshake(addr: &str, cert: &CertificateDer<'static>) -> Result<()> {
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone())?;

    let connector = TlsConnector::from(Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ));

    let stream = TcpStream::connect(addr).await?;
    connector
        .connect(ServerName::try_from("localhost")?, stream)
        .await?;

    Ok(())
}

// A client that connects but never sends a ClientHello must not block other
// clients from completing the TLS handshake.
#[tokio::test]
async fn stalled_tls_handshake_does_not_block_accept() -> Result<()> {
    let addr = "127.0.0.1:34780";

    let dir = common::TempDir::new("tls-test")?;
    let (cert, private_key, certificate_chain) = write_cert(dir.path())?;

    tokio::spawn(start_server(Config {
        log: Log::default(),
        server: Server {
            realm: "test".to_string(),
            interfaces: vec![Interface::Tcp {
                listen: addr.parse()?,
                external: addr.parse()?,
                idle_timeout: 30,
                ssl: Some(Ssl {
                    private_key,
                    certificate_chain,
                }),
            }],
            ..Default::default()
        },
        ..Default::default()
    }));

    // Wait until the listener is up.
    timeout(Duration::from_secs(5), async {
        while tls_handshake(addr, &cert).await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;

    let _stalled = TcpStream::connect(addr).await?;
    sleep(Duration::from_millis(100)).await;

    timeout(Duration::from_secs(2), tls_handshake(addr, &cert)).await??;

    Ok(())
}

// Mute connections piling up in pending handshakes can exhaust file descriptors;
// the TLS listener must survive that and accept again once they are released.
#[cfg(unix)]
#[tokio::test]
async fn fd_exhaustion_does_not_stop_tls_listener() -> Result<()> {
    let addr = "127.0.0.1:34784";

    let dir = common::TempDir::new("tls-fd-test")?;
    let (cert, private_key, certificate_chain) = write_cert(dir.path())?;
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[server]\nrealm = \"test\"\n\n[[server.interfaces]]\ntransport = \"tcp\"\nlisten = \"{addr}\"\nexternal = \"{addr}\"\nidle-timeout = 30\n\n[server.interfaces.ssl]\nprivate-key = \"{private_key}\"\ncertificate-chain = \"{certificate_chain}\"\n\n[log]\nlevel = \"error\"\n"
        ),
    )?;

    let mut server = common::spawn_with_fd_limit(64, &config)?;

    timeout(Duration::from_secs(10), async {
        while tls_handshake(addr, &cert).await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;

    let mut mute = Vec::new();
    for _ in 0..100 {
        if let Ok(stream) = TcpStream::connect(addr).await {
            mute.push(stream);
        }
    }

    sleep(Duration::from_secs(1)).await;
    let exited = server.try_wait()?;
    drop(mute);

    let res = async {
        assert!(exited.is_none(), "server exited: {exited:?}");

        // Released descriptors let the listener accept again after the backoff.
        timeout(Duration::from_secs(5), async {
            while tls_handshake(addr, &cert).await.is_err() {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;

        Ok(())
    }
    .await;

    let _ = server.kill().await;
    res
}

// SIGHUP makes the server serve the certificate now on disk; one that fails to load is
// logged and the current certificate stays.
#[cfg(unix)]
#[tokio::test]
async fn sighup_reloads_the_certificate() -> Result<()> {
    let addr = "127.0.0.1:34786";

    let dir = common::TempDir::new("tls-reload-test")?;
    let (first, private_key, certificate_chain) = write_cert(dir.path())?;
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[server]\nrealm = \"test\"\n\n[[server.interfaces]]\ntransport = \"tcp\"\nlisten = \"{addr}\"\nexternal = \"{addr}\"\nidle-timeout = 30\n\n[server.interfaces.ssl]\nprivate-key = \"{private_key}\"\ncertificate-chain = \"{certificate_chain}\"\n\n[log]\nlevel = \"error\"\n"
        ),
    )?;

    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_turn-server"))
        .arg("--config")
        .arg(&config)
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let hangup = |pid: Option<u32>| {
        std::process::Command::new("kill")
            .args(["-HUP", &pid.unwrap().to_string()])
            .status()
    };

    timeout(Duration::from_secs(10), async {
        while tls_handshake(addr, &first).await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;

    // Not before the signal.
    let (second, _, _) = write_cert(dir.path())?;
    assert!(tls_handshake(addr, &second).await.is_err());

    assert!(hangup(server.id())?.success());
    timeout(Duration::from_secs(5), async {
        while tls_handshake(addr, &second).await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert!(tls_handshake(addr, &first).await.is_err());

    // A broken file leaves the certificate in place, and the server running.
    fs::write(&certificate_chain, "not a certificate")?;
    assert!(hangup(server.id())?.success());
    sleep(Duration::from_millis(500)).await;

    assert!(server.try_wait()?.is_none(), "the server exited");
    tls_handshake(addr, &second).await?;

    Ok(())
}

// Starts a TLS interface on `addr`; returns the certificate a client has to trust.
async fn serve(addr: &'static str, dir: &Path) -> Result<CertificateDer<'static>> {
    let (cert, private_key, certificate_chain) = write_cert(dir)?;

    tokio::spawn(start_server(Config {
        log: Log::default(),
        server: Server {
            realm: "test".to_string(),
            interfaces: vec![Interface::Tcp {
                listen: addr.parse()?,
                external: addr.parse()?,
                idle_timeout: 30,
                ssl: Some(Ssl {
                    private_key,
                    certificate_chain,
                }),
            }],
            ..Default::default()
        },
        ..Default::default()
    }));

    timeout(Duration::from_secs(5), async {
        while tls_handshake(addr, &cert).await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;

    Ok(cert)
}

// Handshakes with a client limited to `versions`; returns what was negotiated.
async fn negotiate(
    addr: &str,
    cert: &CertificateDer<'static>,
    versions: &[&'static SupportedProtocolVersion],
    alpn: &[&[u8]],
) -> Result<(ProtocolVersion, String, Option<Vec<u8>>)> {
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone())?;

    let mut config = ClientConfig::builder_with_protocol_versions(versions)
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|it| it.to_vec()).collect();

    let stream = TcpStream::connect(addr).await?;
    let stream = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost")?, stream)
        .await?;
    let (_, connection) = stream.get_ref();

    Ok((
        connection.protocol_version().expect("negotiated version"),
        format!(
            "{:?}",
            connection.negotiated_cipher_suite().expect("suite").suite()
        ),
        connection.alpn_protocol().map(<[u8]>::to_vec),
    ))
}

// A ClientHello of the given legacy version offering only `suites`, with the extensions a TLS 1.2
// ECDHE_ECDSA handshake over secp256r1 needs.
fn client_hello(version: u16, suites: &[u16]) -> Vec<u8> {
    let mut body = version.to_be_bytes().to_vec();
    body.extend_from_slice(&[7; 32]);
    body.push(0);
    body.extend_from_slice(&((suites.len() * 2) as u16).to_be_bytes());
    for suite in suites {
        body.extend_from_slice(&suite.to_be_bytes());
    }
    body.extend_from_slice(&[1, 0]);
    body.extend_from_slice(&[
        0x00, 0x10, // extensions length
        0x00, 0x0a, 0x00, 0x04, 0x00, 0x02, 0x00, 0x17, // supported_groups: secp256r1
        0x00, 0x0d, 0x00, 0x04, 0x00, 0x02, 0x04,
        0x03, // signature_algorithms: ecdsa_secp256r1_sha256
    ]);

    let mut handshake = vec![0x01, 0, (body.len() >> 8) as u8, body.len() as u8];
    handshake.extend_from_slice(&body);

    let mut record = vec![0x16, 0x03, 0x01];
    record.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
    record.extend_from_slice(&handshake);
    record
}

// The type of the first record the server answers with: 0x16 for a ServerHello, 0x15 for an alert.
async fn first_record(addr: &str, hello: Vec<u8>) -> Result<u8> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(&hello).await?;

    let mut first = [0u8; 1];
    timeout(Duration::from_secs(5), stream.read_exact(&mut first)).await??;

    Ok(first[0])
}

// TLS 1.3, and TLS 1.2 only with forward-secret AEAD suites (RFC 9325 section 4).
#[tokio::test]
async fn tls_serves_tls13_and_tls12_with_forward_secret_aead_suites() -> Result<()> {
    let addr = "127.0.0.1:34787";
    let dir = common::TempDir::new("tls-versions")?;
    let cert = serve(addr, dir.path()).await?;

    let (version, suite, _) = negotiate(addr, &cert, &[&TLS13], &[]).await?;
    assert_eq!(version, ProtocolVersion::TLSv1_3);
    assert!(suite.starts_with("TLS13_"), "{suite}");

    let (version, suite, _) = negotiate(addr, &cert, &[&TLS12], &[]).await?;
    assert_eq!(version, ProtocolVersion::TLSv1_2);
    assert!(suite.starts_with("TLS_ECDHE_"), "{suite}");
    assert!(
        suite.contains("_GCM_") || suite.contains("_CHACHA20_POLY1305_"),
        "{suite}"
    );

    Ok(())
}

// TLS 1.0 and 1.1, and TLS 1.2 with CBC, RC4, 3DES or static RSA key exchange, are refused.
#[tokio::test]
async fn tls_refuses_legacy_versions_and_cipher_suites() -> Result<()> {
    const SERVER_HELLO: u8 = 0x16;
    const ALERT: u8 = 0x15;
    // TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256.
    const MODERN: u16 = 0xc02b;
    // TLS_RSA_WITH_AES_128_CBC_SHA, _AES_256_CBC_SHA, _3DES_EDE_CBC_SHA, _RC4_128_SHA,
    // TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA and TLS_RSA_WITH_AES_128_GCM_SHA256.
    const LEGACY: [u16; 6] = [0x002f, 0x0035, 0x000a, 0x0005, 0xc013, 0x009c];

    let addr = "127.0.0.1:34788";
    let dir = common::TempDir::new("tls-legacy")?;
    serve(addr, dir.path()).await?;

    // The control: the same hello with a modern suite is served, so a refusal below is the policy.
    assert_eq!(
        first_record(addr, client_hello(0x0303, &[MODERN])).await?,
        SERVER_HELLO
    );

    for version in [0x0301, 0x0302] {
        assert_eq!(
            first_record(addr, client_hello(version, &[MODERN])).await?,
            ALERT,
            "protocol version {version:#06x}"
        );
    }

    let mut suites = LEGACY.to_vec();
    assert_eq!(
        first_record(addr, client_hello(0x0303, &suites)).await?,
        ALERT
    );

    suites.push(MODERN);
    assert_eq!(
        first_record(addr, client_hello(0x0303, &suites)).await?,
        SERVER_HELLO
    );

    Ok(())
}

// A client that asks for an ALPN protocol, as a browser does for TURNS, still connects.
#[tokio::test]
async fn tls_ignores_the_alpn_of_the_client() -> Result<()> {
    let addr = "127.0.0.1:34789";
    let dir = common::TempDir::new("tls-alpn")?;
    let cert = serve(addr, dir.path()).await?;

    let (_, _, alpn) = negotiate(addr, &cert, &[&TLS13, &TLS12], &[b"stun.turn", b"h2"]).await?;
    assert_eq!(alpn, None);

    Ok(())
}
