use std::env;

use foxy_scout::autoscale::{self, ScalerConfig};
use tokio::sync::watch;

const USAGE: &str = "Usage: foxy-scaler (configured via FSS_* environment variables)";

fn main() {
    if env::args().len() != 1 {
        eprintln!("foxy-scaler: {USAGE}");
        std::process::exit(1);
    }

    let config = match ScalerConfig::from_env() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("foxy-scaler: {err}");
            std::process::exit(1);
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("foxy-scaler: cannot initialize async runtime: {err}");
            std::process::exit(1);
        }
    };

    let result = runtime.block_on(async move {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        spawn_shutdown_signal(shutdown_tx);
        autoscale::run_scaler(config, shutdown_rx).await
    });

    if let Err(err) = result {
        eprintln!("foxy-scaler: {err}");
        std::process::exit(1);
    }
}

fn spawn_shutdown_signal(shutdown_tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        let _ = s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = shutdown_tx.send(true);
    });
}
