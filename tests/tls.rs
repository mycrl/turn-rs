#![cfg(feature = "ssl")]

use std::{fs, sync::Arc, time::Duration};

use anyhow::Result;
use tokio::{net::TcpStream, time::timeout};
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

    // Generated per run so no key material lives in the repository.
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let cert = certified.cert.der().clone();

    let dir = std::env::temp_dir().join(format!("turn-rs-tls-test-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    let private_key = dir.join("server.key");
    let certificate_chain = dir.join("server.pem");
    fs::write(&private_key, certified.key_pair.serialize_pem())?;
    fs::write(&certificate_chain, certified.cert.pem())?;

    tokio::spawn(start_server(Config {
        log: Log::default(),
        server: Server {
            realm: "test".to_string(),
            interfaces: vec![Interface::Tcp {
                listen: addr.parse()?,
                external: addr.parse()?,
                idle_timeout: 30,
                ssl: Some(Ssl {
                    private_key: private_key.to_string_lossy().into_owned(),
                    certificate_chain: certificate_chain.to_string_lossy().into_owned(),
                }),
            }],
            ..Default::default()
        },
        ..Default::default()
    }));

    // Wait until the listener is up.
    timeout(Duration::from_secs(5), async {
        while tls_handshake(addr, &cert).await.is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;

    let _stalled = TcpStream::connect(addr).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let res = timeout(Duration::from_secs(2), tls_handshake(addr, &cert)).await;
    let _ = fs::remove_dir_all(&dir);
    res??;

    Ok(())
}
