use std::{sync::Arc, time::Duration};

use dendrophylax::{
    domain::job::{Job, JobKind, JobStatus, NewJob},
    storage::Store,
    worker::{ExecutionError, Executor, Worker},
};
use serde_json::json;
use tokio::sync::watch;

struct SuccessfulExecutor;

impl Executor for SuccessfulExecutor {
    async fn execute(&self, _job: &Job) -> Result<(), ExecutionError> {
        Ok(())
    }
}

struct FailingExecutor;

impl Executor for FailingExecutor {
    async fn execute(&self, _job: &Job) -> Result<(), ExecutionError> {
        Err(ExecutionError::new("simulated execution failure"))
    }
}

#[tokio::test]
async fn worker_succeeds_a_job() {
    let store = Arc::new(Store::memory().await.expect("failed to create store"));

    let created = store
        .create_job(NewJob::new(
            JobKind::Deploy,
            json!({
                "app": "flowerpress"
            }),
        ))
        .await
        .expect("failed to create job");

    let worker = Worker::new(Arc::clone(&store), SuccessfulExecutor);

    let processed = worker
        .run_once()
        .await
        .expect("worker failed")
        .expect("worker found no job");

    assert_eq!(processed.id, created.id);

    assert_eq!(processed.status, JobStatus::Succeeded);
}

#[tokio::test]
async fn worker_fails_a_job_when_execution_fails() {
    let store = Arc::new(Store::memory().await.expect("failed to create store"));

    let created = store
        .create_job(NewJob::new(
            JobKind::Deploy,
            json!({
                "app": "flowerpress"
            }),
        ))
        .await
        .expect("failed to create job");

    let worker = Worker::new(Arc::clone(&store), FailingExecutor);

    let processed = worker
        .run_once()
        .await
        .expect("worker failed")
        .expect("worker found no job");

    assert_eq!(processed.id, created.id);

    assert_eq!(processed.status, JobStatus::Failed);

    assert_eq!(
        processed.last_error.as_deref(),
        Some("simulated execution failure")
    );
}

#[tokio::test]
async fn worker_returns_none_when_queue_is_empty() {
    let store = Arc::new(Store::memory().await.expect("failed to create store"));

    let worker = Worker::new(Arc::clone(&store), SuccessfulExecutor);

    let processed = worker.run_once().await.expect("worker failed");

    assert!(processed.is_none());
}

#[tokio::test]
async fn worker_processes_jobs_until_shutdown() {
    let store = Arc::new(Store::memory().await.expect("failed to create store"));

    let first = store
        .create_job(NewJob::new(
            JobKind::Deploy,
            json!({
                "app": "flowerpress"
            }),
        ))
        .await
        .expect("failed to create first job");

    let second = store
        .create_job(NewJob::new(
            JobKind::Deploy,
            json!({
                "app": "microgarden"
            }),
        ))
        .await
        .expect("failed to create second job");

    let worker = Worker::new(Arc::clone(&store), SuccessfulExecutor)
        .with_poll_interval(Duration::from_millis(10));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let worker_future = worker.run(shutdown_rx);

    let shutdown_future = async {
        loop {
            let first_job = store
                .find_job(first.id)
                .await
                .expect("failed to find first job")
                .expect("first job disappeared");

            let second_job = store
                .find_job(second.id)
                .await
                .expect("failed to find second job")
                .expect("second job disappeared");

            if first_job.status == JobStatus::Succeeded && second_job.status == JobStatus::Succeeded
            {
                shutdown_tx.send(true).expect("failed to send shutdown");

                break;
            }

            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };

    let (worker_result, ()) = tokio::join!(worker_future, shutdown_future,);

    worker_result.expect("worker failed");
}

#[tokio::test]
async fn idle_worker_shuts_down_promptly() {
    let store = Arc::new(Store::memory().await.expect("failed to create store"));

    let worker = Worker::new(Arc::clone(&store), SuccessfulExecutor)
        .with_poll_interval(Duration::from_secs(60));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let worker_future = worker.run(shutdown_rx);

    let shutdown_future = async {
        tokio::time::sleep(Duration::from_millis(10)).await;

        shutdown_tx.send(true).expect("failed to send shutdown");
    };

    let result = tokio::time::timeout(Duration::from_millis(250), async {
        let (worker_result, ()) = tokio::join!(worker_future, shutdown_future,);

        worker_result
    })
    .await;

    assert!(result.is_ok(), "worker did not shut down promptly");

    result.expect("worker timed out").expect("worker failed");
}
