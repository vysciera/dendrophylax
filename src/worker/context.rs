use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::{Notify, watch};
use uuid::Uuid;

use crate::{
    domain::job::{EventLevel, JobResult},
    storage::Store,
};

use super::ExecutionError;

/// Shared between the API and the worker pool: wakes idle workers when a job is
/// queued, and delivers cancellation to running jobs.
#[derive(Default)]
pub struct JobControl {
    cancels: Mutex<HashMap<Uuid, watch::Sender<bool>>>,
    wake: Notify,
    shutting_down: AtomicBool,
}

impl JobControl {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Wakes idle workers so a newly queued job starts without waiting for a poll.
    pub fn wake(&self) {
        self.wake.notify_waiters();
    }

    pub(crate) async fn woken(&self) {
        self.wake.notified().await;
    }

    /// Signals a running job to stop. Returns whether the job was running here.
    pub fn cancel(&self, id: Uuid) -> bool {
        let cancels = self.cancels.lock().expect("cancel map poisoned");
        match cancels.get(&id) {
            Some(sender) => {
                let _ = sender.send(true);
                true
            }
            None => false,
        }
    }

    pub(crate) fn register(&self, id: Uuid) -> watch::Receiver<bool> {
        let (sender, receiver) = watch::channel(self.shutting_down());
        self.cancels
            .lock()
            .expect("cancel map poisoned")
            .insert(id, sender);
        receiver
    }

    pub(crate) fn unregister(&self, id: Uuid) {
        self.cancels.lock().expect("cancel map poisoned").remove(&id);
    }

    pub(crate) fn shut_down(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        for sender in self.cancels.lock().expect("cancel map poisoned").values() {
            let _ = sender.send(true);
        }
        self.wake.notify_waiters();
    }

    pub fn shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }
}

/// Handed to an executor: reports progress and carries the cancellation signal.
/// Reporting is best-effort; a failed write is logged, not fatal to the job.
#[derive(Clone)]
pub struct JobContext {
    store: Arc<Store>,
    job_id: Uuid,
    cancel: watch::Receiver<bool>,
    _detached: Option<Arc<watch::Sender<bool>>>,
}

impl JobContext {
    pub fn new(store: Arc<Store>, job_id: Uuid, cancel: watch::Receiver<bool>) -> Self {
        Self {
            store,
            job_id,
            cancel,
            _detached: None,
        }
    }

    /// A context whose cancellation never fires, for running operations outside the pool.
    pub fn detached(store: Arc<Store>, job_id: Uuid) -> Self {
        let (sender, receiver) = watch::channel(false);
        let mut context = Self::new(store, job_id, receiver);
        context._detached = Some(Arc::new(sender));
        context
    }

    pub fn job_id(&self) -> Uuid {
        self.job_id
    }

    /// Moves the job to a new stage, with a message.
    pub async fn stage(&self, stage: &str, message: impl Into<String>) {
        let message = message.into();
        if let Err(error) = self
            .store
            .update_job_stage(self.job_id, stage.to_string(), message)
            .await
        {
            tracing::warn!(%error, job = %self.job_id, "failed to record job stage");
        }
    }

    pub async fn info(&self, stage: &str, message: impl Into<String>) {
        self.event(EventLevel::Info, stage, message.into()).await;
    }

    pub async fn error(&self, stage: &str, message: impl Into<String>) {
        self.event(EventLevel::Error, stage, message.into()).await;
    }

    /// Records a line of command output (a build, a pull).
    pub async fn output(&self, stage: &str, line: impl Into<String>) {
        self.event(EventLevel::Output, stage, line.into()).await;
    }

    async fn event(&self, level: EventLevel, stage: &str, message: String) {
        if let Err(error) = self
            .store
            .add_job_event(self.job_id, level, stage.to_string(), message)
            .await
        {
            tracing::warn!(%error, job = %self.job_id, "failed to record job event");
        }
    }

    pub async fn set_result(&self, result: JobResult) {
        if let Err(error) = self.store.set_job_result(self.job_id, result).await {
            tracing::warn!(%error, job = %self.job_id, "failed to record job result");
        }
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    /// Returns `Err(cancelled)` if the job has been asked to stop.
    pub fn check(&self) -> Result<(), ExecutionError> {
        if self.is_cancelled() {
            Err(ExecutionError::cancelled())
        } else {
            Ok(())
        }
    }

    /// Resolves once the job is asked to stop.
    pub async fn cancelled(&self) {
        let mut cancel = self.cancel.clone();
        loop {
            if *cancel.borrow() {
                return;
            }
            if cancel.changed().await.is_err() {
                // The sender is gone: no cancellation will ever arrive.
                std::future::pending::<()>().await;
            }
        }
    }
}
