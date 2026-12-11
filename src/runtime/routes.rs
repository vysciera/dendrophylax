use std::fs;

use crate::caddy::{self, DEFAULT_MAIN_CADDYFILE, RoutedApp, write_if_changed};

use super::{Runtime, container_name};

impl Runtime {
    /// Renders the managed site file from every stored spec and the last known
    /// statuses, and loads Caddy's configuration when it changed (or was never
    /// loaded successfully).
    pub async fn refresh_routes(&self) -> Result<(), String> {
        let mut applied = self.routes.lock().await;
        let apps = self.store.list_applications().await.map_err(|e| e.to_string())?;
        let statuses = self.statuses();
        let routed: Vec<RoutedApp<'_>> = apps
            .iter()
            .map(|app| RoutedApp {
                upstream: format!("{}:8080", container_name(&app.id)),
                spec: &app.spec,
                status: statuses.get(&app.id),
            })
            .collect();
        let rendered = caddy::render(&self.settings.management, &routed);
        let changed = write_if_changed(&self.settings.managed_routes_path, &rendered)
            .map_err(|e| format!("write {}: {e}", self.settings.managed_routes_path.display()))?;
        if !changed && *applied {
            return Ok(());
        }
        let main_path = &self.settings.caddyfile_path;
        if !main_path.exists() {
            write_if_changed(main_path, DEFAULT_MAIN_CADDYFILE).map_err(|e| format!("write {}: {e}", main_path.display()))?;
        }
        let main = fs::read_to_string(main_path).map_err(|e| format!("read {}: {e}", main_path.display()))?;
        match self.caddy.load(main).await {
            Ok(()) => {
                *applied = true;
                Ok(())
            }
            Err(error) => {
                *applied = false;
                Err(error)
            }
        }
    }
}
