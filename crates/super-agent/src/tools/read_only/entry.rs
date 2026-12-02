//! The checks around the walk: what is looked for over the whole tree
//! before any command is collected, and what the collected commands are
//! held to afterwards.

use tree_sitter::Node;

use super::record::{Analysis, Refused};
use super::redirect;
use super::shapes;
use super::statements;
use super::tree::{self, children};
use super::view;
use super::{MAX_LENGTH, length};

/// The keywords zsh reads together with a `(` that follows them directly,
/// as the start of a pattern.
const KEYWORDS_BEFORE_A_GROUP: [&str; 6] = ["if", "elif", "else", "while", "until", "case"];

/// The checks over the whole tree before the walk, in their order.
pub(crate) fn before_the_walk(root: Node<'_>, source: &str) -> Result<(), Refused> {
    backticks(root, source)?;
    comments_and_keywords(root, source)?;
    shapes::declarations(root, source)?;
    top_is_covered(root, source)?;
    redirect::shapes(root, source)?;
    errors(root, source)?;
    statements::glued(root, source)
}

/// The checks on what a walk collected.
pub(crate) fn after_the_walk(
    root: Node<'_>,
    source: &str,
    analysis: &Analysis,
) -> Result<(), Refused> {
    lengths(analysis)?;
    view::nested_commands(root, source)
}

/// Nested commands between backticks: one with nothing in it joins the
/// words around it, and before the shell reads one it takes a backslash out
/// in front of `$`, a backtick and a backslash. The tree shows the text as
/// written, so what it gives as a word the shell may run.
fn backticks(node: Node<'_>, source: &str) -> Result<(), Refused> {
    let parts = children(node);
    if node.kind() == "command_substitution"
        && parts.first().is_some_and(|open| open.kind() == "`")
        && (parts.iter().all(|part| part.kind() == "`") || tree::text(node, source).contains('\\'))
    {
        return Err(Refused);
    }
    parts
        .into_iter()
        .try_for_each(|part| backticks(part, source))
}

/// A comment that begins where the shell begins no word, and a keyword
/// glued to a parenthesis.
///
/// To the shell a `#` starts a comment only at the start of a word. The
/// grammar also reads one directly behind a closing bracket, so that in
/// `[ a = a ]# ; rm x` it takes for a comment what the shell runs. Behind
/// a parenthesis, and for a keyword in front of one, bash reads one way and
/// zsh another, as a group of patterns.
fn comments_and_keywords(node: Node<'_>, source: &str) -> Result<(), Refused> {
    let parts = children(node);
    let before = |at: usize| at.checked_sub(1).and_then(|at| source.as_bytes().get(at));
    let refused = match node.kind() {
        "comment" => !matches!(
            before(node.start_byte()),
            None | Some(b' ' | b'\t' | b'\n' | b';' | b'&' | b'|')
        ),
        "case_item" => {
            !parts.iter().any(|part| part.kind() == ")")
                && tree::any_node(node, &|below| below.kind() == "comment")
        }
        "function_definition" => function_takes_a_group(&parts, source),
        kind if KEYWORDS_BEFORE_A_GROUP.contains(&kind) && parts.is_empty() => {
            source.as_bytes().get(node.end_byte()) == Some(&b'(')
        }
        _ => false,
    };
    if refused {
        return Err(Refused);
    }
    parts
        .into_iter()
        .try_for_each(|part| comments_and_keywords(part, source))
}

/// Whether a function written with the keyword `function` and without `()`
/// has a group in parentheses as its body on the line of its name.
fn function_takes_a_group(parts: &[Node<'_>], source: &str) -> bool {
    if !parts.iter().any(|part| part.kind() == "function")
        || parts.iter().any(|part| part.kind() == "(")
    {
        return false;
    }
    let Some(at) = parts.iter().position(|part| {
        part.kind() == "subshell"
            || (part.kind() == "redirected_statement"
                && children(*part)
                    .first()
                    .is_some_and(|body| body.kind() == "subshell"))
    }) else {
        return false;
    };
    let Some(name) = at.checked_sub(1).map(|before| parts[before]) else {
        return false;
    };
    source
        .get(name.end_byte()..parts[at].start_byte())
        .is_some_and(|between| {
            between
                .replace("\\\n", "")
                .chars()
                .all(|c| c == ' ' || c == '\t')
        })
}

/// Nothing is left out at the top: every byte of the line belongs to a
/// statement, or is one of the signs that stand between two statements.
fn top_is_covered(root: Node<'_>, source: &str) -> Result<(), Refused> {
    let between = |from: usize, to: usize| {
        source.get(from..to).is_some_and(|gap| {
            gap.replace("\\\r\n", "")
                .replace("\\\n", "")
                .chars()
                .all(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | ';' | '&'))
        })
    };
    let mut end = 0;
    for part in children(root) {
        if !between(end, part.start_byte()) {
            return Err(Refused);
        }
        end = end.max(part.end_byte());
    }
    if !between(end, source.len()) {
        return Err(Refused);
    }
    Ok(())
}

/// The errors a tree shows: the grammar marks the tree, it made up a node
/// that is not written in the line, or it read a bracket glued to the next
/// word as the start of a test. To the shell `[x` and `[[x` are the names
/// of other commands, and what the grammar takes for the inside of a test
/// is a line of its own: `[[x =~ |id ]]` runs `id`.
fn errors(root: Node<'_>, source: &str) -> Result<(), Refused> {
    if root.has_error() {
        return Err(Refused);
    }
    let made_up = |node: Node<'_>| {
        node.child_count() == 0
            && node.byte_range().is_empty()
            && !node.kind().starts_with("heredoc_")
    };
    let no_test = |node: Node<'_>| {
        let text = tree::text(node, source);
        node.kind() == "test_command"
            && match node.child(0).map(|open| open.kind()) {
                Some("[") => !regex!(r"^\[[ \t]").is_match(text),
                Some("[[") => !regex!(r"^\[\[[ \t\n]").is_match(text),
                _ => false,
            }
    };
    if tree::any_node(root, &|node| made_up(node) || no_test(node)) {
        return Err(Refused);
    }
    Ok(())
}

/// No word, no value of a setting and no target of a redirect is longer
/// than a line may be. A value the line assigns can be put into a word
/// more than once.
fn lengths(analysis: &Analysis) -> Result<(), Refused> {
    let fits = |text: &String| length(text) <= MAX_LENGTH;
    let all_fit = analysis.commands.iter().all(|command| {
        command.argv.iter().all(fits)
            && command.settings.iter().all(|setting| fits(&setting.value))
            && command
                .redirects
                .iter()
                .all(|redirect| fits(&redirect.target))
    });
    if all_fit { Ok(()) } else { Err(Refused) }
}

#[cfg(test)]
mod tests {
    use super::super::record::Command;
    use super::*;

    fn checked(
        line: &str,
        check: impl Fn(Node<'_>, &str) -> Result<(), Refused>,
    ) -> Result<(), Refused> {
        let tree = tree::parse(line).expect("the line parses");
        check(tree.root_node(), line)
    }

    #[test]
    fn a_backslash_or_nothing_between_backticks_is_refused() {
        assert_eq!(checked("echo \"ab`echo hi`\"", backticks), Ok(()));
        assert_eq!(checked("echo \"ab$(echo a\\\\b)\"", backticks), Ok(()));
        // The shell runs `rm a.txt` in both: it reads the inner backticks
        // and the `$(` without their backslashes.
        assert_eq!(
            checked("echo \"ab`echo \\`rm a.txt\\``\"", backticks),
            Err(Refused)
        );
        assert_eq!(
            checked("echo \"ab`echo \"\\$(rm a.txt)\"`\"", backticks),
            Err(Refused)
        );
        assert_eq!(checked("echo \"ab`echo a\\\\b`\"", backticks), Err(Refused));
    }

    #[test]
    fn a_comment_that_begins_no_word_is_refused() {
        for line in [
            "ls # all (of it)",
            "# first\nls\n\t# last",
            "ls;# all",
            "ls &&# all\nid",
            "ls |# all\nwc",
            "echo \"ab$(ls) #x\" 'a#b' c#d",
        ] {
            assert_eq!(checked(line, comments_and_keywords), Ok(()), "{line}");
        }
        // The shell reads `]#` as a word and runs what follows the `;`.
        for line in [
            "[ a = a ]# ; rm a.txt",
            "[[ a = a ]]# ; rm a.txt",
            "(ls)#x",
            "(#x\nls)",
        ] {
            assert_eq!(checked(line, comments_and_keywords), Err(Refused), "{line}");
        }
    }

    #[test]
    fn a_keyword_glued_to_a_group_is_refused() {
        assert_eq!(
            checked("if (true); then ls; fi", comments_and_keywords),
            Ok(())
        );
        assert_eq!(
            checked("if(true); then ls; fi", comments_and_keywords),
            Err(Refused)
        );
        assert_eq!(
            checked("if true; then ls; else(id); fi", comments_and_keywords),
            Err(Refused)
        );
        assert_eq!(
            checked("while(true); do ls; done", comments_and_keywords),
            Err(Refused)
        );
    }

    #[test]
    fn a_function_with_a_group_on_the_line_of_its_name_is_refused() {
        assert_eq!(checked("f() (ls)", comments_and_keywords), Ok(()));
        assert_eq!(checked("function f { ls; }", comments_and_keywords), Ok(()));
        assert_eq!(
            checked("function f (ls)", comments_and_keywords),
            Err(Refused)
        );
        assert_eq!(
            checked("function f (ls) 2>&1", comments_and_keywords),
            Err(Refused)
        );
    }

    #[test]
    fn a_comment_in_a_case_is_refused_only_where_a_pattern_lost_its_parenthesis() {
        // The grammar gives every pattern its `)`, so a comment in a
        // `case` passes this check. The walk refuses a `case` anyway.
        for line in [
            "case a in a) ls # all\n;; esac",
            "case a in (a) ls # all\n;; esac",
        ] {
            assert_eq!(checked(line, comments_and_keywords), Ok(()), "{line}");
        }
    }

    #[test]
    fn text_between_the_statements_of_the_line_is_refused() {
        assert_eq!(checked("ls; id &\n\n  wc \\\n -l", top_is_covered), Ok(()));
        assert_eq!(checked("# only a comment", top_is_covered), Ok(()));
        // The tree of two statements, over a text that has something
        // between them the tree does not show.
        let two = tree::parse("ls\nid").expect("the line parses");
        assert_eq!(top_is_covered(two.root_node(), "ls\nid"), Ok(()));
        assert_eq!(top_is_covered(two.root_node(), "ls)id"), Err(Refused));
        let one = tree::parse("ls").expect("the line parses");
        assert_eq!(top_is_covered(one.root_node(), "ls x"), Err(Refused));
    }

    #[test]
    fn a_tree_with_an_error_is_refused() {
        assert_eq!(checked("ls 'a b'", errors), Ok(()));
        assert_eq!(checked("ls 'a", errors), Err(Refused));
        assert_eq!(checked("ls &&", errors), Err(Refused));
        assert_eq!(checked("cat <<EOF\nEOF", errors), Ok(()));
    }

    #[test]
    fn a_bracket_glued_to_its_first_word_is_no_test() {
        assert_eq!(checked("[ -f a.txt ]", errors), Ok(()));
        assert_eq!(checked("[\t-f a.txt ]", errors), Ok(()));
        assert_eq!(checked("[[ -f a.txt ]]", errors), Ok(()));
        assert_eq!(checked("[[\n-f a.txt ]]", errors), Ok(()));
        // The shell looks for a command named `[x`.
        assert_eq!(checked("[x -f a.txt ]", errors), Err(Refused));
        assert_eq!(checked("ls && [-f a.txt ]", errors), Err(Refused));
        // And for one named `[[x`, whose line ends at the `|`: it runs
        // `id`.
        assert_eq!(checked("[[x =~ |id ]]", errors), Err(Refused));
        assert_eq!(checked("[[-f a.txt ]]", errors), Err(Refused));
    }

    #[test]
    fn a_word_a_value_or_a_target_longer_than_a_line_may_be_is_refused() {
        use super::super::record::{Redirect, Setting};
        let fits = "a".repeat(MAX_LENGTH);
        let long = "a".repeat(MAX_LENGTH + 1);
        let with = |word: &str, value: &str, target: &str| Analysis {
            commands: vec![Command {
                argv: vec!["echo".to_string(), word.to_string()],
                settings: vec![Setting {
                    name: "TZ".to_string(),
                    value: value.to_string(),
                    append: false,
                }],
                redirects: vec![Redirect {
                    op: "<".to_string(),
                    target: target.to_string(),
                    descriptor: None,
                    target_as_written: true,
                }],
                ..Command::default()
            }],
            ..Analysis::default()
        };
        assert_eq!(lengths(&with(&fits, &fits, &fits)), Ok(()));
        assert_eq!(lengths(&with(&long, "", "")), Err(Refused));
        assert_eq!(lengths(&with("", &long, "")), Err(Refused));
        assert_eq!(lengths(&with("", "", &long)), Err(Refused));
    }
}
