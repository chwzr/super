//! Which texts the agent tools show the model.
//!
//! Two settings choose, and the session that offers the tools says how they
//! stand:
//!
//! - `enableForkSubagents`. While it is off, the texts of `Agent` leave the
//!   agent type `fork` out. In `Agent.description` the sentence on
//!   `subagent_type` gives way to the slot `Agent.description.without_fork`,
//!   and the line on forks and the bracket on a fork's context go. In
//!   `Agent.param.model` and `Agent.param.effort` the sentence on a fork
//!   goes. Everything else stays as the slot has it.
//! - `enableAgentTeams`. While it is off, `SendMessage` and `ListAgents`
//!   show the texts for a session that reaches only the agents it started:
//!   the slots whose keys end in `.own_agents`.
//!
//! The parts on `fork` are found by the words the slots have for them today
//! (the constants below, which are search keys and never sent by
//! themselves). A text that does not have them is shown whole. So when the
//! wording of these parts changes in a slot, the constants follow it; the
//! test at the end of this file fails while they do not fit.

use super_agent::placeholder::{prompt_todo, tool_description, tool_parameter};

/// How `Agent.description` starts its sentence on `subagent_type`, which
/// names `fork`.
const SUBAGENT_TYPE_SENTENCE: &str =
    "When using the Agent tool, specify a subagent_type to select an agent";

/// The line of `Agent.description` on what a fork is for.
const FORK_LINE: &str = "A fork keeps its tool output out of your context. If you are the fork, execute directly — don't re-delegate.";

/// The bracket of `Agent.description` on a fork's context, with the space
/// before it.
const FORK_BRACKET: &str = " (except subagent_type: \"fork\", which inherits your context)";

/// How `Agent.param.model` and `Agent.param.effort` start their sentence on
/// a fork.
const FORK_PARAMETER_SENTENCE: &str = "Ignored for subagent_type: \"fork\"";

/// The slot that holds the sentence on `subagent_type` for a session
/// without `fork`.
const WITHOUT_FORK: &str = "Agent.description.without_fork";

/// What the key of a slot for a session that reaches only its own agents
/// ends in.
const OWN_AGENTS: &str = "own_agents";

/// The description of `Agent`: its slot, without `fork` unless the session
/// offers that type.
pub(crate) fn agent_description(fork_offered: bool) -> String {
    let text = tool_description("Agent");
    if fork_offered {
        return text;
    }
    without_fork(&text, &prompt_todo(WITHOUT_FORK))
}

/// `description`, the text of `Agent.description`, for a session without
/// `fork`: `sentence` in place of its sentence on `subagent_type`, and
/// without its line on forks and its bracket on a fork's context.
fn without_fork(description: &str, sentence: &str) -> String {
    let text = replace_sentence(description, SUBAGENT_TYPE_SENTENCE, sentence);
    without_line(&text, FORK_LINE).replacen(FORK_BRACKET, "", 1)
}

/// The description of the parameter `name` of `Agent`: its slot, and for
/// `model` and `effort` without the sentence on a fork unless the session
/// offers that type.
pub(crate) fn agent_parameter(name: &str, fork_offered: bool) -> String {
    let text = tool_parameter("Agent", name);
    if fork_offered || !matches!(name, "model" | "effort") {
        return text;
    }
    without_sentence(&text, FORK_PARAMETER_SENTENCE)
}

/// The description of `SendMessage`: the long text while agent teams are
/// on, else the one for a session that reaches only its own agents.
pub(crate) fn send_message_description(agent_teams: bool) -> String {
    if agent_teams {
        tool_description("SendMessage")
    } else {
        prompt_todo(&format!("SendMessage.description.{OWN_AGENTS}"))
    }
}

/// The description of the parameter `name` of `SendMessage`. `to`,
/// `summary` and `message` have a text of their own for a session that
/// reaches only its own agents.
pub(crate) fn send_message_parameter(name: &str, agent_teams: bool) -> String {
    if agent_teams || !matches!(name, "to" | "summary" | "message") {
        tool_parameter("SendMessage", name)
    } else {
        tool_parameter("SendMessage", &format!("{name}.{OWN_AGENTS}"))
    }
}

/// The description of `ListAgents`: the long text while agent teams are on,
/// else the one for a session that reaches only its own agents.
pub(crate) fn list_agents_description(agent_teams: bool) -> String {
    if agent_teams {
        tool_description("ListAgents")
    } else {
        prompt_todo(&format!("ListAgents.description.{OWN_AGENTS}"))
    }
}

/// Where the sentence that starts at `from` ends: after the first `.`, `!`
/// or `?` that is followed by white space or ends the text, else at the end
/// of its line.
fn sentence_end(text: &str, from: usize) -> usize {
    let mut characters = text[from..].char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        match character {
            '\n' => return from + index,
            '.' | '!' | '?'
                if characters
                    .peek()
                    .is_none_or(|(_, next)| next.is_whitespace()) =>
            {
                return from + index + character.len_utf8();
            }
            _ => {}
        }
    }
    text.len()
}

/// `text` with `with` in place of the sentence that starts with `start`.
fn replace_sentence(text: &str, start: &str, with: &str) -> String {
    let Some(from) = text.find(start) else {
        return text.to_string();
    };
    let end = sentence_end(text, from);
    format!("{}{with}{}", &text[..from], &text[end..])
}

/// `text` without the sentence that starts with `start`, and without the
/// space that joined it to the sentence beside it.
fn without_sentence(text: &str, start: &str) -> String {
    let Some(from) = text.find(start) else {
        return text.to_string();
    };
    let (before, after) = (&text[..from], &text[sentence_end(text, from)..]);
    if before.is_empty() || before.ends_with('\n') {
        format!("{before}{}", after.trim_start_matches(' '))
    } else {
        format!("{}{after}", before.trim_end_matches(' '))
    }
}

/// `text` without the line that is exactly `line`, and without one of the
/// blank lines that set it apart as a paragraph of its own.
fn without_line(text: &str, line: &str) -> String {
    let mut lines: Vec<&str> = text.split('\n').collect();
    let Some(index) = lines.iter().position(|known| *known == line) else {
        return text.to_string();
    };
    lines.remove(index);
    let blank = |at: Option<usize>| {
        at.and_then(|at| lines.get(at))
            .is_some_and(|l| l.is_empty())
    };
    let (before, after) = (blank(index.checked_sub(1)), blank(Some(index)));
    if before && (after || index == lines.len()) {
        lines.remove(index - 1);
    } else if after && index == 0 {
        lines.remove(0);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sentence_is_replaced_or_left_out_with_the_space_that_joined_it() {
        let text = "One thing. Two (a.b; c) things, e.g.x. Three!\nFour";
        assert_eq!(
            replace_sentence(text, "Two", "2."),
            "One thing. 2. Three!\nFour"
        );
        assert_eq!(without_sentence(text, "Two"), "One thing. Three!\nFour");
        assert_eq!(
            without_sentence(text, "One"),
            "Two (a.b; c) things, e.g.x. Three!\nFour"
        );
        assert_eq!(
            without_sentence(text, "Three"),
            "One thing. Two (a.b; c) things, e.g.x.\nFour"
        );
        // A sentence without a full stop ends with its line or the text.
        assert_eq!(
            without_sentence(text, "Four"),
            "One thing. Two (a.b; c) things, e.g.x. Three!\n"
        );
        assert_eq!(without_sentence("Stay. Go", "Go"), "Stay.");
        // A text without the words stays whole.
        assert_eq!(without_sentence(text, "Five"), text);
        assert_eq!(replace_sentence(text, "Five", "5."), text);
    }

    #[test]
    fn a_line_goes_with_one_of_the_blank_lines_around_it() {
        assert_eq!(without_line("a\n\ngo\n\nb", "go"), "a\n\nb");
        assert_eq!(without_line("a\n\ngo", "go"), "a");
        assert_eq!(without_line("go\n\nb", "go"), "b");
        assert_eq!(without_line("a\ngo\nb", "go"), "a\nb");
        assert_eq!(without_line("a\n\ngo\nb", "go"), "a\n\nb");
        // Only a whole line counts.
        assert_eq!(without_line("a\n\ngo on\n\nb", "go"), "a\n\ngo on\n\nb");
    }

    #[test]
    fn with_fork_and_agent_teams_the_slots_are_shown_as_they_are() {
        assert_eq!(agent_description(true), tool_description("Agent"));
        for name in ["description", "prompt", "model", "effort", "isolation"] {
            assert_eq!(agent_parameter(name, true), tool_parameter("Agent", name));
        }
        assert_eq!(
            send_message_description(true),
            tool_description("SendMessage")
        );
        for name in ["to", "summary", "message", "notify_when_idle"] {
            assert_eq!(
                send_message_parameter(name, true),
                tool_parameter("SendMessage", name)
            );
        }
        assert_eq!(
            list_agents_description(true),
            tool_description("ListAgents")
        );
    }

    #[test]
    fn without_agent_teams_the_slots_for_a_sessions_own_agents_are_shown() {
        assert_eq!(
            send_message_description(false),
            prompt_todo("SendMessage.description.own_agents")
        );
        for name in ["to", "summary", "message"] {
            assert_eq!(
                send_message_parameter(name, false),
                prompt_todo(&format!("SendMessage.param.{name}.own_agents"))
            );
        }
        assert_eq!(
            list_agents_description(false),
            prompt_todo("ListAgents.description.own_agents")
        );
    }

    /// The texts of `Agent` as the slots have them today hold the parts on
    /// `fork` in the words this file looks for: without `fork` nothing of
    /// them names it any more, the sentence for that case stands where the
    /// sentence on `subagent_type` stood, and every other line is as it
    /// was. When this fails after a slot's text changed, change the
    /// constants at the top of this file to the slot's new words.
    #[test]
    fn without_fork_the_texts_of_agent_as_they_are_today_do_not_name_it() {
        let names_fork = |text: &str| text.to_lowercase().contains("fork");
        let whole = tool_description("Agent");
        // Whatever the slot for this case holds stands in the description.
        assert_eq!(
            agent_description(false),
            without_fork(&whole, &prompt_todo(WITHOUT_FORK))
        );
        let mark = "[the sentence for a session without it]";
        let cut = without_fork(&whole, mark);
        // The sentence stands where the other stood: after the same text.
        let sentence = whole.find(SUBAGENT_TYPE_SENTENCE).expect("the sentence");
        assert_eq!(cut.find(mark), Some(sentence));
        assert!(cut[sentence + mark.len()..].starts_with('\n'), "{cut}");
        let rest = cut.replacen(mark, "", 1);
        assert!(!names_fork(&rest), "{rest}");
        // Nothing else went: the lines that never named fork are all there,
        // in their order, and the line of the bracket kept its other words.
        let mut left = rest.lines();
        for line in whole.lines().filter(|line| !line.is_empty()) {
            if !names_fork(line) {
                assert!(left.any(|found| found == line), "{line}");
            }
        }
        let bracket_line = whole
            .lines()
            .find(|line| line.contains(FORK_BRACKET))
            .expect("the bracket");
        assert!(rest.contains(&bracket_line.replacen(FORK_BRACKET, "", 1)));
        // No paragraph break doubled where the line went.
        assert!(whole.contains(&format!("\n\n{FORK_LINE}\n\n")));
        assert!(!cut.contains("\n\n\n"), "{cut}");

        for name in ["model", "effort"] {
            let whole = tool_parameter("Agent", name);
            let cut = agent_parameter(name, false);
            assert!(names_fork(&whole), "{name}");
            assert!(!names_fork(&cut), "{name}: {cut}");
            let sentence = whole.find(FORK_PARAMETER_SENTENCE).expect("the sentence");
            assert_eq!(
                cut,
                format!(
                    "{}{}",
                    whole[..sentence].trim_end(),
                    &whole[sentence_end(&whole, sentence)..]
                ),
                "{name}"
            );
        }
        // The other parameters never named it.
        for name in [
            "description",
            "prompt",
            "subagent_type",
            "run_in_background",
            "isolation",
        ] {
            assert_eq!(agent_parameter(name, false), tool_parameter("Agent", name));
        }
    }
}
