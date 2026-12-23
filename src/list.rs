//! `deltawrap list` (`ls`): lists known state directories and their live status.

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::Serialize;

use crate::diff::{self, ColorWhen};
use crate::paths;
use crate::state::{self, Entry, Status};

#[derive(clap::Args)]
pub struct Args {
    /// Only show active states (running or applying)
    #[arg(long)]
    active: bool,

    /// Show mounts (--ro, --rw) and environment variables (--env)
    #[arg(short, long, conflicts_with = "quiet")]
    verbose: bool,

    /// Only show states whose SRC overlaps PATH
    #[arg(long, value_name = "PATH")]
    src: Option<PathBuf>,

    /// Print only state ids, one per line
    #[arg(short, long, conflicts_with = "json")]
    quiet: bool,

    /// Output as JSON
    #[arg(long)]
    json: bool,

    /// Color each status; `--color` alone means `always`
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
}

#[derive(Serialize)]
struct JsonEntry<'a> {
    id: &'a str,
    status: Status,
    started_at: &'a str,
    state: &'a Path,
    src: &'a Path,
    mount: &'a Path,
    command: &'a [String],
    ro: &'a [PathBuf],
    rw: &'a [PathBuf],
    env: &'a [String],
}

pub fn run(args: Args) -> Result<ExitCode, String> {
    let home = paths::home_dir()?;
    let base = state::base_dir(&home);
    let src_filter = args.src.as_deref().map(resolve_src_filter).transpose()?;
    let (entries, warnings) = state::list(&base)?;
    for warning in warnings {
        eprintln!("deltawrap: warning: {warning}");
    }
    let entries = filter_entries(entries, args.active, src_filter.as_deref());

    let mut out = BufWriter::new(io::stdout().lock());
    let written = write_output(&mut out, &entries, &args).and_then(|()| out.flush());
    match written {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(format!("cannot write output: {e}")),
        _ => Ok(ExitCode::SUCCESS),
    }
}

fn resolve_src_filter(path: &Path) -> Result<PathBuf, String> {
    let err = |e: io::Error| format!("src {}: {e}", path.display());
    let abs = paths::absolute_lexical(path).map_err(err)?;
    paths::canonicalize_existing_prefix(&abs).map_err(err)
}

fn filter_entries(entries: Vec<Entry>, active_only: bool, src_filter: Option<&Path>) -> Vec<Entry> {
    entries
        .into_iter()
        .filter(|e| !active_only || e.status != Status::Stopped)
        .filter(|e| src_filter.is_none_or(|src| paths::overlaps(src, &e.meta.src)))
        .collect()
}

fn write_output(out: &mut impl Write, entries: &[Entry], args: &Args) -> io::Result<()> {
    if args.json {
        write_json(out, entries)
    } else if args.quiet {
        write_quiet(out, entries)
    } else if args.verbose {
        write_verbose(out, entries, args.color.resolve())
    } else {
        write_table(out, entries, args.color.resolve())
    }
}

fn write_json(out: &mut impl Write, entries: &[Entry]) -> io::Result<()> {
    let items: Vec<JsonEntry<'_>> = entries
        .iter()
        .map(|e| JsonEntry {
            id: &e.state.id,
            status: e.status,
            started_at: &e.meta.started_at,
            state: &e.state.dir,
            src: &e.meta.src,
            mount: &e.meta.mount,
            command: &e.meta.command,
            ro: &e.meta.ro,
            rw: &e.meta.rw,
            env: &e.meta.env,
        })
        .collect();
    serde_json::to_writer_pretty(&mut *out, &items).map_err(io::Error::other)?;
    writeln!(out)
}

fn write_quiet(out: &mut impl Write, entries: &[Entry]) -> io::Result<()> {
    for entry in entries {
        writeln!(out, "{}", escape_str(&entry.state.id))?;
    }
    Ok(())
}

fn write_table(out: &mut impl Write, entries: &[Entry], color: bool) -> io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let rows: Vec<(String, Status, String, String)> = entries
        .iter()
        .map(|e| {
            (
                escape_str(&e.state.id),
                e.status,
                escape_path(&e.meta.src),
                format_command(&e.meta.command),
            )
        })
        .collect();
    let id_w = rows
        .iter()
        .map(|r| r.0.chars().count())
        .max()
        .unwrap_or(0)
        .max("ID".len());
    let status_w = rows
        .iter()
        .map(|r| r.1.as_str().len())
        .max()
        .unwrap_or(0)
        .max("STATUS".len());
    let src_w = rows
        .iter()
        .map(|r| r.2.chars().count())
        .max()
        .unwrap_or(0)
        .max("SRC".len());

    writeln!(
        out,
        "{:<id_w$}  {:<status_w$}  {:<src_w$}  COMMAND",
        "ID", "STATUS", "SRC"
    )?;
    for (id, status, src, command) in rows {
        let status_pad = status_w - status.as_str().len();
        write!(
            out,
            "{id:<id_w$}  {}{}",
            color_status(status, color),
            " ".repeat(status_pad)
        )?;
        if command.is_empty() {
            writeln!(out, "  {src}")?;
        } else {
            writeln!(out, "  {src:<src_w$}  {command}")?;
        }
    }
    Ok(())
}

fn write_verbose(out: &mut impl Write, entries: &[Entry], color: bool) -> io::Result<()> {
    for (i, e) in entries.iter().enumerate() {
        if i > 0 {
            writeln!(out)?;
        }
        writeln!(
            out,
            "{}  {}",
            escape_str(&e.state.id),
            color_status(e.status, color)
        )?;
        writeln!(out, "  started: {}", escape_str(&e.meta.started_at))?;
        writeln!(out, "  state:   {}", escape_path(&e.state.dir))?;
        writeln!(out, "  src:     {}", escape_path(&e.meta.src))?;
        if e.meta.mount != e.meta.src {
            writeln!(out, "  mount:   {}", escape_path(&e.meta.mount))?;
        }
        writeln!(out, "  command: {}", format_command(&e.meta.command))?;
        write_detail_list(out, "ro:", e.meta.ro.iter().map(|p| escape_path(p)))?;
        write_detail_list(out, "rw:", e.meta.rw.iter().map(|p| escape_path(p)))?;
        write_detail_list(out, "env:", e.meta.env.iter().map(|s| escape_str(s)))?;
    }
    Ok(())
}

fn write_detail_list(
    out: &mut impl Write,
    label: &str,
    mut items: impl Iterator<Item = String>,
) -> io::Result<()> {
    let Some(first) = items.next() else {
        return Ok(());
    };
    writeln!(out, "  {label:<8} {first}")?;
    for item in items {
        writeln!(out, "           {item}")?;
    }
    Ok(())
}

fn color_status(status: Status, color: bool) -> String {
    let text = status.as_str();
    if !color {
        return text.to_owned();
    }
    let sgr = match status {
        Status::Running => "32",
        Status::Applying => "33",
        Status::Stopped => "2",
    };
    format!("\x1b[{sgr}m{text}\x1b[m")
}

fn format_command(command: &[String]) -> String {
    command
        .iter()
        .map(|arg| {
            let escaped = escape_str(arg);
            if escaped.is_empty()
                || escaped
                    .chars()
                    .any(|c| c.is_ascii_whitespace() || c == '\'')
            {
                format!("'{}'", escaped.replace('\'', "'\\''"))
            } else {
                escaped
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn escape_str(s: &str) -> String {
    diff::escape(Path::new(s))
}

fn escape_path(p: &Path) -> String {
    diff::escape(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Meta, State};

    fn sample_entry(id: &str, status: Status, src: &str, command: &[&str]) -> Entry {
        Entry {
            state: State {
                id: id.to_owned(),
                dir: PathBuf::from(format!("/state/{id}")),
            },
            meta: Meta {
                version: 1,
                id: id.to_owned(),
                src: PathBuf::from(src),
                mount: PathBuf::from(src),
                started_at: "2026-12-23T19:55:00+09:00".to_owned(),
                command: command.iter().map(|s| (*s).to_owned()).collect(),
                ro: Vec::new(),
                rw: Vec::new(),
                env: Vec::new(),
            },
            status,
        }
    }

    fn render(f: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> String {
        let mut buf = Vec::new();
        f(&mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn filter_entries_handles_active_and_src_overlap() {
        let entries = vec![
            sample_entry("1", Status::Running, "/work/app", &["a"]),
            sample_entry("2", Status::Applying, "/work/app/sub", &["b"]),
            sample_entry("3", Status::Stopped, "/work/app", &["c"]),
            sample_entry("4", Status::Running, "/work/other", &["d"]),
        ];
        let active_ids: Vec<_> = filter_entries(entries, true, Some(Path::new("/work/app")))
            .into_iter()
            .map(|e| e.state.id)
            .collect();
        assert_eq!(active_ids, vec!["1", "2"]);

        let entries = vec![
            sample_entry("1", Status::Stopped, "/work/app", &["a"]),
            sample_entry("2", Status::Running, "/work/app2", &["b"]),
        ];
        let ids: Vec<_> = filter_entries(entries, false, Some(Path::new("/work/app")))
            .into_iter()
            .map(|e| e.state.id)
            .collect();
        assert_eq!(ids, vec!["1"]);
    }

    #[test]
    fn table_aligns_columns_with_and_without_color_and_escapes() {
        let empty = render(|out| write_table(out, &[], false));
        assert_eq!(empty, "");

        let entries = vec![
            sample_entry(
                "20261223-1955-app-aB3x",
                Status::Running,
                "/home/u/app\nline",
                &["claude", "--flag"],
            ),
            sample_entry("short", Status::Stopped, "/x", &[]),
        ];
        let plain = render(|out| write_table(out, &entries, false));
        let expected_plain = concat!(
            "ID                      STATUS   SRC                COMMAND\n",
            "20261223-1955-app-aB3x  running  /home/u/app\\nline  claude --flag\n",
            "short                   stopped  /x\n",
        );
        assert_eq!(plain, expected_plain);

        let colored = render(|out| write_table(out, &entries, true));
        let stripped = colored
            .replace("\x1b[32m", "")
            .replace("\x1b[33m", "")
            .replace("\x1b[2m", "")
            .replace("\x1b[m", "");
        assert_eq!(stripped, expected_plain);
        assert!(colored.contains("\x1b[32mrunning\x1b[m"));
        assert!(colored.contains("\x1b[2mstopped\x1b[m"));
    }

    #[test]
    fn verbose_shows_mounts_env_and_distinct_mount() {
        let mut first = sample_entry(
            "id1",
            Status::Applying,
            "/src/one",
            &["sh", "-c", "echo hi"],
        );
        first.meta.mount = PathBuf::from("/mnt/one");
        first.meta.ro = vec![PathBuf::from("/ro/a"), PathBuf::from("/ro/b")];
        first.meta.rw = vec![PathBuf::from("/rw/a")];
        first.meta.env = vec!["FOO=1".to_owned(), "BAR=a b".to_owned()];

        let entries = vec![
            first,
            sample_entry("id2", Status::Stopped, "/src/two", &["bash"]),
        ];
        let out = render(|buf| write_verbose(buf, &entries, false));
        let expected = concat!(
            "id1  applying\n",
            "  started: 2026-12-23T19:55:00+09:00\n",
            "  state:   /state/id1\n",
            "  src:     /src/one\n",
            "  mount:   /mnt/one\n",
            "  command: sh -c 'echo hi'\n",
            "  ro:      /ro/a\n",
            "           /ro/b\n",
            "  rw:      /rw/a\n",
            "  env:     FOO=1\n",
            "           BAR=a b\n",
            "\n",
            "id2  stopped\n",
            "  started: 2026-12-23T19:55:00+09:00\n",
            "  state:   /state/id2\n",
            "  src:     /src/two\n",
            "  command: bash\n",
        );
        assert_eq!(out, expected);
    }

    #[test]
    fn quiet_and_json_outputs() {
        assert_eq!(render(|out| write_json(out, &[])), "[]\n");
        let mut entry = sample_entry("id1", Status::Running, "/src/one", &["claude"]);
        entry.meta.ro = vec![PathBuf::from("/ro/a")];
        entry.meta.rw = vec![PathBuf::from("/rw/a")];
        entry.meta.env = vec!["K=V".to_owned()];
        let entries = vec![entry];
        assert_eq!(render(|out| write_quiet(out, &entries)), "id1\n");

        let json_text = render(|out| write_json(out, &entries));
        let parsed: serde_json::Value = serde_json::from_str(&json_text).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 1);
        assert_eq!(parsed[0]["id"], "id1");
        assert_eq!(parsed[0]["status"], "running");
        assert_eq!(parsed[0]["started_at"], "2026-12-23T19:55:00+09:00");
        assert_eq!(parsed[0]["state"], "/state/id1");
        assert_eq!(parsed[0]["src"], "/src/one");
        assert_eq!(parsed[0]["mount"], "/src/one");
        assert_eq!(parsed[0]["command"], serde_json::json!(["claude"]));
        assert_eq!(parsed[0]["ro"], serde_json::json!(["/ro/a"]));
        assert_eq!(parsed[0]["rw"], serde_json::json!(["/rw/a"]));
        assert_eq!(parsed[0]["env"], serde_json::json!(["K=V"]));
    }

    #[test]
    fn format_command_quotes_spaces_empty_and_single_quotes() {
        let cmd = [
            "echo".to_owned(),
            "hello world".to_owned(),
            "".to_owned(),
            "it's".to_owned(),
            "a\nb".to_owned(),
        ];
        assert_eq!(format_command(&cmd), "echo 'hello world' '' 'it'\\''s' a\\nb");
    }
}
