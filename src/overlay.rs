//! Reading an overlayfs upper directory.
//! deltawrap's overlays are mounted by a non-setuid bwrap, so overlayfs runs
//! with `userxattr` and keeps its xattrs in the `user.overlay.` namespace.

use std::ffi::{CStr, CString};
use std::fs::Metadata;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

const OPAQUE_XATTR: &CStr = c"user.overlay.opaque";

/// True if `meta` (from lstat) is a whiteout: a character device with device
/// number 0/0. overlayfs creates one in upper for each removed lower entry.
pub fn is_whiteout(meta: &Metadata) -> bool {
    meta.file_type().is_char_device() && meta.rdev() == 0
}

/// True if the directory at `path` is opaque, i.e. `user.overlay.opaque` is `y`.
/// Lower entries under an opaque directory are hidden.
/// The value `x` marks a non-opaque directory containing xattr whiteouts, which
/// overlayfs never creates itself, so it is treated as not opaque.
pub fn is_opaque(path: &Path) -> io::Result<bool> {
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    let mut value = [0u8; 2];
    // SAFETY: both strings are NUL-terminated and `value` is valid for writes of
    // `value.len()` bytes.
    let len = unsafe {
        libc::lgetxattr(
            c_path.as_ptr(),
            OPAQUE_XATTR.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    if let Ok(len) = usize::try_from(len) {
        return Ok(&value[..len] == b"y");
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // No such xattr, a value longer than `value`, or no xattr support.
        Some(libc::ENODATA | libc::ERANGE | libc::ENOTSUP) => Ok(false),
        _ => Err(err),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::fs;

    /// Creates a whiteout at `path`. Linux allows unprivileged creation of 0/0
    /// character devices.
    pub fn make_whiteout(path: &Path) {
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is NUL-terminated.
        let rc = unsafe { libc::mknod(c_path.as_ptr(), libc::S_IFCHR, 0) };
        assert_eq!(
            rc,
            0,
            "mknod {}: {}",
            path.display(),
            io::Error::last_os_error()
        );
    }

    pub fn set_opaque(path: &Path, value: &[u8]) {
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: both strings are NUL-terminated and `value` is valid for reads.
        let rc = unsafe {
            libc::lsetxattr(
                c_path.as_ptr(),
                OPAQUE_XATTR.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        assert_eq!(
            rc,
            0,
            "lsetxattr {}: {}",
            path.display(),
            io::Error::last_os_error()
        );
    }

    #[test]
    fn whiteout_and_opaque_detection() {
        let dir = tempfile::tempdir().unwrap();
        let wh = dir.path().join("wh");
        make_whiteout(&wh);
        assert!(is_whiteout(&fs::symlink_metadata(&wh).unwrap()));
        assert!(!is_whiteout(&fs::symlink_metadata(dir.path()).unwrap()));

        let plain = dir.path().join("plain");
        let opaque = dir.path().join("opaque");
        let xwhiteouts = dir.path().join("x");
        for d in [&plain, &opaque, &xwhiteouts] {
            fs::create_dir(d).unwrap();
        }
        set_opaque(&opaque, b"y");
        set_opaque(&xwhiteouts, b"x");
        assert!(!is_opaque(&plain).unwrap());
        assert!(is_opaque(&opaque).unwrap());
        assert!(!is_opaque(&xwhiteouts).unwrap());
    }
}
