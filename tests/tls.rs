#![cfg(feature = "ssl")]

mod common;

use std::{fs, path::Path, sync::Arc, time::Duration};

use anyhow::Result;
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        ClientConfig, RootCertStore,
        pki_types::{CertificateDer, ServerName},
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
