//! Path helpers.

use std::cmp::Ordering;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// Returns `path` as an absolute path with `.` and `..` removed lexically,
/// without resolving symlinks (same result as `realpath -s`).
/// Relative paths are joined to the current directory.
pub fn absolute_lexical(path: &Path) -> io::Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(normalize(&joined))
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// `$HOME` as an absolute path with symlinks kept.
pub fn home_dir() -> Result<PathBuf, String> {
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) if home.is_absolute() => {
            absolute_lexical(&home).map_err(|e| format!("$HOME: {e}"))
        }
        _ => Err("$HOME must be set to an absolute path".to_owned()),
    }
}

/// Resolves symlinks in the longest existing prefix of `path` and appends the
/// remaining components unchanged. `path` must be absolute.
pub fn canonicalize_existing_prefix(path: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match std::fs::canonicalize(existing) {
            Ok(mut resolved) => {
                resolved.extend(missing.iter().rev());
                return Ok(resolved);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match (existing.parent(), existing.file_name()) {
                    (Some(parent), Some(name)) => {
                        missing.push(name);
                        existing = parent;
                    }
                    _ => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// True if `a` and `b` are the same path or one is an ancestor of the other.
/// Compares whole components, so `/a/bc` does not overlap `/a/b`.
pub fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Compares paths component by component in natural order: within a
/// component, runs of ASCII digits compare by numeric value (`file2` < `file10`)
/// and other bytes compare bytewise. Numerically equal runs with more leading
/// zeros sort after (`1` < `01`).
pub fn natural_cmp(a: &Path, b: &Path) -> Ordering {
    let mut a = a.components();
    let mut b = b.components();
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let ord = natural_cmp_bytes(x.as_os_str().as_bytes(), y.as_os_str().as_bytes());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn natural_cmp_bytes(a: &[u8], b: &[u8]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let end_a = i + a[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            let end_b = j + b[j..].iter().take_while(|c| c.is_ascii_digit()).count();
            let num_a = trim_leading_zeros(&a[i..end_a]);
            let num_b = trim_leading_zeros(&b[j..end_b]);
            let ord = num_a
                .len()
                .cmp(&num_b.len())
                .then_with(|| num_a.cmp(num_b))
                .then_with(|| (end_a - i).cmp(&(end_b - j)));
            if ord != Ordering::Equal {
                return ord;
            }
            (i, j) = (end_a, end_b);
        } else {
            let ord = a[i].cmp(&b[j]);
            if ord != Ordering::Equal {
                return ord;
            }
            (i, j) = (i + 1, j + 1);
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

fn trim_leading_zeros(digits: &[u8]) -> &[u8] {
    let zeros = digits.iter().take_while(|&&c| c == b'0').count();
    &digits[zeros..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_removes_dot_and_dotdot() {
        assert_eq!(normalize(Path::new("/a/./b/../c/")), Path::new("/a/c"));
        assert_eq!(normalize(Path::new("/../a")), Path::new("/a"));
        assert_eq!(normalize(Path::new("/")), Path::new("/"));
    }

    #[test]
    fn absolute_lexical_keeps_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(absolute_lexical(&link).unwrap(), link);
    }

    #[test]
    fn canonicalize_existing_prefix_appends_missing_components() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            canonicalize_existing_prefix(&link.join("x/y")).unwrap(),
            real.join("x/y")
        );
    }

    #[test]
    fn natural_cmp_orders_numbers_by_value() {
        let mut names = [
            "file10.txt",
            "file2.txt",
            "file1.txt",
            "file01.txt",
            "a/b",
            "a.txt",
            "img_9_2",
            "img_9_10",
            "123456789012345678901234567890",
            "99",
            "B",
            "a",
        ];
        names.sort_by(|a, b| natural_cmp(Path::new(a), Path::new(b)));
        assert_eq!(
            names,
            [
                "99",
                "123456789012345678901234567890",
                "B",
                "a",
                "a/b",
                "a.txt",
                "file1.txt",
                "file01.txt",
                "file2.txt",
                "file10.txt",
                "img_9_2",
                "img_9_10",
            ]
        );
        assert_eq!(
            natural_cmp(Path::new("x1"), Path::new("x1")),
            Ordering::Equal
        );
    }

    #[test]
    fn overlaps_compares_components() {
        assert!(overlaps(Path::new("/a/b"), Path::new("/a/b")));
        assert!(overlaps(Path::new("/a"), Path::new("/a/b")));
        assert!(overlaps(Path::new("/a/b/c"), Path::new("/a/b")));
        assert!(!overlaps(Path::new("/a/b"), Path::new("/a/bc")));
        assert!(!overlaps(Path::new("/a/b"), Path::new("/a/c")));
    }
}
