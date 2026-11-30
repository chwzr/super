//! The rules of the git commands with checked options.

use super::home_of_a_user;
use crate::tools::read_only::record::holds_placeholder;

/// The options whose value is a format or a key git may expand.
const FORMAT_OPTIONS: [&str; 4] = ["--format", "--pretty", "--sort", "--group"];

/// The names of git's own formats. Another bare name could be a format
/// that git's settings define.
const BUILT_IN_FORMATS: [&str; 7] = [
    "oneline", "short", "medium", "full", "fuller", "email", "raw",
];

/// The words of a git command without the folders it is told to work in:
/// every `-C <folder>` directly after `git` is taken out, so that the
/// subcommand is looked up as if git ran in that folder. Nothing comes back
/// when a `-C` has no folder after it. No other option may stand in front
/// of the subcommand, so `git --no-pager log` keeps its words and fits no
/// entry.
pub(crate) fn without_folders(words: &[String]) -> Option<Vec<String>> {
    let mut rest = words.get(1..).unwrap_or_default();
    while let [option, after @ ..] = rest {
        if option != "-C" {
            break;
        }
        let (folder, after) = after.split_first()?;
        if !folder_is_written_out(folder) {
            return None;
        }
        rest = after;
    }
    Some(words.iter().take(1).chain(rest).cloned().collect())
}

/// A folder for `-C` is one word the shell takes as written: it holds
/// nothing that is only known when the line runs and nothing the shell
/// expands into several words.
fn folder_is_written_out(folder: &str) -> bool {
    !holds_placeholder(folder)
        && !folder.contains('$')
        && !(folder.contains('{') && (folder.contains(',') || folder.contains("..")))
}

/// The format check: no placeholder that makes git verify a signature,
/// which runs a program, and a format that is written out.
pub(crate) fn format_passes(arguments: &[String]) -> bool {
    if arguments.iter().any(|word| {
        regex!(r"%[-+ ]?G").is_match(word)
            || word.contains("%(signature")
            || word.contains("%(*signature")
    }) {
        return false;
    }
    for (index, word) in arguments.iter().enumerate() {
        let (name, value) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (word.as_str(), arguments.get(index + 1).map(String::as_str)),
        };
        if !FORMAT_OPTIONS.contains(&name) {
            continue;
        }
        let Some(value) = value else {
            continue;
        };
        if home_of_a_user(value) || holds_placeholder(value) || value.contains("signature") {
            return false;
        }
        if matches!(name, "--format" | "--pretty")
            && !value.is_empty()
            && !value.contains('%')
            && !value.starts_with("format:")
            && !value.starts_with("tformat:")
            && !BUILT_IN_FORMATS.contains(&value)
        {
            return false;
        }
    }
    true
}

/// `git diff`: a submodule is only named, never read by a program of its
/// own.
pub(crate) fn diff(arguments: &[String]) -> bool {
    let short_submodules = arguments
        .iter()
        .take_while(|word| *word != "--")
        .any(|word| word == "--submodule=short");
    arguments.iter().all(|word| {
        if word == "--submodule" || word.starts_with("--submodule=") {
            return word == "--submodule=short";
        }
        if word == "--ignore-submodules" || word.starts_with("--ignore-submodules=") {
            return word == "--ignore-submodules=all"
                || (word == "--ignore-submodules=dirty" && short_submodules);
        }
        true
    })
}

/// `git reflog`: showing only.
pub(crate) fn reflog(arguments: &[String]) -> bool {
    let shows = arguments
        .first()
        .is_none_or(|first| first.starts_with('-') || first == "show" || first == "list");
    shows
        && !arguments.iter().any(|word| {
            matches!(
                word.as_str(),
                "expire" | "delete" | "exists" | "drop" | "write"
            )
        })
}

/// What `git ls-remote` may be followed by: options only, so it never
/// takes the name or the address of a remote. A value an option takes is
/// written with `=`; as a word of its own it would count as a name.
pub(crate) fn ls_remote_takes(arguments: &[String]) -> bool {
    let mut index = 0;
    while let Some(word) = arguments.get(index) {
        index += 1;
        if word == "-o" || word == "--server-option" || word.starts_with("--server-option=") {
            return false;
        }
        if word == "--" {
            return index == arguments.len();
        }
        if word == "-" || !word.starts_with('-') {
            return false;
        }
    }
    true
}

/// `git remote show`: one plain name, with `-n` so the remote is not
/// asked.
pub(crate) fn remote_show(arguments: &[String]) -> bool {
    let split = arguments
        .iter()
        .position(|word| word == "--")
        .unwrap_or(arguments.len());
    let (before, after) = arguments.split_at(split);
    let names: Vec<&String> = before
        .iter()
        .filter(|word| *word != "-n")
        .chain(after.iter().skip(1))
        .collect();
    before.iter().any(|word| word == "-n")
        && names.len() == 1
        && regex!(r"^[a-zA-Z0-9_][a-zA-Z0-9_-]*$").is_match(names[0])
}

/// `git remote`: listing only.
pub(crate) fn remote(arguments: &[String]) -> bool {
    arguments
        .iter()
        .all(|word| word == "-v" || word == "--verbose")
}

/// The walk over the words of `git tag` and `git branch`: a positional
/// names a tag or a branch to make, unless the command lists.
fn lists_only(arguments: &[String], with_a_value: &[&str], after_merged: bool) -> bool {
    let mut listing = false;
    let mut options_ended = false;
    let mut before: Option<&str> = None;
    let mut index = 0;
    while let Some(word) = arguments.get(index) {
        index += 1;
        if options_ended {
            if !listing {
                return false;
            }
            continue;
        }
        if word == "--" {
            options_ended = true;
            before = None;
            continue;
        }
        if word.starts_with('-') {
            if word == "-l"
                || word == "--list"
                || (!word.starts_with("--") && !word.contains('=') && word.contains('l'))
            {
                listing = true;
            }
            if with_a_value.contains(&word.as_str()) {
                index += 1;
                before = None;
            } else {
                before = Some(word);
            }
            continue;
        }
        let merged = after_merged && matches!(before, Some("--merged" | "--no-merged"));
        if !listing && !merged {
            return false;
        }
        before = None;
    }
    true
}

/// `git tag`: listing only.
pub(crate) fn tag(arguments: &[String]) -> bool {
    format_passes(arguments)
        && lists_only(
            arguments,
            &[
                "--contains",
                "--no-contains",
                "--merged",
                "--no-merged",
                "--points-at",
                "--sort",
                "--format",
                "-n",
            ],
            false,
        )
}

/// `git branch`: listing only.
pub(crate) fn branch(arguments: &[String]) -> bool {
    format_passes(arguments)
        && lists_only(
            arguments,
            &["--contains", "--no-contains", "--points-at", "--sort"],
            true,
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::read_only::record::TRACKED_UNKNOWN;

    fn list(words: &str) -> Vec<String> {
        words.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn the_folders_git_is_told_to_work_in_are_taken_out() {
        let behind = |words: &str| without_folders(&list(words));
        assert_eq!(behind("git -C sub status"), Some(list("git status")));
        assert_eq!(behind("git -C a -C b log -3"), Some(list("git log -3")));
        assert_eq!(behind("git status -C sub"), Some(list("git status -C sub")));
        assert_eq!(
            behind("git --no-pager -C sub log"),
            Some(list("git --no-pager -C sub log"))
        );
        assert_eq!(behind("git -C"), None);
        assert_eq!(behind("git -C sub -C"), None);
        let unknown = vec![
            "git".to_string(),
            "-C".to_string(),
            format!("ab{TRACKED_UNKNOWN}"),
            "status".to_string(),
        ];
        assert_eq!(without_folders(&unknown), None);
        assert_eq!(behind("git -C $QZX status"), None);
        assert_eq!(behind("git -C a{b,c} status"), None);
    }

    #[test]
    fn a_format_must_not_verify_a_signature() {
        assert!(format_passes(&list("--format=%H")));
        assert!(!format_passes(&list("--format=%G?")));
        assert!(!format_passes(&list("--format=%-GS")));
        assert!(!format_passes(&list("--pretty=%(signature)")));
        assert!(!format_passes(&list("--format %(*signature:grade)")));
        assert!(!format_passes(&list("--sort=signature")));
    }

    #[test]
    fn a_format_is_written_out() {
        assert!(format_passes(&list("--pretty=oneline")));
        assert!(format_passes(&list("--pretty format:x")));
        assert!(format_passes(&list("--format=")));
        assert!(!format_passes(&list("--pretty=mine")));
        assert!(!format_passes(&list("--format mine")));
        assert!(format_passes(&list("--sort=mine")));
        assert!(!format_passes(&list("--format=~x%H")));
        assert!(!format_passes(&list("--group=a:~x")));
        assert!(!format_passes(&[format!("--format=%H{TRACKED_UNKNOWN}")]));
    }

    #[test]
    fn git_diff_names_submodules_only() {
        assert!(diff(&list("--stat HEAD~1")));
        assert!(diff(&list("--submodule=short")));
        assert!(!diff(&list("--submodule")));
        assert!(!diff(&list("--submodule=log")));
        assert!(diff(&list("--ignore-submodules=all")));
        assert!(!diff(&list("--ignore-submodules")));
        assert!(!diff(&list("--ignore-submodules=dirty")));
        assert!(diff(&list("--submodule=short --ignore-submodules=dirty")));
        assert!(!diff(&list(
            "--ignore-submodules=dirty -- --submodule=short"
        )));
    }

    #[test]
    fn git_reflog_shows_only() {
        assert!(reflog(&[]));
        assert!(reflog(&list("show HEAD")));
        assert!(reflog(&list("-n 5")));
        assert!(!reflog(&list("expire --all")));
        assert!(!reflog(&list("HEAD")));
        assert!(!reflog(&list("show delete")));
    }

    #[test]
    fn git_ls_remote_takes_options_only() {
        assert!(ls_remote_takes(&list("--heads --sort=version:refname")));
        assert!(!ls_remote_takes(&list("--heads --sort version:refname")));
        assert!(ls_remote_takes(&list("--tags --")));
        assert!(!ls_remote_takes(&list("origin")));
        assert!(!ls_remote_takes(&list("--heads -- origin")));
        assert!(!ls_remote_takes(&list("-")));
        assert!(!ls_remote_takes(&list("-o x")));
        assert!(!ls_remote_takes(&list("--server-option=x")));
    }

    #[test]
    fn git_remote_show_takes_one_name_and_does_not_ask_the_remote() {
        assert!(remote_show(&list("-n origin")));
        assert!(remote_show(&list("-n -- origin")));
        assert!(!remote_show(&list("origin")));
        assert!(!remote_show(&list("-n")));
        assert!(!remote_show(&list("-n origin other")));
        assert!(!remote_show(&list("-n https://example.com/x.git")));
    }

    #[test]
    fn git_remote_lists_only() {
        assert!(remote(&[]));
        assert!(remote(&list("-v")));
        assert!(!remote(&list("add origin x")));
    }

    #[test]
    fn git_tag_takes_a_name_only_when_it_lists() {
        assert!(tag(&[]));
        assert!(tag(&list("-l v*")));
        assert!(tag(&list("--list v1 v2")));
        assert!(tag(&list("--contains HEAD")));
        assert!(tag(&list("-n 5")));
        assert!(!tag(&list("v1")));
        assert!(!tag(&list("v1 -l")));
        assert!(!tag(&list("-- v1")));
        assert!(tag(&list("-l -- v1")));
    }

    #[test]
    fn git_branch_takes_a_name_only_when_it_lists_or_after_merged() {
        assert!(branch(&[]));
        assert!(branch(&list("-a")));
        assert!(branch(&list("--list feature*")));
        assert!(branch(&list("--merged main")));
        assert!(branch(&list("--no-merged main")));
        assert!(branch(&list("--contains HEAD")));
        assert!(!branch(&list("feature")));
        assert!(!branch(&list("-v feature")));
        assert!(!branch(&list("--merged -- main")));
        assert!(!branch(&list("--merged main other")));
    }
}
