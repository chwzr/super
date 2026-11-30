//! The tools of the agent system: `Agent` starts an agent, `SendMessage`
//! writes to one (or, from an agent, to the session's main conversation or
//! to an agent above it), and `ListAgents` lists the agents of the session.
//! `TaskStop` stops a background agent like any other background task.
//!
//! Two settings of the session decide which texts the tools show the model
//! (`super::texts`): `enableForkSubagents` whether `Agent` tells of the
//! type `fork`, and `enableAgentTeams` whether `SendMessage` and
//! `ListAgents` tell of teammates and other sessions, `SendMessage` has
//! `notify_when_idle` and `Agent` shows its `name` parameter. `Agent` takes
//! a `name` also while it does not show the parameter.

use super::registry::{AgentRequest, Delivery, Isolation, Started, sessions_above};
use super::texts;
use crate::child_turn::{AgentStatus, ChildTurnOutcome};
use crate::notifications::{Priority, agent_message, escape};
use crate::session_runner::AgentSession;
use anyhow::Context as _;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Weak};
use super_agent::placeholder::tool_parameter;
use super_agent::tools::arguments::{boolean, drop_nulls};
use super_agent::{AgentTool, ExecutionMode, ToolResult, ToolUpdateSink};
use super_ai::ContentBlock;
use tokio_util::sync::CancellationToken;

/// The address of the session's main conversation, for `SendMessage`: the
/// session no agent started, however deep the sender is. It is also who a
/// message of the main conversation is from.
pub const MAIN: &str = "main";

/// How many agents one page of `ListAgents` holds.
pub const PAGE_SIZE: usize = 50;

/// How many characters of the summary of a `SendMessage` call are kept; a
/// longer one is cut to them.
pub const SUMMARY_LENGTH: usize = 200;

/// `Agent`, `SendMessage` and `ListAgents`, bound to `session`.
pub(crate) fn agent_tools(session: Weak<AgentSession>) -> Vec<super_agent::DynTool> {
    vec![
        Arc::new(LaunchAgentTool {
            session: session.clone(),
        }),
        Arc::new(SendMessageTool {
            session: session.clone(),
        }),
        Arc::new(ListAgentsTool { session }),
    ]
}

fn session_of(session: &Weak<AgentSession>) -> anyhow::Result<Arc<AgentSession>> {
    session
        .upgrade()
        .context("The session has ended, so it has no agents.")
}

/// `schema`, the schema of a parameter, with its description.
fn described(mut schema: Value, description: String) -> Value {
    schema["description"] = Value::String(description);
    schema
}

/// What `setting` says of the tool's session; `false`, as the settings are
/// until they say otherwise, for a tool whose session has ended.
fn switched_on(session: &Weak<AgentSession>, setting: fn(&AgentSession) -> bool) -> bool {
    session.upgrade().is_some_and(|session| setting(&session))
}

pub struct LaunchAgentTool {
    session: Weak<AgentSession>,
}

impl LaunchAgentTool {
    /// Whether the session offers the agent type `fork`.
    fn fork_offered(&self) -> bool {
        switched_on(&self.session, AgentSession::fork_agents_enabled)
    }

    /// The schema of the tool's arguments, with the `name` parameter when
    /// `named`: the model is shown it only while agent teams are on.
    fn schema(&self, named: bool) -> Value {
        let fork_offered = self.fork_offered();
        let p = |name, schema| described(schema, texts::agent_parameter(name, fork_offered));
        let mut properties = serde_json::Map::new();
        for (name, schema) in [
            ("description", json!({"type": "string"})),
            ("prompt", json!({"type": "string"})),
            ("subagent_type", json!({"type": "string"})),
            ("name", json!({"type": "string"})),
            ("model", json!({"type": "string"})),
            ("effort", json!({"type": "string"})),
            ("run_in_background", json!({"type": "boolean"})),
            (
                "isolation",
                json!({"type": "string", "enum": ["worktree", "remote"]}),
            ),
        ] {
            if named || name != "name" {
                properties.insert(name.to_string(), p(name, schema));
            }
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": ["description", "prompt"],
            "additionalProperties": false,
        })
    }
}

#[derive(Deserialize)]
struct AgentArgs {
    description: String,
    prompt: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    subagent_type: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    run_in_background: Option<bool>,
    #[serde(default)]
    isolation: Option<String>,
}

#[async_trait::async_trait]
impl AgentTool for LaunchAgentTool {
    fn name(&self) -> &str {
        "Agent"
    }

    fn advanced_only(&self) -> bool {
        true
    }

    fn description(&self) -> String {
        texts::agent_description(self.fork_offered())
    }

    /// `name` is a parameter the model sees only while the session tells
    /// of agent teams.
    fn parameters(&self) -> Value {
        self.schema(switched_on(
            &self.session,
            AgentSession::agent_teams_enabled,
        ))
    }

    /// A call may give a `name` whether or not the parameter is shown.
    fn accepted_parameters(&self) -> Value {
        self.schema(true)
    }

    fn prepare_arguments(&self, mut args: Value) -> Value {
        if let Some(object) = args.as_object_mut() {
            drop_nulls(
                object,
                &[
                    "subagent_type",
                    "name",
                    "model",
                    "effort",
                    "run_in_background",
                    "isolation",
                ],
            );
            boolean(object, "run_in_background");
        }
        args
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        let args: AgentArgs = serde_json::from_value(args)?;
        let session = session_of(&self.session)?;
        let registry = session
            .agent_registry()
            .context("This session cannot start agents.")?;
        let isolation = match args.isolation.as_deref() {
            None => None,
            Some("worktree") => Some(Isolation::Worktree),
            Some("remote") => Some(Isolation::Remote),
            Some(other) => anyhow::bail!(
                "isolation '{other}' is not one of worktree and remote; leave it out to run the agent in this folder."
            ),
        };
        let request = AgentRequest {
            name: args.name,
            description: args.description,
            prompt: args.prompt,
            agent_type: args.subagent_type,
            model: args.model,
            effort: args.effort,
            background: args.run_in_background.unwrap_or(true),
            isolation,
        };
        match registry.start(request, tool_call_id, cancel).await? {
            Started::Background(agent) => {
                let mut text = format!("Agent {} runs in the background.", agent.id);
                if let Some(file) = &agent.session_file {
                    text.push_str(&format!(
                        " Its transcript is written to {}.",
                        file.display()
                    ));
                }
                if let Some(worktree) = &agent.worktree {
                    text.push_str(&format!(
                        " It works in the worktree {} on the branch {}.",
                        worktree.path.display(),
                        worktree.branch
                    ));
                }
                Ok(ToolResult {
                    content: vec![ContentBlock::text(text)],
                    details: json!({"agent": agent}),
                    ..Default::default()
                })
            }
            Started::Finished(agent, outcome) => Ok(finished_result(
                &agent.id,
                agent_details(&agent, &outcome),
                &outcome,
            )),
        }
    }
}

pub(crate) fn agent_details(agent: &super::AgentInfo, outcome: &ChildTurnOutcome) -> Value {
    json!({
        "agent": agent,
        "usage": {
            "subagentTokens": outcome.usage.total_tokens,
            "toolUses": outcome.tool_uses,
            "durationMs": u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX),
        },
    })
}

/// The result of an agent that ran in the caller's turn: its report, then
/// its id, what it used and the worktree it left with changes in it.
pub(crate) fn finished_result(id: &str, details: Value, outcome: &ChildTurnOutcome) -> ToolResult {
    let mut usage = format!(
        "<agent-result>\n<agent-id>{id}</agent-id>\n<usage><subagent_tokens>{}</subagent_tokens><tool_uses>{}</tool_uses><duration_ms>{}</duration_ms></usage>\n",
        details["usage"]["subagentTokens"],
        details["usage"]["toolUses"],
        details["usage"]["durationMs"],
    );
    if let (Some(path), Some(branch)) = (
        details["agent"]["worktree"]["path"].as_str(),
        details["agent"]["worktree"]["branch"].as_str(),
    ) {
        usage.push_str(&format!(
            "<worktree-path>{}</worktree-path>\n<worktree-branch>{}</worktree-branch>\n",
            escape(path),
            escape(branch)
        ));
    }
    usage.push_str("</agent-result>");
    let (report, is_error) = match outcome.status {
        AgentStatus::Completed => (outcome.result.clone().unwrap_or_default(), false),
        AgentStatus::Failed => (
            format!(
                "Agent {id} failed: {}",
                outcome.error.as_deref().unwrap_or("the agent failed")
            ),
            true,
        ),
        AgentStatus::Interrupted => (format!("Agent {id} was stopped."), true),
    };
    ToolResult {
        content: vec![ContentBlock::text(report), ContentBlock::text(usage)],
        details,
        is_error,
        ..Default::default()
    }
}

pub struct SendMessageTool {
    session: Weak<AgentSession>,
}

impl SendMessageTool {
    /// Whether the session tells its model of teammates and other sessions.
    fn agent_teams(&self) -> bool {
        switched_on(&self.session, AgentSession::agent_teams_enabled)
    }
}

#[derive(Deserialize)]
struct SendArgs {
    to: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    notify_when_idle: Option<bool>,
}

#[async_trait::async_trait]
impl AgentTool for SendMessageTool {
    fn name(&self) -> &str {
        "SendMessage"
    }

    fn advanced_only(&self) -> bool {
        true
    }

    /// Alone in its place among the calls of one answer: after an `Agent`
    /// call before it has started its agent, and before the next message,
    /// so that messages arrive in the order they were sent.
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn description(&self) -> String {
        texts::send_message_description(self.agent_teams())
    }

    /// `notify_when_idle` is a parameter only while the session tells of
    /// other sessions: it asks for a notice from one.
    fn parameters(&self) -> Value {
        let agent_teams = self.agent_teams();
        let p = |name, schema| described(schema, texts::send_message_parameter(name, agent_teams));
        let mut properties = json!({
            "to": p("to", json!({
                "type": "string",
                "allOf": [
                    {"pattern": "^[^\\n\\r]*$"},
                    {"pattern": "^[\\s\\S]{0,300}$"},
                ],
            })),
            "summary": p("summary", json!({"type": "string"})),
            "message": p("message", json!({"type": "string", "default": ""})),
        });
        if agent_teams {
            properties["notify_when_idle"] = p("notify_when_idle", json!({"type": "boolean"}));
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": ["to", "message"],
            "additionalProperties": false,
        })
    }

    fn prepare_arguments(&self, mut args: Value) -> Value {
        if let Some(object) = args.as_object_mut() {
            drop_nulls(object, &["summary", "notify_when_idle"]);
            boolean(object, "notify_when_idle");
        }
        args
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        let args: SendArgs = serde_json::from_value(args)?;
        if args.notify_when_idle == Some(true) {
            anyhow::bail!("notify_when_idle is not available; leave it out.");
        }
        let to = args.to.trim();
        if to.is_empty() {
            anyhow::bail!("to is empty; give the id or name of an agent, or main.");
        }
        if args.message.trim().is_empty() {
            anyhow::bail!("message is empty; give the text to send.");
        }
        // The summary is for whoever watches the sender: it stays in this
        // call's details and is not handed to the receiver. A long one is
        // cut, not refused.
        let summary: Option<String> = args
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|summary| !summary.is_empty())
            .map(|summary| summary.chars().take(SUMMARY_LENGTH).collect());
        let session = session_of(&self.session)?;
        // Who the message is from: the main conversation, or this agent.
        let from = session
            .agent_link()
            .map_or_else(|| MAIN.to_string(), |link| link.id.clone());

        // The sessions above this one, the main conversation last.
        let above = sessions_above(&session);
        if to == MAIN {
            let above = above?;
            let main = above
                .last()
                .context("This is the main session; give the id or name of one of its agents.")?;
            main.queue_entry(agent_message(&from, MAIN, &args.message), Priority::Next);
            return Ok(ToolResult {
                content: vec![ContentBlock::text("Sent to main.")],
                details: with_summary(json!({"to": MAIN, "from": from}), summary),
                ..Default::default()
            });
        }
        // An agent above this one, by its id: the answer to a message whose
        // `from` named it.
        if let Some(agent) = above
            .iter()
            .flatten()
            .find(|agent| agent.agent_link().is_some_and(|link| link.id == to))
        {
            agent.queue_entry(agent_message(&from, to, &args.message), Priority::Next);
            return Ok(ToolResult {
                content: vec![ContentBlock::text(format!("Sent to agent {to}."))],
                details: with_summary(json!({"to": to, "from": from}), summary),
                ..Default::default()
            });
        }

        let registry = session.agent_registry().context(
            "This agent has no agents of its own to write to; write to main, or to an agent above it by its id.",
        )?;
        let (text, agent, resumed) = match registry.send(&from, to, &args.message, tool_call_id)? {
            Delivery::Queued(agent) => (
                format!(
                    "Agent {} runs; the message reaches it at its next step.",
                    agent.id
                ),
                agent,
                false,
            ),
            Delivery::Resumed(agent) => (
                format!(
                    "Agent {} had ended; the message resumes it in the background.",
                    agent.id
                ),
                agent,
                true,
            ),
        };
        Ok(ToolResult {
            content: vec![ContentBlock::text(text)],
            details: with_summary(
                json!({"to": agent.id, "agent": agent, "resumed": resumed}),
                summary,
            ),
            ..Default::default()
        })
    }
}

/// `details` of a `SendMessage` result with the call's `summary`, when it
/// gave one: where clients find it, since the message that is delivered
/// does not carry it.
fn with_summary(mut details: Value, summary: Option<String>) -> Value {
    if let Some(summary) = summary {
        details["summary"] = Value::String(summary);
    }
    details
}

pub struct ListAgentsTool {
    session: Weak<AgentSession>,
}

/// An agent as the listing's details give it to clients: its id, its name
/// when it has one, its ref, its description, its type and its status.
fn listing_entry(agent: &super::AgentInfo) -> Value {
    let mut entry = json!({"id": agent.id});
    if let Some(name) = &agent.name {
        entry["name"] = json!(name);
    }
    entry["ref"] = json!(agent.short_ref);
    entry["description"] = json!(agent.description);
    entry["type"] = json!(agent.agent_type);
    entry["status"] = json!(agent.status);
    entry
}

/// What sets the fields of a row of the listing apart.
const FIELD_BREAK: &str = "  ·  ";

/// One row of the listing: the agent's name with its ref, its id, its type
/// and its status. An agent without a name has its id in the name's place,
/// since that is what a message to it names, and the id is not said twice.
fn listing_row(agent: &super::AgentInfo) -> String {
    let mut fields = match &agent.name {
        Some(name) => vec![format!("{name} [{}]", agent.short_ref), agent.id.clone()],
        None => vec![format!("{} [{}]", agent.id, agent.short_ref)],
    };
    fields.push(agent.agent_type.clone());
    fields.push(agent.status.to_string());
    format!("  {}", fields.join(FIELD_BREAK))
}

/// The listing as the model reads it: one section for each kind of agent,
/// which here is the one kind a session reaches, the agents it started. The
/// section has a heading with the number of its agents (`total`) and a row
/// for each agent of the page. When more agents follow the page, the last
/// line gives the cursor that lists them (`next`).
fn listing_text(page: &[super::AgentInfo], total: usize, next: Option<usize>) -> String {
    let mut lines = vec![format!("Subagents ({total}):")];
    lines.extend(page.iter().map(listing_row));
    if let Some(next) = next {
        lines.push(format!(
            "Next page ({} more): cursor \"{next}\"",
            total.saturating_sub(next)
        ));
    }
    lines.join("\n")
}

#[async_trait::async_trait]
impl AgentTool for ListAgentsTool {
    fn name(&self) -> &str {
        "ListAgents"
    }

    fn advanced_only(&self) -> bool {
        true
    }

    /// Alone in its place among the calls of one answer, so that it lists
    /// the agents the calls before it started.
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn description(&self) -> String {
        texts::list_agents_description(switched_on(
            &self.session,
            AgentSession::agent_teams_enabled,
        ))
    }

    fn parameters(&self) -> Value {
        let p = |name, schema| described(schema, tool_parameter("ListAgents", name));
        json!({
            "type": "object",
            "properties": {
                "channel": p("channel", json!({"type": "string", "maxLength": 256})),
                "q": p("q", json!({"type": "string", "maxLength": 256})),
                "cursor": p("cursor", json!({"type": "string", "maxLength": 256})),
            },
            "additionalProperties": false,
        })
    }

    /// A cursor written as a number is the cursor the listing gave.
    fn prepare_arguments(&self, mut args: Value) -> Value {
        if let Some(object) = args.as_object_mut() {
            drop_nulls(object, &["channel", "q", "cursor"]);
            if let Some(cursor) = object.get("cursor").and_then(Value::as_u64) {
                object.insert("cursor".into(), Value::String(cursor.to_string()));
            }
        }
        args
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        // `channel` and `q` are accepted and not used: the list is this
        // session's agents.
        let session = session_of(&self.session)?;
        let registry = session
            .agent_registry()
            .context("This session has no agents to list.")?;
        let start = match args["cursor"].as_str().map(str::trim) {
            None | Some("") => 0,
            Some(cursor) => cursor.parse::<usize>().ok().with_context(|| {
                format!("cursor '{cursor}' is not one ListAgents gave; leave it out to list from the start.")
            })?,
        };
        // The agents this session started that run or stopped running a
        // moment ago; a workflow's or a job's children run as their workflow
        // or job says.
        let agents = registry.listed();
        let page: Vec<super::AgentInfo> =
            agents.iter().skip(start).take(PAGE_SIZE).cloned().collect();
        let next = Some(start.saturating_add(PAGE_SIZE)).filter(|next| *next < agents.len());
        // The model reads the listing as text; clients get it as data.
        let mut details = json!({"agents": page.iter().map(listing_entry).collect::<Vec<Value>>()});
        if let Some(next) = next {
            details["nextCursor"] = Value::String(next.to_string());
        }
        Ok(ToolResult {
            content: vec![ContentBlock::text(listing_text(&page, agents.len(), next))],
            details,
            ..Default::default()
        })
    }
}
