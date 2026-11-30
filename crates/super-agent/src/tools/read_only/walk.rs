//! The walk over the tree of a line. It collects every single command and
//! refuses every shape it cannot follow.
//!
//! This is the first walk: plain commands joined by `;`, `&&`, `||`, a pipe
//! and a line break, with plain words and quoted text as arguments, settings
//! in front of a command, and redirects to and from a file. Every other
//! shape is refused, so a line that holds one is not read-only yet.

use tree_sitter::Node;

use super::raw;
use super::record::{Analysis, Command, Redirect, Refused, Setting, Walked, holds_placeholder};
use super::scan;
use super::tree::{self, any_node, children};
use super::value;

/// The tokens between the statements of a line, a list and a pipeline.
const SEPARATORS: [&str; 7] = ["&&", "||", "|", ";", "&", "|&", "\n"];

/// The operators of a redirect to or from a file.
const REDIRECT_OPERATORS: [&str; 9] = [">", ">>", "<", ">&", "<&", ">|", "&>", "&>>", "<<<"];

/// The names of the variables the shell reads as numbers: what is assigned
/// to one of them is evaluated.
pub(crate) const NUMBER_VARIABLES: [&str; 42] = [
    "RANDOM",
    "SECONDS",
    "LINENO",
    "OPTIND",
    "MAILCHECK",
    "HISTCMD",
    "SRANDOM",
    "EPOCHSECONDS",
    "EPOCHREALTIME",
    "BASHPID",
    "BASH_MONOSECONDS",
    "BASH_TRAPSIG",
    "COLUMNS",
    "LINES",
    "SHLVL",
    "ERRNO",
    "TMOUT",
    "HISTSIZE",
    "SAVEHIST",
    "TRY_BLOCK_ERROR",
    "TRY_BLOCK_INTERRUPT",
    "KEYTIMEOUT",
    "LISTMAX",
    "LOGCHECK",
    "PERIOD",
    "FUNCNEST",
    "UID",
    "EUID",
    "GID",
    "EGID",
    "REPORTTIME",
    "REPORTMEMORY",
    "DIRSTACKSIZE",
    "BAUD",
    "ZLE_RPROMPT_INDENT",
    "MBEGIN",
    "MEND",
    "PPID",
    "ARGC",
    "ZSH_SUBSHELL",
    "TTYIDLE",
    "status",
];

/// The walk over one line.
pub(crate) struct Walk<'source> {
    source: &'source str,
    /// The commands collected so far, in order.
    commands: Vec<Command>,
    /// The names the line assigns on their own.
    names: Vec<String>,
}

/// Walks the tree of `source` from its root.
pub(crate) fn walk(root: Node<'_>, source: &str) -> Walked {
    if raw::refused(source) || root.has_error() {
        return Err(Refused);
    }
    let mut walk = Walk {
        source,
        commands: Vec::new(),
        names: Vec::new(),
    };
    walk.statement(root, true)?;
    let has_loop = any_node(root, &|node| {
        matches!(node.kind(), "for_statement" | "while_statement")
    });
    Ok(Analysis {
        commands: walk.commands,
        bare_assignment_names: walk.names,
        has_loop,
        ..Analysis::default()
    })
}

impl Walk<'_> {
    fn text(&self, node: Node<'_>) -> &str {
        tree::text(node, self.source)
    }

    /// One statement, by the type of its node.
    fn statement(&mut self, node: Node<'_>, and_chain: bool) -> Result<(), Refused> {
        match node.kind() {
            "command" => {
                let first = self.commands.len();
                self.command(node)?;
                if and_chain {
                    for command in &mut self.commands[first..] {
                        command.and_chain_operand = true;
                    }
                }
                Ok(())
            }
            "redirected_statement" => self.redirected(node, and_chain),
            "comment" => Ok(()),
            "program" | "list" | "pipeline" => self.sequence(node, and_chain),
            _ => Err(Refused),
        }
    }

    /// A line, a list or a pipeline: its statements in order.
    fn sequence(&mut self, node: Node<'_>, and_chain: bool) -> Result<(), Refused> {
        let parts = children(node);
        let passes_on = and_chain
            && match node.kind() {
                "program" => parts.iter().filter(|part| part.kind() != "comment").count() == 1,
                "list" => parts
                    .iter()
                    .filter(|part| SEPARATORS.contains(&part.kind()))
                    .all(|part| part.kind() == "&&"),
                _ => false,
            };
        let first = self.commands.len();
        for part in parts {
            if !SEPARATORS.contains(&part.kind()) {
                self.statement(part, passes_on)?;
            }
        }
        if node.kind() == "pipeline" && self.commands.len() == first {
            self.commands.push(Command::stand_in(self.text(node)));
        }
        Ok(())
    }

    /// A statement with redirects: the records of its body, with the
    /// redirects on the last of them.
    fn redirected(&mut self, node: Node<'_>, and_chain: bool) -> Result<(), Refused> {
        let mut redirects = Vec::new();
        let mut body = None;
        for part in children(node) {
            match part.kind() {
                "file_redirect" => redirects.push(part),
                "command" | "pipeline" | "list" => body = Some(part),
                _ => return Err(Refused),
            }
        }
        let first = self.commands.len();
        if let Some(body) = body {
            self.statement(body, and_chain)?;
        }
        let mut records = Vec::new();
        for redirect in redirects {
            records.push(self.redirect(redirect)?);
        }
        if self.commands.len() > first
            && let Some(last) = self.commands.last_mut()
        {
            last.redirects.extend(records);
        } else {
            let text = self.text(node).to_string();
            self.commands.push(Command {
                redirects: records,
                unquoted_pattern: scan::unquoted_pattern(&text),
                words_as_written: true,
                text,
                ..Command::default()
            });
        }
        Ok(())
    }

    /// One redirect to or from a file.
    fn redirect(&mut self, node: Node<'_>) -> Result<Redirect, Refused> {
        self.redirect_shape(node)?;
        let mut descriptor = None;
        let mut op: Option<&str> = None;
        let mut target: Option<String> = None;
        for part in children(node) {
            let text = self.text(part);
            match part.kind() {
                "file_descriptor" => descriptor = text.parse().ok(),
                "variable_name" | ">&-" | "<&-" => return Err(Refused),
                kind if REDIRECT_OPERATORS.contains(&kind) => op = Some(kind),
                kind => {
                    if target.is_some() {
                        return Err(Refused);
                    }
                    if matches!(op, Some(">&" | "<&")) && text.starts_with('-') {
                        return Err(Refused);
                    }
                    target = Some(match kind {
                        "word" | "number" => {
                            if part.child_count() > 0
                                || value::holds_brace_expansion(text)
                                || value::holds_escaped_brace(text)
                                || value::holds_unescaped(text, &['`', '$'])
                            {
                                return Err(Refused);
                            }
                            tree::without_backslashes(&text.replace("\\\n", ""))
                        }
                        "raw_string" => value::raw_string(text),
                        "string" => value::double_quoted(part, self.source)?,
                        "concatenation" => {
                            let joined = value::of(part, self.source)?;
                            if value::holds_unescaped(text, &['`', '$']) {
                                return Err(Refused);
                            }
                            joined
                        }
                        _ => return Err(Refused),
                    });
                }
            }
        }
        let (Some(op), Some(target)) = (op, target) else {
            return Err(Refused);
        };
        let plain = |character: char| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '/' | '_' | '-')
        };
        if holds_placeholder(&target)
            || target.contains('\n')
            || target.starts_with(['!', '='])
            || (matches!(op, ">&" | "<&") && target.starts_with('-'))
            || (op == ">&" && !target.chars().all(plain))
        {
            return Err(Refused);
        }
        Ok(Redirect {
            op: op.to_string(),
            target,
            descriptor,
            target_as_written: true,
        })
    }

    /// The shape of a redirect: every byte belongs to a child, and one
    /// target only. Bytes the parser dropped and words a redirect swallowed
    /// are refused.
    fn redirect_shape(&self, node: Node<'_>) -> Result<(), Refused> {
        let blank = |from: usize, to: usize| {
            self.source.get(from..to).is_some_and(|gap| {
                gap.replace("\\\n", "")
                    .chars()
                    .all(|c| c == ' ' || c == '\t')
            })
        };
        let mut end: Option<usize> = None;
        let mut op: Option<&str> = None;
        let mut targets = 0;
        for part in children(node) {
            if let Some(end) = end
                && !blank(end, part.start_byte())
            {
                return Err(Refused);
            }
            end = Some(part.end_byte());
            match part.kind() {
                "variable_name" => return Err(Refused),
                "file_descriptor" => {}
                kind @ (">&-" | "<&-") => op = Some(kind),
                kind if REDIRECT_OPERATORS.contains(&kind) => op = Some(kind),
                _ => {
                    if matches!(op, Some(">&" | "<&")) && self.text(part).starts_with('-') {
                        return Err(Refused);
                    }
                    if matches!(op, Some(">&-" | "<&-")) {
                        return Err(Refused);
                    }
                    targets += 1;
                    op = None;
                }
            }
        }
        if let Some(end) = end
            && !blank(end, node.end_byte())
        {
            return Err(Refused);
        }
        if targets > 1 {
            return Err(Refused);
        }
        Ok(())
    }

    /// One simple command: its settings, its words and its redirects.
    fn command(&mut self, node: Node<'_>) -> Result<(), Refused> {
        let mut command = Command {
            words_as_written: true,
            ..Command::default()
        };
        let mut patterns = Vec::new();
        for part in children(node) {
            match part.kind() {
                "variable_assignment" => command.settings.push(self.setting(part)?),
                "command_name" => {
                    let name = children(part).first().copied().unwrap_or(part);
                    command.argv.push(value::of(name, self.source)?);
                    patterns.push(self.word_pattern(name));
                }
                "word" | "number" | "raw_string" | "string" | "concatenation" => {
                    command.argv.push(value::of(part, self.source)?);
                    patterns.push(self.word_pattern(part));
                }
                "file_redirect" => {
                    let redirect = self.redirect(part)?;
                    command.redirects.push(redirect);
                }
                _ => return Err(Refused),
            }
        }
        let text = self.text(node);
        command.text = if needs_rebuilding(text) {
            rebuilt(&command)
        } else {
            text.to_string()
        };
        command.unquoted_pattern = scan::unquoted_pattern(text);
        command.word_patterns = Some(patterns);
        self.commands.push(command);
        Ok(())
    }

    /// A setting in front of a command: its name, its value, and whether it
    /// is written `NAME+=value`.
    fn setting(&mut self, node: Node<'_>) -> Result<Setting, Refused> {
        let mut name = None;
        let mut append = false;
        let mut text = String::new();
        for part in children(node) {
            match part.kind() {
                "variable_name" => name = Some(self.text(part).to_string()),
                "=" => {}
                "+=" => append = true,
                _ => text = value::of(part, self.source)?,
            }
        }
        let name = name.ok_or(Refused)?;
        let plain_name = name.chars().enumerate().all(|(index, c)| {
            c == '_' || c.is_ascii_alphabetic() || (index > 0 && c.is_ascii_digit())
        });
        if name.is_empty() || !plain_name || name == "IFS" || text.contains('~') {
            return Err(Refused);
        }
        if matches!(name.as_str(), "PS4" | "PROMPT4") {
            let harmless = |c: char| {
                c.is_ascii_alphanumeric()
                    || matches!(c, ' ' | '_' | '+' | ':' | '.' | '/' | '=' | '[' | ']' | '-')
            };
            if append
                || holds_placeholder(&text)
                || !without_braced_names(&text).chars().all(harmless)
            {
                return Err(Refused);
            }
        }
        if NUMBER_VARIABLES.contains(&name.as_str()) && !plain_number(&text) {
            return Err(Refused);
        }
        Ok(Setting {
            name,
            value: text,
            append,
        })
    }

    /// Whether the node of one word holds a file pattern outside quotes.
    fn word_pattern(&self, node: Node<'_>) -> bool {
        scan::unquoted_pattern(self.text(node)) || self.can_expand(node)
    }

    /// Whether the shell may expand the word of this node into file names,
    /// judged by the node's type.
    fn can_expand(&self, node: Node<'_>) -> bool {
        match node.kind() {
            "word" | "number" => value::holds_unescaped(self.text(node), &['*', '?', '[']),
            "string" | "raw_string" | "simple_expansion" | "arithmetic_expansion" => false,
            "concatenation" => children(node).into_iter().any(|part| self.can_expand(part)),
            _ => true,
        }
    }
}

/// A value the shell takes as a number without evaluating anything: `0`, or
/// up to eighteen digits that do not start with `0`.
fn plain_number(value: &str) -> bool {
    value == "0"
        || (!value.is_empty()
            && value.len() <= 18
            && !value.starts_with('0')
            && value.chars().all(|c| c.is_ascii_digit()))
}

/// `text` with every `${NAME}` taken out.
fn without_braced_names(text: &str) -> String {
    let mut rest = text;
    let mut plain = String::new();
    while let Some(start) = rest.find("${") {
        let inner = &rest[start + 2..];
        let name = inner
            .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
            .unwrap_or(inner.len());
        let named = name > 0
            && !inner.starts_with(|c: char| c.is_ascii_digit())
            && inner[name..].starts_with('}');
        if named {
            plain.push_str(&rest[..start]);
            rest = &inner[name + 1..];
        } else {
            plain.push_str(&rest[..start + 2]);
            rest = inner;
        }
    }
    plain.push_str(rest);
    plain
}

/// A command's text is put together again when it holds a `$` in front of a
/// letter or `_`, or a line break.
fn needs_rebuilding(text: &str) -> bool {
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\n' {
            return true;
        }
        if character == '$'
            && characters
                .peek()
                .is_some_and(|next| *next == '_' || next.is_ascii_alphabetic())
        {
            return true;
        }
    }
    false
}

/// The text of a command from its record: each setting, then each word,
/// with one blank between them and quotes where the shell needs them.
fn rebuilt(command: &Command) -> String {
    let mut pieces = Vec::new();
    for setting in &command.settings {
        let sign = if setting.append { "+=" } else { "=" };
        pieces.push(format!(
            "{}{sign}{}",
            setting.name,
            quoted(&setting.value, false)
        ));
    }
    for (index, word) in command.argv.iter().enumerate() {
        pieces.push(quoted(word, index == 0));
    }
    pieces.join(" ")
}

/// A word in single quotes where it is empty, holds a character the shell
/// reads, or is the first word and holds `=`.
fn quoted(word: &str, first: bool) -> String {
    let special = |c: char| {
        matches!(
            c,
            '"' | '\''
                | '\\'
                | ' '
                | '\t'
                | '\n'
                | '$'
                | '`'
                | ';'
                | '|'
                | '&'
                | '<'
                | '>'
                | '('
                | ')'
                | '{'
                | '}'
                | '#'
        )
    };
    if word.is_empty() || word.contains(special) || (first && word.contains('=')) {
        format!("'{}'", word.replace('\'', r"'\''"))
    } else {
        word.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walked(line: &str) -> Walked {
        let tree = tree::parse(line).expect("the line parses");
        walk(tree.root_node(), line)
    }

    fn commands(line: &str) -> Vec<Command> {
        walked(line).expect("the walk follows the line").commands
    }

    fn argv(line: &str) -> Vec<Vec<String>> {
        commands(line)
            .into_iter()
            .map(|command| command.argv)
            .collect()
    }

    #[test]
    fn joined_commands_are_collected_in_order() {
        assert_eq!(
            argv("cat a.txt && wc -l b.txt; ls | head -3 || true\nid"),
            vec![
                vec!["cat", "a.txt"],
                vec!["wc", "-l", "b.txt"],
                vec!["ls"],
                vec!["head", "-3"],
                vec!["true"],
                vec!["id"],
            ]
        );
    }

    #[test]
    fn a_shape_the_walk_does_not_know_is_refused() {
        assert_eq!(walked("for f in a b; do ls; done"), Err(Refused));
        assert_eq!(walked("echo $HOME"), Err(Refused));
        assert_eq!(walked("(ls)"), Err(Refused));
        assert_eq!(walked("X=1"), Err(Refused));
    }

    #[test]
    fn a_line_that_does_not_parse_is_refused() {
        assert!(walked("ls 'a b'").is_ok());
        assert_eq!(walked("ls 'a"), Err(Refused));
        assert_eq!(walked("ls &&"), Err(Refused));
    }

    #[test]
    fn a_shape_of_the_line_as_written_is_refused() {
        assert!(walked("echo 'a b'").is_ok());
        assert_eq!(walked(r"echo a\ b"), Err(Refused));
        assert_eq!(walked("ls =ls"), Err(Refused));
    }

    #[test]
    fn words_come_without_their_quotes() {
        assert_eq!(
            argv(r#"echo "a b" 'c d' x\"y --format="%H""#),
            vec![vec!["echo", "a b", "c d", "x\"y", "--format=%H"]]
        );
    }

    #[test]
    fn a_command_keeps_its_text() {
        let found = commands("ls -la | grep 'a b'");
        assert_eq!(found[0].text, "ls -la");
        assert_eq!(found[1].text, "grep 'a b'");
    }

    #[test]
    fn a_text_with_a_dollar_name_or_a_line_break_is_put_together_again() {
        assert_eq!(commands("echo '$HOME' a")[0].text, "echo '$HOME' a");
        assert_eq!(commands("echo \"a\nb\"")[0].text, "echo 'a\nb'");
        assert_eq!(commands("echo 'it''s'")[0].text, "echo 'it''s'");
        assert!(needs_rebuilding("echo $a"));
        assert!(!needs_rebuilding("echo $1 a$"));
        assert_eq!(quoted("it's", false), r"'it'\''s'");
        assert_eq!(quoted("a=b", true), "'a=b'");
        assert_eq!(quoted("a=b", false), "a=b");
        assert_eq!(quoted("", false), "''");
    }

    #[test]
    fn settings_in_front_of_a_command_are_recorded() {
        let found = commands("LC_ALL=C TZ+=x sort a.txt");
        assert_eq!(found[0].argv, vec!["sort", "a.txt"]);
        assert_eq!(
            found[0].settings,
            vec![
                Setting {
                    name: "LC_ALL".to_string(),
                    value: "C".to_string(),
                    append: false
                },
                Setting {
                    name: "TZ".to_string(),
                    value: "x".to_string(),
                    append: true
                },
            ]
        );
    }

    #[test]
    fn a_setting_the_shell_evaluates_is_refused() {
        assert!(walked("LINES=5 ls").is_ok());
        assert_eq!(walked("LINES=05 ls"), Err(Refused));
        assert_eq!(walked("IFS=: ls"), Err(Refused));
        assert_eq!(walked("TZ=~ ls"), Err(Refused));
    }

    #[test]
    fn redirects_go_to_the_last_command_of_their_statement() {
        let found = commands("ls | wc 2>/dev/null >&2 < a.txt");
        assert!(found[0].redirects.is_empty());
        let redirect = |op: &str, target: &str, descriptor: Option<u32>| Redirect {
            op: op.to_string(),
            target: target.to_string(),
            descriptor,
            target_as_written: true,
        };
        assert_eq!(
            found[1].redirects,
            vec![
                redirect(">", "/dev/null", Some(2)),
                redirect(">&", "2", None),
                redirect("<", "a.txt", None),
            ]
        );
    }

    #[test]
    fn a_redirect_alone_is_a_record_without_words() {
        let found = commands("> out.txt");
        assert!(found[0].argv.is_empty());
        assert_eq!(found[0].redirects[0].target, "out.txt");
        assert_eq!(found[0].text, "> out.txt");
    }

    #[test]
    fn a_redirect_that_swallows_a_word_is_refused() {
        assert!(walked("cat < a.txt").is_ok());
        assert_eq!(walked("cat < a.txt b.txt"), Err(Refused));
        assert_eq!(walked("cat > $HOME/x"), Err(Refused));
        assert_eq!(walked("ls >&-"), Err(Refused));
    }

    #[test]
    fn each_word_knows_whether_it_holds_a_pattern_outside_quotes() {
        let found = commands("ls *.txt '*.rs' a\\*b \"?\" [ab]c");
        assert_eq!(
            found[0].word_patterns,
            Some(vec![false, true, false, false, false, true])
        );
        assert!(found[0].unquoted_pattern);
    }

    #[test]
    fn only_a_chain_of_and_marks_its_operands() {
        assert!(
            commands("ls && id")
                .iter()
                .all(|command| command.and_chain_operand)
        );
        assert!(
            commands("ls || id")
                .iter()
                .all(|command| !command.and_chain_operand)
        );
        assert!(
            commands("ls; id")
                .iter()
                .all(|command| !command.and_chain_operand)
        );
        assert!(
            commands("ls | wc")
                .iter()
                .all(|command| !command.and_chain_operand)
        );
    }

    #[test]
    fn a_number_variable_takes_a_plain_number_only() {
        assert!(plain_number("0"));
        assert!(plain_number("123456789012345678"));
        assert!(!plain_number("1234567890123456789"));
        assert!(!plain_number("01"));
        assert!(!plain_number(""));
        assert!(!plain_number("1+1"));
    }

    #[test]
    fn braced_names_are_taken_out_of_a_prompt_value() {
        assert_eq!(without_braced_names("+ ${LINENO}: "), "+ : ");
        assert_eq!(without_braced_names("${a b}"), "${a b}");
        assert_eq!(without_braced_names("a${"), "a${");
    }
}
