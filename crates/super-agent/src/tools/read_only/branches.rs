//! The walk of a `for` loop, an `if`, a `while` and an `until`. A body and
//! a branch may not run, or may run more than once, so each is walked on a
//! copy of the variables that is merged back afterwards.

use std::collections::HashSet;

use tree_sitter::Node;

use super::builder::holds_arithmetic;
use super::names::refused_as_loop_variable;
use super::record::{Command, Refused, UNCERTAIN};
use super::scan;
use super::tree::children;
use super::variables::{Variables, is_name};
use super::walk::Walk;

impl Walk<'_> {
    /// A `for` loop over words. The loop variable is taken out of what the
    /// walk knows, so a body that reads it is refused; a body that does
    /// not passes like any other statements.
    pub(crate) fn for_loop(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
    ) -> Result<(), Refused> {
        let changed = self.dry_walk(node, variables)?;
        let first = self.commands.len();
        let mut variable = None;
        let mut body = None;
        let mut may_expand = false;
        for part in children(node) {
            match part.kind() {
                "variable_name" => variable = Some(self.text(part)),
                "do_group" => body = Some(part),
                "select" => return Err(Refused),
                "for" | "in" | ";" => {}
                "command_substitution" => self.nested(part, variables)?,
                _ => {
                    self.value(part, variables)?;
                    may_expand |= holds_arithmetic(part, self.source)
                        || scan::unquoted_pattern(self.text(part))
                        || self.can_expand(part);
                }
            }
        }
        let (Some(variable), Some(body)) = (variable, body) else {
            return Err(Refused);
        };
        // The loop assigns to its variable on every pass, without any of
        // the checks an assignment gets, and would overwrite a value the
        // walk relies on.
        if refused_as_loop_variable(variable) || variables.knows(variable) {
            return Err(Refused);
        }
        variables.remove(variable);
        self.names.push(variable.to_string());
        let mut inner = self.copy(variables)?;
        self.may_set(body, &mut inner)?;
        for name in &changed {
            inner.mark_unknown(name);
        }
        inner.remove(variable);
        self.inside(|walk| walk.group(body, &mut inner))?;
        variables.merge_back(&inner);
        if may_expand && self.commands.len() == first {
            self.commands.push(Command::stand_in(self.text(node)));
        }
        Ok(())
    }

    /// The statements between `do` and `done`.
    fn group(&mut self, node: Node<'_>, variables: &mut Variables) -> Result<(), Refused> {
        for part in children(node) {
            if !matches!(part.kind(), "do" | "done" | ";") {
                self.statement(part, variables, false)?;
            }
        }
        Ok(())
    }

    /// An `if`, a `while` or an `until`. Every branch and every body is
    /// walked on a copy of the variables and merged back, since it may not
    /// run. A condition that changes a value the walk relies on is refused.
    pub(crate) fn conditional(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
    ) -> Result<(), Refused> {
        let mut before_loop = None;
        if node.kind() == "while_statement" {
            let changed = self.dry_walk(node, variables)?;
            let names: HashSet<String> = variables.names().map(str::to_string).collect();
            let mut snapshot = self.copy(variables)?;
            self.may_set(node, variables)?;
            for name in &changed {
                variables.mark_unknown(name);
                snapshot.mark_unknown(name);
            }
            before_loop = Some((names, snapshot));
        }
        let snapshot = before_loop.as_ref().map(|(_, snapshot)| snapshot);
        let mut in_condition = true;
        for part in children(node) {
            match part.kind() {
                "if" | "fi" | "else" | "elif" | "while" | "until" | ";" => {}
                "then" => in_condition = false,
                "do_group" => {
                    let mut inner = self.copy(variables)?;
                    self.may_set(part, &mut inner)?;
                    self.inside(|walk| walk.group(part, &mut inner))?;
                    variables.merge_back(&inner);
                }
                "elif_clause" | "else_clause" => {
                    let mut inner = self.copy(variables)?;
                    self.inside(|walk| {
                        for piece in children(part) {
                            if !matches!(piece.kind(), "elif" | "else" | "then" | ";") {
                                walk.statement(piece, &mut inner, false)?;
                            }
                        }
                        Ok(())
                    })?;
                    variables.merge_back(&inner);
                }
                _ if in_condition => self.condition(part, variables, snapshot)?,
                _ => {
                    let mut inner = self.copy(variables)?;
                    self.inside(|walk| walk.statement(part, &mut inner, false))?;
                    variables.merge_back(&inner);
                }
            }
        }
        if let Some((names, _)) = &before_loop {
            let added: Vec<String> = variables
                .names()
                .filter(|name| !names.contains(*name))
                .map(str::to_string)
                .collect();
            for name in added {
                variables.remove(&name);
            }
        }
        Ok(())
    }

    /// One statement of a condition. What it sets is taken over, unless it
    /// changes or unsets a value the walk knew before: then the line is
    /// refused. `before` is what a loop knew before it began; an `if`
    /// compares with the variables themselves.
    fn condition(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
        before: Option<&Variables>,
    ) -> Result<(), Refused> {
        let mut inner = self.copy(variables)?;
        let first = self.commands.len();
        self.inside(|walk| walk.statement(node, &mut inner, false))?;
        let old_of = |name: &str, variables: &Variables| -> Option<String> {
            before.unwrap_or(variables).get(name).map(str::to_string)
        };
        let known = |old: &Option<String>| {
            old.as_deref()
                .is_some_and(|old| !super::record::holds_placeholder(old))
        };
        let set: Vec<(String, String)> = inner
            .names()
            .map(|name| {
                (
                    name.to_string(),
                    inner.get(name).unwrap_or_default().to_string(),
                )
            })
            .collect();
        for (name, value) in set {
            let old = old_of(&name, variables);
            let differs = old.as_deref() != Some(value.as_str());
            if known(&old) && differs {
                return Err(Refused);
            }
            let keeps_old = differs && old.as_deref().is_some_and(|old| old.contains(UNCERTAIN));
            if !keeps_old {
                variables.set(&name, value);
            }
        }
        let gone: Vec<String> = variables
            .names()
            .filter(|name| inner.get(name).is_none())
            .map(str::to_string)
            .collect();
        for name in gone {
            if known(&old_of(&name, variables)) {
                return Err(Refused);
            }
            variables.mark_unknown(&name);
        }
        // A `read` in the condition sets its names on every pass.
        let mut read_into: Vec<String> = Vec::new();
        for command in &self.commands[first..] {
            if command.argv.first().is_some_and(|name| name == "read") {
                read_into.extend(
                    command.argv[1..]
                        .iter()
                        .filter(|word| !word.starts_with('-') && is_name(word))
                        .cloned(),
                );
                read_into.push("REPLY".to_string());
            }
        }
        for name in read_into {
            if variables.knows(&name) {
                return Err(Refused);
            }
            variables.mark_unknown(&name);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::record::TRACKED_UNKNOWN;
    use super::super::statements::MAX_STATEMENTS_INSIDE;
    use super::super::tree;
    use super::super::walk::testing::{HOME, argv, commands, walked, walked_with};
    use super::*;

    /// The variables after the walk of `line`, on a line that had set
    /// `set` before.
    fn variables_after(line: &str, set: &[(&str, &str)]) -> Variables {
        let parsed = tree::parse(line).expect("the line parses");
        let mut variables = Variables::default();
        for (name, value) in set {
            variables.set(name, *value);
        }
        Walk::new(line, HOME)
            .statement(parsed.root_node(), &mut variables, true)
            .expect("the walk follows the line");
        variables
    }

    #[test]
    fn a_loop_over_words_collects_the_commands_of_its_body() {
        assert_eq!(
            argv("for f in a.txt b.txt; do cat a.txt; ls; done"),
            vec![vec!["cat", "a.txt"], vec!["ls"]]
        );
        let found = walked("for f in a b; do ls; done").expect("the walk follows the line");
        assert!(found.has_loop);
        assert_eq!(found.bare_assignment_names, vec!["f"]);
        assert!(!found.later_loop_passes_differ);
    }

    #[test]
    fn a_loop_that_reads_its_variable_is_refused() {
        assert_eq!(walked("for f in a b; do cat $f; done"), Err(Refused));
        assert_eq!(walked("for f in a b; do cat \"$f\"; done"), Err(Refused));
    }

    #[test]
    fn a_loop_needs_a_variable_the_shell_leaves_alone() {
        assert!(walked("for f in a b; do true; done").is_ok());
        assert_eq!(walked("for LINENO in 1 2; do true; done"), Err(Refused));
        assert_eq!(walked("for _ in a b; do true; done"), Err(Refused));
        assert_eq!(walked("for REPLY in a b; do true; done"), Err(Refused));
        assert_eq!(walked("for MANPATH in a b; do true; done"), Err(Refused));
        assert_eq!(walked("for HOME in a b; do true; done"), Err(Refused));
    }

    #[test]
    fn a_loop_over_a_value_the_walk_knows_is_refused() {
        assert!(walked("f=a.txt; ls").is_ok());
        assert_eq!(
            walked("f=a.txt; for f in b.txt; do true; done"),
            Err(Refused)
        );
        // After another command the value is no longer known.
        assert!(walked("ls; f=a.txt; for f in b.txt; do true; done").is_ok());
    }

    #[test]
    fn select_and_the_counting_loop_are_refused() {
        assert_eq!(walked("select f in a b; do true; done"), Err(Refused));
        assert_eq!(walked("for ((i=0;i<1;i++)); do true; done"), Err(Refused));
        assert_eq!(walked("for f in ${x}; do true; done"), Err(Refused));
    }

    #[test]
    fn a_loop_over_a_pattern_without_a_command_leaves_a_stand_in() {
        assert_eq!(argv("for f in *.txt; do true; done"), vec![vec!["true"]]);
        let found = commands("for f in *.txt; do x=1; done");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].argv, vec!["true"]);
        assert!(found[0].unquoted_pattern);
        assert!(commands("for f in a b; do x=1; done").is_empty());
    }

    #[test]
    fn a_nested_command_among_the_words_of_a_loop_is_collected() {
        assert_eq!(
            argv("for f in $(ls) a; do id; done"),
            vec![vec!["ls"], vec!["id"]]
        );
    }

    #[test]
    fn what_a_loop_body_sets_is_unknown_after_the_loop() {
        let after = variables_after("for f in a b; do x=2; done", &[("x", "1"), ("y", "1")]);
        assert_eq!(after.get("x"), Some(TRACKED_UNKNOWN));
        assert_eq!(after.get("y"), Some("1"));
        assert_eq!(after.get("f"), None);
        // A name only the body sets is not taken over.
        assert_eq!(
            variables_after("for f in a b; do z=2; done", &[]).get("z"),
            None
        );
    }

    #[test]
    fn if_and_the_loops_with_a_condition_collect_every_command() {
        assert_eq!(
            argv("if test -f a.txt; then cat a.txt; elif test -f b; then cat b.txt; else ls; fi"),
            vec![
                vec!["test", "-f", "a.txt"],
                vec!["cat", "a.txt"],
                vec!["test", "-f", "b"],
                vec!["cat", "b.txt"],
                vec!["ls"],
            ]
        );
        assert_eq!(
            argv("while test -f zzz; do cat a.txt; done"),
            vec![vec!["test", "-f", "zzz"], vec!["cat", "a.txt"]]
        );
        assert_eq!(
            argv("until true; do cat a.txt; done"),
            vec![vec!["true"], vec!["cat", "a.txt"]]
        );
        assert_eq!(walked("if test -f $QZX; then ls; fi"), Err(Refused));
    }

    #[test]
    fn a_condition_that_changes_a_value_the_walk_knows_is_refused() {
        assert!(walked("ZZQ=a.txt; if true; then cat a.txt; fi").is_ok());
        assert_eq!(
            walked("ZZQ=a.txt; if ZZQ=b.txt; then cat a.txt; fi"),
            Err(Refused)
        );
        assert_eq!(
            walked("ZZQ=a.txt; while ZZQ=b.txt; test -f zzz; do true; done"),
            Err(Refused)
        );
        assert_eq!(walked("ZZQ=a.txt; if unset ZZQ; then ls; fi"), Err(Refused));
    }

    #[test]
    fn a_condition_takes_over_what_it_sets() {
        assert_eq!(
            variables_after("if x=1; then ls; fi", &[]).get("x"),
            Some("1")
        );
        // What a `while` sets is gone after it.
        assert_eq!(
            variables_after("while x=1; do ls; done", &[]).get("x"),
            None
        );
    }

    #[test]
    fn a_read_in_a_condition_makes_its_names_unknown() {
        let after = variables_after(
            "while read -r a b; do ls; done",
            &[("a", TRACKED_UNKNOWN), ("c", "1")],
        );
        assert_eq!(after.get("a"), Some(TRACKED_UNKNOWN));
        assert_eq!(after.get("c"), Some("1"));
        assert_eq!(
            walked_with("if read c; then ls; fi", &[("c", "1")]),
            Err(Refused)
        );
    }

    #[test]
    fn a_branch_is_walked_on_a_copy_and_merged_back() {
        let after = variables_after(
            "if true; then x=2; else y=2; fi",
            &[("x", "1"), ("y", "1"), ("z", "1")],
        );
        assert_eq!(after.get("x"), Some(TRACKED_UNKNOWN));
        assert_eq!(after.get("y"), Some(TRACKED_UNKNOWN));
        assert_eq!(after.get("z"), Some("1"));
    }

    #[test]
    fn statements_nested_without_end_are_refused() {
        let nested = |depth: usize| {
            format!(
                "{}ls{}",
                "if true; then ".repeat(depth),
                "; fi".repeat(depth)
            )
        };
        assert!(walked(&nested(MAX_STATEMENTS_INSIDE)).is_ok());
        assert_eq!(walked(&nested(MAX_STATEMENTS_INSIDE + 1)), Err(Refused));
    }
}
