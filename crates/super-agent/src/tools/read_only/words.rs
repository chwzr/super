//! The words of a command's text, read again from the text alone. Several
//! checks of the decision compare them with the words the walk resolved.

use tree_sitter::Node;

use super::tree::{self, children};
use super::{MAX_LENGTH, length};

/// The words of the first command in `text`, in order.
///
/// Settings in front of the command are skipped. A plain word comes without
/// its backslashes, a quoted text without its outer quotes; text in double
/// quotes is taken as written, also when it holds a nested command. The
/// words end at the first word outside quotes that is, or is glued to, a
/// nested command or a command used as a file. A bare `$name`, a bare
/// `${…}` and every redirect are left out.
///
/// Nothing comes back for a text that is too long, that does not parse, or
/// whose first statement is not a command, such as `[ -f x ]`.
pub(crate) fn of_text(text: &str) -> Option<Vec<String>> {
    if length(text) > MAX_LENGTH {
        return None;
    }
    let parsed = tree::parse(text)?;
    let command = first_command(parsed.root_node())?;
    let mut words = Vec::new();
    for child in children(command) {
        match child.kind() {
            "variable_assignment"
            | "file_redirect"
            | "herestring_redirect"
            | "heredoc_redirect"
            | "simple_expansion"
            | "expansion"
            | "comment" => {}
            "command_name" => match children(child).first() {
                Some(&inner) => match word(inner, text) {
                    Some(word) => words.push(word),
                    None => break,
                },
                None => words.push(tree::text(child, text).to_string()),
            },
            _ => match word(child, text) {
                Some(word) => words.push(word),
                None => break,
            },
        }
    }
    Some(words)
}

/// The first command of a tree: the first statement, looked for through
/// the lists, pipelines and statements with redirects in front of it.
fn first_command(node: Node<'_>) -> Option<Node<'_>> {
    let first = children(node)
        .into_iter()
        .find(|child| child.kind() != "comment")?;
    match first.kind() {
        "command" => Some(first),
        "list" | "pipeline" | "redirected_statement" => first_command(first),
        _ => None,
    }
}

/// One word as the text gives it, or nothing where the words end.
fn word(node: Node<'_>, source: &str) -> Option<String> {
    let text = tree::text(node, source);
    match node.kind() {
        "command_substitution" | "process_substitution" => None,
        "word" => Some(tree::without_backslashes(text)),
        "raw_string" | "string" => Some(unquoted(text).to_string()),
        "concatenation" => {
            let mut joined = String::new();
            for part in children(node) {
                joined.push_str(&word(part, source)?);
            }
            Some(joined)
        }
        _ => Some(text.to_string()),
    }
}

/// A quoted text without its first and last character.
fn unquoted(text: &str) -> &str {
    let mut characters = text.chars();
    characters.next();
    characters.next_back();
    characters.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Option<Vec<String>> {
        of_text(text)
    }

    fn list(words: &[&str]) -> Option<Vec<String>> {
        Some(words.iter().map(|word| word.to_string()).collect())
    }

    #[test]
    fn plain_and_quoted_words_come_without_backslashes_and_quotes() {
        assert_eq!(
            words(r#"grep -n 'fn main' "a b".txt x\ y"#),
            list(&["grep", "-n", "fn main", "a b.txt", "x y"])
        );
    }

    #[test]
    fn settings_and_redirects_are_left_out() {
        assert_eq!(
            words("LC_ALL=C sort a.txt 2>/dev/null"),
            list(&["sort", "a.txt"])
        );
    }

    #[test]
    fn a_bare_variable_is_left_out() {
        assert_eq!(words("echo $HOME ${USER} x"), list(&["echo", "x"]));
    }

    #[test]
    fn the_words_end_at_a_nested_command_outside_quotes() {
        assert_eq!(words("cat $(echo a.txt) b.txt"), list(&["cat"]));
        assert_eq!(words("cat a$(echo b) c"), list(&["cat"]));
        assert_eq!(
            words(r#"echo "xy$(echo b)" c"#),
            list(&["echo", "xy$(echo b)", "c"])
        );
    }

    #[test]
    fn a_text_that_does_not_start_with_a_command_has_no_words() {
        assert_eq!(words("[ -f x ]"), None);
        assert_eq!(words("for f in a; do ls; done"), None);
        assert_eq!(words(""), None);
    }

    #[test]
    fn a_text_that_is_too_long_has_no_words() {
        let long = format!("echo {}", "a".repeat(MAX_LENGTH));
        assert_eq!(words(&long), None);
    }
}
