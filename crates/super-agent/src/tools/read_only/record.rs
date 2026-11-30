//! What the walk hands to the decision: one record per single command of
//! the line, and the result of the walk as a whole.

/// Stands in a value for what a nested command prints.
pub(crate) const NESTED_OUTPUT: &str = "__CMDSUB_OUTPUT__";
/// Stands in a value for a variable that is set to something unknown.
pub(crate) const TRACKED_UNKNOWN: &str = "__TRACKED_VAR__";
/// Stands in a value for a variable that may or may not be set.
pub(crate) const UNCERTAIN: &str = "__UNCERTAIN_VAR__";

/// The three texts that stand for something only known when the line runs.
pub(crate) const PLACEHOLDERS: [&str; 3] = [NESTED_OUTPUT, TRACKED_UNKNOWN, UNCERTAIN];

/// Whether `text` holds one of the three placeholders.
pub(crate) fn holds_placeholder(text: &str) -> bool {
    PLACEHOLDERS.iter().any(|mark| text.contains(mark))
}

/// `text` without the three placeholders.
pub(crate) fn without_placeholders(text: &str) -> String {
    let mut plain = text.to_string();
    for mark in PLACEHOLDERS {
        plain = plain.replace(mark, "");
    }
    plain
}

/// A setting in front of a command, as in `LC_ALL=C sort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Setting {
    pub name: String,
    pub value: String,
    /// Written `NAME+=value`.
    pub append: bool,
}

/// One redirect of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Redirect {
    /// The operator as written: `>`, `>>`, `<`, `>&`, `<&`, `>|`, `&>`,
    /// `&>>`. The decision also knows `<<` and `<<<`, which the walk never
    /// records.
    pub op: String,
    pub target: String,
    /// The descriptor in front of the operator, as in `2>`.
    pub descriptor: Option<u32>,
    /// The target came from the line as written: no variable and no nested
    /// command was read for it.
    pub target_as_written: bool,
}

/// One single command of the line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Command {
    /// The words of the command with quotes and expansions resolved. A part
    /// that is only known when the line runs holds a placeholder. Empty for
    /// a redirect that stands alone.
    pub argv: Vec<String>,
    /// The settings in front of the command.
    pub settings: Vec<Setting>,
    pub redirects: Vec<Redirect>,
    /// The command's own text. A text with a `$name` or a line break in it
    /// is put together again from the settings and the words.
    pub text: String,
    /// The text holds a `*`, `?` or `[` outside quotes.
    pub unquoted_pattern: bool,
    /// Per word of `argv`: does it hold a file pattern outside quotes. A
    /// test in brackets, a declaration, an `unset` and a stand-in have none.
    pub word_patterns: Option<Vec<bool>>,
    /// Every word came from the line as written: no variable and no nested
    /// command was read for this command.
    pub words_as_written: bool,
    /// A here-document was put into a word as text and holds quotes, so a
    /// scan of the command's text for quotes may be off.
    pub quote_scan_may_be_off: bool,
    /// The positions in `argv` of words written `"$PWD/…"` or `"$(pwd)/…"`
    /// while the line had not set `PWD`.
    pub at_shell_folder: Vec<usize>,
    /// The command is an operand of a chain of `&&` at the top of the line.
    pub and_chain_operand: bool,
    /// A declaration whose operand was written `NAME+=value`.
    pub operand_appends: bool,
}

impl Command {
    /// The record that keeps a construct without a command of its own
    /// visible to the checks on a command's text: `true`, with the
    /// construct's text.
    pub(crate) fn stand_in(text: &str) -> Self {
        Self {
            argv: vec!["true".to_string()],
            text: text.to_string(),
            unquoted_pattern: super::scan::unquoted_pattern(text),
            words_as_written: true,
            ..Self::default()
        }
    }
}

/// What the walk found when it could follow the line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Analysis {
    /// Every single command of the line in order, also those inside loops,
    /// branches and nested commands.
    pub commands: Vec<Command>,
    /// The names the line assigns on their own, without a command.
    pub bare_assignment_names: Vec<String>,
    /// The line holds a `for`, `while` or `until` loop.
    pub has_loop: bool,
    /// A word took the value the line had assigned to a variable.
    pub uses_assigned_value: bool,
    /// The line read `$!` before it had sent anything to the background.
    pub reads_unset_job_id: bool,
    /// A later pass of a loop would see other values than the first.
    pub later_loop_passes_differ: bool,
    /// A word of a `for` loop may reach the network. Only set on Windows,
    /// whose rules are not built.
    pub for_word_may_reach_network: bool,
}

/// The walk could not follow the line, so the line is not read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused;

/// The result of the walk.
pub(crate) type Walked = Result<Analysis, Refused>;
