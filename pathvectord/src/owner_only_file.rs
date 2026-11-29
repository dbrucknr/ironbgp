//! A file that holds secrets, so that only its owner may read or write it.
//!
//! The access rules are Unix mode bits. ACLs are not inspected or changed, and
//! on other platforms the file gets the platform's default permissions.

use std::{
    fs, io,
    io::Write as _,
    path::{Path, PathBuf},
};

/// The permission bits of a file, shown in the octal form `chmod` takes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FileMode(u32);

impl FileMode {
    /// Read and write for the owner, nothing for anyone else.
    #[cfg(unix)]
    const OWNER_ONLY: Self = Self(0o600);

    /// This mode with all group and other access removed. Never adds a bit.
    #[cfg(unix)]
    fn owner_bits_only(self) -> Self {
        Self(self.0 & !0o077)
    }
}

impl std::fmt::Display for FileMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04o}", self.0)
    }
}

/// A change made by [`OwnerOnlyFile::restrict`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Restricted {
    pub from: FileMode,
    pub to: FileMode,
}

/// A file at a fixed path that other users must not be able to read.
#[derive(Clone, Debug)]
pub struct OwnerOnlyFile(PathBuf);

impl OwnerOnlyFile {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Atomically replaces the file with `contents`: they are written to a
    /// `.tmp` file next to it, which is then renamed over it.
    ///
    /// The result is a new file with mode 0600, owned by the user and group the
    /// filesystem gives to files this process creates. The mode and ownership
    /// of the file being replaced are not carried over.
    pub fn replace(&self, contents: &[u8]) -> io::Result<()> {
        let tmp = self.0.with_extension("tmp");
        // A `.tmp` left by an interrupted write keeps its own mode and owner
        // if it is reused, and may be a symlink. Always start from a new file.
        match fs::remove_file(&tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut file = create_owner_only(&tmp)?;
        file.write_all(contents)?;
        drop(file);
        fs::rename(&tmp, &self.0)
    }

    /// Removes group and other access from the file as it is now, leaving its
    /// content and owner alone. Returns the change, or `None` if there was
    /// nothing to do: no file, not a regular file, or already restricted.
    ///
    /// Fails if this process may not change the mode (it is neither the
    /// owner nor privileged, or the filesystem is read-only).
    #[cfg(unix)]
    pub fn restrict(&self) -> io::Result<Option<Restricted>> {
        use std::os::unix::fs::PermissionsExt as _;

        let metadata = match fs::metadata(&self.0) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        // A path that leads to a device or a directory (`/dev/null`, say) is
        // not a file of secrets, and its mode is not ours to change.
        if !metadata.is_file() {
            return Ok(None);
        }
        let from = FileMode(metadata.permissions().mode() & 0o7777);
        let to = from.owner_bits_only();
        if from == to {
            return Ok(None);
        }
        fs::set_permissions(&self.0, fs::Permissions::from_mode(to.0))?;
        Ok(Some(Restricted { from, to }))
    }

    /// There are no mode bits to restrict on this platform.
    #[cfg(not(unix))]
    pub fn restrict(&self) -> io::Result<Option<Restricted>> {
        Ok(None)
    }
}

/// Creates `path`, which must not exist, with mode 0600 whatever the umask.
#[cfg(unix)]
fn create_owner_only(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    // The mode given to `open` means the file is never more accessible than
    // this, not even before the next call. The umask can only remove bits from
    // it, so the second call restores any it took from the owner.
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FileMode::OWNER_ONLY.0)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(FileMode::OWNER_ONLY.0))?;
    Ok(file)
}

#[cfg(not(unix))]
fn create_owner_only(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn mode_is_shown_as_four_octal_digits() {
        assert_eq!(FileMode(0o644).to_string(), "0644");
        assert_eq!(FileMode(0o4).to_string(), "0004");
        assert_eq!(FileMode(0o4755).to_string(), "4755");
    }

    #[test]
    fn replace_writes_the_contents() {
        let dir = tempfile::tempdir().unwrap();
        let file = OwnerOnlyFile::new(dir.path().join("secrets.toml"));

        file.replace(b"first, and longer").unwrap();
        file.replace(b"second").unwrap();

        assert_eq!(fs::read(file.path()).unwrap(), b"second");
        assert_eq!(mode_of(file.path()), 0o600);
        assert!(!file.path().with_extension("tmp").exists());
    }

    /// If the temporary file cannot be created, the old file stays as it was.
    #[test]
    fn failed_replace_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = OwnerOnlyFile::new(dir.path().join("secrets.toml"));
        file.replace(b"old").unwrap();
        // A directory in the way of the `.tmp` file.
        fs::create_dir(file.path().with_extension("tmp")).unwrap();

        assert!(file.replace(b"new").is_err());
        assert_eq!(fs::read(file.path()).unwrap(), b"old");
    }

    #[test]
    fn restrict_reports_what_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        let file = OwnerOnlyFile::new(dir.path().join("secrets.toml"));
        assert_eq!(file.restrict().unwrap(), None, "no file yet");

        fs::write(file.path(), "x").unwrap();
        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o640)).unwrap();

        assert_eq!(
            file.restrict().unwrap(),
            Some(Restricted {
                from: FileMode(0o640),
                to: FileMode(0o600),
            })
        );
        assert_eq!(file.restrict().unwrap(), None, "already restricted");
    }
}
