//! `deltawrap diff`: lists the differences between SRC as it is now and the view
//! inside the sandbox (SRC with the state's upper directory applied).
//!
//! Upper is written by the sandboxed process and is treated as untrusted:
//! symlinks are never followed on either side, only entries that lstat reports
//! as regular files are opened, and printed paths have control characters escaped.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufWriter, IsTerminal, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::{overlay, paths, state};

#[derive(clap::Args)]
pub struct Args {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorWhen {
    /// Color when stdout is a terminal, `TERM` is not `dumb` and `NO_COLOR` is unset or empty
    Auto,
    Always,
    Never,
}

impl ColorWhen {
    /// Whether to color stdout, given the current environment.
    pub fn resolve(self) -> bool {
        self.enabled(
            io::stdout().is_terminal(),
            std::env::var_os("TERM").as_deref(),
            std::env::var_os("NO_COLOR").as_deref(),
        )
    }

    fn enabled(
        self,
        stdout_is_terminal: bool,
        term: Option<&OsStr>,
        no_color: Option<&OsStr>,
    ) -> bool {
        match self {
            ColorWhen::Always => true,
            ColorWhen::Never => false,
            ColorWhen::Auto => {
                stdout_is_terminal
                    && term != Some(OsStr::new("dumb"))
                    && no_color.is_none_or(OsStr::is_empty)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    /// FIFO, socket or device node.
    Other,
}

/// One difference. Paths are relative to SRC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Present inside, absent in SRC.
    Added { path: PathBuf, kind: Kind },
    /// Present in SRC, absent inside.
    Deleted { path: PathBuf, kind: Kind },
    /// Same kind on both sides; a file's content or mode differs, or a symlink's target differs.
    Modified { path: PathBuf, kind: Kind },
    /// Deleted from `from` and added at `to`. `compute` emits `Kind::File` renames
    /// (regular files with equal size, mtime, mode and content); `collapse` may also
    /// emit `Kind::Dir` renames for whole-directory moves.
    Renamed { from: PathBuf, to: PathBuf, kind: Kind },
}

impl Change {
    /// The entry's path; the destination path for renames.
    fn path(&self) -> &Path {
        match self {
            Change::Added { path, .. }
            | Change::Deleted { path, .. }
            | Change::Modified { path, .. } => path,
            Change::Renamed { to, .. } => to,
        }
    }

    /// Output order of the status: A, D, M, R.
    fn rank(&self) -> u8 {
        match self {
            Change::Added { .. } => 0,
            Change::Deleted { .. } => 1,
            Change::Modified { .. } => 2,
            Change::Renamed { .. } => 3,
        }
    }
}

pub fn run(args: Args) -> Result<ExitCode, String> {
    let home = paths::home_dir()?;
    let (state, meta) = state::open(&state::base_dir(&home), &args.id)?;
    check_src(&meta.src)?;
    let changes = compute(&meta.src, &state.upper())?;
    match print(&collapse(&changes), args.color.resolve()) {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(format!("cannot write output: {e}")),
        _ => Ok(ExitCode::SUCCESS),
    }
}

/// Fails unless `src` is an existing directory.
pub fn check_src(src: &Path) -> Result<(), String> {
    match fs::metadata(src) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(format!("src {} is not a directory", src.display())),
        Err(e) => Err(format!("src {}: {e}", src.display())),
    }
}

/// Prints one line per change to stdout.
pub fn print(changes: &[Change], color: bool) -> io::Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    for change in changes {
        writeln!(out, "{}", colored(change, color))?;
    }
    out.flush()
}

/// Sorts changes by status (A, D, M, R), then by path in natural order
/// (the destination path for renames).
pub fn sort(changes: &mut [Change]) {
    changes.sort_by(|a, b| {
        a.rank()
            .cmp(&b.rank())
            .then_with(|| paths::natural_cmp(a.path(), b.path()))
    });
}

fn strict_ancestors(path: &Path) -> impl Iterator<Item = &Path> {
    path.ancestors()
        .skip(1)
        .take_while(|p| !p.as_os_str().is_empty())
}

fn strip_suffix_components(path: &Path, suffix: &Path) -> Option<PathBuf> {
    let path_comps: Vec<_> = path.components().collect();
    let suffix_comps: Vec<_> = suffix.components().collect();
    if path_comps.len() <= suffix_comps.len() {
        return None;
    }
    let split = path_comps.len() - suffix_comps.len();
    if path_comps[split..] != suffix_comps[..] {
        return None;
    }
    let mut prefix = PathBuf::new();
    for comp in &path_comps[..split] {
        prefix.push(comp);
    }
    Some(prefix)
}

/// Collapses whole-directory additions, deletions, and moves for display,
/// returning a sorted list of changes.
pub fn collapse(changes: &[Change]) -> Vec<Change> {
    // Step 1: whole-directory renames (R  from/ -> to/).
    let mut deleted_dirs: HashMap<&Path, usize> = HashMap::new();
    let mut added_dirs: HashMap<&Path, usize> = HashMap::new();
    for (i, change) in changes.iter().enumerate() {
        match change {
            Change::Deleted {
                path,
                kind: Kind::Dir,
            } => {
                deleted_dirs.insert(path.as_path(), i);
            }
            Change::Added {
                path,
                kind: Kind::Dir,
            } => {
                added_dirs.insert(path.as_path(), i);
            }
            _ => {}
        }
    }

    let mut del_desc: HashMap<&Path, Vec<usize>> = HashMap::new();
    let mut add_desc: HashMap<&Path, Vec<usize>> = HashMap::new();
    let mut del_ineligible: HashSet<&Path> = HashSet::new();
    let mut add_ineligible: HashSet<&Path> = HashSet::new();

    for (i, change) in changes.iter().enumerate() {
        match change {
            Change::Added { path, kind } => {
                for anc in strict_ancestors(path) {
                    if deleted_dirs.contains_key(anc) {
                        del_ineligible.insert(anc);
                    }
                    if added_dirs.contains_key(anc) {
                        add_desc.entry(anc).or_default().push(i);
                        if *kind != Kind::Dir {
                            add_ineligible.insert(anc);
                        }
                    }
                }
            }
            Change::Deleted { path, kind } => {
                for anc in strict_ancestors(path) {
                    if added_dirs.contains_key(anc) {
                        add_ineligible.insert(anc);
                    }
                    if deleted_dirs.contains_key(anc) {
                        del_desc.entry(anc).or_default().push(i);
                        if *kind != Kind::Dir {
                            del_ineligible.insert(anc);
                        }
                    }
                }
            }
            Change::Modified { path, .. } => {
                for anc in strict_ancestors(path) {
                    if deleted_dirs.contains_key(anc) {
                        del_ineligible.insert(anc);
                    }
                    if added_dirs.contains_key(anc) {
                        add_ineligible.insert(anc);
                    }
                }
            }
            Change::Renamed { from, to, .. } => {
                for anc in strict_ancestors(from) {
                    if added_dirs.contains_key(anc) {
                        add_ineligible.insert(anc);
                    }
                    if deleted_dirs.contains_key(anc) {
                        if to != anc && to.starts_with(anc) {
                            del_ineligible.insert(anc);
                        } else {
                            del_desc.entry(anc).or_default().push(i);
                        }
                    }
                }
                for anc in strict_ancestors(to) {
                    if deleted_dirs.contains_key(anc) {
                        del_ineligible.insert(anc);
                    }
                    if added_dirs.contains_key(anc) {
                        if from != anc && from.starts_with(anc) {
                            add_ineligible.insert(anc);
                        } else {
                            add_desc.entry(anc).or_default().push(i);
                        }
                    }
                }
            }
        }
    }

    let mut del_candidates: Vec<&Path> = deleted_dirs.keys().copied().collect();
    del_candidates.sort_by_key(|d| (d.components().count(), *d));

    let mut consumed = vec![false; changes.len()];
    let mut dir_renames = Vec::new();
    for d in del_candidates {
        let d_idx = deleted_dirs[d];
        if consumed[d_idx] || del_ineligible.contains(d) {
            continue;
        }
        let Some(d_items) = del_desc.get(d) else {
            continue;
        };
        let Some((from, to)) = d_items.iter().find_map(|&i| match &changes[i] {
            Change::Renamed { from, to, .. } => Some((from.as_path(), to.as_path())),
            _ => None,
        }) else {
            continue;
        };
        let Ok(rel) = from.strip_prefix(d) else {
            continue;
        };
        let Some(a_cand) = strip_suffix_components(to, rel) else {
            continue;
        };
        let Some(&a_idx) = added_dirs.get(a_cand.as_path()) else {
            continue;
        };
        if consumed[a_idx] || add_ineligible.contains(a_cand.as_path()) {
            continue;
        }
        let Some(a_items) = add_desc.get(a_cand.as_path()) else {
            continue;
        };
        if a_items.len() != d_items.len() {
            continue;
        }
        if d_items.iter().any(|&i| consumed[i]) || a_items.iter().any(|&i| consumed[i]) {
            continue;
        }
        let all_match = d_items.iter().all(|&i| match &changes[i] {
            Change::Renamed { from, to, .. } => {
                let (Ok(f_rel), Ok(t_rel)) = (from.strip_prefix(d), to.strip_prefix(&a_cand)) else {
                    return false;
                };
                f_rel == t_rel
            }
            Change::Deleted {
                path,
                kind: Kind::Dir,
            } => {
                let Ok(sub) = path.strip_prefix(d) else {
                    return false;
                };
                added_dirs.contains_key(a_cand.join(sub).as_path())
            }
            _ => false,
        });
        if !all_match {
            continue;
        }
        consumed[d_idx] = true;
        consumed[a_idx] = true;
        for &i in d_items {
            consumed[i] = true;
        }
        for &i in a_items {
            consumed[i] = true;
        }
        dir_renames.push(Change::Renamed {
            from: d.to_path_buf(),
            to: a_cand,
            kind: Kind::Dir,
        });
    }

    // Step 2: whole-directory additions (A  dir/) and deletions (D  dir/).
    let remaining: Vec<Change> = changes
        .iter()
        .enumerate()
        .filter(|(i, _)| !consumed[*i])
        .map(|(_, c)| c.clone())
        .chain(dir_renames)
        .collect();

    let mut rem_added_dirs: HashSet<&Path> = HashSet::new();
    let mut rem_deleted_dirs: HashSet<&Path> = HashSet::new();
    let mut blocked_add: HashSet<&Path> = HashSet::new();
    let mut blocked_del: HashSet<&Path> = HashSet::new();

    for change in &remaining {
        match change {
            Change::Added { path, kind } => {
                if *kind == Kind::Dir {
                    rem_added_dirs.insert(path.as_path());
                }
                blocked_del.extend(strict_ancestors(path));
            }
            Change::Deleted { path, kind } => {
                if *kind == Kind::Dir {
                    rem_deleted_dirs.insert(path.as_path());
                }
                blocked_add.extend(strict_ancestors(path));
            }
            Change::Modified { path, .. } => {
                blocked_add.extend(strict_ancestors(path));
                blocked_del.extend(strict_ancestors(path));
            }
            Change::Renamed { from, to, .. } => {
                blocked_add.extend(strict_ancestors(from));
                blocked_add.extend(strict_ancestors(to));
                blocked_del.extend(strict_ancestors(from));
                blocked_del.extend(strict_ancestors(to));
            }
        }
    }

    let kept: Vec<Change> = remaining
        .iter()
        .filter(|change| match change {
            Change::Added { path, .. } => !strict_ancestors(path)
                .any(|anc| rem_added_dirs.contains(anc) && !blocked_add.contains(anc)),
            Change::Deleted { path, .. } => !strict_ancestors(path)
                .any(|anc| rem_deleted_dirs.contains(anc) && !blocked_del.contains(anc)),
            _ => true,
        })
        .cloned()
        .collect();

    // Step 3: suppress uncollapsed parent directories.
    let mut kept_ancestors: HashSet<&Path> = HashSet::new();
    for change in &kept {
        match change {
            Change::Added { path, .. }
            | Change::Deleted { path, .. }
            | Change::Modified { path, .. } => {
                kept_ancestors.extend(strict_ancestors(path));
            }
            Change::Renamed { from, to, .. } => {
                kept_ancestors.extend(strict_ancestors(from));
                kept_ancestors.extend(strict_ancestors(to));
            }
        }
    }

    let mut result: Vec<Change> = kept
        .iter()
        .filter(|change| match change {
            Change::Added {
                path,
                kind: Kind::Dir,
            }
            | Change::Deleted {
                path,
                kind: Kind::Dir,
            } => !kept_ancestors.contains(path.as_path()),
            _ => true,
        })
        .cloned()
        .collect();
    sort(&mut result);
    result
}

/// Computes the changes between `src` and `src` overlaid with `upper`, sorted by
/// status (A, D, M, R) and then by path in natural order (the destination path
/// for renames).
pub fn compute(src: &Path, upper: &Path) -> Result<Vec<Change>, String> {
    let mut walker = Walker {
        src,
        upper,
        changes: Vec::new(),
        buf_a: vec![0; BUF_SIZE],
        buf_b: vec![0; BUF_SIZE],
    };
    let root_opaque = overlay::is_opaque(upper).map_err(io_err(upper))?;
    walker.dir(Path::new(""), !root_opaque)?;
    walker.detect_renames()?;
    let mut changes = walker.changes;
    sort(&mut changes);
    Ok(changes)
}

const BUF_SIZE: usize = 1 << 20;

struct Walker<'a> {
    src: &'a Path,
    upper: &'a Path,
    changes: Vec<Change>,
    buf_a: Vec<u8>,
    buf_b: Vec<u8>,
}

impl Walker<'_> {
    /// Compares directory `rel`, which is a directory both in upper and in src.
    /// `merge_lower` is false when `rel` or one of its ancestors is opaque in
    /// upper; src entries then do not show through.
    fn dir(&mut self, rel: &Path, merge_lower: bool) -> Result<(), String> {
        let upper_names = list(&self.upper.join(rel))?;
        let lower_names = list(&self.src.join(rel))?;
        for name in upper_names.union(&lower_names) {
            let path = rel.join(name);
            let upper = match upper_names.contains(name) {
                true => Some(lstat(&self.upper.join(&path))?),
                false => None,
            };
            let lower = match lower_names.contains(name) {
                true => Some(lstat(&self.src.join(&path))?),
                false => None,
            };
            self.entry(&path, upper, lower, merge_lower)?;
        }
        Ok(())
    }

    fn entry(
        &mut self,
        path: &Path,
        upper: Option<Metadata>,
        lower: Option<Metadata>,
        merge_lower: bool,
    ) -> Result<(), String> {
        // The entry visible inside: the upper entry if there is one, otherwise the
        // src entry unless an opaque directory hides it. A whiteout hides both.
        let inside = match upper {
            None if merge_lower => return Ok(()),
            None => None,
            Some(m) if overlay::is_whiteout(&m) => None,
            Some(m) => Some(m),
        };
        match (inside, lower) {
            // Whiteout for a name that is not in src.
            (None, None) => {}
            (None, Some(lower)) => self.deleted(path, &lower)?,
            (Some(upper), None) => self.added(path, &upper)?,
            (Some(upper), Some(lower)) => {
                if upper.file_type() != lower.file_type() {
                    self.deleted(path, &lower)?;
                    self.added(path, &upper)?;
                    return Ok(());
                }
                let kind = kind(&upper);
                let modified = match kind {
                    Kind::Dir => {
                        let upper_dir = self.upper.join(path);
                        let opaque = overlay::is_opaque(&upper_dir).map_err(io_err(&upper_dir))?;
                        self.dir(path, merge_lower && !opaque)?;
                        false
                    }
                    Kind::File => self.file_differs(path, &upper, &lower)?,
                    Kind::Symlink => {
                        read_link(&self.upper.join(path))? != read_link(&self.src.join(path))?
                    }
                    Kind::Other => false,
                };
                if modified {
                    self.changes.push(Change::Modified {
                        path: path.to_path_buf(),
                        kind,
                    });
                }
            }
        }
        Ok(())
    }

    /// Records `path` from upper and everything under it as added.
    fn added(&mut self, path: &Path, meta: &Metadata) -> Result<(), String> {
        let kind = kind(meta);
        self.changes.push(Change::Added {
            path: path.to_path_buf(),
            kind,
        });
        if kind == Kind::Dir {
            for name in list(&self.upper.join(path))? {
                let child = path.join(name);
                let meta = lstat(&self.upper.join(&child))?;
                // Under a directory that is not in src, whiteouts hide nothing.
                if !overlay::is_whiteout(&meta) {
                    self.added(&child, &meta)?;
                }
            }
        }
        Ok(())
    }

    /// Records `path` from src and everything under it as deleted.
    fn deleted(&mut self, path: &Path, meta: &Metadata) -> Result<(), String> {
        let kind = kind(meta);
        self.changes.push(Change::Deleted {
            path: path.to_path_buf(),
            kind,
        });
        if kind == Kind::Dir {
            for name in list(&self.src.join(path))? {
                let child = path.join(name);
                let meta = lstat(&self.src.join(&child))?;
                self.deleted(&child, &meta)?;
            }
        }
        Ok(())
    }

    fn file_differs(
        &mut self,
        path: &Path,
        upper: &Metadata,
        lower: &Metadata,
    ) -> Result<bool, String> {
        if mode(upper) != mode(lower) || upper.len() != lower.len() {
            return Ok(true);
        }
        Ok(!self.contents_equal(&self.upper.join(path), &self.src.join(path))?)
    }

    /// Replaces each pair of a deleted and an added regular file with equal size,
    /// mtime, mode and content by a rename. Added files are matched in path order;
    /// among candidates, deleted files with the same file name come first, then
    /// path order. Each file is used in at most one pair.
    fn detect_renames(&mut self) -> Result<(), String> {
        let mut deleted: HashMap<Signature, Vec<usize>> = HashMap::new();
        for (i, change) in self.changes.iter().enumerate() {
            if let Change::Deleted {
                path,
                kind: Kind::File,
            } = change
            {
                let sig = signature(&lstat(&self.src.join(path))?);
                deleted.entry(sig).or_default().push(i);
            }
        }
        if deleted.is_empty() {
            return Ok(());
        }
        let mut added: Vec<usize> = (0..self.changes.len())
            .filter(|&i| {
                matches!(
                    self.changes[i],
                    Change::Added {
                        kind: Kind::File,
                        ..
                    }
                )
            })
            .collect();
        added.sort_by(|&a, &b| self.changes[a].path().cmp(self.changes[b].path()));

        let mut used = HashSet::new();
        let mut pairs = Vec::new();
        for a in added {
            let to = self.changes[a].path().to_path_buf();
            let Some(candidates) = deleted.get(&signature(&lstat(&self.upper.join(&to))?)) else {
                continue;
            };
            let mut candidates: Vec<usize> = candidates
                .iter()
                .copied()
                .filter(|d| !used.contains(d))
                .collect();
            candidates.sort_by_key(|&d| {
                let from = self.changes[d].path();
                (from.file_name() != to.file_name(), from.to_path_buf())
            });
            for d in candidates {
                let from = self.changes[d].path().to_path_buf();
                if self.contents_equal(&self.upper.join(&to), &self.src.join(&from))? {
                    used.insert(d);
                    pairs.push((d, a, from, to));
                    break;
                }
            }
        }

        let mut paired: HashSet<usize> = HashSet::new();
        let mut renames = Vec::new();
        for (d, a, from, to) in pairs {
            paired.extend([d, a]);
            renames.push(Change::Renamed {
                from,
                to,
                kind: Kind::File,
            });
        }
        let changes = std::mem::take(&mut self.changes);
        self.changes = changes
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !paired.contains(i))
            .map(|(_, c)| c)
            .chain(renames)
            .collect();
        Ok(())
    }

    fn contents_equal(&mut self, a: &Path, b: &Path) -> Result<bool, String> {
        let mut file_a = open_regular(a).map_err(io_err(a))?;
        let mut file_b = open_regular(b).map_err(io_err(b))?;
        loop {
            let len_a = read_full(&mut file_a, &mut self.buf_a).map_err(io_err(a))?;
            let len_b = read_full(&mut file_b, &mut self.buf_b).map_err(io_err(b))?;
            if self.buf_a[..len_a] != self.buf_b[..len_b] {
                return Ok(false);
            }
            if len_a == 0 {
                return Ok(true);
            }
        }
    }
}

/// Size, mtime (seconds and nanoseconds) and permission bits.
type Signature = (u64, i64, i64, u32);

fn signature(meta: &Metadata) -> Signature {
    (meta.len(), meta.mtime(), meta.mtime_nsec(), mode(meta))
}

pub fn mode(meta: &Metadata) -> u32 {
    meta.permissions().mode() & 0o7777
}

pub fn kind(meta: &Metadata) -> Kind {
    let file_type = meta.file_type();
    if file_type.is_dir() {
        Kind::Dir
    } else if file_type.is_file() {
        Kind::File
    } else if file_type.is_symlink() {
        Kind::Symlink
    } else {
        Kind::Other
    }
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> String + '_ {
    move |e| format!("{}: {e}", path.display())
}

fn lstat(path: &Path) -> Result<Metadata, String> {
    fs::symlink_metadata(path).map_err(io_err(path))
}

fn read_link(path: &Path) -> Result<PathBuf, String> {
    fs::read_link(path).map_err(io_err(path))
}

fn list(dir: &Path) -> Result<BTreeSet<OsString>, String> {
    fs::read_dir(dir)
        .and_then(|entries| entries.map(|e| e.map(|e| e.file_name())).collect())
        .map_err(io_err(dir))
}

/// Opens `path` for reading without following a symlink and without blocking on
/// a FIFO, and fails unless the opened file is a regular file.
pub fn open_regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// Reads until `buf` is full or end of file; returns the number of bytes read.
fn read_full(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn line(change: &Change) -> String {
    match change {
        Change::Added { path, kind } => format!("A  {}", entry(path, *kind)),
        Change::Deleted { path, kind } => format!("D  {}", entry(path, *kind)),
        Change::Modified { path, kind } => format!("M  {}", entry(path, *kind)),
        Change::Renamed { from, to, kind } => {
            format!("R  {} -> {}", entry(from, *kind), entry(to, *kind))
        }
    }
}

/// `line(change)`, wrapped in an SGR color when `color` is true:
/// A green, D red, M yellow, R cyan.
fn colored(change: &Change, color: bool) -> String {
    let line = line(change);
    if !color {
        return line;
    }
    let sgr = match change {
        Change::Added { .. } => "32",
        Change::Deleted { .. } => "31",
        Change::Modified { .. } => "33",
        Change::Renamed { .. } => "36",
    };
    format!("\x1b[{sgr}m{line}\x1b[m")
}

fn entry(path: &Path, kind: Kind) -> String {
    let mut s = escape(path);
    if kind == Kind::Dir {
        s.push('/');
    }
    s
}

/// `path` as text with backslashes doubled, newline, carriage return and tab
/// written as `\n` `\r` `\t`, other ASCII control characters written as `\xNN`,
/// other control characters and
/// bidirectional formatting characters written as `\u{NNNN}`, and bytes that are
/// not UTF-8 written as `\xNN`.
pub fn escape(path: &Path) -> String {
    let mut out = String::new();
    for chunk in path.as_os_str().as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_ascii_control() => {
                    let _ = write!(out, "\\x{:02x}", c as u32);
                }
                c if c.is_control() || is_bidi_format(c) => {
                    let _ = write!(out, "\\u{{{:04x}}}", c as u32);
                }
                c => out.push(c),
            }
        }
        for byte in chunk.invalid() {
            let _ = write!(out, "\\x{byte:02x}");
        }
    }
    out
}

fn is_bidi_format(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::tests::{make_whiteout, set_opaque};
    use std::fs::FileTimes;
    use std::os::unix::fs::symlink;
    use std::time::{Duration, SystemTime};

    struct Fixture {
        _dir: tempfile::TempDir,
        src: PathBuf,
        upper: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("src");
            let upper = dir.path().join("upper");
            fs::create_dir(&src).unwrap();
            fs::create_dir(&upper).unwrap();
            Fixture {
                _dir: dir,
                src,
                upper,
            }
        }

        fn changes(&self) -> Vec<String> {
            compute(&self.src, &self.upper)
                .unwrap()
                .iter()
                .map(line)
                .collect()
        }

        fn collapsed(&self) -> Vec<String> {
            collapse(&compute(&self.src, &self.upper).unwrap())
                .iter()
                .map(line)
                .collect()
        }
    }

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn set_mtime(path: &Path, secs: u64) {
        let time = SystemTime::UNIX_EPOCH + Duration::new(secs, 123_456_789);
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(time))
            .unwrap();
    }

    /// Writes `content` at `rel` in src and in upper with the same mtime, as a
    /// copy-up or `mv` leaves it.
    fn copied(fx: &Fixture, from: &str, to: &str, content: &str) {
        write(&fx.src.join(from), content);
        write(&fx.upper.join(to), content);
        set_mtime(&fx.src.join(from), 1_000_000);
        set_mtime(&fx.upper.join(to), 1_000_000);
    }

    #[test]
    fn empty_upper_has_no_changes() {
        let fx = Fixture::new();
        write(&fx.src.join("a/b.txt"), "x");
        assert!(fx.changes().is_empty());
    }

    #[test]
    fn copied_up_but_unchanged_is_not_reported() {
        let fx = Fixture::new();
        write(&fx.src.join("same.txt"), "x");
        write(&fx.upper.join("same.txt"), "x");
        set_mtime(&fx.upper.join("same.txt"), 5);
        assert!(fx.changes().is_empty());
    }

    #[test]
    fn sorted_by_status_then_natural_path_order() {
        let fx = Fixture::new();
        for name in ["file10.txt", "file2.txt", "file1.txt"] {
            write(&fx.upper.join(name), "x");
        }
        write(&fx.src.join("gone"), "deleted");
        make_whiteout(&fx.upper.join("gone"));
        write(&fx.src.join("m"), "a");
        write(&fx.upper.join("m"), "b");
        copied(&fx, "r", "r2", "r");
        make_whiteout(&fx.upper.join("r"));
        assert_eq!(
            fx.changes(),
            [
                "A  file1.txt",
                "A  file2.txt",
                "A  file10.txt",
                "D  gone",
                "M  m",
                "R  r -> r2",
            ]
        );
    }

    #[test]
    fn modified_content_and_mode() {
        let fx = Fixture::new();
        write(&fx.src.join("content.txt"), "abc");
        write(&fx.upper.join("content.txt"), "abd");
        write(&fx.src.join("mode.txt"), "x");
        write(&fx.upper.join("mode.txt"), "x");
        fs::set_permissions(fx.upper.join("mode.txt"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(fx.changes(), ["M  content.txt", "M  mode.txt"]);
    }

    #[test]
    fn added_directory_is_expanded_and_whiteouts_inside_are_ignored() {
        let fx = Fixture::new();
        write(&fx.upper.join("new/sub/f.txt"), "x");
        make_whiteout(&fx.upper.join("new/stale"));
        assert_eq!(fx.changes(), ["A  new/", "A  new/sub/", "A  new/sub/f.txt"]);
    }

    #[test]
    fn whiteouts_delete_files_and_directory_trees() {
        let fx = Fixture::new();
        write(&fx.src.join("f.txt"), "x");
        write(&fx.src.join("d/sub/g.txt"), "y");
        write(&fx.src.join("d/h.txt"), "z");
        make_whiteout(&fx.upper.join("f.txt"));
        make_whiteout(&fx.upper.join("d"));
        make_whiteout(&fx.upper.join("not-in-src"));
        assert_eq!(
            fx.changes(),
            [
                "D  d/",
                "D  d/h.txt",
                "D  d/sub/",
                "D  d/sub/g.txt",
                "D  f.txt"
            ]
        );
    }

    #[test]
    fn opaque_directory_hides_src_entries() {
        let fx = Fixture::new();
        write(&fx.src.join("d/keep.txt"), "same");
        write(&fx.src.join("d/gone.txt"), "gone");
        write(&fx.src.join("d/sub/deep.txt"), "x");
        write(&fx.upper.join("d/keep.txt"), "same");
        write(&fx.upper.join("d/new.txt"), "new");
        fs::create_dir(fx.upper.join("d/sub")).unwrap();
        set_opaque(&fx.upper.join("d"), b"y");
        assert_eq!(
            fx.changes(),
            ["A  d/new.txt", "D  d/gone.txt", "D  d/sub/deep.txt"]
        );
    }

    #[test]
    fn type_change_is_delete_and_add() {
        let fx = Fixture::new();
        write(&fx.src.join("t"), "file");
        write(&fx.upper.join("t/inner.txt"), "x");
        set_opaque(&fx.upper.join("t"), b"y");
        assert_eq!(fx.changes(), ["A  t/", "A  t/inner.txt", "D  t"]);
    }

    #[test]
    fn directory_replaced_by_file_is_delete_and_add() {
        let fx = Fixture::new();
        write(&fx.src.join("t/x"), "x");
        write(&fx.upper.join("t"), "file");
        assert_eq!(fx.changes(), ["A  t", "D  t/", "D  t/x"]);
    }

    #[test]
    fn symlinks_are_compared_by_target_and_not_followed() {
        let fx = Fixture::new();
        fs::create_dir(fx.src.join("dir")).unwrap();
        write(&fx.src.join("dir/x"), "x");
        symlink("dir", fx.src.join("link")).unwrap();
        symlink("other", fx.upper.join("link")).unwrap();
        symlink("dir", fx.src.join("dirlink")).unwrap();
        make_whiteout(&fx.upper.join("dirlink"));
        assert_eq!(fx.changes(), ["D  dirlink", "M  link"]);
    }

    #[test]
    fn renames_are_detected_by_signature_and_content() {
        let fx = Fixture::new();
        copied(&fx, "a.jar", "mods/a.jar", "jar");
        make_whiteout(&fx.upper.join("a.jar"));
        // Same size, mtime and mode but different content: not a rename.
        copied(&fx, "b.bin", "other/b.bin", "AAA");
        fs::write(fx.upper.join("other/b.bin"), "BBB").unwrap();
        set_mtime(&fx.upper.join("other/b.bin"), 1_000_000);
        make_whiteout(&fx.upper.join("b.bin"));
        assert_eq!(
            fx.changes(),
            [
                "A  mods/",
                "A  other/",
                "A  other/b.bin",
                "D  b.bin",
                "R  a.jar -> mods/a.jar",
            ]
        );
    }

    #[test]
    fn rename_prefers_same_file_name() {
        let fx = Fixture::new();
        copied(&fx, "a/f", "c/g", "same");
        copied(&fx, "b/g", "c/g", "same");
        make_whiteout(&fx.upper.join("a"));
        make_whiteout(&fx.upper.join("b"));
        assert_eq!(
            fx.changes(),
            ["A  c/", "D  a/", "D  a/f", "D  b/", "R  b/g -> c/g"]
        );
    }

    #[test]
    fn directory_move_becomes_per_file_renames() {
        let fx = Fixture::new();
        copied(&fx, "dir1/a.txt", "dir2/a.txt", "a");
        copied(&fx, "dir1/inner/b.txt", "dir2/inner/b.txt", "b");
        make_whiteout(&fx.upper.join("dir1"));
        assert_eq!(
            fx.changes(),
            [
                "A  dir2/",
                "A  dir2/inner/",
                "D  dir1/",
                "D  dir1/inner/",
                "R  dir1/a.txt -> dir2/a.txt",
                "R  dir1/inner/b.txt -> dir2/inner/b.txt",
            ]
        );
    }

    #[test]
    fn fifo_in_upper_is_not_opened() {
        let fx = Fixture::new();
        write(&fx.src.join("p"), "x");
        let c_path = std::ffi::CString::new(fx.upper.join("p").as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        assert_eq!(fx.changes(), ["A  p", "D  p"]);
    }

    #[test]
    fn special_file_type_change_is_delete_and_add() {
        let fx = Fixture::new();
        for (dir, name) in [(&fx.src, "s"), (&fx.upper, "s")] {
            let c_path = std::ffi::CString::new(dir.join(name).as_os_str().as_bytes()).unwrap();
            // SAFETY: `c_path` is NUL-terminated.
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        }
        let socket = std::os::unix::net::UnixListener::bind(fx.upper.join("f2s")).unwrap();
        let c_path = std::ffi::CString::new(fx.src.join("f2s").as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        assert_eq!(fx.changes(), ["A  f2s", "D  f2s"]);
        drop(socket);
    }

    #[test]
    fn colored_wraps_whole_line_by_status() {
        let path = |p: &str| PathBuf::from(p);
        let cases = [
            (
                Change::Added {
                    path: path("a"),
                    kind: Kind::Dir,
                },
                "\x1b[32mA  a/\x1b[m",
            ),
            (
                Change::Deleted {
                    path: path("d"),
                    kind: Kind::File,
                },
                "\x1b[31mD  d\x1b[m",
            ),
            (
                Change::Modified {
                    path: path("m"),
                    kind: Kind::File,
                },
                "\x1b[33mM  m\x1b[m",
            ),
            (
                Change::Renamed {
                    from: path("x"),
                    to: path("y"),
                    kind: Kind::File,
                },
                "\x1b[36mR  x -> y\x1b[m",
            ),
            (
                Change::Renamed {
                    from: path("d1"),
                    to: path("d2"),
                    kind: Kind::Dir,
                },
                "\x1b[36mR  d1/ -> d2/\x1b[m",
            ),
        ];
        for (change, expected) in &cases {
            assert_eq!(colored(change, true), *expected);
            assert_eq!(colored(change, false), line(change));
        }
        // An escape sequence in a file name is printed escaped inside the color.
        let evil = Change::Added {
            path: path("x\x1b[m"),
            kind: Kind::File,
        };
        assert_eq!(colored(&evil, true), "\x1b[32mA  x\\x1b[m\x1b[m");
    }

    #[test]
    fn color_when() {
        let some = |s: &'static str| Some(OsStr::new(s));
        let auto = ColorWhen::Auto;
        assert!(auto.enabled(true, some("xterm-256color"), None));
        assert!(auto.enabled(true, None, some("")));
        assert!(!auto.enabled(false, some("xterm"), None));
        assert!(!auto.enabled(true, some("dumb"), None));
        assert!(!auto.enabled(true, some("xterm"), some("1")));
        assert!(ColorWhen::Always.enabled(false, some("dumb"), some("1")));
        assert!(!ColorWhen::Never.enabled(true, some("xterm"), None));
    }

    #[test]
    fn escape_control_and_bidi_characters() {
        let path = Path::new("a\nb\x1b[31m\u{202e}c\\d\u{85}\x7f.txt");
        assert_eq!(
            escape(path),
            "a\\nb\\x1b[31m\\u{202e}c\\\\d\\u{0085}\\x7f.txt"
        );
        let invalid = Path::new(std::ffi::OsStr::from_bytes(b"x\xffy"));
        assert_eq!(escape(invalid), "x\\xffy");
        assert_eq!(escape(Path::new("日本語 file's.txt")), "日本語 file's.txt");
    }

    #[test]
    fn collapse_added_directory_tree() {
        let fx = Fixture::new();
        write(&fx.upper.join("new/sub/f.txt"), "x");
        make_whiteout(&fx.upper.join("new/stale"));
        assert_eq!(fx.collapsed(), ["A  new/"]);
    }

    #[test]
    fn collapse_deleted_directory_tree() {
        let fx = Fixture::new();
        write(&fx.src.join("f.txt"), "x");
        write(&fx.src.join("d/sub/g.txt"), "y");
        write(&fx.src.join("d/h.txt"), "z");
        make_whiteout(&fx.upper.join("f.txt"));
        make_whiteout(&fx.upper.join("d"));
        assert_eq!(fx.collapsed(), ["D  d/", "D  f.txt"]);
    }

    #[test]
    fn collapse_does_not_pair_empty_directories_as_rename() {
        let fx = Fixture::new();
        fs::create_dir(fx.src.join("empty1")).unwrap();
        make_whiteout(&fx.upper.join("empty1"));
        fs::create_dir(fx.upper.join("empty2")).unwrap();
        assert_eq!(fx.collapsed(), ["A  empty2/", "D  empty1/"]);
    }

    #[test]
    fn collapse_whole_directory_move_with_nested_and_empty_subdirs() {
        let fx = Fixture::new();
        copied(&fx, "dir1/a.txt", "dir2/a.txt", "a");
        copied(&fx, "dir1/inner/b.txt", "dir2/inner/b.txt", "b");
        fs::create_dir(fx.src.join("dir1/empty")).unwrap();
        fs::create_dir(fx.upper.join("dir2/empty")).unwrap();
        make_whiteout(&fx.upper.join("dir1"));
        assert_eq!(fx.collapsed(), ["R  dir1/ -> dir2/"]);
    }

    #[test]
    fn collapse_partial_directory_move() {
        let fx = Fixture::new();
        write(&fx.src.join("dir1/keep.txt"), "keep");
        copied(&fx, "dir1/a.txt", "dir2/a.txt", "a");
        copied(&fx, "dir1/b.txt", "dir2/b.txt", "b");
        copied(&fx, "dir1/sub/c.txt", "dir2/sub/c.txt", "c");
        fs::create_dir(fx.upper.join("dir1")).unwrap();
        make_whiteout(&fx.upper.join("dir1/a.txt"));
        make_whiteout(&fx.upper.join("dir1/b.txt"));
        make_whiteout(&fx.upper.join("dir1/sub"));
        assert_eq!(
            fx.collapsed(),
            [
                "R  dir1/a.txt -> dir2/a.txt",
                "R  dir1/b.txt -> dir2/b.txt",
                "R  dir1/sub/ -> dir2/sub/",
            ]
        );
    }

    #[test]
    fn collapse_move_into_new_parent_with_sibling_added_subdir() {
        let fx = Fixture::new();
        copied(&fx, "dir1/a.txt", "parent/dir2/a.txt", "a");
        write(&fx.upper.join("parent/extra/x.txt"), "x");
        make_whiteout(&fx.upper.join("dir1"));
        assert_eq!(
            fx.collapsed(),
            ["A  parent/extra/", "R  dir1/ -> parent/dir2/"]
        );
    }

    #[test]
    fn collapse_move_subdir_out_of_deleted_parent() {
        let fx1 = Fixture::new();
        copied(&fx1, "a/b/x.txt", "c/x.txt", "x");
        make_whiteout(&fx1.upper.join("a"));
        assert_eq!(fx1.collapsed(), ["R  a/b/ -> c/"]);

        let fx2 = Fixture::new();
        copied(&fx2, "a/b/x.txt", "b/x.txt", "x");
        make_whiteout(&fx2.upper.join("a"));
        assert_eq!(fx2.collapsed(), ["R  a/b/ -> b/"]);

        let fx3 = Fixture::new();
        copied(&fx3, "a/b/x.txt", "c/x.txt", "x");
        fs::create_dir(fx3.src.join("a/empty")).unwrap();
        make_whiteout(&fx3.upper.join("a"));
        assert_eq!(fx3.collapsed(), ["D  a/empty/", "R  a/b/ -> c/"]);
    }

    #[test]
    fn collapse_directory_move_with_modified_file_inside() {
        let fx = Fixture::new();
        copied(&fx, "dir1/a.txt", "dir2/a.txt", "a");
        write(&fx.src.join("dir1/b.txt"), "old");
        write(&fx.upper.join("dir2/b.txt"), "new");
        make_whiteout(&fx.upper.join("dir1"));
        assert_eq!(
            fx.collapsed(),
            [
                "A  dir2/b.txt",
                "D  dir1/b.txt",
                "R  dir1/a.txt -> dir2/a.txt",
            ]
        );
    }

    #[test]
    fn collapse_existing_directory_with_all_children_changed_stays_expanded() {
        let fx = Fixture::new();
        write(&fx.src.join("d/a.txt"), "a");
        write(&fx.src.join("d/b.txt"), "b");
        fs::create_dir(fx.upper.join("d")).unwrap();
        make_whiteout(&fx.upper.join("d/a.txt"));
        make_whiteout(&fx.upper.join("d/b.txt"));
        fs::create_dir(fx.src.join("e")).unwrap();
        write(&fx.upper.join("e/x.txt"), "x");
        write(&fx.upper.join("e/y.txt"), "y");
        assert_eq!(
            fx.collapsed(),
            ["A  e/x.txt", "A  e/y.txt", "D  d/a.txt", "D  d/b.txt"]
        );
    }

    #[test]
    fn collapse_type_changes_and_swaps() {
        // File replaced by dir with files.
        let fx = Fixture::new();
        write(&fx.src.join("t"), "file");
        write(&fx.upper.join("t/inner.txt"), "x");
        set_opaque(&fx.upper.join("t"), b"y");
        assert_eq!(fx.collapsed(), ["A  t/", "D  t"]);

        // Dir with files replaced by file.
        let fx = Fixture::new();
        write(&fx.src.join("t/x"), "x");
        write(&fx.upper.join("t"), "file");
        assert_eq!(fx.collapsed(), ["A  t", "D  t/"]);

        // Dir moved away and replaced by file.
        let fx = Fixture::new();
        copied(&fx, "d/x.txt", "d2/x.txt", "x");
        write(&fx.upper.join("d"), "file");
        assert_eq!(fx.collapsed(), ["A  d", "R  d/ -> d2/"]);

        // File deleted and replaced by moved dir.
        let fx = Fixture::new();
        write(&fx.src.join("t"), "file");
        copied(&fx, "d/x.txt", "t/x.txt", "x");
        set_opaque(&fx.upper.join("t"), b"y");
        make_whiteout(&fx.upper.join("d"));
        assert_eq!(fx.collapsed(), ["D  t", "R  d/ -> t/"]);

        // File and dir swapped.
        let fx = Fixture::new();
        copied(&fx, "b", "a", "file");
        copied(&fx, "a/x.txt", "b/x.txt", "x");
        set_opaque(&fx.upper.join("b"), b"y");
        assert_eq!(fx.collapsed(), ["R  b -> a", "R  a/ -> b/"]);
    }

    #[test]
    fn collapse_modified_files_stay_per_file() {
        let fx = Fixture::new();
        write(&fx.src.join("d/a.txt"), "1");
        write(&fx.upper.join("d/a.txt"), "2");
        write(&fx.src.join("d/b.txt"), "3");
        write(&fx.upper.join("d/b.txt"), "4");
        assert_eq!(fx.collapsed(), ["M  d/a.txt", "M  d/b.txt"]);
    }

    #[test]
    fn collapse_renames_and_same_name_preference_fixtures() {
        let fx = Fixture::new();
        copied(&fx, "a.jar", "mods/a.jar", "jar");
        make_whiteout(&fx.upper.join("a.jar"));
        copied(&fx, "b.bin", "other/b.bin", "AAA");
        fs::write(fx.upper.join("other/b.bin"), "BBB").unwrap();
        set_mtime(&fx.upper.join("other/b.bin"), 1_000_000);
        make_whiteout(&fx.upper.join("b.bin"));
        assert_eq!(
            fx.collapsed(),
            ["A  other/", "D  b.bin", "R  a.jar -> mods/a.jar"]
        );

        let fx = Fixture::new();
        copied(&fx, "a/f", "c/g", "same");
        copied(&fx, "b/g", "c/g", "same");
        make_whiteout(&fx.upper.join("a"));
        make_whiteout(&fx.upper.join("b"));
        assert_eq!(fx.collapsed(), ["D  a/", "R  b/ -> c/"]);
    }
}
