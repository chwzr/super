//! A test in brackets, `[ … ]` or `[[ … ]]`. It becomes one record whose
//! words start with `[[`, followed by its operators and operands.

use tree_sitter::Node;

use super::record::{Command, Refused};
use super::scan;
use super::tree::children;
use super::variables::Variables;
use super::walk::Walk;

/// The nodes a test is built of beside its operands.
const EXPRESSIONS: [&str; 4] = [
    "unary_expression",
    "binary_expression",
    "negated_expression",
    "parenthesized_expression",
];

/// The characters that end a word for the shell, start an expansion or a
/// quote, or are read as a pattern of their own.
const MEANS_SOMETHING_TO_THE_SHELL: [char; 18] = [
    ' ', '\t', '\n', '|', '&', ';', '<', '>', '(', ')', '$', '`', '\\', '\'', '"', '{', '}', '#',
];

impl Walk<'_> {
    /// A test in brackets.
    pub(crate) fn test(&mut self, node: Node<'_>, variables: &Variables) -> Result<(), Refused> {
        let parts = children(node);
        let double = parts.iter().any(|part| part.kind() == "[[");
        // The grammar could give other brackets as a test; only these two
        // forms are followed.
        if !parts
            .first()
            .is_some_and(|open| matches!(open.kind(), "[" | "[["))
        {
            return Err(Refused);
        }
        // Text the grammar passed over inside the brackets would reach the
        // shell unseen.
        if !self.covers(node, double) {
            return Err(Refused);
        }
        let doubts = self.quote_scan_doubts;
        let mut argv = vec!["[[".to_string()];
        for part in parts {
            if matches!(part.kind(), "[[" | "]]" | "[" | "]") {
                continue;
            }
            self.test_operand(part, &mut argv, double, variables)?;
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

    /// Whether the children of a test, and of every expression in it,
    /// cover its text: between two of them, and after the last, only
    /// blanks stand. In double brackets a line break and a comment count
    /// as blank too.
    fn covers(&self, node: Node<'_>, double: bool) -> bool {
        let blank = |from: usize, to: usize| {
            self.source.get(from..to).is_some_and(|gap| {
                let gap = gap.replace("\\\n", "");
                let gap = if double {
                    regex!(r"#[^\n]*").replace_all(&gap, "").into_owned()
                } else {
                    gap
                };
                gap.chars()
                    .all(|c| matches!(c, ' ' | '\t') || (double && c == '\n'))
            })
        };
        let mut end: Option<usize> = None;
        for part in children(node) {
            if let Some(end) = end
                && !blank(end, part.start_byte())
            {
                return false;
            }
            end = Some(part.end_byte());
            if EXPRESSIONS.contains(&part.kind()) && !self.covers(part, double) {
                return false;
            }
        }
        end.is_none_or(|end| blank(end, node.end_byte()))
    }

    /// One node of a test: an expression is read child by child, an
    /// operator is taken as written, and an operand is resolved like the
    /// word of a command. What zsh would evaluate, and what could end the
    /// test early, is refused.
    fn test_operand(
        &mut self,
        node: Node<'_>,
        argv: &mut Vec<String>,
        double: bool,
        variables: &Variables,
    ) -> Result<(), Refused> {
        let text = self.text(node);
        match node.kind() {
            kind if EXPRESSIONS.contains(&kind) => {
                let parts = children(node);
                for (index, part) in parts.iter().enumerate() {
                    let next = parts.get(index + 1);
                    if matches!(part.kind(), "simple_expansion" | "expansion")
                        && let Some(next) = next
                    {
                        // zsh reads a subscript or a modifier after a
                        // variable as code.
                        let after = self.text(*next);
                        let special = part.kind() == "simple_expansion"
                            && self.name_read(*part).is_some_and(|(_, special)| special);
                        if regex!(r"^(?:\[|:[A-Za-z&])").is_match(after)
                            || (special
                                && regex!(
                                    r"^(?:[A-Za-z0-9_\x{80}-\x{10FFFF}]*|[-?*@!#$])(?:\[|:[A-Za-z&])"
                                )
                                .is_match(after))
                        {
                            return Err(Refused);
                        }
                    }
                    // zsh reads `!(` as the start of a pattern.
                    if double
                        && part.kind() == "!"
                        && next.is_some_and(|next| next.start_byte() == part.end_byte())
                    {
                        return Err(Refused);
                    }
                    self.test_operand(*part, argv, double, variables)?;
                }
            }
            // Between single brackets the shell reads these as its own:
            // a redirect, the end of the command, a group. The grammar
            // takes them as operators of the test, so `[ a > b ]` would
            // pass as a comparison while the shell writes the file `b`,
            // and `[ a || b ]` while the shell runs `b`.
            "(" | ")" | "&&" | "||" | "<" | ">" if !double => return Err(Refused),
            "test_operator" | "!" | "(" | ")" | "&&" | "||" | "==" | "=" | "!=" | "<" | ">"
            | "=~" => argv.push(text.to_string()),
            kind @ ("regex" | "extglob_pattern") => {
                // Between single brackets the shell reads the right side
                // of a comparison like any other word, so a `|`, a `;` or
                // a `>` in it ends the test where the grammar goes on.
                if !double && text.contains(MEANS_SOMETHING_TO_THE_SHELL) {
                    return Err(Refused);
                }
                if !pattern_passes(text, kind == "regex") {
                    return Err(Refused);
                }
                argv.push(text.to_string());
            }
            // In double brackets a comment is passed over like a blank.
            "comment" if double => {}
            "test_rhs_missing" => return Err(Refused),
            _ => {
                let word = self.value(node, variables)?;
                if double && (may_close_the_test(&word) || may_close_the_test(text)) {
                    return Err(Refused);
                }
                if regex!(r"\]\][\s\S]*[;&|<>\n]").is_match(&word) {
                    return Err(Refused);
                }
                argv.push(word);
            }
        }
        Ok(())
    }
}

/// Whether the pattern or the regular expression on the right of a
/// comparison holds nothing a shell would expand or run, and nothing that
/// could end the test where the grammar does not see it end.
fn pattern_passes(text: &str, regex: bool) -> bool {
    // An expansion, a nested command, a command used as a file.
    if regex!(r#"\$[({\[A-Za-z0-9_#?!*@$'"+~^=\x{80}-\x{10FFFF}-]"#).is_match(text)
        || text.contains('`')
        || text.contains("<(")
        || text.contains(">(")
        || text.starts_with("=(")
    {
        return false;
    }
    if regex {
        if holds_zsh_process_form(text) || !regex_stays_inside(text) {
            return false;
        }
    } else if regex!(r"(?:^|[^\\])&").is_match(text) {
        return false;
    }
    !text.contains("&&") && !may_close_the_test(text)
}

/// Whether a regular expression keeps to itself: outside quotes and
/// escapes it has no `||` outside parentheses, no `&`, and parentheses
/// that match.
fn regex_stays_inside(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let mut depth = 0_usize;
    let mut index = 0;
    while index < characters.len() {
        match characters[index] {
            '\\' => index += 1,
            quote @ ('\'' | '"') => {
                index += 1;
                while index < characters.len() && characters[index] != quote {
                    index += 1;
                }
            }
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            '&' => return false,
            '|' if depth == 0 && characters.get(index + 1) == Some(&'|') => return false,
            _ => {}
        }
        index += 1;
    }
    depth == 0
}

/// Whether `text` holds `=(`, which zsh runs as a command and reads as a
/// file, in a place where zsh would take it so: outside quotes, at the
/// very start, right after a `|`, or anywhere after an `&&` or `||` that
/// stood outside parentheses.
fn holds_zsh_process_form(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let mut single = false;
    let mut double = false;
    let mut depth = 0_usize;
    let mut after_a_joiner = false;
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if single {
            single = character != '\'';
        } else if character == '\\' {
            index += 1;
        } else if double {
            double = character != '"';
        } else {
            match character {
                '\'' => single = true,
                '"' => double = true,
                '=' if characters.get(index + 1) == Some(&'(')
                    && (index == 0 || characters[index - 1] == '|' || after_a_joiner) =>
                {
                    return true;
                }
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                '&' | '|' if depth == 0 && characters.get(index + 1) == Some(&character) => {
                    after_a_joiner = true;
                }
                _ => {}
            }
        }
        index += 1;
    }
    false
}

/// Whether `text` holds a `]]` that could close a test in double brackets.
/// The end of a bracket class (`[:alpha:]]`, `[=a=]]`, `[.a.]]`, `[]]`,
/// `[!]]`, `[^]]`) is no such end, unless a further `]` follows it; a `]]`
/// with a letter, a digit or `_` on both sides is none either.
fn may_close_the_test(text: &str) -> bool {
    let mut blanked: Vec<char> = text.chars().collect();
    let plain: String = text.to_string();
    for found in
        regex!(r"\[:[A-Za-z]+:\]\]|\[=[^\]]=\]\]|\[\.[^\]]\.\]\]|\[[!^]?\]\]").find_iter(&plain)
    {
        if plain[found.end()..].starts_with(']') {
            continue;
        }
        let from = plain[..found.start()].chars().count();
        let length = found.as_str().chars().count();
        for character in &mut blanked[from..from + length] {
            *character = ' ';
        }
    }
    let word = |character: Option<&char>| {
        character.is_some_and(|character| character.is_ascii_alphanumeric() || *character == '_')
    };
    (0..blanked.len().saturating_sub(1)).any(|at| {
        blanked[at] == ']'
            && blanked[at + 1] == ']'
            && !(word(at.checked_sub(1).and_then(|before| blanked.get(before)))
                && word(blanked.get(at + 2)))
    })
}

#[cfg(test)]
mod tests {
    use super::super::record::NESTED_OUTPUT;
    use super::super::walk::testing::{argv, commands, walked, walked_with};
    use super::*;

    #[test]
    fn a_test_becomes_one_record_that_starts_with_double_brackets() {
        assert_eq!(argv("[[ -f a.txt ]]"), vec![vec!["[[", "-f", "a.txt"]]);
        assert_eq!(argv("[ -f a.txt ]"), vec![vec!["[[", "-f", "a.txt"]]);
        assert_eq!(
            argv("[[ -f a.txt && ! -d sub ]]"),
            vec![vec!["[[", "-f", "a.txt", "&&", "!", "-d", "sub"]]
        );
        assert_eq!(
            argv("[[ ( a = \"b c\" ) || 1 -lt 2 ]]"),
            vec![vec!["[[", "(", "a", "=", "b c", ")", "||", "1", "-lt", "2"]]
        );
        let found = commands("[[ -f a.txt ]]");
        assert_eq!(found[0].text, "[[ -f a.txt ]]");
        assert_eq!(found[0].word_patterns, None);
    }

    #[test]
    fn an_operand_is_resolved_like_the_word_of_a_command() {
        assert_eq!(walked("[[ -n $QZX ]]"), Err(Refused));
        assert_eq!(walked("[[ -n ${QZX} ]]"), Err(Refused));
        assert_eq!(
            argv("[[ -n \"ab$(pwd)\" ]]"),
            vec![
                vec!["pwd".to_string()],
                vec![
                    "[[".to_string(),
                    "-n".to_string(),
                    format!("ab{NESTED_OUTPUT}")
                ],
            ]
        );
        let known = walked_with("[[ -n $x ]]", &[("x", "a")]).expect("the walk follows the line");
        assert_eq!(known.commands[0].argv, vec!["[[", "-n", "a"]);
    }

    #[test]
    fn a_variable_with_a_subscript_or_a_modifier_after_it_is_refused() {
        let known = [("x", "a")];
        assert!(walked_with("[[ $x == a ]]", &known).is_ok());
        assert_eq!(walked_with("[[ $x[1] == a ]]", &known), Err(Refused));
    }

    #[test]
    fn a_negation_glued_to_what_it_negates_is_refused_in_double_brackets() {
        assert!(walked("[[ ! -f nope.txt ]]").is_ok());
        assert_eq!(walked("[[ !(a) ]]"), Err(Refused));
    }

    #[test]
    fn an_operand_that_could_close_the_test_is_refused() {
        assert!(walked("[[ -n \"a]]b\" ]]").is_ok());
        assert_eq!(walked("[[ -n \"]]\" ]]"), Err(Refused));
        assert_eq!(walked("[[ -n \"a ]] b\" ]]"), Err(Refused));
        // In single brackets only a `]]` with a joiner after it.
        assert!(walked("[ -n \"]]\" ]").is_ok());
        assert_eq!(walked("[ -n \"]] ; id\" ]"), Err(Refused));
    }

    #[test]
    fn what_the_shell_reads_as_its_own_between_single_brackets_is_refused() {
        assert!(walked("[[ a > b ]]").is_ok());
        assert!(walked("[[ a || b ]]").is_ok());
        assert!(walked("[[ ( a ) && b ]]").is_ok());
        // The shell writes the file `b`, and runs `b`.
        assert_eq!(walked("[ a > b ]"), Err(Refused));
        assert_eq!(walked("[ a < b ]"), Err(Refused));
        assert_eq!(walked("[ a || b ]"), Err(Refused));
        assert_eq!(walked("[ a && b ]"), Err(Refused));
        assert_eq!(walked("[ ( a ) ]"), Err(Refused));
        assert_eq!(walked("[ a | b ]"), Err(Refused));
        assert_eq!(walked("[ a 2> b ]"), Err(Refused));
        assert!(walked("[ a = b -o ! -f c ]").is_ok());
        // The right side of a comparison is a word like any other there.
        assert!(walked("[ a == b* ]").is_ok());
        assert!(walked("[[ a =~ b|c ]]").is_ok());
        assert_eq!(walked("[ a =~ b|c ]"), Err(Refused));
        assert_eq!(walked("[ a =~ b;c ]"), Err(Refused));
        assert_eq!(walked("[ a =~ b>c ]"), Err(Refused));
        assert_eq!(walked("[ a =~ (b) ]"), Err(Refused));
    }

    #[test]
    fn a_pattern_or_a_regular_expression_is_taken_as_written() {
        assert_eq!(argv("[[ a == b* ]]"), vec![vec!["[[", "a", "==", "b*"]]);
        assert_eq!(
            argv("[[ a =~ ^(b|c)$ ]]"),
            vec![vec!["[[", "a", "=~", "^(b|c)$"]]
        );
    }

    #[test]
    fn a_pattern_a_shell_would_expand_or_run_does_not_pass() {
        assert!(pattern_passes("b*", false));
        assert!(pattern_passes("[[:alpha:]]x", false));
        assert!(!pattern_passes("$x", false));
        assert!(!pattern_passes("a$(id)", false));
        assert!(!pattern_passes("a${x}", false));
        assert!(!pattern_passes("a`id`", false));
        assert!(!pattern_passes("<(id)", false));
        assert!(!pattern_passes("=(id)", false));
        assert!(!pattern_passes("a&b", false));
        assert!(pattern_passes("a\\&b", false));
        assert!(!pattern_passes("a]]b c]] d", false));
        assert!(pattern_passes("a$", true));
    }

    #[test]
    fn a_regular_expression_must_keep_to_itself() {
        assert!(pattern_passes("^(b|c)$", true));
        assert!(pattern_passes("a\\|\\|b", true));
        assert!(pattern_passes("'a||b'", true));
        assert!(!pattern_passes("a||b", true));
        assert!(pattern_passes("(a||b)", true));
        assert!(!pattern_passes("a&b", true));
        assert!(!pattern_passes("(a", true));
        assert!(!pattern_passes("a)", true));
        assert!(!pattern_passes("a|=(id)", true));
    }

    #[test]
    fn the_process_form_of_zsh_is_found_where_zsh_would_take_it() {
        assert!(holds_zsh_process_form("=(id)"));
        assert!(holds_zsh_process_form("a|=(id)"));
        assert!(holds_zsh_process_form("a && b =(id)"));
        assert!(!holds_zsh_process_form("a=(id)"));
        assert!(!holds_zsh_process_form("(a && b) =(id)"));
        assert!(!holds_zsh_process_form("'=(id)'"));
        assert!(!holds_zsh_process_form("\\=(id)"));
    }

    #[test]
    fn the_end_of_a_bracket_class_does_not_close_a_test() {
        assert!(may_close_the_test("]]"));
        assert!(may_close_the_test("a ]] b"));
        assert!(may_close_the_test("a]] b"));
        assert!(!may_close_the_test("a]]b"));
        assert!(!may_close_the_test("[[:alpha:]]"));
        assert!(!may_close_the_test("[=a=]]"));
        assert!(!may_close_the_test("[.a.]]"));
        assert!(!may_close_the_test("[]]x"));
        assert!(!may_close_the_test("[!]]x[^]]"));
        assert!(may_close_the_test("[[:alpha:]]]"));
        assert!(!may_close_the_test("a]b"));
    }

    #[test]
    fn text_the_grammar_passed_over_inside_a_test_is_refused() {
        assert!(walked("[[ -f a\n&& -d b ]]").is_ok());
        assert!(walked("[[ -f a # is it there\n]]").is_ok());
        let covers = |line: &str, from_tree_of: &str| {
            let parsed = super::super::tree::parse(from_tree_of).expect("the line parses");
            let test = children(parsed.root_node())[0];
            let double = from_tree_of.starts_with("[[");
            Walk::new(line, super::super::walk::testing::HOME).covers(test, double)
        };
        assert!(covers("[[ -f a ]]", "[[ -f a ]]"));
        assert!(covers("[[ -f\na ]]", "[[ -f a ]]"));
        assert!(!covers("[[ -f;a ]]", "[[ -f a ]]"));
        assert!(!covers("[[ -f a;]]", "[[ -f a ]]"));
        assert!(covers("[ -f a ]", "[ -f a ]"));
        assert!(!covers("[ -f\na ]", "[ -f a ]"));
    }
}
