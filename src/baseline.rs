//! The baseline: what SRC looked like when `launch` started.
//! `apply` compares SRC with it to find entries changed on the host since then.
//! File contents are not read, so an edit that keeps a file's size, mtime and
//! mode goes unnoticed.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::diff::{self, Kind};

const HEADER: &[u8] = b"deltawrap-baseline 1";

/// The recorded properties of one entry.
#[derive(Debug, Clone)]
pub struct Record {
    pub kind: Kind,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    /// Permission bits including setuid, setgid and sticky.
    pub mode: u32,
    /// Symlink target; empty for other kinds.
    pub target: PathBuf,
}

impl Record {
    /// Reads the entry at `path` without following a symlink.
    pub fn read(path: &Path) -> io::Result<Self> {
        Self::from_metadata(path, &fs::symlink_metadata(path)?)
    }

    fn from_metadata(path: &Path, meta: &Metadata) -> io::Result<Self> {
        let kind = diff::kind(meta);
        Ok(Record {
            kind,
            size: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            mode: diff::mode(meta),
            target: match kind {
                Kind::Symlink => fs::read_link(path)?,
                _ => PathBuf::new(),
            },
        })
    }

    /// True if both describe the same state of an entry. Files compare by size,
    /// mtime and mode, symlinks by target, and other kinds by kind alone: a
    /// directory's mtime changes whenever a child is added or removed.
    pub fn same(&self, other: &Record) -> bool {
        self.kind == other.kind
            && match self.kind {
                Kind::File => {
                    (self.size, self.mtime, self.mtime_nsec, self.mode)
                        == (other.size, other.mtime, other.mtime_nsec, other.mode)
                }
                Kind::Symlink => self.target == other.target,
                Kind::Dir | Kind::Other => true,
            }
    }
}

/// Entries by path relative to SRC.
pub type Baseline = HashMap<PathBuf, Record>;

/// Records everything under `src` in a new file at `file`.
/// Entries that cannot be read are left out with a warning; `apply` then treats
/// changes to them as conflicts.
///
/// The file is a sequence of NUL-terminated fields: a header, then for each entry
/// `<kind> <size> <mtime> <nsec> <mode>`, the path, and the symlink target.
pub fn write(src: &Path, file: &Path) -> io::Result<()> {
    let mut first = Some(fs::read_dir(src)?);
    let mut out = BufWriter::new(File::create_new(file)?);
    out.write_all(HEADER)?;
    out.write_all(b"\0")?;
    let mut pending = vec![PathBuf::new()];
    while let Some(dir) = pending.pop() {
        let entries = match first
            .take()
            .map_or_else(|| fs::read_dir(src.join(&dir)), Ok)
        {
            Ok(entries) => entries,
            Err(e) => {
                warn(&dir, &e);
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    warn(&dir, &e);
                    break;
                }
            };
            let path = dir.join(entry.file_name());
            let record = match Record::read(&src.join(&path)) {
                Ok(record) => record,
                Err(e) => {
                    warn(&path, &e);
                    continue;
                }
            };
            write!(
                out,
                "{} {} {} {} {}\0",
                kind_char(record.kind),
                record.size,
                record.mtime,
                record.mtime_nsec,
                record.mode
            )?;
            out.write_all(path.as_os_str().as_bytes())?;
            out.write_all(b"\0")?;
            out.write_all(record.target.as_os_str().as_bytes())?;
            out.write_all(b"\0")?;
            if record.kind == Kind::Dir {
                pending.push(path);
            }
        }
    }
    out.flush()
}

fn warn(path: &Path, e: &io::Error) {
    if e.kind() != io::ErrorKind::NotFound {
        eprintln!(
            "deltawrap: warning: not recorded in the baseline: {}: {e}",
            diff::escape(path)
        );
    }
}

/// Reads a file written by `write`. Returns `None` if there is none, as in states
/// created before baselines existed.
pub fn read(file: &Path) -> Result<Option<Baseline>, String> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", file.display())),
    };
    parse(&bytes)
        .map(Some)
        .ok_or_else(|| format!("cannot parse {}", file.display()))
}

fn parse(bytes: &[u8]) -> Option<Baseline> {
    let mut fields = bytes.strip_suffix(b"\0")?.split(|&b| b == 0);
    if fields.next()? != HEADER {
        return None;
    }
    let mut baseline = Baseline::new();
    while let Some(info) = fields.next() {
        let mut info = std::str::from_utf8(info).ok()?.split(' ');
        let kind = match info.next()? {
            "f" => Kind::File,
            "d" => Kind::Dir,
            "l" => Kind::Symlink,
            "o" => Kind::Other,
            _ => return None,
        };
        let record = Record {
            kind,
            size: info.next()?.parse().ok()?,
            mtime: info.next()?.parse().ok()?,
            mtime_nsec: info.next()?.parse().ok()?,
            mode: info.next()?.parse().ok()?,
            target: PathBuf::new(),
        };
        if info.next().is_some() {
            return None;
        }
        let path = PathBuf::from(OsStr::from_bytes(fields.next()?));
        let target = PathBuf::from(OsStr::from_bytes(fields.next()?));
        baseline.insert(path, Record { target, ..record });
    }
    Some(baseline)
}

fn kind_char(kind: Kind) -> char {
    match kind {
        Kind::File => 'f',
        Kind::Dir => 'd',
        Kind::Symlink => 'l',
        Kind::Other => 'o',
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn write_and_read_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("d")).unwrap();
        let odd = Path::new(OsStr::from_bytes(b"d/a\nb \xff"));
        fs::write(src.join(odd), "xyz").unwrap();
        symlink("some where", src.join("link")).unwrap();

        let file = dir.path().join("baseline");
        write(&src, &file).unwrap();
        let baseline = read(&file).unwrap().unwrap();

        assert_eq!(baseline.len(), 3);
        for path in [Path::new("d"), odd, Path::new("link")] {
            assert!(baseline[path].same(&Record::read(&src.join(path)).unwrap()));
        }
        assert_eq!(baseline[odd].size, 3);
        assert_eq!(baseline[Path::new("link")].target, Path::new("some where"));
    }

    #[test]
    fn read_handles_missing_empty_and_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("baseline");
        assert!(read(&file).unwrap().is_none());
        fs::write(&file, "").unwrap();
        assert!(read(&file).is_err());
        fs::write(&file, b"deltawrap-baseline 1\0").unwrap();
        assert!(read(&file).unwrap().unwrap().is_empty());
        fs::write(&file, b"deltawrap-baseline 1\0f 1 1 1 1\0path\0").unwrap();
        assert!(read(&file).is_err());
        fs::write(&file, b"deltawrap-baseline 1\0f 1 1 1 1 extra\0path\0\0").unwrap();
        assert!(read(&file).is_err());
    }

    #[test]
    fn write_fails_when_src_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("baseline");
        assert!(write(&dir.path().join("missing"), &file).is_err());
        assert!(!file.exists());
    }
}
