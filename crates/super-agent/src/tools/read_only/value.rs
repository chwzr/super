//! The value of an argument: the text a word stands for once its quotes are
//! resolved. The first walk knows plain words, numbers, text in single and
//! in double quotes, and such pieces joined without a blank. A word that
//! holds a variable, a nested command or anything else the shell expands is
//! refused.

use tree_sitter::Node;

use super::record::Refused;
use super::tree::{self, children};

/// The value of the word at `node`.
pub(crate) fn of(node: Node<'_>, source: &str) -> Result<String, Refused> {
    let text = tree::text(node, source);
    match node.kind() {
        "word" => plain_word(text),
        "number" if node.child_count() == 0 => Ok(text.to_string()),
        "raw_string" => Ok(raw_string(text)),
        "string" => double_quoted(node, source),
        "concatenation" => joined(node, source),
        _ => Err(Refused),
    }
}

/// A plain word: no brace expansion, nothing the parser may have missed,
/// and every backslash taken out with its character kept. A backslash in
/// front of a line break stays.
fn plain_word(text: &str) -> Result<String, Refused> {
    if holds_brace_expansion(text)
        || holds_escaped_brace(text)
        || holds_unescaped(text, &['`', '$'])
        || holds_unescaped_pair(text, &["<(", ">(", "=("])
        || holds_unescaped(text, &['\'', '"'])
    {
        return Err(Refused);
    }
    let mut value = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            value.push(character);
            continue;
        }
        match characters.next() {
            Some('\n') => value.push_str("\\\n"),
            Some(next) => value.push(next),
            None => value.push('\\'),
        }
    }
    Ok(value)
}

/// Text in single quotes without its two quotes.
pub(crate) fn raw_string(text: &str) -> String {
    let mut characters = text.chars();
    characters.next();
    characters.next_back();
    characters.as_str().to_string()
}

/// Text in double quotes. The first walk takes written text only; a
/// variable or a nested command in it is refused.
pub(crate) fn double_quoted(node: Node<'_>, source: &str) -> Result<String, Refused> {
    let mut value = String::new();
    let mut plain = false;
    let mut end: Option<usize> = None;
    for part in children(node) {
        if let Some(end) = end
            && end < part.start_byte()
        {
            let gap = source.get(end..part.start_byte()).unwrap_or_default();
            if gap.contains('`') {
                return Err(Refused);
            }
            value.push_str(gap);
            plain = true;
        }
        end = Some(part.end_byte());
        match part.kind() {
            "\"" => {}
            "string_content" => {
                value.push_str(&content(tree::text(part, source)));
                plain = true;
            }
            _ => return Err(Refused),
        }
    }
    let text = tree::text(node, source);
    if !plain && text.len() > 2 {
        let inner = raw_string(text);
        if inner.contains('`') || inner.contains("$(") {
            return Err(Refused);
        }
        return Ok(inner);
    }
    Ok(value)
}

/// Written text inside double quotes: a backslash in front of a line break
/// goes with the line break, and a backslash in front of `$`, a backtick,
/// `"` or a backslash goes alone.
fn content(text: &str) -> String {
    let mut value = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '\\' {
            value.push(character);
            continue;
        }
        match characters.peek() {
            Some('\n') => {
                characters.next();
            }
            Some(&next) if matches!(next, '$' | '`' | '"' | '\\') => {
                characters.next();
                value.push(next);
            }
            _ => value.push('\\'),
        }
    }
    value
}

/// Pieces joined without a blank between them.
fn joined(node: Node<'_>, source: &str) -> Result<String, Refused> {
    let text = tree::text(node, source);
    if holds_brace_expansion(text) || holds_escaped_brace(text) {
        return Err(Refused);
    }
    let parts = children(node);
    let mut end = node.start_byte();
    let mut value = String::new();
    let mut brace_word = false;
    for part in &parts {
        if part.start_byte() != end {
            return Err(Refused);
        }
        end = part.end_byte();
        value.push_str(&of(*part, source)?);
        brace_word |= part.kind() == "word" && tree::text(*part, source).contains('{');
    }
    if brace_word && (value.contains(',') || value.contains("..")) {
        return Err(Refused);
    }
    if value.contains("~[") || holds_equals_name(&value) {
        return Err(Refused);
    }
    Ok(value)
}

/// Whether a piece of `text` between blanks holds, between its first `{`
/// and its last `}`, a `,` or `..`: the shell would expand it into more
/// words.
pub(crate) fn holds_brace_expansion(text: &str) -> bool {
    text.split_whitespace().any(|piece| {
        let (Some(open), Some(close)) = (piece.find('{'), piece.rfind('}')) else {
            return false;
        };
        open < close && {
            let inner = &piece[open + 1..close];
            inner.contains(',') || inner.contains("..")
        }
    })
}

/// Whether `text` holds a `{` with `\}` after it and no `{` between, or a
/// `{` with `\{` after it and no `}` between.
pub(crate) fn holds_escaped_brace(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    characters.iter().enumerate().any(|(open, &character)| {
        character == '{' && {
            let rest = &characters[open + 1..];
            let before = |stop: char, escaped: char| {
                rest.iter()
                    .take_while(|&&next| next != stop)
                    .zip(rest.iter().skip(1))
                    .any(|(&slash, &next)| slash == '\\' && next == escaped)
            };
            before('{', '}') || before('}', '{')
        }
    })
}

/// Whether `text` holds one of `marks` that no backslash escapes: it
/// follows an even number of backslashes, none included.
pub(crate) fn holds_unescaped(text: &str, marks: &[char]) -> bool {
    let mut escaped = false;
    for character in text.chars() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if marks.contains(&character) {
            return true;
        }
    }
    false
}

/// The same for marks of two characters, such as `<(`.
fn holds_unescaped_pair(text: &str, marks: &[&str]) -> bool {
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if marks.iter().any(|mark| text[index..].starts_with(mark)) {
            return true;
        }
    }
    false
}

/// Whether `value` has an `=` in front of a letter or `_`, at its start or
/// after white space, `;`, `&` or `|`. zsh reads `=name` as the path of a
/// command.
fn holds_equals_name(value: &str) -> bool {
    let characters: Vec<char> = value.chars().collect();
    characters.iter().enumerate().any(|(index, &character)| {
        character == '='
            && (index == 0
                || characters[index - 1].is_whitespace()
                || matches!(characters[index - 1], ';' | '&' | '|'))
            && characters
                .get(index + 1)
                .is_some_and(|next| *next == '_' || next.is_ascii_alphabetic())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value of the first argument of `echo <word>`.
    fn value(word: &str) -> Result<String, Refused> {
        let source = format!("echo {word}");
        let tree = tree::parse(&source).expect("the line parses");
        let command = children(tree.root_node())[0];
        assert_eq!(command.kind(), "command");
        of(children(command)[1], &source)
    }

    #[test]
    fn a_plain_word_loses_its_backslashes() {
        assert_eq!(value(r"a\ b\\c"), Ok(r"a b\c".to_string()));
        assert_eq!(value("-la"), Ok("-la".to_string()));
        assert_eq!(value("42"), Ok("42".to_string()));
    }

    #[test]
    fn a_word_the_shell_expands_is_refused() {
        assert_eq!(value("a{b,c}"), Err(Refused));
        assert_eq!(value("{1..3}"), Err(Refused));
        assert_eq!(value("$HOME"), Err(Refused));
        assert_eq!(value("a`ls`"), Err(Refused));
        assert_eq!(value("<(ls)"), Err(Refused));
        assert_eq!(value("${HOME}"), Err(Refused));
        assert_eq!(value("$(pwd)"), Err(Refused));
    }

    #[test]
    fn braces_without_a_list_stay() {
        assert_eq!(value("{}"), Ok("{}".to_string()));
        assert_eq!(value("a{b}c"), Ok("a{b}c".to_string()));
    }

    #[test]
    fn single_quotes_keep_their_text() {
        assert_eq!(value(r#"'a $b "c" \d'"#), Ok(r#"a $b "c" \d"#.to_string()));
        assert_eq!(value("''"), Ok(String::new()));
    }

    #[test]
    fn double_quotes_keep_written_text() {
        assert_eq!(value(r#"" a  b ""#), Ok(" a  b ".to_string()));
        assert_eq!(value(r#""a\"b\\c\$d\e""#), Ok(r#"a"b\c$d\e"#.to_string()));
        assert_eq!(value(r#""""#), Ok(String::new()));
    }

    #[test]
    fn double_quotes_with_a_variable_or_a_nested_command_are_refused() {
        assert_eq!(value(r#""a$b""#), Err(Refused));
        assert_eq!(value(r#""xy$(echo b)""#), Err(Refused));
        assert_eq!(value(r#""${a}""#), Err(Refused));
    }

    #[test]
    fn joined_pieces_give_one_value() {
        assert_eq!(
            value(r#"--format="%H %s""#),
            Ok("--format=%H %s".to_string())
        );
        assert_eq!(value(r#"'a'"b"c"#), Ok("abc".to_string()));
    }

    #[test]
    fn joined_pieces_the_shell_reads_as_code_are_refused() {
        assert_eq!(value(r#"a{b,"c"}"#), Err(Refused));
        assert_eq!(value(r#"x"$a""#), Err(Refused));
    }

    #[test]
    fn an_escaped_brace_inside_braces_is_found() {
        assert!(holds_escaped_brace(r"{a\}"));
        assert!(holds_escaped_brace(r"{a\{"));
        assert!(!holds_escaped_brace(r"a\}"));
        assert!(!holds_escaped_brace("{a}"));
    }

    #[test]
    fn an_escaped_mark_does_not_count() {
        assert!(holds_unescaped("a$b", &['$']));
        assert!(!holds_unescaped(r"a\$b", &['$']));
        assert!(holds_unescaped(r"a\\$b", &['$']));
    }

    #[test]
    fn an_equals_sign_in_front_of_a_name_is_found_at_a_word_start() {
        assert!(holds_equals_name("=ls"));
        assert!(holds_equals_name("a; =ls"));
        assert!(!holds_equals_name("a=b"));
        assert!(!holds_equals_name("=1"));
    }
}
