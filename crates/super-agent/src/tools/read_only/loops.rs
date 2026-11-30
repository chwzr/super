//! What a loop or a branch may do to the variables before the walk has
//! followed it: the names a piece of the tree may set, and the walk ahead
//! through a loop on the second pass.

use tree_sitter::Node;

use super::record::Refused;
use super::tree::{children, without_backslashes};
use super::value::raw_string;
use super::variables::{Variables, is_name};
use super::walk::Walk;
use super::writes::{assigned_name, assigns_plain_text};

/// The loops the walk follows ahead, one inside the other.
const MAX_DRY_WALKS: usize = 5;

/// The words in front of a command that run it in another way.
const WRAPPERS: [&str; 6] = ["command", "builtin", "noglob", "nocorrect", "time", "!"];

/// Commands whose settings in front of them stay set afterwards: the
/// builtins the shells call special, the wrappers and the declarations.
const KEEPS_ITS_SETTINGS: [&str; 19] = [
    ":",
    "break",
    "continue",
    "return",
    "exit",
    "shift",
    "times",
    "set",
    "export",
    "readonly",
    "unset",
    "command",
    "builtin",
    "noglob",
    "nocorrect",
    "time",
    "declare",
    "typeset",
    "local",
];

fn is_redirect(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "file_redirect" | "herestring_redirect" | "heredoc_redirect"
    )
}

impl Walk<'_> {
    /// Marks in `variables`, as set to something unknown, every variable
    /// the piece of the tree at `node` may set. Used before a loop body or
    /// a branch is walked, since a later pass of the loop sees what an
    /// earlier one set.
    ///
    /// What a function, a group in parentheses or a nested command sets
    /// does not reach the shell, and neither does what the stages of a
    /// pipeline before the last set, nor a statement sent to the
    /// background.
    pub(crate) fn may_set(&self, node: Node<'_>, variables: &mut Variables) -> Result<(), Refused> {
        self.looks_for_what_may_be_set(node, variables);
        // Looking through the piece cost a step for each node, and for
        // each variable where all of them were put in doubt.
        self.spend(0)
    }

    /// The search of [`Walk::may_set`] through `node` and what is below it.
    fn looks_for_what_may_be_set(&self, node: Node<'_>, variables: &mut Variables) {
        self.count(1);
        let parts = children(node);
        match node.kind() {
            "function_definition"
            | "subshell"
            | "command_substitution"
            | "process_substitution" => return,
            "pipeline" => {
                if let Some(last) = parts
                    .iter()
                    .rev()
                    .find(|part| !matches!(part.kind(), "|" | "|&"))
                {
                    self.looks_for_what_may_be_set(*last, variables);
                }
                return;
            }
            "list" | "program" => {
                for (index, part) in parts.iter().enumerate() {
                    let in_background = parts.get(index + 1).is_some_and(|next| next.kind() == "&");
                    if !in_background {
                        self.looks_for_what_may_be_set(*part, variables);
                    }
                }
                return;
            }
            "command" => {
                self.command_may_set(node, variables);
                return;
            }
            "variable_assignment" | "for_statement" => {
                let name = parts.iter().find_map(|part| match part.kind() {
                    "variable_name" => Some(*part),
                    "subscript" => children(*part)
                        .into_iter()
                        .find(|inner| inner.kind() == "variable_name"),
                    _ => None,
                });
                if let Some(name) = name {
                    variables.mark_unknown(self.text(name));
                }
            }
            "unset_command" => self.unset_may_set(&parts, variables),
            "declaration_command" => {
                for part in &parts {
                    if !matches!(
                        part.kind(),
                        "string"
                            | "raw_string"
                            | "word"
                            | "number"
                            | "concatenation"
                            | "variable_name"
                    ) {
                        continue;
                    }
                    let text = self.text(*part).replace(['\'', '"', '\\'], "");
                    if let Some(found) = regex!(r"^([A-Za-z_][A-Za-z0-9_]*)\+?=").captures(&text) {
                        variables.mark_unknown(&found[1]);
                    } else if text
                        .char_indices()
                        .skip(1)
                        .find(|(_, character)| *character == '=')
                        .is_some_and(|(at, _)| text[..at].contains('$'))
                    {
                        // The name itself is only known when the line runs.
                        self.mark_all(variables);
                    }
                }
            }
            _ => {}
        }
        for part in parts {
            self.looks_for_what_may_be_set(part, variables);
        }
    }

    /// The text of a word that is written out: a plain word, text in
    /// quotes without anything the shell puts in, or such pieces joined.
    fn written(&self, node: Node<'_>) -> Option<String> {
        let text = self.text(node);
        match node.kind() {
            "word" | "number" => Some(without_backslashes(text)),
            "raw_string" => Some(raw_string(text)),
            "string" => {
                let inner: Vec<Node<'_>> = children(node)
                    .into_iter()
                    .filter(|part| part.kind() != "\"")
                    .collect();
                match inner[..] {
                    [] => Some(String::new()),
                    [content] if content.kind() == "string_content" => {
                        Some(self.text(content).to_string())
                    }
                    _ => None,
                }
            }
            "concatenation" => children(node)
                .into_iter()
                .map(|part| self.written(part))
                .collect::<Option<Vec<String>>>()
                .map(|pieces| pieces.concat()),
            _ => None,
        }
    }

    /// What a simple command may set: the names `read`, `mapfile` and
    /// `unset` are given, behind the words that may stand in front of
    /// them, and the settings in front of a command that keeps them.
    fn command_may_set(&self, node: Node<'_>, variables: &mut Variables) {
        let parts = children(node);
        let name_at = parts.iter().position(|part| part.kind() == "command_name");
        let name_node = name_at.map(|at| parts[at]);
        let first_word = name_node.map(|name| children(name).first().copied().unwrap_or(name));
        let mut name = first_word
            .and_then(|word| self.written(word))
            .unwrap_or_default();
        let nodes: Vec<Node<'_>> = name_at
            .map(|at| &parts[at + 1..])
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(|part| !is_redirect(*part))
            .collect();
        let words: Vec<String> = nodes
            .iter()
            .map(|part| self.written(*part).unwrap_or_default())
            .collect();
        let mut at = 0;
        let mut before: Option<String> = None;
        let mut not_the_builtin = false;
        while WRAPPERS.contains(&name.as_str()) {
            if matches!(before.as_deref(), Some("builtin" | "command"))
                && !matches!(name.as_str(), "builtin" | "command" | "noglob")
            {
                not_the_builtin = true;
            }
            let mut wrapper = Some(name.as_str());
            while let Some(word) = words.get(at) {
                if regex!(r"^-[-pvV]*$").is_match(word) {
                    if word.contains(['v', 'V'])
                        || (wrapper == Some("builtin") && word.contains('p'))
                    {
                        not_the_builtin = true;
                    }
                } else if let Some(assigned) = assigned_name(word) {
                    variables.mark_unknown(assigned);
                    if matches!(wrapper, Some("builtin" | "command" | "noglob"))
                        && assigns_plain_text(word)
                    {
                        not_the_builtin = true;
                    }
                    wrapper = None;
                } else {
                    break;
                }
                at += 1;
            }
            before = wrapper.map(str::to_string);
            name = words.get(at).cloned().unwrap_or_default();
            at = (at + 1).min(words.len());
        }
        let rest = &words[at..];
        match name.as_str() {
            "read" => {
                variables.mark_unknown("REPLY");
                for name in read_names(rest) {
                    variables.mark_unknown(&name);
                }
            }
            "mapfile" | "readarray" => {
                variables.mark_unknown("MAPFILE");
                let mut index = 0;
                while let Some(word) = rest.get(index) {
                    index += 1;
                    if matches!(
                        word.as_str(),
                        "-d" | "-n" | "-O" | "-s" | "-u" | "-C" | "-c"
                    ) {
                        index += 1;
                    } else if !word.starts_with('-') && is_name(word) {
                        variables.mark_unknown(word);
                    }
                }
            }
            "unset" if !not_the_builtin => self.unset_may_set(&nodes[at..], variables),
            _ => {}
        }
        // A setting in front of an ordinary command holds for that command
        // only.
        let keeps = first_word.is_none_or(|word| {
            word.kind() != "word" || KEEPS_ITS_SETTINGS.contains(&self.text(word))
        });
        for part in parts {
            if part.kind() != "variable_assignment" || keeps {
                self.looks_for_what_may_be_set(part, variables);
            }
        }
    }

    /// What an `unset` may take away, from the words after it. A word the
    /// walk cannot read as a name puts every variable in doubt.
    fn unset_may_set(&self, parts: &[Node<'_>], variables: &mut Variables) {
        for part in parts {
            let text = self.text(*part);
            match part.kind() {
                // `unsetenv` takes variables out of the environment only.
                "unsetenv" => return,
                "unset" => {}
                _ if is_redirect(*part) => {}
                "variable_name" => variables.mark_unknown(&text.replace('\\', "")),
                "word" if text.starts_with('-') => {
                    if !regex!(r"^-(?:-|[fvn]*)$").is_match(text) {
                        self.mark_all(variables);
                    }
                }
                "word" if is_name(text.strip_prefix('\\').unwrap_or(text)) => {
                    variables.mark_unknown(text.strip_prefix('\\').unwrap_or(text));
                }
                _ => self.mark_all(variables),
            }
        }
    }

    /// Every variable of the line may have changed.
    fn mark_all(&self, variables: &mut Variables) {
        self.count(variables.len());
        let names: Vec<String> = variables.names().map(str::to_string).collect();
        for name in names {
            variables.mark_unknown(&name);
        }
    }

    /// On the second pass over a line with a loop: walks the loop at
    /// `node` ahead on copies, and gives the names of the variables it
    /// changes. The caller takes them as unknown before it walks the loop
    /// for real, since a later pass of the loop sees them changed.
    ///
    /// On the first pass, and for the loop that is itself being walked
    /// ahead, it gives nothing. Loops more than five deep are refused.
    pub(crate) fn dry_walk(
        &mut self,
        node: Node<'_>,
        variables: &Variables,
    ) -> Result<Vec<String>, Refused> {
        if !self.later_pass || self.dry_walk_of == Some(node.id()) {
            return Ok(Vec::new());
        }
        if self.dry_walks == MAX_DRY_WALKS {
            return Err(Refused);
        }
        let mut ahead = self.copy(variables)?;
        // The walk ahead leaves nothing behind: its commands and names are
        // taken off again, and the flag it may set is put back.
        let commands = self.commands.len();
        let names = self.names.len();
        let uses_assigned_value = self.uses_assigned_value;
        let outer = self.dry_walk_of.replace(node.id());
        self.dry_walks += 1;
        let walked = self.statement(node, &mut ahead, false);
        self.dry_walks -= 1;
        self.dry_walk_of = outer;
        self.commands.truncate(commands);
        self.names.truncate(names);
        self.uses_assigned_value = uses_assigned_value;
        walked?;
        let mut changed: Vec<String> = ahead
            .names()
            .filter(|name| ahead.get(name) != variables.get(name))
            .chain(variables.names().filter(|name| ahead.get(name).is_none()))
            .map(str::to_string)
            .collect();
        changed.sort();
        Ok(changed)
    }
}

/// The names a `read` with these words after it may set.
fn read_names(words: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    let mut options = true;
    let mut index = 0;
    while let Some(word) = words.get(index) {
        index += 1;
        if options && word == "--" {
            options = false;
            continue;
        }
        if options && word.starts_with('-') && word.len() > 1 {
            if matches!(
                word.as_str(),
                "-p" | "-d" | "-n" | "-N" | "-t" | "-u" | "-i"
            ) {
                index += 1;
                continue;
            }
            let letters: Vec<char> = word[1..].chars().collect();
            for (position, letter) in letters.iter().enumerate() {
                let rest: String = letters[position + 1..].iter().collect();
                if matches!(letter, 'a' | 'A') {
                    if !rest.is_empty() {
                        names.push(rest);
                    } else if let Some(next) = words.get(index) {
                        names.push(next.clone());
                        index += 1;
                    }
                    break;
                }
                if "pdnNtui".contains(*letter) {
                    if rest.is_empty() {
                        index += 1;
                    }
                    break;
                }
            }
            continue;
        }
        names.push(word.clone());
    }
    names.retain(|name| is_name(name));
    names
}

#[cfg(test)]
mod tests {
    use super::super::record::{TRACKED_UNKNOWN, UNCERTAIN};
    use super::super::tree;
    use super::super::walk::testing::{HOME, walked};
    use super::*;

    /// The variables of `set` after everything `line` may set was marked.
    fn marked(line: &str, set: &[(&str, &str)]) -> Variables {
        let parsed = tree::parse(line).expect("the line parses");
        let mut variables = Variables::default();
        for (name, value) in set {
            variables.set(name, *value);
        }
        Walk::new(line, HOME)
            .may_set(parsed.root_node(), &mut variables)
            .expect("the steps of a line are not used up");
        variables
    }

    fn names(line: &str) -> Vec<String> {
        let variables = marked(line, &[]);
        let mut names: Vec<String> = variables.names().map(str::to_string).collect();
        names.sort();
        names
    }

    #[test]
    fn an_assignment_and_a_loop_variable_may_be_set() {
        assert_eq!(names("x=1; ls; y+=2"), ["x", "y"]);
        assert_eq!(names("for f in a b; do z=1; done"), ["f", "z"]);
        assert_eq!(names("if true; then x=1; else y=2; fi"), ["x", "y"]);
        assert_eq!(names("ls"), Vec::<String>::new());
    }

    #[test]
    fn a_name_that_may_not_be_set_stays_that_way() {
        let variables = marked("x=1", &[("x", UNCERTAIN)]);
        assert_eq!(variables.get("x"), Some(UNCERTAIN));
    }

    #[test]
    fn what_does_not_reach_the_shell_is_passed_over() {
        assert_eq!(names("(x=1)"), Vec::<String>::new());
        assert_eq!(names("echo \"ab$(x=1)\""), Vec::<String>::new());
        assert_eq!(names("f() { x=1; }"), Vec::<String>::new());
        assert_eq!(names("x=1 | y=2"), ["y"]);
        assert_eq!(names("x=1 & y=2"), ["y"]);
    }

    #[test]
    fn a_setting_in_front_of_an_ordinary_command_does_not_stay() {
        assert_eq!(names("A=1 ls"), Vec::<String>::new());
        assert_eq!(names("A=1 :"), ["A"]);
        assert_eq!(names("A=1 export B"), ["A"]);
        assert_eq!(names("A=1 command ls"), ["A"]);
        assert_eq!(names("A=1 \"ls\""), ["A"]);
    }

    #[test]
    fn a_declaration_may_set_the_names_it_assigns() {
        assert_eq!(names("export A=1 B"), ["A"]);
        assert_eq!(names("declare 'C'=1 \"D+=2\""), ["C", "D"]);
        let doubted = marked("export \"$n\"=1", &[("x", "1"), ("y", "2")]);
        assert_eq!(doubted.get("x"), Some(TRACKED_UNKNOWN));
        assert_eq!(doubted.get("y"), Some(TRACKED_UNKNOWN));
    }

    #[test]
    fn read_may_set_its_names_and_its_reply() {
        assert_eq!(names("read a b"), ["REPLY", "a", "b"]);
        assert_eq!(names("read -r -p 'x? ' a"), ["REPLY", "a"]);
        assert_eq!(names("read -ra arr"), ["REPLY", "arr"]);
        assert_eq!(names("read -aarr -t 3 b"), ["REPLY", "arr", "b"]);
        assert_eq!(names("read -rn 1 c"), ["REPLY", "c"]);
        assert_eq!(names("read -- -x y"), ["REPLY", "y"]);
        assert_eq!(names("command read a"), ["REPLY", "a"]);
    }

    #[test]
    fn mapfile_may_set_its_array() {
        assert_eq!(names("mapfile -t -n 3 lines"), ["MAPFILE", "lines"]);
        assert_eq!(names("readarray"), ["MAPFILE"]);
    }

    #[test]
    fn unset_may_take_away_its_names() {
        let variables = marked("unset -v x", &[("x", "1"), ("y", "2")]);
        assert_eq!(variables.get("x"), Some(TRACKED_UNKNOWN));
        assert_eq!(variables.get("y"), Some("2"));
        // An option the rule does not know, and a word that is no name.
        for line in ["unset -z x", "unset \"$n\"", "command unset 'a b'"] {
            let doubted = marked(line, &[("y", "2")]);
            assert_eq!(doubted.get("y"), Some(TRACKED_UNKNOWN), "{line}");
        }
        let kept = marked("unsetenv x", &[("x", "1")]);
        assert_eq!(kept.get("x"), Some("1"));
        let looked_up = marked("command -v unset x", &[("x", "1")]);
        assert_eq!(looked_up.get("x"), Some("1"));
    }

    #[test]
    fn a_word_that_assigns_behind_a_wrapper_may_be_set() {
        assert_eq!(names("command A=1 B[2]=3 ls"), ["A", "B"]);
        assert_eq!(assigned_name("A+=1"), Some("A"));
        assert_eq!(assigned_name("A[1]=2"), Some("A"));
        assert_eq!(assigned_name("-A=1"), None);
        assert!(assigns_plain_text("A=b/c.d"));
        assert!(!assigns_plain_text("A=*"));
        assert!(!assigns_plain_text(&format!("A={TRACKED_UNKNOWN}")));
    }

    #[test]
    fn the_first_pass_walks_no_loop_ahead() {
        let line = "for f in a b; do ls; done";
        let parsed = tree::parse(line).expect("the line parses");
        let node = children(parsed.root_node())[0];
        let mut walk = Walk::new(line, HOME);
        assert_eq!(walk.dry_walk(node, &Variables::default()), Ok(Vec::new()));
        assert!(walk.commands.is_empty());
    }

    #[test]
    fn the_second_pass_finds_what_a_loop_changes_and_leaves_nothing_behind() {
        let line = "for f in a b; do cd sub; printf -v x hi; done";
        let parsed = tree::parse(line).expect("the line parses");
        let node = children(parsed.root_node())[0];
        let mut walk = Walk::new(line, HOME);
        walk.later_pass = true;
        let mut variables = Variables::default();
        variables.set("x", "1");
        variables.set("PWD", "/a");
        variables.set("y", "1");
        assert_eq!(
            walk.dry_walk(node, &variables),
            Ok(vec!["PWD".to_string(), "x".to_string()])
        );
        assert!(walk.commands.is_empty());
        assert!(walk.names.is_empty());
        assert_eq!(walk.dry_walks, 0);
        assert_eq!(walk.dry_walk_of, None);
    }

    #[test]
    fn looking_for_what_a_piece_may_set_costs_steps() {
        let line = "a=1; b=2; unset -x; read c";
        let parsed = tree::parse(line).expect("the line parses");
        let walk = Walk::new(line, HOME);
        let mut variables = Variables::default();
        assert_eq!(walk.may_set(parsed.root_node(), &mut variables), Ok(()));
        // A step for each node, and one for each variable where an
        // `unset` the walk cannot read puts them all in doubt.
        let search = walk.steps_counted();
        assert!(search > 20, "{search}");
        assert_eq!(walk.may_set(parsed.root_node(), &mut variables), Ok(()));
        assert_eq!(walk.steps_counted(), 2 * search + 2);
        // A line that has used up its steps is refused once the search is
        // over.
        walk.count(super::super::walk::MAX_STEPS);
        assert_eq!(
            walk.may_set(parsed.root_node(), &mut variables),
            Err(Refused)
        );
    }

    #[test]
    fn loops_are_walked_ahead_five_deep_and_no_deeper() {
        let nested = |depth: usize| {
            let mut line = String::new();
            for index in 0..depth {
                line.push_str(&format!("for v{index} in 1; do "));
            }
            line.push_str("echo x");
            line.push_str(&"; done".repeat(depth));
            line
        };
        let five = walked(&nested(5)).expect("the walk follows the line");
        assert!(!five.later_loop_passes_differ);
        // A sixth loop is not walked ahead: the second pass ends there, so
        // the two passes do not come to the same result.
        let six = walked(&nested(6)).expect("the first pass follows the line");
        assert!(six.later_loop_passes_differ);
    }

    #[test]
    fn a_loop_that_changes_what_its_body_reads_comes_out_differently_later() {
        // The first pass of the loop reads the value the line assigned, a
        // later one what the loop made of it.
        let moves = walked("PWD=/a; for f in a b; do cat \"$PWD/a.txt\"; cd sub; done")
            .expect("the walk follows the line");
        assert!(moves.later_loop_passes_differ);
        let stays = walked("PWD=/a; for f in a b; do cat \"$PWD/a.txt\"; done")
            .expect("the walk follows the line");
        assert!(!stays.later_loop_passes_differ);
    }
}
