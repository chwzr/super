//! Redirects: the shapes that are refused wherever they stand, one redirect
//! to or from a file, a statement with redirects, here-documents and
//! here-strings.

use tree_sitter::Node;

use super::builder::holds_arithmetic;
use super::record::{Command, Redirect, Refused, holds_placeholder};
use super::scan;
use super::tree::{self, children};
use super::value;
use super::variables::Variables;
use super::walk::Walk;

/// The operators of a redirect to or from a file.
const REDIRECT_OPERATORS: [&str; 9] = [">", ">>", "<", ">&", "<&", ">|", "&>", "&>>", "<<<"];

/// The children a here-document may have.
const HERE_DOCUMENT_PARTS: [&str; 8] = [
    "heredoc_start",
    "heredoc_body",
    "<<",
    "<<-",
    "heredoc_end",
    "file_descriptor",
    "file_redirect",
    "pipeline",
];

/// The statements a redirect may hang on.
const BODIES: [&str; 6] = [
    "command",
    "pipeline",
    "list",
    "negated_command",
    "declaration_command",
    "unset_command",
];

/// The checks on the shape of every redirect of a line, wherever it
/// stands. They run over the whole tree before any command is collected.
pub(crate) fn shapes(node: Node<'_>, source: &str) -> Result<(), Refused> {
    match node.kind() {
        "file_redirect" => file_redirect_shape(node, source)?,
        kind @ ("herestring_redirect" | "heredoc_redirect") => {
            for part in children(node) {
                // `{name}<<` sets a variable of the shell.
                if part.kind() == "variable_name" {
                    return Err(Refused);
                }
                // Text after the start of a here-document on its line.
                if kind == "heredoc_redirect" && !HERE_DOCUMENT_PARTS.contains(&part.kind()) {
                    return Err(Refused);
                }
            }
        }
        _ => {}
    }
    if sets_a_descriptor_variable(node, source) {
        return Err(Refused);
    }
    for part in children(node) {
        shapes(part, source)?;
    }
    Ok(())
}

/// The shape of a redirect to or from a file: every byte belongs to a
/// child, and it has one target only. Bytes the parser dropped and words a
/// redirect swallowed are refused.
fn file_redirect_shape(node: Node<'_>, source: &str) -> Result<(), Refused> {
    let blank = |from: usize, to: usize| {
        source.get(from..to).is_some_and(|gap| {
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
                // The shell closes the descriptor and hands the rest to
                // the command as an argument nobody sees.
                if matches!(op, Some(">&" | "<&")) && tree::text(part, source).starts_with('-') {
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

/// Whether `node` is `{name}` or `{name[…]}` written in front of a
/// redirect. The shell then opens a descriptor and stores its number in the
/// variable, which the tree does not show.
fn sets_a_descriptor_variable(node: Node<'_>, source: &str) -> bool {
    let text = tree::text(node, source);
    if !text.starts_with('{') {
        return false;
    }
    let Some(found) = regex!(r"^\{[\w\x{80}-\x{10FFFF}]+(\[[^\]]*\])?\}$").captures(text) else {
        return false;
    };
    let after = source.get(node.end_byte()..).unwrap_or_default();
    let mut rest = after;
    loop {
        let shorter = rest
            .strip_prefix([' ', '\t'])
            .or_else(|| rest.strip_prefix("\\\n"));
        match shorter {
            Some(shorter) => rest = shorter,
            None => break,
        }
    }
    let mut next = rest.chars();
    let redirects = match next.next() {
        Some('>' | '<') => next.next() != Some('('),
        Some('&') => next.next() == Some('>'),
        _ => false,
    };
    let skipped = rest.len() != after.len();
    redirects && !(skipped && found.get(1).is_some())
}

impl<'source> Walk<'source> {
    /// One redirect to or from a file. `variables` is what the line has
    /// set where the target is read.
    pub(crate) fn redirect(
        &mut self,
        node: Node<'_>,
        variables: &Variables,
    ) -> Result<Redirect, Refused> {
        file_redirect_shape(node, self.source)?;
        let expansions = (self.expansions, self.bodies_as_text);
        let mut descriptor = None;
        let mut op: Option<&str> = None;
        let mut target: Option<String> = None;
        for part in children(node) {
            let text = self.text(part);
            match part.kind() {
                "file_descriptor" => descriptor = text.parse().ok(),
                // A descriptor variable, and a close, which is never
                // recorded.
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
                        "string" => self.double_quoted(part, variables)?,
                        "concatenation" => {
                            let joined = self.value(part, variables)?;
                            if value::holds_unescaped(text, &['`', '$']) {
                                return Err(Refused);
                            }
                            joined
                        }
                        // A bare `$name`, `${name}` or `$(…)` among others.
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
        // A target whose path is only known when the line runs, and the
        // targets the shell reads as something other than a file's name.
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
            target_as_written: expansions == (self.expansions, self.bodies_as_text),
        })
    }

    /// A statement with redirects: the records of its body, with the
    /// redirects on the last of them. A redirect that stands alone gives a
    /// record without words.
    pub(crate) fn redirected(
        &mut self,
        node: Node<'_>,
        variables: &mut Variables,
        and_chain: bool,
    ) -> Result<(), Refused> {
        let mut files = Vec::new();
        let mut documents = Vec::new();
        let mut body = None;
        for part in children(node) {
            match part.kind() {
                "file_redirect" => files.push(part),
                "heredoc_redirect" => documents.push(part),
                kind if BODIES.contains(&kind) => {
                    if matches!(kind, "list" | "negated_command")
                        && let Some(last) = last_element(part)
                        && !BODIES.contains(&last.kind())
                        && !matches!(last.kind(), "test_command" | "redirected_statement")
                    {
                        return Err(Refused);
                    }
                    body = Some(part);
                }
                // A group, a loop, an `if`, a `case`, a here-string, a
                // function.
                _ => return Err(Refused),
            }
        }
        let first = self.commands.len();
        // The variables the targets are read with.
        let targets;
        match body {
            None => targets = self.copy(variables)?,
            Some(body) => {
                let sides = children(body);
                if body.kind() == "list" && sides.len() == 3 && sides[1].kind() == "&&" {
                    // The grammar hangs the redirect on the whole
                    // `a && b`, but it belongs to `b`.
                    self.statement(sides[0], variables, and_chain)?;
                    targets = self.copy(variables)?;
                    self.statement(sides[2], variables, and_chain)?;
                    variables.doubt_what_changed_since(&targets);
                } else if matches!(body.kind(), "list" | "pipeline" | "redirected_statement") {
                    self.statement(body, variables, and_chain)?;
                    targets = self.copy(variables)?;
                } else {
                    // What a command with a redirect assigns is not
                    // trusted afterwards.
                    targets = self.copy(variables)?;
                    self.statement(body, variables, and_chain)?;
                    variables.doubt_what_changed_since(&targets);
                }
            }
        }
        let added = self.commands.len() > first;
        // A setting for one command, and a redirect of that command that
        // can fail when the line runs.
        if added
            && self
                .commands
                .last()
                .is_some_and(|last| !last.settings.is_empty())
            && files
                .iter()
                .any(|file| holds_arithmetic(*file, self.source))
        {
            return Err(Refused);
        }
        let mut records = Vec::new();
        for file in &files {
            records.push(self.redirect(*file, &targets)?);
        }
        // The shells differ on the value a redirect gets for a variable
        // the command it hangs on sets.
        if added
            && let Some(last) = self.commands.last()
            && self.redirect_reads_own_setting(&files, &last.argv, &last.settings)
        {
            return Err(Refused);
        }
        for document in &documents {
            self.here_document(*document)?;
        }
        if !documents.is_empty() {
            for command in &mut self.commands[first..] {
                command.words_as_written = false;
            }
        }
        if added && let Some(last) = self.commands.last_mut() {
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

    /// A here-document. It passes when the shell expands nothing in it:
    /// its start word is quoted, and no line of it could end it early. It
    /// adds no redirect to the record of its command. The answer is the
    /// text of the here-document as the shell takes it.
    ///
    /// The grammar and the shell do not find the end of a here-document
    /// the same way: the grammar ends it at the first line that starts
    /// with the end word, also behind blanks, and reads quotes inside a
    /// start word without quotes around it as part of the word. What the
    /// grammar takes as text the shell may then run, and the other way
    /// round. So a here-document passes only where both agree: the end
    /// word stands alone on its line, and a start word behind a backslash
    /// holds nothing else the shell reads.
    pub(crate) fn here_document(&self, node: Node<'_>) -> Result<&'source str, Refused> {
        let mut start = None;
        let mut body = None;
        let mut end = None;
        let mut strips_tabs = false;
        for part in children(node) {
            match part.kind() {
                "heredoc_start" => start = Some(part),
                "heredoc_body" => body = Some(part),
                "heredoc_end" => end = Some(part),
                "<<-" => strips_tabs = true,
                "<<" | "file_descriptor" => {}
                // A redirect or a pipe after the start word, or other text
                // on its line.
                _ => return Err(Refused),
            }
        }
        let (Some(start), Some(body), Some(end)) = (start, body, end) else {
            return Err(Refused);
        };
        let written = self.text(start);
        let wrapped = |quote: char| {
            written.len() >= 2 && written.starts_with(quote) && written.ends_with(quote)
        };
        let word = if wrapped('\'') || wrapped('"') {
            let inside = &written[1..written.len() - 1];
            if inside.contains('\\') {
                return Err(Refused);
            }
            inside
        } else if let Some(rest) = written.strip_prefix('\\') {
            if rest.contains(['\\', '\'', '"', '$', '`', '(', ')', '<', '>', '|', '&', ';']) {
                return Err(Refused);
            }
            rest
        } else {
            // The shell expands the text of a here-document whose start
            // word is not quoted.
            return Err(Refused);
        };
        if children(body)
            .iter()
            .any(|part| part.kind() != "heredoc_content")
        {
            return Err(Refused);
        }
        let text = self
            .here_document_text(start, end, word, strips_tabs)
            .ok_or(Refused)?;
        if may_end_early(text, word, strips_tabs) {
            return Err(Refused);
        }
        Ok(text)
    }

    /// The text between the line of a here-document's start word and the
    /// line of its end word. Nothing when the two lines are not what the
    /// shell needs them to be: only blanks after the start word, and the
    /// end word alone on its line, behind tabs only with `<<-`.
    fn here_document_text(
        &self,
        start: Node<'_>,
        end: Node<'_>,
        word: &str,
        strips_tabs: bool,
    ) -> Option<&'source str> {
        let source = self.source;
        let after_start = source.get(start.end_byte()..)?;
        let first_line = after_start.find('\n')?;
        if !after_start[..first_line]
            .chars()
            .all(|c| c == ' ' || c == '\t')
        {
            return None;
        }
        let from = start.end_byte() + first_line + 1;
        let before_end = source.get(..end.start_byte())?;
        let to = before_end.rfind('\n')? + 1;
        let indent = &before_end[to..];
        let alone = self.text(end) == word
            && (indent.is_empty() || (strips_tabs && indent.chars().all(|c| c == '\t')))
            && source
                .get(end.end_byte()..)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('\n'));
        if !alone {
            return None;
        }
        source.get(from..to)
    }

    /// A here-string, `<<< word`. Its word is resolved like any other, and
    /// may hold what is only known when the line runs. It adds no redirect
    /// to the record of its command.
    pub(crate) fn here_string(
        &mut self,
        node: Node<'_>,
        variables: &Variables,
    ) -> Result<(), Refused> {
        for part in children(node) {
            match part.kind() {
                "<<<" => {}
                "variable_name" => return Err(Refused),
                _ => {
                    let text = self.value(part, variables)?;
                    if regex!(r"\n\s*#").is_match(&text) {
                        return Err(Refused);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Whether the shell may end the text of a here-document before its end
/// word: a line of `body` starts with the word and goes on with `)`, a
/// backtick or `}`. With `<<-` the tabs a line starts with do not count,
/// and an end word that starts with a tab can never be met.
fn may_end_early(body: &str, word: &str, strips_tabs: bool) -> bool {
    if word.is_empty() {
        return false;
    }
    if strips_tabs && word.starts_with('\t') {
        return true;
    }
    body.split('\n').any(|line| {
        let line = if strips_tabs {
            line.trim_start_matches('\t')
        } else {
            line
        };
        line.strip_prefix(word)
            .is_some_and(|rest| rest.contains([')', '`', '}']))
    })
}

/// The last statement of a list or a negated command, looked for through
/// the lists and negated commands at its end.
fn last_element(node: Node<'_>) -> Option<Node<'_>> {
    let last = children(node).into_iter().rev().find(|part| {
        !matches!(
            part.kind(),
            "!" | "comment" | "&&" | "||" | "|" | ";" | "&" | "|&" | "\n"
        )
    })?;
    if matches!(last.kind(), "list" | "negated_command") {
        last_element(last)
    } else {
        Some(last)
    }
}

#[cfg(test)]
mod tests {
    use super::super::walk::testing::{argv, commands, walked, walked_with};
    use super::*;

    fn shapes_pass(line: &str) -> bool {
        let parsed = tree::parse(line).expect("the line parses");
        shapes(parsed.root_node(), line).is_ok()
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
    fn a_redirect_on_a_chain_belongs_to_its_last_command() {
        let found = commands("ls && cat > out.txt");
        assert!(found[0].redirects.is_empty());
        assert_eq!(found[1].redirects[0].target, "out.txt");
        let found = commands("ls || cat a < in.txt");
        assert!(found[0].redirects.is_empty());
        assert_eq!(found[1].redirects[0].target, "in.txt");
    }

    #[test]
    fn a_redirect_on_a_group_or_a_loop_is_refused() {
        assert_eq!(walked("(ls) > out.txt"), Err(Refused));
        assert_eq!(walked("{ ls; } > out.txt"), Err(Refused));
        assert_eq!(walked("while read l; do ls; done < a.txt"), Err(Refused));
    }

    #[test]
    fn the_target_of_a_redirect_may_be_quoted_text() {
        assert_eq!(
            commands("cat < 'a b' 2> \"c d\"")[0]
                .redirects
                .iter()
                .map(|redirect| redirect.target.as_str())
                .collect::<Vec<_>>(),
            ["a b", "c d"]
        );
    }

    #[test]
    fn a_target_only_known_at_run_time_is_refused() {
        assert_eq!(walked("cat < \"$(echo a.txt)\""), Err(Refused));
        assert_eq!(walked("cat < \"ab$(echo a.txt)\""), Err(Refused));
        assert_eq!(walked("cat < $(echo a.txt)"), Err(Refused));
        assert_eq!(walked("cat < \"ab$((1))\""), Err(Refused));
        assert_eq!(walked("cat < \"$PWD/a.txt\""), Err(Refused));
    }

    #[test]
    fn a_target_from_a_variable_the_line_set_is_not_as_written() {
        let found = walked_with("cat < \"$x\"", &[("x", "a.txt")])
            .expect("the walk follows the line")
            .commands;
        assert_eq!(found[0].redirects[0].target, "a.txt");
        assert!(!found[0].redirects[0].target_as_written);
        assert!(commands("cat < a.txt")[0].redirects[0].target_as_written);
        assert_eq!(walked_with("cat < $x", &[("x", "a.txt")]), Err(Refused));
    }

    #[test]
    fn a_target_the_shell_reads_as_something_else_is_refused() {
        assert_eq!(walked("cat < '!x'"), Err(Refused));
        assert_eq!(walked("cat < '=x'"), Err(Refused));
        assert_eq!(walked("cat < 'a\nb'"), Err(Refused));
        assert_eq!(walked("ls >& 'a b'"), Err(Refused));
        assert_eq!(walked("ls >& -1"), Err(Refused));
        assert!(walked("ls >& out.txt").is_ok());
    }

    #[test]
    fn a_descriptor_variable_in_front_of_a_redirect_is_refused() {
        assert!(shapes_pass("true < a.txt"));
        assert!(shapes_pass("echo {qq}"));
        assert!(shapes_pass("echo {qq} a > out.txt"));
        assert!(!shapes_pass("true {qq}< a.txt"));
        assert!(!shapes_pass("true {qq}>&1"));
        assert!(!shapes_pass("true {qq}&> out.txt"));
        assert!(!shapes_pass("true {qq} > out.txt"));
        assert!(!shapes_pass("true {qq[1]}> out.txt"));
        assert!(shapes_pass("true {qq[1]} > out.txt"));
        assert!(shapes_pass("cat {qq}<(ls)"));
        assert_eq!(walked("true {qq}< a.txt"), Err(Refused));
    }

    #[test]
    fn a_redirect_that_closes_and_goes_on_is_refused() {
        assert!(!shapes_pass("ls >&-x"));
        assert!(!shapes_pass("ls >&-1"));
        assert!(!shapes_pass("echo \"ab$(ls > a b)\""));
    }

    #[test]
    fn text_after_the_start_of_a_here_document_is_refused() {
        assert!(shapes_pass("cat <<'EOF'\nx\nEOF"));
        assert!(!shapes_pass("cat <<'EOF' && ls\nx\nEOF"));
        assert!(!shapes_pass("cat <<'EOF' arg\nx\nEOF"));
    }

    #[test]
    fn a_here_document_with_a_quoted_start_word_passes() {
        for line in [
            "cat <<'EOF'\nhello\nEOF",
            "cat <<\"EOF\"\nhello\nEOF",
            "cat <<\\EOF\nhello\nEOF",
            "cat <<-'EOF'\n\thello\n\tEOF",
        ] {
            let found = commands(line);
            assert_eq!(found.len(), 1, "{line}");
            assert_eq!(found[0].argv, vec!["cat"], "{line}");
            assert_eq!(found[0].text, "cat", "{line}");
            assert!(found[0].redirects.is_empty(), "{line}");
            assert!(!found[0].words_as_written, "{line}");
        }
    }

    #[test]
    fn a_here_document_gives_its_text_as_the_shell_takes_it() {
        let text = |line: &str| {
            let parsed = tree::parse(line).expect("the line parses");
            let statement = children(parsed.root_node())[0];
            let document = children(statement)
                .into_iter()
                .find(|part| part.kind() == "heredoc_redirect")
                .expect("the statement has a here-document");
            Walk::new(line, "/Users/tester")
                .here_document(document)
                .map(str::to_string)
        };
        assert_eq!(text("cat <<'EOF'\nhello\nEOF"), Ok("hello\n".to_string()));
        assert_eq!(text("cat <<'EOF'\nEOF"), Ok(String::new()));
        // The grammar's own node leaves out the blanks the text starts with.
        assert_eq!(
            text("cat <<'EOF'  \n\n  a\n b\nEOF\nls"),
            Ok("\n  a\n b\n".to_string())
        );
        assert_eq!(text("cat <<-'EOF'\n\ta\n\t\tEOF"), Ok("\ta\n".to_string()));
    }

    #[test]
    fn a_here_document_whose_end_word_does_not_stand_alone_on_its_line_is_refused() {
        // The grammar ends the text at these lines, the shell does not.
        assert_eq!(walked("cat <<'EOF'\nx\n  EOF\nEOF"), Err(Refused));
        assert_eq!(walked("cat <<'EOF'\nx\n\tEOF\nEOF"), Err(Refused));
        assert_eq!(walked("cat <<'EOF'\nx\nEOF \nid"), Err(Refused));
        assert_eq!(walked("cat <<-'EOF'\nx\n \tEOF\nEOF"), Err(Refused));
        assert!(walked("cat <<-'EOF'\nx\n\t\tEOF\nid").is_ok());
        // What the shell would run must not hide in a word of a command
        // the grammar puts together from the rest.
        assert_eq!(
            walked("cat <<'EOF'\n  EOF\necho '\nEOF\nrm a.txt\necho '"),
            Err(Refused)
        );
    }

    #[test]
    fn a_start_word_behind_a_backslash_holds_nothing_else_the_shell_reads() {
        assert!(walked("cat <<\\EOF\nx\nEOF").is_ok());
        assert!(walked("cat <<\\E-O.F\nx\nE-O.F").is_ok());
        // The shell takes the quotes out of the word, the grammar does not,
        // so the two end the text at different lines.
        assert_eq!(walked("cat <<\\EO'F'\nEOF\nrm a.txt\nEO'F'"), Err(Refused));
        assert_eq!(walked("cat <<\\E\\OF\nx\nEOF"), Err(Refused));
        assert_eq!(walked("cat <<\\EO\"F\"\nx\nEO\"F\""), Err(Refused));
        assert_eq!(walked("cat <<\\E$x\nx\nE$x"), Err(Refused));
    }

    #[test]
    fn a_here_document_the_shell_expands_is_refused() {
        assert_eq!(walked("cat <<EOF\nhello\nEOF"), Err(Refused));
        assert_eq!(walked("cat <<E'O'F\nhello\nEOF"), Err(Refused));
    }

    #[test]
    fn a_here_document_whose_start_word_holds_a_backslash_in_quotes_is_refused() {
        assert_eq!(walked("cat <<'E\\OF'\nhello\nE\\OF"), Err(Refused));
    }

    #[test]
    fn a_here_document_with_a_pipe_or_a_redirect_after_its_start_is_refused() {
        assert_eq!(walked("cat <<'EOF' | wc -l\nhello\nEOF"), Err(Refused));
        assert_eq!(walked("cat <<'EOF' > out.txt\nhello\nEOF"), Err(Refused));
    }

    #[test]
    fn a_here_document_with_a_line_that_could_end_it_early_is_refused() {
        assert!(!may_end_early("hello\nEOF x\n", "EOF", false));
        assert!(!may_end_early("a) EOF)\n", "EOF", false));
        assert!(may_end_early("hello\nEOF)\n", "EOF", false));
        assert!(may_end_early("EOF x`\n", "EOF", false));
        assert!(may_end_early("EOFx}\n", "EOF", false));
        assert!(!may_end_early("\tEOF)\n", "EOF", false));
        assert!(may_end_early("\t\tEOF)\n", "EOF", true));
        assert!(may_end_early("hello\n", "\tEOF", true));
        assert!(!may_end_early("hello\n", "\tEOF", false));
        assert!(!may_end_early(")\n", "", false));
        // The grammar ends a here-document at the first line that starts
        // with its end word, so such a line leaves a tree with an error.
        assert_eq!(walked("cat <<'EOF'\nEOF)\nEOF"), Err(Refused));
        assert_eq!(walked("cat <<'EOF'\nEOF x\nEOF"), Err(Refused));
    }

    #[test]
    fn a_here_string_is_resolved_and_leaves_no_redirect() {
        let found = commands("wc -l <<< \"hi\"");
        assert_eq!(found[0].argv, vec!["wc", "-l"]);
        assert!(found[0].redirects.is_empty());
        assert!(walked("cat <<< hello").is_ok());
        assert!(walked("cat <<< \"ab$(ls)\"").is_ok());
        assert_eq!(
            argv("cat <<< \"ab$(ls)\"")[0],
            vec!["ls"],
            "the nested command is collected"
        );
    }

    #[test]
    fn a_here_string_the_walk_cannot_resolve_is_refused() {
        assert_eq!(walked("cat <<< \"$(pwd)\""), Err(Refused));
        assert_eq!(walked("cat <<< $QZX"), Err(Refused));
        assert_eq!(walked("cat <<< ${HOME}"), Err(Refused));
    }

    #[test]
    fn a_here_string_with_a_line_that_starts_with_a_hash_is_refused() {
        assert!(walked("cat <<< 'a #b'").is_ok());
        assert_eq!(walked("cat <<< 'a\n #b'"), Err(Refused));
        assert_eq!(walked("cat <<< 'a\n#b'"), Err(Refused));
    }

    #[test]
    fn a_here_document_put_into_a_target_as_text_must_be_one_line() {
        assert_eq!(
            walked("cat < \"$(cat <<'EOF'\na\nb\nEOF\n)\""),
            Err(Refused)
        );
        let found = commands("cat < \"$(cat <<'EOF'\na.txt\nEOF\n)\"");
        assert_eq!(found[0].redirects[0].target, "a.txt");
        assert!(!found[0].redirects[0].target_as_written);
    }

    #[test]
    fn the_last_statement_of_a_chain_is_found_through_lists_and_negations() {
        let last = |line: &str| {
            let parsed = tree::parse(line).expect("the line parses");
            let first = children(parsed.root_node())[0];
            last_element(first).map(|node| node.kind().to_string())
        };
        assert_eq!(last("ls && id"), Some("command".to_string()));
        assert_eq!(last("ls && ! id"), Some("command".to_string()));
        assert_eq!(last("ls && (id)"), Some("subshell".to_string()));
    }
}
