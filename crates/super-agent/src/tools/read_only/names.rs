//! Names of variables the shell treats in a way of its own, and the tests
//! on the form of a name.

use super::variables::NUMBER_VARIABLES;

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
}
