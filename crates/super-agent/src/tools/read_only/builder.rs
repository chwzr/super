//! One simple command becomes its record: the settings in front of it, its
//! words with quotes and expansions resolved, and its redirects.

use tree_sitter::Node;

use super::record::{Command, Refused, holds_placeholder};
use super::scan;
use super::tree::{self, any_node, children};
use super::value;
use super::variables::{Variables, unsafe_number};
use super::walk::Walk;
use super::writes::Run;

impl Walk<'_> {
    /// One simple command: its settings, its words and its redirects.
    pub(crate) fn command(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
    ) -> Result<(), Refused> {
        let parts = children(node);
        // What a command with a redirect assigns is not trusted afterwards.
        let before = if parts.iter().any(|part| {
            matches!(
                part.kind(),
                "file_redirect" | "herestring_redirect" | "heredoc_redirect"
            )
        }) {
            Some(self.copy(variables)?)
        } else {
            None
        };
        let expansions = (self.expansions, self.bodies_as_text);
        let doubts = self.quote_scan_doubts;
        let after_another = !self.commands.is_empty();
        let mut command = Command::default();
        let mut patterns = Vec::new();
        let mut later_setting_can_fail = false;
        let mut any_can_fail = false;
        let mut redirects = Vec::new();
        for part in parts {
            // Arithmetic can fail when the line runs.
            let can_fail = holds_arithmetic(part, self.source);
            any_can_fail |= can_fail;
            if matches!(part.kind(), "file_redirect" | "herestring_redirect") {
                redirects.push(part);
            }
            match part.kind() {
                "variable_assignment" => {
                    // The shell sees the settings in front of this one, the
                    // walk does not.
                    let earlier: Vec<&str> = command
                        .settings
                        .iter()
                        .map(|setting| setting.name.as_str())
                        .collect();
                    // Each earlier name is looked for in this setting, a
                    // short look that many of them make long.
                    self.spend(earlier.len() / 16)?;
                    if !earlier.is_empty() && self.reads_one_of(part, &earlier) {
                        return Err(Refused);
                    }
                    let setting = self.assignment(part, variables)?;
                    if unsafe_number(&setting.name, &setting.value) {
                        return Err(Refused);
                    }
                    later_setting_can_fail |= can_fail && !command.settings.is_empty();
                    command.settings.push(setting);
                }
                "command_name" => {
                    let name = children(part).first().copied().unwrap_or(part);
                    command.argv.push(self.value(name, variables)?);
                    patterns.push(self.word_pattern(name));
                }
                "word"
                | "number"
                | "raw_string"
                | "string"
                | "concatenation"
                | "arithmetic_expansion" => {
                    let word = self.value(part, variables)?;
                    // An option whose content is only known when the line
                    // runs.
                    if regex!(r"^--?[A-Za-z0-9_\n]").is_match(&word) && holds_placeholder(&word) {
                        return Err(Refused);
                    }
                    if variables.get("PWD").is_none()
                        && regex!(r#"^"(?:\$PWD|\$\(pwd\))/[^"$`\\\n]*"$"#)
                            .is_match(self.text(part))
                    {
                        command.at_shell_folder.push(command.argv.len());
                    }
                    command.argv.push(word);
                    patterns.push(self.word_pattern(part));
                }
                "simple_expansion" => {
                    command.argv.push(self.value(part, variables)?);
                    patterns.push(true);
                }
                "file_redirect" => {
                    if can_fail && !command.settings.is_empty() {
                        return Err(Refused);
                    }
                    let redirect = self.redirect(part, variables)?;
                    command.redirects.push(redirect);
                }
                "herestring_redirect" => {
                    if can_fail && !command.settings.is_empty() {
                        return Err(Refused);
                    }
                    self.here_string(part, variables)?;
                }
                _ => return Err(Refused),
            }
        }
        // The shells differ on the value a redirect gets for a variable
        // its own command sets.
        if before.is_some()
            && self.redirect_reads_own_setting(&redirects, &command.argv, &command.settings)
        {
            return Err(Refused);
        }
        if later_setting_can_fail {
            return Err(Refused);
        }
        self.writes(
            &Run {
                argv: &command.argv,
                settings: &command.settings,
                after_another,
                can_fail: any_can_fail,
            },
            variables,
        )?;
        if let Some(before) = &before {
            variables.doubt_what_changed_since(before);
        }
        let text = self.text(node);
        command.text = if needs_rebuilding(text) {
            rebuilt(&command)
        } else {
            text.to_string()
        };
        command.unquoted_pattern = scan::unquoted_pattern(text);
        command.word_patterns = Some(patterns);
        command.words_as_written = expansions == (self.expansions, self.bodies_as_text);
        command.quote_scan_may_be_off = doubts != self.quote_scan_doubts;
        self.commands.push(command);
        Ok(())
    }

    /// Whether something in `node` reads one of `names`: a `$name` or
    /// `${name}`, or a word that stands for a folder the shell keeps in a
    /// variable (`~` for `HOME`, `~+` for `PWD`, `~-` for `OLDPWD`). The
    /// name an assignment itself assigns does not count.
    pub(crate) fn reads_one_of(&self, node: Node<'_>, names: &[&str]) -> bool {
        let assigns = node.kind() == "variable_assignment";
        children(node).into_iter().any(|part| match part.kind() {
            "variable_name" => !assigns && names.contains(&self.text(part)),
            "word" => {
                let text = self.text(part);
                let stands_for = |short: &str| {
                    text == short
                        || text
                            .strip_prefix(short)
                            .is_some_and(|rest| rest.starts_with('/'))
                };
                (names.contains(&"HOME") && stands_for("~"))
                    || (names.contains(&"PWD") && stands_for("~+"))
                    || (names.contains(&"OLDPWD") && stands_for("~-"))
            }
            _ => self.reads_one_of(part, names),
        })
    }

    /// Whether the node of one word holds a file pattern outside quotes.
    fn word_pattern(&self, node: Node<'_>) -> bool {
        scan::unquoted_pattern(self.text(node)) || self.can_expand(node)
    }

    /// Whether the shell may expand the word of this node into file names,
    /// judged by the node's type.
    pub(crate) fn can_expand(&self, node: Node<'_>) -> bool {
        match node.kind() {
            "word" | "number" => value::holds_unescaped(self.text(node), &['*', '?', '[']),
            "string" | "raw_string" | "simple_expansion" | "arithmetic_expansion" => false,
            "concatenation" => children(node).into_iter().any(|part| self.can_expand(part)),
            _ => true,
        }
    }
}

/// Whether `node` or a node below it is arithmetic, `$(( … ))` or the
/// old form `$[ … ]`. The tree is looked through only where the text holds
/// the start of one.
pub(crate) fn holds_arithmetic(node: Node<'_>, source: &str) -> bool {
    let text = tree::text(node, source);
    (text.contains("$((") || text.contains("$["))
        && any_node(node, &|inner| inner.kind() == "arithmetic_expansion")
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
    use super::super::record::{NESTED_OUTPUT, Setting, TRACKED_UNKNOWN};
    use super::super::tree;
    use super::super::walk::testing::{argv, commands, walked, walked_with};
    use super::*;

    #[test]
    fn arithmetic_is_found_wherever_it_stands_below_a_node() {
        let holds = |line: &str| {
            let parsed = tree::parse(line).expect("the line parses");
            holds_arithmetic(parsed.root_node(), line)
        };
        assert!(holds("echo $((1+2))"));
        assert!(holds("echo \"ab$[1+2]\""));
        assert!(holds("echo \"ab$(echo \"cd$((1))\")\""));
        assert!(!holds("echo ab \"$(ls)\""));
        // The text holds the start of one, the tree holds none.
        assert!(!holds("echo '$((1+2))'"));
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
    fn a_text_with_a_variable_is_put_together_from_what_the_variable_gave() {
        let found = commands("echo $HOME/x \"$HOME\"");
        assert_eq!(
            found[0].argv,
            vec!["echo", "/Users/tester/x", "/Users/tester"]
        );
        assert_eq!(found[0].text, "echo /Users/tester/x /Users/tester");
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
        assert_eq!(walked("LINES=$((1+2)) ls"), Err(Refused));
        assert_eq!(walked("IFS=: ls"), Err(Refused));
        assert_eq!(walked("TZ=~ ls"), Err(Refused));
    }

    #[test]
    fn a_setting_that_reads_an_earlier_setting_of_its_command_is_refused() {
        let known = [("TZ", "UTC"), ("HOME", "/h")];
        assert!(walked_with("LANG=C TZ=\"$TZ\" ls", &known).is_ok());
        assert_eq!(walked_with("TZ=x LANG=\"$TZ\" ls", &known), Err(Refused));
        assert_eq!(walked_with("TZ=x LANG=\"a${TZ}\" ls", &known), Err(Refused));
        assert!(walked_with("TZ=x LANG=C ls", &known).is_ok());
    }

    #[test]
    fn a_word_that_stands_for_a_folder_reads_the_variable_behind_it() {
        let reads = |line: &str, names: &[&str]| {
            let parsed = tree::parse(line).expect("the line parses");
            let command = children(parsed.root_node())[0];
            Walk::new(line, "/Users/tester").reads_one_of(command, names)
        };
        assert!(reads("ls ~", &["HOME"]));
        assert!(reads("ls ~/x", &["HOME"]));
        assert!(!reads("ls ~x", &["HOME"]));
        assert!(reads("ls ~+/x", &["PWD"]));
        assert!(reads("ls ~-", &["OLDPWD"]));
        assert!(!reads("ls ~-", &["PWD"]));
        assert!(reads("ls \"a$QZX\"", &["QZX"]));
        assert!(!reads("QZX=1 ls", &["QZX"]));
    }

    #[test]
    fn arithmetic_in_a_setting_after_the_first_is_refused() {
        assert!(walked("LC_ALL=$((1)) LANG=C true").is_ok());
        assert_eq!(walked("LANG=C LC_ALL=$((1)) true"), Err(Refused));
    }

    #[test]
    fn arithmetic_in_a_redirect_of_a_command_with_a_setting_is_refused() {
        assert!(walked("cat <<< \"ab$((1))\"").is_ok());
        assert_eq!(walked("LANG=C cat <<< \"ab$((1))\""), Err(Refused));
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
    fn a_bare_variable_counts_as_a_word_with_a_pattern() {
        let found = walked_with("ls $x", &[("x", "a.txt")])
            .expect("the walk follows the line")
            .commands;
        assert_eq!(found[0].argv, vec!["ls", "a.txt"]);
        assert_eq!(found[0].word_patterns, Some(vec![false, true]));
    }

    #[test]
    fn arithmetic_on_numbers_is_a_word_with_an_unknown_value() {
        assert_eq!(
            argv("echo $((1+2)) \"n=$((2*3))\""),
            vec![vec![
                "echo".to_string(),
                TRACKED_UNKNOWN.to_string(),
                format!("n={TRACKED_UNKNOWN}")
            ]]
        );
        assert_eq!(walked("echo $((x+1))"), Err(Refused));
    }

    #[test]
    fn an_option_with_a_part_only_known_at_run_time_is_refused() {
        assert!(walked(r#"echo "ab$(ls)""#).is_ok());
        assert_eq!(walked(r#"echo "-n$(ls)""#), Err(Refused));
        assert_eq!(walked(r#"echo --x="ab$(ls)""#), Err(Refused));
        assert!(walked(r#"echo x="ab$(ls)""#).is_ok());
        assert_eq!(walked(r#"echo -"n$((1))""#), Err(Refused));
        assert!(walked(r#"echo -"$((1))"x"#).is_err());
        assert!(walked(r#"echo "- $(ls)""#).is_ok());
    }

    #[test]
    fn a_command_knows_whether_its_words_came_from_the_line_as_written() {
        assert!(commands("ls -la 'a b'")[0].words_as_written);
        let found = commands(r#"echo "ab$(ls)""#);
        assert!(found[0].words_as_written);
        assert!(!found[1].words_as_written);
        assert!(!commands("echo $((1))")[0].words_as_written);
        assert!(!commands("echo $HOME")[0].words_as_written);
        let pasted = commands("echo \"$(cat <<'EOF'\nxy\nEOF\n)\"");
        assert_eq!(pasted[0].argv, vec!["echo", "xy"]);
        assert!(!pasted[0].words_as_written);
        assert!(!pasted[0].quote_scan_may_be_off);
        assert!(commands("echo \"$(cat <<'EOF'\nx\"y\nEOF\n)\"")[0].quote_scan_may_be_off);
    }

    #[test]
    fn a_word_that_starts_at_the_shells_folder_is_noted() {
        let found = commands(r#"cat a "$PWD/a.txt" "$(pwd)/b.txt""#);
        assert_eq!(
            found.last().expect("the command is recorded").argv,
            vec![
                "cat".to_string(),
                "a".to_string(),
                format!("{TRACKED_UNKNOWN}/a.txt"),
                format!("{NESTED_OUTPUT}/b.txt"),
            ]
        );
        assert_eq!(
            found
                .last()
                .expect("the command is recorded")
                .at_shell_folder,
            vec![2, 3]
        );
        let set = walked_with(r#"cat "$PWD/a.txt""#, &[("PWD", TRACKED_UNKNOWN)])
            .expect("the walk follows the line")
            .commands;
        assert!(set[0].at_shell_folder.is_empty());
    }

    #[test]
    fn what_a_command_cannot_take_as_a_word_is_refused() {
        assert_eq!(walked("echo ${HOME}"), Err(Refused));
        assert_eq!(walked("echo $(pwd)"), Err(Refused));
        assert_eq!(walked("cat <(ls)"), Err(Refused));
        assert_eq!(walked("echo $'a'"), Err(Refused));
    }
}
