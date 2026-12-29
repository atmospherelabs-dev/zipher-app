//! Files only the owner may read, replaced whole or not at all.

use std::io::{self, Write};
use std::path::Path;

/// Write `bytes` to a new 0600 file, then move it over `path`.
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_then(path, bytes, |tmp| std::fs::rename(tmp, path))
}

/// Write `bytes` to `path` only if nothing is there yet. Returns whether it did.
pub fn create(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    match write_then(path, bytes, |tmp| {
        std::fs::hard_link(tmp, path)?;
        std::fs::remove_file(tmp)
    }) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

fn write_then(path: &Path, bytes: &[u8], place: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.{:016x}.tmp", rand::random::<u64>()));
    let write = || -> io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        place(&tmp)
    };
    let done = write();
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Whether `path` exists. Anything but a plain file, such as a link to
/// somewhere else, is an error.
pub fn exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} must be a regular file", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
