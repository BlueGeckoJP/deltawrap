//! State directories: `${XDG_STATE_HOME:-~/.local/state}/deltawrap/<id>/`
//! holding the overlay's `upper/` and `work/`, a `meta` JSON file and the
//! `baseline` of SRC.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, Permissions, TryLockError};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, SecondsFormat};
use serde::{Deserialize, Serialize};

use crate::baseline;

/// Format version written to `meta`.
const META_VERSION: u32 = 1;
/// Maximum length of the src name part of an id.
const NAME_MAX: usize = 20;

pub struct State {
    pub id: String,
    pub dir: PathBuf,
}

impl State {
    pub fn upper(&self) -> PathBuf {
        self.dir.join("upper")
    }

    pub fn work(&self) -> PathBuf {
        self.dir.join("work")
    }

    pub fn baseline(&self) -> PathBuf {
        self.dir.join("baseline")
    }

    /// Takes the exclusive lock on the state, held until the returned file is
    /// closed. `launch` holds it while the sandbox runs and `apply` while it works.
    /// The file is close-on-exec, so the sandboxed process does not get it.
    pub fn lock(&self) -> Result<File, String> {
        let dir = File::open(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        match dir.try_lock() {
            Ok(()) => Ok(dir),
            Err(TryLockError::WouldBlock) => Err(format!(
                "state {} is in use by a running launch or apply",
                self.id
            )),
            Err(TryLockError::Error(e)) => Err(format!("cannot lock {}: {e}", self.dir.display())),
        }
    }
}

/// Contents of the `meta` file.
#[derive(Serialize, Deserialize)]
pub struct Meta {
    pub version: u32,
    pub id: String,
    /// Absolute path of the overlay's lower directory on the host.
    pub src: PathBuf,
    /// Path where the overlay is mounted inside the sandbox.
    pub mount: PathBuf,
    /// RFC 3339 local time at which `launch` created the state.
    pub started_at: String,
    /// COMMAND and ARGS given to `launch`.
    pub command: Vec<String>,
}

/// Returns `${XDG_STATE_HOME}/deltawrap`, or `~/.local/state/deltawrap` when
/// `XDG_STATE_HOME` is unset, empty or relative.
pub fn base_dir(home: &Path) -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/state"))
        .join("deltawrap")
}

/// Creates `<base>/<id>/` with `upper/`, `work/`, `baseline` and `meta`.
/// The id is `<YYYYmmdd-HHMM>-<src name>-<4 random alphanumerics>`; the directory
/// is created exclusively and the random part is regenerated on collision.
/// On error nothing is left under `base` except `base` itself.
pub fn create(
    base: &Path,
    src: &Path,
    mount: &Path,
    command: &[OsString],
    now: DateTime<Local>,
) -> Result<State, String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(base)
        .map_err(|e| format!("cannot create {}: {e}", base.display()))?;

    let prefix = format!("{}-{}-", now.format("%Y%m%d-%H%M"), src_name(src));
    // TempDir removes the directory on drop unless keep() is called.
    let dir = tempfile::Builder::new()
        .prefix(&prefix)
        .rand_bytes(4)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(base)
        .map_err(|e| format!("cannot create state directory in {}: {e}", base.display()))?;
    let id = dir
        .path()
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();

    for sub in ["upper", "work"] {
        let path = dir.path().join(sub);
        fs::create_dir(&path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    }

    let baseline_path = dir.path().join("baseline");
    baseline::write(src, &baseline_path)
        .map_err(|e| format!("cannot write {}: {e}", baseline_path.display()))?;

    let meta = Meta {
        version: META_VERSION,
        id: id.clone(),
        src: src.to_path_buf(),
        mount: mount.to_path_buf(),
        started_at: now.to_rfc3339_opts(SecondsFormat::Secs, false),
        command: command
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
    };
    let mut json =
        serde_json::to_vec_pretty(&meta).map_err(|e| format!("cannot encode meta: {e}"))?;
    json.push(b'\n');
    let meta_path = dir.path().join("meta");
    fs::write(&meta_path, json)
        .map_err(|e| format!("cannot write {}: {e}", meta_path.display()))?;

    Ok(State {
        id,
        dir: dir.keep(),
    })
}

/// Opens the existing state `<base>/<id>/` and reads its `meta`.
/// `id` must be a single path component.
pub fn open(base: &Path, id: &str) -> Result<(State, Meta), String> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') {
        return Err(format!("invalid state id {id:?}"));
    }
    let dir = base.join(id);
    let meta_path = dir.join("meta");
    let bytes = fs::read(&meta_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound && !dir.exists() {
            format!("no state {id:?} in {}", base.display())
        } else {
            format!("cannot read {}: {e}", meta_path.display())
        }
    })?;
    let meta: Meta = serde_json::from_slice(&bytes)
        .map_err(|e| format!("cannot parse {}: {e}", meta_path.display()))?;
    if meta.version != META_VERSION {
        return Err(format!(
            "{}: unsupported meta version {} (expected {META_VERSION})",
            meta_path.display(),
            meta.version
        ));
    }
    Ok((
        State {
            id: id.to_owned(),
            dir,
        },
        meta,
    ))
}

/// The basename of `src` with characters outside `A-Za-z0-9._-` replaced by `_`,
/// truncated to `NAME_MAX` characters.
fn src_name(src: &Path) -> String {
    src.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(NAME_MAX)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn src_name_replaces_and_truncates() {
        assert_eq!(src_name(Path::new("/x/Downloads")), "Downloads");
        assert_eq!(src_name(Path::new("/x/my files (1)")), "my_files__1_");
        assert_eq!(src_name(Path::new("/x/ダウンロード")), "______");
        assert_eq!(src_name(Path::new("/x/.config")), ".config");
        assert_eq!(
            src_name(Path::new("/x/abcdefghijklmnopqrstuvwxyz")),
            "abcdefghijklmnopqrst"
        );
    }

    #[test]
    fn create_makes_layout_and_meta() {
        let base_parent = tempfile::tempdir().unwrap();
        let base = base_parent.path().join("deltawrap");
        let now = Local.with_ymd_and_hms(2026, 12, 8, 22, 36, 12).unwrap();
        let src = base_parent.path().join("Downloads");
        fs::create_dir(&src).unwrap();
        let command = [OsString::from("claude"), OsString::from("--flag")];

        let state = create(&base, &src, &src, &command, now).unwrap();
        assert!(state.baseline().is_file());
        let lock = state.lock().unwrap();
        assert!(state.lock().is_err());
        drop(lock);
        assert!(state.lock().is_ok());

        let random = state.id.strip_prefix("20261208-2236-Downloads-").unwrap();
        assert_eq!(random.len(), 4);
        assert!(random.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_eq!(state.dir, base.join(&state.id));
        assert!(state.upper().is_dir());
        assert!(state.work().is_dir());
        let mode = fs::metadata(&state.dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let meta: serde_json::Value =
            serde_json::from_slice(&fs::read(state.dir.join("meta")).unwrap()).unwrap();
        assert_eq!(meta["version"], 1);
        assert_eq!(meta["id"], state.id.as_str());
        assert_eq!(meta["src"], src.to_str().unwrap());
        assert_eq!(meta["mount"], src.to_str().unwrap());
        assert_eq!(
            meta["started_at"],
            now.to_rfc3339_opts(SecondsFormat::Secs, false)
        );
        assert_eq!(meta["command"], serde_json::json!(["claude", "--flag"]));

        let (opened, read) = open(&base, &state.id).unwrap();
        assert_eq!(opened.dir, state.dir);
        assert_eq!(read.src, src);
        assert_eq!(read.command, ["claude", "--flag"]);
    }

    #[test]
    fn open_rejects_bad_ids_and_versions() {
        let base = tempfile::tempdir().unwrap();
        for id in ["", ".", "..", "../x", "a/b", "missing"] {
            assert!(open(base.path(), id).is_err(), "{id:?}");
        }
        let dir = base.path().join("old");
        fs::create_dir(&dir).unwrap();
        let meta =
            r#"{"version":2,"id":"old","src":"/s","mount":"/s","started_at":"","command":[]}"#;
        fs::write(dir.join("meta"), meta).unwrap();
        assert!(open(base.path(), "old").is_err());
    }
}
