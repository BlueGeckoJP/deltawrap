//! `deltawrap apply`: writes the changes of a state back to SRC.
//!
//! `plan` decides what happens to each changed path without writing anything;
//! `execute` then does the writing. Upper is untrusted (see `diff`), and SRC may
//! change at any time, so parent directories are opened one component at a time
//! without following symlinks and entries are accessed relative to them.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, DirBuilder, File, FileTimes, OpenOptions, Permissions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::baseline::{self, Baseline, Record};
use crate::diff::{self, Change, ColorWhen, Kind, escape};
use crate::{overlay, paths, state};

/// Mode bits carried over from upper: all but setuid and setgid.
const MODE_MASK: u32 = 0o1777;

#[derive(clap::Args)]
pub struct Args {
    /// Do not ask for confirmation
    #[arg(long)]
    yes: bool,

    /// Overwrite entries that also changed in SRC since launch, and accept states without a baseline
    #[arg(long)]
    force: bool,

    /// Color each line by status; `--color` alone means `always`
    #[arg(
        long,
        value_name = "WHEN",
        value_enum,
        default_value = "auto",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "always"
    )]
    color: ColorWhen,

    /// State id printed by `deltawrap launch`
    id: String,
}

pub fn run(args: Args) -> Result<ExitCode, String> {
    let home = paths::home_dir()?;
    let (state, meta) = state::open(&state::base_dir(&home), &args.id)?;
    let _lock = state.lock_apply(&meta.src)?;
    diff::check_src(&meta.src)?;
    let baseline = baseline::read(&state.baseline())?;
    if baseline.is_none() && !args.force {
        return Err(format!(
            "state {} has no record of SRC at launch, so changes made in SRC since then \
             cannot be detected; pass --force to apply anyway",
            state.id
        ));
    }

    let src = Root::open(&meta.src)?;
    let upper = Root::open(&state.upper())?;
    let changes = diff::compute(&meta.src, &state.upper())?;
    let plan = plan(&changes, &src, &upper, baseline.as_ref(), args.force)?;

    for path in plan.paths(Verdict::KeepHost) {
        eprintln!("deltawrap: kept (changed only in SRC): {}", escape(path));
    }
    for (path, item) in &plan.items {
        if item.verdict == Verdict::Unsupported
            && item.upper.as_ref().is_some_and(|u| u.kind == Kind::Other)
        {
            eprintln!(
                "deltawrap: warning: skipped (FIFO, socket or device): {}",
                escape(path)
            );
        }
    }
    let conflicts: Vec<&Path> = plan.paths(Verdict::Conflict).collect();
    if !conflicts.is_empty() {
        for path in &conflicts {
            eprintln!("deltawrap: conflict: {}", escape(path));
        }
        return Err(format!(
            "{} path(s) also changed in SRC since launch; nothing was applied \
             (--force overwrites them)",
            conflicts.len()
        ));
    }
    for path in plan.paths(Verdict::Overwrite) {
        eprintln!(
            "deltawrap: warning: overwrites a change in SRC: {}",
            escape(path)
        );
    }

    let changes = plan.applied_changes(changes);
    if changes.is_empty() {
        eprintln!("deltawrap: nothing to apply");
        return Ok(ExitCode::SUCCESS);
    }
    diff::print(&changes, args.color.resolve()).map_err(|e| format!("cannot write output: {e}"))?;
    if !args.yes && !confirm(changes.len(), &meta.src)? {
        eprintln!("deltawrap: nothing was applied");
        return Ok(ExitCode::FAILURE);
    }

    // Installed after the prompt so that Ctrl-C there ends the process.
    let stop_signal = Arc::new(AtomicUsize::new(0));
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register_usize(signal, Arc::clone(&stop_signal), signal as usize)
            .map_err(|e| format!("cannot install signal handlers: {e}"))?;
    }
    if let Err(err) = execute(&plan, &src, &upper, &|| {
        stop_signal.load(Ordering::Relaxed) != 0
    }) {
        eprintln!("deltawrap: {}", err.message);
        if err.partial {
            if err.message.contains("changed in SRC while applying") {
                eprintln!(
                    "deltawrap: stopped partway; inspect the change in SRC before re-running"
                );
            } else {
                eprintln!(
                    "deltawrap: stopped partway; run the same command again to apply the rest"
                );
            }
        }
        let code = match stop_signal.load(Ordering::Relaxed) {
            0 => ExitCode::FAILURE,
            sig => ExitCode::from(u8::try_from(128 + sig).unwrap_or(1)),
        };
        return Ok(code);
    }
    eprintln!("deltawrap: applied {} change(s)", changes.len());
    Ok(ExitCode::SUCCESS)
}

fn confirm(count: usize, src: &Path) -> Result<bool, String> {
    if !io::stdin().is_terminal() {
        return Err("stdin is not a terminal; pass --yes to apply without confirmation".to_owned());
    }
    eprint!("Apply {count} change(s) to {}? [y/N] ", escape(src));
    let mut answer = String::new();
    let n = io::stdin()
        .read_line(&mut answer)
        .map_err(|e| format!("cannot read the answer: {e}"))?;
    if n == 0 {
        eprintln!();
    }
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// SRC is as it was at launch (or there is no baseline and `--force` is given).
    Apply,
    /// A conflict that `--force` overrides.
    Overwrite,
    /// Changed in both places.
    Conflict,
    /// Upper holds a copy of the entry as it was at launch; only SRC changed.
    KeepHost,
    /// SRC already has what would be written.
    Done,
    /// Upper has a FIFO, socket or device.
    Unsupported,
}

impl Verdict {
    fn applies(self) -> bool {
        matches!(self, Verdict::Apply | Verdict::Overwrite)
    }
}

/// What happens to one path. A rename is two items; a change of kind is one.
struct Item {
    /// The entry in upper to write, or `None` to delete the path.
    upper: Option<Record>,
    /// The entry in SRC when the plan was made.
    current: Option<Record>,
    verdict: Verdict,
}

/// Items by path; parents sort before their children.
struct Plan {
    items: BTreeMap<PathBuf, Item>,
    /// Sandbox-created directories already present in SRC (e.g. from an
    /// interrupted run) whose final mode and mtime still need to be applied.
    finish_dirs: BTreeMap<PathBuf, Record>,
}

impl Plan {
    fn paths(&self, verdict: Verdict) -> impl Iterator<Item = &Path> {
        self.items
            .iter()
            .filter(move |(_, item)| item.verdict == verdict)
            .map(|(path, _)| path.as_path())
    }

    /// The changes that will be made. A rename with only one applicable side
    /// becomes an addition or a deletion.
    fn applied_changes(&self, changes: Vec<Change>) -> Vec<Change> {
        let applies = |path: &Path| self.items[path].verdict.applies();
        let mut applied: Vec<Change> = changes
            .into_iter()
            .filter_map(|change| match change {
                Change::Renamed { from, to } => match (applies(&from), applies(&to)) {
                    (true, true) => Some(Change::Renamed { from, to }),
                    (true, false) => Some(Change::Deleted {
                        path: from,
                        kind: Kind::File,
                    }),
                    (false, true) => Some(Change::Added {
                        path: to,
                        kind: Kind::File,
                    }),
                    (false, false) => None,
                },
                Change::Added { ref path, .. }
                | Change::Deleted { ref path, .. }
                | Change::Modified { ref path, .. } => applies(path).then_some(change),
            })
            .collect();
        diff::sort(&mut applied);
        applied
    }
}

fn plan(
    changes: &[Change],
    src: &Root,
    upper: &Root,
    baseline: Option<&Baseline>,
    force: bool,
) -> Result<Plan, String> {
    // For each path: whether upper has an entry to write, and whether SRC has one.
    let mut sides: BTreeMap<&Path, (bool, bool)> = BTreeMap::new();
    for change in changes {
        match change {
            Change::Added { path, .. } => sides.entry(path).or_default().0 = true,
            Change::Deleted { path, .. } => sides.entry(path).or_default().1 = true,
            Change::Modified { path, .. } => *sides.entry(path).or_default() = (true, true),
            Change::Renamed { from, to } => {
                sides.entry(from).or_default().1 = true;
                sides.entry(to).or_default().0 = true;
            }
        }
    }

    let mut items = BTreeMap::new();
    for (&path, &(in_upper, in_src)) in &sides {
        let upper = match in_upper {
            true => Some(
                upper
                    .record(path)?
                    .ok_or_else(|| format!("{}: disappeared from the state", escape(path)))?,
            ),
            false => None,
        };
        let current = match in_src {
            true => src.record(path)?,
            false => None,
        };
        let verdict = judge(path, upper.as_ref(), current.as_ref(), baseline);
        items.insert(
            path.to_path_buf(),
            Item {
                upper,
                current,
                verdict,
            },
        );
    }
    inherit_verdicts(&mut items, upper, baseline)?;
    if force {
        for item in items.values_mut() {
            if item.verdict == Verdict::Conflict {
                item.verdict = Verdict::Overwrite;
            }
        }
    }
    let finish_dirs = match baseline {
        Some(baseline) => collect_existing_new_dirs(src, upper, baseline, &items)?,
        None => BTreeMap::new(),
    };
    Ok(Plan { items, finish_dirs })
}

fn collect_existing_new_dirs(
    src: &Root,
    upper: &Root,
    baseline: &Baseline,
    items: &BTreeMap<PathBuf, Item>,
) -> Result<BTreeMap<PathBuf, Record>, String> {
    let mut dirs = BTreeMap::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(dir) = pending.pop() {
        let entries = upper
            .read_dir(&dir)
            .map_err(|e| format!("{}: {e}", escape(&dir)))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", escape(&dir)))?;
            let rel = dir.join(entry.file_name());
            let Some(u) = upper.record(&rel)? else {
                continue;
            };
            if u.kind != Kind::Dir {
                continue;
            }
            let Some(s) = src.record(&rel)? else {
                continue;
            };
            if s.kind != Kind::Dir {
                continue;
            }
            let was_dir = baseline.get(&rel).is_some_and(|b| b.kind == Kind::Dir);
            if !was_dir && !items.contains_key(&rel) {
                dirs.insert(rel.clone(), u);
            }
            pending.push(rel);
        }
    }
    Ok(dirs)
}

fn judge(
    path: &Path,
    upper: Option<&Record>,
    current: Option<&Record>,
    baseline: Option<&Baseline>,
) -> Verdict {
    if upper.is_some_and(|u| u.kind == Kind::Other) {
        return Verdict::Unsupported;
    }
    // Removing setuid leaves a difference that `diff` reports again.
    if let (Some(upper), Some(current)) = (upper, current)
        && upper.mode != upper.mode & MODE_MASK
        && current.same(&Record {
            mode: upper.mode & MODE_MASK,
            ..upper.clone()
        })
    {
        return Verdict::Done;
    }
    let Some(baseline) = baseline else {
        return Verdict::Apply;
    };
    let base = baseline.get(path);
    if same(current, base) {
        Verdict::Apply
    } else if upper.is_some_and(|u| u.kind != Kind::Dir) && same(upper, base) {
        Verdict::KeepHost
    } else {
        Verdict::Conflict
    }
}

fn same(a: Option<&Record>, b: Option<&Record>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same(b),
        _ => false,
    }
}

/// Settles verdicts that depend on other paths:
/// - Where a non-directory from upper is not written, the SRC directory in its
///   place stays, and so does everything in it.
/// - A directory that existed at launch and is gone from SRC is only a conflict
///   if something in it is written; otherwise the host's removal stands.
fn inherit_verdicts(
    items: &mut BTreeMap<PathBuf, Item>,
    upper: &Root,
    baseline: Option<&Baseline>,
) -> Result<(), String> {
    let paths: Vec<PathBuf> = items.keys().cloned().collect();
    for path in &paths {
        let kept = path.ancestors().skip(1).find_map(|dir| {
            let item = items.get(dir)?;
            let leaf = item.upper.as_ref().is_some_and(|u| u.kind != Kind::Dir);
            let stays = matches!(item.verdict, Verdict::KeepHost | Verdict::Unsupported);
            (leaf && stays).then_some(item.verdict)
        });
        if let Some(verdict) = kept {
            items.get_mut(path).expect("listed above").verdict = verdict;
        }
    }

    // Children come after their parents, so go backwards.
    for path in paths.iter().rev() {
        let item = &items[path];
        let was_dir = baseline
            .and_then(|b| b.get(path))
            .is_some_and(|b| b.kind == Kind::Dir);
        let is_dir = item.upper.as_ref().is_some_and(|u| u.kind == Kind::Dir);
        if item.verdict != Verdict::Conflict || !was_dir || !is_dir {
            continue;
        }
        let opaque = upper
            .entry(path)
            .and_then(|e| overlay::is_opaque(&e.path()))
            .map_err(|e| format!("{}: {e}", escape(path)))?;
        if opaque {
            continue;
        }
        let unused = items
            .range(path.clone()..)
            .skip(1)
            .take_while(|(p, _)| p.starts_with(path))
            .all(|(_, i)| matches!(i.verdict, Verdict::KeepHost | Verdict::Unsupported));
        if unused {
            items.get_mut(path).expect("listed above").verdict = Verdict::KeepHost;
        }
    }
    Ok(())
}

/// Carries out the plan: writes parents before children, then deletes children
/// before parents. Where a directory is replaced by something else its contents
/// are deleted just before. Stops at the first error or when `stop` returns true, which
/// is asked before each entry.
/// Running `plan` and `execute` again continues from there.
#[derive(Debug)]
struct ExecuteError {
    message: String,
    /// True if at least one entry was written or deleted before stopping.
    partial: bool,
}

fn execute(
    plan: &Plan,
    src: &Root,
    upper: &Root,
    stop: &dyn Fn() -> bool,
) -> Result<(), ExecuteError> {
    let mut new_dirs: BTreeMap<&Path, &Record> = plan
        .finish_dirs
        .iter()
        .map(|(p, r)| (p.as_path(), r))
        .collect();
    let mut done = 0usize;
    let result = write_and_delete(plan, src, upper, stop, &mut new_dirs, &mut done);
    // Writing into a directory changes its mtime and needs write permission, so
    // both are set at the end. After an error the owner keeps full access so
    // that the next run can continue inside; the next run finds those
    // directories via `plan.finish_dirs` and sets their final mode and mtime.
    let extra = if result.is_ok() { 0 } else { 0o700 };
    let mut errors = Vec::new();
    if let Err(e) = result {
        errors.push(e);
    }
    for (path, record) in new_dirs.into_iter().rev() {
        let set = src.entry(path).and_then(|entry| {
            let dir = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(entry.path())?;
            set_mtime(&dir, record)?;
            dir.set_permissions(Permissions::from_mode(record.mode & MODE_MASK | extra))
        });
        if let Err(e) = set {
            errors.push(format!("{}: {e}", escape(path)));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ExecuteError {
            message: errors.join("\n"),
            partial: done > 0,
        })
    }
}

fn write_and_delete<'a>(
    plan: &'a Plan,
    src: &Root,
    upper: &Root,
    stop: &dyn Fn() -> bool,
    new_dirs: &mut BTreeMap<&'a Path, &'a Record>,
    done: &mut usize,
) -> Result<(), String> {
    let mut step = |path: &Path, action: &mut dyn FnMut() -> io::Result<()>| {
        if stop() {
            return Err("interrupted".to_owned());
        }
        match action() {
            Ok(()) => {
                *done += 1;
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted && stop() => {
                Err("interrupted".to_owned())
            }
            Err(e) => Err(format!("{}: {e}", escape(path))),
        }
    };
    let applied = || plan.items.iter().filter(|(_, item)| item.verdict.applies());

    for (path, item) in applied() {
        let Some(record) = &item.upper else { continue };
        let replaces_dir = item.current.as_ref().is_some_and(|c| c.kind == Kind::Dir);
        if replaces_dir {
            let inside: Vec<_> = plan
                .items
                .range(path.clone()..)
                .skip(1)
                .take_while(|(p, _)| p.starts_with(path))
                .collect();
            for (child, child_item) in inside.into_iter().rev() {
                step(child, &mut || delete(src, child, child_item))?;
            }
        }
        step(path, &mut || write(src, upper, path, record, item, stop))?;
        if record.kind == Kind::Dir {
            new_dirs.insert(path, record);
        }
    }
    for (path, item) in applied().rev() {
        let replaced = path.ancestors().skip(1).any(|dir| {
            plan.items.get(dir).is_some_and(|parent| {
                parent.verdict.applies()
                    && parent.upper.is_some()
                    && parent.current.as_ref().is_some_and(|c| c.kind == Kind::Dir)
            })
        });
        if item.upper.is_none() && !replaced {
            step(path, &mut || delete(src, path, item))?;
        }
    }
    Ok(())
}

/// Fails if the entry in SRC is no longer what it was when the plan was made.
fn check_unchanged(entry: &Entry, item: &Item) -> io::Result<()> {
    if same(entry.record()?.as_ref(), item.current.as_ref()) {
        Ok(())
    } else {
        Err(io::Error::other("changed in SRC while applying"))
    }
}

fn delete(src: &Root, path: &Path, item: &Item) -> io::Result<()> {
    let Some(current) = &item.current else {
        return Ok(());
    };
    let entry = src.entry(path)?;
    check_unchanged(&entry, item)?;
    remove(&entry.path(), current.kind)
}

/// Removes one entry; a directory must be empty.
fn remove(path: &Path, kind: Kind) -> io::Result<()> {
    match kind {
        Kind::Dir => fs::remove_dir(path),
        _ => fs::remove_file(path),
    }
}

/// Writes one entry from upper to SRC. It is prepared under a temporary name in
/// the same directory and then moved into place.
fn write(
    src: &Root,
    upper: &Root,
    path: &Path,
    record: &Record,
    item: &Item,
    stop: &dyn Fn() -> bool,
) -> io::Result<()> {
    let entry = src.entry(path)?;
    let temp = entry.sibling(temp_name());
    let prepared = match record.kind {
        Kind::File => copy_file(&upper.entry(path)?.path(), &temp, record, stop),
        Kind::Symlink => {
            symlink(&record.target, &temp).and_then(|()| set_symlink_mtime(&temp, record))
        }
        // Owner-only until `execute` sets the final mode.
        Kind::Dir => DirBuilder::new().mode(0o700).create(&temp),
        Kind::Other => Err(io::Error::other("unsupported file type")),
    };
    let placed = prepared
        .and_then(|()| check_unchanged(&entry, item))
        .and_then(|()| place(&temp, record.kind, &entry.path(), item.current.as_ref()));
    if placed.is_err() {
        let _ = remove(&temp, record.kind);
    }
    placed
}

fn copy_file(from: &Path, to: &Path, record: &Record, stop: &dyn Fn() -> bool) -> io::Result<()> {
    let mut input = diff::open_regular(from)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if stop() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        output.write_all(&buf[..n])?;
    }
    output.set_permissions(Permissions::from_mode(record.mode & MODE_MASK))?;
    set_mtime(&output, record)
}

/// Moves `temp` to `path`, where `current` is now.
fn place(temp: &Path, kind: Kind, path: &Path, current: Option<&Record>) -> io::Result<()> {
    match current {
        None => match rename(temp, path, libc::RENAME_NOREPLACE) {
            Err(e) if unsupported(&e) => fs::rename(temp, path),
            result => result,
        },
        // rename(2) replaces neither a directory by a non-directory nor the
        // reverse. Exchanging them leaves no moment without an entry.
        Some(current) if (current.kind == Kind::Dir) != (kind == Kind::Dir) => {
            match rename(temp, path, libc::RENAME_EXCHANGE) {
                Ok(()) => {
                    let removed = remove(temp, current.kind);
                    if removed.is_err() {
                        // The directory got a new entry: put it back.
                        rename(temp, path, libc::RENAME_EXCHANGE)?;
                    }
                    removed
                }
                Err(e) if unsupported(&e) => {
                    remove(path, current.kind)?;
                    fs::rename(temp, path)
                }
                Err(e) => Err(e),
            }
        }
        Some(_) => fs::rename(temp, path),
    }
}

/// True if the filesystem lacks the renameat2(2) flag.
fn unsupported(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
    )
}

fn rename(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<()> {
    let from = c_string(from.as_os_str())?;
    let to = c_string(to.as_os_str())?;
    // SAFETY: both strings are NUL-terminated.
    check(unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    })
    .map(drop)
}

fn set_mtime(file: &File, record: &Record) -> io::Result<()> {
    use std::time::{Duration, SystemTime};
    let secs = Duration::from_secs(record.mtime.unsigned_abs());
    let time = if record.mtime < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(secs)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(secs)
    }
    .and_then(|t| t.checked_add(Duration::from_nanos(record.mtime_nsec.unsigned_abs())))
    .ok_or_else(|| io::Error::other("mtime out of range"))?;
    file.set_times(FileTimes::new().set_modified(time))
}

fn set_symlink_mtime(path: &Path, record: &Record) -> io::Result<()> {
    let path = c_string(path.as_os_str())?;
    // The casts are to the platform's timespec field types.
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: record.mtime as _,
            tv_nsec: record.mtime_nsec as _,
        },
    ];
    // SAFETY: `path` is NUL-terminated and `times` has the two required elements.
    check(unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
    .map(drop)
}

fn temp_name() -> OsString {
    use std::hash::{BuildHasher, RandomState};
    let random = RandomState::new().hash_one(std::process::id());
    format!(".deltawrap-tmp-{random:016x}").into()
}

fn c_string(s: &OsStr) -> io::Result<CString> {
    Ok(CString::new(s.as_bytes())?)
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    match result {
        -1 => Err(io::Error::last_os_error()),
        value => Ok(value),
    }
}

/// An open directory below which entries are reached without following symlinks.
struct Root(OwnedFd);

/// An entry of an open directory. The entry itself may not exist.
struct Entry {
    dir: OwnedFd,
    name: OsString,
}

impl Root {
    fn open(path: &Path) -> Result<Self, String> {
        open_dir_at(libc::AT_FDCWD, path.as_os_str())
            .map(Root)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Opens the parent directory of `rel`. Fails if a component of it is a
    /// symlink or anything else but a directory.
    fn entry(&self, rel: &Path) -> io::Result<Entry> {
        let invalid = || io::Error::other("invalid path");
        let name = rel.file_name().ok_or_else(invalid)?.to_owned();
        let mut dir = self.0.try_clone()?;
        for component in rel.parent().ok_or_else(invalid)?.components() {
            let Component::Normal(component) = component else {
                return Err(invalid());
            };
            dir = open_dir_at(dir.as_raw_fd(), component)?;
        }
        Ok(Entry { dir, name })
    }

    /// Reads entries of directory `rel` below this root without following symlinks.
    fn read_dir(&self, rel: &Path) -> io::Result<fs::ReadDir> {
        let mut dir = self.0.try_clone()?;
        for component in rel.components() {
            let Component::Normal(component) = component else {
                return Err(io::Error::other("invalid path"));
            };
            dir = open_dir_at(dir.as_raw_fd(), component)?;
        }
        fs::read_dir(Path::new("/proc/self/fd").join(dir.as_raw_fd().to_string()))
    }

    fn record(&self, rel: &Path) -> Result<Option<Record>, String> {
        self.entry(rel)
            .and_then(|entry| entry.record())
            .map_err(|e| format!("{}: {e}", escape(rel)))
    }
}

impl Entry {
    /// A path to the entry through the open directory: the kernel resolves
    /// `/proc/self/fd/N` to that directory itself, whatever its path is now.
    fn path(&self) -> PathBuf {
        self.sibling(&self.name)
    }

    fn sibling(&self, name: impl AsRef<Path>) -> PathBuf {
        Path::new("/proc/self/fd")
            .join(self.dir.as_raw_fd().to_string())
            .join(name)
    }

    /// The entry's record, or `None` if it does not exist.
    fn record(&self) -> io::Result<Option<Record>> {
        match Record::read(&self.path()) {
            Ok(record) => Ok(Some(record)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

fn open_dir_at(dir: libc::c_int, name: &OsStr) -> io::Result<OwnedFd> {
    let name = c_string(name)?;
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated.
    let fd = check(unsafe { libc::openat(dir, name.as_ptr(), flags) })?;
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::tests::{make_whiteout, set_opaque};

    struct Fixture {
        dir: tempfile::TempDir,
        src: PathBuf,
        upper: PathBuf,
        baseline: Option<Baseline>,
    }

    impl Fixture {
        /// Creates SRC with `files` and records its baseline.
        fn new(files: &[&str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("src");
            let upper = dir.path().join("upper");
            fs::create_dir(&src).unwrap();
            fs::create_dir(&upper).unwrap();
            for file in files {
                put(&src.join(file), "original");
            }
            let mut fx = Fixture {
                dir,
                src,
                upper,
                baseline: None,
            };
            fx.record_baseline();
            fx
        }

        fn record_baseline(&mut self) {
            let file = self.dir.path().join("baseline");
            let _ = fs::remove_file(&file);
            baseline::write(&self.src, &file).unwrap();
            self.baseline = baseline::read(&file).unwrap();
        }

        /// Copies a file from SRC to upper with its mtime and mode, as overlayfs does.
        fn copy_up(&self, path: &str) {
            let (from, to) = (self.src.join(path), self.upper.join(path));
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::copy(&from, &to).unwrap();
            let mtime = fs::metadata(&from).unwrap().modified().unwrap();
            File::options()
                .write(true)
                .open(&to)
                .unwrap()
                .set_times(FileTimes::new().set_modified(mtime))
                .unwrap();
        }

        fn plan(&self, force: bool) -> (Vec<Change>, Plan) {
            let changes = diff::compute(&self.src, &self.upper).unwrap();
            let (src, upper) = self.roots();
            let plan = plan(&changes, &src, &upper, self.baseline.as_ref(), force).unwrap();
            (changes, plan)
        }

        fn roots(&self) -> (Root, Root) {
            (
                Root::open(&self.src).unwrap(),
                Root::open(&self.upper).unwrap(),
            )
        }

        fn execute(&self, plan: &Plan) -> Result<(), ExecuteError> {
            let (src, upper) = self.roots();
            execute(plan, &src, &upper, &|| false)
        }

        /// Applies everything and checks that SRC then equals the sandbox view.
        fn apply_all(&self, force: bool) {
            let (_, plan) = self.plan(force);
            assert_eq!(self.verdicts(&plan, Verdict::Conflict), [""; 0]);
            self.execute(&plan).unwrap();
            assert_eq!(diff::compute(&self.src, &self.upper).unwrap(), []);
            self.assert_no_temp_files();
        }

        fn assert_no_temp_files(&self) {
            let mut pending = vec![self.src.clone()];
            while let Some(dir) = pending.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let entry = entry.unwrap();
                    let name = entry.file_name().into_string().unwrap();
                    assert!(!name.starts_with(".deltawrap-tmp-"), "{name}");
                    if entry.file_type().unwrap().is_dir() {
                        pending.push(entry.path());
                    }
                }
            }
        }

        fn verdicts(&self, plan: &Plan, verdict: Verdict) -> Vec<String> {
            plan.paths(verdict)
                .map(|p| p.to_str().unwrap().to_owned())
                .collect()
        }

        fn conflicts(&self) -> Vec<String> {
            self.verdicts(&self.plan(false).1, Verdict::Conflict)
        }

        fn kept(&self) -> Vec<String> {
            assert_eq!(self.conflicts(), [""; 0]);
            self.verdicts(&self.plan(false).1, Verdict::KeepHost)
        }
    }

    fn put(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(path: PathBuf) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn applies_add_modify_delete_and_rename() {
        let fx = Fixture::new(&["m", "gone/a/b", "gone/c", "old", "untouched"]);
        put(&fx.upper.join("m"), "modified");
        put(&fx.upper.join("new/sub/f"), "new");
        symlink("/nowhere", fx.upper.join("new/link")).unwrap();
        make_whiteout(&fx.upper.join("gone"));
        fx.copy_up("old");
        fs::rename(fx.upper.join("old"), fx.upper.join("moved")).unwrap();
        make_whiteout(&fx.upper.join("old"));

        fx.apply_all(false);
        assert_eq!(read(fx.src.join("m")), "modified");
        assert_eq!(read(fx.src.join("new/sub/f")), "new");
        assert_eq!(read(fx.src.join("moved")), "original");
        assert_eq!(read(fx.src.join("untouched")), "original");
        assert!(!fx.src.join("gone").exists());
        assert!(!fx.src.join("old").exists());
    }

    #[test]
    fn keeps_mode_and_mtime_but_not_setuid() {
        let fx = Fixture::new(&[]);
        put(&fx.upper.join("d/f"), "x");
        symlink("t", fx.upper.join("d/l")).unwrap();
        chmod(&fx.upper.join("d/f"), 0o4751);
        chmod(&fx.upper.join("d"), 0o2555);
        for (path, secs) in [("d/f", 1000), ("d/l", -5), ("d", 3000)] {
            let mut record = Record::read(&fx.upper.join(path)).unwrap();
            (record.mtime, record.mtime_nsec) = (secs, 123_456_789);
            set_symlink_mtime(&fx.upper.join(path), &record).unwrap();
        }

        let (_, plan) = fx.plan(false);
        fx.execute(&plan).unwrap();
        let get = |path: &str| {
            let r = Record::read(&fx.src.join(path)).unwrap();
            (r.mode, r.mtime, r.mtime_nsec)
        };
        assert_eq!(get("d/f"), (0o751, 1000, 123_456_789));
        assert_eq!(get("d"), (0o555, 3000, 123_456_789));
        let (_, mtime, nsec) = get("d/l");
        assert_eq!((mtime, nsec), (-5, 123_456_789));

        // The dropped setuid bit is still a difference, but not a conflict.
        let (changes, plan) = fx.plan(false);
        assert_eq!(changes.len(), 1);
        assert_eq!(plan.applied_changes(changes), []);
        assert_eq!(fx.conflicts(), [""; 0]);
        for root in [&fx.src, &fx.upper] {
            chmod(&root.join("d"), 0o755);
        }
    }

    #[test]
    fn replaces_entries_of_another_kind() {
        let mut fx = Fixture::new(&["file", "dir/a/b", "dir/c", "dir2/x", "file2"]);
        symlink("file", fx.src.join("link")).unwrap();
        fx.record_baseline();
        put(&fx.upper.join("file/inner"), "x");
        put(&fx.upper.join("dir"), "now a file");
        symlink("x", fx.upper.join("dir2")).unwrap();
        symlink("x", fx.upper.join("file2")).unwrap();
        put(&fx.upper.join("link"), "now a file");

        fx.apply_all(false);
        assert_eq!(read(fx.src.join("file/inner")), "x");
        assert_eq!(read(fx.src.join("dir")), "now a file");
        assert_eq!(read(fx.src.join("link")), "now a file");
    }

    #[test]
    fn does_not_write_through_symlinks_in_src() {
        let mut fx = Fixture::new(&[]);
        let outside = fx.dir.path().join("outside");
        put(&outside.join("f"), "outside");
        symlink(&outside, fx.src.join("link")).unwrap();
        fx.record_baseline();
        put(&fx.upper.join("link/f"), "x");
        put(&fx.upper.join("link/g"), "x");
        set_opaque(&fx.upper.join("link"), b"y");

        fx.apply_all(false);
        assert_eq!(read(outside.join("f")), "outside");
        assert!(!outside.join("g").exists());
        assert_eq!(read(fx.src.join("link/f")), "x");
    }

    #[test]
    fn does_not_write_through_a_symlink_created_after_planning() {
        let fx = Fixture::new(&["d/f"]);
        let outside = fx.dir.path().join("outside");
        put(&fx.upper.join("d/f"), "changed");
        let (_, plan) = fx.plan(false);
        fs::rename(fx.src.join("d"), &outside).unwrap();
        symlink(&outside, fx.src.join("d")).unwrap();
        assert!(fx.execute(&plan).is_err());
        assert_eq!(read(outside.join("f")), "original");
    }

    #[test]
    fn conflicts_when_both_sides_changed() {
        let fx = Fixture::new(&["both", "sandbox-deletes", "host-deletes"]);
        put(&fx.upper.join("both"), "sandbox");
        put(&fx.src.join("both"), "host edit");
        make_whiteout(&fx.upper.join("sandbox-deletes"));
        put(&fx.src.join("sandbox-deletes"), "host edit");
        put(&fx.upper.join("host-deletes"), "sandbox");
        fs::remove_file(fx.src.join("host-deletes")).unwrap();
        put(&fx.upper.join("both-add"), "sandbox");
        put(&fx.src.join("both-add"), "host");
        put(&fx.src.join("host-only"), "host");

        let expected = ["both", "both-add", "host-deletes", "sandbox-deletes"];
        assert_eq!(fx.conflicts(), expected);

        fx.apply_all(true);
        assert_eq!(read(fx.src.join("both")), "sandbox");
        assert_eq!(read(fx.src.join("host-deletes")), "sandbox");
        assert_eq!(read(fx.src.join("host-only")), "host");
        assert!(!fx.src.join("sandbox-deletes").exists());
    }

    #[test]
    fn conflicts_on_host_file_added_to_a_deleted_directory() {
        let fx = Fixture::new(&["d/f"]);
        make_whiteout(&fx.upper.join("d"));
        put(&fx.src.join("d/host"), "host");
        assert_eq!(fx.conflicts(), ["d/host"]);
    }

    #[test]
    fn keeps_host_side_of_entries_only_copied_up() {
        let fx = Fixture::new(&["edited", "deleted", "dir/f", "became-dir"]);
        for path in ["edited", "deleted", "dir/f", "became-dir"] {
            fx.copy_up(path);
        }
        put(&fx.src.join("edited"), "host edit");
        fs::remove_file(fx.src.join("deleted")).unwrap();
        fs::remove_dir_all(fx.src.join("dir")).unwrap();
        fs::remove_file(fx.src.join("became-dir")).unwrap();
        put(&fx.src.join("became-dir/x"), "host");

        assert_eq!(
            fx.kept(),
            [
                "became-dir",
                "became-dir/x",
                "deleted",
                "dir",
                "dir/f",
                "edited"
            ]
        );
        let (changes, plan) = fx.plan(true);
        assert_eq!(plan.applied_changes(changes), []);
        fx.execute(&plan).unwrap();
        assert_eq!(read(fx.src.join("edited")), "host edit");
        assert_eq!(read(fx.src.join("became-dir/x")), "host");
        assert!(!fx.src.join("dir").exists());
    }

    #[test]
    fn conflicts_on_directory_deleted_by_host_and_used_by_sandbox() {
        let fx = Fixture::new(&["dir/f"]);
        put(&fx.upper.join("dir/new"), "x");
        fs::remove_dir_all(fx.src.join("dir")).unwrap();
        assert_eq!(fx.conflicts(), ["dir"]);
        fx.apply_all(true);
    }

    #[test]
    fn conflicts_on_empty_opaque_directory_deleted_by_host() {
        let fx = Fixture::new(&["dir/f"]);
        fs::create_dir(fx.upper.join("dir")).unwrap();
        set_opaque(&fx.upper.join("dir"), b"y");
        fs::remove_dir_all(fx.src.join("dir")).unwrap();
        assert_eq!(fx.conflicts(), ["dir"]);
        fx.apply_all(true);
        assert!(fx.src.join("dir").is_dir());
    }

    #[test]
    fn skips_special_files_and_what_they_replace() {
        let fx = Fixture::new(&["p/x"]);
        for name in ["p", "q"] {
            let path = c_string(fx.upper.join(name).as_os_str()).unwrap();
            // SAFETY: `path` is NUL-terminated.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);
        }
        let (changes, plan) = fx.plan(true);
        assert_eq!(fx.verdicts(&plan, Verdict::Unsupported), ["p", "p/x", "q"]);
        assert_eq!(plan.applied_changes(changes), []);
    }

    #[test]
    fn stops_if_src_changes_after_planning() {
        let fx = Fixture::new(&["m", "d/f"]);
        put(&fx.upper.join("m"), "sandbox");
        make_whiteout(&fx.upper.join("d"));
        let (_, plan) = fx.plan(true);
        put(&fx.src.join("m"), "host edit");
        let err = fx.execute(&plan).unwrap_err();
        assert!(err.message.contains("m: changed"));
        assert!(!err.partial);
        assert_eq!(read(fx.src.join("m")), "host edit");
        fx.assert_no_temp_files();

        // A host file the plan does not know keeps its directory.
        put(&fx.src.join("m"), "original");
        let (_, plan) = fx.plan(true);
        put(&fx.src.join("d/host"), "host");
        assert!(fx.execute(&plan).is_err());
        assert_eq!(read(fx.src.join("d/host")), "host");
    }

    #[test]
    fn continues_after_an_interruption_at_any_point() {
        for limit in 0.. {
            let fx = Fixture::new(&["a", "dir/x", "dir/s/y", "t", "z/gone", "old"]);
            put(&fx.upper.join("a"), "changed");
            put(&fx.upper.join("dir"), "now a file");
            put(&fx.upper.join("new/f"), "new");
            chmod(&fx.upper.join("new"), 0o555);
            put(&fx.upper.join("t/inner"), "x");
            chmod(&fx.upper.join("t"), 0o555);
            for (path, secs) in [("new", 3000), ("t", 4000)] {
                let mut record = Record::read(&fx.upper.join(path)).unwrap();
                (record.mtime, record.mtime_nsec) = (secs, 123_456_789);
                set_symlink_mtime(&fx.upper.join(path), &record).unwrap();
            }
            make_whiteout(&fx.upper.join("z"));
            fx.copy_up("old");
            fs::rename(fx.upper.join("old"), fx.upper.join("renamed")).unwrap();
            make_whiteout(&fx.upper.join("old"));

            let (_, plan) = fx.plan(false);
            let (src, upper) = fx.roots();
            let steps = std::cell::Cell::new(0);
            let result = execute(&plan, &src, &upper, &|| {
                steps.set(steps.get() + 1);
                steps.get() > limit
            });
            fx.apply_all(false);
            let get = |path: &str| {
                let r = Record::read(&fx.src.join(path)).unwrap();
                (r.mode, r.mtime, r.mtime_nsec)
            };
            assert_eq!(get("new"), (0o555, 3000, 123_456_789));
            assert_eq!(get("t"), (0o555, 4000, 123_456_789));
            for root in [&fx.src, &fx.upper] {
                for path in ["new", "t"] {
                    chmod(&root.join(path), 0o755);
                }
            }
            if result.is_ok() {
                assert!(limit > plan.items.len());
                return;
            }
        }
    }

    #[test]
    fn applied_changes_resorts_degraded_rename() {
        let fx = Fixture::new(&["a", "m"]);
        fx.copy_up("a");
        fs::rename(fx.upper.join("a"), fx.upper.join("b")).unwrap();
        make_whiteout(&fx.upper.join("a"));
        put(&fx.upper.join("m"), "sandbox");
        put(&fx.src.join("b"), "host");

        let (changes, plan) = fx.plan(true);
        let mut items = plan.items;
        items.get_mut(Path::new("b")).unwrap().verdict = Verdict::KeepHost;
        let plan = Plan {
            items,
            finish_dirs: plan.finish_dirs,
        };
        let applied = plan.applied_changes(changes);
        assert_eq!(
            applied,
            [
                Change::Deleted {
                    path: PathBuf::from("a"),
                    kind: Kind::File,
                },
                Change::Modified {
                    path: PathBuf::from("m"),
                    kind: Kind::File,
                },
            ]
        );
    }

    #[test]
    fn without_baseline_everything_applies() {
        let mut fx = Fixture::new(&["m"]);
        fx.baseline = None;
        put(&fx.upper.join("m"), "sandbox");
        put(&fx.src.join("m"), "host edit");
        fx.apply_all(true);
    }
}
