//! Asks the read-only check about every command of a file.
//!
//! ```text
//! cargo run -p super-agent --example read_only -- FILE [--home FOLDER] [--shell NAME]
//! ```
//!
//! `FILE` holds one JSON object per line with a `command`. For each of them
//! one JSON line is printed with `command`, `read_only`, and `part`: the
//! text of the first single command that did not pass, or nothing when the
//! line passed or could not be followed as a whole.
//!
//! The check runs with the names of the environment its tests use, with
//! the home folder `/Users/tester` unless `--home` names another, and for
//! zsh unless `--shell` names another shell's program.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super_agent::tools::read_only::{ReadOnly, Shell, check};

/// The names of a usual environment. The check adds the names the session
/// sets for every shell itself.
const ENVIRONMENT: [&str; 11] = [
    "PATH", "HOME", "TERM", "LANG", "USER", "LOGNAME", "SHELL", "PWD", "OLDPWD", "SHLVL", "TMPDIR",
];

const USAGE: &str = "usage: read_only FILE [--home FOLDER] [--shell NAME]";

struct Arguments {
    file: PathBuf,
    home: PathBuf,
    shell: PathBuf,
}

fn arguments() -> Result<Arguments, String> {
    let mut file = None;
    let mut home = PathBuf::from("/Users/tester");
    let mut shell = PathBuf::from("zsh");
    let mut given = std::env::args_os().skip(1);
    while let Some(argument) = given.next() {
        if argument == "--home" {
            home = given.next().ok_or("--home needs a folder")?.into();
        } else if argument == "--shell" {
            shell = given
                .next()
                .ok_or("--shell needs the name of a shell")?
                .into();
        } else if file.is_none() {
            file = Some(PathBuf::from(argument));
        } else {
            return Err(format!("{} is one argument too many", argument.display()));
        }
    }
    let file = file.ok_or("the file with the commands is missing")?;
    Ok(Arguments { file, home, shell })
}

fn run(arguments: &Arguments) -> Result<(), String> {
    let file = &arguments.file;
    let text = std::fs::read_to_string(file)
        .map_err(|error| format!("{} cannot be read: {error}", file.display()))?;
    let names: HashSet<String> = ENVIRONMENT.into_iter().map(str::to_string).collect();
    let shell = Shell::of(Path::new(&arguments.shell));
    let mut output = std::io::stdout().lock();
    for (number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("line {} is not JSON: {error}", number + 1))?;
        let command = record
            .get("command")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("line {} has no command", number + 1))?;
        let answer = check(command, shell, &names, &arguments.home);
        let part = match &answer {
            ReadOnly::Yes => None,
            ReadOnly::No(found) => found.part.as_deref(),
        };
        let answered = serde_json::json!({
            "command": command,
            "read_only": answer.is_read_only(),
            "part": part,
        });
        writeln!(output, "{answered}").map_err(|error| format!("cannot write: {error}"))?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match arguments().and_then(|arguments| run(&arguments)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}
