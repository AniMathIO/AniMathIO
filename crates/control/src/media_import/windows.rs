use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use animathio_plugin_host::windows_fs::{eq_ignore_case, final_path, is_reparse_link};
use same_file::Handle;

use crate::ControlError;

const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_SHARE_READ: u32 = 0x0000_0001;

fn read_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).share_mode(FILE_SHARE_READ);
    options
}

pub(super) fn open_directory(path: &Path) -> Result<(PathBuf, Handle), ControlError> {
    let file = read_options()
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| ControlError::InvalidPath(format!("{}: {e}", path.display())))?;
    let meta = file.metadata()?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 && is_reparse_link(&file)? {
        return Err(ControlError::InvalidPath(format!(
            "sequence directory is a link: {}",
            path.display()
        )));
    }
    if !meta.is_dir() {
        return Err(ControlError::InvalidPath(format!(
            "not a regular directory: {}",
            path.display()
        )));
    }
    Ok((final_path(&file)?, Handle::from_file(file)?))
}

fn check_frame_path(directory: &Path, dir_id: &Handle, file: &File) -> Result<(), ControlError> {
    let actual = final_path(file)?;
    // Both names come from handles in the same extended DOS/UNC namespace. Compare
    // the whole parent, including its volume or share, since frames are direct children.
    if let Some(parent) = actual.parent() {
        if parent == directory {
            return Ok(());
        }
        // Case-sensitive directories can have distinct children whose names differ
        // only in case. Confirm identity before accepting a case-insensitive match.
        if eq_ignore_case(parent, directory)
            && Handle::from_path(parent).is_ok_and(|parent_id| &parent_id == dir_id)
        {
            return Ok(());
        }
    }
    Err(ControlError::InvalidPath(format!(
        "sequence frame resolves outside chosen directory {}: {}",
        directory.display(),
        actual.display()
    )))
}

pub(super) fn open_frame(
    directory: &Path,
    dir_id: &Handle,
    filename: &str,
) -> Result<Option<File>, ControlError> {
    let candidate = directory.join(filename);
    // Open the final component itself for inspection. BACKUP_SEMANTICS lets us
    // inspect a directory junction and report it as a link.
    let entry = match read_options()
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&candidate)
    {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let meta = entry.metadata()?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 && is_reparse_link(&entry)? {
        return Err(ControlError::InvalidPath(format!(
            "sequence frame is a link: {filename}"
        )));
    }
    if !meta.is_file() {
        return Err(ControlError::InvalidPath(format!(
            "not a regular file: {filename}"
        )));
    }

    // A normal open lets cloud providers handle hydration on access, including
    // when the provider hides the placeholder's tag. Keep the inspected entry
    // held across the second open and verify the actual handle used for reads.
    let file = read_options().open(candidate)?;
    drop(entry);
    check_frame_path(directory, dir_id, &file)?;
    if !file.metadata()?.is_file() {
        return Err(ControlError::InvalidPath(format!(
            "not a regular file: {filename}"
        )));
    }
    Ok(Some(file))
}

#[cfg(test)]
pub(super) fn try_create_test_symlink(target: &Path, link: &Path) -> bool {
    use std::io::Write as _;

    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    match std::os::windows::fs::symlink_file(target, link) {
        Ok(()) => true,
        Err(e)
            if e.kind() == ErrorKind::PermissionDenied
                || e.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) =>
        {
            // Write directly to stderr so CI reports skipped coverage on a passing test.
            let mut stderr = std::io::stderr().lock();
            let _ = writeln!(stderr, "skipping Windows file symlink test: {e}");
            false
        }
        Err(e) => panic!("creating test symlink {}: {e}", link.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn final_frame_handle_must_belong_to_the_held_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let inside = tmp.path().join("frames");
        let outside = tmp.path().join("frames-other");
        std::fs::create_dir(&inside).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let (directory, dir_id) = open_directory(&inside).unwrap();
        for (parent, allowed) in [(&inside, true), (&outside, false)] {
            let path = parent.join("frame_0001.png");
            std::fs::write(&path, []).unwrap();
            let file = File::open(path).unwrap();
            let result = check_frame_path(&directory, &dir_id, &file);
            assert_eq!(result.is_ok(), allowed, "{result:?}");
        }
    }

    #[test]
    fn final_frame_path_rejects_an_open_handle_reached_through_a_symlink() {
        const CONTENT: &[u8] = b"outside frame";
        let tmp = tempfile::tempdir().unwrap();
        let inside = tmp.path().join("frames");
        std::fs::create_dir(&inside).unwrap();
        let target = tmp.path().join("outside.png");
        std::fs::write(&target, CONTENT).unwrap();
        let link = inside.join("frame_0001.png");
        if !try_create_test_symlink(&target, &link) {
            return;
        }

        let (directory, dir_id) = open_directory(&inside).unwrap();
        let mut file = File::open(link).unwrap();
        let mut contents = [0; CONTENT.len()];
        file.read_exact(&mut contents).unwrap();
        assert_eq!(contents.as_slice(), CONTENT);
        let err = check_frame_path(&directory, &dir_id, &file).unwrap_err();
        assert!(
            matches!(&err, ControlError::InvalidPath(msg) if msg.contains("resolves outside chosen directory")),
            "{err}"
        );
    }
}
