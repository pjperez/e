//! Local, same-directory file replacement. Never truncate or delete the old
//! destination to make a rename succeed, including on Windows.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// The handle owns the lock. Keep its file in place: deleting a lock file
/// lets another process lock a different file under the same name.
pub(crate) fn exclusive_lock(path: &Path) -> Result<File, String> {
    let file = private_file()
        .read(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| format!("Cannot open local write lock {}: {e}", path.display()))?;
    file.try_lock()
        .map_err(|e| format!("Cannot lock {} for writing: {e}", path.display()))?;
    Ok(file)
}

/// Only an absent file is a first run. In particular, neither a broken link
/// nor a failed read is permission to replace a record with default values.
pub(crate) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Err(format!("Not a regular file: {}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Cannot inspect {}: {e}", path.display())),
    }
    fs::read(path)
        .map(Some)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))
}

pub(crate) fn backup_path(path: &Path) -> PathBuf {
    path.with_added_extension("bak")
}

fn lock_record(path: &Path) -> Result<File, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    exclusive_lock(&path.with_added_extension("lock"))
}

/// The `.tmp` sibling is reserved by the record lock. A crash can leave one
/// behind; it has never committed and must not be promoted on the next save.
fn replace(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let tmp = path.with_added_extension("tmp");
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut options = private_file();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let mut file = options.create_new(true).open(&tmp)?;
    let staged = write(&mut file)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all());
    drop(file);
    // Rust's rename replaces an existing file on Windows as well as Unix.
    // Keeping both names in one directory rules out a cross-volume copy.
    if let Err(error) = staged.and_then(|()| fs::rename(&tmp, path)) {
        if let Err(cleanup) = fs::remove_file(&tmp) {
            if cleanup.kind() != io::ErrorKind::NotFound {
                return Err(io::Error::new(
                    error.kind(),
                    format!("{error}; cannot clean up {}: {cleanup}", tmp.display()),
                ));
            }
        }
        return Err(error);
    }
    Ok(())
}

fn write_locked(path: &Path, bytes: &[u8]) -> Result<(), String> {
    replace(path, |file| file.write_all(bytes))
        .map_err(|e| format!("Cannot save {}: {e}", path.display()))
}

/// Publish a complete serialized record. This deliberately does not copy
/// arbitrary old contents (e.g. a config predating credential migration).
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let _lock = lock_record(path)?;
    write_locked(path, bytes)
}

/// Compare against the *validated* bytes that the caller read. The original
/// format remains readable by older builds; the file itself is its revision.
/// Keep exactly one prior validated version, without ever moving the live
/// file out of the way. `None` means create only if absent.
pub(crate) fn save_validated(
    path: &Path,
    previous: Option<&[u8]>,
    bytes: &[u8],
) -> Result<(), String> {
    let _lock = lock_record(path)?;
    if read_optional(path)?.as_deref() != previous {
        return Err(format!(
            "{} changed on disk. Reopen it before saving.",
            path.display()
        ));
    }
    if let Some(old) = previous {
        if old == bytes {
            return Ok(());
        }
        write_locked(&backup_path(path), old)?;
    }
    write_locked(path, bytes)
}

#[cfg(test)]
pub(crate) struct TestDir(pub PathBuf);

#[cfg(test)]
impl TestDir {
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let dir = std::env::current_dir().unwrap().join(format!(
                ".e-persistence-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("failed to create fixture: {e}"),
            }
        }
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn replaces_an_existing_file_without_truncating_an_open_reader() {
        let dir = TestDir::new();
        let path = dir.0.join("résumé 一.json");
        atomic_write(&path, b"old contents").unwrap();
        let mut reader = File::open(&path).unwrap();
        fs::write(path.with_added_extension("tmp"), b"interrupted").unwrap();
        atomic_write(&path, b"new").unwrap();
        let mut old = Vec::new();
        reader.read_to_end(&mut old).unwrap();
        assert_eq!(old, b"old contents");
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(!path.with_added_extension("tmp").exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_reader_denying_delete_blocks_replacement_not_recovery() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = TestDir::new();
        let path = dir.0.join("index.json");
        atomic_write(&path, b"original").unwrap();
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ, deliberately no FILE_SHARE_DELETE
            .open(&path)
            .unwrap();
        assert!(atomic_write(&path, b"wrong").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert!(!path.with_added_extension("tmp").exists());
        drop(reader);
        atomic_write(&path, b"retry").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"retry");
    }

    #[test]
    fn disk_full_after_a_partial_write_preserves_the_live_file() {
        let dir = TestDir::new();
        let path = dir.0.join("record.json");
        atomic_write(&path, b"valid").unwrap();
        let error = replace(&path, |file| {
            file.write_all(b"partial")?;
            Err(io::ErrorKind::StorageFull.into())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read(&path).unwrap(), b"valid");
        assert!(!path.with_added_extension("tmp").exists());
    }

    #[test]
    fn competing_writers_cannot_both_replace_the_same_revision() {
        let dir = TestDir::new();
        let path = dir.0.join("history.json");
        save_validated(&path, None, b"old").unwrap();
        let start = std::sync::Barrier::new(2);
        let save = |bytes: &[u8]| {
            start.wait();
            save_validated(&path, Some(b"old"), bytes)
        };
        std::thread::scope(|scope| {
            let one = scope.spawn(|| save(b"one"));
            let two = save(b"two");
            assert_ne!(one.join().unwrap().is_ok(), two.is_ok());
        });
        let winner = fs::read(&path).unwrap();
        assert!(winner == b"one" || winner == b"two");
        assert_eq!(fs::read(backup_path(&path)).unwrap(), b"old");
        save_validated(&path, Some(&winner), b"next").unwrap();
        assert_eq!(fs::read(backup_path(&path)).unwrap(), winner);
    }
}
