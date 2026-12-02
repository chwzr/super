//! Running one workflow agent as a real SUPER child session.

use crate::agents::AgentOrigin;
use crate::child_turn::{AgentStatus, ForkTurns};
use crate::session_runner::{AgentSession, SubagentSpec};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use super_workflow::{AgentId, AgentOutcome, AgentRequest, AgentRunner, JournalChange};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Starts each workflow agent as a fresh child session of the parent.
///
/// Workflow agents get their own concurrency budget rather than counting
/// against the agents the `Agent` tool starts: a fan-out wants up to sixteen
/// at once and would otherwise starve behind hand-started children. Each one
/// is an agent of the parent for storage and for clients, of the origin
/// `workflow` with the run's id.
pub(crate) struct SessionAgentRunner {
    parent: Weak<AgentSession>,
    /// The id of the run whose agents this starts.
    run_id: String,
    permits: Arc<Semaphore>,
    tokens: Mutex<HashMap<AgentId, u64>>,
    /// The run's journal file, which every change of the journal is added
    /// to as it is made ([`super::journal`]).
    journal: Option<std::path::PathBuf>,
}

impl SessionAgentRunner {
    pub(crate) fn new(
        parent: Weak<AgentSession>,
        run_id: String,
        concurrency: usize,
        journal: Option<std::path::PathBuf>,
    ) -> SessionAgentRunner {
        SessionAgentRunner {
            parent,
            run_id,
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
            tokens: Mutex::new(HashMap::new()),
            journal,
        }
    }
}

#[async_trait::async_trait]
impl AgentRunner for SessionAgentRunner {
    async fn run_agent(&self, request: AgentRequest, cancel: CancellationToken) -> AgentOutcome {
        if cancel.is_cancelled() {
            return AgentOutcome::Stopped;
        }
        let Some(parent) = self.parent.upgrade() else {
            return AgentOutcome::Failed("the parent session has closed".into());
        };
        let _permit = match self.permits.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return AgentOutcome::Stopped,
        };

        let task_name = task_name_for(&request);
        let canonical_path = format!("/root/{task_name}");
        // Clients see it by the script's label, else by its task name.
        let name = request
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(&task_name);
        let child = match parent.create_subagent_session(SubagentSpec {
            model: request.model.as_deref(),
            effort: request.effort.as_deref(),
            ..SubagentSpec::new(
                name,
                &canonical_path,
                // A workflow agent gets exactly the task the script wrote.
                // Copying the parent conversation would defeat the point of
                // keeping intermediate results out of that conversation.
                ForkTurns::None,
                AgentOrigin::Workflow {
                    run_id: self.run_id.clone(),
                },
            )
        }) {
            Ok(child) => child,
            Err(error) => return AgentOutcome::Failed(format!("{error:#}")),
        };

        let prompt = match &request.schema {
            Some(schema) => format!("{}\n\n{}", request.prompt, schema_instruction(schema)),
            None => request.prompt.clone(),
        };

        let outcome = child
            .run(
                &self.parent,
                super_agent::AgentMessage::user(prompt),
                Some(cancel.clone()),
                request.timeout_ms,
            )
            .await;
        if let Ok(mut tokens) = self.tokens.lock() {
            *tokens.entry(request.index).or_default() += outcome.usage.total_tokens;
        }

        if cancel.is_cancelled() {
            return AgentOutcome::Stopped;
        }
        match outcome.status {
            AgentStatus::Completed => {
                let text = outcome.result.unwrap_or_default();
                match &request.schema {
                    Some(schema) => match parse_structured(&text, schema) {
                        Ok(value) => AgentOutcome::Done(value),
                        // A schema miss is recoverable: the interpreter retries
                        // it when the script asked for retries.
                        Err(reason) => AgentOutcome::Failed(reason),
                    },
                    None => AgentOutcome::Done(Value::String(text)),
                }
            }
            AgentStatus::Interrupted => AgentOutcome::Stopped,
            _ => {
                let error = outcome.error.unwrap_or_else(|| "the agent failed".into());
                if refused_for_a_usage_limit(&error) {
                    AgentOutcome::Refused(error)
                } else {
                    AgentOutcome::Failed(error)
                }
            }
        }
    }

    fn tokens_used(&self, index: AgentId) -> u64 {
        self.tokens
            .lock()
            .ok()
            .and_then(|tokens| tokens.get(&index).copied())
            .unwrap_or(0)
    }

    /// Every agent call is on disk when it starts and again when it ends,
    /// so a run cut off by the end of the process can be resumed after a
    /// restart, and a call that was out then is known as one that never
    /// finished. A run whose journal cannot be written keeps it in memory.
    fn journal_changed(&self, change: JournalChange<'_>) {
        if let Some(path) = &self.journal {
            let _ = super::journal::append(path, change);
        }
    }
}

/// Whether an agent failed with `error` because a usage limit refused its
/// request: the provider said the account is rate limited or out of quota
/// ([`super_ai::auth::accounts::rate_limit_retry_after`], the rule by which
/// a pooled account is rotated away from). An overloaded provider and a
/// server error are failures like any other.
fn refused_for_a_usage_limit(error: &str) -> bool {
    super_ai::auth::accounts::rate_limit_retry_after(error).is_some()
}

/// A task name for the child session: lower-case letters, digits and
/// underscores, at most 64.
fn task_name_for(request: &AgentRequest) -> String {
    let mut name = String::from("wf_");
    for character in request.phase.chars() {
        if name.len() >= 48 {
            break;
        }
        if character.is_ascii_alphanumeric() {
            name.push(character.to_ascii_lowercase());
        } else if !name.ends_with('_') {
            name.push('_');
        }
    }
    if !name.ends_with('_') {
        name.push('_');
    }
    name.push_str(&request.index.to_string());
    name
}

/// Tell the agent to answer with JSON only, and show it the shape.
fn schema_instruction(schema: &Value) -> String {
    let shape = serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string());
    format!(
        "Reply with JSON only, matching this JSON Schema. Do not add any text before or after \
         it, and do not wrap it in a code fence.\n\n{shape}"
    )
}

/// Read the agent's answer as JSON and check it against the schema.
fn parse_structured(text: &str, schema: &Value) -> Result<Value, String> {
    let candidate = strip_code_fence(text.trim());
    let value: Value = serde_json::from_str(candidate)
        .map_err(|error| format!("the agent's answer was not valid JSON: {error}"))?;
    let validator = jsonschema::validator_for(schema)
        .map_err(|error| format!("the schema in this script is not valid: {error}"))?;
    if let Err(error) = validator.validate(&value) {
        return Err(format!(
            "the agent's answer did not match the requested schema: {error}"
        ));
    }
    Ok(value)
}

/// Remove a Markdown code fence, which models add even when asked not to.
fn strip_code_fence(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("```") else {
        return text;
    };
    // Drop an optional language tag on the opening line.
    let rest = match rest.split_once('\n') {
        Some((_language, body)) => body,
        None => return text,
    };
    rest.trim_end()
        .strip_suffix("```")
        .map(str::trim)
        .unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(phase: &str, index: AgentId) -> AgentRequest {
        AgentRequest {
            index,
            prompt: "check it".into(),
            label: None,
            phase: phase.into(),
            model: None,
            effort: None,
            schema: None,
            timeout_ms: None,
        }
    }

    #[test]
    fn task_names_follow_the_subagent_naming_rules() {
        // A child's task name is 1 to 64 lower-case letters, digits, and
        // underscores, the form the session files and the workflow view
        // expect.
        for phase in ["Discover", "Audit files!", "Report / summary", ""] {
            let name = task_name_for(&request(phase, 7));
            assert!(!name.is_empty() && name.len() <= 64, "{name}");
            assert!(
                name.bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
                "{name}"
            );
            assert!(name.ends_with('7'), "{name}");
        }
    }

    #[test]
    fn a_very_long_phase_title_still_yields_a_short_name() {
        let name = task_name_for(&request(&"verification".repeat(20), 3));
        assert!(name.len() <= 64, "{name} is {} bytes", name.len());
    }

    #[test]
    fn each_agent_gets_its_own_task_name() {
        assert_ne!(
            task_name_for(&request("Audit", 1)),
            task_name_for(&request("Audit", 2))
        );
    }

    #[test]
    fn a_usage_limit_is_told_from_other_failures() {
        for error in [
            r#"HTTP 429 Too Many Requests: {"error":{"type":"usage_limit_reached","resets_in_seconds":3600}}"#,
            "You exceeded your current quota. Please retry in 33.47s.",
            "rate limit exceeded",
        ] {
            assert!(refused_for_a_usage_limit(error), "{error}");
        }
        for error in [
            "the agent's answer was not valid JSON: expected value at line 1 column 1",
            "HTTP 503 Service Unavailable: rate limit exceeded upstream",
            "HTTP 529: overloaded",
            "the agent failed",
        ] {
            assert!(!refused_for_a_usage_limit(error), "{error}");
        }
    }

    #[test]
    fn a_fenced_answer_is_unwrapped_before_parsing() {
        let schema = json!({"type": "object", "required": ["files"]});
        let fenced = "```json\n{\"files\": [\"a.rs\"]}\n```";
        let value = parse_structured(fenced, &schema).expect("the fence is stripped");
        assert_eq!(value, json!({"files": ["a.rs"]}));
    }

    #[test]
    fn a_plain_json_answer_parses() {
        let schema = json!({"type": "object"});
        assert_eq!(
            parse_structured("  {\"ok\": true}  ", &schema).unwrap(),
            json!({"ok": true})
        );
    }

    #[test]
    fn an_answer_that_misses_the_schema_is_a_recoverable_failure() {
        let schema = json!({
            "type": "object",
            "required": ["files"],
            "properties": {"files": {"type": "array"}},
        });
        let error = parse_structured("{\"other\": 1}", &schema).unwrap_err();
        assert!(error.contains("did not match the requested schema"));

        let error = parse_structured("not json at all", &schema).unwrap_err();
        assert!(error.contains("not valid JSON"));
    }

    #[test]
    fn the_schema_instruction_shows_the_shape_and_forbids_a_fence() {
        let instruction = schema_instruction(&json!({"type": "object"}));
        assert!(instruction.contains("JSON only"));
        assert!(instruction.contains("code fence"));
        assert!(instruction.contains("\"type\": \"object\""));
    }

    #[test]
    fn text_without_a_fence_is_left_alone() {
        assert_eq!(strip_code_fence("{\"a\": 1}"), "{\"a\": 1}");
        // An unterminated fence is left as-is so the JSON error names the real
        // problem.
        assert_eq!(strip_code_fence("```json\n{"), "```json\n{");
    }
}
