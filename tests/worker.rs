mod common;

use std::{sync::Arc, time::Duration};

use common::*;
use dendrophylax::{
    domain::job::{Job, JobResult, JobStatus},
    domain::status::DataReset,
    worker::{ExecutionError, Executor, JobContext, Outcome, Worker},
};
use tokio::sync::watch;

struct Succeed;
impl Executor for Succeed {
    async fn execute(&self, _job: Job, ctx: JobContext) -> Result<Outcome, ExecutionError> {
        ctx.stage("working", "doing the work").await;
        Ok(Outcome::message("all done").with_result(JobResult {
            data_reset: Some(DataReset { snapshot_id: None, message: "x".into() }),
            ..JobResult::default()
        }))
    }
}

struct Fail;
impl Executor for Fail {
    async fn execute(&self, _job: Job, _ctx: JobContext) -> Result<Outcome, ExecutionError> {
        Err(ExecutionError::new("simulated execution failure"))
    }
}

struct Panic;
impl Executor for Panic {
    async fn execute(&self, _job: Job, _ctx: JobContext) -> Result<Outcome, ExecutionError> {
        panic!("boom")
    }
}

/// Waits until cancelled.
struct WaitForCancel;
impl Executor for WaitForCancel {
    async fn execute(&self, _job: Job, ctx: JobContext) -> Result<Outcome, ExecutionError> {
        ctx.cancelled().await;
        Err(ExecutionError::cancelled())
    }
}

#[tokio::test]
async fn worker_succeeds_a_job_and_keeps_its_result() {
    let store = store().await;
    let created = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    let worker = Worker::new(Arc::clone(&store), Succeed);
    let done = worker.run_once().await.unwrap().unwrap();
    assert_eq!(done.id, created.id);
    assert_eq!(done.status, JobStatus::Succeeded);
    assert_eq!(done.message, "all done");
    assert!(done.result.unwrap().data_reset.is_some());
}

#[tokio::test]
async fn worker_fails_a_job_when_execution_fails() {
    let store = store().await;
    store.enqueue_job(restart(APP_A)).await.unwrap();
    let worker = Worker::new(Arc::clone(&store), Fail);
    let done = worker.run_once().await.unwrap().unwrap();
    assert_eq!(done.status, JobStatus::Failed);
    assert_eq!(done.error.as_deref(), Some("simulated execution failure"));
}

#[tokio::test]
async fn a_panicking_job_fails_without_killing_the_worker() {
    let store = store().await;
    store.enqueue_job(restart(APP_A)).await.unwrap();
    store.enqueue_job(restart(APP_B)).await.unwrap();
    let worker = Worker::new(Arc::clone(&store), Panic);
    let first = worker.run_once().await.unwrap().unwrap();
    assert_eq!(first.status, JobStatus::Failed);
    assert_eq!(first.error.as_deref(), Some("job panicked"));
    assert!(worker.run_once().await.unwrap().is_some());
}

#[tokio::test]
async fn worker_returns_none_when_queue_is_empty() {
    let store = store().await;
    let worker = Worker::new(Arc::clone(&store), Succeed);
    assert!(worker.run_once().await.unwrap().is_none());
}

#[tokio::test]
async fn a_running_job_can_be_cancelled() {
    let store = store().await;
    let job = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    let worker = Arc::new(Worker::new(Arc::clone(&store), WaitForCancel));
    let control = worker.control();

    let running = tokio::spawn({
        let worker = Arc::clone(&worker);
        async move { worker.run_once().await }
    });
    // Wait until it is running, then cancel it the way the API does.
    loop {
        let current = store.find_job(job.id).await.unwrap().unwrap();
        if current.status == JobStatus::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    store.request_cancel(job.id).await.unwrap();
    assert!(control.cancel(job.id));

    let done = tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(done.status, JobStatus::Cancelled);
}

#[tokio::test]
async fn pool_processes_jobs_until_shutdown() {
    let store = store().await;
    let first = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    let second = store.enqueue_job(restart(APP_B)).await.unwrap().job;

    let worker = Arc::new(
        Worker::new(Arc::clone(&store), Succeed)
            .with_poll_interval(Duration::from_millis(10))
            .with_concurrency(2, 1),
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let pool = tokio::spawn(Arc::clone(&worker).run(shutdown_rx));

    loop {
        let a = store.find_job(first.id).await.unwrap().unwrap();
        let b = store.find_job(second.id).await.unwrap().unwrap();
        if a.status == JobStatus::Succeeded && b.status == JobStatus::Succeeded {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    shutdown_tx.send(true).unwrap();
    pool.await.unwrap().unwrap();
}

#[tokio::test]
async fn queued_jobs_wake_idle_workers() {
    let store = store().await;
    let worker = Arc::new(
        Worker::new(Arc::clone(&store), Succeed).with_poll_interval(Duration::from_secs(60)),
    );
    let control = worker.control();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let pool = tokio::spawn(Arc::clone(&worker).run(shutdown_rx));
    tokio::time::sleep(Duration::from_millis(20)).await;

    let job = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    control.wake();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if store.find_job(job.id).await.unwrap().unwrap().status == JobStatus::Succeeded {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("worker was not woken");
    shutdown_tx.send(true).unwrap();
    pool.await.unwrap().unwrap();
}

#[tokio::test]
async fn shutdown_interrupts_running_jobs_as_failures() {
    let store = store().await;
    let job = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    let worker = Arc::new(
        Worker::new(Arc::clone(&store), WaitForCancel).with_poll_interval(Duration::from_millis(10)),
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let pool = tokio::spawn(Arc::clone(&worker).run(shutdown_rx));
    loop {
        if store.find_job(job.id).await.unwrap().unwrap().status == JobStatus::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), pool).await.unwrap().unwrap().unwrap();
    let done = store.find_job(job.id).await.unwrap().unwrap();
    assert_eq!(done.status, JobStatus::Failed);
    assert!(done.error.unwrap().contains("shut down"));
}
