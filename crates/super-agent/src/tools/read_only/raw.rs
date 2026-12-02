//! The tests on a line as written, before any tree is looked at: where the
//! shell and the grammar may split words differently, and forms only zsh
//! expands. They run on the whole text, inside quotes too.

/// Whether `text` holds a control character other than a tab and a line
/// break. A carriage return counts.
pub(crate) fn holds_control_character(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_ascii_control() && !matches!(c, '\t' | '\n'))
}

/// Whether `text` holds white space outside ASCII. A shell takes it as
/// part of a word, a reader as the gap between two.
fn holds_foreign_white_space(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c,
            '\u{a0}' | '\u{1680}' | '\u{2000}'
                ..='\u{200b}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202f}'
                    | '\u{205f}'
                    | '\u{3000}'
                    | '\u{feff}'
        )
    })
}

/// Whether `text` holds a backslash in front of a blank or a tab.
pub(crate) fn holds_escaped_blank(text: &str) -> bool {
    regex!(r"\\[ \t]").is_match(text)
}

/// Whether a line is continued where the shell and the grammar may join
/// its words differently: a backslash and a line break at the very start,
/// or after a character that is no blank, tab or backslash (the middle of
/// a word), each also with pairs of backslashes in front; after a blank
/// and pairs of backslashes; or after a backslash and a blank. A line
/// continued after a blank, as in `ls -la \` and a new line, is none of
/// these.
fn continues_inside_a_word(text: &str) -> bool {
    regex!(r"(?:^|[^ \t\\])(?:\\\\)*\\\n").is_match(text)
        || regex!(r"[ \t](?:\\\\)+\\\n").is_match(text)
        || regex!(r"\\[ \t]\\\n").is_match(text)
}

/// Whether `text` holds a form only zsh expands: `~[…]`, `=name` at the
/// start of a word, or a range of numbers `<N-M>`.
pub(crate) fn holds_zsh_form(text: &str) -> bool {
    text.contains("~[")
        || regex!(r"(?:^|[\s;&|])=[a-zA-Z_]").is_match(text)
        || regex!(r"<[0-9]*-[0-9]*>").is_match(text)
}

/// `text` with every `{` that stands inside single quotes, inside double
/// quotes or between backticks turned into a blank. A backslash keeps the
/// character after it, and a comment is copied as it is.
fn without_quoted_braces(text: &str) -> String {
    #[derive(PartialEq)]
    enum Inside {
        Nothing,
        Single,
        Double,
        Backticks,
    }
    let mut masked = String::with_capacity(text.len());
    let mut inside = Inside::Nothing;
    let mut word_starts = true;
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        let starts_a_word = word_starts;
        word_starts = false;
        if inside == Inside::Single {
            if character == '\'' {
                inside = Inside::Nothing;
            }
            masked.push(if character == '{' { ' ' } else { character });
            continue;
        }
        if character == '\\' {
            masked.push(character);
            masked.extend(characters.next());
            continue;
        }
        match (&inside, character) {
            (Inside::Double, '"') | (Inside::Backticks, '`') => inside = Inside::Nothing,
            (Inside::Nothing, '\'') => inside = Inside::Single,
            (Inside::Nothing, '"') => inside = Inside::Double,
            (Inside::Nothing, '`') => inside = Inside::Backticks,
            (Inside::Nothing, '#') if starts_a_word => {
                masked.push(character);
                for rest in characters.by_ref() {
                    masked.push(rest);
                    if rest == '\n' {
                        break;
                    }
                }
                word_starts = true;
                continue;
            }
            _ => {}
        }
        word_starts = inside == Inside::Nothing
            && matches!(
                character,
                ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>'
            );
        masked.push(if inside != Inside::Nothing && character == '{' {
            ' '
        } else {
            character
        });
    }
    masked
}

/// Whether a `{` outside quotes is followed by a quote before any `}`: the
/// shells differ on what such a brace takes in.
fn holds_brace_with_quote(text: &str) -> bool {
    regex!(r#"\{[^}]*['"]"#).is_match(&without_quoted_braces(text))
}

/// Whether the line is refused for one of these shapes.
pub(crate) fn refused(line: &str) -> bool {
    holds_control_character(line)
        || holds_foreign_white_space(line)
        || holds_escaped_blank(line)
        || continues_inside_a_word(line)
        || holds_zsh_form(line)
        || holds_brace_with_quote(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_control_character_is_found() {
        assert!(!holds_control_character("ls -la\n\tid"));
        assert!(holds_control_character("ls\u{7}"));
        assert!(holds_control_character("ls\r\nid"));
        assert!(holds_control_character("ls \u{7f}"));
    }

    #[test]
    fn white_space_outside_ascii_is_found() {
        assert!(!holds_foreign_white_space("ls -la\n\tid 'ä é'"));
        for space in [
            '\u{a0}', '\u{1680}', '\u{2000}', '\u{2003}', '\u{200b}', '\u{2028}', '\u{2029}',
            '\u{202f}', '\u{205f}', '\u{3000}', '\u{feff}',
        ] {
            assert!(holds_foreign_white_space(&format!("ls{space}-la")));
        }
        assert!(!holds_foreign_white_space("ls\u{200c}-la"));
    }

    #[test]
    fn a_backslash_in_front_of_a_blank_is_found() {
        assert!(!holds_escaped_blank(r"echo \$HOME a\\b"));
        assert!(holds_escaped_blank(r"echo a\ b"));
        assert!(holds_escaped_blank("echo a\\\tb"));
    }

    #[test]
    fn the_forms_only_zsh_expands_are_found() {
        assert!(!holds_zsh_form("ls a=b ~ ~/x"));
        assert!(holds_zsh_form("ls ~[x]"));
        assert!(holds_zsh_form("=ls"));
        assert!(holds_zsh_form("cat < =a.txt"));
        assert!(holds_zsh_form("ls; =ls"));
        assert!(!holds_zsh_form("test 1 = 2"));
        assert!(holds_zsh_form("ls <1-5>"));
        assert!(!holds_zsh_form("ls < a-b > c"));
    }

    #[test]
    fn a_line_continued_inside_a_word_is_found() {
        // After a blank the line goes on as the grammar reads it.
        assert!(!continues_inside_a_word("ls \\\n -la"));
        assert!(!continues_inside_a_word("ls\t\\\n-la"));
        // In the middle of a word, and at the very start.
        assert!(continues_inside_a_word("ls -la\\\n sub"));
        assert!(continues_inside_a_word("\\\nls"));
        assert!(continues_inside_a_word("ls\n\\\nid"));
        // Pairs of backslashes are written backslashes: they do not take
        // the last one away from its line break.
        assert!(continues_inside_a_word("echo a\\\\\\\n b"));
        assert!(!continues_inside_a_word("echo a\\\\\n b"));
        assert!(continues_inside_a_word("echo \\\\\\\n b"));
        assert!(!continues_inside_a_word("echo \\\\\n b"));
    }

    #[test]
    fn braces_inside_quotes_are_taken_out_and_others_stay() {
        assert_eq!(without_quoted_braces("a{b}"), "a{b}");
        assert_eq!(without_quoted_braces("'{' \"{\" `{`"), "' ' \" \" ` `");
        // A backslash keeps the character after it, also a quote.
        assert_eq!(
            without_quoted_braces(r#"\{ \" { "\"{""#),
            r#"\{ \" { "\" ""#
        );
        // Inside single quotes a backslash is a character like any other.
        assert_eq!(without_quoted_braces(r"'\' { '{'"), r"'\' { ' '");
        // A comment is copied as it is, and ends with its line.
        assert_eq!(
            without_quoted_braces("ls # '{'\necho '{'"),
            "ls # '{'\necho ' '"
        );
        assert_eq!(without_quoted_braces("ls a#'{'"), "ls a#' '");
    }

    #[test]
    fn a_brace_with_a_quote_after_it_is_found() {
        assert!(!holds_brace_with_quote(
            "find . -name '*.rs' -exec grep x {} \\;"
        ));
        assert!(!holds_brace_with_quote("awk '{print \"a\"}' a.txt"));
        assert!(!holds_brace_with_quote("echo \"{'a'}\""));
        assert!(holds_brace_with_quote("echo {'a',b}"));
        assert!(holds_brace_with_quote("echo {a,\"b\"}"));
        assert!(holds_brace_with_quote("echo { 'a'"));
        assert!(!holds_brace_with_quote("echo {a} 'b'"));
    }

    #[test]
    fn the_walk_refuses_each_of_these_shapes() {
        assert!(!refused("ls -la 'a b'\nid"));
        assert!(refused("ls\u{7}"));
        assert!(refused("ls\u{a0}-la"));
        assert!(refused(r"echo a\ b"));
        assert!(refused("ls -la\\\n sub"));
        assert!(refused("ls ~[x]"));
        assert!(refused("echo {'a',b}"));
    }
}
