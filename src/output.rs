//! Atomic output in a directory held open from the moment the name is chosen.
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use rustix::fs::{self, Access, AtFlags, FileType, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

/// New capture folders are private. Existing user-selected folders keep their permissions.
pub(crate) fn create_media_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

pub struct SaveTarget {
    pub path: PathBuf,
    given: PathBuf,
    dir: OwnedFd,
    name: OsString,
}

impl SaveTarget {
    /// Saving back to a picture the user opened follows the original link once.
    pub fn open(path: &Path) -> Result<Self, String> {
        file_name(path)?;
        if let Ok(resolved) = std::fs::canonicalize(path) {
            let mut target = Self::output(&resolved)?;
            target.given = path.to_owned();
            Ok(target)
        } else {
            Self::output(path)
        }
    }

    /// A named output resolves its directory only. A pre-existing link in
    /// the final entry, if ours, is replaced rather than followed.
    pub fn output(path: &Path) -> Result<Self, String> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let name = file_name(path)?.to_owned();
        let parent = std::fs::canonicalize(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        let dir = fs::open(&parent, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map_err(|e| format!("{}: {e}", parent.display()))?;
        Ok(Self { path: parent.join(&name), given: path.to_owned(), dir, name })
    }

    pub fn create_output(path: &Path) -> Result<Self, String> {
        file_name(path)?; // Before creating any directories.
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            create_media_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Self::output(path)
    }

    pub fn is_for(&self, path: &Path) -> bool {
        self.path.as_os_str() == path.as_os_str() || self.given.as_os_str() == path.as_os_str()
    }

    fn stage(&self, bytes: &[u8], place: impl FnOnce(&Stage<'_>) -> Result<(), String>) -> Result<(), String> {
        let fail = |e: &dyn std::fmt::Display| format!("could not write {}: {e}", self.path.display());
        let mut stage = Stage::new(&self.dir).map_err(|e| fail(&e))?;
        stage.file.write_all(bytes).map_err(|e| fail(&e))?;
        let result = place(&stage);
        if result.is_ok() {
            // rename consumed the staging name. Never unlink a later occupant.
            stage.name = None;
        }
        result
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), String> {
        self.stage(bytes, |stage| {
            let name = self.name.as_os_str();
            let fail = |e: Errno| format!("could not write {}: {e}", self.path.display());
            let st = match fs::statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                // If the destination is free, never overwrite a concurrent arrival.
                Err(Errno::NOENT) => return stage.place_new(name).map_err(fail),
                result => result.map_err(fail)?,
            };
            // renameat cannot condition replacement on an inode's identity. In
            // an unprotected directory another account could swap either name.
            let temp =
                stage.name.as_deref().ok_or_else(|| format!("cannot safely replace {} in a shared directory; choose a new name", self.path.display()))?;
            if st.st_uid != rustix::process::geteuid().as_raw() {
                return Err(format!("refusing to replace {}: owned by another user", self.path.display()));
            }
            match FileType::from_raw_mode(st.st_mode) {
                FileType::RegularFile => {
                    if st.st_mode & 0o200 == 0 {
                        return Err(format!("refusing to replace read-only file {}", self.path.display()));
                    }
                    fs::accessat(&self.dir, name, Access::WRITE_OK, AtFlags::EACCESS | AtFlags::SYMLINK_NOFOLLOW).map_err(fail)?;
                    // A new inode can have a different group and inherited ACL.
                    // Never copy group/mask/other bits. Only narrow owner access,
                    // including any restrictions from umask or the default ACL.
                    let mode = fs::fstat(&stage.file).map_err(fail)?.st_mode & st.st_mode & 0o600;
                    fs::fchmod(&stage.file, Mode::from_raw_mode(mode)).map_err(fail)?;
                }
                FileType::Symlink => {} // Replace the owned link, never its referent.
                _ => return Err(format!("refusing to replace {}: not a regular file", self.path.display())),
            }
            fs::renameat(&self.dir, temp, &self.dir, name).map_err(fail)
        })
    }

    /// Try the suggested name and numbered alternatives. Commit a complete
    /// file exclusively, even when another writer chooses the same suggestion.
    pub(crate) fn write_new(&mut self, bytes: &[u8], separator: &str) -> Result<(), String> {
        let mut name = self.name.clone();
        self.stage(bytes, |stage| {
            for n in 0..10_000 {
                if n > 0 {
                    name = self.path.file_stem().unwrap_or_default().to_owned();
                    name.push(format!("{separator}{n}"));
                    if let Some(ext) = self.path.extension() {
                        name.push(".");
                        name.push(ext);
                    }
                }
                match stage.place_new(&name) {
                    Err(Errno::EXIST) => continue,
                    result => return result.map_err(|e| format!("could not write {}: {e}", self.path.display())),
                }
            }
            Err(format!("no free file name next to {}", self.path.display()))
        })?;
        self.path.set_file_name(&name);
        self.given.set_file_name(&name);
        self.name = name;
        Ok(())
    }
}

/// Path::file_name normalizes trailing slashes and "/.". Those spellings
/// require a directory; do not silently substitute the preceding entry.
pub(crate) fn file_name(path: &Path) -> Result<&OsStr, String> {
    match path.as_os_str().as_bytes().rsplit(|&b| b == b'/').next() {
        None | Some(b"" | b"." | b"..") => Err(format!("{} names no file", path.display())),
        Some(name) => Ok(OsStr::from_bytes(name)),
    }
}

struct Stage<'a> {
    dir: &'a OwnedFd,
    file: File,
    name: Option<String>,
}

impl<'a> Stage<'a> {
    fn new(dir: &'a OwnedFd) -> rustix::io::Result<Self> {
        let st = fs::fstat(dir)?;
        let trusted_owner = st.st_uid == 0 || st.st_uid == rustix::process::geteuid().as_raw();
        let protected = trusted_owner && (st.st_mode & 0o022 == 0 || st.st_mode & 0o1000 != 0);
        let flags = OFlags::WRONLY | OFlags::CLOEXEC;
        let mode = Mode::from_raw_mode(0o600);
        let (fd, name) = if protected {
            let name = format!(".flatshot-{}.tmp", crate::util::random_hex(16));
            let fd = fs::openat(dir, name.as_str(), flags | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW, mode)?;
            (fd, Some(name))
        } else {
            // No staging name for another writer to swap. Filesystems without
            // O_TMPFILE support fail closed here rather than publish by pathname.
            (fs::openat(dir, ".", flags | OFlags::TMPFILE, mode)?, None)
        };
        Ok(Self { dir, file: File::from(fd), name })
    }

    fn place_new(&self, name: &OsStr) -> rustix::io::Result<()> {
        if let Some(temp) = &self.name {
            fs::renameat_with(self.dir, temp.as_str(), self.dir, name, RenameFlags::NOREPLACE)
        } else {
            // Link the actual open inode exclusively. /proc/self/fd works
            // without the privilege required by linkat's AT_EMPTY_PATH.
            let source = format!("/proc/self/fd/{}", self.file.as_raw_fd());
            fs::linkat(fs::CWD, source.as_str(), self.dir, name, AtFlags::SYMLINK_FOLLOW)
        }
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if let Some(temp) = &self.name {
            let _ = fs::unlinkat(self.dir, temp.as_str(), AtFlags::empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::fs::PermissionsExt;

    fn test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("flatshot-output-{}", crate::util::random_hex(16)));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn replacement_does_not_grant_access_from_previous_mode_or_group() {
        let dir = test_dir();
        let path = dir.join("shot.png");
        std::fs::write(&path, b"old").unwrap();
        let target = SaveTarget::output(&path).unwrap();
        for (previous, expected) in [(0o666, 0o600), (0o2770, 0o600), (0o220, 0o200)] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(previous)).unwrap();
            target.write(b"new").unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, expected);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_only_and_special_destinations_are_untouched() {
        let dir = test_dir();
        let path = dir.join("readonly");
        std::fs::write(&path, b"keep").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(SaveTarget::output(&path).unwrap().write(b"new").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
        let fifo = dir.join("fifo");
        fs::mkfifoat(fs::CWD, &fifo, Mode::from_raw_mode(0o600)).unwrap();
        assert!(SaveTarget::output(&fifo).unwrap().write(b"new").is_err());
        use std::os::unix::fs::FileTypeExt;
        assert!(std::fs::symlink_metadata(fifo).unwrap().file_type().is_fifo());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "no stage leaked on error");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn directory_only_spellings_create_nothing() {
        let dir = test_dir();
        for invalid in ["new/shot.png/", "new/shot.png/.", "new/shot.png/.."] {
            let path = dir.join(invalid);
            assert!(SaveTarget::create_output(&path).is_err());
            assert!(SaveTarget::output(&path).is_err());
            assert!(SaveTarget::open(&path).is_err());
            assert!(crate::deliver::write_unique(&path, b"new").is_err());
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shared_directory_never_replaces_an_entry() {
        let dir = test_dir();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
        let path = dir.join("shot.png");
        std::fs::write(&path, b"keep").unwrap();
        let target = SaveTarget::output(&path).unwrap();
        assert!(target.write(b"new").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn selected_output_replaces_and_suggested_output_preserves() {
        let dir = test_dir();
        let path = dir.join("shot.png");
        std::fs::write(&path, b"first").unwrap();
        let mut target = SaveTarget::output(&path).unwrap();
        target.write(b"replacement").unwrap();
        target.write_new(b"suggestion", "_").unwrap();
        assert_eq!(target.path, dir.join("shot_1.png"));
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        assert_eq!(std::fs::read(&target.path).unwrap(), b"suggestion");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
