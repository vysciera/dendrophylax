//! The stored definition of one application, and its validation.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::release::Runtime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    Running,
    Stopped,
    /// Tear the application down. Removal only ever happens through this state.
    Absent,
}

impl DesiredState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Absent => "absent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    #[default]
    Public,
    Unlisted,
    /// Routed domains answer 404.
    Private,
}

fn enabled_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Domain {
    pub hostname: String,
    #[serde(default)]
    pub primary: bool,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    /// HTTP path probed on port 8080 of the routed service, e.g. `/healthz`.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
}

/// One container of an application. Validation currently allows exactly one,
/// the routed service, which runs the application's release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    /// A fixed image for a supporting service. `None` runs the application's release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
    /// Names of application secrets mounted as files at `/run/secrets/<name>`,
    /// with `<NAME>_FILE` set in the environment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// Names of application secrets injected as environment variables. Prefer
    /// `secrets` (files): environment values are visible in `docker inspect`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_env: Vec<String>,
    /// The container directory backed by the application's persistent data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent_path: Option<String>,
    #[serde(default)]
    pub routed: bool,
    /// Per-application overrides of the host's container limits.
    #[serde(default, skip_serializing_if = "Limits::is_empty")]
    pub limits: Limits,
    /// Paths inside the persistent data, relative to it, left out of
    /// snapshots and left in place by restores and rollbacks (for example an
    /// application's own backup or scratch directory).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshot_exclude: Vec<String>,
}

/// Container limits; unset values use the host defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    /// 100 is one CPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<u32>,
    /// Size of the `/tmp` tmpfs. It counts against the memory limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmp_mb: Option<u32>,
    /// How long the container gets to exit after SIGTERM before it is killed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_timeout_seconds: Option<u32>,
}

impl Limits {
    pub fn is_empty(&self) -> bool {
        *self == Limits::default()
    }

    fn validate(&self) -> Result<(), String> {
        let check = |value: Option<u32>, range: std::ops::RangeInclusive<u32>, what: &str| match value {
            Some(v) if !range.contains(&v) => {
                Err(format!("{what} must be between {} and {}", range.start(), range.end()))
            }
            _ => Ok(()),
        };
        check(self.memory_mb, 64..=65_536, "memory_mb")?;
        check(self.cpu_percent, 10..=6_400, "cpu_percent")?;
        check(self.tmp_mb, 1..=16_384, "tmp_mb")?;
        check(self.stop_timeout_seconds, 1..=600, "stop_timeout_seconds")?;
        if let (Some(tmp), Some(memory)) = (self.tmp_mb, self.memory_mb)
            && tmp >= memory
        {
            return Err("tmp_mb counts against memory_mb and must be smaller".into());
        }
        Ok(())
    }
}

/// Default seconds a container gets to stop.
pub const DEFAULT_STOP_TIMEOUT: u32 = 15;

fn validate_snapshot_exclude(path: &str) -> Result<(), String> {
    let bad = || format!("snapshot_exclude path {path:?} must be relative, inside the data, without . or ..");
    if path.is_empty() || path.len() > 255 || path.starts_with('/') || path.ends_with('/') || path.contains('\\') {
        return Err(bad());
    }
    if path.chars().any(char::is_control) || path.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return Err(bad());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationSpec {
    pub name: String,
    /// Short unique handle, used by Cypress (confirmations, clone names).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The release this revision runs. Required unless the application is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    pub desired: DesiredState,
    #[serde(default)]
    pub visibility: Visibility,
    /// Whether Cypress may tell anyone that this application exists, where it
    /// is and whether it runs. Other sites show applications from that.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub showcase: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<Domain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthCheck>,
    pub services: Vec<Service>,
}

impl ApplicationSpec {
    /// The service that receives routed traffic.
    pub fn routed_service(&self) -> Option<&Service> {
        self.services.iter().find(|service| service.routed)
    }

    /// Seconds the routed service gets to stop after SIGTERM.
    pub fn stop_timeout(&self) -> u32 {
        self.routed_service()
            .and_then(|s| s.limits.stop_timeout_seconds)
            .unwrap_or(DEFAULT_STOP_TIMEOUT)
    }

    /// The routed service's snapshot exclusions.
    pub fn snapshot_exclude(&self) -> Vec<String> {
        self.routed_service().map(|s| s.snapshot_exclude.clone()).unwrap_or_default()
    }

    pub fn primary_domain(&self) -> Option<&str> {
        self.domains
            .iter()
            .find(|domain| domain.primary && domain.enabled)
            .map(|domain| domain.hostname.as_str())
    }

    pub fn health_timeout(&self) -> u32 {
        self.health
            .as_ref()
            .and_then(|health| health.timeout_seconds)
            .unwrap_or(30)
    }

    /// Checks the spec on its own. `runtime` is the runtime of the referenced
    /// release, when it is known.
    pub fn validate(&self, runtime: Option<Runtime>) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() || name.len() > 100 || name.chars().any(char::is_control) {
            return Err("name must be 1-100 printable characters".into());
        }
        if let Some(slug) = &self.slug {
            validate_slug(slug)?;
        }
        if self.showcase && self.slug.is_none() {
            return Err("a showcased application needs a slug, which is how others refer to it".into());
        }
        if let Some(description) = &self.description
            && (description.len() > 2000 || description.contains('\0'))
        {
            return Err("description must be at most 2000 characters".into());
        }
        match (&self.release, self.desired) {
            (None, DesiredState::Running | DesiredState::Stopped) => {
                return Err("a release is required unless the application is absent".into());
            }
            (Some(release), _) if !super::release::valid_release_id(release) => {
                return Err("release must be a release id (rel_...)".into());
            }
            _ => {}
        }

        if self.services.len() != 1 {
            return Err("exactly one service is supported for now".into());
        }
        let service = &self.services[0];
        if !service.routed {
            return Err("the single service must be the routed one".into());
        }
        if service.image.is_some() {
            return Err("the routed service runs the application's release; omit image".into());
        }
        validate_service_name(&service.name)?;

        let mut env_names = HashSet::new();
        for var in &service.env {
            validate_env_name(&var.name)?;
            if var.value.contains('\0') {
                return Err(format!("environment variable {} contains a NUL byte", var.name));
            }
            if !env_names.insert(var.name.as_str()) {
                return Err(format!("environment variable {} is set twice", var.name));
            }
        }
        let mut secret_names = HashSet::new();
        for secret in &service.secrets {
            validate_secret_name(secret)?;
            if !secret_names.insert(secret.as_str()) {
                return Err(format!("secret {secret} is listed twice"));
            }
            if env_names.contains(format!("{secret}_FILE").as_str()) {
                return Err(format!("environment variable {secret}_FILE clashes with a secret"));
            }
        }
        for secret in &service.secret_env {
            validate_secret_name(secret)?;
            if !secret_names.insert(secret.as_str()) {
                return Err(format!("secret {secret} is listed twice"));
            }
            if env_names.contains(secret.as_str()) {
                return Err(format!("environment variable {secret} clashes with a secret"));
            }
        }
        if let Some(path) = &service.persistent_path {
            validate_persistent_path(path)?;
        }
        service.limits.validate()?;
        if service.snapshot_exclude.len() > 32 {
            return Err("at most 32 snapshot_exclude paths".into());
        }
        let mut excluded = HashSet::new();
        for path in &service.snapshot_exclude {
            validate_snapshot_exclude(path)?;
            if !excluded.insert(path.as_str()) {
                return Err(format!("snapshot_exclude lists {path} twice"));
            }
        }

        match runtime {
            Some(Runtime::Static) => {
                if service.persistent_path.is_some()
                    || !service.env.is_empty()
                    || !service.secrets.is_empty()
                    || !service.secret_env.is_empty()
                    || !service.limits.is_empty()
                    || !service.snapshot_exclude.is_empty()
                {
                    return Err(
                        "static releases take no persistent path, environment, secrets, limits or snapshot exclusions"
                            .into(),
                    );
                }
            }
            Some(Runtime::Container) if service.persistent_path.is_none() => {
                return Err("container applications need a persistent_path".into());
            }
            _ => {}
        }

        if let Some(health) = &self.health {
            validate_health_path(&health.path)?;
            if let Some(timeout) = health.timeout_seconds
                && !(2..=120).contains(&timeout)
            {
                return Err("health timeout must be between 2 and 120 seconds".into());
            }
        }

        let mut hostnames = HashSet::new();
        let mut primaries = 0;
        for domain in &self.domains {
            if !valid_hostname(&domain.hostname) {
                return Err(format!("invalid domain {:?}", domain.hostname));
            }
            if !hostnames.insert(normalize_hostname(&domain.hostname)) {
                return Err(format!("domain {} is listed twice", domain.hostname));
            }
            if domain.primary {
                primaries += 1;
            }
        }
        if primaries > 1 {
            return Err("at most one domain can be primary".into());
        }
        Ok(())
    }

    /// Refuses domains equal to or under the management hostname: Caddy would
    /// get two sites for one host and reject the whole configuration.
    pub fn check_management_hostname(&self, management: &str) -> Result<(), String> {
        let management = normalize_hostname(management);
        for domain in &self.domains {
            let host = normalize_hostname(&domain.hostname);
            if host == management || host.ends_with(&format!(".{management}")) {
                return Err(format!("{host} belongs to the management hostname {management}"));
            }
        }
        Ok(())
    }
}

/// Environment names Dendrophylax sets itself.
pub const RESERVED_ENV_PREFIX: &str = "DENDROPHYLAX_";

pub fn validate_slug(slug: &str) -> Result<(), String> {
    let ok = (2..=64).contains(&slug.len())
        && slug.split('-').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()));
    if ok { Ok(()) } else { Err("slug must be 2-64 lowercase letters or digits in hyphen-separated words".into()) }
}

pub fn valid_app_id(value: &str) -> bool {
    value.len() == 28
        && value.starts_with("app_")
        && value[4..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_service_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-');
    if ok { Ok(()) } else { Err("service name must be 1-32 of [a-z0-9-]".into()) }
}

fn validate_env_name(name: &str) -> Result<(), String> {
    let mut bytes = name.bytes();
    let ok = name.len() <= 128
        && matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !ok {
        return Err(format!("invalid environment variable name {name:?}"));
    }
    if name.to_ascii_uppercase().starts_with(RESERVED_ENV_PREFIX) {
        return Err(format!("{RESERVED_ENV_PREFIX}* names are reserved"));
    }
    Ok(())
}

pub fn validate_secret_name(name: &str) -> Result<(), String> {
    let mut bytes = name.bytes();
    let ok = name.len() <= 64
        && matches!(bytes.next(), Some(b) if b.is_ascii_uppercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if !ok {
        return Err(format!("secret name {name:?} must match [A-Z_][A-Z0-9_]*"));
    }
    if name.starts_with(RESERVED_ENV_PREFIX) {
        return Err(format!("{RESERVED_ENV_PREFIX}* names are reserved"));
    }
    Ok(())
}

pub fn validate_health_path(path: &str) -> Result<(), String> {
    if !path.starts_with('/')
        || path.len() > 240
        || path.contains("://")
        || path.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("health path must begin with / and contain no whitespace".into());
    }
    Ok(())
}

pub fn validate_persistent_path(value: &str) -> Result<(), String> {
    if !value.starts_with('/') || value.len() > 240 || value.chars().any(char::is_control) {
        return Err("persistent path must be an absolute Linux container path".into());
    }
    let clean = value.len() > 1
        && !value.ends_with('/')
        && value[1..].split('/').all(|part| !part.is_empty() && part != "." && part != "..");
    if !clean {
        return Err("persistent path must be a clean, dedicated directory".into());
    }
    const RESERVED: [&str; 13] = [
        "/proc", "/sys", "/dev", "/run", "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64",
        "/boot", "/tmp", "/var/run",
    ];
    for prefix in RESERVED {
        if value == prefix || value.starts_with(&format!("{prefix}/")) {
            return Err(format!("persistent path {value} overlaps reserved path {prefix}"));
        }
    }
    Ok(())
}

pub fn normalize_hostname(value: &str) -> String {
    value.trim().trim_end_matches('.').to_ascii_lowercase()
}

pub fn valid_hostname(value: &str) -> bool {
    let value = normalize_hostname(value);
    if value.is_empty() || value.len() > 253 || !value.contains('.') {
        return false;
    }
    value.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ApplicationSpec {
        serde_json::from_value(serde_json::json!({
            "name": "Flowerpress",
            "release": "rel_0123456789abcdef01234567",
            "desired": "running",
            "domains": [{"hostname": "press.example.com", "primary": true}],
            "health": {"path": "/healthz"},
            "services": [{
                "name": "web",
                "env": [{"name": "MODE", "value": "prod"}],
                "secrets": ["DB_PASSWORD"],
                "persistent_path": "/data",
                "routed": true
            }]
        }))
        .unwrap()
    }

    #[test]
    fn accepts_a_container_spec() {
        spec().validate(Some(Runtime::Container)).unwrap();
        assert_eq!(spec().primary_domain(), Some("press.example.com"));
        assert!(spec().domains[0].enabled);
    }

    #[test]
    fn rejects_unknown_fields() {
        let result = serde_json::from_value::<ApplicationSpec>(serde_json::json!({
            "name": "x", "desired": "absent", "services": [], "extra": 1
        }));
        assert!(result.is_err());
    }

    #[test]
    fn exactly_one_routed_service() {
        let mut two = spec();
        two.services.push(two.services[0].clone());
        assert!(two.validate(None).is_err());

        let mut unrouted = spec();
        unrouted.services[0].routed = false;
        assert!(unrouted.validate(None).is_err());

        let mut fixed_image = spec();
        fixed_image.services[0].image = Some("redis".into());
        assert!(fixed_image.validate(None).is_err());
    }

    #[test]
    fn static_releases_take_no_state() {
        assert!(spec().validate(Some(Runtime::Static)).is_err());
        let mut site = spec();
        site.services[0].persistent_path = None;
        site.services[0].env.clear();
        site.services[0].secrets.clear();
        site.validate(Some(Runtime::Static)).unwrap();
        assert!(site.validate(Some(Runtime::Container)).is_err());
    }

    #[test]
    fn running_needs_a_release_but_absent_does_not() {
        let mut no_release = spec();
        no_release.release = None;
        assert!(no_release.validate(None).is_err());
        no_release.desired = DesiredState::Absent;
        no_release.validate(None).unwrap();
    }

    #[test]
    fn persistent_paths() {
        for good in ["/data", "/var/lib/app", "/srv/x"] {
            validate_persistent_path(good).unwrap();
        }
        for bad in ["", "data", "/", "/data/", "/a/../b", "/tmp/x", "/etc", "/run/x", "/a//b"] {
            assert!(validate_persistent_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn hostnames_and_ids() {
        assert!(valid_hostname("Press.Example.com."));
        assert!(!valid_hostname("localhost"));
        assert!(!valid_hostname("a_b.example.com"));
        assert!(!valid_hostname("-a.example.com"));
        assert!(valid_app_id("app_0123456789abcdef01234567"));
        assert!(!valid_app_id("app_0123456789ABCDEF01234567"));
    }

    #[test]
    fn metadata_secret_env_and_reserved_names() {
        let mut s = spec();
        s.slug = Some("flower-press".into());
        s.description = Some("a press".into());
        s.services[0].secret_env = vec!["SESSION_SECRET".into()];
        s.validate(Some(Runtime::Container)).unwrap();
        s.slug = Some("Bad_Slug".into());
        assert!(s.validate(None).is_err());
        s.slug = None;
        s.services[0].secret_env = vec!["DB_PASSWORD".into()];
        assert!(s.validate(None).is_err(), "listed as both file and env");
        s.services[0].secret_env.clear();
        s.services[0].env.push(EnvVar { name: "DENDROPHYLAX_APP_ID".into(), value: "x".into() });
        assert!(s.validate(None).is_err());
        assert!(validate_secret_name("DENDROPHYLAX_KEY").is_err());
    }

    #[test]
    fn management_hostname_is_protected() {
        let mut s = spec();
        s.check_management_hostname("apps.example.com").unwrap();
        s.domains.push(Domain { hostname: "Apps.Example.com.".into(), primary: false, enabled: true });
        assert!(s.check_management_hostname("apps.example.com").is_err());
        s.domains.pop();
        s.domains.push(Domain { hostname: "x.apps.example.com".into(), primary: false, enabled: false });
        assert!(s.check_management_hostname("apps.example.com").is_err());
    }

    #[test]
    fn secret_names() {
        validate_secret_name("DB_PASSWORD").unwrap();
        assert!(validate_secret_name("db").is_err());
        assert!(validate_secret_name("../X").is_err());
    }
}
