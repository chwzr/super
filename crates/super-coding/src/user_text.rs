//! What a user typed, beside what the model reads of it.
//!
//! The two differ when a host or the session made something else of the
//! input for the model: a paste shown as one line, a file the input names,
//! a typed skill command that arrives as the skill's blocks. Clients show
//! what the user typed ([`shown_text`]).
//!
//! It is kept in one of two places:
//!
//! - the message's `typed` field ([`super_ai::UserMessage::typed`]), which
//!   the session sets when it expands a typed skill command;
//! - a first line of the message's text, `<!-- super-user-display:… -->`
//!   with the typed text in base64 ([`stored_user_text`]), which the
//!   terminal writes for its own expansions and stored sessions hold.

use base64::Engine as _;
use super_ai::UserMessage;

const USER_DISPLAY_PREFIX: &str = "<!-- super-user-display:";
const USER_DISPLAY_SUFFIX: &str = " -->";

/// The text of a user's message that holds `model_text` for the model and
/// keeps `display_text`, what the user typed, in a first line of its own.
/// The same text when the two do not differ.
pub fn stored_user_text(display_text: &str, model_text: &str) -> String {
    if display_text == model_text {
        return model_text.to_string();
    }
    let display = base64::engine::general_purpose::STANDARD_NO_PAD.encode(display_text);
    format!("{USER_DISPLAY_PREFIX}{display}{USER_DISPLAY_SUFFIX}\n{model_text}")
}

/// What the user typed and what the model reads, from a text
/// [`stored_user_text`] made: `None` and the whole text when it has no such
/// first line.
pub fn split_display(stored_text: &str) -> (Option<String>, &str) {
    let Some((header, rest)) = stored_text.split_once('\n') else {
        return (None, stored_text);
    };
    let display = header
        .strip_prefix(USER_DISPLAY_PREFIX)
        .and_then(|value| value.strip_suffix(USER_DISPLAY_SUFFIX))
        .and_then(|encoded| {
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(encoded)
                .ok()
        })
        .and_then(|bytes| String::from_utf8(bytes).ok());
    match display {
        Some(display) => (Some(display), rest),
        None => (None, stored_text),
    }
}

/// What the user typed, from the text of a stored message.
pub fn visible_user_text(stored_text: &str) -> String {
    match split_display(stored_text) {
        (Some(display), _) => display,
        (None, text) => text.to_string(),
    }
}

/// What a client shows for a user's message: what the user typed.
pub fn shown_text(message: &UserMessage) -> String {
    match &message.typed {
        Some(typed) => typed.clone(),
        None => visible_user_text(&message.content.as_text()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super_ai::UserContent;

    #[test]
    fn the_typed_text_is_kept_beside_the_models_and_shown() {
        assert_eq!(stored_user_text("same", "same"), "same");
        let stored = stored_user_text("[paste #1 +3 lines]", "one\ntwo\nthree");
        assert!(stored.ends_with("\none\ntwo\nthree"));
        assert_eq!(visible_user_text(&stored), "[paste #1 +3 lines]");
        assert_eq!(
            split_display(&stored),
            (Some("[paste #1 +3 lines]".to_string()), "one\ntwo\nthree")
        );
        // A text without such a first line is what was typed.
        assert_eq!(
            split_display("line one\nline two"),
            (None, "line one\nline two")
        );
        assert_eq!(
            visible_user_text("<!-- a comment -->\ntext"),
            "<!-- a comment -->\ntext"
        );

        let message = |content: &str, typed: Option<&str>| UserMessage {
            content: UserContent::Text(content.into()),
            typed: typed.map(str::to_string),
            timestamp: 0,
        };
        assert_eq!(shown_text(&message("plain", None)), "plain");
        assert_eq!(shown_text(&message(&stored, None)), "[paste #1 +3 lines]");
        // The field wins: the session set it for what it made of the input.
        assert_eq!(
            shown_text(&message("the skill's blocks", Some("/review src"))),
            "/review src"
        );
    }
}
