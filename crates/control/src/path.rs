//! Filesystem path validation shared by every method that takes a path.
//!
//! All input paths are canonicalized and must resolve to a regular file;
//! output paths canonicalize their nearest existing ancestor and refuse a
//! non-directory ancestor or an existing non-file target. Symlinks in that
//! ancestor are resolved before use so a crafted link cannot point the control
//! surface at an unexpected location. Missing parent directories are allowed:
//! the export writer creates them.

use crate::ControlError;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Validate an existing regular file, returning its canonical path.
pub fn validate_existing_file(path: &Path) -> Result<PathBuf, ControlError> {
    let canonical = path
        .canonicalize()
        .map_err(|error| ControlError::InvalidPath(format!("{}: {error}", path.display())))?;
    if !canonical.is_file() {
        return Err(ControlError::InvalidPath(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    Ok(canonical)
}

/// Read from an already-opened regular file handle into `out` without exceeding `limit` bytes.
pub(crate) fn read_bounded_into(
    file: std::fs::File,
    label: &str,
    limit: u64,
    out: &mut Vec<u8>,
    exceeded_message: impl FnOnce(u64) -> String,
) -> Result<(), ControlError> {
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(ControlError::InvalidPath(format!(
            "not a regular file: {label}"
        )));
    }
    if meta.len() > limit {
        return Err(ControlError::InvalidPath(exceeded_message(limit)));
    }
    out.clear();
    file.take(limit.saturating_add(1)).read_to_end(out)?;
    if u64::try_from(out.len()).unwrap_or(u64::MAX) > limit {
        out.clear();
        return Err(ControlError::InvalidPath(exceeded_message(limit)));
    }
    Ok(())
}

/// Read a whole regular file without exceeding `limit` bytes, validating the opened handle.
///
/// Symlinks are followed. Use [`read_bounded_canonical`] for a path that
/// [`validate_existing_file`] already resolved.
pub fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, ControlError> {
    read_opened(path, open_regular(path, true)?, limit)
}

/// Open a regular file for streaming (symlinks followed, as in [`read_bounded`]); a
/// directory, FIFO or other special file is refused through the opened handle.
pub fn open_regular_file(path: &Path) -> Result<std::fs::File, ControlError> {
    let file = open_regular(path, true)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(ControlError::InvalidPath(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

/// Like [`read_bounded`], for a canonical path: the final component must not be
/// a symlink (or Windows reparse point) at open time, so a file swapped for a
/// link after validation is refused instead of followed. The type check and
/// the read both use that one opened handle.
pub fn read_bounded_canonical(path: &Path, limit: u64) -> Result<Vec<u8>, ControlError> {
    read_opened(path, open_regular(path, false)?, limit)
}

fn read_opened(path: &Path, file: std::fs::File, limit: u64) -> Result<Vec<u8>, ControlError> {
    let mut bytes = Vec::new();
    read_bounded_into(
        file,
        &path.display().to_string(),
        limit,
        &mut bytes,
        |max| format!("file exceeds the {max} byte limit: {}", path.display()),
    )?;
    Ok(bytes)
}

fn open_regular(path: &Path, follow: bool) -> Result<std::fs::File, ControlError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // NONBLOCK keeps a FIFO swapped in before open from hanging the read;
        // `read_bounded_into` then rejects it as a non-regular file.
        let mut flags = rustix::fs::OFlags::NONBLOCK;
        if !follow {
            flags |= rustix::fs::OFlags::NOFOLLOW;
        }
        options.custom_flags(flags.bits().cast_signed());
    }
    #[cfg(windows)]
    if !follow {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        #[cfg(unix)]
        Err(e) if !follow && e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            return Err(ControlError::InvalidPath(format!(
                "refusing to follow a symlink: {}",
                path.display()
            )));
        }
        other => other?,
    };
    #[cfg(windows)]
    if !follow {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ControlError::InvalidPath(format!(
                "refusing to follow a reparse point: {}",
                path.display()
            )));
        }
    }
    Ok(file)
}

/// Validate an output path: canonicalize its nearest existing ancestor, which
/// must be a directory, and allow the remaining directories to be missing (the
/// writer creates them). An existing target must be a regular file, not a
/// directory or special file.
pub fn validate_output_file(path: &Path) -> Result<PathBuf, ControlError> {
    let resolved = resolve(path);
    let path = resolved.as_path();
    let file_name = path.file_name().ok_or_else(|| {
        ControlError::InvalidPath(format!("path has no file name: {}", path.display()))
    })?;
    let mut ancestor = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.to_path_buf(),
        None => current_dir()?,
    };
    let mut missing: Vec<OsString> = Vec::new();
    let canonical = loop {
        match ancestor.canonicalize() {
            Ok(canonical) => break canonical,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let Some(name) = ancestor.file_name() else {
                    // A relative path whose parents are all missing: anchor at
                    // the current directory, which canonicalizes below.
                    break current_dir()?;
                };
                missing.push(OsString::from(name));
                ancestor = match ancestor.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                    _ => current_dir()?,
                };
            }
            Err(error) => {
                return Err(ControlError::InvalidPath(format!(
                    "{}: {error}",
                    path.display()
                )));
            }
        }
    };
    if !canonical.is_dir() {
        return Err(ControlError::InvalidPath(format!(
            "parent is not a directory: {}",
            path.display()
        )));
    }
    let mut target = canonical;
    for component in missing.iter().rev() {
        target.push(component);
    }
    target.push(file_name);
    // Links to existing files are resolved by now, so this one leads nowhere: its real
    // name and type cannot be checked.
    if target.is_symlink() {
        return Err(ControlError::InvalidPath(format!(
            "the link points to a missing file: {}",
            path.display()
        )));
    }
    if target.exists() && !target.is_file() {
        return Err(ControlError::InvalidPath(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    Ok(target)
}

/// Validate a PNG output path: [`validate_output_file`] plus a required `.png` extension
/// (case-insensitive), and an existing target is refused unless `overwrite` is set. This
/// keeps a frame render from truncating an arbitrary file such as a shell profile.
pub fn validate_png_output(path: &Path, overwrite: bool) -> Result<PathBuf, ControlError> {
    // The resolved target counts: a link named `.png` may point at any file.
    let target = validate_output_file(path)?;
    let is_png = target
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
    if !is_png {
        return Err(ControlError::InvalidPath(format!(
            "output must be a .png file: {}",
            path.display()
        )));
    }
    if target.exists() && !overwrite {
        return Err(ControlError::AlreadyExists(target));
    }
    Ok(target)
}

/// Where `project.save` writes: `path`, else the project's own file (`current`). Another
/// path must end in `.amio` or `.json`, and an existing file there is refused unless
/// `overwrite` is set.
pub fn project_save_target(
    path: Option<PathBuf>,
    current: Option<&Path>,
    overwrite: bool,
) -> Result<PathBuf, ControlError> {
    let Some(path) = path.or_else(|| current.map(Path::to_owned)) else {
        return Err(ControlError::Unsupported(
            "project has never been saved; supply a path".to_owned(),
        ));
    };
    let target = validate_output_file(&path)?;
    if current.is_some_and(|current| same_file(&path, current)) {
        return Ok(target);
    }
    if !target
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("amio") || e.eq_ignore_ascii_case("json"))
    {
        return Err(ControlError::InvalidPath(format!(
            "a project is saved as .amio or .json: {}",
            path.display()
        )));
    }
    if target.exists() && !overwrite {
        return Err(ControlError::AlreadyExists(target));
    }
    Ok(target)
}

/// Resolve existing prefixes before appending missing components. Re-resolve after
/// each component so `missing/../link` also follows the existing symlink.
fn resolve(path: &Path) -> PathBuf {
    let mut resolved = if path.is_absolute() {
        PathBuf::new()
    } else {
        current_dir().unwrap_or_default()
    };
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            other => resolved.push(other.as_os_str()),
        }
        if let Ok(canonical) = resolved.canonicalize() {
            resolved = canonical;
        }
    }
    resolved
}

/// Whether paths identify the same file, including hard links. File identity
/// delegates case handling to the filesystem (including case-sensitive volumes
/// on Windows/macOS). Missing paths compare their resolved spelling.
#[must_use]
pub fn same_file(a: &Path, b: &Path) -> bool {
    let (a, b) = (resolve(a), resolve(b));
    same_file::is_same_file(&a, &b).unwrap_or(false) || a == b
}

/// Refuse an export output that names the open project file: exporting an
/// MP4 over `project.amio` would destroy the project. Every surface checks
/// this before writing — the editor Export dialog, the editor's and the
/// headless control/MCP `export` method, and `animathio-cli export`. An
/// output that merely lives next to the project (or nowhere yet) is fine.
pub fn ensure_distinct_from_project(output: &Path, project: &Path) -> Result<(), ControlError> {
    if same_file(output, project) {
        return Err(ControlError::InvalidPath(
            "the output path is the open project file; choose a different file name".to_owned(),
        ));
    }
    Ok(())
}

fn current_dir() -> Result<PathBuf, ControlError> {
    std::env::current_dir()
        .map_err(|error| ControlError::InvalidPath(format!("current directory: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_file_is_canonicalized() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            validate_existing_file(&file).unwrap(),
            file.canonicalize().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(
            validate_existing_file(&link).unwrap(),
            file.canonicalize().unwrap()
        );
    }

    #[test]
    fn directories_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(validate_existing_file(dir.path()).is_err());
    }

    #[test]
    fn output_parent_is_canonicalized_and_directories_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let out = validate_output_file(&dir.path().join("out.png")).unwrap();
        assert_eq!(out.parent().unwrap(), dir.path().canonicalize().unwrap());
        assert!(validate_output_file(&sub).is_err());
    }

    #[test]
    fn missing_output_parents_are_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let out = validate_output_file(&dir.path().join("a/b/c/out.mp4")).unwrap();
        assert_eq!(
            out,
            dir.path().canonicalize().unwrap().join("a/b/c/out.mp4")
        );
        // A file in the middle of the path is not a directory ancestor.
        let file = dir.path().join("plain.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(validate_output_file(&file.join("deeper/out.mp4")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_cannot_hide_the_type_of_the_written_file() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, b"notes").unwrap();
        for name in ["link.amio", "link.png"] {
            std::os::unix::fs::symlink(&notes, dir.path().join(name)).unwrap();
        }
        let project = dir.path().join("link.amio");
        assert!(project_save_target(Some(project), None, true).is_err());
        assert!(validate_png_output(&dir.path().join("link.png"), true).is_err());

        // A link to a file that does not exist yet is refused too.
        let dangling = dir.path().join("dangling.png");
        std::os::unix::fs::symlink(dir.path().join("missing.txt"), &dangling).unwrap();
        assert!(validate_png_output(&dangling, false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_output_parents_are_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let out = validate_output_file(&link.join("nested/out.mp4")).unwrap();
        assert_eq!(
            out,
            real.canonicalize().unwrap().join("nested/out.mp4"),
            "the resolved ancestor is used, not the link"
        );
    }

    #[test]
    fn the_project_file_is_the_same_file_under_any_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        assert!(same_file(&project, &project));
        assert!(same_file(&project, &dir.path().join("./project.amio")));
        // `..` through an existing directory still names the project.
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        assert!(same_file(&project, &dir.path().join("sub/../project.amio")));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_resolved_in_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let project = real.join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(same_file(&link.join("project.amio"), &project));
        // A not-yet-written output through a symlinked parent resolves to the
        // real directory, so it only matches when the file names agree.
        assert!(same_file(&link.join("out.mp4"), &real.join("out.mp4")));
        assert!(!same_file(&link.join("out.mp4"), &project));
    }

    #[test]
    fn other_files_in_the_project_directory_are_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        let other = dir.path().join("out.mp4");
        std::fs::write(&other, b"y").unwrap();
        assert!(!same_file(&other, &project));
        assert!(ensure_distinct_from_project(&other, &project).is_ok());
        // Outputs that do not exist yet compare by the file they would become.
        assert!(ensure_distinct_from_project(&dir.path().join("new.mp4"), &project).is_ok());
        assert!(
            ensure_distinct_from_project(&dir.path().join("nested/deeper/new.mp4"), &project)
                .is_ok()
        );
    }

    #[test]
    fn exporting_onto_the_project_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        for spelling in [project.clone(), dir.path().join("./project.amio")] {
            let error = ensure_distinct_from_project(&spelling, &project).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("the output path is the open project file"),
                "{error}"
            );
            assert!(error.to_string().contains("choose a different file name"));
        }
    }

    #[test]
    fn missing_tail_parent_segments_are_normalized() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        assert!(same_file(
            &dir.path().join("missing/../project.amio"),
            &project
        ));
    }

    #[cfg(unix)]
    #[test]
    fn output_symlink_and_missing_tail_cannot_hide_project() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        let alias = dir.path().join("alias.mp4");
        std::os::unix::fs::symlink(&project, &alias).unwrap();
        let output = validate_output_file(&dir.path().join("missing/../alias.mp4")).unwrap();
        assert!(ensure_distinct_from_project(&output, &project).is_err());
        assert_eq!(output, project.canonicalize().unwrap());
    }

    #[test]
    fn hard_links_are_project_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        let alias = dir.path().join("alias.mp4");
        std::fs::write(&project, b"x").unwrap();
        std::fs::hard_link(&project, &alias).unwrap();
        assert!(ensure_distinct_from_project(&alias, &project).is_err());
    }

    #[test]
    fn case_handling_follows_the_volume() {
        let dir = tempfile::tempdir().unwrap();
        let lower = dir.path().join("project.amio");
        let upper = dir.path().join("PROJECT.AMIO");
        std::fs::write(&lower, b"x").unwrap();
        let aliases = upper.exists();
        assert_eq!(same_file(&lower, &upper), aliases);
        if !aliases {
            std::fs::write(&upper, b"y").unwrap();
            assert!(!same_file(&lower, &upper));
        }
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_and_normal_paths_match() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project.amio");
        std::fs::write(&project, b"x").unwrap();
        assert!(same_file(&project, &project.canonicalize().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn read_bounded_rejects_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.png");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        let err = read_bounded(&fifo, 1024).unwrap_err();
        assert!(err.to_string().contains("regular file"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn read_bounded_canonical_refuses_a_swapped_in_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("secret.bin");
        std::fs::write(&outside, b"secret").unwrap();
        let validated = dir.path().join("clip.png");
        std::os::unix::fs::symlink(&outside, &validated).unwrap();
        let err = read_bounded_canonical(&validated, 1024).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert_eq!(read_bounded_canonical(&outside, 1024).unwrap(), b"secret");
    }
}
