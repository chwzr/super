//! The rules single commands have beyond the lists: what `find`, `printf`,
//! `jq`, docker and a test in double brackets may hold. The commands with
//! checked options have theirs in the modules below.

use regex::Regex;

use super::record::holds_placeholder;
use super::tables::tables;

mod entries;
pub(crate) mod git;
mod sed;

pub(crate) use entries::of_entry;

/// The shape the whole text of the entry `name` must have, if it has one.
/// Only `hostname` has: options alone, so no name can be set.
pub(crate) fn whole_text(name: &str) -> Option<&'static Regex> {
    (name == "hostname").then(|| regex!(r"^hostname(?:\s+(?:-[a-zA-Z]|--[a-zA-Z-]+))*\s*$"))
}

/// A whole number as the shell reads one: decimal with an optional minus,
/// hex `0x…`, or `N#…` with a base.
fn is_integer(word: &str) -> bool {
    regex!(r"^-?(?:0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z]+|[0-9]+)$").is_match(word)
}

/// The comparisons of a test that take a number on both sides.
const NUMBER_COMPARISONS: [&str; 6] = ["-eq", "-ne", "-lt", "-le", "-gt", "-ge"];

/// Whether both neighbours of every number comparison in `words` are whole
/// numbers.
fn comparisons_take_numbers(words: &[String]) -> bool {
    words.iter().enumerate().all(|(index, word)| {
        !NUMBER_COMPARISONS.contains(&word.as_str()) || {
            let number = |neighbour: Option<&String>| {
                neighbour.is_some_and(|word| is_integer(word) && !word.contains('['))
            };
            number(index.checked_sub(1).and_then(|before| words.get(before)))
                && number(words.get(index + 1))
        }
    })
}

/// A test in double brackets, by its words, the first of which is `[[`.
pub(crate) fn double_bracket(argv: &[String]) -> bool {
    comparisons_take_numbers(argv)
        && argv.iter().enumerate().all(|(index, word)| {
            if !matches!(word.as_str(), "-v" | "-R" | "-t") {
                return true;
            }
            let Some(operand) = argv.get(index + 1) else {
                return true;
            };
            !operand.contains('[')
                && !holds_placeholder(operand)
                && (word != "-t" || is_integer(operand))
        })
}

/// The tests of `find` that take one argument. The word after one of them
/// is not looked at.
const FIND_TESTS_WITH_AN_ARGUMENT: [&str; 46] = [
    "-name",
    "-iname",
    "-path",
    "-ipath",
    "-lname",
    "-ilname",
    "-regex",
    "-iregex",
    "-wholename",
    "-iwholename",
    "-samefile",
    "-newer",
    "-anewer",
    "-cnewer",
    "-mnewer",
    "-perm",
    "-user",
    "-group",
    "-uid",
    "-gid",
    "-size",
    "-type",
    "-xtype",
    "-fstype",
    "-inum",
    "-links",
    "-used",
    "-context",
    "-amin",
    "-cmin",
    "-mmin",
    "-atime",
    "-ctime",
    "-mtime",
    "-mindepth",
    "-maxdepth",
    "-printf",
    "-regextype",
    "-D",
    "-f",
    "-flags",
    "-Bnewer",
    "-Btime",
    "-Bmin",
    "-files0-from",
    "-xattrname",
];

/// `find`, by the words after it: no option that runs a command, deletes or
/// writes a file, and no word that is only known when the line runs.
pub(crate) fn find(arguments: &[String]) -> bool {
    let refused = |word: &str| {
        tables().find_refused_options.contains(word) || regex!(r"^-[dsx]+f$").is_match(word)
    };
    let mut index = 0;
    while index < arguments.len() {
        let word = arguments[index].as_str();
        if refused(word) || holds_placeholder(word) {
            return false;
        }
        index += 1;
        if regex!(r"^-(?:[EHLPXdsx]*D|f|[EHLPXdsx]*[EHLPX][EHLPXdsx]*f)$").is_match(word) {
            // The next word is this option's value: checked, but no test.
            if let Some(value) = arguments.get(index) {
                if refused(value) || holds_placeholder(value) {
                    return false;
                }
                index += 1;
            }
        } else if FIND_TESTS_WITH_AN_ARGUMENT.contains(&word)
            || regex!(r"^-newer[aBcm][aBcmt]$").is_match(word)
        {
            index += 1;
        }
    }
    true
}

/// `printf`, by the words after it: no option, a format that is written
/// out, and numbers only where the format converts to a number, since the
/// shell evaluates such an operand.
pub(crate) fn printf(arguments: &[String]) -> bool {
    let mut rest = arguments;
    if rest.first().is_some_and(|word| word == "--") {
        rest = &rest[1..];
    } else if rest.first().is_some_and(|word| word.starts_with('-')) {
        return false;
    }
    let Some((format, operands)) = rest.split_first() else {
        return true;
    };
    if holds_placeholder(format) || format.contains('$') {
        return false;
    }
    let conversions = format.replace("%%", "");
    if regex!(r"%[^a-zA-Z%]*\\[0-7x]").is_match(&conversions)
        || format.contains("\\u")
        || format.contains("\\U")
    {
        return false;
    }
    // Anything but `%b`, `%s`, `%c` and `%q` with written flags, width and
    // precision: a conversion to a number, a `*` in place of a width.
    let takes_numbers = conversions.match_indices('%').any(|(at, _)| {
        !regex!(r"^%[-+ #0']*[0-9]*(?:\.[0-9]*)?[bscq]").is_match(&conversions[at..])
    });
    !takes_numbers
        || operands.iter().all(|operand| {
            regex!(
                r"^(?:[-+]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?|[-+]?0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z@_]+)$"
            )
            .is_match(operand)
                && !operand.contains(['[', '`'])
                && !operand.contains("$(")
                && !holds_placeholder(operand)
        })
}

/// Whether a word of `jq` makes it read a program, a file or the
/// environment in a way the check does not follow.
pub(crate) fn jq_refuses(argv: &[String]) -> bool {
    argv.iter().any(|word| {
        holds_placeholder(word)
            || regex!(r"^-[a-zA-Z]*[fL]$").is_match(word)
            || regex!(r"^--(?:from-file|rawfile|slurpfile|argfile|run-tests|library-path)")
                .is_match(word)
            || regex!(r"\b(?:env|include|import)\b").is_match(word)
            || regex!(r"system\s*\(").is_match(word)
            || word.contains("$ENV")
    })
}

/// The options of docker that point it at another host, another setup or a
/// file, for the four docker commands on the lists.
const DOCKER_REFUSED: [&str; 15] = [
    "-H",
    "-c",
    "-r",
    "--host",
    "--context",
    "--config",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
    "--url",
    "--connection",
    "--identity",
    "--remote",
    "--module",
    "--out",
];

/// The arguments of `docker ps`, `docker images`, `docker logs` and
/// `docker inspect`.
pub(crate) fn docker(arguments: &[String]) -> bool {
    !arguments.iter().any(|word| {
        DOCKER_REFUSED.iter().any(|option| {
            word == option
                || word
                    .strip_prefix(option)
                    .is_some_and(|rest| rest.starts_with('=') || option.len() == 2)
        }) || (regex!(r"^-[a-zA-Z]{2,}$").is_match(word) && word.contains(['H', 'c', 'r']))
            || home_of_a_user(word)
            || holds_placeholder(word)
    })
}

/// A `~` the shell may expand in a value: at the start of the word or after
/// `=` or `:`, or in a word that also holds `{`.
pub(crate) fn home_of_a_user(word: &str) -> bool {
    regex!(r"(?:^|[=:])~").is_match(word) || (word.contains('~') && word.contains('{'))
}

#[cfg(test)]
mod tests {
    use super::super::record::TRACKED_UNKNOWN;
    use super::*;

    fn list(words: &str) -> Vec<String> {
        words.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn hostname_takes_options_only() {
        let shape = whole_text("hostname").expect("hostname has a shape");
        assert!(shape.is_match("hostname"));
        assert!(shape.is_match("hostname -f --long"));
        assert!(!shape.is_match("hostname newname"));
        assert!(!shape.is_match("hostname -F file"));
        assert!(whole_text("sort").is_none());
    }

    #[test]
    fn a_whole_number_has_one_of_three_shapes() {
        assert!(is_integer("12"));
        assert!(is_integer("-3"));
        assert!(is_integer("0x1F"));
        assert!(is_integer("2#101"));
        assert!(!is_integer("a"));
        assert!(!is_integer("1+1"));
        assert!(!is_integer(""));
    }

    #[test]
    fn a_test_in_double_brackets_refuses_what_the_shell_may_evaluate() {
        assert!(double_bracket(&list("[[ -f a.txt")));
        assert!(double_bracket(&list("[[ 1 -eq 2")));
        assert!(double_bracket(&list("[[ -v x")));
        assert!(!double_bracket(&list("[[ -v a[1]")));
        assert!(!double_bracket(&[
            "[[".to_string(),
            "-v".to_string(),
            TRACKED_UNKNOWN.to_string()
        ]));
        assert!(!double_bracket(&list("[[ -t x")));
        assert!(double_bracket(&list("[[ -t 1")));
        assert!(!double_bracket(&list("[[ x -eq 2")));
        assert!(!double_bracket(&list("[[ 1 -eq a[1]")));
    }

    #[test]
    fn find_refuses_options_that_act() {
        assert!(find(&list(". -name *.rs -type f")));
        assert!(!find(&list(". -delete")));
        assert!(!find(&list(". -exec rm {} ;")));
        assert!(!find(&list(". -fprint out.txt")));
        assert!(!find(&list("-xf .")));
    }

    #[test]
    fn find_does_not_look_at_the_argument_of_a_test() {
        assert!(find(&list(". -name -delete")));
        assert!(find(&[
            ".".to_string(),
            "-name".to_string(),
            TRACKED_UNKNOWN.to_string()
        ]));
        assert!(!find(&[".".to_string(), TRACKED_UNKNOWN.to_string()]));
        assert!(find(&list(". -newermt 2026-01-01")));
    }

    #[test]
    fn find_checks_the_value_of_a_bsd_option() {
        assert!(find(&list("-f . -name x")));
        assert!(!find(&list("-f -delete")));
        assert!(!find(&["-EHf".to_string(), TRACKED_UNKNOWN.to_string()]));
    }

    #[test]
    fn printf_takes_a_written_format_and_no_option() {
        assert!(printf(&list("%s\\n a")));
        assert!(printf(&list("-- %s a")));
        assert!(printf(&[]));
        assert!(!printf(&list("-v x %s a")));
        assert!(!printf(&list("a$b")));
        assert!(!printf(&[TRACKED_UNKNOWN.to_string()]));
        assert!(!printf(&list("\\u0041")));
    }

    #[test]
    fn printf_takes_numbers_only_where_the_format_converts_to_one() {
        assert!(printf(&list("%s a[1]")));
        assert!(printf(&list("%d 5")));
        assert!(printf(&list("%5.2f -1.5e3")));
        assert!(printf(&list("%x 0x1F")));
        assert!(!printf(&list("%d a[1]")));
        assert!(!printf(&list("%d x")));
        assert!(!printf(&list("%*s 5 x")));
        assert!(printf(&list("100%% a[1]")));
        assert!(printf(&list("%-5s x")));
        assert!(printf(&list("%10s|%.3s x y")));
        assert!(!printf(&list("%ld x")));
        assert!(!printf(&list("%s% x")));
    }

    #[test]
    fn jq_refuses_programs_from_disk_and_the_environment() {
        let refuses = |words: &str| jq_refuses(&list(words));
        assert!(!refuses("jq -r .name a.json"));
        assert!(refuses("jq -f prog.jq"));
        assert!(refuses("jq -nf prog.jq"));
        assert!(refuses("jq -L lib ."));
        assert!(refuses("jq --from-file=prog.jq"));
        assert!(refuses("jq --slurpfile a b ."));
        assert!(refuses("jq env"));
        assert!(refuses("jq .a|env.HOME"));
        assert!(!refuses("jq .environment"));
        assert!(refuses("jq $ENV.HOME"));
        assert!(refuses("jq system(1)"));
        assert!(refuses("jq include"));
    }

    #[test]
    fn docker_refuses_another_host_and_another_setup() {
        assert!(docker(&list("-a --format x")));
        assert!(!docker(&list("-H tcp://x")));
        assert!(!docker(&list("--host=tcp://x")));
        assert!(!docker(&list("--context x")));
        assert!(!docker(&list("-cx")));
        assert!(!docker(&list("-ac")));
        assert!(docker(&list("-aq")));
        assert!(!docker(&list("--filter=~x")));
        assert!(!docker(&list("x~{a}")));
        assert!(!docker(&[TRACKED_UNKNOWN.to_string()]));
    }
}
