//! Atomic output in a directory held open from the moment the name is chosen.
use std::ffi::OsString;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags};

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
        if let Ok(resolved) = std::fs::canonicalize(path) {
            let mut target = Self::output(&resolved)?;
            target.given = path.to_owned();
            Ok(target)
        } else {
            Self::output(path)
        }
    }

    /// A named output resolves its directory only. A pre-existing link in
    /// the final entry is replaced just like any link put there later.
    pub fn output(path: &Path) -> Result<Self, String> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let name = path.file_name().ok_or_else(|| format!("{} names no file", path.display()))?.to_owned();
        let parent = std::fs::canonicalize(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        let dir = fs::open(&parent, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map_err(|e| format!("{}: {e}", parent.display()))?;
        Ok(Self { path: parent.join(&name), given: path.to_owned(), dir, name })
    }

    pub fn create_output(path: &Path) -> Result<Self, String> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            create_media_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Self::output(path)
    }

    pub fn is_for(&self, path: &Path) -> bool {
        self.path == path || self.given == path
    }

    fn stage(&self, bytes: &[u8], keep_permissions: bool, place: impl FnOnce(&str) -> rustix::io::Result<()>) -> Result<(), String> {
        let temp = format!(".flatshot-{}.tmp", crate::util::random_hex(16));
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fail = |e: &dyn std::fmt::Display| format!("could not write {}: {e}", self.path.display());
        let fd = fs::openat(&self.dir, temp.as_str(), flags, Mode::from_raw_mode(0o600)).map_err(|e| fail(&e))?;
        let mut file = std::fs::File::from(fd);
        let result = (|| {
            file.write_all(bytes).map_err(|e| fail(&e))?;
            if keep_permissions
                && let Ok(st) = fs::statat(&self.dir, self.name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)
                && FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
            {
                fs::fchmod(&file, Mode::from_raw_mode(st.st_mode & 0o777)).map_err(|e| fail(&e))?;
            }
            place(&temp).map_err(|e| fail(&e))
        })();
        if result.is_err() {
            let _ = fs::unlinkat(&self.dir, temp.as_str(), AtFlags::empty());
        }
        result
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), String> {
        self.stage(bytes, true, |temp| fs::renameat(&self.dir, temp, &self.dir, self.name.as_os_str()))
    }

    /// Try the suggested name and numbered alternatives. Commit a complete
    /// file exclusively, even when another writer chooses the same suggestion.
    pub fn write_new(&mut self, bytes: &[u8], separator: &str) -> Result<(), String> {
        let mut name = self.name.clone();
        self.stage(bytes, false, |temp| {
            for n in 0..10_000 {
                if n > 0 {
                    name = self.path.file_stem().unwrap_or_default().to_owned();
                    name.push(format!("{separator}{n}"));
                    if let Some(ext) = self.path.extension() {
                        name.push(".");
                        name.push(ext);
                    }
                }
                match fs::renameat_with(&self.dir, temp, &self.dir, name.as_os_str(), RenameFlags::NOREPLACE) {
                    Err(rustix::io::Errno::EXIST) => continue,
                    result => return result,
                }
            }
            Err(rustix::io::Errno::EXIST)
        })?;
        self.path.set_file_name(&name);
        self.given.set_file_name(&name);
        self.name = name;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_output_replaces_and_suggested_output_preserves() {
        let dir = std::env::temp_dir().join(format!("flatshot-output-{}", crate::util::random_hex(16)));
        std::fs::create_dir(&dir).unwrap();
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
