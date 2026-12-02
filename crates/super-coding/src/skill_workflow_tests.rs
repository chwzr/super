//! `Skill` and `Workflow`, driven through sessions with a scripted provider
//! that answers each conversation from its own lane (see
//! `agent_tools_tests`): the main session's lane is `main`, an agent's or a
//! workflow agent's is the first text it was given.
//!
//! Where a workflow ends while the main session works, the main session's
//! model waits at a `Gate` until the workflow's notice is queued, so that the
//! notice reaches the turn at its next step and the requests come in a fixed
//! order.

use crate::agent_tools_tests::{
    Seen, core_tools, lanes, last_tool_result, notice_header, notice_text, queued, settings,
    system_texts, texts, thinking_model, user_text,
};
use crate::background_tests::{eventually, model, model_without_system_messages, text, tool_call};
use crate::session::manager::{SessionManager, workflows_dir};
use crate::settings::{Mode, ProjectTrustDefault, Settings};
use crate::skills::{Skill, skill_text};
use crate::tasks::{TaskKind, TaskStatus};
use crate::tools::task_stop::TaskStopTool;
use crate::workflows::{AgentStatus as WorkflowAgentStatus, RunRecord, RunStatus};
use crate::{AgentSession, PromptMode};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use super_agent::placeholder::prompt_todo;
use super_agent::{AgentMessage, AgentTool, DynTool, ToolResult, ToolUpdateSink};
use super_ai::{AssistantMessage, Registry, ThinkingLevel};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Waits until the test opens it, and says it was entered.
struct Gate {
    open: Arc<Notify>,
    entered: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl AgentTool for Gate {
    fn name(&self) -> &str {
        "Gate"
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
        cancel: CancellationToken,
        _on_update: Option<ToolUpdateSink>,
    ) -> anyhow::Result<ToolResult> {
        self.entered.store(true, Ordering::SeqCst);
        tokio::select! {
            () = self.open.notified() => Ok(ToolResult::text("gate opened")),
            () = cancel.cancelled() => anyhow::bail!("gate cancelled"),
        }
    }
}

struct Fixture {
    session: Arc<AgentSession>,
    seen: Arc<Seen>,
    open: Arc<Notify>,
    entered: Arc<AtomicBool>,
    directory: tempfile::TempDir,
}

impl Fixture {
    fn folder(&self) -> &Path {
        self.directory.path()
    }

    /// Queued entries start no turn: the test reads them.
    fn quiet(self) -> Self {
        self.session.set_turn_starter(Some(Arc::new(|_turn| {})));
        self
    }

    /// Answer from these lanes from now on.
    fn answer(&mut self, script: Vec<(&str, Vec<Option<AssistantMessage>>)>) {
        let (stream, seen) = lanes(script);
        self.session.set_stream_fn(Some(stream));
        self.seen = seen;
    }

    /// Write a skill file under the folder and hand it to the session.
    fn with_skill(self, name: &str, text: &str) -> Self {
        let file = self.skill_file(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        let mut resources = self.session.agent_resources();
        resources.skills.push(Skill {
            name: name.into(),
            description: format!("Use {name}"),
            file_path: file,
            disable_model_invocation: text.contains("disable-model-invocation: true"),
        });
        self.session.set_agent_resources(resources);
        self
    }

    fn skill_file(&self, name: &str) -> PathBuf {
        self.folder().join("skills").join(name).join("SKILL.md")
    }

    fn latest_run(&self) -> Arc<RunRecord> {
        self.session
            .workflows()
            .and_then(|runtime| runtime.latest())
            .expect("a workflow ran")
    }

    fn session_file(&self) -> PathBuf {
        self.session
            .manager
            .lock()
            .unwrap()
            .session_file()
            .unwrap()
            .to_path_buf()
    }

    /// Run a main turn whose model starts a workflow and then waits at the
    /// gate until the workflow's notice is queued; returns the notice the
    /// turn's last request carried.
    async fn workflow_turn(&self, prompt: &str) -> String {
        self.entered.store(false, Ordering::SeqCst);
        let session = self.session.clone();
        let prompt = prompt.to_string();
        let turn = tokio::spawn(async move {
            session.prompt(vec![AgentMessage::user(prompt)]).await;
        });
        eventually("the main session waits at the gate", || {
            self.entered.load(Ordering::SeqCst)
        })
        .await;
        eventually("the workflow's notice is queued", || {
            self.session.has_queued_entries()
        })
        .await;
        self.open.notify_one();
        turn.await.unwrap();
        last_notice(&self.seen)
    }
}

fn session_on(
    manager: SessionManager,
    directory: &Path,
    settings: Settings,
    open: &Arc<Notify>,
    entered: &Arc<AtomicBool>,
) -> Arc<AgentSession> {
    let mut tools: Vec<DynTool> = core_tools(directory);
    tools.push(Arc::new(Gate {
        open: open.clone(),
        entered: entered.clone(),
    }));
    AgentSession::new(
        manager,
        tools,
        Registry::from_builtin(),
        settings,
        "main prompt".into(),
        model(),
        ThinkingLevel::Off,
        None,
        Arc::new(|_| {}),
    )
}

fn fixture_with(settings: Settings, script: Vec<(&str, Vec<Option<AssistantMessage>>)>) -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let open = Arc::new(Notify::new());
    let entered = Arc::new(AtomicBool::new(false));
    let manager =
        SessionManager::create(directory.path(), Some(directory.path().join("sessions"))).unwrap();
    let session = session_on(manager, directory.path(), settings, &open, &entered);
    let (stream, seen) = lanes(script);
    session.set_stream_fn(Some(stream));
    Fixture {
        session,
        seen,
        open,
        entered,
        directory,
    }
}

fn fixture(script: Vec<(&str, Vec<Option<AssistantMessage>>)>) -> Fixture {
    fixture_with(settings(), script)
}

fn tool_names(seen: &Seen, request: usize) -> Vec<String> {
    seen.of("main")[request]
        .context
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

fn system_prompt(seen: &Seen, request: usize) -> String {
    seen.of("main")[request]
        .context
        .system_prompt
        .clone()
        .unwrap_or_default()
}

/// The latest notice the main session's model saw.
fn last_notice(seen: &Seen) -> String {
    seen.of("main")
        .last()
        .expect("a request")
        .context
        .messages
        .iter()
        .rev()
        .filter_map(user_text)
        .find(|text| text.starts_with(&notice_header()))
        .expect("a notice")
}

fn result_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            super_ai::ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn statuses(run: &RunRecord) -> Vec<WorkflowAgentStatus> {
    run.snapshot().phases[0]
        .agents
        .iter()
        .map(|agent| agent.status)
        .collect()
}

/// A Workflow call, then the gate, then an answer: one main turn of
/// [`Fixture::workflow_turn`].
fn workflow_calls(id: &str, args: Value) -> Vec<Option<AssistantMessage>> {
    vec![
        Some(tool_call(id, "Workflow", args)),
        Some(tool_call(&format!("{id}_gate"), "Gate", json!({}))),
        Some(text("noted")),
    ]
}

const REVIEW: &str =
    "---\nname: review\ndescription: Review a change\n---\nReview $ARGUMENTS carefully.\n";

// ----- Skill ---------------------------------------------------------------

#[tokio::test]
async fn the_model_loads_a_skill_and_its_text_comes_back_into_the_turn() {
    let fixture = fixture(vec![(
        "main",
        vec![
            Some(tool_call(
                "s1",
                "Skill",
                json!({"skill": "review", "args": "src/a.rs"}),
            )),
            Some(tool_call("s2", "Skill", json!({"skill": "/review"}))),
            Some(tool_call("s3", "Skill", json!({"skill": "mine"}))),
            Some(tool_call("s4", "Skill", json!({"skill": "missing"}))),
            Some(text("reviewed")),
        ],
    )])
    .with_skill("review", REVIEW)
    .with_skill(
        "mine",
        "---\nname: mine\ndisable-model-invocation: true\n---\nOnly for me.",
    );
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;

    let main = fixture.seen.of("main");
    assert_eq!(main.len(), 5);
    let loaded = last_tool_result(&main[1].context);
    assert!(!loaded.is_error, "{:?}", texts(&loaded));
    assert_eq!(
        texts(&loaded),
        [skill_text(
            "Skill.loaded",
            "review",
            Some(&fixture.skill_file("review")),
            "Review $ARGUMENTS carefully.\n",
            Some("src/a.rs"),
        )]
    );
    assert!(texts(&loaded)[0].contains("<content>\nReview src/a.rs carefully.\n</content>"));
    // `/review`, as the user types it, is the same skill.
    let again = last_tool_result(&main[2].context);
    assert!(!again.is_error);
    assert!(texts(&again)[0].contains("<name>review</name>"));
    // A skill only the user may start is refused, and an unknown one names
    // the skills there are; the built-in guide comes first.
    let mine = last_tool_result(&main[3].context);
    assert!(mine.is_error);
    assert_eq!(
        texts(&mine),
        ["The skill mine is one the user starts with /mine; it cannot be loaded with Skill."]
    );
    let missing = last_tool_result(&main[4].context);
    assert!(missing.is_error);
    assert_eq!(
        texts(&missing),
        ["No skill is named 'missing'; the skills are workflow-authoring, review."]
    );
    // Nothing ran in an agent.
    assert!(session.agent_registry().unwrap().list().is_empty());
}

const MINE: &str =
    "---\nname: mine\ndisable-model-invocation: true\n---\nOnly for me: $ARGUMENTS\n";

/// The text blocks of the user message `message` of a request.
fn user_blocks(message: &super_ai::Message) -> Vec<String> {
    match message {
        super_ai::Message::User(user) => match &user.content {
            super_ai::UserContent::Text(text) => vec![text.clone()],
            super_ai::UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    super_ai::ContentBlock::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect(),
        },
        other => panic!("expected a user message, got {other:?}"),
    }
}

fn command(name: &str, args: &str) -> String {
    format!(
        "<command-message>{name}</command-message>\n<command-name>/{name}</command-name>\n<command-args>{args}</command-args>"
    )
}

/// The stored user messages of the session: what was typed, and whether
/// the content is something else.
fn stored_user_messages(session: &AgentSession) -> Vec<(String, bool)> {
    session
        .manager
        .lock()
        .unwrap()
        .build_session_context()
        .messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::User(user) => {
                Some((crate::user_text::shown_text(user), user.typed.is_some()))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_typed_skill_command_reaches_the_model_as_the_skill_and_clients_as_typed() {
    let mut fixture = fixture(Vec::new())
        .with_skill("review", REVIEW)
        .with_skill("mine", MINE);
    let review = [
        command("review", "src/a.rs"),
        skill_text(
            "Skill.loaded",
            "review",
            Some(&fixture.skill_file("review")),
            "Review $ARGUMENTS carefully.\n",
            Some("src/a.rs"),
        ),
    ];
    // The lane of a conversation is its first user text: here the two
    // blocks the typed command became.
    let lane = review.join("\n");
    fixture.answer(vec![(
        lane.as_str(),
        vec![
            Some(text("reviewed")),
            Some(text("mine too")),
            Some(text("both")),
        ],
    )]);
    let session = fixture.session.clone();

    // In any host: the session expands what the user's message starts with.
    session
        .prompt(vec![AgentMessage::user("/review src/a.rs")])
        .await;
    let requests = fixture.seen.of(&lane);
    assert_eq!(requests.len(), 1);
    assert_eq!(user_blocks(&requests[0].context.messages[0]), review);
    // The model did not have to load it: no tool call, one request.
    assert_eq!(
        stored_user_messages(&session),
        [("/review src/a.rs".to_string(), true)]
    );

    // A skill only the user may start is started by the user typing it.
    session.prompt(vec![AgentMessage::user("/mine now")]).await;
    let requests = fixture.seen.of(&lane);
    let typed = requests[1]
        .context
        .messages
        .iter()
        .rev()
        .find(|message| matches!(message, super_ai::Message::User(_)))
        .unwrap();
    assert_eq!(
        user_blocks(typed),
        [
            command("mine", "now"),
            skill_text(
                "Skill.loaded",
                "mine",
                Some(&fixture.skill_file("mine")),
                "Only for me: $ARGUMENTS\n",
                Some("now"),
            ),
        ]
    );

    // What the terminal keeps beside its own expansions is what was typed:
    // the names come from there, the rest from what the model reads.
    let stored = crate::user_text::stored_user_text(
        "$review /skill:mine [paste #1 +2 lines]",
        "$review /skill:mine one\ntwo",
    );
    session.prompt(vec![AgentMessage::user(stored)]).await;
    let requests = fixture.seen.of(&lane);
    let typed = requests[2]
        .context
        .messages
        .iter()
        .rev()
        .find(|message| matches!(message, super_ai::Message::User(_)))
        .unwrap();
    let blocks = user_blocks(typed);
    assert_eq!(blocks.len(), 4);
    assert_eq!(blocks[0], command("review", "one\ntwo"));
    assert_eq!(blocks[2], command("mine", "one\ntwo"));
    assert_eq!(
        stored_user_messages(&session),
        [
            ("/review src/a.rs".to_string(), true),
            ("/mine now".to_string(), true),
            ("$review /skill:mine [paste #1 +2 lines]".to_string(), true),
        ]
    );
    // The stored session keeps what was typed beside the blocks.
    let reopened = SessionManager::open(&fixture.session_file()).unwrap();
    let first = reopened
        .build_session_context()
        .messages
        .into_iter()
        .find_map(|message| match message {
            AgentMessage::User(user) => Some(user),
            _ => None,
        })
        .unwrap();
    assert_eq!(first.typed.as_deref(), Some("/review src/a.rs"));

    // Going back to the message to write it anew gives the editor what was
    // typed, not the skill.
    let first_id = session
        .manager
        .lock()
        .unwrap()
        .entries()
        .iter()
        .find_map(|entry| match entry {
            crate::SessionEntry::Message {
                message: AgentMessage::User(_),
                ..
            } => Some(entry.id().to_string()),
            _ => None,
        })
        .unwrap();
    let moved = session
        .navigate_tree(&first_id, false, None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(moved.editor_text.as_deref(), Some("/review src/a.rs"));
}

#[tokio::test]
async fn a_message_that_names_no_skill_or_one_that_cannot_be_read_stays_as_typed() {
    let fixture = fixture(vec![
        ("/unknown thing", vec![Some(text("one")), Some(text("two"))]),
        ("/review src/a.rs", vec![Some(text("three"))]),
    ])
    .with_skill("review", REVIEW);
    let session = fixture.session.clone();
    session
        .prompt(vec![AgentMessage::user("/unknown thing")])
        .await;
    session
        .prompt(vec![AgentMessage::user(
            "a path like src/review is no command",
        )])
        .await;
    assert_eq!(
        stored_user_messages(&session),
        [
            ("/unknown thing".to_string(), false),
            ("a path like src/review is no command".to_string(), false),
        ]
    );

    // The skill's file is gone: the model sees the command as typed.
    let gone = fixture_with(
        settings(),
        vec![("/review src/a.rs", vec![Some(text("three"))])],
    )
    .with_skill("review", REVIEW);
    std::fs::remove_file(gone.skill_file("review")).unwrap();
    gone.session
        .prompt(vec![AgentMessage::user("/review src/a.rs")])
        .await;
    assert_eq!(gone.seen.count("/review src/a.rs"), 1);
    assert_eq!(
        stored_user_messages(&gone.session),
        [("/review src/a.rs".to_string(), false)]
    );
}

#[tokio::test]
async fn a_queued_skill_command_is_expanded_when_it_is_delivered_and_handed_back_as_typed() {
    let fixture = fixture(vec![(
        "main",
        vec![
            Some(tool_call("g1", "Gate", json!({}))),
            Some(text("after the gate")),
        ],
    )])
    .with_skill("review", REVIEW);
    let session = fixture.session.clone();
    let turn = tokio::spawn({
        let session = session.clone();
        async move { session.prompt(vec![AgentMessage::user("main")]).await }
    });
    eventually("the turn waits at the gate", || {
        fixture.entered.load(Ordering::SeqCst)
    })
    .await;
    // Queued while the turn works: it waits as typed, so taking it back
    // gives the editor what the user typed.
    session.queue_steering(AgentMessage::user("/review src/b.rs"));
    let reclaimed = session.reclaim_queued();
    assert!(matches!(reclaimed.as_slice(), [AgentMessage::User(user)]
            if user.typed.is_none() && user.content.as_text() == "/review src/b.rs"));
    session.queue_steering(AgentMessage::user("/review src/b.rs"));
    fixture.open.notify_one();
    turn.await.unwrap();

    let last = fixture.seen.of("main").pop().unwrap();
    let typed = last
        .context
        .messages
        .iter()
        .rev()
        .find(|message| matches!(message, super_ai::Message::User(_)))
        .unwrap();
    assert_eq!(user_blocks(typed)[0], command("review", "src/b.rs"));
    assert_eq!(
        stored_user_messages(&session),
        [
            ("main".to_string(), false),
            ("/review src/b.rs".to_string(), true),
        ]
    );
}

#[tokio::test]
async fn the_basic_mode_expands_a_typed_command_into_its_own_blocks() {
    let mut basic = settings();
    basic.mode = Mode::Basic;
    let expanded =
        "The user explicitly invoked the following skills. Follow each skill for this turn.";
    let fixture = fixture_with(basic, Vec::new()).with_skill("review", REVIEW);
    fixture
        .session
        .prompt(vec![AgentMessage::user("/review src/a.rs")])
        .await;
    let stored = fixture
        .session
        .manager
        .lock()
        .unwrap()
        .build_session_context()
        .messages;
    let AgentMessage::User(user) = &stored[0] else {
        panic!("expected a user message, got {stored:?}");
    };
    assert_eq!(user.typed.as_deref(), Some("/review src/a.rs"));
    let text = user.content.as_text();
    assert!(text.starts_with(expanded), "{text}");
    assert!(text.contains("<invoked_skill name=\"review\""));
    assert!(text.ends_with("<user_request>\nsrc/a.rs\n</user_request>"));
    assert!(!text.contains("<command-name>"));
}

#[tokio::test]
async fn an_agents_task_that_starts_like_a_command_is_not_expanded() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "a1",
                    "Agent",
                    json!({"description": "Try", "prompt": "/mine go", "run_in_background": false}),
                )),
                Some(text("done")),
            ],
        ),
        (
            "/mine go",
            vec![
                Some(tool_call("s1", "Skill", json!({"skill": "mine"}))),
                Some(text("refused")),
            ],
        ),
    ])
    .with_skill("mine", MINE);
    fixture
        .session
        .prompt(vec![AgentMessage::user("main")])
        .await;
    // The agent got its task as the parent wrote it, and the tool refuses
    // it the skill: the user typed nothing there.
    let child = fixture.seen.of("/mine go");
    assert_eq!(child.len(), 2);
    assert_eq!(
        user_text(&child[0].context.messages[0]).as_deref(),
        Some("/mine go")
    );
    let refused = last_tool_result(&child[1].context);
    assert!(refused.is_error);
    assert_eq!(
        texts(&refused),
        ["The skill mine is one the user starts with /mine; it cannot be loaded with Skill."]
    );
}

#[tokio::test]
async fn skill_loads_a_skill_only_the_user_starts_when_the_users_message_holds_its_command() {
    let fixture = fixture(vec![(
        "please run /mine on the logs",
        vec![
            Some(tool_call(
                "s1",
                "Skill",
                json!({"skill": "mine", "args": "the logs"}),
            )),
            Some(text("ran it")),
            // The next turn's message does not hold the command.
            Some(tool_call("s2", "Skill", json!({"skill": "mine"}))),
            Some(text("refused")),
        ],
    )])
    .with_skill("mine", MINE);
    let session = fixture.session.clone();
    // The command stands inside the message, so the session expanded
    // nothing and the model loads the skill.
    session
        .prompt(vec![AgentMessage::user("please run /mine on the logs")])
        .await;
    let requests = fixture.seen.of("please run /mine on the logs");
    let loaded = last_tool_result(&requests[1].context);
    assert!(!loaded.is_error, "{:?}", texts(&loaded));
    assert_eq!(
        texts(&loaded),
        [skill_text(
            "Skill.loaded",
            "mine",
            Some(&fixture.skill_file("mine")),
            "Only for me: $ARGUMENTS\n",
            Some("the logs"),
        )]
    );
    assert_eq!(
        stored_user_messages(&session),
        [("please run /mine on the logs".to_string(), false)]
    );

    // A later turn that does not name it is refused it, as before.
    session
        .prompt(vec![AgentMessage::user("and once more")])
        .await;
    let requests = fixture.seen.of("please run /mine on the logs");
    let refused = last_tool_result(&requests[3].context);
    assert!(refused.is_error);
    assert_eq!(
        texts(&refused),
        ["The skill mine is one the user starts with /mine; it cannot be loaded with Skill."]
    );
}

#[tokio::test]
async fn the_advanced_mode_lists_skills_for_the_tool_and_the_basic_mode_does_not_offer_it() {
    let fixture = fixture(vec![("main", vec![Some(text("one")), Some(text("two"))])])
        .with_skill("review", REVIEW)
        .with_skill(
            "mine",
            "---\nname: mine\ndisable-model-invocation: true\n---\nOnly for me.",
        );
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    assert!(tool_names(&fixture.seen, 0).contains(&"Skill".to_string()));
    // The list comes in the system message after the user's first message,
    // next to the agent types, with each description whole; the system
    // prompt holds no list.
    let list = format!(
        "{}\n<available_skills>\n  <skill>\n    <name>workflow-authoring</name>\n    <description>{}</description>\n  </skill>\n  <skill>\n    <name>review</name>\n    <description>Use review</description>\n  </skill>\n</available_skills>",
        prompt_todo("Skill.list"),
        prompt_todo("Skill.workflow-authoring.description"),
    );
    let request = &fixture.seen.of("main")[0].context;
    assert_eq!(user_text(&request.messages[0]).as_deref(), Some("main"));
    let said = system_texts(request);
    assert_eq!(said.len(), 1);
    assert_eq!(
        said[0],
        format!(
            "{}\n\n{list}",
            crate::agents::type_list_section(&session.agent_type_list())
        )
    );
    assert!(!system_prompt(&fixture.seen, 0).contains(&prompt_todo("Skill.list")));
    // No file, no word on reading it, and no skill only the user starts.
    assert!(!said[0].contains("SKILL.md"));
    assert!(!said[0].contains("<location>"));
    assert!(!said[0].contains("<name>mine</name>"));

    // The basic mode keeps today's way: no tool and no such list; the
    // system prompt the host builds lists the skills with their files.
    let mut basic = session.settings();
    basic.mode = Mode::Basic;
    session.update_settings(basic);
    session.prompt(vec![AgentMessage::user("again")]).await;
    assert!(!tool_names(&fixture.seen, 1).contains(&"Skill".to_string()));
    assert!(!system_prompt(&fixture.seen, 1).contains(&prompt_todo("Skill.list")));
    // The second message brought no list: the conversation holds the one
    // of the first turn and nothing after "again".
    let request = &fixture.seen.of("main")[1].context;
    assert_eq!(system_texts(request).len(), 1);
    assert_eq!(
        user_text(request.messages.last().unwrap()).as_deref(),
        Some("again")
    );
    let basic_prompt =
        crate::system_prompt::build_system_prompt(&crate::system_prompt::SystemPromptOptions {
            mode: Mode::Basic,
            custom_prompt: None,
            append: None,
            selected_tools: &["Read".to_string()],
            cwd: "/work",
            context_files: &[],
            skills: &session.agent_resources().skills,
        });
    assert!(basic_prompt.contains(&format!(
        "<location>{}</location>",
        fixture.skill_file("review").display()
    )));
    assert!(basic_prompt.contains("Use Read to load a skill's file"));
}

#[tokio::test]
async fn the_workflow_guide_is_a_built_in_skill_while_workflows_are_on() {
    let fixture = fixture(vec![(
        "main",
        vec![
            Some(tool_call(
                "s1",
                "Skill",
                json!({"skill": "workflow-authoring"}),
            )),
            Some(text("read it")),
        ],
    )]);
    fixture
        .session
        .prompt(vec![AgentMessage::user("main")])
        .await;
    let result = last_tool_result(&fixture.seen.of("main")[1].context);
    assert!(!result.is_error);
    let guide = crate::workflows::authoring_prompt(
        fixture.session.settings().workflows.effective_size(),
        1000,
        4096,
    );
    assert_eq!(
        texts(&result),
        [skill_text(
            "Skill.loaded",
            "workflow-authoring",
            None,
            &guide,
            None
        )]
    );
    // Its text is the guide the prompt had before, with the tool's new name.
    assert!(guide.contains("Call the `Workflow` tool"));
    assert!(!guide.contains("run_workflow"));

    // Without dynamic workflows there is no guide to load.
    let mut off = fixture.session.settings();
    off.workflows.enabled = false;
    fixture.session.update_settings(off);
    assert!(crate::tools::skill::summaries(&fixture.session).is_empty());
}

#[tokio::test]
async fn a_skill_that_asks_for_it_runs_in_an_agent_the_turn_waits_for() {
    let body = "Audit the tools.\n";
    let mut fixture = fixture(Vec::new()).with_skill(
        "audit",
        &format!("---\nname: audit\ncontext: fork\n---\n{body}"),
    );
    let prompt = skill_text(
        "Skill.agent_prompt",
        "audit",
        Some(&fixture.skill_file("audit")),
        body,
        Some("src/tools"),
    );
    fixture.answer(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "s1",
                    "Skill",
                    json!({"skill": "audit", "args": "src/tools"}),
                )),
                Some(text("done")),
            ],
        ),
        (prompt.as_str(), vec![Some(text("the audit report"))]),
    ]);
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;

    assert_eq!(
        fixture.seen.count(&prompt),
        1,
        "the agent got the skill as its task"
    );
    let main = fixture.seen.of("main");
    assert_eq!(main.len(), 2);
    let result = last_tool_result(&main[1].context);
    assert!(!result.is_error, "{:?}", texts(&result));
    let agents = session.agent_registry().unwrap().list();
    assert_eq!(agents.len(), 1);
    let agent = &agents[0];
    // Named after the skill, which also says what it does.
    assert_eq!(agent.name.as_deref(), Some("audit"));
    assert_eq!(agent.description, "audit");
    assert_eq!(agent.agent_type, "general-purpose");
    assert!(!agent.background);
    assert_eq!(agent.status, TaskStatus::Completed);
    let texts = texts(&result);
    assert_eq!(texts[0], "the audit report");
    assert!(texts[1].starts_with(&format!(
        "<agent-result>\n<agent-id>{}</agent-id>",
        agent.id
    )));
    // A waited run is no background task.
    assert!(session.tasks().is_empty());
}

#[tokio::test]
async fn a_background_skill_answers_with_its_agent_and_is_announced_with_a_notice() {
    let body = "Look around.\n";
    let mut fixture = fixture(Vec::new()).with_skill(
        "survey",
        &format!("---\nname: survey\ncontext: fork\nagent: Explore\nbackground: true\n---\n{body}"),
    );
    let prompt = skill_text(
        "Skill.agent_prompt",
        "survey",
        Some(&fixture.skill_file("survey")),
        body,
        None,
    );
    fixture.answer(vec![
        (
            "main",
            vec![
                Some(tool_call("s1", "Skill", json!({"skill": "survey"}))),
                Some(text("started it")),
                Some(text("got the survey")),
            ],
        ),
        (
            prompt.as_str(),
            vec![
                Some(tool_call("g1", "Gate", json!({}))),
                Some(text("the survey")),
            ],
        ),
    ]);
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;

    // The call returned at once with the agent's name and id.
    assert_eq!(fixture.seen.count("main"), 2);
    let agent = session.agent_registry().unwrap().list().pop().unwrap();
    assert_eq!(agent.name.as_deref(), Some("survey"));
    assert_eq!(agent.agent_type, "Explore");
    assert!(agent.background);
    let result = last_tool_result(&fixture.seen.of("main")[1].context);
    assert!(!result.is_error, "{:?}", texts(&result));
    assert_eq!(
        texts(&result),
        [format!(
            "Skill survey runs in the background as the agent survey ({}). Its transcript is written to {}.",
            agent.id,
            agent.session_file.as_ref().unwrap().display()
        )]
    );
    let task = session.background_tasks().find(&agent.id).unwrap();
    assert_eq!(task.kind, TaskKind::Agent);
    assert_eq!(task.tool_use_id.as_deref(), Some("s1"));

    eventually("the agent waits at the gate", || {
        fixture.entered.load(Ordering::SeqCst)
    })
    .await;
    fixture.open.notify_one();
    session.wait_for_background_work().await;
    let main = fixture.seen.of("main");
    assert_eq!(main.len(), 3, "the notice started a turn");
    let notice = user_text(main[2].context.messages.last().unwrap()).unwrap();
    assert!(notice.starts_with(&notice_header()));
    assert!(notice.contains(&format!("<task-id>{}</task-id>", agent.id)));
    assert!(notice.contains("<tool-use-id>s1</tool-use-id>"));
    assert!(notice.contains("<summary>survey (completed)</summary>"));
    assert!(notice.contains("<result>the survey</result>"));
}

#[tokio::test]
async fn a_skill_that_needs_an_agent_fails_where_agents_are_off() {
    let mut off = settings();
    off.subagents.enabled = false;
    let fixture = fixture_with(
        off,
        vec![(
            "main",
            vec![
                Some(tool_call("s1", "Skill", json!({"skill": "audit"}))),
                Some(text("done")),
            ],
        )],
    )
    .with_skill("audit", "---\nname: audit\ncontext: fork\n---\nAudit.");
    fixture
        .session
        .prompt(vec![AgentMessage::user("main")])
        .await;
    let result = last_tool_result(&fixture.seen.of("main")[1].context);
    assert!(result.is_error);
    assert_eq!(
        texts(&result),
        ["The skill audit runs in an agent of its own, and this session cannot start agents."]
    );
}

// ----- Workflow ------------------------------------------------------------

const GREET: &str = "export const meta = { name: 'greet', description: 'Greet twice' }\n\
const a = await agent('first agent')\n\
const b = await agent(`second agent ${args.who}`)\n\
return `${a} and ${b}`\n";

#[tokio::test]
async fn a_workflow_runs_in_the_background_and_its_notice_carries_the_answer() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "w1",
                    "Workflow",
                    json!({
                        "script": GREET,
                        "description": "accepted, not used",
                        "title": "accepted, not used",
                        "args": {"who": "Ada"},
                    }),
                )),
                Some(text("started it")),
                Some(text("got the answer")),
            ],
        ),
        ("first agent", vec![Some(text("one"))]),
        (
            "second agent Ada",
            vec![Some(tool_call("g1", "Gate", json!({}))), Some(text("two"))],
        ),
    ]);
    let session = fixture.session.clone();
    // The tool is there on an ordinary turn.
    session.prompt(vec![AgentMessage::user("main")]).await;
    assert!(tool_names(&fixture.seen, 0).contains(&"Workflow".to_string()));

    // The call returned at once, with the run's id and its saved script.
    let main = fixture.seen.of("main");
    assert_eq!(main.len(), 2);
    let run = fixture.latest_run();
    assert!(run.run_id.starts_with("wf_") && run.run_id.len() == 11);
    let script_path = workflows_dir(&fixture.session_file()).join(format!("{}.js", run.run_id));
    assert_eq!(run.script_path.as_deref(), Some(script_path.as_path()));
    assert_eq!(std::fs::read_to_string(&script_path).unwrap(), GREET);
    let result = last_tool_result(&main[1].context);
    assert!(!result.is_error, "{:?}", texts(&result));
    assert_eq!(
        texts(&result),
        [format!(
            "Workflow greet runs in the background as task {}. Its script is saved at {}.",
            run.run_id,
            script_path.display()
        )]
    );
    let task = session.background_tasks().find(&run.run_id).unwrap();
    assert_eq!(task.kind, TaskKind::Workflow);
    assert_eq!(task.status, TaskStatus::Running);
    assert_eq!(task.name.as_deref(), Some("greet"));
    assert_eq!(task.description, "Greet twice");
    assert_eq!(task.tool_use_id.as_deref(), Some("w1"));

    eventually("the second agent waits at the gate", || {
        fixture.entered.load(Ordering::SeqCst)
    })
    .await;
    fixture.open.notify_one();
    session.wait_for_background_work().await;

    // `args` reached the script: the second agent was asked with them.
    assert_eq!(fixture.seen.count("second agent Ada"), 2);
    assert_eq!(fixture.seen.count("main"), 3, "the notice started a turn");
    let notice = last_notice(&fixture.seen);
    assert!(notice.contains(&format!("<task-id>{}</task-id>", run.run_id)));
    assert!(notice.contains("<tool-use-id>w1</tool-use-id>"));
    assert!(notice.contains("<status>completed</status>"));
    assert!(notice.contains("<summary>greet (completed)</summary>"));
    assert!(
        notice.contains("<result>one and two\n\n[workflow: 2 agents across 1 phases"),
        "{notice}"
    );
    assert_eq!(
        session.background_tasks().find(&run.run_id).unwrap().status,
        TaskStatus::Completed
    );
    assert_eq!(run.snapshot().status, RunStatus::Completed);
    // Its journal is kept beside the script for a run that resumes it.
    assert!(
        workflows_dir(&fixture.session_file())
            .join(format!("{}.journal.jsonl", run.run_id))
            .is_file()
    );
}

/// A workflow's agent that names no model runs on the model the
/// `subagentModel` setting names, as an agent the model starts does; one
/// that names a model runs on that.
#[tokio::test]
async fn a_workflows_agent_that_names_no_model_runs_on_the_subagent_model() {
    let thinking = thinking_model();
    let other = Registry::from_builtin()
        .all()
        .iter()
        .find(|known| known.id != thinking.id)
        .expect("a second built-in model")
        .clone();
    let script = format!(
        "export const meta = {{ name: 'models', description: 'Two models' }}\n\
         const a = await agent('plain agent')\n\
         const b = await agent('own agent', {{model: '{}/{}'}})\n\
         return `${{a}} and ${{b}}`\n",
        other.provider, other.id
    );
    let fixture = fixture_with(
        Settings {
            subagent_model: Some(format!("{}/{}", thinking.provider, thinking.id)),
            ..settings()
        },
        vec![
            (
                "main",
                vec![
                    Some(tool_call("w1", "Workflow", json!({"script": script}))),
                    Some(text("started it")),
                    Some(text("got the answer")),
                ],
            ),
            ("plain agent", vec![Some(text("one"))]),
            ("own agent", vec![Some(text("two"))]),
        ],
    );
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    session.wait_for_background_work().await;
    assert_eq!(fixture.latest_run().snapshot().status, RunStatus::Completed);
    assert!(last_notice(&fixture.seen).contains("<result>one and two"));
    assert_eq!(fixture.seen.of("plain agent")[0].model, thinking.id);
    assert_eq!(fixture.seen.of("own agent")[0].model, other.id);
    // The session itself keeps its model.
    assert!(
        fixture
            .seen
            .of("main")
            .iter()
            .all(|request| request.model == "scripted")
    );
}

#[tokio::test]
async fn task_stop_stops_a_workflow_without_a_notice() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "w1",
                    "Workflow",
                    json!({"script": GREET, "args": {"who": "Ada"}}),
                )),
                Some(text("started it")),
            ],
        ),
        (
            "first agent",
            vec![Some(tool_call("g1", "Gate", json!({}))), None],
        ),
    ])
    .quiet();
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let run = fixture.latest_run();
    eventually("the first agent waits at the gate", || {
        fixture.entered.load(Ordering::SeqCst)
    })
    .await;

    let stop = TaskStopTool::new(Arc::downgrade(&session));
    let stopped = stop
        .execute(
            "t1",
            json!({"task_id": run.run_id}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        result_text(&stopped),
        format!("Stopped the workflow task {} (Greet twice).", run.run_id)
    );
    eventually("the run ends", || run.snapshot().status.is_finished()).await;
    assert_eq!(run.snapshot().status, RunStatus::Stopped);
    assert_eq!(
        session.background_tasks().find(&run.run_id).unwrap().status,
        TaskStatus::Stopped
    );
    // The run stopped through its task is not announced.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let seen = Mutex::new(Vec::new());
    assert!(
        queued(&session, &seen)
            .iter()
            .all(|message| notice_text(message).is_none())
    );
    // The second agent never started.
    assert_eq!(fixture.seen.count("second agent Ada"), 0);
}

/// A run stopped while its last agent call is in flight ends stopped, also
/// when its script then returns: its stored end says so, as its task does.
#[tokio::test]
async fn a_run_stopped_during_its_last_agent_call_is_stored_as_stopped() {
    let script = "export const meta = { name: 'last', description: 'Last call' }\n\
const r = await agent('last agent')\n\
return { r }\n";
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call("w1", "Workflow", json!({"script": script}))),
                Some(text("started it")),
            ],
        ),
        ("last agent", vec![None]),
    ])
    .quiet();
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let run = fixture.latest_run();
    let seen = fixture.seen.clone();
    eventually("the agent asks", || seen.count("last agent") == 1).await;
    TaskStopTool::new(Arc::downgrade(&session))
        .execute(
            "t1",
            json!({"task_id": run.run_id}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    eventually("the run ends", || run.snapshot().status.is_finished()).await;
    assert_eq!(run.snapshot().status, RunStatus::Stopped);
    let file = fixture.session_file();
    eventually("its end is stored", || run_states(&file).len() == 2).await;
    let states: Vec<Value> = run_states(&file)
        .into_iter()
        .map(|state| state["status"].clone())
        .collect();
    assert_eq!(states, [json!("running"), json!("stopped")]);
}

/// A run still working when the session moves to another conversation is
/// stopped, and its end is stored in the conversation it started in, not in
/// the one the session moved to.
#[tokio::test]
async fn a_run_cut_off_by_a_move_to_another_conversation_ends_in_its_own() {
    let script = "export const meta = { name: 'switch-wf', description: 'Switch' }\n\
await agent('slow agent')\n\
return 'done'\n";
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call("w1", "Workflow", json!({"script": script}))),
                Some(text("started it")),
            ],
        ),
        ("slow agent", vec![None]),
    ])
    .quiet();
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let run = fixture.latest_run();
    let seen = fixture.seen.clone();
    eventually("the agent asks", || seen.count("slow agent") == 1).await;
    let left = fixture.session_file();
    let mut other =
        SessionManager::create(fixture.folder(), Some(fixture.folder().join("other"))).unwrap();
    other.append_message(AgentMessage::user("other")).unwrap();
    let other_file = other.session_file().unwrap().to_path_buf();
    session.replace_manager(other);
    // The conversation the session is in now lists none of the runs of the
    // one it left, nor is it told how they end.
    let runtime = session.workflows().unwrap();
    assert!(runtime.summaries().is_empty());
    assert!(runtime.get(run.id).is_none());
    eventually("the run ends", || run.snapshot().status.is_finished()).await;
    eventually("its end is stored", || run_states(&left).len() == 2).await;
    let states: Vec<Value> = run_states(&left)
        .into_iter()
        .map(|state| state["status"].clone())
        .collect();
    assert_eq!(states, [json!("running"), json!("stopped")]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(run_states(&other_file).is_empty());
    assert!(
        crate::stored_state::all(
            &session.manager.lock().unwrap(),
            crate::stored_state::WORKFLOW_RUN_ENTRY
        )
        .is_empty()
    );
}

/// A session that moves back to the conversation a run started in while the
/// run still stops does not take the run for one the end of its process cut
/// off: its end is stored once, and nothing is announced.
#[tokio::test]
async fn a_run_still_stopping_when_the_session_moves_back_is_not_announced_as_cut_off() {
    let script = "export const meta = { name: 'back-wf', description: 'Back' }\n\
await agent('slow agent')\n\
return 'done'\n";
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call("w1", "Workflow", json!({"script": script}))),
                Some(text("started it")),
            ],
        ),
        ("slow agent", vec![None]),
    ])
    .quiet();
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let run = fixture.latest_run();
    let seen = fixture.seen.clone();
    eventually("the agent asks", || seen.count("slow agent") == 1).await;
    let left = fixture.session_file();
    let mut other =
        SessionManager::create(fixture.folder(), Some(fixture.folder().join("other"))).unwrap();
    other.append_message(AgentMessage::user("other")).unwrap();
    session.replace_manager(other);
    // Back before the stopped run could store its end.
    session.replace_manager(SessionManager::open(&left).unwrap());
    assert!(!session.has_queued_entries());
    eventually("the run ends", || run.snapshot().status.is_finished()).await;
    eventually("its end is stored", || run_states(&left).len() >= 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let states: Vec<Value> = run_states(&left)
        .into_iter()
        .map(|state| state["status"].clone())
        .collect();
    assert_eq!(states, [json!("running"), json!("stopped")]);
    assert!(
        run_states(&left)
            .iter()
            .all(|state| state["cutOff"].is_null())
    );
    assert!(!session.has_queued_entries());
}

/// A run is named by the `meta.name` of its script, and `TaskStop` takes
/// that name.
#[tokio::test]
async fn a_workflow_is_stopped_by_the_name_its_script_gives_it() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "w1",
                    "Workflow",
                    json!({"script": GREET, "args": {"who": "Ada"}}),
                )),
                Some(text("started it")),
            ],
        ),
        (
            "first agent",
            vec![Some(tool_call("g1", "Gate", json!({}))), None],
        ),
    ])
    .quiet();
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let run = fixture.latest_run();
    let task = session.background_tasks().find(&run.run_id).unwrap();
    assert_eq!(task.name.as_deref(), Some("greet"));

    let stop = TaskStopTool::new(Arc::downgrade(&session));
    let stopped = stop
        .execute(
            "t1",
            json!({"task_id": "greet"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        result_text(&stopped),
        format!("Stopped the workflow task {} (Greet twice).", run.run_id)
    );
    eventually("the run ends", || run.snapshot().status.is_finished()).await;
    assert_eq!(run.snapshot().status, RunStatus::Stopped);
}

/// `name` selects a saved workflow also beside `script`: a name no saved
/// workflow has is an error, and with a saved workflow's name the text of
/// `script` is what runs, under the name it gives itself. Beside
/// `scriptPath` the name is not looked at.
#[tokio::test]
async fn name_selects_a_saved_workflow_also_beside_a_script() {
    let mut trusting = settings();
    trusting.default_project_trust = ProjectTrustDefault::Always;
    let mut main = vec![Some(tool_call(
        "w0",
        "Workflow",
        json!({"script": GREET, "name": "my-label", "args": {"who": "Ada"}}),
    ))];
    main.extend(workflow_calls(
        "w1",
        json!({"script": GREET, "name": "hello", "args": {"who": "Ada"}}),
    ));
    let mut fixture = fixture_with(
        trusting,
        vec![
            ("main", main),
            ("first agent", vec![Some(text("one"))]),
            ("second agent Ada", vec![Some(text("two"))]),
        ],
    );
    let saved = crate::workflows::SaveLocation::Project
        .directory(fixture.folder())
        .unwrap();
    std::fs::create_dir_all(&saved).unwrap();
    std::fs::write(
        saved.join("hello.js"),
        "export const meta = { name: 'hello', description: 'Say hi' }\n\
         return await agent(`say hi to ${args}`)\n",
    )
    .unwrap();
    let notice = fixture.workflow_turn("main").await;

    let unknown = last_tool_result(&fixture.seen.of("main")[1].context);
    assert!(unknown.is_error);
    assert_eq!(
        texts(&unknown),
        [
            "No saved workflow is named 'my-label'; name selects a saved workflow, so leave it out to run the script you gave, which is named by its meta.name."
        ]
    );
    // With a saved workflow's name the script of the call ran, not the
    // saved one, and the run has the script's own name.
    assert_eq!(fixture.seen.count("say hi to [object Object]"), 0);
    assert_eq!(fixture.seen.count("first agent"), 1);
    let run = fixture.latest_run();
    assert_eq!(run.source.as_ref(), GREET);
    assert_eq!(run.name, "greet");
    assert!(
        notice.contains("<summary>greet (completed)</summary>"),
        "{notice}"
    );
    assert!(notice.contains("<result>one and two\n\n"), "{notice}");

    // Beside scriptPath a name is not looked at, known or not.
    fixture.answer(vec![
        (
            "main",
            workflow_calls(
                "w2",
                json!({
                    "scriptPath": run.script_path.as_ref().unwrap(),
                    "name": "nobody",
                    "args": {"who": "Bo"},
                }),
            ),
        ),
        ("first agent", vec![Some(text("one"))]),
        ("second agent Bo", vec![Some(text("two"))]),
    ]);
    let notice = fixture.workflow_turn("again").await;
    assert!(
        notice.contains("<summary>greet (completed)</summary>"),
        "{notice}"
    );
}

/// A run the user stops in its progress view ends as `/tasks` and the stop
/// key end it: stopped, and without a notice for the model.
#[tokio::test]
async fn a_workflow_run_stopped_from_its_progress_view_gets_no_notice() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "w1",
                    "Workflow",
                    json!({"script": GREET, "args": {"who": "Ada"}}),
                )),
                Some(text("started it")),
            ],
        ),
        (
            "first agent",
            vec![Some(tool_call("g1", "Gate", json!({}))), None],
        ),
    ])
    .quiet();
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let run = fixture.latest_run();
    eventually("the first agent waits at the gate", || {
        fixture.entered.load(Ordering::SeqCst)
    })
    .await;
    session.stop_workflow_run(&run);
    eventually("the run ends", || run.snapshot().status.is_finished()).await;
    assert_eq!(run.snapshot().status, RunStatus::Stopped);
    let task = session
        .tasks()
        .into_iter()
        .find(|task| task.id == run.run_id)
        .expect("the run's task");
    assert_eq!(task.status, TaskStatus::Stopped);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!session.has_queued_entries(), "no notice");
}

#[tokio::test]
async fn a_workflow_run_stopped_by_itself_is_announced_with_how_to_resume_it() {
    let fixture = fixture(vec![
        (
            "main",
            vec![
                Some(tool_call(
                    "w1",
                    "Workflow",
                    json!({"script": GREET, "args": {"who": "Ada"}}),
                )),
                Some(text("started it")),
            ],
        ),
        (
            "first agent",
            vec![Some(tool_call("g1", "Gate", json!({}))), None],
        ),
    ])
    .quiet();
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let run = fixture.latest_run();
    eventually("the first agent waits at the gate", || {
        fixture.entered.load(Ordering::SeqCst)
    })
    .await;
    // A run stopped by itself, not through its task, is announced.
    run.stop();
    eventually("the notice is queued", || session.has_queued_entries()).await;
    let seen = Mutex::new(Vec::new());
    let notice = queued(&session, &seen)
        .iter()
        .find_map(notice_text)
        .expect("a notice");
    assert!(notice.contains("<status>stopped</status>"));
    // The task id is the run id resumeFromRunId takes; the summary says how
    // far the run came; the fixed text is a placeholder.
    assert!(notice.contains(&format!("<task-id>{}</task-id>", run.run_id)));
    assert!(
        notice.contains("<summary>greet (stopped after "),
        "{notice}"
    );
    assert!(notice.contains(&format!(
        "<result>{}</result>",
        prompt_todo("Workflow.notice.stopped")
    )));
}

#[tokio::test]
async fn a_saved_workflow_runs_by_its_name_with_its_args() {
    let mut trusting = settings();
    trusting.default_project_trust = ProjectTrustDefault::Always;
    let mut main = vec![Some(tool_call("w0", "Workflow", json!({"name": "nobody"})))];
    main.extend(workflow_calls(
        "w1",
        json!({"name": "hello", "args": "Ada"}),
    ));
    let fixture = fixture_with(
        trusting,
        vec![
            ("main", main),
            ("say hi to Ada", vec![Some(text("hi Ada"))]),
        ],
    );
    let saved = crate::workflows::SaveLocation::Project
        .directory(fixture.folder())
        .unwrap();
    std::fs::create_dir_all(&saved).unwrap();
    std::fs::write(
        saved.join("hello.js"),
        "export const meta = { name: 'hello', description: 'Say hi' }\n\
         return await agent(`say hi to ${args}`)\n",
    )
    .unwrap();
    let notice = fixture.workflow_turn("main").await;

    let unknown = last_tool_result(&fixture.seen.of("main")[1].context);
    assert!(unknown.is_error);
    // The user's own folder may hold saved workflows too.
    assert!(
        texts(&unknown)[0]
            .starts_with("No saved workflow is named 'nobody'; the saved workflows are "),
        "{:?}",
        texts(&unknown)
    );
    assert!(texts(&unknown)[0].contains("hello"));
    assert_eq!(fixture.seen.count("say hi to Ada"), 1);
    assert!(notice.contains("<summary>hello (completed)</summary>"));
    assert!(notice.contains("<result>hi Ada\n\n[workflow:"), "{notice}");
}

#[tokio::test]
async fn a_saved_workflow_comes_from_the_project_the_host_found_and_trusts() {
    // The session works elsewhere (a worktree), and the default trust would
    // not let it read a project's files: the host's project and trust count.
    let mut main = vec![];
    main.extend(workflow_calls("w1", json!({"name": "proj-wf"})));
    let fixture = fixture(vec![
        ("main", main),
        ("project agent", vec![Some(text("from the project"))]),
    ]);
    let project = fixture.folder().join("project");
    let saved = crate::workflows::SaveLocation::Project
        .directory(&project)
        .unwrap();
    std::fs::create_dir_all(&saved).unwrap();
    std::fs::write(
        saved.join("proj-wf.js"),
        "export const meta = { name: 'proj-wf', description: 'From the project' }\n\
         return await agent('project agent')\n",
    )
    .unwrap();
    let mut resources = fixture.session.agent_resources();
    resources.project = Some(crate::agents::ProjectFolder {
        folder: project,
        trusted: true,
    });
    fixture.session.set_agent_resources(resources);

    let notice = fixture.workflow_turn("main").await;
    assert_eq!(fixture.seen.count("project agent"), 1);
    assert!(
        notice.contains("<summary>proj-wf (completed)</summary>"),
        "{notice}"
    );
}

const STEPS: &str = "export const meta = { name: 'steps', description: 'Two steps' }\n\
const a = await agent('step one')\n\
const b = await agent('step two')\n\
return [a, b].join(' + ')\n";

#[tokio::test]
async fn a_saved_script_runs_again_from_its_path_and_a_resumed_run_replays_finished_calls() {
    let mut fixture = fixture(Vec::new());
    fixture.answer(vec![
        ("main", workflow_calls("w1", json!({"script": STEPS}))),
        ("step one", vec![Some(text("one"))]),
        ("step two", vec![Some(text("two"))]),
    ]);
    let notice = fixture.workflow_turn("main").await;
    assert!(notice.contains("<result>one + two\n\n"), "{notice}");
    let first = fixture.latest_run();
    assert_eq!(first.snapshot().status, RunStatus::Completed);

    // The same script from the file the first run saved, resumed from it:
    // nothing runs again.
    let saved = first.script_path.clone().unwrap();
    fixture.answer(vec![(
        "main",
        workflow_calls(
            "w2",
            json!({"scriptPath": saved, "resumeFromRunId": first.run_id}),
        ),
    )]);
    let notice = fixture.workflow_turn("again").await;
    let second = fixture.latest_run();
    assert_ne!(second.run_id, first.run_id);
    assert_eq!(second.source.as_ref(), STEPS);
    let result = last_tool_result(&fixture.seen.of("main")[1].context);
    assert_eq!(
        texts(&result),
        [format!(
            "Workflow steps runs in the background as task {}. Its script is saved at {}. It reuses the finished agent calls of run {} up to the first call that failed or is no longer the same.",
            second.run_id,
            second.script_path.as_ref().unwrap().display(),
            first.run_id
        )]
    );
    assert_eq!(
        statuses(&second),
        [WorkflowAgentStatus::Reused, WorkflowAgentStatus::Reused]
    );
    assert_eq!(fixture.seen.count("step one"), 0);
    assert_eq!(fixture.seen.count("step two"), 0);
    assert!(notice.contains("<result>one + two\n\n"), "{notice}");

    // An edited copy replays the calls up to the first changed prompt.
    let edited = fixture.folder().join("edited.js");
    std::fs::write(&edited, STEPS.replace("'step two'", "'step two, revised'")).unwrap();
    fixture.answer(vec![
        (
            "main",
            workflow_calls(
                "w3",
                json!({"scriptPath": "edited.js", "resumeFromRunId": first.run_id}),
            ),
        ),
        ("step two, revised", vec![Some(text("two, revised"))]),
    ]);
    let notice = fixture.workflow_turn("again").await;
    let third = fixture.latest_run();
    assert_eq!(
        statuses(&third),
        [WorkflowAgentStatus::Reused, WorkflowAgentStatus::Completed]
    );
    assert_eq!(fixture.seen.count("step one"), 0);
    assert_eq!(fixture.seen.count("step two, revised"), 1);
    assert!(
        notice.contains("<result>one + two, revised\n\n"),
        "{notice}"
    );
}

#[tokio::test]
async fn a_run_resumes_from_its_journal_after_the_session_is_loaded_again() {
    let mut fixture = fixture(Vec::new());
    fixture.answer(vec![
        ("main", workflow_calls("w1", json!({"script": STEPS}))),
        ("step one", vec![Some(text("one"))]),
        ("step two", vec![Some(text("two"))]),
    ]);
    fixture.workflow_turn("main").await;
    let first = fixture.latest_run();

    // The same session loaded again: its runs are no longer in memory, and
    // its journal on disk is what the resumed run replays.
    let loaded = session_on(
        SessionManager::open(&fixture.session_file()).unwrap(),
        fixture.folder(),
        settings(),
        &fixture.open,
        &fixture.entered,
    );
    assert!(loaded.workflows().unwrap().find(&first.run_id).is_none());
    fixture.session = loaded;
    let mut main = vec![Some(tool_call(
        "w0",
        "Workflow",
        json!({"script": STEPS, "resumeFromRunId": "wf_unknown1"}),
    ))];
    main.extend(workflow_calls(
        "w2",
        json!({
            "scriptPath": first.script_path.as_ref().unwrap(),
            "resumeFromRunId": first.run_id,
        }),
    ));
    fixture.answer(vec![("main", main)]);
    let notice = fixture.workflow_turn("again").await;

    let unknown = last_tool_result(&fixture.seen.of("main")[1].context);
    assert!(unknown.is_error);
    assert_eq!(
        texts(&unknown),
        [
            "No workflow run of this session has the id 'wf_unknown1'; give the id a Workflow call returned."
        ]
    );
    assert_eq!(fixture.seen.count("step one"), 0);
    assert_eq!(fixture.seen.count("step two"), 0);
    assert_eq!(
        statuses(&fixture.latest_run()),
        [WorkflowAgentStatus::Reused, WorkflowAgentStatus::Reused]
    );
    assert!(notice.contains("<result>one + two\n\n"), "{notice}");
}

const THREE_STEPS: &str = "export const meta = { name: 'steps', description: 'Three steps' }\n\
const a = await agent('step one')\n\
const b = await agent('step two')\n\
const c = await agent('step three')\n\
return [a, b, c].join(' + ')\n";

/// The session's stored workflow run states, oldest first.
fn run_states(file: &Path) -> Vec<Value> {
    let manager = SessionManager::open(file).unwrap();
    crate::stored_state::all(&manager, crate::stored_state::WORKFLOW_RUN_ENTRY)
        .into_iter()
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_run_cut_off_by_the_end_of_its_process_is_announced_once_and_resumes_from_its_journal() {
    let mut fixture = fixture(Vec::new()).quiet();
    fixture.answer(vec![
        (
            "main",
            vec![
                Some(tool_call("w1", "Workflow", json!({"script": THREE_STEPS}))),
                Some(text("started it")),
            ],
        ),
        ("step one", vec![Some(text("one"))]),
        ("step two", vec![Some(text("two"))]),
        // The third call is still out when the process ends.
        ("step three", vec![None]),
    ]);
    let session = fixture.session.clone();
    session.prompt(vec![AgentMessage::user("main")]).await;
    let run = fixture.latest_run();
    eventually("the third call is out", || {
        fixture.seen.count("step three") == 1
    })
    .await;
    // Each call is on disk as soon as it started and again as soon as it
    // finished; the third is known as started only.
    let file = fixture.session_file();
    let journal = workflows_dir(&file).join(format!("{}.journal.jsonl", run.run_id));
    let written = std::fs::read_to_string(&journal).unwrap();
    let lines: Vec<Value> = written
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines,
        [
            json!({"index": 0, "prompt": "step one", "state": "started"}),
            json!({"index": 0, "prompt": "step one", "result": "one"}),
            json!({"index": 1, "prompt": "step two", "state": "started"}),
            json!({"index": 1, "prompt": "step two", "result": "two"}),
            json!({"index": 2, "prompt": "step three", "state": "started"}),
        ],
        "{written}"
    );
    assert_eq!(run_states(&file).last().unwrap()["status"], "running");

    // The process ends: its host closes the session, which stops the run.
    session.set_closing();
    session.stop_background_tasks();
    eventually("the run ends", || run.snapshot().status.is_finished()).await;
    assert_eq!(
        run_states(&file).last().unwrap()["status"],
        "running",
        "a run the end of its process stopped is not recorded as stopped"
    );
    drop(session);

    // Loaded again, the run is announced once, as stopped.
    let quiet = |session: &Arc<AgentSession>| {
        session.set_turn_starter(Some(Arc::new(|_turn| {})));
    };
    let loaded = session_on(
        SessionManager::open(&file).unwrap(),
        fixture.folder(),
        settings(),
        &fixture.open,
        &fixture.entered,
    );
    quiet(&loaded);
    loaded.resume_stored_work();
    let seen = Mutex::new(Vec::new());
    let notices: Vec<String> = queued(&loaded, &seen)
        .iter()
        .filter_map(notice_text)
        .collect();
    assert_eq!(notices.len(), 1);
    let notice = &notices[0];
    assert!(notice.contains(&format!("<task-id>{}</task-id>", run.run_id)));
    assert!(notice.contains("<status>stopped</status>"));
    assert!(
        notice.contains(
            "<summary>steps (stopped when its process ended, after 2 finished agent calls)</summary>"
        ),
        "{notice}"
    );
    assert!(notice.contains(&format!(
        "<result>{}</result>",
        prompt_todo("Workflow.notice.cut_off")
    )));
    let last = run_states(&file).last().unwrap().clone();
    assert_eq!(last["status"], "stopped");
    assert_eq!(last["cutOff"], true);
    drop(loaded);

    let again = session_on(
        SessionManager::open(&file).unwrap(),
        fixture.folder(),
        settings(),
        &fixture.open,
        &fixture.entered,
    );
    quiet(&again);
    again.resume_stored_work();
    let seen = Mutex::new(Vec::new());
    assert!(
        queued(&again, &seen)
            .iter()
            .all(|message| notice_text(message).is_none()),
        "announced once"
    );

    // Resumed from its journal, only the call that was out runs.
    again.set_turn_starter(None);
    fixture.session = again;
    fixture.answer(vec![
        (
            "main",
            workflow_calls(
                "w2",
                json!({
                    "scriptPath": run.script_path.as_ref().unwrap(),
                    "resumeFromRunId": run.run_id,
                }),
            ),
        ),
        ("step three", vec![Some(text("three"))]),
    ]);
    let notice = fixture.workflow_turn("again").await;
    assert_eq!(fixture.seen.count("step one"), 0);
    assert_eq!(fixture.seen.count("step two"), 0);
    assert_eq!(fixture.seen.count("step three"), 1);
    assert!(notice.contains("<result>one + two + three\n\n"), "{notice}");
    let states = run_states(&file);
    assert_eq!(states.last().unwrap()["status"], "completed");
}

/// The script a run saves is in the session's folder of workflows, outside
/// the folder the session works in, where Edit and Write change a file only
/// after a read. The model wrote the script's text in its call, so the saved
/// copy counts as read, also in the session loaded again; the copy of a run
/// that got its script from a file does not.
#[tokio::test]
async fn the_script_a_run_saves_counts_as_read_when_the_call_gave_its_text() {
    let work = tempfile::tempdir().unwrap();
    let stored = tempfile::tempdir().unwrap();
    let open = Arc::new(Notify::new());
    let entered = Arc::new(AtomicBool::new(false));
    let session = session_on(
        SessionManager::create(work.path(), Some(stored.path().join("sessions"))).unwrap(),
        work.path(),
        settings(),
        &open,
        &entered,
    );
    let unread = work.path().join("unread.js");
    std::fs::write(&unread, STEPS).unwrap();
    let (stream, _seen) = lanes(vec![
        (
            "main",
            vec![
                Some(tool_call("w1", "Workflow", json!({"script": STEPS}))),
                Some(tool_call(
                    "w2",
                    "Workflow",
                    json!({"scriptPath": "unread.js"}),
                )),
                Some(text("started both")),
            ],
        ),
        ("step one", vec![Some(text("one")), Some(text("one again"))]),
        ("step two", vec![Some(text("two")), Some(text("two again"))]),
    ]);
    session.set_stream_fn(Some(stream));
    session.set_turn_starter(Some(Arc::new(|_turn| {})));
    session.prompt(vec![AgentMessage::user("main")]).await;
    let runtime = session.workflows().unwrap();
    eventually("both runs end", || {
        let runs = runtime.summaries();
        runs.len() == 2 && runs.iter().all(|run| run.status.is_finished())
    })
    .await;
    let saved: Vec<PathBuf> = runtime
        .summaries()
        .iter()
        .map(|run| runtime.get(run.id).unwrap().script_path.clone().unwrap())
        .collect();
    assert_eq!(saved.len(), 2);
    // A file's key in the record of reads is its canonical path.
    let key = super_agent::tools::path::file_key;
    assert!(!key(&saved[0]).await.starts_with(key(work.path()).await));

    // The call's result carries the read, so the session loaded again
    // counts the script as read too.
    let file = session
        .manager
        .lock()
        .unwrap()
        .session_file()
        .unwrap()
        .to_path_buf();
    let rebuilt = super_agent::FileStates::new();
    crate::stored_state::rebuild_reads(&SessionManager::open(&file).unwrap(), &rebuilt);
    assert!(
        rebuilt
            .get(&key(&saved[0]).await)
            .is_some_and(|read| read.whole)
    );
    assert!(rebuilt.get(&key(&saved[1]).await).is_none());

    let edit = |path: &Path| {
        let tool = session
            .offered_tools()
            .into_iter()
            .find(|tool| tool.name() == "Edit")
            .expect("Edit");
        let args = json!({
            "file_path": path,
            "old_string": "'step two'",
            "new_string": "'step two, revised'",
        });
        async move {
            tool.execute("e1", args, CancellationToken::new(), None)
                .await
        }
    };
    edit(&saved[0])
        .await
        .expect("the script of the call counts as read");
    assert!(
        std::fs::read_to_string(&saved[0])
            .unwrap()
            .contains("'step two, revised'")
    );
    let refused = edit(&saved[1])
        .await
        .expect_err("the copy of a script from a file was never read");
    assert!(
        refused.to_string().contains("has not been read yet"),
        "{refused}"
    );
}

/// An agent's answer that is an error of its provider.
fn provider_error(error: &str) -> AssistantMessage {
    let mut message = AssistantMessage::empty("openai-responses", "scripted", "scripted");
    message.stop_reason = super_ai::StopReason::Error;
    message.error_message = Some(error.to_string());
    message
}

/// The calls of the journal of the run `run_id`, as its file has them.
fn journal_lines(fixture: &Fixture, run_id: &str) -> Vec<Value> {
    let path = workflows_dir(&fixture.session_file()).join(format!("{run_id}.journal.jsonl"));
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// A call a usage limit refused is not a failed call: resumed, it runs
/// again and the call that finished after it is reused. A call that failed
/// ends the reuse, so the call after it runs again too.
#[tokio::test]
async fn a_resumed_run_tells_a_call_a_usage_limit_refused_from_one_that_failed() {
    for (error, state, again) in [
        (
            r#"HTTP 429 Too Many Requests: {"error":{"type":"usage_limit_reached"}}"#,
            "started",
            vec!["step two"],
        ),
        (
            "the model does not know this tool",
            "failed",
            vec!["step two", "step three"],
        ),
    ] {
        let mut fixture = fixture(Vec::new());
        fixture.answer(vec![
            ("main", workflow_calls("w1", json!({"script": THREE_STEPS}))),
            ("step one", vec![Some(text("one"))]),
            ("step two", vec![Some(provider_error(error))]),
            ("step three", vec![Some(text("three"))]),
        ]);
        let notice = fixture.workflow_turn("main").await;
        // The script went on with null for the second call.
        assert!(notice.contains("<result>one +  + three\n\n"), "{notice}");
        let first = fixture.latest_run();
        assert_eq!(
            journal_lines(&fixture, &first.run_id),
            [
                json!({"index": 0, "prompt": "step one", "result": "one"}),
                json!({"index": 1, "prompt": "step two", "state": state}),
                json!({"index": 2, "prompt": "step three", "result": "three"}),
            ],
            "{error}"
        );

        fixture.answer(vec![
            (
                "main",
                workflow_calls(
                    "w2",
                    json!({
                        "scriptPath": first.script_path.as_ref().unwrap(),
                        "resumeFromRunId": first.run_id,
                    }),
                ),
            ),
            ("step two", vec![Some(text("two"))]),
            ("step three", vec![Some(text("three again"))]),
        ]);
        let notice = fixture.workflow_turn("again").await;
        let ran: Vec<&str> = ["step one", "step two", "step three"]
            .into_iter()
            .filter(|lane| fixture.seen.count(lane) > 0)
            .collect();
        assert_eq!(ran, again, "{error}");
        let third = if again.len() == 2 {
            "three again"
        } else {
            "three"
        };
        assert!(
            notice.contains(&format!("<result>one + two + {third}\n\n")),
            "{notice}"
        );
    }
}

/// A call is the same call only with the same schema, model and effort.
#[tokio::test]
async fn a_resumed_run_runs_a_call_again_when_an_option_that_changes_its_answer_changed() {
    let models: Vec<String> = Registry::from_builtin()
        .all()
        .iter()
        .take(2)
        .map(|known| format!("{}/{}", known.provider, known.id))
        .collect();
    let listed = |label: &str, model: &str| {
        format!(
            "export const meta = {{ name: 'listed', description: 'List, then check' }}\n\
             const found = await agent('list the files', {{label: '{label}', model: '{model}'}})\n\
             const checked = await agent('check them')\n\
             return `${{found}}, ${{checked}}`\n"
        )
    };
    let mut fixture = fixture(Vec::new());
    fixture.answer(vec![
        (
            "main",
            workflow_calls("w1", json!({"script": listed("list", &models[0])})),
        ),
        ("list the files", vec![Some(text("one file"))]),
        ("check them", vec![Some(text("fine"))]),
    ]);
    let notice = fixture.workflow_turn("main").await;
    assert!(notice.contains("<result>one file, fine\n\n"), "{notice}");
    let first = fixture.latest_run();
    // The journal keeps the model with the call.
    assert_eq!(
        journal_lines(&fixture, &first.run_id)[0],
        json!({
            "index": 0,
            "prompt": "list the files",
            "model": models[0],
            "result": "one file",
        })
    );

    // Another label is the same call: nothing runs again.
    std::fs::write(
        fixture.folder().join("relabelled.js"),
        listed("files", &models[0]),
    )
    .unwrap();
    fixture.answer(vec![(
        "main",
        workflow_calls(
            "w2",
            json!({"scriptPath": "relabelled.js", "resumeFromRunId": first.run_id}),
        ),
    )]);
    let notice = fixture.workflow_turn("again").await;
    assert_eq!(fixture.seen.count("list the files"), 0);
    assert_eq!(fixture.seen.count("check them"), 0);
    assert!(notice.contains("<result>one file, fine\n\n"), "{notice}");

    // Another model is another call: it runs again, and the call after it.
    std::fs::write(
        fixture.folder().join("other-model.js"),
        listed("list", &models[1]),
    )
    .unwrap();
    fixture.answer(vec![
        (
            "main",
            workflow_calls(
                "w3",
                json!({"scriptPath": "other-model.js", "resumeFromRunId": first.run_id}),
            ),
        ),
        ("list the files", vec![Some(text("two files"))]),
        ("check them", vec![Some(text("fine again"))]),
    ]);
    let notice = fixture.workflow_turn("again").await;
    assert_eq!(fixture.seen.count("list the files"), 1);
    assert_eq!(fixture.seen.count("check them"), 1);
    assert!(
        notice.contains("<result>two files, fine again\n\n"),
        "{notice}"
    );
}

#[tokio::test]
async fn a_workflow_needs_a_script_a_path_or_a_name() {
    let fixture = fixture(vec![(
        "main",
        vec![
            Some(tool_call("w1", "Workflow", json!({}))),
            Some(tool_call(
                "w2",
                "Workflow",
                json!({"scriptPath": "/no/such/script.js"}),
            )),
            Some(text("done")),
        ],
    )]);
    fixture
        .session
        .prompt(vec![AgentMessage::user("main")])
        .await;
    let main = fixture.seen.of("main");
    let nothing = last_tool_result(&main[1].context);
    assert!(nothing.is_error);
    assert_eq!(
        texts(&nothing),
        [
            "Give the script to run, the scriptPath of a saved script, or the name of a saved workflow."
        ]
    );
    let missing = last_tool_result(&main[2].context);
    assert!(missing.is_error);
    // On Windows a path without a drive is on the session folder's drive.
    let given = Path::new("/no/such/script.js");
    let script = if given.is_absolute() {
        given.to_path_buf()
    } else {
        fixture.folder().join(given)
    };
    assert!(
        texts(&missing)[0].starts_with(&format!(
            "Could not read the workflow script {}: ",
            script.display()
        )),
        "{:?}",
        texts(&missing)
    );
    assert!(fixture.session.tasks().is_empty());
}

#[tokio::test]
async fn a_workflow_turn_still_says_the_user_asked_for_one() {
    let fixture = fixture(vec![(
        "main",
        vec![Some(text("ok")), Some(text("fine")), Some(text("again"))],
    )]);
    let session = &fixture.session;
    session
        .prompt_with_mode(vec![AgentMessage::user("main")], PromptMode::Workflow)
        .await;
    session
        .prompt(vec![AgentMessage::user("an ordinary one")])
        .await;
    session
        .prompt_with_mode(vec![AgentMessage::user("once more")], PromptMode::Workflow)
        .await;
    let opt_in = prompt_todo("Workflow.opt_in");
    let requests = fixture.seen.of("main");
    // It says so in a system message with the user's turn, the last
    // message before the answer, and not in the system prompt, which is
    // the same on every turn.
    let first = &requests[0].context;
    assert!(
        matches!(first.messages.last(), Some(super_ai::Message::System(said)) if said.content == opt_in)
    );
    assert_eq!(
        system_texts(first).len(),
        2,
        "the lists, then the confirmation"
    );
    for request in &requests {
        assert_eq!(request.context.system_prompt, first.system_prompt);
        assert!(!system_prompt(&fixture.seen, 0).contains(&opt_in));
    }
    // An ordinary turn brings none; the next workflow turn its own.
    let confirmations = |request: usize| {
        system_texts(&requests[request].context)
            .iter()
            .filter(|text| **text == opt_in)
            .count()
    };
    assert_eq!(confirmations(1), 1);
    assert!(matches!(
        requests[1].context.messages.last(),
        Some(super_ai::Message::User(_))
    ));
    assert_eq!(confirmations(2), 2);
    assert!(
        matches!(requests[2].context.messages.last(), Some(super_ai::Message::System(said)) if said.content == opt_in)
    );

    // The session history holds each as a message of the role `system`.
    let manager = session.manager.lock().unwrap();
    let kinds: Vec<String> = manager
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            crate::SessionEntry::Message {
                message: AgentMessage::System(system),
                ..
            } => Some(system.kind.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        ["session_lists", "workflow_opt_in", "workflow_opt_in"]
    );
    // And a stored session brings them back.
    let stored = SessionManager::open(manager.session_file().unwrap()).unwrap();
    let roles: Vec<&str> = stored
        .build_session_context()
        .messages
        .iter()
        .map(AgentMessage::role)
        .collect();
    assert_eq!(
        roles,
        [
            "user",
            "system",
            "system",
            "assistant",
            "user",
            "assistant",
            "user",
            "system",
            "assistant"
        ]
    );
}

/// A model that takes no system-role message inside a conversation gets
/// what the session says in the user role, at the end of the user's
/// message; the session history is the same.
#[tokio::test]
async fn a_model_without_system_messages_gets_them_as_a_user_role_notice() {
    let fixture = fixture(vec![("main", vec![Some(text("ok")), Some(text("fine"))])]);
    let session = &fixture.session;
    session.set_model(model_without_system_messages());
    session
        .prompt_with_mode(vec![AgentMessage::user("main")], PromptMode::Workflow)
        .await;
    let request = &fixture.seen.of("main")[0].context;
    assert!(system_texts(request).is_empty());
    assert_eq!(request.messages.len(), 1);
    let lists = format!(
        "{}\n\n{}",
        crate::agents::type_list_section(&session.agent_type_list()),
        crate::skills::skill_list_section(&crate::tools::skill::summaries(session)),
    );
    assert_eq!(
        user_text(&request.messages[0]).unwrap(),
        format!(
            "main\n\n<system-reminder>\n{lists}\n</system-reminder>\n\n<system-reminder>\n{}\n</system-reminder>",
            prompt_todo("Workflow.opt_in")
        )
    );
    // The history holds the user's message as typed and the two system
    // messages; a model that takes them gets them as such from then on.
    let roles: Vec<&str> = session
        .manager
        .lock()
        .unwrap()
        .build_session_context()
        .messages
        .iter()
        .map(AgentMessage::role)
        .collect();
    assert_eq!(roles, ["user", "system", "system", "assistant"]);
    session.set_model(model());
    session.prompt(vec![AgentMessage::user("next")]).await;
    let request = &fixture.seen.of("main")[1].context;
    assert_eq!(user_text(&request.messages[0]).as_deref(), Some("main"));
    assert_eq!(system_texts(request).len(), 2);
}

const LABELLED: &str = "export const meta = { name: 'labelled', description: 'Two labelled steps' }\n\
const a = await agent('look one', { label: 'Look' })\n\
const b = await agent('look two')\n\
return [a, b].join(' + ')\n";

#[tokio::test]
async fn a_workflows_agents_are_agents_of_the_session_for_storage_and_clients() {
    use crate::agents::AgentOrigin;
    let mut fixture = fixture(Vec::new());
    fixture.answer(vec![
        ("main", workflow_calls("w1", json!({"script": LABELLED}))),
        ("look one", vec![Some(text("one"))]),
        ("look two", vec![Some(text("two"))]),
    ]);
    // Hosts hear of the agents' sessions, so they mirror them.
    let heard = Arc::new(Mutex::new(Vec::<String>::new()));
    struct Heard(Arc<Mutex<Vec<String>>>);
    impl crate::agents::AgentObserver for Heard {
        fn agent_session(&self, agent_id: &str, _session: &Arc<AgentSession>) {
            self.0.lock().unwrap().push(agent_id.to_string());
        }
    }
    fixture
        .session
        .set_agent_observer(Some(Arc::new(Heard(heard.clone()))));
    fixture.workflow_turn("main").await;
    let run = fixture.latest_run();

    let registry = fixture.session.agent_registry().unwrap();
    let agents = registry.list();
    assert_eq!(agents.len(), 2, "{agents:?}");
    let origin = AgentOrigin::Workflow {
        run_id: run.run_id.clone(),
    };
    for agent in &agents {
        assert!(
            agent.id.starts_with('a') && agent.id.len() == 9,
            "{agent:?}"
        );
        assert_eq!(agent.origin, origin);
        assert_eq!(agent.agent_type, "workflow");
        assert_eq!(agent.status, TaskStatus::Completed);
        assert!(!agent.background);
        // Stored in the session's folder of agents by its id.
        assert_eq!(
            agent.session_file,
            Some(
                crate::session::manager::agents_dir(&fixture.session_file())
                    .join(format!("{}.jsonl", agent.id))
            )
        );
    }
    // Named by the script's label, else by its task name.
    assert_eq!(agents[0].name.as_deref(), Some("Look"));
    assert_eq!(agents[0].description, "Look");
    assert!(
        agents[1].description.starts_with("wf_"),
        "{}",
        agents[1].description
    );
    assert_eq!(
        serde_json::to_value(&agents[0]).unwrap()["origin"],
        json!({"kind": "workflow", "runId": run.run_id})
    );
    assert_eq!(
        *heard.lock().unwrap(),
        [agents[0].id.clone(), agents[1].id.clone()]
    );
    // Its transcript is the agent's session.
    let first = fixture.session.agent_at(&agents[0].id).unwrap();
    let messages = first
        .manager
        .lock()
        .unwrap()
        .build_session_context()
        .messages;
    assert!(
        matches!(&messages[0], AgentMessage::User(user) if user.content.as_text() == "look one")
    );

    // The model's ListAgents and SendMessage know the agents it started
    // only.
    let tools = crate::agents::tools::agent_tools(Arc::downgrade(&fixture.session));
    let tool = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap()
            .clone()
    };
    let listing = tool("ListAgents")
        .execute("l1", json!({}), CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(listing.details["agents"], json!([]));
    let refused = tool("SendMessage")
        .execute(
            "s1",
            json!({"to": agents[0].id, "message": "again"}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        format!("{refused:#}"),
        format!(
            "No agent of this session has the id or name '{}'; ListAgents lists them.",
            agents[0].id
        )
    );

    // The session loaded again rebuilds them.
    let loaded = session_on(
        SessionManager::open(&fixture.session_file()).unwrap(),
        fixture.folder(),
        settings(),
        &fixture.open,
        &fixture.entered,
    );
    let rebuilt = loaded.agent_registry().unwrap().list();
    assert_eq!(rebuilt.len(), 2);
    assert_eq!(rebuilt[0].id, agents[0].id);
    assert_eq!(rebuilt[0].name.as_deref(), Some("Look"));
    assert_eq!(rebuilt[0].origin, origin);
    assert_eq!(rebuilt[0].agent_type, "workflow");
    assert_eq!(rebuilt[0].status, TaskStatus::Completed);
    assert_eq!(rebuilt[1].id, agents[1].id);
    let read = loaded.agent_at(&agents[1].id).unwrap();
    assert_eq!(
        read.manager
            .lock()
            .unwrap()
            .build_session_context()
            .messages
            .len(),
        2
    );
}
