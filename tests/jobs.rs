mod common;

use common::*;
use dendrophylax::{
    domain::job::{EventLevel, JobKind, JobStatus},
    storage::{Store, StorageError},
};

#[tokio::test]
async fn creates_and_finds_a_job() {
    let store = store().await;
    let queued = store.enqueue_job(restart(APP_A)).await.unwrap();
    assert!(queued.created);
    let job = queued.job;
    assert_eq!(job.kind, JobKind::Restart);
    assert_eq!(job.app_id.as_deref(), Some(APP_A));
    assert_eq!(job.status, JobStatus::Queued);
    assert!(!job.heavy);
    assert!(job.created_at > 0);
    assert_eq!(store.find_job(job.id).await.unwrap(), Some(job));
}

#[tokio::test]
async fn jobs_are_claimed_in_creation_order() {
    let store = store().await;
    let mut ids = Vec::new();
    for app in 0..20 {
        let app = format!("app_{app:024x}");
        ids.push(store.enqueue_job(restart(&app)).await.unwrap().job.id);
    }
    for expected in ids {
        let claimed = store.claim_next_job(1).await.unwrap().unwrap();
        assert_eq!(claimed.id, expected);
        assert_eq!(claimed.status, JobStatus::Running);
        assert_eq!(claimed.attempts, 1);
    }
}

#[tokio::test]
async fn queued_reconciles_are_coalesced() {
    let store = store().await;
    let first = store.enqueue_job(reconcile(APP_A)).await.unwrap();
    let second = store.enqueue_job(reconcile(APP_A)).await.unwrap();
    assert!(first.created);
    assert!(!second.created);
    assert_eq!(first.job.id, second.job.id);

    // Once it runs, a new reconcile queues behind it.
    store.claim_next_job(1).await.unwrap().unwrap();
    let third = store.enqueue_job(reconcile(APP_A)).await.unwrap();
    assert!(third.created);
    assert_eq!(store.claim_next_job(2).await.unwrap(), None, "same app must wait");
}

#[tokio::test]
async fn commands_conflict_with_active_jobs() {
    let store = store().await;
    store.enqueue_job(restart(APP_A)).await.unwrap();
    let error = store.enqueue_job(restart(APP_A)).await.unwrap_err();
    assert!(matches!(error, StorageError::Conflict(_)), "{error}");

    store.enqueue_job(restart(APP_B)).await.unwrap();
    let error = store.enqueue_job(cleanup()).await.unwrap_err();
    assert!(matches!(error, StorageError::Conflict(_)));
}

#[tokio::test]
async fn host_wide_job_blocks_later_commands() {
    let store = store().await;
    store.enqueue_job(cleanup()).await.unwrap();
    assert!(store.enqueue_job(restart(APP_A)).await.is_err());
    // A reconcile still queues; it runs after the cleanup.
    let reconcile = store.enqueue_job(reconcile(APP_A)).await.unwrap().job;
    let first = store.claim_next_job(2).await.unwrap().unwrap();
    assert_eq!(first.kind, JobKind::Cleanup);
    assert_eq!(store.claim_next_job(2).await.unwrap(), None);
    store.succeed_job(first.id, "done").await.unwrap();
    assert_eq!(store.claim_next_job(2).await.unwrap().unwrap().id, reconcile.id);
}

#[tokio::test]
async fn only_running_jobs_finish() {
    let store = store().await;
    let job = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    let error = store.succeed_job(job.id, "done").await.unwrap_err();
    assert!(matches!(error, StorageError::InvalidTransition { .. }));

    store.claim_next_job(1).await.unwrap().unwrap();
    let failed = store.fail_job(job.id, "boom").await.unwrap();
    assert_eq!(failed.status, JobStatus::Failed);
    assert_eq!(failed.error.as_deref(), Some("boom"));
    assert!(failed.finished_at.is_some());

    let error = store.succeed_job(job.id, "again").await.unwrap_err();
    assert!(matches!(error, StorageError::InvalidTransition { .. }));
}

#[tokio::test]
async fn a_failed_transition_rolls_back_cleanly() {
    let store = store().await;
    let job = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    assert!(store.succeed_job(job.id, "nope").await.is_err());
    // The connection is usable and nothing was half-written.
    let events = store.list_job_events(job.id, 0, 100).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(store.find_job(job.id).await.unwrap().unwrap().status, JobStatus::Queued);
}

#[tokio::test]
async fn cancelling_a_queued_job_finishes_it() {
    let store = store().await;
    let job = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    let cancelled = store.request_cancel(job.id).await.unwrap();
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert!(cancelled.cancel_requested);
    // The lock is released.
    store.enqueue_job(restart(APP_A)).await.unwrap();
    // Finished jobs cannot be cancelled.
    assert!(store.request_cancel(job.id).await.is_err());
}

#[tokio::test]
async fn cancelling_a_running_job_flags_it() {
    let store = store().await;
    let job = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    store.claim_next_job(1).await.unwrap();
    let flagged = store.request_cancel(job.id).await.unwrap();
    assert_eq!(flagged.status, JobStatus::Running);
    assert!(flagged.cancel_requested);
}

#[tokio::test]
async fn events_are_read_back_in_order_with_paging() {
    let store = store().await;
    let job = store.enqueue_job(reconcile(APP_A)).await.unwrap().job;
    store.claim_next_job(1).await.unwrap();
    store
        .update_job_stage(job.id, "pulling".into(), "pulling image".into())
        .await
        .unwrap();
    store
        .add_job_event(job.id, EventLevel::Output, "pulling".into(), "layer 1".into())
        .await
        .unwrap();
    store.succeed_job(job.id, "done").await.unwrap();

    let events = store.list_job_events(job.id, 0, 100).await.unwrap();
    let stages: Vec<_> = events.iter().map(|e| e.stage.as_str()).collect();
    assert_eq!(stages, ["queued", "starting", "pulling", "pulling", "complete"]);
    assert_eq!(events[3].level, EventLevel::Output);

    let after = store.list_job_events(job.id, events[2].id, 100).await.unwrap();
    assert_eq!(after.len(), 2);

    let finished = store.find_job(job.id).await.unwrap().unwrap();
    assert_eq!(finished.stage, "complete");
    assert_eq!(finished.message, "done");
}

#[tokio::test]
async fn long_event_messages_are_truncated() {
    let store = store().await;
    let job = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    let long = "x".repeat(40_000);
    store
        .add_job_event(job.id, EventLevel::Output, "building".into(), long)
        .await
        .unwrap();
    let events = store.list_job_events(job.id, 0, 10).await.unwrap();
    assert!(events[1].message.len() < 17_000);
    assert!(events[1].message.ends_with("truncated ..."));
}

#[tokio::test]
async fn interrupted_jobs_fail_on_recovery_and_queued_ones_stay() {
    let store = store().await;
    let running = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    let queued = store.enqueue_job(restart(APP_B)).await.unwrap().job;
    store.claim_next_job(1).await.unwrap();

    assert_eq!(store.recover_interrupted_jobs().await.unwrap(), 1);
    let running = store.find_job(running.id).await.unwrap().unwrap();
    assert_eq!(running.status, JobStatus::Failed);
    assert_eq!(running.stage, "interrupted");
    assert_eq!(
        store.find_job(queued.id).await.unwrap().unwrap().status,
        JobStatus::Queued
    );
}

#[tokio::test]
async fn pruning_keeps_newest_finished_jobs() {
    let store = store().await;
    let mut ids = Vec::new();
    for _ in 0..5 {
        let job = store.enqueue_job(restart(APP_A)).await.unwrap().job;
        store.claim_next_job(1).await.unwrap();
        store.succeed_job(job.id, "ok").await.unwrap();
        ids.push(job.id);
    }
    let active = store.enqueue_job(restart(APP_A)).await.unwrap().job;
    store.prune_jobs(2, 2).await.unwrap();

    let remaining: Vec<_> = store
        .list_jobs(None, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|job| job.id)
        .collect();
    assert_eq!(remaining, vec![active.id, ids[4], ids[3]]);
    assert_eq!(store.list_job_events(ids[4], 0, 100).await.unwrap().len(), 2);
}

#[tokio::test]
async fn counts_and_per_app_listing() {
    let store = store().await;
    store.enqueue_job(restart(APP_A)).await.unwrap();
    store.enqueue_job(restart(APP_B)).await.unwrap();
    store.claim_next_job(1).await.unwrap();
    let counts = store.job_counts().await.unwrap();
    assert_eq!((counts.running, counts.queued), (1, 1));
    let jobs = store.list_jobs(Some(APP_B.into()), 10).await.unwrap();
    assert_eq!(jobs.len(), 1);
}

#[tokio::test]
async fn file_database_migrates_once_and_reopens() {
    let dir = std::env::temp_dir().join(format!("dph-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.db");
    let id = {
        let store = Store::local(&path).await.unwrap();
        store.enqueue_job(restart(APP_A)).await.unwrap().job.id
    };
    let store = Store::local(&path).await.unwrap();
    assert!(store.find_job(id).await.unwrap().is_some());
    std::fs::remove_dir_all(dir).unwrap();
}
