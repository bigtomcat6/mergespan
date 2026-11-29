//! Binary entrypoint: parse configuration, take the data-directory lock and
//! run the Tokio `LocalSet` service.
//!
//! Nothing here prints credential values, request bodies or raw paths of
//! credential files. Startup failures emit one redacted JSON diagnostic line
//! and exit non-zero so systemd's `Restart=on-failure` applies.

use clap::Parser;
use mergespan_runtime_native::config::{Cli, RuntimeConfig};
use mergespan_runtime_native::lock::DataDirLock;
use mergespan_runtime_native::platform::diagnostic;
use mergespan_runtime_native::service;

fn main() {
    let code = real_main();
    std::process::exit(code);
}

fn real_main() -> i32 {
    let cli = Cli::parse();
    let config = match RuntimeConfig::resolve(cli) {
        Ok(config) => config,
        Err(error) => {
            diagnostic(&serde_json::json!({
                "event": "startup_error",
                "message": error.to_string(),
            }));
            return 2;
        }
    };

    // The lock must come before SQLite is opened so a second instance cannot
    // touch the database at all.
    let lock = match DataDirLock::acquire(&config.data_dir) {
        Ok(lock) => lock,
        Err(error) => {
            diagnostic(&serde_json::json!({
                "event": "startup_error",
                "message": error.to_string(),
            }));
            return 3;
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            diagnostic(&serde_json::json!({
                "event": "startup_error",
                "message": "async runtime could not start",
            }));
            return 4;
        }
    };

    let result = runtime.block_on(async move {
        let shutdown = shutdown_signal();
        service::run(config, lock, shutdown).await
    });
    if let Err(error) = result {
        diagnostic(&serde_json::json!({
            "event": "fatal",
            "message": error.message(),
        }));
        return 1;
    }
    0
}

/// Resolves on the first `SIGTERM` or `SIGINT`. systemd sends `SIGTERM`.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        let mut interrupt = match signal(SignalKind::interrupt()) {
            Ok(signal) => signal,
            Err(_) => {
                terminate.recv().await;
                return;
            }
        };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
