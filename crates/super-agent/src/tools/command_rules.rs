//! What `Bash` reads from a command's text: whether it starts with a long
//! sleep, whether it holds a `cd`, and whether its exit code 1 is an answer
//! rather than a failure.
//!
//! The reading is shallow on purpose. A command is split at `|`, `&`, `;`,
//! line breaks and parentheses outside quotes into its parts. The first part
//! decides whether the command starts with a sleep, the last one decides the
//! exit code, as in a pipeline, and any part may hold the `cd`.

use crate::tools::shell::ShellKind;

/// Commands whose exit code 1 is an answer: no match, a difference, a false
/// condition, a folder that could not be read. Only 2 and above is an error.
const EXIT_ONE_ANSWERS: &[&str] = &[
    "grep", "rg", "egrep", "fgrep", "find", "findstr", "diff", "test", "[",
];

/// `git` subcommands whose exit code 1 is an answer.
const GIT_EXIT_ONE_ANSWERS: &[&str] = &["grep", "diff"];

/// Words in front of a command that run it rather than name it.
const WRAPPERS: &[&str] = &["time", "command", "builtin", "exec", "env", "nohup", "sudo"];

/// Words of the shell's own grammar that a command may follow in its part,
/// as in `if cd build; then` and `do cd "$folder"`.
const KEYWORDS: &[&str] = &["if", "then", "elif", "else", "while", "until", "do", "!"];

/// Commands that move the shell to another folder, in every shell.
const FOLDER_COMMANDS: &[&str] = &["cd", "pushd", "popd"];

/// What cmd also moves with.
const CMD_FOLDER_COMMANDS: &[&str] = &["chdir"];

/// What PowerShell also moves with.
const POWERSHELL_FOLDER_COMMANDS: &[&str] = &[
    "chdir",
    "sl",
    "set-location",
    "push-location",
    "pop-location",
];

/// The shortest sleep, in seconds, that a foreground command may not start
/// with. A shorter one runs.
pub const LONG_SLEEP_SECONDS: f64 = 25.0;

/// The seconds of the sleep `command` starts with, when it is long: its
/// first part is `sleep N` with a plain number of [`LONG_SLEEP_SECONDS`] or
/// more, alone or followed by more, as in `sleep 30`, `sleep 30 && make`
/// and `sleep 60 | cat`. Redirections of the sleep do not count as more.
/// Under PowerShell `Start-Sleep` is a sleep too, with a bare number,
/// `-Seconds` or `-Milliseconds`, in their short forms as well.
///
/// A sleep that is not the first part, one in parentheses, one with a unit
/// or a variable, and one named by its path are not read.
pub fn long_leading_sleep(command: &str, shell: ShellKind) -> Option<f64> {
    if command.trim_start().starts_with(['(', '{']) {
        return None;
    }
    let first = parts(command, shell).into_iter().next()?;
    let words = without_redirections(&first)?;
    let seconds = sleep_seconds(&words, shell)?;
    (seconds >= LONG_SLEEP_SECONDS).then_some(seconds)
}

/// The words of one part without its redirections, such as `> /dev/null`
/// and `2>&1`. `None` when a word of the part is quoted or escaped: such a
/// part is not a plain sleep.
fn without_redirections(part: &[Word]) -> Option<Vec<&str>> {
    let mut words = Vec::new();
    let mut part = part.iter();
    while let Some(word) = part.next() {
        if !word.plain {
            return None;
        }
        let after_number = word
            .text
            .trim_start_matches(|character: char| character.is_ascii_digit());
        let after_number = after_number
            .strip_prefix(['&', '*'])
            .filter(|rest| rest.starts_with('>'))
            .unwrap_or(after_number);
        if !after_number.starts_with(['>', '<']) {
            words.push(word.text.as_str());
            continue;
        }
        // A redirection whose target is the next word, as in `> file`.
        if after_number
            .trim_start_matches(['>', '<', '|', '&'])
            .is_empty()
        {
            part.next();
        }
    }
    Some(words)
}

/// The seconds a part with these words sleeps, when it is nothing but a
/// sleep with a plain number.
fn sleep_seconds(words: &[&str], shell: ShellKind) -> Option<f64> {
    let (program, arguments) = words.split_first()?;
    if !matches!(shell, ShellKind::Pwsh | ShellKind::PowerShell) {
        return match arguments {
            [seconds] if *program == "sleep" => plain_number(seconds),
            _ => None,
        };
    }
    // PowerShell reads names in any case, and `sleep` is its short name
    // for `Start-Sleep` where it is not the system's program.
    if !program.eq_ignore_ascii_case("sleep") && !program.eq_ignore_ascii_case("start-sleep") {
        return None;
    }
    match arguments {
        [seconds] => match seconds.split_once(':') {
            Some((flag, value)) => Some(plain_number(value)? / sleep_unit(flag)?),
            None => plain_number(seconds),
        },
        [flag, value] => Some(plain_number(value)? / sleep_unit(flag)?),
        _ => None,
    }
}

/// How many of a `Start-Sleep` parameter's units make a second: 1 for
/// `-Seconds` and 1,000 for `-Milliseconds`, each also in any shorter form
/// PowerShell takes, such as `-s`, `-m` and `-ms`.
fn sleep_unit(flag: &str) -> Option<f64> {
    let name = flag.strip_prefix('-')?.to_ascii_lowercase();
    if name.is_empty() {
        None
    } else if "seconds".starts_with(&name) {
        Some(1.0)
    } else if "milliseconds".starts_with(&name) || name == "ms" {
        Some(1000.0)
    } else {
        None
    }
}

/// `30`, `025` or `25.5`: digits, with a fraction or without.
fn plain_number(word: &str) -> Option<f64> {
    let (whole, fraction) = word.split_once('.').unwrap_or((word, "0"));
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(whole) || !digits(fraction) {
        return None;
    }
    word.parse().ok()
}

/// Whether `command` holds a command that moves the shell to another
/// folder, in any of its parts: `cd`, `pushd` or `popd`, under cmd `chdir`
/// too, and under PowerShell also `Set-Location`, `sl`, `Push-Location` and
/// `Pop-Location`. Whether that command would run is not read.
pub fn holds_cd(command: &str, shell: ShellKind) -> bool {
    parts(command, shell).iter().any(|part| {
        let Some(program) = part.iter().map(|word| word.text.as_str()).find(|word| {
            !is_assignment(word) && !WRAPPERS.contains(word) && !KEYWORDS.contains(word)
        }) else {
            return false;
        };
        // PowerShell and cmd read names in any case.
        let lower = program.to_ascii_lowercase();
        match shell {
            ShellKind::Pwsh | ShellKind::PowerShell => {
                FOLDER_COMMANDS.contains(&lower.as_str())
                    || POWERSHELL_FOLDER_COMMANDS.contains(&lower.as_str())
            }
            ShellKind::Cmd => {
                FOLDER_COMMANDS.contains(&lower.as_str())
                    || CMD_FOLDER_COMMANDS.contains(&lower.as_str())
            }
            _ => FOLDER_COMMANDS.contains(&program),
        }
    })
}

/// Whether the exit code `code` of `command` is an error. Every code but 0
/// is, except 1 for a search or comparison command (`grep`, `rg`, `egrep`,
/// `fgrep`, `find`, `findstr`, `diff`, `test`, `[`, `git grep`, `git diff`)
/// as the last command. `findstr` is a Windows program, so it counts in
/// any case of its letters.
pub fn is_error_exit(command: &str, code: i32) -> bool {
    match code {
        0 => false,
        1 => !exit_one_is_an_answer(command),
        _ => true,
    }
}

fn exit_one_is_an_answer(command: &str) -> bool {
    let Some(words) = parts(command, ShellKind::Posix).pop() else {
        return false;
    };
    let mut words = words
        .into_iter()
        .map(|word| word.text)
        .skip_while(|word| is_assignment(word) || WRAPPERS.contains(&word.as_str()) || word == "!");
    let Some(program) = words.next() else {
        return false;
    };
    let program = program.rsplit(['/', '\\']).next().unwrap_or(&program);
    let program = match program.len().checked_sub(4) {
        Some(stem)
            if program.is_char_boundary(stem) && program[stem..].eq_ignore_ascii_case(".exe") =>
        {
            &program[..stem]
        }
        _ => program,
    };
    if program == "git" {
        let mut words = words.peekable();
        while let Some(word) = words.next() {
            if word == "-C" || word == "-c" {
                words.next();
            } else if !word.starts_with('-') {
                return GIT_EXIT_ONE_ANSWERS.contains(&word.as_str());
            }
        }
        return false;
    }
    EXIT_ONE_ANSWERS.contains(&program) || program.eq_ignore_ascii_case("findstr")
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && !name.as_bytes()[0].is_ascii_digit()
    })
}

/// One word of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    /// The word without its quotes and escapes.
    text: String,
    /// Whether it was written without quotes and escapes, so that `text` is
    /// the word as the command has it.
    plain: bool,
}

/// The parts of `command` in their order, each with its words, without the
/// parts that have none. `{` and `}` of a group are left out, and so is a
/// comment, from a `#` that starts a word to the end of its line (cmd has
/// no such comment). A character is escaped with a backslash, under
/// PowerShell with a backtick and under cmd with a caret.
fn parts(command: &str, shell: ShellKind) -> Vec<Vec<Word>> {
    let (escape, comments) = match shell {
        ShellKind::Pwsh | ShellKind::PowerShell => ('`', true),
        ShellKind::Cmd => ('^', false),
        _ => ('\\', true),
    };
    let mut parts: Vec<Vec<Word>> = vec![Vec::new()];
    let mut word = String::new();
    let mut in_word = false;
    let mut plain = true;
    let mut quote: Option<char> = None;
    let characters: Vec<char> = command.chars().collect();
    let mut index = 0;
    let end_word =
        |word: &mut String, in_word: &mut bool, plain: &mut bool, parts: &mut Vec<Vec<Word>>| {
            if *in_word {
                let text = std::mem::take(word);
                if text != "{" && text != "}" {
                    parts.last_mut().unwrap().push(Word {
                        text,
                        plain: *plain,
                    });
                }
                *in_word = false;
            }
            *plain = true;
        };
    while index < characters.len() {
        let character = characters[index];
        match quote {
            Some('\'') => {
                if character == '\'' {
                    quote = None;
                } else {
                    word.push(character);
                }
            }
            Some(_) => {
                if character == '"' {
                    quote = None;
                } else if character == escape && index + 1 < characters.len() {
                    index += 1;
                    word.push(characters[index]);
                } else {
                    word.push(character);
                }
            }
            None => match character {
                '\'' | '"' => {
                    quote = Some(character);
                    in_word = true;
                    plain = false;
                }
                character if character == escape && index + 1 < characters.len() => {
                    index += 1;
                    plain = false;
                    if characters[index] != '\n' {
                        word.push(characters[index]);
                        in_word = true;
                    }
                }
                '#' if comments && !in_word => {
                    while index + 1 < characters.len() && characters[index + 1] != '\n' {
                        index += 1;
                    }
                }
                // `2>&1`, `>&2` and `&>` redirect; they do not end a command.
                '&' if (index > 0 && matches!(characters[index - 1], '>' | '<'))
                    || characters.get(index + 1) == Some(&'>') =>
                {
                    word.push(character);
                    in_word = true;
                }
                // `>|` writes over a file; it is no pipe.
                '|' if index > 0 && characters[index - 1] == '>' => {
                    word.push(character);
                    in_word = true;
                }
                '|' | '&' | ';' | '\n' | '(' | ')' => {
                    end_word(&mut word, &mut in_word, &mut plain, &mut parts);
                    if !parts.last().unwrap().is_empty() {
                        parts.push(Vec::new());
                    }
                }
                character if character.is_whitespace() => {
                    end_word(&mut word, &mut in_word, &mut plain, &mut parts);
                }
                character => {
                    word.push(character);
                    in_word = true;
                }
            },
        }
        index += 1;
    }
    end_word(&mut word, &mut in_word, &mut plain, &mut parts);
    parts.retain(|words| !words.is_empty());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the reference's shell tool did with each of these on 2026-11-30
    /// decides the two lists: it refused the first and ran the second.
    #[test]
    fn a_command_that_starts_with_a_long_sleep_is_found() {
        for (command, seconds) in [
            ("sleep 25", 25.0),
            ("sleep 25.0", 25.0),
            ("sleep 25.5", 25.5),
            ("sleep 025", 25.0),
            ("   sleep    300   ", 300.0),
            ("sleep 25;", 25.0),
            ("sleep 25 &", 25.0),
            ("sleep 25 > /dev/null", 25.0),
            ("sleep 30 >/dev/null 2>&1", 30.0),
            ("sleep 30 &> /dev/null", 30.0),
            ("sleep 25 && echo done", 25.0),
            ("sleep 25; echo done", 25.0),
            ("sleep 25 || echo failed", 25.0),
            ("sleep 25 | cat", 25.0),
            ("sleep 25\necho done", 25.0),
            ("sleep 60 # wait for the server", 60.0),
        ] {
            assert_eq!(
                long_leading_sleep(command, ShellKind::Posix),
                Some(seconds),
                "{command}"
            );
        }
        for command in [
            "sleep 24",
            "sleep 24.9",
            "sleep 5 && echo done",
            "sleep 0.5",
            "sleep 30s",
            "sleep 1m",
            "sleep 25 30",
            "sleep infinity",
            "/bin/sleep 25",
            "(sleep 25)",
            "{ sleep 25; }",
            "sleep \"25\"",
            "sleep '30'",
            "sleep 3\\0",
            "sleep $DELAY",
            "sleep",
            "sleeper 30",
            "Start-Sleep 30",
            "date; sleep 30",
            "echo start && sleep 30",
            "# sleep 30",
            "",
        ] {
            assert_eq!(
                long_leading_sleep(command, ShellKind::Posix),
                None,
                "{command}"
            );
        }
    }

    #[test]
    fn start_sleep_is_a_sleep_under_powershell() {
        for shell in [ShellKind::Pwsh, ShellKind::PowerShell] {
            for (command, seconds) in [
                ("Start-Sleep 30", 30.0),
                ("start-sleep 25", 25.0),
                ("Start-Sleep -Seconds 30", 30.0),
                ("Start-Sleep -seconds:45", 45.0),
                ("Start-Sleep -s 30", 30.0),
                ("Start-Sleep -Sec 25.5", 25.5),
                ("Start-Sleep -Milliseconds 25000", 25.0),
                ("Start-Sleep -ms 60000", 60.0),
                ("Start-Sleep -m 30000", 30.0),
                ("Start-Sleep -Milli:30000", 30.0),
                ("sleep 30", 30.0),
                ("sleep -Seconds 30", 30.0),
                ("Start-Sleep 30; Get-Date", 30.0),
                ("Start-Sleep -Seconds 30 | Out-Null", 30.0),
                ("Start-Sleep 30 > $null", 30.0),
                ("Start-Sleep 30 # wait", 30.0),
            ] {
                assert_eq!(
                    long_leading_sleep(command, shell),
                    Some(seconds),
                    "{command}"
                );
            }
            for command in [
                "Start-Sleep 24",
                "Start-Sleep -Seconds 5",
                "Start-Sleep -Milliseconds 24999",
                "Start-Sleep -ms 500",
                "Start-Sleep",
                "Start-Sleep -Seconds",
                "Start-Sleep -Seconds $delay",
                "Start-Sleep -Duration 30",
                "Start-Sleep -Seconds 30 -Verbose",
                "Start-Sleep '30'",
                "Start-Sleep 3`0",
                "Get-Date; Start-Sleep 30",
                "(Start-Sleep 30)",
                "Start-Sleeper 30",
            ] {
                assert_eq!(long_leading_sleep(command, shell), None, "{command}");
            }
        }
        // Outside PowerShell only `sleep` is one, in lower case.
        for shell in [ShellKind::Posix, ShellKind::Fish, ShellKind::Cmd] {
            assert_eq!(long_leading_sleep("sleep 30", shell), Some(30.0));
            for command in ["Start-Sleep 30", "sleep -s 30", "SLEEP 30"] {
                assert_eq!(long_leading_sleep(command, shell), None, "{command}");
            }
        }
    }

    /// The reference's shell tool gave its note for the first list and
    /// none for the second, on 2026-11-30.
    #[test]
    fn a_cd_is_found_in_any_part_of_a_command() {
        for command in [
            "cd /tmp && echo hi",
            "(cd /tmp && echo hi)",
            "pushd /tmp; echo hi",
            "echo hi; cd /tmp",
            "cd /nonexistent || echo failed",
        ] {
            assert!(holds_cd(command, ShellKind::Posix), "{command}");
        }
        for command in ["echo hi", "echo \"cd x\"; echo hi | cat"] {
            assert!(!holds_cd(command, ShellKind::Posix), "{command}");
        }
        for command in [
            "make\npopd",
            "command cd build && make",
            "if cd build; then make; fi",
            "for d in */; do cd \"$d\"; done",
            "A=1 cd sub",
            "echo $(cd sub && pwd)",
        ] {
            assert!(holds_cd(command, ShellKind::Posix), "{command}");
        }
        for command in [
            "echo cd",
            "git -C sub status",
            "cdk deploy",
            "ls cd",
            "CD /tmp",
            "Set-Location /tmp",
            "chdir /tmp",
            "make # cd build",
            "",
        ] {
            assert!(!holds_cd(command, ShellKind::Posix), "{command}");
        }
        for shell in [ShellKind::Pwsh, ShellKind::PowerShell] {
            for command in [
                "Set-Location C:\\work; npm test",
                "set-location src",
                "sl src",
                "cd src",
                "CD src",
                "chdir src",
                "Push-Location src; npm test; Pop-Location",
                "npm test; Pop-Location",
            ] {
                assert!(holds_cd(command, shell), "{command}");
            }
            for command in ["Get-Location", "Write-Output 'cd src'", "npm test # cd src"] {
                assert!(!holds_cd(command, shell), "{command}");
            }
        }
        for command in ["cd /d C:\\work & dir", "CHDIR src", "pushd src & dir"] {
            assert!(holds_cd(command, ShellKind::Cmd), "{command}");
        }
        for command in ["echo cd", "dir", "sl src"] {
            assert!(!holds_cd(command, ShellKind::Cmd), "{command}");
        }
    }

    #[test]
    fn exit_code_one_is_an_answer_for_search_and_comparison_commands() {
        for command in [
            "grep needle haystack.txt",
            "rg needle",
            "egrep 'a|b' file",
            "fgrep x file",
            "find . -name '*.rs'",
            "diff a b",
            "test -f missing",
            "[ -f missing ]",
            "git grep needle",
            "git diff --exit-code",
            "git -C repo --no-pager diff --quiet",
            "cat file | grep needle",
            "cd src && grep -r needle .",
            "LC_ALL=C grep needle file",
            "/usr/bin/grep needle file",
            "grep needle file 2>&1",
            "grep needle file &> /dev/null",
            "grep needle file >| found.txt",
            "time grep needle file",
            "! grep needle file",
            "{ grep needle file; }",
            "(cd src && grep needle file)",
            "echo 'a | b' | grep \"x;y\"",
            "grep needle file # | wc -l",
        ] {
            assert!(!is_error_exit(command, 1), "{command}");
            assert!(is_error_exit(command, 2), "{command}");
            assert!(!is_error_exit(command, 0), "{command}");
        }
    }

    /// `findstr`, the search of cmd and PowerShell, answers with 1 when it
    /// finds nothing, however Windows spells its name.
    #[test]
    fn exit_code_one_of_findstr_is_an_answer() {
        for command in [
            "findstr needle haystack.txt",
            "findstr /s /i \"needle\" *.txt",
            "type haystack.txt | findstr needle",
            "dir /b & findstr /c:\"a | b\" list.txt",
            "FINDSTR needle haystack.txt",
            "findstr.exe needle haystack.txt",
            "Findstr.EXE needle haystack.txt",
            "Get-Content haystack.txt | findstr needle",
        ] {
            assert!(!is_error_exit(command, 1), "{command}");
            assert!(is_error_exit(command, 2), "{command}");
            assert!(!is_error_exit(command, 0), "{command}");
        }
        for command in [
            "findstr needle haystack.txt | sort",
            "findstr needle haystack.txt & echo done",
            "echo findstr",
            "GREP needle haystack.txt",
        ] {
            assert!(is_error_exit(command, 1), "{command}");
        }
    }

    #[test]
    fn the_last_command_decides() {
        for command in [
            "false",
            "grep needle file | wc -l",
            "grep needle file && echo found",
            "grep needle file; exit 1",
            "git status",
            "git commit -m diff",
            "echo grep",
            "cargo test",
            "exit 1",
            "make # grep",
        ] {
            assert!(is_error_exit(command, 1), "{command}");
        }
    }
}
