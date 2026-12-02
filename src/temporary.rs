//! Named captures needed by clipboard paths, viewers and user commands.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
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
    loop {
        let path = dir.join(format!("capture-{}.png", crate::util::random_hex(16)));
        let mut f = match OpenOptions::new().write(true).mode(0o600).create_new(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = f.lock_shared().and_then(|()| f.write_all(bytes)) {
            let _ = fs::remove_file(&path);
            return Err(e);
        }
        return Ok((path, f));
    }
}

fn sweep(root: &Path, now: SystemTime) {
    let dir = root.join(DIRECTORY);
    if crate::ipc::secure_dir(root).is_err() || crate::ipc::secure_dir(&dir).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let id = name.to_str().and_then(|s| s.strip_prefix("capture-")).and_then(|s| s.strip_suffix(".png"));
        if !id.is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())) || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path) else { continue };
        if file.try_lock().is_err() {
            continue;
        }
        let Ok(meta) = file.metadata() else { continue };
        if meta.is_file()
            && meta.uid() == rustix::process::getuid().as_raw()
            && meta.modified().ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age >= LIFETIME)
            && fs::symlink_metadata(&path).is_ok_and(|m| m.dev() == meta.dev() && m.ino() == meta.ino())
        {
            let _ = fs::remove_file(path);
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
        assert_eq!(held.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let now = held.metadata().unwrap().modified().unwrap();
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
        assert_eq!(data, b"fixture");
        assert_eq!(fs::read(&other).unwrap(), b"keep");
        assert!(link.is_symlink());
        fs::remove_dir_all(root).unwrap();
    }
}
