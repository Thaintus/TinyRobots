use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use tinyrobots::cli::{run_cli, Cli};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(true)
        .try_init();

    // I/O-bound bot: 2 workers and a small blocking pool keep RSS low.
    // Override with TOKIO_WORKER_THREADS if needed.
    let workers = std::env::var("TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(2);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(8)
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let code = rt.block_on(run_cli(cli));
    ExitCode::from(code as u8)
}
