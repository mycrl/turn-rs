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

    // ChannelData header whose length exceeds the maximum message size.
    stream.write_all(&[0x40, 0x00, 0xFF, 0xFC]).await?;

    let mut buf = [0u8; 1];
    let read = timeout(Duration::from_secs(3), stream.read(&mut buf)).await??;
    assert_eq!(read, 0, "expected the server to close the connection");

    Ok(())
}
