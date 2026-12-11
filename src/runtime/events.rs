//! Status pushed by Docker: the `/events` stream updates the status of an
//! application's stable container as it starts, dies or changes health.

use std::{sync::Arc, time::Duration};

use tokio::sync::{mpsc, watch};

use crate::docker::DockerEvent;

use super::{LABEL_APP, MANAGED_LABEL, Runtime, container_name};

impl Runtime {
    /// Follows Docker's event stream until `shutdown`, reconnecting when it drops.
    pub async fn watch_events(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                return;
            }
            let (tx, mut rx) = mpsc::channel(64);
            let docker = Arc::clone(&self.docker);
            let mut stream = tokio::spawn(async move { docker.events(MANAGED_LABEL, tx).await });
            loop {
                tokio::select! {
                    event = rx.recv() => match event {
                        Some(event) => self.on_event(event).await,
                        None => break,
                    },
                    _ = shutdown.changed() => {
                        stream.abort();
                        return;
                    }
                }
            }
            match (&mut stream).await {
                Ok(Ok(())) => tracing::debug!("docker event stream ended"),
                Ok(Err(error)) => tracing::warn!(%error, "docker event stream failed"),
                Err(_) => {}
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                _ = shutdown.changed() => return,
            }
        }
    }

    pub(crate) async fn on_event(&self, event: DockerEvent) {
        if event.kind != "container" {
            return;
        }
        let Some(app_id) = event.attributes.get(LABEL_APP) else { return };
        // Candidates, probes and the previous container are the deploy's business.
        if event.attributes.get("name") != Some(&container_name(app_id)) {
            return;
        }
        let relevant = matches!(event.action.as_str(), "start" | "die" | "stop" | "oom" | "restart")
            || event.action.starts_with("health_status");
        if !relevant {
            return;
        }
        let Ok(Some(app)) = self.store.get_application(app_id.clone()).await else { return };
        let before = self.cached_status(app_id);
        let mut status = self.observe(app_id, app.spec.desired.as_str(), false).await;
        if status.health.is_none() && status.state == "running" {
            status.health = before.as_ref().and_then(|s| s.health.clone());
        }
        if let Some(health) = event.action.strip_prefix("health_status: ") {
            status.health = Some(health.to_string());
        }
        if event.action == "die" && app.spec.desired.as_str() == "running" {
            let code = event.attributes.get("exitCode").cloned().unwrap_or_default();
            status.error = Some(format!("runtime exited unexpectedly (code {code})"));
            tracing::warn!(app = %app_id, code, "application runtime died");
        }
        if event.action == "oom" {
            status.error = Some("runtime ran out of memory".into());
        }
        let was_routable = before.as_ref().is_some_and(|s| s.routable());
        let routable = status.routable();
        self.set_status(status);
        if was_routable != routable
            && let Err(error) = self.refresh_routes().await
        {
            tracing::warn!(%error, "failed to refresh routes after a docker event");
        }
    }
}
