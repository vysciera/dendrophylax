//! Socket setup for the daemon.

use std::{
    fs,
    os::unix::fs::{PermissionsExt, chown},
    path::Path,
};

use tokio::net::UnixListener;

/// Binds the API socket: creates its directory, replaces a stale socket, and
/// sets mode 0660 with the configured group so only root and that group can
/// reach it.
pub fn bind_socket(path: &Path, group: Option<u32>) -> std::io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket_like() => fs::remove_file(path)?,
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    if let Some(gid) = group {
        chown(path, None, Some(gid))?;
    }
    Ok(listener)
}

trait SocketLike {
    fn is_socket_like(&self) -> bool;
}

impl SocketLike for fs::FileType {
    fn is_socket_like(&self) -> bool {
        use std::os::unix::fs::FileTypeExt;
        self.is_socket()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn socket_is_group_only_and_replaces_a_stale_one() {
        let dir = std::env::temp_dir().join(format!("dph-sock-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nested/api.sock");
        drop(bind_socket(&path, None).unwrap());
        let listener = bind_socket(&path, None).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
        drop(listener);

        let file = dir.join("file");
        fs::write(&file, "x").unwrap();
        assert!(bind_socket(&file, None).is_err(), "must not delete a regular file");
        fs::remove_dir_all(dir).unwrap();
    }
}
