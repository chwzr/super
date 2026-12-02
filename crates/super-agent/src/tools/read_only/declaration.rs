//! The walk of a declaration (`export`, `readonly`, `declare`, `typeset`,
//! `local`) and of an `unset`. Each becomes one record; the options and
//! operands bash and zsh do not carry out the same way are refused.

use tree_sitter::Node;

use super::builder::holds_arithmetic;
use super::names::{is_function_name, steers_execution};
use super::record::{Command, Refused, Setting, holds_placeholder};
use super::scan;
use super::shapes;
use super::tree::children;
use super::variables::{Variables, is_name};
use super::walk::Walk;

/// The letters of an option of `declare`, `typeset` and `local` that
/// change how a value is assigned.
const CHANGES_ASSIGNMENT: [char; 11] = ['n', 'i', 'a', 'l', 'u', 'A', 'E', 'F', 'L', 'R', 'Z'];

/// Whether an earlier word of a declaration is an option for functions.
fn names_functions(argv: &[String]) -> bool {
    argv.iter()
        .any(|word| regex!(r"^[-+][A-Za-z]*[fF]").is_match(word))
}

/// Whether a word has a `[` in front of any `=`.
fn subscript_before_equals(word: &str) -> bool {
    word.split('=')
        .next()
        .is_some_and(|name| name.contains('['))
}

impl Walk<'_> {
    /// A declaration. Its operands are resolved with the variables as they
    /// were in front of it, and what it assigns goes into the variables of
    /// the line.
    pub(crate) fn declaration(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
    ) -> Result<(), Refused> {
        let before = self.commands.len();
        let can_fail = holds_arithmetic(node, self.source);
        let lookup = self.copy(variables)?;
        let doubts = self.quote_scan_doubts;
        let mut argv: Vec<String> = Vec::new();
        let mut appends = false;
        let mut for_functions = false;
        let mut upper_case = false;
        let mut end: Option<usize> = None;
        for part in children(node) {
            let glued = end == Some(part.start_byte());
            end = Some(part.end_byte());
            let text = self.text(part);
            let head = argv.first().cloned().unwrap_or_default();
            let head = head.as_str();
            let scoped = matches!(head, "declare" | "typeset" | "local");
            match part.kind() {
                "export" | "local" | "readonly" | "declare" | "typeset" => {
                    argv.push(text.to_string());
                }
                "word" | "number" | "raw_string" | "string" | "concatenation" => {
                    // An operand split over quoted pieces that touch.
                    if glued {
                        return Err(Refused);
                    }
                    let word = self.value(part, &lookup)?;
                    let flag = word.starts_with(['-', '+']);
                    let holds = |letters: &[char]| flag && word[1..].contains(letters);
                    // zsh assigns to every name a pattern fits.
                    if holds(&['m']) {
                        return Err(Refused);
                    }
                    if scoped || head == "readonly" {
                        for_functions |= holds(&['f']);
                        upper_case |= holds(&['u', 'U']);
                        if for_functions && upper_case {
                            return Err(Refused);
                        }
                    }
                    if scoped && holds(&CHANGES_ASSIGNMENT) {
                        return Err(Refused);
                    }
                    if matches!(head, "export" | "readonly") {
                        if !holds(&['i', 'E', 'F'])
                            && holds(&['a', 'A'])
                            && !shapes::inert_operands(node, self.source)
                        {
                            return Err(Refused);
                        }
                        if holds(&['i', 'l', 'u', 'E', 'F', 'L', 'R', 'Z']) {
                            return Err(Refused);
                        }
                    }
                    if holds(&['T']) {
                        return Err(Refused);
                    }
                    // An element of an array.
                    if (scoped || head == "export")
                        && !word.starts_with('-')
                        && subscript_before_equals(&word)
                    {
                        return Err(Refused);
                    }
                    if scoped
                        && !flag
                        && !shapes::plain_name_with_inert_value(
                            part,
                            self.source,
                            names_functions(&argv),
                        )
                    {
                        return Err(Refused);
                    }
                    if !word.starts_with('-')
                        && let Some((at, _)) = word.char_indices().skip(1).find(|(_, c)| *c == '=')
                    {
                        let written = &word[..at];
                        let name = written.strip_suffix('+').unwrap_or(written);
                        if is_name(name) {
                            let assignment = Setting {
                                name: name.to_string(),
                                value: word[at + 1..].to_string(),
                                append: written.ends_with('+'),
                            };
                            self.declared(&assignment, variables, before, can_fail)?;
                            appends |= assignment.append;
                        }
                    }
                    argv.push(word);
                }
                "variable_assignment" => {
                    if scoped
                        && !shapes::plain_name_with_inert_value(
                            part,
                            self.source,
                            names_functions(&argv),
                        )
                    {
                        return Err(Refused);
                    }
                    let assignment = self.assignment(part, &lookup)?;
                    self.declared(&assignment, variables, before, can_fail)?;
                    appends |= assignment.append;
                    argv.push(format!("{}={}", assignment.name, assignment.value));
                }
                "variable_name" => {
                    if (scoped || head == "export")
                        && !text.starts_with('-')
                        && subscript_before_equals(text)
                    {
                        return Err(Refused);
                    }
                    if !(is_name(text) || (names_functions(&argv) && is_function_name(text))) {
                        return Err(Refused);
                    }
                    argv.push(text.to_string());
                }
                // `$'…'`, a bare `$name` and everything else.
                _ => return Err(Refused),
            }
        }
        let Some((head, operands)) = argv.split_first() else {
            return Err(Refused);
        };
        if !options_agree(head, operands) {
            return Err(Refused);
        }
        let text = self.text(node);
        self.commands.push(Command {
            argv,
            text: text.to_string(),
            unquoted_pattern: scan::unquoted_pattern(text),
            quote_scan_may_be_off: doubts != self.quote_scan_doubts,
            operand_appends: appends,
            ..Command::default()
        });
        Ok(())
    }

    /// Takes what a declaration assigns into the variables. `before` is
    /// how many commands the line had collected in front of the
    /// declaration.
    ///
    /// A declaration that holds arithmetic can fail when the line runs and
    /// then assigns nothing: it is refused where the walk would otherwise
    /// rely on the value.
    fn declared(
        &mut self,
        assignment: &Setting,
        variables: &mut Variables,
        before: usize,
        can_fail: bool,
    ) -> Result<(), Refused> {
        if can_fail
            && ((before == 0 && !holds_placeholder(&assignment.value))
                || variables.knows(&assignment.name))
        {
            return Err(Refused);
        }
        variables.record(assignment, before > 0);
        self.names.push(assignment.name.clone());
        Ok(())
    }

    /// An `unset` or `unsetenv`. It takes plain names and the options `-f`
    /// and `-v` in front of them; a name it takes away is empty from here
    /// on, or in doubt after another command.
    pub(crate) fn unset(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
    ) -> Result<(), Refused> {
        let after_another = !self.commands.is_empty();
        let doubts = self.quote_scan_doubts;
        let mut argv: Vec<String> = Vec::new();
        let mut function = false;
        let mut environment_only = false;
        let mut name_seen = false;
        for part in children(node) {
            let text = self.text(part);
            let name = match part.kind() {
                "unset" | "unsetenv" => {
                    environment_only = text == "unsetenv";
                    argv.push(text.to_string());
                    continue;
                }
                "variable_name" => {
                    if !(is_name(text) || (function && is_function_name(text))) {
                        return Err(Refused);
                    }
                    text.to_string()
                }
                "word" => {
                    let word = self.value(part, variables)?;
                    if word.starts_with('-') {
                        if name_seen || !matches!(word.as_str(), "-f" | "-v") {
                            return Err(Refused);
                        }
                        function |= word == "-f";
                        argv.push(word);
                        continue;
                    }
                    if !is_name(&word) {
                        return Err(Refused);
                    }
                    word
                }
                // Text in quotes, joined pieces, `$'…'`, a `$name`: the
                // shell may read a subscript or a pattern out of them.
                _ => return Err(Refused),
            };
            name_seen = true;
            if function || environment_only {
                // The name no longer has a value the walk knows.
                if variables.get(&name).is_some_and(holds_placeholder) {
                    return Err(Refused);
                }
            } else {
                if steers_execution(&name) {
                    return Err(Refused);
                }
                self.take_away(&name, after_another, variables);
            }
            argv.push(name);
        }
        let text = self.text(node);
        self.commands.push(Command {
            argv,
            text: text.to_string(),
            unquoted_pattern: scan::unquoted_pattern(text),
            quote_scan_may_be_off: doubts != self.quote_scan_doubts,
            ..Command::default()
        });
        Ok(())
    }
}

/// Whether bash and zsh are both known to take the options of a
/// declaration, and to do the same with them. `head` is the declaring word
/// and `operands` the words after it.
///
/// Each word knows options that go with an assignment and options that
/// only list. An option of the second kind with an assignment, an option
/// after the names, an option neither list has, and a `readonly` that
/// names a variable twice do not pass.
pub(crate) fn options_agree(head: &str, operands: &[String]) -> bool {
    let (assigning, listing): (Option<&regex::Regex>, &regex::Regex) = match head {
        "declare" | "typeset" => (
            Some(regex!(r"^[-+][rtx]+$")),
            regex!(r"^(?:-[fgprtxU]+|\+[grtx]+)$"),
        ),
        "local" => (Some(regex!(r"^[-+][rtx]+$")), regex!(r"^-[fprtx]+$")),
        "export" => (None, regex!(r"^-[aAfnp]+$")),
        "readonly" => (None, regex!(r"^-[aAfpx]+$")),
        _ => return true,
    };
    let mut makes_read_only = head == "readonly";
    let mut lists = false;
    let mut options_over = false;
    let mut names: Vec<&str> = Vec::new();
    for operand in operands {
        if !operand.starts_with(['-', '+']) {
            let assigns = operand.contains('=');
            let name = operand
                .split_once('=')
                .map_or(operand.as_str(), |(name, _)| {
                    name.strip_suffix('+').unwrap_or(name)
                });
            if assigns && (lists || (makes_read_only && names.contains(&name))) {
                return false;
            }
            names.push(name);
            options_over = true;
        } else if options_over {
            return false;
        } else if operand == "--" {
            options_over = true;
        } else if assigning.is_some_and(|form| form.is_match(operand)) {
            makes_read_only |= operand.starts_with('-') && operand.contains('r');
        } else if listing.is_match(operand) {
            lists = true;
        } else {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::record::{TRACKED_UNKNOWN, UNCERTAIN};
    use super::super::tree;
    use super::super::walk::testing::{HOME, argv, commands, walked, walked_with};
    use super::*;

    fn list(words: &str) -> Vec<String> {
        words.split_whitespace().map(str::to_string).collect()
    }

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
    fn a_declaration_becomes_one_record_with_its_words() {
        assert_eq!(
            argv("export ZZQ=1 B \"C D\""),
            vec![vec!["export", "ZZQ=1", "B", "C D"]]
        );
        let found = walked("export ZZQ=1; ls").expect("the walk follows the line");
        assert_eq!(found.bare_assignment_names, vec!["ZZQ"]);
        assert_eq!(found.commands[0].text, "export ZZQ=1");
        assert_eq!(found.commands[0].word_patterns, None);
        assert_eq!(walked("export $QZX"), Err(Refused));
        assert_eq!(walked("export $'A'"), Err(Refused));
    }

    #[test]
    fn what_a_declaration_assigns_goes_into_the_variables() {
        assert_eq!(variables_after("export ZZQ=a", &[]).get("ZZQ"), Some("a"));
        assert_eq!(
            variables_after("export 'ZZQ=a b'", &[]).get("ZZQ"),
            Some("a b")
        );
        assert_eq!(
            variables_after("ls; export ZZQ=a", &[]).get("ZZQ"),
            Some(TRACKED_UNKNOWN)
        );
        assert_eq!(
            variables_after("export ZZQ+=b", &[("ZZQ", "a")]).get("ZZQ"),
            Some("ab")
        );
        assert!(commands("export ZZQ+=b")[0].operand_appends);
        assert!(!commands("export ZZQ=b")[0].operand_appends);
    }

    #[test]
    fn an_operand_reads_the_variables_from_in_front_of_the_declaration() {
        // `B` does not see the `A` the same declaration assigns.
        assert_eq!(walked("export A=1 B=\"$A\""), Err(Refused));
        let found =
            walked_with("export A=2 B=\"$A\"", &[("A", "1")]).expect("the walk follows the line");
        assert_eq!(found.commands[0].argv, vec!["export", "A=2", "B=1"]);
    }

    #[test]
    fn an_option_that_changes_how_a_value_is_assigned_is_refused() {
        assert!(walked("declare -r ZZQ=1").is_ok());
        assert_eq!(walked("declare -i ZZQ=1; ls"), Err(Refused));
        assert_eq!(walked("typeset -l ZZQ=a"), Err(Refused));
        assert_eq!(walked("local -n ZZQ=a"), Err(Refused));
        assert_eq!(walked("export -i ZZQ=1"), Err(Refused));
        assert_eq!(walked("readonly -u ZZQ=a"), Err(Refused));
        assert_eq!(walked("declare -T A a"), Err(Refused));
        assert_eq!(walked("typeset -m 'ZZQ*'"), Err(Refused));
        assert_eq!(walked("declare -fu x"), Err(Refused));
        assert_eq!(walked("readonly -f -U x"), Err(Refused));
    }

    #[test]
    fn an_array_option_needs_operands_nothing_is_evaluated_in() {
        assert!(walked_with("readonly -a ZZQ", &[]).is_ok());
        assert_eq!(walked_with("readonly -a 'ZZQ=a[1]'", &[]), Err(Refused));
    }

    #[test]
    fn an_element_of_an_array_and_an_odd_operand_are_refused() {
        assert_eq!(walked_with("export 'a[1]=2'", &[]), Err(Refused));
        assert_eq!(walked_with("declare 'a[1]'", &[]), Err(Refused));
        assert!(walked_with("readonly 'a[1]=2'", &[]).is_ok());
        assert_eq!(walked_with("declare 'a b'", &[]), Err(Refused));
        assert_eq!(walked_with("local x=$'a'", &[]), Err(Refused));
        assert_eq!(walked_with("declare x=(a b)", &[]), Err(Refused));
        assert_eq!(walked_with("export A\"B\"=1", &[]), Err(Refused));
        assert_eq!(walked_with("declare -f a.b c*d", &[]), Err(Refused));
        assert!(walked_with("declare -f a.b", &[]).is_ok());
    }

    #[test]
    fn a_declaration_with_arithmetic_is_refused_where_the_walk_relies_on_its_value() {
        // The first command of the line, with a written value.
        assert_eq!(walked("export A=1 B=$((1+2))"), Err(Refused));
        // After another command the values only count as set.
        assert!(walked("ls; export A=1 B=$((1+2))").is_ok());
        assert_eq!(
            walked_with("ls; export A=2 B=$((1+2))", &[("A", "1")]),
            Err(Refused)
        );
        assert!(walked("export A=1 B=2").is_ok());
    }

    #[test]
    fn options_both_shells_take_pass() {
        assert!(options_agree("declare", &list("-r A=1")));
        assert!(options_agree("declare", &list("+x A")));
        assert!(options_agree("declare", &list("-p A")));
        assert!(options_agree("local", &list("-rx A=1 B")));
        assert!(options_agree("export", &list("-p")));
        assert!(options_agree("export", &list("A=1 B=2")));
        assert!(options_agree("export", &list("-- A=1")));
        assert!(options_agree("readonly", &list("A=1 B=1")));
    }

    #[test]
    fn options_the_shells_do_not_share_or_carry_out_differently_do_not_pass() {
        // An option neither list has.
        assert!(!options_agree("export", &list("-x ZZQ=1")));
        assert!(!options_agree("local", &list("-g A")));
        assert!(!options_agree("declare", &list("- A")));
        // A listing option with an assignment.
        assert!(!options_agree("export", &list("-p ZZQ=1")));
        assert!(!options_agree("declare", &list("-f A=1")));
        // An option after the names.
        assert!(!options_agree("declare", &list("A -r")));
        assert!(!options_agree("export", &list("-- -p")));
        // A name made read-only twice.
        assert!(!options_agree("readonly", &list("ZZQ=1 ZZQ=2")));
        assert!(!options_agree("declare", &list("-r A=1 A=2")));
        assert!(options_agree("declare", &list("-x A=1 A=2")));
        assert!(!options_agree("readonly", &list("A A=1")));
        assert_eq!(walked("export -x ZZQ=1"), Err(Refused));
        assert_eq!(walked("readonly ZZQ=1 ZZQ=2"), Err(Refused));
    }

    #[test]
    fn unset_becomes_one_record_and_takes_its_names_away() {
        assert_eq!(argv("unset -v X Y"), vec![vec!["unset", "-v", "X", "Y"]]);
        assert_eq!(variables_after("unset X", &[("X", "1")]).get("X"), Some(""));
        assert_eq!(
            variables_after("ls; unset X", &[("X", "1")]).get("X"),
            Some(UNCERTAIN)
        );
        assert_eq!(commands("unset X")[0].word_patterns, None);
    }

    #[test]
    fn unset_takes_plain_names_and_two_options_only() {
        assert_eq!(walked("unset -n ZZQ; ls"), Err(Refused));
        assert_eq!(walked("unset X -v"), Err(Refused));
        assert_eq!(walked("unset 'X'"), Err(Refused));
        assert_eq!(walked("unset \"X\""), Err(Refused));
        assert_eq!(walked("unset $QZX"), Err(Refused));
        assert_eq!(walked("unset a.b"), Err(Refused));
        assert_eq!(walked("unset -f a.b"), Err(Refused));
        assert!(walked("unset -f fn").is_ok());
    }

    #[test]
    fn unset_of_a_name_that_steers_the_shell_is_refused() {
        assert!(walked("unset ZZQ; ls").is_ok());
        assert_eq!(walked("unset OPTIND; ls"), Err(Refused));
        assert_eq!(walked("unset IFS"), Err(Refused));
        assert_eq!(walked("unset PATH"), Err(Refused));
        // A function of that name, or the environment only, is another
        // matter.
        assert!(walked("unset -f PATH").is_ok());
        assert!(walked("unsetenv PATH").is_ok());
    }

    #[test]
    fn unset_of_a_function_needs_a_value_the_walk_knows() {
        assert_eq!(
            variables_after("unset -f x", &[("x", "1")]).get("x"),
            Some("1")
        );
        assert_eq!(
            walked_with("unset -f x", &[("x", TRACKED_UNKNOWN)]),
            Err(Refused)
        );
        assert_eq!(walked_with("unsetenv x", &[("x", UNCERTAIN)]), Err(Refused));
    }
}
