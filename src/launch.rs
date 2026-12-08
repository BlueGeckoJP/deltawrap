//! `deltawrap launch`: runs a command in bwrap with SRC mounted as an overlay.
//! SRC is the overlay's lower directory and is mounted at its own path; writes
//! go to the upper directory of a new state directory.

use std::ffi::OsString;
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};
use std::thread;

use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::bwrap::{self, Sandbox};
use crate::paths::{self, overlaps};
use crate::state;

#[derive(clap::Args)]
pub struct Args {
    /// Directory to mount as an overlay at the same path; writes go to the state's upper directory
    src: PathBuf,

    /// Expose PATH read-only at the same path (repeatable)
    #[arg(long, value_name = "PATH")]
    ro: Vec<PathBuf>,

    /// Expose PATH read-write at the same path, creating it as a directory if missing (repeatable)
    #[arg(long, value_name = "PATH")]
    rw: Vec<PathBuf>,

    /// Set an environment variable in the sandbox (repeatable)
    #[arg(long, value_name = "KEY=VALUE", value_parser = parse_env)]
    env: Vec<(String, String)>,

    /// Command and arguments to run in the sandbox
    #[arg(last = true, required = true, value_name = "COMMAND")]
    command: Vec<OsString>,
}

fn parse_env(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((key, value)) if !key.is_empty() => Ok((key.to_owned(), value.to_owned())),
        _ => Err(format!("expected KEY=VALUE, got {s:?}")),
    }
}

/// A `--ro` or `--rw` path.
struct Bind {
    flag: &'static str,
    /// Absolute path with symlinks kept; used as both bind source and destination.
    path: PathBuf,
    /// `path` with symlinks resolved in its existing prefix.
    canonical: PathBuf,
}

impl Bind {
    fn resolve(flag: &'static str, path: &Path, must_exist: bool) -> Result<Self, String> {
        let err = |e: std::io::Error| format!("{flag} {}: {e}", path.display());
        let path = paths::absolute_lexical(path).map_err(err)?;
        if must_exist {
            fs::metadata(&path).map_err(err)?;
        }
        let canonical = paths::canonicalize_existing_prefix(&path).map_err(err)?;
        Ok(Bind {
            flag,
            path,
            canonical,
        })
    }
}

pub fn run(args: Args) -> Result<ExitCode, String> {
    let home = home_dir()?;
    let src = resolve_src(&args.src, &home)?;
    let ro = args
        .ro
        .iter()
        .map(|p| Bind::resolve("--ro", p, true))
        .collect::<Result<Vec<_>, _>>()?;
    let rw = args
        .rw
        .iter()
        .map(|p| Bind::resolve("--rw", p, false))
        .collect::<Result<Vec<_>, _>>()?;
    let state_base = state::base_dir(&home);
    check_overlaps(&src, &state_base, ro.iter().chain(&rw))?;
    let bwrap = bwrap::locate()?;

    for bind in &rw {
        let exists = bind
            .path
            .try_exists()
            .map_err(|e| format!("--rw {}: {e}", bind.path.display()))?;
        if !exists {
            fs::create_dir_all(&bind.path)
                .map_err(|e| format!("cannot create --rw {}: {e}", bind.path.display()))?;
        }
    }

    let state = state::create(&state_base, &src, &src, &args.command, chrono::Local::now())?;
    eprintln!("deltawrap: id:    {}", state.id);
    eprintln!("deltawrap: state: {}", state.dir.display());
    eprintln!("deltawrap: src:   {}", src.display());

    let ro_paths: Vec<PathBuf> = ro.into_iter().map(|b| b.path).collect();
    let rw_paths: Vec<PathBuf> = rw.into_iter().map(|b| b.path).collect();
    let (upper, work) = (state.upper(), state.work());
    let sandbox = Sandbox {
        home: &home,
        ro: &ro_paths,
        rw: &rw_paths,
        env: &args.env,
        lower: &src,
        upper: &upper,
        work: &work,
        mount: &src,
        command: &args.command,
    };
    let status = spawn_and_wait(&bwrap, &sandbox.args());

    eprintln!("deltawrap: id:    {}", state.id);
    eprintln!("deltawrap: state: {}", state.dir.display());
    eprintln!("deltawrap: upper: {}", upper.display());
    Ok(exit_code(status?))
}

/// `$HOME` as an absolute path with symlinks kept.
fn home_dir() -> Result<PathBuf, String> {
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) if home.is_absolute() => {
            paths::absolute_lexical(&home).map_err(|e| format!("$HOME: {e}"))
        }
        _ => Err("$HOME must be set to an absolute path".to_owned()),
    }
}

/// Resolves SRC with realpath and rejects anything that is not a directory, and
/// `/`, `$HOME` and ancestors of `$HOME`. The overlay is mounted after the tmpfs
/// on `$HOME` and the binds, so a SRC at or above `$HOME` would cover them.
fn resolve_src(src: &Path, home: &Path) -> Result<PathBuf, String> {
    let resolved = fs::canonicalize(src).map_err(|e| format!("src {}: {e}", src.display()))?;
    if !resolved.is_dir() {
        return Err(format!("src {} is not a directory", resolved.display()));
    }
    let home_real = fs::canonicalize(home).map_err(|e| format!("$HOME {}: {e}", home.display()))?;
    if home.starts_with(&resolved) || home_real.starts_with(&resolved) {
        return Err(format!(
            "src {} is /, $HOME or an ancestor of $HOME",
            resolved.display()
        ));
    }
    Ok(resolved)
}

/// Rejects SRC, the state base directory and `--ro`/`--rw` paths that are equal
/// to or contain one another.
/// - SRC and state against binds: both the symlink-kept and the resolved form of
///   each bind are compared, so a symlink pointing into SRC is caught.
/// - Binds against each other: only the symlink-kept forms are compared, since a
///   bound symlink such as `~/.local/bin/claude` may resolve into another bind.
fn check_overlaps<'a>(
    src: &Path,
    state_base: &Path,
    binds: impl Iterator<Item = &'a Bind> + Clone,
) -> Result<(), String> {
    let state_real = paths::canonicalize_existing_prefix(state_base)
        .map_err(|e| format!("{}: {e}", state_base.display()))?;
    let protected = [
        ("src", src),
        ("state directory", state_base),
        ("state directory", state_real.as_path()),
    ];

    for (_, path) in &protected[1..] {
        if overlaps(src, path) {
            return Err(format!(
                "src {} overlaps the state directory {}",
                src.display(),
                path.display()
            ));
        }
    }
    for bind in binds.clone() {
        for (name, path) in &protected {
            if overlaps(&bind.path, path) || overlaps(&bind.canonical, path) {
                return Err(format!(
                    "{} {} overlaps {name} {}",
                    bind.flag,
                    bind.path.display(),
                    path.display()
                ));
            }
        }
    }
    for (i, a) in binds.clone().enumerate() {
        for b in binds.clone().skip(i + 1) {
            if overlaps(&a.path, &b.path) {
                return Err(format!(
                    "{} {} overlaps {} {}",
                    a.flag,
                    a.path.display(),
                    b.flag,
                    b.path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Runs bwrap as a child and waits for it.
/// SIGINT and SIGQUIT from the terminal reach the whole foreground process group;
/// deltawrap catches them with a handler that does nothing, so it keeps waiting.
/// The child does not inherit the handler (exec resets caught signals to default).
/// SIGTERM and SIGHUP are forwarded to bwrap.
fn spawn_and_wait(bwrap: &Path, args: &[OsString]) -> Result<ExitStatus, String> {
    let mut signals = Signals::new([SIGINT, SIGQUIT, SIGTERM, SIGHUP])
        .map_err(|e| format!("cannot install signal handlers: {e}"))?;
    let handle = signals.handle();
    let mut child = Command::new(bwrap)
        .args(args)
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", bwrap.display()))?;
    let pid = child.id() as libc::pid_t;
    let forwarder = thread::spawn(move || {
        for signal in signals.forever() {
            if matches!(signal, SIGTERM | SIGHUP) {
                // SAFETY: kill(2) takes plain integers and has no memory-safety requirements.
                unsafe { libc::kill(pid, signal) };
            }
        }
    });
    let status = child.wait();
    handle.close();
    let _ = forwarder.join();
    status.map_err(|e| format!("waiting for bwrap: {e}"))
}

/// The child's exit code, or 128 + signal number if it was killed by a signal.
fn exit_code(status: ExitStatus) -> ExitCode {
    let code = status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn bind(flag: &'static str, path: &Path, must_exist: bool) -> Bind {
        Bind::resolve(flag, path, must_exist).unwrap()
    }

    #[test]
    fn parse_env_splits_on_first_equals() {
        assert_eq!(parse_env("A=b=c"), Ok(("A".into(), "b=c".into())));
        assert_eq!(parse_env("A="), Ok(("A".into(), "".into())));
        assert!(parse_env("A").is_err());
        assert!(parse_env("=b").is_err());
    }

    #[test]
    fn resolve_src_rejects_home_and_ancestors() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home/u");
        let src = home.join("Downloads");
        fs::create_dir_all(&src).unwrap();
        fs::write(home.join("file"), "").unwrap();

        assert_eq!(
            resolve_src(&src, &home).unwrap(),
            fs::canonicalize(&src).unwrap()
        );
        assert!(resolve_src(&home, &home).is_err());
        assert!(resolve_src(&root.path().join("home"), &home).is_err());
        assert!(resolve_src(Path::new("/"), &home).is_err());
        assert!(resolve_src(&home.join("file"), &home).is_err());
        assert!(resolve_src(&home.join("missing"), &home).is_err());
    }

    /// Layout of the acceptance test: `~/.local/bin/claude` is a symlink into
    /// `~/.local/share/claude`, and both are bound.
    #[test]
    fn check_overlaps_accepts_symlinked_binary_and_its_target() {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap();
        let src = home.join("Downloads");
        let share = home.join(".local/share/claude");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(share.join("versions")).unwrap();
        fs::write(share.join("versions/1.0"), "").unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        symlink(share.join("versions/1.0"), home.join(".local/bin/claude")).unwrap();

        let binds = [
            bind("--ro", &share, true),
            bind("--ro", &home.join(".local/bin/claude"), true),
            bind("--rw", &home.join(".claude-sandbox"), false),
        ];
        let state_base = home.join(".local/state/deltawrap");
        assert!(check_overlaps(&src, &state_base, binds.iter()).is_ok());
    }

    #[test]
    fn check_overlaps_rejects_symlink_into_src() {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap();
        let src = home.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        symlink(src.join("sub"), home.join("link")).unwrap();

        let binds = [bind("--rw", &home.join("link"), false)];
        let state_base = home.join(".local/state/deltawrap");
        assert!(check_overlaps(&src, &state_base, binds.iter()).is_err());
    }

    #[test]
    fn check_overlaps_rejects_nesting() {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap();
        let src = home.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(home.join("a/b")).unwrap();
        let state_base = home.join(".local/state/deltawrap");

        let cases: [&[Bind]; 4] = [
            &[bind("--ro", &src.join("x"), false)],
            &[
                bind("--ro", &home.join("a"), true),
                bind("--rw", &home.join("a/b"), true),
            ],
            &[
                bind("--rw", &home.join("a"), true),
                bind("--rw", &home.join("a"), true),
            ],
            &[bind("--ro", &home.join(".local"), false)],
        ];
        for binds in cases {
            assert!(check_overlaps(&src, &state_base, binds.iter()).is_err());
        }
        assert!(check_overlaps(&state_base.join("x"), &state_base, [].iter()).is_err());
        assert!(check_overlaps(&home.join(".local"), &state_base, [].iter()).is_err());
    }
}
