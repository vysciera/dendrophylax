//! Encryption at rest for application secrets: ChaCha20-Poly1305 under a key
//! kept apart from the database (by default `/etc/dendrophylax/secret.key`, on
//! the boot disk, while the database lives on the data disk). Each value is
//! bound to its application and name, so values cannot be swapped between rows.

use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

use base64::Engine as _;

use crate::util::{aead, sha256::{Sha256, to_hex}};

const PREFIX: &str = "dphenc1:";

#[derive(Clone)]
pub struct SecretBox {
    key: [u8; 32],
}

impl std::fmt::Debug for SecretBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretBox(..)")
    }
}

/// Fills `buf` from the kernel's random source.
pub fn random_bytes(buf: &mut [u8]) -> std::io::Result<()> {
    fs::File::open("/dev/urandom")?.read_exact(buf)
}

impl SecretBox {
    pub fn from_key(key: [u8; 32]) -> Self {
        Self { key }
    }

    /// Loads the key file, creating it (32 random bytes, hex, mode 0600) if it
    /// does not exist. A file of 64 hex digits is the key itself; any other
    /// content of at least 32 characters is hashed with SHA-256.
    pub fn load_or_create(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
            let mut key = [0u8; 32];
            random_bytes(&mut key).map_err(|e| format!("read random bytes: {e}"))?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|e| format!("create {}: {e}", path.display()))?;
            writeln!(file, "{}", to_hex(&key)).map_err(|e| format!("write {}: {e}", path.display()))?;
            tracing::warn!(path = %path.display(), "generated a new secret encryption key; back it up apart from the data disk");
            return Ok(Self { key });
        }
        let meta = fs::metadata(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!("{} must not be readable by group or others (chmod 600)", path.display()));
        }
        let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        Self::from_text(text.trim())
    }

    pub fn from_text(text: &str) -> Result<Self, String> {
        if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut key = [0u8; 32];
            for (i, byte) in key.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).expect("hex");
            }
            return Ok(Self { key });
        }
        if text.len() < 32 {
            return Err("the secret key must be 64 hex digits or at least 32 characters".into());
        }
        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        Ok(Self { key: hasher.finish() })
    }

    fn aad(app_id: &str, name: &str) -> Vec<u8> {
        format!("dendrophylax-secret\0{app_id}\0{name}").into_bytes()
    }

    pub fn encrypt(&self, app_id: &str, name: &str, value: &str) -> Result<String, String> {
        let mut nonce = [0u8; 12];
        random_bytes(&mut nonce).map_err(|e| format!("read random bytes: {e}"))?;
        let sealed = aead::seal(&self.key, &nonce, &Self::aad(app_id, name), value.as_bytes());
        let mut payload = nonce.to_vec();
        payload.extend_from_slice(&sealed);
        Ok(format!("{PREFIX}{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(payload)))
    }

    pub fn decrypt(&self, app_id: &str, name: &str, stored: &str) -> Result<String, String> {
        let Some(encoded) = stored.strip_prefix(PREFIX) else {
            return Err("value is not encrypted".into());
        };
        let payload = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(encoded)
            .map_err(|_| "corrupt encrypted secret".to_string())?;
        if payload.len() < 12 + 16 {
            return Err("corrupt encrypted secret".into());
        }
        let nonce: [u8; 12] = payload[..12].try_into().expect("12 bytes");
        let plain = aead::open(&self.key, &nonce, &Self::aad(app_id, name), &payload[12..])
            .ok_or_else(|| format!("secret {name} cannot be decrypted with this key"))?;
        String::from_utf8(plain).map_err(|_| "secret is not UTF-8".to_string())
    }

    pub fn is_encrypted(stored: &str) -> bool {
        stored.starts_with(PREFIX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_binding() {
        let b = SecretBox::from_key([1; 32]);
        let sealed = b.encrypt("app_a", "TOKEN", "hunter2").unwrap();
        assert!(SecretBox::is_encrypted(&sealed));
        assert!(!sealed.contains("hunter2"));
        assert_eq!(b.decrypt("app_a", "TOKEN", &sealed).unwrap(), "hunter2");
        assert!(b.decrypt("app_b", "TOKEN", &sealed).is_err(), "bound to its application");
        assert!(b.decrypt("app_a", "OTHER", &sealed).is_err(), "bound to its name");
        assert!(SecretBox::from_key([2; 32]).decrypt("app_a", "TOKEN", &sealed).is_err());
        assert_ne!(sealed, b.encrypt("app_a", "TOKEN", "hunter2").unwrap(), "fresh nonce");
    }

    #[test]
    fn key_file_is_created_private_and_reloaded() {
        let dir = std::env::temp_dir().join(format!("dph-key-{}", uuid::Uuid::new_v4()));
        let path = dir.join("etc/secret.key");
        let first = SecretBox::load_or_create(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let again = SecretBox::load_or_create(&path).unwrap();
        let sealed = first.encrypt("a", "B", "c").unwrap();
        assert_eq!(again.decrypt("a", "B", &sealed).unwrap(), "c");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(SecretBox::load_or_create(&path).is_err());
        assert!(SecretBox::from_text("short").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
