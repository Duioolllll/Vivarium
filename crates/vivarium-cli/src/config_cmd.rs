use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use toml::{Table, Value};
use vivarium_core::config::{Config, REPO_PATH};
use vivarium_sys::{run_bounded, GIT_METADATA_TIMEOUT};

use crate::init::{save, APPLY_NOTE, DAEMON_NOTE};

pub(crate) fn run(edit: bool) -> Result<i32> {
    if edit && !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        eprintln!("vivarium: config --edit requires an interactive terminal");
        return Ok(2);
    }
    let path = save::config_path()?;
    let global = save::read_optional(&path)?;
    if edit {
        let mut output = io::stdout();
        let saved = edit_config(
            &path,
            global.as_deref(),
            editor()?,
            &mut io::stdin().lock(),
            &mut output,
        )?;
        match &saved {
            None => writeln!(output, "Edit cancelled.")?,
            Some(save::Saved::Unchanged) => {
                writeln!(output, "Config unchanged at {}.", path.display())?
            }
            Some(save::Saved::Written { backup }) => {
                writeln!(output, "Saved {}.", path.display())?;
                if let Some(backup) = backup {
                    writeln!(output, "Backup saved to {}.", backup.display())?;
                }
            }
        }
        if saved.is_some() {
            writeln!(output, "{APPLY_NOTE}")?;
            writeln!(output, "{DAEMON_NOTE}")?;
        }
    } else {
        let repo = repo_config()?
            .map(|path| save::read_optional(&path))
            .transpose()?
            .flatten();
        print!("{}", render_effective(global.as_deref(), repo.as_deref())?);
    }
    Ok(0)
}

fn repo_config() -> Result<Option<PathBuf>> {
    let output = run_bounded(
        Command::new("git").args(["rev-parse", "--show-toplevel"]),
        GIT_METADATA_TIMEOUT,
    );
    match output {
        Ok(output) if output.status.success() => {
            // A Linux repo path can contain bytes that aren't valid UTF-8.
            use std::os::unix::ffi::OsStrExt;
            let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
            Ok(Some(
                Path::new(std::ffi::OsStr::from_bytes(path)).join(REPO_PATH),
            ))
        }
        Ok(_) => Ok(None),
        Err(vivarium_core::PlatformError::Io { source, .. })
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(error) => Err(error).context("could not locate the Git repository"),
    }
}

fn render_effective(global: Option<&str>, repo: Option<&str>) -> Result<String> {
    let config = Config::from_toml(global, repo)?;
    let trusted = if repo.is_some() {
        Some(Value::try_from(Config::from_toml(global, None)?)?)
    } else {
        None
    };
    let global: Table = toml::from_str(global.unwrap_or_default())?;
    let repo: Table = toml::from_str(repo.unwrap_or_default())?;
    let table = Value::try_from(config)?.try_into::<Table>()?;
    let mut output = format!("# {APPLY_NOTE}\n# {DAEMON_NOTE}\n");
    render_table(
        &mut output,
        &[],
        &table,
        Some(&global),
        Some(&repo),
        trusted.as_ref().and_then(Value::as_table),
    )?;
    Ok(output)
}

fn render_table(
    output: &mut String,
    path: &[String],
    table: &Table,
    global: Option<&Table>,
    repo: Option<&Table>,
    trusted: Option<&Table>,
) -> Result<()> {
    use std::fmt::Write as _;

    let source_value =
        |layer: Option<&Table>, key: &str| layer.is_some_and(|table| table.contains_key(key));
    let heading = !path.is_empty() && table.values().any(|value| !value.is_table());
    if heading {
        writeln!(output, "\n[{}]", path.join("."))?;
    }
    for (key, value) in table.iter().filter(|(_, value)| !value.is_table()) {
        let trusted_source = if source_value(global, key) {
            "global"
        } else {
            "default"
        };
        let repo_changed = source_value(repo, key)
            && (key == "copy_untracked" || trusted.and_then(|table| table.get(key)) != Some(value));
        let source = match (repo_changed, key.as_str()) {
            (true, "match") if trusted_source == "global" => "global + repo",
            (true, "match") => "default + repo",
            (true, "memory_reserve_mb") => "repo floor",
            (true, _) => "repo",
            (false, _) => trusted_source,
        };
        let line = toml::to_string(&Table::from_iter([(key.clone(), value.clone())]))?;
        writeln!(output, "{} # {source}", line.trim_end())?;
    }
    for (key, value) in table
        .iter()
        .filter_map(|(key, value)| value.as_table().map(|table| (key, table)))
    {
        let mut path = path.to_vec();
        path.push(
            if !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            {
                key.clone()
            } else {
                Value::String(key.clone()).to_string()
            },
        );
        render_table(
            output,
            &path,
            value,
            global
                .and_then(|table| table.get(key))
                .and_then(Value::as_table),
            repo.and_then(|table| table.get(key))
                .and_then(Value::as_table),
            trusted
                .and_then(|table| table.get(key))
                .and_then(Value::as_table),
        )?;
    }
    Ok(())
}

fn editor() -> Result<Vec<OsString>> {
    for var in ["VISUAL", "EDITOR"] {
        if let Some(value) = std::env::var_os(var).filter(|value| !value.is_empty()) {
            if Path::new(&value).is_absolute() && Path::new(&value).is_file() {
                return Ok(vec![value]);
            }
            let text = value
                .to_str()
                .with_context(|| format!("{var} must be UTF-8"))?;
            let argv =
                shlex::split(text).with_context(|| format!("{var} has invalid command quoting"))?;
            if !argv.is_empty() {
                return Ok(argv.into_iter().map(OsString::from).collect());
            }
        }
    }
    Ok(vec!["vi".into()])
}

fn edit_config(
    path: &Path,
    original: Option<&str>,
    editor: Vec<OsString>,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<save::Saved>> {
    let (program, args) = editor.split_first().context("no editor is configured")?;
    let dir = tempfile::tempdir().context("could not create the editor workspace")?;
    let edit_path = dir.path().join("vivarium.toml");
    fs::write(&edit_path, original.unwrap_or_default())?;
    loop {
        // This is the foreground program for an interactive edit. It needs the terminal's stdio.
        let status = Command::new(program)
            .args(args)
            .arg(&edit_path)
            .status()
            .with_context(|| format!("could not open editor {}", program.to_string_lossy()))?;
        if !status.success() {
            bail!("editor exited with {status}");
        }
        let edited = fs::read_to_string(&edit_path)
            .context("could not read the edited config")
            .and_then(|text| {
                Config::from_toml(Some(&text), None)?;
                Ok(text)
            });
        match edited {
            Ok(text) => return Ok(Some(save::config(path, original, &text)?)),
            Err(error) => {
                writeln!(output, "{error:#}")?;
                write!(output, "Re-edit the config? [y/N] ")?;
                output.flush()?;
                let mut reply = String::new();
                input.read_line(&mut reply)?;
                if !matches!(reply.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    return Ok(None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prints_effective_fields_with_source_comments() {
        let global =
            "[admission]\nmax_agents = 4\nheadroom = 0.25\n[agents.\"a.b\"]\ncmd = \"custom\"";
        let repo = "[agents.codex]\nmemory_max_mb = 128";
        let rendered = render_effective(Some(global), Some(repo)).unwrap();
        for expected in [
            "max_agents = 4 # global",
            "headroom = 0.25 # global",
            "backfill_limit = 3 # default",
            "cmd = \"custom\" # global",
            "hooks = \"codex-notify\" # default",
            "memory_max_mb = 128 # repo",
        ] {
            assert!(rendered.contains(expected), "{rendered}");
        }
        let parsed = Config::from_toml(Some(&rendered), None).unwrap();
        assert_eq!(parsed.admission.max_agents, 4);
        assert_eq!(parsed.agents["a.b"].cmd, "custom");
    }

    #[test]
    fn effective_config_comments_identify_clamped_values_and_repo_floors() {
        let global = "agents.codex.memory_max_mb = 2000";
        let repo = r#"
            gate.build.match = ["make *"]
            [agents.codex]
            memory_max_mb = 3000
            memory_reserve_mb = 500
        "#;
        let rendered = render_effective(Some(global), Some(repo)).unwrap();
        for expected in [
            "memory_max_mb = 2000 # global",
            "memory_reserve_mb = 500 # repo floor",
            "\"make *\"] # default + repo",
        ] {
            assert!(rendered.contains(expected), "{rendered}");
        }
    }

    #[test]
    fn editor_reopens_invalid_text_and_saves_the_correction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vivarium.toml");
        let original = "[admission]\nmax_agents = 1\n";
        fs::write(&path, original).unwrap();
        let editor = vec![
            "/bin/sh".into(),
            "-c".into(),
            r#"
if /bin/grep -q 'max_agents = 0' "$1"; then
  printf '[admission]\nmax_agents = 2\n' > "$1"
else
  printf '[admission]\nmax_agents = 0\n' > "$1"
fi
"#
            .into(),
            "editor".into(),
        ];
        let mut output = Vec::new();
        let saved =
            edit_config(&path, Some(original), editor, &mut &b"y\n"[..], &mut output).unwrap();
        assert!(matches!(saved, Some(save::Saved::Written { .. })));
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "[admission]\nmax_agents = 2\n"
        );
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Re-edit the config?"));
    }

    #[test]
    fn editor_abort_preserves_original_without_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vivarium.toml");
        let original = "[admission]\nmax_agents = 1\n";
        fs::write(&path, original).unwrap();
        let editor = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf '[admission]\\nmax_agents = 0\\n' > \"$1\"".into(),
            "editor".into(),
        ];
        assert!(edit_config(
            &path,
            Some(original),
            editor,
            &mut &b"n\n"[..],
            &mut Vec::new()
        )
        .unwrap()
        .is_none());
        assert_eq!(fs::read_to_string(path).unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
