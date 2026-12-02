//! What a session does with the read-only check of shell commands
//! ([`read_only`]).
//!
//! - **Run together.** [`runs_together`] says whether the command of a
//!   `Bash` call may run at the same time as the other calls of one answer:
//!   it only reads, and none of its commands is `cd`, `pushd`, `popd` or
//!   `chdir`, since the call after one of those must see where the shell
//!   is.
//! - **Refuse.** [`refusal`] is what a session that runs only commands that
//!   read ([`ToolSession::read_only_commands`](crate::ToolSession)) answers
//!   to any other command, before it runs. Its wording is four slots of
//!   prompt text, put together by [`refusal_text`].
//!
//! The check is for the POSIX shells and fish. Under PowerShell, cmd and a
//! shell that is not known no command counts as read-only, so no command
//! runs together with others there, and nothing is refused: such a session
//! stays limited by its instructions.
//!
//! The check is asked with the names of the environment this process has,
//! which is the one every shell starts with, and with the user's home
//! folder. It runs on a thread of its own with 2 MiB of stack, so that a
//! line nested as deeply as the check follows one fits wherever the caller
//! runs.

use crate::placeholder::prompt_todo;
use crate::tools::read_only::{self, NotReadOnly, ReadOnly, Shell};
use crate::tools::shell::ShellKind;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The stack of the thread the check runs on. The deepest line the check
/// follows needs about a quarter of it in a debug build.
const STACK_BYTES: usize = 2 * 1024 * 1024;

/// The most characters of the part that did not pass that a refusal shows.
pub const MAX_PART_CHARS: usize = 80;

/// The slot every refusal starts with.
pub const REFUSED: &str = "Bash.refused.read_only";
/// The slot that names the part that did not pass.
pub const REFUSED_PART: &str = "Bash.refused.read_only.part";
/// The slot for a line of more than one command.
pub const REFUSED_COMPOUND: &str = "Bash.refused.read_only.compound";
/// The slot for a line that could not be followed.
pub const REFUSED_PLAIN: &str = "Bash.refused.read_only.plain";

/// Whether the shell at `shell` is one the check reads the commands of.
fn is_checked(shell: &Path) -> bool {
    matches!(Shell::of(shell).kind, ShellKind::Posix | ShellKind::Fish)
}

/// The names of the variables the environment of this process has, which
/// a shell it starts has too.
fn environment() -> HashSet<String> {
    std::env::vars_os()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect()
}

/// The user's home folder, or an empty path when the system names none.
fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_default()
}

/// The answer of `ask` on a thread with [`STACK_BYTES`] of stack, or
/// nothing when no thread could be started.
fn on_its_own_stack<T: Send>(ask: impl FnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("read-only-check".into())
            .stack_size(STACK_BYTES)
            .spawn_scoped(scope, ask)
            .ok()?
            .join()
            .ok()
    })
}

/// Whether `command` may run at the same time as the other calls of one
/// answer in the shell at `shell`: it is read-only by the check and holds
/// no `cd`, `pushd`, `popd` or `chdir` as a command of the line. When in
/// doubt it may not.
pub fn runs_together(command: &str, shell: &Path) -> bool {
    if !is_checked(shell) {
        return false;
    }
    let shell = Shell::of(shell);
    on_its_own_stack(|| read_only::reads_in_place(command, shell, &environment(), &home()))
        .unwrap_or(false)
}

/// What the check found of `command` for the shell at `shell`, when it is
/// not read-only there. Nothing for a command that only reads, and nothing
/// for a shell the check does not read the commands of.
pub fn not_read_only(command: &str, shell: &Path) -> Option<NotReadOnly> {
    if !is_checked(shell) {
        return None;
    }
    let shell = Shell::of(shell);
    let answer = on_its_own_stack(|| read_only::check(command, shell, &environment(), &home()));
    match answer {
        Some(ReadOnly::Yes) => None,
        Some(ReadOnly::No(found)) => Some(found),
        // The check did not run, so nothing says that the command only
        // reads.
        None => Some(NotReadOnly {
            part: None,
            commands: 0,
        }),
    }
}

/// What a session that runs only commands that read answers to `command`,
/// sent to the tool `tool` for the shell at `shell`: the refusal, when the
/// command is not read-only. Nothing when it may run, which under a shell
/// the check does not read is every command.
pub fn refusal(tool: &str, command: &str, shell: &Path) -> Option<String> {
    not_read_only(command, shell).map(|found| refusal_text(tool, &found))
}

/// The refusal of a command that is not read-only, sent to the tool `tool`.
///
/// It is put together from up to four slots of prompt text, joined by one
/// space: [`REFUSED`] always; [`REFUSED_PART`] when the check named the
/// part that did not pass; [`REFUSED_COMPOUND`] when the line holds more
/// than one command, or [`REFUSED_PLAIN`] when the line could not be
/// followed and so holds none.
///
/// The first text gets the tool's name in place of `{tool}`, where it has
/// that. The second gets the part in place of `{part}`, cut to
/// [`MAX_PART_CHARS`] characters; when it has no place for the part, the
/// part follows the whole refusal on a line of its own, as `part: …`, so
/// that it reaches the model whatever the text says.
pub fn refusal_text(tool: &str, found: &NotReadOnly) -> String {
    let mut texts = vec![prompt_todo(REFUSED).replace("{tool}", tool)];
    let mut unplaced = None;
    if let Some(part) = &found.part {
        let part = cut(part);
        let text = prompt_todo(REFUSED_PART);
        if text.contains("{part}") {
            texts.push(text.replace("{part}", &part));
        } else {
            texts.push(text);
            unplaced = Some(part);
        }
    }
    match found.commands {
        0 => texts.push(prompt_todo(REFUSED_PLAIN)),
        1 => {}
        _ => texts.push(prompt_todo(REFUSED_COMPOUND)),
    }
    let mut refusal = texts.join(" ");
    if let Some(part) = unplaced {
        refusal.push_str(&format!("\npart: {part}"));
    }
    refusal
}

/// `part` as a refusal shows it: its first [`MAX_PART_CHARS`] characters,
/// with `…` after them when it has more.
fn cut(part: &str) -> String {
    if part.chars().count() > MAX_PART_CHARS {
        format!("{}…", part.chars().take(MAX_PART_CHARS).collect::<String>())
    } else {
        part.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(part: Option<&str>, commands: usize) -> NotReadOnly {
        NotReadOnly {
            part: part.map(str::to_string),
            commands,
        }
    }

    const ZSH: &str = "/bin/zsh";

    #[test]
    fn a_command_that_only_reads_runs_together_with_others() {
        for command in [
            "ls -la",
            "cat a.txt | head -3",
            "git log --oneline -5",
            "test -f a.txt && wc -l a.txt",
            "for f in a b; do ls; done",
        ] {
            assert!(runs_together(command, Path::new(ZSH)), "{command}");
        }
        for command in [
            "rm a.txt",
            "ls > out.txt",
            "echo $HOME",
            "cargo build",
            "ls &",
            "",
        ] {
            assert!(!runs_together(command, Path::new(ZSH)), "{command}");
        }
    }

    #[test]
    fn a_command_that_changes_the_folder_runs_alone() {
        // Each of them is read-only by the check.
        for command in [
            "cd sub",
            "cd sub && ls",
            "ls; cd sub",
            "builtin cd sub",
            "command cd sub",
            "if cd sub; then ls; fi",
            "2>/dev/null cd sub",
        ] {
            assert_eq!(not_read_only(command, Path::new(ZSH)), None, "{command}");
            assert!(!runs_together(command, Path::new(ZSH)), "{command}");
        }
        // A word that is no command of the line does not count.
        for command in ["ls cd", "grep -n cd a.txt", "echo pushd popd chdir"] {
            assert!(runs_together(command, Path::new(ZSH)), "{command}");
        }
    }

    #[test]
    fn under_a_shell_the_check_does_not_read_nothing_runs_together_and_nothing_is_refused() {
        for shell in [
            "pwsh.exe",
            "powershell.exe",
            "cmd.exe",
            "nu",
            "/opt/bin/xonsh",
        ] {
            assert!(!runs_together("ls", Path::new(shell)), "{shell}");
            assert_eq!(not_read_only("rm a.txt", Path::new(shell)), None, "{shell}");
            assert_eq!(
                refusal("Bash", "rm a.txt", Path::new(shell)),
                None,
                "{shell}"
            );
        }
        for shell in [
            "bash",
            "/bin/sh",
            "zsh",
            "dash",
            "/usr/bin/fish",
            "bash.exe",
        ] {
            assert!(runs_together("ls", Path::new(shell)), "{shell}");
            assert!(
                refusal("Bash", "rm a.txt", Path::new(shell)).is_some(),
                "{shell}"
            );
            assert_eq!(refusal("Bash", "ls", Path::new(shell)), None, "{shell}");
        }
    }

    #[test]
    fn fish_and_a_shell_without_double_brackets_keep_their_own_rules() {
        // Inside single quotes fish takes the backslash as an escape.
        let escaped = r"echo 'a\'b'";
        assert!(!runs_together(escaped, Path::new("fish")));
        assert!(runs_together("echo 'a b'", Path::new("fish")));
        // Where `[[` is no keyword the shell runs what stands inside.
        let test = "[[ -f a.txt ]]";
        assert!(runs_together(test, Path::new("bash")));
        assert!(!runs_together(test, Path::new("dash")));
        assert_eq!(
            not_read_only(test, Path::new("dash")),
            Some(found(Some(test), 1))
        );
    }

    #[test]
    fn the_check_names_the_part_and_counts_the_commands() {
        assert_eq!(
            not_read_only("rm a.txt", Path::new(ZSH)),
            Some(found(Some("rm a.txt"), 1))
        );
        assert_eq!(
            not_read_only("ls && touch b.txt; id", Path::new(ZSH)),
            Some(found(Some("touch b.txt"), 3))
        );
        // A line the check cannot follow has no part and no command.
        assert_eq!(
            not_read_only("case x in x) ls;; esac", Path::new(ZSH)),
            Some(found(None, 0))
        );
    }

    /// The text of the first slot for the tool `tool`.
    fn opening(tool: &str) -> String {
        prompt_todo(REFUSED).replace("{tool}", tool)
    }

    /// The text of the second slot with `part`, and the line that carries
    /// the part when the text has no place for it.
    fn naming(part: &str) -> (String, String) {
        let text = prompt_todo(REFUSED_PART);
        if text.contains("{part}") {
            (text.replace("{part}", part), String::new())
        } else {
            (text, format!("\npart: {part}"))
        }
    }

    #[test]
    fn a_refusal_is_put_together_from_the_slots_that_apply() {
        let (part, line) = naming("rm a.txt");
        // One command that did not pass: the opening and the part.
        assert_eq!(
            refusal_text("Bash", &found(Some("rm a.txt"), 1)),
            format!("{} {part}{line}", opening("Bash"))
        );
        // More than one command: the text on a line of several too.
        assert_eq!(
            refusal_text("Bash", &found(Some("rm a.txt"), 3)),
            format!(
                "{} {part} {}{line}",
                opening("Bash"),
                prompt_todo(REFUSED_COMPOUND)
            )
        );
        // A line that was followed and did not pass as a whole names no
        // part.
        assert_eq!(
            refusal_text("Bash", &found(None, 2)),
            format!("{} {}", opening("Bash"), prompt_todo(REFUSED_COMPOUND))
        );
        assert_eq!(refusal_text("Monitor", &found(None, 1)), opening("Monitor"));
        // A line that could not be followed: the text on a plain command.
        assert_eq!(
            refusal_text("Monitor", &found(None, 0)),
            format!("{} {}", opening("Monitor"), prompt_todo(REFUSED_PLAIN))
        );
    }

    #[test]
    fn a_refusal_carries_the_part_whatever_the_text_says() {
        for commands in [1, 2] {
            let refused = refusal_text("Bash", &found(Some("rm -rf zzqq-folder"), commands));
            assert!(refused.contains("rm -rf zzqq-folder"), "{refused}");
        }
        // What the part holds is not read again.
        let refused = refusal_text("Bash", &found(Some("echo {part} {tool}"), 1));
        assert!(refused.contains("echo {part} {tool}"), "{refused}");
    }

    #[test]
    fn a_refusal_of_a_real_command_is_the_text_for_what_the_check_found() {
        let shell = Path::new(ZSH);
        for (tool, command) in [
            ("Bash", "rm a.txt"),
            ("Monitor", "ls && touch b.txt; id"),
            ("Bash", "case x in x) ls;; esac"),
        ] {
            let found = not_read_only(command, shell).expect("the command is not read-only");
            assert_eq!(
                refusal(tool, command, shell),
                Some(refusal_text(tool, &found)),
                "{command}"
            );
        }
        assert_eq!(refusal("Bash", "ls -la", shell), None);
    }

    #[test]
    fn a_long_part_is_cut_to_eighty_characters() {
        let fits = "a".repeat(MAX_PART_CHARS);
        assert_eq!(cut(&fits), fits);
        let long = format!("{fits}b");
        assert_eq!(cut(&long), format!("{fits}…"));
        // Characters are counted, not bytes.
        let wide = "ä".repeat(MAX_PART_CHARS + 5);
        assert_eq!(cut(&wide), format!("{}…", "ä".repeat(MAX_PART_CHARS)));
        let refused = refusal_text("Bash", &found(Some(&long), 1));
        assert!(refused.contains(&format!("{fits}…")));
        assert!(!refused.contains(&long));
    }

    #[test]
    fn the_check_runs_from_a_thread_with_a_small_stack() {
        // The deepest line the check follows, asked from a thread whose own
        // stack would not hold the walk.
        let nested = format!("{}id{}", "echo \"ab$(".repeat(8), " 2>&1)\"".repeat(8));
        let line = format!(
            "{}{nested}{}",
            "if true; then ".repeat(32),
            "; fi".repeat(32)
        );
        let together = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || runs_together(&line, Path::new(ZSH)))
            .expect("a thread starts")
            .join()
            .expect("the check ends without using up the stack");
        assert!(together);
    }
}
