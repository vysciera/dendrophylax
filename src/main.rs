use std::sync::Arc;

use dendrophylax::{
    api::{self, AppState},
    config::Config,
    domain::job::Job,
    server::bind_socket,
    storage::Store,
    worker::{ExecutionError, Executor, JobContext, Outcome, Worker},
};
use tokio::sync::watch;

/// Placeholder until the host runtime lands.
struct NotYetImplemented;

impl Executor for NotYetImplemented {
    async fn execute(&self, job: Job, _ctx: JobContext) -> Result<Outcome, ExecutionError> {
        Err(ExecutionError::new(format!("{} jobs are not implemented yet", job.kind.as_str())))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    let config = Config::from_env()?;

    std::fs::create_dir_all(&config.state_dir)?;
    let store = Arc::new(Store::local(config.database_path()).await?);
    store.recover_interrupted_jobs().await?;

    let worker = Arc::new(
        Worker::new(Arc::clone(&store), NotYetImplemented)
            .with_concurrency(config.job_workers, config.heavy_jobs),
    );
    let state = AppState::new(Arc::clone(&store), worker.control());
    let listener = bind_socket(&config.socket, config.socket_group)?;
    tracing::info!(socket = %config.socket.display(), "dendrophylax listening");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let pool = tokio::spawn(Arc::clone(&worker).run(shutdown_rx));
    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    shutdown_tx.send(true)?;
    pool.await??;
    Ok(())
}
