use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::Duration,
};

use anyhow::Result;
use tokio::{
    net::UdpSocket,
    time::{sleep, timeout},
};
use turn_server::{
    server::provider::{ProviderServer, ProviderStream, ServerOptions, udp::UdpServer},
    service::Transport,
};

async fn bind(addr: &str) -> Result<UdpServer> {
    let addr = addr.parse()?;

    UdpServer::bind(&ServerOptions {
        transport: Transport::Udp,
        idle_timeout: 30,
        listen: addr,
        external: addr,
        ssl: None,
        mtu: 1500,
    })
    .await
}

// A peer that outpaces its session must not get a second session for the same
// address: both would share one session identifier and tear each other down.
#[tokio::test]
async fn burst_does_not_spawn_duplicate_session() -> Result<()> {
    let addr = "127.0.0.1:34795";
    let mut server = bind(addr).await?;

    let client = UdpSocket::bind("127.0.0.1:0").await?;
    client.send_to(&[0u8; 20], addr).await?;

    // Keep the session alive but never read from it, so its queue fills up.
    let _session = timeout(Duration::from_secs(2), server.accept()).await??;

    for _ in 0..200 {
        client.send_to(&[0u8; 20], addr).await?;
    }

    sleep(Duration::from_millis(200)).await;

    assert!(
        timeout(Duration::from_millis(500), server.accept())
            .await
            .is_err(),
        "a second session was created for the same peer address"
    );

    Ok(())
}

// Closing a session must not remove the entry of a newer session that the same
// peer started before the close signal was handled. Packets keep arriving from
// another thread while the session closes, so the server loop interleaves them
// with the close signal; several rounds make the race show up reliably.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_does_not_drop_newer_session() -> Result<()> {
    let addr = "127.0.0.1:34796";
    let mut server = bind(addr).await?;

    for round in 0..40 {
        let client = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
        client.send_to(&[0u8; 20], addr).await?;

        let Poll::Ready((mut old, _)) = timeout(Duration::from_secs(2), server.accept()).await??
        else {
            unreachable!()
        };

        let stop = Arc::new(AtomicBool::new(false));
        let sender = {
            let client = client.clone();
            let stop = stop.clone();

            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let _ = client.send_to(&[0u8; 20], addr).await;
                    tokio::task::yield_now().await;
                }
            })
        };

        sleep(Duration::from_millis(5)).await;
        old.close().await;
        sleep(Duration::from_millis(10)).await;
        stop.store(true, Ordering::Relaxed);
        sender.await?;

        // Exactly one new session for this peer.
        let mut sessions = Vec::new();
        while let Ok(Ok(Poll::Ready((session, _)))) =
            timeout(Duration::from_millis(100), server.accept()).await
        {
            sessions.push(session);
        }

        assert_eq!(sessions.len(), 1, "round {round}: sessions after close");

        for mut session in sessions {
            session.close().await;
        }
    }

    Ok(())
}
