//! What a command writes into the variables of the shell: `read`,
//! `printf -v`, `unset`, `cd` and the others that set a variable by a word
//! of theirs, and the settings that stay set after the command.

use tree_sitter::Node;

use super::names::steers_execution;
use super::record::{Refused, Setting, UNCERTAIN, holds_placeholder};
use super::variables::{Variables, is_name};
use super::walk::Walk;

/// The builtins the shells call special: a setting in front of one of them
/// stays set afterwards.
const SPECIAL_BUILTINS: [&str; 11] = [
    ":", "break", "continue", "return", "exit", "shift", "times", "set", "export", "readonly",
    "unset",
];

/// A word that assigns: `NAME=`, `NAME+=` or `NAME[…]=`.
pub(crate) fn assigned_name(word: &str) -> Option<&str> {
    regex!(r"^([A-Za-z_][A-Za-z0-9_]*)(?:\[[^\]]*\])?\+?=")
        .captures(word)
        .and_then(|found| found.get(1))
        .map(|name| name.as_str())
}

/// A word that assigns written text and nothing the shell expands:
/// `NAME=` or `NAME+=`, then letters, digits and `_ . , : / @ % + = -`.
pub(crate) fn assigns_plain_text(word: &str) -> bool {
    regex!(r"^[A-Za-z_][A-Za-z0-9_]*\+?=[A-Za-z0-9_.,:/@%+=-]*$").is_match(word)
        && !holds_placeholder(word)
}

/// How one command of the line is run, for the rule on its writes.
pub(crate) struct Run<'a> {
    pub argv: &'a [String],
    pub settings: &'a [Setting],
    /// Another command of the line came before this one, so what it takes
    /// away may or may not be gone afterwards.
    pub after_another: bool,
    /// A word of the command holds arithmetic, which can fail when the
    /// line runs and then leaves the command undone.
    pub can_fail: bool,
}

impl Walk<'_> {
    /// Marks in `variables` what the command writes, and adds the names it
    /// assigns to the names of the line. A command that writes a variable
    /// which steers the shell is refused, and so is a form the shells run
    /// differently.
    pub(crate) fn writes(
        &mut self,
        run: &Run<'_>,
        variables: &mut Variables,
    ) -> Result<(), Refused> {
        let argv = run.argv;
        // The names that join the names of the line, and those that are
        // only marked.
        let mut assigned: Vec<String> = Vec::new();
        let mut marked: Vec<&str> = Vec::new();
        // The words in front of the command that run it in another way.
        let mut at = 0;
        let mut wrapper: Option<&str> = None;
        let mut not_a_plain_run = false;
        while let Some(word) = argv.get(at).map(String::as_str) {
            let behind = |wrappers: &[&str]| wrapper.is_some_and(|last| wrappers.contains(&last));
            match word {
                "command" | "builtin" | "noglob" | "nocorrect" | "time" => {
                    if behind(&["builtin", "command"]) && !matches!(word, "builtin" | "command") {
                        // zsh runs the command behind `command noglob`,
                        // bash looks for a program of that name.
                        if word == "noglob" && !not_a_plain_run {
                            return Err(Refused);
                        }
                        not_a_plain_run = true;
                    }
                    at += 1;
                    while let Some(option) = argv.get(at)
                        && regex!(r"^-[-pvV]*$").is_match(option)
                    {
                        if option.contains(['v', 'V'])
                            || (word == "builtin" && option.contains('p'))
                        {
                            not_a_plain_run = true;
                        }
                        at += 1;
                    }
                    wrapper = Some(word);
                }
                "!" => {
                    if behind(&["builtin", "command"]) {
                        not_a_plain_run = true;
                    }
                    wrapper = None;
                    at += 1;
                }
                _ => {
                    if let Some(name) = assigned_name(word) {
                        if behind(&["builtin", "command", "noglob"]) {
                            // A value the shell may expand as a pattern.
                            if !assigns_plain_text(word) && !not_a_plain_run {
                                return Err(Refused);
                            }
                            not_a_plain_run = true;
                        }
                        assigned.push(name.to_string());
                        wrapper = None;
                        at += 1;
                        continue;
                    }
                    if behind(&["builtin", "command", "noglob"])
                        && !not_a_plain_run
                        && word != "["
                        && word.contains(['*', '?', '['])
                    {
                        return Err(Refused);
                    }
                    break;
                }
            }
        }
        let command = argv.get(at).map(String::as_str);
        let rest = argv.get(at + 1..).unwrap_or_default();
        match command {
            // Only settings: these are the assignments that last.
            None => assigned.extend(run.settings.iter().map(|setting| setting.name.clone())),
            Some("declare" | "typeset" | "local" | "export" | "readonly") => {
                let mut options = true;
                for operand in rest {
                    if options && operand == "--" {
                        options = false;
                        continue;
                    }
                    if options && operand.starts_with(['-', '+']) {
                        // zsh assigns to every name a pattern fits.
                        if operand.contains('m') {
                            return Err(Refused);
                        }
                        if operand.starts_with('-') {
                            continue;
                        }
                    }
                    if let Some((name, _)) = operand.split_once('=') {
                        assigned.push(name.strip_suffix('+').unwrap_or(name).to_string());
                    }
                }
            }
            Some("read") => {
                let names = self.read_writes(rest, variables)?;
                if names.is_empty() {
                    marked.push("REPLY");
                }
                assigned.extend(names);
            }
            Some("printf") => {
                let mut index = 0;
                while let Some(option) = rest.get(index) {
                    if option == "--" || !option.starts_with('-') {
                        break;
                    }
                    index += 1;
                    if option == "-v" {
                        assigned.extend(rest.get(index).cloned());
                        index += 1;
                    } else if let Some(name) = option.strip_prefix("-v") {
                        assigned.push(name.to_string());
                    }
                }
            }
            Some("getopts") => {
                let name = if rest.first().is_some_and(|first| first == "--") {
                    2
                } else {
                    1
                };
                assigned.extend(rest.get(name).cloned());
                marked.push("OPTARG");
                variables.mark_unknown("OPTIND");
            }
            Some("wait") => {
                let mut index = 0;
                while let Some(option) = rest.get(index) {
                    index += 1;
                    if let Some(letters) = option.strip_prefix('-')
                        && let Some((_, name)) = letters.split_once('p')
                    {
                        if !name.is_empty() {
                            assigned.push(name.to_string());
                        } else {
                            assigned.extend(rest.get(index).cloned());
                            index += 1;
                        }
                    }
                }
            }
            Some(name @ ("unset" | "unsetenv")) if !not_a_plain_run => {
                self.unset_writes(name == "unsetenv", rest, run, variables)?;
            }
            Some("print") => {
                let mut index = 0;
                while let Some(option) = rest.get(index) {
                    if option == "--" || option == "-" || !option.starts_with('-') {
                        break;
                    }
                    index += 1;
                    let letters = &option[1..];
                    if let Some((_, name)) = letters.split_once('v') {
                        if !name.is_empty() {
                            assigned.push(name.to_string());
                        } else {
                            assigned.extend(rest.get(index).cloned());
                            index += 1;
                        }
                    } else if letters.ends_with(['f', 'C', 'x', 'X', 'u']) {
                        index += 1;
                    }
                }
            }
            Some("set") => {
                let mut index = 0;
                while let Some(option) = rest.get(index) {
                    if option == "--" || !option.starts_with(['-', '+']) {
                        break;
                    }
                    index += 1;
                    if let Some((_, name)) = option[1..].split_once('A') {
                        if !name.is_empty() {
                            assigned.push(name.to_string());
                        } else {
                            assigned.extend(rest.get(index).cloned());
                        }
                        break;
                    }
                    if option.ends_with('o') {
                        index += 1;
                    }
                }
            }
            Some("mapfile" | "readarray") => {
                let mut any = false;
                let mut index = 0;
                while let Some(operand) = rest.get(index) {
                    index += 1;
                    if operand.starts_with('-') {
                        if matches!(
                            operand.as_str(),
                            "-d" | "-n" | "-O" | "-s" | "-u" | "-C" | "-c"
                        ) {
                            index += 1;
                        }
                        continue;
                    }
                    assigned.push(operand.clone());
                    any = true;
                }
                if !any {
                    marked.push("MAPFILE");
                }
            }
            Some(name @ ("cd" | "chdir" | "pushd" | "popd")) if !not_a_plain_run => {
                let stack = matches!(name, "pushd" | "popd");
                // The forms that change the list of folders and leave the
                // shell where it is.
                let stays = (stack
                    && rest
                        .iter()
                        .any(|operand| regex!(r"^-[A-Za-z]*n").is_match(operand)))
                    || (name == "popd"
                        && rest.iter().any(|operand| {
                            operand == "-0" || regex!(r"^\+0*[1-9]$").is_match(operand)
                        }));
                if !stays {
                    variables.mark_unknown("PWD");
                    variables.mark_unknown("OLDPWD");
                }
                if stack {
                    variables.mark_unknown("DIRSTACK");
                    variables.mark_unknown("dirstack");
                }
            }
            Some(_) => {}
        }
        // A setting in front of a special builtin stays set.
        if command.is_some_and(|name| SPECIAL_BUILTINS.contains(&name)) {
            assigned.extend(run.settings.iter().map(|setting| setting.name.clone()));
        }
        for name in assigned {
            if steers_execution(&name) {
                return Err(Refused);
            }
            variables.mark_unknown(&name);
            self.names.push(name);
        }
        for name in marked {
            variables.mark_unknown(name);
        }
        Ok(())
    }

    /// The names a `read` with these words sets. zsh reads some forms of
    /// its words differently from bash; such a word is refused when the
    /// line has dealt with its name before.
    fn read_writes(&self, rest: &[String], variables: &Variables) -> Result<Vec<String>, Refused> {
        let mut names = Vec::new();
        let mut options = true;
        let mut index = 0;
        while let Some(operand) = rest.get(index) {
            index += 1;
            if options && operand == "--" {
                options = false;
                continue;
            }
            if options && operand.starts_with('-') && operand.len() > 1 {
                if matches!(
                    operand.as_str(),
                    "-p" | "-d" | "-n" | "-N" | "-t" | "-u" | "-i"
                ) {
                    if let Some(value) = rest.get(index) {
                        if matches!(operand.as_str(), "-p" | "-t" | "-n") {
                            self.read_differs_in_zsh(value, false, variables)?;
                        }
                        index += 1;
                    }
                    continue;
                }
                let letters: Vec<char> = operand[1..].chars().collect();
                for (position, letter) in letters.iter().enumerate() {
                    let last = position + 1 == letters.len();
                    if matches!(letter, 'a' | 'A') {
                        let glued: String = letters[position + 1..].iter().collect();
                        let name = if last {
                            let next = rest.get(index).cloned();
                            index += 1;
                            next
                        } else {
                            Some(glued)
                        };
                        if let Some(name) = name {
                            self.read_differs_in_zsh(&name, true, variables)?;
                            names.push(name);
                        }
                        break;
                    }
                    if "pdnNtui".contains(*letter) {
                        if last && let Some(value) = rest.get(index) {
                            if "ptn".contains(*letter) {
                                self.read_differs_in_zsh(value, false, variables)?;
                            }
                            index += 1;
                        }
                        break;
                    }
                }
                continue;
            }
            self.read_differs_in_zsh(operand, true, variables)?;
            names.push(operand.clone());
        }
        Ok(names)
    }

    /// A word of `read` that zsh takes another way than bash: a name with
    /// `?prompt` or a subscript after it, or the value of `-p`, `-t` or
    /// `-n`, which zsh reads as a name. Refused when the line has assigned,
    /// unset or given a known value to that name before, since the two
    /// shells would then leave different values behind.
    fn read_differs_in_zsh(
        &self,
        operand: &str,
        is_a_name: bool,
        variables: &Variables,
    ) -> Result<(), Refused> {
        let Some(found) = regex!(r"^[A-Za-z_][A-Za-z0-9_]*").find(operand) else {
            return Ok(());
        };
        let name = found.as_str();
        let rest = &operand[found.end()..];
        let same_in_both = if is_a_name {
            rest.is_empty()
        } else {
            !rest.is_empty() && !rest.starts_with(['[', '?'])
        };
        let dealt_with = self.names.iter().any(|known| known == name)
            || self.set_or_unset.contains(name)
            || variables.knows(name);
        if same_in_both || !dealt_with {
            return Ok(());
        }
        Err(Refused)
    }

    /// An `unset` that is reached as a command, behind a wrapper or with
    /// its name in quotes.
    fn unset_writes(
        &mut self,
        environment_only: bool,
        rest: &[String],
        run: &Run<'_>,
        variables: &mut Variables,
    ) -> Result<(), Refused> {
        let mut function = false;
        let mut name_seen = false;
        for operand in rest {
            if operand.starts_with('-') {
                if name_seen || !matches!(operand.as_str(), "-f" | "-v") {
                    return Err(Refused);
                }
                function |= operand == "-f";
                continue;
            }
            // Anything but a name may expand as a pattern.
            if !is_name(operand) {
                return Err(Refused);
            }
            name_seen = true;
            if function || environment_only {
                if variables.get(operand).is_some_and(holds_placeholder) {
                    return Err(Refused);
                }
                continue;
            }
            if steers_execution(operand) || run.can_fail {
                return Err(Refused);
            }
            self.take_away(operand, run.after_another, variables);
        }
        Ok(())
    }

    /// Notes that the line took the variable `name` away. After another
    /// command the walk cannot tell whether it is gone.
    pub(crate) fn take_away(&mut self, name: &str, uncertain: bool, variables: &mut Variables) {
        variables.set(name, if uncertain { UNCERTAIN } else { "" });
        self.set_or_unset.insert(name.to_string());
    }

    /// Whether a redirect of a command reads a variable the same command
    /// sets. The shells differ on which value the redirect then gets. Only
    /// a command made of assignments is looked at: its settings, and words
    /// of the form `NAME=value` behind `time`, `coproc`, `!`, `-p` or `--`.
    pub(crate) fn redirect_reads_own_setting(
        &self,
        redirects: &[Node<'_>],
        argv: &[String],
        settings: &[Setting],
    ) -> bool {
        let mut names: Vec<&str> = settings
            .iter()
            .map(|setting| setting.name.as_str())
            .collect();
        let mut assigns = false;
        for word in argv {
            if let Some(name) = assigned_name(word) {
                names.push(name);
                assigns = true;
            } else if let Some(found) = regex!(r"^([A-Za-z_][A-Za-z0-9_]*)\[").captures(word) {
                // A subscript that goes on in the next word: the words
                // after it belong to it.
                if let Some(name) = found.get(1) {
                    names.push(name.as_str());
                }
                break;
            } else if !assigns && matches!(word.as_str(), "time" | "coproc" | "!" | "-p" | "--") {
                continue;
            } else {
                return false;
            }
        }
        !names.is_empty()
            && redirects.iter().any(|redirect| {
                matches!(redirect.kind(), "file_redirect" | "herestring_redirect")
                    && self.reads_one_of(*redirect, &names)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::record::TRACKED_UNKNOWN;
    use super::super::tree::{self, children};
    use super::super::walk::testing::{HOME, walked, walked_with};
    use super::*;

    /// What is left of `set` after the walk of `line`, and the names the
    /// line assigns.
    fn after(line: &str, set: &[(&str, &str)]) -> Result<(Variables, Vec<String>), Refused> {
        let parsed = tree::parse(line).expect("the line parses");
        let mut variables = Variables::default();
        for (name, value) in set {
            variables.set(name, *value);
        }
        let mut walk = Walk::new(line, HOME);
        walk.statement(parsed.root_node(), &mut variables, true)?;
        Ok((variables, walk.names))
    }

    fn names(line: &str) -> Vec<String> {
        after(line, &[]).expect("the walk follows the line").1
    }

    fn value(line: &str, name: &str) -> Option<String> {
        after(line, &[])
            .expect("the walk follows the line")
            .0
            .get(name)
            .map(str::to_string)
    }

    #[test]
    fn a_command_behind_command_and_noglob_is_refused() {
        assert!(walked("command echo hi").is_ok());
        assert!(walked("noglob echo hi").is_ok());
        assert!(walked("builtin command echo hi").is_ok());
        assert_eq!(walked("command noglob echo hi"), Err(Refused));
        assert_eq!(walked("builtin noglob echo hi"), Err(Refused));
        // Behind a lookup nothing runs.
        assert!(walked("command -v noglob echo").is_ok());
    }

    #[test]
    fn a_pattern_behind_a_wrapper_is_refused() {
        assert!(walked("command ls '*.txt'").is_ok());
        assert_eq!(walked("command 'l?'"), Err(Refused));
        assert_eq!(walked("noglob 'a[1]' x"), Err(Refused));
        assert!(walked("command '[' -f a ']'").is_ok());
        assert!(walked("command -v 'l?'").is_ok());
    }

    #[test]
    fn a_word_that_assigns_behind_a_wrapper_sets_its_name() {
        assert_eq!(names("command ZZQ=1 ls"), ["ZZQ"]);
        assert_eq!(
            value("command ZZQ=1 ls", "ZZQ").as_deref(),
            Some(TRACKED_UNKNOWN)
        );
        assert_eq!(walked("command ZZQ='a*' ls"), Err(Refused));
        assert_eq!(walked("command PATH=/x ls"), Err(Refused));
    }

    #[test]
    fn a_declaration_behind_a_wrapper_sets_the_names_it_assigns() {
        assert_eq!(names("command export -x ZZQ=1 B C+=2"), ["ZZQ", "C"]);
        assert_eq!(walked("command typeset -m 'ZZQ*'"), Err(Refused));
        assert_eq!(walked("command typeset +m x"), Err(Refused));
        assert_eq!(walked("command export IFS=x"), Err(Refused));
    }

    #[test]
    fn read_sets_its_names_or_its_reply() {
        assert_eq!(names("read a b"), ["a", "b"]);
        assert_eq!(value("read", "REPLY").as_deref(), Some(TRACKED_UNKNOWN));
        assert!(names("read").is_empty());
        assert_eq!(names("read -r -p 'x? ' a"), ["a"]);
        assert_eq!(names("read -ra arr"), ["arr"]);
        assert_eq!(names("read -aarr -t 3 b"), ["arr", "b"]);
        assert_eq!(names("read -rn 1 c"), ["c"]);
        assert_eq!(names("read -- -x"), ["-x"]);
        assert_eq!(walked("read IFS"), Err(Refused));
    }

    #[test]
    fn a_read_zsh_takes_another_way_is_refused_for_a_name_the_line_knows() {
        let known = [("x", "1")];
        // A name with a prompt or a subscript after it.
        assert!(walked("read 'x?go on'").is_ok());
        assert_eq!(walked_with("read 'x?go on'", &known), Err(Refused));
        assert_eq!(walked_with("read 'x[1]'", &known), Err(Refused));
        assert!(walked_with("read x", &known).is_ok());
        // The value of `-p` is a name for zsh.
        assert_eq!(walked_with("read -p x y", &known), Err(Refused));
        assert!(walked_with("read -p 'x y' z", &known).is_ok());
        assert!(walked_with("read -d x y", &known).is_ok());
        assert_eq!(walked_with("read -rp x y", &known), Err(Refused));
        assert_eq!(walked_with("read -t x", &known), Err(Refused));
    }

    #[test]
    fn a_name_counts_as_known_to_the_line_once_it_was_assigned_or_taken_away() {
        let nothing = Variables::default();
        let mut walk = Walk::new("", HOME);
        assert!(walk.read_differs_in_zsh("x?", true, &nothing).is_ok());
        walk.names.push("x".to_string());
        assert_eq!(walk.read_differs_in_zsh("x?", true, &nothing), Err(Refused));
        let mut unset = Variables::default();
        let mut walk = Walk::new("", HOME);
        walk.take_away("y", true, &mut unset);
        assert_eq!(unset.get("y"), Some(UNCERTAIN));
        assert_eq!(walk.read_differs_in_zsh("y", false, &unset), Err(Refused));
        assert!(walk.read_differs_in_zsh("z", false, &unset).is_ok());
    }

    #[test]
    fn printf_with_a_variable_to_write_sets_it() {
        assert_eq!(names("printf -v qq hi"), ["qq"]);
        assert_eq!(names("printf -vqq hi"), ["qq"]);
        assert!(names("printf '%s' -v qq").is_empty());
        assert_eq!(walked("printf -v OPTIND 1"), Err(Refused));
    }

    #[test]
    fn getopts_wait_print_set_and_mapfile_set_the_names_they_are_given() {
        assert_eq!(names("getopts ab: opt"), ["opt"]);
        assert_eq!(names("getopts -- ab: opt"), ["opt"]);
        assert_eq!(
            value("getopts ab: opt", "OPTIND").as_deref(),
            Some(TRACKED_UNKNOWN)
        );
        assert_eq!(
            value("getopts ab: opt", "OPTARG").as_deref(),
            Some(TRACKED_UNKNOWN)
        );
        assert_eq!(names("wait -n -p pid"), ["pid"]);
        assert_eq!(names("wait -ppid"), ["pid"]);
        assert_eq!(names("print -v out hi"), ["out"]);
        assert_eq!(names("print -rvout hi"), ["out"]);
        assert!(names("print -u 2 -v").is_empty());
        assert_eq!(names("set -A arr a b"), ["arr"]);
        assert_eq!(names("set -o pipefail -Aarr a"), ["arr"]);
        assert!(names("set -- -A arr").is_empty());
        assert_eq!(names("mapfile -t -n 3 lines"), ["lines"]);
        assert!(names("readarray -t").is_empty());
        assert_eq!(
            value("readarray -t", "MAPFILE").as_deref(),
            Some(TRACKED_UNKNOWN)
        );
    }

    #[test]
    fn a_change_of_folder_makes_the_folder_variables_unknown() {
        assert_eq!(value("cd sub", "PWD").as_deref(), Some(TRACKED_UNKNOWN));
        assert_eq!(value("cd sub", "OLDPWD").as_deref(), Some(TRACKED_UNKNOWN));
        assert!(names("cd sub").is_empty());
        assert_eq!(
            value("pushd sub", "DIRSTACK").as_deref(),
            Some(TRACKED_UNKNOWN)
        );
        assert_eq!(value("pushd -n sub", "PWD"), None);
        assert_eq!(
            value("pushd -n sub", "dirstack").as_deref(),
            Some(TRACKED_UNKNOWN)
        );
        assert_eq!(value("popd +2", "PWD"), None);
        assert_eq!(value("popd -0", "PWD"), None);
        assert_eq!(value("popd", "PWD").as_deref(), Some(TRACKED_UNKNOWN));
        // Behind a lookup nothing runs.
        assert_eq!(value("command -v cd", "PWD"), None);
    }

    #[test]
    fn an_unset_behind_a_wrapper_takes_its_names_away() {
        let (variables, _) = after("command unset x", &[("x", "1")]).expect("followed");
        assert_eq!(variables.get("x"), Some(""));
        let (variables, _) = after("ls; command unset x", &[("x", "1")]).expect("followed");
        assert_eq!(variables.get("x"), Some(UNCERTAIN));
        assert_eq!(walked("command unset -n x"), Err(Refused));
        assert_eq!(walked("command unset x -v"), Err(Refused));
        assert_eq!(walked("command unset 'a*'"), Err(Refused));
        assert_eq!(walked("command unset OPTIND"), Err(Refused));
        // A function, and a variable of the environment only.
        assert!(walked_with("command unset -f x", &[("x", "1")]).is_ok());
        assert_eq!(
            walked_with("command unset -f x", &[("x", TRACKED_UNKNOWN)]),
            Err(Refused)
        );
        assert!(walked("command -v unset 'a*'").is_ok());
    }

    #[test]
    fn a_setting_in_front_of_a_special_builtin_stays_set() {
        assert_eq!(names("ZZQ=1 :"), ["ZZQ"]);
        assert!(names("ZZQ=1 ls").is_empty());
        assert_eq!(walked("LANG=C :"), Err(Refused));
        assert!(walked("LANG=C ls").is_ok());
    }

    #[test]
    fn a_redirect_that_reads_what_its_own_command_sets_is_found() {
        let found = |line: &str, argv: &[&str], settings: &[&str]| {
            let parsed = tree::parse(line).expect("the line parses");
            let command = children(parsed.root_node())[0];
            let redirects: Vec<Node<'_>> = children(command)
                .into_iter()
                .filter(|part| part.kind().ends_with("_redirect"))
                .collect();
            let argv: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
            let settings: Vec<Setting> = settings
                .iter()
                .map(|name| Setting {
                    name: name.to_string(),
                    value: "1".to_string(),
                    append: false,
                })
                .collect();
            Walk::new(line, HOME).redirect_reads_own_setting(&redirects, &argv, &settings)
        };
        // The grammar gives a command for these lines; the words are what
        // the walk would have read.
        let line = "time <<< \"ab$qq\"";
        assert!(found(line, &["time", "qq=1"], &[]));
        assert!(found(line, &["qq[1]=2"], &[]));
        assert!(found(line, &["qq[1", "x"], &[]));
        assert!(found(line, &[], &["qq"]));
        assert!(!found(line, &["time", "zz=1"], &[]));
        // A command that does more than assign is not looked at.
        assert!(!found(line, &["cat"], &["qq"]));
        assert!(!found(line, &["qq=1", "time"], &[]));
        assert!(!found("time ls", &["qq=1"], &[]));
    }
}
