use dendrophylax::{
    domain::job::{JobKind, JobStatus, NewJob},
    storage::Store,
};
use serde_json::json;

#[tokio::test]
async fn creates_and_finds_a_job() {
    let store = Store::memory()
        .await
        .expect("failed to create test database");

    let new_job = NewJob::new(
        JobKind::Deploy,
        json!({
            "app": "flowerpress",
            "release": "r1",
        }),
    );

    let id = new_job.id;

    let created = store
        .create_job(new_job)
        .await
        .expect("failed to create job");

    assert_eq!(created.id, id);
    assert_eq!(created.kind, JobKind::Deploy);
    assert_eq!(created.status, JobStatus::Queued);
    assert_eq!(created.attempts, 0);
    assert!(created.created_at > 0);

    let found = store
        .find_job(id)
        .await
        .expect("failed to find job")
        .expect("job does not exist");

    assert_eq!(found, created);
}
