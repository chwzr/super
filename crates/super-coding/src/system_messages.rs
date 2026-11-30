//! What the session itself tells the model inside the conversation, in
//! messages of the role `system`
//! ([`AgentMessage::System`](super_agent::AgentMessage::System)).
//!
//! The session's system prompt stays the same from turn to turn. What may
//! change while a conversation runs, or holds for one turn only, goes into
//! the conversation instead, right after the user's message it comes with:
//!
//! - [`SESSION_LISTS`]: the agent types the `Agent` tool takes and the
//!   skills the `Skill` tool loads, with the first message of a
//!   conversation and again when a list changed or left the context;
//! - [`WORKFLOW_OPT_IN`]: the confirmation that the user asked for this turn
//!   to run as a dynamic workflow, with that turn's message;
//! - [`WORKFLOW_SIZE`]: the size workflows are advised to have, when it is
//!   no longer the one the description of the `Workflow` tool names, with
//!   the user's next message.
//!
//! A provider that takes a system-role message inside a conversation gets
//! these in that role; every other provider gets their text in the user
//! role, between `<system-reminder>` tags
//! ([`super_ai::system_messages_as_user`]). The notices of background
//! tasks, monitor events and messages between agents are not system
//! messages: they stay the user-role messages of [`crate::notifications`].
//!
//! A system message is part of the session history. Its `kind` tells
//! clients what it brings; nothing in it is something the user typed, and a
//! client need not show it.

use super_agent::AgentMessage;

/// `kind` of the system message with the lists of agent types and skills.
pub const SESSION_LISTS: &str = "session_lists";

/// `kind` of the system message that confirms a workflow turn.
pub const WORKFLOW_OPT_IN: &str = "workflow_opt_in";

/// `kind` of the system message that tells of a changed workflow size.
pub const WORKFLOW_SIZE: &str = "workflow_size";

/// The system message with the lists `text` holds.
pub fn session_lists(text: impl Into<String>) -> AgentMessage {
    AgentMessage::system(SESSION_LISTS, text)
}

/// The system message that confirms the user asked for this turn to run as
/// a dynamic workflow: the `Workflow.opt_in` placeholder.
pub fn workflow_opt_in() -> AgentMessage {
    AgentMessage::system(
        WORKFLOW_OPT_IN,
        super_agent::placeholder::prompt_todo("Workflow.opt_in"),
    )
}

/// The system message that tells the model the size workflows are advised
/// to have now: `text` is the notice for that size
/// (`Workflow.notice.size_changed` or `Workflow.notice.size_unrestricted`).
pub fn workflow_size(text: impl Into<String>) -> AgentMessage {
    AgentMessage::system(WORKFLOW_SIZE, text)
}

/// The text of `message` when it is a system message of the kind `kind`.
pub fn text_of<'a>(message: &'a AgentMessage, kind: &str) -> Option<&'a str> {
    match message {
        AgentMessage::System(system) if system.kind == kind => Some(&system.content),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_system_message_says_what_it_brings_and_reaches_the_model_as_one() {
        let lists = session_lists("the lists");
        assert_eq!(text_of(&lists, SESSION_LISTS), Some("the lists"));
        assert_eq!(text_of(&lists, WORKFLOW_OPT_IN), None);
        assert_eq!(
            text_of(&AgentMessage::user("the lists"), SESSION_LISTS),
            None
        );

        let opt_in = workflow_opt_in();
        assert_eq!(
            text_of(&opt_in, WORKFLOW_OPT_IN),
            Some(super_agent::placeholder::prompt_todo("Workflow.opt_in").as_str())
        );
        let converted = super_agent::convert_to_llm(&[AgentMessage::user("go"), opt_in]);
        assert!(matches!(
            converted.as_slice(),
            [super_ai::Message::User(_), super_ai::Message::System(_)]
        ));
    }
}
