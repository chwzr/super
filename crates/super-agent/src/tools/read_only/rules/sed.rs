//! The rule of `sed` beyond its list of options: the text is one plain
//! `sed` command that prints lines, or that substitutes on what a pipe
//! hands it.

use crate::tools::read_only::raw;
use crate::tools::read_only::record::holds_placeholder;
use crate::tools::read_only::tree::{self, any_node, children};
use crate::tools::read_only::value::holds_brace_expansion;
use crate::tools::read_only::{MAX_LENGTH, length};

/// Whether a `sed` command passes, given its text and the words after
/// `sed`.
pub(crate) fn passes(text: &str, arguments: &[String]) -> bool {
    if !plain_command(text) || arguments.iter().any(|word| holds_placeholder(word)) {
        return false;
    }
    let Some(expressions) = expressions(arguments) else {
        return false;
    };
    let prints = print_form(arguments, &expressions);
    let substitutes = substitute_form(arguments, &expressions);
    if !prints && !substitutes {
        return false;
    }
    if substitutes
        && expressions
            .iter()
            .any(|expression| expression.contains(';'))
    {
        return false;
    }
    !expressions
        .iter()
        .any(|expression| guard_refuses(expression))
}

/// The text is one plain command: nothing in it for the shell to expand,
/// every argument a plain word or one complete quoted text.
fn plain_command(text: &str) -> bool {
    if length(text) > MAX_LENGTH
        || raw::holds_escaped_blank(text)
        || raw::holds_control_character(text)
        || raw::holds_zsh_form(text)
        || !quotes_hold_nothing_to_expand(text)
    {
        return false;
    }
    let Some(parsed) = tree::parse(text) else {
        return false;
    };
    let root = parsed.root_node();
    if root.has_error() {
        return false;
    }
    let statements: Vec<_> = children(root)
        .into_iter()
        .filter(|node| node.kind() != "comment")
        .collect();
    let [statement] = statements[..] else {
        return false;
    };
    let command = match statement.kind() {
        "command" => statement,
        "redirected_statement" => match children(statement).first() {
            Some(&body) if body.kind() == "command" => body,
            _ => return false,
        },
        _ => return false,
    };
    let expands = |node: tree_sitter::Node<'_>| {
        matches!(
            node.kind(),
            "simple_expansion"
                | "expansion"
                | "command_substitution"
                | "process_substitution"
                | "arithmetic_expansion"
                | "ansi_c_string"
                | "translated_string"
                | "brace_expression"
        )
    };
    if any_node(root, &expands) {
        return false;
    }
    let unquoted_start = |node: tree_sitter::Node<'_>| {
        node.kind() == "heredoc_start" && {
            let start = tree::text(node, text);
            let wrapped = |quote: char| {
                start.len() >= 2 && start.starts_with(quote) && start.ends_with(quote)
            };
            !(wrapped('\'') || wrapped('"') || start.starts_with('\\'))
        }
    };
    if any_node(root, &unquoted_start) {
        return false;
    }
    children(command).into_iter().all(|part| match part.kind() {
        "command_name" | "variable_assignment" => true,
        kind if kind.ends_with("_redirect") => true,
        _ => {
            let spaced = tree::text(part, text).chars().any(char::is_whitespace);
            plain_argument(part, text, spaced)
        }
    })
}

/// An argument the shell takes as it is written: a plain word, a number,
/// one complete quoted text, or such pieces glued into one word. `spaced`
/// says that the whole argument holds white space; a word of such an
/// argument must not hold a quote.
fn plain_argument(node: tree_sitter::Node<'_>, source: &str, spaced: bool) -> bool {
    let text = tree::text(node, source);
    let wrapped = |quote: char| text.len() >= 2 && text.starts_with(quote) && text.ends_with(quote);
    match node.kind() {
        "concatenation" => children(node)
            .into_iter()
            .all(|piece| plain_argument(piece, source, spaced)),
        "word" => plain_word(text, spaced),
        "string" => wrapped('"'),
        "raw_string" => wrapped('\''),
        "number" => true,
        _ => false,
    }
}

/// A word with nothing in it that the shell reads as more than text:
/// outside a backslash's reach no backtick, no `$`, no `<(`, `>(` or `=(`,
/// none of `;`, `|`, `&`, `<` and `>`, no quote when the argument holds
/// white space, and no backslash as its last character.
fn plain_word(text: &str, spaced: bool) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let mut index = 0;
    while let Some(&character) = characters.get(index) {
        if character == '\\' {
            if index + 1 == characters.len() {
                return false;
            }
            index += 2;
            continue;
        }
        let opens = characters.get(index + 1) == Some(&'(');
        let refused = match character {
            '`' | '$' | ';' | '|' | '&' | '<' | '>' => true,
            '=' => opens,
            '\'' | '"' => spaced,
            _ => false,
        };
        if refused {
            return false;
        }
        index += 1;
    }
    true
}

/// Whether a `$` in front of this character starts something the shell
/// expands: a name, a special parameter, `${`, `$(`, `$'` or `$"`.
fn opens_an_expansion(next: char) -> bool {
    next.is_ascii_alphanumeric()
        || matches!(
            next,
            '_' | '{' | '(' | '@' | '*' | '#' | '?' | '$' | '!' | '-' | '\'' | '"'
        )
}

/// A scan of the text for what the shell would expand: outside single
/// quotes a backtick, a `$` in front of a name or an opening, and `=(`;
/// outside all quotes a file pattern and a brace list; and a quote that is
/// never closed.
fn quotes_hold_nothing_to_expand(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let mut single = false;
    let mut double = false;
    let mut outside = String::new();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        let next = characters.get(index + 1).copied();
        if single {
            single = character != '\'';
            index += 1;
            continue;
        }
        match character {
            '\\' => {
                index += 2;
                if !double {
                    outside.push('_');
                }
                continue;
            }
            '\'' if !double => single = true,
            '"' => double = !double,
            '`' => return false,
            '$' if next.is_some_and(opens_an_expansion) => return false,
            '=' if next == Some('(') => return false,
            '*' | '?' | '[' if !double => return false,
            _ => {}
        }
        if !double && character != '\'' && character != '"' {
            outside.push(character);
        } else if !double {
            outside.push('_');
        }
        index += 1;
    }
    !single && !double && !holds_brace_expansion(&outside)
}

/// The expressions of a `sed` command: the value of every `-e`, or else the
/// first word that is no option. Nothing when a word glues `-e` or `-w` to
/// a command that writes or runs.
fn expressions(arguments: &[String]) -> Option<Vec<String>> {
    if arguments
        .iter()
        .any(|word| regex!(r"^-(?:e[wWe]|w[eE])").is_match(word))
    {
        return None;
    }
    let mut found = Vec::new();
    let mut by_option = false;
    let mut first_word = false;
    let mut index = 0;
    while let Some(word) = arguments.get(index) {
        index += 1;
        if (word == "-e" || word == "--expression") && index < arguments.len() {
            by_option = true;
            found.push(arguments[index].clone());
            index += 1;
        } else if let Some(value) = word
            .strip_prefix("--expression=")
            .or_else(|| word.strip_prefix("-e="))
        {
            by_option = true;
            found.push(value.to_string());
        } else if word.starts_with('-') {
            continue;
        } else if !by_option && !first_word {
            found.push(word.clone());
            first_word = true;
        } else {
            break;
        }
    }
    Some(found)
}

/// The options of a `sed` command: every word that starts with a dash,
/// `--` left out.
fn options(arguments: &[String]) -> impl Iterator<Item = &str> {
    arguments
        .iter()
        .map(String::as_str)
        .filter(|word| word.starts_with('-') && *word != "--")
}

/// Whether every option is on `allowed`, alone or as a cluster of short
/// ones.
fn options_are(arguments: &[String], allowed: &[&str]) -> bool {
    options(arguments).all(|option| {
        if !option.starts_with("--") && option.chars().count() > 2 {
            option
                .chars()
                .skip(1)
                .all(|letter| allowed.contains(&format!("-{letter}").as_str()))
        } else {
            allowed.contains(&option)
        }
    })
}

/// The print form: output is silenced, and every command prints a line or
/// a range of lines given by their numbers.
fn print_form(arguments: &[String], expressions: &[String]) -> bool {
    let allowed = [
        "-n",
        "--quiet",
        "--silent",
        "-E",
        "--regexp-extended",
        "-r",
        "-z",
        "--zero-terminated",
        "--posix",
    ];
    let silenced = options(arguments).any(|option| {
        matches!(option, "-n" | "--quiet" | "--silent")
            || (!option.starts_with("--") && option.contains('n'))
    });
    options_are(arguments, &allowed)
        && silenced
        && !expressions.is_empty()
        && expressions.iter().all(|expression| {
            expression
                .split(';')
                .all(|command| regex!(r"^(?:[0-9]+|[0-9]+,[0-9]+)?p$").is_match(command.trim()))
        })
}

/// Whether a file name follows the expression.
fn names_a_file(arguments: &[String]) -> bool {
    let mut positionals = 0;
    let mut by_option = false;
    let mut index = 0;
    while let Some(word) = arguments.get(index) {
        index += 1;
        if (word == "-e" || word == "--expression") && index < arguments.len() {
            by_option = true;
            index += 1;
        } else if word.starts_with("--expression=") || word.starts_with("-e=") {
            by_option = true;
        } else if !word.starts_with('-') {
            positionals += 1;
            if by_option || positionals > 1 {
                return true;
            }
        }
    }
    false
}

/// The substitute form: one `s/…/…/` with harmless flags, on the input a
/// pipe hands over. With a file name the command does not pass.
fn substitute_form(arguments: &[String], expressions: &[String]) -> bool {
    if names_a_file(arguments)
        || !options_are(arguments, &["-E", "--regexp-extended", "-r", "--posix"])
    {
        return false;
    }
    let [expression] = expressions else {
        return false;
    };
    let Some(rest) = expression.trim().strip_prefix("s/") else {
        return false;
    };
    let characters: Vec<char> = rest.chars().collect();
    let mut slashes = 0;
    let mut last = 0;
    let mut index = 0;
    while index < characters.len() {
        match characters[index] {
            '\\' => index += 1,
            '/' => {
                slashes += 1;
                last = index;
            }
            _ => {}
        }
        index += 1;
    }
    let flags: String = characters[(last + 1).min(characters.len())..]
        .iter()
        .collect();
    slashes == 2 && regex!(r"^[gpimIM]*[1-9]?[gpimIM]*$").is_match(&flags)
}

/// The guard every expression must pass: it refuses whatever could write a
/// file or run a command, and every form it cannot read with certainty.
fn guard_refuses(expression: &str) -> bool {
    let text = expression.trim();
    if text.is_empty() {
        return false;
    }
    if !text.is_ascii() || text.contains(['{', '}', '\n']) {
        return true;
    }
    if let Some(hash) = text.find('#')
        && !(hash > 0 && text[..hash].ends_with('s'))
    {
        return true;
    }
    if text.starts_with('!')
        || regex!(r"[/0-9$]!").is_match(text)
        || regex!(r"[0-9]\s*~\s*[0-9]|,\s*~\s*[0-9]|\$\s*~\s*[0-9]").is_match(text)
        || text.starts_with(',')
        || regex!(r",\s*[+-]").is_match(text)
        || text.contains("s\\")
        || regex!(r"\\[|#%@]").is_match(text)
        || regex!(r"\\/.*[wW]").is_match(text)
        || regex!(r"/[^/]*\s+[wWeE]").is_match(text)
        || (text.starts_with("s/") && !regex!(r"^s/[^/]*/[^/]*/[^/]*$").is_match(text))
    {
        return true;
    }
    if regex!(r"^s.").is_match(text)
        && text.ends_with(['w', 'W', 'e', 'E'])
        && !closed_substitution_with_harmless_flags(text)
    {
        return true;
    }
    // A command that writes a file or runs a command, after any address.
    if regex!(
        r"^(?:[0-9]+|\$|/[^/]*/[IMim]*|[0-9]+,[0-9]+|[0-9]+,\$|/[^/]*/[IMim]*,/[^/]*/[IMim]*)?\s*[wW]\s*\S+"
    )
    .is_match(text)
        || regex!(
            r"^(?:[0-9]+|\$|/[^/]*/[IMim]*|[0-9]+,[0-9]+|[0-9]+,\$|/[^/]*/[IMim]*,/[^/]*/[IMim]*)?\s*e"
        )
        .is_match(text)
    {
        return true;
    }
    if substitution_flags(text).is_some_and(|flags| flags.contains(['w', 'W', 'e', 'E'])) {
        return true;
    }
    let characters: Vec<char> = text.chars().collect();
    let translates = characters
        .windows(2)
        .any(|pair| pair[0] == 'y' && pair[1] != '\\');
    translates && text.contains(['w', 'W', 'e', 'E'])
}

/// Whether a substitution with any delimiter is closed, with flags after
/// its last delimiter that hold none of `w`, `W`, `e`, `E`.
fn closed_substitution_with_harmless_flags(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let Some(&delimiter) = characters.get(1) else {
        return false;
    };
    if delimiter == '\\' {
        return false;
    }
    let later: Vec<usize> = characters
        .iter()
        .enumerate()
        .skip(2)
        .filter(|(_, c)| **c == delimiter)
        .map(|(index, _)| index)
        .collect();
    later.len() >= 2
        && later.last().is_some_and(|&last| {
            !characters[last + 1..]
                .iter()
                .any(|c| matches!(c, 'w' | 'W' | 'e' | 'E'))
        })
}

/// The flags of the first substitution in `text`: what follows its third
/// delimiter.
fn substitution_flags(text: &str) -> Option<String> {
    let characters: Vec<char> = text.chars().collect();
    for start in 0..characters.len() {
        if characters[start] != 's' {
            continue;
        }
        let Some(&delimiter) = characters.get(start + 1) else {
            continue;
        };
        if delimiter == '\\' {
            continue;
        }
        let find = |from: usize| {
            characters
                .iter()
                .enumerate()
                .skip(from)
                .find(|(_, c)| **c == delimiter)
                .map(|(index, _)| index)
        };
        if let Some(second) = find(start + 2)
            && let Some(third) = find(second + 1)
        {
            return Some(characters[third + 1..].iter().collect());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::read_only::words;

    /// Whether the text of a `sed` command passes its rule.
    fn sed(text: &str) -> bool {
        let words = words::of_text(text).expect("the text is one command");
        passes(text, &words[1..])
    }

    #[test]
    fn a_setting_in_front_and_glued_quoted_pieces_change_nothing() {
        assert!(sed("LC_ALL=C sed -n 1p a.txt"));
        assert!(sed("TZ=UTC sed 's/a/b/'"));
        assert!(sed("sed -n '1'p a.txt"));
        assert!(sed("sed -n 1p a'b'.txt"));
        assert!(!sed("LC_ALL=C sed 's/a/b/' a.txt"));
        assert!(!sed("sed -n '1p'a.txt"));
    }

    #[test]
    fn printing_lines_by_number_passes() {
        assert!(sed("sed -n '1p' a.txt"));
        assert!(sed("sed -n 1,2p a.txt"));
        assert!(sed("sed -n '1p;2p' a.txt b.txt"));
        assert!(sed("sed -nE 5p a.txt"));
        assert!(sed("sed --quiet p"));
    }

    #[test]
    fn printing_needs_silenced_output_and_plain_addresses() {
        assert!(!sed("sed '1p' a.txt"));
        assert!(!sed("sed -n '/x/p' a.txt"));
        assert!(!sed("sed -n '$p' a.txt"));
        assert!(!sed("sed -n '1d' a.txt"));
        assert!(!sed("sed -n -s 1p a.txt"));
        assert!(!sed("sed -n"));
    }

    #[test]
    fn a_substitution_passes_on_the_input_of_a_pipe_only() {
        assert!(sed("sed 's/a/b/'"));
        assert!(sed("sed -E 's/a+/b/g'"));
        assert!(sed("sed 's/a/b/2g'"));
        assert!(!sed("sed 's/a/b/' a.txt"));
        assert!(!sed("sed -n 's/a/b/'"));
    }

    #[test]
    fn an_expression_given_by_an_option_fits_neither_form() {
        assert!(sed("sed -n 5p a.txt"));
        assert!(!sed("sed -n -e 5p a.txt"));
        assert!(!sed("sed -n --expression=5p a.txt"));
        assert!(!sed("sed -e 's/a/b/'"));
    }

    #[test]
    fn a_substitution_takes_one_expression_and_harmless_flags() {
        assert!(!sed("sed 's/a/b/;s/c/d/'"));
        assert!(!sed("sed 's/a/b/w out.txt'"));
        assert!(!sed("sed 's/a/b/e'"));
        assert!(!sed("sed 's/a/b'"));
        assert!(!sed("sed 's|a|b|'"));
        assert!(!sed("sed 'y/abc/xyz/'"));
    }

    #[test]
    fn an_option_glued_to_a_writing_command_is_refused() {
        assert!(expressions(&["-n".to_string(), "1p".to_string()]).is_some());
        assert!(expressions(&["-ew".to_string(), "x".to_string()]).is_none());
        assert!(expressions(&["-we".to_string()]).is_none());
    }

    #[test]
    fn the_text_must_be_one_plain_command() {
        assert!(plain_command("sed -n '1p' a.txt"));
        assert!(plain_command("sed -n \"1p\" a.txt"));
        assert!(!plain_command("sed -n 1p a\\ b.txt"));
        assert!(!plain_command("sed -n 1p *.txt"));
        assert!(!plain_command("sed -n 1p `ls`"));
        assert!(!plain_command("sed -n 1p \"$a\""));
        assert!(!plain_command("sed -n 1p ${a}"));
        assert!(!plain_command("sed -n 1p $'a'"));
        assert!(!plain_command("sed -n 1p a{b,c}"));
        assert!(!plain_command("sed -n 1p 'a"));
        assert!(!plain_command("sed -n 1p a; ls"));
        assert!(plain_command("sed -n '1'p a.txt"));
        assert!(plain_command("sed -n 1p a\"b\".txt"));
        assert!(plain_command("s'e'd -n 1p a.txt"));
        assert!(plain_command("LC_ALL=C sed -n 1p a.txt"));
        assert!(plain_command("LC_ALL=C LANG=C sed -n 1p < a.txt"));
        assert!(!plain_command("sed -n 1p a\\"));
        assert!(!plain_command("sed -n 1p ~[x]"));
        assert!(!plain_command("sed -n 1p =ls"));
        assert!(!plain_command("sed -n 1p <1-5>"));
        assert!(plain_command("sed -n '1p' 'a{b,c}'"));
    }

    #[test]
    fn the_guard_refuses_what_writes_or_runs() {
        assert!(!guard_refuses("1p"));
        assert!(!guard_refuses("s/a/b/g"));
        assert!(guard_refuses("w out.txt"));
        assert!(guard_refuses("1w out.txt"));
        assert!(guard_refuses("/x/w out.txt"));
        assert!(guard_refuses("1,$w out.txt"));
        assert!(guard_refuses("e"));
        assert!(guard_refuses("1e ls"));
        assert!(guard_refuses("s/a/b/w out"));
        assert!(guard_refuses("s/a/b/e"));
        assert!(guard_refuses("s|a|b|e"));
        assert!(guard_refuses("y/abc/wxy/"));
    }

    #[test]
    fn the_guard_refuses_forms_it_cannot_read_with_certainty() {
        assert!(guard_refuses("1{p}"));
        assert!(guard_refuses("p\np"));
        assert!(guard_refuses("1p # x"));
        assert!(guard_refuses("1!p"));
        assert!(guard_refuses("!p"));
        assert!(guard_refuses("0~2p"));
        assert!(guard_refuses(",5p"));
        assert!(guard_refuses("1,+2p"));
        assert!(guard_refuses("s\\a\\b\\"));
        assert!(guard_refuses("s/a\\|b/c/"));
        assert!(guard_refuses("s/a/b/c/d"));
        assert!(guard_refuses("é"));
        assert!(!guard_refuses("s#a#b#"));
    }

    #[test]
    fn the_flags_of_a_substitution_follow_its_third_delimiter() {
        assert_eq!(substitution_flags("s/a/b/gw"), Some("gw".to_string()));
        assert_eq!(substitution_flags("1,2s|a|b|"), Some(String::new()));
        assert_eq!(substitution_flags("s/a/b"), None);
        assert_eq!(substitution_flags("p"), None);
    }
}
