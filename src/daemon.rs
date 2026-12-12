//! The daemon: opens the store, connects to Docker, reconciles every stored
//! application, and serves the API until SIGTERM.

use std::{fs, os::unix::fs::PermissionsExt, sync::Arc, time::Duration};

use tokio::sync::watch;

use crate::{
    api::{self, AppState},
    caddy::CaddyClient,
    config::Config,
    docker::client::EngineClient,
    domain::job::{JobPayload, NewJob},
    layout::Layout,
    process::HostRunner,
    releases::Releases,
    runtime::{HostExecutor, Runtime, Settings},
    server::bind_socket,
    storage::{StorageError, Store},
    worker::{JobControl, Worker},
};

pub async fn run(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(&config.state_dir)?;
    fs::set_permissions(&config.state_dir, fs::Permissions::from_mode(0o700))?;
    let secret_box = crate::secretbox::SecretBox::load_or_create(&config.secret_key_file)?;
    let (store, migrated) = Store::local_encrypted(&config.database_path(), secret_box).await?;
    let store = Arc::new(store);
    if migrated > 0 {
        tracing::info!(migrated, "encrypted secrets stored before encryption at rest");
    }
    let _ = fs::set_permissions(config.database_path(), fs::Permissions::from_mode(0o600));
    let interrupted = store.recover_interrupted_jobs().await?;
    if interrupted > 0 {
        tracing::warn!(interrupted, "jobs interrupted by the last shutdown were marked failed");
    }

    let layout = Layout::new(&config.data_root, &config.docker_data_root);
    let runtime = Arc::new(Runtime::new(
        Arc::clone(&store),
        Arc::new(EngineClient::new(&config.docker_socket)),
        Arc::new(HostRunner::new(&config.docker_binary, layout.builds().join("cli"))),
        Arc::new(CaddyClient::new(&config.caddy_admin_socket)),
        layout.clone(),
        Settings::from_config(&config),
    ));
    let version = connect_with_retry(&runtime).await?;
    tracing::info!(docker = %version.version, api = %version.api_version, "connected to docker");

    let control = JobControl::new();
    let worker = Arc::new(
        Worker::new(Arc::clone(&store), HostExecutor::new(Arc::clone(&runtime)))
            .with_control(Arc::clone(&control))
            .with_concurrency(config.job_workers, config.heavy_jobs),
    );

    // Offline restart: the host is rebuilt from the stored specs alone.
    let apps = store.list_applications().await?;
    for app in &apps {
        store
            .enqueue_job(NewJob::new(JobPayload::Reconcile { app_id: app.id.clone(), restore_snapshot: None, retry: false }))
            .await?;
    }
    tracing::info!(applications = apps.len(), "queued boot reconcile");
    // Keep live applications routed while the boot reconcile checks them.
    if let Err(error) = runtime.seed_statuses().await {
        tracing::warn!(error = %error.message, "could not read application states");
    }
    if let Err(error) = runtime.refresh_routes().await {
        tracing::warn!(%error, "could not load Caddy routes at startup");
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let pool = tokio::spawn(Arc::clone(&worker).run(shutdown_rx.clone()));
    let events = tokio::spawn(Arc::clone(&runtime).watch_events(shutdown_rx.clone()));
    let backups = config.backup_interval.map(|interval| {
        tokio::spawn(periodic_backup(
            Arc::clone(&store),
            config.backup_dir.clone(),
            config.backup_retention,
            interval,
            shutdown_rx.clone(),
        ))
    });
    let cleanup = tokio::spawn(periodic_cleanup(
        Arc::clone(&store),
        Arc::clone(&control),
        config.cleanup_interval,
        shutdown_rx.clone(),
    ));

    let releases = Arc::new(Releases::new(layout, Arc::clone(&store)));
    let state = AppState::new(Arc::clone(&store), Arc::clone(&control))
        .with_host(Arc::clone(&runtime), releases)
        .with_max_upload(config.max_upload_bytes)
        .with_backups(config.backup_dir.clone(), config.backup_retention);
    let listener = bind_socket(&config.socket, config.socket_group)?;
    tracing::info!(socket = %config.socket.display(), "dendrophylax listening");

    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    tracing::info!("shutting down");
    shutdown_tx.send(true)?;
    pool.await??;
    let _ = events.await;
    let _ = cleanup.await;
    if let Some(backups) = backups {
        let _ = backups.await;
    }
    let _ = fs::remove_file(&config.socket);
    Ok(())
}

async fn connect_with_retry(runtime: &Runtime) -> Result<crate::docker::VersionInfo, String> {
    let mut last = String::new();
    for attempt in 0..30 {
        match runtime.connect().await {
            Ok(version) => return Ok(version),
            Err(error) if error.contains("needs") => return Err(error),
            Err(error) => {
                if attempt == 0 {
                    tracing::warn!(%error, "waiting for docker");
                }
                last = error;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
    Err(format!("docker is not reachable: {last}"))
}

/// Queues a cleanup every `interval`. Skips a round when other jobs are active.
async fn periodic_cleanup(store: Arc<Store>, control: Arc<JobControl>, interval: Duration, mut shutdown: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.changed() => return,
        }
        match store.enqueue_job(NewJob::new(JobPayload::Cleanup {})).await {
            Ok(_) => control.wake(),
            Err(StorageError::Conflict(_)) => tracing::debug!("cleanup skipped: other jobs are active"),
            Err(error) => tracing::warn!(%error, "could not queue cleanup"),
        }
    }
}

async fn periodic_backup(
    store: Arc<Store>,
    dir: std::path::PathBuf,
    retention: usize,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.changed() => return,
        }
        match crate::backup::create(&store, &dir, retention).await {
            Ok(backup) => tracing::info!(path = %backup.path, "database backup complete"),
            Err(error) => tracing::error!(%error, "database backup failed"),
        }
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}
