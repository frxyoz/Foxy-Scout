use foxy_scout::worker::{self, WorkerConfig};
use tokio::sync::watch;

fn main() {
    let config = match WorkerConfig::from_env() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("foxy-worker: {err}");
            std::process::exit(1);
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("foxy-worker: cannot initialize async runtime: {err}");
            std::process::exit(1);
        }
    };

    let result = runtime.block_on(async move {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let signal_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = signal_tx.send(true);
            }
        });
        worker::run_worker(config, shutdown_rx).await
    });

    match result {
        Ok(_) => {}
        Err(err) => {
            eprintln!("foxy-worker: {err}");
            std::process::exit(1);
        }
    }
}
