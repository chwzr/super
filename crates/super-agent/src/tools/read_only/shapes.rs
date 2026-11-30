//! Declarations bash and zsh read differently. The shells evaluate some
//! operands of `export`, `declare`, `typeset`, `local`, `readonly` and
//! `unset` in ways the tree does not show: a subscript, an escape in the
//! name, a value an option makes them compute. Such a declaration is
//! refused over the whole tree before the walk, also where the declaring
//! word is reached behind a wrapper or in quotes; two more rules run over
//! the commands the walk collected.

use tree_sitter::Node;

use super::names::is_function_name;
use super::record::{Command, Refused};
use super::tree::{self, any_node, children};
use super::value::holds_brace_expansion;
use super::variables::is_name;

/// The words in front of a command that the check looks through to find a
/// declaring word.
const WRAPPERS: [&str; 8] = [
    "builtin",
    "command",
    "exec",
    "time",
    "coproc",
    "noglob",
    "nocorrect",
    "-",
];

/// The declaring words, those of zsh included.
const DECLARING: [&str; 9] = [
    "declare", "typeset", "local", "export", "readonly", "unset", "integer", "float", "private",
];

/// The letters of an option that change how a value is assigned, for
/// `export` and `readonly`, and for the other declaring words.
const EXPORT_ATTRIBUTES: [char; 10] = ['a', 'A', 'i', 'l', 'u', 'E', 'F', 'L', 'R', 'Z'];
const ATTRIBUTES: [char; 11] = ['n', 'i', 'a', 'l', 'u', 'A', 'E', 'F', 'L', 'R', 'Z'];

/// The word as an option: the text inside the quotes when the word is
/// nothing but a quoted option (`'-x'`, `"-x"`, `$'-x'`), the word without
/// its backslash when it starts with `\-` or `\+`, else the word.
fn flag_text(word: &str) -> &str {
    let quoted = regex!(r#"^\$?'([-+][^'"]*)'$"#)
        .captures(word)
        .or_else(|| regex!(r#"^\$?"([-+][^'"]*)"$"#).captures(word))
        .and_then(|found| found.get(1));
    if let Some(inside) = quoted {
        return inside.as_str();
    }
    match word.strip_prefix('\\') {
        Some(rest) if rest.starts_with(['-', '+']) => rest,
        _ => word,
    }
}

/// Whether the word is an option.
fn is_flag(word: &str) -> bool {
    flag_text(word).starts_with(['-', '+'])
}

/// The part of a word in front of its first `=` that stands outside square
/// brackets and outside quotes inside the word. A quote the word starts
/// with is passed over, and then only the other kind of quote opens a
/// quoted stretch. Without such an `=` it is the whole word.
fn name_part(word: &str) -> &str {
    let outer = word.chars().next().filter(|c| matches!(c, '\'' | '"'));
    let mut inner: Option<char> = None;
    let mut depth = 0_usize;
    for (at, character) in word.char_indices().skip(usize::from(outer.is_some())) {
        if let Some(open) = inner {
            if character == open {
                inner = None;
            }
            continue;
        }
        match character {
            '\'' | '"' if Some(character) != outer => inner = Some(character),
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '=' if depth == 0 => return &word[..at],
            _ => {}
        }
    }
    word
}

/// A word without its quotes and backslashes.
fn unquoted(word: &str) -> String {
    word.replace("$'", "'")
        .replace("$\"", "\"")
        .replace(['"', '\'', '\\'], "")
}

/// Whether `node` is `$'…'` or holds one.
fn holds_escape_string(node: Node<'_>) -> bool {
    any_node(node, &|inner| inner.kind() == "ansi_c_string")
}

/// Whether the name a word assigns or names is a plain one once the quote
/// around it, a backslash in front of it and a `+` after it are taken off.
/// After an option for functions the name of a function passes too.
fn plain_name(word: &str, for_functions: bool, for_readonly: bool) -> bool {
    let mut name = name_part(word);
    if let Some(quote) = word.chars().next().filter(|c| matches!(c, '\'' | '"')) {
        name = &name[1..];
        name = name.strip_suffix(quote).unwrap_or(name);
        // `readonly 'a[1]'=x`: the subscript inside the quotes is not part
        // of the name.
        if for_readonly
            && let Some(bracket) = word[1..].find('[')
            && word[bracket + 1..].contains(quote)
        {
            name = name.split('[').next().unwrap_or(name);
        }
    } else if let Some(rest) = name.strip_prefix('\\')
        && rest.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic())
    {
        name = rest;
    }
    let name = name.strip_suffix('+').unwrap_or(name);
    is_name(name) || (for_functions && is_function_name(name))
}

/// The text of `node` with every expansion in it replaced by `$_`: a
/// nested command, a command used as a file, arithmetic, `${…}` and
/// `$name`, each taken whole.
fn with_expansions_masked(node: Node<'_>, source: &str) -> String {
    fn ranges(node: Node<'_>, found: &mut Vec<(usize, usize)>) {
        if matches!(
            node.kind(),
            "command_substitution"
                | "process_substitution"
                | "arithmetic_expansion"
                | "expansion"
                | "simple_expansion"
        ) {
            found.push((node.start_byte(), node.end_byte()));
            return;
        }
        for part in children(node) {
            ranges(part, found);
        }
    }
    let mut found = Vec::new();
    ranges(node, &mut found);
    let mut masked = String::new();
    let mut at = node.start_byte();
    for (start, end) in found {
        masked.push_str(source.get(at..start).unwrap_or_default());
        masked.push_str("$_");
        at = end;
    }
    masked.push_str(source.get(at..node.end_byte()).unwrap_or_default());
    masked
}

/// `text` with the braces inside quotes, backticks and comments taken out
/// of sight, so that a test for a brace pattern sees only those the shell
/// would expand.
fn without_quoted_braces(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    let mut comment = false;
    let mut before = ' ';
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        let hidden = quote.is_some() || comment;
        if comment {
            comment = character != '\n';
        } else if let Some(open) = quote {
            if character == open {
                quote = None;
            }
        } else {
            match character {
                '\'' | '"' | '`' => quote = Some(character),
                '#' if before.is_whitespace() => comment = true,
                '\\' => {
                    // The character behind a backslash opens no quote.
                    plain.push(character);
                    if let Some(next) = characters.next() {
                        plain.push(next);
                        before = next;
                    }
                    continue;
                }
                _ => {}
            }
        }
        plain.push(if hidden && matches!(character, '{' | '}') {
            '_'
        } else {
            character
        });
        before = character;
    }
    plain
}

/// Whether the operand at `node` is a plain name, alone or with a value
/// the shell takes as it stands: no brace pattern, no `$'…'`, no value in
/// parentheses that is more than a list in an assignment.
pub(crate) fn plain_name_with_inert_value(
    node: Node<'_>,
    source: &str,
    for_functions: bool,
) -> bool {
    let text = tree::text(node, source);
    if node.kind() == "number" || (!text.is_empty() && text.chars().all(|c| c.is_ascii_digit())) {
        return true;
    }
    let masked = with_expansions_masked(node, source);
    if !matches!(node.kind(), "raw_string" | "string")
        && holds_brace_expansion(&without_quoted_braces(&masked))
    {
        return false;
    }
    let bare = masked.strip_prefix(['\'', '"']).unwrap_or(&masked);
    let (written, value) = match bare.split_once('=') {
        Some((written, value)) => (written, Some(value)),
        None => (bare, None),
    };
    let name = written.strip_suffix('+').unwrap_or(written);
    let name = name.strip_suffix(['\'', '"']).unwrap_or(name);
    if !(is_name(name) || (for_functions && is_function_name(name))) {
        return false;
    }
    let Some(value) = value else {
        return true;
    };
    // An array written out.
    let assigned = children(node)
        .into_iter()
        .skip(2)
        .find(|part| !matches!(part.kind(), "=" | "+="));
    if assigned.is_some_and(|part| part.kind() == "array") {
        return true;
    }
    if holds_escape_string(node) || regex!(r"\$'[\s\S]").is_match(text) {
        return false;
    }
    let opens_more = |inner: Node<'_>| {
        inner.kind() == "expansion" && {
            let mut plain = tree::text(inner, source).to_string();
            for opening in ["$((", "$(", "<(", ">("] {
                plain = plain.replace(opening, "");
            }
            plain.contains('(')
        }
    };
    if any_node(node, &opens_more) {
        return false;
    }
    let mut rest = value;
    loop {
        let shorter = ["$'", "$\"", "$_", "\\", "'", "\""]
            .iter()
            .find_map(|lead| rest.strip_prefix(lead));
        match shorter {
            Some(shorter) => rest = shorter,
            None => break,
        }
    }
    !rest.starts_with('(')
}

/// Whether every operand in `operands` is of a form nothing is evaluated
/// in, given the options in `flags`. With an option that makes the shell
/// compute (`i`, `E`, `F`) an operand must be `NAME=` and written numbers;
/// otherwise a name alone or `NAME=` and plain text.
fn inert<'a>(flags: &str, mut operands: impl Iterator<Item = &'a str>) -> bool {
    if flags.contains(['i', 'E', 'F']) {
        operands.all(|operand| {
            regex!(
                r#"^[A-Za-z_][A-Za-z0-9_.-]*=(?:[0-9+\-*/% ().]*|'[0-9+\-*/% ().]*'|"[0-9+\-*/% ().]*"|\([0-9+\-*/% ().\s]*\))$"#
            )
            .is_match(operand)
        })
    } else {
        operands.all(|operand| {
            regex!(
                r#"^[A-Za-z_][A-Za-z0-9_.-]*(?:\+?=(?:[A-Za-z0-9_./ -]*|'[A-Za-z0-9_./ -]*'|"[A-Za-z0-9_./ -]*"|\([A-Za-z0-9_\s./-]*\)))?$"#
            )
            .is_match(operand)
        })
    }
}

/// Whether nothing is evaluated in the operands of the declaration at
/// `node`.
pub(crate) fn inert_operands(node: Node<'_>, source: &str) -> bool {
    let texts: Vec<&str> = children(node)
        .into_iter()
        .map(|part| tree::text(part, source))
        .collect();
    let flags: String = texts
        .iter()
        .map(|text| flag_text(text))
        .filter(|flag| flag.starts_with(['-', '+']))
        .collect();
    inert(
        &flags,
        texts.iter().skip(1).copied().filter(|text| !is_flag(text)),
    )
}

/// The check over the whole tree, before the walk.
pub(crate) fn declarations(node: Node<'_>, source: &str) -> Result<(), Refused> {
    match node.kind() {
        "declaration_command" | "unset_command" => declaration(node, source)?,
        "command" => wrapped_declaration(node, source)?,
        _ => {}
    }
    for part in children(node) {
        declarations(part, source)?;
    }
    Ok(())
}

/// A declaration or an `unset` the grammar read as one.
fn declaration(node: Node<'_>, source: &str) -> Result<(), Refused> {
    let parts = children(node);
    let text = |part: &Node<'_>| tree::text(*part, source);
    let unset = node.kind() == "unset_command";
    let head = parts.first().map(text).unwrap_or_default();
    let flags: Vec<&str> = parts
        .iter()
        .map(|part| flag_text(text(part)))
        .filter(|flag| flag.starts_with(['-', '+']))
        .collect();
    if !unset {
        let letters: &[char] = if matches!(head, "export" | "readonly") {
            &EXPORT_ATTRIBUTES
        } else {
            &ATTRIBUTES
        };
        // An option that changes how a value is assigned, and an operand
        // the shell would then evaluate.
        if flags.iter().any(|flag| flag[1..].contains(letters)) && !inert_operands(node, source) {
            return Err(Refused);
        }
    }
    let for_functions = flags
        .iter()
        .any(|flag| regex!(r"^[-+][A-Za-z]*[fF]").is_match(flag));
    for (index, part) in parts.iter().enumerate() {
        let written = text(part);
        // An operand split over quoted pieces that touch.
        if index > 1
            && part.kind() != "variable_assignment"
            && parts[index - 1].end_byte() == part.start_byte()
        {
            return Err(Refused);
        }
        // An option written as `$'…'`.
        if index > 0
            && part.kind() == "ansi_c_string"
            && (written.starts_with("$'-") || written.starts_with("$'+"))
        {
            return Err(Refused);
        }
        if index == 0 || is_flag(written) {
            continue;
        }
        if part.kind() == "ansi_c_string" {
            return Err(Refused);
        }
        if matches!(head, "declare" | "typeset" | "local") {
            if !plain_name_with_inert_value(*part, source, for_functions) {
                return Err(Refused);
            }
            continue;
        }
        let name = name_part(written);
        let wide = unset || head == "export";
        let assigns = regex!(r#"^['"]?[A-Za-z_][A-Za-z0-9_]*="#).is_match(written);
        let after_first = |text: &'_ str| -> String { text.chars().skip(1).collect() };
        let word_like = matches!(
            part.kind(),
            "word" | "raw_string" | "concatenation" | "variable_name" | "number"
        );
        // A subscript or an escape the shell evaluates.
        let evaluated = match part.kind() {
            _ if word_like => {
                (wide && name.contains('['))
                    || after_first(if assigns { name } else { written }).contains('\\')
                    || (wide
                        && name
                            .strip_prefix(['\'', '"'])
                            .unwrap_or(name)
                            .starts_with('$')
                        && written.contains(['[', '`', '\'', '"']))
            }
            "string" => (if assigns { name } else { written }).contains('\\'),
            "variable_assignment" => name.contains(['\'', '\\']),
            _ => false,
        };
        if evaluated {
            return Err(Refused);
        }
        let named = match part.kind() {
            "variable_name" => is_name(written) || (for_functions && is_function_name(written)),
            "word" | "concatenation" | "raw_string" => {
                plain_name(written, for_functions, head == "readonly")
            }
            "string" if name != written => plain_name(written, for_functions, head == "readonly"),
            _ => true,
        };
        if !named {
            return Err(Refused);
        }
    }
    Ok(())
}

/// A command whose name is a declaring word the grammar did not read as
/// one: behind a wrapper (`command export …`), in quotes (`'export' …`),
/// or a declaring word of zsh (`integer`, `float`, `private`).
fn wrapped_declaration(node: Node<'_>, source: &str) -> Result<(), Refused> {
    let parts = children(node);
    let Some(at) = parts.iter().position(|part| part.kind() == "command_name") else {
        return Ok(());
    };
    let text = |part: &Node<'_>| tree::text(*part, source);
    let name = text(&parts[at]);
    let mut arguments = &parts[at + 1..];
    let not_a_flag = |part: &Node<'_>| !is_flag(text(part));
    // The name of the command written as `$'…'`.
    if holds_escape_string(parts[at]) && arguments.iter().any(not_a_flag) {
        return Err(Refused);
    }
    let mut word = unquoted(name);
    let mut wrapped = false;
    let mut looks_up = false;
    while WRAPPERS.contains(&word.as_str()) && !arguments.is_empty() {
        while let Some(first) = arguments.first() {
            let flag = flag_text(text(first));
            if !flag.starts_with('-') {
                break;
            }
            looks_up |= word == "command" && regex!(r"^-[pP]*[vV]$").is_match(flag);
            let takes_a_word = word == "exec" && regex!(r"^-[cl]*a$").is_match(flag);
            arguments = &arguments[1..];
            if takes_a_word && !arguments.is_empty() {
                arguments = &arguments[1..];
            }
        }
        if !looks_up
            && let Some((first, later)) = arguments.split_first()
            && holds_escape_string(*first)
            && later.iter().any(not_a_flag)
        {
            return Err(Refused);
        }
        word = arguments
            .first()
            .map(text)
            .map(unquoted)
            .unwrap_or_default();
        arguments = arguments.get(1..).unwrap_or_default();
        wrapped = true;
    }
    let declaring = DECLARING.contains(&word.as_str());
    if looks_up || !declaring || !(wrapped || name != unquoted(name) || DECLARING.contains(&name)) {
        return Ok(());
    }
    let word = word.as_str();
    let mut flags: String = arguments
        .iter()
        .map(|part| flag_text(text(part)))
        .filter(|flag| flag.starts_with(['-', '+']))
        .collect();
    let operands: Vec<Node<'_>> = arguments.iter().copied().filter(not_a_flag).collect();
    let for_functions = flags.contains(['f', 'F']);
    let computes = matches!(word, "integer" | "float");
    let attribute = computes
        || (matches!(word, "declare" | "typeset" | "local" | "private")
            && flags.contains(ATTRIBUTES))
        || (matches!(word, "export" | "readonly") && flags.contains(EXPORT_ATTRIBUTES));
    if computes {
        flags.push_str("-i");
    }
    if attribute && !inert(&flags, operands.iter().map(text)) {
        return Err(Refused);
    }
    let option_as_escape = |part: &Node<'_>| {
        part.kind() == "ansi_c_string"
            && (text(part).starts_with("$'-") || text(part).starts_with("$'+"))
    };
    if arguments.iter().any(option_as_escape) {
        return Err(Refused);
    }
    for operand in operands {
        let written = text(&operand);
        if matches!(
            word,
            "declare" | "typeset" | "local" | "integer" | "float" | "private"
        ) {
            if !plain_name_with_inert_value(operand, source, for_functions) {
                return Err(Refused);
            }
            continue;
        }
        // `export`, `readonly` and `unset`.
        let name = name_part(written);
        let bare = name.strip_prefix(['\'', '"']).unwrap_or(name);
        let bare = bare.strip_suffix(['\'', '"']).unwrap_or(bare);
        let needs_a_plain_name = matches!(operand.kind(), "word" | "concatenation" | "raw_string")
            || (operand.kind() == "string" && name != written);
        if operand.kind() == "ansi_c_string"
            || bare.contains(['\\', '\'', '"'])
            || (word != "readonly" && name.contains('['))
            || name
                .strip_prefix(['\'', '"'])
                .unwrap_or(name)
                .starts_with('$')
            || (needs_a_plain_name && !plain_name(written, for_functions, word == "readonly"))
        {
            return Err(Refused);
        }
    }
    Ok(())
}

/// The rules over the commands the walk collected. `stat` with an option
/// that makes zsh store into a variable is refused. So is a declaration
/// bash and zsh carry out differently, unless it is the last command of a
/// line without a loop, where nothing after it can read what it did.
pub(crate) fn collected(commands: &[Command], has_loop: bool) -> Result<(), Refused> {
    for (index, command) in commands.iter().enumerate() {
        let Some((name, arguments)) = command.argv.split_first() else {
            continue;
        };
        if name == "stat"
            && arguments
                .iter()
                .any(|word| regex!(r"^-[gnNolLtTrs]*[AH]").is_match(word))
        {
            return Err(Refused);
        }
        let last = index + 1 == commands.len() && !has_loop;
        if !last && carried_out_differently(name, arguments) {
            return Err(Refused);
        }
    }
    Ok(())
}

/// A `local` with an assignment, which assigns nothing in bash outside a
/// function, and an `export` or `readonly` that gives a name the array
/// attribute.
fn carried_out_differently(name: &str, arguments: &[String]) -> bool {
    let mut operands = arguments
        .iter()
        .filter(|word| !word.starts_with(['-', '+']));
    match name {
        "local" => operands.any(|operand| operand.contains('=')),
        "export" | "readonly" => {
            operands.next().is_some()
                && arguments.iter().any(|word| {
                    word.starts_with(['-', '+'])
                        && !word[1..].contains(['i', 'E', 'F'])
                        && word[1..].contains(['a', 'A'])
                })
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passes(line: &str) -> bool {
        let parsed = tree::parse(line).expect("the line parses");
        declarations(parsed.root_node(), line).is_ok()
    }

    /// The test on the first operand of `declare <operand>`.
    fn inert_value(operand: &str, for_functions: bool) -> bool {
        let line = format!("declare {operand}");
        let parsed = tree::parse(&line).expect("the line parses");
        let declaration = children(parsed.root_node())[0];
        assert_eq!(declaration.kind(), "declaration_command");
        plain_name_with_inert_value(children(declaration)[1], &line, for_functions)
    }

    fn list(words: &str) -> Vec<String> {
        words.split_whitespace().map(str::to_string).collect()
    }

    fn command(words: &str) -> Command {
        Command {
            argv: list(words),
            ..Command::default()
        }
    }

    #[test]
    fn a_quoted_option_counts_as_an_option() {
        assert_eq!(flag_text("'-x'"), "-x");
        assert_eq!(flag_text("\"+x\""), "+x");
        assert_eq!(flag_text("$'-x'"), "-x");
        assert_eq!(flag_text("\\-x"), "-x");
        assert_eq!(flag_text("'-x'y"), "'-x'y");
        assert_eq!(flag_text("'x'"), "'x'");
        assert!(is_flag("-r"));
        assert!(is_flag("'+r'"));
        assert!(!is_flag("A=-r"));
    }

    #[test]
    fn the_name_part_ends_at_the_first_equals_outside_brackets_and_quotes() {
        assert_eq!(name_part("A=1"), "A");
        assert_eq!(name_part("A"), "A");
        assert_eq!(name_part("a[x=1]=2"), "a[x=1]");
        assert_eq!(name_part("a'='b=c"), "a'='b");
        assert_eq!(name_part("'A=1'"), "'A");
        assert_eq!(name_part("'a\"=\"b=c'"), "'a\"=\"b");
        assert_eq!(name_part("\"a=b'c\""), "\"a");
        // The other kind of quote opens a stretch that hides an `=`.
        assert_eq!(name_part("\"a'b=c\""), "\"a'b=c\"");
    }

    #[test]
    fn a_word_loses_its_quotes_and_backslashes() {
        assert_eq!(unquoted("'ex'\"po\"\\rt"), "export");
        assert_eq!(unquoted("$'export'"), "export");
    }

    #[test]
    fn a_plain_name_may_be_quoted_escaped_or_appended_to() {
        assert!(plain_name("A=1", false, false));
        assert!(plain_name("'A'=1", false, false));
        assert!(plain_name("'A=1'", false, false));
        assert!(plain_name("\\A=1", false, false));
        assert!(plain_name("A+=1", false, false));
        assert!(!plain_name("a[1]=2", false, false));
        assert!(!plain_name("'a b'", false, false));
        assert!(!plain_name("a.b", false, false));
        assert!(plain_name("a.b", true, false));
        // `readonly` takes a subscript inside the quotes.
        assert!(plain_name("'a[1]'=2", false, true));
        assert!(!plain_name("'a[1]'=2", false, false));
    }

    #[test]
    fn an_operand_with_a_value_the_shell_takes_as_it_stands_is_inert() {
        assert!(inert_value("x", false));
        assert!(inert_value("x=1", false));
        assert!(inert_value("x=\"a b\"", false));
        assert!(inert_value("'x=a'", false));
        assert!(inert_value("x=$(ls)", false));
        assert!(inert_value("x=(a b)", false));
        assert!(inert_value("42", false));
        assert!(inert_value("fn.name", true));
        assert!(!inert_value("fn.name", false));
    }

    #[test]
    fn an_operand_the_shell_expands_or_evaluates_is_not_inert() {
        assert!(!inert_value("'x'{a,b}", false));
        assert!(!inert_value("'x{a,b}'", false));
        assert!(!inert_value("x=$'a'", false));
        assert!(!inert_value("x=${y:-(a)}", false));
        assert!(!inert_value("\"x=(a)\"", false));
        assert!(!inert_value("x=\"(a)\"", false));
        assert!(!inert_value("'a b'", false));
        assert!(!inert_value("a[1]=2", false));
    }

    #[test]
    fn braces_in_quotes_and_comments_are_no_pattern() {
        assert_eq!(without_quoted_braces("a{b,c}"), "a{b,c}");
        assert_eq!(
            without_quoted_braces("'{a,b}' \"{c}\" `{d}`"),
            "'_a,b_' \"_c_\" `_d_`"
        );
        assert_eq!(without_quoted_braces("x # {a,b}\n{c}"), "x # _a,b_\n{c}");
        assert_eq!(without_quoted_braces("a\\\"{b}"), "a\\\"{b}");
    }

    #[test]
    fn operands_are_inert_when_nothing_in_them_is_evaluated() {
        assert!(inert(
            "-x",
            ["A", "B=c/d.e", "C+='a b'", "D=(a b)"].into_iter()
        ));
        assert!(!inert("-x", ["A=$b"].into_iter()));
        assert!(!inert("-x", ["a[1]=2"].into_iter()));
        assert!(inert("-i", ["A=1+2", "B='(3 * 4)'", "C=(1 2)"].into_iter()));
        assert!(!inert("-i", ["A"].into_iter()));
        assert!(!inert("-i", ["A=b"].into_iter()));
        assert!(!inert("-i", ["A=a[1]"].into_iter()));
    }

    #[test]
    fn a_plain_declaration_passes() {
        assert!(passes("export A=1 B"));
        assert!(passes("declare -r X=1"));
        assert!(passes("local x=\"a b\""));
        assert!(passes("readonly 'a[1]'=2"));
        assert!(passes("unset -v X Y"));
        assert!(passes("unset -f fn"));
        assert!(passes("ls -la"));
    }

    #[test]
    fn an_option_that_changes_assignment_needs_inert_operands() {
        assert!(passes("declare -i x=1+1"));
        assert!(!passes("declare -i x=a[1]"));
        assert!(!passes("typeset -n x=\"$y\""));
        assert!(passes("declare -r x=\"$y\""));
        assert!(passes("export -a x"));
        assert!(!passes("export -a 'x=y'"));
        assert!(!passes("readonly '-a' x=$y"));
    }

    #[test]
    fn an_operand_split_over_quoted_pieces_is_refused() {
        assert!(!passes("export A\"B\"=1"));
        assert!(!passes("unset a[1]"));
    }

    #[test]
    fn an_option_or_an_operand_written_as_an_escape_string_is_refused() {
        assert!(!passes("export $'-p'"));
        assert!(!passes("export $'A'"));
        assert!(!passes("unset $'X'"));
        assert!(!passes("declare $'x'"));
    }

    #[test]
    fn a_declaration_with_scope_takes_plain_names_with_inert_values() {
        assert!(!passes("declare 'a b'"));
        assert!(!passes("local x=$'a'"));
        assert!(!passes("typeset x{a,b}=1"));
        assert!(passes("declare -f fn.name"));
        assert!(!passes("declare fn.name"));
    }

    #[test]
    fn a_subscript_or_an_escape_in_an_exported_name_is_refused() {
        assert!(!passes("export 'a[1]=2'"));
        assert!(!passes("unset 'a[1]'"));
        assert!(!passes("export A\\B=1"));
        assert!(!passes("export 'A\\B'"));
        assert!(!passes("export \"A\\B=1\""));
        assert!(!passes("export \"a\\b\""));
        assert!(!passes("readonly a.b"));
        assert!(!passes("export \"a b=1\""));
        assert!(passes("export \"a b\""));
        assert!(passes("export \"A=1\""));
    }

    #[test]
    fn a_declaring_word_behind_a_wrapper_or_in_quotes_is_checked_too() {
        assert!(passes("command export A=1"));
        assert!(passes("'export' A=1"));
        assert!(passes("command ls 'a[1]'"));
        assert!(!passes("command export 'a[1]=2'"));
        assert!(!passes("'export' 'a b=1'"));
        assert!(!passes("\\export A\\B=1"));
        assert!(!passes("builtin command unset 'a[1]'"));
        assert!(!passes("exec -a x export '$a[1]'"));
        assert!(passes("command readonly 'a[1]=2'"));
        // A lookup declares nothing.
        assert!(passes("command -v export 'a[1]=2'"));
        // A declaring word that is not behind a wrapper and not in quotes
        // is the grammar's own node.
        assert!(passes("echo export 'a[1]=2'"));
    }

    #[test]
    fn a_wrapped_declaration_that_computes_needs_inert_operands() {
        assert!(passes("integer x=1+1"));
        assert!(!passes("integer x=a[1]"));
        assert!(!passes("float x=$y"));
        assert!(passes("command declare -r x=a"));
        assert!(!passes("command declare -i x=a[1]"));
        assert!(!passes("builtin typeset 'a b'"));
        assert!(!passes("command local x=$'a'"));
        assert!(!passes("command export $'-p' x"));
    }

    #[test]
    fn a_command_named_by_an_escape_string_with_operands_is_refused() {
        assert!(!passes("$'export' A=1"));
        assert!(passes("$'ls' -la"));
        assert!(!passes("command $'export' A=1"));
        assert!(passes("command -v $'export' A=1"));
    }

    #[test]
    fn stat_with_an_option_that_stores_into_a_variable_is_refused() {
        assert!(collected(&[command("stat -L a.txt")], false).is_ok());
        assert!(collected(&[command("stat --zzqq-unknown x")], false).is_ok());
        assert_eq!(
            collected(&[command("stat -A x a.txt")], false),
            Err(Refused)
        );
        assert_eq!(
            collected(&[command("stat -LH x a.txt")], false),
            Err(Refused)
        );
    }

    #[test]
    fn a_declaration_the_shells_carry_out_differently_is_refused_unless_it_is_last() {
        let local = command("local ZZQ=1");
        let ls = command("ls");
        assert!(collected(&[ls.clone(), local.clone()], false).is_ok());
        assert_eq!(collected(&[local.clone(), ls.clone()], false), Err(Refused));
        // In a line with a loop the last command may run again.
        assert_eq!(collected(&[ls.clone(), local], true), Err(Refused));
        assert!(collected(&[command("local ZZQ"), ls.clone()], false).is_ok());
        assert_eq!(
            collected(&[command("readonly -a ZZQ"), ls.clone()], false),
            Err(Refused)
        );
        assert!(collected(&[command("export -p"), ls.clone()], false).is_ok());
        assert!(collected(&[command("export -ia ZZQ"), ls], false).is_ok());
    }
}
