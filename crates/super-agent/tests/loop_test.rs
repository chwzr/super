//! Agent-loop tests driven by a scripted fake provider.

use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use super_agent::config::{AgentContext, AgentLoopConfig};
use super_agent::message::AgentMessage;
use super_agent::tool::{AgentTool, ToolResult, ToolUpdateSink};
use super_agent::{AgentEvent, run_agent_loop};
use super_ai::{
    AssistantEvent, AssistantMessage, ContentBlock, EventStream, Model, StopReason, ToolCall,
};
use tokio_util::sync::CancellationToken;

fn fake_model() -> Model {
    serde_json::from_value(json!({
        "id": "fake-model",
        "name": "Fake",
        "api": "fake",
        "provider": "fake",
        "baseUrl": "http://localhost:0",
    }))
    .unwrap()
}

/// Scripted provider: each call pops the next assistant message.
fn scripted_config(responses: Vec<AssistantMessage>) -> AgentLoopConfig {
    let queue = Arc::new(Mutex::new(responses));
    let mut config = AgentLoopConfig::new(fake_model());
    config.stream_fn = Arc::new(move |_, _, _| {
        let (sink, stream) = EventStream::channel();
        let mut queue = queue.lock().unwrap();
        let message = if queue.is_empty() {
            let mut m = AssistantMessage::empty("fake", "fake", "fake-model");
            m.stop_reason = StopReason::Error;
            m.error_message = Some("script exhausted".into());
            m
        } else {
            queue.remove(0)
        };
        sink.send(AssistantEvent::Start {
            partial: message.clone(),
        });
        if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
            sink.error(message);
        } else {
            sink.done(message);
        }
        stream
    });
    config
}

fn assistant_text(text: &str, stop: StopReason) -> AssistantMessage {
    let mut m = AssistantMessage::empty("fake", "fake", "fake-model");
    m.content.push(ContentBlock::text(text));
    m.stop_reason = stop;
    m
}

fn assistant_tool_call(name: &str, args: Value, stop: StopReason) -> AssistantMessage {
    let mut m = AssistantMessage::empty("fake", "fake", "fake-model");
    m.content.push(ContentBlock::ToolCall(ToolCall {
        id: format!("call_{name}"),
        name: name.to_string(),
        arguments: args,
        thought_signature: None,
    }));
    m.stop_reason = stop;
    m
}

fn assistant_tool_batch(name: &str, count: usize) -> AssistantMessage {
    let mut message = AssistantMessage::empty("fake", "fake", "fake-model");
    message.content.extend((0..count).map(|index| {
        ContentBlock::ToolCall(ToolCall {
            id: format!("call_{index}"),
            name: name.to_string(),
            arguments: json!({"value": index.to_string()}),
            thought_signature: None,
        })
    }));
    message.stop_reason = StopReason::ToolUse;
    message
}

struct EchoTool {
    calls: Arc<AtomicUsize>,
}

struct TerminatingTool;

struct MeasuredTool {
    calls: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
    delay: Duration,
}

impl MeasuredTool {
    fn new(delay: Duration) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            delay,
        }
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl AgentTool for MeasuredTool {
    fn name(&self) -> &str {
        "measured"
    }

    fn description(&self) -> String {
        "measure parallel tool dispatch".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]})
    }

    async fn execute(
        &self,
        _id: &str,
        args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let active = self.active.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak.fetch_max(active, Ordering::Relaxed);
        let index = args["value"]
            .as_str()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or_default();
        tokio::time::sleep(self.delay + Duration::from_millis(10 - index.min(10) as u64)).await;
        self.active.fetch_sub(1, Ordering::Relaxed);
        Ok(ToolResult::text(args["value"].as_str().unwrap_or_default()))
    }
}

#[async_trait::async_trait]
impl AgentTool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> String {
        "echo".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]})
    }
    async fn execute(
        &self,
        _id: &str,
        args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if args["value"] == "error" {
            return Ok(ToolResult {
                is_error: true,
                details: json!({"code":"not_found"}),
                ..ToolResult::text("No matching item.")
            });
        }
        Ok(ToolResult::text(format!(
            "echo: {}",
            args["value"].as_str().unwrap_or("")
        )))
    }
}

#[async_trait::async_trait]
impl AgentTool for TerminatingTool {
    fn name(&self) -> &str {
        "finish"
    }

    fn description(&self) -> String {
        "finish the loop".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(
        &self,
        _id: &str,
        _args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        Ok(ToolResult {
            terminate: true,
            ..ToolResult::text("finished")
        })
    }
}

fn collect_events() -> (super_agent::EventSink, Arc<Mutex<Vec<String>>>) {
    let log: Arc<Mutex<Vec<String>>> = Default::default();
    let log2 = log.clone();
    let sink: super_agent::EventSink = Arc::new(move |event: AgentEvent| {
        let tag = match &event {
            AgentEvent::AgentStart => "agent_start".to_string(),
            AgentEvent::AgentEnd { .. } => "agent_end".to_string(),
            AgentEvent::TurnStart => "turn_start".to_string(),
            AgentEvent::TurnEnd { .. } => "turn_end".to_string(),
            AgentEvent::MessageStart { message } => format!("message_start:{}", message.role()),
            AgentEvent::MessageUpdate { .. } => "message_update".to_string(),
            AgentEvent::MessageEnd { message } => format!("message_end:{}", message.role()),
            AgentEvent::ToolExecutionStart { tool_name, .. } => format!("tool_start:{tool_name}"),
            AgentEvent::ToolExecutionUpdate { .. } => "tool_update".to_string(),
            AgentEvent::ToolExecutionEnd { is_error, .. } => format!("tool_end:err={is_error}"),
        };
        log2.lock().unwrap().push(tag);
    });
    (sink, log)
}

#[tokio::test]
async fn simple_turn_no_tools() {
    let config = scripted_config(vec![assistant_text("hello!", StopReason::Stop)]);
    let (sink, log) = collect_events();
    let messages = run_agent_loop(
        vec![AgentMessage::user("hi")],
        AgentContext {
            system_prompt: "sys".into(),
            openai_responses_input: None,
            messages: vec![],
            tools: vec![],
        },
        config,
        CancellationToken::new(),
        sink,
    )
    .await;
    assert_eq!(messages.len(), 2);
    let log = log.lock().unwrap();
    assert_eq!(log.first().unwrap(), "agent_start");
    assert_eq!(log.last().unwrap(), "agent_end");
    assert!(log.contains(&"message_end:assistant".to_string()));
}

#[tokio::test]
async fn returned_tool_errors_preserve_content_and_details() {
    let config = scripted_config(vec![
        assistant_tool_call("echo", json!({"value":"error"}), StopReason::ToolUse),
        assistant_text("handled", StopReason::Stop),
    ]);
    let messages = run_agent_loop(
        vec![AgentMessage::user("find an item")],
        AgentContext {
            tools: vec![Arc::new(EchoTool {
                calls: Default::default(),
            })],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;
    let result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) => Some(result),
            _ => None,
        })
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.details.as_ref().unwrap()["code"], "not_found");
    assert!(
        matches!(&result.content[0], ContentBlock::Text { text, .. } if text == "No matching item.")
    );
}

#[tokio::test]
async fn tool_call_roundtrip() {
    let calls = Arc::new(AtomicUsize::new(0));
    let config = scripted_config(vec![
        assistant_tool_call("echo", json!({"value": "x"}), StopReason::ToolUse),
        assistant_text("done", StopReason::Stop),
    ]);
    let (sink, log) = collect_events();
    let context = AgentContext {
        system_prompt: String::new(),
        openai_responses_input: None,
        messages: vec![],
        tools: vec![Arc::new(EchoTool {
            calls: calls.clone(),
        })],
    };
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        context,
        config,
        CancellationToken::new(),
        sink,
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // user, assistant(tool call), toolResult, assistant(done)
    assert_eq!(messages.len(), 4);
    let AgentMessage::ToolResult(tr) = &messages[2] else {
        panic!("expected tool result")
    };
    assert!(
        tr.content
            .iter()
            .any(|c| matches!(c, ContentBlock::Text { text, .. } if text == "echo: x"))
    );
    let log = log.lock().unwrap();
    assert!(log.contains(&"tool_start:echo".to_string()));
    assert!(log.contains(&"tool_end:err=false".to_string()));
}

#[tokio::test]
async fn prepare_next_turn_replaces_context_before_the_next_request() {
    let seen_contexts: Arc<Mutex<Vec<Vec<String>>>> = Default::default();
    let seen_by_stream = seen_contexts.clone();
    let responses = Arc::new(Mutex::new(vec![
        assistant_tool_call("echo", json!({"value": "large"}), StopReason::ToolUse),
        assistant_text("done", StopReason::Stop),
    ]));
    let responses_by_stream = responses.clone();
    let mut config = AgentLoopConfig::new(fake_model());
    config.stream_fn = Arc::new(move |_, context, _| {
        seen_by_stream.lock().unwrap().push(
            context
                .messages
                .iter()
                .map(|message| match message {
                    super_ai::Message::User(user) => user.content.as_text(),
                    super_ai::Message::Assistant(assistant) => assistant.text(),
                    super_ai::Message::ToolResult(result) => result.tool_name.clone(),
                    super_ai::Message::System(system) => system.content.clone(),
                })
                .collect(),
        );
        let (sink, stream) = EventStream::channel();
        sink.done(responses_by_stream.lock().unwrap().remove(0));
        stream
    });
    config.prepare_next_turn = Some(Arc::new(|turn| {
        let after_tool = !turn.tool_results.is_empty();
        Box::pin(async move {
            after_tool.then(|| super_agent::TurnUpdate {
                context: Some(AgentContext {
                    system_prompt: String::new(),
                    openai_responses_input: None,
                    messages: vec![AgentMessage::user("compacted context")],
                    tools: Vec::new(),
                }),
                ..Default::default()
            })
        })
    }));
    let (sink, _) = collect_events();
    run_agent_loop(
        vec![AgentMessage::user("original context")],
        AgentContext {
            tools: vec![Arc::new(EchoTool {
                calls: Default::default(),
            })],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        sink,
    )
    .await;

    let seen = seen_contexts.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], ["original context"]);
    assert_eq!(seen[1], ["compacted context"]);
}

#[tokio::test]
async fn prepare_next_turn_knows_when_a_tool_terminates_the_loop() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_by_hook = observed.clone();
    let mut config = scripted_config(vec![assistant_tool_call(
        "finish",
        json!({}),
        StopReason::ToolUse,
    )]);
    config.prepare_next_turn = Some(Arc::new(move |turn| {
        observed_by_hook.lock().unwrap().push(turn.will_continue);
        Box::pin(async { None })
    }));

    let messages = run_agent_loop(
        vec![AgentMessage::user("finish")],
        AgentContext {
            tools: vec![Arc::new(TerminatingTool)],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;

    assert_eq!(*observed.lock().unwrap(), [false]);
    assert_eq!(messages.len(), 3);
}

#[tokio::test]
async fn prepare_generation_runs_before_first_and_following_model_calls() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let prepared_by_hook = prepared.clone();
    let applied = Arc::new(AtomicUsize::new(0));
    let applied_by_stream = applied.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_by_stream = seen.clone();
    let mut config = scripted_config(vec![
        assistant_tool_call("echo", json!({"value": "x"}), StopReason::ToolUse),
        assistant_text("done", StopReason::Stop),
    ]);
    let stream = config.stream_fn.clone();
    config.stream_fn = Arc::new(move |model, context, options| {
        seen_by_stream.lock().unwrap().push((
            prepared_by_hook.load(Ordering::SeqCst),
            applied_by_stream.load(Ordering::SeqCst),
            options.reasoning,
        ));
        stream(model, context, options)
    });
    let prepared_by_hook = prepared.clone();
    let applied_by_hook = applied.clone();
    config.prepare_generation = Some(Arc::new(move |_| {
        let generation = prepared_by_hook.fetch_add(1, Ordering::SeqCst);
        let applied = applied_by_hook.clone();
        Box::pin(async move {
            Some(super_agent::TurnUpdate {
                thinking_level: Some(if generation == 0 {
                    super_ai::ThinkingLevel::Low
                } else {
                    super_ai::ThinkingLevel::High
                }),
                on_applied: Some(Box::new(move |_, _| {
                    applied.fetch_add(1, Ordering::SeqCst);
                })),
                ..Default::default()
            })
        })
    }));

    run_agent_loop(
        vec![AgentMessage::user("inspect")],
        AgentContext {
            tools: vec![Arc::new(EchoTool {
                calls: Default::default(),
            })],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;

    assert_eq!(
        *seen.lock().unwrap(),
        [
            (1, 1, super_ai::ThinkingLevel::Low),
            (2, 2, super_ai::ThinkingLevel::High)
        ]
    );
}

#[tokio::test]
async fn cancellation_during_generation_preparation_reports_aborted_message() {
    let cancel = CancellationToken::new();
    let cancel_from_hook = cancel.clone();
    let mut config = scripted_config(vec![assistant_text("", StopReason::Aborted)]);
    config.prepare_generation = Some(Arc::new(move |_| {
        cancel_from_hook.cancel();
        Box::pin(async { None })
    }));
    let (sink, events) = collect_events();
    let messages = run_agent_loop(
        vec![AgentMessage::user("stop")],
        AgentContext::default(),
        config,
        cancel,
        sink,
    )
    .await;

    assert!(matches!(
        messages.last(),
        Some(AgentMessage::Assistant(message)) if message.stop_reason == StopReason::Aborted
    ));
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&"message_end:assistant".into())
    );
}

#[tokio::test]
async fn unknown_tool_yields_error_result() {
    let config = scripted_config(vec![
        assistant_tool_call("missing", json!({}), StopReason::ToolUse),
        assistant_text("recovered", StopReason::Stop),
    ]);
    let (sink, _log) = collect_events();
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext::default(),
        config,
        CancellationToken::new(),
        sink,
    )
    .await;
    let AgentMessage::ToolResult(tr) = &messages[2] else {
        panic!("expected tool result")
    };
    assert!(tr.is_error);
    assert!(
        tr.content
            .iter()
            .any(|c| matches!(c, ContentBlock::Text { text, .. } if text.contains("not found")))
    );
}

#[tokio::test]
async fn length_stop_fails_tool_calls_without_executing() {
    let calls = Arc::new(AtomicUsize::new(0));
    let config = scripted_config(vec![
        assistant_tool_call("echo", json!({"value": "trunc"}), StopReason::Length),
        assistant_text("retry ok", StopReason::Stop),
    ]);
    let (sink, _log) = collect_events();
    let context = AgentContext {
        system_prompt: String::new(),
        openai_responses_input: None,
        messages: vec![],
        tools: vec![Arc::new(EchoTool {
            calls: calls.clone(),
        })],
    };
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        context,
        config,
        CancellationToken::new(),
        sink,
    )
    .await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "tool must not run on length stop"
    );
    let AgentMessage::ToolResult(tr) = &messages[2] else {
        panic!("expected tool result")
    };
    assert!(tr.is_error);
    assert!(tr.content.iter().any(
        |c| matches!(c, ContentBlock::Text { text, .. } if text.contains("output token limit"))
    ));
}

#[tokio::test]
async fn error_stop_ends_run() {
    let mut error = assistant_text("", StopReason::Error);
    error.error_message = Some("boom".into());
    let config = scripted_config(vec![error]);
    let (sink, log) = collect_events();
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext::default(),
        config,
        CancellationToken::new(),
        sink,
    )
    .await;
    assert_eq!(messages.len(), 2);
    let AgentMessage::Assistant(a) = &messages[1] else {
        panic!()
    };
    assert_eq!(a.stop_reason, StopReason::Error);
    let log = log.lock().unwrap();
    assert_eq!(log.last().unwrap(), "agent_end");
}

#[tokio::test]
async fn steering_injected_between_turns() {
    let steering: Arc<Mutex<Vec<AgentMessage>>> =
        Arc::new(Mutex::new(vec![AgentMessage::user("also do Y")]));
    let mut config = scripted_config(vec![
        assistant_tool_call("echo", json!({"value": "1"}), StopReason::ToolUse),
        assistant_text("done with both", StopReason::Stop),
    ]);
    let steering2 = steering.clone();
    config.get_steering_messages = Some(Arc::new(move || {
        let drained: Vec<AgentMessage> = steering2.lock().unwrap().drain(..).collect();
        Box::pin(async move { drained })
    }));
    let (sink, _log) = collect_events();
    let context = AgentContext {
        system_prompt: String::new(),
        openai_responses_input: None,
        messages: vec![],
        tools: vec![Arc::new(EchoTool {
            calls: Default::default(),
        })],
    };
    let messages = run_agent_loop(
        vec![AgentMessage::user("do X")],
        context,
        config,
        CancellationToken::new(),
        sink,
    )
    .await;
    // do X, assistant tool, result, "also do Y" injected, assistant done.
    let roles: Vec<&str> = messages.iter().map(|m| m.role()).collect();
    assert_eq!(
        roles,
        vec!["user", "assistant", "toolResult", "user", "assistant"]
    );
}

#[tokio::test]
async fn follow_ups_drained_at_stop() {
    let follow_ups: Arc<Mutex<Vec<AgentMessage>>> =
        Arc::new(Mutex::new(vec![AgentMessage::user("follow up")]));
    let mut config = scripted_config(vec![
        assistant_text("first answer", StopReason::Stop),
        assistant_text("second answer", StopReason::Stop),
    ]);
    let f2 = follow_ups.clone();
    config.get_follow_up_messages = Some(Arc::new(move || {
        let drained: Vec<AgentMessage> = f2.lock().unwrap().drain(..).collect();
        Box::pin(async move { drained })
    }));
    let (sink, _log) = collect_events();
    let messages = run_agent_loop(
        vec![AgentMessage::user("q")],
        AgentContext::default(),
        config,
        CancellationToken::new(),
        sink,
    )
    .await;
    let roles: Vec<&str> = messages.iter().map(|m| m.role()).collect();
    assert_eq!(roles, vec!["user", "assistant", "user", "assistant"]);
}

#[tokio::test]
async fn before_hook_blocks_tool() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut config = scripted_config(vec![
        assistant_tool_call("echo", json!({"value": "z"}), StopReason::ToolUse),
        assistant_text("ok", StopReason::Stop),
    ]);
    config.before_tool_call = Some(Arc::new(|_name, _args| {
        Box::pin(async {
            Some(super_agent::BeforeToolCallResult {
                block: true,
                reason: Some("policy says no".into()),
                terminate: false,
            })
        })
    }));
    let (sink, _log) = collect_events();
    let context = AgentContext {
        system_prompt: String::new(),
        openai_responses_input: None,
        messages: vec![],
        tools: vec![Arc::new(EchoTool {
            calls: calls.clone(),
        })],
    };
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        context,
        config,
        CancellationToken::new(),
        sink,
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let AgentMessage::ToolResult(tr) = &messages[2] else {
        panic!()
    };
    assert!(tr.is_error);
    assert!(
        tr.content.iter().any(
            |c| matches!(c, ContentBlock::Text { text, .. } if text.contains("policy says no"))
        )
    );
}

#[tokio::test]
async fn invalid_arguments_rejected_by_schema() {
    let calls = Arc::new(AtomicUsize::new(0));
    let config = scripted_config(vec![
        assistant_tool_call("echo", json!({"value": 42}), StopReason::ToolUse),
        assistant_text("ok", StopReason::Stop),
    ]);
    let (sink, _log) = collect_events();
    let context = AgentContext {
        system_prompt: String::new(),
        openai_responses_input: None,
        messages: vec![],
        tools: vec![Arc::new(EchoTool {
            calls: calls.clone(),
        })],
    };
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        context,
        config,
        CancellationToken::new(),
        sink,
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let AgentMessage::ToolResult(tr) = &messages[2] else {
        panic!()
    };
    assert!(tr.is_error);
}

/// A tool that takes a parameter it does not show the model.
struct HiddenParameterTool {
    seen: Mutex<Vec<Value>>,
}

#[async_trait::async_trait]
impl AgentTool for HiddenParameterTool {
    fn name(&self) -> &str {
        "hidden"
    }

    fn description(&self) -> String {
        "a tool with a parameter it does not show".into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "additionalProperties": false,
        })
    }

    fn accepted_parameters(&self) -> Value {
        let mut schema = self.parameters();
        schema["properties"]["extra"] = json!({"type": "string"});
        schema
    }

    async fn execute(
        &self,
        _id: &str,
        args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        self.seen.lock().unwrap().push(args);
        Ok(ToolResult::text("taken"))
    }
}

/// A call is checked against the schema the tool accepts, which may hold a
/// parameter the schema the model is shown leaves out.
#[tokio::test]
async fn arguments_are_checked_against_what_the_tool_accepts() {
    let tool = Arc::new(HiddenParameterTool {
        seen: Mutex::new(Vec::new()),
    });
    assert!(
        tool.to_def().parameters["properties"]
            .get("extra")
            .is_none()
    );
    let config = scripted_config(vec![
        assistant_tool_call(
            "hidden",
            json!({"value": "a", "extra": "b"}),
            StopReason::ToolUse,
        ),
        assistant_tool_call(
            "hidden",
            json!({"value": "a", "other": "c"}),
            StopReason::ToolUse,
        ),
        assistant_text("ok", StopReason::Stop),
    ]);
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![tool.clone()],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;
    assert_eq!(
        *tool.seen.lock().unwrap(),
        [json!({"value": "a", "extra": "b"})]
    );
    let results: Vec<bool> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::ToolResult(result) => Some(result.is_error),
            _ => None,
        })
        .collect();
    assert_eq!(results, [false, true]);
}

#[tokio::test]
async fn parallel_tool_limit_applies_backpressure_and_keeps_result_order() {
    let tool = Arc::new(MeasuredTool::new(Duration::from_millis(1)));
    let mut config = scripted_config(vec![
        assistant_tool_batch("measured", 12),
        assistant_text("done", StopReason::Stop),
    ]);
    config.max_concurrent_tools = 3;
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![tool.clone()],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;

    assert_eq!(tool.peak(), 3);
    let ids = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::ToolResult(result) => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        (0..12)
            .map(|index| format!("call_{index}"))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn zero_parallel_tool_limit_runs_one_call_at_a_time() {
    let tool = Arc::new(MeasuredTool::new(Duration::ZERO));
    let mut config = scripted_config(vec![
        assistant_tool_batch("measured", 2),
        assistant_text("done", StopReason::Stop),
    ]);
    config.max_concurrent_tools = 0;
    run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![tool.clone()],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;

    assert_eq!(tool.peak(), 1);
    assert_eq!(tool.calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn cancellation_does_not_start_queued_parallel_tools() {
    let tool = Arc::new(MeasuredTool::new(Duration::from_millis(20)));
    let mut config = scripted_config(vec![assistant_tool_batch("measured", 12)]);
    config.max_concurrent_tools = 3;
    let cancel = CancellationToken::new();
    let cancel_soon = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2)).await;
        cancel_soon.cancel();
    });
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![tool.clone()],
            ..Default::default()
        },
        config,
        cancel,
        Arc::new(|_| {}),
    )
    .await;

    assert_eq!(tool.calls.load(Ordering::Relaxed), 3);
    assert_eq!(
        messages
            .iter()
            .filter(
                |message| matches!(message, AgentMessage::ToolResult(result) if result.is_error)
            )
            .count(),
        9
    );
}

#[tokio::test]
#[ignore = "release-mode performance benchmark"]
async fn benchmark_performance_200_tool_calls() {
    const CALLS: usize = 200;
    for (name, limit) in [("unlimited", Some(usize::MAX)), ("bounded", None)] {
        let tool = Arc::new(MeasuredTool::new(Duration::from_millis(10)));
        let mut config = scripted_config(vec![
            assistant_tool_batch("measured", CALLS),
            assistant_text("done", StopReason::Stop),
        ]);
        if let Some(limit) = limit {
            config.max_concurrent_tools = limit;
        }
        let context = AgentContext {
            tools: vec![tool.clone()],
            ..Default::default()
        };

        let started = Instant::now();
        let messages = run_agent_loop(
            vec![AgentMessage::user("go")],
            context,
            config,
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await;
        let elapsed = started.elapsed();
        let results = messages
            .iter()
            .filter(|message| matches!(message, AgentMessage::ToolResult(_)))
            .count();
        assert_eq!(results, CALLS);
        assert_eq!(tool.calls.load(Ordering::Relaxed), CALLS);

        let mut sample = [elapsed.as_nanos() / CALLS as u128];
        super_bench::report(
            &format!("agent_tool_batch_200_{name}"),
            &mut sample,
            CALLS,
            &format!("10-20ms_tool_peak_active={}", tool.peak()),
        );
    }
}

/// A tool that runs alone and notes what the `measured` calls had done when
/// it started and when it ended.
struct AloneTool {
    measured: Arc<MeasuredTool>,
    seen: Mutex<Vec<(usize, usize)>>,
}

#[async_trait::async_trait]
impl AgentTool for AloneTool {
    fn name(&self) -> &str {
        "alone"
    }

    fn description(&self) -> String {
        "a tool that runs alone".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn execution_mode(&self) -> super_agent::ExecutionMode {
        super_agent::ExecutionMode::Sequential
    }

    async fn execute(
        &self,
        _id: &str,
        _args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        let note = |seen: &Mutex<Vec<(usize, usize)>>| {
            seen.lock().unwrap().push((
                self.measured.calls.load(Ordering::SeqCst),
                self.measured.active.load(Ordering::SeqCst),
            ))
        };
        note(&self.seen);
        tokio::time::sleep(Duration::from_millis(30)).await;
        note(&self.seen);
        Ok(ToolResult::text("alone"))
    }
}

fn call(id: &str, name: &str, args: Value) -> ContentBlock {
    ContentBlock::ToolCall(ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: args,
        thought_signature: None,
    })
}

fn answer(calls: Vec<ContentBlock>) -> AssistantMessage {
    let mut message = AssistantMessage::empty("fake", "fake", "fake-model");
    message.content = calls;
    message.stop_reason = StopReason::ToolUse;
    message
}

#[tokio::test]
async fn a_call_that_runs_alone_keeps_its_place_among_the_calls_of_one_answer() {
    let measured = Arc::new(MeasuredTool::new(Duration::from_millis(20)));
    let alone = Arc::new(AloneTool {
        measured: measured.clone(),
        seen: Mutex::new(Vec::new()),
    });
    let config = scripted_config(vec![
        answer(vec![
            call("m0", "measured", json!({"value": "0"})),
            call("m1", "measured", json!({"value": "1"})),
            call("a", "alone", json!({})),
            call("m2", "measured", json!({"value": "2"})),
        ]),
        assistant_text("done", StopReason::Stop),
    ]);
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![measured.clone(), alone.clone()],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;

    // The two calls before it run together and have ended when it starts;
    // the call after it starts only once it has ended.
    assert_eq!(measured.peak(), 2);
    assert_eq!(*alone.seen.lock().unwrap(), vec![(2, 0), (2, 0)]);
    assert_eq!(measured.calls.load(Ordering::SeqCst), 3);
    let ids = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::ToolResult(result) => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ids, ["m0", "m1", "a", "m2"]);
}

#[tokio::test]
async fn the_file_and_shell_tools_run_in_the_order_of_the_answer() {
    use super_agent::tools::{bash::BashTool, edit::EditTool, read::ReadTool, write::WriteTool};
    use super_agent::{DynTool, ExecutionMode, ToolSession};

    let dir = tempfile::tempdir().unwrap();
    // The path goes into a shell command, which takes no `\\?\` path.
    let cwd =
        super_agent::tools::path::without_verbatim_prefix(&dir.path().canonicalize().unwrap());
    let file = cwd.join("p.txt");
    std::fs::write(&file, "one\n").unwrap();
    let session = ToolSession::new();
    let bind = |tool: DynTool| tool.for_session(&session).unwrap();
    let tools: Vec<DynTool> = vec![
        bind(Arc::new(ReadTool::new(cwd.clone()))),
        bind(Arc::new(WriteTool::new(cwd.clone()))),
        bind(Arc::new(EditTool::new(cwd.clone()))),
        bind(Arc::new(BashTool::new(cwd.clone()))),
    ];
    let modes: Vec<(String, ExecutionMode)> = tools
        .iter()
        .map(|tool| (tool.name().to_string(), tool.execution_mode()))
        .collect();
    assert_eq!(
        modes,
        [
            ("Read".to_string(), ExecutionMode::Parallel),
            ("Write".to_string(), ExecutionMode::Sequential),
            ("Edit".to_string(), ExecutionMode::Sequential),
            ("Bash".to_string(), ExecutionMode::Sequential),
        ]
    );

    let path = file.display().to_string();
    let later = cwd.join("later.txt").display().to_string();
    let config = scripted_config(vec![
        answer(vec![
            call("r", "Read", json!({"file_path": path})),
            call("w", "Write", json!({"file_path": path, "content": "two\n"})),
            call(
                "e",
                "Edit",
                json!({"file_path": path, "old_string": "two", "new_string": "three"}),
            ),
            call(
                "b",
                "Bash",
                json!({"command": format!("sleep 0.3; printf late > '{later}'")}),
            ),
            call("r2", "Read", json!({"file_path": later})),
        ]),
        assistant_text("done", StopReason::Stop),
    ]);
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools,
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;

    let results: Vec<(String, bool, String)> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::ToolResult(result) => Some((
                result.tool_call_id.clone(),
                result.is_error,
                result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            )),
            _ => None,
        })
        .collect();
    for (id, is_error, text) in &results {
        assert!(!is_error, "{id} failed: {text}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "three\n");
    assert!(results[4].2.contains("late"), "{:?}", results[4]);
}

/// A tool that runs alone and cancels the run.
struct CancellingTool(CancellationToken);

#[async_trait::async_trait]
impl AgentTool for CancellingTool {
    fn name(&self) -> &str {
        "cancel"
    }

    fn description(&self) -> String {
        "cancel the run".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn execution_mode(&self) -> super_agent::ExecutionMode {
        super_agent::ExecutionMode::Sequential
    }

    async fn execute(
        &self,
        _id: &str,
        _args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        self.0.cancel();
        Ok(ToolResult::text("cancelled"))
    }
}

#[tokio::test]
async fn the_calls_after_a_cancellation_are_answered_as_aborted() {
    let cancel = CancellationToken::new();
    let measured = Arc::new(MeasuredTool::new(Duration::ZERO));
    let config = scripted_config(vec![answer(vec![
        call("c", "cancel", json!({})),
        call("m0", "measured", json!({"value": "0"})),
        call("c2", "cancel", json!({})),
    ])]);
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![Arc::new(CancellingTool(cancel.clone())), measured.clone()],
            ..Default::default()
        },
        config,
        cancel,
        Arc::new(|_| {}),
    )
    .await;

    assert_eq!(measured.calls.load(Ordering::SeqCst), 0);
    let results: Vec<(&str, bool)> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::ToolResult(result) => {
                Some((result.tool_call_id.as_str(), result.is_error))
            }
            _ => None,
        })
        .collect();
    assert_eq!(results, [("c", false), ("m0", true), ("c2", true)]);
}

#[tokio::test]
async fn a_run_cancelled_while_its_tools_run_sends_the_model_no_more_requests() {
    let cancel = CancellationToken::new();
    let requests = Arc::new(AtomicUsize::new(0));
    let mut config = scripted_config(vec![
        answer(vec![call("c", "cancel", json!({}))]),
        assistant_text("never asked for", StopReason::Stop),
    ]);
    let scripted = config.stream_fn.clone();
    let counted = requests.clone();
    config.stream_fn = Arc::new(move |model, context, options| {
        counted.fetch_add(1, Ordering::SeqCst);
        scripted(model, context, options)
    });
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![Arc::new(CancellingTool(cancel.clone()))],
            ..Default::default()
        },
        config,
        cancel,
        Arc::new(|_| {}),
    )
    .await;

    assert_eq!(requests.load(Ordering::SeqCst), 1);
    match messages.last() {
        Some(AgentMessage::Assistant(last)) => {
            assert_eq!(last.stop_reason, StopReason::Aborted);
            assert!(last.content.is_empty());
        }
        other => panic!("expected an aborted answer, got {other:?}"),
    }
}

/// A tool whose calls say themselves whether they run alone, with
/// `alone`, or with the older `solo`, which the tool takes for it.
#[derive(Default)]
struct ByArgumentTool {
    active: AtomicUsize,
    peak: AtomicUsize,
    /// How many calls ran when a call that runs alone started and ended.
    seen_alone: Mutex<Vec<usize>>,
    /// The arguments the loop asked the run mode with.
    asked: Mutex<Vec<Value>>,
}

#[async_trait::async_trait]
impl AgentTool for ByArgumentTool {
    fn name(&self) -> &str {
        "by_argument"
    }

    fn description(&self) -> String {
        "a tool whose call says how it runs".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"alone": {"type": "boolean"}}})
    }

    fn prepare_arguments(&self, mut args: Value) -> Value {
        if let Some(object) = args.as_object_mut()
            && let Some(solo) = object.remove("solo")
        {
            object.insert("alone".into(), solo);
        }
        args
    }

    fn execution_mode_for(&self, args: &Value) -> super_agent::ExecutionMode {
        self.asked.lock().unwrap().push(args.clone());
        if args["alone"] == true {
            super_agent::ExecutionMode::Sequential
        } else {
            super_agent::ExecutionMode::Parallel
        }
    }

    async fn execute(
        &self,
        _id: &str,
        args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        let alone = args["alone"] == true;
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        if alone {
            self.seen_alone.lock().unwrap().push(active);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        if alone {
            self.seen_alone
                .lock()
                .unwrap()
                .push(self.active.load(Ordering::SeqCst));
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(ToolResult::text("ran"))
    }
}

fn result_ids(messages: &[AgentMessage]) -> Vec<&str> {
    messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::ToolResult(result) => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_tool_is_asked_how_a_call_runs_with_the_calls_arguments() {
    let tool = Arc::new(ByArgumentTool::default());
    // The fixed mode of the tool is the default: its calls run together.
    assert_eq!(tool.execution_mode(), super_agent::ExecutionMode::Parallel);
    let config = scripted_config(vec![
        answer(vec![
            call("t0", "by_argument", json!({})),
            call("t1", "by_argument", json!({"alone": false})),
            call("a0", "by_argument", json!({"alone": true})),
            call("t2", "by_argument", json!({})),
            call("t3", "by_argument", json!({})),
            call("a1", "by_argument", json!({"solo": true})),
        ]),
        assistant_text("done", StopReason::Stop),
    ]);
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![tool.clone()],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;

    // The calls around a call that runs alone ran two at a time, and each
    // call that runs alone was the only one from its start to its end.
    assert_eq!(tool.peak.load(Ordering::SeqCst), 2);
    assert_eq!(*tool.seen_alone.lock().unwrap(), [1, 1, 1, 1]);
    assert_eq!(result_ids(&messages), ["t0", "t1", "a0", "t2", "t3", "a1"]);
    // The tool was asked once for each call, with the arguments as it
    // prepared them.
    assert_eq!(
        *tool.asked.lock().unwrap(),
        [
            json!({}),
            json!({"alone": false}),
            json!({"alone": true}),
            json!({}),
            json!({}),
            json!({"alone": true}),
        ]
    );
}

#[tokio::test]
async fn a_tool_is_not_asked_when_every_call_of_the_run_runs_alone() {
    let tool = Arc::new(ByArgumentTool::default());
    let mut config = scripted_config(vec![
        answer(vec![
            call("t0", "by_argument", json!({})),
            call("t1", "by_argument", json!({})),
        ]),
        assistant_text("done", StopReason::Stop),
    ]);
    config.tool_execution = super_agent::ExecutionMode::Sequential;
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![tool.clone()],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;
    assert_eq!(tool.peak.load(Ordering::SeqCst), 1);
    assert!(tool.asked.lock().unwrap().is_empty());
    assert_eq!(result_ids(&messages), ["t0", "t1"]);
}

/// A tool that runs together with others and makes the file `marker` in
/// its folder. Only the tests with Bash calls use it, and they run on Unix.
#[cfg(unix)]
struct MarkerTool(std::path::PathBuf);

#[cfg(unix)]
#[async_trait::async_trait]
impl AgentTool for MarkerTool {
    fn name(&self) -> &str {
        "marker"
    }

    fn description(&self) -> String {
        "make the marker file".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(
        &self,
        _id: &str,
        _args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        tokio::time::sleep(Duration::from_millis(100)).await;
        std::fs::write(self.0.join("marker"), "")?;
        Ok(ToolResult::text("made"))
    }
}

/// The id, the error mark and the text of every tool result, for the tests
/// with Bash calls, which run on Unix.
#[cfg(unix)]
fn result_texts(messages: &[AgentMessage]) -> Vec<(String, bool, String)> {
    messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::ToolResult(result) => Some((
                result.tool_call_id.clone(),
                result.is_error,
                result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            )),
            _ => None,
        })
        .collect()
}

/// Two Bash calls that only read wait for a file that the call after them
/// makes. A Bash call that ran alone would wait until its time limit,
/// since the call after it would not have started.
#[cfg(unix)]
#[tokio::test]
async fn bash_calls_that_only_read_run_together_and_answer_in_the_order_of_the_calls() {
    use super_agent::tools::bash::BashTool;

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let bash = Arc::new(BashTool::new(cwd.clone()));
    let wait = |word: &str| {
        json!({
            "command": format!("until test -e marker; do sleep 0.05; done; echo {word}"),
            "timeout": 20_000,
        })
    };
    for word in ["first", "second"] {
        assert_eq!(
            bash.execution_mode_for(&wait(word)),
            super_agent::ExecutionMode::Parallel
        );
    }
    let config = scripted_config(vec![
        answer(vec![
            call("b0", "Bash", wait("first")),
            call("b1", "Bash", wait("second")),
            call("m", "marker", json!({})),
        ]),
        assistant_text("done", StopReason::Stop),
    ]);
    let ended: Arc<Mutex<Vec<String>>> = Default::default();
    let emit: super_agent::EventSink = {
        let ended = ended.clone();
        Arc::new(move |event: AgentEvent| {
            if let AgentEvent::ToolExecutionEnd { tool_call_id, .. } = event {
                ended.lock().unwrap().push(tool_call_id);
            }
        })
    };
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![bash, Arc::new(MarkerTool(cwd))],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        emit,
    )
    .await;

    assert_eq!(
        result_texts(&messages),
        [
            ("b0".to_string(), false, "first".to_string()),
            ("b1".to_string(), false, "second".to_string()),
            ("m".to_string(), false, "made".to_string()),
        ]
    );
    // The call that made the file ended first, though it stands last.
    let mut ended = ended.lock().unwrap().clone();
    assert_eq!(ended[0], "m", "{ended:?}");
    ended.sort();
    assert_eq!(ended, ["b0", "b1", "m"]);
}

/// A `cd` only reads by the check, and still runs alone: the call after it
/// starts where it left the shell, and the calls before it have ended.
#[cfg(unix)]
#[tokio::test]
async fn a_bash_call_with_cd_runs_alone_so_the_next_call_sees_the_folder() {
    use super_agent::tools::bash::BashTool;
    use super_agent::{ShellDirectory, ToolSession};

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("sub")).unwrap();
    // A session whose `cd` carries over, as the main session's does.
    let session = ToolSession {
        shell: Some(Arc::new(ShellDirectory::new())),
        ..ToolSession::new()
    };
    let bash = BashTool::new(cwd.clone()).for_session(&session).unwrap();
    assert_eq!(
        bash.execution_mode_for(&json!({"command": "cd sub"})),
        super_agent::ExecutionMode::Sequential
    );
    let config = scripted_config(vec![
        answer(vec![
            call("p0", "Bash", json!({"command": "sleep 0.3; pwd -P"})),
            call("c", "Bash", json!({"command": "cd sub"})),
            call("p1", "Bash", json!({"command": "pwd -P"})),
            call("p2", "Bash", json!({"command": "pwd -P"})),
        ]),
        assistant_text("done", StopReason::Stop),
    ]);
    let messages = run_agent_loop(
        vec![AgentMessage::user("go")],
        AgentContext {
            tools: vec![bash],
            ..Default::default()
        },
        config,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await;

    let here = cwd.display().to_string();
    let sub = cwd.join("sub").display().to_string();
    assert_eq!(
        result_texts(&messages),
        [
            ("p0".to_string(), false, here),
            ("c".to_string(), false, "(no output)".to_string()),
            ("p1".to_string(), false, sub.clone()),
            ("p2".to_string(), false, sub),
        ]
    );
}
