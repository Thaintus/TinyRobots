use std::process::ExitCode;

use clap::Parser;

use tinyrobots::cli::{run_cli, Cli};

fn main() -> ExitCode {
    let cli = Cli::parse();

    // I/O-bound bot: 1 worker on 1 vCPU (max 2), compact thread stacks and small blocking pool keep RSS low.
    // Override with TOKIO_WORKER_THREADS if needed.
    let workers = std::env::var("TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().min(2))
                .unwrap_or(1)
        });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(4)
        .thread_stack_size(1024 * 1024)
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let code = rt.block_on(run_cli(cli));
    ExitCode::from(code as u8)
}
