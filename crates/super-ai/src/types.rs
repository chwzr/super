//! Unified message model shared by every provider adapter.
//!
//! Serde renames keep the JSON wire shape compatible with pi's session
//! format v3 (camelCase fields, `role`/`type` tag strings).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Milliseconds since the Unix epoch.
pub type TimestampMs = i64;

pub fn now_ms() -> TimestampMs {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ContentBlock {
    #[serde(rename_all = "camelCase")]
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_signature: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking_signature: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        redacted: bool,
    },
    #[serde(rename_all = "camelCase")]
    Image {
        /// Base64-encoded image bytes.
        data: String,
        mime_type: String,
    },
    #[serde(rename = "toolCall", rename_all = "camelCase")]
    ToolCall(ToolCall),
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        ContentBlock::Text {
            text: text.into(),
            text_signature: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Cost {
    pub input: f64,
    pub output: f64,
    #[serde(rename = "cacheRead")]
    pub cache_read: f64,
    #[serde(rename = "cacheWrite")]
    pub cache_write: f64,
    pub total: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(default)]
    pub cache_write_1h: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_read_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    pub total_tokens: u64,
    pub cost: Cost,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.cache_write_1h += other.cache_write_1h;
        self.cache_read_available |= other.cache_read_available;
        if let Some(r) = other.reasoning {
            *self.reasoning.get_or_insert(0) += r;
        }
        self.total_tokens += other.total_tokens;
        self.cost.input += other.cost.input;
        self.cost.output += other.cost.output;
        self.cost.cache_read += other.cost.cache_read;
        self.cost.cache_write += other.cost.cache_write;
        self.cost.total += other.cost.total;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    Pending,
    #[default]
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
}

/// User message content: either a bare string or typed blocks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl UserContent {
    pub fn as_text(&self) -> String {
        match self {
            UserContent::Text(t) => t.clone(),
            UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    pub content: UserContent,
    /// What the user typed, when `content` is what the session made of it
    /// for the model: a typed skill command arrives as the blocks of the
    /// skill. Clients show this in place of the content. No provider reads
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<String>,
    pub timestamp: TimestampMs,
}

/// A message of the role `system` inside a conversation: what the harness
/// itself tells the model after the conversation began, such as a list
/// that would otherwise change the system prompt from turn to turn.
///
/// A provider that accepts such a message gets it in the role its API has
/// for it ([`crate::Model::accepts_system_messages`]). Every other provider
/// gets its text in the user role, marked as coming from the system
/// ([`system_messages_as_user`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMessage {
    /// What the message brings, for clients: they decide by it what to
    /// show. No provider reads it.
    pub kind: String,
    /// The text the model reads.
    pub content: String,
    pub timestamp: TimestampMs,
}

impl SystemMessage {
    /// The message's text for the user role: between `<system-reminder>`
    /// tags, so the model can tell it from what the user wrote.
    pub fn reminder(&self) -> String {
        format!("<system-reminder>\n{}\n</system-reminder>", self.content)
    }

    /// The message as a user-role message of its own, for a provider that
    /// takes no system-role message inside a conversation.
    pub fn as_user(&self) -> UserMessage {
        UserMessage {
            content: UserContent::Text(self.reminder()),
            typed: None,
            timestamp: self.timestamp,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    pub content: Vec<ContentBlock>,
    pub api: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// Exact provider-native effort used for this response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    pub usage: Usage,
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    pub timestamp: TimestampMs,
}

impl AssistantMessage {
    pub fn empty(api: &str, provider: &str, model: &str) -> Self {
        AssistantMessage {
            content: Vec::new(),
            api: api.to_string(),
            provider: provider.to_string(),
            model: model.to_string(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            usage: Usage::default(),
            stop_reason: StopReason::Pending,
            error_message: None,
            raw_stop_reason: None,
            timestamp: now_ms(),
        }
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(|c| match c {
            ContentBlock::ToolCall(tc) => Some(tc),
            _ => None,
        })
    }

    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|c| match c {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub is_error: bool,
    pub timestamp: TimestampMs,
}

/// A message the LLM providers understand, tagged by `role`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum Message {
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
    System(SystemMessage),
}

/// `messages` for a provider that takes no system-role message inside a
/// conversation: the text of each one goes into the user role between
/// `<system-reminder>` tags ([`SystemMessage::reminder`]). After a user
/// message it becomes the end of that message, so the user's own words stay
/// the turn's request; anywhere else it is a user-role message of its own.
pub fn system_messages_as_user(messages: Vec<Message>) -> Vec<Message> {
    if !messages
        .iter()
        .any(|message| matches!(message, Message::System(_)))
    {
        return messages;
    }
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    for message in messages {
        let Message::System(system) = message else {
            out.push(message);
            continue;
        };
        match out.last_mut() {
            Some(Message::User(user)) => match &mut user.content {
                UserContent::Text(text) => {
                    text.push_str("\n\n");
                    text.push_str(&system.reminder());
                }
                UserContent::Blocks(blocks) => blocks.push(ContentBlock::text(system.reminder())),
            },
            _ => out.push(Message::User(system.as_user())),
        }
    }
    out
}

/// Tool definition surfaced to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON schema object for the arguments.
    pub parameters: Value,
}

/// Everything a provider request needs besides the model.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub system_prompt: Option<String>,
    /// Provider-native prefix for OpenAI Responses requests. This can contain
    /// opaque server-compaction items that are not common chat messages.
    pub openai_responses_input: Option<Vec<Value>>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
}

/// Requested reasoning effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ThinkingLevel {
    #[default]
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            ThinkingLevel::Off => "off",
            ThinkingLevel::Minimal => "minimal",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Xhigh => "xhigh",
            ThinkingLevel::Max => "max",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "off" => ThinkingLevel::Off,
            "minimal" => ThinkingLevel::Minimal,
            "low" => ThinkingLevel::Low,
            "medium" => ThinkingLevel::Medium,
            "high" => ThinkingLevel::High,
            "xhigh" => ThinkingLevel::Xhigh,
            "max" => ThinkingLevel::Max,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_json_shape_matches_pi() {
        let msg = Message::ToolResult(ToolResultMessage {
            tool_call_id: "call_1".into(),
            tool_name: "bash".into(),
            content: vec![ContentBlock::text("hi")],
            details: None,
            usage: None,
            is_error: false,
            timestamp: 123,
        });
        let v = serde_json::to_value(&msg).unwrap();
        assert_eq!(v["role"], "toolResult");
        assert_eq!(v["toolCallId"], "call_1");
        assert_eq!(v["content"][0]["type"], "text");

        let tc = ContentBlock::ToolCall(ToolCall {
            id: "1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "x"}),
            thought_signature: None,
        });
        let v = serde_json::to_value(&tc).unwrap();
        assert_eq!(v["type"], "toolCall");

        let mut assistant = AssistantMessage::empty("anthropic-messages", "anthropic", "claude");
        assistant.provider_thinking_level = Some("xhigh".into());
        let v = serde_json::to_value(assistant).unwrap();
        assert_eq!(v["providerThinkingLevel"], "xhigh");
    }

    #[test]
    fn a_system_message_has_the_role_system_and_its_kind() {
        let message = Message::System(SystemMessage {
            kind: "session_lists".into(),
            content: "a list".into(),
            timestamp: 7,
        });
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "role": "system",
                "kind": "session_lists",
                "content": "a list",
                "timestamp": 7,
            })
        );
        assert_eq!(serde_json::from_value::<Message>(value).unwrap(), message);
    }

    #[test]
    fn a_user_message_carries_what_the_user_typed_only_when_it_differs() {
        let plain = Message::User(UserMessage {
            content: UserContent::Text("hi".into()),
            typed: None,
            timestamp: 1,
        });
        let value = serde_json::to_value(&plain).unwrap();
        assert!(value.get("typed").is_none());
        // A stored message from before the field existed still loads.
        assert_eq!(serde_json::from_value::<Message>(value).unwrap(), plain);

        let expanded = Message::User(UserMessage {
            content: UserContent::Blocks(vec![ContentBlock::text("the skill")]),
            typed: Some("/review src".into()),
            timestamp: 1,
        });
        let value = serde_json::to_value(&expanded).unwrap();
        assert_eq!(value["typed"], "/review src");
        assert_eq!(serde_json::from_value::<Message>(value).unwrap(), expanded);
    }

    #[test]
    fn a_provider_without_system_messages_gets_them_in_the_user_role() {
        let user = |content: UserContent| {
            Message::User(UserMessage {
                content,
                typed: None,
                timestamp: 1,
            })
        };
        let system = |text: &str| {
            Message::System(SystemMessage {
                kind: "test".into(),
                content: text.into(),
                timestamp: 2,
            })
        };
        let mut assistant = AssistantMessage::empty("api", "provider", "model");
        assistant.content.push(ContentBlock::text("answer"));
        let image = ContentBlock::Image {
            data: "aGk=".into(),
            mime_type: "image/png".into(),
        };
        let converted = system_messages_as_user(vec![
            user(UserContent::Text("first".into())),
            system("one"),
            system("two"),
            Message::Assistant(assistant.clone()),
            system("after an answer"),
            user(UserContent::Blocks(vec![image.clone()])),
            system("three"),
        ]);
        assert_eq!(
            converted,
            vec![
                // After the user's words, in the same message.
                user(UserContent::Text(
                    "first\n\n<system-reminder>\none\n</system-reminder>\n\n<system-reminder>\ntwo\n</system-reminder>"
                        .into()
                )),
                Message::Assistant(assistant),
                // With no user message before it, a message of its own.
                Message::User(UserMessage {
                    content: UserContent::Text(
                        "<system-reminder>\nafter an answer\n</system-reminder>".into()
                    ),
                    typed: None,
                    timestamp: 2,
                }),
                user(UserContent::Blocks(vec![
                    image,
                    ContentBlock::text("<system-reminder>\nthree\n</system-reminder>"),
                ])),
            ]
        );
        // Without a system message nothing changes.
        let plain = vec![user(UserContent::Text("only".into()))];
        assert_eq!(system_messages_as_user(plain.clone()), plain);
    }

    #[test]
    fn stop_reason_camel_case() {
        assert_eq!(
            serde_json::to_value(StopReason::ToolUse).unwrap(),
            "toolUse"
        );
    }

    #[test]
    fn cache_metric_availability_is_optional_and_accumulates() {
        let missing = serde_json::to_value(Usage::default()).unwrap();
        assert!(missing.get("cacheReadAvailable").is_none());

        let mut total = Usage::default();
        total.add(&Usage {
            cache_read_available: true,
            ..Default::default()
        });
        assert!(total.cache_read_available);
        assert_eq!(
            serde_json::to_value(total).unwrap()["cacheReadAvailable"],
            true
        );
    }
}
