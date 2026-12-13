mod logger;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use turn_server::{Control, config::Config};

fn main() -> anyhow::Result<()> {
    let config = Config::load()?;

    logger::init(&config)?;

    if config.server.interfaces.is_empty() {
        log::warn!(
            "No interfaces are bound, no features are enabled, it's just a program without any functionality :-)"
        );

        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(config.server.max_threads)
        .enable_all()
        .build()?
        .block_on(async {
            let control = Control::default();

            tokio::spawn(handle_signals(control.clone()));

            turn_server::start_server_with(config, control).await
        })
}

// SIGHUP reloads the TLS certificates; SIGTERM or SIGINT starts draining, and a second one
// stops the process at once.
#[cfg(unix)]
async fn handle_signals(control: Control) {
    use tokio::signal::unix::{SignalKind, signal};

    let (Ok(mut hangup), Ok(mut terminate), Ok(mut interrupt)) = (
        signal(SignalKind::hangup()),
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        log::error!("unable to listen for signals");

        return;
    };

    let mut draining = false;

    loop {
        tokio::select! {
            _ = hangup.recv() => {
                log::info!("SIGHUP: reloading tls certificates");

                control.reload_certificates();
            }
            _ = terminate.recv() => drain(&control, &mut draining),
            _ = interrupt.recv() => drain(&control, &mut draining),
        }
    }
}

#[cfg(not(unix))]
async fn handle_signals(control: Control) {
    let mut draining = false;

    while tokio::signal::ctrl_c().await.is_ok() {
        drain(&control, &mut draining);
    }
}

fn drain(control: &Control, draining: &mut bool) {
    if *draining {
        log::warn!("second signal, stopping at once");

        std::process::exit(1);
    }

    *draining = true;

    log::info!("signal received, draining");

    control.drain();
}
