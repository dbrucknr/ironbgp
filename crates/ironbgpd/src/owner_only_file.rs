//! A file that holds secrets, so that only its owner may read or write it.
//!
//! The access rules are Unix mode bits. ACLs are not inspected or changed, and
//! on other platforms the file gets the platform's default permissions.

use std::{
    fs, io,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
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

/// The filesystem steps that make a write durable, as a port so that tests can
/// observe their order and make them fail.
pub(crate) trait Disk: Send + Sync {
    /// Flushes a file's contents to stable storage.
    fn sync_file(&self, file: &fs::File) -> io::Result<()>;
    /// Flushes a file's data (`fdatasync`): what the originated-route
    /// store's group commit calls (ADR-088).
    fn sync_data(&self, file: &fs::File) -> io::Result<()> {
        file.sync_data()
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// Flushes a directory, which is what makes a new name in it durable.
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
}

pub(crate) struct OsDisk;

impl Disk for OsDisk {
    fn sync_file(&self, file: &fs::File) -> io::Result<()> {
        file.sync_all()
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    #[cfg(unix)]
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        fs::File::open(dir)?.sync_all()
    }

    /// A directory cannot be opened and flushed here.
    #[cfg(not(unix))]
    fn sync_dir(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }
}

/// The directory holding `path`.
pub(crate) fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// Where [`OwnerOnlyFile::replace`] writes the new contents before renaming
/// them over `path`. One left by an interrupted write is removed first.
pub(crate) fn temporary_path(path: &Path) -> PathBuf {
    path.with_extension("tmp")
}

/// A file at a fixed path that other users must not be able to read.
#[derive(Clone)]
pub struct OwnerOnlyFile {
    path: PathBuf,
    disk: Arc<dyn Disk>,
}

impl OwnerOnlyFile {
    pub fn new(path: PathBuf) -> Self {
        Self::on(path, Arc::new(OsDisk))
    }

    pub(crate) fn on(path: PathBuf, disk: Arc<dyn Disk>) -> Self {
        Self { path, disk }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically and durably replaces the file with `contents`: they are
    /// written to a `.tmp` file next to it and flushed, that file is renamed
    /// over it, and the directory is flushed. After a crash or power loss the
    /// file holds either its old contents or the new ones.
    ///
    /// The result is a new file with mode 0600, owned by the user and group the
    /// filesystem gives to files this process creates. The mode and ownership
    /// of the file being replaced are not carried over.
    ///
    /// An error before the rename leaves the file as it was. If only the
    /// directory flush fails, the new contents are in place but may not
    /// survive a power loss.
    pub fn replace(&self, contents: &[u8]) -> io::Result<()> {
        self.replace_on(&*self.disk, contents)
    }

    fn replace_on(&self, disk: &dyn Disk, contents: &[u8]) -> io::Result<()> {
        let tmp = temporary_path(&self.path);
        // A `.tmp` left by an interrupted write keeps its own mode and owner
        // if it is reused, and may be a symlink. Always start from a new file.
        match fs::remove_file(&tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let renamed = write_new(disk, &tmp, contents).and_then(|()| disk.rename(&tmp, &self.path));
        if renamed.is_err() {
            // It holds secrets and is of no use. The first error is the one
            // to report.
            let _ = fs::remove_file(&tmp);
        }
        renamed?;
        disk.sync_dir(parent_dir(&self.path))
    }

    /// Durably writes `contents` to the file, which must not exist, with mode
    /// 0600. Nothing existing is overwritten.
    pub fn create(&self, contents: &[u8]) -> io::Result<()> {
        // Checked first, so that a failure below only ever removes our file.
        if fs::symlink_metadata(&self.path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the file already exists",
            ));
        }
        write_new(&*self.disk, &self.path, contents).inspect_err(|e| {
            if e.kind() != io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(&self.path);
            }
        })?;
        self.disk.sync_dir(parent_dir(&self.path))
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

        let metadata = match fs::metadata(&self.path) {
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
        fs::set_permissions(&self.path, fs::Permissions::from_mode(to.0))?;
        Ok(Some(Restricted { from, to }))
    }

    /// There are no mode bits to restrict on this platform.
    #[cfg(not(unix))]
    pub fn restrict(&self) -> io::Result<Option<Restricted>> {
        Ok(None)
    }
}

/// Creates `path` owner-only, writes `contents` and flushes them.
fn write_new(disk: &dyn Disk, path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = create_owner_only(path)?;
    file.write_all(contents)?;
    disk.sync_file(&file)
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

    /// Records the durability steps, and what the files held at each, then
    /// fails the one named.
    struct Recording<'a> {
        target: &'a Path,
        fail: Option<&'static str>,
        steps: std::sync::Mutex<Vec<(&'static str, String, bool)>>,
    }

    impl<'a> Recording<'a> {
        fn new(target: &'a Path, fail: Option<&'static str>) -> Self {
            Self {
                target,
                fail,
                steps: std::sync::Mutex::default(),
            }
        }

        fn step(&self, name: &'static str) -> io::Result<()> {
            self.steps.lock().unwrap().push((
                name,
                fs::read_to_string(self.target).unwrap(),
                self.target.with_extension("tmp").exists(),
            ));
            if self.fail == Some(name) {
                return Err(io::Error::other(name));
            }
            Ok(())
        }
    }

    impl Disk for Recording<'_> {
        fn sync_file(&self, file: &fs::File) -> io::Result<()> {
            self.step("sync_file")?;
            OsDisk.sync_file(file)
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.step("rename")?;
            OsDisk.rename(from, to)
        }

        fn sync_dir(&self, dir: &Path) -> io::Result<()> {
            assert_eq!(dir, self.target.parent().unwrap());
            self.step("sync_dir")?;
            OsDisk.sync_dir(dir)
        }
    }

    fn old_file(dir: &Path) -> OwnerOnlyFile {
        let file = OwnerOnlyFile::new(dir.join("secrets.toml"));
        file.replace(b"old").unwrap();
        file
    }

    /// The new contents are flushed before they get the file's name, and the
    /// name is flushed after.
    #[test]
    fn replace_flushes_the_contents_then_renames_then_flushes_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = old_file(dir.path());
        let disk = Recording::new(file.path(), None);

        file.replace_on(&disk, b"new").unwrap();

        assert_eq!(
            disk.steps.into_inner().unwrap(),
            [
                ("sync_file", "old".to_owned(), true),
                ("rename", "old".to_owned(), true),
                ("sync_dir", "new".to_owned(), false),
            ]
        );
    }

    #[test]
    fn a_failure_before_the_rename_leaves_the_old_file_and_no_tmp() {
        for fail in ["sync_file", "rename"] {
            let dir = tempfile::tempdir().unwrap();
            let file = old_file(dir.path());

            let result = file.replace_on(&Recording::new(file.path(), Some(fail)), b"new");

            assert!(result.is_err(), "{fail}");
            assert_eq!(fs::read(file.path()).unwrap(), b"old", "{fail}");
            assert!(!file.path().with_extension("tmp").exists(), "{fail}");
        }
    }

    #[test]
    fn a_failed_directory_flush_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let file = old_file(dir.path());

        let result = file.replace_on(&Recording::new(file.path(), Some("sync_dir")), b"new");

        assert!(result.is_err());
        assert_eq!(fs::read(file.path()).unwrap(), b"new");
    }

    #[test]
    fn create_writes_a_new_owner_only_file_and_overwrites_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = OwnerOnlyFile::new(dir.path().join("backup.toml"));

        file.create(b"first").unwrap();
        assert_eq!(fs::read(file.path()).unwrap(), b"first");
        assert_eq!(mode_of(file.path()), 0o600);

        assert!(file.create(b"second").is_err());
        assert_eq!(fs::read(file.path()).unwrap(), b"first");
    }

    /// A bare file name is in the current directory, which has to be named to
    /// be flushed.
    #[test]
    fn the_directory_of_a_bare_name_is_the_current_one() {
        assert_eq!(parent_dir(Path::new("a.toml")), Path::new("."));
        assert_eq!(parent_dir(Path::new("/etc/a.toml")), Path::new("/etc"));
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
