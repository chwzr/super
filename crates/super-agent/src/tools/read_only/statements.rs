//! The walk by kind of statement: a line, a list and a pipeline with the
//! variables each part sees, a negated command, an assignment on its own,
//! and a group in parentheses.

use std::collections::HashSet;

use tree_sitter::Node;

use super::builder::holds_arithmetic;
use super::names::{SHELL_OWNED, changes_loading};
use super::record::{Command, Refused};
use super::tree::children;
use super::variables::{Variables, unsafe_number};
use super::walk::Walk;

/// The tokens between the statements of a line, a list and a pipeline. The
/// grammar gives no token for a line break: two statements on two lines
/// follow each other directly.
const SEPARATORS: [&str; 6] = ["&&", "||", "|", ";", "&", "|&"];

/// How deep loops, branches, groups and negations may stand inside one
/// another. The walk goes down several calls for each of them, so a line
/// that nests them without end could use up the stack. No line a person or
/// an agent writes comes near this depth; a deeper one is refused.
pub(crate) const MAX_STATEMENTS_INSIDE: usize = 32;

/// Whether the operands of this node are operands of a chain of `&&` at
/// the top of the line: the line has one statement, or the list joins with
/// `&&` only.
fn passes_the_chain_on(kind: &str, parts: &[Node<'_>]) -> bool {
    match kind {
        "program" => parts.iter().filter(|part| part.kind() != "comment").count() == 1,
        "list" => parts
            .iter()
            .filter(|part| SEPARATORS.contains(&part.kind()))
            .all(|part| part.kind() == "&&"),
        _ => false,
    }
}

/// The variables the parts of a line, a list or a pipeline see.
struct Seen {
    /// The variables where the node began, kept when a part of it may not
    /// run or runs beside the rest.
    entry: Option<Variables>,
    /// What the next part is walked with when that is not the variables of
    /// the line themselves: a copy of its own.
    current: Option<Variables>,
    /// The names that are unknown once this run of parts is over.
    later: Option<HashSet<String>>,
}

impl Seen {
    fn at_the_start(pipeline: bool, parts: &[Node<'_>], variables: &Variables) -> Self {
        let may_not_run = parts.iter().any(|part| matches!(part.kind(), "||" | "&"));
        Self {
            entry: (!pipeline && may_not_run).then(|| variables.clone()),
            current: pipeline.then(|| variables.clone()),
            later: None,
        }
    }

    /// After `&&`, `;`, a line break and the last part: the names noted at
    /// a `||` are unknown from here on, and the next part is walked with
    /// the variables of the line again.
    fn settle(&mut self, variables: &mut Variables) {
        if let Some(names) = self.later.take() {
            for name in names {
                variables.mark_unknown(&name);
            }
            self.current = None;
        }
    }

    /// At a `||`: the right side may run after any part of the left side,
    /// so it sees the variables as they were at the start, with everything
    /// the left side touched unknown.
    fn branch_off(&mut self, variables: &Variables, note_names: bool) {
        let names = self.later.get_or_insert_with(HashSet::new);
        if note_names {
            names.extend(variables.names().map(str::to_string));
        }
        let base = self.entry.as_ref().unwrap_or(variables);
        let mut copy = base.clone();
        let changed: Vec<&str> = variables
            .names()
            .filter(|name| base.get(name) != variables.get(name))
            .chain(base.names().filter(|name| variables.get(name).is_none()))
            .collect();
        for name in changed {
            copy.mark_unknown(name);
        }
        self.current = Some(copy);
    }

    /// At a `|` and at a `&`: the next part starts from the variables as
    /// they were at the start.
    fn start_over(&mut self, variables: &Variables) {
        self.current = Some(self.entry.clone().unwrap_or_else(|| variables.clone()));
    }

    /// While a loop is walked ahead, what the right side of a `||` did is
    /// taken back at once.
    fn merge_while_walking_ahead(&self, variables: &mut Variables) {
        if self.later.is_some()
            && let Some(copy) = &self.current
        {
            variables.merge_back(copy);
        }
    }

    /// What the last stage of a pipeline changed is unknown afterwards.
    fn merge_last_stage(&self, variables: &mut Variables) {
        if let Some(last_stage) = &self.current {
            variables.merge_back(last_stage);
        }
    }
}

impl Walk<'_> {
    /// A line, a list or a pipeline: its statements in order.
    ///
    /// Each stage of a pipeline sees the variables as they were in front
    /// of the pipeline; what the stages before the last assign is dropped,
    /// and what the last one changes is unknown afterwards. The right side
    /// of `||` sees the variables as they were where its list began, and
    /// every name the line had set by then is unknown after the list.
    pub(crate) fn sequence(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
        and_chain: bool,
    ) -> Result<(), Refused> {
        // This function calls itself once for every list inside a list, so
        // it keeps little of its own: the work on the variables is done in
        // the functions it calls.
        let parts = children(node);
        let pipeline = node.kind() == "pipeline";
        let passes_on = and_chain && passes_the_chain_on(node.kind(), &parts);
        // Each copy of the variables costs a step for each of them.
        let copy = 1 + variables.len();
        let mut seen = Seen::at_the_start(pipeline, &parts, variables);
        self.spend(copy * usize::from(seen.entry.is_some() || seen.current.is_some()))?;
        let first = self.commands.len();
        let mut follows_a_statement = false;
        for part in parts {
            let kind = part.kind();
            let separator = SEPARATORS.contains(&kind);
            // Two statements without a token between them stand on two
            // lines.
            let line_break = !separator && follows_a_statement;
            follows_a_statement = !separator;
            if matches!(kind, "&&" | ";") || line_break {
                seen.settle(variables);
            }
            match kind {
                "&&" | ";" => {}
                "||" => {
                    // The names are noted, copied, compared, and marked
                    // when the list goes on.
                    self.spend(4 * copy)?;
                    seen.branch_off(variables, self.dry_walks == 0);
                }
                "|" | "|&" | "&" => {
                    self.background_seen |= kind == "&";
                    self.spend(copy)?;
                    seen.start_over(variables);
                }
                _ => {
                    match &mut seen.current {
                        Some(copy) => self.statement(part, copy, passes_on)?,
                        None => self.statement(part, variables, passes_on)?,
                    }
                    if self.dry_walks > 0 {
                        seen.merge_while_walking_ahead(variables);
                    }
                }
            }
        }
        seen.settle(variables);
        if pipeline {
            seen.merge_last_stage(variables);
            if self.commands.len() == first {
                self.commands.push(Command::stand_in(self.text(node)));
            }
        }
        Ok(())
    }

    /// One step further into statements that hold statements. Refused past
    /// the depth the walk follows.
    pub(crate) fn inside<T>(
        &mut self,
        walk: impl FnOnce(&mut Self) -> Result<T, Refused>,
    ) -> Result<T, Refused> {
        if self.statements_inside == MAX_STATEMENTS_INSIDE {
            return Err(Refused);
        }
        self.statements_inside += 1;
        let walked = walk(self);
        self.statements_inside -= 1;
        walked
    }

    /// A command behind `!`. A negation that leaves no command behind
    /// stays visible as a stand-in.
    pub(crate) fn negated(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
    ) -> Result<(), Refused> {
        let first = self.commands.len();
        self.inside(|walk| {
            for part in children(node) {
                if part.kind() != "!" {
                    walk.statement(part, variables, false)?;
                }
            }
            Ok(())
        })?;
        if self.commands.len() == first {
            self.commands.push(Command::stand_in(self.text(node)));
        }
        Ok(())
    }

    /// A group in parentheses. It runs in a shell of its own, so nothing it
    /// sets reaches the line.
    pub(crate) fn subshell(
        &mut self,
        node: Node<'_>,
        variables: &Variables,
    ) -> Result<(), Refused> {
        let first = self.commands.len();
        let mut inner = self.copy(variables)?;
        let mut holds_a_statement = false;
        self.inside(|walk| {
            for part in children(node) {
                // The grammar gives the `;` between two statements of a
                // group as a token.
                if matches!(part.kind(), "(" | ")" | ";") {
                    continue;
                }
                holds_a_statement |= part.kind() != "comment";
                walk.statement(part, &mut inner, false)?;
            }
            Ok(())
        })?;
        if holds_a_statement && self.commands.len() == first {
            self.commands.push(Command::stand_in(self.text(node)));
        }
        Ok(())
    }

    /// An assignment that is a statement of its own, `NAME=value`.
    ///
    /// The first assignment of a line is taken as written; after another
    /// command only the name counts as set. An assignment to a name that
    /// changes what the shell loads or runs is refused, and so is a value
    /// the shell would evaluate.
    pub(crate) fn assignment_statement(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
    ) -> Result<(), Refused> {
        let first = self.commands.len();
        let setting = self.assignment(node, variables)?;
        if changes_loading(&setting.name) || unsafe_number(&setting.name, &setting.value) {
            return Err(Refused);
        }
        variables.record(&setting, first > 0);
        // An assignment that can fail when the line runs, or to a name the
        // shell owns, stays visible as a command.
        if self.commands.len() == first
            && (holds_arithmetic(node, self.source) || SHELL_OWNED.contains(&setting.name.as_str()))
        {
            self.commands.push(Command::stand_in(self.text(node)));
        }
        self.names.push(setting.name);
        Ok(())
    }
}

/// Two statements that follow each other on one line without anything
/// between them, where the second is a negation, an `if`, a loop or a group
/// in parentheses: bash and zsh read such a line differently. Looked for
/// over the whole tree before the walk.
pub(crate) fn glued(node: Node<'_>, source: &str) -> Result<(), Refused> {
    const STATEMENTS: [&str; 18] = [
        "command",
        "variable_assignment",
        "variable_assignments",
        "list",
        "pipeline",
        "redirected_statement",
        "negated_command",
        "declaration_command",
        "unset_command",
        "test_command",
        "subshell",
        "compound_statement",
        "if_statement",
        "while_statement",
        "for_statement",
        "case_statement",
        "function_definition",
        "ERROR",
    ];
    let parts = children(node);
    for pair in parts.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        if !STATEMENTS.contains(&first.kind()) || !STATEMENTS.contains(&second.kind()) {
            continue;
        }
        let mut reached = second;
        while matches!(
            reached.kind(),
            "program" | "list" | "pipeline" | "redirected_statement"
        ) {
            match children(reached).first() {
                Some(inner) => reached = *inner,
                None => break,
            }
        }
        if !matches!(
            reached.kind(),
            "negated_command" | "if_statement" | "while_statement" | "for_statement" | "subshell"
        ) {
            continue;
        }
        let between = source
            .get(first.end_byte()..second.start_byte())
            .unwrap_or_default();
        if on_one_line(between) {
            return Err(Refused);
        }
    }
    for part in parts {
        glued(part, source)?;
    }
    Ok(())
}

/// Whether the text between two statements leaves them on one line. A
/// line continued with a backslash is one line.
fn on_one_line(between: &str) -> bool {
    !between.replace("\\\n", "").contains('\n')
}

#[cfg(test)]
mod tests {
    use super::super::record::{NESTED_OUTPUT, TRACKED_UNKNOWN};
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

    fn glued_in(line: &str) -> bool {
        let parsed = tree::parse(line).expect("the line parses");
        glued(parsed.root_node(), line).is_err()
    }

    #[test]
    fn a_negated_command_is_collected_like_any_other() {
        assert_eq!(
            argv("! grep -q zzz a.txt"),
            vec![vec!["grep", "-q", "zzz", "a.txt"]]
        );
        assert_eq!(walked("! echo $QZX"), Err(Refused));
    }

    #[test]
    fn a_negation_without_a_command_leaves_a_stand_in() {
        let found = commands("! x=1");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].argv, vec!["true"]);
        assert_eq!(found[0].text, "! x=1");
    }

    #[test]
    fn an_assignment_on_its_own_sets_the_name_and_adds_no_command() {
        let found = walked("x=1; echo ok").expect("the walk follows the line");
        assert_eq!(found.bare_assignment_names, vec!["x"]);
        assert_eq!(found.commands.len(), 1);
        assert_eq!(variables_after("x=1", &[]).get("x"), Some("1"));
        assert_eq!(walked("x=${y}; echo ok"), Err(Refused));
    }

    #[test]
    fn an_assignment_after_another_command_only_marks_the_name() {
        assert_eq!(
            variables_after("ls; x=1", &[]).get("x"),
            Some(TRACKED_UNKNOWN)
        );
        assert_eq!(
            variables_after("x=\"ab$(ls)\"", &[]).get("x"),
            Some(format!("ab{NESTED_OUTPUT}").as_str())
        );
    }

    #[test]
    fn an_assignment_to_a_name_that_changes_what_gets_loaded_is_refused() {
        assert!(walked("ZZQ=x; ls").is_ok());
        assert_eq!(walked("MANPATH=sub; ls"), Err(Refused));
        assert_eq!(walked("LANG=C; ls"), Err(Refused));
        assert_eq!(walked("LD_ZZQ=x; ls"), Err(Refused));
    }

    #[test]
    fn an_assignment_the_shell_would_evaluate_is_refused() {
        assert!(walked("OPTIND=1; ls").is_ok());
        assert_eq!(walked("OPTIND=x; ls"), Err(Refused));
    }

    #[test]
    fn an_assignment_that_can_fail_or_to_a_name_the_shell_owns_stays_visible() {
        assert!(
            commands("x=1; ls")
                .iter()
                .all(|found| found.argv != ["true"])
        );
        let arithmetic = commands("x=$((1+2))");
        assert_eq!(arithmetic[0].argv, vec!["true"]);
        assert_eq!(arithmetic[0].text, "x=$((1+2))");
        assert_eq!(commands("FUNCNAME=x")[0].argv, vec!["true"]);
        // A nested command in the value already left a command behind.
        assert_eq!(argv("x=\"ab$(ls)\""), vec![vec!["ls"]]);
    }

    #[test]
    fn a_group_in_parentheses_keeps_what_it_sets_to_itself() {
        assert_eq!(argv("(ls; id)"), vec![vec!["ls"], vec!["id"]]);
        let after = variables_after("(x=2; ls)", &[("x", "1")]);
        assert_eq!(after.get("x"), Some("1"));
        let empty = commands("(x=2)");
        assert_eq!(empty[0].argv, vec!["true"]);
        assert_eq!(empty[0].text, "(x=2)");
    }

    #[test]
    fn what_the_walk_does_not_follow_is_refused() {
        assert_eq!(walked("case a in a) cat a.txt;; esac"), Err(Refused));
        assert_eq!(walked("{ ls; }"), Err(Refused));
        assert_eq!(walked("f() { ls; }"), Err(Refused));
        assert_eq!(walked("A=1 B=2"), Err(Refused));
    }

    #[test]
    fn each_stage_of_a_pipeline_sees_the_variables_from_before_it() {
        // The second stage does not see what the first assigns.
        assert_eq!(walked("x=1 | echo \"ab`echo $x`\""), Err(Refused));
        // What the last stage changes is unknown afterwards, what an
        // earlier one sets is dropped.
        let after = variables_after("x=2 | y=2", &[("x", "1"), ("y", "1")]);
        assert_eq!(after.get("x"), Some("1"));
        assert_eq!(after.get("y"), Some(TRACKED_UNKNOWN));
    }

    #[test]
    fn a_pipeline_without_a_command_leaves_a_stand_in() {
        let found = commands("x=1 | y=2");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].argv, vec!["true"]);
    }

    #[test]
    fn the_right_side_of_or_sees_the_variables_from_where_the_list_began() {
        // `x=2` on the left may not have taken place.
        let after = variables_after("x=2 || y=3", &[("x", "1"), ("y", "1")]);
        assert_eq!(after.get("x"), Some(TRACKED_UNKNOWN));
        assert_eq!(after.get("y"), Some(TRACKED_UNKNOWN));
        // The right side reads `x` as unknown, not as the value the left
        // side set.
        let found =
            walked_with("x=2 || echo \"ab$x\"", &[("x", "1")]).expect("the walk follows the line");
        assert_eq!(found.commands[0].argv[1], format!("ab{TRACKED_UNKNOWN}"));
        // In a chain of `&&` every part sees what the one before it set.
        let chained = walked_with("x=2 && echo \"ab$x\"", &[]).expect("the walk follows the line");
        assert_eq!(chained.commands[0].argv[1], "ab2");
    }

    #[test]
    fn statements_on_two_lines_are_not_glued() {
        assert!(!glued_in("ls\n! true"));
        assert!(!glued_in("ls; ! true"));
        assert!(!glued_in("cat <<'EOF'\nhi\nEOF\nif true; then ls; fi"));
        assert!(!glued_in("if ls\nthen id\n! true\nfi"));
    }

    #[test]
    fn a_statement_glued_to_the_one_before_it_is_refused() {
        // The grammar gives such a line as a tree with an error, so the
        // rule is tested on the nodes of two statements on two lines, with
        // a text that has them on one.
        let line = "ls\n! true";
        let parsed = tree::parse(line).expect("the line parses");
        assert!(glued(parsed.root_node(), "ls  ! true").is_err());
        assert!(glued(parsed.root_node(), line).is_ok());
        let loops = "id\nfor f in a; do ls; done";
        let parsed = tree::parse(loops).expect("the line parses");
        assert!(glued(parsed.root_node(), &loops.replace('\n', " ")).is_err());
        // A statement of another kind may follow on the same line.
        let plain = "ls\nid";
        let parsed = tree::parse(plain).expect("the line parses");
        assert!(glued(parsed.root_node(), "ls id").is_ok());
        assert_eq!(walked("ZZQ=1 (ls)"), Err(Refused));
    }

    #[test]
    fn a_continued_line_is_one_line() {
        assert!(on_one_line("  "));
        assert!(on_one_line(" \\\n "));
        assert!(!on_one_line(" \n"));
        assert!(!on_one_line(" \\\n\n"));
    }
}
