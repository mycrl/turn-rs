use std::{
    collections::HashMap,
    sync::LazyLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use axum::{
    Router,
    http::{StatusCode, header::CONTENT_TYPE},
    response::IntoResponse,
    routing::get,
};

use prometheus::{
    Encoder, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, TextEncoder,
    proto::{MetricFamily, MetricType},
    register_int_counter, register_int_counter_vec, register_int_gauge, register_int_gauge_vec,
};

use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::{
    config::{Config, Prometheus},
    service::{Transport, session::Identifier},
    statistics::{Counts, Number, Stats},
};

// The `register_int_counter` macro would be too long if written out in full,
// with too many line breaks after formatting, and this is wrapped directly into
// a macro again.
macro_rules! counter {
    ($prefix:expr, $operation:expr, $dst:expr) => {
        register_int_counter!(
            format!("{}_{}_{}", $prefix, $operation, $dst),
            format!("The {} amount of {} {}", $prefix, $dst, $operation)
        )
    };
}

pub static METRICS: LazyLock<Metrics> = LazyLock::new(Metrics::default);

impl Number for IntCounter {
    fn add(&self, value: usize) {
        self.inc_by(value as u64);
    }

    fn get(&self) -> usize {
        IntCounter::get(self) as usize
    }
}

impl Counts<IntCounter> {
    fn new(prefix: &str) -> Result<Self> {
        Ok(Self {
            received_bytes: counter!(prefix, "received", "bytes")?,
            send_bytes: counter!(prefix, "sent", "bytes")?,
            received_pkts: counter!(prefix, "received", "packets")?,
            send_pkts: counter!(prefix, "sent", "packets")?,
            error_pkts: counter!(prefix, "error", "packets")?,
        })
    }
}

/// The children of `dropped_packets`, resolved once so that counting a drop costs no label lookup
/// while the server is already short of CPU.
pub struct Dropped {
    pub udp_unauthenticated_limit: IntCounter,
    pub udp_source_queue_full: IntCounter,
    pub udp_oversized: IntCounter,
    pub switch_queue_full: IntCounter,
    pub switch_bytes_full: IntCounter,
    pub switch_no_receiver: IntCounter,
}

/// Summarized metrics data for Global/TCP/UDP.
pub struct Metrics {
    pub allocated: IntGauge,
    /// Live allocations by transport (`udp` or `tcp`) and the listening address of the interface,
    /// which tells a TLS interface from a plain TCP one.
    pub active_allocations: IntGaugeVec,
    /// Requests that failed authentication, by reason.
    pub auth_failures: IntCounterVec,
    /// Error responses sent, by STUN error code.
    pub error_responses: IntCounterVec,
    /// Packets dropped without an answer, by reason.
    pub dropped_packets: IntCounterVec,
    pub dropped: Dropped,
    /// TLS handshakes by result: `ok`, `failed` or `timeout`.
    pub tls_handshakes: IntCounterVec,
    /// `notAfter` of the certificate an interface serves, as a unix time.
    pub tls_certificate_not_after: IntGaugeVec,
    /// Certificate loads on SIGHUP by result: `ok` or `error` (the old certificate stays).
    pub tls_certificate_reloads: IntCounterVec,
    pub total: Counts<IntCounter>,
    pub tcp: Counts<IntCounter>,
    pub udp: Counts<IntCounter>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new().expect("Unable to initialize Prometheus metrics data!")
    }
}

impl Metrics {
    fn new() -> Result<Self> {
        let dropped_packets = register_int_counter_vec!(
            "dropped_packets",
            "Packets dropped without an answer, by reason",
            &["reason"]
        )?;

        let tls_handshakes =
            register_int_counter_vec!("tls_handshakes", "TLS handshakes by result", &["result"])?;

        let tls_certificate_reloads = register_int_counter_vec!(
            "tls_certificate_reloads",
            "TLS certificate reloads on SIGHUP by result",
            &["result"]
        )?;

        // Every series is created now, so a scrape reads 0 rather than nothing.
        for result in ["ok", "failed", "timeout"] {
            tls_handshakes.with_label_values(&[result]);
        }

        for result in ["ok", "error"] {
            tls_certificate_reloads.with_label_values(&[result]);
        }

        Ok(Self {
            dropped: Dropped {
                udp_unauthenticated_limit: dropped_packets
                    .with_label_values(&["udp-unauthenticated-limit"]),
                udp_source_queue_full: dropped_packets
                    .with_label_values(&["udp-source-queue-full"]),
                udp_oversized: dropped_packets.with_label_values(&["udp-oversized"]),
                switch_queue_full: dropped_packets.with_label_values(&["switch-queue-full"]),
                switch_bytes_full: dropped_packets.with_label_values(&["switch-bytes-full"]),
                switch_no_receiver: dropped_packets.with_label_values(&["switch-no-receiver"]),
            },
            dropped_packets,
            tls_handshakes,
            tls_certificate_reloads,
            tls_certificate_not_after: register_int_gauge_vec!(
                "tls_certificate_not_after_seconds",
                "Unix time at which the certificate an interface serves expires",
                &["interface"]
            )?,
            active_allocations: register_int_gauge_vec!(
                "active_allocations",
                "Live allocations by transport and interface",
                &["transport", "interface"]
            )?,
            total: Counts::new("total")?,
            tcp: Counts::new("tcp")?,
            udp: Counts::new("udp")?,
            allocated: register_int_gauge!(
                "allocated",
                "The number of allocated ports, count = 16383"
            )?,
            auth_failures: register_int_counter_vec!(
                "auth_failures",
                "Requests that failed authentication, by reason; every client's first request counts as no-integrity",
                &["reason"]
            )?,
            error_responses: register_int_counter_vec!(
                "error_responses",
                "Error responses sent, by STUN error code",
                &["code"]
            )?,
        })
    }

    /// The gauge of live allocations on the interface the 5-tuple arrived at.
    pub fn allocations(&self, id: &Identifier) -> IntGauge {
        self.active_allocations.with_label_values(&[
            match id.transport {
                Transport::Udp => "udp",
                Transport::Tcp => "tcp",
            },
            &id.interface.to_string(),
        ])
    }

    pub fn add(&self, transport: Transport, payload: &Stats) {
        self.total.add(payload);

        if transport == Transport::Tcp {
            self.tcp.add(payload);
        } else {
            self.udp.add(payload);
        }
    }
}

/// Generate prometheus metrics data that externally needs to be exposed to
/// the `/metrics` route.
fn generate_metrics(buf: &mut Vec<u8>) -> Result<()> {
    TextEncoder::new().encode(&prometheus::gather(), buf)?;

    Ok(())
}

/// The exporter is optional: when it cannot start (the port is taken, the certificate cannot be
/// read) or stops, it logs the error and the TURN server carries on without it.
pub async fn start_server(config: Config) -> Result<()> {
    let Some(config) = config.prometheus else {
        return std::future::pending().await;
    };

    if let Err(e) = serve(config).await {
        log::error!("prometheus server stopped, the metrics are not exposed: {e:#}");
    }

    std::future::pending().await
}

async fn serve(config: Prometheus) -> Result<()> {
    // The metrics register on first use; do it before the first scrape.
    LazyLock::force(&METRICS);

    let mut metrics_bytes = Vec::with_capacity(4096);

    let app = Router::new().route(
        "/metrics",
        get(|| async move {
            metrics_bytes.clear();

            if generate_metrics(&mut metrics_bytes).is_err() {
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            } else {
                ([(CONTENT_TYPE, "text/plain")], metrics_bytes).into_response()
            }
        }),
    );

    #[cfg(feature = "ssl")]
    if let Some(ssl) = &config.ssl {
        let server = axum_server::bind_rustls(
            config.listen,
            axum_server::tls_rustls::RustlsConfig::from_pem_chain_file(
                ssl.certificate_chain.clone(),
                ssl.private_key.clone(),
            )
            .await?,
        );

        log::info!("prometheus server listening={:?}", config.listen);

        server.serve(app.into_make_service()).await?;
        return Ok(());
    }

    log::info!("prometheus server listening={:?}", config.listen);

    axum_server::bind(config.listen)
        .serve(app.into_make_service())
        .await?;

    Ok(())
}

/// Logs a `stats` line every `interval` seconds, so the figures can be read from the log when
/// nothing scrapes the exporter.
pub async fn log_stats(interval: u32) -> Result<()> {
    LazyLock::force(&METRICS);

    let period = Duration::from_secs(interval as u64);
    let mut ticker = interval_at(Instant::now() + period, period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut last = HashMap::new();

    loop {
        ticker.tick().await;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |it| it.as_secs_f64());

        log::info!("{}", stats_line(&prometheus::gather(), &mut last, now));
    }
}

/// A `stats` line under the names the exporter uses: every gauge as it is, every counter as its
/// change since the previous line (left out when there is none), and the expiry of a certificate
/// as the days it has left.
fn stats_line(families: &[MetricFamily], last: &mut HashMap<String, f64>, now: f64) -> String {
    let mut line = String::from("stats");

    for family in families {
        let name = family.name();

        for metric in family.get_metric() {
            let labels = metric
                .get_label()
                .iter()
                .map(|it| format!("{}=\"{}\"", it.name(), it.value()))
                .collect::<Vec<_>>()
                .join(",");

            let labels = if labels.is_empty() {
                String::new()
            } else {
                format!("{{{labels}}}")
            };

            match family.get_field_type() {
                MetricType::GAUGE => {
                    let value = metric.get_gauge().value();

                    if name == "tls_certificate_not_after_seconds" {
                        let days = ((value - now) / 86400.0).floor();
                        line.push_str(&format!(" tls_certificate_days_left{labels}={days}"));
                    } else {
                        line.push_str(&format!(" {name}{labels}={value}"));
                    }
                }
                MetricType::COUNTER => {
                    let value = metric.get_counter().value();
                    let change =
                        value - last.insert(format!("{name}{labels}"), value).unwrap_or(0.0);

                    if change != 0.0 {
                        line.push_str(&format!(" {name}{labels}=+{change}"));
                    }
                }
                _ => {}
            }
        }
    }

    line
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use prometheus::{IntCounterVec, IntGauge, IntGaugeVec, Opts, Registry};

    use super::stats_line;

    struct Fixture {
        registry: Registry,
        errors: IntCounterVec,
        allocated: IntGauge,
        expiry: IntGaugeVec,
        last: HashMap<String, f64>,
    }

    impl Fixture {
        fn new() -> Self {
            let registry = Registry::new();
            let errors =
                IntCounterVec::new(Opts::new("error_responses", "errors"), &["code"]).unwrap();
            let allocated = IntGauge::new("allocated", "allocated").unwrap();
            let expiry = IntGaugeVec::new(
                Opts::new("tls_certificate_not_after_seconds", "expiry"),
                &["interface"],
            )
            .unwrap();

            registry.register(Box::new(errors.clone())).unwrap();
            registry.register(Box::new(allocated.clone())).unwrap();
            registry.register(Box::new(expiry.clone())).unwrap();

            Self {
                registry,
                errors,
                allocated,
                expiry,
                last: HashMap::new(),
            }
        }

        fn line(&mut self, now: f64) -> String {
            stats_line(&self.registry.gather(), &mut self.last, now)
        }
    }

    // A counter shows what it counted since the line before, and nothing when that is zero.
    #[test]
    fn counters_show_the_change_since_the_last_line_and_zeros_are_left_out() {
        let mut fixture = Fixture::new();
        fixture.errors.with_label_values(&["486"]).inc_by(2);
        fixture.errors.with_label_values(&["437"]);

        let first = fixture.line(0.0);
        assert!(first.starts_with("stats "), "{first}");
        assert!(
            first.contains("error_responses{code=\"486\"}=+2"),
            "{first}"
        );
        assert!(!first.contains("437"), "{first}");

        let second = fixture.line(0.0);
        assert!(!second.contains("error_responses"), "{second}");

        fixture.errors.with_label_values(&["486"]).inc();
        let third = fixture.line(0.0);
        assert!(
            third.contains("error_responses{code=\"486\"}=+1"),
            "{third}"
        );
    }

    // A gauge is a level, not a change: it is shown as it is, zero included.
    #[test]
    fn gauges_show_their_value_on_every_line() {
        let mut fixture = Fixture::new();

        assert!(fixture.line(0.0).contains(" allocated=0"));

        fixture.allocated.set(3);
        assert!(fixture.line(0.0).contains(" allocated=3"));
        assert!(fixture.line(0.0).contains(" allocated=3"));
    }

    // The exporter says when a certificate expires; the log says how long it has left.
    #[test]
    fn a_certificate_expiry_shows_as_the_days_left() {
        let mut fixture = Fixture::new();
        fixture
            .expiry
            .with_label_values(&["0.0.0.0:5349"])
            .set(1_000_000 + 10 * 86_400 + 100);

        let line = fixture.line(1_000_000.0);

        assert!(
            line.contains("tls_certificate_days_left{interface=\"0.0.0.0:5349\"}=10"),
            "{line}"
        );
        assert!(!line.contains("not_after"), "{line}");

        fixture
            .expiry
            .with_label_values(&["0.0.0.0:5349"])
            .set(1_000_000 - 3 * 86_400 - 100);
        assert!(fixture.line(1_000_000.0).contains("}=-4"));
    }
}
