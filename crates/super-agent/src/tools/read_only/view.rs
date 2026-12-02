//! The text around nested commands, checked after the walk: a line passes
//! only where the grammar and the shell agree on where a nested command
//! begins and ends.
//!
//! The check works on a *view* of a piece of the line: its text with
//! everything that cannot hold the end of a nested command replaced by a
//! short stand-in. What is left are the signs that decide where the shell
//! ends it: parentheses, a `#`, the words `case` and `esac`, the start of a
//! here-document, a lone `$`.

use tree_sitter::Node;

use super::record::Refused;
use super::tree::{self, children};

/// Stands in a view for the inside of a nested command the grammar read.
/// No line holds this character: a control character is refused before.
const NESTED: char = '\u{3}';

/// Stands in a view, after `<<`, for a here-document whose end is certain.
const CLEAN_HERE_DOCUMENT: char = '\u{4}';

/// The characters a word ends at.
const ENDS_A_WORD: [char; 10] = [' ', '\t', '\n', ';', '&', '|', '(', ')', '<', '>'];

/// The checks on the text around the nested commands of a line. A line
/// without a `(` has none.
pub(crate) fn nested_commands(root: Node<'_>, source: &str) -> Result<(), Refused> {
    if !source.contains('(') {
        return Ok(());
    }
    // Text that looks like the start of a nested command and that the
    // grammar did not read as one, with something after it that could hide
    // where it ends.
    let whole = of(root, source, false);
    if let Some(after) = unread_start(&whole)
        && holds_doubtful_sign(after)
    {
        return Err(Refused);
    }
    each(root, source, false)
}

/// Every nested command, every command used as a file and every arithmetic
/// of the tree at and below `node`: its view must end where it should and
/// hold nothing doubtful.
fn each(node: Node<'_>, source: &str, in_arithmetic: bool) -> Result<(), Refused> {
    let parts = children(node);
    let first = parts.first().map(|part| part.kind());
    match node.kind() {
        "process_substitution" | "command_substitution" if first != Some("`") => {
            // Inside quoted text the grammar lets a nested command begin
            // at the blanks in front of it.
            let view = of(node, source, true);
            let view = view.trim_start();
            if in_arithmetic || !closes_at_its_end(view) {
                return Err(Refused);
            }
            let inside = view
                .char_indices()
                .nth(2)
                .and_then(|(from, _)| view.get(from..view.len() - 1))
                .unwrap_or_default();
            if holds_doubtful_sign(inside) {
                return Err(Refused);
            }
        }
        _ => {}
    }
    if first == Some("$((") && !closes_at_its_end(&of(node, source, true)) {
        return Err(Refused);
    }
    let in_arithmetic = in_arithmetic
        || matches!(
            node.kind(),
            "arithmetic_expansion" | "c_style_for_statement"
        )
        || first == Some("((")
        || (node.kind() == "string" && holds_old_arithmetic(&parts, source));
    for part in parts {
        each(part, source, in_arithmetic)?;
    }
    Ok(())
}

/// Whether text in double quotes holds a `$` in front of a `[`, the old
/// form of arithmetic.
fn holds_old_arithmetic(parts: &[Node<'_>], source: &str) -> bool {
    parts
        .windows(2)
        .any(|pair| pair[0].kind() == "$" && tree::text(pair[1], source).starts_with('['))
}

/// The view of `node`: its text, with the nodes below it that have a
/// stand-in replaced by it. Inside a nested command (`nested`) the text of
/// a here-document is kept, and a here-document whose end is certain
/// becomes `<<` and a mark of its own.
fn of(node: Node<'_>, source: &str, nested: bool) -> String {
    let mut view = String::new();
    put_children(node, source, nested, &mut view);
    let mut plain = String::with_capacity(view.len());
    let mut characters = view.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            plain.push(character);
            continue;
        }
        match characters.next() {
            // A line that goes on.
            Some('\n') => {}
            Some(blank @ (' ' | '\t')) => plain.push(blank),
            // Whatever is escaped decides nothing.
            Some(_) => plain.push('_'),
            None => plain.push('\\'),
        }
    }
    plain
}

/// Puts the view of what stands below `node` into `view`: the text between
/// its children as written, and each child as its stand-in or, where it
/// has none, as the view of its own children.
fn put_children(node: Node<'_>, source: &str, nested: bool, view: &mut String) {
    let parts = children(node);
    if parts.is_empty() {
        view.push_str(tree::text(node, source));
        return;
    }
    let mut end = node.start_byte();
    for part in parts {
        view.push_str(source.get(end..part.start_byte()).unwrap_or_default());
        end = end.max(part.end_byte());
        // Inside quoted text the grammar lets a `$name` and a nested
        // command begin at the blanks in front of them.
        let written = tree::text(part, source);
        let text = written.trim_start();
        let blanks = &written[..written.len() - text.len()];
        match part.kind() {
            "raw_string" => view.push_str("''"),
            "string" => view.push_str("\"\""),
            "ansi_c_string" => view.push_str("$''"),
            "simple_expansion" => {
                view.push_str(blanks);
                view.push_str("$x");
            }
            "comment" => view.push_str(" #"),
            "heredoc_body" if !nested => view.push('\n'),
            "heredoc_redirect" if nested && ends_for_certain(part, source) => {
                view.push_str("<<");
                view.push(CLEAN_HERE_DOCUMENT);
            }
            "command_substitution" if text.starts_with("$(") => {
                view.push_str(blanks);
                view.push_str("$(");
                view.push(NESTED);
                view.push(')');
            }
            "command_substitution" => {
                view.push_str(blanks);
                view.push_str("``");
            }
            "process_substitution" => {
                view.extend(text.chars().next());
                view.push('(');
                view.push(NESTED);
                view.push(')');
            }
            "arithmetic_expansion" if text.starts_with("$((") => {
                view.push_str(blanks);
                view.push_str("$((");
                view.push(NESTED);
                view.push_str("))");
            }
            _ => put_children(part, source, nested, view),
        }
    }
    view.push_str(source.get(end..node.end_byte()).unwrap_or_default());
}

/// Whether a here-document ends where the grammar says, whatever its text
/// holds: its start word is plain, its text starts on the next line, and
/// the first line that could end it is its last.
fn ends_for_certain(node: Node<'_>, source: &str) -> bool {
    let mut start = None;
    let mut end = None;
    let mut strips_tabs = false;
    for part in children(node) {
        match part.kind() {
            "heredoc_start" => start = Some(part),
            "heredoc_end" => end = Some(part),
            "<<-" => strips_tabs = true,
            "<<" | "heredoc_body" => {}
            // A descriptor, a redirect or a pipe on the line of the start
            // word.
            _ => return false,
        }
    }
    let (Some(start), Some(end)) = (start, end) else {
        return false;
    };
    let word = tree::text(start, source);
    let plain = regex!(r"^\w+$").is_match(word) && !matches!(word, "case" | "esac");
    let quoted =
        regex!(r"^'[^'\s()\\]*'$").is_match(word) || regex!(r#"^"[^"\s()\\$`]*"$"#).is_match(word);
    if !plain && !quoted {
        return false;
    }
    let Some(text) = source
        .get(start.end_byte()..end.end_byte())
        .and_then(|rest| rest.strip_prefix('\n'))
    else {
        return false;
    };
    let end_word = tree::text(end, source);
    let last_line_ends_it = |text: &str| {
        let lines: Vec<&str> = text.split('\n').collect();
        lines
            .iter()
            .position(|line| {
                let line = if strips_tabs {
                    line.trim_start_matches('\t')
                } else {
                    line
                };
                line.strip_prefix(end_word)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(')'))
            })
            .is_some_and(|first| first == lines.len() - 1)
    };
    !end_word.is_empty() && last_line_ends_it(text) && last_line_ends_it(&text.replace("\\\n", ""))
}

/// The view after the first `$(`, `<(` or `>(` that the grammar did not
/// read as a nested command, a command used as a file or arithmetic.
fn unread_start(view: &str) -> Option<&str> {
    let mut rest = view;
    while let Some(at) = rest.find('(') {
        let before = &rest[..at];
        let after = &rest[at + 1..];
        rest = after;
        if !before.ends_with(['$', '<', '>']) {
            continue;
        }
        let read = after.starts_with(NESTED)
            || after
                .strip_prefix('(')
                .is_some_and(|inner| inner.starts_with(NESTED));
        if !read {
            return Some(after);
        }
    }
    None
}

/// Whether `view` holds a sign that could move the end of a nested
/// command: the start of a comment, the words `case` and `esac`, the start
/// of a here-document whose end is not certain, or a lone `$`.
fn holds_doubtful_sign(view: &str) -> bool {
    let characters: Vec<char> = view.chars().collect();
    let starts_a_word = |at: usize| at == 0 || ENDS_A_WORD.contains(&characters[at - 1]);
    let ends_a_word = |at: usize| {
        characters
            .get(at)
            .is_none_or(|next| ENDS_A_WORD.contains(next))
    };
    let word_at = |at: usize, word: &str| {
        characters[at..]
            .iter()
            .take(word.len())
            .copied()
            .eq(word.chars())
    };
    let mut at = 0;
    while at < characters.len() {
        match characters[at] {
            '#' if starts_a_word(at) => return true,
            'c' | 'e'
                if starts_a_word(at)
                    && (word_at(at, "case") || word_at(at, "esac"))
                    && ends_a_word(at + 4) =>
            {
                return true;
            }
            '<' => {
                let run = characters[at..]
                    .iter()
                    .take_while(|next| **next == '<')
                    .count();
                let certain = characters.get(at + run) == Some(&CLEAN_HERE_DOCUMENT);
                if (run == 2 && !certain) || run >= 4 || (run == 3 && certain) {
                    return true;
                }
                at += run;
                continue;
            }
            '$' if characters.get(at + 1).is_none_or(|next| {
                matches!(next, ' ' | '\t' | '\n' | ';' | '&' | '|' | ')' | '<' | '>')
            }) =>
            {
                return true;
            }
            _ => {}
        }
        at += 1;
    }
    false
}

/// Whether the parenthesis that closes the first one of `view` is its last
/// character.
fn closes_at_its_end(view: &str) -> bool {
    let mut depth = 0_usize;
    let mut characters = view.chars();
    while let Some(character) = characters.next() {
        match character {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
                if depth == 0 {
                    return characters.next().is_none();
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view_of(line: &str) -> String {
        let tree = tree::parse(line).expect("the line parses");
        of(tree.root_node(), line, false)
    }

    /// The view of the first nested command of `line`.
    fn nested_view_of(line: &str) -> String {
        fn first<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
            if node.kind() == "command_substitution" {
                return Some(node);
            }
            children(node).into_iter().find_map(first)
        }
        let tree = tree::parse(line).expect("the line parses");
        let nested = first(tree.root_node()).expect("the line holds a nested command");
        of(nested, line, true)
    }

    fn checked(line: &str) -> Result<(), Refused> {
        let tree = tree::parse(line).expect("the line parses");
        nested_commands(tree.root_node(), line)
    }

    #[test]
    fn a_view_keeps_the_signs_and_replaces_what_cannot_hold_one() {
        assert_eq!(view_of("echo 'a(b' \"c)d\" e"), "echo '' \"\" e");
        assert_eq!(view_of("echo $QZX $'a' x"), "echo $x $'' x");
        assert_eq!(view_of("ls # (a\nid"), "ls  #\nid");
        assert_eq!(
            view_of("echo $(ls) `id` $((1+2))"),
            "echo $(\u{3}) `` $((\u{3}))"
        );
        assert_eq!(view_of("cat <(ls) >(wc)"), "cat <(\u{3}) >(\u{3})");
        assert_eq!(
            view_of("cat <<'EOF'\na ( b\nEOF\nid"),
            "cat <<'EOF'\n\nEOF\nid"
        );
    }

    #[test]
    fn a_backslash_in_a_view_takes_its_character_with_it() {
        assert_eq!(view_of("echo a\\(b \\# c"), "echo a_b _ c");
        assert_eq!(view_of("echo a \\\n b"), "echo a  b");
    }

    #[test]
    fn the_view_of_a_nested_command_keeps_its_own_parentheses() {
        assert_eq!(nested_view_of("echo \"ab$(ls 'x' | wc)\""), "$(ls '' | wc)");
        assert_eq!(
            nested_view_of("echo \"ab$(echo $(id))\""),
            "$(echo $(\u{3}))"
        );
        // A here-document whose end is certain is one sign; another keeps
        // its text.
        assert_eq!(
            nested_view_of("echo \"ab$(cat <<'EOF'\na ) b\nEOF\n)\""),
            "$(cat <<\u{4}\n)"
        );
        assert_eq!(
            nested_view_of("echo \"ab$(cat <<'E F'\nx\nE F\n)\""),
            "$(cat <<'E F'\nx\nE F\n)"
        );
    }

    #[test]
    fn a_here_document_ends_for_certain_only_at_its_last_line() {
        let certain = |line: &str| {
            fn first<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
                if node.kind() == "heredoc_redirect" {
                    return Some(node);
                }
                children(node).into_iter().find_map(first)
            }
            let tree = tree::parse(line).expect("the line parses");
            let document = first(tree.root_node()).expect("the line holds a here-document");
            ends_for_certain(document, line)
        };
        assert!(certain("cat <<EOF\nhello\nEOF"));
        assert!(certain("cat <<'EOF'\nhello\nEOF"));
        assert!(certain("cat <<\"EOF\"\nhello\nEOF"));
        assert!(certain("cat <<-EOF\n\thello\n\tEOF"));
        // A start word that is a keyword, or that holds what the shell
        // reads.
        assert!(!certain("cat <<esac\nhello\nesac"));
        assert!(!certain("cat <<\\EOF\nhello\nEOF"));
        assert!(!certain("cat <<\"E$F\"\nhello\nE$F"));
        // Something else on the line of the start word.
        assert!(!certain("cat <<EOF | wc\nhello\nEOF"));
        assert!(!certain("cat <<EOF \nhello\nEOF"));
    }

    #[test]
    fn a_line_that_ends_a_here_document_early_makes_its_end_uncertain() {
        let text_ends = |text: &str| {
            let line = format!("cat <<EOF\n{text}\nEOF");
            let tree = tree::parse(&line).expect("the line parses");
            let statement = children(tree.root_node())[0];
            children(statement)
                .into_iter()
                .find(|part| part.kind() == "heredoc_redirect")
                .is_some_and(|document| ends_for_certain(document, &line))
        };
        assert!(text_ends("hello"));
        assert!(text_ends("EOF x"));
        assert!(!text_ends("a\\\nEOF"));
    }

    #[test]
    fn doubtful_signs_are_found() {
        for view in [
            "#",
            "ls #",
            "ls;#x",
            "case",
            "ls; esac",
            "(case)",
            "cat <<EOF",
            "cat <<-EOF",
            "a $",
            "a $ b",
            "$)",
            "cat <<<<x",
            "cat <<<\u{4}",
        ] {
            assert!(holds_doubtful_sign(view), "{view}");
        }
        for view in [
            "ls a#b",
            "ls cases",
            "ls a.case",
            "bcase x",
            "cat <<\u{4}",
            "cat <<< x",
            "cat < a",
            "echo $x $(\u{3}) $''",
            "",
        ] {
            assert!(!holds_doubtful_sign(view), "{view}");
        }
    }

    #[test]
    fn the_parenthesis_that_closes_the_first_must_be_the_last_character() {
        assert!(closes_at_its_end("$(ls)"));
        assert!(closes_at_its_end("$(ls (a) b)"));
        assert!(closes_at_its_end("$((1+(2)))"));
        assert!(!closes_at_its_end("$(ls) )"));
        assert!(!closes_at_its_end("$(ls (a)"));
        assert!(!closes_at_its_end("ls"));
        assert!(!closes_at_its_end(")("));
    }

    #[test]
    fn text_that_looks_like_an_unread_start_is_found() {
        assert_eq!(unread_start("echo $(\u{3}) <(\u{3}) $((\u{3}))"), None);
        assert_eq!(unread_start("echo (a) b"), None);
        assert_eq!(unread_start("echo $(a) b"), Some("a) b"));
        assert_eq!(unread_start("echo $(\u{3}) >(x"), Some("x"));
    }

    #[test]
    fn a_nested_command_with_a_doubtful_sign_is_refused() {
        assert_eq!(checked("echo \"ab$(ls | wc -l)\""), Ok(()));
        assert_eq!(checked("echo \"ab$(echo 'a # b' \"case\")\""), Ok(()));
        assert_eq!(checked("echo \"ab$(cat <<'EOF'\nhello\nEOF\n)\""), Ok(()));
        // A comment, a keyword of `case`, a here-document that may end
        // elsewhere, a lone `$`.
        assert_eq!(checked("echo \"ab$(ls # all\n)\""), Err(Refused));
        assert_eq!(checked("echo \"ab$(echo case)\""), Err(Refused));
        assert_eq!(checked("echo \"ab$(cat <<'E F'\nx\nE F\n)\""), Err(Refused));
        assert_eq!(checked("echo \"ab$(echo $ )\""), Err(Refused));
        // A nested command the grammar lets begin at a blank.
        assert_eq!(checked("echo \"ab$((1+2)) $(ls)\""), Ok(()));
        assert_eq!(checked("echo \"ab$((1+2)) $(case)\""), Err(Refused));
        // The same in a command used as a file.
        assert_eq!(checked("cat <(ls)"), Ok(()));
        assert_eq!(checked("cat <(ls # all\n)"), Err(Refused));
        // Backticks have no parentheses to mistake.
        assert_eq!(checked("echo \"ab`echo case`\""), Ok(()));
    }

    #[test]
    fn a_nested_command_inside_arithmetic_is_refused() {
        assert_eq!(checked("echo $((1+2))"), Ok(()));
        assert_eq!(checked("echo $(( $(id -u) + 1 ))"), Err(Refused));
        assert_eq!(checked("echo \"$[ $(id -u) + 1 ]\""), Err(Refused));
    }

    #[test]
    fn a_line_without_a_parenthesis_is_not_looked_at() {
        assert_eq!(checked("ls # all"), Ok(()));
        assert_eq!(checked("cat <<EOF\ncase\nEOF"), Ok(()));
    }
}
