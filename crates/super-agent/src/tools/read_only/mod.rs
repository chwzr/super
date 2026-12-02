//! Whether a shell command only reads.
//!
//! [`check`] answers one question about a command line before it runs. It
//! says yes only when it is sure: the line is parsed with a full shell
//! grammar, a walk over the tree collects every single command and refuses
//! every shape it cannot follow, and then each command must be on a list:
//! commands where any argument is fine, commands in an exact form, and
//! commands with a list of options that only read. One command that does not
//! pass makes the whole line not read-only.
//!
//! The check has no side effects and reads nothing from disk. Its work on
//! one line is bounded: a line of more than 10,000 characters is not
//! read-only, the parser is stopped when it goes astray, the walk counts
//! its steps and gives up when they are used up, and the tree and the
//! nesting it follows have a depth.

use std::collections::HashSet;
use std::path::Path;

use crate::tools::shell::{self, ShellKind};

/// A pattern that is compiled once, where it is first used.
macro_rules! regex {
    ($pattern:expr) => {{
        static PATTERN: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new($pattern).expect("the pattern is valid"));
        &*PATTERN
    }};
}

mod brackets;
mod branches;
mod builder;
mod command;
mod declaration;
mod entry;
mod loops;
mod names;
mod options;
mod raw;
mod record;
mod redirect;
mod rules;
mod scan;
mod shapes;
mod statements;
mod tables;
mod tree;
mod value;
mod variables;
mod view;
mod walk;
mod words;
mod writes;

#[cfg(test)]
mod corpus;

use record::Analysis;
use scan::LineScan;

/// The longest line the check reads, counted the way the reference counts
/// it, in UTF-16 code units. A longer line is not read-only.
pub(crate) const MAX_LENGTH: usize = 10_000;

/// Names the session sets for every shell it starts. An assignment to one of
/// them is not read-only, whatever the environment holds.
pub const SESSION_NAMES: [&str; 11] = [
    "SHELL",
    "GIT_EDITOR",
    "AI_AGENT",
    "TRACEPARENT",
    "TMUX",
    "TMPDIR",
    "TMPPREFIX",
    "TEMP",
    "TMP",
    "BUN_OPTIONS",
    "GIT_CONFIG_PARAMETERS",
];

/// The shell that would run a line, as far as the check has to know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shell {
    /// The family of the shell. The check is for the POSIX shells and fish;
    /// no line counts as read-only for another family.
    pub kind: ShellKind,
    /// `[[` is a keyword of the shell, as in bash, zsh and ksh. A shell
    /// without it takes `[[` as the name of a command and runs what stands
    /// between the brackets, so a line with such a test is not read-only
    /// there.
    pub double_brackets: bool,
}

impl Shell {
    /// The shell at `program`, judged by its file name. A shell that is not
    /// known counts as one without `[[`.
    pub fn of(program: &Path) -> Self {
        Self {
            kind: shell::kind(program),
            double_brackets: shell::has_double_brackets(program),
        }
    }
}

/// The answer of the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOnly {
    /// Every command of the line only reads.
    Yes,
    /// The line may do more than read, or the check could not follow it.
    No(NotReadOnly),
}

impl ReadOnly {
    /// Whether the answer is yes.
    pub fn is_read_only(&self) -> bool {
        matches!(self, Self::Yes)
    }

    fn no(part: Option<String>, commands: usize) -> Self {
        Self::No(NotReadOnly { part, commands })
    }
}

/// What the check knows about a line that is not read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotReadOnly {
    /// The text of the first single command that did not pass. Nothing when
    /// the line as a whole did not pass or could not be followed.
    pub part: Option<String>,
    /// How many single commands the walk collected. Zero when the line
    /// could not be followed.
    pub commands: usize,
}

/// The length of `text` in UTF-16 code units.
pub(crate) fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Whether `command` only reads.
///
/// `shell` is the shell that would run the line: the check is for the POSIX
/// shells and fish, and no line counts as read-only for another shell.
/// `environment` holds the names of the variables the shell's environment
/// already has; an assignment to one of them, or to one of
/// [`SESSION_NAMES`], is not read-only. `home` is the user's home folder,
/// which the walk puts in for a `$HOME` the scan of the line cannot see.
pub fn check(command: &str, shell: Shell, environment: &HashSet<String>, home: &Path) -> ReadOnly {
    examine(command, shell, environment, home).0
}

/// Whether `command` only reads and leaves the shell in its folder: it is
/// read-only by [`check`], and none of its single commands is `cd`,
/// `pushd`, `popd` or `chdir`, wherever in the line it stands. Such a
/// command may run at the same time as others; after one that changes the
/// folder the next command must see where the shell is.
pub fn reads_in_place(
    command: &str,
    shell: Shell,
    environment: &HashSet<String>,
    home: &Path,
) -> bool {
    let (answer, changes_folder) = examine(command, shell, environment, home);
    answer.is_read_only() && !changes_folder
}

/// The answer of the check, and whether one of the commands the walk
/// collected changes the shell's folder.
fn examine(
    command: &str,
    shell: Shell,
    environment: &HashSet<String>,
    home: &Path,
) -> (ReadOnly, bool) {
    let not_followed = (ReadOnly::no(None, 0), false);
    if !matches!(shell.kind, ShellKind::Posix | ShellKind::Fish) {
        return not_followed;
    }
    if length(command) > MAX_LENGTH {
        return not_followed;
    }
    // A line the parser gives no tree for counts as followed, with no
    // command in it, and so does not pass.
    let Some(parsed) = tree::parse(command) else {
        return not_followed;
    };
    let root = parsed.root_node();
    if shell.kind == ShellKind::Fish && fish_reads_it_differently(root, command) {
        return not_followed;
    }
    let Ok(analysis) = walk::walk(root, command, &home.to_string_lossy()) else {
        return not_followed;
    };
    let changes_folder = analysis.commands.iter().any(command::changes_folder);
    (
        decide(root, command, shell, environment, &analysis),
        changes_folder,
    )
}

/// The decision over what the walk collected of a line it could follow.
fn decide(
    root: tree_sitter::Node<'_>,
    command: &str,
    shell: Shell,
    environment: &HashSet<String>,
    analysis: &Analysis,
) -> ReadOnly {
    let collected = analysis.commands.len();
    if !shell.double_brackets
        && let Some(test) = double_bracket_test(root)
    {
        return ReadOnly::no(Some(tree::text(test, command).to_string()), collected);
    }
    if holds_group(root) || holds_background(root) {
        return ReadOnly::no(None, collected);
    }
    let scanned = scan::line(command);
    if !line_passes(analysis, scanned, environment) {
        return ReadOnly::no(None, collected);
    }
    if analysis.commands.is_empty() {
        return ReadOnly::no(None, 0);
    }
    match analysis
        .commands
        .iter()
        .find(|single| !command::passes(single, scanned))
    {
        Some(failed) => ReadOnly::no(Some(failed.text.clone()), collected),
        None => ReadOnly::Yes,
    }
}

/// The first test in double brackets of the line, wherever it stands.
fn double_bracket_test(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let parts = tree::children(node);
    if node.kind() == "test_command" && parts.first().is_some_and(|open| open.kind() == "[[") {
        return Some(node);
    }
    parts.into_iter().find_map(double_bracket_test)
}

/// Whether fish reads the line in another way than the tree shows it.
///
/// Inside single quotes fish takes a backslash in front of `'` or of a
/// backslash as an escape, so its quote may end somewhere else. And fish
/// knows no backticks, and reads `$(…)` inside double quotes only from its
/// version 3.4 on: where it reads no nested command, the quotes inside one
/// pair with the quotes around it. Either way what the tree shows as text
/// may be a command to fish. And to an older fish a word that begins with
/// `^` is no word: it sends the errors of the command into the file named
/// behind it, as `2>` does.
fn fish_reads_it_differently(root: tree_sitter::Node<'_>, source: &str) -> bool {
    tree::any_node(root, &|node| match node.kind() {
        "raw_string" => {
            let text = tree::text(node, source);
            let inside = text.strip_prefix('\'').unwrap_or(text);
            inside.contains("\\\\") || inside.contains("\\'")
        }
        "command_substitution" => true,
        "word" => {
            tree::text(node, source).starts_with('^') && begins_a_word(node.start_byte(), source)
        }
        _ => false,
    })
}

/// Whether a word begins at the byte `at` of `source`: nothing is glued in
/// front of it.
fn begins_a_word(at: usize, source: &str) -> bool {
    at.checked_sub(1)
        .and_then(|before| source.as_bytes().get(before))
        .is_none_or(|before| {
            matches!(
                before,
                b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')'
            )
        })
}

/// A group in parentheses or in braces anywhere in the line.
fn holds_group(root: tree_sitter::Node<'_>) -> bool {
    tree::any_node(root, &|node| {
        matches!(node.kind(), "subshell" | "compound_statement")
    })
}

/// A `&` that sends a statement to the background: a `&` directly under the
/// line, a list, a pipeline or a statement with redirects, looked for
/// through nodes of those four types only.
fn holds_background(node: tree_sitter::Node<'_>) -> bool {
    if !matches!(
        node.kind(),
        "program" | "list" | "pipeline" | "redirected_statement"
    ) {
        return false;
    }
    tree::children(node)
        .into_iter()
        .any(|child| child.kind() == "&" || holds_background(child))
}

/// The checks on the line as a whole, after the walk: the names the line
/// assigns on their own, a `$name` anywhere in it, and the flags of the
/// walk.
fn line_passes(analysis: &Analysis, scanned: LineScan, environment: &HashSet<String>) -> bool {
    if analysis.for_word_may_reach_network {
        return false;
    }
    let refused_name = |name: &String| {
        matches!(name.as_str(), "PWD" | "OLDPWD")
            || (!command::SETTING_NAMES.contains(&name.as_str())
                && (environment.contains(name) || SESSION_NAMES.contains(&name.as_str())))
    };
    if analysis.bare_assignment_names.iter().any(refused_name) {
        return false;
    }
    if scanned == LineScan::Variable {
        return false;
    }
    !(analysis.uses_assigned_value || analysis.later_loop_passes_differ)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment() -> HashSet<String> {
        ["PATH", "HOME", "QZX_SET"]
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    /// A shell of the kind the corpus was recorded with.
    const ZSH: Shell = Shell {
        kind: ShellKind::Posix,
        double_brackets: true,
    };

    fn answer_in(line: &str, shell: &str) -> ReadOnly {
        check(
            line,
            Shell::of(Path::new(shell)),
            &environment(),
            Path::new("/Users/tester"),
        )
    }

    fn answer(line: &str) -> ReadOnly {
        check(line, ZSH, &environment(), Path::new("/Users/tester"))
    }

    fn read_only(line: &str) -> bool {
        answer(line).is_read_only()
    }

    fn analysis(names: &[&str]) -> Analysis {
        Analysis {
            bare_assignment_names: names.iter().map(|name| name.to_string()).collect(),
            ..Analysis::default()
        }
    }

    #[test]
    fn a_line_that_changes_the_folder_reads_but_not_in_place() {
        let in_place =
            |line: &str| reads_in_place(line, ZSH, &environment(), Path::new("/Users/tester"));
        assert!(in_place("ls -la"));
        assert!(in_place("cat a.txt | head -3 && git status"));
        for line in [
            "cd sub",
            "cd sub && ls",
            "ls; cd ..",
            "builtin cd sub",
            "command cd sub",
            "noglob cd sub",
            "2>/dev/null cd sub",
            "for f in a b; do cd sub; done",
            "if cd sub; then ls; fi",
            "echo \"xy$(cd sub; ls)\"",
        ] {
            assert!(read_only(line), "{line}");
            assert!(!in_place(line), "{line}");
        }
        // A word that is no command of the line does not count.
        assert!(in_place("ls cd"));
        assert!(in_place("echo pushd popd chdir cd"));
        // A line that is not read-only is not read in place either.
        for line in ["rm a.txt", "pushd sub", "popd", "chdir sub", "echo $HOME"] {
            assert!(!read_only(line), "{line}");
            assert!(!in_place(line), "{line}");
        }
        // And no line is, for a shell of another family.
        assert!(!reads_in_place(
            "ls",
            Shell::of(Path::new("pwsh")),
            &environment(),
            Path::new("/Users/tester"),
        ));
    }

    #[test]
    fn a_line_of_reading_commands_is_read_only() {
        assert!(read_only("cat a.txt && wc -l b.txt"));
        assert!(read_only("ls -la | head -3; id"));
        assert!(!read_only("rm a.txt"));
        assert!(!read_only("ls && rm a.txt"));
    }

    #[test]
    fn the_first_command_that_does_not_pass_is_named() {
        assert_eq!(
            answer("ls -la && rm -rf a.txt | cat; touch b"),
            ReadOnly::No(NotReadOnly {
                part: Some("rm -rf a.txt".to_string()),
                commands: 4,
            })
        );
    }

    #[test]
    fn a_line_that_cannot_be_followed_names_no_part() {
        assert_eq!(
            answer("ls 'a"),
            ReadOnly::No(NotReadOnly {
                part: None,
                commands: 0,
            })
        );
        assert_eq!(
            answer(""),
            ReadOnly::No(NotReadOnly {
                part: None,
                commands: 0,
            })
        );
    }

    #[test]
    fn a_line_that_is_too_long_is_not_read_only() {
        let fits = format!("echo {}", "a".repeat(MAX_LENGTH - 5));
        let long = format!("echo {}", "a".repeat(MAX_LENGTH - 4));
        assert!(read_only(&fits));
        assert!(!read_only(&long));
    }

    #[test]
    fn a_line_nested_without_end_is_not_read_only_and_does_not_use_up_the_stack() {
        let lines = [
            vec!["id"; 2500].join("&&"),
            format!("{}id", "! ".repeat(4000)),
            format!("{}id{}", "( ".repeat(2400), " )".repeat(2400)),
            format!("echo {}id{}", "\"$(".repeat(2400), ")\"".repeat(2400)),
            format!("echo {}1{}", "$((".repeat(1600), "))".repeat(1600)),
            "{ ".repeat(4000),
        ];
        let checked = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || {
                lines
                    .iter()
                    .map(|line| read_only(line))
                    .collect::<Vec<bool>>()
            })
            .expect("a thread starts")
            .join()
            .expect("the check ends without using up the stack");
        assert_eq!(checked, [false; 6]);
        // A long line that is not nested is followed: a chain below the
        // limit, and a pipeline, whose commands all hang on one node.
        assert!(read_only(&vec!["id"; 200].join(" && ")));
        assert!(read_only(&vec!["id"; 2500].join("|")));
    }

    #[test]
    fn nested_commands_are_followed_eight_deep_and_no_deeper() {
        let nested = |depth: usize| {
            format!(
                "{}id{}",
                "echo \"ab$(".repeat(depth),
                " 2>&1)\"".repeat(depth)
            )
        };
        let lines = [nested(1), nested(8), nested(9), nested(60)];
        let checked = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || {
                lines
                    .iter()
                    .map(|line| read_only(line))
                    .collect::<Vec<bool>>()
            })
            .expect("a thread starts")
            .join()
            .expect("the check ends without using up the stack");
        assert_eq!(checked, [true, true, false, false]);
    }

    #[test]
    fn loops_and_branches_are_followed_to_their_limits_and_no_deeper() {
        let ifs = |depth: usize, inner: &str| {
            format!(
                "{}{inner}{}",
                "if true; then ".repeat(depth),
                "; fi".repeat(depth)
            )
        };
        let loops = |depth: usize, inner: &str| {
            let mut line = String::new();
            for index in 0..depth {
                line.push_str(&format!("for v{index} in 1; do "));
            }
            line.push_str(inner);
            line.push_str(&"; done".repeat(depth));
            line
        };
        let nested = format!("{}id{}", "echo \"ab$(".repeat(8), " 2>&1)\"".repeat(8));
        let lines = [
            // The deepest lines the walk follows.
            ifs(32, &nested),
            loops(5, &ifs(27, &nested)),
            // One level more of each.
            ifs(33, "ls"),
            loops(6, "ls"),
            // And without end.
            ifs(1500, "ls"),
            loops(600, "ls"),
            format!(
                "{}ls{}",
                "while true; do ".repeat(1200),
                "; done".repeat(1200)
            ),
            format!("[[ {} -f a ]]", "! ".repeat(4000)),
            format!("[[ {} -f a {} ]]", "( ".repeat(2400), " )".repeat(2400)),
        ];
        let checked = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || {
                lines
                    .iter()
                    .map(|line| read_only(line))
                    .collect::<Vec<bool>>()
            })
            .expect("a thread starts")
            .join()
            .expect("the check ends without using up the stack");
        assert_eq!(
            checked,
            [true, true, false, false, false, false, false, false, false]
        );
    }

    #[test]
    fn the_home_folder_stands_for_a_variable_the_scan_of_the_line_cannot_see() {
        assert!(read_only("echo \"xy`echo $HOME`\""));
        assert!(!read_only("echo \"xy$(echo $HOME)\""));
        let spaced = check(
            "echo \"xy`echo $HOME`\"",
            ZSH,
            &environment(),
            Path::new("/Users/a b"),
        );
        assert_eq!(
            spaced,
            ReadOnly::No(NotReadOnly {
                part: None,
                commands: 0,
            })
        );
    }

    #[test]
    fn a_nested_command_is_judged_like_any_other() {
        assert!(read_only("echo \"ab$(ls | wc -l)\""));
        assert_eq!(
            answer("echo \"ab$(ls; rm a.txt)\""),
            ReadOnly::No(NotReadOnly {
                part: Some("rm a.txt".to_string()),
                commands: 3,
            })
        );
    }

    #[test]
    fn here_documents_and_here_strings_pass_when_nothing_in_them_is_expanded() {
        assert!(read_only("cat <<'EOF'\nhello\nEOF"));
        assert!(!read_only("cat <<EOF\nhello\nEOF"));
        assert!(read_only("wc -l <<< hello"));
        assert!(!read_only("wc -l <<< \"$(pwd)\""));
    }

    #[test]
    fn arithmetic_on_numbers_passes() {
        assert!(read_only("echo $((1+2))"));
        assert!(!read_only("echo $((x+1))"));
    }

    #[test]
    fn only_the_posix_shells_and_fish_are_checked() {
        for shell in ["/bin/bash", "/bin/zsh", "/bin/sh", "/bin/dash", "fish"] {
            assert!(answer_in("ls", shell).is_read_only(), "{shell}");
        }
        for shell in ["pwsh", "powershell.exe", "cmd.exe", "nu", ""] {
            assert!(!answer_in("ls", shell).is_read_only(), "{shell}");
        }
    }

    #[test]
    fn the_shell_is_judged_by_the_name_of_its_program() {
        assert_eq!(Shell::of(Path::new("/opt/homebrew/bin/bash")), ZSH);
        assert_eq!(
            Shell::of(Path::new("/bin/dash")),
            Shell {
                kind: ShellKind::Posix,
                double_brackets: false,
            }
        );
        assert_eq!(
            Shell::of(Path::new("/usr/bin/fish")),
            Shell {
                kind: ShellKind::Fish,
                double_brackets: false,
            }
        );
    }

    #[test]
    fn a_test_in_double_brackets_is_not_read_only_in_a_shell_without_them() {
        // dash runs `ls` here, and writes the file `b` in the second line.
        for line in [
            "[[ -f a.txt || ls ]]",
            "[[ a > b ]]",
            "ls && [[ -f a.txt ]]",
            "if [[ -f a.txt ]]; then ls; fi",
            "echo \"ab$([[ -f a.txt ]] && ls)\"",
        ] {
            for shell in ["bash", "zsh", "ksh", "mksh"] {
                assert!(answer_in(line, shell).is_read_only(), "{line} in {shell}");
            }
            for shell in ["sh", "dash", "ash", "yash", "fish"] {
                assert!(!answer_in(line, shell).is_read_only(), "{line} in {shell}");
            }
        }
        // The test is named as the part that did not pass.
        assert_eq!(
            answer_in("ls && [[ -f a.txt ]]", "dash"),
            ReadOnly::No(NotReadOnly {
                part: Some("[[ -f a.txt ]]".to_string()),
                commands: 2,
            })
        );
        // Single brackets are a command in every shell.
        for shell in ["dash", "fish"] {
            assert!(answer_in("[ -f a.txt ] && ls", shell).is_read_only());
        }
    }

    #[test]
    fn fish_reads_a_backslash_in_single_quotes_as_an_escape() {
        // To fish the first quote ends at the third `'`, and `id` is a
        // command of the line.
        let hidden = r"echo 'a\' '; id; echo \'";
        assert!(answer_in(hidden, "bash").is_read_only());
        assert_eq!(
            answer_in(hidden, "fish"),
            ReadOnly::No(NotReadOnly {
                part: None,
                commands: 0,
            })
        );
        assert!(answer_in(r"echo 'a\\b'", "bash").is_read_only());
        assert!(!answer_in(r"echo 'a\\b'", "fish").is_read_only());
        assert!(!answer_in(r"cat 'a.txt' | grep -c 'x\\'", "fish").is_read_only());
        // A backslash in front of another character is the same text in
        // both, and so is one outside single quotes.
        assert!(answer_in(r"echo 'a\nb'", "fish").is_read_only());
        assert!(answer_in("echo \"a\\\\b\" 'c'", "fish").is_read_only());
    }

    #[test]
    fn fish_reads_no_nested_command_where_the_posix_shells_do() {
        // To fish a backtick is a character like any other: its first
        // quote ends in front of `x`, and `id` is a command of the line.
        // A fish before 3.4 reads the second line the same way.
        for hidden in [
            "echo \"ab`echo \"x ; id ; y\"`\"",
            "echo \"ab$(echo \"x ; id ; y\")\"",
        ] {
            assert!(answer_in(hidden, "zsh").is_read_only(), "{hidden}");
            assert_eq!(
                answer_in(hidden, "fish"),
                ReadOnly::No(NotReadOnly {
                    part: None,
                    commands: 0,
                }),
                "{hidden}"
            );
        }
        assert!(!answer_in("echo \"ab$(ls)\"", "fish").is_read_only());
        assert!(answer_in("echo 'ab$(ls)' \"cd\"", "fish").is_read_only());
    }

    #[test]
    fn an_older_fish_reads_a_word_that_begins_with_a_caret_as_a_redirect() {
        // An older fish writes what `grep` reports as errors into a file
        // named `b`, and what `echo` does into `out.txt`.
        for line in [
            "grep ^b a.txt",
            "echo a ^out.txt",
            "echo a ^^out.txt",
            "ls | grep ^\"b\"",
            "[ a = ^b ]",
        ] {
            assert!(answer_in(line, "zsh").is_read_only(), "{line}");
            assert_eq!(
                answer_in(line, "fish"),
                ReadOnly::No(NotReadOnly {
                    part: None,
                    commands: 0,
                }),
                "{line}"
            );
        }
        // A caret inside a word or inside quotes is a character like any
        // other.
        for line in [
            "grep '^b' a.txt",
            "grep \"^b\" a.txt",
            "echo a^b",
            "ls | grep -v a^",
        ] {
            assert!(answer_in(line, "fish").is_read_only(), "{line}");
        }
    }

    #[test]
    fn a_word_begins_where_nothing_is_glued_in_front_of_it() {
        let line = "^a b^c ;^d 'e'^f";
        let begins: Vec<bool> = line
            .match_indices('^')
            .map(|(at, _)| begins_a_word(at, line))
            .collect();
        assert_eq!(begins, [true, false, true, false]);
    }

    #[test]
    fn git_in_another_folder_is_read_only() {
        assert!(read_only("git -C sub status"));
        assert!(read_only("false && git -C . log --oneline -3"));
        assert!(read_only("cd sub && git log --oneline -3"));
        assert_eq!(
            answer("git --no-pager log"),
            ReadOnly::No(NotReadOnly {
                part: Some("git --no-pager log".to_string()),
                commands: 1,
            })
        );
        // The folder is a word like any other: a pattern and another
        // user's home folder do not pass.
        assert!(!read_only("git -C * status"));
        assert!(!read_only("git -C ~qzx status"));
        assert!(!read_only("git -C \"ab$(pwd)\" status"));
    }

    #[test]
    fn a_line_the_grammar_may_have_read_differently_is_not_read_only() {
        assert!(read_only("[ -f a.txt ] && echo \"ab$(ls)\" # all"));
        // The shell looks for a command named `[x`, or `[[x`, and reads
        // the rest as its line: it runs `id`.
        assert!(!read_only("[x -f a.txt ]"));
        assert!(!read_only("[[x =~ |id ]]"));
        // A comment may hide where a nested command ends.
        assert!(!read_only("echo \"ab$(ls # all\n)\""));
        // To the shell this is no comment: it runs `id`.
        assert!(!read_only("[ a = a ]# ; id"));
        assert!(read_only("[ a = a ] # ; id"));
        // White space a shell takes as part of a word.
        assert!(!read_only("ls\u{a0}-la"));
        assert!(!read_only("echo {'a',b}"));
    }

    #[test]
    fn a_line_whose_loops_cannot_be_walked_ahead_is_followed_and_not_read_only() {
        let mut line = String::new();
        for index in 0..6 {
            line.push_str(&format!("for v{index} in 1; do "));
        }
        line.push_str("ls");
        line.push_str(&"; done".repeat(6));
        assert_eq!(
            answer(&line),
            ReadOnly::No(NotReadOnly {
                part: None,
                commands: 1,
            })
        );
    }

    #[test]
    fn a_long_line_that_is_walked_once_is_followed_to_its_end() {
        let lines = [
            "ls;".repeat(3_333),
            vec!["ls"; 3_333].join("|"),
            format!("echo {}", "a ".repeat(4_990)),
            "for f in 1;do ls;done;".repeat(454),
            format!("{}ls", "TZ=b ".repeat(1_990)),
        ];
        for line in lines {
            assert!(read_only(&line), "{}", &line[..40]);
            assert!(walk::testing::steps(&line) < walk::MAX_STEPS);
        }
    }

    #[test]
    fn a_line_whose_work_multiplies_is_not_read_only() {
        // Each loop is walked ahead before it is walked, so the body of
        // five loops inside one another is walked thirty-two times.
        let mut loops = String::new();
        for index in 0..5 {
            loops.push_str(&format!("for v{index} in 1;do "));
        }
        loops.push_str(&"ls;".repeat(3_200));
        loops.push_str("ls");
        loops.push_str(&";done".repeat(5));
        assert!(!read_only(&loops));
        // Every list with `||` copies the variables the line has set.
        let assignments: String = (0..700).map(|index| format!("a{index}=1;")).collect();
        let lists = format!("{assignments}{}ls", "ls||ls;".repeat(700));
        assert_eq!(
            answer(&lists),
            ReadOnly::No(NotReadOnly {
                part: None,
                commands: 0,
            })
        );
        // A value the line makes longer and longer is copied for every
        // stage of every pipeline.
        let grown = format!(
            "x={};x+=\"$x\";x+=\"$x\";x+=\"$x\";{}ls",
            "a".repeat(4_000),
            "ls|ls;".repeat(900)
        );
        assert!(!read_only(&grown));
        // The walk stops when the steps are used up, not at the end of
        // the line.
        for line in [&loops, &lists, &grown] {
            assert!(line.len() <= MAX_LENGTH);
            let steps = walk::testing::steps(line);
            assert!(
                (walk::MAX_STEPS..walk::MAX_STEPS + walk::MAX_STEPS / 10).contains(&steps),
                "{steps}"
            );
        }
        // The same statements without what multiplies them pass.
        assert!(read_only(&format!("{}ls", "ls;".repeat(3_200))));
        assert!(read_only(&format!("{assignments}ls||ls")));
    }

    #[test]
    fn a_group_is_not_read_only() {
        let group = |line: &str| {
            let tree = tree::parse(line).expect("the line parses");
            holds_group(tree.root_node())
        };
        assert!(group("(ls)"));
        assert!(group("{ ls; }"));
        assert!(group("ls && (cd sub; ls)"));
        assert!(!group("ls && cd sub"));
        assert!(!read_only("(ls)"));
    }

    #[test]
    fn a_statement_in_the_background_is_not_read_only() {
        let background = |line: &str| {
            let tree = tree::parse(line).expect("the line parses");
            holds_background(tree.root_node())
        };
        assert!(background("ls &"));
        assert!(background("ls & id"));
        assert!(background("ls && id &"));
        assert!(!background("ls && id"));
        assert!(!background("ls 2>&1"));
        assert_eq!(
            answer("ls & id"),
            ReadOnly::No(NotReadOnly {
                part: None,
                commands: 2,
            })
        );
    }

    #[test]
    fn a_variable_anywhere_in_the_line_is_not_read_only() {
        assert!(line_passes(&analysis(&[]), LineScan::Plain, &environment()));
        assert!(line_passes(
            &analysis(&[]),
            LineScan::Pattern,
            &environment()
        ));
        assert!(!line_passes(
            &analysis(&[]),
            LineScan::Variable,
            &environment()
        ));
        assert!(read_only("echo '$HOME'"));
        assert!(!read_only("echo \"$HOME\""));
    }

    #[test]
    fn an_assignment_to_a_name_of_the_environment_is_not_read_only() {
        let passes =
            |names: &[&str]| line_passes(&analysis(names), LineScan::Plain, &environment());
        assert!(passes(&["QZX"]));
        assert!(!passes(&["QZX_SET"]));
        assert!(!passes(&["QZX", "PATH"]));
    }

    #[test]
    fn an_assignment_to_a_name_the_session_sets_is_not_read_only() {
        let passes =
            |names: &[&str]| line_passes(&analysis(names), LineScan::Plain, &environment());
        assert!(!passes(&["GIT_EDITOR"]));
        assert!(!passes(&["TMPDIR"]));
    }

    #[test]
    fn an_assignment_to_the_folder_names_is_never_read_only() {
        let nothing = HashSet::new();
        let passes = |name: &str| line_passes(&analysis(&[name]), LineScan::Plain, &nothing);
        assert!(!passes("PWD"));
        assert!(!passes("OLDPWD"));
        assert!(passes("QZX"));
    }

    #[test]
    fn an_allowed_setting_name_may_be_assigned_whatever_the_environment_holds() {
        let names: HashSet<String> = ["TERM", "LANG"].into_iter().map(str::to_string).collect();
        let passes = |name: &str| line_passes(&analysis(&[name]), LineScan::Plain, &names);
        assert!(passes("TERM"));
        assert!(passes("LANG"));
    }

    #[test]
    fn the_flags_of_the_walk_fail_the_line() {
        let names = environment();
        let mut uses = analysis(&[]);
        uses.uses_assigned_value = true;
        assert!(!line_passes(&uses, LineScan::Plain, &names));
        let mut loops = analysis(&[]);
        loops.later_loop_passes_differ = true;
        assert!(!line_passes(&loops, LineScan::Plain, &names));
        let mut network = analysis(&[]);
        network.for_word_may_reach_network = true;
        assert!(!line_passes(&network, LineScan::Plain, &names));
    }
}
