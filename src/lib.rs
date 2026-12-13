#[cfg(feature = "api")]
pub mod api;

#[cfg(feature = "prometheus")]
pub mod prometheus;

pub mod codec;
pub mod config;
pub mod handler;

mod control;
pub use control::Control;

// Only the hooks authentication uses it.
#[cfg_attr(not(feature = "api"), allow(dead_code))]
mod lookup_guard;

pub mod server;
pub mod service;
pub mod statistics;

pub mod prelude {
    pub use super::codec::{
        channel_data::*,
        crypto::*,
        message::{
            attributes::{error::*, *},
            methods::*,
            *,
        },
        *,
    };

    pub use super::service::{
        session::{ports::*, *},
        *,
    };
}

use self::{config::Config, handler::Handler, service::ServiceOptions, statistics::Statistics};

use std::time::Duration;

use tokio::{
    task::JoinSet,
    time::{Instant, sleep},
};

#[rustfmt::skip]
pub(crate) static SOFTWARE: &str = concat!(
    "turn-rs.",
    env!("CARGO_PKG_VERSION")
);

pub(crate) type Service = service::Service<Handler>;

/// In order to let the integration test directly use the turn-server crate and
/// start the server, a function is opened to replace the main function to
/// directly start the server.
pub async fn start_server(config: Config) -> anyhow::Result<()> {
    start_server_with(config, Control::default()).await
}

/// `start_server` with a `Control` to reload certificates and drain the server.
///
/// After `Control::drain` the server refuses new allocations, and returns `Ok` once the running
/// ones have ended or `server.drain-timeout` seconds have passed.
pub async fn start_server_with(config: Config, control: Control) -> anyhow::Result<()> {
    let statistics = Statistics::default();
    let drain_timeout = Duration::from_secs(config.server.drain_timeout as u64);
    let service = service::Service::new(ServiceOptions {
        realm: config.server.realm.clone(),
        port_range: config.server.port_range,
        interfaces: config.server.get_interface_addrs(),
        handler: Handler::new(config.clone(), statistics.clone())
            .await?
            .with_control(&control),
    });

    {
        let mut workers = JoinSet::new();

        workers.spawn(server::start_server_with(
            config.clone(),
            service.clone(),
            statistics.clone(),
            Some(control.reload_receiver()),
        ));

        #[cfg(feature = "prometheus")]
        workers.spawn(prometheus::start_server(config.clone()));

        #[cfg(feature = "prometheus")]
        if config.log.stats_interval > 0 {
            workers.spawn(prometheus::log_stats(config.log.stats_interval));
        }

        #[cfg(not(feature = "prometheus"))]
        if config.log.stats_interval > 0 {
            log::warn!("log.stats-interval is ignored: built without the prometheus feature");
        }

        #[cfg(feature = "api")]
        workers.spawn(api::start_server(config, service.clone(), statistics));

        let mut drain = control.drain_receiver();

        tokio::select! {
            Some(res) = workers.join_next() => {
                workers.abort_all();

                return res?;
            }
            // The guard `wait_for` returns must not outlive this future's await points.
            Ok(()) = async { drain.wait_for(|draining| *draining).await.map(|_| ()) } => {
                let deadline = Instant::now() + drain_timeout;

                log::info!(
                    "draining: allocations={}, timeout={}s",
                    service.get_session_manager().allocated(),
                    drain_timeout.as_secs()
                );

                while service.get_session_manager().allocated() > 0 && Instant::now() < deadline {
                    sleep(Duration::from_millis(250)).await;
                }

                workers.abort_all();
            }
        }
    }

    Ok(())
}
