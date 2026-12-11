#![allow(dead_code)]

use std::sync::Arc;

use dendrophylax::{domain::job::{JobPayload, NewJob}, storage::Store};

pub const APP_A: &str = "app_aaaaaaaaaaaaaaaaaaaaaaaa";
pub const APP_B: &str = "app_bbbbbbbbbbbbbbbbbbbbbbbb";

pub async fn store() -> Arc<Store> {
    Arc::new(Store::memory().await.expect("failed to create test database"))
}

pub fn reconcile(app: &str) -> NewJob {
    NewJob::new(JobPayload::Reconcile { app_id: app.into(), restore_snapshot: None })
}

pub fn restart(app: &str) -> NewJob {
    NewJob::new(JobPayload::Restart { app_id: app.into() })
}

pub fn cleanup() -> NewJob {
    NewJob::new(JobPayload::Cleanup {})
}
