//! Locating bwrap and building its argument list.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `--overlay-src` and `--overlay` were added in bubblewrap 0.11.0.
const MIN_VERSION: (u32, u32, u32) = (0, 11, 0);

/// Arguments placed before the user-supplied mounts.
#[rustfmt::skip]
const BASE_ARGS: &[&str] = &[
    "--unshare-all",
    "--share-net",
    "--die-with-parent",
    "--ro-bind", "/usr", "/usr",
    "--symlink", "usr/bin", "/bin",
    "--symlink", "usr/sbin", "/sbin",
    "--symlink", "usr/lib", "/lib",
    "--symlink", "usr/lib64", "/lib64",
    "--ro-bind", "/etc", "/etc",
    "--ro-bind-try", "/run/systemd/resolve", "/run/systemd/resolve",
    "--proc", "/proc",
    "--dev", "/dev",
    "--tmpfs", "/tmp",
];

/// Finds `bwrap` in `PATH` and checks that it is not setuid and is at least
/// `MIN_VERSION`. bwrap refuses `--overlay` when installed setuid.
pub fn locate() -> Result<PathBuf, String> {
    let path = find_in_path("bwrap").ok_or("bwrap not found in PATH")?;

    let mode = fs::metadata(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o4000 != 0 {
        return Err(format!(
            "{} is setuid; --overlay requires a non-setuid bwrap",
            path.display()
        ));
    }

    let output = Command::new(&path)
        .arg("--version")
        .output()
        .map_err(|e| format!("cannot run {} --version: {e}", path.display()))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let version = parse_version(&text).ok_or_else(|| {
        format!(
            "cannot parse `{} --version` output: {text:?}",
            path.display()
        )
    })?;
    if version < MIN_VERSION {
        let (a, b, c) = version;
        let (x, y, z) = MIN_VERSION;
        return Err(format!(
            "bubblewrap {a}.{b}.{c} found at {}; {x}.{y}.{z} or later is required",
            path.display()
        ));
    }
    Ok(path)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Parses the last word of `bwrap --version` output, e.g. `bubblewrap 0.13.1`.
fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let mut parts = text.split_whitespace().last()?.split('.');
    let mut next = || parts.next().map_or(Some(0), |p| p.parse().ok());
    Some((next()?, next()?, next()?))
}

/// Everything needed to build one bwrap invocation.
pub struct Sandbox<'a> {
    pub home: &'a Path,
    pub ro: &'a [PathBuf],
    pub rw: &'a [PathBuf],
    pub env: &'a [(String, String)],
    pub lower: &'a Path,
    pub upper: &'a Path,
    pub work: &'a Path,
    pub mount: &'a Path,
    pub command: &'a [OsString],
}

impl Sandbox<'_> {
    pub fn args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = BASE_ARGS.iter().map(OsString::from).collect();
        args.extend([os("--tmpfs"), os(self.home)]);
        for path in self.ro {
            args.extend([os("--ro-bind"), os(path), os(path)]);
        }
        for path in self.rw {
            args.extend([os("--bind"), os(path), os(path)]);
        }
        for (key, value) in self.env {
            args.extend([os("--setenv"), os(key), os(value)]);
        }
        args.extend([os("--setenv"), os("HOME"), os(self.home)]);
        args.extend([os("--overlay-src"), os(self.lower)]);
        args.extend([
            os("--overlay"),
            os(self.upper),
            os(self.work),
            os(self.mount),
        ]);
        args.extend([os("--chdir"), os(self.mount)]);
        args.push(os("--"));
        args.extend(self.command.iter().cloned());
        args
    }
}

fn os<S: AsRef<OsStr> + ?Sized>(s: &S) -> OsString {
    s.as_ref().to_os_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_reads_last_word() {
        assert_eq!(parse_version("bubblewrap 0.13.1\n"), Some((0, 13, 1)));
        assert_eq!(parse_version("bubblewrap 0.11"), Some((0, 11, 0)));
        assert_eq!(parse_version("bubblewrap x.y"), None);
        assert_eq!(parse_version(""), None);
        assert!(parse_version("bubblewrap 0.10.0").unwrap() < MIN_VERSION);
    }

    #[test]
    fn args_layout() {
        let ro = [PathBuf::from("/h/.local/bin/claude")];
        let rw = [PathBuf::from("/h/.claude-sandbox")];
        let env = [("A".to_owned(), "b=c".to_owned())];
        let command = [OsString::from("-x"), OsString::from("arg")];
        let sandbox = Sandbox {
            home: Path::new("/h"),
            ro: &ro,
            rw: &rw,
            env: &env,
            lower: Path::new("/h/src"),
            upper: Path::new("/s/upper"),
            work: Path::new("/s/work"),
            mount: Path::new("/h/src"),
            command: &command,
        };
        let args = sandbox.args();
        #[rustfmt::skip]
        let expected = [
            "--tmpfs", "/h",
            "--ro-bind", "/h/.local/bin/claude", "/h/.local/bin/claude",
            "--bind", "/h/.claude-sandbox", "/h/.claude-sandbox",
            "--setenv", "A", "b=c",
            "--setenv", "HOME", "/h",
            "--overlay-src", "/h/src",
            "--overlay", "/s/upper", "/s/work", "/h/src",
            "--chdir", "/h/src",
            "--", "-x", "arg",
        ];
        let tail: Vec<&str> = args[BASE_ARGS.len()..]
            .iter()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert_eq!(tail, expected);
    }
}
