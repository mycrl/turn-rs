mod common;
mod samples;

use std::time::Duration;

use anyhow::Result;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{sleep, timeout},
};
use turn_server::{
    config::{Config, Interface, Log, Server},
    start_server,
};

async fn start_tcp_server(addr: &str) -> Result<TcpStream> {
    tokio::spawn(start_server(Config {
        log: Log::default(),
        server: Server {
            realm: "test".to_string(),
            interfaces: vec![Interface::Tcp {
                listen: addr.parse()?,
                external: addr.parse()?,
                idle_timeout: 30,
                ssl: None,
            }],
            ..Default::default()
        },
        ..Default::default()
    }));

    Ok(timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(stream) = TcpStream::connect(addr).await {
                return stream;
            }

            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?)
}

async fn read_binding_response(stream: &mut TcpStream) -> Result<()> {
    let mut header = [0u8; 20];
    timeout(Duration::from_secs(3), stream.read_exact(&mut header)).await??;
    assert_eq!(
        &header[..2],
        &[0x01, 0x01],
        "expected Binding success response"
    );

    let len = u16::from_be_bytes([header[2], header[3]]) as usize;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;

    Ok(())
}

// A message split across TCP segments must survive the read being interrupted
// by the connection loop's other events (idle tick, relayed data).
#[tokio::test]
async fn split_message_survives_interrupted_read() -> Result<()> {
    let mut stream = start_tcp_server("127.0.0.1:34781").await?;

    let (head, tail) = samples::BINDING_REQUEST.split_at(10);

    // The pause outlasts the 1s idle tick, so the read is cancelled mid-message.
    stream.write_all(head).await?;
    sleep(Duration::from_millis(1500)).await;
    stream.write_all(tail).await?;
    read_binding_response(&mut stream).await?;

    // The stream must still be in sync for the next message.
    stream.write_all(samples::BINDING_REQUEST).await?;
    read_binding_response(&mut stream).await?;

    Ok(())
}

// An unreadable stream must close the connection right away instead of keeping
// the session alive until the idle timeout.
#[tokio::test]
async fn read_error_closes_connection() -> Result<()> {
    let mut stream = start_tcp_server("127.0.0.1:34782").await?;

    // A header that is neither STUN nor ChannelData.
    stream.write_all(&[0xFF, 0x00, 0x00, 0x04]).await?;

    let mut buf = [0u8; 1];
    let read = timeout(Duration::from_secs(3), stream.read(&mut buf)).await??;
    assert_eq!(read, 0, "expected the server to close the connection");

    Ok(())
}

// A STUN message with a DATA attribute of `data` bytes: the biggest frames TCP and TLS carry.
fn binding_request_with_data(data: usize) -> Vec<u8> {
    let mut message = vec![0x00, 0x01];
    message.extend_from_slice(&((data + 4) as u16).to_be_bytes());
    message.extend_from_slice(&[0x21, 0x12, 0xA4, 0x42]);
    message.extend_from_slice(&[7u8; 12]);
    message.extend_from_slice(&[0x00, 0x13]);
    message.extend_from_slice(&(data as u16).to_be_bytes());
    message.resize(message.len() + data, 0);
    message
}

// Frames larger than a UDP-sized buffer are valid: the length field allows up to 65535 bytes.
#[tokio::test]
async fn large_frame_is_read_whole() -> Result<()> {
    let mut stream = start_tcp_server("127.0.0.1:35201").await?;

    for data in [3000, 6000, 65528] {
        stream.write_all(&binding_request_with_data(data)).await?;
        read_binding_response(&mut stream).await?;
    }

    // The stream is still in sync.
    stream.write_all(samples::BINDING_REQUEST).await?;
    read_binding_response(&mut stream).await
}

// Running out of file descriptors must not stop the listener: once connections
// are released, the server has to accept again instead of having exited.
#[cfg(unix)]
#[tokio::test]
async fn fd_exhaustion_does_not_stop_server() -> Result<()> {
    let addr = "127.0.0.1:34783";

    let dir = common::TempDir::new("fd-test")?;
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nrealm = \"test\"\n\n[[server.interfaces]]\ntransport = \"tcp\"\nlisten = \"{addr}\"\nexternal = \"{addr}\"\nidle-timeout = 30\n\n[log]\nlevel = \"error\"\n"
        ),
    )?;

    // A low fd limit for the server process only.
    let mut server = common::spawn_with_fd_limit(64, &config)?;

    timeout(Duration::from_secs(10), async {
        while TcpStream::connect(addr).await.is_err() {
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

        // Released descriptors let the listener accept again.
        let mut stream = TcpStream::connect(addr).await?;
        stream.write_all(samples::BINDING_REQUEST).await?;
        read_binding_response(&mut stream).await
    }
    .await;

    let _ = server.kill().await;
    res
}
