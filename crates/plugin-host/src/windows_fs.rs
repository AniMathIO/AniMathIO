//! Safe Win32 file-handle helpers for the plugin host and control imports.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::{ffi::OsStrExt, ffi::OsStringExt, io::AsRawHandle};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_TAG_INFO, FILE_NAME_NORMALIZED, FileAttributeTagInfo,
    GetFileInformationByHandleEx, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::SystemServices::{
    IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
};

/// Return the normalized final path for an open handle, in extended DOS or UNC form.
pub fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buffer = vec![0_u16; 260];
    loop {
        let capacity = u32::try_from(buffer.len()).map_err(io::Error::other)?;
        // SAFETY: the file owns a live handle and the buffer has capacity writable code units.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                capacity,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < capacity {
            return Ok(PathBuf::from(OsString::from_wide(&buffer[..len as usize])));
        }
        // On insufficient space the returned size includes the terminating NUL.
        buffer.resize(len as usize, 0);
    }
}

/// Check whether an open handle refers to a symbolic link or a mount point (including junctions).
/// Open the final component with `FILE_FLAG_OPEN_REPARSE_POINT` before calling this.
pub fn is_reparse_link(file: &File) -> io::Result<bool> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: the handle is live and FileAttributeTagInfo writes exactly this structure.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(is_link_tag(info.ReparseTag))
}

fn is_link_tag(tag: u32) -> bool {
    matches!(tag, IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT)
}

/// Compare two final paths in the same Windows namespace, using Windows ordinal casing.
pub fn eq_ignore_case(a: &Path, b: &Path) -> bool {
    let a: Vec<_> = a.as_os_str().encode_wide().collect();
    let b: Vec<_> = b.as_os_str().encode_wide().collect();
    // Win32 paths fit well within the signed 32-bit length accepted by CompareStringOrdinal.
    let (Ok(a_len), Ok(b_len)) = (i32::try_from(a.len()), i32::try_from(b.len())) else {
        return false;
    };
    // SAFETY: both UTF-16 buffers are readable for the supplied lengths.
    unsafe { CompareStringOrdinal(a.as_ptr(), a_len, b.as_ptr(), b_len, 1) == CSTR_EQUAL }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::SystemServices::{
        IO_REPARSE_TAG_CLOUD, IO_REPARSE_TAG_CLOUD_MASK, IO_REPARSE_TAG_WOF,
    };

    #[test]
    fn only_symlinks_and_mount_points_are_link_tags() {
        assert!(is_link_tag(IO_REPARSE_TAG_SYMLINK));
        assert!(is_link_tag(IO_REPARSE_TAG_MOUNT_POINT));
        assert!(!is_link_tag(0));
        assert!(!is_link_tag(IO_REPARSE_TAG_WOF));
        for variant in 0..=IO_REPARSE_TAG_CLOUD_MASK >> 12 {
            assert!(!is_link_tag(IO_REPARSE_TAG_CLOUD | (variant << 12)));
        }
    }

    #[test]
    fn final_path_comparison_preserves_extended_drive_and_unc_namespaces() {
        assert!(eq_ignore_case(
            Path::new(r"\\?\C:\RÉNDERS"),
            Path::new(r"\\?\c:\rénders"),
        ));
        assert!(eq_ignore_case(
            Path::new(r"\\?\UNC\server\share\RÉNDERS"),
            Path::new(r"\\?\UNC\SERVER\SHARE\rénders"),
        ));
        assert!(!eq_ignore_case(
            Path::new(r"\\?\UNC\server\share\renders"),
            Path::new(r"\\?\UNC\server\other\renders"),
        ));
    }
}
