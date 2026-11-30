//! Scans over a text as written, without the tree: the scan of a line for a
//! `$name` and a file pattern, and the test for a file pattern outside
//! quotes.

/// What the scan of a line found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineScan {
    /// Neither a `$name` nor a file pattern outside quotes.
    Plain,
    /// A `*`, `?` or a closed `[…]` outside quotes.
    Pattern,
    /// A `$` in front of a name or a special parameter.
    Variable,
}

/// The characters that end a word in the scan of a line.
fn ends_word(character: char) -> bool {
    matches!(
        character,
        ' ' | '\t' | '\n' | '|' | '&' | ';' | '(' | ')' | '<' | '>'
    )
}

/// The scan of a line, once from left to right.
///
/// A backslash outside single quotes skips the next character, the text
/// between backticks is skipped, and a `#` that starts a word outside quotes
/// skips the rest of its line. Nothing is looked at inside single quotes. A
/// `$` in front of a letter, a digit or one of `_ @ * # ? ! $ -` answers
/// [`LineScan::Variable`] at once, inside double quotes too; `${…}` and
/// `$(…)` do not count. Outside all quotes a `*`, a `?`, or a `[` that the
/// same word closes with `]`, answers [`LineScan::Pattern`] at the end.
pub(crate) fn line(text: &str) -> LineScan {
    let characters: Vec<char> = text.chars().collect();
    let mut single = false;
    let mut double = false;
    let mut pattern = false;
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if single {
            single = character != '\'';
            index += 1;
            continue;
        }
        match character {
            '\\' => {
                index += 2;
                continue;
            }
            '`' => {
                index += 1;
                while index < characters.len() && characters[index] != '`' {
                    index += 1;
                }
            }
            '\'' if !double => single = true,
            '"' => double = !double,
            '#' if !double && (index == 0 || ends_word(characters[index - 1])) => {
                while index < characters.len() && characters[index] != '\n' {
                    index += 1;
                }
                continue;
            }
            '$' => {
                if let Some(&next) = characters.get(index + 1)
                    && (next.is_ascii_alphanumeric()
                        || matches!(next, '_' | '@' | '*' | '#' | '?' | '!' | '$' | '-'))
                {
                    return LineScan::Variable;
                }
            }
            '*' | '?' if !double => pattern = true,
            '[' if !double => {
                let closed = characters[index + 1..]
                    .iter()
                    .take_while(|&&next| !ends_word(next))
                    .any(|&next| next == ']');
                if closed {
                    pattern = true;
                }
            }
            _ => {}
        }
        index += 1;
    }
    if pattern {
        LineScan::Pattern
    } else {
        LineScan::Plain
    }
}

/// Whether `text` holds a `*`, `?` or `[` outside quotes and not behind a
/// backslash. The text between backticks and a comment do not count.
pub(crate) fn unquoted_pattern(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let mut single = false;
    let mut double = false;
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if single {
            single = character != '\'';
            index += 1;
            continue;
        }
        match character {
            '\\' => {
                index += 2;
                continue;
            }
            '`' => {
                index += 1;
                while index < characters.len() && characters[index] != '`' {
                    index += 1;
                }
            }
            '\'' if !double => single = true,
            '"' => double = !double,
            '#' if !double && (index == 0 || ends_word(characters[index - 1])) => {
                while index < characters.len() && characters[index] != '\n' {
                    index += 1;
                }
                continue;
            }
            '*' | '?' | '[' if !double => return true,
            _ => {}
        }
        index += 1;
    }
    false
}

/// Whether a word, after its quotes were resolved, holds a `*`, a `?` or a
/// `[` with a `]` after it.
pub(crate) fn holds_pattern(word: &str) -> bool {
    if word.contains(['*', '?']) {
        return true;
    }
    word.find('[')
        .is_some_and(|open| word[open + 1..].contains(']'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dollar_in_front_of_a_name_is_a_variable() {
        assert_eq!(line("echo $HOME"), LineScan::Variable);
        assert_eq!(line("echo \"$1\""), LineScan::Variable);
        assert_eq!(line("echo $?"), LineScan::Variable);
        assert_eq!(line("echo a$"), LineScan::Plain);
        assert_eq!(line("echo ${HOME}"), LineScan::Plain);
        assert_eq!(line("echo $(pwd)"), LineScan::Plain);
    }

    #[test]
    fn single_quotes_backslashes_backticks_and_comments_hide_a_dollar() {
        assert_eq!(line("echo '$HOME'"), LineScan::Plain);
        assert_eq!(line("echo \\$HOME"), LineScan::Plain);
        assert_eq!(line("echo \"xy`echo $HOME`\""), LineScan::Plain);
        assert_eq!(line("ls # $HOME"), LineScan::Plain);
        assert_eq!(line("ls a#$HOME"), LineScan::Variable);
    }

    #[test]
    fn a_pattern_counts_outside_quotes_only() {
        assert_eq!(line("ls *.txt"), LineScan::Pattern);
        assert_eq!(line("ls a?.txt"), LineScan::Pattern);
        assert_eq!(line("ls [ab].txt"), LineScan::Pattern);
        assert_eq!(line("ls '*.txt' \"?\""), LineScan::Plain);
        assert_eq!(line("ls \\*.txt"), LineScan::Plain);
    }

    #[test]
    fn a_bracket_counts_when_its_word_closes_it() {
        assert_eq!(line("[ -f a.txt ]"), LineScan::Plain);
        assert_eq!(line("[[ -f a.txt ]]"), LineScan::Plain);
        assert_eq!(line("ls a[1]"), LineScan::Pattern);
    }

    #[test]
    fn a_variable_wins_over_a_pattern() {
        assert_eq!(line("ls *.txt $HOME"), LineScan::Variable);
    }

    #[test]
    fn the_pattern_test_respects_quotes_and_comments() {
        assert!(unquoted_pattern("ls *.txt"));
        assert!(unquoted_pattern("ls a[1"));
        assert!(!unquoted_pattern("ls '*.txt' \"[a]\" \\? # *"));
        assert!(!unquoted_pattern("echo `ls *`"));
    }

    #[test]
    fn a_resolved_word_holds_a_pattern_with_a_closed_bracket() {
        assert!(holds_pattern("a*"));
        assert!(holds_pattern("a[1]"));
        assert!(!holds_pattern("a[1"));
        assert!(!holds_pattern("plain"));
    }
}
