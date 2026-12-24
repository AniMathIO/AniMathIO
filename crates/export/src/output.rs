//! Non-clobbering, atomic output files.
//!
//! Export must not require the destination's parent directory to exist, must
//! never overwrite silently and must never leave a partial file behind. Bytes
//! therefore go into a temporary file created in the destination directory and
//! are renamed over the destination only once the export finished; a dropped
//! [`AtomicOutput`] removes its temporary file.

use std::{
    fs,
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
};

use tempfile::NamedTempFile;

use crate::Error;

/// A destination file written through a sibling temporary file.
///
/// [`AtomicOutput::create`] creates missing parent directories, refuses an
/// existing destination unless overwriting was requested, and only then
/// creates the temporary file. [`AtomicOutput::commit`] renames it into place,
/// so an existing file keeps its contents until a successful export replaces
/// it. Dropping an uncommitted value removes the temporary file.
pub struct AtomicOutput {
    target: PathBuf,
    /// `target` with symbolic links followed: the file that is replaced.
    file: PathBuf,
    temp: NamedTempFile,
}

impl AtomicOutput {
    /// Prepare `target` for writing, creating missing parent directories.
    ///
    /// Returns [`Error::AlreadyExists`] when `target` already exists and
    /// `overwrite` is unset, and [`Error::Invalid`] when it is a directory.
    pub fn create(target: &Path, overwrite: bool) -> Result<Self, Error> {
        if target.file_name().is_none() {
            return Err(Error::Invalid(format!(
                "output path has no file name: {}",
                target.display()
            )));
        }
        let file = link_target(target)?;
        let parent = file
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        match fs::symlink_metadata(target) {
            Ok(metadata) => {
                if metadata.is_dir() || file.is_dir() {
                    return Err(Error::Invalid(format!(
                        "output path is a directory: {}",
                        target.display()
                    )));
                }
                if !overwrite {
                    return Err(Error::AlreadyExists(target.to_owned()));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(Error::Io(error)),
        }
        let temp = temporary_in(parent, &file)?;
        Ok(Self {
            target: target.to_owned(),
            file,
            temp,
        })
    }

    /// Destination this output replaces on commit.
    #[must_use]
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// The temporary file, for a writer that seeks.
    pub(crate) fn file_mut(&mut self) -> &mut fs::File {
        self.temp.as_file_mut()
    }

    /// Append bytes to the temporary file.
    pub fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.temp.as_file_mut().write_all(bytes)?;
        Ok(())
    }

    /// Flush and rename the temporary file over the destination.
    pub fn commit(self) -> Result<PathBuf, Error> {
        self.temp.as_file().sync_all()?;
        // `persist` renames, replacing an existing file atomically on Unix and
        // through `MoveFileEx` on Windows. On failure the temp file is removed
        // when the returned handle is dropped.
        self.temp
            .persist(&self.file)
            .map_err(|error| Error::Io(error.error))?;
        Ok(self.target)
    }
}

/// The file `path` names once symbolic links are followed. It need not exist.
fn link_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut path = path.to_path_buf();
    // The limit Linux uses; a longer chain is a loop.
    for _ in 0..40 {
        let Ok(target) = fs::read_link(&path) else {
            return Ok(path);
        };
        path = path.parent().map_or(target.clone(), |p| p.join(&target));
    }
    Err(std::io::Error::other("too many symbolic links"))
}

/// A temporary file in `parent` with the permissions of the existing `target`, else those the
/// umask gives a new file (a plain temporary file is private to its owner).
#[cfg_attr(not(unix), allow(unused_variables))]
fn temporary_in(parent: &Path, target: &Path) -> std::io::Result<NamedTempFile> {
    #[cfg(unix)]
    {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};
        let Ok(existing) = fs::metadata(target) else {
            return tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o666))
                .tempfile_in(parent);
        };
        let temp = NamedTempFile::new_in(parent)?;
        let mode = existing.permissions().mode() & 0o777;
        // Best effort: a filesystem without permissions must not make an export fail.
        let _ = temp.as_file().set_permissions(Permissions::from_mode(mode));
        Ok(temp)
    }
    #[cfg(not(unix))]
    NamedTempFile::new_in(parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn outputs_have_ordinary_permissions_and_write_through_symbolic_links() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = tempfile::tempdir().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let write = |path: &Path| {
            let mut output = AtomicOutput::create(path, true).unwrap();
            output.write_all(b"new").unwrap();
            assert_eq!(output.commit().unwrap(), path);
        };
        let plain = dir.path().join("plain");
        fs::write(&plain, b"").unwrap();
        let target = dir.path().join("out.mp4");
        write(&target);
        assert_eq!(mode(&target), mode(&plain));
        for permissions in [0o664, 0o600] {
            fs::set_permissions(&target, fs::Permissions::from_mode(permissions)).unwrap();
            write(&target);
            assert_eq!(mode(&target), permissions);
        }

        fs::write(&target, b"old").unwrap();
        let link = dir.path().join("link.mp4");
        symlink("out.mp4", &link).unwrap();
        assert!(matches!(
            AtomicOutput::create(&link, false),
            Err(Error::AlreadyExists(path)) if path == link
        ));
        write(&link);
        assert!(link.is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        let folder = dir.path().join("folder");
        symlink(dir.path(), &folder).unwrap();
        assert!(AtomicOutput::create(&folder, true).is_err());
    }

    fn entries(dir: &Path) -> Vec<PathBuf> {
        let mut paths: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn missing_parents_are_created_and_commit_renames_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b/out.mp4");
        let mut output = AtomicOutput::create(&target, false).unwrap();
        assert_eq!(output.target(), target);
        output.write_all(b"encoded").unwrap();
        assert!(!target.exists());
        assert_eq!(output.commit().unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"encoded");
        // The temp file was renamed, not copied.
        assert_eq!(entries(&dir.path().join("a/b")), vec![target.clone()]);
    }

    #[test]
    fn existing_target_requires_overwrite_and_stays_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out.mp4");
        fs::write(&target, b"old").unwrap();
        assert!(matches!(
            AtomicOutput::create(&target, false),
            Err(Error::AlreadyExists(path)) if path == target
        ));
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(entries(dir.path()), vec![target.clone()]);
        let mut output = AtomicOutput::create(&target, true).unwrap();
        output.write_all(b"new").unwrap();
        output.commit().unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(entries(dir.path()), vec![target.clone()]);
    }

    #[test]
    fn dropping_an_uncommitted_output_removes_the_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested/out.mp4");
        let mut output = AtomicOutput::create(&target, false).unwrap();
        output.write_all(b"partial").unwrap();
        assert_eq!(entries(&dir.path().join("nested")).len(), 1);
        drop(output);
        assert!(!target.exists());
        assert_eq!(entries(&dir.path().join("nested")).len(), 0);
    }

    #[test]
    fn directories_and_nameless_paths_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            AtomicOutput::create(dir.path(), true),
            Err(Error::Invalid(message)) if message.contains("directory")
        ));
        assert!(matches!(
            AtomicOutput::create(Path::new(".."), true),
            Err(Error::Invalid(message)) if message.contains("no file name")
        ));
    }
}
