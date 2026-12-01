use std::{net::SocketAddr, task::Poll};

#[cfg(feature = "ssl")]
use std::{sync::Arc, time::Duration};

#[cfg(feature = "ssl")]
use tokio::{task::JoinSet, time::timeout};

use anyhow::{Result, anyhow};
use bytes::BytesMut;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[cfg(feature = "ssl")]
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
    server::TlsStream,
};

use crate::{
    codec::Decoder,
    server::{
        buffer::Buffer,
        provider::{ProviderServer, ProviderStream, ServerOptions},
    },
};

pub enum MaybeSslStream {
    Base(TcpStream),
    #[cfg(feature = "ssl")]
    Ssl(TlsStream<TcpStream>),
}

/// A TCP/TLS connection with a persistent read buffer.
///
/// The connection loop races `read` against other events, so a read can be
/// dropped mid-message; bytes already received stay here instead of being lost.
pub struct TcpSession {
    stream: MaybeSslStream,
    buffer: BytesMut,
}

impl TcpSession {
    fn new(stream: MaybeSslStream) -> Self {
        Self {
            stream,
            buffer: BytesMut::with_capacity(Buffer::MAX_MESSAGE_SIZE),
        }
    }
}

impl ProviderStream for TcpSession {
    async fn read(&mut self) -> Result<Buffer> {
        loop {
            if self.buffer.len() >= 4 {
                let size = Decoder::message_size(&self.buffer[..4], true)?;
                if size > Buffer::MAX_MESSAGE_SIZE {
                    return Err(anyhow!(
                        "message size {} exceeds the maximum allowed size",
                        size
                    ));
                }

                if self.buffer.len() >= size {
                    let mut message = Buffer::with_capacity(size);
                    message.extend_from_slice(&self.buffer.split_to(size));

                    return Ok(message);
                }
            }

            // `read_buf` is cancel safe: data is only appended when it completes.
            if match &mut self.stream {
                #[cfg(feature = "ssl")]
                MaybeSslStream::Ssl(stream) => stream.read_buf(&mut self.buffer).await?,
                MaybeSslStream::Base(stream) => stream.read_buf(&mut self.buffer).await?,
            } == 0
            {
                return Err(anyhow!("connection closed"));
            }
        }
    }

    async fn write(&mut self, buffer: &[u8]) -> Result<()> {
        match &mut self.stream {
            #[cfg(feature = "ssl")]
            MaybeSslStream::Ssl(stream) => stream.write_all(buffer).await?,
            MaybeSslStream::Base(stream) => stream.write_all(buffer).await?,
        }

        Ok(())
    }

    async fn close(&mut self) {
        match &mut self.stream {
            #[cfg(feature = "ssl")]
            MaybeSslStream::Ssl(stream) => {
                let _ = stream.shutdown().await;
            }
            MaybeSslStream::Base(stream) => {
                let _ = stream.shutdown().await;
            }
        }
    }
}

// Bounds how long a client may hold a connection before finishing the handshake.
#[cfg(feature = "ssl")]
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct TcpServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    #[cfg(feature = "ssl")]
    acceptor: Option<TlsAcceptor>,
    #[cfg(feature = "ssl")]
    handshakes: JoinSet<Option<(TlsStream<TcpStream>, SocketAddr)>>,
}

impl ProviderServer for TcpServer {
    type Stream = TcpSession;

    async fn bind(options: &ServerOptions) -> Result<Self> {
        #[cfg(feature = "ssl")]
        let acceptor = if let Some(ssl) = &options.ssl {
            Some(TlsAcceptor::from(Arc::new(
                ServerConfig::builder()
                    .with_no_client_auth()
                    .with_single_cert(
                        CertificateDer::pem_file_iter(ssl.certificate_chain.clone())?
                            .collect::<Result<Vec<_>, _>>()?,
                        PrivateKeyDer::from_pem_file(ssl.private_key.clone())?,
                    )?,
            )))
        } else {
            None
        };

        let listener = TcpListener::bind(options.listen).await?;
        let local_addr = listener.local_addr()?;

        Ok(Self {
            listener,
            local_addr,
            #[cfg(feature = "ssl")]
            acceptor,
            #[cfg(feature = "ssl")]
            handshakes: JoinSet::new(),
        })
    }

    async fn accept(&mut self) -> Result<Poll<(Self::Stream, SocketAddr)>> {
        // Handshakes run in their own tasks so a client that stalls mid-handshake
        // cannot block the listener from accepting other connections.
        #[cfg(feature = "ssl")]
        if let Some(acceptor) = self.acceptor.clone() {
            tokio::select! {
                ret = self.listener.accept() => {
                    let (socket, addr) = ret?;
                    set_nodelay(&socket, addr);

                    self.handshakes.spawn(async move {
                        match timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(socket)).await {
                            Ok(Ok(stream)) => Some((stream, addr)),
                            Ok(Err(e)) => {
                                log::warn!("tls handshake failed: addr={addr}, err={e}");
                                None
                            }
                            Err(_) => {
                                log::warn!("tls handshake timed out: addr={addr}");
                                None
                            }
                        }
                    });
                }
                Some(ret) = self.handshakes.join_next() => {
                    if let Ok(Some((stream, addr))) = ret {
                        return Ok(Poll::Ready((TcpSession::new(MaybeSslStream::Ssl(stream)), addr)));
                    }
                }
            }

            return Ok(Poll::Pending);
        }

        let (socket, addr) = self.listener.accept().await?;
        set_nodelay(&socket, addr);

        Ok(Poll::Ready((
            TcpSession::new(MaybeSslStream::Base(socket)),
            addr,
        )))
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.local_addr)
    }
}

// Disable the Nagle algorithm.
// because to maintain real-time, any received data should be processed
// as soon as possible.
fn set_nodelay(socket: &TcpStream, addr: SocketAddr) {
    if let Err(e) = socket.set_nodelay(true) {
        log::warn!("tls socket set nodelay failed!: addr={addr}, err={e}");
    }
}
