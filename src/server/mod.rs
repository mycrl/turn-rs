pub mod provider;

mod buffer;
mod switch;

#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod bench {
    pub use super::{buffer::Buffer, switch::Switch};
}

use anyhow::Result;
use tokio::{sync::watch, task::JoinSet};

pub(crate) use self::switch::QUEUE_SIZE;
use self::switch::Switch;
use crate::{
    Service,
    config::{Config, Interface},
    server::provider::{ProviderServer, ServerOptions, tcp::TcpServer, udp::UdpServer},
    service::Transport,
    statistics::Statistics,
};

pub async fn start_server(config: Config, service: Service, statistics: Statistics) -> Result<()> {
    start_server_with(config, service, statistics, None).await
}

/// `start_server`, reloading the TLS certificates of the TCP interfaces whenever `reload`
/// changes.
pub async fn start_server_with(
    config: Config,
    service: Service,
    statistics: Statistics,
    reload: Option<watch::Receiver<u64>>,
) -> Result<()> {
    let switch = Switch::new(config.server.relay_queue_size);

    let mut servers = JoinSet::new();

    for interface in config.server.interfaces {
        match interface {
            Interface::Udp {
                listen,
                external,
                idle_timeout,
                mtu,
            } => {
                servers.spawn(UdpServer::start(
                    ServerOptions {
                        transport: Transport::Udp,
                        idle_timeout,
                        max_unauthenticated: config.server.max_unauthenticated_udp_sources,
                        reload: None,
                        ssl: None,
                        external,
                        listen,
                        mtu,
                    },
                    service.clone(),
                    statistics.clone(),
                    switch.clone(),
                ));
            }
            Interface::Tcp {
                listen,
                external,
                idle_timeout,
                ssl,
            } => {
                servers.spawn(TcpServer::start(
                    ServerOptions {
                        transport: Transport::Tcp,
                        idle_timeout,
                        max_unauthenticated: 0,
                        reload: reload.clone(),
                        external,
                        listen,
                        mtu: 0,
                        ssl,
                    },
                    service.clone(),
                    statistics.clone(),
                    switch.clone(),
                ));
            }
        };
    }

    // As soon as one server exits, all servers will be exited to ensure the
    // availability of all servers.
    if let Some(res) = servers.join_next().await {
        servers.abort_all();

        return res?;
    }

    Ok(())
}
