//! Names of variables the shell treats in a way of its own, and the tests
//! on the form of a name.

use super::variables::{ENVIRONMENT_SETS, NUMBER_VARIABLES, SHELL_CHANGES};

/// Names that change what the shell loads or runs, compared in lower case.
const CHANGES_LOADING: [&str; 38] = [
    "path",
    "home",
    "dirstack",
    "tmpprefix",
    "bash_env",
    "env",
    "cdpath",
    "globignore",
    "shell",
    "fpath",
    "bash_loadables_path",
    "module_path",
    "manpath",
    "mailpath",
    "readnullcmd",
    "nullcmd",
    "histfile",
    "zdotdir",
    "functions",
    "commands",
    "aliases",
    "galiases",
    "saliases",
    "bash_cmds",
    "bash_aliases",
    "execignore",
    "bash_source_path",
    "lang",
    "language",
    "lc_all",
    "lc_ctype",
    "lc_collate",
    "lc_messages",
    "lc_numeric",
    "lc_time",
    "histchars",
    "textdomain",
    "textdomaindir",
];

/// Names the shell fills in by itself for the script that runs. An
/// assignment to one of them stays visible as a command of its own.
pub(crate) const SHELL_OWNED: [&str; 13] = [
    "BASHOPTS",
    "BASH_VERSINFO",
    "EUID",
    "PPID",
    "SHELLOPTS",
    "UID",
    "FUNCNAME",
    "GROUPS",
    "BASH_ARGC",
    "BASH_ARGV",
    "BASH_LINENO",
    "BASH_SOURCE",
    "BASHPID",
];

/// Whether an assignment to `name` changes how the shell finds or runs
/// commands: the search paths, the start files, the tables of functions
/// and aliases, the locale, and what a loader reads.
pub(crate) fn changes_loading(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    CHANGES_LOADING.contains(&lower.as_str())
        || lower.starts_with("ld_")
        || lower.starts_with("dyld_")
        || lower.starts_with("bash_func_")
}

/// Whether `name` steers how the shell runs what follows: it changes what
/// gets loaded, it splits words or prints a trace, or the shell evaluates
/// what is assigned to it.
pub(crate) fn steers_execution(name: &str) -> bool {
    changes_loading(name)
        || matches!(name, "IFS" | "PS4" | "PROMPT4")
        || NUMBER_VARIABLES.contains(&name)
}

/// Whether a `for` loop may not use `name` as its variable: the loop would
/// assign to it on every pass without any of the checks an assignment
/// gets.
pub(crate) fn refused_as_loop_variable(name: &str) -> bool {
    matches!(name, "PS4" | "IFS" | "BASH_ARGV0")
        || SHELL_OWNED.contains(&name)
        || changes_loading(name)
        || NUMBER_VARIABLES.contains(&name)
        || ENVIRONMENT_SETS.contains(&name)
        || SHELL_CHANGES.contains(&name)
}

/// The name of a function as the shells take it after an option for
/// functions: a letter or `_`, then letters, digits, `_`, `.`, `:` and `-`.
pub(crate) fn is_function_name(name: &str) -> bool {
    regex!(r"^[A-Za-z_][A-Za-z0-9_.:-]*$").is_match(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_changes_what_gets_loaded_is_found_in_any_case() {
        assert!(changes_loading("PATH"));
        assert!(changes_loading("path"));
        assert!(changes_loading("LC_ALL"));
        assert!(changes_loading("LD_PRELOAD"));
        assert!(changes_loading("DYLD_ZZQ"));
        assert!(changes_loading("BASH_FUNC_x"));
        assert!(!changes_loading("ZZQ"));
        assert!(!changes_loading("TZ"));
    }

    #[test]
    fn a_name_that_steers_execution_adds_the_number_variables_and_the_prompts() {
        assert!(steers_execution("IFS"));
        assert!(steers_execution("PS4"));
        assert!(steers_execution("OPTIND"));
        assert!(steers_execution("MANPATH"));
        assert!(!steers_execution("PWD"));
        assert!(!steers_execution("ZZQ"));
    }

    #[test]
    fn a_loop_variable_must_be_a_name_the_shell_leaves_alone() {
        assert!(!refused_as_loop_variable("f"));
        assert!(!refused_as_loop_variable("TERM"));
        for name in [
            "IFS", "PS4", "LINENO", "_", "REPLY", "MANPATH", "PATH", "HOME", "PWD", "UID", "PS1",
            "FUNCNAME",
        ] {
            assert!(refused_as_loop_variable(name), "{name}");
        }
    }

    #[test]
    fn a_function_name_may_hold_dots_colons_and_dashes() {
        assert!(is_function_name("a.b:c-d"));
        assert!(is_function_name("_x"));
        assert!(!is_function_name("1a"));
        assert!(!is_function_name("a b"));
        assert!(!is_function_name(""));
    }
}
