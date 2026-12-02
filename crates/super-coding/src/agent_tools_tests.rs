//! `Agent`, `SendMessage` and `ListAgents`, driven through sessions with a
//! scripted provider. Parent and agents run at the same time, so the
//! provider answers each request from the lane of the conversation it
//! belongs to: the first user text of the conversation, or `fork` for a
//! fork.

use crate::agents::registry::{AgentRegistry, AgentRequest, MAX_DEPTH, MAX_RUNNING};
use crate::agents::texts;
use crate::agents::tools::{PAGE_SIZE, agent_tools};
use crate::agents::types::{AgentTypeSource, parse_definition};
use crate::agents::{AgentResources, AgentType};
use crate::background_tests::{eventually, model, text, tool_call};
use crate::notifications::{AGENT_MESSAGE, sent_message};
use crate::session::manager::SessionManager;
use crate::session_runner::{AgentChild, AgentSession};
use crate::settings::{Mode, Settings};
use crate::tasks::{TaskKind, TaskStatus};
use crate::tools::task_stop::TaskStopTool;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use super_agent::placeholder::prompt_todo;
use super_agent::{AgentMessage, AgentTool, DynTool, StreamFn, ToolResult, ToolUpdateSink};
use super_ai::{
    AssistantEvent, AssistantMessage, Context, EventStream, Message, Model, Registry, StopReason,
    ThinkingLevel,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// One request the provider saw.
#[derive(Clone)]
pub(crate) struct Request {
    pub(crate) lane: String,
    pub(crate) model: String,
    pub(crate) context: Context,
}

#[derive(Default)]
pub(crate) struct Seen {
    requests: Mutex<Vec<Request>>,
}

impl Seen {
    pub(crate) fn of(&self, lane: &str) -> Vec<Request> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.lane == lane)
            .cloned()
            .collect()
    }

    pub(crate) fn count(&self, lane: &str) -> usize {
        self.of(lane).len()
    }
}

pub(crate) fn user_text(message: &Message) -> Option<String> {
    match message {
        Message::User(user) => Some(user.content.as_text()),
        _ => None,
    }
}

/// The text of each system-role message of a request, in their order.
pub(crate) fn system_texts(context: &Context) -> Vec<String> {
    context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => Some(system.content.clone()),
            _ => None,
        })
        .collect()
}

/// The lane of a request: `fork` when the conversation has a fork's first
/// message, else its first user text, without what the session said after
/// it for a model that takes no system-role message.
fn lane_of(context: &Context) -> String {
    let fork = prompt_todo("AgentType.fork.instructions");
    let users: Vec<String> = context.messages.iter().filter_map(user_text).collect();
    if users.iter().any(|text| text.starts_with(&fork)) {
        return "fork".into();
    }
    let first = users.first().cloned().unwrap_or_default();
    match first.split_once("\n\n<system-reminder>") {
        Some((typed, _)) => typed.to_string(),
        None => first,
    }
}

/// A provider that answers each lane's requests with its replies in order;
/// `None` holds the request until it is cancelled.
pub(crate) fn lanes(script: Vec<(&str, Vec<Option<AssistantMessage>>)>) -> (StreamFn, Arc<Seen>) {
    let replies: Arc<Mutex<HashMap<String, VecDeque<Option<AssistantMessage>>>>> =
        Arc::new(Mutex::new(
            script
                .into_iter()
                .map(|(lane, replies)| (lane.to_string(), replies.into()))
                .collect(),
        ));
    let seen = Arc::new(Seen::default());
    let record = seen.clone();
    let stream: StreamFn = Arc::new(move |model: &Model, context, options| {
        let lane = lane_of(context);
        record.requests.lock().unwrap().push(Request {
            lane: lane.clone(),
            model: model.id.clone(),
            context: context.clone(),
        });
        let reply = replies
            .lock()
            .unwrap()
            .get_mut(&lane)
            .and_then(VecDeque::pop_front);
        let (sink, stream) = EventStream::channel();
        match reply {
            Some(Some(message)) => {
                sink.send(AssistantEvent::Start {
                    partial: message.clone(),
                });
                sink.done(message);
            }
            Some(None) => {
                let cancel = options.cancel.clone();
                tokio::spawn(async move {
                    cancel.cancelled().await;
                    let mut message =
                        AssistantMessage::empty("openai-responses", "scripted", "scripted");
                    message.stop_reason = StopReason::Aborted;
                    sink.send(AssistantEvent::Start {
                        partial: message.clone(),
                    });
                    sink.error(message);
                });
            }
            None => {
                let mut message =
                    AssistantMessage::empty("openai-responses", "scripted", "scripted");
                message.stop_reason = StopReason::Error;
                message.error_message = Some(format!("script exhausted for lane {lane:?}"));
                sink.send(AssistantEvent::Start {
                    partial: message.clone(),
                });
                sink.error(message);
            }
        }
        stream
    });
    (stream, seen)
}

/// `Gate` waits until the test opens it and says it was entered; `Probe`
/// answers at once.
struct TestTool {
    name: &'static str,
    gate: Arc<Notify>,
    entered: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl AgentTool for TestTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> String {
        String::new()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _args: Value,
        _cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        if self.name == "Gate" {
            self.entered.store(true, Ordering::SeqCst);
            self.gate.notified().await;
        }
        Ok(ToolResult::text(format!("{} done", self.name)))
    }
}

struct Fixture {
    session: Arc<AgentSession>,
    seen: Arc<Seen>,
    gate: Arc<Notify>,
    entered: Arc<AtomicBool>,
    directory: tempfile::TempDir,
}

impl Fixture {
    fn registry(&self) -> Arc<AgentRegistry> {
        self.session
            .agent_registry()
            .expect("the main session has agents")
    }

    /// The session's agent tool `name`, bound to it.
    fn tool(&self, name: &str) -> DynTool {
        agent_tools(Arc::downgrade(&self.session))
            .into_iter()
            .find(|tool| tool.name() == name)
            .unwrap()
    }

    /// Queued entries start no turn: the test reads them.
    fn quiet(self) -> Self {
        self.session.set_turn_starter(Some(Arc::new(|_turn| {})));
        self
    }
}

pub(crate) fn settings() -> Settings {
    let mut settings = Settings {
        retry: crate::settings::RetrySettings {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    settings.subagents.enabled = true;
    settings
}

fn fixture_with(
    tools: impl FnOnce(&Path) -> Vec<DynTool>,
    script: Vec<(&str, Vec<Option<AssistantMessage>>)>,
) -> Fixture {
    fixture_on(settings(), tools, script)
}

/// [`settings`] with the agent type `fork` switched on.
fn with_forks() -> Settings {
    Settings {
        enable_fork_subagents: true,
        ..settings()
    }
}

/// [`settings`] with agent teams switched on.
fn with_agent_teams() -> Settings {
    Settings {
        enable_agent_teams: true,
        ..settings()
    }
}

fn fixture_on(
    settings: Settings,
    tools: impl FnOnce(&Path) -> Vec<DynTool>,
    script: Vec<(&str, Vec<Option<AssistantMessage>>)>,
) -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let manager =
        SessionManager::create(directory.path(), Some(directory.path().join("sessions"))).unwrap();
    let gate = Arc::new(Notify::new());
    let entered = Arc::new(AtomicBool::new(false));
    let mut base = tools(directory.path());
    for name in ["Gate", "Probe"] {
        base.push(Arc::new(TestTool {
            name,
            gate: gate.clone(),
            entered: entered.clone(),
        }));
    }
    let session = AgentSession::new(
        manager,
        base,
        Registry::from_builtin(),
        settings,
        "main prompt".into(),
        model(),
        ThinkingLevel::Off,
        None,
        Arc::new(|_| {}),
    );
    let (stream, seen) = lanes(script);
    session.set_stream_fn(Some(stream));
    Fixture {
        session,
        seen,
        gate,
        entered,
        directory,
    }
}

fn fixture(script: Vec<(&str, Vec<Option<AssistantMessage>>)>) -> Fixture {
    fixture_with(|_| Vec::new(), script)
}

pub(crate) fn request(description: &str, prompt: &str, background: bool) -> AgentRequest {
    AgentRequest {
        description: description.into(),
        prompt: prompt.into(),
        background,
        ..Default::default()
    }
}

/// [`request`] for an agent that is given the name `name`.
fn named(name: &str, description: &str, prompt: &str, background: bool) -> AgentRequest {
    AgentRequest {
        name: Some(name.into()),
        ..request(description, prompt, background)
    }
}

pub(crate) fn last_tool_result(context: &Context) -> super_ai::ToolResultMessage {
    context
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::ToolResult(result) => Some(result.clone()),
            _ => None,
        })
        .expect("a tool result")
}

pub(crate) fn texts(result: &super_ai::ToolResultMessage) -> Vec<String> {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            super_ai::ContentBlock::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

pub(crate) fn notice_header() -> String {
    prompt_todo("Notification.header")
}

/// Every queued entry of a quiet session so far.
pub(crate) fn queued(session: &AgentSession, seen: &Mutex<Vec<AgentMessage>>) -> Vec<AgentMessage> {
    let mut seen = seen.lock().unwrap();
    seen.extend(session.take_queued_for_test());
    seen.clone()
}

pub(crate) fn notice_text(message: &AgentMessage) -> Option<String> {
    match message {
        AgentMessage::Custom(custom)
            if custom.custom_type == crate::notifications::TASK_NOTIFICATION =>
        {
            Some(custom.content.as_text())
        }
        _ => None,
    }
}

#[tokio::test]
async fn a_background_agent_is_announced_with_its_report_and_wakes_the_idle_parent() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "call_1",
                    "Agent",
                    json!({"description": "Review the diff", "prompt": "child task"}),
                )),
                Some(text("started it")),
                Some(text("got the report")),
            ],
        ),
        (
            "child task",
            vec![
                Some(tool_call("g1", "Gate", json!({}))),
                Some(text("the report")),
            ],
        ),
    ]);
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    // The call returned at once and the turn ended while the agent works.
    assert_eq!(fixture.seen.count("main"), 2);
    let result = last_tool_result(&fixture.seen.of("main")[1].context);
    assert!(!result.is_error);
    let agents = fixture.registry().list();
    assert_eq!(agents.len(), 1);
    let agent = agents[0].clone();
    assert!(agent.id.starts_with('a') && agent.id.len() == 9);
    // The description says what it does and is no name.
    assert_eq!(agent.description, "Review the diff");
    assert_eq!(agent.name, None);
    assert_eq!(agent.agent_type, "general-purpose");
    assert!(agent.background);
    let transcript = agent.session_file.clone().expect("a stored transcript");
    assert_eq!(
        texts(&result),
        [format!(
            "Agent {} runs in the background. Its transcript is written to {}.",
            agent.id,
            transcript.display()
        )]
    );
    // Its run is the background task with the agent's id.
    let task = session.background_tasks().find(&agent.id).unwrap();
    assert_eq!(task.kind, TaskKind::Agent);
    assert_eq!(task.status, TaskStatus::Running);
    assert_eq!(task.tool_use_id.as_deref(), Some("call_1"));
    assert_eq!(task.output_file.as_deref(), Some(transcript.as_path()));

    fixture.gate.notify_one();
    session.wait_for_background_work().await;
    let main = fixture.seen.of("main");
    assert_eq!(main.len(), 3, "the notice started a turn");
    let notice = user_text(main[2].context.messages.last().unwrap()).unwrap();
    assert!(notice.starts_with(&notice_header()));
    assert!(notice.contains(&format!("<task-id>{}</task-id>", agent.id)));
    assert!(notice.contains("<tool-use-id>call_1</tool-use-id>"));
    assert!(notice.contains(&format!(
        "<output-file>{}</output-file>",
        transcript.display()
    )));
    assert!(notice.contains("<status>completed</status>"));
    assert!(notice.contains("<summary>Review the diff (completed)</summary>"));
    assert!(notice.contains("<result>the report</result>"));
    assert!(notice.contains("<usage><subagent_tokens>"));
    assert!(notice.contains("<tool_uses>1</tool_uses>"));
    assert_eq!(fixture.registry().list()[0].status, TaskStatus::Completed);
    assert_eq!(
        session.background_tasks().find(&agent.id).unwrap().status,
        TaskStatus::Completed
    );

    // The agent started from the instructions of its type and the context
    // of the parent's prompt, not from the parent's prompt.
    let child = &fixture.seen.of("child task")[0];
    // It may start agents itself, so the agent section follows.
    let system = child.context.system_prompt.clone().unwrap();
    assert_eq!(
        system,
        format!(
            "{}\nCurrent working directory: {}\n\n{}",
            prompt_todo("AgentType.general-purpose.instructions"),
            // The prompt names a folder with forward slashes.
            fixture
                .directory
                .path()
                .display()
                .to_string()
                .replace('\\', "/"),
            prompt_todo("Agent.system_section"),
        ),
        "{system}"
    );
    assert!(!system.contains("main prompt"));
    // The types it may start come with its task, in a system message.
    assert_eq!(child.context.messages.len(), 2);
    assert_eq!(
        user_text(&child.context.messages[0]).as_deref(),
        Some("child task")
    );
    let lists = system_texts(&child.context);
    assert_eq!(lists.len(), 1);
    assert!(lists[0].starts_with(&prompt_todo("Agent.type_list")));
}

#[tokio::test]
async fn an_agent_the_parent_waits_for_returns_its_report_as_the_result() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "call_1",
                    "Agent",
                    json!({"description": "Count", "prompt": "child task", "run_in_background": false}),
                )),
                Some(text("done")),
            ],
        ),
        (
            "child task",
            vec![
                Some(tool_call("p1", "Probe", json!({}))),
                Some(text("the report")),
            ],
        ),
    ]);
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let main = fixture.seen.of("main");
    assert_eq!(main.len(), 2);
    let result = last_tool_result(&main[1].context);
    assert!(!result.is_error);
    let agent = fixture.registry().list().pop().unwrap();
    let texts = texts(&result);
    assert_eq!(texts[0], "the report");
    assert!(texts[1].starts_with(&format!(
        "<agent-result>\n<agent-id>{}</agent-id>\n<usage><subagent_tokens>",
        agent.id
    )));
    assert!(texts[1].contains("<tool_uses>1</tool_uses>"));
    assert_eq!(agent.status, TaskStatus::Completed);
    assert!(!agent.background);
    // A waited run is no background task, and nothing is announced.
    assert!(session.tasks().is_empty());
    assert!(!session.has_queued_entries());
}

#[tokio::test]
async fn an_agent_can_start_an_agent_of_its_own() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "call_1",
                    "Agent",
                    json!({"description": "Outer", "prompt": "child task", "run_in_background": false}),
                )),
                Some(text("done")),
            ],
        ),
        (
            "child task",
            vec![
                Some(tool_call(
                    "inner",
                    "Agent",
                    json!({"description": "Inner", "prompt": "grandchild task", "run_in_background": false}),
                )),
                Some(text("outer report")),
            ],
        ),
        ("grandchild task", vec![Some(text("inner report"))]),
    ]);
    fixture
        .session
        .prompt(vec![AgentMessage::user("main")])
        .await;
    let child = fixture.seen.of("child task");
    assert_eq!(
        texts(&last_tool_result(&child[1].context))[0],
        "inner report"
    );
    let main = fixture.seen.of("main");
    assert_eq!(
        texts(&last_tool_result(&main[1].context))[0],
        "outer report"
    );
    let outer = fixture.registry().list().pop().unwrap();
    let inner = fixture
        .registry()
        .session_of(&outer.id)
        .unwrap()
        .agent_registry()
        .unwrap()
        .list();
    assert_eq!(inner.len(), 1);
    assert_eq!(inner[0].description, "Inner");
    assert_eq!(inner[0].status, TaskStatus::Completed);
}

pub(crate) fn core_tools(directory: &Path) -> Vec<DynTool> {
    let cwd = directory.to_path_buf();
    vec![
        Arc::new(super_agent::tools::read::ReadTool::new(cwd.clone())),
        Arc::new(super_agent::tools::write::WriteTool::new(cwd.clone())),
        Arc::new(super_agent::tools::edit::EditTool::new(cwd.clone())),
        Arc::new(super_agent::tools::bash::BashTool::new(cwd)),
    ]
}

fn child_of(parent: &Arc<AgentSession>, agent_type: &AgentType, depth: usize) -> Arc<AgentSession> {
    parent
        .create_agent_session(AgentChild {
            id: &parent.background_tasks().new_id(TaskKind::Agent),
            agent_type,
            name: None,
            description: "test",
            model: parent.model(),
            thinking: parent.thinking_level(),
            depth,
            tool_use_id: "call",
            worktree: None,
        })
        .unwrap()
}

fn type_named(session: &AgentSession, name: &str) -> AgentType {
    session
        .agent_types()
        .into_iter()
        .find(|known| known.name == name)
        .unwrap()
}

#[tokio::test]
async fn each_agent_type_gets_its_tools() {
    let fixture = fixture_with(core_tools, Vec::new());
    let session = fixture.session.clone();
    // The main session runs workflows, wake-ups and worktrees; every
    // session with Read or Bash loads skills.
    assert_eq!(
        session.available_tool_names(),
        [
            "Read",
            "Write",
            "Edit",
            "Bash",
            "Gate",
            "Probe",
            "Agent",
            "SendMessage",
            "ListAgents",
            "Monitor",
            "TaskStop",
            "Workflow",
            "Skill",
            "ScheduleWakeup",
            "EnterWorktree",
            "ExitWorktree"
        ]
    );
    let names = |agent_type: &str| {
        child_of(&session, &type_named(&session, agent_type), 1).available_tool_names()
    };
    assert_eq!(
        names("general-purpose"),
        [
            "Read",
            "Write",
            "Edit",
            "Bash",
            "Gate",
            "Probe",
            "Agent",
            "SendMessage",
            "ListAgents",
            "Monitor",
            "TaskStop",
            "Skill"
        ]
    );
    for read_only in ["Explore", "Plan"] {
        assert_eq!(
            names(read_only),
            [
                "Read",
                "Bash",
                "Gate",
                "Probe",
                "SendMessage",
                "Monitor",
                "TaskStop",
                "Skill"
            ],
            "{read_only}"
        );
    }
    assert_eq!(
        names("fork"),
        [
            "Read",
            "Write",
            "Edit",
            "Bash",
            "Gate",
            "Probe",
            "SendMessage",
            "Monitor",
            "TaskStop",
            "Skill"
        ]
    );
    let definition = |text: &str| {
        parse_definition(
            Path::new("/u/custom.md"),
            text,
            AgentTypeSource::User("/u/custom.md".into()),
        )
        .unwrap()
    };
    // A type whose file names its tools gets those and nothing else, also
    // of the tools a session adds itself.
    let reader = definition("---\nname: reader\ntools: Read\n---\nRead.");
    assert_eq!(
        child_of(&session, &reader, 1).available_tool_names(),
        ["Read"]
    );
    let shell = definition("---\nname: shell\ntools: Read, Bash\n---\nRun.");
    assert_eq!(
        child_of(&session, &shell, 1).available_tool_names(),
        ["Read", "Bash"]
    );
    let watcher = definition("---\nname: watcher\ntools: [Bash, Monitor, TaskStop]\n---\nWatch.");
    assert_eq!(
        child_of(&session, &watcher, 1).available_tool_names(),
        ["Bash", "Monitor", "TaskStop"]
    );
    // Monitor and TaskStop come when the type names them, also without
    // Bash; ListAgents only with Agent, as an agent that starts none has
    // none to list.
    let observer = definition("---\nname: observer\ntools: Read, Monitor, TaskStop\n---\nWatch.");
    assert_eq!(
        child_of(&session, &observer, 1).available_tool_names(),
        ["Read", "Monitor", "TaskStop"]
    );
    let stopper = definition("---\nname: stopper\ntools: Read, TaskStop, ListAgents\n---\nStop.");
    assert_eq!(
        child_of(&session, &stopper, 1).available_tool_names(),
        ["Read", "TaskStop"]
    );
    let delegator = definition("---\nname: delegator\ntools: [Read, Agent]\n---\nDelegate.");
    assert_eq!(
        child_of(&session, &delegator, 1).available_tool_names(),
        ["Read", "Agent"]
    );
    let writer = definition("---\nname: writer\ntools: [Read, SendMessage, Skill]\n---\nTell.");
    assert_eq!(
        child_of(&session, &writer, 1).available_tool_names(),
        ["Read", "SendMessage", "Skill"]
    );
    // A host's allowlist still holds for them: a type cannot name a tool
    // the session may not offer.
    session.set_tool_selection(crate::session_runner::ToolSelection {
        allow: None,
        exclude: vec!["Monitor".into()],
    });
    assert_eq!(
        child_of(&session, &watcher, 1).available_tool_names(),
        ["Bash", "TaskStop"]
    );
    session.set_tool_selection(crate::session_runner::ToolSelection::default());

    // The instructions of a type start its agent's system prompt; a fork
    // keeps the parent's.
    let explore = child_of(&session, &type_named(&session, "Explore"), 1);
    assert!(
        explore
            .system_prompt()
            .starts_with(&prompt_todo("AgentType.Explore.instructions"))
    );
    let fork = child_of(&session, &type_named(&session, "fork"), 1);
    assert_eq!(fork.system_prompt(), "main prompt");

    // The basic mode and the Subagents switch take the agent tools away.
    let mut basic = session.settings();
    basic.mode = Mode::Basic;
    session.update_settings(basic);
    assert_eq!(
        session.available_tool_names(),
        ["Read", "Write", "Edit", "Bash", "Gate", "Probe"]
    );
    let mut off = settings();
    off.subagents.enabled = false;
    session.update_settings(off);
    assert_eq!(
        session.available_tool_names(),
        [
            "Read",
            "Write",
            "Edit",
            "Bash",
            "Gate",
            "Probe",
            "Monitor",
            "TaskStop",
            "Skill",
            "ScheduleWakeup",
            "EnterWorktree",
            "ExitWorktree"
        ]
    );
}

#[tokio::test]
async fn a_fork_starts_with_an_exact_copy_of_the_conversation_on_the_parent_model() {
    // The call names a model and an effort, and a fork ignores both: these
    // name nothing, and no error says so.
    let fixture = fixture_on(
        with_forks(),
        |_| Vec::new(),
        vec![
            (
                "main",
                vec![
                    Some(tool_call("p1", "Probe", json!({}))),
                    Some(tool_call(
                        "call_fork",
                        "Agent",
                        json!({"description": "Try it", "prompt": "fork task", "subagent_type": "fork", "model": "no-such-model-xyz", "effort": "turbo", "run_in_background": false}),
                    )),
                    Some(text("done")),
                ],
            ),
            ("fork", vec![Some(text("fork report")), Some(text("again"))]),
        ],
    );
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let fork = &fixture.seen.of("fork")[0];
    assert_eq!(fork.model, "scripted");
    assert_eq!(fork.context.system_prompt.as_deref(), Some("main prompt"));
    let messages = &fork.context.messages;
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| match message {
            Message::User(_) => "user",
            Message::Assistant(_) => "assistant",
            Message::ToolResult(_) => "result",
            Message::System(_) => "system",
        })
        .collect();
    // The copy holds what the session said in system messages too: the
    // lists that came with the parent's first message.
    assert_eq!(
        roles,
        [
            "user",
            "system",
            "assistant",
            "result",
            "assistant",
            "result",
            "user"
        ],
        "{messages:#?}"
    );
    assert_eq!(user_text(&messages[0]).as_deref(), Some("main"));
    assert!(
        matches!(&messages[2], Message::Assistant(assistant) if assistant.tool_calls().any(|call| call.id == "p1"))
    );
    assert!(
        matches!(&messages[3], Message::ToolResult(result) if result.tool_call_id == "p1" && texts(result) == ["Probe done"])
    );
    assert!(
        matches!(&messages[4], Message::Assistant(assistant) if assistant.tool_calls().any(|call| call.id == "call_fork"))
    );
    // The call that started the fork has no result yet: a stand-in.
    assert!(
        matches!(&messages[5], Message::ToolResult(result) if result.tool_call_id == "call_fork"
            && texts(result) == [prompt_todo("AgentType.fork.pending_result")])
    );
    assert_eq!(
        user_text(&messages[6]).unwrap(),
        format!("{}\nfork task", prompt_todo("AgentType.fork.instructions"))
    );
    let main = fixture.seen.of("main");
    let result = last_tool_result(&main[2].context);
    assert!(!result.is_error, "{:?}", texts(&result));
    assert_eq!(texts(&result)[0], "fork report");
    let agent = fixture.registry().list()[0].clone();
    assert_eq!(agent.agent_type, "fork");

    // A fork runs on the parent's model and effort, whatever the call says:
    // a model and an effort another agent would run on are ignored too.
    let thinking = thinking_model();
    let effort = thinking
        .supported_thinking_levels()
        .into_iter()
        .find(|level| *level != ThinkingLevel::Off)
        .unwrap();
    fixture
        .registry()
        .start(
            AgentRequest {
                agent_type: Some("fork".into()),
                model: Some(format!("{}/{}", thinking.provider, thinking.id)),
                effort: Some(effort.as_str().into()),
                ..request("Try", "fork task", false)
            },
            "call",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let forks = fixture.seen.of("fork");
    assert_eq!(forks.len(), 2);
    assert_eq!(forks[1].model, "scripted");
    for agent in fixture.registry().list() {
        let fork = fixture.registry().session_of(&agent.id).unwrap();
        assert_eq!(fork.model().id, "scripted");
        assert_eq!(fork.thinking_level(), ThinkingLevel::Off);
    }
}

/// A built-in model that thinks at some levels and not at `max`.
pub(crate) fn thinking_model() -> Model {
    Registry::from_builtin()
        .all()
        .iter()
        .find(|known| {
            let levels = known.supported_thinking_levels();
            known.reasoning && levels.len() >= 3 && !levels.contains(&ThinkingLevel::Max)
        })
        .expect("a built-in reasoning model")
        .clone()
}

#[tokio::test]
async fn definition_files_add_types_with_their_instructions_model_and_effort() {
    let thinking = thinking_model();
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "call_1",
                    "Agent",
                    json!({"description": "Review", "prompt": "review task", "subagent_type": "reviewer", "run_in_background": false}),
                )),
                Some(text("done")),
            ],
        ),
        ("review task", vec![Some(text("looks fine"))]),
    ]);
    let folder = fixture.directory.path().join("agents");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("reviewer.md"),
        format!(
            "---\nname: reviewer\ndescription: Reviews a diff\nmodel: {}/{}\neffort: low\ntools: Probe\n---\nLook at the diff.\n",
            thinking.provider, thinking.id
        ),
    )
    .unwrap();
    let session = fixture.session.clone();
    session.set_agent_resources(AgentResources {
        definitions: crate::agents::types::discover_in(Some(&folder), None),
        prompt_context: Some("\n\nThe context.".into()),
        ..Default::default()
    });
    let list = session.agent_type_list();
    let names: Vec<&str> = list.iter().map(|summary| summary.name.as_str()).collect();
    assert_eq!(names, ["general-purpose", "Explore", "Plan", "reviewer"]);
    assert_eq!(list[3].description, "Reviews a diff");

    session.prompt(vec![AgentMessage::user("main")]).await;
    // The model is told of the types in the slot of the type list, in a
    // system message after the user's first message.
    let main = fixture.seen.of("main");
    let system = main[0].context.system_prompt.clone().unwrap();
    assert!(system.contains(&prompt_todo("Agent.system_section")));
    assert!(!system.contains(&prompt_todo("Agent.type_list")));
    assert_eq!(
        user_text(&main[0].context.messages[0]).as_deref(),
        Some("main")
    );
    assert!(
        matches!(&main[0].context.messages[1], Message::System(lists)
            if lists.content.starts_with(&crate::agents::type_list_section(&list)))
    );

    let review = &fixture.seen.of("review task")[0];
    assert_eq!(review.model, thinking.id);
    assert_eq!(
        review.context.system_prompt.as_deref(),
        Some("Look at the diff.\n\nThe context.")
    );
    let tools: Vec<&str> = review
        .context
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    // `tools: Probe` gets `Probe` and nothing else.
    assert_eq!(tools, ["Probe"]);
    let agent = fixture.registry().list().pop().unwrap();
    assert_eq!(agent.agent_type, "reviewer");
    let child = fixture.registry().session_of(&agent.id).unwrap();
    assert_eq!(child.thinking_level(), ThinkingLevel::Low);
}

async fn refusal(fixture: &Fixture, request: AgentRequest) -> String {
    fixture
        .registry()
        .start(request, "call", CancellationToken::new())
        .await
        .err()
        .expect("the call fails")
        .to_string()
}

#[tokio::test]
async fn a_model_or_effort_that_does_not_fit_fails_with_what_would() {
    let fixture = fixture(Vec::new());
    assert_eq!(
        refusal(
            &fixture,
            AgentRequest {
                model: Some("no-such-model-xyz".into()),
                ..request("Try", "task", false)
            }
        )
        .await,
        "No model of the registry matches 'no-such-model-xyz'; give one it has, such as scripted/scripted."
    );
    assert_eq!(
        refusal(
            &fixture,
            AgentRequest {
                effort: Some("turbo".into()),
                ..request("Try", "task", false)
            }
        )
        .await,
        "effort 'turbo' is not a thinking level; give one of off, minimal, low, medium, high, xhigh or max."
    );
    // The parent's model does not think.
    assert_eq!(
        refusal(
            &fixture,
            AgentRequest {
                effort: Some("high".into()),
                ..request("Try", "task", false)
            }
        )
        .await,
        "scripted/scripted does not accept the effort 'high'; it accepts off."
    );
    let thinking = thinking_model();
    let accepted: Vec<&str> = thinking
        .supported_thinking_levels()
        .iter()
        .map(ThinkingLevel::as_str)
        .collect();
    assert_eq!(
        refusal(
            &fixture,
            AgentRequest {
                model: Some(format!("{}/{}", thinking.provider, thinking.id)),
                effort: Some("max".into()),
                ..request("Try", "task", false)
            }
        )
        .await,
        format!(
            "{}/{} does not accept the effort 'max'; it accepts {}.",
            thinking.provider,
            thinking.id,
            accepted.join(", ")
        )
    );
    assert_eq!(
        refusal(
            &fixture,
            AgentRequest {
                agent_type: Some("nobody".into()),
                ..request("Try", "task", false)
            }
        )
        .await,
        "No agent type is named 'nobody'; the types are general-purpose, Explore, Plan."
    );
    assert_eq!(
        refusal(
            &fixture,
            AgentRequest {
                isolation: Some(crate::agents::Isolation::Remote),
                ..request("Try", "task", false)
            }
        )
        .await,
        "isolation 'remote' is not available: agents run on this machine only. Leave isolation out."
    );
    // A worktree needs a git repository, and the fixture's folder is none.
    assert_eq!(
        refusal(
            &fixture,
            AgentRequest {
                isolation: Some(crate::agents::Isolation::Worktree),
                ..request("Try", "task", false)
            }
        )
        .await,
        format!(
            "Could not make a worktree for the agent: {} is not in a git repository. Leave isolation out to run the agent in this folder.",
            fixture.directory.path().display()
        )
    );
    // No refused call left an agent behind.
    assert!(fixture.registry().list().is_empty());
    // A type's name in another case is found.
    let explore = fixture
        .registry()
        .start(
            AgentRequest {
                agent_type: Some("explore".into()),
                ..request("Look", "task", true)
            },
            "call",
            CancellationToken::new(),
        )
        .await;
    assert!(explore.is_ok());
    assert_eq!(fixture.registry().list()[0].agent_type, "Explore");
    fixture.session.stop_background_tasks();
}

#[tokio::test]
async fn at_most_twenty_agents_run_at_once_and_agents_nest_three_levels_deep() {
    let fixture = fixture(vec![
        ("hold", vec![None; MAX_RUNNING]),
        ("quick", vec![Some(text("ok"))]),
    ]);
    let registry = fixture.registry();
    for index in 0..MAX_RUNNING {
        assert!(
            registry
                .start(
                    request(&format!("agent {index}"), "hold", true),
                    "call",
                    CancellationToken::new()
                )
                .await
                .is_ok()
        );
    }
    let seen = fixture.seen.clone();
    eventually("every agent asks", || seen.count("hold") == MAX_RUNNING).await;
    assert_eq!(
        refusal(&fixture, request("one more", "quick", true)).await,
        "20 agents of this session run already, the most at once; wait for one to end or stop one with TaskStop."
    );
    assert_eq!(fixture.session.stop_background_tasks(), MAX_RUNNING);
    let stopped = registry.clone();
    eventually("every agent stopped", || {
        stopped
            .list()
            .iter()
            .all(|agent| agent.status == TaskStatus::Stopped)
    })
    .await;
    let started = registry
        .start(
            request("one more", "quick", false),
            "call",
            CancellationToken::new(),
        )
        .await;
    assert!(started.is_ok());

    // Depth: the main session's agents are at 1; one at 3 starts none.
    let session = fixture.session.clone();
    let general = type_named(&session, "general-purpose");
    let first = child_of(&session, &general, 1);
    assert_eq!(first.agent_registry().unwrap().depth(), 1);
    let second = child_of(&first, &general, 2);
    let third = child_of(&second, &general, MAX_DEPTH);
    assert!(second.available_tool_names().contains(&"Agent".to_string()));
    assert!(third.agent_registry().is_none());
    let names = third.available_tool_names();
    assert!(!names.contains(&"Agent".to_string()));
    assert!(!names.contains(&"ListAgents".to_string()));
    assert!(names.contains(&"SendMessage".to_string()));
    assert_eq!(third.agent_link().unwrap().depth, MAX_DEPTH);
    let deepest = AgentRegistry::new(Arc::downgrade(&third), MAX_DEPTH);
    let refused = deepest
        .start(
            request("deeper", "task", false),
            "call",
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(
        refused.to_string(),
        "Agents nest at most 3 levels deep, and this agent is at the deepest level; do the task here."
    );
}

#[tokio::test]
async fn a_message_to_a_running_agent_arrives_at_its_next_step() {
    let fixture = fixture(vec![(
        "child task",
        vec![
            Some(tool_call("g1", "Gate", json!({}))),
            Some(text("child saw it")),
        ],
    )])
    .quiet();
    let registry = fixture.registry();
    registry
        .start(
            request("Work", "child task", true),
            "call_1",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let id = registry.list()[0].id.clone();
    let entered = fixture.entered.clone();
    eventually("the agent is in its tool", || {
        entered.load(Ordering::SeqCst)
    })
    .await;

    let sent = fixture
        .tool("SendMessage")
        .execute(
            "call_2",
            json!({"to": id, "summary": "a hint", "message": "use the cache"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        sent.output_text(),
        format!("Agent {id} runs; the message reaches it at its next step.")
    );
    // The summary stays with the sender, in the call's details.
    assert_eq!(sent.details["summary"], "a hint");
    fixture.gate.notify_one();
    let seen = fixture.seen.clone();
    eventually("the agent asks again", || seen.count("child task") == 2).await;
    let second = &fixture.seen.of("child task")[1];
    // The agent gets the message without the summary.
    let delivered = user_text(second.context.messages.last().unwrap()).unwrap();
    assert_eq!(
        delivered,
        format!(
            "{}\n<agent-message>\n<from>main</from>\n<message>use the cache</message>\n</agent-message>",
            prompt_todo("Notification.agent_message")
        )
    );
    assert!(!delivered.contains("a hint"));
    let session = fixture.session.clone();
    eventually("the agent ended", || {
        session.tasks()[0].status == TaskStatus::Completed
    })
    .await;
}

#[tokio::test]
async fn a_message_to_a_finished_agent_resumes_it_in_the_background() {
    let fixture = fixture(vec![(
        "child task",
        vec![Some(text("first report")), Some(text("second report"))],
    )])
    .quiet();
    let registry = fixture.registry();
    registry
        .start(
            named("worker", "Work", "child task", false),
            "call_1",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let agent = registry.list().pop().unwrap();
    assert_eq!(agent.status, TaskStatus::Completed);
    assert_eq!(agent.name.as_deref(), Some("worker"));

    // The description of the call is no name.
    let refused = fixture
        .tool("SendMessage")
        .execute(
            "call_2",
            json!({"to": "Work", "message": "now the tests"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        refused.to_string(),
        "No agent of this session has the id or name 'Work'; ListAgents lists them."
    );
    let sent = fixture
        .tool("SendMessage")
        .execute(
            "call_2",
            json!({"to": "worker", "message": "now the tests"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        sent.output_text(),
        format!(
            "Agent {} had ended; the message resumes it in the background.",
            agent.id
        )
    );
    let session = fixture.session.clone();
    let collected = Mutex::new(Vec::new());
    for _ in 0..1_000 {
        if queued(&session, &collected)
            .iter()
            .any(|message| notice_text(message).is_some())
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let messages = queued(&session, &collected);
    let notice = messages.iter().find_map(notice_text).expect("a notice");
    assert!(notice.contains(&format!("<task-id>{}</task-id>", agent.id)));
    assert!(notice.contains("<tool-use-id>call_2</tool-use-id>"));
    assert!(notice.contains("<result>second report</result>"));
    // The resumed run carried on the conversation it had: its task with
    // the lists, its report, and the message.
    let second = &fixture.seen.of("child task")[1];
    let messages = &second.context.messages;
    assert_eq!(messages.len(), 4);
    assert!(matches!(&messages[1], Message::System(_)));
    assert!(
        matches!(&messages[2], Message::Assistant(assistant) if assistant.text() == "first report")
    );
    assert!(
        user_text(&messages[3])
            .unwrap()
            .contains("<message>now the tests</message>")
    );
    // Same agent, same id, now a finished background task.
    let agents = registry.list();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].id, agent.id);
    assert_eq!(agents[0].status, TaskStatus::Completed);
    assert!(agents[0].background);
    assert_eq!(
        session.background_tasks().find(&agent.id).unwrap().status,
        TaskStatus::Completed
    );
}

#[tokio::test]
async fn an_agent_writes_to_main_through_the_queue_of_the_main_conversation() {
    let fixture = fixture(vec![(
        "child task",
        vec![
            Some(tool_call(
                "s1",
                "SendMessage",
                json!({"to": "main", "summary": "progress", "message": "half done"}),
            )),
            Some(text("report")),
        ],
    )])
    .quiet();
    let registry = fixture.registry();
    registry
        .start(
            request("Work", "child task", true),
            "call_1",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let id = registry.list()[0].id.clone();
    let session = fixture.session.clone();
    let collected = Mutex::new(Vec::new());
    for _ in 0..1_000 {
        if queued(&session, &collected).len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let messages = queued(&session, &collected);
    assert_eq!(messages.len(), 2, "{messages:#?}");
    assert!(
        matches!(&messages[0], AgentMessage::Custom(custom) if custom.custom_type == AGENT_MESSAGE)
    );
    assert_eq!(
        sent_message(&messages[0]),
        Some((id.clone(), "half done".into()))
    );
    assert!(notice_text(&messages[1]).is_some());
    let child = &fixture.seen.of("child task")[1];
    assert_eq!(texts(&last_tool_result(&child.context)), ["Sent to main."]);

    // The main session itself has no main to write to.
    let refused = fixture
        .tool("SendMessage")
        .execute(
            "call",
            json!({"to": "main", "message": "hello"}),
            CancellationToken::new(),
            None,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(
        refused.to_string(),
        "This is the main session; give the id or name of one of its agents."
    );
}

/// The session of the one agent `registry` has, once it has started.
async fn only_agent_of(registry: &Arc<AgentRegistry>) -> (String, Arc<AgentSession>) {
    let listed = registry.clone();
    eventually("the agent is there", || listed.list().len() == 1).await;
    let id = registry.list()[0].id.clone();
    let session = registry.session_of(&id).unwrap();
    (id, session)
}

/// The messages of agents among what waits for `session`, as who sent each
/// and what it says.
fn messages_for(session: &AgentSession) -> Vec<(String, String)> {
    session
        .take_queued_for_test()
        .iter()
        .filter_map(sent_message)
        .collect()
}

/// `SendMessage` as the agent of `session` calls it; its text, or its error.
async fn send_as(session: &Arc<AgentSession>, to: &str, message: &str) -> Result<String, String> {
    let send = agent_tools(Arc::downgrade(session))
        .into_iter()
        .find(|tool| tool.name() == "SendMessage")
        .unwrap();
    send.execute(
        "call",
        json!({"to": to, "message": message}),
        CancellationToken::new(),
        None,
    )
    .await
    .map(|result| result.output_text())
    .map_err(|error| error.to_string())
}

/// `main` is the session's main conversation for every agent, also for an
/// agent that another agent started. A message names its sender by its id,
/// an agent answers the agent above it by that id, and the main
/// conversation answers an agent further down by its id while it runs.
#[tokio::test]
async fn main_is_the_main_conversation_for_an_agent_of_an_agent() {
    let fixture = fixture(vec![
        ("outer task", vec![None]),
        ("inner task", vec![None, Some(text("inner done"))]),
    ])
    .quiet();
    let main = fixture.session.clone();
    let registry = fixture.registry();
    registry
        .start(
            request("Outer", "outer task", true),
            "call_1",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let (outer_id, outer) = only_agent_of(&registry).await;
    let outer_registry = outer.agent_registry().unwrap();
    outer_registry
        .start(
            request("Inner", "inner task", true),
            "call_2",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let (inner_id, inner) = only_agent_of(&outer_registry).await;
    let seen = fixture.seen.clone();
    eventually("both agents ask", || {
        seen.count("outer task") == 1 && seen.count("inner task") == 1
    })
    .await;

    // From two levels down, `main` is the main conversation, and the agent
    // in between hears nothing of it.
    assert_eq!(
        send_as(&inner, "main", "from below").await.unwrap(),
        "Sent to main."
    );
    assert_eq!(
        messages_for(&main),
        [(inner_id.clone(), "from below".to_string())]
    );
    assert!(messages_for(&outer).is_empty());
    assert_eq!(
        send_as(&outer, "main", "from the middle").await.unwrap(),
        "Sent to main."
    );
    assert_eq!(
        messages_for(&main),
        [(outer_id.clone(), "from the middle".to_string())]
    );
    // The main conversation has no `main` to write to.
    assert_eq!(
        send_as(&main, "main", "hello").await.unwrap_err(),
        "This is the main session; give the id or name of one of its agents."
    );

    // An agent's message to its own agent names the agent, not `main`, and
    // the agent below answers it by that id.
    assert_eq!(
        send_as(&outer, &inner_id, "how far?").await.unwrap(),
        format!("Agent {inner_id} runs; the message reaches it at its next step.")
    );
    assert_eq!(
        messages_for(&inner),
        [(outer_id.clone(), "how far?".to_string())]
    );
    assert_eq!(
        send_as(&inner, &outer_id, "halfway").await.unwrap(),
        format!("Sent to agent {outer_id}.")
    );
    assert_eq!(
        messages_for(&outer),
        [(inner_id.clone(), "halfway".to_string())]
    );
    assert!(messages_for(&main).is_empty());

    // The main conversation answers the agent two levels down by its id,
    // and its own agent the same way; both read `main` as the sender.
    assert_eq!(
        send_as(&main, &inner_id, "go on").await.unwrap(),
        format!("Agent {inner_id} runs; the message reaches it at its next step.")
    );
    assert_eq!(
        messages_for(&inner),
        [("main".to_string(), "go on".to_string())]
    );
    send_as(&main, &outer_id, "you too").await.unwrap();
    assert_eq!(
        messages_for(&outer),
        [("main".to_string(), "you too".to_string())]
    );
    // An agent reaches its own agents and the agents above it, no other.
    assert_eq!(
        send_as(&inner, "a00000000", "anyone?").await.unwrap_err(),
        "No agent of this session has the id or name 'a00000000'; ListAgents lists them."
    );

    // Once the agent two levels down has ended, only the agent that
    // started it resumes it.
    outer_registry.stop_all();
    outer_registry
        .wait_until_stopped(
            &inner_id,
            std::time::Duration::from_secs(10),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(outer_registry.list()[0].status, TaskStatus::Stopped);
    assert_eq!(
        send_as(&main, &inner_id, "again").await.unwrap_err(),
        format!(
            "Agent {inner_id} has ended, and only agent {outer_id}, which started it, can resume it; write to {outer_id}."
        )
    );
    assert_eq!(
        send_as(&outer, &inner_id, "again").await.unwrap(),
        format!("Agent {inner_id} had ended; the message resumes it in the background.")
    );
    let seen = fixture.seen.clone();
    eventually("the inner agent ran again", || {
        seen.count("inner task") == 2
    })
    .await;
    let resumed = &fixture.seen.of("inner task")[1];
    let delivered = user_text(resumed.context.messages.last().unwrap()).unwrap();
    assert!(
        delivered.contains(&format!(
            "<from>{outer_id}</from>\n<message>again</message>"
        )),
        "{delivered}"
    );
    main.stop_background_tasks();
}

/// An agent that starts no agents writes to main and to the agents above
/// it; any other address is refused with what it can do.
#[tokio::test]
async fn an_agent_without_agents_of_its_own_writes_to_main_and_upwards() {
    let fixture = fixture(Vec::new()).quiet();
    let session = fixture.session.clone();
    let explore = type_named(&session, "Explore");
    let reader = child_of(&session, &explore, 1);
    assert!(reader.agent_registry().is_none());
    assert_eq!(
        send_as(&reader, "main", "found it").await.unwrap(),
        "Sent to main."
    );
    let id = reader.agent_link().unwrap().id.clone();
    assert_eq!(messages_for(&session), [(id, "found it".to_string())]);
    assert_eq!(
        send_as(&reader, "someone", "hello").await.unwrap_err(),
        "This agent has no agents of its own to write to; write to main, or to an agent above it by its id."
    );
}

/// `ListAgents` prints its listing as text: a heading with the number of
/// agents, a row for each, and on a long listing a last line with the
/// cursor of the next page. The details hold the same as data.
#[tokio::test]
async fn list_agents_prints_a_row_for_each_agent_in_pages() {
    let count = PAGE_SIZE + 5;
    let fixture = fixture(vec![("quick", vec![Some(text("ok")); count])]);
    let registry = fixture.registry();
    let tool = fixture.tool("ListAgents");
    let list = |args: Value| {
        let tool = tool.clone();
        async move {
            tool.execute("call", args, CancellationToken::new(), None)
                .await
        }
    };
    // A session without agents has a section without rows.
    let none = list(json!({})).await.unwrap();
    assert_eq!(none.output_text(), "Subagents (0):");
    assert_eq!(none.details, json!({"agents": []}));

    for index in 0..count {
        let mut request = request(&format!("agent {index}"), "quick", false);
        if index == 0 {
            request.name = Some("first".into());
        }
        registry
            .start(request, "call", CancellationToken::new())
            .await
            .unwrap();
    }
    let all = registry.list();
    let first = list(json!({"channel": "anything", "q": "ignored"}))
        .await
        .unwrap();
    let text = first.output_text();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), PAGE_SIZE + 2, "{text}");
    assert_eq!(lines[0], format!("Subagents ({count}):"));
    // A named agent's row: its name with its ref, its id, type and status.
    assert_eq!(
        lines[1],
        format!(
            "  first [{}]  ·  {}  ·  general-purpose  ·  completed",
            all[0].short_ref, all[0].id
        )
    );
    // An agent without a name is addressed by its id, which stands in the
    // name's place.
    assert_eq!(
        lines[2],
        format!(
            "  {} [{}]  ·  general-purpose  ·  completed",
            all[1].id, all[1].short_ref
        )
    );
    // The last line gives the cursor of the next page.
    assert_eq!(
        lines[PAGE_SIZE + 1],
        format!("Next page (5 more): cursor \"{PAGE_SIZE}\"")
    );
    // The details hold the page as data, for clients.
    let agents = first.details["agents"].as_array().unwrap();
    assert_eq!(agents.len(), PAGE_SIZE);
    assert_eq!(
        agents[0],
        json!({"id": all[0].id, "name": "first", "ref": all[0].short_ref, "description": "agent 0", "type": "general-purpose", "status": "completed"})
    );
    assert_eq!(
        agents[1],
        json!({"id": all[1].id, "ref": all[1].short_ref, "description": "agent 1", "type": "general-purpose", "status": "completed"})
    );
    assert_eq!(first.details["nextCursor"], PAGE_SIZE.to_string());

    let second = list(json!({"cursor": first.details["nextCursor"]}))
        .await
        .unwrap();
    let text = second.output_text();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 6, "{text}");
    assert_eq!(lines[0], format!("Subagents ({count}):"));
    assert!(lines[5].starts_with(&format!("  {} [", all[count - 1].id)));
    let agents = second.details["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 5);
    assert_eq!(agents[4]["description"], format!("agent {}", count - 1));
    assert!(second.details.get("nextCursor").is_none());
    // A cursor written as a number is taken as the one the listing gave.
    assert_eq!(
        tool.prepare_arguments(json!({"cursor": PAGE_SIZE})),
        json!({"cursor": PAGE_SIZE.to_string()})
    );
    let bad = list(json!({"cursor": "later"})).await.err().unwrap();
    assert_eq!(
        bad.to_string(),
        "cursor 'later' is not one ListAgents gave; leave it out to list from the start."
    );
}

/// An agent leaves the listing of `ListAgents` 30 seconds after it stopped
/// running. Its id still finds it, and a message resumes it, which lists it
/// again.
#[tokio::test]
async fn an_agent_leaves_the_listing_soon_after_it_stopped_running() {
    use crate::agents::registry::LISTED_AFTER_END;
    use std::time::{Duration, Instant};
    assert_eq!(LISTED_AFTER_END, Duration::from_secs(30));
    let fixture = fixture(vec![
        ("quick", vec![Some(text("ok")), Some(text("again"))]),
        ("hold", vec![None]),
    ])
    .quiet();
    let registry = fixture.registry();
    for (description, prompt, background) in [("Done", "quick", false), ("Held", "hold", true)] {
        registry
            .start(
                request(description, prompt, background),
                "call",
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let agents = registry.list();
    let (done, held) = (agents[0].clone(), agents[1].clone());
    assert_eq!(done.status, TaskStatus::Completed);
    let listed = |at: Instant| -> Vec<String> {
        registry
            .listed_at(at)
            .into_iter()
            .map(|agent| agent.id)
            .collect()
    };
    let both = [done.id.clone(), held.id.clone()];
    let only_held = std::slice::from_ref(&held.id);
    let ended = Instant::now();
    assert_eq!(listed(ended), both);
    assert_eq!(listed(ended + Duration::from_secs(20)), both);
    // Later the one that ended is gone, and the one that runs stays.
    let later = Duration::from_secs(31);
    assert_eq!(listed(ended + later), only_held);
    assert_eq!(listed(ended + Duration::from_secs(3600)), only_held);
    // The tool lists what is listed now.
    let listing = fixture
        .tool("ListAgents")
        .execute("call", json!({}), CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(listing.details["agents"].as_array().unwrap().len(), 2);
    // An agent that left the listing is still one of the session's agents:
    // its id finds it, and a message resumes it.
    assert_eq!(registry.list_started().len(), 2);
    assert_eq!(registry.find(&done.id).unwrap().id, done.id);
    let sent = fixture
        .tool("SendMessage")
        .execute(
            "call",
            json!({"to": done.id, "message": "once more"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(sent.details["resumed"], true);
    // While it runs it is listed whenever one looks, and for another 30
    // seconds from the end of this run.
    let session = fixture.session.clone();
    let id = done.id.clone();
    eventually("the resumed run ends", || {
        session
            .background_tasks()
            .find(&id)
            .is_some_and(|task| !task.status.is_running())
    })
    .await;
    let again = fixture.registry();
    eventually("the run is closed", || {
        again.find(&id).unwrap().status == TaskStatus::Completed
    })
    .await;
    let ended = Instant::now();
    assert_eq!(listed(ended), both);
    assert_eq!(listed(ended + later), only_held);
    fixture.session.stop_background_tasks();
}

/// Every agent has a short ref, which the listing prints after its name. A
/// name or an id with a ref after it addresses exactly the agent of that
/// row, also one whose name a newer agent was given.
#[tokio::test]
async fn a_ref_after_a_name_or_an_id_addresses_exactly_that_agent() {
    let fixture = fixture_with(|_| Vec::new(), vec![("quick", vec![Some(text("ok")); 5])]).quiet();
    let registry = fixture.registry();
    for name in [Some("same"), Some("same"), None] {
        registry
            .start(
                AgentRequest {
                    name: name.map(str::to_string),
                    ..request("Work", "quick", false)
                },
                "call",
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let agents = registry.list();
    let (older, newer, unnamed) = (&agents[0], &agents[1], &agents[2]);
    for agent in &agents {
        assert_eq!(agent.short_ref.len(), 6, "{}", agent.short_ref);
        assert!(
            agent
                .short_ref
                .chars()
                .all(|digit| digit.is_ascii_digit() || ('a'..='f').contains(&digit)),
            "{}",
            agent.short_ref
        );
    }
    assert_ne!(older.short_ref, newer.short_ref);
    let found = |to: String| registry.find(&to).map(|agent| agent.id);
    // The bare name is the newest agent; the ref reaches the older one.
    assert_eq!(found("same".into()).unwrap(), newer.id);
    assert_eq!(
        found(format!("same [{}]", older.short_ref)).unwrap(),
        older.id
    );
    assert_eq!(
        found(format!("same [{}]", newer.short_ref)).unwrap(),
        newer.id
    );
    // An id takes its ref too, as the row of an agent without a name
    // prints it, and the case of a ref's letters does not matter.
    assert_eq!(
        found(format!("{} [{}]", unnamed.id, unnamed.short_ref)).unwrap(),
        unnamed.id
    );
    assert_eq!(
        found(format!("{} [{}]", older.id, older.short_ref.to_uppercase())).unwrap(),
        older.id
    );
    // A ref with another agent's name, and a ref no agent has, find none.
    for to in [
        format!("same [{}]", unnamed.short_ref),
        format!("other [{}]", older.short_ref),
        "same [000000]".to_string(),
    ] {
        assert_eq!(
            found(to.clone()).unwrap_err().to_string(),
            format!("No agent of this session is listed as '{to}'; ListAgents lists them.")
        );
    }
    // SendMessage delivers to the agent of the row.
    let sent = fixture
        .tool("SendMessage")
        .execute(
            "call",
            json!({"to": format!("same [{}]", older.short_ref), "message": "you, specifically"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(sent.details["to"], json!(older.id));
    let session = fixture.session.clone();
    eventually("the run ends", || {
        session.tasks().iter().all(|task| !task.status.is_running())
    })
    .await;
    assert_eq!(fixture.seen.count("quick"), 4);
}

#[tokio::test]
async fn an_interrupt_stops_the_agent_the_turn_waits_for_and_spares_background_ones() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "bg",
                    "Agent",
                    json!({"description": "Background", "prompt": "bg task"}),
                )),
                Some(tool_call(
                    "fg",
                    "Agent",
                    json!({"description": "Waited", "prompt": "fg task", "run_in_background": false}),
                )),
            ],
        ),
        ("bg task", vec![None]),
        ("fg task", vec![None]),
    ]);
    let session = fixture.session.clone();
    let turn = tokio::spawn({
        let session = session.clone();
        async move { session.prompt(vec![AgentMessage::user("main")]).await }
    });
    let seen = fixture.seen.clone();
    eventually("both agents ask", || {
        seen.count("bg task") == 1 && seen.count("fg task") == 1
    })
    .await;
    session.abort();
    tokio::time::timeout(std::time::Duration::from_secs(5), turn)
        .await
        .expect("the turn ends")
        .unwrap();

    let registry = fixture.registry();
    let find = |description: &str| {
        registry
            .list()
            .into_iter()
            .find(|agent| agent.description == description)
            .unwrap()
    };
    assert_eq!(find("Waited").status, TaskStatus::Stopped);
    let background = find("Background");
    assert_eq!(background.status, TaskStatus::Running);
    assert!(registry.session_of(&background.id).unwrap().is_running());
    assert_eq!(
        session
            .background_tasks()
            .find(&background.id)
            .unwrap()
            .status,
        TaskStatus::Running
    );

    // TaskStop stops it through the task registry, without a notice.
    let stop = TaskStopTool::new(Arc::downgrade(&session));
    let stopped = stop
        .execute(
            "call",
            json!({"task_id": background.id}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        stopped.output_text(),
        format!("Stopped the agent task {} (Background).", background.id)
    );
    assert_eq!(find("Background").status, TaskStatus::Stopped);
    let child = registry.session_of(&background.id).unwrap();
    eventually("the agent stopped", || !child.is_running()).await;
    assert!(!session.has_queued_entries());
}

/// A background agent's task has the agent's name while the agent is the
/// newest that was given it, so `TaskStop` stops that one by the name; an
/// earlier agent of the name is stopped by its id, and any agent by the
/// description of its call while no other running task shares it.
#[tokio::test]
async fn a_background_agent_is_stopped_by_its_name() {
    let fixture = fixture(vec![
        ("first", vec![None]),
        ("second", vec![None]),
        ("third", vec![None]),
        ("fourth", vec![None]),
    ]);
    let session = fixture.session.clone();
    let registry = fixture.registry();
    let mut ids = Vec::new();
    for (name, description, prompt) in [
        (Some("sleeper"), "Sleep", "first"),
        (Some("sleeper"), "Sleep", "second"),
        (Some("third"), "Wait", "third"),
        (None, "Unnamed", "fourth"),
    ] {
        let started = registry
            .start(
                AgentRequest {
                    name: name.map(str::to_string),
                    ..request(description, prompt, true)
                },
                "call",
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let crate::agents::registry::Started::Background(agent) = started else {
            panic!("a background agent");
        };
        assert_eq!(agent.name.as_deref(), name);
        ids.push(agent.id);
    }
    // The name passed from the first agent's task to the second's.
    let task = |id: &str| session.background_tasks().find(id).unwrap();
    let names: Vec<Option<String>> = ids.iter().map(|id| task(id).name).collect();
    assert_eq!(
        names,
        [
            None,
            Some("sleeper".to_string()),
            Some("third".to_string()),
            None
        ]
    );
    assert_eq!(task(&ids[0]).description, "Sleep");

    let stop = TaskStopTool::new(Arc::downgrade(&session));
    let stop_named = |name: &'static str| {
        stop.execute(
            "call",
            json!({"task_id": name}),
            CancellationToken::new(),
            None,
        )
    };
    // The name names the newest agent that was given it.
    let stopped = stop_named("sleeper").await.unwrap();
    assert_eq!(
        stopped.output_text(),
        format!("Stopped the agent task {} (Sleep).", ids[1])
    );
    assert!(task(&ids[0]).status.is_running());
    // The earlier one is stopped by the description of its call, now that
    // it is the one running task with it, or by its id.
    let stopped = stop_named("Sleep").await.unwrap();
    assert_eq!(
        stopped.output_text(),
        format!("Stopped the agent task {} (Sleep).", ids[0])
    );
    let stopped = session.stop_task("third").unwrap();
    assert_eq!(stopped.id, ids[2]);
    let stopped = session.stop_task("Unnamed").unwrap();
    assert_eq!(stopped.id, ids[3]);
    for id in &ids {
        assert_eq!(task(id).status, TaskStatus::Stopped);
    }
    session.stop_background_tasks();
}

/// The calls of one answer take effect in its order: a message, a stop
/// and a listing after an `Agent` call find the agent it started, and two
/// messages to one agent reach it in the order they were sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agent_tools_of_one_answer_take_effect_in_its_order() {
    let mut answer = tool_call(
        "a1",
        "Agent",
        json!({"description": "Alpha", "name": "alpha", "prompt": "alpha task", "run_in_background": true}),
    );
    for (id, name, arguments) in [
        (
            "s1",
            "SendMessage",
            json!({"to": "alpha", "message": "MSG-1"}),
        ),
        (
            "s2",
            "SendMessage",
            json!({"to": "alpha", "message": "MSG-2"}),
        ),
        (
            "a2",
            "Agent",
            json!({"description": "Beta", "name": "beta", "prompt": "beta task", "run_in_background": true}),
        ),
        ("t1", "TaskStop", json!({"task_id": "beta"})),
        ("l1", "ListAgents", json!({})),
    ] {
        answer
            .content
            .push(super_ai::ContentBlock::ToolCall(super_ai::ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
                thought_signature: None,
            }));
    }
    let fixture = fixture(vec![
        ("main", vec![Some(answer), Some(text("done"))]),
        (
            "alpha task",
            vec![
                Some(tool_call("g1", "Gate", json!({}))),
                Some(text("alpha done")),
            ],
        ),
        ("beta task", vec![None]),
    ]);
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let results: HashMap<String, (bool, String)> = fixture.seen.of("main")[1]
        .context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((
                result.tool_call_id.clone(),
                (result.is_error, texts(result).join("\n")),
            )),
            _ => None,
        })
        .collect();
    for id in ["s1", "s2", "t1", "l1"] {
        assert!(!results[id].0, "{id}: {}", results[id].1);
    }
    assert!(results["t1"].1.contains("(Beta)"), "{}", results["t1"].1);
    assert!(
        results["l1"].1.contains("alpha") && results["l1"].1.contains("beta"),
        "{}",
        results["l1"].1
    );
    // Both messages wait for Alpha's next step, in the order they were sent.
    fixture.gate.notify_one();
    let seen = fixture.seen.clone();
    eventually("Alpha asks again", || seen.count("alpha task") == 2).await;
    let delivered: Vec<String> = fixture.seen.of("alpha task")[1]
        .context
        .messages
        .iter()
        .filter_map(user_text)
        .filter(|text| text.contains("<message>MSG-"))
        .collect();
    assert_eq!(delivered.len(), 2, "{delivered:?}");
    assert!(delivered[0].contains("MSG-1") && delivered[1].contains("MSG-2"));
    session.stop_background_tasks();
}

/// A `TaskStop` of an agent and a `SendMessage` to it in one answer: the
/// agent is stopped when `TaskStop` answers, and the message resumes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_after_a_stop_in_one_answer_resumes_the_stopped_agent() {
    let mut answer = tool_call("t1", "TaskStop", json!({"task_id": "x"}));
    answer
        .content
        .push(super_ai::ContentBlock::ToolCall(super_ai::ToolCall {
            id: "s1".into(),
            name: "SendMessage".into(),
            arguments: json!({"to": "x", "message": "NEW-ORDERS"}),
            thought_signature: None,
        }));
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "a1",
                    "Agent",
                    json!({"description": "X", "name": "x", "prompt": "x task", "run_in_background": true}),
                )),
                Some(tool_call("g1", "Gate", json!({}))),
                Some(answer),
                Some(text("done")),
            ],
        ),
        ("x task", vec![None, Some(text("x resumed"))]),
    ]);
    let session = fixture.session.clone();
    let turn = tokio::spawn(async move { session.prompt(vec![AgentMessage::user("main")]).await });
    let seen = fixture.seen.clone();
    eventually("X asks", || seen.count("x task") == 1).await;
    let entered = fixture.entered.clone();
    eventually("the main turn waits", || entered.load(Ordering::SeqCst)).await;
    fixture.gate.notify_one();
    turn.await.unwrap();
    let results: HashMap<String, (bool, String)> = fixture.seen.of("main")[3]
        .context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((
                result.tool_call_id.clone(),
                (result.is_error, texts(result).join("\n")),
            )),
            _ => None,
        })
        .collect();
    for id in ["t1", "s1"] {
        assert!(!results[id].0, "{id}: {}", results[id].1);
    }
    let seen = fixture.seen.clone();
    eventually("X is resumed", || seen.count("x task") == 2).await;
    assert!(
        fixture.seen.of("x task")[1]
            .context
            .messages
            .iter()
            .filter_map(user_text)
            .any(|text| text.contains("NEW-ORDERS"))
    );
    fixture.session.stop_background_tasks();
}

/// The agent tools of a session with `settings`.
fn agent_tools_on(settings: Settings) -> (Fixture, Vec<DynTool>) {
    let fixture = fixture_on(settings, |_| Vec::new(), Vec::new());
    let tools = agent_tools(Arc::downgrade(&fixture.session));
    (fixture, tools)
}

/// What is the same in the schemas whatever the settings say.
fn assert_fixed_schema_parts(tools: &[DynTool]) {
    for (tool, required) in tools.iter().zip([
        json!(["description", "prompt"]),
        json!(["to", "message"]),
        Value::Null,
    ]) {
        assert!(tool.advanced_only());
        let schema = tool.parameters();
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], required);
    }
    let agent = tools[0].parameters();
    assert_eq!(
        agent["properties"]["isolation"]["enum"],
        json!(["worktree", "remote"])
    );
    let send = tools[1].parameters();
    // A long summary is cut, not refused: the schema names no limit.
    assert_eq!(send["properties"]["summary"]["type"], "string");
    assert!(send["properties"]["summary"].get("maxLength").is_none());
    assert_eq!(send["properties"]["message"]["default"], "");
    assert_eq!(
        send["properties"]["to"]["allOf"].as_array().unwrap().len(),
        2
    );
}

fn parameter_names(tool: &DynTool) -> Vec<String> {
    let schema = tool.parameters();
    let mut names: Vec<String> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    names.sort_unstable();
    names
}

#[tokio::test]
async fn with_forks_and_agent_teams_the_agent_tools_have_the_whole_interface_and_their_slots() {
    let (_fixture, tools) = agent_tools_on(Settings {
        enable_fork_subagents: true,
        enable_agent_teams: true,
        ..settings()
    });
    let expected = [
        (
            "Agent",
            vec![
                "description",
                "prompt",
                "subagent_type",
                "name",
                "model",
                "effort",
                "run_in_background",
                "isolation",
            ],
        ),
        (
            "SendMessage",
            vec!["to", "summary", "message", "notify_when_idle"],
        ),
        ("ListAgents", vec!["channel", "q", "cursor"]),
    ];
    for (tool, (name, parameters)) in tools.iter().zip(expected) {
        assert_eq!(tool.name(), name);
        assert_eq!(
            tool.description(),
            prompt_todo(&format!("{name}.description"))
        );
        let mut sorted = parameters.clone();
        sorted.sort_unstable();
        assert_eq!(parameter_names(tool), sorted, "{name}");
        let schema = tool.parameters();
        for parameter in parameters {
            assert_eq!(
                schema["properties"][parameter]["description"],
                prompt_todo(&format!("{name}.param.{parameter}"))
            );
        }
    }
    assert_fixed_schema_parts(&tools);
}

/// As the settings are until they say otherwise, the tools show the texts
/// for a session without the type `fork` that reaches only its own agents,
/// and `SendMessage` has no `notify_when_idle`. Tools whose session has
/// ended show the same.
#[tokio::test]
async fn without_forks_and_agent_teams_the_agent_tools_show_the_texts_for_that() {
    let (fixture, tools) = agent_tools_on(settings());
    let own = |key: &str| prompt_todo(&format!("{key}.own_agents"));
    for tools in [&tools, &agent_tools(std::sync::Weak::new())] {
        let (agent, send, list) = (&tools[0], &tools[1], &tools[2]);
        // `Agent` leaves `fork` out.
        assert_eq!(agent.description(), texts::agent_description(false));
        let schema = agent.parameters();
        for name in [
            "description",
            "prompt",
            "subagent_type",
            "model",
            "effort",
            "run_in_background",
            "isolation",
        ] {
            assert_eq!(
                schema["properties"][name]["description"],
                texts::agent_parameter(name, false),
                "{name}"
            );
        }
        // `name` is not shown, and a call may give it all the same.
        assert!(schema["properties"].get("name").is_none());
        assert_eq!(
            agent.accepted_parameters()["properties"]["name"],
            json!({"type": "string", "description": prompt_todo("Agent.param.name")})
        );
        // `SendMessage` and `ListAgents` have the texts of their own slots.
        assert_eq!(send.description(), own("SendMessage.description"));
        assert_eq!(parameter_names(send), ["message", "summary", "to"]);
        let schema = send.parameters();
        for name in ["to", "summary", "message"] {
            assert_eq!(
                schema["properties"][name]["description"],
                own(&format!("SendMessage.param.{name}")),
                "{name}"
            );
        }
        assert_eq!(list.description(), own("ListAgents.description"));
        assert_eq!(parameter_names(list), ["channel", "cursor", "q"]);
        let schema = list.parameters();
        for name in ["channel", "q", "cursor"] {
            assert_eq!(
                schema["properties"][name]["description"],
                prompt_todo(&format!("ListAgents.param.{name}"))
            );
        }
        assert_fixed_schema_parts(tools);
    }

    // Each setting chooses its own texts and leaves the other's alone.
    let (agent, send, list) = (&tools[0], &tools[1], &tools[2]);
    fixture.session.update_settings(with_forks());
    assert_eq!(agent.description(), prompt_todo("Agent.description"));
    assert_eq!(
        agent.parameters()["properties"]["model"]["description"],
        prompt_todo("Agent.param.model")
    );
    assert_eq!(send.description(), own("SendMessage.description"));
    assert_eq!(list.description(), own("ListAgents.description"));
    assert!(agent.parameters()["properties"].get("name").is_none());
    fixture.session.update_settings(with_agent_teams());
    assert_eq!(agent.description(), texts::agent_description(false));
    assert_eq!(
        agent.parameters()["properties"]["name"]["description"],
        prompt_todo("Agent.param.name")
    );
    assert_eq!(agent.parameters(), agent.accepted_parameters());
    assert_eq!(send.description(), prompt_todo("SendMessage.description"));
    assert_eq!(
        parameter_names(send),
        ["message", "notify_when_idle", "summary", "to"]
    );
    assert_eq!(
        send.parameters()["properties"]["to"]["description"],
        prompt_todo("SendMessage.param.to")
    );
    assert_eq!(list.description(), prompt_todo("ListAgents.description"));
}

/// The texts reach the model with the next request after a setting
/// changed, and the list of agent types is said again with `fork` in it.
#[tokio::test]
async fn the_settings_choose_the_texts_and_the_types_the_model_gets() {
    let fixture = fixture(vec![(
        "main",
        vec![Some(text("one")), Some(text("two")), Some(text("three"))],
    )]);
    let session = fixture.session.clone();
    let tool = |request: &Request, name: &str| {
        request
            .context
            .tools
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("the request offers {name}"))
            .clone()
    };
    let lists = |request: &Request| system_texts(&request.context).pop().unwrap();
    let fork_listed = "<agent-type><name>fork</name>";

    session.prompt(vec![AgentMessage::user("main")]).await;
    let first = fixture.seen.of("main").pop().unwrap();
    // The slot for a session without `fork` is part of what `Agent` says.
    assert!(
        tool(&first, "Agent")
            .description
            .contains(&prompt_todo("Agent.description.without_fork"))
    );
    assert_eq!(
        tool(&first, "SendMessage").description,
        prompt_todo("SendMessage.description.own_agents")
    );
    assert!(
        tool(&first, "SendMessage").parameters["properties"]
            .get("notify_when_idle")
            .is_none()
    );
    assert_eq!(
        tool(&first, "ListAgents").description,
        prompt_todo("ListAgents.description.own_agents")
    );
    assert!(!lists(&first).contains(fork_listed));
    assert_eq!(system_texts(&first.context).len(), 1);

    session.update_settings(Settings {
        enable_fork_subagents: true,
        enable_agent_teams: true,
        ..settings()
    });
    session.prompt(vec![AgentMessage::user("again")]).await;
    let second = fixture.seen.of("main").pop().unwrap();
    assert_eq!(
        tool(&second, "Agent").description,
        prompt_todo("Agent.description")
    );
    assert_eq!(
        tool(&second, "SendMessage").description,
        prompt_todo("SendMessage.description")
    );
    assert_eq!(
        tool(&second, "SendMessage").parameters["properties"]["notify_when_idle"]["description"],
        prompt_todo("SendMessage.param.notify_when_idle")
    );
    assert_eq!(
        tool(&second, "ListAgents").description,
        prompt_todo("ListAgents.description")
    );
    // The types changed, so the lists came again, now with `fork`.
    assert_eq!(system_texts(&second.context).len(), 2);
    assert!(lists(&second).contains(fork_listed));

    // Off again: the type leaves the list with the next message.
    session.update_settings(settings());
    session.prompt(vec![AgentMessage::user("once more")]).await;
    let third = fixture.seen.of("main").pop().unwrap();
    assert_eq!(system_texts(&third.context).len(), 3);
    assert!(!lists(&third).contains(fork_listed));
    assert_eq!(
        tool(&third, "Agent").description,
        tool(&first, "Agent").description
    );
}

/// `notify_when_idle` is no parameter of `SendMessage` while agent teams are
/// off: a call that names it is refused like one with any unknown
/// parameter. While they are on it is one, and the tool says that notices
/// of other sessions are not there yet.
#[tokio::test]
async fn a_call_with_notify_when_idle_is_refused_as_unknown_without_agent_teams() {
    let call = |id: &str| {
        Some(tool_call(
            id,
            "SendMessage",
            json!({"to": "x", "message": "m", "notify_when_idle": true}),
        ))
    };
    let fixture = fixture(vec![(
        "main",
        vec![call("s1"), Some(text("one")), call("s2"), Some(text("two"))],
    )]);
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let off = last_tool_result(&fixture.seen.of("main")[1].context);
    assert!(off.is_error);
    let refusal = texts(&off).join("\n");
    assert!(
        refusal.starts_with("Invalid tool arguments") && refusal.contains("notify_when_idle"),
        "{refusal}"
    );

    session.update_settings(with_agent_teams());
    session.prompt(vec![AgentMessage::user("again")]).await;
    let on = last_tool_result(&fixture.seen.of("main")[3].context);
    assert!(on.is_error);
    assert_eq!(
        texts(&on),
        ["notify_when_idle is not available; leave it out."]
    );
}

/// While `enableForkSubagents` is off, as it is until the settings say
/// otherwise, no new agent is a fork: the type is not offered and a call
/// that asks for it is refused. A fork that exists goes on as one.
#[tokio::test]
async fn the_fork_type_is_offered_only_while_its_setting_is_on() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "call_fork",
                    "Agent",
                    json!({"description": "Try it", "prompt": "fork task", "subagent_type": "fork", "run_in_background": false}),
                )),
                Some(text("done")),
            ],
        ),
        (
            "fork",
            vec![Some(text("fork report")), Some(text("went on"))],
        ),
    ]);
    let session = fixture.session.clone();
    let offered = |session: &AgentSession| -> Vec<String> {
        session
            .agent_type_list()
            .into_iter()
            .map(|summary| summary.name)
            .collect()
    };
    assert_eq!(offered(&session), ["general-purpose", "Explore", "Plan"]);
    assert!(!session.fork_agents_enabled());
    assert!(
        session
            .offered_agent_types()
            .iter()
            .all(|known| !known.is_fork())
    );
    // The session still knows the type, for a fork it started before.
    assert!(session.agent_types().iter().any(AgentType::is_fork));

    session.prompt(vec![AgentMessage::user("main")]).await;
    let off = "The agent type 'fork' is switched off (the setting enableForkSubagents switches it on); the types are general-purpose, Explore, Plan.";
    let result = last_tool_result(&fixture.seen.of("main")[1].context);
    assert!(result.is_error);
    assert_eq!(texts(&result), [off]);
    // Its name in another case is the same type.
    assert_eq!(
        refusal(
            &fixture,
            AgentRequest {
                agent_type: Some("Fork".into()),
                ..request("Try", "fork task", false)
            }
        )
        .await,
        off
    );
    assert!(fixture.registry().list().is_empty());
    assert_eq!(fixture.seen.count("fork"), 0);

    session.update_settings(with_forks());
    assert_eq!(
        offered(&session),
        ["general-purpose", "Explore", "Plan", "fork"]
    );
    fixture
        .registry()
        .start(
            AgentRequest {
                agent_type: Some("fork".into()),
                ..request("Try", "fork task", false)
            },
            "call",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let fork = fixture.registry().list().pop().unwrap();
    assert_eq!(fork.agent_type, "fork");
    assert_eq!(fork.status, TaskStatus::Completed);

    // Switched off again, the fork it has answers a message as before.
    session.update_settings(settings());
    assert_eq!(offered(&session), ["general-purpose", "Explore", "Plan"]);
    let sent = fixture
        .tool("SendMessage")
        .execute(
            "call_more",
            json!({"to": fork.id, "message": "go on"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(sent.details["resumed"], true);
    let seen = fixture.seen.clone();
    eventually("the fork goes on", || seen.count("fork") == 2).await;
    session.wait_for_background_work().await;
    assert_eq!(
        fixture.registry().find(&fork.id).unwrap().status,
        TaskStatus::Completed
    );
}

/// The `subagentModel` setting names the model of an agent whose call and
/// type name none. `inherit` is the model of the session that starts the
/// agent, and a fork always runs on that.
#[tokio::test]
async fn an_agent_that_names_no_model_runs_on_the_subagent_model_of_the_settings() {
    let thinking = thinking_model();
    let other = Registry::from_builtin()
        .all()
        .iter()
        .find(|known| known.id != thinking.id)
        .expect("a second built-in model")
        .clone();
    let named = |model: &Model| format!("{}/{}", model.provider, model.id);
    let level = thinking
        .supported_thinking_levels()
        .into_iter()
        .find(|level| *level != ThinkingLevel::Off)
        .unwrap();
    let with_model = |pattern: &str| Settings {
        subagent_model: Some(pattern.to_string()),
        ..with_forks()
    };
    let lanes = [
        "plain",
        "own",
        "typed",
        "call inherits",
        "type inherits",
        "fork",
        "level",
        "unset",
        "inherit",
        "blank",
        "broken own",
    ];
    let fixture = fixture_on(
        with_model(&named(&thinking)),
        |_| Vec::new(),
        lanes
            .iter()
            .map(|lane| (*lane, vec![Some(text("ok"))]))
            .collect(),
    );
    let session = fixture.session.clone();
    let folder = fixture.directory.path().join("agents");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("modelled.md"),
        format!(
            "---\nname: modelled\nmodel: {}\n---\nWork.\n",
            named(&other)
        ),
    )
    .unwrap();
    std::fs::write(
        folder.join("inheriting.md"),
        "---\nname: inheriting\nmodel: inherit\n---\nWork.\n",
    )
    .unwrap();
    session.set_agent_resources(AgentResources {
        definitions: crate::agents::types::discover_in(Some(&folder), None),
        ..Default::default()
    });
    // The model the agent of a request ran on, by the lane of its prompt.
    let ran_on = |request: AgentRequest| {
        let fixture = &fixture;
        async move {
            let lane = request.prompt.clone();
            fixture
                .registry()
                .start(request, "call", CancellationToken::new())
                .await
                .unwrap();
            fixture.seen.of(&lane)[0].model.clone()
        }
    };

    // Neither the call nor the type names one: the setting's.
    assert_eq!(ran_on(request("Plain", "plain", false)).await, thinking.id);
    // The call's own model comes first, then the type's.
    assert_eq!(
        ran_on(AgentRequest {
            model: Some(named(&other)),
            ..request("Own", "own", false)
        })
        .await,
        other.id
    );
    assert_eq!(
        ran_on(AgentRequest {
            agent_type: Some("modelled".into()),
            ..request("Typed", "typed", false)
        })
        .await,
        other.id
    );
    // `inherit`, in the call or the type, is the session's own model.
    assert_eq!(
        ran_on(AgentRequest {
            model: Some("inherit".into()),
            ..request("Inherits", "call inherits", false)
        })
        .await,
        "scripted"
    );
    assert_eq!(
        ran_on(AgentRequest {
            agent_type: Some("inheriting".into()),
            ..request("Inherits", "type inherits", false)
        })
        .await,
        "scripted"
    );
    // A fork runs on the session's model whatever the setting says.
    fixture
        .registry()
        .start(
            AgentRequest {
                agent_type: Some("fork".into()),
                ..request("Fork", "fork task", false)
            },
            "call",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(fixture.seen.of("fork")[0].model, "scripted");

    // A thinking level after the model's name is the agent's level.
    session.update_settings(with_model(&format!(
        "{}:{}",
        named(&thinking),
        level.as_str()
    )));
    assert_eq!(ran_on(request("Level", "level", false)).await, thinking.id);
    let agent = fixture.registry().list().pop().unwrap();
    assert_eq!(
        fixture
            .registry()
            .session_of(&agent.id)
            .unwrap()
            .thinking_level(),
        level
    );

    // Unset, `inherit` and an empty value all mean the session's model.
    session.update_settings(with_forks());
    assert_eq!(session.subagent_model(), None);
    assert_eq!(ran_on(request("Unset", "unset", false)).await, "scripted");
    session.update_settings(with_model("inherit"));
    assert_eq!(session.subagent_model(), None);
    assert_eq!(
        ran_on(request("Inherit", "inherit", false)).await,
        "scripted"
    );
    session.update_settings(with_model("  "));
    assert_eq!(session.subagent_model(), None);
    assert_eq!(ran_on(request("Blank", "blank", false)).await, "scripted");

    // A setting that names no model fails the call that would need it, and
    // a call with a model of its own works.
    session.update_settings(with_model("no-such-model-xyz"));
    let agents = fixture.registry().list().len();
    assert_eq!(
        refusal(&fixture, request("Broken", "broken", false)).await,
        "The setting subagentModel names 'no-such-model-xyz', and no model of the registry matches it; correct the setting, or give a model for this agent."
    );
    assert_eq!(fixture.registry().list().len(), agents);
    assert_eq!(
        ran_on(AgentRequest {
            model: Some(named(&other)),
            ..request("Own", "broken own", false)
        })
        .await,
        other.id
    );
}

/// A summary longer than 200 characters is cut to 200 and the message is
/// sent; the summary is kept for clients and does not reach the receiver.
#[tokio::test]
async fn a_long_summary_is_cut_and_stays_with_the_sender() {
    use crate::agents::tools::SUMMARY_LENGTH;
    assert_eq!(SUMMARY_LENGTH, 200);
    let call = |summary: &str| {
        tool_call(
            "s1",
            "SendMessage",
            json!({"to": "main", "summary": summary, "message": "half done"}),
        )
    };
    let long = "é".repeat(SUMMARY_LENGTH + 50);
    let fixture = fixture(vec![(
        "child task",
        vec![
            Some(call(&long)),
            Some(text("report")),
            Some(text("more done")),
        ],
    )])
    .quiet();
    fixture
        .registry()
        .start(
            request("Work", "child task", false),
            "call_1",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    // The call went through the check of its arguments and was not refused.
    let child = &fixture.seen.of("child task")[1];
    let result = last_tool_result(&child.context);
    assert!(!result.is_error, "{:?}", texts(&result));
    assert_eq!(texts(&result), ["Sent to main."]);
    assert_eq!(
        result.details.as_ref().unwrap()["summary"],
        "é".repeat(SUMMARY_LENGTH)
    );
    // The main session got the message, and nothing of the summary.
    let messages = fixture.session.take_queued_for_test();
    assert_eq!(messages.len(), 1, "{messages:#?}");
    let AgentMessage::Custom(custom) = &messages[0] else {
        panic!("a message of an agent");
    };
    assert!(!custom.content.as_text().contains('é'));
    let details = custom.details.as_ref().unwrap();
    assert_eq!(details["message"], "half done");
    assert!(details.get("summary").is_none());
    // A call without a summary has none in its details.
    let plain = fixture
        .tool("SendMessage")
        .execute(
            "call",
            json!({"to": fixture.registry().list()[0].id, "summary": " ", "message": "more"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert!(plain.details.get("summary").is_none());
    let session = fixture.session.clone();
    eventually("the resumed run ends", || {
        session.tasks().iter().all(|task| !task.status.is_running())
    })
    .await;
}

#[tokio::test]
async fn send_message_refuses_what_it_cannot_do() {
    let fixture = fixture(Vec::new());
    let send = fixture.tool("SendMessage");
    let refuse = |args: Value| {
        let send = send.clone();
        async move {
            send.execute("call", args, CancellationToken::new(), None)
                .await
                .err()
                .unwrap()
                .to_string()
        }
    };
    assert_eq!(
        refuse(json!({"to": "x", "message": "m", "notify_when_idle": true})).await,
        "notify_when_idle is not available; leave it out."
    );
    assert_eq!(
        refuse(json!({"to": "x", "message": " "})).await,
        "message is empty; give the text to send."
    );
    assert_eq!(
        refuse(json!({"to": "nobody", "message": "m"})).await,
        "No agent of this session has the id or name 'nobody'; ListAgents lists them."
    );
}

/// What a name may be: letters, digits, underscores and hyphens, starting
/// with a letter or a digit, at most 64 characters, and no word that
/// addresses something else. A word shaped like an id is a name too.
#[tokio::test]
async fn an_agent_is_given_only_a_name_that_can_address_it() {
    let fixture = fixture(vec![("quick", vec![Some(text("ok")); 8])]);
    let start = |name: &str| {
        let registry = fixture.registry();
        let request = named(name, "Work", "quick", false);
        async move {
            match registry
                .start(request, "call", CancellationToken::new())
                .await
            {
                Ok(_) => Ok(registry.list().pop().unwrap()),
                Err(error) => Err(error.to_string()),
            }
        }
    };
    for name in [
        "two words",
        "-lead",
        "_x",
        "dot.ted",
        "größer",
        "a/b",
        "x [3fa9c1]",
    ] {
        assert_eq!(
            start(name).await.unwrap_err(),
            format!(
                "name '{name}' cannot name an agent; use letters, digits, underscores and hyphens, and start with a letter or a digit."
            )
        );
    }
    assert_eq!(
        start(&"n".repeat(65)).await.unwrap_err(),
        "name has 65 characters, and an agent's name has at most 64; give a shorter one."
    );
    for name in ["main", "Main"] {
        assert_eq!(
            start(name).await.unwrap_err(),
            format!(
                "name '{name}' is reserved: 'main' addresses the main conversation; choose another name."
            )
        );
    }
    // Nothing was started for a name that was refused.
    assert!(fixture.registry().list().is_empty());
    for name in [
        "worker",
        "9lives",
        "x_y-z",
        "A1b2c3d4e",
        "a1b2c3d4",
        "architect",
        "assistant",
        "a1b2c3d4e",
    ] {
        assert_eq!(start(name).await.unwrap().name.as_deref(), Some(name));
    }
    assert_eq!(
        start(&"n".repeat(64)).await.unwrap().name,
        Some("n".repeat(64))
    );
    // A name of spaces is no name, like none.
    assert_eq!(start("  ").await.unwrap().name, None);
    // The name is given as it was written, without the spaces around it.
    assert_eq!(start(" lead ").await.unwrap().name.as_deref(), Some("lead"));
}

/// An id is looked up before a name, so no agent is given a name that is
/// the id of an agent or of a task of the session. A word that only has an
/// id's shape names its agent and reaches it.
#[tokio::test]
async fn an_agent_is_not_given_the_id_of_another_as_its_name() {
    let fixture = fixture(vec![("quick", vec![Some(text("ok")); 4])]);
    let registry = fixture.registry();
    let start = |name: String| {
        let registry = registry.clone();
        async move {
            registry
                .start(
                    named(&name, "Work", "quick", false),
                    "call",
                    CancellationToken::new(),
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
    };
    start("architect".into()).await.unwrap();
    let architect = registry.find("architect").unwrap();
    assert_eq!(architect.name.as_deref(), Some("architect"));

    let agent_id = architect.id.clone();
    assert_eq!(
        start(agent_id.clone()).await.unwrap_err(),
        format!(
            "name '{agent_id}' is the id of an agent or a task of this session; choose another name."
        )
    );
    let task = fixture
        .session
        .background_tasks()
        .register(crate::tasks::TaskSpec::new(TaskKind::Shell, "sleep 60"))
        .unwrap();
    let task_id = task.id().to_string();
    assert_eq!(
        start(task_id.clone()).await.unwrap_err(),
        format!(
            "name '{task_id}' is the id of an agent or a task of this session; choose another name."
        )
    );
    // Nothing was started for a name that was refused.
    assert_eq!(registry.list().len(), 1);
    // The id still reaches its own agent.
    assert_eq!(registry.find(&agent_id).unwrap().id, agent_id);
}

/// A name several agents were given names the newest of them; the earlier
/// ones keep it in what clients see and are reached by their ids.
#[tokio::test]
async fn a_name_addresses_the_newest_agent_that_was_given_it() {
    let fixture = fixture_with(|_| Vec::new(), vec![("quick", vec![Some(text("ok")); 4])]).quiet();
    let registry = fixture.registry();
    for _ in 0..2 {
        registry
            .start(
                named("same", "Work", "quick", false),
                "call",
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let agents = registry.list();
    assert_eq!(agents[0].name, agents[1].name);
    assert_eq!(registry.find("same").unwrap().id, agents[1].id);
    assert_eq!(registry.find(&agents[0].id).unwrap().id, agents[0].id);
    let send = fixture.tool("SendMessage");
    let reached = |to: String| {
        let send = send.clone();
        async move {
            send.execute(
                "call",
                json!({"to": to, "message": "m"}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap()
            .details["to"]
                .clone()
        }
    };
    assert_eq!(reached("same".into()).await, json!(agents[1].id));
    assert_eq!(reached(agents[0].id.clone()).await, json!(agents[0].id));
    // The earlier agent's resumed run does not take the name back: the
    // task of the newest agent of the name has it.
    let task = |id: &str| fixture.session.background_tasks().find(id).unwrap();
    assert_eq!(task(&agents[1].id).name.as_deref(), Some("same"));
    assert_eq!(task(&agents[0].id).name, None);
    let session = fixture.session.clone();
    eventually("both runs end", || {
        session.tasks().iter().all(|task| !task.status.is_running())
    })
    .await;
}

#[tokio::test]
async fn a_new_conversation_forgets_the_agents_and_stops_the_running_ones() {
    let fixture = fixture(vec![("hold", vec![None])]);
    let registry = fixture.registry();
    registry
        .start(
            request("Held", "hold", true),
            "call",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let child = registry.session_of(&registry.list()[0].id).unwrap();
    let seen = fixture.seen.clone();
    eventually("the agent asks", || seen.count("hold") == 1).await;
    fixture
        .session
        .replace_manager(SessionManager::in_memory(fixture.directory.path()));
    assert!(registry.list().is_empty());
    eventually("the agent stopped", || !child.is_running()).await;
}

#[cfg(unix)]
#[tokio::test]
async fn the_notice_of_an_agents_own_background_command_belongs_to_its_run() {
    let fixture = fixture_with(
        core_tools,
        vec![
            (
                "main",
                vec![
                    Some(tool_call(
                        "call_1",
                        "Agent",
                        json!({"description": "Build", "prompt": "child task", "run_in_background": false}),
                    )),
                    Some(text("done")),
                ],
            ),
            (
                "child task",
                vec![
                    Some(tool_call(
                        "b1",
                        "Bash",
                        json!({"command": "sleep 0.2; echo built", "run_in_background": true}),
                    )),
                    Some(text("started the build")),
                    Some(text("the build finished")),
                ],
            ),
        ],
    );
    fixture
        .session
        .prompt(vec![AgentMessage::user("main")])
        .await;
    // The child's turn ended while its command ran; the command's notice
    // started the child's next turn, and that turn's answer is the report.
    let child = fixture.seen.of("child task");
    assert_eq!(child.len(), 3);
    let notice = user_text(child[2].context.messages.last().unwrap()).unwrap();
    assert!(notice.starts_with(&notice_header()));
    let main = fixture.seen.of("main");
    assert_eq!(
        texts(&last_tool_result(&main[1].context))[0],
        "the build finished"
    );
    // The command was the child's task, not the parent's.
    assert!(fixture.session.tasks().is_empty());
}

#[tokio::test]
async fn turning_subagents_off_stops_the_running_agents() {
    let fixture = fixture(vec![("hold", vec![None])]);
    let registry = fixture.registry();
    registry
        .start(
            request("Held", "hold", true),
            "call",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let child = registry.session_of(&registry.list()[0].id).unwrap();
    let seen = fixture.seen.clone();
    eventually("the agent asks", || seen.count("hold") == 1).await;
    let mut off = fixture.session.settings();
    off.subagents.enabled = false;
    fixture.session.update_settings(off);
    assert_eq!(registry.list()[0].status, TaskStatus::Stopped);
    eventually("the agent stopped", || !child.is_running()).await;
    assert!(!fixture.session.has_queued_entries());
}

/// A change of the mode or of a switch while a run goes on reaches the
/// run's next request: its tools, and the calls it can make.
#[tokio::test]
async fn a_mode_changed_during_a_run_reaches_its_next_request() {
    let fixture = fixture(vec![(
        "main",
        vec![
            Some(tool_call("g1", "Gate", json!({}))),
            Some(tool_call(
                "a1",
                "Agent",
                json!({"description": "Late", "prompt": "late task", "run_in_background": true}),
            )),
            Some(text("done")),
        ],
    )]);
    let session = fixture.session.clone();
    let run = tokio::spawn({
        let session = session.clone();
        async move { session.prompt(vec![AgentMessage::user("main")]).await }
    });
    let entered = fixture.entered.clone();
    eventually("the run is in its tool", || entered.load(Ordering::SeqCst)).await;
    let mut basic = session.settings();
    basic.mode = Mode::Basic;
    session.update_settings(basic);
    fixture.gate.notify_one();
    run.await.unwrap();
    let requests = fixture.seen.of("main");
    let tools: Vec<String> = requests[1]
        .context
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert!(!tools.iter().any(|name| name == "Agent"), "{tools:?}");
    // The model's Agent call finds no such tool, and no agent starts.
    let result = last_tool_result(&requests[2].context);
    assert!(result.is_error);
    assert!(fixture.registry().list().is_empty());
}

#[tokio::test]
async fn the_hosts_tool_list_chooses_among_the_tools_a_session_adds() {
    use crate::session_runner::ToolSelection;
    let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect::<Vec<_>>();
    let fixture = fixture_with(core_tools, Vec::new());
    let session = fixture.session.clone();
    // An allowlist keeps the host's own tools, which it built from the same
    // list, and lets through only the named ones of the rest.
    session.set_tool_selection(ToolSelection {
        allow: Some(names(&["Read", "Bash", "Agent", "TaskStop"])),
        exclude: Vec::new(),
    });
    assert_eq!(
        session.available_tool_names(),
        [
            "Read", "Write", "Edit", "Bash", "Gate", "Probe", "Agent", "TaskStop"
        ]
    );
    session.set_tool_selection(ToolSelection {
        allow: None,
        exclude: names(&["Monitor", "ListAgents", "EnterWorktree"]),
    });
    assert_eq!(
        session.available_tool_names(),
        [
            "Read",
            "Write",
            "Edit",
            "Bash",
            "Gate",
            "Probe",
            "Agent",
            "SendMessage",
            "TaskStop",
            "Workflow",
            "Skill",
            "ScheduleWakeup",
            "ExitWorktree"
        ]
    );
    // The agents the session starts follow the same list.
    let child = child_of(&session, &type_named(&session, "general-purpose"), 1);
    assert_eq!(
        child.available_tool_names(),
        [
            "Read",
            "Write",
            "Edit",
            "Bash",
            "Gate",
            "Probe",
            "Agent",
            "SendMessage",
            "TaskStop",
            "Skill"
        ]
    );
    session.set_tool_selection(ToolSelection::default());
    assert!(
        session
            .available_tool_names()
            .iter()
            .any(|name| name == "Monitor")
    );
}

/// The notices queued so far in a quiet session, and the next one.
async fn next_parent_notice(
    session: &AgentSession,
    collected: &Mutex<Vec<AgentMessage>>,
) -> String {
    let before = collected
        .lock()
        .unwrap()
        .iter()
        .filter(|message| notice_text(message).is_some())
        .count();
    for _ in 0..2_000 {
        let notices: Vec<String> = queued(session, collected)
            .iter()
            .filter_map(notice_text)
            .collect();
        if notices.len() > before {
            return notices[before].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("no notice came");
}

fn notices_in(collected: &Mutex<Vec<AgentMessage>>) -> usize {
    collected
        .lock()
        .unwrap()
        .iter()
        .filter(|message| notice_text(message).is_some())
        .count()
}

#[cfg(unix)]
#[tokio::test]
async fn a_background_agent_is_done_only_when_its_own_background_command_is_answered() {
    let fixture = fixture_with(
        core_tools,
        vec![(
            "child task",
            vec![
                Some(tool_call(
                    "b1",
                    "Bash",
                    json!({"command": "sleep 0.4; echo built", "run_in_background": true}),
                )),
                Some(text("started the build")),
                Some(text("the build finished")),
            ],
        )],
    )
    .quiet();
    let registry = fixture.registry();
    registry
        .start(
            request("Build", "child task", true),
            "call_1",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let seen = fixture.seen.clone();
    eventually("the agent's first turn ends", || {
        seen.count("child task") == 2
    })
    .await;
    // Its turn ended while its command runs: the agent still runs, and the
    // parent has heard nothing yet.
    let collected = Mutex::new(Vec::new());
    assert_eq!(registry.list()[0].status, TaskStatus::Running);
    queued(&fixture.session, &collected);
    assert_eq!(notices_in(&collected), 0);

    let notice = next_parent_notice(&fixture.session, &collected).await;
    assert!(
        notice.contains("<result>the build finished</result>"),
        "{notice}"
    );
    // The command's notice reached the agent, not the parent.
    let child = fixture.seen.of("child task");
    assert_eq!(child.len(), 3);
    let last = user_text(child[2].context.messages.last().unwrap()).unwrap();
    assert!(last.starts_with(&notice_header()), "{last}");
    assert!(last.contains("(exit code 0)"), "{last}");
    assert_eq!(registry.list()[0].status, TaskStatus::Completed);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    queued(&fixture.session, &collected);
    assert_eq!(notices_in(&collected), 1, "one notice for the agent");
}

#[cfg(unix)]
#[tokio::test]
async fn a_background_agent_is_done_only_when_its_monitor_ended_and_its_events_are_answered() {
    let fixture = fixture_with(
        core_tools,
        vec![(
            "child task",
            vec![
                Some(tool_call(
                    "m1",
                    "Monitor",
                    json!({"description": "watch the build", "timeout_ms": 10000, "command": "echo ready; sleep 0.6"}),
                )),
                Some(text("watching")),
                Some(text("saw ready")),
                Some(text("all done")),
            ],
        )],
    )
    .quiet();
    let registry = fixture.registry();
    registry
        .start(
            request("Watch", "child task", true),
            "call_1",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let seen = fixture.seen.clone();
    eventually("the monitor's event is answered", || {
        seen.count("child task") == 3
    })
    .await;
    let collected = Mutex::new(Vec::new());
    queued(&fixture.session, &collected);
    assert_eq!(notices_in(&collected), 0, "the monitor still runs");
    assert_eq!(registry.list()[0].status, TaskStatus::Running);

    let notice = next_parent_notice(&fixture.session, &collected).await;
    assert!(notice.contains("<result>all done</result>"), "{notice}");
    let child = fixture.seen.of("child task");
    assert_eq!(child.len(), 4);
    let event = child[2].context.messages.last().unwrap();
    assert!(
        user_text(event).unwrap().contains("<event>ready</event>"),
        "{:?}",
        user_text(event)
    );
    let ended = user_text(child[3].context.messages.last().unwrap()).unwrap();
    assert!(ended.starts_with(&notice_header()), "{ended}");
    assert!(ended.contains("watch the build (exit code 0)"), "{ended}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_message_to_an_agent_that_waits_for_its_command_is_answered_in_the_same_run() {
    let fixture = fixture_with(
        core_tools,
        vec![(
            "child task",
            vec![
                Some(tool_call(
                    "b1",
                    "Bash",
                    json!({"command": "sleep 0.5; echo built", "run_in_background": true}),
                )),
                Some(text("started the build")),
                Some(text("halfway")),
                Some(text("the build finished")),
            ],
        )],
    )
    .quiet();
    let registry = fixture.registry();
    registry
        .start(
            request("Build", "child task", true),
            "call_1",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let seen = fixture.seen.clone();
    eventually("the agent's first turn ends", || {
        seen.count("child task") == 2
    })
    .await;
    let id = registry.list()[0].id.clone();
    let sent = fixture
        .tool("SendMessage")
        .execute(
            "call_2",
            json!({"to": id, "message": "how far are you?"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        sent.output_text(),
        format!("Agent {id} runs; the message reaches it at its next step.")
    );
    let collected = Mutex::new(Vec::new());
    let notice = next_parent_notice(&fixture.session, &collected).await;
    assert!(
        notice.contains("<result>the build finished</result>"),
        "{notice}"
    );
    let child = fixture.seen.of("child task");
    assert_eq!(child.len(), 4);
    assert!(
        user_text(child[2].context.messages.last().unwrap())
            .unwrap()
            .contains("<message>how far are you?</message>")
    );
}

#[tokio::test]
async fn a_message_that_reaches_an_agent_after_its_last_turn_belongs_to_its_run() {
    let fixture = fixture(vec![(
        "child task",
        vec![
            Some(tool_call("g1", "Gate", json!({}))),
            Some(text("first answer")),
            Some(text("the answer to the late message")),
        ],
    )])
    .quiet();
    let registry = fixture.registry();
    registry
        .start(
            request("Late", "child task", true),
            "call_1",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let id = registry.list()[0].id.clone();
    // The message comes after the agent's last turn, while its run's end is
    // being decided.
    let weak = Arc::downgrade(&registry);
    let to = id.clone();
    *registry.before_close.lock().unwrap() = Some(Box::new(move || {
        let registry = weak.upgrade().unwrap();
        assert!(matches!(
            registry.send("main", &to, "one more thing", "call_2"),
            Ok(crate::agents::registry::Delivery::Queued(_))
        ));
    }));
    fixture.gate.notify_one();
    let collected = Mutex::new(Vec::new());
    let notice = next_parent_notice(&fixture.session, &collected).await;
    assert!(
        notice.contains("<result>the answer to the late message</result>"),
        "{notice}"
    );
    assert_eq!(fixture.seen.count("child task"), 3);
    assert_eq!(registry.list()[0].status, TaskStatus::Completed);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    queued(&fixture.session, &collected);
    assert_eq!(notices_in(&collected), 1);
}

/// What `Bash` or `Monitor` answers to `command` in a session that runs
/// only commands that read, for the shell the tests' tools run.
#[cfg(unix)]
fn refused(tool: &str, command: &str) -> String {
    use super_agent::tools::command_check::{not_read_only, refusal_text};
    let shell = super_agent::tools::shell::resolve(None);
    let found = not_read_only(command, &shell).expect("the command is not read-only");
    refusal_text(tool, &found)
}

/// Run the tool `name` of `session` with `args`, as a call of its model.
#[cfg(unix)]
async fn run_tool(session: &AgentSession, name: &str, args: Value) -> anyhow::Result<ToolResult> {
    let tool = session
        .offered_tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("the session offers {name}"));
    let args = tool.prepare_arguments(args);
    tool.execute("call", args, CancellationToken::new(), None)
        .await
}

/// The command of an Explore agent that is not read-only is refused before
/// it runs, in `Bash` and in `Monitor`, and the agent goes on with the
/// refusal as the call's result.
#[cfg(unix)]
#[tokio::test]
async fn an_explore_agent_gets_a_command_that_is_not_read_only_refused() {
    let watch = "while true; do date >> made.txt; sleep 1; done";
    let fixture = fixture_with(
        core_tools,
        vec![
            (
                "main",
                vec![
                    Some(tool_call(
                        "call_1",
                        "Agent",
                        json!({"description": "Look", "prompt": "look around", "subagent_type": "Explore", "run_in_background": false}),
                    )),
                    Some(text("done")),
                ],
            ),
            (
                "look around",
                vec![
                    Some(tool_call(
                        "b1",
                        "Bash",
                        json!({"command": "ls && touch made.txt"}),
                    )),
                    Some(tool_call("b2", "Bash", json!({"command": "ls -a"}))),
                    Some(tool_call(
                        "m1",
                        "Monitor",
                        json!({"description": "Watch", "timeout_ms": 1000, "command": watch}),
                    )),
                    Some(text("the report")),
                ],
            ),
        ],
    );
    let folder = fixture.directory.path().to_path_buf();
    std::fs::write(folder.join("a.txt"), "one\n").unwrap();
    fixture
        .session
        .prompt(vec![AgentMessage::user("main")])
        .await;

    let child = fixture.seen.of("look around");
    assert_eq!(child.len(), 4);
    // The agent is told it is read-only, as before.
    assert!(
        child[0]
            .context
            .system_prompt
            .as_deref()
            .unwrap_or_default()
            .starts_with(&prompt_todo("AgentType.Explore.instructions"))
    );
    // The command that writes was refused with the refusal's text.
    let writing = last_tool_result(&child[1].context);
    assert!(writing.is_error);
    assert_eq!(texts(&writing), [refused("Bash", "ls && touch made.txt")]);
    // The command that reads ran.
    let reading = last_tool_result(&child[2].context);
    assert!(!reading.is_error, "{:?}", texts(&reading));
    assert!(texts(&reading)[0].contains("a.txt"));
    // The monitor's command was refused too, and no task started.
    let watching = last_tool_result(&child[3].context);
    assert!(watching.is_error);
    assert_eq!(texts(&watching), [refused("Monitor", watch)]);
    let agent = fixture.registry().list().pop().unwrap();
    let explore = fixture.registry().session_of(&agent.id).unwrap();
    assert!(explore.background_tasks().list().is_empty());
    // Nothing of the two commands ran.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!folder.join("made.txt").exists());
    // The agent's report reached its parent.
    let main = fixture.seen.of("main");
    assert_eq!(texts(&last_tool_result(&main[1].context))[0], "the report");
}

/// Only the built-in `Explore` and `Plan` are held to commands that read:
/// not the main session, not another type, and not a type of a definition
/// file, also one that takes the name of `Explore`.
#[cfg(unix)]
#[tokio::test]
async fn only_the_built_in_explore_and_plan_run_only_commands_that_read() {
    let fixture = fixture_with(core_tools, Vec::new()).quiet();
    let session = fixture.session.clone();
    let folder = fixture.directory.path().to_path_buf();
    let quiet = |child: Arc<AgentSession>| {
        child.set_turn_starter(Some(Arc::new(|_turn| {})));
        child
    };
    let watch = |file: &str| {
        json!({
            "description": "Watch",
            "timeout_ms": 1000,
            "command": format!("echo seen >> {file}"),
        })
    };

    assert!(!session.tool_session().read_only_commands);
    for name in ["Explore", "Plan"] {
        let agent_type = type_named(&session, name);
        assert!(agent_type.runs_read_only_commands(), "{name}");
        let child = quiet(child_of(&session, &agent_type, 1));
        assert!(child.tool_session().read_only_commands, "{name}");

        let made = format!("made-by-{name}.txt");
        let touch = format!("touch {made}");
        let error = run_tool(&child, "Bash", json!({"command": touch}))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), refused("Bash", &touch), "{name}");
        // In the background too.
        let error = run_tool(
            &child,
            "Bash",
            json!({"command": touch, "run_in_background": true}),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), refused("Bash", &touch), "{name}");
        let error = run_tool(&child, "Monitor", watch(&made)).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            refused("Monitor", &format!("echo seen >> {made}")),
            "{name}"
        );
        assert!(child.background_tasks().list().is_empty(), "{name}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!folder.join(&made).exists(), "{name}");

        // What only reads runs: a command, a `cd`, and a monitor's command.
        let listed = run_tool(&child, "Bash", json!({"command": "cd . && ls -a"}))
            .await
            .unwrap();
        assert!(!listed.is_error, "{name}");
        let monitor = json!({"description": "Watch", "timeout_ms": 1000, "command": "echo seen"});
        let watched = run_tool(&child, "Monitor", monitor).await.unwrap();
        assert!(!watched.is_error, "{name}");
        assert_eq!(child.background_tasks().list().len(), 1, "{name}");
        // A monitor of a socket runs no command and is not asked: it
        // fails at the address, not with the refusal.
        let socket = json!({"description": "Watch", "timeout_ms": 1000, "ws": {"url": "ws://127.0.0.1:1/x"}});
        let error = run_tool(&child, "Monitor", socket).await.unwrap_err();
        assert!(
            error.to_string().contains("ws://127.0.0.1:1/x"),
            "{name}: {error}"
        );
        child.stop_background_tasks();
    }

    // A child of a session that is held to reading is held to it too,
    // whatever its type.
    let explore = quiet(child_of(&session, &type_named(&session, "Explore"), 1));
    let inner = quiet(child_of(
        &explore,
        &type_named(&session, "general-purpose"),
        2,
    ));
    assert!(inner.tool_session().read_only_commands);
    let error = run_tool(&inner, "Bash", json!({"command": "touch made-inside.txt"}))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), refused("Bash", "touch made-inside.txt"));
    assert!(!folder.join("made-inside.txt").exists());

    // The other built-in types run every command.
    for name in ["general-purpose", "fork"] {
        let agent_type = type_named(&session, name);
        assert!(!agent_type.runs_read_only_commands(), "{name}");
        let child = quiet(child_of(&session, &agent_type, 1));
        assert!(!child.tool_session().read_only_commands, "{name}");
        let made = format!("made-by-{name}.txt");
        run_tool(&child, "Bash", json!({"command": format!("touch {made}")}))
            .await
            .unwrap();
        assert!(folder.join(&made).exists(), "{name}");
    }

    // A type of a definition file is not checked, whatever its name is.
    for name in ["Explore", "Plan", "reviewer"] {
        let path = folder.join(format!("{name}.md"));
        let own = parse_definition(
            &path,
            &format!("---\nname: {name}\ntools: Read, Bash, Monitor\n---\nLook."),
            AgentTypeSource::User(path.clone()),
        )
        .unwrap();
        assert!(!own.runs_read_only_commands(), "{name}");
        let child = quiet(child_of(&session, &own, 1));
        assert!(!child.tool_session().read_only_commands, "{name}");
        let made = format!("made-by-own-{name}.txt");
        run_tool(&child, "Bash", json!({"command": format!("touch {made}")}))
            .await
            .unwrap();
        assert!(folder.join(&made).exists(), "{name}");
        let watched = run_tool(&child, "Monitor", watch(&made)).await.unwrap();
        assert!(!watched.is_error, "{name}");
        child.stop_background_tasks();
    }
}

/// One answer with a call for each of `calls`: its id, tool and arguments.
#[cfg(unix)]
fn tool_calls(calls: Vec<(&str, &str, Value)>) -> AssistantMessage {
    let mut message = AssistantMessage::empty("openai-responses", "scripted", "scripted");
    for (id, name, arguments) in calls {
        message
            .content
            .push(super_ai::ContentBlock::ToolCall(super_ai::ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
                thought_signature: None,
            }));
    }
    message.stop_reason = StopReason::ToolUse;
    message
}

/// Two `Bash` calls of one answer that only read run at the same time as
/// each other and as the call after them: each waits for a file that the
/// test makes once that last call has started. A `Bash` call that ran
/// alone would keep the last call from starting.
#[cfg(unix)]
#[tokio::test]
async fn bash_calls_of_one_answer_that_only_read_run_together() {
    let wait = |word: &str| {
        json!({
            "command": format!("until test -e marker; do sleep 0.05; done; echo {word}"),
            "timeout": 20_000,
        })
    };
    let fixture = fixture_with(
        core_tools,
        vec![(
            "main",
            vec![
                Some(tool_calls(vec![
                    ("b0", "Bash", wait("first")),
                    ("b1", "Bash", wait("second")),
                    ("g", "Gate", json!({})),
                ])),
                Some(text("done")),
            ],
        )],
    );
    let session = fixture.session.clone();
    let turn = tokio::spawn(async move { session.prompt(vec![AgentMessage::user("main")]).await });
    let entered = fixture.entered.clone();
    eventually("the call after the two commands starts", || {
        entered.load(Ordering::SeqCst)
    })
    .await;
    std::fs::write(fixture.directory.path().join("marker"), "").unwrap();
    fixture.gate.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(15), turn)
        .await
        .expect("the turn ends")
        .unwrap();

    // The results come back in the order of the calls.
    let results: Vec<(String, bool, String)> = fixture.seen.of("main")[1]
        .context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((
                result.tool_call_id.clone(),
                result.is_error,
                texts(result).concat(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [
            ("b0".to_string(), false, "first".to_string()),
            ("b1".to_string(), false, "second".to_string()),
            ("g".to_string(), false, "Gate done".to_string()),
        ]
    );
}
