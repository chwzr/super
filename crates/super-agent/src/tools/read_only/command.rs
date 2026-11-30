//! The decision on one single command of a line: its redirects, the
//! settings in front of it, the wrappers it is looked through, file
//! patterns, and then its words against the lists.

use super::options;
use super::record::{Command, NESTED_OUTPUT, Setting, holds_placeholder, without_placeholders};
use super::rules;
use super::scan::{self, LineScan};
use super::tables::tables;
use super::words;

/// The names a setting in front of a command may have. A line may also
/// assign one of them on its own, whatever the environment holds.
pub(crate) const SETTING_NAMES: [&str; 38] = [
    "GOEXPERIMENT",
    "GOOS",
    "GOARCH",
    "CGO_ENABLED",
    "GO111MODULE",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "NODE_ENV",
    "PYTHONUNBUFFERED",
    "PYTHONDONTWRITEBYTECODE",
    "PYTEST_DISABLE_PLUGIN_AUTOLOAD",
    "PYTEST_DEBUG",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_TIME",
    "CHARSET",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "FORCE_COLOR",
    "TZ",
    "LS_COLORS",
    "LSCOLORS",
    "GREP_COLOR",
    "GREP_COLORS",
    "GCC_COLORS",
    "TIME_STYLE",
    "BLOCK_SIZE",
    "BLOCKSIZE",
    "COLUMNS",
    "LINES",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "CI",
    "DEBIAN_FRONTEND",
    "GIT_TERMINAL_PROMPT",
];

/// The words `timeout` is not looked through in front of.
const NOT_BEHIND_TIMEOUT: [&str; 6] = ["[[", "alias", "cd", "help", "history", "type"];

/// Whether one command of the line passes. `line` is what the scan of the
/// whole line answered.
pub(crate) fn passes(command: &Command, line: LineScan) -> bool {
    if !redirects_pass(command) || !command.settings.iter().all(setting_passes) {
        return false;
    }
    if names_a_user(command) {
        return false;
    }
    let (argv, wrapped) = without_wrappers(&command.argv);
    let name = argv.first().map(String::as_str).unwrap_or_default();
    let may_carry_a_pattern = tables().may_carry_a_pattern.contains(name);
    let conditional = is_conditional(command);
    if !conditional && analyzer_sees_a_pattern(command) && !may_carry_a_pattern {
        return false;
    }
    if matches!(name, "test" | "[" | "[[")
        && !conditional
        && command.argv.iter().any(|word| unknown_operand(word))
    {
        return false;
    }
    if scan::line(&command.text) == LineScan::Pattern
        || (line == LineScan::Pattern && command.argv.iter().any(|word| scan::holds_pattern(word)))
    {
        return may_carry_a_pattern;
    }
    if let Some(verdict) = by_words(argv) {
        return verdict;
    }
    let plain_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-');
    if wrapped && !name.chars().all(plain_name) {
        return false;
    }
    let rest = text_without_wrappers(&command.text);
    if rest.len() != command.text.len() {
        let first = words::of_text(rest).and_then(|words| words.into_iter().next());
        if first.as_deref() != Some(name) {
            return false;
        }
    }
    if !text_passes(rest) {
        return false;
    }
    words::of_text(&command.text).map_or(0, |words| words.len()) == command.argv.len()
}

/// The commands that move the shell to another folder.
const FOLDER_COMMANDS: [&str; 4] = ["cd", "pushd", "popd", "chdir"];

/// Whether the command is one that moves the shell to another folder,
/// also behind the wrappers a command is looked through.
pub(crate) fn changes_folder(command: &Command) -> bool {
    let (argv, _) = without_wrappers(&command.argv);
    [argv.first(), command.argv.first()]
        .into_iter()
        .flatten()
        .any(|name| FOLDER_COMMANDS.contains(&name.as_str()))
}

/// The redirects of a command: reading is fine, and writing only to
/// `/dev/null` or to another descriptor. A network device as the target
/// never passes.
fn redirects_pass(command: &Command) -> bool {
    command.redirects.iter().all(|redirect| {
        if redirect.target.starts_with("/dev/tcp/") || redirect.target.starts_with("/dev/udp/") {
            return false;
        }
        tables().redirects_always_fine.contains(&redirect.op)
            || redirect.target == "/dev/null"
            || (redirect.op == ">&"
                && !redirect.target.is_empty()
                && redirect.target.chars().all(|c| c.is_ascii_digit()))
    })
}

/// A setting in front of a command: its name is on the list, its value is
/// written out and does not look like a path, and it is no append.
fn setting_passes(setting: &Setting) -> bool {
    if setting.value.contains(NESTED_OUTPUT) {
        return false;
    }
    if matches!(setting.name.as_str(), "LANG" | "LC_ALL" | "LC_CTYPE") && !locale_passes(setting) {
        return false;
    }
    SETTING_NAMES.contains(&setting.name.as_str())
        && !looks_like_a_path(&setting.value)
        && !setting.append
}

/// The value of `LANG`, `LC_ALL` or `LC_CTYPE`: `C`, `POSIX`, `UTF-8`, or a
/// locale's name with `.UTF-8` after it, with or without one pair of quotes
/// around it. An empty `LANG` is allowed.
fn locale_passes(setting: &Setting) -> bool {
    let value = setting.value.as_str();
    if value.is_empty() {
        return setting.name == "LANG";
    }
    !holds_placeholder(value)
        && regex!(r#"(?i)^["']?(?:C|POSIX|UTF-?8|[A-Za-z0-9_-]+\.UTF-?8(?:@[A-Za-z0-9_]+)?)["']?$"#)
            .is_match(value)
}

/// Whether the value of a setting looks like a path, with its quote
/// characters taken out, and once more with its placeholders taken out.
fn looks_like_a_path(value: &str) -> bool {
    let plain: String = value.chars().filter(|c| !matches!(c, '\'' | '"')).collect();
    let path = |text: &str| {
        regex!(r"^[.~]*[/\\]").is_match(text)
            || ["//", "\\\\", "/\\", "\\/"]
                .iter()
                .any(|pair| text.contains(pair))
            || regex!(r":[/\\.]").is_match(text)
            || regex!(r"(?:^|[/\\])\.\.(?:[/\\]|$)").is_match(text)
    };
    path(&plain) || path(&without_placeholders(&plain))
}

/// A word after the first, or the target of a `<` redirect, that names
/// another user's home folder: `~name`, but not `~/…` and not a lone `~`.
fn names_a_user(command: &Command) -> bool {
    let user = |word: &str| word.starts_with('~') && word.len() > 1 && !word.starts_with("~/");
    command.argv.iter().skip(1).any(|word| user(word))
        || command
            .redirects
            .iter()
            .any(|redirect| redirect.op == "<" && user(&redirect.target))
}

/// The words of a command behind the wrappers it is looked through:
/// `command` with `-p`, `builtin` and `noglob`, and then `timeout` with a
/// duration. Also says whether a wrapper was dropped.
fn without_wrappers(argv: &[String]) -> (&[String], bool) {
    let mut rest = argv;
    loop {
        let after = match rest.first().map(String::as_str) {
            Some("command") => {
                let mut next = 1;
                while rest
                    .get(next)
                    .is_some_and(|word| regex!(r"^-p+$").is_match(word))
                {
                    next += 1;
                }
                if rest.get(next).is_some_and(|word| word == "--") {
                    next += 1;
                }
                rest.get(next)
                    .is_some_and(|word| !word.starts_with('-'))
                    .then_some(next)
            }
            Some("builtin") => {
                let next = if rest.get(1).is_some_and(|word| word == "--") {
                    2
                } else {
                    1
                };
                rest.get(next).is_some().then_some(next)
            }
            Some("noglob") => rest.get(1).is_some().then_some(1),
            _ => None,
        };
        match after {
            Some(after) => rest = &rest[after..],
            None => break,
        }
    }
    while rest.first().is_some_and(|word| word == "timeout")
        && rest.get(1).is_some_and(|word| is_duration(word))
        && !rest
            .get(2)
            .is_some_and(|word| NOT_BEHIND_TIMEOUT.contains(&word.as_str()))
    {
        rest = &rest[2..];
    }
    (rest, rest.len() != argv.len())
}

/// A duration as `timeout` takes it: digits, a fraction, and a unit.
fn is_duration(word: &str) -> bool {
    regex!(r"^[0-9]+(?:\.[0-9]+)?[smhd]?$").is_match(word)
}

/// The same wrappers, taken off the front of a command's text.
fn text_without_wrappers(text: &str) -> &str {
    let mut rest = text;
    while let Some(found) =
        regex!(r"^(?:command(?:\s+-p+)*(?:\s+--)?|builtin(?:\s+--)?|noglob)\s+").find(rest)
    {
        let after = &rest[found.end()..];
        if after.is_empty() || after.starts_with('-') {
            break;
        }
        rest = after;
    }
    while let Some(found) = regex!(r"^timeout\s+[0-9]+(?:\.[0-9]+)?[smhd]?\s+").find(rest) {
        rest = &rest[found.end()..];
    }
    rest
}

/// A record of a test in double brackets: it has no marks per word, its
/// first word is `[[`, and its text starts with `[[` and a blank.
fn is_conditional(command: &Command) -> bool {
    command.word_patterns.is_none()
        && command.argv.first().is_some_and(|word| word == "[[")
        && regex!(r"^\[\[[ \t\n]").is_match(&command.text)
}

/// Whether the walk saw a file pattern outside quotes in a word of the
/// command.
fn analyzer_sees_a_pattern(command: &Command) -> bool {
    let argv = &command.argv;
    match &command.word_patterns {
        Some(marks) if marks.len() == argv.len() => argv
            .iter()
            .zip(marks)
            .any(|(word, &mark)| scan::holds_pattern(word) && (mark || holds_placeholder(word))),
        Some(_) => argv.iter().any(|word| scan::holds_pattern(word)),
        None => {
            (command.quote_scan_may_be_off || argv.iter().any(|word| holds_placeholder(word)))
                && (argv.iter().any(|word| scan::holds_pattern(word))
                    || command.redirects.iter().any(|redirect| {
                        !matches!(redirect.op.as_str(), "<<" | "<<<")
                            && scan::holds_pattern(&redirect.target)
                    }))
        }
    }
}

/// An operand of a test that could turn into an operator when the line
/// runs: it holds a placeholder, has no `/`, and nothing or a `-` or `+`
/// stands in front of the placeholder.
fn unknown_operand(word: &str) -> bool {
    if !holds_placeholder(word) || word.contains('/') {
        return false;
    }
    let first = super::record::PLACEHOLDERS
        .iter()
        .filter_map(|mark| word.find(mark))
        .min()
        .unwrap_or(0);
    let before = &word[..first];
    before.is_empty() || before.starts_with(['-', '+'])
}

/// The verdict the words of a command give on their own, or nothing when
/// the command's text has to decide.
fn by_words(argv: &[String]) -> Option<bool> {
    let lists = tables();
    let Some(name) = argv.first().map(String::as_str) else {
        return Some(false);
    };
    let arguments = &argv[1..];
    if matches!(name, "pwd" | "whoami" | "alias") {
        return Some(arguments.is_empty());
    }
    if lists.exact_forms.iter().any(|form| form == argv) {
        return Some(true);
    }
    if lists.any_arguments.contains(name) {
        return Some(true);
    }
    if let Some(key) = lists
        .any_arguments_after
        .iter()
        .find(|key| argv.len() >= key.len() && argv[..key.len()] == **key)
    {
        return Some(rules::docker(&argv[key.len()..]));
    }
    match name {
        "echo" | "ls" => Some(true),
        "printf" => Some(rules::printf(arguments)),
        "[[" => Some(rules::double_bracket(argv)),
        "cd" => Some(arguments.len() <= 1),
        "find" => Some(rules::find(arguments)),
        "history" => Some(match arguments {
            [] => true,
            [count] => !count.is_empty() && count.chars().all(|c| c.is_ascii_digit()),
            _ => false,
        }),
        "arch" => Some(match arguments {
            [] => true,
            [option] => option == "-h" || option == "--help",
            _ => false,
        }),
        "ifconfig" => Some(match arguments {
            [] => true,
            [interface] => interface.starts_with(|c: char| c.is_ascii_alphabetic()),
            _ => false,
        }),
        "jq" if rules::jq_refuses(argv) => Some(false),
        _ => None,
    }
}

/// The check on a command's text, behind its wrappers: its options against
/// the command's list, or one of two fixed shapes.
fn text_passes(text: &str) -> bool {
    let mut text = text.trim();
    if let Some(cut) = text.strip_suffix(" 2>&1") {
        text = cut.trim();
    }
    if scan::line(text) == LineScan::Variable {
        return false;
    }
    options::pass(text)
        || regex!(r"^uniq(?:\s+(?:-[a-zA-Z]+|--[a-zA-Z-]+(?:=\S+)?|-[fsw]\s+[0-9]+))*\s*$")
            .is_match(text)
        || regex!(
            r#"^jq(?:\s+(?:-[a-zA-Z]+|--[a-zA-Z-]+(?:=\S+)?))*(?:\s+(?:'[^'`]*'|"[^"`]*"|[^-\s'"][^\s]*))+\s*$"#
        )
        .is_match(text)
}

#[cfg(test)]
mod tests {
    use super::super::record::{Redirect, TRACKED_UNKNOWN};
    use super::*;

    fn list(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    /// A record as the walk writes it for a plain command.
    fn record(text: &str) -> Command {
        let argv = words::of_text(text).expect("the text is one command");
        Command {
            word_patterns: Some(vec![false; argv.len()]),
            argv,
            text: text.to_string(),
            words_as_written: true,
            ..Command::default()
        }
    }

    fn redirect(op: &str, target: &str) -> Redirect {
        Redirect {
            op: op.to_string(),
            target: target.to_string(),
            descriptor: None,
            target_as_written: true,
        }
    }

    fn setting(name: &str, value: &str) -> Setting {
        Setting {
            name: name.to_string(),
            value: value.to_string(),
            append: false,
        }
    }

    fn with_redirect(op: &str, target: &str) -> bool {
        let mut command = record("ls");
        command.redirects.push(redirect(op, target));
        passes(&command, LineScan::Plain)
    }

    fn with_setting(name: &str, value: &str) -> bool {
        let mut command = record("ls");
        command.settings.push(setting(name, value));
        passes(&command, LineScan::Plain)
    }

    fn plain(text: &str) -> bool {
        passes(&record(text), LineScan::Plain)
    }

    #[test]
    fn a_command_that_moves_the_shell_changes_the_folder() {
        for text in [
            "cd sub",
            "cd",
            "pushd sub",
            "popd",
            "chdir sub",
            "builtin cd sub",
            "command -p cd sub",
            "noglob cd sub",
            "command builtin cd sub",
        ] {
            assert!(changes_folder(&record(text)), "{text}");
        }
        for text in ["ls cd", "echo cd", "grep -n pushd a.txt", "cdx sub", "true"] {
            assert!(!changes_folder(&record(text)), "{text}");
        }
        // A setting in front of the command is no word of it.
        let mut with_setting = record("cd sub");
        with_setting.settings.push(setting("LC_ALL", "C"));
        assert!(changes_folder(&with_setting));
    }

    #[test]
    fn reading_redirects_pass_and_writing_ones_only_to_nowhere() {
        assert!(with_redirect("<", "a.txt"));
        assert!(with_redirect("<&", "3"));
        assert!(with_redirect(">", "/dev/null"));
        assert!(with_redirect("&>", "/dev/null"));
        assert!(with_redirect(">&", "1"));
        assert!(!with_redirect(">", "out.txt"));
        assert!(!with_redirect(">>", "out.txt"));
        assert!(!with_redirect(">&", "out.txt"));
        assert!(!with_redirect(">|", "out.txt"));
    }

    #[test]
    fn a_network_device_never_passes_as_a_target() {
        assert!(!with_redirect("<", "/dev/tcp/example.com/80"));
        assert!(!with_redirect("<", "/dev/udp/example.com/53"));
        assert!(with_redirect("<", "/dev/null"));
    }

    #[test]
    fn a_setting_passes_with_a_name_on_the_list() {
        assert!(with_setting("LC_ALL", "C"));
        assert!(with_setting("TZ", "UTC"));
        assert!(with_setting("NO_COLOR", "1"));
        assert!(!with_setting("FOO", "1"));
        assert!(!with_setting("PATH", "bin"));
    }

    #[test]
    fn a_setting_that_appends_does_not_pass() {
        let mut command = record("ls");
        command.settings.push(Setting {
            append: true,
            ..setting("TZ", "UTC")
        });
        assert!(!passes(&command, LineScan::Plain));
    }

    #[test]
    fn a_setting_with_the_output_of_a_nested_command_does_not_pass() {
        assert!(with_setting("TZ", "UTC"));
        assert!(!with_setting("TZ", NESTED_OUTPUT));
    }

    #[test]
    fn a_locale_takes_a_known_value_only() {
        assert!(with_setting("LANG", "en_US.UTF-8"));
        assert!(with_setting("LANG", "de_DE.utf8@euro"));
        assert!(with_setting("LC_ALL", "POSIX"));
        assert!(with_setting("LC_CTYPE", "'C'"));
        assert!(with_setting("LANG", ""));
        assert!(!with_setting("LC_ALL", ""));
        assert!(!with_setting("LC_ALL", "en_US"));
        assert!(!with_setting("LANG", "x y"));
    }

    #[test]
    fn a_setting_whose_value_looks_like_a_path_does_not_pass() {
        assert!(with_setting("TERM", "xterm-256color"));
        assert!(!with_setting("TERM", "/tmp/x"));
        assert!(!with_setting("TERM", "./x"));
        assert!(!with_setting("TERM", "~/x"));
        assert!(!with_setting("TERM", "a//b"));
        assert!(!with_setting("TERM", "a:/b"));
        assert!(!with_setting("TERM", "a/../b"));
        assert!(!with_setting("TERM", "'/tmp/x'"));
    }

    #[test]
    fn another_users_home_folder_does_not_pass() {
        assert!(plain("ls ~/x"));
        assert!(plain("ls ~"));
        assert!(!plain("ls ~root/x"));
        assert!(!plain("ls ~root"));
        assert!(with_redirect("<", "~/x"));
        assert!(!with_redirect("<", "~root/x"));
    }

    #[test]
    fn a_command_is_looked_through_its_wrappers() {
        let behind = |words: &[&str]| {
            let argv = list(words);
            let (rest, wrapped) = without_wrappers(&argv);
            (rest.to_vec(), wrapped)
        };
        assert_eq!(
            behind(&["command", "ls", "-l"]),
            (list(&["ls", "-l"]), true)
        );
        assert_eq!(
            behind(&["command", "-p", "--", "ls"]),
            (list(&["ls"]), true)
        );
        assert_eq!(
            behind(&["command", "-v", "ls"]),
            (list(&["command", "-v", "ls"]), false)
        );
        assert_eq!(behind(&["builtin", "--", "cd"]), (list(&["cd"]), true));
        assert_eq!(
            behind(&["noglob", "builtin", "pwd"]),
            (list(&["pwd"]), true)
        );
        assert_eq!(behind(&["noglob"]), (list(&["noglob"]), false));
        assert_eq!(behind(&["timeout", "5", "ls"]), (list(&["ls"]), true));
        assert_eq!(
            behind(&["timeout", "1.5m", "timeout", "2", "ls"]),
            (list(&["ls"]), true)
        );
        assert_eq!(
            behind(&["timeout", "5", "cd", "x"]),
            (list(&["timeout", "5", "cd", "x"]), false)
        );
        assert_eq!(
            behind(&["timeout", "-k", "5", "ls"]),
            (list(&["timeout", "-k", "5", "ls"]), false)
        );
        assert_eq!(behind(&["env", "ls"]), (list(&["env", "ls"]), false));
    }

    #[test]
    fn a_wrapped_command_passes_when_the_command_does() {
        assert!(plain("command ls -l"));
        assert!(plain("timeout 5 sort a.txt"));
        assert!(plain("builtin -- pwd"));
        assert!(!plain("timeout 5 rm a.txt"));
        assert!(!plain("command -v ls"));
        assert!(!plain("env ls"));
        assert!(!plain("nice sort a.txt"));
    }

    #[test]
    fn the_same_wrappers_come_off_the_text() {
        assert_eq!(text_without_wrappers("command -p -- sort a"), "sort a");
        assert_eq!(text_without_wrappers("builtin --  noglob sort a"), "sort a");
        assert_eq!(text_without_wrappers("command -v sort"), "command -v sort");
        assert_eq!(
            text_without_wrappers("timeout 5 timeout 2s sort a"),
            "sort a"
        );
        assert_eq!(
            text_without_wrappers("timeout -k 5 sort"),
            "timeout -k 5 sort"
        );
        assert_eq!(text_without_wrappers("sort a"), "sort a");
    }

    #[test]
    fn a_wrapped_name_with_another_character_does_not_pass() {
        let mut command = record("command sort a.txt");
        assert!(passes(&command, LineScan::Plain));
        command.argv[1] = "so;rt".to_string();
        assert!(!passes(&command, LineScan::Plain));
    }

    #[test]
    fn a_wrapped_text_must_start_with_the_name_the_words_gave() {
        let mut command = record("command sort a.txt");
        command.argv = list(&["command", "grep", "a.txt"]);
        assert!(!passes(&command, LineScan::Plain));
    }

    #[test]
    fn a_pattern_the_walk_saw_passes_only_with_a_command_that_cannot_write() {
        let with_pattern = |text: &str| {
            let mut command = record(text);
            command.word_patterns = Some(
                command
                    .argv
                    .iter()
                    .map(|word| scan::holds_pattern(word))
                    .collect(),
            );
            command
        };
        assert!(analyzer_sees_a_pattern(&with_pattern("cat *.txt")));
        assert!(!analyzer_sees_a_pattern(&record("cat '*.txt'")));
        assert!(passes(&with_pattern("cat *.txt"), LineScan::Pattern));
        assert!(!passes(&with_pattern("sort *.txt"), LineScan::Pattern));
    }

    #[test]
    fn marks_of_another_length_count_every_word_with_a_pattern() {
        let mut command = record("sort '*.txt'");
        assert!(!analyzer_sees_a_pattern(&command));
        command.word_patterns = Some(vec![false]);
        assert!(analyzer_sees_a_pattern(&command));
    }

    #[test]
    fn without_marks_a_pattern_counts_beside_a_placeholder() {
        let mut command = record("true");
        command.word_patterns = None;
        command.argv = list(&["true", "a*"]);
        assert!(!analyzer_sees_a_pattern(&command));
        command.argv.push(format!("x{TRACKED_UNKNOWN}"));
        assert!(analyzer_sees_a_pattern(&command));
    }

    #[test]
    fn a_test_with_an_operand_that_may_become_an_operator_does_not_pass() {
        assert!(unknown_operand(TRACKED_UNKNOWN));
        assert!(unknown_operand(&format!("-{TRACKED_UNKNOWN}")));
        assert!(!unknown_operand(&format!("a{TRACKED_UNKNOWN}")));
        assert!(!unknown_operand(&format!("{TRACKED_UNKNOWN}/x")));
        assert!(!unknown_operand("-f"));
        let mut command = Command {
            argv: list(&["[[", "-f", "a.txt"]),
            word_patterns: Some(vec![false; 3]),
            text: "[[ -f a.txt ]]".to_string(),
            ..Command::default()
        };
        assert!(passes(&command, LineScan::Plain));
        command.argv[2] = TRACKED_UNKNOWN.to_string();
        assert!(!passes(&command, LineScan::Plain));
    }

    #[test]
    fn a_pattern_in_the_text_decides_by_the_command_alone() {
        let mut grep = record("grep --zzqq a*");
        assert!(passes(&grep, LineScan::Pattern));
        grep.text = "grep --zzqq a".to_string();
        grep.argv = list(&["grep", "--zzqq", "a"]);
        assert!(!passes(&grep, LineScan::Pattern));
        assert!(!passes(&record("sort a*"), LineScan::Pattern));
    }

    #[test]
    fn a_quoted_pattern_counts_when_the_line_has_one_outside_quotes() {
        let sort = record("sort 'a*'");
        assert!(passes(&sort, LineScan::Plain));
        assert!(!passes(&sort, LineScan::Pattern));
    }

    #[test]
    fn some_commands_pass_without_arguments_only() {
        assert!(plain("pwd"));
        assert!(!plain("pwd -P"));
        assert!(plain("whoami"));
        assert!(!plain("alias x=y"));
    }

    #[test]
    fn an_exact_form_passes_as_written_only() {
        assert!(plain("node --version"));
        assert!(plain("super -h"));
        assert!(!plain("node --version x"));
        assert!(!plain("node a.js"));
        assert!(!plain("super"));
    }

    #[test]
    fn a_command_on_the_plain_list_passes_with_any_arguments() {
        assert!(plain("cat -n a.txt b.txt"));
        assert!(plain("wc --zzqq"));
        assert!(!plain("awk --zzqq"));
    }

    #[test]
    fn small_commands_take_their_few_forms() {
        assert!(plain("echo -e a"));
        assert!(plain("ls --zzqq"));
        assert!(plain("cd sub"));
        assert!(!plain("cd a b"));
        assert!(plain("history 5"));
        assert!(!plain("history -c"));
        assert!(plain("arch --help"));
        assert!(!plain("arch -x86_64 ls"));
        assert!(plain("ifconfig en0"));
        assert!(!plain("ifconfig -a"));
    }

    #[test]
    fn a_command_without_words_does_not_pass() {
        assert!(!passes(&Command::default(), LineScan::Plain));
    }

    #[test]
    fn a_command_with_checked_options_is_decided_by_its_text() {
        assert!(plain("sort -rn a.txt"));
        assert!(!plain("sort -o out.txt a.txt"));
        assert!(plain("sort a.txt 2>&1"));
    }

    #[test]
    fn uniq_passes_with_options_only() {
        assert!(plain("uniq"));
        assert!(plain("uniq -c --count -f 2"));
        assert!(!plain("uniq a.txt"));
        assert!(!plain("uniq -c a.txt out.txt"));
    }

    #[test]
    fn jq_passes_with_a_filter_and_files() {
        assert!(plain("jq . package.json"));
        assert!(plain("jq -r '.scripts | keys[]' package.json"));
        assert!(!plain("jq"));
        assert!(!plain("jq -f prog.jq a.txt"));
        assert!(!plain("jq 'env' a.txt"));
    }

    #[test]
    fn the_words_of_the_text_must_be_as_many_as_the_walk_gave() {
        let mut command = record("sort a.txt");
        assert!(passes(&command, LineScan::Plain));
        command.argv.push("b.txt".to_string());
        if let Some(marks) = &mut command.word_patterns {
            marks.push(false);
        }
        assert!(!passes(&command, LineScan::Plain));
    }
}
