//! State directories: `${XDG_STATE_HOME:-~/.local/state}/deltawrap/<id>/`
//! holding the overlay's `upper/` and `work/`, a `meta` JSON file and the
//! `baseline` of SRC.

use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, SecondsFormat};
use serde::{Deserialize, Serialize};

use crate::{baseline, paths};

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

    /// Takes the exclusive lock on the state for `apply`, rejecting any
    /// running `launch` or `apply` whose SRC overlaps `src`.
    /// The lock is held until the returned file is closed.
    pub fn lock_apply(&self, src: &Path) -> Result<File, String> {
        let base = self
            .dir
            .parent()
            .ok_or_else(|| format!("{}: missing parent directory", self.dir.display()))?;
        let _base_lock = lock_base(base)?;
        let lock = try_lock_dir(&self.dir, LockKind::Apply, &self.id)?;
        check_overlapping_active(base, Some(&self.id), src, LockKind::Apply)?;
        Ok(lock)
    }
}

#[derive(Clone, Copy)]
enum LockKind {
    /// Shared lock held by `launch`; conflicts only with active `apply`s.
    Launch,
    /// Exclusive lock held by `apply`; conflicts with any active `launch` or `apply`.
    Apply,
}

fn lock_base(base: &Path) -> Result<File, String> {
    let dir = File::open(base).map_err(|e| format!("{}: {e}", base.display()))?;
    dir.lock()
        .map_err(|e| format!("cannot lock {}: {e}", base.display()))?;
    Ok(dir)
}

fn try_lock_dir(dir: &Path, kind: LockKind, id: &str) -> Result<File, String> {
    let file = File::open(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let locked = match kind {
        LockKind::Launch => file.try_lock_shared(),
        LockKind::Apply => file.try_lock(),
    };
    match locked {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(format!("state {id} is in use by a running launch or apply"))
        }
        Err(TryLockError::Error(e)) => Err(format!("cannot lock {}: {e}", dir.display())),
    }
}

fn check_overlapping_active(
    base: &Path,
    skip_id: Option<&str>,
    src: &Path,
    kind: LockKind,
) -> Result<(), String> {
    let entries = match fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", base.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", base.display()))?;
        let name = entry.file_name();
        if skip_id.is_some_and(|id| name == OsStr::new(id)) {
            continue;
        }
        let other_dir = entry.path();
        let meta = match fs::symlink_metadata(&other_dir) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", other_dir.display())),
        };
        if !meta.is_dir() {
            continue;
        }
        let file = match File::open(&other_dir) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", other_dir.display())),
        };
        let probe = match kind {
            LockKind::Launch => file.try_lock_shared(),
            LockKind::Apply => file.try_lock(),
        };
        match probe {
            Ok(()) => continue,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", other_dir.display()));
            }
        }
        let meta_path = other_dir.join("meta");
        let bytes = match fs::read(&meta_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot read {}: {e}", meta_path.display())),
        };
        let other_meta: Meta = serde_json::from_slice(&bytes)
            .map_err(|e| format!("cannot parse {}: {e}", meta_path.display()))?;
        if paths::overlaps(src, &other_meta.src) {
            let what = match kind {
                LockKind::Launch => "a running apply",
                LockKind::Apply => "a running launch or apply",
            };
            return Err(format!(
                "src {} overlaps state {} ({}) which is in use by {what}",
                src.display(),
                name.to_string_lossy(),
                other_meta.src.display()
            ));
        }
    }
    Ok(())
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
    /// Read-only bind mounts passed via `--ro`.
    #[serde(default)]
    pub ro: Vec<PathBuf>,
    /// Read-write bind mounts passed via `--rw`.
    #[serde(default)]
    pub rw: Vec<PathBuf>,
    /// Environment variables passed via `--env`, formatted as `KEY=VALUE`.
    #[serde(default)]
    pub env: Vec<String>,
}

/// Parameters recorded in `meta` when creating a new state.
pub struct LaunchSpec<'a> {
    pub src: &'a Path,
    pub mount: &'a Path,
    pub ro: &'a [PathBuf],
    pub rw: &'a [PathBuf],
    pub env: &'a [(String, String)],
    pub command: &'a [OsString],
}

/// Runtime status of a state directory, determined by probing its directory lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Applying,
    Stopped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Applying => "applying",
            Status::Stopped => "stopped",
        }
    }
}

/// A state directory together with its parsed metadata and live status.
pub struct Entry {
    pub state: State,
    pub meta: Meta,
    pub status: Status,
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

/// Creates `<base>/<id>/` with `upper/`, `work/`, `baseline` and `meta`, and
/// returns it with a shared launch lock held.
/// The id is `<YYYYmmdd-HHMM>-<src name>-<4 random alphanumerics>`; the directory
/// is created exclusively and the random part is regenerated on collision.
/// Fails if an active `apply` overlaps `src`.
/// On error nothing is left under `base` except `base` itself.
pub fn create(
    base: &Path,
    spec: &LaunchSpec<'_>,
    now: DateTime<Local>,
) -> Result<(State, File), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(base)
        .map_err(|e| format!("cannot create {}: {e}", base.display()))?;

    {
        let _base_lock = lock_base(base)?;
        check_overlapping_active(base, None, spec.src, LockKind::Launch)?;
    }

    let prefix = format!("{}-{}-", now.format("%Y%m%d-%H%M"), src_name(spec.src));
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
    baseline::write(spec.src, &baseline_path)
        .map_err(|e| format!("cannot write {}: {e}", baseline_path.display()))?;

    let meta = Meta {
        version: META_VERSION,
        id: id.clone(),
        src: spec.src.to_path_buf(),
        mount: spec.mount.to_path_buf(),
        started_at: now.to_rfc3339_opts(SecondsFormat::Secs, false),
        command: spec
            .command
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        ro: spec.ro.to_vec(),
        rw: spec.rw.to_vec(),
        env: spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
    };
    let mut json =
        serde_json::to_vec_pretty(&meta).map_err(|e| format!("cannot encode meta: {e}"))?;
    json.push(b'\n');
    let meta_path = dir.path().join("meta");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&meta_path)
        .and_then(|mut f| f.write_all(&json))
        .map_err(|e| format!("cannot write {}: {e}", meta_path.display()))?;

    let _base_lock = lock_base(base)?;
    check_overlapping_active(base, Some(&id), spec.src, LockKind::Launch)?;
    let lock = try_lock_dir(dir.path(), LockKind::Launch, &id)?;
    Ok((
        State {
            id,
            dir: dir.keep(),
        },
        lock,
    ))
}

fn parse_meta(meta_path: &Path, bytes: &[u8]) -> Result<Meta, String> {
    let meta: Meta = serde_json::from_slice(bytes)
        .map_err(|e| format!("cannot parse {}: {e}", meta_path.display()))?;
    if meta.version != META_VERSION {
        return Err(format!(
            "{}: unsupported meta version {} (expected {META_VERSION})",
            meta_path.display(),
            meta.version
        ));
    }
    Ok(meta)
}

fn probe_status(dir: &Path) -> Result<Option<Status>, String> {
    let file = match File::open(dir) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(Status::Stopped)),
        Err(TryLockError::WouldBlock) => match file.try_lock_shared() {
            Ok(()) => Ok(Some(Status::Running)),
            Err(TryLockError::WouldBlock) => Ok(Some(Status::Applying)),
            Err(TryLockError::Error(e)) => Err(format!("cannot lock {}: {e}", dir.display())),
        },
        Err(TryLockError::Error(e)) => Err(format!("cannot lock {}: {e}", dir.display())),
    }
}

fn cmp_entries_newest_first(a: &Entry, b: &Entry) -> Ordering {
    let ts_a = DateTime::parse_from_rfc3339(&a.meta.started_at)
        .ok()
        .map(|dt| (dt.timestamp(), dt.timestamp_subsec_nanos()));
    let ts_b = DateTime::parse_from_rfc3339(&b.meta.started_at)
        .ok()
        .map(|dt| (dt.timestamp(), dt.timestamp_subsec_nanos()));
    let ord = match (ts_a, ts_b) {
        (Some(ta), Some(tb)) => tb.cmp(&ta),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => b.meta.started_at.cmp(&a.meta.started_at),
    };
    ord.then_with(|| b.state.id.cmp(&a.state.id))
}

/// Lists all states under `base`, sorted newest-first, along with warnings for
/// directories whose `meta` could not be read, parsed, or matched `META_VERSION`.
/// Returns empty lists if `base` does not exist yet.
pub fn list(base: &Path) -> Result<(Vec<Entry>, Vec<String>), String> {
    let base_file = match File::open(base) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(format!("{}: {e}", base.display())),
    };
    base_file
        .lock()
        .map_err(|e| format!("cannot lock {}: {e}", base.display()))?;

    let dir_entries = match fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(format!("{}: {e}", base.display())),
    };

    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    for entry in dir_entries {
        let entry = entry.map_err(|e| format!("{}: {e}", base.display()))?;
        let name = entry.file_name();
        let dir = entry.path();
        let fs_meta = match fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        if !fs_meta.is_dir() {
            continue;
        }
        let Some(status) = probe_status(&dir)? else {
            continue;
        };
        let meta_path = dir.join("meta");
        let bytes = match fs::read(&meta_path) {
            Ok(b) => b,
            Err(e) => {
                warnings.push(format!("cannot read {}: {e}", meta_path.display()));
                continue;
            }
        };
        let meta = match parse_meta(&meta_path, &bytes) {
            Ok(m) => m,
            Err(e) => {
                warnings.push(e);
                continue;
            }
        };
        entries.push(Entry {
            state: State {
                id: name.to_string_lossy().into_owned(),
                dir,
            },
            meta,
            status,
        });
    }
    entries.sort_by(cmp_entries_newest_first);
    Ok((entries, warnings))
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
    let meta = parse_meta(&meta_path, &bytes)?;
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
        let ro = [PathBuf::from("/opt/tool")];
        let rw = [PathBuf::from("/tmp/cache")];
        let env = [("FOO".to_owned(), "bar=baz".to_owned())];
        let command = [OsString::from("claude"), OsString::from("--flag")];
        let spec = LaunchSpec {
            src: &src,
            mount: &src,
            ro: &ro,
            rw: &rw,
            env: &env,
            command: &command,
        };

        let (state, lock) = create(&base, &spec, now).unwrap();
        assert!(state.baseline().is_file());
        assert!(state.lock_apply(&src).is_err());
        drop(lock);
        let apply_lock = state.lock_apply(&src).unwrap();
        assert!(state.lock_apply(&src).is_err());
        drop(apply_lock);
        assert!(state.lock_apply(&src).is_ok());

        let random = state.id.strip_prefix("20261208-2236-Downloads-").unwrap();
        assert_eq!(random.len(), 4);
        assert!(random.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_eq!(state.dir, base.join(&state.id));
        assert!(state.upper().is_dir());
        assert!(state.work().is_dir());
        let mode = fs::metadata(&state.dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let meta_mode = fs::metadata(state.dir.join("meta"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(meta_mode, 0o600);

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
        assert_eq!(meta["ro"], serde_json::json!(["/opt/tool"]));
        assert_eq!(meta["rw"], serde_json::json!(["/tmp/cache"]));
        assert_eq!(meta["env"], serde_json::json!(["FOO=bar=baz"]));

        let (opened, read) = open(&base, &state.id).unwrap();
        assert_eq!(opened.dir, state.dir);
        assert_eq!(read.src, src);
        assert_eq!(read.command, ["claude", "--flag"]);
        assert_eq!(read.ro, [PathBuf::from("/opt/tool")]);
        assert_eq!(read.rw, [PathBuf::from("/tmp/cache")]);
        assert_eq!(read.env, ["FOO=bar=baz"]);
    }

    #[test]
    fn legacy_meta_without_mounts_or_env_opens_and_lists() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("legacy");
        fs::create_dir(&dir).unwrap();
        let meta = r#"{"version":1,"id":"legacy","src":"/s","mount":"/s","started_at":"2026-12-08T22:36:12+09:00","command":["bash"]}"#;
        fs::write(dir.join("meta"), meta).unwrap();

        let (_, opened) = open(base.path(), "legacy").unwrap();
        assert!(opened.ro.is_empty());
        assert!(opened.rw.is_empty());
        assert!(opened.env.is_empty());

        let (entries, warnings) = list(base.path()).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].state.id, "legacy");
        assert_eq!(entries[0].status, Status::Stopped);
        assert!(entries[0].meta.ro.is_empty());
        assert!(entries[0].meta.rw.is_empty());
        assert!(entries[0].meta.env.is_empty());
    }

    #[test]
    fn list_reports_statuses_warnings_and_sorts_newest_first() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("deltawrap");

        // Missing base returns empty result without error.
        let (entries, warnings) = list(&base).unwrap();
        assert!(entries.is_empty());
        assert!(warnings.is_empty());

        let src_a = root.path().join("a");
        let src_b = root.path().join("b");
        let src_c = root.path().join("c");
        for d in [&src_a, &src_b, &src_c] {
            fs::create_dir(d).unwrap();
        }
        let command = [OsString::from("sh")];
        let spec_for = |src| LaunchSpec {
            src,
            mount: src,
            ro: &[],
            rw: &[],
            env: &[],
            command: &command,
        };
        let t1 = Local.with_ymd_and_hms(2026, 12, 8, 10, 0, 0).unwrap();
        let t2 = Local.with_ymd_and_hms(2026, 12, 8, 11, 0, 0).unwrap();
        let t3 = Local.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap();

        let (s_stopped, lock_stopped) = create(&base, &spec_for(&src_a), t1).unwrap();
        drop(lock_stopped);
        let (s_running, _lock_running) = create(&base, &spec_for(&src_b), t2).unwrap();
        let (s_applying, lock_applying) = create(&base, &spec_for(&src_c), t3).unwrap();
        drop(lock_applying);
        let _apply_guard = s_applying.lock_apply(&src_c).unwrap();

        // Non-directory entry should be ignored silently.
        fs::write(base.join("stray-file"), "x").unwrap();

        // Broken and unsupported-version meta dirs should warn without aborting.
        let bad_dir = base.join("broken");
        fs::create_dir(&bad_dir).unwrap();
        fs::write(bad_dir.join("meta"), "{not json").unwrap();

        let missing_meta = base.join("empty-dir");
        fs::create_dir(&missing_meta).unwrap();

        let old_ver = base.join("v2");
        fs::create_dir(&old_ver).unwrap();
        fs::write(
            old_ver.join("meta"),
            r#"{"version":2,"id":"v2","src":"/x","mount":"/x","started_at":"","command":[]}"#,
        )
        .unwrap();

        let (entries, warnings) = list(&base).unwrap();
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        let got: Vec<(&str, Status)> = entries
            .iter()
            .map(|e| (e.state.id.as_str(), e.status))
            .collect();
        assert_eq!(
            got,
            vec![
                (s_applying.id.as_str(), Status::Applying),
                (s_running.id.as_str(), Status::Running),
                (s_stopped.id.as_str(), Status::Stopped),
            ]
        );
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

    #[test]
    fn locks_reject_overlapping_src_and_allow_parallel_launches() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("deltawrap");
        let parent = root.path().join("work");
        let child = parent.join("sub");
        let sibling = root.path().join("other");
        for dir in [&parent, &child, &sibling] {
            fs::create_dir_all(dir).unwrap();
        }
        let now = Local.with_ymd_and_hms(2026, 12, 8, 22, 36, 12).unwrap();
        let command = [OsString::from("sh")];
        let spec_for = |src| LaunchSpec {
            src,
            mount: src,
            ro: &[],
            rw: &[],
            env: &[],
            command: &command,
        };

        let (s_sibling, lock_sibling) = create(&base, &spec_for(&sibling), now).unwrap();
        drop(lock_sibling);

        // Parallel launches on overlapping paths are allowed.
        let (s_parent, lock_parent) = create(&base, &spec_for(&parent), now).unwrap();
        let (s_child, lock_child) = create(&base, &spec_for(&child), now).unwrap();

        // While launch on parent is held, child apply is blocked, sibling apply succeeds.
        assert!(s_child.lock_apply(&child).is_err());
        let sibling_apply = s_sibling.lock_apply(&sibling).unwrap();
        drop(sibling_apply);

        // While launch on child is held, parent apply is blocked.
        drop(lock_parent);
        assert!(s_parent.lock_apply(&parent).is_err());
        drop(lock_child);

        // While apply on parent is held, child launch and apply are blocked (without
        // leaving a stray state dir), sibling launch succeeds.
        let count_before = fs::read_dir(&base).unwrap().count();
        let parent_apply = s_parent.lock_apply(&parent).unwrap();
        assert!(create(&base, &spec_for(&child), now).is_err());
        assert_eq!(fs::read_dir(&base).unwrap().count(), count_before);
        assert!(s_child.lock_apply(&child).is_err());
        let (_, lock_sibling) = create(&base, &spec_for(&sibling), now).unwrap();
        drop(lock_sibling);
        drop(parent_apply);

        // While apply on child is held, parent launch and apply are blocked.
        let child_apply = s_child.lock_apply(&child).unwrap();
        assert!(create(&base, &spec_for(&parent), now).is_err());
        assert!(s_parent.lock_apply(&parent).is_err());
        drop(child_apply);
    }
}
