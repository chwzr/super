//! The walk over the tree of a line. It collects every single command and
//! refuses every shape it cannot follow.
//!
//! A line with a loop is walked twice. The first pass takes the loop as if
//! its body ran once. The second finds out, before it walks a loop, which
//! variables the loop changes, and walks the loop with those unknown: that
//! is what a later pass of the loop sees. Where the two passes do not come
//! to the same result, the line is marked.

use std::cell::Cell;
use std::collections::HashSet;

use tree_sitter::Node;

use super::entry;
use super::raw;
use super::record::{Analysis, Command, Refused, Walked};
use super::shapes;
use super::tree::{self, any_node, children};
use super::variables::Variables;

/// How deep nested commands may stand inside one another. The walk goes
/// down several calls for each of them, so a line that nests them without
/// end could use up the stack. No line a person or an agent writes comes
/// near this depth; a deeper one is refused.
const MAX_NESTING: usize = 8;

/// How much work the walk does on one line before it gives up, in steps.
/// A statement walked costs [`STATEMENT`] steps, a word read [`WORD`], and
/// every variable copied, compared or looked through one.
///
/// A line that is walked once from end to end stays far below this, however
/// long it is. What costs more is work that multiplies: loops inside
/// loops, each walked ahead before it is walked, and many variables copied
/// for every branch of many. Such a line is refused when the steps are
/// used up, so no line keeps the check busy.
pub(crate) const MAX_STEPS: usize = 300_000;

/// The steps of one statement.
const STATEMENT: usize = 8;

/// The steps of one word, with one more for every [`TEXT_PER_STEP`] bytes
/// of its text.
const WORD: usize = 2;
const TEXT_PER_STEP: usize = 32;

/// The steps of one copy of `variables`, or of one look through all of
/// them.
pub(crate) fn copy_cost(variables: &Variables) -> usize {
    1 + variables.len() + variables.text_length() / TEXT_PER_STEP
}

/// The walk over one line: what it collects, and what it counts on the way.
pub(crate) struct Walk<'source> {
    pub(crate) source: &'source str,
    /// The user's home folder, which a `$HOME` the line has not set stands
    /// for.
    pub(crate) home: &'source str,
    /// The commands collected so far, in order.
    pub(crate) commands: Vec<Command>,
    /// The names the line assigns on their own.
    pub(crate) names: Vec<String>,
    /// How many variables, arithmetic expansions and nested commands were
    /// read into words so far. A command or a redirect compares the count
    /// before and after to know whether it came from the line as written.
    pub(crate) expansions: usize,
    /// How many here-documents were put into a word as text. Compared the
    /// same way.
    pub(crate) bodies_as_text: usize,
    /// How many of those came from a nested command whose text holds
    /// quotes or a backslash, so that a scan of a command's text for
    /// quotes may be off.
    pub(crate) quote_scan_doubts: usize,
    /// The length of all values of variables put into words so far.
    pub(crate) spliced: usize,
    /// A word took the value the line had assigned to a variable.
    pub(crate) uses_assigned_value: bool,
    /// A `&` came earlier on the line.
    pub(crate) background_seen: bool,
    /// The line read `$!` before it had sent anything to the background.
    pub(crate) reads_unset_job_id: bool,
    /// The names the line set to nothing or took away with `unset`.
    pub(crate) set_or_unset: HashSet<String>,
    /// This is the second pass over a line with a loop.
    pub(crate) later_pass: bool,
    /// How many loops are being walked ahead, one inside the other, to
    /// find the variables they change.
    pub(crate) dry_walks: usize,
    /// The loop that is being walked ahead.
    pub(crate) dry_walk_of: Option<usize>,
    /// How many loops, branches, groups and negations the walk is inside
    /// of.
    pub(crate) statements_inside: usize,
    /// How many nested commands the walk is inside of.
    nesting: usize,
    /// The steps of work done so far, over both passes of a line.
    steps: Cell<usize>,
}

/// Follows the line `source` from the root of its tree: the tests on the
/// line as written, the checks over the whole tree, the walk, and the
/// checks on what it collected. `home` is the user's home folder.
pub(crate) fn walk(root: Node<'_>, source: &str, home: &str) -> Walked {
    if raw::refused(source) {
        return Err(Refused);
    }
    entry::before_the_walk(root, source)?;
    let has_loop = any_node(root, &|node| {
        matches!(node.kind(), "for_statement" | "while_statement")
    });
    let mut steps = 0;
    let mut analysis = pass(root, source, home, has_loop, false, &mut steps)?;
    if has_loop {
        // What a later pass of a loop sees. Where that is not what the
        // first pass saw, or cannot be followed, the line is marked.
        let later = pass(root, source, home, has_loop, true, &mut steps);
        analysis.later_loop_passes_differ = later.ok().as_ref() != Some(&analysis);
    }
    Ok(analysis)
}

/// One pass over the tree, and the checks on the commands it collected.
/// `steps` is the work done on the line so far; the pass adds its own.
fn pass(
    root: Node<'_>,
    source: &str,
    home: &str,
    has_loop: bool,
    later_pass: bool,
    steps: &mut usize,
) -> Walked {
    let mut walk = Walk::new(source, home);
    walk.later_pass = later_pass;
    walk.steps.set(*steps);
    let mut variables = Variables::default();
    let walked = walk.statement(root, &mut variables, true);
    *steps = walk.steps.get();
    walked?;
    shapes::collected(&walk.commands, has_loop)?;
    let analysis = Analysis {
        commands: walk.commands,
        bare_assignment_names: walk.names,
        has_loop,
        uses_assigned_value: walk.uses_assigned_value,
        reads_unset_job_id: walk.reads_unset_job_id,
        ..Analysis::default()
    };
    entry::after_the_walk(root, source, &analysis)?;
    Ok(analysis)
}

impl<'source> Walk<'source> {
    /// A walk that has collected nothing yet.
    pub(crate) fn new(source: &'source str, home: &'source str) -> Self {
        Self {
            source,
            home,
            commands: Vec::new(),
            names: Vec::new(),
            expansions: 0,
            bodies_as_text: 0,
            quote_scan_doubts: 0,
            spliced: 0,
            uses_assigned_value: false,
            background_seen: false,
            reads_unset_job_id: false,
            set_or_unset: HashSet::new(),
            later_pass: false,
            dry_walks: 0,
            dry_walk_of: None,
            statements_inside: 0,
            nesting: 0,
            steps: Cell::new(0),
        }
    }

    /// Counts `steps` of work without asking whether any are left. For
    /// work that cannot stop halfway; the next [`Walk::spend`] refuses.
    pub(crate) fn count(&self, steps: usize) {
        self.steps.set(self.steps.get().saturating_add(steps));
    }

    /// Counts `steps` of work. Refused once the steps of a line are used
    /// up.
    pub(crate) fn spend(&self, steps: usize) -> Result<(), Refused> {
        self.count(steps);
        if self.steps.get() > MAX_STEPS {
            return Err(Refused);
        }
        Ok(())
    }

    /// A copy of `variables` for a part of the line that works on its own:
    /// a branch, a body, a stage of a pipeline, a nested command. Costs a
    /// step for each variable, and for its text like the text of a word.
    pub(crate) fn copy(&self, variables: &Variables) -> Result<Variables, Refused> {
        self.spend(copy_cost(variables))?;
        Ok(variables.clone())
    }

    /// The steps of reading the word at `node`.
    pub(crate) fn spend_on_word(&self, node: Node<'_>) -> Result<(), Refused> {
        self.spend(WORD + node.byte_range().len() / TEXT_PER_STEP)
    }

    /// The part of the line that `node` covers.
    pub(crate) fn text(&self, node: Node<'_>) -> &'source str {
        tree::text(node, self.source)
    }

    /// One statement, by the type of its node. `variables` is what the
    /// line has set where the statement starts; the statement writes what
    /// it sets into it.
    pub(crate) fn statement(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
        and_chain: bool,
    ) -> Result<(), Refused> {
        self.spend(STATEMENT)?;
        match node.kind() {
            "command" => {
                self.command(node, variables)?;
                if and_chain && let Some(own) = self.commands.last_mut() {
                    own.and_chain_operand = true;
                }
                Ok(())
            }
            "redirected_statement" => self.redirected(node, variables, and_chain),
            "comment" => Ok(()),
            "program" | "list" | "pipeline" => self.sequence(node, variables, and_chain),
            "negated_command" => self.negated(node, variables),
            "declaration_command" => self.declaration(node, variables),
            "variable_assignment" => self.assignment_statement(node, variables),
            "for_statement" => self.for_loop(node, variables),
            "if_statement" | "while_statement" => self.conditional(node, variables),
            "subshell" => self.subshell(node, variables),
            "test_command" => self.test(node, variables),
            "unset_command" => self.unset(node, variables),
            // A `case`, a function, a group in braces, a counting loop,
            // several assignments in a row, and whatever else the grammar
            // knows.
            _ => Err(Refused),
        }
    }

    /// The inside of a nested command, `$(…)` or backticks. Its commands
    /// join the commands of the line and are judged like any other. What
    /// it sets does not reach the outside.
    pub(crate) fn nested(&mut self, node: Node<'_>, variables: &Variables) -> Result<(), Refused> {
        let parts = children(node);
        // Every byte belongs to a statement or lies between two of them.
        let mut end: Option<usize> = None;
        for part in &parts {
            if let Some(end) = end
                && !self.lies_between_statements(end, part.start_byte())
            {
                return Err(Refused);
            }
            end = Some(part.end_byte());
        }
        if let Some(end) = end
            && !self.lies_between_statements(end, node.end_byte())
        {
            return Err(Refused);
        }
        if self.nesting == MAX_NESTING {
            return Err(Refused);
        }
        let mut inside = self.copy(variables)?;
        let first = self.commands.len();
        let mut holds_a_statement = false;
        self.nesting += 1;
        for part in parts {
            // The grammar gives the `;` and the `&` between two statements
            // as tokens here. They count as the text between statements.
            if matches!(part.kind(), "$(" | "`" | ")" | ";" | "&") {
                continue;
            }
            holds_a_statement |= part.kind() != "comment";
            self.statement(part, &mut inside, false)?;
        }
        self.nesting -= 1;
        if holds_a_statement && self.commands.len() == first {
            self.commands
                .push(Command::stand_in(self.text(node).trim_start()));
        }
        Ok(())
    }

    /// Whether the bytes from `from` to `to` hold only what may stand
    /// between two statements of a nested command: blanks, tabs, line
    /// breaks, `;`, `&` and a line continued with a backslash.
    fn lies_between_statements(&self, from: usize, to: usize) -> bool {
        self.source.get(from..to).is_some_and(|gap| {
            gap.replace("\\\r\n", "")
                .replace("\\\n", "")
                .chars()
                .all(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | ';' | '&'))
        })
    }
}

/// What the tests of the walk's parts share.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// The home folder the tests walk with.
    pub(crate) const HOME: &str = "/Users/tester";

    pub(crate) fn walked(line: &str) -> Walked {
        let tree = tree::parse(line).expect("the line parses");
        walk(tree.root_node(), line, HOME)
    }

    /// The walk of `line` on a line that has set `set` before, without the
    /// checks on the line as written.
    pub(crate) fn walked_with(line: &str, set: &[(&str, &str)]) -> Walked {
        let tree = tree::parse(line).expect("the line parses");
        let mut variables = Variables::default();
        for (name, value) in set {
            variables.set(name, *value);
        }
        let mut walk = Walk::new(line, HOME);
        walk.statement(tree.root_node(), &mut variables, true)?;
        Ok(Analysis {
            commands: walk.commands,
            bare_assignment_names: walk.names,
            uses_assigned_value: walk.uses_assigned_value,
            reads_unset_job_id: walk.reads_unset_job_id,
            ..Analysis::default()
        })
    }

    impl Walk<'_> {
        /// The steps of work counted so far.
        pub(crate) fn steps_counted(&self) -> usize {
            self.steps.get()
        }
    }

    /// The steps of work the two passes over `line` count, whether or not
    /// they follow it to its end.
    pub(crate) fn steps(line: &str) -> usize {
        let tree = tree::parse(line).expect("the line parses");
        let mut steps = 0;
        for later_pass in [false, true] {
            let _ = pass(tree.root_node(), line, HOME, true, later_pass, &mut steps);
        }
        steps
    }

    pub(crate) fn commands(line: &str) -> Vec<Command> {
        walked(line).expect("the walk follows the line").commands
    }

    pub(crate) fn argv(line: &str) -> Vec<Vec<String>> {
        commands(line)
            .into_iter()
            .map(|command| command.argv)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{argv, commands, walked};
    use super::*;

    #[test]
    fn joined_commands_are_collected_in_order() {
        assert_eq!(
            argv("cat a.txt && wc -l b.txt; ls | head -3 || true\nid"),
            vec![
                vec!["cat", "a.txt"],
                vec!["wc", "-l", "b.txt"],
                vec!["ls"],
                vec!["head", "-3"],
                vec!["true"],
                vec!["id"],
            ]
        );
    }

    #[test]
    fn a_shape_the_walk_does_not_know_is_refused() {
        assert_eq!(walked("for ((i=0;i<1;i++)); do ls; done"), Err(Refused));
        assert_eq!(walked("echo $QZX"), Err(Refused));
        assert_eq!(walked("echo ${HOME}"), Err(Refused));
        assert_eq!(walked("{ ls; }"), Err(Refused));
        assert_eq!(walked("X=1 Y=2"), Err(Refused));
    }

    #[test]
    fn each_kind_of_statement_the_walk_knows_is_followed() {
        for line in [
            "for f in a b; do ls; done",
            "if true; then ls; fi",
            "while true; do ls; done",
            "(ls)",
            "! ls",
            "X=1",
            "export X=1",
            "unset X",
            "[ -f a.txt ]",
        ] {
            assert!(walked(line).is_ok(), "{line}");
        }
    }

    #[test]
    fn a_line_with_a_loop_is_walked_twice() {
        let found = walked("ls; for f in a b; do id; done").expect("the walk follows the line");
        assert!(found.has_loop);
        assert!(!found.later_loop_passes_differ);
        assert_eq!(found.commands.len(), 2);
        assert!(
            !walked("ls; id")
                .expect("the walk follows the line")
                .has_loop
        );
        // The second pass looks ahead through each loop, five deep at most.
        let nested = |depth: usize| {
            format!(
                "{}ls{}",
                "while true; do ".repeat(depth),
                "; done".repeat(depth)
            )
        };
        let five = walked(&nested(5)).expect("the walk follows the line");
        assert!(!five.later_loop_passes_differ);
        // A second pass that cannot be followed marks the line.
        let six = walked(&nested(6)).expect("the first pass follows the line");
        assert!(six.later_loop_passes_differ);
    }

    #[test]
    fn the_steps_of_a_line_are_counted_and_run_out() {
        // The line, its one command and two words, on each of two passes.
        assert_eq!(testing::steps("ls -la"), 2 * (2 * STATEMENT + 2 * WORD));
        assert_eq!(
            testing::steps(&format!("ls {}", "a".repeat(10 * TEXT_PER_STEP))),
            2 * (2 * STATEMENT + 2 * WORD + 10)
        );
        let walk = Walk::new("ls", testing::HOME);
        assert_eq!(walk.spend(MAX_STEPS), Ok(()));
        assert_eq!(walk.spend(1), Err(Refused));
        assert_eq!(walk.spend(0), Err(Refused));
    }

    #[test]
    fn a_copy_of_the_variables_costs_a_step_for_each() {
        let mut variables = Variables::default();
        for name in ["a", "b", "c"] {
            variables.set(name, "1");
        }
        let walk = Walk::new("ls", testing::HOME);
        assert_eq!(walk.copy(&variables), Ok(variables.clone()));
        assert_eq!(walk.steps_counted(), 4);
        // A long value costs as much as a word of its length.
        variables.set("d", "a".repeat(10 * TEXT_PER_STEP - 3));
        assert_eq!(walk.copy(&variables), Ok(variables.clone()));
        assert_eq!(walk.steps_counted(), 4 + 5 + 10);
        walk.count(MAX_STEPS);
        assert_eq!(walk.copy(&variables), Err(Refused));
    }

    #[test]
    fn work_that_cannot_stop_halfway_is_counted_and_refused_afterwards() {
        let walk = Walk::new("ls", testing::HOME);
        walk.count(MAX_STEPS + 5);
        assert_eq!(walk.steps_counted(), MAX_STEPS + 5);
        assert_eq!(walk.spend(0), Err(Refused));
    }

    #[test]
    fn a_line_that_does_not_parse_is_refused() {
        assert!(walked("ls 'a b'").is_ok());
        assert_eq!(walked("ls 'a"), Err(Refused));
        assert_eq!(walked("ls &&"), Err(Refused));
    }

    #[test]
    fn a_shape_of_the_line_as_written_is_refused() {
        assert!(walked("echo 'a b'").is_ok());
        assert_eq!(walked(r"echo a\ b"), Err(Refused));
        assert_eq!(walked("ls =ls"), Err(Refused));
    }

    #[test]
    fn only_a_chain_of_and_marks_its_operands() {
        assert!(
            commands("ls && id")
                .iter()
                .all(|command| command.and_chain_operand)
        );
        assert!(
            commands("ls || id")
                .iter()
                .all(|command| !command.and_chain_operand)
        );
        assert!(
            commands("ls; id")
                .iter()
                .all(|command| !command.and_chain_operand)
        );
        assert!(
            commands("ls | wc")
                .iter()
                .all(|command| !command.and_chain_operand)
        );
    }

    #[test]
    fn the_commands_of_a_nested_command_come_before_the_command_that_holds_it() {
        assert_eq!(
            argv(r#"echo "ab$(ls -la | wc -l)" c"#),
            vec![
                vec!["ls".to_string(), "-la".to_string()],
                vec!["wc".to_string(), "-l".to_string()],
                vec![
                    "echo".to_string(),
                    format!("ab{}", super::super::record::NESTED_OUTPUT),
                    "c".to_string()
                ],
            ]
        );
        assert_eq!(
            argv("echo \"ab`ls; id`\"")[..2],
            [vec!["ls".to_string()], vec!["id".to_string()]]
        );
    }

    #[test]
    fn a_nested_command_the_walk_cannot_follow_is_refused() {
        assert!(walked(r#"echo "ab$(ls)""#).is_ok());
        assert!(walked(r#"echo "ab$(for f in a; do ls; done)""#).is_ok());
        assert_eq!(
            walked(r#"echo "ab$(case a in a) ls;; esac)""#),
            Err(Refused)
        );
        assert_eq!(walked(r#"echo "ab$(ls $QZX)""#), Err(Refused));
        assert_eq!(walked(r#"echo "ab$(< a.txt)""#), Err(Refused));
    }

    #[test]
    fn a_backslash_between_backticks_is_refused() {
        assert!(walked("echo \"ab`echo hi`\"").is_ok());
        // The shell runs `rm a.txt` in both: it reads the inner backticks
        // and the `$(` without their backslashes.
        assert_eq!(walked("echo \"ab`echo \\`rm a.txt\\``\""), Err(Refused));
        assert_eq!(walked("echo \"ab`echo \"\\$(rm a.txt)\"`\""), Err(Refused));
        assert_eq!(walked("echo \"ab`echo a\\\\b`\""), Err(Refused));
        assert!(walked("echo \"ab$(echo a\\\\b)\"").is_ok());
    }

    #[test]
    fn a_nested_command_holds_only_statements_and_what_stands_between_them() {
        let between = |line: &str, from: usize, to: usize| {
            Walk::new(line, testing::HOME).lies_between_statements(from, to)
        };
        assert!(between("a ; \t\n& b", 1, 8));
        assert!(between("a \\\n b", 1, 5));
        assert!(!between("a x b", 1, 4));
        assert!(!between("a \\ b", 1, 4));
    }

    #[test]
    fn a_comment_in_a_nested_command_is_passed_over_by_the_walk() {
        let first = |line: &str| {
            testing::walked_with(line, &[])
                .expect("the walk follows the line")
                .commands
                .remove(0)
                .argv
        };
        assert_eq!(
            first("echo \"ab$(ls # only this\n)\""),
            vec!["ls".to_string()]
        );
        assert_eq!(
            first("echo \"ab$(# only this\nls)\""),
            vec!["ls".to_string()]
        );
        // The check on the text around nested commands then refuses the
        // line: a comment may hide where the nested command ends.
        assert_eq!(walked("echo \"ab$(ls # only this\n)\""), Err(Refused));
    }

    #[test]
    fn a_background_sign_is_noted() {
        let line = "ls & id";
        let tree = tree::parse(line).expect("the line parses");
        let mut walk = Walk::new(line, testing::HOME);
        walk.statement(tree.root_node(), &mut Variables::default(), true)
            .expect("the walk follows the line");
        assert!(walk.background_seen);
        let line = "ls && id";
        let tree = tree::parse(line).expect("the line parses");
        let mut walk = Walk::new(line, testing::HOME);
        walk.statement(tree.root_node(), &mut Variables::default(), true)
            .expect("the walk follows the line");
        assert!(!walk.background_seen);
    }
}
