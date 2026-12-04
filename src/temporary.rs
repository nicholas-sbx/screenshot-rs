//! Named captures needed by clipboard paths, viewers and user commands.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub(crate) const LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const DIRECTORY: &str = "temporary-captures";

pub(crate) fn write(bytes: &[u8]) -> io::Result<(PathBuf, File)> {
    write_in(&crate::ipc::runtime_dir()?, bytes)
}

fn write_in(root: &Path, bytes: &[u8]) -> io::Result<(PathBuf, File)> {
    let dir = root.join(DIRECTORY);
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    crate::ipc::secure_dir(&dir)?;
    // Lease the directory, not the PNG: an editor's atomic Save replaces
    // the PNG inode but not the path offered on the clipboard.
    loop {
        let name = format!("capture-{}", crate::util::random_hex(16));
        let slot = dir.join(&name);
        match fs::DirBuilder::new().mode(0o700).create(&slot) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        let path = slot.join(format!("{name}.png"));
        let result = (|| {
            let lease = open_directory(&slot)?;
            lease.lock_shared()?;
            let mut f = OpenOptions::new().write(true).mode(0o600).create_new(true).open(&path)?;
            if let Err(e) = f.write_all(bytes) {
                let _ = fs::remove_file(&path);
                return Err(e);
            }
            Ok((path, lease))
        })();
        if result.is_err() {
            let _ = fs::remove_dir(slot);
        }
        return result;
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)
}

fn capture_name(name: &str) -> bool {
    name.strip_prefix("capture-").is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn expired(meta: &fs::Metadata, now: SystemTime) -> bool {
    meta.modified().ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age >= LIFETIME)
}

fn same_file(meta: &fs::Metadata, path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.dev() == meta.dev() && m.ino() == meta.ino())
}

fn expire_png(path: &Path, now: SystemTime) -> bool {
    let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) else { return false };
    let Ok(meta) = file.metadata() else { return false };
    meta.is_file()
        && meta.uid() == rustix::process::getuid().as_raw()
        && expired(&meta, now)
        && file.try_lock().is_ok()
        && same_file(&meta, path)
        && fs::remove_file(path).is_ok()
}

fn sweep(root: &Path, now: SystemTime) {
    let dir = root.join(DIRECTORY);
    if crate::ipc::secure_dir(root).is_err() || crate::ipc::secure_dir(&dir).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let (Some(name), Ok(kind)) = (name.to_str(), entry.file_type()) else { continue };
        let slot = entry.path();
        if kind.is_file() && name.strip_suffix(".png").is_some_and(capture_name) {
            // Before directory leases: respect the original file lock.
            expire_png(&slot, now);
        } else if kind.is_dir() && capture_name(name) && crate::ipc::secure_dir(&slot).is_ok() {
            let Ok(lease) = open_directory(&slot) else { continue };
            let Ok(meta) = lease.metadata() else { continue };
            if lease.try_lock().is_err() || !same_file(&meta, &slot) {
                continue;
            }
            let removed = expire_png(&slot.join(format!("{name}.png")), now);
            if (removed || expired(&meta, now)) && same_file(&meta, &slot) {
                // Only an empty slot; never recurse into unrelated files.
                let _ = fs::remove_dir(&slot);
            }
        }
    }
}

fn sweep_all() {
    let now = SystemTime::now();
    for root in crate::ipc::runtime_candidates() {
        sweep(&root, now);
    }
}

/// Sweep on startup (including after a crash or disk-backed fallback). A
/// long-running tray also retires files while no new captures are taken.
pub fn start_cleanup(tray: bool) {
    sweep_all();
    if tray {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(SWEEP_INTERVAL);
                sweep_all();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn sweep_only_expires_released_managed_files() {
        let root = std::env::temp_dir().join(format!("flatshot-retention-{}", crate::util::random_hex(8)));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let (p, held) = write_in(&root, b"fixture").unwrap();
        assert_eq!(held.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(p.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        // The same atomic replacement used by Annotate → Save.
        let before = p.metadata().unwrap().ino();
        crate::ui::editor::SaveTarget::open(&p).unwrap().write(b"edited").unwrap();
        assert_ne!(p.metadata().unwrap().ino(), before);
        let now = p.metadata().unwrap().modified().unwrap();
        let later = now + LIFETIME;
        let dir = root.join(DIRECTORY);
        let other = dir.join("saved.png");
        fs::write(&other, b"keep").unwrap();
        let link = dir.join("capture-00000000000000000000000000000000.png");
        symlink(&other, &link).unwrap();
        let slot = crate::clipboard::Slot::default();
        slot.fill_with_file(std::sync::Arc::new(b"path".to_vec()), Some(std::sync::Arc::new(held)));
        sweep(&root, later);
        assert!(p.exists());
        drop(slot);
        sweep(&root, now);
        assert!(p.exists());
        let mut viewer = File::open(&p).unwrap();
        sweep(&root, later);
        assert!(!p.exists());
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut viewer, &mut data).unwrap();
        assert_eq!(data, b"edited");
        assert!(!p.parent().unwrap().exists());
        assert_eq!(fs::read(&other).unwrap(), b"keep");
        assert!(link.is_symlink());
        fs::remove_dir_all(root).unwrap();
    }
}
