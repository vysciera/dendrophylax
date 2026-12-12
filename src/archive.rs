//! Archive handling: ZIP releases (read with a small in-tree reader, extracted
//! safely) and tar.gz data snapshots.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use flate2::{Crc, read::DeflateDecoder};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("{0}")]
    Invalid(String),
    #[error("io: {0}")]
    Io(#[from] io::Error),
}

fn invalid(message: impl Into<String>) -> ArchiveError {
    ArchiveError::Invalid(message.into())
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_files: usize,
    pub max_total_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_files: 50_000,
            max_total_bytes: 1 << 30,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Extracted {
    pub files: usize,
    pub bytes: u64,
}

struct Entry {
    name: String,
    method: u16,
    crc: u32,
    compressed: u64,
    size: u64,
    unix_mode: Option<u32>,
    header_offset: u64,
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn read_central_directory(file: &mut File) -> Result<Vec<Entry>, ArchiveError> {
    let len = file.metadata()?.len();
    if len < 22 {
        return Err(invalid("not a ZIP archive"));
    }
    let tail_len = len.min(22 + 65_535);
    file.seek(SeekFrom::Start(len - tail_len))?;
    let mut tail = vec![0u8; tail_len as usize];
    file.read_exact(&mut tail)?;
    let eocd = (0..=tail.len() - 22)
        .rev()
        .find(|&i| u32_at(&tail, i) == 0x0605_4b50)
        .ok_or_else(|| invalid("not a ZIP archive"))?;
    let count = u16_at(&tail, eocd + 10) as usize;
    let cd_size = u32_at(&tail, eocd + 12) as u64;
    let cd_offset = u32_at(&tail, eocd + 16) as u64;
    if count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Err(invalid("ZIP64 archives are not supported"));
    }
    if cd_offset + cd_size > len {
        return Err(invalid("ZIP central directory is out of bounds"));
    }

    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)?;
    let mut entries = Vec::with_capacity(count);
    let mut at = 0;
    for _ in 0..count {
        if at + 46 > cd.len() || u32_at(&cd, at) != 0x0201_4b50 {
            return Err(invalid("corrupt ZIP central directory"));
        }
        let made_by_os = cd[at + 5];
        let flags = u16_at(&cd, at + 8);
        let method = u16_at(&cd, at + 10);
        let crc = u32_at(&cd, at + 16);
        let compressed = u32_at(&cd, at + 20) as u64;
        let size = u32_at(&cd, at + 24) as u64;
        let name_len = u16_at(&cd, at + 28) as usize;
        let extra_len = u16_at(&cd, at + 30) as usize;
        let comment_len = u16_at(&cd, at + 32) as usize;
        let external = u32_at(&cd, at + 38);
        let header_offset = u32_at(&cd, at + 42) as u64;
        let name_end = at + 46 + name_len;
        if name_end > cd.len() {
            return Err(invalid("corrupt ZIP central directory"));
        }
        if flags & 1 != 0 {
            return Err(invalid("encrypted ZIP entries are not supported"));
        }
        let name = std::str::from_utf8(&cd[at + 46..name_end])
            .map_err(|_| invalid("ZIP entry names must be UTF-8"))?
            .to_string();
        entries.push(Entry {
            name,
            method,
            crc,
            compressed,
            size,
            unix_mode: (made_by_os == 3).then_some(external >> 16),
            header_offset,
        });
        at = name_end + extra_len + comment_len;
    }
    Ok(entries)
}

/// Checks an archive path and returns it as a relative path, or `None` for
/// entries to skip (macOS metadata).
fn safe_relative(name: &str) -> Result<Option<PathBuf>, ArchiveError> {
    if name.contains('\\') || name.contains('\0') || name.starts_with('/') {
        return Err(invalid(format!("unsafe path in archive: {name:?}")));
    }
    let mut out = PathBuf::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err(invalid(format!("unsafe path in archive: {name:?}"))),
        }
    }
    if out.as_os_str().is_empty() {
        return Ok(None);
    }
    let first = out.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned());
    if first.as_deref() == Some("__MACOSX") || out.file_name().is_some_and(|f| f == ".DS_Store") {
        return Ok(None);
    }
    Ok(Some(out))
}

/// Extracts a ZIP archive into `dest` (which must be empty). Only regular files
/// and directories are allowed; sizes, counts and CRCs are enforced.
pub fn extract_zip(archive: &Path, dest: &Path, limits: Limits) -> Result<Extracted, ArchiveError> {
    let mut file = File::open(archive)?;
    let entries = read_central_directory(&mut file)?;
    if entries.is_empty() {
        return Err(invalid("archive is empty"));
    }
    if entries.len() > limits.max_files {
        return Err(invalid(format!("archive has more than {} entries", limits.max_files)));
    }
    let declared: u64 = entries.iter().map(|e| e.size).sum();
    if declared > limits.max_total_bytes {
        return Err(invalid("archive expands beyond the allowed size"));
    }

    fs::create_dir_all(dest)?;
    let mut summary = Extracted::default();
    for entry in &entries {
        let Some(relative) = safe_relative(&entry.name)? else {
            continue;
        };
        let is_dir = entry.name.ends_with('/');
        if let Some(mode) = entry.unix_mode {
            let kind = mode & 0o170000;
            let allowed = kind == 0 || kind == 0o100000 || (is_dir && kind == 0o040000);
            if !allowed {
                return Err(invalid(format!(
                    "archive may contain only regular files and directories: {}",
                    entry.name
                )));
            }
        }
        let target = dest.join(&relative);
        if is_dir {
            create_dirs(dest, &target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            create_dirs(dest, parent)?;
        }

        // The local header's name and extra lengths can differ from the central directory's.
        file.seek(SeekFrom::Start(entry.header_offset))?;
        let mut local = [0u8; 30];
        file.read_exact(&mut local)?;
        if u32_at(&local, 0) != 0x0403_4b50 {
            return Err(invalid("corrupt ZIP local header"));
        }
        let skip = u16_at(&local, 26) as i64 + u16_at(&local, 28) as i64;
        file.seek(SeekFrom::Current(skip))?;

        let executable = entry.unix_mode.is_some_and(|m| m & 0o111 != 0);
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if executable { 0o755 } else { 0o644 })
            .open(&target)?;
        let raw = (&mut file).take(entry.compressed);
        let mut reader: Box<dyn Read> = match entry.method {
            0 => Box::new(raw),
            8 => Box::new(DeflateDecoder::new(raw)),
            other => return Err(invalid(format!("unsupported ZIP compression method {other}"))),
        };
        let mut crc = Crc::new();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut written = 0u64;
        loop {
            let n = reader.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            written += n as u64;
            if written > entry.size || summary.bytes + written > limits.max_total_bytes {
                return Err(invalid("archive entry is larger than declared"));
            }
            crc.update(&buffer[..n]);
            out.write_all(&buffer[..n])?;
        }
        if written != entry.size || crc.sum() != entry.crc {
            return Err(invalid(format!("archive entry {} is corrupt", entry.name)));
        }
        // Explicit, so the daemon's umask does not leak into build contexts.
        fs::set_permissions(&target, fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 }))?;
        summary.files += 1;
        summary.bytes += written;
    }
    if summary.files == 0 {
        return Err(invalid("archive contains no files"));
    }
    Ok(summary)
}

/// Creates `dir` and any missing parents below `root` with mode 0755,
/// whatever the process umask.
fn create_dirs(root: &Path, dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut current = dir;
    while current != root && current.starts_with(root) {
        fs::set_permissions(current, fs::Permissions::from_mode(0o755))?;
        match current.parent() {
            Some(parent) => current = parent,
            None => break,
        }
    }
    Ok(())
}

/// Finds the directory that holds `marker`: the extraction root, or its only
/// top-level directory.
pub fn find_root(dest: &Path, marker: &str) -> Result<PathBuf, ArchiveError> {
    if dest.join(marker).is_file() {
        return Ok(dest.to_path_buf());
    }
    let entries: Vec<_> = fs::read_dir(dest)?.collect::<Result<_, _>>()?;
    if let [only] = entries.as_slice()
        && only.file_type()?.is_dir()
        && only.path().join(marker).is_file()
    {
        return Ok(only.path());
    }
    Err(invalid(format!(
        "archive must contain {marker} at its root or inside one top-level directory"
    )))
}

/// Writes `data_dir` to a gzipped tar at `out`, keeping modes and ownership,
/// leaving out the `exclude` paths (relative to `data_dir`) and what is under
/// them. Refuses symlinks that are absolute or point outside the directory.
/// Returns the archive size.
pub fn write_snapshot(data_dir: &Path, out: &Path, exclude: &[PathBuf]) -> Result<u64, ArchiveError> {
    let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(out)?;
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    builder.follow_symlinks(false);
    builder.mode(tar::HeaderMode::Complete);

    let mut stack = vec![data_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut children: Vec<_> = fs::read_dir(&dir)?.collect::<Result<_, _>>()?;
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let path = child.path();
            let relative = path.strip_prefix(data_dir).expect("walk stays inside data_dir");
            if exclude.iter().any(|skip| skip == relative) {
                continue;
            }
            let kind = child.file_type()?;
            if kind.is_symlink() {
                let target = fs::read_link(&path)?;
                check_symlink(relative, &target)?;
            } else if !kind.is_dir() && !kind.is_file() {
                return Err(invalid(format!(
                    "persistent data holds an unsupported file type: {}",
                    relative.display()
                )));
            }
            builder.append_path_with_name(&path, relative)?;
            if kind.is_dir() {
                stack.push(path);
            }
        }
    }
    let encoder = builder.into_inner()?;
    let file = encoder.finish()?;
    file.sync_all()?;
    Ok(fs::metadata(out)?.len())
}

fn check_symlink(link: &Path, target: &Path) -> Result<(), ArchiveError> {
    if target.is_absolute() {
        return Err(invalid(format!("absolute symlink {} refused", link.display())));
    }
    let mut depth: i64 = link.components().count() as i64 - 1;
    for component in target.components() {
        match component {
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return Err(invalid(format!("symlink {} is unsafe", link.display()))),
        }
        if depth < 0 {
            return Err(invalid(format!("symlink {} escapes the data directory", link.display())));
        }
    }
    Ok(())
}

/// Restores a snapshot written by [`write_snapshot`] into `dest` (empty),
/// keeping modes and ownership.
pub fn restore_snapshot(archive: &Path, dest: &Path) -> Result<(), ArchiveError> {
    fs::create_dir_all(dest)?;
    let decoder = flate2::read::GzDecoder::new(File::open(archive)?);
    let mut archive = tar::Archive::new(decoder);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(true);
    archive.set_overwrite(false);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let relative = safe_relative(&path.to_string_lossy())?
            .ok_or_else(|| invalid("snapshot contains an empty path"))?;
        match entry.header().entry_type() {
            tar::EntryType::Regular | tar::EntryType::Directory => {}
            tar::EntryType::Symlink => {
                let target = entry
                    .link_name()?
                    .ok_or_else(|| invalid("symlink without a target"))?
                    .into_owned();
                check_symlink(&relative, &target)?;
            }
            other => return Err(invalid(format!("snapshot holds unsupported entry {other:?}"))),
        }
        if !entry.unpack_in(dest)? {
            return Err(invalid(format!("snapshot path escapes: {}", relative.display())));
        }
    }
    Ok(())
}

/// Total size of the regular files under `root`.
pub fn directory_size(root: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                Ok(kind) if kind.is_file() => total += entry.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

/// Builds a ZIP in memory (deflated entries; names ending in `/` are
/// directories). For tests and tooling.
#[doc(hidden)]
pub fn build_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data, mode) in entries {
        let mut crc = Crc::new();
        crc.update(data);
        let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        let compressed = encoder.finish().unwrap();
        let offset = out.len() as u32;
        let header = |sig: u32, out: &mut Vec<u8>| out.extend_from_slice(&sig.to_le_bytes());
        header(0x0403_4b50, &mut out);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&8u16.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&crc.sum().to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&compressed);

        header(0x0201_4b50, &mut central);
        central.extend_from_slice(&(0x0300u16 | 20).to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&8u16.to_le_bytes());
        central.extend_from_slice(&[0; 4]);
        central.extend_from_slice(&crc.sum().to_le_bytes());
        central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 8]);
        central.extend_from_slice(&(mode << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dph-archive-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_zip(dir: &Path, entries: &[(&str, &[u8], u32)]) -> PathBuf {
        let path = dir.join("release.zip");
        fs::write(&path, build_zip(entries)).unwrap();
        path
    }

    #[test]
    fn extracts_files_and_finds_a_nested_root() {
        let dir = temp();
        let zip = write_zip(
            &dir,
            &[
                ("site/", b"", 0o040755),
                ("site/index.html", b"<h1>hi</h1>", 0o100644),
                ("site/run.sh", b"#!/bin/sh", 0o100755),
                ("__MACOSX/site/._index.html", b"junk", 0o100644),
            ],
        );
        let out = dir.join("out");
        let summary = extract_zip(&zip, &out, Limits::default()).unwrap();
        assert_eq!(summary.files, 2);
        let root = find_root(&out, "index.html").unwrap();
        assert_eq!(root, out.join("site"));
        assert_eq!(fs::read(root.join("index.html")).unwrap(), b"<h1>hi</h1>");
        let mode = fs::metadata(root.join("run.sh")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let mode = fs::metadata(root.join("index.html")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        assert_eq!(fs::metadata(&root).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!out.join("__MACOSX").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_traversal_symlinks_and_bombs() {
        let dir = temp();
        for (name, mode) in [("../evil", 0o100644), ("/abs", 0o100644), ("a\\b", 0o100644), ("link", 0o120777)] {
            let zip = write_zip(&dir, &[(name, b"x", mode)]);
            let out = dir.join(format!("out-{}", uuid::Uuid::new_v4()));
            assert!(extract_zip(&zip, &out, Limits::default()).is_err(), "{name}");
        }
        let big = vec![0u8; 10_000];
        let zip = write_zip(&dir, &[("big", &big, 0o100644)]);
        let limits = Limits { max_files: 10, max_total_bytes: 1000 };
        assert!(extract_zip(&zip, &dir.join("big-out"), limits).is_err());
        let many: Vec<(String, Vec<u8>)> = (0..11).map(|i| (format!("f{i}"), vec![])).collect();
        let entries: Vec<(&str, &[u8], u32)> = many.iter().map(|(n, d)| (n.as_str(), d.as_slice(), 0o100644)).collect();
        let zip = write_zip(&dir, &entries);
        assert!(extract_zip(&zip, &dir.join("many-out"), limits).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn detects_corruption() {
        let dir = temp();
        let mut bytes = build_zip(&[("a.txt", b"hello hello hello hello", 0o100644)]);
        // Flip a byte of the compressed data.
        bytes[40] ^= 0xff;
        let zip = dir.join("bad.zip");
        fs::write(&zip, bytes).unwrap();
        assert!(extract_zip(&zip, &dir.join("out"), Limits::default()).is_err());
        fs::write(&zip, b"not a zip at all, just some text padding padding").unwrap();
        assert!(extract_zip(&zip, &dir.join("out2"), Limits::default()).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_marker_is_an_error() {
        let dir = temp();
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        assert!(find_root(&dir, "Dockerfile").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn snapshots_round_trip() {
        let dir = temp();
        let data = dir.join("data");
        fs::create_dir_all(data.join("nested/deeper")).unwrap();
        fs::write(data.join("db.sqlite"), b"rows").unwrap();
        fs::write(data.join("nested/deeper/x"), b"x").unwrap();
        fs::set_permissions(data.join("db.sqlite"), fs::Permissions::from_mode(0o640)).unwrap();
        symlink("deeper/x", data.join("nested/link")).unwrap();

        let archive = dir.join("snap.tar.gz");
        let size = write_snapshot(&data, &archive, &[]).unwrap();
        assert!(size > 0);

        let restored = dir.join("restored");
        restore_snapshot(&archive, &restored).unwrap();
        assert_eq!(fs::read(restored.join("db.sqlite")).unwrap(), b"rows");
        assert_eq!(fs::read(restored.join("nested/link")).unwrap(), b"x");
        let mode = fs::metadata(restored.join("db.sqlite")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert_eq!(directory_size(&restored), 5);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn snapshots_refuse_escaping_symlinks() {
        let dir = temp();
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        symlink("../../etc/passwd", data.join("escape")).unwrap();
        assert!(write_snapshot(&data, &dir.join("a.tar.gz"), &[]).is_err());
        fs::remove_file(data.join("escape")).unwrap();
        symlink("/etc/passwd", data.join("absolute")).unwrap();
        assert!(write_snapshot(&data, &dir.join("b.tar.gz"), &[]).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
