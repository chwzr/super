//! The variables a line sets, as far as the walk can follow them, and what
//! a `$name` stands for.

use std::collections::HashMap;

use tree_sitter::Node;

use super::length;
use super::record::{
    NESTED_OUTPUT, Refused, Setting, TRACKED_UNKNOWN, UNCERTAIN, holds_placeholder,
};
use super::tree::children;
use super::walk::Walk;

/// The most text the values of variables may put into the words of one
/// line, in UTF-16 code units. Past it the walk gives up.
const MAX_SPLICED: usize = 65_536;

/// Names the shell changes by itself. What the line assigned to one of
/// them says nothing about its value later on.
pub(crate) const SHELL_CHANGES: [&str; 57] = [
    "_",
    "RANDOM",
    "SECONDS",
    "LINENO",
    "BASH_COMMAND",
    "FUNCNAME",
    "EPOCHSECONDS",
    "EPOCHREALTIME",
    "SRANDOM",
    "BASHPID",
    "BASH_MONOSECONDS",
    "BASH_TRAPSIG",
    "HISTCMD",
    "ERRNO",
    "REPLY",
    "reply",
    "PIPESTATUS",
    "pipestatus",
    "BASH_SOURCE",
    "DIRSTACK",
    "GROUPS",
    "BASH_ARGV",
    "BASH_ARGC",
    "BASH_SUBSHELL",
    "BASH_LINENO",
    "BASH_ARGV0",
    "BASH_REMATCH",
    "MATCH",
    "match",
    "MBEGIN",
    "MEND",
    "mbegin",
    "mend",
    "OPTARG",
    "OPTIND",
    "argv",
    "FIGNORE",
    "fignore",
    "PSVAR",
    "psvar",
    "WATCH",
    "watch",
    "HISTCHARS",
    "histchars",
    "PS1",
    "PROMPT",
    "prompt",
    "PS2",
    "PROMPT2",
    "PS3",
    "PROMPT3",
    "PS4",
    "PROMPT4",
    "RPS1",
    "RPROMPT",
    "RPS2",
    "RPROMPT2",
];

/// Names taken as set by the environment of every shell.
pub(crate) const ENVIRONMENT_SETS: [&str; 20] = [
    "HOME",
    "PWD",
    "OLDPWD",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "HOSTNAME",
    "UID",
    "EUID",
    "PPID",
    "RANDOM",
    "SECONDS",
    "LINENO",
    "TMPDIR",
    "BASH_VERSION",
    "BASHPID",
    "SHLVL",
    "HISTFILE",
    "IFS",
];

/// The names of the variables the shell reads as numbers: what is assigned
/// to one of them is evaluated.
pub(crate) const NUMBER_VARIABLES: [&str; 42] = [
    "RANDOM",
    "SECONDS",
    "LINENO",
    "OPTIND",
    "MAILCHECK",
    "HISTCMD",
    "SRANDOM",
    "EPOCHSECONDS",
    "EPOCHREALTIME",
    "BASHPID",
    "BASH_MONOSECONDS",
    "BASH_TRAPSIG",
    "COLUMNS",
    "LINES",
    "SHLVL",
    "ERRNO",
    "TMOUT",
    "HISTSIZE",
    "SAVEHIST",
    "TRY_BLOCK_ERROR",
    "TRY_BLOCK_INTERRUPT",
    "KEYTIMEOUT",
    "LISTMAX",
    "LOGCHECK",
    "PERIOD",
    "FUNCNEST",
    "UID",
    "EUID",
    "GID",
    "EGID",
    "REPORTTIME",
    "REPORTMEMORY",
    "DIRSTACKSIZE",
    "BAUD",
    "ZLE_RPROMPT_INDENT",
    "MBEGIN",
    "MEND",
    "PPID",
    "ARGC",
    "ZSH_SUBSHELL",
    "TTYIDLE",
    "status",
];

/// Whether the shell changes the variable `name` by itself.
fn shell_changes(name: &str) -> bool {
    SHELL_CHANGES.contains(&name)
}

/// A value the shell takes as a number without evaluating anything: `0`, or
/// up to eighteen digits that do not start with `0`.
fn plain_number(value: &str) -> bool {
    value == "0"
        || (!value.is_empty()
            && value.len() <= 18
            && !value.starts_with('0')
            && value.chars().all(|c| c.is_ascii_digit()))
}

/// Whether `name` is a number variable and `value` is more than a plain
/// number, so that the shell would evaluate it when it assigns.
pub(crate) fn unsafe_number(name: &str, value: &str) -> bool {
    NUMBER_VARIABLES.contains(&name)
        && (value.contains('[')
            || value.contains('`')
            || value.contains("$(")
            || holds_placeholder(value)
            || !plain_number(value))
}

/// Whether `name` can be the name of a variable: a letter or `_`, then
/// letters, digits and `_`.
pub(crate) fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().enumerate().all(|(index, c)| {
            c == '_' || c.is_ascii_alphabetic() || (index > 0 && c.is_ascii_digit())
        })
}

/// The variables the line has set so far, by name. A value is the text the
/// line assigned, or it holds a placeholder for what is only known when the
/// line runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Variables {
    values: HashMap<String, String>,
}

impl Variables {
    /// The value of `name`, when the line has set it.
    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    /// Sets `name` to `value`.
    pub(crate) fn set(&mut self, name: &str, value: impl Into<String>) {
        self.values.insert(name.to_string(), value.into());
    }

    /// Takes `name` out of the map, as if the line had never set it.
    pub(crate) fn remove(&mut self, name: &str) {
        self.values.remove(name);
    }

    /// How many names the line has set so far.
    pub(crate) fn len(&self) -> usize {
        self.values.len()
    }

    /// How long the values of all names are together, in bytes.
    pub(crate) fn text_length(&self) -> usize {
        self.values.values().map(String::len).sum()
    }

    /// The names the line has set so far.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }

    /// Whether the line has set `name` to a text the walk knows: a value
    /// without a placeholder.
    pub(crate) fn knows(&self, name: &str) -> bool {
        self.get(name)
            .is_some_and(|value| !holds_placeholder(value))
    }

    /// Notes that `name` is set to something the walk does not know. A
    /// name that may or may not be set stays that way.
    pub(crate) fn mark_unknown(&mut self, name: &str) {
        if self
            .get(name)
            .is_some_and(|value| value.contains(UNCERTAIN))
        {
            return;
        }
        self.set(name, TRACKED_UNKNOWN);
    }

    /// Takes an assignment into the map. `only_mark` is for an assignment
    /// that follows another command of the line: its value is not trusted,
    /// only that the name is set.
    ///
    /// An append to a name the line has not set changes nothing. A second,
    /// different written value does not replace the first: the name is then
    /// set to something unknown.
    pub(crate) fn record(&mut self, assignment: &Setting, only_mark: bool) {
        let name = assignment.name.as_str();
        if only_mark {
            self.mark_unknown(name);
            return;
        }
        let old = self.get(name).map(str::to_string);
        if assignment.append && old.is_none() {
            return;
        }
        if let Some(old) = &old
            && *old != assignment.value
            && !assignment.append
            && !holds_placeholder(&assignment.value)
        {
            self.mark_unknown(name);
            return;
        }
        if assignment.append {
            let joined = format!("{}{}", old.unwrap_or_default(), assignment.value);
            self.set(name, joined);
        } else {
            self.set(name, assignment.value.clone());
        }
    }

    /// Takes back what a branch, a loop body or the last stage of a
    /// pipeline did on its own copy of this map. A name both have with
    /// different values is set to something unknown here, and so is a name
    /// the copy no longer has. A name only the copy has is not taken over.
    pub(crate) fn merge_back(&mut self, branch: &Variables) {
        let changed: Vec<String> = self
            .values
            .iter()
            .filter(|(name, value)| branch.get(name) != Some(value.as_str()))
            .map(|(name, _)| name.clone())
            .collect();
        for name in changed {
            self.mark_unknown(&name);
        }
    }

    /// After a command or a branch that worked on this map: every name
    /// whose value is no longer what it was in `before`, and every name
    /// that is gone, may or may not be set from here on.
    pub(crate) fn doubt_what_changed_since(&mut self, before: &Variables) {
        let changed: Vec<String> = self
            .values
            .iter()
            .filter(|(name, value)| before.get(name) != Some(value.as_str()))
            .map(|(name, _)| name.clone())
            .chain(
                before
                    .values
                    .keys()
                    .filter(|name| !self.values.contains_key(*name))
                    .cloned(),
            )
            .collect();
        for name in changed {
            self.set(&name, UNCERTAIN);
        }
    }
}

/// Where a `$name` stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Position {
    /// On its own or glued to a word: the shell splits its value into
    /// words and expands file patterns in it.
    Bare,
    /// Inside double quotes, or as the value of an assignment.
    Quoted,
}

/// Whether the shell would split `value` into words or expand it when it
/// stands outside quotes.
fn splits_or_expands(value: &str) -> bool {
    value.is_empty() || value.contains([' ', '\t', '\n', '*', '?', '['])
}

impl<'source> Walk<'source> {
    /// The name a `$name` node reads, and whether it is a special
    /// parameter such as `$?` or `$1`.
    ///
    /// The grammar gives a parameter made of digits as a plain name; it
    /// counts as special here, since no variable has such a name. Inside
    /// double quotes the grammar also gives a `$` with a blank after it as
    /// a `$name` whose name starts with that blank; such a node reads no
    /// name.
    pub(crate) fn name_read(&self, node: Node<'_>) -> Option<(&'source str, bool)> {
        let parts = children(node);
        let name = parts
            .iter()
            .find(|part| part.kind() == "variable_name")
            .or_else(|| {
                parts
                    .iter()
                    .find(|part| part.kind() == "special_variable_name")
            })?;
        let dollar = parts.first().filter(|part| part.kind() == "$")?;
        let text = self.text(*name);
        if dollar.end_byte() != name.start_byte() || text.starts_with(char::is_whitespace) {
            return None;
        }
        let digits = !text.is_empty() && text.chars().all(|c| c.is_ascii_digit());
        Some((text, name.kind() == "special_variable_name" || digits))
    }

    /// The text of a node the grammar gives as a `$name` although it is a
    /// `$` with a blank and a plain word after it, as in `"$ 5"`: the
    /// shell takes that as written.
    pub(crate) fn dollar_and_blank(&self, node: Node<'_>) -> Option<&'source str> {
        let parts = children(node);
        let [dollar, name] = parts[..] else {
            return None;
        };
        let written = dollar.kind() == "$"
            && name.kind() == "variable_name"
            && dollar.end_byte() == name.start_byte()
            && regex!(r"^[ \t]+[A-Za-z0-9_]+$").is_match(self.text(name));
        written.then(|| self.text(node).trim_start())
    }

    /// What the `$name` at `node` stands for, or a refusal when the walk
    /// cannot know.
    ///
    /// A variable the line has set gives the value it was set to. Of the
    /// variables the line has not set, `HOME` gives the user's home folder,
    /// and inside quotes a name every environment sets and the parameters
    /// `$?`, `$$`, `$!`, `$#`, `$-` and `$0`, `$1`, … stand for something
    /// unknown. Everything else is refused.
    pub(crate) fn variable(
        &mut self,
        node: Node<'_>,
        variables: &Variables,
        position: Position,
    ) -> Result<String, Refused> {
        let (name, special) = self.name_read(node).ok_or(Refused)?;
        let quoted = position == Position::Quoted;
        if let Some(value) = variables.get(name) {
            self.spliced += length(value);
            if self.spliced > MAX_SPLICED {
                return Err(Refused);
            }
            if value.contains(UNCERTAIN) {
                return Err(Refused);
            }
            if shell_changes(name) {
                return if quoted && ENVIRONMENT_SETS.contains(&name) && name != "BASHPID" {
                    Ok(TRACKED_UNKNOWN.to_string())
                } else {
                    Err(Refused)
                };
            }
            if holds_placeholder(value) {
                if !quoted {
                    return Err(Refused);
                }
                if value != TRACKED_UNKNOWN && value != NESTED_OUTPUT {
                    self.uses_assigned_value = true;
                }
                return Ok(value.to_string());
            }
            if !quoted && splits_or_expands(value) {
                return Err(Refused);
            }
            self.uses_assigned_value = true;
            return Ok(value.to_string());
        }
        if name == "HOME" {
            if !quoted && splits_or_expands(self.home) {
                return Err(Refused);
            }
            return Ok(self.home.to_string());
        }
        if quoted && ENVIRONMENT_SETS.contains(&name) {
            return Ok(TRACKED_UNKNOWN.to_string());
        }
        let known_parameter = matches!(name, "?" | "$" | "!" | "#" | "0" | "-")
            || (!name.is_empty() && name.chars().all(|c| c.is_ascii_digit()));
        if quoted && special && known_parameter {
            // The id of the last job in the background, on a line that has
            // sent nothing there yet: the shell gives nothing for it.
            if name == "!" && !self.background_seen {
                self.uses_assigned_value = true;
                self.reads_unset_job_id = true;
            }
            return Ok(TRACKED_UNKNOWN.to_string());
        }
        Err(Refused)
    }

    /// Reads one assignment, `NAME=value` or `NAME+=value`, into its name,
    /// its value and whether it appends.
    pub(crate) fn assignment(
        &mut self,
        node: Node<'_>,
        variables: &Variables,
    ) -> Result<Setting, Refused> {
        let mut name = None;
        let mut append = false;
        let mut value = String::new();
        for part in children(node) {
            match part.kind() {
                "variable_name" => name = Some(self.text(part).to_string()),
                "=" => {}
                "+=" => append = true,
                "command_substitution" => {
                    self.nested(part, variables)?;
                    value = NESTED_OUTPUT.to_string();
                }
                "simple_expansion" => value = self.variable(part, variables, Position::Quoted)?,
                _ => value = self.value(part, variables)?,
            }
        }
        let name = name.ok_or(Refused)?;
        // The shell would run a word with another kind of name as a
        // command, and may expand a `~` when it assigns.
        if !is_name(&name) || name == "IFS" || value.contains('~') {
            return Err(Refused);
        }
        if matches!(name.as_str(), "PS4" | "PROMPT4") {
            let harmless = |c: char| {
                c.is_ascii_alphanumeric()
                    || matches!(c, ' ' | '_' | '+' | ':' | '.' | '/' | '=' | '[' | ']' | '-')
            };
            if append
                || holds_placeholder(&value)
                || !without_braced_names(&value).chars().all(harmless)
            {
                return Err(Refused);
            }
        }
        Ok(Setting {
            name,
            value,
            append,
        })
    }
}

/// `text` with every `${NAME}` taken out.
fn without_braced_names(text: &str) -> String {
    let mut rest = text;
    let mut plain = String::new();
    while let Some(start) = rest.find("${") {
        let inner = &rest[start + 2..];
        let name = inner
            .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
            .unwrap_or(inner.len());
        let named = name > 0
            && !inner.starts_with(|c: char| c.is_ascii_digit())
            && inner[name..].starts_with('}');
        if named {
            plain.push_str(&rest[..start]);
            rest = &inner[name + 1..];
        } else {
            plain.push_str(&rest[..start + 2]);
            rest = inner;
        }
    }
    plain.push_str(rest);
    plain
}

#[cfg(test)]
mod tests {
    use super::super::tree;
    use super::*;

    fn setting(name: &str, value: &str, append: bool) -> Setting {
        Setting {
            name: name.to_string(),
            value: value.to_string(),
            append,
        }
    }

    fn map(pairs: &[(&str, &str)]) -> Variables {
        let mut variables = Variables::default();
        for (name, value) in pairs {
            variables.set(name, *value);
        }
        variables
    }

    /// What the first argument of `echo <word>` gives as a `$name`, with
    /// the flag "uses an assigned value".
    fn read(
        word: &str,
        variables: &Variables,
        position: Position,
    ) -> (Result<String, Refused>, bool) {
        read_at(word, variables, position, "/Users/tester")
    }

    fn read_at(
        word: &str,
        variables: &Variables,
        position: Position,
        home: &str,
    ) -> (Result<String, Refused>, bool) {
        let source = format!("echo {word}");
        let parsed = tree::parse(&source).expect("the line parses");
        let command = children(parsed.root_node())[0];
        let node = children(command)[1];
        assert_eq!(node.kind(), "simple_expansion");
        let mut walk = Walk::new(&source, home);
        let value = walk.variable(node, variables, position);
        (value, walk.uses_assigned_value)
    }

    /// The assignment in front of `<assignment> ls`.
    fn assigned(text: &str, variables: &Variables) -> Result<Setting, Refused> {
        let source = format!("{text} ls");
        let parsed = tree::parse(&source).expect("the line parses");
        let command = children(parsed.root_node())[0];
        let node = children(command)[0];
        assert_eq!(node.kind(), "variable_assignment");
        Walk::new(&source, "/Users/tester").assignment(node, variables)
    }

    #[test]
    fn a_variable_the_line_set_gives_its_value_and_is_noted() {
        let variables = map(&[("x", "a.txt")]);
        assert_eq!(
            read("$x", &variables, Position::Bare),
            (Ok("a.txt".to_string()), true)
        );
        assert_eq!(
            read("$y", &variables, Position::Bare),
            (Err(Refused), false)
        );
    }

    #[test]
    fn a_bare_variable_whose_value_the_shell_would_split_is_refused() {
        for value in ["", "a b", "a\tb", "a\nb", "*.txt", "a?", "a[1]"] {
            let variables = map(&[("x", value)]);
            assert_eq!(read("$x", &variables, Position::Bare).0, Err(Refused));
            assert_eq!(
                read("$x", &variables, Position::Quoted).0,
                Ok(value.to_string())
            );
        }
    }

    #[test]
    fn a_variable_that_may_not_be_set_is_refused() {
        let variables = map(&[("x", UNCERTAIN)]);
        assert_eq!(read("$x", &variables, Position::Quoted).0, Err(Refused));
        assert_eq!(read("$x", &variables, Position::Bare).0, Err(Refused));
    }

    #[test]
    fn a_variable_with_an_unknown_value_passes_inside_quotes_only() {
        let unknown = map(&[("x", TRACKED_UNKNOWN)]);
        assert_eq!(read("$x", &unknown, Position::Bare).0, Err(Refused));
        assert_eq!(
            read("$x", &unknown, Position::Quoted),
            (Ok(TRACKED_UNKNOWN.to_string()), false)
        );
        let mixed = map(&[("x", &format!("a{NESTED_OUTPUT}"))]);
        assert_eq!(
            read("$x", &mixed, Position::Quoted),
            (Ok(format!("a{NESTED_OUTPUT}")), true)
        );
    }

    #[test]
    fn a_name_the_shell_changes_by_itself_is_not_trusted() {
        let variables = map(&[("REPLY", "a"), ("RANDOM", "4"), ("BASHPID", "7")]);
        assert_eq!(read("$REPLY", &variables, Position::Quoted).0, Err(Refused));
        assert_eq!(
            read("$RANDOM", &variables, Position::Quoted),
            (Ok(TRACKED_UNKNOWN.to_string()), false)
        );
        assert_eq!(read("$RANDOM", &variables, Position::Bare).0, Err(Refused));
        assert_eq!(
            read("$BASHPID", &variables, Position::Quoted).0,
            Err(Refused)
        );
        let last = map(&[("RPROMPT2", "a")]);
        assert_eq!(read("$RPROMPT2", &last, Position::Quoted).0, Err(Refused));
    }

    #[test]
    fn home_gives_the_users_home_folder() {
        let nothing = Variables::default();
        assert_eq!(
            read("$HOME", &nothing, Position::Bare),
            (Ok("/Users/tester".to_string()), false)
        );
        assert_eq!(
            read_at("$HOME", &nothing, Position::Bare, "/Users/a b").0,
            Err(Refused)
        );
        assert_eq!(
            read_at("$HOME", &nothing, Position::Quoted, "/Users/a b").0,
            Ok("/Users/a b".to_string())
        );
        assert_eq!(
            read_at("$HOME", &nothing, Position::Bare, "").0,
            Err(Refused)
        );
    }

    #[test]
    fn a_name_of_the_environment_is_unknown_inside_quotes_and_refused_outside() {
        let nothing = Variables::default();
        assert_eq!(
            read("$PWD", &nothing, Position::Quoted),
            (Ok(TRACKED_UNKNOWN.to_string()), false)
        );
        assert_eq!(read("$PWD", &nothing, Position::Bare).0, Err(Refused));
        assert_eq!(read("$QZX", &nothing, Position::Quoted).0, Err(Refused));
    }

    #[test]
    fn some_special_parameters_are_unknown_inside_quotes() {
        let nothing = Variables::default();
        for parameter in ["$?", "$$", "$#", "$-", "$0", "$1", "$12"] {
            assert_eq!(
                read(parameter, &nothing, Position::Quoted),
                (Ok(TRACKED_UNKNOWN.to_string()), false),
                "{parameter}"
            );
            assert_eq!(
                read(parameter, &nothing, Position::Bare).0,
                Err(Refused),
                "{parameter}"
            );
        }
        for parameter in ["$@", "$*", "$_"] {
            assert_eq!(
                read(parameter, &nothing, Position::Quoted).0,
                Err(Refused),
                "{parameter}"
            );
        }
    }

    #[test]
    fn the_id_of_a_job_the_line_never_started_counts_as_an_assigned_value() {
        let nothing = Variables::default();
        assert_eq!(
            read("$!", &nothing, Position::Quoted),
            (Ok(TRACKED_UNKNOWN.to_string()), true)
        );
        let source = "echo $!";
        let parsed = tree::parse(source).expect("the line parses");
        let node = children(children(parsed.root_node())[0])[1];
        let mut walk = Walk::new(source, "/Users/tester");
        walk.background_seen = true;
        assert_eq!(
            walk.variable(node, &nothing, Position::Quoted),
            Ok(TRACKED_UNKNOWN.to_string())
        );
        assert!(!walk.uses_assigned_value);
        assert!(!walk.reads_unset_job_id);
    }

    #[test]
    fn values_put_into_words_have_a_limit() {
        let long = "a".repeat(40_000);
        let variables = map(&[("x", long.as_str())]);
        let source = "echo $x";
        let parsed = tree::parse(source).expect("the line parses");
        let node = children(children(parsed.root_node())[0])[1];
        let mut walk = Walk::new(source, "/Users/tester");
        assert!(walk.variable(node, &variables, Position::Bare).is_ok());
        assert_eq!(
            walk.variable(node, &variables, Position::Bare),
            Err(Refused)
        );
    }

    #[test]
    fn an_assignment_is_read_into_name_value_and_append() {
        let nothing = Variables::default();
        assert_eq!(
            assigned("TZ=UTC", &nothing),
            Ok(setting("TZ", "UTC", false))
        );
        assert_eq!(assigned("TZ+=x", &nothing), Ok(setting("TZ", "x", true)));
        assert_eq!(assigned("TZ=", &nothing), Ok(setting("TZ", "", false)));
        assert_eq!(
            assigned("TZ=\"a b\"", &nothing),
            Ok(setting("TZ", "a b", false))
        );
    }

    #[test]
    fn an_assignment_takes_a_variable_as_inside_quotes_and_a_nested_command_as_its_output() {
        let variables = map(&[("x", "a b")]);
        assert_eq!(
            assigned("TZ=$x", &variables),
            Ok(setting("TZ", "a b", false))
        );
        assert_eq!(
            assigned("TZ=$(ls)", &variables),
            Ok(setting("TZ", NESTED_OUTPUT, false))
        );
        assert_eq!(assigned("TZ=$QZX", &variables), Err(Refused));
        assert_eq!(assigned("TZ=${x}", &variables), Err(Refused));
    }

    #[test]
    fn an_assignment_the_shell_reads_differently_is_refused() {
        let nothing = Variables::default();
        assert_eq!(assigned("IFS=:", &nothing), Err(Refused));
        assert_eq!(assigned("TZ=~", &nothing), Err(Refused));
        assert_eq!(assigned("TZ=a~b", &nothing), Err(Refused));
        assert_eq!(assigned("a[1]=2", &nothing), Err(Refused));
    }

    #[test]
    fn a_trace_prompt_takes_harmless_text_only() {
        let nothing = Variables::default();
        assert!(assigned("PS4='+ '", &nothing).is_ok());
        assert!(assigned("PS4='+ ${LINENO}: '", &nothing).is_ok());
        assert_eq!(assigned("PS4='$(id)'", &nothing), Err(Refused));
        assert_eq!(assigned("PS4+=x", &nothing), Err(Refused));
        assert_eq!(assigned("PROMPT4=\"ab$(ls)\"", &nothing), Err(Refused));
    }

    #[test]
    fn braced_names_are_taken_out_of_a_prompt_value() {
        assert_eq!(without_braced_names("+ ${LINENO}: "), "+ : ");
        assert_eq!(without_braced_names("${a b}"), "${a b}");
        assert_eq!(without_braced_names("a${"), "a${");
    }

    #[test]
    fn a_number_variable_takes_a_plain_number_only() {
        assert!(plain_number("0"));
        assert!(plain_number("123456789012345678"));
        assert!(!plain_number("1234567890123456789"));
        assert!(!plain_number("01"));
        assert!(!plain_number(""));
        assert!(!plain_number("1+1"));
        assert!(!unsafe_number("LINES", "5"));
        assert!(unsafe_number("LINES", "05"));
        assert!(unsafe_number("LINES", "a[1]"));
        assert!(unsafe_number("LINES", TRACKED_UNKNOWN));
        assert!(!unsafe_number("TZ", "a[1]"));
    }

    #[test]
    fn a_name_starts_with_a_letter_or_an_underscore() {
        assert!(is_name("a1"));
        assert!(is_name("_x"));
        assert!(!is_name("1a"));
        assert!(!is_name("a-b"));
        assert!(!is_name(""));
    }

    #[test]
    fn the_first_assignment_of_a_line_is_taken_as_written() {
        let mut variables = Variables::default();
        variables.record(&setting("x", "1", false), false);
        assert_eq!(variables.get("x"), Some("1"));
        variables.record(&setting("x", "2", true), false);
        assert_eq!(variables.get("x"), Some("12"));
    }

    #[test]
    fn an_assignment_after_another_command_only_marks_the_name() {
        let mut variables = Variables::default();
        variables.record(&setting("x", "1", false), true);
        assert_eq!(variables.get("x"), Some(TRACKED_UNKNOWN));
    }

    #[test]
    fn an_append_to_a_name_the_line_has_not_set_changes_nothing() {
        let mut variables = Variables::default();
        variables.record(&setting("x", "1", true), false);
        assert_eq!(variables.get("x"), None);
    }

    #[test]
    fn a_second_different_value_makes_the_name_unknown() {
        let mut variables = map(&[("x", "1")]);
        variables.record(&setting("x", "1", false), false);
        assert_eq!(variables.get("x"), Some("1"));
        variables.record(&setting("x", "2", false), false);
        assert_eq!(variables.get("x"), Some(TRACKED_UNKNOWN));
        let mut nested = map(&[("x", "1")]);
        nested.record(&setting("x", NESTED_OUTPUT, false), false);
        assert_eq!(nested.get("x"), Some(NESTED_OUTPUT));
    }

    #[test]
    fn marking_a_name_unknown_keeps_a_name_that_may_not_be_set() {
        let mut variables = map(&[("x", UNCERTAIN), ("y", "1")]);
        variables.mark_unknown("x");
        variables.mark_unknown("y");
        variables.mark_unknown("z");
        assert_eq!(variables.get("x"), Some(UNCERTAIN));
        assert_eq!(variables.get("y"), Some(TRACKED_UNKNOWN));
        assert_eq!(variables.get("z"), Some(TRACKED_UNKNOWN));
    }

    #[test]
    fn the_walk_knows_a_value_without_a_placeholder() {
        let variables = map(&[("x", "a"), ("empty", ""), ("y", TRACKED_UNKNOWN)]);
        assert!(variables.knows("x"));
        assert!(variables.knows("empty"));
        assert!(!variables.knows("y"));
        assert!(!variables.knows("z"));
    }

    #[test]
    fn what_a_branch_changed_is_unknown_once_it_is_merged_back() {
        let mut outer = map(&[
            ("same", "1"),
            ("changed", "1"),
            ("gone", "1"),
            ("doubted", UNCERTAIN),
        ]);
        let branch = map(&[
            ("same", "1"),
            ("changed", "2"),
            ("new", "3"),
            ("doubted", "x"),
        ]);
        outer.merge_back(&branch);
        assert_eq!(outer.get("same"), Some("1"));
        assert_eq!(outer.get("changed"), Some(TRACKED_UNKNOWN));
        assert_eq!(outer.get("gone"), Some(TRACKED_UNKNOWN));
        // A name only the branch has is not taken over, and a name in
        // doubt stays in doubt.
        assert_eq!(outer.get("new"), None);
        assert_eq!(outer.get("doubted"), Some(UNCERTAIN));
    }

    #[test]
    fn a_name_taken_out_is_as_if_the_line_had_never_set_it() {
        let mut variables = map(&[("x", "1"), ("y", "2")]);
        variables.remove("x");
        assert_eq!(variables.get("x"), None);
        let mut names: Vec<&str> = variables.names().collect();
        names.sort_unstable();
        assert_eq!(names, ["y"]);
    }

    #[test]
    fn what_a_command_changed_may_or_may_not_be_set_afterwards() {
        let before = map(&[("same", "1"), ("changed", "1"), ("gone", "1")]);
        let mut after = map(&[("same", "1"), ("changed", "2"), ("new", "3")]);
        after.doubt_what_changed_since(&before);
        assert_eq!(after.get("same"), Some("1"));
        assert_eq!(after.get("changed"), Some(UNCERTAIN));
        assert_eq!(after.get("new"), Some(UNCERTAIN));
        assert_eq!(after.get("gone"), Some(UNCERTAIN));
    }
}
