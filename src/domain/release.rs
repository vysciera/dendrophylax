use serde::{Deserialize, Serialize};

/// Where a release's runtime comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReleaseSource {
    /// An extracted site with `index.html` at its root, served by the static image.
    Static,
    /// A registry image, optionally pinned by digest.
    Image {
        image: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<String>,
    },
    /// A source ZIP with a Dockerfile, built on the host.
    Source,
}

impl ReleaseSource {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Image { .. } => "image",
            Self::Source => "source",
        }
    }

    /// `static` or `container`: the runtime the release needs.
    pub fn runtime(&self) -> Runtime {
        match self {
            Self::Static => Runtime::Static,
            Self::Image { .. } | Self::Source => Runtime::Container,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Runtime {
    Static,
    Container,
}

/// An immutable release. Archive releases are stored on disk under their id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub id: String,
    pub app_id: String,
    #[serde(flatten)]
    pub source: ReleaseSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// SHA-256 (hex) of the uploaded archive, for archive releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub size_bytes: i64,
    pub created_at: i64,
}

pub fn new_release_id() -> String {
    format!("rel_{}", crate::util::token24())
}

pub fn valid_release_id(value: &str) -> bool {
    value.len() == 28
        && value.starts_with("rel_")
        && value[4..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validates an image reference loosely: no whitespace or control characters,
/// no URL scheme, a repository path, and an optional tag.
pub fn validate_image_ref(image: &str) -> Result<(), String> {
    let image = image.trim();
    if image.is_empty() || image.len() > 255 {
        return Err("image reference must be 1-255 characters".into());
    }
    if image.contains("://") || image.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("image reference must not contain a scheme or whitespace".into());
    }
    if image.starts_with(['/', '-', '.', ':', '@']) || image.ends_with([':', '/', '@']) {
        return Err("image reference is malformed".into());
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._-/:@".contains(c);
    if !image.chars().all(allowed) {
        return Err("image reference contains invalid characters".into());
    }
    Ok(())
}

/// Validates a `sha256:<64 hex>` digest.
pub fn validate_digest(digest: &str) -> Result<(), String> {
    match digest.strip_prefix("sha256:") {
        Some(hex) if crate::util::sha256::is_hex_digest(hex) => Ok(()),
        _ => Err("digest must be sha256:<64 lowercase hex digits>".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_refs() {
        for good in [
            "nginx",
            "ghcr.io/vysciera/flowerpress:1.2.3",
            "registry.local:5000/a/b@sha256:abc",
        ] {
            assert!(validate_image_ref(good).is_ok(), "{good}");
        }
        for bad in ["", "https://x/y", "a b", "-x", "x:", "x;rm"] {
            assert!(validate_image_ref(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn release_ids() {
        let id = new_release_id();
        assert!(valid_release_id(&id), "{id}");
        assert!(!valid_release_id("rel_../../etc"));
    }
}
