//! The worker pool: claims queued jobs under the locking rules in
//! [`crate::storage`], runs them through an [`Executor`], and records the outcome.

mod context;

pub use context::{JobContext, JobControl};

use std::{future::Future, sync::Arc, time::Duration};

use thiserror::Error;
use tokio::{sync::watch, task::JoinSet};

use crate::{
    domain::job::{Job, JobResult, JobStatus},
    storage::{StorageError, Store},
};

/// What a finished job reports.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub message: String,
    pub result: Option<JobResult>,
}

impl Outcome {
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            result: None,
        }
    }

    pub fn with_result(mut self, result: JobResult) -> Self {
        self.result = Some(result);
        self
    }
}

#[derive(Debug, Error, Clone, PartialEq)]
#[error("{message}")]
pub struct ExecutionError {
    pub message: String,
    /// Partial results to keep on the failed job (e.g. the deployment record).
    pub result: Option<Box<JobResult>>,
    pub cancelled: bool,
}

impl ExecutionError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            result: None,
            cancelled: false,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            message: "cancelled".into(),
            result: None,
            cancelled: true,
        }
    }

    pub fn with_result(mut self, result: JobResult) -> Self {
        self.result = Some(Box::new(result));
        self
    }
}

impl From<StorageError> for ExecutionError {
    fn from(error: StorageError) -> Self {
        Self::new(error.to_string())
    }
}

#[derive(Debug, Error)]
pub enum WorkerError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
}

pub trait Executor: Send + Sync + 'static {
    fn execute(
        &self,
        job: Job,
        context: JobContext,
    ) -> impl Future<Output = Result<Outcome, ExecutionError>> + Send;
}

pub struct Worker<E> {
    store: Arc<Store>,
    executor: Arc<E>,
    control: Arc<JobControl>,
    poll_interval: Duration,
    workers: usize,
    heavy_cap: usize,
    keep_jobs: usize,
    keep_events: usize,
}

impl<E: Executor> Worker<E> {
    pub fn new(store: Arc<Store>, executor: E) -> Self {
        Self {
            store,
            executor: Arc::new(executor),
            control: JobControl::new(),
            poll_interval: Duration::from_secs(1),
            workers: 2,
            heavy_cap: 1,
            keep_jobs: 5000,
            keep_events: 5000,
        }
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    /// How many jobs may run at once, and how many of those may be heavy.
    pub fn with_concurrency(mut self, workers: usize, heavy_cap: usize) -> Self {
        self.workers = workers.clamp(1, 16);
        self.heavy_cap = heavy_cap.max(1);
        self
    }

    pub fn with_control(mut self, control: Arc<JobControl>) -> Self {
        self.control = control;
        self
    }

    pub fn with_retention(mut self, keep_jobs: usize, keep_events: usize) -> Self {
        self.keep_jobs = keep_jobs.max(100);
        self.keep_events = keep_events.max(100);
        self
    }

    pub fn control(&self) -> Arc<JobControl> {
        Arc::clone(&self.control)
    }

    /// Claims and runs one job, if one may start now.
    pub async fn run_once(&self) -> Result<Option<Job>, WorkerError> {
        let Some(job) = self.store.claim_next_job(self.heavy_cap).await? else {
            return Ok(None);
        };

        let cancel = self.control.register(job.id);
        let context = JobContext::new(Arc::clone(&self.store), job.id, cancel);
        let executor = Arc::clone(&self.executor);
        let claimed = job.clone();

        // Run on its own task so a panic fails this job instead of the worker.
        let outcome = tokio::spawn(async move { executor.execute(claimed, context).await }).await;
        self.control.unregister(job.id);

        let latest = self.store.find_job(job.id).await?;
        let cancel_requested = latest.as_ref().is_some_and(|job| job.cancel_requested);

        let finished = match outcome {
            Ok(Ok(outcome)) => {
                if let Some(result) = outcome.result {
                    self.store.set_job_result(job.id, result).await?;
                }
                let message = if outcome.message.trim().is_empty() {
                    "job completed".to_string()
                } else {
                    outcome.message
                };
                self.store.succeed_job(job.id, &message).await?
            }
            Ok(Err(error)) => {
                if let Some(result) = error.result.clone() {
                    self.store.set_job_result(job.id, *result).await?;
                }
                if cancel_requested && (error.cancelled || !self.control.shutting_down()) {
                    self.store.cancel_running_job(job.id, "cancelled").await?
                } else if error.cancelled && self.control.shutting_down() {
                    self.store
                        .fail_job(job.id, "dendrophylax shut down before the job finished")
                        .await?
                } else {
                    self.store.fail_job(job.id, error.message).await?
                }
            }
            Err(join_error) => {
                let message = if join_error.is_panic() {
                    "job panicked".to_string()
                } else {
                    format!("job task failed: {join_error}")
                };
                self.store.fail_job(job.id, message).await?
            }
        };

        if let Err(error) = self.store.prune_jobs(self.keep_jobs, self.keep_events).await {
            tracing::warn!(%error, "failed to prune job history");
        }
        debug_assert!(!finished.status.is_active());
        if finished.status == JobStatus::Failed {
            tracing::warn!(job = %finished.id, kind = finished.kind.as_str(), error = ?finished.error, "job failed");
        } else {
            tracing::info!(job = %finished.id, kind = finished.kind.as_str(), status = finished.status.as_str(), "job finished");
        }
        Ok(Some(finished))
    }

    /// Runs the worker pool until `shutdown` turns true. Running jobs are asked
    /// to stop, and the pool waits for them.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) -> Result<(), WorkerError> {
        let mut pool = JoinSet::new();
        for _ in 0..self.workers {
            let worker = Arc::clone(&self);
            let shutdown = shutdown.clone();
            pool.spawn(async move { worker.worker_loop(shutdown).await });
        }

        loop {
            if *shutdown.borrow() {
                break;
            }
            if shutdown.changed().await.is_err() {
                break;
            }
        }
        self.control.shut_down();
        while pool.join_next().await.is_some() {}
        Ok(())
    }

    async fn worker_loop(&self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                return;
            }
            let processed = match self.run_once().await {
                Ok(job) => job.is_some(),
                Err(error) => {
                    tracing::error!(%error, "worker failed to process a job");
                    false
                }
            };
            if processed {
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(self.poll_interval) => {}
                _ = self.control.woken() => {}
                result = shutdown.changed() => {
                    if result.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    }
}
