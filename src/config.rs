//! Daemon configuration, read from `DENDROPHYLAX_*` environment variables
//! (systemd loads them from `/etc/dendrophylax/dendrophylax.env`).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Clone)]
pub struct Config {
    /// The API socket.
    pub socket: PathBuf,
    /// Group that may use the socket (mode 0660). `None` leaves it root-only.
    pub socket_group: Option<u32>,
    /// Database and other daemon state.
    pub state_dir: PathBuf,
    /// Application data, snapshots, releases, staging and build directories.
    pub data_root: PathBuf,
    /// `data_root` as the Docker daemon sees it, for bind mounts.
    pub docker_data_root: PathBuf,
    pub docker_socket: PathBuf,
    pub docker_binary: PathBuf,
    /// Image with `dendrophylax serve-static` and `dendrophylax probe`.
    pub static_image: String,
    pub caddy_admin_socket: PathBuf,
    /// Holds `Caddyfile` and `sites/`.
    pub caddy_root: PathBuf,
    pub caddy_container: String,
    pub management_hostname: String,
    pub management_upstream: String,
    pub management_health_path: String,
    pub ghcr_username: Option<String>,
    pub ghcr_token_file: Option<PathBuf>,
    pub memory_bytes: i64,
    pub nano_cpus: i64,
    pub pids_limit: i64,
    pub snapshot_retention: usize,
    pub revision_retention: usize,
    /// Unreferenced releases younger than this are kept, so an upload survives
    /// until a spec refers to it.
    pub release_grace: Duration,
    pub cleanup_interval: Duration,
    pub build_timeout: Duration,
    pub job_workers: usize,
    pub heavy_jobs: usize,
    pub max_upload_bytes: u64,
    /// Encrypts secrets at rest; created on first start. Keep it off the data disk.
    pub secret_key_file: PathBuf,
    pub backup_dir: PathBuf,
    /// Zero disables automatic database backups.
    pub backup_interval: Option<Duration>,
    pub backup_retention: usize,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let vars: HashMap<String, String> = std::env::vars()
            .filter_map(|(key, value)| {
                key.strip_prefix("DENDROPHYLAX_")
                    .map(|key| (key.to_string(), value.trim().to_string()))
            })
            .filter(|(_, value)| !value.is_empty())
            .collect();
        Self::from_vars(&vars)
    }

    pub fn from_vars(vars: &HashMap<String, String>) -> Result<Self, String> {
        let get = |key: &str| vars.get(key).cloned();
        let path = |key: &str, default: &str| PathBuf::from(get(key).unwrap_or_else(|| default.into()));
        let int = |key: &str, default: i64| -> Result<i64, String> {
            match get(key) {
                None => Ok(default),
                Some(value) => value
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("DENDROPHYLAX_{key} must be a positive integer")),
            }
        };
        let duration = |key: &str, default: Duration| -> Result<Duration, String> {
            match get(key) {
                None => Ok(default),
                Some(value) => parse_duration(&value)
                    .ok_or_else(|| format!("DENDROPHYLAX_{key} must look like 30s, 15m or 1h")),
            }
        };

        let data_root = path("DATA_ROOT", "/srv/nvme/apps/dendrophylax");
        let state_dir = path("STATE_DIR", "/srv/nvme/apps/_system/dendrophylax");
        let config = Self {
            socket: path("SOCKET", "/run/dendrophylax/dendrophylax.sock"),
            socket_group: match get("SOCKET_GID") {
                None => None,
                Some(gid) => Some(gid.parse().map_err(|_| "DENDROPHYLAX_SOCKET_GID must be a group id")?),
            },
            backup_dir: get("BACKUP_DIR").map(PathBuf::from).unwrap_or_else(|| state_dir.join("backups")),
            state_dir,
            docker_data_root: get("DOCKER_DATA_ROOT").map(PathBuf::from).unwrap_or_else(|| data_root.clone()),
            data_root,
            docker_socket: path("DOCKER_SOCKET", "/var/run/docker.sock"),
            docker_binary: path("DOCKER_BINARY", "docker"),
            static_image: get("STATIC_IMAGE").unwrap_or_else(|| "dendrophylax-static:local".into()),
            caddy_admin_socket: path("CADDY_ADMIN_SOCKET", "/run/dendrophylax/caddy/admin.sock"),
            caddy_root: path("CADDY_ROOT", "/srv/nvme/apps/_system/caddy"),
            caddy_container: get("CADDY_CONTAINER").unwrap_or_else(|| "dendrophylax-caddy".into()),
            management_hostname: get("MANAGEMENT_HOSTNAME").unwrap_or_else(|| "apps.localhost".into()),
            management_upstream: get("MANAGEMENT_UPSTREAM").unwrap_or_else(|| "cypress:8080".into()),
            management_health_path: get("MANAGEMENT_HEALTH_PATH").unwrap_or_else(|| "/api/healthz".into()),
            ghcr_username: get("GHCR_USERNAME"),
            ghcr_token_file: get("GHCR_TOKEN_FILE").map(PathBuf::from),
            memory_bytes: int("MEMORY_BYTES", 512 * 1024 * 1024)?,
            nano_cpus: int("NANO_CPUS", 1_000_000_000)?,
            pids_limit: int("PIDS_LIMIT", 256)?,
            snapshot_retention: int("SNAPSHOT_RETENTION", 5)? as usize,
            revision_retention: int("REVISION_RETENTION", 20)? as usize,
            release_grace: duration("RELEASE_GRACE", Duration::from_secs(24 * 3600))?,
            cleanup_interval: duration("CLEANUP_INTERVAL", Duration::from_secs(3600))?,
            build_timeout: duration("BUILD_TIMEOUT", Duration::from_secs(45 * 60))?,
            job_workers: int("JOB_WORKERS", 2)?.clamp(1, 8) as usize,
            heavy_jobs: int("HEAVY_JOBS", 1)?.clamp(1, 8) as usize,
            max_upload_bytes: int("MAX_UPLOAD_BYTES", 256 * 1024 * 1024)? as u64,
            secret_key_file: path("SECRET_KEY_FILE", "/etc/dendrophylax/secret.key"),
            backup_interval: match get("BACKUP_INTERVAL").as_deref() {
                Some("0" | "off") => None,
                _ => Some(duration("BACKUP_INTERVAL", Duration::from_secs(24 * 3600))?),
            },
            backup_retention: int("BACKUP_RETENTION", 3)? as usize,
        };
        config.validate()?;
        Ok(config)
    }

    /// A configuration rooted in one directory, for tests and local runs.
    pub fn rooted(root: &Path) -> Self {
        let mut vars = HashMap::new();
        let at = |p: &str| root.join(p).to_string_lossy().into_owned();
        vars.insert("SOCKET".into(), at("run/dendrophylax.sock"));
        vars.insert("STATE_DIR".into(), at("state"));
        vars.insert("DATA_ROOT".into(), at("data"));
        vars.insert("CADDY_ROOT".into(), at("caddy"));
        vars.insert("CADDY_ADMIN_SOCKET".into(), at("run/caddy-admin.sock"));
        vars.insert("SECRET_KEY_FILE".into(), at("etc/secret.key"));
        Self::from_vars(&vars).expect("rooted configuration is valid")
    }

    fn validate(&self) -> Result<(), String> {
        for (name, path) in [
            ("SOCKET", &self.socket),
            ("STATE_DIR", &self.state_dir),
            ("DATA_ROOT", &self.data_root),
            ("DOCKER_DATA_ROOT", &self.docker_data_root),
            ("CADDY_ROOT", &self.caddy_root),
            ("CADDY_ADMIN_SOCKET", &self.caddy_admin_socket),
            ("SECRET_KEY_FILE", &self.secret_key_file),
            ("BACKUP_DIR", &self.backup_dir),
        ] {
            if !path.is_absolute() {
                return Err(format!("DENDROPHYLAX_{name} must be an absolute path"));
            }
        }
        if self.ghcr_username.is_some() && self.ghcr_token_file.is_none() {
            return Err("DENDROPHYLAX_GHCR_TOKEN_FILE is required with DENDROPHYLAX_GHCR_USERNAME".into());
        }
        if !crate::domain::spec::valid_hostname(&self.management_hostname) {
            return Err("DENDROPHYLAX_MANAGEMENT_HOSTNAME must be a hostname".into());
        }
        crate::domain::spec::validate_health_path(&self.management_health_path)
            .map_err(|e| format!("DENDROPHYLAX_MANAGEMENT_HEALTH_PATH: {e}"))?;
        Ok(())
    }

    pub fn database_path(&self) -> PathBuf {
        self.state_dir.join("dendrophylax.db")
    }

    pub fn caddyfile_path(&self) -> PathBuf {
        self.caddy_root.join("Caddyfile")
    }

    pub fn managed_routes_path(&self) -> PathBuf {
        self.caddy_root.join("sites").join("dendrophylax-managed.caddy")
    }
}

/// Parses `90`, `90s`, `15m`, `1h` or `2d`.
pub fn parse_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    let (number, unit) = match value.find(|c: char| !c.is_ascii_digit()) {
        Some(index) => value.split_at(index),
        None => (value, "s"),
    };
    let number: u64 = number.parse().ok().filter(|n| *n > 0)?;
    let seconds = match unit {
        "s" => number,
        "m" => number * 60,
        "h" => number * 3600,
        "d" => number * 86400,
        _ => return None,
    };
    Some(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_absolute_pi_paths() {
        let config = Config::from_vars(&HashMap::new()).unwrap();
        assert_eq!(config.socket, PathBuf::from("/run/dendrophylax/dendrophylax.sock"));
        assert_eq!(
            config.database_path(),
            PathBuf::from("/srv/nvme/apps/_system/dendrophylax/dendrophylax.db")
        );
        assert_eq!(config.docker_data_root, config.data_root);
        assert_eq!(config.job_workers, 2);
    }

    #[test]
    fn relative_paths_are_rejected() {
        let mut vars = HashMap::new();
        vars.insert("STATE_DIR".to_string(), "./state".to_string());
        assert!(Config::from_vars(&vars).is_err());
    }

    #[test]
    fn ghcr_needs_a_token_file() {
        let mut vars = HashMap::new();
        vars.insert("GHCR_USERNAME".to_string(), "vysciera".to_string());
        assert!(Config::from_vars(&vars).is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("15m"), Some(Duration::from_secs(900)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_duration("0s"), None);
        assert_eq!(parse_duration("1w"), None);
    }
}
