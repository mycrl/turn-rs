use std::{collections::HashMap, fs::read_to_string, net::SocketAddr, str::FromStr};

use anyhow::{Result, bail};
use clap::Parser;
use serde::{Deserialize, Serialize};

use crate::service::{
    InterfaceAddr, Transport,
    session::{DEFAULT_SESSION_LIFETIME, MAX_SESSION_LIFETIME, ports::PortRange},
};

/// SSL configuration
///
/// Used by the TCP data-plane interface (`server.interfaces.ssl`), the
/// management API, the Prometheus exporter, and the hook client. For the data
/// plane, enabling this on a TCP interface turns it into TLS; the UDP transport
/// does not support `ssl`.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct Ssl {
    ///
    /// SSL private key file
    ///
    pub private_key: String,
    ///
    /// SSL certificate chain file
    ///
    pub certificate_chain: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(
    tag = "transport",
    rename_all = "kebab-case",
    rename_all_fields = "kebab-case"
)]
pub enum Interface {
    Tcp {
        listen: SocketAddr,
        ///
        /// external address
        ///
        /// specify the node external address and port.
        /// for the case of exposing the service to the outside,
        /// you need to manually specify the server external IP
        /// address and service listening port.
        ///
        external: SocketAddr,
        ///
        /// Idle timeout
        ///
        /// If no packet is received within the specified number of seconds, a
        /// connection without an allocation will be closed to prevent resources
        /// from being occupied for a long time. A connection holding an
        /// allocation lives as long as the allocation does.
        #[serde(default = "Interface::idle_timeout", alias = "idle_timeout")]
        idle_timeout: u32,
        ///
        /// SSL configuration
        ///
        /// Enabling this on a TCP interface turns the interface into TLS.
        /// Only the TCP transport supports `ssl`; the UDP interface does not
        /// expose this option.
        ///
        #[serde(default)]
        ssl: Option<Ssl>,
    },
    Udp {
        listen: SocketAddr,
        ///
        /// external address
        ///
        /// specify the node external address and port.
        /// for the case of exposing the service to the outside,
        /// you need to manually specify the server external IP
        /// address and service listening port.
        ///
        external: SocketAddr,
        ///
        /// Idle timeout
        ///
        /// If no packet is received within the specified number of seconds, a
        /// connection without an allocation will be closed to prevent resources
        /// from being occupied for a long time. A connection holding an
        /// allocation lives as long as the allocation does.
        #[serde(default = "Interface::idle_timeout", alias = "idle_timeout")]
        idle_timeout: u32,
        /// !Deprecated
        ///
        /// Maximum Transmission Unit (MTU) size for network packets.
        ///
        #[serde(default = "Interface::mtu")]
        mtu: usize,
    },
}

impl Interface {
    fn mtu() -> usize {
        1500
    }

    fn idle_timeout() -> u32 {
        20
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct Server {
    ///
    /// Port range, the maximum range is 65535 - 49152.
    ///
    #[serde(default = "Server::port_range")]
    pub port_range: PortRange,
    ///
    /// Maximum number of threads the TURN server can use.
    ///
    #[serde(default = "Server::max_threads")]
    pub max_threads: usize,
    ///
    /// turn server realm
    ///
    /// specify the domain where the server is located.
    /// for a single node, this configuration is fixed,
    /// but each node can be configured as a different domain.
    /// this is a good idea to divide the nodes by namespace.
    ///
    #[serde(default = "Server::realm")]
    pub realm: String,
    ///
    /// turn server listen interfaces
    ///
    /// The address and port to which the UDP Server is bound. Multiple
    /// addresses can be bound at the same time. The binding address supports
    /// ipv4 and ipv6.
    ///
    #[serde(default)]
    pub interfaces: Vec<Interface>,
    ///
    /// Maximum live allocations one username may hold, 0 for no limit.
    ///
    /// A further Allocate is answered with 486 (Allocation Quota Reached).
    ///
    #[serde(default)]
    pub max_allocations_per_user: usize,
    ///
    /// Maximum live allocations one client IP address may hold, 0 for no
    /// limit.
    ///
    /// Clients behind one NAT share an address, so keep it well above the
    /// number of users expected behind a single one.
    ///
    #[serde(default)]
    pub max_allocations_per_ip: usize,
    ///
    /// Answer an Allocate with a new transaction ID on a held allocation
    /// with 437 (Allocation Mismatch), as RFC 8656 requires.
    ///
    /// Off by default: the allocation is then returned as it is, so a
    /// client restarting on the same 5-tuple is not locked out until the old
    /// allocation's lifetime runs out. A retransmission always gets the first
    /// response again.
    ///
    #[serde(default)]
    pub strict_allocate_mismatch: bool,
    ///
    /// Longest allocation lifetime granted, in seconds, from 600 to 3600.
    ///
    /// A client asking for more gets this; a client asking for less than the
    /// 600 s default still gets 600.
    ///
    #[serde(default = "Server::max_lifetime")]
    pub max_lifetime: u32,
    ///
    /// Most UDP sources, per UDP interface, that have not authenticated yet,
    /// 0 for no limit.
    ///
    /// A source costs a task, a queue and a table entry from its first packet
    /// until it authenticates or idles out, so forged sources can exhaust
    /// memory. Packets of new sources beyond the limit are dropped; sources
    /// already authenticated are never refused. Without an allocation a source
    /// frees its slot after the interface's `idle-timeout`.
    ///
    #[serde(default)]
    pub max_unauthenticated_udp_sources: usize,
    ///
    /// Seconds a draining server waits for running allocations to end before
    /// it stops, 0 to stop at once.
    ///
    /// The server drains on SIGTERM or SIGINT: new allocations get 508
    /// (Insufficient Capacity) while the running ones carry on. A second
    /// signal stops it at once. The service manager's stop timeout must be at
    /// least this long.
    ///
    #[serde(default)]
    pub drain_timeout: u32,
    ///
    /// Packets queued for one connection's socket before further relayed
    /// ones are dropped, from 1 to 4096.
    ///
    /// Counted as `dropped_packets{reason="switch-queue-full"}`. A burst of
    /// video above about 6 Mbps (1080p) can overflow the default; each
    /// queued packet can hold up to 64 KiB of memory.
    ///
    #[serde(default = "Server::relay_queue_size")]
    pub relay_queue_size: usize,
}

impl Server {
    pub fn get_interface_addrs(&self) -> Vec<InterfaceAddr> {
        self.interfaces
            .iter()
            .map(|item| match item {
                Interface::Tcp {
                    listen, external, ..
                } => InterfaceAddr {
                    addr: *listen,
                    external: *external,
                    transport: Transport::Tcp,
                },
                Interface::Udp {
                    listen, external, ..
                } => InterfaceAddr {
                    addr: *listen,
                    external: *external,
                    transport: Transport::Udp,
                },
            })
            .collect()
    }
}

impl Server {
    fn realm() -> String {
        "localhost".to_string()
    }

    fn port_range() -> PortRange {
        PortRange::default()
    }

    fn max_threads() -> usize {
        num_cpus::get()
    }

    fn max_lifetime() -> u32 {
        MAX_SESSION_LIFETIME as u32
    }

    fn relay_queue_size() -> usize {
        crate::server::QUEUE_SIZE
    }
}

impl Default for Server {
    fn default() -> Self {
        Self {
            realm: Self::realm(),
            interfaces: Default::default(),
            port_range: Self::port_range(),
            max_threads: Self::max_threads(),
            max_allocations_per_user: 0,
            max_allocations_per_ip: 0,
            strict_allocate_mismatch: false,
            max_lifetime: Self::max_lifetime(),
            max_unauthenticated_udp_sources: 0,
            drain_timeout: 0,
            relay_queue_size: Self::relay_queue_size(),
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct Hooks {
    #[serde(default = "Hooks::max_channel_size")]
    pub max_channel_size: usize,
    pub endpoint: String,
    #[serde(default)]
    pub ssl: Option<Ssl>,
    #[serde(default = "Hooks::timeout")]
    pub timeout: u32,
    ///
    /// Seconds a username the hook service refused is not asked about again,
    /// 0 to ask every time.
    ///
    /// Only gRPC `NOT_FOUND` counts, as the SDK server answers for an unknown
    /// user; no other status is remembered. The refusal then holds for every
    /// client, so the backend must answer `NOT_FOUND` about the user, not about
    /// the client's address. A user created in the backend meanwhile is
    /// refused until this runs out.
    ///
    #[serde(default)]
    pub unknown_user_ttl: u32,
    ///
    /// Most password lookups one client IP address may send to the hook
    /// service per second, 0 for no limit.
    ///
    /// Beyond it the request is refused as unknown. Clients behind one NAT
    /// share an address, so keep it well above what they need. An IPv6 /64
    /// counts as one address. Only 10000 addresses are tracked at a time; while
    /// that many are active within a second, further ones go unmetered.
    ///
    #[serde(default)]
    pub max_lookups_per_ip: u32,
}

impl Hooks {
    fn max_channel_size() -> usize {
        1024
    }

    fn timeout() -> u32 {
        5
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct Api {
    ///
    /// rpc server listen
    ///
    /// This option specifies the rpc server binding address used to control
    /// the turn server.
    ///
    #[serde(default = "Api::bind")]
    pub listen: SocketAddr,
    #[serde(default)]
    pub ssl: Option<Ssl>,
    #[serde(default = "Api::timeout")]
    pub timeout: u32,
}

impl Api {
    fn bind() -> SocketAddr {
        "127.0.0.1:3000"
            .parse()
            .expect("Invalid default API bind address")
    }

    fn timeout() -> u32 {
        5
    }
}

impl Default for Api {
    fn default() -> Self {
        Self {
            timeout: Self::timeout(),
            listen: Self::bind(),
            ssl: None,
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct Prometheus {
    ///
    /// prometheus server listen
    ///
    /// This option specifies the prometheus server binding address used to expose
    /// the metrics.
    ///
    #[serde(default = "Prometheus::bind")]
    pub listen: SocketAddr,
    ///
    /// ssl configuration
    ///
    /// This option specifies the ssl configuration for the prometheus server.
    ///
    #[serde(default)]
    pub ssl: Option<Ssl>,
}

impl Prometheus {
    fn bind() -> SocketAddr {
        "127.0.0.1:9184"
            .parse()
            .expect("Invalid default Prometheus bind address")
    }
}

impl Default for Prometheus {
    fn default() -> Self {
        Self {
            listen: Self::bind(),
            ssl: None,
        }
    }
}

#[derive(Deserialize, Debug, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl FromStr for LogLevel {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value {
            "trace" => Self::Trace,
            "debug" => Self::Debug,
            "info" => Self::Info,
            "warn" => Self::Warn,
            "error" => Self::Error,
            _ => return Err(format!("unknown log level: {value}")),
        })
    }
}

impl Default for LogLevel {
    fn default() -> Self {
        Self::Info
    }
}

impl From<LogLevel> for log::LevelFilter {
    fn from(val: LogLevel) -> Self {
        match val {
            LogLevel::Error => log::LevelFilter::Error,
            LogLevel::Debug => log::LevelFilter::Debug,
            LogLevel::Trace => log::LevelFilter::Trace,
            LogLevel::Warn => log::LevelFilter::Warn,
            LogLevel::Info => log::LevelFilter::Info,
        }
    }
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct Log {
    ///
    /// log level
    ///
    /// An enum representing the available verbosity levels of the logger.
    ///
    #[serde(default)]
    pub level: LogLevel,
    /// log to stdout
    ///
    /// This option can be used to log to stdout.
    ///
    #[serde(default = "Log::stdout")]
    pub stdout: bool,
    /// log to file directory
    ///
    /// This option can be used to log to a file directory.
    ///
    #[serde(default)]
    pub file_directory: Option<String>,
    ///
    /// Seconds between the `stats` lines in the log, 0 for none.
    ///
    /// A line holds the gauges and the change of the counters since the previous line, under the
    /// names the prometheus exporter uses, so the figures can be read from the log without a
    /// `[prometheus]` section.
    ///
    #[serde(default)]
    pub stats_interval: u32,
}

impl Log {
    fn stdout() -> bool {
        true
    }
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct Auth {
    ///
    /// static user password
    ///
    /// This option can be used to specify the static identity authentication
    /// information used by the turn server for verification.
    ///
    /// Note: this is a high-priority authentication method, turn The server will
    /// try to use static authentication first, and then use external control
    /// service authentication.
    ///
    #[serde(default)]
    pub static_credentials: HashMap<String, String>,
    ///
    /// Static authentication key value (string) that applies only to the TURN
    /// REST API.
    ///
    /// If set, the turn server will not request external services via the HTTP
    /// Hooks API to obtain the key.
    ///
    pub static_auth_secret: Option<String>,
    ///
    /// Refuse Allocate when the timestamp in a TURN REST username has passed.
    ///
    /// Only Allocate is checked, so calls already running are not cut off.
    ///
    #[serde(default)]
    pub static_auth_secret_expiry: bool,
    #[serde(default)]
    pub enable_hooks_auth: bool,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct Config {
    #[serde(default)]
    pub server: Server,
    #[serde(default)]
    pub api: Option<Api>,
    #[serde(default)]
    pub prometheus: Option<Prometheus>,
    #[serde(default)]
    pub hooks: Option<Hooks>,
    #[serde(default)]
    pub log: Log,
    #[serde(default)]
    pub auth: Auth,
}

#[derive(Parser, Debug)]
#[command(
    about = env!("CARGO_PKG_DESCRIPTION"),
    version = env!("CARGO_PKG_VERSION"),
    author = env!("CARGO_PKG_AUTHORS"),
)]
struct Cli {
    ///
    /// Specify the configuration file path
    ///
    /// Example: turn-server --config /etc/turn-rs/config.toml
    ///
    #[arg(long, short)]
    config: String,
}

impl Config {
    ///
    /// Load configure from config file and command line parameters.
    ///
    /// Load command line parameters, if the configuration file path is specified,
    /// the configuration is read from the configuration file, otherwise the
    /// default configuration is used.
    ///
    pub fn load() -> Result<Self> {
        let config = toml::from_str::<Self>(&read_to_string(&Cli::parse().config)?)?;
        config.validate()?;

        Ok(config)
    }

    /// Reject values the server cannot honour.
    pub fn validate(&self) -> Result<()> {
        let max_lifetime = self.server.max_lifetime;
        if !(DEFAULT_SESSION_LIFETIME as u32..=MAX_SESSION_LIFETIME as u32).contains(&max_lifetime)
        {
            bail!("server.max-lifetime must be from 600 to 3600, got {max_lifetime}");
        }

        let relay_queue_size = self.server.relay_queue_size;
        if !(1..=4096).contains(&relay_queue_size) {
            bail!("server.relay-queue-size must be from 1 to 4096, got {relay_queue_size}");
        }

        Ok(())
    }
}
