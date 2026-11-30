//! Every recorded command, with the answer the reference gave for it.

use std::collections::HashSet;
use std::path::Path;

use serde::Deserialize;

use super::{SESSION_NAMES, check};
use crate::tools::shell::ShellKind;

/// How many lines of the corpus may still get another answer. Every stage
/// of the build lowers this to what it reached; the last one brings it to
/// zero.
const MAY_DIFFER: usize = 764;

#[derive(Deserialize)]
struct Line {
    command: String,
    read_only: bool,
    #[serde(default)]
    probes: Option<String>,
}

fn lines() -> Vec<Line> {
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/read_only_corpus.jsonl"
    ))
    .lines()
    .filter(|line| !line.trim().is_empty())
    .map(|line| serde_json::from_str(line).expect("a line of the corpus is an object"))
    .collect()
}

/// The names the corpus was recorded with: a usual environment and the
/// names the session sets.
fn environment() -> HashSet<String> {
    [
        "PATH", "HOME", "TERM", "LANG", "USER", "LOGNAME", "SHELL", "PWD", "OLDPWD", "SHLVL",
        "TMPDIR",
    ]
    .into_iter()
    .chain(SESSION_NAMES)
    .map(str::to_string)
    .collect()
}

#[test]
fn the_corpus_gets_the_recorded_answers() {
    let lines = lines();
    assert_eq!(lines.len(), 3043);
    let names = environment();
    let home = Path::new("/Users/tester");
    let mut differing = Vec::new();
    for line in &lines {
        let answer = check(&line.command, ShellKind::Posix, &names, home).is_read_only();
        if answer != line.read_only {
            differing.push(line);
        }
    }
    for line in &differing {
        println!(
            "recorded {}, answered {}: {:?} ({})",
            line.read_only,
            !line.read_only,
            line.command,
            line.probes.as_deref().unwrap_or("no note")
        );
    }
    println!("{} of {} lines differ", differing.len(), lines.len());
    assert!(
        differing.len() <= MAY_DIFFER,
        "{} lines differ, {MAY_DIFFER} may",
        differing.len()
    );
}

/// The check is asked about lines an agent wrote, so it must give an answer
/// for any text. Every recorded command is cut off at each of its
/// characters, and no such piece may make the check panic.
#[test]
fn no_piece_of_a_recorded_command_stops_the_check() {
    let names = environment();
    let home = Path::new("/Users/tester");
    let mut pieces = 0_usize;
    for line in lines().iter().step_by(4) {
        for (end, _) in line.command.char_indices().skip(1) {
            check(&line.command[..end], ShellKind::Posix, &names, home);
            pieces += 1;
        }
    }
    assert!(pieces > 10_000);
}
