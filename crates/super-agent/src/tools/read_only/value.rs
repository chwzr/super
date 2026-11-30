//! The value of an argument: the text a word stands for once its quotes
//! and expansions are resolved. A part that is only known when the line
//! runs is put in as a placeholder, and a word the walk cannot follow is
//! refused.

use tree_sitter::Node;

use super::length;
use super::record::{NESTED_OUTPUT, Refused, TRACKED_UNKNOWN, holds_placeholder};
use super::tree::children;
use super::variables::{Position, Variables};
use super::walk::Walk;

impl Walk<'_> {
    /// The value of the word at `node`.
    ///
    /// A plain word, a number, text in single or in double quotes, such
    /// pieces joined without a blank, arithmetic on numbers and a `$name`
    /// the walk knows give a value. Every other node is refused: `${…}`, a
    /// nested command as a whole word, a command used as a file, `$'…'`
    /// and the rest.
    pub(crate) fn value(
        &mut self,
        node: Node<'_>,
        variables: &Variables,
    ) -> Result<String, Refused> {
        let text = self.text(node);
        match node.kind() {
            "word" => plain_word(text),
            "number" if node.child_count() == 0 => Ok(text.to_string()),
            "raw_string" => Ok(raw_string(text)),
            "string" => self.double_quoted(node, variables),
            "concatenation" => self.joined(node, variables),
            "arithmetic_expansion" => {
                self.arithmetic(node)?;
                self.expansions += 1;
                Ok(TRACKED_UNKNOWN.to_string())
            }
            "simple_expansion" => {
                self.expansions += 1;
                self.variable(node, variables, Position::Bare)
            }
            _ => Err(Refused),
        }
    }

    /// Text in double quotes: written text, with what its variables,
    /// arithmetic and nested commands stand for put in.
    ///
    /// A text that is nothing but a placeholder, or a placeholder and one
    /// more character, is refused: `"$(cmd)"` and `"x$(cmd)"` are, and
    /// `"xy$(cmd)"` is not.
    pub(crate) fn double_quoted(
        &mut self,
        node: Node<'_>,
        variables: &Variables,
    ) -> Result<String, Refused> {
        let parts = children(node);
        let mut value = String::new();
        let mut plain = false;
        let mut placeholder = false;
        let mut empty_variable = false;
        let mut end: Option<usize> = None;
        for (index, part) in parts.iter().enumerate() {
            if let Some(end) = end
                && end < part.start_byte()
            {
                let gap = self.source.get(end..part.start_byte()).unwrap_or_default();
                if gap.contains('`') {
                    return Err(Refused);
                }
                value.push_str(gap);
                plain = true;
            }
            end = Some(part.end_byte());
            let kind = part.kind();
            // The grammar puts the blanks after an expansion into the
            // token that follows them, the `$` of the next expansion or
            // the closing quote. They are written text.
            let blanks = if kind == "string_content" {
                ""
            } else {
                leading_white_space(self.text(*part))
            };
            if !blanks.is_empty() {
                value.push_str(blanks);
                plain = true;
            }
            let next = parts
                .get(index + 1)
                .filter(|next| next.kind() == "string_content")
                .map(|next| self.text(*next));
            match kind {
                "\"" => {}
                "string_content" => {
                    value.push_str(&content(self.text(*part)));
                    plain = true;
                }
                "$" => {
                    if let Some(next) = next {
                        // `$[…]` is arithmetic in its old form, and zsh
                        // reads a flag out of the four other characters.
                        if next.starts_with(['[', '+', '^', '=', '~']) {
                            return Err(Refused);
                        }
                        let glued_to_a_parameter = blanks.is_empty()
                            && index > 0
                            && parts[index - 1].kind() == "simple_expansion"
                            && parts[index - 1].end_byte() == part.start_byte()
                            && self
                                .name_read(parts[index - 1])
                                .is_some_and(|(_, special)| special);
                        if starts_a_modifier(next) && glued_to_a_parameter {
                            return Err(Refused);
                        }
                    }
                    value.push('$');
                    plain = true;
                }
                "command_substitution" => match self.cat_here_document(*part) {
                    CatForm::Dangerous => return Err(Refused),
                    CatForm::Body(body) => {
                        let body = body.trim_end_matches('\n');
                        if self.text(*part).contains(['"', '`', '\\']) {
                            self.quote_scan_doubts += 1;
                        }
                        self.bodies_as_text += 1;
                        if body.contains('\n') {
                            let whole = format!("{value}{body}");
                            if regex!(r"^--?[A-Za-z0-9]").is_match(&whole) {
                                return Err(Refused);
                            }
                            value.push('\n');
                            value.push_str(NESTED_OUTPUT);
                        } else {
                            value.push_str(body);
                        }
                        plain = true;
                    }
                    CatForm::No => {
                        self.nested(*part, variables)?;
                        self.expansions += 1;
                        value.push_str(NESTED_OUTPUT);
                        placeholder = true;
                    }
                },
                "simple_expansion" => {
                    if let Some(written) = self.dollar_and_blank(*part) {
                        value.push_str(written);
                        plain = true;
                        continue;
                    }
                    let read = self.variable(*part, variables, Position::Quoted)?;
                    self.expansions += 1;
                    if let Some(next) = next {
                        // zsh reads `$name[…]` and `$name:x` as code.
                        if next.starts_with('[') || starts_a_modifier(next) {
                            return Err(Refused);
                        }
                        let special = self.name_read(*part).is_some_and(|(_, special)| special);
                        if special
                            && regex!(
                                r"^(?:[A-Za-z0-9_\x{80}-\x{10FFFF}]*|[-?*@!#])(?:\[|:[A-Za-z&])"
                            )
                            .is_match(next)
                        {
                            return Err(Refused);
                        }
                    }
                    if holds_placeholder(&read) {
                        placeholder = true;
                    } else if read.is_empty() {
                        empty_variable = true;
                    } else {
                        plain = true;
                    }
                    value.push_str(&read);
                }
                "arithmetic_expansion" => {
                    self.arithmetic(*part)?;
                    self.expansions += 1;
                    value.push_str(TRACKED_UNKNOWN);
                    placeholder = true;
                }
                _ => return Err(Refused),
            }
        }
        if placeholder {
            let written = value
                .replace(NESTED_OUTPUT, "")
                .replace(TRACKED_UNKNOWN, "");
            if length(&written) <= 1 {
                return Err(Refused);
            }
        }
        let text = self.text(node);
        if !plain && !placeholder && !empty_variable && text.len() > 2 {
            let inner = raw_string(text);
            if inner.contains('`') || inner.contains("$(") {
                return Err(Refused);
            }
            return Ok(inner);
        }
        Ok(value)
    }

    /// Pieces joined without a blank between them.
    fn joined(&mut self, node: Node<'_>, variables: &Variables) -> Result<String, Refused> {
        let text = self.text(node);
        if holds_brace_expansion(text) || holds_escaped_brace(text) {
            return Err(Refused);
        }
        let parts = children(node);
        let mut end = node.start_byte();
        for part in &parts {
            if part.start_byte() != end {
                return Err(Refused);
            }
            end = part.end_byte();
        }
        // zsh reads `$name[…]` and `$name:x` as code.
        for pair in parts.windows(2) {
            let after = self.text(pair[1]);
            if matches!(pair[0].kind(), "simple_expansion" | "expansion")
                && (after.starts_with('[') || starts_a_modifier(after))
            {
                return Err(Refused);
            }
        }
        let mut value = String::new();
        let mut brace_word = false;
        for part in &parts {
            value.push_str(&self.value(*part, variables)?);
            brace_word |= part.kind() == "word" && self.text(*part).contains('{');
        }
        if brace_word && (value.contains(',') || value.contains("..")) {
            return Err(Refused);
        }
        if value.contains("~[") || holds_equals_name(&value) {
            return Err(Refused);
        }
        Ok(value)
    }

    /// Arithmetic, `$(( … ))`: it passes when it works on written numbers
    /// only. A name in it is refused, and so is the old form `$[ … ]`.
    pub(crate) fn arithmetic(&self, node: Node<'_>) -> Result<(), Refused> {
        for part in children(node) {
            if part.child_count() == 0 {
                let passes = matches!(part.kind(), "$((" | "))")
                    || regex!(
                        r"^(?:[0-9]+|0[xX][0-9a-fA-F]+|[0-9]+#[0-9A-Za-z]+|[-+*/%^&|~!<>=?:(),]+)$"
                    )
                    .is_match(self.text(part));
                if !passes {
                    return Err(Refused);
                }
            } else if matches!(
                part.kind(),
                "binary_expression"
                    | "unary_expression"
                    | "ternary_expression"
                    | "parenthesized_expression"
            ) {
                self.arithmetic(part)?;
            } else {
                return Err(Refused);
            }
        }
        Ok(())
    }

    /// Whether a nested command has the form `$(cat <<'X' … X)`: a `cat`
    /// without arguments that prints a here-document nothing is expanded
    /// in. Its output is then the here-document's text.
    fn cat_here_document(&self, node: Node<'_>) -> CatForm {
        let inner: Vec<Node<'_>> = children(node)
            .into_iter()
            .filter(|part| !matches!(part.kind(), "$(" | ")"))
            .collect();
        let [statement] = inner[..] else {
            return CatForm::No;
        };
        if statement.kind() != "redirected_statement" {
            return CatForm::No;
        }
        let mut cat = false;
        let mut body = None;
        for part in children(statement) {
            match part.kind() {
                "command" => {
                    let words = children(part);
                    let only_cat = words.len() == 1
                        && words[0].kind() == "command_name"
                        && self.text(words[0]) == "cat";
                    if !only_cat {
                        return CatForm::No;
                    }
                    cat = true;
                }
                "heredoc_redirect" => {
                    if self.here_document(part).is_err() {
                        return CatForm::No;
                    }
                    for piece in children(part) {
                        match piece.kind() {
                            "<<-" => return CatForm::No,
                            "heredoc_body" => body = Some(self.text(piece)),
                            _ => {}
                        }
                    }
                }
                _ => return CatForm::No,
            }
        }
        match body {
            Some(body) if cat => {
                if regex!(r"/proc/.*/environ").is_match(body) || awk_runs_or_loads(body) {
                    CatForm::Dangerous
                } else {
                    CatForm::Body(body.to_string())
                }
            }
            _ => CatForm::No,
        }
    }
}

/// What the test for the form `$(cat <<'X' … X)` found.
enum CatForm {
    /// Another nested command: it is read the ordinary way.
    No,
    /// The form, with a text that must not be put into a word.
    Dangerous,
    /// The form, with the here-document's text.
    Body(String),
}

/// The white space a text starts with.
fn leading_white_space(text: &str) -> &str {
    &text[..text.len() - text.trim_start().len()]
}

/// Whether `text` starts with `:` and a letter or `&`, as a modifier of
/// zsh does after a `$name`.
fn starts_a_modifier(text: &str) -> bool {
    let mut characters = text.chars();
    characters.next() == Some(':')
        && characters
            .next()
            .is_some_and(|next| next.is_ascii_alphabetic() || next == '&')
}

/// Whether a text, taken as a program for awk, would run a command, read
/// from one, load code or open a network connection.
fn awk_runs_or_loads(text: &str) -> bool {
    regex!(r"(?:^|[^A-Za-z_])system[\s\\]*\(").is_match(text)
        || regex!(r#"(?:^|[^|])\|(?:[^/|%";#{}]*"|&?\s*getline)"#).is_match(text)
        || regex!(r"@(?:load|include)\b").is_match(text)
        || regex!(r"@[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)?(?:\[[^\]]*\])*\s*\(")
            .is_match(text)
        || regex!(r"(?:^|[^A-Za-z_])extension[\s\\]*\(").is_match(text)
        || regex!(r#""/inet[46]?/"#).is_match(text)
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
    use super::super::record::UNCERTAIN;
    use super::super::tree;
    use super::*;

    /// The value of the first argument of `echo <word>`.
    fn value(word: &str) -> Result<String, Refused> {
        value_with(word, &[])
    }

    /// The same on a line that has set `set` before.
    fn value_with(word: &str, set: &[(&str, &str)]) -> Result<String, Refused> {
        let source = format!("echo {word}");
        let tree = tree::parse(&source).expect("the line parses");
        let command = children(tree.root_node())[0];
        assert_eq!(command.kind(), "command");
        let mut variables = Variables::default();
        for (name, value) in set {
            variables.set(name, *value);
        }
        Walk::new(&source, "/Users/tester").value(children(command)[1], &variables)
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
        assert_eq!(value("$QZX"), Err(Refused));
        assert_eq!(value("a`ls`"), Err(Refused));
        assert_eq!(value("<(ls)"), Err(Refused));
        assert_eq!(value("${HOME}"), Err(Refused));
        assert_eq!(value("$(pwd)"), Err(Refused));
        assert_eq!(value("$'a'"), Err(Refused));
    }

    #[test]
    fn a_bare_variable_gives_what_the_line_set_it_to() {
        assert_eq!(value_with("$x", &[("x", "a.txt")]), Ok("a.txt".to_string()));
        assert_eq!(
            value_with("$x.bak", &[("x", "a.txt")]),
            Ok("a.txt.bak".to_string())
        );
        assert_eq!(value("$HOME/x"), Ok("/Users/tester/x".to_string()));
        assert_eq!(value_with("$x", &[("x", "a b")]), Err(Refused));
        assert_eq!(value_with("$x", &[("x", UNCERTAIN)]), Err(Refused));
    }

    #[test]
    fn a_variable_glued_to_a_subscript_or_a_modifier_is_refused() {
        let set = [("x", "a.txt")];
        assert_eq!(value_with("$x[1]", &set), Err(Refused));
        assert_eq!(value_with("$x:h", &set), Err(Refused));
        assert_eq!(value_with("$x:1", &set), Ok("a.txt:1".to_string()));
        assert_eq!(value_with("a${x}[1]", &set), Err(Refused));
    }

    #[test]
    fn arithmetic_on_written_numbers_gives_an_unknown_value() {
        for word in [
            "$((1+2))",
            "$((0x1F))",
            "$((16#ff))",
            "$((1 ? 2 : 3))",
            "$(( (1+2)*3 ))",
            "$((-1))",
            "$((1,2))",
            "$((1<<2 >= 3 && 4 != 5))",
        ] {
            assert_eq!(value(word), Ok(TRACKED_UNKNOWN.to_string()), "{word}");
        }
    }

    #[test]
    fn arithmetic_with_a_name_or_another_form_is_refused() {
        for word in [
            "$((x+1))",
            "$((a=1))",
            "$(($x))",
            "$((1++))",
            "$(( $((1)) + 1 ))",
            "$[1+2]",
            "$((1 + $(id)))",
        ] {
            assert_eq!(value_with(word, &[("x", "1")]), Err(Refused), "{word}");
        }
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
    fn double_quotes_with_what_the_walk_cannot_know_are_refused() {
        assert_eq!(value(r#""a$b""#), Err(Refused));
        assert_eq!(value(r#""${a}""#), Err(Refused));
        assert_eq!(value(r#""ab$(echo $QZX)""#), Err(Refused));
        assert_eq!(value(r#""ab$(for f in a; do ls; done)""#), Err(Refused));
    }

    #[test]
    fn a_nested_command_in_double_quotes_needs_two_more_characters() {
        assert_eq!(value(r#""xy$(echo b)""#), Ok(format!("xy{NESTED_OUTPUT}")));
        assert_eq!(value(r#""$(echo b)xy""#), Ok(format!("{NESTED_OUTPUT}xy")));
        assert_eq!(value(r#""ab`echo b`""#), Ok(format!("ab{NESTED_OUTPUT}")));
        assert_eq!(value(r#""x$(echo b)""#), Err(Refused));
        assert_eq!(value(r#""$(echo b)""#), Err(Refused));
        assert_eq!(value(r#""$(echo a)$(echo b)""#), Err(Refused));
    }

    #[test]
    fn arithmetic_in_double_quotes_needs_two_more_characters() {
        assert_eq!(value(r#""n=$((2*3))""#), Ok(format!("n={TRACKED_UNKNOWN}")));
        assert_eq!(value(r#""$((2*3))""#), Err(Refused));
        assert_eq!(value(r#""n=$((x))""#), Err(Refused));
        assert_eq!(value(r#""a $[1+2]""#), Err(Refused));
    }

    #[test]
    fn a_variable_in_double_quotes_gives_its_value() {
        let set = [("x", "a b"), ("y", "c"), ("none", "")];
        assert_eq!(value_with(r#""$x""#, &set), Ok("a b".to_string()));
        assert_eq!(value_with(r#""<$x>""#, &set), Ok("<a b>".to_string()));
        assert_eq!(value_with(r#""$none""#, &set), Ok(String::new()));
        assert_eq!(value(r#""$HOME/x""#), Ok("/Users/tester/x".to_string()));
        assert_eq!(value(r#""$PWD/x""#), Ok(format!("{TRACKED_UNKNOWN}/x")));
        assert_eq!(value(r#""$PWD""#), Err(Refused));
    }

    #[test]
    fn the_blanks_between_two_expansions_are_written_text() {
        let set = [("x", "a"), ("y", "b")];
        assert_eq!(value_with(r#""$x $y""#, &set), Ok("a b".to_string()));
        assert_eq!(value_with("\"$x \t$y\"", &set), Ok("a \tb".to_string()));
        assert_eq!(
            value_with(r#""$x $(ls)""#, &set),
            Ok(format!("a {NESTED_OUTPUT}"))
        );
        assert_eq!(value_with(r#""$x  $""#, &set), Ok("a  $".to_string()));
        assert_eq!(value(r#""$(ls) $(id)""#), Err(Refused));
    }

    #[test]
    fn a_variable_in_double_quotes_glued_to_a_subscript_or_a_modifier_is_refused() {
        let set = [("x", "a.txt")];
        assert_eq!(value_with(r#""$x[1]""#, &set), Err(Refused));
        assert_eq!(value_with(r#""$x:h""#, &set), Err(Refused));
        assert_eq!(value_with(r#""$x:&""#, &set), Err(Refused));
        assert_eq!(value_with(r#""$x:1""#, &set), Ok("a.txt:1".to_string()));
        assert_eq!(value_with(r#""$x [1]""#, &set), Ok("a.txt [1]".to_string()));
    }

    #[test]
    fn a_special_parameter_followed_by_a_subscript_further_on_is_refused() {
        assert_eq!(value(r#""ab$? x""#), Ok(format!("ab{TRACKED_UNKNOWN} x")));
        assert_eq!(value(r#""ab$?x[1]""#), Err(Refused));
        assert_eq!(value(r#""ab$?-:h""#), Err(Refused));
        assert_eq!(value(r#""ab$1x:h""#), Err(Refused));
        assert_eq!(
            value(r#""ab$?x [1]""#),
            Ok(format!("ab{TRACKED_UNKNOWN}x [1]"))
        );
    }

    #[test]
    fn a_lone_dollar_in_double_quotes_is_written_text() {
        assert_eq!(value(r#""cost 5$""#), Ok("cost 5$".to_string()));
        assert_eq!(value(r#""$""#), Ok("$".to_string()));
        assert_eq!(value(r#""$:h""#), Ok("$:h".to_string()));
        assert_eq!(value("\"a$\n\""), Ok("a$\n".to_string()));
    }

    #[test]
    fn a_dollar_with_a_blank_and_a_word_after_it_is_written_text() {
        assert_eq!(value(r#""a $ b c""#), Ok("a $ b c".to_string()));
        assert_eq!(value(r#""costs $ 5""#), Ok("costs $ 5".to_string()));
        assert_eq!(value("\"$\tb\""), Ok("$\tb".to_string()));
        assert_eq!(
            value_with(r#""$x $ b""#, &[("x", "a")]),
            Ok("a $ b".to_string())
        );
    }

    #[test]
    fn a_dollar_with_a_blank_that_hides_an_expansion_from_the_grammar_is_refused() {
        // The grammar reads `$ $` as a parameter and what follows as text.
        assert_eq!(value(r#""$ $(rm a.txt)""#), Err(Refused));
        assert_eq!(value(r#""ab $ ${x}""#), Err(Refused));
        assert_eq!(value_with(r#""ab $ $x""#, &[("x", "a")]), Err(Refused));
        assert_eq!(value(r#""ab $ ?""#), Err(Refused));
        assert_eq!(value_with("\"ab $\nx\"", &[("x", "a")]), Err(Refused));
    }

    #[test]
    fn the_blanks_in_front_of_the_closing_quote_are_written_text() {
        let set = [("x", "a")];
        assert_eq!(value_with(r#""$x ""#, &set), Ok("a ".to_string()));
        assert_eq!(value(r#""ab$(ls)  ""#), Ok(format!("ab{NESTED_OUTPUT}  ")));
        assert_eq!(value(r#""a$ ""#), Ok("a$ ".to_string()));
        assert_eq!(value(r#"" ""#), Ok(" ".to_string()));
    }

    #[test]
    fn a_lone_dollar_in_front_of_what_zsh_reads_as_a_flag_is_refused() {
        for word in [r#""$+x""#, r#""$^x""#, r#""$=x""#, r#""$~x""#] {
            assert_eq!(value(word), Err(Refused), "{word}");
        }
        assert_eq!(value(r#""ab$?$:h""#), Err(Refused));
        assert_eq!(
            value(r#""ab$? $:h""#),
            Ok(format!("ab{TRACKED_UNKNOWN} $:h"))
        );
    }

    #[test]
    fn a_cat_with_a_quoted_here_document_gives_its_text() {
        assert_eq!(
            value("\"$(cat <<'EOF'\nhello\nEOF\n)\""),
            Ok("hello".to_string())
        );
        assert_eq!(
            value("\"<$(cat <<'EOF'\nhello\n\nEOF\n)>\""),
            Ok("<hello>".to_string())
        );
        assert_eq!(
            value("\"$(cat <<'EOF'\na\nb\nEOF\n)\""),
            Ok(format!("\n{NESTED_OUTPUT}"))
        );
    }

    #[test]
    fn a_here_document_text_that_would_start_an_option_is_refused() {
        assert_eq!(value("\"$(cat <<'EOF'\n-n\nx\nEOF\n)\""), Err(Refused));
        assert_eq!(value("\"--$(cat <<'EOF'\nn\nx\nEOF\n)\""), Err(Refused));
        assert!(value("\"- $(cat <<'EOF'\nn\nx\nEOF\n)\"").is_ok());
    }

    #[test]
    fn a_here_document_text_that_awk_would_run_or_that_names_an_environment_file_is_refused() {
        assert_eq!(value("\"$(cat <<'EOF'\nsystem(1)\nEOF\n)\""), Err(Refused));
        assert_eq!(
            value("\"$(cat <<'EOF'\n/proc/self/environ\nEOF\n)\""),
            Err(Refused)
        );
    }

    #[test]
    fn another_nested_cat_is_read_the_ordinary_way() {
        // An argument, a start word that is not quoted, `<<-`: not the form.
        assert_eq!(
            value("\"ab$(cat a.txt <<'EOF'\nhello\nEOF\n)\""),
            Ok(format!("ab{NESTED_OUTPUT}"))
        );
        assert_eq!(
            value("\"ab$(cat <<-'EOF'\n\thello\n\tEOF\n)\""),
            Ok(format!("ab{NESTED_OUTPUT}"))
        );
        assert_eq!(value("\"$(cat <<-'EOF'\n\thello\n\tEOF\n)\""), Err(Refused));
        assert_eq!(value("\"ab$(cat <<EOF\nhello\nEOF\n)\""), Err(Refused));
    }

    #[test]
    fn the_awk_test_finds_what_runs_or_loads() {
        for text in [
            "system(\"id\")",
            "x; system  (1)",
            "print | \"sh\"",
            "\"date\" | getline d",
            "print |& \"cat\"",
            "@load \"x\"",
            "@include \"x\"",
            "@f(1)",
            "@ns::f[1](2)",
            "extension(\"x\")",
            "\"/inet/tcp/0/host/80\"",
            "\"/inet4/tcp/0/host/80\"",
        ] {
            assert!(awk_runs_or_loads(text), "{text}");
        }
        for text in [
            "hello",
            "filesystem(1)",
            "a || \"b\"",
            "x@y.z",
            "my_extension(1)",
            "/inet/",
            "a | b; \"c\"",
        ] {
            assert!(!awk_runs_or_loads(text), "{text}");
        }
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
