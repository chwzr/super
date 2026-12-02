//! The rules of the commands with checked options, beyond their lists.

use super::{comparisons_take_numbers, docker, git, is_integer, sed};
use crate::tools::read_only::record::holds_placeholder;

/// The rule of a command with checked options: it gets the command's text
/// and the words after the key, and says whether they pass.
pub(crate) type Rule = fn(&str, &[String]) -> bool;

/// The rule the entry `name` has beyond its list of options, if any.
pub(crate) fn of_entry(name: &str) -> Option<Rule> {
    let rule: Rule = match name {
        "git diff" => |_, arguments| git::diff(arguments),
        "git log" | "git show" | "git shortlog" | "git rev-list" | "git for-each-ref" => {
            |_, arguments| git::format_passes(arguments)
        }
        "git reflog" => |_, arguments| git::reflog(arguments),
        "git ls-remote" => {
            |_, arguments| git::ls_remote_takes(arguments) && git::format_passes(arguments)
        }
        "git remote show" => |_, arguments| git::remote_show(arguments),
        "git remote" => |_, arguments| git::remote(arguments),
        "git tag" => |_, arguments| git::tag(arguments),
        "git branch" => |_, arguments| git::branch(arguments),
        "sed" => sed::passes,
        "man" => |_, arguments| man(arguments),
        "help" => |_, arguments| help(arguments),
        "ps" => |_, arguments| ps(arguments),
        "date" => |_, arguments| date(arguments),
        "which" => |_, arguments| which(arguments),
        "lsof" => |_, arguments| lsof(arguments),
        "tput" => |_, arguments| tput(arguments),
        "ss" => |_, arguments| ss(arguments),
        "docker logs" | "docker inspect" => |_, arguments| docker(arguments),
        "test" => |_, arguments| test(arguments),
        _ => return None,
    };
    Some(rule)
}

/// `test` with its words: the shell may evaluate the operand of `-v`, `-R`
/// and of a number comparison, and `-a` and `-o` join tests the list does
/// not follow.
fn test(arguments: &[String]) -> bool {
    !arguments
        .iter()
        .any(|word| matches!(word.as_str(), "-v" | "-R" | "-a" | "-o") || word.contains('['))
        && comparisons_take_numbers(arguments)
        && arguments.iter().enumerate().all(|(index, word)| {
            word != "-t"
                || arguments
                    .get(index + 1)
                    .is_some_and(|descriptor| is_integer(descriptor))
        })
}

/// `man`: the section it takes is plain, and no positional names a file it
/// would render.
fn man(arguments: &[String]) -> bool {
    let keyword_options = ["-k", "-f", "--apropos", "--whatis"];
    let mut index = 0;
    while let Some(word) = arguments.get(index) {
        if word == "--" || word == "-" || !word.starts_with('-') {
            break;
        }
        let section = match word.as_str() {
            "-S" | "-s" => {
                index += 1;
                arguments.get(index).map(String::as_str)
            }
            _ => word
                .strip_prefix("-S=")
                .or_else(|| word.strip_prefix("-s=")),
        };
        if section.is_some_and(|section| !regex!(r"^[A-Za-z0-9:,]+$").is_match(section)) {
            return false;
        }
        index += 1;
    }
    let keyword_mode = arguments
        .iter()
        .take_while(|word| *word != "--")
        .any(|word| {
            keyword_options.contains(&word.as_str())
                || regex!(r"^-[a-zA-Z]*[kf][a-zA-Z]*$").is_match(word)
        });
    let first = index.min(arguments.len());
    let first = if arguments.get(first).is_some_and(|word| word == "--") {
        first + 1
    } else {
        first
    };
    arguments.iter().enumerate().skip(first).all(|(at, word)| {
        if holds_placeholder(word) || (keyword_mode && word.starts_with('-')) {
            return false;
        }
        let after_keyword_option = arguments[..at]
            .iter()
            .any(|before| keyword_options.contains(&before.as_str()));
        after_keyword_option || !word.contains(['/', '\\', '~'])
    })
}

/// `help`: no argument that could name a file.
fn help(arguments: &[String]) -> bool {
    !arguments
        .iter()
        .any(|word| word.contains(['~', '/', '\\']) || holds_placeholder(word))
}

/// `ps`: the BSD form with `e` shows the environment of every process.
fn ps(arguments: &[String]) -> bool {
    if arguments
        .iter()
        .any(|word| !word.starts_with('-') && word.contains(['e', 'E']))
    {
        return false;
    }
    let cluster_with_e = arguments
        .iter()
        .any(|word| regex!(r"^-[a-zA-Z]*e[a-zA-Z]*$").is_match(word));
    if !cluster_with_e {
        return true;
    }
    let known = arguments
        .iter()
        .all(|word| word == "--forest" || regex!(r"^-[AacdeFfjlwHLTm]+$").is_match(word));
    let threads_and_trees: usize = arguments
        .iter()
        .map(|word| {
            if word == "--forest" {
                1
            } else {
                word.chars()
                    .filter(|letter| matches!(letter, 'H' | 'L' | 'T' | 'm'))
                    .count()
            }
        })
        .sum();
    known && threads_and_trees <= 1
}

/// `date`: a positional is a format, so it starts with `+`. A positional
/// without it would set the clock.
fn date(arguments: &[String]) -> bool {
    let mut index = 0;
    while let Some(word) = arguments.get(index) {
        index += 1;
        if matches!(
            word.as_str(),
            "-d" | "--date" | "-r" | "--reference" | "--rfc-3339"
        ) {
            index += 1;
        } else if !word.starts_with('-') && !word.starts_with('+') {
            return false;
        }
    }
    true
}

/// `which`: its options are plain, and no word is only known when the line
/// runs.
fn which(arguments: &[String]) -> bool {
    !arguments.iter().any(|word| holds_placeholder(word))
        && arguments
            .iter()
            .take_while(|word| *word != "--")
            .filter(|word| word.starts_with('-'))
            .all(|word| regex!(r"^(?:-[a-zA-Z]+|--[a-z-]+)$").is_match(word))
}

/// An address of `lsof -i` that names a host: `@host` with a letter in the
/// part before `:`.
fn names_a_host(word: &str) -> bool {
    word.split_once('@').is_some_and(|(_, address)| {
        address
            .split(':')
            .next()
            .unwrap_or_default()
            .contains(|c: char| c.is_ascii_alphabetic())
    })
}

/// `lsof`: no host that would be looked up, no mount file, and no option
/// with a value glued on in a way the list cannot follow.
fn lsof(arguments: &[String]) -> bool {
    for (index, word) in arguments.iter().enumerate() {
        if word.starts_with("+m") || holds_placeholder(word) {
            return false;
        }
        if regex!(r"^-[a-zA-Z]*i").is_match(word) && names_a_host(word) {
            return false;
        }
        if regex!(r"^-[a-zA-Z]*i$").is_match(word)
            && arguments
                .get(index + 1)
                .is_some_and(|address| address.contains('~') || names_a_host(address))
        {
            return false;
        }
        if regex!(r"^-[a-zA-Z]*[^a-zA-Z]").is_match(word) {
            return false;
        }
        if word.starts_with('+')
            && !regex!(r"^\+(?:[DEMdew]|c[0-9]*|f[cfgGn]*|[Lr][0-9]*)?$").is_match(word)
        {
            return false;
        }
        if regex!(r"^-[a-zA-Z]*[LSor][0-9]+[^0-9]").is_match(word) {
            return false;
        }
    }
    true
}

/// The capabilities of `tput` that change the terminal or send it a
/// program.
const TPUT_REFUSED: [&str; 24] = [
    "init", "reset", "rs1", "rs2", "rs3", "is1", "is2", "is3", "iprog", "if", "rf", "clear",
    "flash", "mc0", "mc4", "mc5", "mc5i", "mc5p", "pfkey", "pfloc", "pfx", "pfxl", "smcup",
    "rmcup",
];

/// `tput`: no capabilities read from its input, and none that changes the
/// terminal.
fn tput(arguments: &[String]) -> bool {
    let mut index = 0;
    while let Some(word) = arguments.get(index) {
        index += 1;
        if word == "-T" {
            index += 1;
        } else if word.starts_with('-') {
            if !word.starts_with("--") && word.contains('S') {
                return false;
            }
        } else if TPUT_REFUSED.contains(&word.as_str()) {
            return false;
        }
    }
    true
}

/// The words of a filter of `ss`.
const SS_KEYWORDS: [&str; 19] = [
    "dst",
    "src",
    "dport",
    "sport",
    "and",
    "or",
    "not",
    "eq",
    "ne",
    "ge",
    "le",
    "gt",
    "lt",
    "autobound",
    "state",
    "exclude",
    "dev",
    "fwmark",
    "cgroup",
];

/// The words of a filter of `ss` that take the next piece as their value.
const SS_KEYWORDS_WITH_A_VALUE: [&str; 7] = [
    "state", "exclude", "dport", "sport", "dev", "fwmark", "cgroup",
];

/// `ss`: its filter holds keywords and numeric addresses only, so no name
/// is looked up.
fn ss(arguments: &[String]) -> bool {
    let mut positionals = Vec::new();
    let mut options_ended = false;
    let mut index = 0;
    while let Some(word) = arguments.get(index) {
        index += 1;
        if options_ended || !word.starts_with('-') {
            positionals.push(word.as_str());
        } else if word == "--" {
            options_ended = true;
        } else if matches!(
            word.as_str(),
            "-f" | "--family" | "-A" | "--query" | "--socket"
        ) {
            index += 1;
        }
    }
    if positionals.iter().any(|word| word.contains('~')) {
        return false;
    }
    let filter = positionals.join(" ");
    let mut pieces = filter
        .split(|c: char| c.is_whitespace() || "()=!<>&|,".contains(c))
        .filter(|piece| !piece.is_empty());
    while let Some(piece) = pieces.next() {
        if SS_KEYWORDS.contains(&piece) {
            if SS_KEYWORDS_WITH_A_VALUE.contains(&piece) {
                pieces.next();
            }
            continue;
        }
        let late_letter = piece.contains(|c: char| matches!(c.to_ascii_lowercase(), 'g'..='z'));
        let hex_letter = piece.contains(|c: char| matches!(c.to_ascii_lowercase(), 'a'..='f'));
        if late_letter || (hex_letter && (piece.contains('.') || !piece.contains(':'))) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::read_only::record::TRACKED_UNKNOWN;
    use crate::tools::read_only::tables::tables;

    fn list(words: &str) -> Vec<String> {
        words.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn every_entry_the_file_marks_has_a_rule_and_no_other() {
        for entry in &tables().checked_options {
            assert_eq!(
                of_entry(&entry.name).is_some(),
                entry.has_a_rule_of_its_own,
                "{}",
                entry.name
            );
        }
    }

    #[test]
    fn test_refuses_what_the_shell_may_evaluate() {
        assert!(test(&list("-f a.txt")));
        assert!(test(&list("1 -eq 2")));
        assert!(test(&list("-t 1")));
        assert!(!test(&list("-v x")));
        assert!(!test(&list("-R x")));
        assert!(!test(&list("-f a -a -f b")));
        assert!(!test(&list("-f a -o -f b")));
        assert!(!test(&list("-f a[1]")));
        assert!(!test(&list("x -eq 2")));
        assert!(!test(&list("1 -lt")));
        assert!(!test(&list("-t x")));
    }

    #[test]
    fn man_takes_a_plain_section_and_no_file() {
        assert!(man(&list("ls")));
        assert!(man(&list("-s 3 printf")));
        assert!(man(&list("-S 1:8 ls")));
        assert!(!man(&list("-s ../x ls")));
        assert!(!man(&list("-S=a/b ls")));
        assert!(!man(&list("./page.1")));
        assert!(!man(&list("~/page.1")));
        assert!(!man(&["ls".to_string(), TRACKED_UNKNOWN.to_string()]));
    }

    #[test]
    fn man_in_keyword_mode_takes_words_and_no_option_after_them() {
        assert!(man(&list("-k a/b")));
        assert!(man(&list("--apropos a/b")));
        assert!(!man(&list("-k word -P")));
        assert!(!man(&list("-ak a/b")));
        assert!(man(&list("-ak word")));
    }

    #[test]
    fn help_takes_no_path() {
        assert!(help(&list("cd")));
        assert!(help(&list("-d cd")));
        assert!(!help(&list("a/b")));
        assert!(!help(&list("~")));
    }

    #[test]
    fn ps_refuses_the_form_that_shows_environments() {
        assert!(ps(&list("aux")));
        assert!(ps(&list("-f -u x")));
        assert!(!ps(&list("e")));
        assert!(!ps(&list("auxe")));
        assert!(!ps(&list("-f axE")));
    }

    #[test]
    fn ps_with_e_in_an_option_takes_few_other_options() {
        assert!(ps(&list("-ef")));
        assert!(ps(&list("-e --forest")));
        assert!(ps(&list("-eH")));
        assert!(!ps(&list("-eH -L")));
        assert!(!ps(&list("-e -u x")));
        assert!(!ps(&list("-eH --forest")));
    }

    #[test]
    fn date_takes_a_format_and_no_other_positional() {
        assert!(date(&list("+%Y-%m-%d")));
        assert!(date(&list("-u +%s")));
        assert!(date(&list("-d tomorrow")));
        assert!(date(&list("--date=tomorrow +%s")));
        assert!(!date(&list("010112002026")));
        assert!(!date(&list("-u 010112002026")));
    }

    #[test]
    fn which_takes_plain_options() {
        assert!(which(&list("-a ls")));
        assert!(which(&list("--skip-alias ls")));
        assert!(!which(&list("-a=1 ls")));
        assert!(!which(&list("--Skip ls")));
        assert!(which(&list("ls -- -a=1")));
        assert!(!which(&["ls".to_string(), TRACKED_UNKNOWN.to_string()]));
    }

    #[test]
    fn lsof_refuses_a_host_and_a_mount_file() {
        assert!(lsof(&list("-i :8080")));
        assert!(lsof(&list("-i @127.0.0.1:80")));
        assert!(lsof(&list("-nP -p 1")));
        assert!(!lsof(&list("-i @example.com:80")));
        assert!(!lsof(&list("-i@example.com")));
        assert!(!lsof(&list("-i ~x")));
        assert!(!lsof(&list("+m file")));
        assert!(!lsof(&[TRACKED_UNKNOWN.to_string()]));
    }

    #[test]
    fn lsof_refuses_values_glued_on_in_ways_the_list_cannot_follow() {
        assert!(lsof(&list("+D sub")));
        assert!(lsof(&list("+c15")));
        assert!(lsof(&list("+fg")));
        assert!(lsof(&list("+r2")));
        assert!(!lsof(&list("+x")));
        assert!(!lsof(&list("+fx")));
        assert!(!lsof(&list("-p1")));
        assert!(!lsof(&list("-r5m")));
        assert!(!lsof(&list("-- --zzqq")));
    }

    #[test]
    fn tput_refuses_what_changes_the_terminal() {
        assert!(tput(&list("cols")));
        assert!(tput(&list("-T xterm colors")));
        assert!(tput(&list("-T reset cols")));
        assert!(!tput(&list("reset")));
        assert!(!tput(&list("clear")));
        assert!(!tput(&list("-S")));
        assert!(!tput(&list("-xS")));
    }

    #[test]
    fn ss_takes_numeric_addresses_in_its_filter() {
        assert!(ss(&list("-tln")));
        assert!(ss(&list("-t state listening")));
        assert!(ss(&list("dst 10.0.0.1")));
        assert!(ss(&list("dst [::1]:80")));
        assert!(ss(&list("-f inet dport = :22")));
        assert!(ss(&list("( dport = :22 or sport = :22 )")));
        assert!(!ss(&list("dst example.com")));
        assert!(!ss(&list("dst cafe")));
        assert!(!ss(&list("dst ~x")));
    }

    #[test]
    fn ss_reads_every_word_after_a_double_dash_as_its_filter() {
        assert!(ss(&list("--zzqq")));
        assert!(!ss(&list("-- --zzqq")));
        assert!(ss(&list("-- dport = :22")));
    }
}
