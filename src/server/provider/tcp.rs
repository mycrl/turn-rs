use std::{io::ErrorKind, net::SocketAddr, task::Poll, time::Duration};

#[cfg(feature = "ssl")]
use std::sync::Arc;

#[cfg(feature = "ssl")]
use parking_lot::RwLock;

#[cfg(feature = "ssl")]
use tokio::{task::JoinSet, time::timeout};

use anyhow::{Result, anyhow};
use bytes::BytesMut;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep_until},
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

#[cfg(feature = "ssl")]
use crate::config::Ssl;

#[cfg(feature = "ssl")]
use super::certificate;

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
                // The 16-bit length field bounds a frame to 65555 bytes, so only a header that is
                // neither STUN nor ChannelData fails here.
                let size = Decoder::message_size(&self.buffer[..4], true)?;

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

/// Builds the acceptor and reports the expiry of the leaf certificate.
#[cfg(feature = "ssl")]
fn load_acceptor(ssl: &Ssl, interface: SocketAddr) -> Result<TlsAcceptor> {
    let chain = CertificateDer::pem_file_iter(ssl.certificate_chain.clone())?
        .collect::<Result<Vec<_>, _>>()?;

    let acceptor = TlsAcceptor::from(Arc::new(
        ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                chain.clone(),
                PrivateKeyDer::from_pem_file(ssl.private_key.clone())?,
            )?,
    ));

    certificate::report(interface, chain.first().map(|it| it.as_ref()));

    Ok(acceptor)
}

// Bounds how long a client may hold a connection before finishing the handshake.
#[cfg(feature = "ssl")]
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct TcpServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    // Shared with the task that reloads the certificate.
    #[cfg(feature = "ssl")]
    acceptor: Option<Arc<RwLock<TlsAcceptor>>>,
    #[cfg(feature = "ssl")]
    handshakes: JoinSet<Option<(TlsStream<TcpStream>, SocketAddr)>>,
    accept_paused_until: Option<Instant>,
}

impl ProviderServer for TcpServer {
    type Stream = TcpSession;

    async fn bind(options: &ServerOptions) -> Result<Self> {
        #[cfg(feature = "ssl")]
        let acceptor = if let Some(ssl) = &options.ssl {
            let acceptor = Arc::new(RwLock::new(load_acceptor(ssl, options.listen)?));

            if let Some(mut reload) = options.reload.clone() {
                let (acceptor, ssl, listen) = (acceptor.clone(), ssl.clone(), options.listen);

                tokio::spawn(async move {
                    while reload.changed().await.is_ok() {
                        match load_acceptor(&ssl, listen) {
                            Ok(it) => {
                                *acceptor.write() = it;

                                #[cfg(feature = "prometheus")]
                                crate::prometheus::METRICS
                                    .tls_certificate_reloads
                                    .with_label_values(&["ok"])
                                    .inc();

                                log::info!(
                                    "tls certificate reloaded: certificate-chain={}",
                                    ssl.certificate_chain
                                );
                            }
                            Err(e) => {
                                #[cfg(feature = "prometheus")]
                                crate::prometheus::METRICS
                                    .tls_certificate_reloads
                                    .with_label_values(&["error"])
                                    .inc();

                                log::error!(
                                    "tls certificate reload failed, keeping the current one: err={e}"
                                );
                            }
                        }
                    }
                });
            }

            Some(acceptor)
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
            accept_paused_until: None,
        })
    }

    async fn accept(&mut self) -> Result<Poll<(Self::Stream, SocketAddr)>> {
        // Handshakes run in their own tasks so a client that stalls mid-handshake
        // cannot block the listener from accepting other connections.
        #[cfg(feature = "ssl")]
        if let Some(acceptor) = self.acceptor.as_ref().map(|it| it.read().clone()) {
            let paused_until = self.accept_paused_until;

            tokio::select! {
                biased;
                Some(ret) = self.handshakes.join_next() => {
                    if let Ok(Some((stream, addr))) = ret {
                        return Ok(Poll::Ready((TcpSession::new(MaybeSslStream::Ssl(stream)), addr)));
                    }
                }
                _ = sleep_until(paused_until.unwrap_or_else(Instant::now)), if paused_until.is_some() => {
                    self.accept_paused_until = None;
                }
                ret = self.listener.accept(), if paused_until.is_none() => {
                    match ret {
                        Ok((socket, addr)) => {
                            set_nodelay(&socket, addr);

                            self.handshakes.spawn(async move {
                                let (result, session) =
                                    match timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(socket)).await {
                                        Ok(Ok(stream)) => ("ok", Some((stream, addr))),
                                        Ok(Err(e)) => {
                                            log::warn!("tls handshake failed: addr={addr}, err={e}");
                                            ("failed", None)
                                        }
                                        Err(_) => {
                                            log::warn!("tls handshake timed out: addr={addr}");
                                            ("timeout", None)
                                        }
                                    };

                                #[cfg(feature = "prometheus")]
                                crate::prometheus::METRICS
                                    .tls_handshakes
                                    .with_label_values(&[result])
                                    .inc();

                                #[cfg(not(feature = "prometheus"))]
                                let _ = result;

                                session
                            });
                        }
                        Err(e) => self.accept_paused_until = accept_error_backoff(e),
                    }
                }
            }

            return Ok(Poll::Pending);
        }

        if let Some(until) = self.accept_paused_until.take() {
            sleep_until(until).await;
        }

        match self.listener.accept().await {
            Ok((socket, addr)) => {
                set_nodelay(&socket, addr);

                Ok(Poll::Ready((
                    TcpSession::new(MaybeSslStream::Base(socket)),
                    addr,
                )))
            }
            Err(e) => {
                self.accept_paused_until = accept_error_backoff(e);

                Ok(Poll::Pending)
            }
        }
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.local_addr)
    }
}

// Pause after a failed accept, like axum, so a lasting error (e.g. EMFILE when out of
// file descriptors) is retried instead of shutting the whole server down.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_secs(1);

// Errors from a single aborted connection are retried at once; anything else pauses
// accepting until the returned deadline.
fn accept_error_backoff(e: std::io::Error) -> Option<Instant> {
    if matches!(
        e.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    ) {
        return None;
    }

    log::warn!("tcp accept failed: err={e}");
    Some(Instant::now() + ACCEPT_ERROR_BACKOFF)
}

// Disable the Nagle algorithm.
// because to maintain real-time, any received data should be processed
// as soon as possible.
fn set_nodelay(socket: &TcpStream, addr: SocketAddr) {
    if let Err(e) = socket.set_nodelay(true) {
        log::warn!("tls socket set nodelay failed!: addr={addr}, err={e}");
    }
}
