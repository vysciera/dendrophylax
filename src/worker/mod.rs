mod error;

pub use error::{ExecutionError, WorkerError};

use std::{sync::Arc, time::Duration};

use tokio::sync::watch;

use crate::{domain::job::Job, storage::Store};

use std::future::Future;
pub trait Executor {
    fn execute(&self, job: &Job) -> impl Future<Output = Result<(), ExecutionError>> + Send;
}

pub struct Worker<E> {
    store: Arc<Store>,
    executor: E,
    poll_interval: Duration,
}

impl<E> Worker<E>
where
    E: Executor,
{
    pub fn new(store: Arc<Store>, executor: E) -> Self {
        Self {
            store,
            executor,
            poll_interval: Duration::from_secs(1),
        }
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub async fn run_once(&self) -> Result<Option<Job>, WorkerError> {
        let Some(job) = self.store.claim_next_job().await? else {
            return Ok(None);
        };

        match self.executor.execute(&job).await {
            Ok(()) => {
                let finished = self.store.succeed_job(job.id).await?;

                Ok(Some(finished))
            }

            Err(error) => {
                let finished = self.store.fail_job(job.id, error.to_string()).await?;

                Ok(Some(finished))
            }
        }
    }

    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) -> Result<(), WorkerError> {
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }

            let processed = self.run_once().await?;

            if processed.is_some() {
                continue;
            }

            tokio::select! {
                _ = tokio::time::sleep(self.poll_interval) => {}

                result = shutdown.changed() => {
                    match result {
                        Ok(()) if *shutdown.borrow() => {
                            return Ok(());
                        }

                        Ok(()) => {}

                        Err(_) => {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}
