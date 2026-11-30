//! Shapes of a text as written where the shell and the grammar may split
//! words differently, and forms only zsh expands.

/// Whether `text` holds a control character other than a tab and a line
/// break.
pub(crate) fn holds_control_character(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_ascii_control() && !matches!(c, '\t' | '\n'))
}

/// Whether `text` holds a backslash in front of a blank or a tab.
pub(crate) fn holds_escaped_blank(text: &str) -> bool {
    regex!(r"\\[ \t]").is_match(text)
}

/// Whether `text` holds a form only zsh expands: `~[…]`, `=name` at the
/// start of a word, or a range of numbers `<N-M>`.
pub(crate) fn holds_zsh_form(text: &str) -> bool {
    text.contains("~[")
        || regex!(r"(?:^|[\s;&|])=[a-zA-Z_]").is_match(text)
        || regex!(r"<[0-9]*-[0-9]*>").is_match(text)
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
}
