//! The check of a command's options against its list: the entry is found by
//! the first words of the command's text, every option must be on the list
//! with a value of the kind it takes, and some commands have a rule of
//! their own on top.

use super::record::{PLACEHOLDERS, holds_placeholder};
use super::rules;
use super::tables::{Entry, Kind, tables};
use super::words;

/// The commands whose options may carry a number glued on, as in `-A3`.
const GREP_FAMILY: [&str; 4] = ["grep", "egrep", "fgrep", "rg"];

/// Whether the text of one command passes the list of its command.
pub(crate) fn pass(text: &str) -> bool {
    let Some(mut words) = words::of_text(text) else {
        return false;
    };
    // SUPER's own rule: git may be told the folder to work in.
    if words.first().is_some_and(|name| name == "git") {
        match rules::git::without_folders(&words) {
            Some(behind) => words = behind,
            None => return false,
        }
    }
    let Some(entry) = tables().entry_for(&words) else {
        return false;
    };
    let arguments = &words[entry.key.len()..];
    let command = words[0].as_str();
    if entry.name == "git ls-remote" && !rules::git::ls_remote_takes(arguments) {
        return false;
    }
    let expands = |word: &String| {
        word.contains('$') || (word.contains('{') && (word.contains(',') || word.contains("..")))
    };
    if arguments.iter().any(expands) {
        return false;
    }
    if !apply(entry, command, arguments) {
        return false;
    }
    let shape_fits = match rules::whole_text(&entry.name) {
        Some(shape) => shape.is_match(text),
        None => {
            let breaks_a_line = GREP_FAMILY.contains(&command) && text.contains(['\n', '\r']);
            !text.contains('`') && !breaks_a_line
        }
    };
    // A command the file marks as having a rule of its own does not pass
    // without one.
    shape_fits
        && match rules::of_entry(&entry.name) {
            Some(rule) => rule(text, arguments),
            None => !entry.has_a_rule_of_its_own,
        }
}

/// A word that looks like an option where a value is expected.
fn looks_like_an_option(word: &str) -> bool {
    let mut characters = word.chars();
    characters.next() == Some('-')
        && characters
            .next()
            .is_some_and(|second| second.is_ascii_alphanumeric() || matches!(second, '_' | '-'))
}

/// Whether `value` is of the kind an option takes.
fn value_fits(value: &str, kind: Kind) -> bool {
    match kind {
        Kind::None => false,
        Kind::Number => !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()),
        Kind::Text => true,
        Kind::Character => value.chars().count() == 1,
        Kind::Braces => value == "{}",
        Kind::Eof => value == "EOF",
    }
}

/// Walks the words after the key from left to right against the entry's
/// list of options.
fn apply(entry: &Entry, command: &str, arguments: &[String]) -> bool {
    let lists = tables();
    let git = command == "git";
    let grep = GREP_FAMILY.contains(&command);
    let mut index = 0;
    while index < arguments.len() {
        let mut word = arguments[index].as_str();
        if word.is_empty() {
            index += 1;
            continue;
        }
        if entry.name == "xargs" && (!word.starts_with('-') || word == "--") {
            if word == "--"
                && let Some(next) = arguments.get(index + 1)
            {
                word = next;
            }
            return lists.xargs_may_run.contains(word);
        }
        if word == "--" {
            if entry.double_dash_ends_options {
                return true;
            }
            index += 1;
            continue;
        }
        if !(word.starts_with('-') && word.chars().count() >= 2) {
            if holds_placeholder(word) {
                return false;
            }
            index += 1;
            continue;
        }
        let (name, glued) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (word, None),
        };
        match entry.options.get(name).copied() {
            Some(Kind::None) => {
                if glued.is_some() {
                    return false;
                }
                index += 1;
            }
            Some(kind) => {
                let value = match glued {
                    Some(value) => {
                        index += 1;
                        value
                    }
                    None => {
                        let Some(next) = arguments.get(index + 1) else {
                            return false;
                        };
                        if looks_like_an_option(next) {
                            return false;
                        }
                        index += 2;
                        next.as_str()
                    }
                };
                if PLACEHOLDERS.iter().any(|mark| value.starts_with(mark)) {
                    return false;
                }
                if kind == Kind::Text && value.starts_with('-') {
                    let sort_downwards = git
                        && name == "--sort"
                        && value[1..].starts_with(|c: char| c.is_ascii_alphabetic());
                    if !sort_downwards {
                        return false;
                    }
                }
                if !value_fits(value, kind) {
                    return false;
                }
            }
            None => {
                if !unlisted_passes(entry, name, git, grep) {
                    return false;
                }
                index += 1;
            }
        }
    }
    true
}

/// An option that is not on the list as written: git's `-5`, a number glued
/// to an option of the grep family, or several options without a value in
/// one word.
fn unlisted_passes(entry: &Entry, name: &str, git: bool, grep: bool) -> bool {
    let digits = |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_digit());
    if git && digits(&name[1..]) {
        return true;
    }
    let cluster = !name.starts_with("--") && name.chars().count() > 2;
    if !cluster {
        return false;
    }
    if grep
        && let Some((option, number)) = name.split_at_checked(2)
        && digits(number)
        && matches!(entry.options.get(option), Some(Kind::Number | Kind::Text))
    {
        return true;
    }
    name.chars()
        .skip(1)
        .all(|letter| entry.options.get(&format!("-{letter}")) == Some(&Kind::None))
}

#[cfg(test)]
mod tests {
    use super::super::record::TRACKED_UNKNOWN;
    use super::*;

    fn list(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    /// Applies the list of the command the words start with.
    fn applied(words: &[&str]) -> bool {
        let words = list(words);
        let entry = tables()
            .entry_for(&words)
            .expect("the command has an entry");
        apply(entry, &words[0], &words[entry.key.len()..])
    }

    #[test]
    fn a_command_without_an_entry_does_not_pass() {
        assert!(pass("sort a.txt"));
        assert!(!pass("awk a.txt"));
        assert!(!pass("[ -f a.txt ]"));
    }

    #[test]
    fn an_option_before_a_git_subcommand_fits_no_key() {
        assert!(pass("git status --short"));
        assert!(!pass("git --no-pager status"));
    }

    #[test]
    fn git_may_be_told_its_folder_before_the_subcommand() {
        assert!(pass("git -C sub status --short"));
        assert!(pass("git -C . log --oneline -3"));
        assert!(pass("git -C sub -C 'deeper one' log"));
        // The subcommand is still looked up, and its options are checked.
        assert!(!pass("git -C sub push"));
        assert!(!pass("git -C sub log --output=out.txt"));
        // No other option passes in front of the subcommand, nor between
        // two folders.
        assert!(!pass("git -C sub --no-pager log"));
        assert!(!pass("git --no-pager -C sub log"));
        assert!(!pass("git -c core.pager=less -C sub log"));
        assert!(!pass("git -Csub log"));
        // A `-C` needs its folder, and a subcommand after it.
        assert!(!pass("git -C"));
        assert!(!pass("git -C sub"));
        assert!(!pass("git -C status"));
        // A folder the shell would put together when the line runs.
        assert!(!pass(r#"git -C "ab$(echo x)" status"#));
        assert!(!pass("git -C sub{a,b} status"));
    }

    #[test]
    fn a_word_the_shell_expands_does_not_pass() {
        assert!(pass("sort a.txt"));
        assert!(!pass("sort '$a'"));
        assert!(!pass("sort 'a{b,c}'"));
        assert!(!pass("sort 'a{1..3}'"));
        assert!(pass("sort 'a{b}'"));
    }

    #[test]
    fn a_backtick_in_the_text_does_not_pass() {
        assert!(pass("sort 'a b'"));
        assert!(!pass("sort 'a`b'"));
    }

    #[test]
    fn a_line_break_does_not_pass_in_the_grep_family() {
        assert!(pass("sort 'a\nb'"));
        assert!(!pass("grep 'a\nb' c.txt"));
        assert!(!pass("rg 'a\nb'"));
    }

    #[test]
    fn an_option_must_be_on_the_list() {
        assert!(applied(&["sort", "-r", "--unique", "a.txt"]));
        assert!(!applied(&["sort", "-o", "out.txt"]));
        assert!(!applied(&["sort", "--output=out.txt"]));
    }

    #[test]
    fn an_option_without_a_value_takes_none() {
        assert!(applied(&["sort", "--reverse"]));
        assert!(!applied(&["sort", "--reverse=1"]));
    }

    #[test]
    fn an_option_with_a_value_takes_the_next_word_or_what_follows_the_equals_sign() {
        assert!(applied(&["sort", "-k", "2"]));
        assert!(applied(&["sort", "--key=2"]));
        assert!(!applied(&["sort", "-k"]));
        assert!(!applied(&["sort", "-k", "-r"]));
        assert!(!applied(&["sort", "-k2"]));
    }

    #[test]
    fn a_value_is_of_the_kind_its_option_takes() {
        assert!(applied(&["sort", "--parallel", "4"]));
        assert!(!applied(&["sort", "--parallel", "x"]));
        assert!(applied(&["xargs", "-I", "{}", "echo"]));
        assert!(!applied(&["xargs", "-I", "x", "echo"]));
        assert!(applied(&["xargs", "-E", "EOF", "echo"]));
        assert!(!applied(&["xargs", "-E", "END", "echo"]));
        assert!(applied(&["xargs", "-d", ",", "echo"]));
        assert!(!applied(&["xargs", "-d", ",,", "echo"]));
    }

    #[test]
    fn a_text_value_does_not_start_with_a_dash() {
        assert!(applied(&["sort", "-t", ","]));
        assert!(!applied(&["sort", "-t", "-"]));
        assert!(!applied(&["sort", "--field-separator=-x"]));
        assert!(applied(&["git", "branch", "--sort=-committerdate"]));
        assert!(!applied(&["git", "branch", "--sort=-1"]));
        assert!(!applied(&["sort", "--sort=-x"]));
    }

    #[test]
    fn a_value_that_starts_with_a_placeholder_does_not_pass() {
        assert!(applied(&["sort", "-k", "2"]));
        assert!(!applied(&["sort", "-k", TRACKED_UNKNOWN]));
    }

    #[test]
    fn a_positional_with_a_placeholder_does_not_pass() {
        assert!(applied(&["sort", "a.txt"]));
        assert!(!applied(&["sort", &format!("a{TRACKED_UNKNOWN}")]));
    }

    #[test]
    fn options_without_a_value_may_share_a_word() {
        assert!(applied(&["sort", "-rn"]));
        assert!(!applied(&["sort", "-rk"]));
        assert!(!applied(&["sort", "-ro"]));
    }

    #[test]
    fn git_takes_a_dash_and_a_number() {
        assert!(applied(&["git", "log", "-5"]));
        assert!(!applied(&["sort", "-5"]));
    }

    #[test]
    fn the_grep_family_takes_a_number_glued_to_its_option() {
        assert!(applied(&["grep", "-A3", "x"]));
        assert!(applied(&["rg", "-C2", "x"]));
        assert!(!applied(&["grep", "-Ax", "x"]));
        assert!(!applied(&["git", "grep", "-A3", "x"]));
    }

    #[test]
    fn a_double_dash_ends_the_options_where_the_entry_honours_it() {
        assert!(applied(&["sort", "--", "-o", "out.txt"]));
        assert!(!applied(&["ps", "--", "-o", "pid"]));
        assert!(applied(&["ps", "--", "-f"]));
    }

    #[test]
    fn xargs_passes_in_front_of_a_command_it_may_run() {
        assert!(applied(&["xargs", "-n", "1", "wc", "--zzqq"]));
        assert!(applied(&["xargs", "--", "grep", "x"]));
        assert!(applied(&["xargs", "-0", "echo"]));
        assert!(!applied(&["xargs", "rm"]));
        assert!(!applied(&["xargs", "--", "rm"]));
        assert!(!applied(&["xargs", "--"]));
    }

    #[test]
    fn an_empty_word_is_skipped() {
        assert!(applied(&["sort", "", "-r"]));
    }
}
