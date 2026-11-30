//! Interactive mode: transcript + editor + footer over the differential
//! renderer, with slash commands, queueing, and pickers.

use crate::args::Args;
use crate::file_search::{FileSearchMatch, FileSearchQuery, FileSearchResult, FileSearchService};
use crate::job_ui::{self, JobView, JobViewAction};
use crate::remote::{RemoteControl, RemoteEvent};
use crate::session_sources::{self, SessionRecord, SessionSource};
use crate::setup::{Startup, build_startup, reload_runtime};
use crate::slash_commands;
use crate::task_ui::{self, TaskView, TaskViewAction};
use crate::workflow_ui::{self, ViewAction, WorkflowView};
use anyhow::{Context as _, Result};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use super_agent::{AgentEvent, AgentMessage};
use super_ai::{AssistantEvent, ContentBlock, StopReason, ThinkingLevel, Transport};
use super_coding::session_runner::{PromptMode, SessionEvent};
use super_coding::settings::{
    CompactionMode, MermaidRendering, Mode, QueueMode, ReasoningEffortMode,
};
use super_coding::workflows::workflow_trigger;
use super_remote::{RemoteNotice, SessionState};
use super_sdk::{ApprovalChoice, ApprovalKind, ApprovalRequest, SessionNotice};
use super_tui::{
    Action, Component, DiffRenderer, Editor, EditorSubmission, InputDecoder, InputEvent, Key,
    KeyEvent, Keybindings, MarkdownRenderer, MermaidMode, SelectItem, SelectList,
    StreamingMarkdownCache, Terminal, Theme,
};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The TUI on a session the SUPER daemon runs.
#[cfg(unix)]
mod attached;
/// One rendering for a command, wherever it was typed.
mod commands;
mod remote_handover;
mod sessions_ui;

/// One rendered transcript cell.
enum Cell {
    User(String),
    AssistantStreaming(String),
    AssistantFinal(String),
    Thinking(String),
    ToolCall {
        /// The id of the call, which its updates and its result name.
        id: String,
        title: String,
        output: String,
        is_error: bool,
        done: bool,
    },
    Notice(String),
    /// The line of a quiet tick: a wake-up or a loop's round whose wake-up
    /// the model marked as `noop`. `count` consecutive quiet ticks are
    /// folded into it ([`push_background_cell`]).
    NoopTick {
        line: String,
        count: u32,
    },
    ReasoningEffort {
        level: ThinkingLevel,
        generations: u8,
    },
    Error(String),
    BashExecution {
        command: String,
        output: String,
        exclude_from_context: bool,
    },
}

struct CachedCellLines {
    width: usize,
    key: u64,
    lines: Vec<String>,
    streaming: Option<StreamingMarkdownCache>,
}

struct App {
    theme: Theme,
    md: MarkdownRenderer,
    cells: Vec<Cell>,
    cell_render_cache: Vec<Option<CachedCellLines>>,
    editor: Editor,
    voice_mode: VoiceMode,
    voice_preview: Option<String>,
    recording: Option<crate::voice::Recording>,
    voice_busy: bool,
    voice_generation: u64,
    keybindings: Keybindings,
    startup_lines: Vec<String>,
    queue_note: Option<String>,
    working: bool,
    compacting: bool,
    spinner_frame: usize,
    session_title: Option<String>,
    terminal_title_dirty: bool,
    title_generation_pending: bool,
    picker: Option<Picker>,
    model_catalog: Option<Arc<super_ai::Registry>>,
    /// The SUPER platform models after the last refresh, sign-in, or
    /// sign-out. Applied to every catalog the pickers build.
    platform_models: Option<Vec<super_ai::Model>>,
    command_menu: Option<CommandCompletion>,
    file_menu: Option<FileCompletion>,
    file_search_request: Option<u64>,
    file_search_pending: bool,
    secret_prompt: Option<SecretPrompt>,
    command_status: Option<String>,
    command_cancel: Option<CancellationToken>,
    ctrl_c_armed: bool,
    escape_armed: bool,
    hide_thinking: bool,
    expand_tools: bool,
    mermaid_mode: MermaidMode,
    git_branch: Option<String>,
    btw_panel: Option<BtwPanel>,
    btw_request_id: u64,
    recap: Option<String>,
    recap_loading: bool,
    recap_automatic: bool,
    recap_cancel: Option<CancellationToken>,
    recap_request_id: u64,
    last_user_activity: Instant,
    idle_recap_armed: bool,
    mcp_manager: Option<super_mcp::McpManager>,
    mcp_servers: Vec<McpPanelServer>,
    mcp_config_paths: Option<super_mcp::config::ConfigPaths>,
    webmcp_manager: super_webmcp::WebMcpManager,
    /// The open `/workflows` progress view, if any.
    workflow_view: Option<WorkflowView>,
    /// The open `/jobs` loop and autoresearch view, if any.
    job_view: Option<JobView>,
    /// The open `/tasks` view of the background tasks, if any.
    task_view: Option<TaskView>,
    /// Bumped whenever a workflow run changes, so the frame is marked dirty.
    workflow_version: u64,
    /// Runtime-verified workflow results waiting for the end of this turn.
    workflow_outcomes: Vec<String>,
    /// `/accounts add` in progress: provider and optional label. The next
    /// successful login for that provider becomes a new pooled account.
    pending_account_add: Option<(String, Option<String>)>,
    /// The SDK view of this session, shared with remote controllers.
    sdk: Option<Arc<super_sdk::Session>>,
    /// Mirrors the session to the SUPER platform while signed in.
    remote: Option<RemoteControl>,
    /// Whether a `super` sign-in existed at startup; drives the footer label.
    remote_signed_in: bool,
    /// The picker question remote controllers may answer too.
    open_approval: Option<OpenApproval>,
    /// The question whether to keep or remove the worktree the session works
    /// in was answered: quitting goes ahead.
    worktree_settled: bool,
    /// A remote controller answered the question at quitting; the terminal
    /// quits.
    quit_requested: bool,
    /// What leaving the worktree did, printed once the terminal is restored.
    exit_note: Option<String>,
    /// What the session state last sent to the registry was built from.
    remote_record_key: Option<RemoteRecordKey>,
    /// Flags and settings allow mirroring; a sign-in turns it on.
    remote_allowed: bool,
    /// For work started from a command event, such as a sign-in that turns
    /// remote control on.
    command_tx: Option<mpsc::UnboundedSender<CommandEvent>>,
    /// `/remote` handing this session to the SUPER daemon.
    handover: remote_handover::State,
    /// The `/sessions` picker.
    sessions: sessions_ui::State,
    /// Set while the session runs in the SUPER daemon.
    #[cfg(unix)]
    attached: Option<attached::Attached>,
}

type RemoteRecordKey = (
    SessionState,
    Option<&'static str>,
    usize,
    String,
    ThinkingLevel,
    Option<String>,
);

/// A question registered with the SDK so every surface can answer it.
struct OpenApproval {
    id: String,
    kind: ApprovalKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoiceMode {
    Off,
    Hold,
    Tap,
}

impl VoiceMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "" | "hold" => Some(Self::Hold),
            "tap" => Some(Self::Tap),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

struct BtwPanel {
    request_id: u64,
    question: String,
    answer: Option<String>,
    error: Option<String>,
    cancel: Option<CancellationToken>,
}

enum PickerKind {
    Model(Vec<super_ai::Model>),
    Thinking,
    ScopedModels,
    Session(Vec<SessionRecord>, bool),
    Tree,
    TreeSummary(String),
    Fork,
    LoginProviders(Vec<String>),
    LoginMethods(String, Vec<LoginChoice>),
    Logout(Vec<String>),
    /// Providers for `/accounts`; the action decides what selecting one does.
    AccountProviders(Vec<String>, AccountAction),
    /// One provider's accounts. `ADD_ACCOUNT` selects the add row.
    Accounts(String, AccountAction),
    /// Use or remove one account (zero-based index).
    AccountActions(String, usize),
    Settings,
    Trust,
    ImportConfirm(PathBuf),
    Llama(Vec<LlamaModel>),
    McpServers,
    McpActions(String, Vec<McpPanelAction>),
    McpTools(String),
    /// Approve a workflow before it starts. The sender carries the answer back
    /// to the tool call that is waiting on it.
    WorkflowApproval(
        Box<super_coding::workflows::WorkflowPlan>,
        Option<tokio::sync::oneshot::Sender<super_coding::workflows::ApprovalDecision>>,
    ),
    /// Pick which run to open in the progress view.
    WorkflowRuns(Vec<super_coding::workflows::RunId>),
    /// Pick where to save a run's script.
    WorkflowSaveLocation(super_coding::workflows::RunId),
    /// Keep or remove the worktree the session works in, before quitting.
    WorktreeExit,
    /// A question of the SUPER daemon, or what to do once it is gone.
    #[cfg(unix)]
    Attached(attached::AttachedPicker),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountAction {
    Manage,
    Add,
    Use,
    Remove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpPanelState {
    Checking,
    Connected,
    NeedsAuthentication,
    Failed,
    Disabled,
}

#[derive(Debug, Clone)]
struct McpPanelServer {
    name: String,
    entry: super_mcp::ServerEntry,
    state: McpPanelState,
    tools: Vec<super_mcp::CachedTool>,
    authenticated: bool,
    source: String,
    scope: super_mcp::config::ConfigScope,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpPanelAction {
    ViewTools,
    Authenticate,
    ClearAuthentication,
    Reconnect,
    ToggleDisabled,
}

struct Picker {
    kind: PickerKind,
    list: SelectList,
}

struct PickerSelection {
    kind: PickerKind,
    value: usize,
    filter: String,
}

struct CommandCompletion {
    list: SelectList,
    replacements: Vec<CompletionReplacement>,
}

#[derive(Clone)]
enum CompletionReplacement {
    CommandName(String),
    CommandArgument {
        command: String,
        value: String,
    },
    Skill {
        prefix: String,
        sigil: char,
        name: String,
    },
}

struct FileCompletion {
    prefix: String,
    list: SelectList,
    values: Vec<FileSearchMatch>,
}

struct SecretPrompt {
    kind: SecretPromptKind,
    value: String,
}

enum SecretPromptKind {
    ApiKey(String),
    ProviderConfig(String),
    Llama,
    AnthropicManual(super_ai::auth::anthropic::PendingAuthorization),
    OpenRouterManual(super_ai::auth::openrouter::PendingAuthorization),
    GitHubEnterpriseDomain,
    GoogleApplicationDefault,
    AwsProfile,
    TreeLabel(String),
    BranchSummary(String),
    SessionRename(PathBuf),
    /// Name to save a workflow run's script under.
    WorkflowName(
        super_coding::workflows::RunId,
        super_coding::workflows::SaveLocation,
    ),
}

enum LoginChoice {
    Method(super_ai::auth::LoginMethod),
    External(super_ai::auth::external::ExternalCredentialSource),
}

struct InteractiveResources {
    settings: super_coding::Settings,
    skills: Vec<super_coding::skills::Skill>,
    prompt_templates: Vec<super_coding::prompts::PromptTemplate>,
    context_file_paths: Vec<PathBuf>,
    enabled_models: Vec<super_ai::Model>,
    /// Workflows saved on disk, each of which is a slash command.
    saved_workflows: Vec<super_coding::workflows::SavedWorkflow>,
    /// Every selectable theme: the built-ins plus discovered theme files.
    themes: Vec<Theme>,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct LlamaModel {
    id: String,
    status: LlamaStatus,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct LlamaStatus {
    value: String,
}

enum CommandEvent {
    /// Something happened through the SDK surface: a remote command ran or
    /// an approval was answered.
    Remote(SessionNotice),
    /// The remote transport changed.
    RemoteEvent(RemoteEvent),
    /// The SUPER daemon, for a TUI attached to it.
    #[cfg(unix)]
    Attached(attached::Update),
    BrowserLoginUrl {
        url: String,
        opened: bool,
    },
    BrowserLoginFinished {
        provider: String,
        result: std::result::Result<(), String>,
    },
    DeviceLoginNotice {
        provider: String,
        url: String,
        code: String,
        opened: bool,
    },
    /// The SUPER platform device flow finished.
    PlatformSignIn(std::result::Result<crate::platform::SignInSummary, String>),
    /// The SUPER model catalog was refreshed from the platform.
    PlatformModels(std::result::Result<Vec<super_ai::Model>, String>),
    /// `/logout super` finished.
    PlatformSignOut(std::result::Result<crate::platform::SignOut, String>),
    ModelCatalog {
        result: std::result::Result<Arc<super_ai::Registry>, String>,
        pattern: Option<String>,
    },
    LlamaModels(std::result::Result<Vec<LlamaModel>, String>),
    LlamaActionFinished(std::result::Result<String, String>),
    ShellOutput(String),
    ShellFinished(std::result::Result<ShellRunResult, String>),
    ShareFinished(std::result::Result<String, String>),
    UpdateFinished(std::result::Result<i32, String>),
    TreeNavigationFinished(std::result::Result<super_coding::TreeNavigationOutcome, String>),
    BtwFinished {
        request_id: u64,
        result: std::result::Result<super_coding::EphemeralResponse, String>,
    },
    RecapFinished {
        request_id: u64,
        automatic: bool,
        result: std::result::Result<super_coding::EphemeralResponse, String>,
    },
    SessionTitleFinished {
        session_id: String,
        result: std::result::Result<String, String>,
    },
    McpServerChecked(Box<McpPanelServer>),
    McpLoginUrl {
        name: String,
        url: String,
        opened: bool,
    },
    McpActionFinished {
        name: String,
        action: String,
        result: std::result::Result<String, String>,
    },
    WebMcpFinished(std::result::Result<WebMcpCommandResult, String>),
    /// A workflow is waiting for the user to approve it before it starts.
    WorkflowApproval {
        plan: Box<super_coding::workflows::WorkflowPlan>,
        reply: tokio::sync::oneshot::Sender<super_coding::workflows::ApprovalDecision>,
    },
    /// A saved workflow, started from its slash command, has finished.
    WorkflowFinished {
        name: String,
        result: std::result::Result<String, String>,
    },
    /// A saved workflow passed its cost prompt and is ready to show.
    WorkflowStarted(Arc<super_coding::workflows::RunRecord>),
    /// A saved workflow was cancelled before it made a run record.
    WorkflowCancelled,
    VoiceFinished {
        generation: u64,
        result: std::result::Result<String, String>,
    },
    VoicePreview {
        generation: u64,
        text: String,
    },
    /// `/remote` made progress handing the session to the daemon. Without
    /// a Unix socket nothing gets that far.
    #[cfg_attr(not(unix), allow(dead_code))]
    Handover(remote_handover::Progress),
    /// A `/sessions` request came back. Without a Unix socket none is made.
    #[cfg_attr(not(unix), allow(dead_code))]
    Sessions(sessions_ui::Event),
}

enum WebMcpCommandResult {
    Connected,
    Listed(Vec<super_webmcp::WebMcpToolInfo>),
    Disconnected,
}

#[derive(Debug)]
struct ShellRunResult {
    command: String,
    output: String,
    exit_code: Option<i32>,
    cancelled: bool,
    truncated: bool,
    exclude_from_context: bool,
}

/// The running indicator: the brand diamond turning, the same sequence the app shows.
const SPINNER: &[&str] = &["♦", "♢", "⬥", "⬘", "⬗", "⬙", "⬖", "⬥"];
const AUTO_RECAP_IDLE: Duration = Duration::from_secs(5 * 60);
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(33);
#[cfg(not(unix))]
const RESIZE_POLL_INTERVAL: Duration = Duration::from_millis(25);
const RESIZE_SETTLE_DELAY: Duration = Duration::from_millis(75);
const MAX_READY_EVENTS_PER_TICK: usize = 256;

#[derive(Debug)]
struct ResizeState {
    accepted: (usize, usize),
    observed: (usize, usize),
    settle_at: Option<Instant>,
    recheck_at: Option<Instant>,
}

impl ResizeState {
    fn new(size: (usize, usize)) -> Self {
        Self {
            accepted: size,
            observed: size,
            settle_at: None,
            recheck_at: None,
        }
    }

    fn observe(&mut self, size: (usize, usize), now: Instant) {
        if size != self.observed {
            self.observed = size;
            self.settle_at = Some(now + RESIZE_SETTLE_DELAY);
            self.recheck_at = None;
        }
    }

    fn settle(&mut self, now: Instant) -> bool {
        if self.settle_at.is_none_or(|deadline| now < deadline) {
            return false;
        }
        self.settle_at = None;
        if self.accepted == self.observed {
            return false;
        }
        self.accepted = self.observed;
        self.recheck_at = Some(now + RESIZE_SETTLE_DELAY);
        true
    }

    fn recheck(&mut self, size: (usize, usize), now: Instant) {
        if self.recheck_at.is_some_and(|deadline| now >= deadline) {
            self.recheck_at = None;
            self.observe(size, now);
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.settle_at.or(self.recheck_at)
    }

    fn pending(&self) -> bool {
        self.settle_at.is_some()
    }
}

fn resize_notifications(initial_size: (usize, usize)) -> mpsc::UnboundedReceiver<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    #[cfg(unix)]
    tokio::spawn(async move {
        let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
        else {
            return;
        };
        while signal.recv().await.is_some() {
            if tx.send(()).is_err() {
                break;
            }
        }
    });
    #[cfg(not(unix))]
    tokio::spawn(async move {
        let mut observed = initial_size;
        let mut ticker = tokio::time::interval(RESIZE_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let size = Terminal::size();
            if size != observed {
                observed = size;
                if tx.send(()).is_err() {
                    break;
                }
            }
        }
    });
    let _ = initial_size;
    rx
}

#[derive(Debug, PartialEq, Eq)]
enum CommandMenuAction {
    Handled,
    Submit(EditorSubmission),
}

impl App {
    /// ` · ♦ remote` while mirrored, ` · ♦ local` while signed in but not
    /// mirrored, nothing while signed out.
    fn remote_label(&self) -> String {
        #[cfg(unix)]
        if let Some(attached) = &self.attached {
            return attached::footer_label(attached);
        }
        match &self.remote {
            Some(remote) => format!(
                " · {}",
                crate::remote::footer_label(
                    remote.status(),
                    remote.is_held(),
                    remote.is_starting()
                )
            ),
            None if self.remote_signed_in => " · ♦ local".to_string(),
            None => String::new(),
        }
    }

    fn render(&mut self, width: usize, session: &Arc<super_coding::AgentSession>) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        lines.extend(self.startup_lines.iter().cloned());

        // The progress view takes the place of the transcript while it is open.
        // It needs the height, and `esc` brings the transcript straight back.
        if let Some(view) = &mut self.workflow_view {
            let theme = self.theme.clone();
            lines.push(String::new());
            lines.extend(view.render(width, &theme));
            lines.push(String::new());
            lines.extend(self.editor.render(width));
            lines.extend(self.footer(width, session));
            return lines;
        }

        if let Some(view) = &mut self.job_view {
            lines.push(String::new());
            lines.extend(view.render(width, &self.theme));
            lines.push(String::new());
            lines.extend(self.footer(width, session));
            return lines;
        }

        if let Some(view) = &mut self.task_view {
            lines.push(String::new());
            lines.extend(view.render(width, &self.theme, session));
            lines.push(String::new());
            lines.extend(self.footer(width, session));
            return lines;
        }

        if self.cell_render_cache.len() < self.cells.len() {
            self.cell_render_cache
                .resize_with(self.cells.len(), || None);
        } else {
            self.cell_render_cache.truncate(self.cells.len());
        }

        for (cell_index, cell) in self.cells.iter().enumerate() {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            let key = cell_render_key(
                cell,
                self.hide_thinking,
                self.expand_tools,
                self.mermaid_mode,
            );
            if let Some(cached) = self.cell_render_cache[cell_index].as_ref()
                && cached.width == width
                && cached.key == key
            {
                lines.extend(cached.lines.iter().cloned());
                continue;
            }
            if let Cell::AssistantStreaming(text) = cell {
                let mut streaming = self.cell_render_cache[cell_index]
                    .take()
                    .and_then(|cached| cached.streaming)
                    .unwrap_or_default();
                let rendered = streaming.render(&self.md, text, width, self.mermaid_mode);
                lines.extend(rendered.iter().cloned());
                self.cell_render_cache[cell_index] = Some(CachedCellLines {
                    width,
                    key,
                    lines: rendered,
                    streaming: Some(streaming),
                });
                continue;
            }
            let cell_start = lines.len();
            match cell {
                Cell::User(text) => {
                    for l in super_tui::text::wrap_text(text, width.saturating_sub(2)) {
                        lines.push(format!(
                            "{}{}\x1b[49m",
                            self.theme.color("userMessageBg").bg_code(),
                            super_tui::text::fit_to_width(&format!(" {l}"), width)
                        ));
                    }
                }
                Cell::AssistantStreaming(text) => {
                    unreachable!("streaming assistant cells use their incremental cache: {text}")
                }
                Cell::AssistantFinal(text) => {
                    lines.extend(
                        self.md
                            .render_with_state(text, width, false, self.mermaid_mode),
                    )
                }
                Cell::Thinking(text) => {
                    if !self.hide_thinking {
                        for l in super_tui::text::wrap_text(text, width.saturating_sub(2)) {
                            lines.push(
                                self.theme
                                    .fg("thinkingText", &self.theme.italic(&format!("  {l}"))),
                            );
                        }
                    }
                }
                Cell::ToolCall {
                    title,
                    output,
                    is_error,
                    done,
                    ..
                } => {
                    let marker = if !*done {
                        self.theme.fg("warning", "●")
                    } else if *is_error {
                        self.theme.fg("error", "●")
                    } else {
                        self.theme.fg("success", "●")
                    };
                    lines.push(format!(
                        "{marker} {}",
                        self.theme.fg("toolTitle", &self.theme.bold(title))
                    ));
                    let max_lines = if self.expand_tools { usize::MAX } else { 6 };
                    let all: Vec<&str> = output.lines().collect();
                    let shown = all.len().min(max_lines);
                    for l in &all[..shown] {
                        lines.push(self.theme.fg(
                            "toolOutput",
                            &format!(
                                "  {}",
                                super_tui::text::truncate_to_width(l, width.saturating_sub(2))
                            ),
                        ));
                    }
                    if all.len() > shown {
                        lines.push(self.theme.fg(
                            "dim",
                            &format!("  … {} more lines (ctrl+r expands)", all.len() - shown),
                        ));
                    }
                }
                Cell::Notice(text) => {
                    for source_line in text.lines() {
                        for line in super_tui::text::wrap_text(source_line, width) {
                            lines.push(self.theme.fg("muted", &line));
                        }
                    }
                }
                Cell::NoopTick { line, count } => {
                    let text = task_ui::noop_line(line, *count);
                    for source_line in text.lines() {
                        for line in super_tui::text::wrap_text(source_line, width) {
                            lines.push(self.theme.fg("muted", &line));
                        }
                    }
                }
                Cell::ReasoningEffort { level, generations } => {
                    let message = format!(
                        "◆ Jev changed reasoning to {} for {generations} generation{}",
                        level.as_str(),
                        if *generations == 1 { "" } else { "s" }
                    );
                    for line in super_tui::text::wrap_text(&message, width) {
                        lines.push(self.theme.fg(thinking_color_token(*level), &line));
                    }
                }
                Cell::Error(text) => {
                    for l in super_tui::text::wrap_text(text, width.saturating_sub(2)) {
                        lines.push(self.theme.fg("error", &format!("✗ {l}")));
                    }
                }
                Cell::BashExecution {
                    command,
                    output,
                    exclude_from_context,
                } => {
                    let marker = if *exclude_from_context { "!!" } else { "!" };
                    lines.push(self.theme.fg("success", &format!("{marker} {command}")));
                    for l in output.lines().take(20) {
                        lines.push(self.theme.fg(
                            "toolOutput",
                            &format!(
                                "  {}",
                                super_tui::text::truncate_to_width(l, width.saturating_sub(2))
                            ),
                        ));
                    }
                }
            }
            self.cell_render_cache[cell_index] = Some(CachedCellLines {
                width,
                key,
                lines: lines[cell_start..].to_vec(),
                streaming: None,
            });
        }

        lines.push(String::new());
        if self.working {
            let spin = SPINNER[self.spinner_frame % SPINNER.len()];
            lines.push(self.theme.fg(
                "accent",
                &format!("{spin} working… (esc or ctrl+c to cancel)"),
            ));
        }
        if let Some(status) = &self.command_status {
            let spin = SPINNER[self.spinner_frame % SPINNER.len()];
            lines.push(self.theme.fg(
                "accent",
                &format!("{spin} {status} (esc or ctrl+c to cancel)"),
            ));
        }
        if let Some(note) = &self.queue_note {
            lines.push(self.theme.fg("muted", note));
        }
        if let Some(run) = session.workflows().and_then(|runtime| runtime.active()) {
            let spin = SPINNER[self.spinner_frame % SPINNER.len()];
            let warn_over = session
                .settings()
                .workflows
                .effective_size()
                .target_agents();
            lines.push(workflow_ui::progress_line(
                &run.snapshot(),
                &run.name,
                spin,
                warn_over,
                &self.theme,
            ));
        }
        if let Some(runtime) = session.iterative_jobs()
            && runtime.active_count() > 0
        {
            lines.push(job_ui::progress_line(&runtime, &self.theme, width));
        }
        if let Some(line) = task_ui::progress_line(
            session,
            &self.theme,
            width,
            self.keybindings.key_for(Action::StopBackgroundTasks),
        ) {
            lines.push(line);
        }
        if let Some(recap) = &self.recap {
            lines.push(self.theme.fg("muted", &format!("※ recap: {recap}")));
        } else if self.recap_loading {
            let spin = SPINNER[self.spinner_frame % SPINNER.len()];
            lines.push(self.theme.fg("muted", &format!("{spin} creating recap...")));
        }

        if let Some(panel) = &self.btw_panel {
            lines.push(self.theme.fg("accent", &self.theme.bold("BTW")));
            for line in super_tui::text::wrap_text(&panel.question, width.saturating_sub(2)) {
                lines.push(self.theme.fg("muted", &format!("  {line}")));
            }
            if let Some(answer) = &panel.answer {
                lines.push(String::new());
                lines.extend(self.md.render(answer, width));
                lines.push(self.theme.fg("dim", "esc or enter closes"));
            } else if let Some(error) = &panel.error {
                lines.push(self.theme.fg("error", &format!("✗ {error}")));
                lines.push(self.theme.fg("dim", "esc or enter closes"));
            } else {
                let spin = SPINNER[self.spinner_frame % SPINNER.len()];
                lines.push(self.theme.fg("accent", &format!("{spin} answering...")));
                lines.push(self.theme.fg("dim", "esc cancels"));
            }
        } else if let Some(prompt) = &self.secret_prompt {
            let title = match &prompt.kind {
                SecretPromptKind::ApiKey(provider) => format!("API key for {provider}"),
                SecretPromptKind::ProviderConfig(provider) => match provider.as_str() {
                    "google-vertex" => "Google API_KEY|PROJECT|LOCATION".into(),
                    "cloudflare-workers-ai" => "Cloudflare API_TOKEN|ACCOUNT_ID".into(),
                    "cloudflare-ai-gateway" => "Cloudflare API_KEY|ACCOUNT_ID|GATEWAY_ID".into(),
                    "databricks-unity-gateway" => "Databricks TOKEN|WORKSPACE_URL".into(),
                    "snowflake-cortex" => "Snowflake PAT|ACCOUNT_OR_GATEWAY_URL".into(),
                    _ => format!("Authentication values for {provider}"),
                },
                SecretPromptKind::Llama => "llama.cpp router URL, or URL|API_KEY".into(),
                SecretPromptKind::AnthropicManual(_) => {
                    "Paste the Anthropic callback URL or authorization code".into()
                }
                SecretPromptKind::OpenRouterManual(_) => {
                    "Paste the OpenRouter callback URL or authorization code".into()
                }
                SecretPromptKind::GitHubEnterpriseDomain => {
                    "GitHub Enterprise domain (blank for github.com)".into()
                }
                SecretPromptKind::GoogleApplicationDefault => {
                    "Google PROJECT|LOCATION for Application Default Credentials".into()
                }
                SecretPromptKind::AwsProfile => "AWS PROFILE|REGION".into(),
                SecretPromptKind::TreeLabel(_) => "Label for the selected tree entry".into(),
                SecretPromptKind::BranchSummary(_) => "Custom branch summary instructions".into(),
                SecretPromptKind::SessionRename(_) => "New session name".into(),
                SecretPromptKind::WorkflowName(_, location) => format!(
                    "Save the workflow as (lower-case, dashes): {}",
                    match location {
                        super_coding::workflows::SaveLocation::Project => ".super/workflows/",
                        super_coding::workflows::SaveLocation::Personal =>
                            "~/.super/agent/workflows/",
                    }
                ),
            };
            lines.push(self.theme.fg("accent", &self.theme.bold(&title)));
            if matches!(
                &prompt.kind,
                SecretPromptKind::ApiKey(_)
                    | SecretPromptKind::ProviderConfig(_)
                    | SecretPromptKind::Llama
                    | SecretPromptKind::AnthropicManual(_)
                    | SecretPromptKind::OpenRouterManual(_)
            ) {
                lines.push("•".repeat(prompt.value.chars().count()));
            } else {
                lines.push(prompt.value.clone());
            }
            lines.push(self.theme.fg("dim", "enter save · esc cancel"));
        } else if sessions_ui::is_open(&self.sessions) {
            lines.extend(sessions_ui::render(&mut self.sessions, width, &self.theme));
        } else if let Some(picker) = &mut self.picker {
            if let PickerKind::McpActions(name, _) = &picker.kind
                && let Some(server) = self.mcp_servers.iter().find(|server| &server.name == name)
            {
                lines.extend(mcp_server_intro(&self.theme, server, width));
            }
            lines.extend(picker.list.render(width));
            if matches!(picker.kind, PickerKind::McpServers) {
                lines.push(
                    self.theme
                        .fg("dim", "↑/↓ navigate · enter inspect · esc close"),
                );
            } else if matches!(
                picker.kind,
                PickerKind::McpActions(_, _) | PickerKind::McpTools(_)
            ) {
                lines.push(
                    self.theme
                        .fg("dim", "↑/↓ navigate · enter select · esc back"),
                );
            }
        } else {
            lines.extend(self.editor.render(width));
            if let Some(preview) = &self.voice_preview {
                lines.push(self.theme.fg(
                    "dim",
                    &format!(
                        "  🎤 {}",
                        super_tui::text::truncate_to_width(preview, width.saturating_sub(5))
                    ),
                ));
            }
            if let Some(menu) = &mut self.command_menu {
                lines.extend(menu.list.render_compact(width, ""));
            } else if let Some(menu) = &mut self.file_menu {
                lines.extend(menu.list.render_compact(width, ""));
                if self.file_search_pending {
                    lines.push(self.theme.fg("dim", "  Searching files..."));
                }
            } else if self.file_search_pending {
                lines.push(self.theme.fg("dim", "  Indexing files..."));
            }
            lines.extend(self.footer(width, session));
        }
        lines
    }

    fn footer(&self, width: usize, session: &Arc<super_coding::AgentSession>) -> Vec<String> {
        let model = session.model();
        let totals = session.totals();
        let (used, window) = session.context_usage();
        let pct = if window > 0 {
            (used as f64 / window as f64 * 100.0).min(100.0)
        } else {
            0.0
        };
        let manager = session.manager.lock().unwrap();
        let name = manager
            .session_name()
            .map(|name| format!(" • {name}"))
            .unwrap_or_default();
        let thinking = if model.reasoning {
            format!(" · thinking {}", session.thinking_level().as_str())
        } else {
            String::new()
        };
        let branch = self
            .git_branch
            .as_deref()
            .map(|branch| format!(" ({branch})"))
            .unwrap_or_default();
        let path = format!(
            "{}{branch}{name}",
            shorten_path(&manager.cwd().display().to_string())
        );
        drop(manager);
        let left = format!(
            "↑{} ↓{} R{} W{} · {pct:.1}% ctx · {} · ${:.3}",
            format_tokens(totals.input),
            format_tokens(totals.output),
            format_tokens(totals.cache_read),
            format_tokens(totals.cache_write),
            crate::cache::usage_rate(&totals)
                .map(|rate| format!("{rate:.1}% cache"))
                .unwrap_or_else(|| "n/a cache".into()),
            totals.cost.total,
        );
        let voice = match self.voice_mode {
            VoiceMode::Off => "".to_owned(),
            VoiceMode::Hold => " · voice hold".to_owned(),
            VoiceMode::Tap => " · voice tap".to_owned(),
        };
        let accounts = account_indicator(session.registry().credential_provider(&model.provider));
        let remote = self.remote_label();
        let right = format!(
            "({}) {}{thinking}{accounts}{voice}{remote}",
            model.provider, model.id
        );
        let left_width = super_tui::text::display_width(&left);
        let right_width = super_tui::text::display_width(&right);
        let stats = if left_width + right_width + 2 <= width {
            format!(
                "{left}{}{right}",
                " ".repeat(width - left_width - right_width)
            )
        } else {
            let available = width.saturating_sub(left_width + 2);
            if available > 0 {
                let right = super_tui::text::truncate_to_width(&right, available);
                let padding =
                    width.saturating_sub(left_width + super_tui::text::display_width(&right));
                format!("{left}{}{right}", " ".repeat(padding))
            } else {
                super_tui::text::truncate_to_width(&left, width)
            }
        };
        vec![
            self.theme
                .fg("dim", &super_tui::text::truncate_to_width(&path, width)),
            self.theme.fg("dim", &stats),
        ]
    }

    fn apply_theme(&mut self, theme: Theme) {
        self.theme = theme.clone();
        let code_indent = self.md.code_indent.clone();
        self.md = MarkdownRenderer::new(theme.clone());
        self.md.code_indent = code_indent;
        self.editor.set_theme(theme);
        self.cell_render_cache.clear();
    }
}

fn cell_render_key(
    cell: &Cell,
    hide_thinking: bool,
    expand_tools: bool,
    mermaid_mode: MermaidMode,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(cell).hash(&mut hasher);
    hide_thinking.hash(&mut hasher);
    expand_tools.hash(&mut hasher);
    (mermaid_mode as u8).hash(&mut hasher);
    match cell {
        Cell::User(text)
        | Cell::AssistantStreaming(text)
        | Cell::AssistantFinal(text)
        | Cell::Thinking(text)
        | Cell::Notice(text)
        | Cell::Error(text) => text.hash(&mut hasher),
        Cell::NoopTick { line, count } => {
            line.hash(&mut hasher);
            count.hash(&mut hasher);
        }
        Cell::ReasoningEffort { level, generations } => {
            (*level as u8).hash(&mut hasher);
            generations.hash(&mut hasher);
        }
        Cell::ToolCall {
            title,
            output,
            is_error,
            done,
            ..
        } => {
            title.hash(&mut hasher);
            output.hash(&mut hasher);
            is_error.hash(&mut hasher);
            done.hash(&mut hasher);
        }
        Cell::BashExecution {
            command,
            output,
            exclude_from_context,
        } => {
            command.hash(&mut hasher);
            output.hash(&mut hasher);
            exclude_from_context.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn format_tokens(tokens: u64) -> String {
    match tokens {
        0..=999 => tokens.to_string(),
        1_000..=9_999 => format!("{:.1}k", tokens as f64 / 1_000.0),
        10_000..=999_999 => format!("{}k", tokens / 1_000),
        1_000_000..=9_999_999 => format!("{:.1}M", tokens as f64 / 1_000_000.0),
        _ => format!("{}M", tokens / 1_000_000),
    }
}

fn shorten_path(path: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let path_value = Path::new(path);
        if let Ok(rest) = path_value.strip_prefix(&home) {
            if rest.as_os_str().is_empty() {
                return "~".into();
            }
            return format!("~/{}", rest.display());
        }
    }
    path.to_string()
}

fn read_git_branch(cwd: &Path) -> Option<String> {
    for directory in cwd.ancestors() {
        let dot_git = directory.join(".git");
        let git_dir = if dot_git.is_dir() {
            dot_git
        } else if dot_git.is_file() {
            let pointer = std::fs::read_to_string(&dot_git).ok()?;
            let target = pointer.trim().strip_prefix("gitdir:")?.trim();
            let target = PathBuf::from(target);
            if target.is_absolute() {
                target
            } else {
                directory.join(target)
            }
        } else {
            continue;
        };
        let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
        return head
            .trim()
            .strip_prefix("ref: refs/heads/")
            .map(str::to_string);
    }
    None
}

fn refresh_git_branch(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    // In a worktree the footer shows the worktree's branch.
    app.git_branch = read_git_branch(&session.working_folder());
}

fn mermaid_mode(setting: MermaidRendering) -> MermaidMode {
    match setting {
        MermaidRendering::Off => MermaidMode::Off,
        MermaidRendering::Final => MermaidMode::Final,
        MermaidRendering::Streaming => MermaidMode::Streaming,
    }
}

fn should_start_idle_recap(app: &App, settings: &super_coding::Settings, now: Instant) -> bool {
    settings.auto_recap_enabled()
        && app.idle_recap_armed
        && !app.working
        && !app.recap_loading
        && app.btw_panel.is_none()
        && app.picker.is_none()
        && app.secret_prompt.is_none()
        && app.command_status.is_none()
        && now.saturating_duration_since(app.last_user_activity) >= AUTO_RECAP_IDLE
}

fn session_has_conversation(session: &Arc<super_coding::AgentSession>) -> bool {
    session
        .manager
        .lock()
        .unwrap()
        .build_session_context()
        .messages
        .iter()
        .any(|message| match message {
            AgentMessage::User(user) => !user.content.as_text().trim().is_empty(),
            AgentMessage::Assistant(assistant) => !assistant.text().trim().is_empty(),
            _ => false,
        })
}

fn note_user_activity(app: &mut App) {
    app.last_user_activity = Instant::now();
    app.idle_recap_armed = true;
    if app.recap_loading && app.recap_automatic {
        if let Some(cancel) = app.recap_cancel.take() {
            cancel.cancel();
        }
        app.recap_loading = false;
        app.recap_automatic = false;
        app.recap_request_id = app.recap_request_id.wrapping_add(1);
    }
}

/// The line a tool call shows: its name and what it works on. A file tool's
/// absolute `file_path` is shown relative to the session's folder `cwd`
/// when it is inside it; `path` is what the search tools (and sessions
/// stored before the file tools took `file_path`) name.
/// The line a tool call is shown by: the tool's name and what it works on.
/// The line front end of `super attach` shows calls by it too.
pub(crate) fn tool_title(name: &str, args: &serde_json::Value, cwd: &Path) -> String {
    if name == "mcp"
        && args["action"] == "call"
        && let (Some(server), Some(tool)) = (args["server"].as_str(), args["name"].as_str())
        && !server.is_empty()
        && !tool.is_empty()
    {
        return format!("mcp {server}.{tool}");
    }
    if name == "ScheduleWakeup" {
        return schedule_wakeup_title(args);
    }
    let file = args["file_path"].as_str().map(|path| {
        Path::new(path)
            .strip_prefix(cwd)
            .ok()
            .map(|inside| inside.display().to_string())
            .filter(|inside| !inside.is_empty())
            .unwrap_or_else(|| path.to_string())
    });
    let detail = file
        .as_deref()
        .or_else(|| args["path"].as_str())
        .or_else(|| args["pattern"].as_str())
        .or_else(|| args["command"].as_str())
        .or_else(|| args["ws"]["url"].as_str())
        .or_else(|| args["task_id"].as_str())
        .or_else(|| args["shell_id"].as_str())
        .or_else(|| args["to"].as_str())
        .or_else(|| args["description"].as_str())
        .or_else(|| args["skill"].as_str())
        .or_else(|| args["name"].as_str())
        .or_else(|| args["scriptPath"].as_str())
        .or_else(|| {
            (name == "ExitWorktree")
                .then(|| args["action"].as_str())
                .flatten()
        })
        .unwrap_or("");
    let detail = detail.replace('\n', " ");
    let detail: String = detail.chars().take(80).collect();
    if detail.is_empty() {
        name.to_string()
    } else {
        format!("{name} {detail}")
    }
}

/// "ScheduleWakeup 300s · <reason>", "ScheduleWakeup stop · <reason>", with
/// "· noop" for a wake-up the model marked as a quiet one.
fn schedule_wakeup_title(args: &serde_json::Value) -> String {
    let mut title = String::from("ScheduleWakeup");
    if args["stop"].as_bool() == Some(true) {
        title.push_str(" stop");
    } else if let Some(seconds) = args["delaySeconds"].as_f64() {
        title.push_str(&format!(" {seconds}s"));
    }
    if let Some(reason) = args["reason"]
        .as_str()
        .map(|reason| reason.replace('\n', " "))
        .filter(|reason| !reason.trim().is_empty())
    {
        let reason: String = reason.chars().take(80).collect();
        title.push_str(&format!(" · {reason}"));
    }
    if args["noop"].as_bool() == Some(true) {
        title.push_str(" · noop");
    }
    title
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupInput {
    Continue,
    Submit,
    Quit,
}

fn handle_startup_input(editor: &mut Editor, event: &InputEvent) -> StartupInput {
    if let InputEvent::Key(key) = event {
        if key.ctrl && matches!(key.key, Key::Char('c') | Key::Char('d')) {
            return StartupInput::Quit;
        }
        if matches!(key.key, Key::Enter) && !key.ctrl && !key.alt && !key.shift {
            return StartupInput::Submit;
        }
    }
    let _ = editor.handle_event(event);
    StartupInput::Continue
}

fn provisional_lines(editor: &mut Editor, theme: &Theme, width: usize) -> Vec<String> {
    let mut lines = vec![
        theme.fg(
            "accent",
            &theme.bold(&format!("super v{}", env!("CARGO_PKG_VERSION"))),
        ),
        theme.fg("dim", "Loading the session. You can type now."),
        String::new(),
    ];
    lines.extend(editor.render(width));
    lines
}

pub async fn run(args: &Args) -> Result<i32> {
    let hosts = crate::terminal_hosts::TerminalHosts::from_env();
    let mut handed_over = None;
    let result = run_with_hosts(args, &hosts, None, &mut handed_over).await;
    hosts.shutdown().await;
    continue_after(result, handed_over).await
}

/// The TUI on the daemon's session `target` is attached to.
#[cfg(unix)]
pub async fn run_attached(args: &Args, target: crate::attach::Target) -> Result<i32> {
    let hosts = crate::terminal_hosts::TerminalHosts::from_env();
    let mut handed_over = None;
    let result = run_with_hosts(args, &hosts, Some(target), &mut handed_over).await;
    hosts.shutdown().await;
    continue_after(result, handed_over).await
}

/// `/sessions` switched to a session on another machine: the line-based
/// front end shows it from here on.
async fn continue_after(result: Result<i32>, handed_over: sessions_ui::Slot) -> Result<i32> {
    match handed_over {
        Some(handed_over) => sessions_ui::continue_line_based(handed_over).await,
        None => result,
    }
}

#[cfg(unix)]
type AttachTarget = crate::attach::Target;
#[cfg(not(unix))]
type AttachTarget = std::convert::Infallible;
#[cfg(unix)]
type AttachedView = (
    attached::Attached,
    mpsc::UnboundedReceiver<super_daemon::attached::AttachedNotice>,
);
#[cfg(not(unix))]
type AttachedView = std::convert::Infallible;

/// Whether the session runs in the SUPER daemon.
fn is_attached(app: &App) -> bool {
    #[cfg(unix)]
    {
        app.attached.is_some()
    }
    #[cfg(not(unix))]
    {
        let _ = app;
        false
    }
}

async fn run_with_hosts(
    args: &Args,
    hosts: &crate::terminal_hosts::TerminalHosts,
    target: Option<AttachTarget>,
    // Without a Unix socket `/sessions` never leaves.
    #[cfg_attr(not(unix), allow(unused_variables))] handed_over: &mut sessions_ui::Slot,
) -> Result<i32> {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let tui_sink: super_coding::SessionEventSink = {
        let tx = event_tx.clone();
        Arc::new(move |event: SessionEvent| {
            let _ = tx.send(event);
        })
    };
    // Every harness event also reaches the SDK stream, where remote
    // controllers read it. Encoding is skipped while nobody listens.
    let (sink, mirrored_events) = super_sdk::mirrored_sink(1024, Some(tui_sink));
    Terminal::install_panic_hook();
    let mut terminal = Terminal::new()?;
    terminal.set_activity(true, 0)?;
    let mut renderer = DiffRenderer::new();
    let mut decoder = InputDecoder::default();
    let provisional_theme = Theme::dark();
    let mut provisional_editor = Editor::new(provisional_theme.clone());
    provisional_editor.placeholder =
        "Ask anything. / for commands, @ for files, ! for shell.".into();

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if stdin_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut resize_state = ResizeState::new(Terminal::size());
    let mut resize_rx = resize_notifications(resize_state.accepted);
    let (width, height) = resize_state.accepted;
    let lines = provisional_lines(&mut provisional_editor, &provisional_theme, width);
    {
        let mut out = std::io::stdout().lock();
        renderer.render_frame(&lines, width, height, &mut out)?;
        out.flush()?;
    }

    let startup_args = args.clone();
    #[cfg(unix)]
    let attach_sink = sink.clone();
    // `/remote` and `/sessions` make the session a view of a daemon session
    // with the same sink.
    #[cfg(unix)]
    let view_sink = sink.clone();
    let mut startup_task = tokio::spawn(async move {
        #[cfg(unix)]
        if let Some(target) = target {
            let startup = build_startup(&attached::view_args(&startup_args), true, sink).await?;
            let attached = attached::attach(target, &startup.session, attach_sink).await?;
            return Ok((startup, Some(attached)));
        }
        #[cfg(not(unix))]
        let _: Option<AttachTarget> = target;
        build_startup(&startup_args, true, sink)
            .await
            .map(|startup| (startup, None::<AttachedView>))
    });
    let mut submit_after_startup = false;
    let startup = 'startup: loop {
        let resize_deadline = resize_state
            .next_deadline()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400));
        tokio::select! {
            result = &mut startup_task => {
                let result = result.context("startup task stopped")?;
                match result {
                    Ok(started) => break 'startup started,
                    Err(error) => {
                        terminal.restore();
                        return Err(error);
                    }
                }
            }
            Some(bytes) = stdin_rx.recv() => {
                let mut events = Vec::new();
                decoder.feed(&bytes, &mut events);
                for event in events {
                    match handle_startup_input(&mut provisional_editor, &event) {
                        StartupInput::Continue => {}
                        StartupInput::Submit => submit_after_startup = true,
                        StartupInput::Quit => {
                            startup_task.abort();
                            terminal.restore();
                            return Ok(0);
                        }
                    }
                }
                if !resize_state.pending() {
                    let (width, height) = resize_state.accepted;
                    let lines = provisional_lines(&mut provisional_editor, &provisional_theme, width);
                    let mut out = std::io::stdout().lock();
                    renderer.render_frame(&lines, width, height, &mut out)?;
                    out.flush()?;
                }
            }
            Some(()) = resize_rx.recv() => {
                let now = Instant::now();
                resize_state.observe(Terminal::size(), now);
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(resize_deadline)),
                if resize_state.next_deadline().is_some() => {
                let now = Instant::now();
                let redraw = resize_state.settle(now);
                resize_state.recheck(Terminal::size(), now);
                if redraw {
                    let (width, height) = resize_state.accepted;
                    let lines = provisional_lines(&mut provisional_editor, &provisional_theme, width);
                    let mut out = std::io::stdout().lock();
                    renderer.render_frame(&lines, width, height, &mut out)?;
                    out.flush()?;
                }
            }
        }
    };
    let (startup, attached_view) = startup;
    let Startup {
        session,
        settings,
        skills,
        prompt_templates,
        context_file_paths,
        enabled_models,
        mut initial_message,
        needs_login,
        theme,
        themes,
        warnings,
    } = startup;
    // One writer per session file: a SUPER daemon must not host this one.
    // `/remote` lets go of it when it hands the session to the daemon.
    let mut session_lock = match crate::setup::keep_session_lock(&session) {
        Ok(lock) => Some(lock),
        Err(error) => {
            terminal.restore();
            return Err(error);
        }
    };
    let mut resources = InteractiveResources {
        settings: settings.clone(),
        skills,
        prompt_templates,
        context_file_paths,
        enabled_models,
        saved_workflows: discover_saved_workflows(&session),
        themes,
    };

    provisional_editor.set_theme(theme.clone());
    if submit_after_startup {
        let draft = provisional_editor.take();
        if !draft.trim().is_empty() {
            initial_message = Some(match initial_message {
                Some(message) => format!("{message}\n\n{draft}"),
                None => draft,
            });
        }
    }
    let mut keybindings = Keybindings::default();
    keybindings.load_overrides();

    let latest_update = crate::update::check_on_launch();
    let mut startup_lines: Vec<String> = Vec::new();
    if !settings.quiet_startup {
        startup_lines.push(theme.fg(
            "accent",
            &theme.bold(&format!("super v{}", env!("CARGO_PKG_VERSION"))),
        ));
        startup_lines.push(theme.fg(
            "dim",
            "enter send · shift+tab effort · esc cancel · ctrl+d exit · / commands",
        ));
        if let Some(latest) = latest_update
            && let Ok(current) = semver::Version::parse(env!("CARGO_PKG_VERSION"))
        {
            startup_lines.push(theme.fg("warning", &crate::update::notice(&current, &latest)));
        }
        if !resources.context_file_paths.is_empty() {
            let names: Vec<String> = resources
                .context_file_paths
                .iter()
                .map(|p| shorten_path(&p.display().to_string()))
                .collect();
            startup_lines.push(theme.fg("muted", &format!("context: {}", names.join(", "))));
        }
        if !resources.skills.is_empty() {
            startup_lines.push(theme.fg(
                "muted",
                &format!(
                        "skills: {}",
                        resources
                            .skills
                            .iter()
                            .map(|s| s.name.clone())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
            ));
        }
        if !resources.prompt_templates.is_empty() {
            startup_lines.push(theme.fg(
                "muted",
                &format!(
                        "templates: {}",
                        resources
                            .prompt_templates
                            .iter()
                            .map(|t| format!("/{}", t.name))
                            .collect::<Vec<_>>()
                            .join(" ")
                    ),
            ));
        }
    }

    let session_title = session.manager.lock().unwrap().session_name();
    let mut app = App {
        md: MarkdownRenderer::new(theme.clone()),
        editor: provisional_editor,
        voice_mode: VoiceMode::Off,
        voice_preview: None,
        recording: None,
        voice_busy: false,
        voice_generation: 0,
        theme,
        cells: Vec::new(),
        cell_render_cache: Vec::new(),
        keybindings,
        startup_lines,
        queue_note: None,
        working: false,
        compacting: false,
        spinner_frame: 0,
        session_title,
        terminal_title_dirty: true,
        title_generation_pending: false,
        picker: None,
        model_catalog: None,
        platform_models: None,
        command_menu: None,
        file_menu: None,
        file_search_request: None,
        file_search_pending: false,
        secret_prompt: None,
        command_status: None,
        command_cancel: None,
        ctrl_c_armed: false,
        escape_armed: false,
        hide_thinking: settings.hide_thinking_block,
        expand_tools: false,
        mermaid_mode: mermaid_mode(settings.markdown.mermaid),
        git_branch: None,
        btw_panel: None,
        btw_request_id: 0,
        recap: None,
        recap_loading: false,
        recap_automatic: false,
        recap_cancel: None,
        recap_request_id: 0,
        last_user_activity: Instant::now(),
        idle_recap_armed: true,
        mcp_manager: None,
        mcp_servers: Vec::new(),
        mcp_config_paths: None,
        webmcp_manager: webmcp_manager(&settings.webmcp),
        workflow_view: None,
        job_view: None,
        task_view: None,
        workflow_version: 0,
        workflow_outcomes: Vec::new(),
        pending_account_add: None,
        sdk: None,
        remote: None,
        remote_signed_in: false,
        open_approval: None,
        worktree_settled: false,
        quit_requested: false,
        exit_note: None,
        remote_record_key: None,
        remote_allowed: false,
        command_tx: None,
        handover: Default::default(),
        sessions: Default::default(),
        #[cfg(unix)]
        attached: None,
    };
    if let Some(indent) = &settings.markdown.code_block_indent {
        app.md.code_indent = indent.clone();
    }
    app.editor.placeholder = "Ask anything. / commands, $ skills, @ files, ! shell.".into();
    #[cfg(unix)]
    let attached_notices = attached_view.map(|(attached, notices)| {
        app.attached = Some(attached);
        attached::show_transcript(&mut app, &session);
        notices
    });
    #[cfg(not(unix))]
    let _ = attached_view;
    if needs_login && !is_attached(&app) {
        app.cells.push(Cell::Notice(
            "No credentials yet. Type /login to sign in.".into(),
        ));
    }
    show_warnings(&mut app, warnings);
    update_thinking_border(&mut app, session.thinking_level());
    refresh_git_branch(&mut app, &session);

    let (command_tx, mut command_rx) = mpsc::unbounded_channel::<CommandEvent>();
    #[cfg(unix)]
    if let Some(notices) = attached_notices {
        attached::forward(notices, &command_tx);
    }

    // Install the cost approval gate before any prompt can call a workflow.
    session.set_workflow_approver(workflow_approver(&command_tx));

    // The SDK view of this session: remote controllers and approvals go
    // through it. Attaching costs nothing until something subscribes.
    let sdk = {
        let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
        super_sdk::Session::attach(session.clone(), cwd, mirrored_events)
    };
    sdk.set_session_file_guard(Some(crate::setup::session_file_guard(&session)));
    {
        let tx = command_tx.clone();
        sdk.set_observer(Some(Arc::new(move |notice| {
            let _ = tx.send(CommandEvent::Remote(notice));
        })));
    }
    app.sdk = Some(sdk.clone());
    app.command_tx = Some(command_tx.clone());
    app.remote_signed_in = crate::remote::signed_in();
    app.remote_allowed =
        !args.no_remote && !args.no_session && resources.settings.remote.is_enabled();
    // Attached, the daemon publishes the session.
    if crate::remote::wanted(args, &resources.settings) && !is_attached(&app) {
        start_remote(&mut app, &session, &resources.settings, &command_tx);
    }

    open_at_start(&mut app, &session, args);

    // Kick off initial message if provided.
    if let Some(message) = initial_message {
        maybe_generate_session_title(&mut app, &session, &message, &command_tx);
        let prompt_mode = session.prompt_mode_for(&message);
        if prompt_mode == PromptMode::Workflow
            && let Some(trigger) = workflow_trigger(&message)
        {
            app.cells.push(Cell::Notice(format!(
                "running this as a dynamic workflow ({trigger}) · /workflows opens the progress view"
            )));
        }
        let session = session.clone();
        app.working = true;
        app.cells.push(Cell::User(message.clone()));
        tokio::spawn(async move {
            session
                .prompt_with_mode(vec![AgentMessage::user(message)], prompt_mode)
                .await;
        });
    }

    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(80));
    let mut dirty = true;
    let mut next_render_at = Instant::now();
    let mut running_task: Option<tokio::task::JoinHandle<()>> = None;
    let (file_search_tx, mut file_search_rx) = mpsc::unbounded_channel::<FileSearchResult>();
    let mut file_search = FileSearchService::new(file_search_tx);
    file_search.warm(session.manager.lock().unwrap().cwd().to_path_buf());
    // The first frame is already on screen; a signed-in user's SUPER model
    // list refreshes in the background from here on.
    spawn_platform_model_refresh(&command_tx);

    let mut stranded = None;
    // `/sessions` picked a session on another machine.
    #[cfg(unix)]
    let mut leave = None;
    'main: loop {
        #[cfg(unix)]
        if let Some(switch) = sessions_ui::take_switch(&mut app.sessions) {
            match sessions_ui::carry_on(&mut app, &session, switch, view_sink.clone(), &command_tx)
                .await
            {
                sessions_ui::Next::Here => dirty = true,
                sessions_ui::Next::Leave(next) => {
                    leave = Some(*next);
                    break 'main;
                }
            }
        }
        if remote_handover::due(&app, &session) {
            // What the turn sent last belongs on screen before it freezes.
            while let Ok(event) = event_rx.try_recv() {
                handle_session_event(&mut app, event, &mut file_search, &session);
            }
        }
        // Checked again: what was just handled may have started more work.
        if remote_handover::due(&app, &session) {
            match remote_handover::finish(
                &mut app,
                &session,
                &mut session_lock,
                &resources,
                &command_tx,
            )
            .await
            {
                remote_handover::Finished::Moved(target) => {
                    // The daemon runs the session now: this TUI turns into
                    // the attached TUI on it, transcript and editor in place.
                    #[cfg(unix)]
                    match attached::adopt(
                        &mut app,
                        &session,
                        *target,
                        view_sink.clone(),
                        &command_tx,
                    )
                    .await
                    {
                        Ok(()) => {
                            // As in `run_attached`: the keeper follows the
                            // view, so a session taken back from a lost
                            // daemon is locked here again.
                            if session_lock.is_none() {
                                session_lock = crate::setup::keep_session_lock(&session).ok();
                            }
                            dirty = true;
                        }
                        Err(error) => {
                            stranded = Some(format!(
                                "/remote: {error:#}. `super` attaches to the session if the daemon has it."
                            ));
                            break 'main;
                        }
                    }
                    #[cfg(not(unix))]
                    match *target {}
                }
                remote_handover::Finished::Stranded(reason) => {
                    stranded = Some(reason);
                    break 'main;
                }
                remote_handover::Finished::Stayed => dirty = true,
            }
        }
        if hosts.enabled() {
            hosts.update(terminal_host_state(&app, &session), &session, args);
        }
        if app.remote.is_some() {
            let (state, reason) = match terminal_host_state(&app, &session) {
                crate::terminal_hosts::State::Idle => (SessionState::Idle, None),
                crate::terminal_hosts::State::Working => (SessionState::Working, None),
                crate::terminal_hosts::State::Blocked(reason) => {
                    (SessionState::Blocked, Some(reason))
                }
            };
            // Building the record scans the session; only do it when something
            // that goes into it changed.
            let key = {
                let model = session.model();
                let manager = session.manager.lock().unwrap();
                (
                    state,
                    reason,
                    manager.entries().len(),
                    format!("{}/{}", model.provider, model.id),
                    session.thinking_level(),
                    manager.session_name(),
                )
            };
            if app.remote_record_key.as_ref() != Some(&key) {
                if let Some(remote) = &app.remote {
                    remote.publish(crate::remote::session_record(
                        state, reason, &session, args, false,
                    ));
                }
                app.remote_record_key = Some(key);
            }
        }
        let resize_deadline = resize_state
            .next_deadline()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400));
        let render_is_active = app.working
            || app.command_status.is_some()
            || app.btw_panel.is_some()
            || app.recap_loading
            || app.title_generation_pending;
        if app.terminal_title_dirty {
            terminal.set_session_title(app.session_title.as_deref());
            app.terminal_title_dirty = false;
        }
        terminal.set_activity(render_is_active, app.spinner_frame)?;
        if dirty
            && !resize_state.pending()
            && (!render_is_active || Instant::now() >= next_render_at)
        {
            let (width, height) = resize_state.accepted;
            let lines = app.render(width, &session);
            let mut out = std::io::stdout().lock();
            renderer.render_frame(&lines, width, height, &mut out)?;
            out.flush()?;
            dirty = false;
            next_render_at = Instant::now() + MIN_FRAME_INTERVAL;
        }

        tokio::select! {
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next_render_at)),
                if dirty && !resize_state.pending() && render_is_active && Instant::now() < next_render_at => {}
            Some(()) = resize_rx.recv() => {
                let now = Instant::now();
                resize_state.observe(Terminal::size(), now);
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(resize_deadline)),
                if resize_state.next_deadline().is_some() => {
                let now = Instant::now();
                let redraw = resize_state.settle(now);
                resize_state.recheck(Terminal::size(), now);
                if redraw {
                    dirty = true;
                    next_render_at = now;
                }
            }
            _ = ticker.tick() => {
                if app.working
                    || app.command_status.is_some()
                    || app.btw_panel.is_some()
                    || app.recap_loading
                    || app.title_generation_pending
                {
                    app.spinner_frame += 1;
                    dirty = true;
                }
                if let Some(task) = &running_task
                    && task.is_finished()
                {
                    running_task = None;
                    // A turn the session started itself (a task's notice)
                    // may have taken over from the prompt that just ended.
                    app.working = session.is_running();
                    if let Some(sdk) = &app.sdk {
                        sdk.notify_settled();
                    }
                    dirty = true;
                }
                if should_start_idle_recap(&app, &resources.settings, Instant::now())
                    && session_has_conversation(&session)
                {
                    start_recap(&mut app, &session, true, &command_tx);
                    dirty = true;
                }
            }
            Some(event) = event_rx.recv() => {
                handle_session_event(&mut app, event, &mut file_search, &session);
                for _ in 1..MAX_READY_EVENTS_PER_TICK {
                    let Ok(event) = event_rx.try_recv() else { break };
                    handle_session_event(&mut app, event, &mut file_search, &session);
                }
                dirty = true;
            }
            Some(event) = command_rx.recv() => {
                handle_command_event(&mut app, event, &mut resources, &mut file_search, &session);
                for _ in 1..MAX_READY_EVENTS_PER_TICK {
                    let Ok(event) = command_rx.try_recv() else { break };
                    handle_command_event(&mut app, event, &mut resources, &mut file_search, &session);
                }
                // A remote controller answered the question before quitting.
                if app.quit_requested {
                    break 'main;
                }
                dirty = true;
            }
            Some(result) = file_search_rx.recv() => {
                apply_file_search_result(&mut app, result);
                for _ in 1..MAX_READY_EVENTS_PER_TICK {
                    let Ok(result) = file_search_rx.try_recv() else { break };
                    apply_file_search_result(&mut app, result);
                }
                dirty = true;
            }
            Some(bytes) = stdin_rx.recv() => {
                let mut events = Vec::new();
                decoder.feed(&bytes, &mut events);
                for event in events {
                    let flow = handle_input(
                        &mut app,
                        &session,
                        &event,
                        args,
                        &mut resources,
                        &mut running_task,
                        &mut file_search,
                        &command_tx,
                    );
                    update_thinking_border(&mut app, session.thinking_level());
                    match flow {
                        Flow::Continue => {}
                        Flow::Quit => {
                            if !ask_before_quitting(&mut app, &session) {
                                break 'main;
                            }
                        }
                    }
                }
                close_dismissed_approval(&mut app);
                #[cfg(unix)]
                attached::close_dismissed(&mut app, &command_tx);
                dirty = true;
                next_render_at = Instant::now();
            }
        }
    }

    #[cfg(unix)]
    if let Some(next) = leave {
        // The last frame keeps the transcript and the switch; the line-based
        // front end continues where the editor was.
        let (width, height) = resize_state.accepted;
        let (lines, blank) = sessions_ui::last_frame(&mut app, &session, width);
        {
            let mut out = std::io::stdout().lock();
            renderer.render_frame(&lines, width, height, &mut out)?;
            out.flush()?;
        }
        terminal.restore();
        sessions_ui::reclaim_rows(blank);
        if let Some(remote) = app.remote.take() {
            // `/sessions` left this session saved: its mirror says goodbye.
            remote.stop().await;
        }
        if let Some(attached) = app.attached.take() {
            // The session shown before keeps running in the daemon.
            attached::detach(attached).await;
        }
        *handed_over = Some(sessions_ui::handed_over(next, stdin_rx));
        return Ok(0);
    }
    terminal.restore();
    if let Some(reason) = stranded {
        // The session file is held elsewhere now; nothing here may write it.
        eprintln!("{reason}");
        return Ok(1);
    }
    #[cfg(unix)]
    if let Some(attached) = app.attached.take() {
        attached::finish(attached).await;
        return Ok(0);
    }
    if let Some(note) = app.exit_note.take() {
        println!("{note}");
    }
    // Background tasks end with the process that runs them: a workflow
    // that runs now was cut off, and is announced when the session is
    // opened again.
    session.set_closing();
    session.stop_background_tasks();
    if let Some(remote) = app.remote.take() {
        // Flush what is queued and announce the end; bounded, never hangs.
        remote.stop().await;
    }
    if let Some(file) = session.manager.lock().unwrap().session_file() {
        println!(
            "session saved: {}",
            shorten_path(&file.display().to_string())
        );
        println!("resume with: super -c");
    }
    Ok(0)
}

enum Flow {
    Continue,
    Quit,
}

fn terminal_host_state(
    app: &App,
    session: &super_coding::AgentSession,
) -> crate::terminal_hosts::State {
    use crate::terminal_hosts::State;
    let blocked = match app.picker.as_ref().map(|picker| &picker.kind) {
        Some(PickerKind::WorkflowApproval(..)) => Some("Workflow approval required"),
        Some(PickerKind::Trust) => Some("Project trust decision required"),
        Some(PickerKind::WorktreeExit) => Some("Worktree decision required"),
        _ if app.secret_prompt.is_some() => Some("Login input required"),
        _ => None,
    };
    if let Some(message) = blocked {
        return State::Blocked(message);
    }
    let working = app.working
        || app.compacting
        || session.is_running()
        || app.queue_note.is_some()
        || app.command_status.is_some()
        || app
            .btw_panel
            .as_ref()
            .is_some_and(|panel| panel.cancel.is_some())
        || app.recap_loading
        || app.title_generation_pending
        || session
            .workflows()
            .is_some_and(|runtime| runtime.active().is_some())
        || session.iterative_jobs().is_some_and(|runtime| {
            runtime.summaries().iter().any(|job| {
                matches!(
                    job.status,
                    super_coding::iterative::JobStatus::Queued
                        | super_coding::iterative::JobStatus::Running
                )
            })
        });
    if working { State::Working } else { State::Idle }
}

fn handle_session_event(
    app: &mut App,
    event: SessionEvent,
    file_search: &mut FileSearchService,
    session: &Arc<super_coding::AgentSession>,
) {
    match event {
        SessionEvent::Agent(agent_event) => match *agent_event {
            AgentEvent::AgentStart => app.working = true,
            AgentEvent::AgentEnd { .. } => {
                app.working = false;
                // Solidify any streaming cell.
                if let Some(Cell::AssistantStreaming(text)) = app.cells.last() {
                    let text = text.clone();
                    *app.cells.last_mut().unwrap() = Cell::AssistantFinal(text);
                }
                for outcome in app.workflow_outcomes.drain(..) {
                    app.cells.push(Cell::Notice(outcome));
                }
            }
            AgentEvent::MessageStart { message } => match &message {
                AgentMessage::User(u) => {
                    // Steering/follow-up injections appear mid-run. The
                    // initial prompt cell is pushed by the submitter.
                    let display = super_coding::shown_user_text(u);
                    let already = matches!(app.cells.last(), Some(Cell::User(t)) if *t == display);
                    if !already {
                        app.cells.push(Cell::User(display));
                    }
                }
                AgentMessage::Assistant(_) => {
                    app.cells.push(Cell::AssistantStreaming(String::new()))
                }
                _ => {}
            },
            AgentEvent::MessageUpdate { assistant_event } => match *assistant_event {
                AssistantEvent::TextDelta { delta, .. } => {
                    if let Some(Cell::AssistantStreaming(text)) = app.cells.last_mut() {
                        text.push_str(&delta);
                    }
                }
                AssistantEvent::TextEnd { content, .. } => {
                    if let Some(Cell::AssistantStreaming(text)) = app.cells.last_mut()
                        && text.is_empty()
                    {
                        *text = content;
                    }
                }
                AssistantEvent::ThinkingStart { .. } => {
                    if let Some(position) = app
                        .cells
                        .iter()
                        .rposition(|cell| matches!(cell, Cell::AssistantStreaming(_)))
                        && (position == 0 || !matches!(app.cells[position - 1], Cell::Thinking(_)))
                    {
                        app.cells.insert(position, Cell::Thinking(String::new()));
                        app.cell_render_cache.truncate(position);
                    }
                }
                AssistantEvent::ThinkingDelta { delta, .. } => {
                    if let Some(position) = app
                        .cells
                        .iter()
                        .rposition(|cell| matches!(cell, Cell::AssistantStreaming(_)))
                    {
                        if position > 0
                            && let Cell::Thinking(thinking) = &mut app.cells[position - 1]
                        {
                            thinking.push_str(&delta);
                        } else {
                            app.cells.insert(position, Cell::Thinking(delta));
                            app.cell_render_cache.truncate(position);
                        }
                    }
                }
                AssistantEvent::ThinkingEnd { content, .. } => {
                    if let Some(Cell::Thinking(thinking)) = app
                        .cells
                        .iter_mut()
                        .rev()
                        .take(2)
                        .find(|cell| matches!(cell, Cell::Thinking(_)))
                    {
                        *thinking = content;
                    }
                }
                _ => {}
            },
            AgentEvent::MessageEnd {
                message: message @ AgentMessage::Custom(_),
            } => {
                if let Some(changed) = push_background_cell(&mut app.cells, &message) {
                    app.cell_render_cache.truncate(changed);
                }
            }
            AgentEvent::MessageEnd {
                message: AgentMessage::Assistant(a),
            } => {
                if a.stop_reason == StopReason::Error {
                    app.cells.push(Cell::Error(
                        a.error_message
                            .clone()
                            .unwrap_or_else(|| "unknown error".into()),
                    ));
                }
                if a.stop_reason == StopReason::Aborted {
                    app.cells.push(Cell::Notice("aborted".into()));
                }
                if let Some(Cell::AssistantStreaming(_)) = app.cells.last() {
                    *app.cells.last_mut().unwrap() = Cell::AssistantFinal(a.text());
                }
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                // A terminal that attached during the call shows it from the
                // history already; what follows goes under that line.
                if !tool_call_id.is_empty()
                    && running_tool_call(&mut app.cells, &tool_call_id).is_some()
                {
                    return;
                }
                let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
                app.cells.push(Cell::ToolCall {
                    id: tool_call_id,
                    title: tool_title(&tool_name, &args, &cwd),
                    output: String::new(),
                    is_error: false,
                    done: false,
                });
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                partial,
                ..
            } => {
                if let Some(Cell::ToolCall { output, .. }) =
                    running_tool_call(&mut app.cells, &tool_call_id)
                {
                    *output = partial.output_text();
                }
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => {
                if let Some(Cell::ToolCall {
                    output,
                    is_error: err_slot,
                    done,
                    ..
                }) = running_tool_call(&mut app.cells, &tool_call_id)
                {
                    *output = shown_output(&tool_name, &result.content);
                    *err_slot = is_error;
                    *done = true;
                }
                if matches!(tool_name.as_str(), "Write" | "Edit" | "Bash") {
                    reset_file_search(app, file_search);
                    file_search.refresh_all();
                    refresh_git_branch(app, session);
                }
            }
            _ => {}
        },
        SessionEvent::QueueUpdate {
            steering,
            follow_up,
        } => {
            app.queue_note = if steering.is_empty() && follow_up.is_empty() {
                None
            } else {
                let mut parts = Vec::new();
                if !steering.is_empty() {
                    parts.push(format!("queued: {}", steering.join(" | ")));
                }
                if !follow_up.is_empty() {
                    parts.push(format!("follow-up: {}", follow_up.join(" | ")));
                }
                Some(parts.join("  ·  "))
            };
        }
        SessionEvent::CompactionStart { auto } => {
            app.compacting = true;
            app.cells.push(Cell::Notice(if auto {
                "auto-compacting context…".into()
            } else {
                "compacting context…".into()
            }));
        }
        SessionEvent::CompactionEnd {
            tokens_before,
            error,
            ..
        } => {
            app.compacting = false;
            match error {
                Some(err) => app
                    .cells
                    .push(Cell::Error(format!("compaction failed: {err}"))),
                None => app.cells.push(Cell::Notice(format!(
                    "compacted {tokens_before} tokens of history"
                ))),
            }
        }
        SessionEvent::Retry {
            attempt,
            max,
            delay_ms,
            error,
        } => {
            app.cells.push(Cell::Notice(format!(
                "transient error, retry {attempt}/{max} in {}s: {error}",
                delay_ms / 1000
            )));
        }
        SessionEvent::ModelChanged { provider, model_id } => {
            app.cells
                .push(Cell::Notice(format!("model: {provider}/{model_id}")));
        }
        SessionEvent::ReasoningEffortChanged { level, generations } => {
            app.cells.push(Cell::ReasoningEffort { level, generations });
        }
        SessionEvent::ReasoningEffortFallback { level, reason } => {
            app.cells.push(Cell::Error(format!(
                "Jev could not select reasoning: {reason}. Using saved effort {}",
                level.as_str()
            )));
        }
        SessionEvent::Workflow { run: _, version } => {
            app.workflow_version = version;
        }
        SessionEvent::WorkflowOutcome { run, name, status } => {
            let run = run.map(|id| format!(" run {id}")).unwrap_or_default();
            let result = match status {
                super_coding::WorkflowTurnStatus::Cancelled => "was cancelled. No agents ran",
                super_coding::WorkflowTurnStatus::Completed => "completed",
                super_coding::WorkflowTurnStatus::Failed => "failed",
                super_coding::WorkflowTurnStatus::Stopped => "was stopped",
            };
            app.workflow_outcomes
                .push(format!("verified workflow{run} `{name}` {result}"));
        }
        SessionEvent::Iterative { .. } => {}
        // The footer and `/tasks` read the session's tasks when they draw.
        SessionEvent::TaskStarted(_)
        | SessionEvent::TaskUpdated(_)
        | SessionEvent::TaskEnded(_) => {}
        SessionEvent::WorktreeChanged {
            folder, missing, ..
        } => {
            // The worktree the session worked in was gone when it was
            // loaded: said once, as it happens.
            if let Some(missing) = missing {
                app.cells
                    .push(Cell::Notice(task_ui::worktree_gone_line(&missing, &folder)));
            }
            refresh_git_branch(app, session);
        }
        SessionEvent::AccountSwitched(switch) => {
            app.cells.push(Cell::Notice(format!(
                "{}: {} hit its rate limit (ready again in {}); switched to account {}/{} ({})",
                switch.provider,
                switch.from,
                format_duration_secs(switch.retry_after_secs),
                switch.index + 1,
                switch.total,
                switch.to,
            )));
        }
    }
}

/// Footer suffix such as ` · ⇄ 2/4 personal` for a provider with a pool of
/// two or more accounts.
fn account_indicator(provider: &str) -> String {
    let Some(pool) = super_ai::auth::accounts::pool(provider) else {
        return String::new();
    };
    if pool.accounts.len() < 2 {
        return String::new();
    }
    let Some(active) = pool.active() else {
        return String::new();
    };
    format!(
        " · ⇄ {}/{} {}",
        active.index + 1,
        pool.accounts.len(),
        active.label
    )
}

fn account_provider(name: &str) -> Option<&'static str> {
    super_ai::registry::BUILTIN_PROVIDER_IDS
        .iter()
        .copied()
        .find(|provider| *provider == name)
}

fn account_status(account: &super_ai::auth::accounts::AccountInfo) -> String {
    let state = if account.active { "active" } else { "ready" };
    match account.limited_until.filter(|_| account.is_limited()) {
        Some(until) => {
            let seconds = (until - chrono::Utc::now().timestamp_millis()) as u64 / 1000;
            let limited = format!("rate limited · ready in {}", format_duration_secs(seconds));
            if account.active {
                format!("active · {limited}")
            } else {
                limited
            }
        }
        None => state.into(),
    }
}

/// Providers offered first when adding an account.
const FEATURED_ACCOUNT_PROVIDERS: &[&str] = &[
    "openai-codex",
    "anthropic",
    "cursor",
    "google",
    "meta",
    "xai",
];

const ADD_ACCOUNT: usize = usize::MAX;

fn run_accounts_command(app: &mut App, arguments: &str) {
    let parts = arguments.split_whitespace().collect::<Vec<_>>();
    let (action, rest) = match parts.first().copied() {
        None | Some("list") => (AccountAction::Manage, &parts[parts.len().min(1)..]),
        Some("add") => (AccountAction::Add, &parts[1..]),
        Some("use") => (AccountAction::Use, &parts[1..]),
        Some("remove") => (AccountAction::Remove, &parts[1..]),
        Some(_) => (AccountAction::Manage, &parts[..]),
    };
    let Some(provider) = rest.first().and_then(|name| account_provider(name)) else {
        open_account_providers(app, action, rest.first().copied());
        return;
    };
    let index = rest
        .get(1)
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|number| *number > 0)
        .map(|number| number - 1);
    match (action, index) {
        (AccountAction::Add, _) => {
            let label = (rest.len() > 1).then(|| rest[1..].join(" "));
            start_account_add(app, provider, label);
        }
        (AccountAction::Use | AccountAction::Remove, Some(index)) => {
            apply_account_action(app, provider, index, action == AccountAction::Use);
        }
        _ => open_accounts_picker(app, provider, action),
    }
}

fn open_account_providers(app: &mut App, action: AccountAction, filter: Option<&str>) {
    let pools = super_ai::auth::accounts::pools();
    let mut providers: Vec<String> = pools.iter().map(|pool| pool.provider.clone()).collect();
    if matches!(action, AccountAction::Manage | AccountAction::Add) {
        for provider in FEATURED_ACCOUNT_PROVIDERS
            .iter()
            .chain(super_ai::registry::BUILTIN_PROVIDER_IDS)
        {
            if !providers.iter().any(|known| known == provider) {
                providers.push(provider.to_string());
            }
        }
    }
    if providers.is_empty() {
        app.cells.push(Cell::Notice(
            "no accounts yet. Run /accounts add to log in the first one".into(),
        ));
        return;
    }
    let items = providers
        .iter()
        .enumerate()
        .map(|(value, provider)| SelectItem {
            label: provider.clone(),
            detail: Some(match pools.iter().find(|pool| &pool.provider == provider) {
                Some(pool) => format!(
                    "{} account{} · active: {}",
                    pool.accounts.len(),
                    if pool.accounts.len() == 1 { "" } else { "s" },
                    pool.active()
                        .map_or("none", |account| account.label.as_str())
                ),
                None => "no accounts".into(),
            }),
            value,
        })
        .collect();
    let title = match action {
        AccountAction::Manage => "Accounts · rate-limited accounts fail over to the next one",
        AccountAction::Add => "Add an account to which provider?",
        AccountAction::Use => "Switch the active account for which provider?",
        AccountAction::Remove => "Remove an account from which provider?",
    };
    let mut list = SelectList::new(title, items, app.theme.clone());
    list.max_visible = 14;
    if let Some(filter) = filter {
        list.set_filter(filter.to_string());
    }
    app.picker = Some(Picker {
        kind: PickerKind::AccountProviders(providers, action),
        list,
    });
}

fn open_accounts_picker(app: &mut App, provider: &str, action: AccountAction) {
    let accounts = super_ai::auth::accounts::pool(provider)
        .map(|pool| pool.accounts)
        .unwrap_or_default();
    if accounts.is_empty() && action != AccountAction::Manage {
        app.cells.push(Cell::Notice(format!(
            "{provider} has no accounts. Run /accounts add {provider}"
        )));
        return;
    }
    let mut items: Vec<SelectItem> = accounts
        .iter()
        .map(|account| SelectItem {
            label: format!(
                "{} {}. {}",
                if account.active { "▸" } else { " " },
                account.index + 1,
                account.label
            ),
            detail: Some(account_status(account)),
            value: account.index,
        })
        .collect();
    if action == AccountAction::Manage {
        items.push(SelectItem {
            label: "+ Add account".into(),
            detail: Some("Log in another account; the active one stays in use".into()),
            value: ADD_ACCOUNT,
        });
    }
    let title = match action {
        AccountAction::Use => format!("Make which {provider} account active?"),
        AccountAction::Remove => format!("Remove which {provider} account?"),
        _ => format!("{provider} accounts"),
    };
    let mut list = SelectList::new(title, items, app.theme.clone());
    list.max_visible = 12;
    app.picker = Some(Picker {
        kind: PickerKind::Accounts(provider.into(), action),
        list,
    });
}

fn open_account_actions(app: &mut App, provider: &str, index: usize) {
    let Some(account) = super_ai::auth::accounts::pool(provider)
        .and_then(|pool| pool.accounts.into_iter().nth(index))
    else {
        return open_accounts_picker(app, provider, AccountAction::Manage);
    };
    let items = [
        ("Use this account", "Make it the active account"),
        ("Remove this account", "Forget its saved credential"),
        ("Back", "Return to the account list"),
    ]
    .into_iter()
    .enumerate()
    .map(|(value, (label, detail))| SelectItem {
        label: label.into(),
        detail: Some(detail.into()),
        value,
    })
    .collect();
    app.picker = Some(Picker {
        kind: PickerKind::AccountActions(provider.into(), index),
        list: SelectList::new(
            format!("{provider} · {}. {}", index + 1, account.label),
            items,
            app.theme.clone(),
        ),
    });
}

fn start_account_add(app: &mut App, provider: &str, label: Option<String>) {
    if let Err(error) = super_ai::auth::accounts::begin_add(provider) {
        app.cells
            .push(Cell::Error(format!("could not add an account: {error:#}")));
        return;
    }
    app.pending_account_add = Some((provider.to_string(), label));
    app.cells.push(Cell::Notice(format!(
        "log in to the {provider} account to add. The current account stays active"
    )));
    open_login_methods_picker(app, provider);
}

/// Make account `index` active (`activate`) or remove it.
fn apply_account_action(app: &mut App, provider: &str, index: usize, activate: bool) {
    use super_ai::auth::accounts;
    let result = if activate {
        accounts::activate(provider, index).map(|account| {
            if provider == "cursor" {
                app.model_catalog = None;
            }
            format!(
                "{provider}: account {} ({}) is active",
                index + 1,
                account.label
            )
        })
    } else {
        accounts::remove(provider, index).map(|account| {
            format!(
                "{provider}: removed account {} ({})",
                index + 1,
                account.label
            )
        })
    };
    app.cells.push(match result {
        Ok(message) => Cell::Notice(message),
        Err(error) => Cell::Error(format!("{error:#}")),
    });
}

/// Finish `/accounts add` after a login for `provider` completes.
fn complete_account_add(app: &mut App, provider: &str, succeeded: bool) {
    if app
        .pending_account_add
        .as_ref()
        .is_none_or(|(pending, _)| pending != provider)
    {
        return;
    }
    let (_, label) = app.pending_account_add.take().unwrap();
    if !succeeded {
        return;
    }
    match super_ai::auth::accounts::finish_add(provider, label.as_deref()) {
        Ok(Some(added)) => app
            .cells
            .push(Cell::Notice(super_ai::auth::accounts::added_message(
                provider, &added,
            ))),
        Ok(None) => app.cells.push(Cell::Notice(format!(
            "{provider}: that account is already in the pool"
        ))),
        Err(error) => app.cells.push(Cell::Error(format!(
            "could not add the {provider} account: {error:#}"
        ))),
    }
}

/// Short human duration such as `45s`, `12m`, or `2h13m`.
fn format_duration_secs(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds.div_ceil(60)),
        _ => match (seconds / 3600, (seconds % 3600) / 60) {
            (hours, 0) => format!("{hours}h"),
            (hours, minutes) => format!("{hours}h{minutes:02}m"),
        },
    }
}

fn handle_command_event(
    app: &mut App,
    event: CommandEvent,
    resources: &mut InteractiveResources,
    file_search: &mut FileSearchService,
    session: &Arc<super_coding::AgentSession>,
) {
    match event {
        CommandEvent::Remote(notice) => handle_remote_notice(app, notice, session),
        CommandEvent::RemoteEvent(event) => handle_remote_event(app, event),
        CommandEvent::Handover(progress) => remote_handover::on_progress(app, progress, session),
        CommandEvent::Sessions(event) => sessions_ui::on_event(app, event, session),
        #[cfg(unix)]
        CommandEvent::Attached(update) => attached::handle_update(app, update, session),
        CommandEvent::VoicePreview { generation, text } => {
            if generation == app.voice_generation {
                app.voice_preview = Some(text);
            }
        }
        CommandEvent::VoiceFinished { generation, result } => {
            if generation == app.voice_generation {
                app.recording = None;
                app.voice_preview = None;
                app.voice_busy = false;
                match result {
                    Ok(text) if !text.is_empty() => {
                        app.editor.insert(&text);
                        app.cells
                            .push(Cell::Notice("voice transcript inserted into draft".into()));
                    }
                    Ok(_) => app.cells.push(Cell::Notice("no speech detected".into())),
                    Err(error) => app.cells.push(Cell::Error(format!("voice: {error}"))),
                }
            }
        }
        CommandEvent::BrowserLoginUrl { url, opened } => {
            let message = if opened {
                "finish authentication in the browser".to_string()
            } else {
                format!("the browser did not open. Open this URL: {url}")
            };
            app.cells.push(Cell::Notice(message));
        }
        CommandEvent::BrowserLoginFinished { provider, result } => {
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(()) => {
                    if provider == "cursor" {
                        app.model_catalog = None;
                    }
                    if provider == "github-copilot"
                        && let Some(ids) = super_ai::auth::stored_oauth_model_ids(&provider)
                    {
                        resources
                            .enabled_models
                            .retain(|model| model.provider != provider || ids.contains(&model.id));
                    }
                    app.cells
                        .push(Cell::Notice(format!("logged in to {provider}")));
                    complete_account_add(app, &provider, true);
                }
                Err(error) => {
                    complete_account_add(app, &provider, false);
                    app.cells
                        .push(Cell::Error(format!("login failed for {provider}: {error}")))
                }
            }
        }
        CommandEvent::DeviceLoginNotice {
            provider,
            url,
            code,
            opened,
        } => {
            app.command_status = Some(format!("waiting for {provider} device approval"));
            app.cells.push(Cell::Notice(format!(
                "{} {url} and enter code {code}",
                if opened { "Use" } else { "Open" }
            )));
        }
        CommandEvent::PlatformSignIn(result) => {
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(summary) => {
                    let count = summary.models.len();
                    apply_platform_models(app, summary.models);
                    app.remote_signed_in = true;
                    let mut parts = Vec::new();
                    if app.remote_allowed
                        && app.remote.is_none()
                        && let Some(tx) = app.command_tx.clone()
                    {
                        start_remote(app, session, &resources.settings, &tx);
                    }
                    if app.remote.is_some() {
                        parts.push("remote control on".to_string());
                    }
                    parts.push(crate::platform::models_part(count));
                    app.cells
                        .push(Cell::Notice(crate::platform::signed_in_message(
                            &summary.email,
                            &parts,
                        )));
                    complete_account_add(app, crate::platform::PROVIDER, true);
                }
                Err(error) => {
                    complete_account_add(app, crate::platform::PROVIDER, false);
                    app.cells.push(Cell::Error(format!(
                        "login failed for {}: {error}",
                        crate::platform::PROVIDER
                    )));
                }
            }
        }
        CommandEvent::PlatformModels(result) => match result {
            Ok(models) => apply_platform_models(app, models),
            // Offline, the catalog saved by the last refresh stays in use.
            // Only a sign-in that cannot be restored is worth a notice.
            Err(error) if error == crate::platform::SIGN_IN_EXPIRED => {
                app.cells.push(Cell::Notice(error));
            }
            Err(_) => {}
        },
        CommandEvent::PlatformSignOut(result) => {
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(outcome) => {
                    apply_platform_models(app, Vec::new());
                    app.remote_signed_in = false;
                    if let Some(remote) = app.remote.take() {
                        tokio::spawn(remote.stop());
                    }
                    if let Some(error) = outcome.revoke_error {
                        app.cells.push(Cell::Notice(format!(
                            "the device was not revoked on the platform: {error}"
                        )));
                    }
                    app.cells.push(Cell::Notice(if outcome.had_credential {
                        format!(
                            "signed out of {}. The {} models were removed from /model",
                            crate::platform::DISPLAY_NAME,
                            crate::platform::PROVIDER
                        )
                    } else {
                        format!("no stored credentials for {}", crate::platform::PROVIDER)
                    }));
                }
                Err(error) => app
                    .cells
                    .push(Cell::Error(format!("logout failed: {error}"))),
            }
        }
        CommandEvent::ModelCatalog { result, pattern } => {
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(registry) => {
                    if let Some((model, thinking)) = pattern
                        .as_deref()
                        .filter(|pattern| *pattern != "cursor")
                        .and_then(|pattern| {
                            registry.resolve(pattern, Some(&session.model().provider))
                        })
                    {
                        session.set_model(model);
                        if let Some(thinking) = thinking {
                            session.set_thinking_level(thinking);
                            update_thinking_border(app, thinking);
                        }
                    } else {
                        open_model_picker_with_filter(app, &registry, pattern.as_deref());
                    }
                    app.model_catalog = Some(registry);
                }
                Err(error) => app.cells.push(Cell::Error(error)),
            }
        }
        CommandEvent::LlamaModels(result) => {
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(models) if models.is_empty() => app
                    .cells
                    .push(Cell::Notice("the llama.cpp router has no models".into())),
                Ok(models) => open_llama_picker(app, models),
                Err(error) => app.cells.push(Cell::Error(error)),
            }
        }
        CommandEvent::LlamaActionFinished(result) => {
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(message) => app.cells.push(Cell::Notice(message)),
                Err(error) => app.cells.push(Cell::Error(error)),
            }
        }
        CommandEvent::ShellOutput(chunk) => {
            if let Some(Cell::BashExecution { output, .. }) = app
                .cells
                .iter_mut()
                .rev()
                .find(|cell| matches!(cell, Cell::BashExecution { .. }))
            {
                output.push_str(&chunk);
                if output.len() > 50_000 {
                    output.truncate(50_000);
                }
            }
        }
        CommandEvent::ShellFinished(result) => {
            reset_file_search(app, file_search);
            file_search.refresh_all();
            refresh_git_branch(app, session);
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(result) => commands::show(
                    app,
                    session,
                    commands::Shown::ShellFinished {
                        exit_code: result.exit_code,
                        cancelled: result.cancelled,
                    },
                ),
                Err(error) => app
                    .cells
                    .push(Cell::Error(format!("shell failed: {error}"))),
            }
        }
        CommandEvent::ShareFinished(result) => {
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(url) => app
                    .cells
                    .push(Cell::Notice(format!("shared session: {url}"))),
                Err(error) => app.cells.push(Cell::Error(error)),
            }
        }
        CommandEvent::UpdateFinished(result) => {
            app.command_status = None;
            match result {
                Ok(_) => app
                    .cells
                    .push(Cell::Notice("update finished. Restart SUPER".into())),
                Err(error) => app
                    .cells
                    .push(Cell::Error(format!("update failed: {error}"))),
            }
        }
        CommandEvent::TreeNavigationFinished(result) => {
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(outcome) if outcome.cancelled => {}
                Ok(outcome) => {
                    if let Some(text) = outcome.editor_text
                        && app.editor.is_empty()
                    {
                        app.editor.set_text(&text);
                    }
                    commands::show(
                        app,
                        session,
                        commands::Shown::MovedInTree {
                            summarized: outcome.summarized,
                        },
                    );
                }
                Err(error) => app
                    .cells
                    .push(Cell::Error(format!("tree navigation failed: {error}"))),
            }
        }
        CommandEvent::BtwFinished { request_id, result } => {
            let Some(panel) = app.btw_panel.as_mut() else {
                return;
            };
            if panel.request_id != request_id {
                return;
            }
            panel.cancel = None;
            match result {
                Ok(response) => panel.answer = Some(response.text),
                Err(error) => panel.error = Some(error),
            }
        }
        CommandEvent::RecapFinished {
            request_id,
            automatic,
            result,
        } => {
            if app.recap_request_id != request_id {
                return;
            }
            app.recap_loading = false;
            app.recap_cancel = None;
            app.recap_automatic = false;
            match result {
                Ok(response) => app.recap = Some(normalize_recap(&response.text)),
                Err(error) if error.to_ascii_lowercase().contains("cancel") => {}
                Err(error) if automatic => app
                    .cells
                    .push(Cell::Notice(format!("automatic recap failed: {error}"))),
                Err(error) => app
                    .cells
                    .push(Cell::Error(format!("recap failed: {error}"))),
            }
        }
        CommandEvent::SessionTitleFinished { session_id, result } => {
            #[cfg(unix)]
            if let Some(command_tx) = app.command_tx.clone()
                && attached::title_generated(app, &session_id, &result, &command_tx)
            {
                return;
            }
            let mut manager = session.manager.lock().unwrap();
            if manager.session_id() != session_id {
                return;
            }
            app.title_generation_pending = false;
            if let Ok(title) = result
                && manager.session_name().is_none()
                && manager.append_session_info(&title).is_ok()
            {
                drop(manager);
                set_session_title(app, Some(title));
            }
        }
        CommandEvent::McpServerChecked(server) => {
            let server = *server;
            app.command_status = None;
            app.command_cancel = None;
            if let Some(current) = app
                .mcp_servers
                .iter_mut()
                .find(|current| current.name == server.name)
            {
                *current = server;
            }
            if matches!(
                app.picker.as_ref().map(|picker| &picker.kind),
                Some(PickerKind::McpServers)
            ) {
                show_mcp_server_picker(app);
            }
        }
        CommandEvent::McpLoginUrl { name, url, opened } => {
            app.cells.push(Cell::Notice(if opened {
                format!("finish authentication for MCP server {name} in the browser")
            } else {
                format!("the browser did not open. Open this URL for MCP server {name}: {url}")
            }));
        }
        CommandEvent::McpActionFinished {
            name,
            action,
            result,
        } => {
            app.command_status = None;
            app.command_cancel = None;
            match result {
                Ok(message) => app.cells.push(Cell::Notice(message)),
                Err(error) => app.cells.push(Cell::Error(format!(
                    "MCP server {name} {action} failed: {error}"
                ))),
            }
        }
        CommandEvent::WebMcpFinished(result) => {
            app.command_status = None;
            match result {
                Ok(WebMcpCommandResult::Connected) => {
                    session.install_session_tool(app.webmcp_manager.agent_tool());
                    app.cells.push(Cell::Notice(
                        "WebMCP connected to Chrome. Tool discovery continues in the background. Run /webmcp list to see active tools. Page tool metadata and results are untrusted."
                            .into(),
                    ));
                }
                Ok(WebMcpCommandResult::Listed(tools)) if tools.is_empty() => {
                    app.cells.push(Cell::Notice(
                        "WebMCP is connected, but no allowed page tools are active".into(),
                    ));
                }
                Ok(WebMcpCommandResult::Listed(tools)) => {
                    let text = tools
                        .into_iter()
                        .map(|tool| format!("{}  {}  ({})", tool.origin, tool.name, tool.title))
                        .collect::<Vec<_>>()
                        .join("\n");
                    app.cells.push(Cell::Notice(format!(
                        "WebMCP tools (untrusted page metadata):\n{text}"
                    )));
                }
                Ok(WebMcpCommandResult::Disconnected) => {
                    session.remove_session_tool("webmcp");
                    app.cells.push(Cell::Notice("WebMCP disconnected".into()));
                }
                Err(error) => {
                    session.remove_session_tool("webmcp");
                    app.cells
                        .push(Cell::Error(format!("WebMCP failed: {error}")));
                }
            }
        }
        CommandEvent::WorkflowApproval { plan, reply } => {
            // The progress view would hide the question, so close it first.
            app.workflow_view = None;
            open_workflow_approval(app, plan, reply);
        }
        CommandEvent::WorkflowFinished { name, result } => {
            app.command_status = None;
            app.command_cancel = None;
            app.workflow_view = None;
            match result {
                Ok(report) => {
                    app.cells.push(Cell::Notice(format!(
                        "workflow {name} finished\n\n{report}"
                    )));
                    // The report joins the conversation as a follow-up, so the
                    // next turn can act on it without the user pasting it back.
                    session.queue_follow_up(AgentMessage::user(format!(
                        "The /{name} workflow finished and reported:\n\n{report}"
                    )));
                }
                Err(error) => app
                    .cells
                    .push(Cell::Error(format!("workflow {name} failed: {error}"))),
            }
        }
        CommandEvent::WorkflowStarted(record) => {
            app.command_status = Some(format!("running workflow {}", record.name));
            app.workflow_view = Some(WorkflowView::new(record));
        }
        CommandEvent::WorkflowCancelled => {
            app.command_status = None;
            app.command_cancel = None;
        }
    }
}

fn command_items(
    prompt_templates: &[super_coding::prompts::PromptTemplate],
    skills: &[super_coding::skills::Skill],
    workflows: &[super_coding::workflows::SavedWorkflow],
) -> (Vec<SelectItem>, Vec<CompletionReplacement>) {
    let mut replacements = Vec::new();
    let mut items: Vec<SelectItem> = slash_commands::commands()
        .enumerate()
        .map(|(value, command)| {
            replacements.push(CompletionReplacement::CommandName(command.name.to_string()));
            SelectItem {
                label: command.name.to_string(),
                detail: Some(match command.argument_hint {
                    Some(hint) => format!("{hint}  {}", command.description),
                    None => command.description.to_string(),
                }),
                value,
            }
        })
        .collect();
    for template in prompt_templates {
        let value = items.len();
        let detail = if template.description.is_empty() {
            "Prompt template".to_string()
        } else {
            format!("Prompt: {}", template.description)
        };
        items.push(SelectItem {
            label: template.name.clone(),
            detail: Some(detail),
            value,
        });
        replacements.push(CompletionReplacement::CommandName(template.name.clone()));
    }
    let mut used_names = items
        .iter()
        .map(|item| item.label.clone())
        .collect::<HashSet<_>>();
    for workflow in workflows {
        if !used_names.insert(workflow.name.clone()) {
            continue;
        }
        let value = items.len();
        items.push(SelectItem {
            label: workflow.name.clone(),
            detail: Some(if workflow.description.is_empty() {
                "Saved workflow".into()
            } else {
                format!("Workflow: {}", workflow.description)
            }),
            value,
        });
        replacements.push(CompletionReplacement::CommandName(workflow.name.clone()));
    }
    for skill in skills {
        if !used_names.insert(skill.name.clone()) {
            continue;
        }
        let value = items.len();
        items.push(SelectItem {
            label: skill.name.clone(),
            detail: Some(format!("Skill: {}", skill.description)),
            value,
        });
        replacements.push(CompletionReplacement::Skill {
            prefix: format!("/{}", skill.name),
            sigil: '/',
            name: skill.name.clone(),
        });
    }
    (items, replacements)
}

fn command_query(text: &str) -> Option<&str> {
    let query = text.strip_prefix('/')?;
    if text.contains('\n') || query.chars().any(char::is_whitespace) {
        return None;
    }
    Some(query)
}

fn command_argument_items(
    session: &Arc<super_coding::AgentSession>,
    command: &str,
    query: &str,
) -> Option<(Vec<SelectItem>, Vec<CompletionReplacement>)> {
    let mut candidates: Vec<(String, Option<String>, String, String)> = match command {
        "model" => {
            let copilot_models = super_ai::auth::stored_oauth_model_ids("github-copilot");
            session
                .registry()
                .all()
                .iter()
                .filter(|model| account_allows_model(model, copilot_models.as_deref()))
                .map(|model| {
                    let replacement = format!("{}/{}", model.provider, model.id);
                    (
                        model.id.clone(),
                        Some(model.provider.clone()),
                        replacement.clone(),
                        format!("{replacement} {}", model.display_name()),
                    )
                })
                .collect()
        }
        "thinking" if session.model().reasoning => session
            .model()
            .supported_thinking_levels()
            .iter()
            .map(|level| {
                let value = level.as_str().to_string();
                (value.clone(), None, value.clone(), value)
            })
            .collect(),
        "thinking" => Vec::new(),
        "login" => super_ai::registry::BUILTIN_PROVIDER_IDS
            .iter()
            .copied()
            .chain(["typesafe", "llama.cpp"])
            .map(|provider| {
                (
                    provider.to_string(),
                    Some("provider authentication".into()),
                    provider.to_string(),
                    provider.to_string(),
                )
            })
            .collect(),
        "webmcp" => [
            ("connect", "Connect to Chrome"),
            ("list", "Show active page tools"),
            ("disconnect", "Disconnect from Chrome"),
        ]
        .into_iter()
        .map(|(value, detail)| {
            (
                value.to_string(),
                Some(detail.to_string()),
                value.to_string(),
                value.to_string(),
            )
        })
        .collect(),
        _ => return None,
    };

    let prepared = super_tui::fuzzy::PreparedFuzzyQuery::new(query);
    let mut ranked = candidates
        .drain(..)
        .filter_map(|candidate| prepared.score(&candidate.3).map(|score| (candidate, score)))
        .collect::<Vec<_>>();
    ranked.sort_by(|(left, left_score), (right, right_score)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.0.cmp(&right.0))
    });

    let mut replacements = Vec::with_capacity(ranked.len());
    let items = ranked
        .into_iter()
        .enumerate()
        .map(|(value, ((label, detail, replacement, _), _))| {
            replacements.push(CompletionReplacement::CommandArgument {
                command: command.to_string(),
                value: replacement,
            });
            SelectItem {
                label,
                detail,
                value,
            }
        })
        .collect();
    Some((items, replacements))
}

fn skill_token_query(
    editor: &Editor,
    skills: &[super_coding::skills::Skill],
) -> Option<(String, char, String)> {
    let before = editor.current_line_before_cursor();
    let token_start = before
        .char_indices()
        .rev()
        .find_map(|(index, character)| character.is_whitespace().then_some(index + 1))
        .unwrap_or(0);
    let token = &before[token_start..];
    let sigil = match token.chars().next()? {
        '$' => '$',
        '/' if token_start > 0 => '/',
        _ => return None,
    };
    let preceding = before[..token_start].trim();
    if sigil == '/'
        && !preceding.is_empty()
        && !super_coding::skills::parse_invocation(preceding, skills)
            .is_some_and(|invocation| invocation.request.is_empty())
    {
        return None;
    }
    Some((
        token.to_string(),
        sigil,
        token[sigil.len_utf8()..].to_string(),
    ))
}

fn skill_completion(
    prefix: String,
    sigil: char,
    skills: &[super_coding::skills::Skill],
) -> (Vec<SelectItem>, Vec<CompletionReplacement>) {
    let mut replacements = Vec::with_capacity(skills.len());
    let items = skills
        .iter()
        .enumerate()
        .map(|(value, skill)| {
            replacements.push(CompletionReplacement::Skill {
                prefix: prefix.clone(),
                sigil,
                name: skill.name.clone(),
            });
            SelectItem {
                label: skill.name.clone(),
                detail: Some(skill.description.clone()),
                value,
            }
        })
        .collect();
    (items, replacements)
}

fn sync_command_menu(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    prompt_templates: &[super_coding::prompts::PromptTemplate],
    skills: &[super_coding::skills::Skill],
    workflows: &[super_coding::workflows::SavedWorkflow],
) {
    let text = app.editor.text();
    if let Some(query) = command_query(&text) {
        let (items, mut replacements) = command_items(prompt_templates, skills, workflows);
        for replacement in &mut replacements {
            if let CompletionReplacement::Skill { prefix, .. } = replacement {
                *prefix = format!("/{query}");
            }
        }
        let mut list = SelectList::new("Commands", items, app.theme.clone());
        list.max_visible = 8;
        list.set_filter(query.to_string());
        app.command_menu = Some(CommandCompletion { list, replacements });
    } else if let Some((prefix, sigil, query)) = skill_token_query(&app.editor, skills) {
        let (items, replacements) = skill_completion(prefix, sigil, skills);
        let mut list = SelectList::new("Skills", items, app.theme.clone());
        list.max_visible = 8;
        list.set_filter(query);
        app.command_menu = Some(CommandCompletion { list, replacements });
    } else if let Some(text) = text.strip_prefix('/')
        && !text.contains('\n')
        && let Some((command, query)) = text.split_once(' ')
        && let Some((items, replacements)) = command_argument_items(session, command, query)
        && !items.is_empty()
    {
        let mut list = SelectList::new(format!("/{command}"), items, app.theme.clone());
        list.max_visible = 8;
        app.command_menu = Some(CommandCompletion { list, replacements });
    } else {
        app.command_menu = None;
    }
    app.file_menu = None;
}

fn path_token_boundary(character: char) -> bool {
    matches!(character, ' ' | '\t' | '"' | '\'' | '=')
}

fn file_completion_prefix(editor: &Editor) -> Option<String> {
    let text = editor.current_line_before_cursor();
    if let Some(start) = text.rfind("@\"")
        && (start == 0
            || text[..start].chars().next_back().is_some_and(|character| {
                path_token_boundary(character) || matches!(character, '(' | '[' | '{' | '<' | '`')
            }))
        && !text[start + 2..].contains('"')
    {
        return Some(text[start..].to_string());
    }
    let start = text
        .char_indices()
        .rev()
        .find_map(|(index, character)| {
            path_token_boundary(character).then_some(index + character.len_utf8())
        })
        .unwrap_or(0);
    let mut token = &text[start..];
    while let Some(first) = token.chars().next() {
        let closer = match first {
            '(' => ')',
            '[' => ']',
            '{' => '}',
            '<' => '>',
            '`' => '`',
            _ => break,
        };
        if token[1..].contains(closer) {
            break;
        }
        token = &token[1..];
    }
    token.starts_with('@').then(|| token.to_string())
}

fn file_completion_label(path: &str) -> String {
    let path = path.trim_end_matches('/');
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn reset_file_search(app: &mut App, file_search: &mut FileSearchService) {
    file_search.cancel();
    app.file_menu = None;
    app.file_search_request = None;
    app.file_search_pending = false;
}

fn sync_file_menu(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    file_search: &mut FileSearchService,
) {
    if app.command_menu.is_some() {
        reset_file_search(app, file_search);
        return;
    }
    let Some(prefix) = file_completion_prefix(&app.editor) else {
        reset_file_search(app, file_search);
        return;
    };
    let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
    let Some(query) = FileSearchQuery::from_prefix(&cwd, dirs::home_dir().as_deref(), &prefix)
    else {
        reset_file_search(app, file_search);
        return;
    };
    let ticket = file_search.search(query);
    app.file_search_request = Some(ticket.request_id);
    app.file_search_pending = true;
}

fn apply_file_search_result(app: &mut App, result: FileSearchResult) {
    if app.file_search_request != Some(result.request_id)
        || file_completion_prefix(&app.editor).as_deref() != Some(result.prefix.as_str())
    {
        return;
    }
    app.file_search_request = None;
    app.file_search_pending = false;
    if result.values.is_empty() {
        app.file_menu = None;
        return;
    }
    let items = result
        .values
        .iter()
        .enumerate()
        .map(|(value, candidate)| SelectItem {
            label: format!(
                "{}{}",
                file_completion_label(&candidate.path),
                if candidate.is_directory { "/" } else { "" }
            ),
            detail: Some(candidate.path.trim_end_matches('/').to_string()),
            value,
        })
        .collect();
    let title = if result.index_limited {
        "Files (500000-entry index limit)"
    } else {
        "Files"
    };
    let mut list = SelectList::new(title, items, app.theme.clone());
    list.max_visible = 8;
    app.file_menu = Some(FileCompletion {
        prefix: result.prefix,
        list,
        values: result.values,
    });
}

fn handle_file_menu_key(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    file_search: &mut FileSearchService,
    key: &KeyEvent,
) -> bool {
    let Some(menu) = app.file_menu.as_mut() else {
        return false;
    };
    match key.key {
        Key::Escape => {
            reset_file_search(app, file_search);
            true
        }
        Key::Up => {
            menu.list.move_selection(-1);
            true
        }
        Key::Down => {
            menu.list.move_selection(1);
            true
        }
        Key::Tab | Key::Enter if app.file_search_pending => true,
        Key::Tab | Key::Enter if !key.ctrl && !key.alt && !key.shift => {
            let selected = menu.list.current().map(|item| item.value);
            let prefix = menu.prefix.clone();
            let value = selected
                .and_then(|value| menu.values.get(value))
                .map(|value| {
                    let needs_quotes = value.quoted || value.path.contains(' ');
                    if needs_quotes {
                        if value.is_directory {
                            format!("@\"{}", value.path)
                        } else {
                            format!("@\"{}\" ", value.path)
                        }
                    } else if value.is_directory {
                        format!("@{}", value.path)
                    } else {
                        format!("@{} ", value.path)
                    }
                });
            app.file_menu = None;
            if let Some(value) = value {
                app.editor.replace_prefix_before_cursor(&prefix, &value);
                sync_file_menu(app, session, file_search);
            }
            true
        }
        _ => false,
    }
}

fn handle_command_menu_key(app: &mut App, key: &KeyEvent) -> Option<CommandMenuAction> {
    let menu = app.command_menu.as_mut()?;
    match key.key {
        Key::Escape => {
            app.command_menu = None;
            Some(CommandMenuAction::Handled)
        }
        Key::Up => {
            menu.list.move_selection(-1);
            Some(CommandMenuAction::Handled)
        }
        Key::Down => {
            menu.list.move_selection(1);
            Some(CommandMenuAction::Handled)
        }
        Key::Tab if !key.ctrl && !key.alt && !key.shift => {
            let selected = menu
                .list
                .current()
                .and_then(|item| menu.replacements.get(item.value))
                .cloned();
            if let Some(selected) = selected {
                apply_completion(&mut app.editor, &selected);
                app.command_menu = None;
            }
            Some(CommandMenuAction::Handled)
        }
        Key::Enter if !key.ctrl && !key.alt && !key.shift => {
            let selected = menu
                .list
                .current()
                .and_then(|item| menu.replacements.get(item.value))
                .cloned();
            let is_skill = selected
                .as_ref()
                .is_some_and(|selected| matches!(selected, CompletionReplacement::Skill { .. }));
            if let Some(selected) = selected {
                apply_completion(&mut app.editor, &selected);
            }
            app.command_menu = None;
            if is_skill {
                Some(CommandMenuAction::Handled)
            } else {
                Some(CommandMenuAction::Submit(app.editor.take_submission()))
            }
        }
        _ => None,
    }
}

fn apply_completion(editor: &mut Editor, replacement: &CompletionReplacement) {
    match replacement {
        CompletionReplacement::CommandName(name) => editor.set_text(&format!("/{name} ")),
        CompletionReplacement::CommandArgument { command, value } => {
            editor.set_text(&format!("/{command} {value}"));
        }
        CompletionReplacement::Skill {
            prefix,
            sigil,
            name,
        } => {
            editor.replace_prefix_before_cursor(prefix, &format!("{sigil}{name} "));
        }
    }
}

fn slash_invocable_skills(resources: &InteractiveResources) -> Vec<super_coding::skills::Skill> {
    let reserved = slash_commands::commands()
        .map(|command| command.name)
        .chain(
            resources
                .prompt_templates
                .iter()
                .map(|template| template.name.as_str()),
        )
        .collect::<HashSet<_>>();
    resources
        .skills
        .iter()
        .filter(|skill| !reserved.contains(skill.name.as_str()))
        .cloned()
        .collect()
}

/// Whether the submission is a skill command: it names skills the way the
/// session expands them (`/name` at its start for a name that is no
/// command or prompt template of the terminal, `/skill:name`, `$name`).
/// The answer is the text the session gets, as the model would read it
/// unexpanded: the session writes the skills into the conversation where
/// the message arrives, as it does in every other mode, and keeps what the
/// user typed beside them. A named skill that cannot be read is an error
/// here, so the user hears of it before anything is sent.
fn prepare_skill_input(
    submission: &EditorSubmission,
    resources: &InteractiveResources,
) -> Result<Option<String>> {
    let display = submission.display_text.trim();
    let skills = if display.starts_with("/skill:")
        || display
            .split_whitespace()
            .any(|token| token.starts_with('$'))
    {
        resources.skills.clone()
    } else {
        slash_invocable_skills(resources)
    };
    let Some(invocation) = super_coding::skills::parse_invocation(display, &skills) else {
        return Ok(None);
    };
    for name in &invocation.skill_names {
        let skill = skills
            .iter()
            .find(|skill| &skill.name == name)
            .with_context(|| format!("invoked skill `{name}` is not available"))?;
        super_coding::skills::load(skill)?;
    }
    Ok(Some(submission.text.trim().to_string()))
}

pub(crate) use super_coding::user_text::{stored_user_text, visible_user_text};

fn queue_user_message(
    session: &Arc<super_coding::AgentSession>,
    display_text: String,
    model_text: String,
    follow_up: bool,
    prompt_mode: PromptMode,
) {
    let stored_text = stored_user_text(&display_text, &model_text);
    let message = AgentMessage::user(stored_text);
    if follow_up {
        session.queue_follow_up_with_mode(message, prompt_mode);
    } else {
        session.queue_steering_with_mode(message, prompt_mode);
    }
}

fn voice_space(event: &InputEvent) -> Option<bool> {
    match event {
        InputEvent::Key(key) if *key == KeyEvent::char(' ') => Some(true),
        InputEvent::KeyRelease(key) if *key == KeyEvent::char(' ') => Some(false),
        _ => None,
    }
}

fn stop_voice(app: &mut App) {
    if let Some(recording) = &app.recording {
        recording.stop();
        app.voice_busy = true;
        app.cells.push(Cell::Notice("transcribing voice…".into()));
    }
}

fn voice_input(
    app: &mut App,
    event: &InputEvent,
    backend: crate::voice::Backend,
    language: &str,
    tx: &mpsc::UnboundedSender<CommandEvent>,
) -> bool {
    if app.voice_mode == VoiceMode::Off {
        return false;
    }
    let Some(pressed) = voice_space(event) else {
        return false;
    };
    if app.recording.is_none()
        && (app.picker.is_some()
            || app.secret_prompt.is_some()
            || app.btw_panel.is_some()
            || app.workflow_view.is_some()
            || app.job_view.is_some()
            || app.task_view.is_some())
    {
        return false;
    }
    if app.voice_busy {
        return true;
    }
    if !pressed {
        if app.voice_mode == VoiceMode::Hold && app.recording.is_some() {
            stop_voice(app);
        }
        return true;
    }
    // Allow /voice off, /config, and other slash commands to be typed normally.
    if app.recording.is_none() && app.editor.text().starts_with('/') {
        return false;
    }
    if app.recording.is_some() {
        if app.voice_mode == VoiceMode::Tap {
            stop_voice(app);
        }
    } else if !app.voice_busy {
        match crate::voice::start(backend, language.to_owned()) {
            Ok((recording, mut events)) => {
                let generation = app.voice_generation;
                let tx = tx.clone();
                tokio::spawn(async move {
                    while let Some(event) = events.recv().await {
                        let command = match event {
                            crate::voice::Event::Preview(text) => {
                                CommandEvent::VoicePreview { generation, text }
                            }
                            crate::voice::Event::Finished(result) => {
                                CommandEvent::VoiceFinished { generation, result }
                            }
                        };
                        if tx.send(command).is_err() {
                            break;
                        }
                    }
                });
                app.recording = Some(recording);
                app.voice_preview = Some(String::new());
                app.cells.push(Cell::Notice(format!(
                    "recording voice ({})… (Esc cancels)",
                    backend.name()
                )));
            }
            Err(error) => app
                .cells
                .push(Cell::Error(format!("could not record voice: {error:#}"))),
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn handle_input(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    event: &InputEvent,
    args: &Args,
    resources: &mut InteractiveResources,
    running_task: &mut Option<tokio::task::JoinHandle<()>>,
    file_search: &mut FileSearchService,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) -> Flow {
    note_user_activity(app);

    if app.recording.is_some()
        && matches!(event, InputEvent::Key(key) if key.key == Key::Escape || *key == KeyEvent::ctrl('c'))
    {
        app.recording = None;
        app.voice_preview = None;
        app.voice_generation = app.voice_generation.wrapping_add(1);
        app.cells
            .push(Cell::Notice("voice recording cancelled".into()));
        return Flow::Continue;
    }
    if voice_input(
        app,
        event,
        crate::voice::Backend::parse(
            resources
                .settings
                .voice_backend
                .as_deref()
                .unwrap_or("local"),
        )
        .unwrap_or(crate::voice::Backend::Local),
        resources.settings.voice_language.as_deref().unwrap_or("en"),
        command_tx,
    ) {
        return Flow::Continue;
    }
    if matches!(event, InputEvent::KeyRelease(_)) {
        return Flow::Continue;
    }

    if app.btw_panel.is_some() {
        if let InputEvent::Key(key) = event
            && matches!(key.key, Key::Escape | Key::Enter)
        {
            if let Some(panel) = app.btw_panel.take()
                && let Some(cancel) = panel.cancel
            {
                cancel.cancel();
            }
            app.btw_request_id = app.btw_request_id.wrapping_add(1);
        }
        return Flow::Continue;
    }

    if app.secret_prompt.is_some() {
        return handle_secret_prompt(app, session, event, command_tx);
    }

    // The progress view owns the keyboard while it is open, so that `x`, `p`,
    // and the arrow keys steer the run rather than the editor.
    if let Some(view) = &mut app.workflow_view {
        if let InputEvent::Key(key) = event {
            match view.handle_key(key) {
                ViewAction::None => {}
                ViewAction::Close => app.workflow_view = None,
                ViewAction::Save => {
                    let run = view.run.id;
                    open_workflow_save_picker(app, run);
                }
                // As `/tasks` and the stop key stop it: no notice.
                ViewAction::StopRun => session.stop_workflow_run(&view.run),
            }
        }
        return Flow::Continue;
    }

    if let Some(view) = &mut app.job_view {
        if let InputEvent::Key(key) = event
            && view.handle_key(key) == JobViewAction::Close
        {
            app.job_view = None;
        }
        return Flow::Continue;
    }

    if let Some(view) = &mut app.task_view {
        if let InputEvent::Key(key) = event
            && view.handle_key(key, session) == TaskViewAction::Close
        {
            app.task_view = None;
        }
        return Flow::Continue;
    }

    if sessions_ui::is_open(&app.sessions) {
        if let InputEvent::Key(key) = event {
            sessions_ui::handle_key(app, session, key, command_tx);
        }
        return Flow::Continue;
    }

    // Picker input intercepts everything.
    if app.picker.is_some() {
        if let InputEvent::Key(key) = event {
            let mode = session.mode();
            let flow = handle_picker_key(app, session, key, resources, command_tx);
            if session.mode() != mode {
                rebuild_system_prompt(session, args, resources);
            }
            return flow;
        }
        return Flow::Continue;
    }

    if let InputEvent::Key(key) = event
        && handle_file_menu_key(app, session, file_search, key)
    {
        return Flow::Continue;
    }

    if let InputEvent::Key(key) = event
        && let Some(action) = handle_command_menu_key(app, key)
    {
        return match action {
            CommandMenuAction::Handled => Flow::Continue,
            CommandMenuAction::Submit(submission) => {
                let command = submission.text.trim().strip_prefix('/').unwrap_or("");
                if command.is_empty() {
                    Flow::Continue
                } else {
                    run_slash_command(
                        app,
                        session,
                        command,
                        args,
                        resources,
                        running_task,
                        command_tx,
                    )
                }
            }
        };
    }

    if let InputEvent::Key(key) = event
        && key.key == Key::Escape
        && app.file_search_pending
    {
        reset_file_search(app, file_search);
        return Flow::Continue;
    }

    if let InputEvent::Key(key) = event {
        // Ctrl+C interrupts active work. At idle it clears once and exits on
        // a second press, matching Pi's editor behavior.
        if *key == KeyEvent::ctrl('c') {
            if let Some(cancel) = app.command_cancel.take() {
                cancel.cancel();
                app.command_status = None;
                app.cells.push(Cell::Notice("command cancelled".into()));
                return Flow::Continue;
            }
            if app.working {
                abort_active(app, session);
                app.ctrl_c_armed = false;
                return Flow::Continue;
            }
            if app.ctrl_c_armed {
                return Flow::Quit;
            }
            app.ctrl_c_armed = true;
            app.editor.clear();
            app.command_menu = None;
            reset_file_search(app, file_search);
            return Flow::Continue;
        }
        app.ctrl_c_armed = false;

        if matches!(app.keybindings.action_for(key), Some(Action::Quit)) {
            if app.editor.is_empty() {
                return Flow::Quit;
            }
            app.editor.delete_forward();
            sync_command_menu(
                app,
                session,
                &resources.prompt_templates,
                &resources.skills,
                &resources.saved_workflows,
            );
            sync_file_menu(app, session, file_search);
            return Flow::Continue;
        }

        if key.key == Key::Escape {
            if let Some(cancel) = app.command_cancel.take() {
                cancel.cancel();
                app.command_status = None;
                app.cells.push(Cell::Notice("command cancelled".into()));
                return Flow::Continue;
            }
            if app.working {
                abort_active(app, session);
                return Flow::Continue;
            }
            if app.escape_armed {
                app.escape_armed = false;
                open_tree_picker(app, session);
                return Flow::Continue;
            }
            app.escape_armed = true;
            return Flow::Continue;
        }
        app.escape_armed = false;

        let actions = app.keybindings.actions_for(key);
        if actions.contains(&Action::StopBackgroundTasks) {
            if let Some(count) = task_ui::stop_all(session) {
                app.cells.push(Cell::Notice(task_ui::stopped_line(count)));
                return Flow::Continue;
            }
            if actions.len() == 1 {
                // The key of its own does nothing while no task runs.
                return Flow::Continue;
            }
        }
        let action = actions
            .iter()
            .copied()
            .find(|action| !action.is_conditional());
        match action {
            Some(Action::Newline) => {
                app.editor.newline();
                app.command_menu = None;
                reset_file_search(app, file_search);
                return Flow::Continue;
            }
            Some(Action::CycleModel) => {
                cycle_model(session, &resources.enabled_models, 1);
                return Flow::Continue;
            }
            Some(Action::CycleModelBackward) => {
                cycle_model(session, &resources.enabled_models, -1);
                return Flow::Continue;
            }
            Some(Action::SelectModel) => {
                open_model_picker(app, session, None, command_tx);
                return Flow::Continue;
            }
            Some(Action::CycleThinking) => {
                if !session.model().reasoning {
                    app.cells
                        .push(Cell::Notice("this model has no thinking levels".into()));
                    return Flow::Continue;
                }
                let levels = session.model().supported_thinking_levels();
                let current = session.thinking_level();
                let pos = levels.iter().position(|l| *l == current).unwrap_or(0);
                session.set_thinking_level(levels[(pos + 1) % levels.len()]);
                update_thinking_border(app, session.thinking_level());
                return Flow::Continue;
            }
            Some(Action::ToggleThinking) => {
                app.hide_thinking = !app.hide_thinking;
                return Flow::Continue;
            }
            Some(Action::ExpandTools) => {
                app.expand_tools = !app.expand_tools;
                return Flow::Continue;
            }
            Some(Action::QueueFollowUp) => {
                let submission = app.editor.take_submission();
                app.command_menu = None;
                reset_file_search(app, file_search);
                if !submission.text.trim().is_empty() {
                    let model_text = match prepare_skill_input(&submission, resources) {
                        Ok(Some(text)) => text,
                        Ok(None) => submission.text.trim().to_string(),
                        Err(error) => {
                            app.cells
                                .push(Cell::Error(format!("could not invoke skill: {error:#}")));
                            return Flow::Continue;
                        }
                    };
                    let display_text = submission.display_text.trim().to_string();
                    if app.working {
                        queue_user_message(
                            session,
                            display_text,
                            model_text,
                            true,
                            PromptMode::Ordinary,
                        );
                    } else {
                        submit_with_display(
                            app,
                            session,
                            display_text,
                            model_text,
                            running_task,
                            command_tx,
                        );
                    }
                }
                return Flow::Continue;
            }
            Some(Action::Dequeue) => {
                restore_queued_to_editor(app, session);
                return Flow::Continue;
            }
            Some(Action::CopyLastResponse) => {
                copy_last_response(app);
                return Flow::Continue;
            }
            _ => {}
        }
    }

    // Enter -> submit or queue steering.
    if let Some(submission) = app.editor.handle_event(event) {
        app.command_menu = None;
        reset_file_search(app, file_search);
        let text = submission.text.trim().to_string();
        let display_text = submission.display_text.trim().to_string();
        if text.is_empty() {
            return Flow::Continue;
        }
        match prepare_skill_input(&submission, resources) {
            Ok(Some(model_text)) => {
                if app.working {
                    queue_user_message(
                        session,
                        display_text,
                        model_text,
                        false,
                        PromptMode::Ordinary,
                    );
                } else {
                    submit_with_display(
                        app,
                        session,
                        display_text,
                        model_text,
                        running_task,
                        command_tx,
                    );
                }
                return Flow::Continue;
            }
            Ok(None) => {}
            Err(error) => {
                app.cells
                    .push(Cell::Error(format!("could not invoke skill: {error:#}")));
                return Flow::Continue;
            }
        }
        if let Some(command) = text.strip_prefix('/') {
            return run_slash_command(
                app,
                session,
                command,
                args,
                resources,
                running_task,
                command_tx,
            );
        }
        if let Some(shell) = text.strip_prefix('!') {
            if shell.trim_start_matches('!').trim().is_empty() {
                if app.working {
                    queue_user_message(session, display_text, text, false, PromptMode::Ordinary);
                } else {
                    submit_with_display(app, session, display_text, text, running_task, command_tx);
                }
            } else {
                start_shell_passthrough(app, session, shell.to_string(), command_tx);
            }
            return Flow::Continue;
        }
        let prompt_mode = session.prompt_mode_for(&text);
        if prompt_mode == PromptMode::Workflow
            && let Some(trigger) = workflow_trigger(&text)
        {
            app.cells.push(Cell::Notice(format!(
                "running this as a dynamic workflow ({trigger}) · /workflows opens the progress view"
            )));
        }
        if app.working {
            queue_user_message(session, display_text, text, false, prompt_mode);
        } else {
            submit_with_display_in_mode(
                app,
                session,
                display_text,
                text,
                prompt_mode,
                running_task,
                command_tx,
            );
        }
    } else {
        sync_command_menu(
            app,
            session,
            &resources.prompt_templates,
            &resources.skills,
            &resources.saved_workflows,
        );
        sync_file_menu(app, session, file_search);
    }
    Flow::Continue
}

/// The keyword or phrase in a typed prompt that asks for a workflow.
///
/// Matching is on whole words, so `myworkflow`, `workflow_name`, and a path
/// such as `src/workflows/run.rs` do not start one by accident.
fn handle_secret_prompt(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    event: &InputEvent,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) -> Flow {
    match event {
        InputEvent::KeyRelease(_) => {}
        InputEvent::Paste(text) => {
            if let Some(prompt) = &mut app.secret_prompt {
                prompt.value.push_str(text.trim());
            }
        }
        InputEvent::Key(key) => match key.key {
            Key::Escape => {
                let login = app.secret_prompt.as_ref().is_some_and(|prompt| {
                    matches!(
                        &prompt.kind,
                        SecretPromptKind::ApiKey(_)
                            | SecretPromptKind::ProviderConfig(_)
                            | SecretPromptKind::AnthropicManual(_)
                            | SecretPromptKind::OpenRouterManual(_)
                            | SecretPromptKind::GitHubEnterpriseDomain
                            | SecretPromptKind::GoogleApplicationDefault
                            | SecretPromptKind::AwsProfile
                    )
                });
                app.secret_prompt = None;
                if login {
                    app.pending_account_add = None;
                }
                app.cells.push(Cell::Notice(if login {
                    "login cancelled".into()
                } else {
                    "input cancelled".into()
                }));
            }
            Key::Backspace => {
                if let Some(prompt) = &mut app.secret_prompt {
                    prompt.value.pop();
                }
            }
            Key::Enter => {
                let Some(prompt) = app.secret_prompt.take() else {
                    return Flow::Continue;
                };
                let key = prompt.value.trim();
                if key.is_empty()
                    && !matches!(&prompt.kind, SecretPromptKind::GitHubEnterpriseDomain)
                    && !matches!(&prompt.kind, SecretPromptKind::TreeLabel(_))
                {
                    let message = match &prompt.kind {
                        SecretPromptKind::BranchSummary(_) => {
                            "summary instructions cannot be empty"
                        }
                        SecretPromptKind::SessionRename(_) => "session name cannot be empty",
                        SecretPromptKind::WorkflowName(..) => "workflow name cannot be empty",
                        _ => "authentication input cannot be empty",
                    };
                    app.cells.push(Cell::Error(message.into()));
                } else {
                    match prompt.kind {
                        SecretPromptKind::ApiKey(provider) => {
                            match super_ai::auth::store_api_key(&provider, key) {
                                Ok(()) => {
                                    if provider == "cursor" {
                                        app.model_catalog = None;
                                    }
                                    app.cells.push(Cell::Notice(format!(
                                        "saved API key for {provider}"
                                    )));
                                    complete_account_add(app, &provider, true);
                                }
                                Err(error) => {
                                    complete_account_add(app, &provider, false);
                                    app.cells.push(Cell::Error(format!(
                                        "could not save API key: {error:#}"
                                    )))
                                }
                            }
                        }
                        SecretPromptKind::ProviderConfig(provider) => {
                            let parts = key.split('|').map(str::trim).collect::<Vec<_>>();
                            let configured = match provider.as_str() {
                                "google-vertex" if parts.len() == 3 => {
                                    let mut env = std::collections::BTreeMap::new();
                                    env.insert("GOOGLE_CLOUD_PROJECT".into(), parts[1].into());
                                    env.insert("GOOGLE_CLOUD_LOCATION".into(), parts[2].into());
                                    super_ai::auth::store_api_key_with_env(&provider, parts[0], env)
                                }
                                "cloudflare-workers-ai" if parts.len() == 2 => {
                                    let mut env = std::collections::BTreeMap::new();
                                    env.insert("CLOUDFLARE_ACCOUNT_ID".into(), parts[1].into());
                                    super_ai::auth::store_api_key_with_env(&provider, parts[0], env)
                                }
                                "cloudflare-ai-gateway" if parts.len() == 3 => {
                                    let mut env = std::collections::BTreeMap::new();
                                    env.insert("CLOUDFLARE_ACCOUNT_ID".into(), parts[1].into());
                                    env.insert("CLOUDFLARE_GATEWAY_ID".into(), parts[2].into());
                                    super_ai::auth::store_api_key_with_env(&provider, parts[0], env)
                                }
                                "databricks-unity-gateway" | "snowflake-cortex"
                                    if parts.len() == 2 =>
                                {
                                    super_ai::auth::store_gateway_credential(
                                        &provider, parts[0], parts[1],
                                    )
                                }
                                "databricks-unity-gateway" => Err(anyhow::anyhow!(
                                    "Databricks login needs TOKEN|WORKSPACE_URL. Enter a non-empty bearer token and an HTTP or HTTPS workspace root"
                                )),
                                "snowflake-cortex" => Err(anyhow::anyhow!(
                                    "Snowflake login needs PAT|ACCOUNT_OR_GATEWAY_URL. Enter a non-empty PAT and an HTTP or HTTPS account, Cortex, or AI Gateway URL"
                                )),
                                _ => Err(anyhow::anyhow!("invalid value format for {provider}")),
                            };
                            match configured {
                                Ok(()) => {
                                    app.cells.push(Cell::Notice(format!(
                                        "saved authentication for {provider}. Run /reload to apply endpoint settings"
                                    )));
                                    complete_account_add(app, &provider, true);
                                }
                                Err(error) => {
                                    complete_account_add(app, &provider, false);
                                    app.cells.push(Cell::Error(format!(
                                        "could not save authentication: {error:#}"
                                    )))
                                }
                            }
                        }
                        SecretPromptKind::Llama => {
                            let (url, key) = key
                                .split_once('|')
                                .map(|(url, key)| (url.trim(), key.trim()))
                                .unwrap_or((key, "llama.cpp"));
                            let mut env = std::collections::BTreeMap::new();
                            env.insert("LLAMA_BASE_URL".into(), url.to_string());
                            match super_ai::auth::store_api_key_with_env("llama.cpp", key, env) {
                                Ok(()) => app
                                    .cells
                                    .push(Cell::Notice("saved llama.cpp settings".into())),
                                Err(error) => app.cells.push(Cell::Error(format!(
                                    "could not save llama.cpp settings: {error:#}"
                                ))),
                            }
                        }
                        SecretPromptKind::AnthropicManual(pending) => {
                            let input = key.to_string();
                            let cancel = CancellationToken::new();
                            app.command_cancel = Some(cancel.clone());
                            app.command_status = Some("finishing Anthropic login".into());
                            let tx = command_tx.clone();
                            tokio::spawn(async move {
                                let result = super_ai::auth::anthropic::finish_authorization(
                                    &Default::default(),
                                    &pending,
                                    &input,
                                    &cancel,
                                )
                                .await
                                .and_then(|credential| {
                                    super_ai::auth::store_oauth("anthropic", credential)
                                })
                                .map_err(|error| format!("{error:#}"));
                                let _ = tx.send(CommandEvent::BrowserLoginFinished {
                                    provider: "anthropic".into(),
                                    result,
                                });
                            });
                        }
                        SecretPromptKind::OpenRouterManual(pending) => {
                            let input = key.to_string();
                            let cancel = CancellationToken::new();
                            app.command_cancel = Some(cancel.clone());
                            app.command_status = Some("finishing OpenRouter login".into());
                            let tx = command_tx.clone();
                            tokio::spawn(async move {
                                let result = super_ai::auth::openrouter::finish_authorization(
                                    &Default::default(),
                                    &pending,
                                    &input,
                                    &cancel,
                                )
                                .await
                                .and_then(|credential| {
                                    super_ai::auth::store_oauth("openrouter", credential)
                                })
                                .map_err(|error| format!("{error:#}"));
                                let _ = tx.send(CommandEvent::BrowserLoginFinished {
                                    provider: "openrouter".into(),
                                    result,
                                });
                            });
                        }
                        SecretPromptKind::GitHubEnterpriseDomain => {
                            match super_ai::auth::github_copilot::normalize_domain(key) {
                                Ok(domain) => start_provider_device_login(
                                    app,
                                    "github-copilot",
                                    command_tx,
                                    Some(domain),
                                ),
                                Err(error) => app.cells.push(Cell::Error(format!(
                                    "invalid GitHub Enterprise domain: {error:#}"
                                ))),
                            }
                        }
                        SecretPromptKind::GoogleApplicationDefault => {
                            let parts = key.split('|').map(str::trim).collect::<Vec<_>>();
                            if parts.len() != 2 || parts.iter().any(|part| part.is_empty()) {
                                app.cells.push(Cell::Error(
                                    "use PROJECT|LOCATION for Google credentials".into(),
                                ));
                            } else {
                                let mut env = std::collections::BTreeMap::new();
                                env.insert("GOOGLE_CLOUD_PROJECT".into(), parts[0].into());
                                env.insert("GOOGLE_CLOUD_LOCATION".into(), parts[1].into());
                                match super_ai::auth::store_api_key_with_env(
                                    "google-vertex",
                                    "google-application-default-credentials",
                                    env,
                                ) {
                                    Ok(()) => app.cells.push(Cell::Notice(
                                        "saved Google Application Default Credentials settings"
                                            .into(),
                                    )),
                                    Err(error) => app.cells.push(Cell::Error(format!(
                                        "could not save Google settings: {error:#}"
                                    ))),
                                }
                            }
                        }
                        SecretPromptKind::AwsProfile => {
                            let parts = key.split('|').map(str::trim).collect::<Vec<_>>();
                            if parts.is_empty() || parts[0].is_empty() || parts.len() > 2 {
                                app.cells
                                    .push(Cell::Error("use PROFILE or PROFILE|REGION".into()));
                            } else {
                                let mut env = std::collections::BTreeMap::new();
                                env.insert("AWS_PROFILE".into(), parts[0].into());
                                if let Some(region) = parts.get(1).filter(|value| !value.is_empty())
                                {
                                    env.insert("AWS_REGION".into(), (*region).into());
                                }
                                match super_ai::auth::store_api_key_with_env(
                                    "amazon-bedrock",
                                    "",
                                    env,
                                ) {
                                    Ok(()) => app
                                        .cells
                                        .push(Cell::Notice("saved AWS profile settings".into())),
                                    Err(error) => app.cells.push(Cell::Error(format!(
                                        "could not save AWS profile: {error:#}"
                                    ))),
                                }
                            }
                        }
                        SecretPromptKind::TreeLabel(target_id) => {
                            let label = (!key.is_empty()).then(|| key.to_string());
                            match session
                                .manager
                                .lock()
                                .unwrap()
                                .append_label(&target_id, label)
                            {
                                Ok(_) => app.cells.push(Cell::Notice(if key.is_empty() {
                                    "cleared tree entry label".into()
                                } else {
                                    format!("labeled tree entry: {key}")
                                })),
                                Err(error) => app.cells.push(Cell::Error(format!(
                                    "could not label tree entry: {error:#}"
                                ))),
                            }
                        }
                        SecretPromptKind::BranchSummary(target_id) => {
                            start_tree_navigation(
                                app,
                                session,
                                target_id,
                                true,
                                Some(key.to_string()),
                                command_tx,
                            );
                        }
                        SecretPromptKind::SessionRename(path) => {
                            let current = session
                                .manager
                                .lock()
                                .unwrap()
                                .session_file()
                                .is_some_and(|current| current == path);
                            let renamed = if current {
                                session
                                    .manager
                                    .lock()
                                    .unwrap()
                                    .append_session_info(key)
                                    .map(|_| ())
                            } else {
                                super_coding::SessionManager::open(&path).and_then(|mut manager| {
                                    manager.append_session_info(key).map(|_| ())
                                })
                            };
                            match renamed {
                                Ok(()) => {
                                    if current {
                                        set_session_title(app, Some(key.to_string()));
                                    }
                                    app.cells
                                        .push(Cell::Notice(format!("renamed session to {key}")));
                                }
                                Err(error) => app.cells.push(Cell::Error(format!(
                                    "could not rename session: {error:#}"
                                ))),
                            }
                        }
                        SecretPromptKind::WorkflowName(run, location) => {
                            save_workflow_run(app, session, run, location, key);
                        }
                    }
                }
            }
            Key::Char(character) if !key.ctrl && !key.alt => {
                if let Some(prompt) = &mut app.secret_prompt {
                    prompt.value.push(character);
                }
            }
            _ => {}
        },
    }
    Flow::Continue
}

fn abort_active(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    session.abort();
    restore_queued_to_editor(app, session);
}

fn restore_queued_to_editor(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    let text = session
        .reclaim_queued()
        .into_iter()
        .filter_map(|message| match message {
            AgentMessage::User(user) => Some(super_coding::shown_user_text(&user)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if !text.is_empty() {
        app.editor.set_text(&text);
    }
}

fn update_thinking_border(app: &mut App, level: ThinkingLevel) {
    app.editor.border_color_token = if app.editor.text().starts_with('!') {
        "bashMode"
    } else {
        thinking_color_token(level)
    }
    .into();
}

fn thinking_color_token(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "thinkingOff",
        ThinkingLevel::Minimal => "thinkingMinimal",
        ThinkingLevel::Low => "thinkingLow",
        ThinkingLevel::Medium => "thinkingMedium",
        ThinkingLevel::High => "thinkingHigh",
        ThinkingLevel::Xhigh => "thinkingXhigh",
        ThinkingLevel::Max => "thinkingMax",
    }
}

fn copy_last_response(app: &mut App) {
    let text = app.cells.iter().rev().find_map(|cell| match cell {
        Cell::AssistantFinal(text) | Cell::AssistantStreaming(text) => Some(text.clone()),
        _ => None,
    });
    match text {
        Some(text) => {
            copy_text_to_clipboard(&text);
            app.cells
                .push(Cell::Notice("copied last response to clipboard".into()));
        }
        None => app.cells.push(Cell::Notice("nothing to copy".into())),
    }
}

fn copy_text_to_clipboard(text: &str) {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let mut output = std::io::stdout();
    let _ = write!(output, "\x1b]52;c;{encoded}\x07");
    let _ = output.flush();
}

fn cycle_model(
    session: &Arc<super_coding::AgentSession>,
    enabled_models: &[super_ai::Model],
    direction: isize,
) {
    let registry = session.registry();
    let available = registry.available_models();
    let source: Vec<&super_ai::Model> = if enabled_models.is_empty() {
        available.iter().map(|(_, model)| *model).collect()
    } else {
        enabled_models
            .iter()
            .filter(|model| {
                available.iter().any(|(_, candidate)| {
                    candidate.provider == model.provider && candidate.id == model.id
                })
            })
            .collect()
    };
    let copilot_models = super_ai::auth::stored_oauth_model_ids("github-copilot");
    let models = source
        .into_iter()
        .filter(|model| account_allows_model(model, copilot_models.as_deref()))
        .collect::<Vec<_>>();
    if models.is_empty() {
        return;
    }
    let current = session.model();
    let position = models
        .iter()
        .position(|model| model.id == current.id && model.provider == current.provider)
        .unwrap_or(0);
    let next = (position as isize + direction).rem_euclid(models.len() as isize) as usize;
    session.set_model(models[next].clone());
}

fn set_session_title(app: &mut App, title: Option<String>) {
    if app.session_title != title {
        app.session_title = title;
        app.terminal_title_dirty = true;
    }
}

fn sync_session_title(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    let title = session.manager.lock().unwrap().session_name();
    set_session_title(app, title);
    app.title_generation_pending = false;
}

fn maybe_generate_session_title(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    prompt: &str,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    if app.session_title.is_some() || app.title_generation_pending || prompt.trim().is_empty() {
        return;
    }
    app.title_generation_pending = true;
    let session_id = session.manager.lock().unwrap().session_id().to_string();
    let prompt = prompt.to_string();
    let session = session.clone();
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            session.generate_session_title(&prompt, cancel.clone()),
        )
        .await
        .map_err(|_| "session title request timed out".to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
        cancel.cancel();
        let _ = tx.send(CommandEvent::SessionTitleFinished { session_id, result });
    });
}

fn submit(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    text: String,
    running_task: &mut Option<tokio::task::JoinHandle<()>>,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    submit_with_display(app, session, text.clone(), text, running_task, command_tx);
}

fn submit_in_mode(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    text: String,
    prompt_mode: PromptMode,
    running_task: &mut Option<tokio::task::JoinHandle<()>>,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    submit_with_display_in_mode(
        app,
        session,
        text.clone(),
        text,
        prompt_mode,
        running_task,
        command_tx,
    );
}

fn submit_with_display(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    display_text: String,
    model_text: String,
    running_task: &mut Option<tokio::task::JoinHandle<()>>,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    submit_with_display_in_mode(
        app,
        session,
        display_text,
        model_text,
        PromptMode::Ordinary,
        running_task,
        command_tx,
    );
}

fn submit_with_display_in_mode(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    display_text: String,
    model_text: String,
    prompt_mode: PromptMode,
    running_task: &mut Option<tokio::task::JoinHandle<()>>,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    maybe_generate_session_title(app, session, &display_text, command_tx);
    let stored_text = stored_user_text(&display_text, &model_text);
    commands::show(app, session, commands::Shown::Prompt(display_text));
    let session = session.clone();
    *running_task = Some(tokio::spawn(async move {
        session
            .prompt_with_mode(vec![AgentMessage::user(stored_text)], prompt_mode)
            .await;
    }));
}

fn start_shell_passthrough(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    command: String,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    // !! excludes output from the model context.
    let (command, exclude) = match command.strip_prefix('!') {
        Some(rest) => (rest.trim().to_string(), true),
        None => (command.trim().to_string(), false),
    };
    // Attached, `!` runs in the daemon so the session records it; `!!`,
    // kept out of the context, runs here as always.
    #[cfg(unix)]
    if !exclude && attached::shell(app, &command, command_tx) {
        return;
    }
    // In a worktree the command runs there, as the session's Bash does.
    let cwd = session.working_folder();
    let settings = session.settings();
    let shell = settings
        .shell_path
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("SHELL")
                .ok()
                .filter(|path| !cfg!(windows) || std::path::Path::new(path).is_file())
        });
    let command = settings
        .shell_command_prefix
        .filter(|value| !value.trim().is_empty())
        .map(|prefix| format!("{prefix} {command}"))
        .unwrap_or(command);
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some(format!("running !{command}"));
    app.cells.push(Cell::BashExecution {
        command: command.clone(),
        output: String::new(),
        exclude_from_context: exclude,
    });
    let tx = command_tx.clone();
    let session = session.clone();
    tokio::spawn(async move {
        let result =
            run_shell_command(shell.as_deref(), &command, &cwd, exclude, &cancel, &tx).await;
        if let Ok(result) = &result {
            let message = AgentMessage::BashExecution(super_agent::BashExecutionMessage {
                command: result.command.clone(),
                output: result.output.clone(),
                exit_code: result.exit_code,
                cancelled: result.cancelled,
                truncated: result.truncated,
                full_output_path: None,
                exclude_from_context: result.exclude_from_context,
                timestamp: super_ai::now_ms(),
            });
            let _ = session.manager.lock().unwrap().append_message(message);
        }
        let _ = tx.send(CommandEvent::ShellFinished(result));
    });
}

async fn run_shell_command(
    shell: Option<&str>,
    command: &str,
    cwd: &std::path::Path,
    exclude_from_context: bool,
    cancel: &CancellationToken,
    tx: &mpsc::UnboundedSender<CommandEvent>,
) -> std::result::Result<ShellRunResult, String> {
    let mut process = super_agent::tools::shell::command(shell, command, None);
    let shell = process
        .as_std()
        .get_program()
        .to_string_lossy()
        .into_owned();
    process
        .current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        process.as_std_mut().process_group(0);
    }
    let mut child = process.spawn().map_err(|error| format!("Could not start shell {shell}: {error}. Install Bash or set shellPath to an installed Bash, PowerShell, or cmd.exe executable."))?;
    let mut stdout = child.stdout.take().ok_or("shell stdout is not available")?;
    let mut stderr = child.stderr.take().ok_or("shell stderr is not available")?;
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut cancelled = false;
    let mut output = String::new();
    let mut buffer_out = [0_u8; 4096];
    let mut buffer_err = [0_u8; 4096];

    while !stdout_done || !stderr_done {
        tokio::select! {
            _ = cancel.cancelled(), if !cancelled => {
                cancelled = true;
                #[cfg(unix)]
                if let Some(pid) = child.id() {
                    // The child is the leader of its process group.
                    unsafe { libc::kill(-(pid as i32), libc::SIGTERM); }
                }
                let _ = child.kill().await;
            }
            read = stdout.read(&mut buffer_out), if !stdout_done => {
                match read {
                    Ok(0) => stdout_done = true,
                    Ok(length) => append_shell_output(&mut output, &buffer_out[..length], tx),
                    Err(error) => return Err(error.to_string()),
                }
            }
            read = stderr.read(&mut buffer_err), if !stderr_done => {
                match read {
                    Ok(0) => stderr_done = true,
                    Ok(length) => append_shell_output(&mut output, &buffer_err[..length], tx),
                    Err(error) => return Err(error.to_string()),
                }
            }
        }
    }
    let status = child.wait().await.map_err(|error| error.to_string())?;
    let truncated = output.len() > 50_000;
    if truncated {
        output.truncate(50_000);
    }
    Ok(ShellRunResult {
        command: command.to_string(),
        output,
        exit_code: status.code(),
        cancelled,
        truncated,
        exclude_from_context,
    })
}

fn append_shell_output(
    output: &mut String,
    bytes: &[u8],
    tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let chunk = String::from_utf8_lossy(bytes).into_owned();
    if output.len() < 50_001 {
        output.push_str(&chunk);
    }
    let _ = tx.send(CommandEvent::ShellOutput(chunk));
}

fn open_tree_picker(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    let manager = session.manager.lock().unwrap();
    let mut items = Vec::new();
    for (i, entry) in manager.entries().iter().enumerate() {
        use super_coding::SessionEntry;
        let label = match entry {
            SessionEntry::Message { message, .. } => match message {
                AgentMessage::User(u) => {
                    format!("user: {}", preview(&super_coding::shown_user_text(u)))
                }
                AgentMessage::Assistant(a) => format!("assistant: {}", preview(&a.text())),
                AgentMessage::ToolResult(t) => format!("tool: {}", t.tool_name),
                other => other.role().to_string(),
            },
            SessionEntry::Compaction { .. } => "· compaction".into(),
            SessionEntry::BranchSummary { .. } => "· branch summary".into(),
            _ => continue,
        };
        let marker = if Some(entry.id()) == manager.leaf_id() {
            " ← leaf"
        } else {
            ""
        };
        let detail = manager.label_of(entry.id());
        items.push(SelectItem {
            label: format!("{label}{marker}"),
            detail,
            value: i,
        });
    }
    drop(manager);
    if items.is_empty() {
        app.cells.push(Cell::Notice("session is empty".into()));
        return;
    }
    let mut list = SelectList::new(
        "Tree (enter select · ctrl+y copy · ctrl+l label · esc cancel)",
        items,
        app.theme.clone(),
    );
    list.max_visible = 15;
    list.selected = list.items.len().saturating_sub(1);
    app.picker = Some(Picker {
        kind: PickerKind::Tree,
        list,
    });
}

fn open_tree_summary_picker(app: &mut App, target_id: String) {
    let choices = [
        ("No summary", "Move without a summary"),
        ("Summarize", "Keep a summary of the branch that you leave"),
        (
            "Summarize with custom prompt",
            "Add instructions for the branch summary",
        ),
    ];
    let items = choices
        .iter()
        .enumerate()
        .map(|(value, (label, detail))| SelectItem {
            label: (*label).into(),
            detail: Some((*detail).into()),
            value,
        })
        .collect();
    app.picker = Some(Picker {
        kind: PickerKind::TreeSummary(target_id),
        list: SelectList::new("Summarize branch?", items, app.theme.clone()),
    });
}

fn start_tree_navigation(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    target_id: String,
    summarize: bool,
    custom_instructions: Option<String>,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some(if summarize {
        "summarizing branch".into()
    } else {
        "moving in session tree".into()
    });
    let session = session.clone();
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = session
            .navigate_tree(&target_id, summarize, custom_instructions, cancel)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(CommandEvent::TreeNavigationFinished(result));
    });
}

fn open_model_picker(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    pattern: Option<&str>,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let pattern = pattern.map(str::to_owned);
    if let Some(registry) = &app.model_catalog {
        let _ = command_tx.send(CommandEvent::ModelCatalog {
            result: Ok(Arc::clone(registry)),
            pattern,
        });
        return;
    }
    let mut registry = (*session.registry()).clone();
    let platform_models = app.platform_models.clone();
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some("reading account models".into());
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(30), registry.refresh_cursor()) => {
                match result {
                    Ok(Ok(())) => {
                        if let Some(models) = platform_models {
                            registry.replace_provider_models(crate::platform::PROVIDER, models);
                        }
                        Ok(Arc::new(registry))
                    }
                    Ok(Err(error)) => Err(format!("Cursor model discovery failed: {error:#}. Check your connection or use /login cursor, then run /model again")),
                    Err(_) => Err("Cursor model discovery timed out. Check your connection, then run /model again".into()),
                }
            }
            _ = cancel.cancelled() => return,
        };
        let _ = tx.send(CommandEvent::ModelCatalog { result, pattern });
    });
}

/// What the transcript shows under a tool call of `tool_name` whose result
/// is `content`: the text the model gets, except where that is made for
/// the model. A waited `Agent` shows the child's report without the block
/// of its id and usage, and `Skill` the skill's text without the lines
/// around it. `ListAgents` prints its listing to be read, so it is shown
/// as it is.
pub(crate) fn shown_output(tool_name: &str, content: &[super_ai::ContentBlock]) -> String {
    let texts: Vec<&str> = content
        .iter()
        .filter_map(|block| match block {
            super_ai::ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    match tool_name {
        // A waited agent's report, or a forked skill's, without the block of
        // its id and usage that the model gets.
        "Agent" | "Skill" if texts.len() == 2 && texts[1].starts_with("<agent-result>") => {
            texts[0].to_string()
        }
        "Skill" => {
            let text = texts.join("\n");
            match (text.find("<content>\n"), text.rfind("\n</content>")) {
                (Some(start), Some(end)) if start + "<content>\n".len() <= end => {
                    text[start + "<content>\n".len()..end].to_string()
                }
                _ => text,
            }
        }
        _ => texts.join("\n"),
    }
}

/// The startup warnings about tool names ([`crate::setup::tool_name_warnings`])
/// as lines of the transcript: the other modes print them on standard
/// error, which the full-screen terminal would draw over.
fn show_warnings(app: &mut App, warnings: Vec<String>) {
    for warning in warnings {
        app.cells.push(Cell::Notice(format!("warning: {warning}")));
    }
}

/// The `/hotkeys` text. The keys that stop the background tasks and copy
/// the last response are the ones bound to them, since they can move.
fn hotkeys_text(keybindings: &Keybindings) -> String {
    let stop = keybindings
        .key_for(Action::StopBackgroundTasks)
        .map(|key| format!(" · {} stop background tasks while they run", key.label()))
        .unwrap_or_default();
    let copy = keybindings
        .key_for(Action::CopyLastResponse)
        .map(|key| format!("{} copy · ", key.label()))
        .unwrap_or_default();
    format!(
        "Input\n  Enter send · Shift+Enter or Alt+Enter newline · Ctrl+W delete previous word · / commands and skills · $ skills · @ files · ! shell · !! shell outside context\nModels and effort\n  Shift+Tab effort · Ctrl+L select model · Ctrl+P next model · Ctrl+Shift+P previous model\nSession\n  Ctrl+D exit · Esc cancel · Ctrl+C interrupt or clear · double Esc tree{stop}\nDisplay and queues\n  Ctrl+O tools · Ctrl+T thinking · {copy}Ctrl+Enter follow-up · Alt+Up dequeue\nWorkflows\n  /workflow <prompt> runs one task as a workflow · /workflows browses runs\n  arrows select · Enter open · Esc back · j/k scroll · f filter · p pause · x stop · r restart · s save"
    )
}

fn save_default_hint(keybindings: &Keybindings) -> String {
    match keybindings.key_for(Action::SaveDefault) {
        Some(key) => format!("{key} or shift+enter"),
        None => "shift+enter".into(),
    }
}

fn open_model_picker_with_filter(
    app: &mut App,
    registry: &super_ai::Registry,
    filter: Option<&str>,
) {
    let copilot_models = super_ai::auth::stored_oauth_model_ids("github-copilot");
    let models: Vec<super_ai::Model> = registry
        .available_models()
        .into_iter()
        .filter(|(_, model)| account_allows_model(model, copilot_models.as_deref()))
        .map(|(_, model)| model.clone())
        .collect();
    let items: Vec<SelectItem> = models
        .iter()
        .enumerate()
        .map(|(value, model)| SelectItem {
            label: format!("{}/{}", model.provider, model.id),
            detail: Some(model.display_name().to_string()),
            value,
        })
        .collect();
    let mut list = SelectList::new(
        format!(
            "Select model from connected providers · /login connects more (enter uses, {} saves default)",
            save_default_hint(&app.keybindings)
        ),
        items,
        app.theme.clone(),
    );
    list.max_visible = 12;
    if let Some(filter) = filter {
        list.set_filter(filter.to_string());
    }
    app.picker = Some(Picker {
        kind: PickerKind::Model(models),
        list,
    });
}

const THINKING_LEVELS: [ThinkingLevel; 7] = [
    ThinkingLevel::Off,
    ThinkingLevel::Minimal,
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
    ThinkingLevel::Xhigh,
    ThinkingLevel::Max,
];

fn open_thinking_picker(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    if !session.model().reasoning {
        app.cells
            .push(Cell::Notice("this model has no thinking levels".into()));
        return;
    }
    let current = session.thinking_level();
    let supported = session.model().supported_thinking_levels();
    let items = THINKING_LEVELS
        .iter()
        .enumerate()
        .filter(|(_, level)| supported.contains(level))
        .map(|(value, level)| SelectItem {
            label: level.as_str().to_string(),
            detail: (*level == current).then(|| "current".into()),
            value,
        })
        .collect();
    let mut list = SelectList::new(
        format!(
            "Thinking level (enter uses, {} saves default)",
            save_default_hint(&app.keybindings)
        ),
        items,
        app.theme.clone(),
    );
    list.selected = supported
        .iter()
        .position(|level| *level == current)
        .unwrap_or(0);
    app.picker = Some(Picker {
        kind: PickerKind::Thinking,
        list,
    });
}

fn open_scoped_models_picker(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    resources: &InteractiveResources,
) {
    app.picker = Some(scoped_models_picker(app, session, resources));
}

fn scoped_models_picker(
    app: &App,
    session: &Arc<super_coding::AgentSession>,
    resources: &InteractiveResources,
) -> Picker {
    let copilot_models = super_ai::auth::stored_oauth_model_ids("github-copilot");
    let items = session
        .registry()
        .available_models()
        .into_iter()
        .filter(|(_, model)| account_allows_model(model, copilot_models.as_deref()))
        .map(|(value, model)| {
            let enabled = resources
                .enabled_models
                .iter()
                .any(|candidate| candidate.provider == model.provider && candidate.id == model.id);
            SelectItem {
                label: format!(
                    "{} {}/{}",
                    if enabled { "[x]" } else { "[ ]" },
                    model.provider,
                    model.id
                ),
                detail: Some(model.display_name().to_string()),
                value,
            }
        })
        .collect();
    let mut list = SelectList::new(
        "Models for Ctrl+P (enter toggles)",
        items,
        app.theme.clone(),
    );
    list.max_visible = 14;
    Picker {
        kind: PickerKind::ScopedModels,
        list,
    }
}

fn reopen_scoped_models_picker(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    resources: &InteractiveResources,
    filter: String,
    selected_value: usize,
) {
    let mut picker = scoped_models_picker(app, session, resources);
    picker.list.set_filter(filter);
    picker.list.select_value(selected_value);
    app.picker = Some(picker);
}

fn account_allows_model(model: &super_ai::Model, copilot_models: Option<&[String]>) -> bool {
    model.provider != "github-copilot"
        || copilot_models.is_none_or(|ids| ids.iter().any(|id| id == &model.id))
}

/// What the terminal opens before its first frame: `--resume` opens the
/// session browser, as `/resume` does.
fn open_at_start(app: &mut App, session: &Arc<super_coding::AgentSession>, args: &Args) {
    if args.resume {
        open_session_picker(app, session, false);
    }
}

fn open_session_picker(app: &mut App, session: &Arc<super_coding::AgentSession>, global: bool) {
    let manager = session.manager.lock().unwrap();
    let listings = session_sources::discover(manager.cwd(), manager.session_dir(), global);
    let current = manager.session_file().map(PathBuf::from);
    drop(manager);
    match listings {
        Ok(listings) if !listings.is_empty() => {
            let items = listings
                .iter()
                .enumerate()
                .map(|(value, listing)| SelectItem {
                    label: listing.title.clone(),
                    detail: Some(format!(
                        "{} · {}{}{}",
                        listing.source.name(),
                        listing
                            .entry_count
                            .map(|count| format!("{count} entries · "))
                            .unwrap_or_default(),
                        shorten_path(&listing.cwd.display().to_string()),
                        if listing
                            .source
                            .super_path()
                            .is_some_and(|path| current.as_deref() == Some(path))
                        {
                            " · current"
                        } else {
                            ""
                        }
                    )),
                    value,
                })
                .collect();
            let mut list = SelectList::new(
                format!(
                    "Resume {} sessions (ctrl+g scope · ctrl+r rename)",
                    if global { "all" } else { "project" }
                ),
                items,
                app.theme.clone(),
            );
            list.max_visible = 5;
            list.detail_below = true;
            app.picker = Some(Picker {
                kind: PickerKind::Session(listings, global),
                list,
            });
        }
        Ok(_) => app.cells.push(Cell::Notice("no saved sessions".into())),
        Err(error) => app
            .cells
            .push(Cell::Error(format!("could not list sessions: {error:#}"))),
    }
}

fn open_fork_picker(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    let manager = session.manager.lock().unwrap();
    let items: Vec<SelectItem> = manager
        .entries()
        .iter()
        .enumerate()
        .filter_map(|(value, entry)| match entry {
            super_coding::SessionEntry::Message {
                message: AgentMessage::User(user),
                ..
            } => Some(SelectItem {
                label: preview(&super_coding::shown_user_text(user)),
                detail: None,
                value,
            }),
            _ => None,
        })
        .collect();
    drop(manager);
    if items.is_empty() {
        app.cells
            .push(Cell::Notice("no user messages to fork from".into()));
        return;
    }
    let mut list = SelectList::new("Fork from user message", items, app.theme.clone());
    list.max_visible = 14;
    list.selected = list.items.len().saturating_sub(1);
    app.picker = Some(Picker {
        kind: PickerKind::Fork,
        list,
    });
}

fn open_login_picker(app: &mut App) {
    open_login_picker_with_filter(app, None);
}

fn open_login_picker_with_filter(app: &mut App, filter: Option<&str>) {
    // The SUPER platform comes first; the other providers keep their order.
    let mut providers: Vec<String> = vec![crate::platform::PROVIDER.into()];
    providers.extend(
        super_ai::registry::BUILTIN_PROVIDER_IDS
            .iter()
            .filter(|provider| **provider != crate::platform::PROVIDER)
            .map(|provider| (*provider).to_string()),
    );
    providers.extend(["typesafe".into(), "llama.cpp".into()]);
    let items = providers
        .iter()
        .enumerate()
        .map(|(value, provider)| SelectItem {
            label: if provider == crate::platform::PROVIDER {
                format!("♦ {}", crate::platform::DISPLAY_NAME)
            } else {
                provider.clone()
            },
            detail: Some(if provider == "llama.cpp" {
                "Router URL and optional API key".into()
            } else {
                let methods = super_ai::auth::login_methods(provider);
                let status = match super_ai::auth::stored_auth_kind(provider) {
                    Some(super_ai::auth::StoredAuthKind::OAuth) => "saved OAuth",
                    Some(super_ai::auth::StoredAuthKind::AzureEntraId) => {
                        "saved Microsoft Entra ID"
                    }
                    Some(super_ai::auth::StoredAuthKind::ApiKey) => "saved API key",
                    None => "not configured",
                };
                if provider == crate::platform::PROVIDER {
                    format!("{} · {status}", crate::platform::login_subtitle())
                } else {
                    format!(
                        "{} · {status}",
                        methods
                            .iter()
                            .map(|method| method.label())
                            .collect::<Vec<_>>()
                            .join(" / ")
                    )
                }
            }),
            value,
        })
        .collect();
    let mut list = SelectList::new(
        "Configure provider authentication",
        items,
        app.theme.clone(),
    );
    list.max_visible = 14;
    if let Some(filter) = filter {
        list.set_filter(filter.to_string());
    }
    app.picker = Some(Picker {
        kind: PickerKind::LoginProviders(providers),
        list,
    });
}

fn open_login_methods_picker(app: &mut App, provider: &str) {
    if provider == "llama.cpp" {
        app.secret_prompt = Some(SecretPrompt {
            kind: SecretPromptKind::Llama,
            value: "http://127.0.0.1:8080".into(),
        });
        return;
    }
    // Ambient identities (Entra ID, gcloud ADC, AWS profiles) are not
    // separate accounts, so `/accounts add` offers only real credentials.
    let adding_account = app.pending_account_add.is_some();
    let mut choices = super_ai::auth::login_methods(provider)
        .into_iter()
        .filter(|method| {
            !adding_account
                || matches!(
                    method,
                    super_ai::auth::LoginMethod::BrowserOAuth
                        | super_ai::auth::LoginMethod::DeviceOAuth
                        | super_ai::auth::LoginMethod::ManualOAuth
                        | super_ai::auth::LoginMethod::ApiKey
                )
        })
        .map(LoginChoice::Method)
        .collect::<Vec<_>>();
    choices.extend(
        super_ai::auth::external::discover()
            .into_iter()
            .filter(|source| source.provider == provider)
            .map(LoginChoice::External),
    );
    let items = choices
        .iter()
        .enumerate()
        .map(|(value, choice)| match choice {
            LoginChoice::Method(method) => SelectItem {
                label: method.label().into(),
                detail: Some(match method {
                    super_ai::auth::LoginMethod::BrowserOAuth => {
                        "Uses a local browser callback".into()
                    }
                    super_ai::auth::LoginMethod::DeviceOAuth => {
                        "Works on a remote or headless host".into()
                    }
                    super_ai::auth::LoginMethod::ManualOAuth => {
                        "Paste the final callback into Super".into()
                    }
                    super_ai::auth::LoginMethod::ApiKey => "Stores a provider API key".into(),
                    super_ai::auth::LoginMethod::AzureEntraId => {
                        "Uses the Microsoft Entra default credential chain".into()
                    }
                    super_ai::auth::LoginMethod::GoogleApplicationDefault => {
                        "Uses gcloud application-default credentials".into()
                    }
                    super_ai::auth::LoginMethod::AwsProfile => {
                        "Uses a named AWS SDK profile".into()
                    }
                    super_ai::auth::LoginMethod::AwsAmbient => {
                        "Uses the AWS SDK default chain".into()
                    }
                }),
                value,
            },
            LoginChoice::External(source) => SelectItem {
                label: format!("Import from {}", source.application),
                detail: Some(source.location.clone()),
                value,
            },
        })
        .collect();
    let mut list = SelectList::new(
        format!("Authentication for {provider}"),
        items,
        app.theme.clone(),
    );
    list.max_visible = 12;
    app.picker = Some(Picker {
        kind: PickerKind::LoginMethods(provider.into(), choices),
        list,
    });
}

fn open_logout_picker(app: &mut App) {
    let providers = super_ai::auth::stored_provider_ids();
    if providers.is_empty() {
        app.cells.push(Cell::Notice(
            "no stored credentials. Environment variables are unchanged".into(),
        ));
        return;
    }
    let items = providers
        .iter()
        .enumerate()
        .map(|(value, provider)| SelectItem {
            label: provider.clone(),
            detail: Some("Stored credential".into()),
            value,
        })
        .collect();
    app.picker = Some(Picker {
        kind: PickerKind::Logout(providers),
        list: SelectList::new("Remove provider authentication", items, app.theme.clone()),
    });
}

fn open_settings_picker(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    resources: &InteractiveResources,
) {
    app.picker = Some(settings_picker(app, session, resources));
}

fn typesafe_available(session: &super_coding::AgentSession) -> bool {
    super_ai::auth::resolve_credential_local("typesafe", &session.registry().declared_keys)
        .is_some()
}

fn next_compaction_mode(
    current: CompactionMode,
    typesafe_available: bool,
) -> Option<CompactionMode> {
    if current == CompactionMode::Jev {
        Some(CompactionMode::Summary)
    } else {
        typesafe_available.then_some(CompactionMode::Jev)
    }
}

fn next_reasoning_effort_mode(
    current: ReasoningEffortMode,
    typesafe_available: bool,
) -> Option<ReasoningEffortMode> {
    if current == ReasoningEffortMode::Jev {
        Some(ReasoningEffortMode::Fixed)
    } else {
        typesafe_available.then_some(ReasoningEffortMode::Jev)
    }
}

fn settings_picker(
    app: &App,
    session: &Arc<super_coding::AgentSession>,
    resources: &InteractiveResources,
) -> Picker {
    let settings = &resources.settings;
    let theme = app.theme.name.as_str();
    let items = vec![
        SelectItem {
            label: "Thinking level".into(),
            detail: Some(session.thinking_level().as_str().into()),
            value: 0,
        },
        SelectItem {
            label: "Theme".into(),
            detail: Some(theme.into()),
            value: 1,
        },
        SelectItem {
            label: "Thinking blocks".into(),
            detail: Some(if settings.hide_thinking_block {
                "hidden".into()
            } else {
                "visible".into()
            }),
            value: 2,
        },
        SelectItem {
            label: "Transport".into(),
            detail: Some(format_transport(settings.transport).into()),
            value: 3,
        },
        SelectItem {
            label: "Steering delivery".into(),
            detail: Some(format_queue_mode(settings.steering_mode).into()),
            value: 4,
        },
        SelectItem {
            label: "Follow-up delivery".into(),
            detail: Some(format_queue_mode(settings.follow_up_mode).into()),
            value: 5,
        },
        SelectItem {
            label: "Auto compaction".into(),
            detail: Some(
                if settings.compaction.enabled {
                    "on"
                } else {
                    "off"
                }
                .into(),
            ),
            value: 6,
        },
        SelectItem {
            label: "Automatic retry".into(),
            detail: Some(if settings.retry.enabled { "on" } else { "off" }.into()),
            value: 7,
        },
        SelectItem {
            label: "Startup details".into(),
            detail: Some(
                if settings.quiet_startup {
                    "quiet"
                } else {
                    "shown"
                }
                .into(),
            ),
            value: 8,
        },
        SelectItem {
            label: "Default project trust".into(),
            detail: Some(
                match settings.default_project_trust {
                    super_coding::settings::ProjectTrustDefault::Ask => "ask",
                    super_coding::settings::ProjectTrustDefault::Always => "always",
                    super_coding::settings::ProjectTrustDefault::Never => "never",
                }
                .into(),
            ),
            value: 9,
        },
        SelectItem {
            label: "Skill slash commands".into(),
            detail: Some(
                if settings.enable_skill_commands.unwrap_or(true) {
                    "on"
                } else {
                    "off"
                }
                .into(),
            ),
            value: 10,
        },
        SelectItem {
            label: "Mermaid rendering".into(),
            detail: Some(settings.markdown.mermaid.as_str().into()),
            value: 11,
        },
        SelectItem {
            label: "Automatic recap".into(),
            detail: Some(
                if settings.auto_recap_enabled() {
                    "on"
                } else {
                    "off"
                }
                .into(),
            ),
            value: 12,
        },
        SelectItem {
            label: "Mode".into(),
            detail: Some(
                match settings.mode {
                    Mode::Basic => "Basic",
                    Mode::Advanced => "Advanced",
                }
                .into(),
            ),
            value: 17,
        },
        SelectItem {
            label: "Subagents".into(),
            detail: Some(
                if !settings.subagents.enabled {
                    "off"
                } else if settings.mode.is_advanced() {
                    "on"
                } else {
                    // The basic mode ignores the switch.
                    "on (needs Advanced mode)"
                }
                .into(),
            ),
            value: 13,
        },
        SelectItem {
            label: "Dynamic workflows".into(),
            detail: Some(if !settings.subagents.enabled {
                "off (needs subagents)".into()
            } else if !settings.workflows.enabled {
                "off".into()
            } else if settings.mode.is_advanced() {
                format!("on · {} size", settings.workflows.effective_size().as_str())
            } else {
                "on (needs Advanced mode)".into()
            }),
            value: 14,
        },
        SelectItem {
            label: "Dynamic workflow size".into(),
            detail: Some(settings.workflows.effective_size().as_str().into()),
            value: 18,
        },
        SelectItem {
            label: "Compaction method".into(),
            detail: Some(match settings.compaction.mode {
                CompactionMode::Summary => "summary".into(),
                CompactionMode::Jev if typesafe_available(session) => "Jev".into(),
                CompactionMode::Jev => "Jev unavailable · /login typesafe".into(),
            }),
            value: 15,
        },
        SelectItem {
            label: "Dynamic reasoning".into(),
            detail: Some(match settings.reasoning_effort.mode {
                ReasoningEffortMode::Fixed => "fixed".into(),
                ReasoningEffortMode::Jev if typesafe_available(session) => {
                    "Jev (reasoning models)".into()
                }
                ReasoningEffortMode::Jev => "Jev unavailable · /login typesafe".into(),
            }),
            value: 16,
        },
    ];
    Picker {
        kind: PickerKind::Settings,
        list: SelectList::new(
            "Settings (enter/space changes a value)",
            items,
            app.theme.clone(),
        ),
    }
}

fn reopen_settings_picker(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    resources: &InteractiveResources,
    filter: String,
    selected_value: usize,
) {
    let mut picker = settings_picker(app, session, resources);
    picker.list.set_filter(filter);
    picker.list.select_value(selected_value);
    app.picker = Some(picker);
}

/// Why dynamic workflows cannot run in this session, and how to change that.
fn workflows_unavailable_notice(session: &super_coding::AgentSession) -> String {
    if session.mode().is_advanced() {
        "dynamic workflows need subagents. Open /settings and turn Subagents on".into()
    } else {
        "dynamic workflows need Advanced mode. Open /settings and set Mode to Advanced".into()
    }
}

/// Run a workflow that is already written and saved on disk.
///
/// The script says what to do, so this needs no model turn: it parses the file,
/// asks for approval, and runs it, opening the progress view so the work is
/// visible from the first agent.
fn start_saved_workflow(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    path: PathBuf,
    arguments: &str,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let Some(runtime) = session.workflows().filter(|_| session.workflows_enabled()) else {
        app.cells
            .push(Cell::Notice(workflows_unavailable_notice(session)));
        return;
    };
    let source = match std::fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) => {
            app.cells.push(Cell::Error(format!(
                "could not read {}: {error}",
                path.display()
            )));
            return;
        }
    };
    let script = match super_coding::workflows::Script::parse(&source) {
        Ok(script) => script,
        Err(diagnostic) => {
            app.cells.push(Cell::Error(diagnostic.render(&source)));
            return;
        }
    };

    // Structured input when the argument text is JSON, plain text otherwise, so
    // a script can use `args.length` or `args` directly without parsing.
    let args = if arguments.trim().is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(arguments.trim())
            .unwrap_or_else(|_| serde_json::Value::String(arguments.trim().to_string()))
    };

    let plan = super_coding::workflows::WorkflowPlan::from_script(&script);
    let name = plan.name.clone();
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some(format!("waiting to run workflow {name}"));
    let command_tx = command_tx.clone();
    let runtime = runtime.clone();
    tokio::spawn(async move {
        if runtime.approve(plan).await == super_coding::workflows::ApprovalDecision::Cancel {
            let _ = command_tx.send(CommandEvent::WorkflowCancelled);
            return;
        }
        let record = match runtime.prepare(script, args, Default::default()) {
            Ok(record) => record,
            Err(error) => {
                let _ = command_tx.send(CommandEvent::WorkflowFinished {
                    name,
                    result: Err(format!("could not start: {error:#}")),
                });
                return;
            }
        };
        let _ = command_tx.send(CommandEvent::WorkflowStarted(record.clone()));
        let stopping = record.clone();
        let stop_guard = tokio::spawn(async move {
            cancel.cancelled().await;
            stopping.stop();
        });
        let result = runtime.run(&record).await.map(|value| match value {
            serde_json::Value::String(text) => text,
            serde_json::Value::Null => "The workflow returned nothing.".to_string(),
            other => serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string()),
        });
        stop_guard.abort();
        let _ = command_tx.send(CommandEvent::WorkflowFinished { name, result });
    });
}

/// Write a run's script to disk so it becomes a slash command later.
fn save_workflow_run(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    run: super_coding::workflows::RunId,
    location: super_coding::workflows::SaveLocation,
    name: &str,
) {
    let Some(record) = session.workflows().and_then(|runtime| runtime.get(run)) else {
        app.cells.push(Cell::Error(
            "that workflow run is no longer available".into(),
        ));
        return;
    };
    let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
    match super_coding::workflows::save(location, &cwd, name, &record.source, false) {
        Ok(path) => app.cells.push(Cell::Notice(format!(
            "saved {}\nrun it with /{name} after /reload",
            shorten_path(&path.display().to_string())
        ))),
        Err(error) => app
            .cells
            .push(Cell::Error(format!("could not save workflow: {error:#}"))),
    }
}

/// Open the progress view on one run, or on the newest one.
fn open_workflow_view(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    run: Option<super_coding::workflows::RunId>,
) {
    let Some(runtime) = session.workflows() else {
        app.cells.push(Cell::Notice(
            "workflows need subagents. Turn them on in /settings".into(),
        ));
        return;
    };
    let record = match run {
        Some(id) => runtime.get(id),
        // Prefer a run still working. Otherwise show the most recent one.
        None => runtime.active().or_else(|| runtime.latest()),
    };
    match record {
        Some(record) => app.workflow_view = Some(WorkflowView::new(record)),
        None => app.cells.push(Cell::Notice(
            "no workflow has run in this session yet".into(),
        )),
    }
}

fn start_or_open_job(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    kind: super_coding::iterative::JobKind,
    arguments: &str,
) {
    if arguments.trim().is_empty() {
        open_job_view(app, session);
        return;
    }
    let request = match parse_job_request(kind, arguments) {
        Ok(request) => request,
        Err(error) => {
            app.cells.push(Cell::Error(error));
            return;
        }
    };
    let Some(runtime) = session.iterative_jobs() else {
        app.cells.push(Cell::Error(
            "iterative jobs are not available in this session".into(),
        ));
        return;
    };
    let started = if self_paced(kind, &request, session.mode()) {
        runtime.start_self_paced(request.goal, request.limit)
    } else {
        runtime.start(kind, request.goal, request.limit, request.interval)
    };
    match started {
        Ok(job) => {
            let snapshot = job.snapshot();
            let schedule = match (snapshot.limit, snapshot.interval) {
                (Some(limit), None) => format!("up to {limit} iterations"),
                (None, Some(interval)) => format!(
                    "every {} until stopped",
                    super_coding::iterative::format_interval(interval)
                ),
                (None, None) => "no iteration limit".into(),
                (Some(_), Some(_)) => unreachable!("the runtime rejects two schedules"),
            };
            app.cells.push(Cell::Notice(format!(
                "started {} job #{} in session {} · {} · /jobs opens the job view",
                snapshot.kind.label(),
                snapshot.id,
                snapshot.session_id,
                schedule,
            )));
        }
        Err(error) => app.cells.push(Cell::Error(format!(
            "could not start {}: {error:#}",
            kind.label()
        ))),
    }
}

#[derive(Debug, PartialEq)]
struct JobRequest {
    goal: String,
    limit: Option<u32>,
    interval: Option<Duration>,
}

/// Whether a job runs as a self-paced loop in the session itself: `/loop`
/// without an interval in the advanced mode, where the model schedules each
/// round with `ScheduleWakeup`. `--iterations` caps its rounds. Everything
/// else runs in a child session as before.
fn self_paced(
    kind: super_coding::iterative::JobKind,
    request: &JobRequest,
    mode: super_coding::settings::Mode,
) -> bool {
    kind == super_coding::iterative::JobKind::Loop
        && request.interval.is_none()
        && mode.is_advanced()
}

fn parse_job_request(
    kind: super_coding::iterative::JobKind,
    arguments: &str,
) -> Result<JobRequest, String> {
    let arguments = arguments.trim();
    let (goal, limit) = if let Some((goal, value)) = arguments.rsplit_once("--iterations") {
        let value = value.trim();
        if value.is_empty() || value.split_whitespace().count() != 1 {
            return Err("use --iterations N at the end of the job goal".into());
        }
        let limit = value
            .parse::<u32>()
            .ok()
            .filter(|limit| *limit > 0)
            .ok_or_else(|| "iterations must be a positive number".to_string())?;
        (goal.trim(), Some(limit))
    } else {
        (arguments, None)
    };

    let mut words = goal.splitn(2, char::is_whitespace);
    let first = words.next().unwrap_or_default();
    let parsed_interval = parse_interval(first)?;
    if kind == super_coding::iterative::JobKind::Autoresearch && parsed_interval.is_some() {
        return Err("autoresearch does not support an interval".into());
    }
    let interval = (kind == super_coding::iterative::JobKind::Loop)
        .then_some(parsed_interval)
        .flatten();
    if interval.is_some() && limit.is_some() {
        return Err("an interval and --iterations cannot be used together".into());
    }
    let goal = if interval.is_some() {
        words.next().unwrap_or_default().trim()
    } else {
        goal
    };
    if goal.is_empty() {
        return Err("the job goal cannot be empty".into());
    }
    Ok(JobRequest {
        goal: goal.to_string(),
        limit,
        interval,
    })
}

fn parse_interval(value: &str) -> Result<Option<Duration>, String> {
    if !value
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_digit() || *byte == b'.')
    {
        return Ok(None);
    }

    let mut offset = 0;
    let mut seconds = 0.0;
    let mut components = 0;
    while offset < value.len() {
        let number_start = offset;
        let mut dot = false;
        while let Some(byte) = value.as_bytes().get(offset) {
            if byte.is_ascii_digit() {
                offset += 1;
            } else if *byte == b'.' && !dot {
                dot = true;
                offset += 1;
            } else {
                break;
            }
        }
        let number = value[number_start..offset].parse::<f64>().ok();
        let Some(number) = number.filter(|number| number.is_finite() && *number >= 0.0) else {
            return if components == 0 {
                Ok(None)
            } else {
                Err(format!("invalid loop interval: {value}"))
            };
        };
        let rest = &value[offset..];
        let Some((suffix, scale)) = [
            ("ns", 0.000_000_001),
            ("us", 0.000_001),
            ("µs", 0.000_001),
            ("ms", 0.001),
            ("s", 1.0),
            ("m", 60.0),
            ("h", 3_600.0),
            ("d", 86_400.0),
        ]
        .into_iter()
        .find(|(suffix, _)| rest.starts_with(suffix)) else {
            return if components == 0 {
                Ok(None)
            } else {
                Err(format!("invalid loop interval: {value}"))
            };
        };
        seconds += number * scale;
        offset += suffix.len();
        components += 1;
    }

    let interval = Duration::try_from_secs_f64(seconds)
        .map_err(|_| format!("loop interval is too large: {value}"))?;
    if interval.is_zero() {
        return Err("the loop interval must be greater than zero".into());
    }
    Ok(Some(interval))
}

fn open_job_view(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    let Some(runtime) = session.iterative_jobs() else {
        app.cells.push(Cell::Notice(
            "iterative jobs are not available in this session".into(),
        ));
        return;
    };
    if runtime.summaries().is_empty() {
        app.cells.push(Cell::Notice(
            "no loop or autoresearch jobs have run in this session".into(),
        ));
        return;
    }
    app.job_view = Some(JobView::new(runtime));
}

/// Choose which run to open when there is more than one.
fn open_workflow_runs_picker(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    let Some(runtime) = session.workflows() else {
        app.cells.push(Cell::Notice(
            "workflows need subagents. Turn them on in /settings".into(),
        ));
        return;
    };
    let summaries = runtime.summaries();
    if summaries.is_empty() {
        app.cells.push(Cell::Notice(
            "no workflow has run in this session yet".into(),
        ));
        return;
    }
    if summaries.len() == 1 {
        open_workflow_view(app, session, Some(summaries[0].id));
        return;
    }
    // Newest first: that is the one a user coming back to `/workflows` means.
    let items = summaries
        .iter()
        .rev()
        .enumerate()
        .map(|(value, summary)| SelectItem {
            label: summary.name.clone(),
            detail: Some(workflow_ui::summary_detail(summary)),
            value,
        })
        .collect();
    let ids = summaries.iter().rev().map(|summary| summary.id).collect();
    app.picker = Some(Picker {
        kind: PickerKind::WorkflowRuns(ids),
        list: SelectList::new("Workflow runs", items, app.theme.clone()),
    });
}

fn open_workflow_save_picker(app: &mut App, run: super_coding::workflows::RunId) {
    app.workflow_view = None;
    let items = vec![
        SelectItem {
            label: "Save in this project".into(),
            detail: Some(".super/workflows/ is shared with everyone who clones it".into()),
            value: 0,
        },
        SelectItem {
            label: "Save for me".into(),
            detail: Some("~/.super/agent/workflows/ is available in every project".into()),
            value: 1,
        },
    ];
    app.picker = Some(Picker {
        kind: PickerKind::WorkflowSaveLocation(run),
        list: SelectList::new("Save this workflow", items, app.theme.clone()),
    });
}

/// Show the plan and ask before any agent starts.
fn open_workflow_approval(
    app: &mut App,
    plan: Box<super_coding::workflows::WorkflowPlan>,
    reply: tokio::sync::oneshot::Sender<super_coding::workflows::ApprovalDecision>,
) {
    let items = vec![
        SelectItem {
            label: "Run it".into(),
            detail: Some(plan.agent_estimate()),
            value: 0,
        },
        SelectItem {
            label: "View the script".into(),
            detail: Some("read it before deciding".into()),
            value: 1,
        },
        SelectItem {
            label: "Cancel".into(),
            detail: Some("nothing runs".into()),
            value: 2,
        },
    ];
    let title = workflow_ui::plan_summary(&plan);
    let estimate = plan.agent_estimate();
    app.picker = Some(Picker {
        kind: PickerKind::WorkflowApproval(plan, Some(reply)),
        list: SelectList::new(title.clone(), items, app.theme.clone()),
    });
    // "View the script" reopens this picker; keep the one registered question.
    if app.open_approval.is_none() {
        register_approval(
            app,
            ApprovalRequest {
                kind: ApprovalKind::Workflow,
                title,
                detail: Some(estimate),
                choices: vec![
                    ApprovalChoice::new("approve", "Run it"),
                    ApprovalChoice::new("cancel", "Cancel"),
                ],
            },
        );
    }
}

/// Register a picker question with the SDK so remote controllers see it and
/// may answer it.
fn register_approval(app: &mut App, request: ApprovalRequest) {
    let Some(sdk) = &app.sdk else { return };
    let kind = request.kind;
    let (id, _answer) = sdk.open_approval(request);
    app.open_approval = Some(OpenApproval { id, kind });
}

/// The terminal answered its picker; tell every other surface.
fn answer_approval_locally(app: &mut App, choice: &str) {
    if let Some(open) = app.open_approval.take()
        && let Some(sdk) = &app.sdk
    {
        let _ = sdk.answer_approval(&open.id, choice, "local");
    }
}

/// A picker went away without a decision (Esc): withdraw its question.
fn close_dismissed_approval(app: &mut App) {
    if app.picker.is_none()
        && let Some(open) = app.open_approval.take()
        && let Some(sdk) = &app.sdk
        && sdk.answer_approval(&open.id, "cancel", "local").is_err()
    {
        sdk.close_approval(&open.id);
    }
}

/// A remote controller answered the open picker question: shown as if
/// it was answered here.
fn resolve_remote_approval(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    approval_id: &str,
    choice: &str,
) {
    if app.open_approval.as_ref().map(|open| open.id.as_str()) != Some(approval_id) {
        return;
    }
    let open = app.open_approval.take();
    let Some(picker) = app.picker.take() else {
        return;
    };
    match (open.map(|open| open.kind), picker.kind) {
        (Some(ApprovalKind::Workflow), PickerKind::WorkflowApproval(plan, mut reply)) => {
            let approved = choice == "approve";
            if let Some(reply) = reply.take() {
                let _ = reply.send(if approved {
                    super_coding::workflows::ApprovalDecision::Approve
                } else {
                    super_coding::workflows::ApprovalDecision::Cancel
                });
            }
            commands::show(
                app,
                session,
                commands::Shown::WorkflowAnswered {
                    name: plan.name.clone(),
                    approved,
                    progress_view: true,
                },
            );
        }
        (Some(ApprovalKind::Worktree), PickerKind::WorktreeExit) => {
            settle_worktree_at_quit(app, session, choice);
            app.quit_requested = true;
        }
        (Some(ApprovalKind::Trust), PickerKind::Trust) => {
            let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
            let trusted = choice == "trust";
            let saved = super_coding::trust::save_decision(&cwd, trusted)
                .map(|()| trusted)
                .map_err(|error| format!("{error:#}"));
            commands::show(app, session, commands::Shown::TrustSaved(saved));
        }
        (_, kind) => {
            // Not the picker the question was about; leave it open.
            app.picker = Some(Picker {
                kind,
                list: picker.list,
            });
        }
    }
}

fn handle_remote_notice(
    app: &mut App,
    notice: SessionNotice,
    session: &Arc<super_coding::AgentSession>,
) {
    match notice {
        // A command from the app reads as the same command typed here.
        SessionNotice::Applied {
            command,
            success: true,
            data,
            ..
        } => commands::show_remote(app, session, &command, data.as_ref()),
        // Refused commands concern whoever sent them; `Applied` covers the rest.
        SessionNotice::Applied { .. }
        | SessionNotice::RemoteInput { .. }
        | SessionNotice::RemoteCommand { .. } => {}
        SessionNotice::ApprovalAnswered {
            approval_id,
            choice,
            by,
        } => {
            if by != "local" {
                resolve_remote_approval(app, session, &approval_id, &choice);
            }
        }
    }
}

fn handle_remote_event(app: &mut App, event: RemoteEvent) {
    match event {
        RemoteEvent::Started { .. } | RemoteEvent::Notice(RemoteNotice::Status(_)) => {}
        RemoteEvent::Notice(RemoteNotice::ExpiredCommands(count)) => {
            app.cells.push(Cell::Notice(format!(
                "Skipped {count} remote command{} that expired while offline.",
                if count == 1 { "" } else { "s" }
            )));
        }
        RemoteEvent::Notice(RemoteNotice::DroppedEvents(_)) => {}
        RemoteEvent::Notice(RemoteNotice::Refused { origin, command }) => {
            app.cells.push(Cell::Notice(format!(
                "{} from {origin} was refused: remote.allowShell is off",
                if command == "bash" {
                    "a shell command"
                } else {
                    command.as_str()
                }
            )));
        }
        RemoteEvent::Failed(reason) => {
            app.cells.push(Cell::Notice(format!(
                "Remote control unavailable: {reason}. The session runs locally."
            )));
        }
        RemoteEvent::Held => {
            app.cells.push(Cell::Notice(
                "Remote control is held by another super process for this session.".into(),
            ));
        }
    }
}

/// Begin mirroring this session. Network work happens on a task; the
/// terminal learns the outcome through `CommandEvent::RemoteEvent`.
fn start_remote(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    settings: &super_coding::Settings,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let Some(sdk) = app.sdk.clone() else { return };
    let (tx, mut rx) = mpsc::unbounded_channel::<RemoteEvent>();
    let forward = command_tx.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if forward.send(CommandEvent::RemoteEvent(event)).is_err() {
                break;
            }
        }
    });
    let session_file = session
        .manager
        .lock()
        .unwrap()
        .session_file()
        .map(Path::to_path_buf);
    app.remote = Some(RemoteControl::start(sdk, session_file, settings, tx));
    if crate::remote::first_run_notice_due() {
        app.cells.push(Cell::Notice(
            "This session is visible in the SUPER app and at supersovereign.eu. /remote off to hide it."
                .into(),
        ));
    }
}

fn run_remote_command(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    rest: &str,
    args: &Args,
    resources: &InteractiveResources,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let mut parts = rest.splitn(2, ' ');
    let verb = parts.next().unwrap_or("").trim();
    let value = parts.next().unwrap_or("").trim();
    match verb {
        "" | "status" => {
            if !crate::remote::signed_in() {
                app.cells.push(Cell::Notice(
                    "Not signed in to SUPER. /login to enable remote control.".into(),
                ));
            } else if let Some(remote) = &app.remote {
                let label = crate::remote::footer_label(
                    remote.status(),
                    remote.is_held(),
                    remote.is_starting(),
                );
                let machine = remote
                    .machine()
                    .map(|machine| format!(" · machine {} ({})", machine.name, machine.machine_id))
                    .unwrap_or_default();
                let basin = remote
                    .basin()
                    .map(|basin| format!(" · basin {basin}"))
                    .unwrap_or_default();
                let state = remote
                    .status()
                    .map(|status| format!(" · {}", status.label()))
                    .unwrap_or_default();
                app.cells
                    .push(Cell::Notice(format!("{label}{state}{machine}{basin}")));
            } else {
                app.cells.push(Cell::Notice(
                    "Remote control is off for this session. /remote on to enable it.".into(),
                ));
            }
        }
        "on" => {
            if !crate::remote::signed_in() {
                app.cells.push(Cell::Notice(
                    "Not signed in to SUPER. /login to enable remote control.".into(),
                ));
            } else if args.no_session {
                app.cells.push(Cell::Notice(
                    "Ephemeral sessions (--no-session) are never mirrored.".into(),
                ));
            } else if app.remote.is_some() {
                app.cells
                    .push(Cell::Notice("Remote control is already on.".into()));
            } else {
                start_remote(app, session, &resources.settings, command_tx);
                app.cells
                    .push(Cell::Notice("Remote control on for this session.".into()));
            }
        }
        "off" => {
            if let Some(remote) = app.remote.take() {
                tokio::spawn(remote.stop());
                app.cells
                    .push(Cell::Notice("Remote control off for this session.".into()));
            } else {
                app.cells
                    .push(Cell::Notice("Remote control is already off.".into()));
            }
        }
        "name" => {
            if value.is_empty() {
                app.cells
                    .push(Cell::Notice("usage: /remote name <name>".into()));
            } else {
                let result = super_remote::MachineIdentity::default_path()
                    .ok_or_else(|| anyhow::anyhow!("no home directory"))
                    .and_then(|path| {
                        let mut machine = super_remote::MachineIdentity::load_or_create(&path)?;
                        machine.rename(value, &path)?;
                        Ok(machine.name)
                    });
                match result {
                    Ok(name) => app.cells.push(Cell::Notice(format!(
                        "Machine renamed to {name}. New sessions announce the new name."
                    ))),
                    Err(error) => app.cells.push(Cell::Error(format!(
                        "could not rename the machine: {error:#}"
                    ))),
                }
            }
        }
        _ => app.cells.push(Cell::Notice(
            "usage: /remote [status|on|off|name <name>]".into(),
        )),
    }
}

/// Build the callback the workflow runtime uses to ask for approval.
///
/// The tool call runs on another task, so it hands the plan to the terminal
/// through the command channel and waits for the answer on a one-shot channel.
fn workflow_approver(
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) -> super_coding::workflows::WorkflowApprover {
    let command_tx = command_tx.clone();
    Arc::new(move |plan| {
        let command_tx = command_tx.clone();
        Box::pin(async move {
            let (reply, answer) = tokio::sync::oneshot::channel();
            if command_tx
                .send(CommandEvent::WorkflowApproval {
                    plan: Box::new(plan),
                    reply,
                })
                .is_err()
            {
                return super_coding::workflows::ApprovalDecision::Cancel;
            }
            // A closed channel means the terminal went away, which is not
            // consent.
            answer
                .await
                .unwrap_or(super_coding::workflows::ApprovalDecision::Cancel)
        })
    })
}

fn open_trust_picker(app: &mut App, session: &Arc<super_coding::AgentSession>) {
    let cwd = session.manager.lock().unwrap().cwd().display().to_string();
    let items = vec![
        SelectItem {
            label: "Trust project".into(),
            detail: Some("Load project settings, prompts, and skills".into()),
            value: 0,
        },
        SelectItem {
            label: "Do not trust project".into(),
            detail: Some("Ignore project-local resources".into()),
            value: 1,
        },
    ];
    app.picker = Some(Picker {
        kind: PickerKind::Trust,
        list: SelectList::new(format!("Trust for {cwd}"), items, app.theme.clone()),
    });
    register_approval(
        app,
        ApprovalRequest {
            kind: ApprovalKind::Trust,
            title: format!("Trust the project in {cwd}?"),
            detail: Some("Trusted projects load their settings, prompts and skills".into()),
            choices: vec![
                ApprovalChoice::new("trust", "Trust project"),
                ApprovalChoice::new("untrust", "Do not trust"),
            ],
        },
    );
}

fn open_llama_picker(app: &mut App, models: Vec<LlamaModel>) {
    let items = models
        .iter()
        .enumerate()
        .map(|(value, model)| SelectItem {
            label: model.id.clone(),
            detail: Some(model.status.value.clone()),
            value,
        })
        .collect();
    let mut list = SelectList::new(
        "llama.cpp models (enter loads or unloads)",
        items,
        app.theme.clone(),
    );
    list.max_visible = 14;
    app.picker = Some(Picker {
        kind: PickerKind::Llama(models),
        list,
    });
}

fn mcp_state_label(state: McpPanelState) -> &'static str {
    match state {
        McpPanelState::Checking => "◌ checking",
        McpPanelState::Connected => "✔ connected",
        McpPanelState::NeedsAuthentication => "△ needs authentication",
        McpPanelState::Failed => "✗ failed",
        McpPanelState::Disabled => "◯ disabled",
    }
}

fn redact_mcp_url(value: &str) -> String {
    let Ok(mut url) = url::Url::parse(value) else {
        return value.to_string();
    };
    let pairs = url
        .query_pairs()
        .map(|(name, value)| {
            let lower = name.to_ascii_lowercase();
            let secret = ["key", "token", "secret", "auth", "password"]
                .iter()
                .any(|part| lower.contains(part));
            (
                name.into_owned(),
                if secret {
                    "[REDACTED]".into()
                } else {
                    value.into_owned()
                },
            )
        })
        .collect::<Vec<_>>();
    if !pairs.is_empty() {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.to_string().replace("%5BREDACTED%5D", "[REDACTED]")
}

fn mcp_can_authenticate(server: &McpPanelServer) -> bool {
    server.entry.auth_mode() == Some(super_mcp::AuthMode::OAuth)
        || server.state == McpPanelState::NeedsAuthentication
}

fn mcp_server_intro(theme: &Theme, server: &McpPanelServer, width: usize) -> Vec<String> {
    let mut lines = vec![theme.fg(
        "accent",
        &theme.bold(&super_tui::text::truncate_to_width(
            &format!("{} MCP Server", server.name),
            width,
        )),
    )];
    lines.push(format!("Status:  {}", mcp_state_label(server.state)));
    if mcp_can_authenticate(server) || server.authenticated {
        lines.push(format!(
            "Auth:    {}",
            if server.authenticated {
                "✔ authenticated"
            } else {
                "not authenticated"
            }
        ));
    }
    if let Some(url) = &server.entry.url {
        lines.push(super_tui::text::truncate_to_width(
            &format!("URL:     {}", redact_mcp_url(url)),
            width,
        ));
    } else if let Some(command) = &server.entry.command {
        let command = std::iter::once(command.as_str())
            .chain(server.entry.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(super_tui::text::truncate_to_width(
            &format!("Command: {command}"),
            width,
        ));
    }
    lines.push(super_tui::text::truncate_to_width(
        &format!("Config:  {}", server.source),
        width,
    ));
    if !server.tools.is_empty() {
        lines.push("Capabilities: tools".to_string());
        lines.push(format!("Tools:   {} tools", server.tools.len()));
    }
    if let Some(error) = &server.error {
        lines.push(theme.fg(
            "error",
            &super_tui::text::truncate_to_width(&format!("Error:   {error}"), width),
        ));
    }
    lines
}

fn mcp_server_items(servers: &[McpPanelServer]) -> Vec<SelectItem> {
    servers
        .iter()
        .enumerate()
        .map(|(value, server)| SelectItem {
            label: server.name.clone(),
            detail: Some(if server.tools.is_empty() {
                mcp_state_label(server.state).to_string()
            } else {
                format!(
                    "{} · {} tools",
                    mcp_state_label(server.state),
                    server.tools.len()
                )
            }),
            value,
        })
        .collect()
}

fn show_mcp_server_picker(app: &mut App) {
    let count = app.mcp_servers.len();
    let mut list = SelectList::new(
        format!(
            "Manage MCP servers · {count} {}",
            if count == 1 { "server" } else { "servers" }
        ),
        mcp_server_items(&app.mcp_servers),
        app.theme.clone(),
    );
    list.max_visible = 12;
    app.picker = Some(Picker {
        kind: PickerKind::McpServers,
        list,
    });
}

fn mcp_error_needs_authentication(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "401",
        "unauthorized",
        "oauth",
        "authentication",
        "access token",
    ]
    .iter()
    .any(|needle| error.contains(needle))
}

fn concise_mcp_error(error: &str, server: &super_mcp::ServerEntry) -> String {
    let mut message = error.lines().next().unwrap_or(error).trim().to_string();
    if let Some(url) = &server.url {
        message = message.replace(url, &redact_mcp_url(url));
    }
    message.chars().take(180).collect()
}

async fn check_mcp_server(
    manager: &super_mcp::McpManager,
    mut server: McpPanelServer,
) -> McpPanelServer {
    if let Some(url) = server.entry.url.as_deref() {
        server.authenticated = super_mcp::has_credentials(&server.name, url)
            .await
            .unwrap_or(false);
    }
    let cancel = CancellationToken::new();
    match tokio::time::timeout(
        Duration::from_secs(10),
        manager.list_tools(Some(&server.name), &cancel),
    )
    .await
    {
        Ok(Ok(tools)) => {
            server.state = McpPanelState::Connected;
            server.tools = tools;
            server.error = None;
        }
        Ok(Err(error)) => {
            let message = format!("{error:#}");
            server.state = if mcp_error_needs_authentication(&message) {
                McpPanelState::NeedsAuthentication
            } else {
                McpPanelState::Failed
            };
            server.error = Some(concise_mcp_error(&message, &server.entry));
        }
        Err(_) => {
            server.state = McpPanelState::Failed;
            server.error = Some("connection timed out".into());
        }
    }
    server
}

fn start_mcp_check(
    manager: super_mcp::McpManager,
    server: McpPanelServer,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let server = check_mcp_server(&manager, server).await;
        let _ = tx.send(CommandEvent::McpServerChecked(Box::new(server)));
    });
}

fn open_mcp_picker(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    args: &Args,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
    let cli_trust = if args.approve {
        Some(true)
    } else if args.no_approve {
        Some(false)
    } else {
        None
    };
    let bootstrap = super_coding::Settings::load(&cwd, false);
    let trusted = super_coding::trust::resolve_non_interactive(
        &cwd,
        cli_trust,
        bootstrap.default_project_trust,
    );
    let loaded = match super_mcp::config::load(&cwd, trusted) {
        Ok(loaded) => loaded,
        Err(error) => {
            app.cells.push(Cell::Error(format!(
                "could not load MCP configuration: {error:#}"
            )));
            return;
        }
    };
    if loaded.config.mcp_servers.is_empty() {
        app.cells.push(Cell::Notice(
            "no MCP servers are configured. Use `super mcp add --help` to add one".into(),
        ));
        return;
    }
    let manager = match super_mcp::McpManager::new(loaded.clone()) {
        Ok(manager) => manager,
        Err(error) => {
            app.cells.push(Cell::Error(format!(
                "could not open MCP manager: {error:#}"
            )));
            return;
        }
    };
    app.mcp_config_paths = Some(loaded.paths.clone());
    app.mcp_manager = Some(manager.clone());
    app.mcp_servers = loaded
        .config
        .mcp_servers
        .iter()
        .map(|(name, entry)| {
            let project = loaded
                .sources
                .get(name)
                .is_some_and(|sources| sources.iter().any(|source| source.project));
            McpPanelServer {
                name: name.clone(),
                entry: entry.clone(),
                state: if entry.disabled {
                    McpPanelState::Disabled
                } else {
                    McpPanelState::Checking
                },
                tools: Vec::new(),
                authenticated: false,
                source: loaded.source_labels(name).join(", "),
                scope: if project {
                    super_mcp::config::ConfigScope::Project
                } else {
                    super_mcp::config::ConfigScope::User
                },
                error: None,
            }
        })
        .collect();
    show_mcp_server_picker(app);
    for server in app
        .mcp_servers
        .iter()
        .filter(|server| server.state != McpPanelState::Disabled)
        .cloned()
    {
        start_mcp_check(manager.clone(), server, command_tx);
    }
}

fn open_mcp_actions(app: &mut App, name: &str) {
    let Some(server) = app.mcp_servers.iter().find(|server| server.name == name) else {
        return;
    };
    let mut actions = Vec::new();
    if !server.tools.is_empty() {
        actions.push(McpPanelAction::ViewTools);
    }
    if mcp_can_authenticate(server) {
        actions.push(McpPanelAction::Authenticate);
        if server.authenticated {
            actions.push(McpPanelAction::ClearAuthentication);
        }
    }
    if server.state != McpPanelState::Disabled {
        actions.push(McpPanelAction::Reconnect);
    }
    actions.push(McpPanelAction::ToggleDisabled);
    let items = actions
        .iter()
        .enumerate()
        .map(|(value, action)| SelectItem {
            label: match action {
                McpPanelAction::ViewTools => "View tools",
                McpPanelAction::Authenticate if server.authenticated => "Re-authenticate",
                McpPanelAction::Authenticate => "Authenticate",
                McpPanelAction::ClearAuthentication => "Clear authentication",
                McpPanelAction::Reconnect => "Reconnect",
                McpPanelAction::ToggleDisabled if server.state == McpPanelState::Disabled => {
                    "Enable"
                }
                McpPanelAction::ToggleDisabled => "Disable",
            }
            .into(),
            detail: None,
            value,
        })
        .collect();
    app.picker = Some(Picker {
        kind: PickerKind::McpActions(name.to_string(), actions),
        list: SelectList::new("Actions", items, app.theme.clone()),
    });
}

fn open_mcp_tools(app: &mut App, name: &str) {
    let Some(server) = app.mcp_servers.iter().find(|server| server.name == name) else {
        return;
    };
    let items = server
        .tools
        .iter()
        .enumerate()
        .map(|(value, tool)| SelectItem {
            label: tool.name.clone(),
            detail: tool.description.clone(),
            value,
        })
        .collect();
    app.picker = Some(Picker {
        kind: PickerKind::McpTools(name.to_string()),
        list: SelectList::new(format!("{name} tools"), items, app.theme.clone()),
    });
}

fn start_mcp_reconnect(
    app: &mut App,
    name: &str,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let Some(manager) = app.mcp_manager.clone() else {
        app.cells
            .push(Cell::Error("MCP manager is not open".into()));
        return;
    };
    let Some(server) = app
        .mcp_servers
        .iter_mut()
        .find(|server| server.name == name)
    else {
        return;
    };
    server.state = McpPanelState::Checking;
    server.error = None;
    let server = server.clone();
    show_mcp_server_picker(app);
    app.command_status = Some(format!("reconnecting MCP server {name}"));
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let _ = manager.disconnect(&server.name).await;
        let server = check_mcp_server(&manager, server).await;
        let _ = tx.send(CommandEvent::McpServerChecked(Box::new(server)));
    });
}

fn start_mcp_authentication(
    app: &mut App,
    server: McpPanelServer,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let Some(url) = server.entry.url.clone() else {
        app.cells.push(Cell::Error(format!(
            "MCP server {} uses stdio and does not use OAuth",
            server.name
        )));
        return;
    };
    let name = server.name.clone();
    let oauth = server.entry.oauth.clone().unwrap_or_default();
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some(format!("authenticating MCP server {name}"));
    app.picker = None;
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result: Result<String> = async {
            if oauth.grant_type == super_mcp::OAuthGrantType::ClientCredentials {
                super_mcp::login_client_credentials(&name, &url, &oauth).await?;
                return Ok(format!("authenticated MCP server {name}"));
            }
            let challenge = tokio::select! {
                result = tokio::time::timeout(
                    Duration::from_secs(15),
                    super_mcp::probe_oauth_challenge(&server.entry),
                ) => result.context("MCP OAuth discovery timed out")??,
                _ = cancel.cancelled() => anyhow::bail!("cancelled"),
            };
            let pending = super_mcp::begin_login(&name, &url, &oauth, challenge.as_deref()).await?;
            let listener = crate::mcp_cli::callback_listener(&pending.redirect_uri)
                .await?
                .context("MCP OAuth redirect is not local. Use `super mcp login --no-browser`")?;
            let opened = crate::auth_flow::open_browser(&pending.authorization_url);
            let _ = tx.send(CommandEvent::McpLoginUrl {
                name: name.clone(),
                url: pending.authorization_url.clone(),
                opened,
            });
            let callback = tokio::select! {
                result = crate::mcp_cli::receive_callback(listener, &pending.redirect_uri) => result?,
                _ = cancel.cancelled() => anyhow::bail!("cancelled"),
            };
            super_mcp::finish_login(pending, &callback).await?;
            Ok(format!("authenticated MCP server {name}"))
        }
        .await;
        let _ = tx.send(CommandEvent::McpActionFinished {
            name,
            action: "authentication".into(),
            result: result.map_err(|error| format!("{error:#}")),
        });
    });
}

fn start_mcp_logout(
    app: &mut App,
    server: McpPanelServer,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let Some(url) = server.entry.url.clone() else {
        return;
    };
    let name = server.name;
    app.command_status = Some(format!("clearing authentication for MCP server {name}"));
    app.picker = None;
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = super_mcp::logout(&name, &url)
            .await
            .map(|removed| {
                if removed {
                    format!("cleared authentication for MCP server {name}")
                } else {
                    format!("MCP server {name} had no saved authentication")
                }
            })
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(CommandEvent::McpActionFinished {
            name,
            action: "logout".into(),
            result,
        });
    });
}

fn toggle_mcp_server(app: &mut App, name: &str) {
    let Some(paths) = app.mcp_config_paths.as_ref() else {
        app.cells.push(Cell::Error(
            "MCP configuration paths are not available".into(),
        ));
        return;
    };
    let Some(server) = app
        .mcp_servers
        .iter_mut()
        .find(|server| server.name == name)
    else {
        return;
    };
    let disabled = server.state != McpPanelState::Disabled;
    match super_mcp::config::set_disabled(
        paths,
        server.scope,
        &server.name,
        disabled,
        Some(&server.entry),
    ) {
        Ok(()) => {
            server.entry.disabled = disabled;
            server.state = if disabled {
                McpPanelState::Disabled
            } else {
                McpPanelState::Checking
            };
            app.cells.push(Cell::Notice(format!(
                "{} MCP server {}. Run /reload to apply the tool change",
                if disabled { "disabled" } else { "enabled" },
                server.name
            )));
            show_mcp_server_picker(app);
        }
        Err(error) => app.cells.push(Cell::Error(format!(
            "could not {} MCP server {}: {error:#}",
            if disabled { "disable" } else { "enable" },
            server.name
        ))),
    }
}

fn apply_mcp_action(
    app: &mut App,
    name: String,
    action: McpPanelAction,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let server = app
        .mcp_servers
        .iter()
        .find(|server| server.name == name)
        .cloned();
    match action {
        McpPanelAction::ViewTools => open_mcp_tools(app, &name),
        McpPanelAction::Authenticate => {
            if let Some(server) = server {
                start_mcp_authentication(app, server, command_tx);
            }
        }
        McpPanelAction::ClearAuthentication => {
            if let Some(server) = server {
                start_mcp_logout(app, server, command_tx);
            }
        }
        McpPanelAction::Reconnect => start_mcp_reconnect(app, &name, command_tx),
        McpPanelAction::ToggleDisabled => toggle_mcp_server(app, &name),
    }
}

fn preview(text: &str) -> String {
    let flat = text.replace('\n', " ");
    flat.chars().take(60).collect()
}

fn handle_picker_key(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    key: &KeyEvent,
    resources: &mut InteractiveResources,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) -> Flow {
    if key.key == Key::Escape
        && matches!(
            app.picker.as_ref().map(|picker| &picker.kind),
            Some(PickerKind::McpActions(_, _) | PickerKind::McpTools(_))
        )
    {
        show_mcp_server_picker(app);
        return Flow::Continue;
    }
    let Some(picker) = app.picker.as_mut() else {
        return Flow::Continue;
    };
    if *key == KeyEvent::ctrl('c') {
        app.picker = None;
        return Flow::Continue;
    }
    if matches!(&picker.kind, PickerKind::Tree)
        && (*key == KeyEvent::ctrl('y') || *key == KeyEvent::ctrl('l'))
    {
        let value = picker.list.current().map(|item| item.value);
        if let Some(entry) = value.and_then(|value| {
            session
                .manager
                .lock()
                .unwrap()
                .entries()
                .get(value)
                .cloned()
        }) {
            if *key == KeyEvent::ctrl('y') {
                let text = match &entry {
                    super_coding::SessionEntry::Message { message, .. } => match message {
                        AgentMessage::User(user) => super_coding::shown_user_text(user),
                        AgentMessage::Assistant(assistant) => assistant.text(),
                        AgentMessage::ToolResult(tool) => tool
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text { text, .. } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                        AgentMessage::BashExecution(shell) => shell.output.clone(),
                        _ => String::new(),
                    },
                    super_coding::SessionEntry::Compaction { summary, .. }
                    | super_coding::SessionEntry::BranchSummary { summary, .. } => summary.clone(),
                    _ => String::new(),
                };
                if text.is_empty() {
                    app.cells
                        .push(Cell::Notice("selected entry has no text to copy".into()));
                } else {
                    copy_text_to_clipboard(&text);
                    app.cells
                        .push(Cell::Notice("copied selected tree entry".into()));
                }
            } else {
                let current = session.manager.lock().unwrap().label_of(entry.id());
                app.picker = None;
                app.secret_prompt = Some(SecretPrompt {
                    kind: SecretPromptKind::TreeLabel(entry.id().into()),
                    value: current.unwrap_or_default(),
                });
            }
        }
        return Flow::Continue;
    }
    if *key == KeyEvent::ctrl('g')
        && let PickerKind::Session(_, global) = &picker.kind
    {
        let next = !*global;
        open_session_picker(app, session, next);
        return Flow::Continue;
    }
    if *key == KeyEvent::ctrl('r')
        && let PickerKind::Session(records, _) = &picker.kind
    {
        let path = picker
            .list
            .current()
            .and_then(|item| records.get(item.value))
            .and_then(|record| record.source.super_path())
            .map(Path::to_path_buf);
        if let Some(path) = path {
            app.picker = None;
            app.secret_prompt = Some(SecretPrompt {
                kind: SecretPromptKind::SessionRename(path),
                value: String::new(),
            });
        } else {
            app.cells
                .push(Cell::Notice("only SUPER sessions can be renamed".into()));
        }
        return Flow::Continue;
    }
    let activates_settings = matches!(&picker.kind, PickerKind::Settings)
        && picker.list.filter.is_empty()
        && key.key == Key::Char(' ')
        && !key.ctrl
        && !key.alt;
    let saves_default = matches!(&picker.kind, PickerKind::Model(_) | PickerKind::Thinking)
        && matches!(app.keybindings.action_for(key), Some(Action::SaveDefault));
    if key.key == Key::Enter || activates_settings || saves_default {
        let mut picker = app.picker.take().expect("picker is present");
        let value = picker.list.current().map(|item| item.value);
        let filter = std::mem::take(&mut picker.list.filter);
        let quits = matches!(picker.kind, PickerKind::WorktreeExit) && value.is_some();
        if let Some(value) = value {
            apply_picker_selection(
                app,
                session,
                PickerSelection {
                    kind: picker.kind,
                    value,
                    filter,
                },
                key.shift || saves_default,
                resources,
                command_tx,
            );
        }
        return if quits { Flow::Quit } else { Flow::Continue };
    }
    match key.key {
        Key::Escape => {
            app.picker = None;
        }
        Key::Up => picker.list.move_selection(-1),
        Key::Down => picker.list.move_selection(1),
        Key::Backspace => {
            let mut f = picker.list.filter.clone();
            f.pop();
            picker.list.set_filter(f);
        }
        Key::Char(c) if !key.ctrl && !key.alt => {
            let mut f = picker.list.filter.clone();
            f.push(c);
            picker.list.set_filter(f);
        }
        _ => {}
    }
    Flow::Continue
}

fn apply_picker_selection(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    selection: PickerSelection,
    save_default: bool,
    resources: &mut InteractiveResources,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let PickerSelection {
        kind,
        value,
        filter,
    } = selection;
    match kind {
        PickerKind::Model(models) => {
            if let Some(model) = models.get(value) {
                session.set_model(model.clone());
                if save_default {
                    resources.settings.default_provider = Some(model.provider.clone());
                    resources.settings.default_model = Some(model.id.clone());
                    keep_default_model_in_scope(resources, model);
                    save_interactive_settings(app, session, resources);
                    app.cells.push(Cell::Notice(format!(
                        "saved default model {}/{}",
                        model.provider, model.id
                    )));
                }
            }
        }
        PickerKind::Thinking => {
            if let Some(level) = THINKING_LEVELS.get(value).copied() {
                session.set_thinking_level(level);
                update_thinking_border(app, level);
                if save_default {
                    resources.settings.default_thinking_level = Some(level.as_str().into());
                    save_interactive_settings(app, session, resources);
                    app.cells.push(Cell::Notice(format!(
                        "saved default thinking level {}",
                        level.as_str()
                    )));
                }
            }
        }
        PickerKind::ScopedModels => {
            if let Some(model) = session.registry().all().get(value) {
                let enabled = resources.enabled_models.iter().position(|candidate| {
                    candidate.provider == model.provider && candidate.id == model.id
                });
                if let Some(position) = enabled {
                    resources.enabled_models.remove(position);
                } else {
                    resources.enabled_models.push(model.clone());
                }
                resources.settings.enabled_models = Some(
                    resources
                        .enabled_models
                        .iter()
                        .map(|model| format!("{}/{}", model.provider, model.id))
                        .collect(),
                );
                save_interactive_settings(app, session, resources);
                reopen_scoped_models_picker(app, session, resources, filter, value);
            }
        }
        PickerKind::Tree => {
            let target_id = session
                .manager
                .lock()
                .unwrap()
                .entries()
                .get(value)
                .map(|entry| entry.id().to_string());
            if let Some(target_id) = target_id {
                if session.manager.lock().unwrap().leaf_id() == Some(target_id.as_str()) {
                    app.cells
                        .push(Cell::Notice("already at the selected entry".into()));
                } else {
                    open_tree_summary_picker(app, target_id);
                }
            }
        }
        PickerKind::TreeSummary(target_id) => match value {
            0 => start_tree_navigation(app, session, target_id, false, None, command_tx),
            1 => start_tree_navigation(app, session, target_id, true, None, command_tx),
            2 => {
                app.secret_prompt = Some(SecretPrompt {
                    kind: SecretPromptKind::BranchSummary(target_id),
                    value: String::new(),
                });
            }
            _ => {}
        },
        PickerKind::Session(records, _) => {
            if let Some(record) = records.get(value) {
                switch_session(app, session, record);
            }
        }
        PickerKind::Fork => {
            let selected = session
                .manager
                .lock()
                .unwrap()
                .entries()
                .get(value)
                .cloned();
            let selected_id = selected.as_ref().map(|entry| entry.id().to_string());
            if let Some(super_coding::SessionEntry::Message {
                message: AgentMessage::User(user),
                ..
            }) = selected
            {
                let text = super_coding::shown_user_text(&user);
                let fork = session
                    .manager
                    .lock()
                    .unwrap()
                    .fork_active_branch(selected_id.as_deref(), false);
                match fork {
                    Ok(manager) => {
                        session.replace_manager(manager);
                        sync_session_title(app, session);
                        app.cells.clear();
                        app.cell_render_cache.clear();
                        app.editor.set_text(&text);
                        app.cells
                            .push(Cell::Notice("forked to a new session".into()));
                    }
                    Err(error) => app
                        .cells
                        .push(Cell::Error(format!("fork failed: {error:#}"))),
                }
            }
        }
        PickerKind::LoginProviders(providers) => {
            if let Some(provider) = providers.get(value) {
                open_login_methods_picker(app, provider);
            }
        }
        PickerKind::AccountProviders(providers, action) => {
            if let Some(provider) = providers.get(value) {
                if action == AccountAction::Add {
                    start_account_add(app, provider, None);
                } else {
                    open_accounts_picker(app, provider, action);
                }
            }
        }
        PickerKind::Accounts(provider, action) => match (value, action) {
            (ADD_ACCOUNT, _) => start_account_add(app, &provider, None),
            (index, AccountAction::Manage) => open_account_actions(app, &provider, index),
            (index, action) => {
                apply_account_action(app, &provider, index, action == AccountAction::Use)
            }
        },
        PickerKind::AccountActions(provider, index) => {
            if value < 2 {
                apply_account_action(app, &provider, index, value == 0);
            }
            open_accounts_picker(app, &provider, AccountAction::Manage);
        }
        PickerKind::LoginMethods(provider, choices) => {
            if let Some(choice) = choices.get(value) {
                match choice {
                    LoginChoice::Method(method) => {
                        start_login_method(app, &provider, *method, command_tx)
                    }
                    LoginChoice::External(source) => {
                        match super_ai::auth::external::import(source) {
                            Ok(()) => {
                                app.cells.push(Cell::Notice(format!(
                                    "imported {provider} credentials from {}",
                                    source.application
                                )));
                                complete_account_add(app, &provider, true);
                            }
                            Err(error) => {
                                complete_account_add(app, &provider, false);
                                app.cells.push(Cell::Error(format!(
                                    "credential import failed: {error:#}"
                                )))
                            }
                        }
                    }
                }
            }
        }
        PickerKind::Logout(providers) => {
            if let Some(provider) = providers.get(value) {
                if provider == crate::platform::PROVIDER {
                    start_platform_sign_out(app, command_tx);
                    return;
                }
                if provider == "cursor" {
                    app.model_catalog = None;
                }
                match super_ai::auth::remove_api_key(provider) {
                    Ok(true) => app.cells.push(Cell::Notice(format!(
                        "removed stored credentials for {provider}"
                    ))),
                    Ok(false) => app.cells.push(Cell::Notice(format!(
                        "no stored credentials for {provider}"
                    ))),
                    Err(error) => app
                        .cells
                        .push(Cell::Error(format!("logout failed: {error:#}"))),
                }
            }
        }
        PickerKind::Settings => {
            apply_settings_selection(app, session, resources, value);
            reopen_settings_picker(app, session, resources, filter, value);
        }
        PickerKind::Trust => {
            let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
            let trusted = value == 0;
            answer_approval_locally(app, if trusted { "trust" } else { "untrust" });
            let saved = super_coding::trust::save_decision(&cwd, trusted)
                .map(|()| trusted)
                .map_err(|error| format!("{error:#}"));
            commands::show(app, session, commands::Shown::TrustSaved(saved));
        }
        PickerKind::ImportConfirm(path) => {
            if value == 0 {
                import_session(app, session, &path);
            } else {
                app.cells
                    .push(Cell::Notice("session import cancelled".into()));
            }
        }
        PickerKind::Llama(models) => {
            if let Some(model) = models.get(value).cloned() {
                start_llama_action(app, model, command_tx);
            }
        }
        PickerKind::McpServers => {
            if let Some(name) = app.mcp_servers.get(value).map(|server| server.name.clone()) {
                open_mcp_actions(app, &name);
            }
        }
        PickerKind::McpActions(name, actions) => {
            if let Some(action) = actions.get(value).copied() {
                apply_mcp_action(app, name, action, command_tx);
            }
        }
        PickerKind::McpTools(name) => open_mcp_tools(app, &name),
        PickerKind::WorkflowApproval(plan, mut reply) => match value {
            0 => {
                if let Some(reply) = reply.take() {
                    let _ = reply.send(super_coding::workflows::ApprovalDecision::Approve);
                }
                answer_approval_locally(app, "approve");
                commands::show(
                    app,
                    session,
                    commands::Shown::WorkflowAnswered {
                        name: plan.name.clone(),
                        approved: true,
                        progress_view: true,
                    },
                );
            }
            1 => {
                // Show the script, then ask again rather than deciding for the
                // user.
                app.cells
                    .push(Cell::Notice(format!("workflow script\n\n{}", plan.source)));
                if let Some(reply) = reply.take() {
                    open_workflow_approval(app, plan, reply);
                }
            }
            _ => {
                if let Some(reply) = reply.take() {
                    let _ = reply.send(super_coding::workflows::ApprovalDecision::Cancel);
                }
                answer_approval_locally(app, "cancel");
                commands::show(
                    app,
                    session,
                    commands::Shown::WorkflowAnswered {
                        name: plan.name.clone(),
                        approved: false,
                        progress_view: true,
                    },
                );
            }
        },
        PickerKind::WorkflowRuns(ids) => {
            if let Some(id) = ids.get(value).copied() {
                open_workflow_view(app, session, Some(id));
            }
        }
        PickerKind::WorkflowSaveLocation(run) => {
            let location = if value == 0 {
                super_coding::workflows::SaveLocation::Project
            } else {
                super_coding::workflows::SaveLocation::Personal
            };
            let suggested = session
                .workflows()
                .and_then(|runtime| runtime.get(run))
                .map(|record| record.name.clone())
                .unwrap_or_default();
            app.secret_prompt = Some(SecretPrompt {
                kind: SecretPromptKind::WorkflowName(run, location),
                value: suggested,
            });
        }
        PickerKind::WorktreeExit => {
            let choice = if value == 1 {
                super_sdk::WORKTREE_REMOVE
            } else {
                super_sdk::WORKTREE_KEEP
            };
            answer_approval_locally(app, choice);
            settle_worktree_at_quit(app, session, choice);
        }
        #[cfg(unix)]
        PickerKind::Attached(picker) => {
            attached::apply_picker(app, session, picker, value, resources, command_tx)
        }
    }
}

/// Before the terminal quits: a session in a worktree it made with
/// `EnterWorktree` asks whether to keep or remove it, as a picker that
/// remote controllers see and may answer too. Returns whether the question
/// is open, so quitting waits for its answer.
/// The line of the running tool call `id`: the calls of one answer run at
/// the same time, so each update and result goes to the call it names. A
/// call without an id goes to the latest running one.
fn running_tool_call<'a>(cells: &'a mut [Cell], id: &str) -> Option<&'a mut Cell> {
    let named = cells.iter().rposition(
        |cell| matches!(cell, Cell::ToolCall { id: known, done: false, .. } if known == id),
    );
    let position = match named {
        Some(position) => position,
        None if id.is_empty() => cells
            .iter()
            .rposition(|cell| matches!(cell, Cell::ToolCall { done: false, .. }))?,
        None => return None,
    };
    cells.get_mut(position)
}

fn ask_before_quitting(app: &mut App, session: &super_coding::AgentSession) -> bool {
    if is_attached(app) || app.worktree_settled {
        return false;
    }
    let Some(entered) = session.worktree().filter(|entered| entered.created) else {
        return false;
    };
    let request = super_sdk::worktree_exit_request(&entered);
    // Each choice names the worktree it keeps or removes.
    let items = request
        .choices
        .iter()
        .enumerate()
        .map(|(value, choice)| SelectItem {
            label: choice.label.clone(),
            detail: choice.detail.clone().or_else(|| request.detail.clone()),
            value,
        })
        .collect();
    app.picker = Some(Picker {
        kind: PickerKind::WorktreeExit,
        list: SelectList::new(request.title.clone(), items, app.theme.clone()),
    });
    if app.open_approval.is_none() {
        register_approval(app, request);
    }
    true
}

/// Do what the question before quitting chose; quitting goes ahead. `remove`
/// stops the background tasks first and removes the worktree with whatever
/// is in it.
fn settle_worktree_at_quit(app: &mut App, session: &super_coding::AgentSession, choice: &str) {
    use super_coding::tools::worktree::{ExitAction, exit_worktree};
    let action = if choice == super_sdk::WORKTREE_REMOVE {
        session.stop_background_tasks();
        ExitAction::Remove
    } else {
        ExitAction::Keep
    };
    app.exit_note = Some(match exit_worktree(session, action, true) {
        Ok(exited) => exited.message,
        Err(error) => error,
    });
    app.worktree_settled = true;
}

fn keep_default_model_in_scope(
    resources: &mut InteractiveResources,
    model: &super_ai::Model,
) -> bool {
    if resources.enabled_models.is_empty()
        || resources
            .enabled_models
            .iter()
            .any(|candidate| candidate.provider == model.provider && candidate.id == model.id)
    {
        return false;
    }
    resources.enabled_models.push(model.clone());
    resources.settings.enabled_models = Some(
        resources
            .enabled_models
            .iter()
            .map(|model| format!("{}/{}", model.provider, model.id))
            .collect(),
    );
    true
}

fn format_transport(transport: Transport) -> &'static str {
    match transport {
        Transport::Auto => "auto",
        Transport::Sse => "sse",
        Transport::WebSocket => "websocket",
        Transport::WebSocketCached => "websocket-cached",
    }
}

fn format_queue_mode(mode: QueueMode) -> &'static str {
    match mode {
        QueueMode::All => "all",
        QueueMode::OneAtATime => "one-at-a-time",
    }
}

fn save_interactive_settings(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    resources: &InteractiveResources,
) {
    match resources.settings.save_global() {
        Ok(()) => session.update_settings(resources.settings.clone()),
        Err(error) => app
            .cells
            .push(Cell::Error(format!("could not save settings: {error:#}"))),
    }
}

fn apply_settings_selection(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    resources: &mut InteractiveResources,
    value: usize,
) {
    if change_setting(app, session, resources, value) {
        save_interactive_settings(app, session, resources);
    }
}

/// Change the setting of the row `value` in `resources`, as choosing the
/// row does. Returns whether a setting changed, so that there is something
/// to save.
fn change_setting(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    resources: &mut InteractiveResources,
    value: usize,
) -> bool {
    match value {
        0 => {
            let levels = [
                ThinkingLevel::Off,
                ThinkingLevel::Minimal,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::Xhigh,
                ThinkingLevel::Max,
            ];
            let current = session.thinking_level();
            let position = levels
                .iter()
                .position(|level| *level == current)
                .unwrap_or(0);
            let next = levels[(position + 1) % levels.len()];
            session.set_thinking_level(next);
            resources.settings.default_thinking_level = Some(next.as_str().into());
            update_thinking_border(app, next);
        }
        1 => {
            // Cycle through every available theme (built-ins first).
            let position = resources
                .themes
                .iter()
                .position(|theme| theme.name == app.theme.name)
                .unwrap_or(0);
            let next = resources.themes[(position + 1) % resources.themes.len()].clone();
            resources.settings.theme = Some(next.name.clone());
            app.apply_theme(next);
            update_thinking_border(app, session.thinking_level());
        }
        2 => {
            resources.settings.hide_thinking_block = !resources.settings.hide_thinking_block;
            app.hide_thinking = resources.settings.hide_thinking_block;
        }
        3 => {
            resources.settings.transport = match resources.settings.transport {
                Transport::Auto => Transport::Sse,
                Transport::Sse => Transport::WebSocket,
                Transport::WebSocket => Transport::WebSocketCached,
                Transport::WebSocketCached => Transport::Auto,
            };
        }
        4 => {
            resources.settings.steering_mode = match resources.settings.steering_mode {
                QueueMode::All => QueueMode::OneAtATime,
                QueueMode::OneAtATime => QueueMode::All,
            };
        }
        5 => {
            resources.settings.follow_up_mode = match resources.settings.follow_up_mode {
                QueueMode::All => QueueMode::OneAtATime,
                QueueMode::OneAtATime => QueueMode::All,
            };
        }
        6 => resources.settings.compaction.enabled = !resources.settings.compaction.enabled,
        7 => resources.settings.retry.enabled = !resources.settings.retry.enabled,
        8 => resources.settings.quiet_startup = !resources.settings.quiet_startup,
        9 => {
            resources.settings.default_project_trust =
                match resources.settings.default_project_trust {
                    super_coding::settings::ProjectTrustDefault::Ask => {
                        super_coding::settings::ProjectTrustDefault::Always
                    }
                    super_coding::settings::ProjectTrustDefault::Always => {
                        super_coding::settings::ProjectTrustDefault::Never
                    }
                    super_coding::settings::ProjectTrustDefault::Never => {
                        super_coding::settings::ProjectTrustDefault::Ask
                    }
                };
        }
        10 => {
            resources.settings.enable_skill_commands =
                Some(!resources.settings.enable_skill_commands.unwrap_or(true));
        }
        11 => {
            resources.settings.markdown.mermaid = match resources.settings.markdown.mermaid {
                MermaidRendering::Streaming => MermaidRendering::Final,
                MermaidRendering::Final => MermaidRendering::Off,
                MermaidRendering::Off => MermaidRendering::Streaming,
            };
            app.mermaid_mode = mermaid_mode(resources.settings.markdown.mermaid);
        }
        12 => {
            resources.settings.auto_recap = Some(!resources.settings.auto_recap_enabled());
            app.idle_recap_armed = resources.settings.auto_recap_enabled();
            app.last_user_activity = Instant::now();
        }
        13 => {
            resources.settings.subagents.enabled = !resources.settings.subagents.enabled;
        }
        14 => {
            if !resources.settings.subagents.enabled {
                // Workflows are built on child agents, so this row cannot be
                // turned on by itself.
                app.cells.push(Cell::Notice(
                    "turn Subagents on first. Dynamic workflows are built on them".into(),
                ));
                return false;
            }
            resources.settings.workflows.enabled = !resources.settings.workflows.enabled;
        }
        15 => {
            let Some(mode) = next_compaction_mode(
                resources.settings.compaction.mode,
                typesafe_available(session),
            ) else {
                app.cells.push(Cell::Notice(
                    "Jev compaction needs TypeSafe credentials. Run /login typesafe or set TYPESAFE_API_KEY"
                        .into(),
                ));
                return false;
            };
            resources.settings.compaction.mode = mode;
        }
        16 => {
            let Some(mode) = next_reasoning_effort_mode(
                resources.settings.reasoning_effort.mode,
                typesafe_available(session),
            ) else {
                app.cells.push(Cell::Notice(
                    "Jev dynamic reasoning was selected, but it needs a TypeSafe API key. Run /login typesafe or set TYPESAFE_API_KEY, then select it again"
                        .into(),
                ));
                return false;
            };
            resources.settings.reasoning_effort.mode = mode;
        }
        17 => {
            resources.settings.mode = match resources.settings.mode {
                Mode::Basic => Mode::Advanced,
                Mode::Advanced => Mode::Basic,
            };
        }
        18 => {
            // From the size in effect to the next one; the size is then
            // one the user chose, medium too.
            resources.settings.workflows.size =
                Some(resources.settings.workflows.effective_size().next());
        }
        _ => return false,
    }
    true
}

fn switch_session(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    record: &SessionRecord,
) {
    let current = session
        .manager
        .lock()
        .unwrap()
        .session_file()
        .map(Path::to_path_buf);
    let result = match &record.source {
        SessionSource::Super(path)
            if current.as_deref() != Some(path.as_path())
                && super_daemon::session_lock::is_held(path) =>
        {
            Err(anyhow::anyhow!(
                "it is open in another SUPER process (the SUPER daemon or another terminal)"
            ))
        }
        SessionSource::Super(path) => super_coding::SessionManager::open(path),
        source => session_sources::import(source).and_then(|messages| {
            if messages.is_empty() {
                anyhow::bail!("session has no user or assistant text");
            }
            let session_dir = session.manager.lock().unwrap().session_dir().to_path_buf();
            let mut manager = super_coding::SessionManager::create(&record.cwd, Some(session_dir))?;
            manager.append_messages_with_session_info(messages, &record.title)?;
            Ok(manager)
        }),
    };
    match result {
        Ok(manager) => {
            session.replace_manager(manager);
            commands::show(
                app,
                session,
                commands::Shown::Resumed {
                    source: record.source.name(),
                    id: record.id.clone(),
                },
            );
        }
        Err(error) => app
            .cells
            .push(Cell::Error(format!("could not resume session: {error:#}"))),
    }
}

/// Add the transcript line of a message that reached the agent from
/// outside a tool call (a task's notice, a monitor's event, an agent's
/// message, a wake-up, a loop's round); nothing for any other message.
///
/// Consecutive quiet ticks fold into one line with their count. A tick is
/// a wake-up or a round of a self-paced loop with what the agent did
/// after it, and it is quiet when the model marked the wake-up it
/// scheduled as `noop`: the line of the tick after it says so. When such
/// a line comes and the cells end with the line of a quiet tick followed
/// by nothing but the agent's own work (its text, its thinking, its
/// finished tool calls), those cells go, and the new line counts one tick
/// more. A tick that holds anything else, such as a message of the user or
/// a task's notice, stays as it is.
///
/// Returns the index of the first cell that changed.
fn push_background_cell(cells: &mut Vec<Cell>, message: &AgentMessage) -> Option<usize> {
    if let Some(line) = task_ui::noop_tick(message) {
        let mut count = 1;
        if let Some(tick) = cells.iter().rposition(|cell| {
            !matches!(
                cell,
                Cell::AssistantFinal(_) | Cell::Thinking(_) | Cell::ToolCall { done: true, .. }
            )
        }) && let Cell::NoopTick { count: folded, .. } = &cells[tick]
        {
            count += folded;
            cells.truncate(tick);
        }
        cells.push(Cell::NoopTick { line, count });
        return Some(cells.len() - 1);
    }
    let line = task_ui::background_line(message)?;
    cells.push(Cell::Notice(line));
    Some(cells.len() - 1)
}

fn session_cells(session: &Arc<super_coding::AgentSession>) -> Vec<Cell> {
    let manager = session.manager.lock().unwrap();
    let mut cells = Vec::new();
    for entry in manager.branch_entries(None) {
        if let super_coding::SessionEntry::Message { message, .. } = entry {
            match message {
                AgentMessage::User(user) => {
                    cells.push(Cell::User(super_coding::shown_user_text(user)))
                }
                AgentMessage::Assistant(assistant) => {
                    let thinking: String = assistant
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Thinking { thinking, .. } => Some(thinking.as_str()),
                            _ => None,
                        })
                        .collect();
                    if !thinking.is_empty() {
                        cells.push(Cell::Thinking(thinking));
                    }
                    cells.push(Cell::AssistantFinal(assistant.text()));
                }
                AgentMessage::BashExecution(bash) => cells.push(Cell::BashExecution {
                    command: bash.command.clone(),
                    output: bash.output.clone(),
                    exclude_from_context: bash.exclude_from_context,
                }),
                AgentMessage::Custom(_) => {
                    push_background_cell(&mut cells, message);
                }
                _ => {}
            }
        }
    }
    cells
}

fn start_login_method(
    app: &mut App,
    provider: &str,
    method: super_ai::auth::LoginMethod,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    use super_ai::auth::LoginMethod;
    match method {
        LoginMethod::ApiKey => {
            app.secret_prompt = Some(SecretPrompt {
                kind: if matches!(
                    provider,
                    "google-vertex"
                        | "cloudflare-workers-ai"
                        | "cloudflare-ai-gateway"
                        | "databricks-unity-gateway"
                        | "snowflake-cortex"
                ) {
                    SecretPromptKind::ProviderConfig(provider.into())
                } else {
                    SecretPromptKind::ApiKey(provider.into())
                },
                value: String::new(),
            });
        }
        LoginMethod::AzureEntraId => match super_ai::auth::store_azure_entra_id() {
            Ok(()) => app.cells.push(Cell::Notice(
                "enabled Microsoft Entra ID default credentials for Azure OpenAI".into(),
            )),
            Err(error) => app.cells.push(Cell::Error(format!(
                "could not save Azure authentication: {error:#}"
            ))),
        },
        LoginMethod::BrowserOAuth => start_provider_browser_login(app, provider, command_tx),
        LoginMethod::DeviceOAuth if provider == "github-copilot" => {
            app.secret_prompt = Some(SecretPrompt {
                kind: SecretPromptKind::GitHubEnterpriseDomain,
                value: String::new(),
            });
        }
        LoginMethod::DeviceOAuth => start_provider_device_login(app, provider, command_tx, None),
        LoginMethod::ManualOAuth if provider == "anthropic" => {
            match super_ai::auth::anthropic::start_authorization(&Default::default()) {
                Ok(pending) => {
                    let opened = crate::auth_flow::open_browser(&pending.authorization_url);
                    app.cells.push(Cell::Notice(if opened {
                        "finish Anthropic authentication, then paste the callback here".into()
                    } else {
                        format!(
                            "open this URL, then paste the callback here: {}",
                            pending.authorization_url
                        )
                    }));
                    app.secret_prompt = Some(SecretPrompt {
                        kind: SecretPromptKind::AnthropicManual(pending),
                        value: String::new(),
                    });
                }
                Err(error) => app.cells.push(Cell::Error(format!(
                    "could not start Anthropic login: {error:#}"
                ))),
            }
        }
        LoginMethod::ManualOAuth if provider == "openrouter" => {
            let callback = "http://127.0.0.1/oauth/callback";
            match super_ai::auth::openrouter::start_authorization(&Default::default(), callback) {
                Ok(pending) => {
                    let opened = crate::auth_flow::open_browser(&pending.authorization_url);
                    app.cells.push(Cell::Notice(if opened {
                        "finish OpenRouter authentication, then paste the final redirect URL".into()
                    } else {
                        format!(
                            "open this URL, then paste the final redirect URL: {}",
                            pending.authorization_url
                        )
                    }));
                    app.secret_prompt = Some(SecretPrompt {
                        kind: SecretPromptKind::OpenRouterManual(pending),
                        value: String::new(),
                    });
                }
                Err(error) => app.cells.push(Cell::Error(format!(
                    "could not start OpenRouter login: {error:#}"
                ))),
            }
        }
        LoginMethod::GoogleApplicationDefault => {
            app.secret_prompt = Some(SecretPrompt {
                kind: SecretPromptKind::GoogleApplicationDefault,
                value: String::new(),
            });
        }
        LoginMethod::AwsProfile => {
            app.secret_prompt = Some(SecretPrompt {
                kind: SecretPromptKind::AwsProfile,
                value: String::new(),
            });
        }
        LoginMethod::AwsAmbient => {
            let mut env = std::collections::BTreeMap::new();
            env.insert("AWS_AMBIENT".into(), "true".into());
            match super_ai::auth::store_api_key_with_env("amazon-bedrock", "", env) {
                Ok(()) => app.cells.push(Cell::Notice(
                    "enabled the AWS SDK default credential chain".into(),
                )),
                Err(error) => app.cells.push(Cell::Error(format!(
                    "could not save AWS authentication: {error:#}"
                ))),
            }
        }
        _ => app.cells.push(Cell::Error(format!(
            "{} is not available for {provider}",
            method.label()
        ))),
    }
}

fn start_provider_browser_login(
    app: &mut App,
    provider: &str,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let provider = provider.to_string();
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some(format!("logging in to {provider}"));
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let url_tx = tx.clone();
        let result = crate::auth_flow::login_browser(&provider, &cancel, move |url| {
            let opened = crate::auth_flow::open_browser(url);
            let _ = url_tx.send(CommandEvent::BrowserLoginUrl {
                url: url.to_string(),
                opened,
            });
        })
        .await
        .map_err(|error| format!("{error:#}"));
        let _ = tx.send(CommandEvent::BrowserLoginFinished { provider, result });
    });
}

fn start_provider_device_login(
    app: &mut App,
    provider: &str,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
    github_domain: Option<String>,
) {
    let provider = provider.to_string();
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some(format!("starting device login for {provider}"));
    let tx = command_tx.clone();
    tokio::spawn(async move {
        if provider == crate::platform::PROVIDER {
            let notice_tx = tx.clone();
            let result = crate::platform::sign_in(&cancel, move |device| {
                let opened = crate::auth_flow::open_browser(device.browser_url());
                let _ = notice_tx.send(CommandEvent::DeviceLoginNotice {
                    provider: crate::platform::PROVIDER.into(),
                    url: device.verification_uri.clone(),
                    code: device.display_code(),
                    opened,
                });
            })
            .await
            .map_err(|error| format!("{error:#}"));
            let _ = tx.send(CommandEvent::PlatformSignIn(result));
            return;
        }
        let result: Result<()> = async {
            match provider.as_str() {
                "openai-codex" => {
                    let config = super_ai::auth::openai_codex::OAuthConfig::default();
                    let device =
                        super_ai::auth::openai_codex::start_device_authorization(&config, &cancel)
                            .await?;
                    let opened = crate::auth_flow::open_browser(&device.verification_uri);
                    let _ = tx.send(CommandEvent::DeviceLoginNotice {
                        provider: provider.clone(),
                        url: device.verification_uri.clone(),
                        code: device.user_code.clone(),
                        opened,
                    });
                    let credential = super_ai::auth::openai_codex::finish_device_authorization(
                        &config, &device, &cancel,
                    )
                    .await?;
                    super_ai::auth::store_oauth(&provider, credential)
                }
                "github-copilot" => {
                    let config = super_ai::auth::github_copilot::OAuthConfig {
                        domain: github_domain.unwrap_or_else(|| "github.com".into()),
                    };
                    let device = super_ai::auth::github_copilot::start(&config, &cancel).await?;
                    let opened = crate::auth_flow::open_browser(&device.verification_uri);
                    let _ = tx.send(CommandEvent::DeviceLoginNotice {
                        provider: provider.clone(),
                        url: device.verification_uri.clone(),
                        code: device.user_code.clone(),
                        opened,
                    });
                    let credential =
                        super_ai::auth::github_copilot::finish(&config, &device, &cancel).await?;
                    super_ai::auth::store_oauth(&provider, credential)
                }
                "kimi-coding" => {
                    let config = super_ai::auth::kimi_coding::OAuthConfig::default();
                    let device = super_ai::auth::kimi_coding::start(&config, &cancel).await?;
                    let opened = crate::auth_flow::open_browser(&device.verification_uri);
                    let _ = tx.send(CommandEvent::DeviceLoginNotice {
                        provider: provider.clone(),
                        url: device.verification_uri.clone(),
                        code: device.user_code.clone(),
                        opened,
                    });
                    let credential =
                        super_ai::auth::kimi_coding::finish(&config, &device, &cancel).await?;
                    super_ai::auth::store_oauth(&provider, credential)
                }
                "meta" => {
                    let config = super_ai::auth::meta::OAuthConfig::default();
                    let device = super_ai::auth::meta::start(&config, &cancel).await?;
                    let opened = crate::auth_flow::open_browser(&device.verification_uri);
                    let _ = tx.send(CommandEvent::DeviceLoginNotice {
                        provider: provider.clone(),
                        url: device.verification_uri.clone(),
                        code: device.user_code.clone(),
                        opened,
                    });
                    let credential =
                        super_ai::auth::meta::finish(&config, &device, &cancel).await?;
                    super_ai::auth::store_oauth(&provider, credential)
                }
                "xai" => {
                    let config = super_ai::auth::xai::OAuthConfig::default();
                    let device = super_ai::auth::xai::start(&config, &cancel).await?;
                    let opened = crate::auth_flow::open_browser(&device.verification_uri);
                    let _ = tx.send(CommandEvent::DeviceLoginNotice {
                        provider: provider.clone(),
                        url: device.verification_uri.clone(),
                        code: device.user_code.clone(),
                        opened,
                    });
                    let credential = super_ai::auth::xai::finish(&config, &device, &cancel).await?;
                    super_ai::auth::store_oauth(&provider, credential)
                }
                "radius" => {
                    let config = super_ai::auth::radius::OAuthConfig::default();
                    let device = super_ai::auth::radius::start_device(&config, &cancel).await?;
                    let opened = crate::auth_flow::open_browser(&device.verification_uri);
                    let _ = tx.send(CommandEvent::DeviceLoginNotice {
                        provider: provider.clone(),
                        url: device.verification_uri.clone(),
                        code: device.user_code.clone(),
                        opened,
                    });
                    let credential =
                        super_ai::auth::radius::finish_device(&config, &device, &cancel).await?;
                    super_ai::auth::store_oauth(&provider, credential)
                }
                _ => Err(anyhow::anyhow!(
                    "device login is not available for {provider}"
                )),
            }
        }
        .await;
        let result = result.map_err(|error| format!("{error:#}"));
        let _ = tx.send(CommandEvent::BrowserLoginFinished { provider, result });
    });
}

/// Put the SUPER platform's models into the registry the pickers use. An
/// empty list removes them.
fn apply_platform_models(app: &mut App, models: Vec<super_ai::Model>) {
    // Later catalog builds (the first `/model` refreshes Cursor's account
    // models) apply this list too, so the startup catalog stays untouched.
    app.platform_models = Some(models.clone());
    if let Some(catalog) = app.model_catalog.as_deref() {
        let mut registry = catalog.clone();
        registry.replace_provider_models(crate::platform::PROVIDER, models);
        app.model_catalog = Some(Arc::new(registry));
    }
}

/// Refresh the SUPER model list once per start. Signed out, nothing runs
/// and no request is made.
fn spawn_platform_model_refresh(command_tx: &mpsc::UnboundedSender<CommandEvent>) {
    if !super_ai::auth::super_platform::is_signed_in() {
        return;
    }
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = crate::platform::refresh_models(&CancellationToken::new())
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(CommandEvent::PlatformModels(result));
    });
}

/// `/logout super`: revoke the device on the platform, then forget the
/// credential and the models. The session keeps running locally.
fn start_platform_sign_out(app: &mut App, command_tx: &mpsc::UnboundedSender<CommandEvent>) {
    app.command_status = Some(format!("signing out of {}", crate::platform::DISPLAY_NAME));
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = crate::platform::sign_out()
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(CommandEvent::PlatformSignOut(result));
    });
}

fn llama_configuration() -> Result<(String, Option<String>)> {
    let env = super_ai::auth::stored_credential_env("llama.cpp");
    let url = std::env::var("LLAMA_BASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| env.get("LLAMA_BASE_URL").cloned())
        .ok_or_else(|| anyhow::anyhow!("configure llama.cpp with /login llama.cpp first"))?;
    let key = super_ai::auth::resolve_api_key("llama.cpp", &Default::default());
    Ok((
        url.trim_end_matches('/').trim_end_matches("/v1").into(),
        key,
    ))
}

async fn llama_request(
    url: &str,
    key: Option<&str>,
    path: &str,
    method: reqwest::Method,
    body: Option<serde_json::Value>,
    cancel: &CancellationToken,
) -> Result<serde_json::Value> {
    let mut request = super_ai::stream::http_client().request(method, format!("{url}{path}"));
    if let Some(key) = key.filter(|key| *key != "llama.cpp") {
        request = request.bearer_auth(key);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = tokio::select! {
        response = request.send() => response?,
        _ = cancel.cancelled() => anyhow::bail!("llama.cpp command cancelled"),
    };
    let status = response.status();
    let payload: serde_json::Value = response.json().await.unwrap_or_default();
    if !status.is_success() {
        let message = payload
            .pointer("/error/message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("llama.cpp request failed");
        anyhow::bail!("{message} (HTTP {status})");
    }
    Ok(payload)
}

fn start_llama_list(app: &mut App, command_tx: &mpsc::UnboundedSender<CommandEvent>) {
    let (url, key) = match llama_configuration() {
        Ok(configuration) => configuration,
        Err(error) => {
            app.cells.push(Cell::Error(format!("{error:#}")));
            return;
        }
    };
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some("reading llama.cpp models".into());
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = llama_request(
            &url,
            key.as_deref(),
            "/models",
            reqwest::Method::GET,
            None,
            &cancel,
        )
        .await
        .and_then(|payload| {
            serde_json::from_value::<Vec<LlamaModel>>(payload["data"].clone())
                .map_err(anyhow::Error::from)
        })
        .map_err(|error| format!("could not read llama.cpp models: {error:#}"));
        let _ = tx.send(CommandEvent::LlamaModels(result));
    });
}

fn start_llama_action(
    app: &mut App,
    model: LlamaModel,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let (url, key) = match llama_configuration() {
        Ok(configuration) => configuration,
        Err(error) => {
            app.cells.push(Cell::Error(format!("{error:#}")));
            return;
        }
    };
    let unload = matches!(model.status.value.as_str(), "loaded" | "sleeping");
    let action = if unload { "unload" } else { "load" };
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some(format!("{action}ing {}", model.id));
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = llama_request(
            &url,
            key.as_deref(),
            &format!("/models/{action}"),
            reqwest::Method::POST,
            Some(serde_json::json!({ "model": model.id })),
            &cancel,
        )
        .await
        .map(|_| format!("{} request sent for {}", action, model.id))
        .map_err(|error| format!("llama.cpp {action} failed: {error:#}"));
        let _ = tx.send(CommandEvent::LlamaActionFinished(result));
    });
}

fn run_provider_command(app: &mut App, arguments: &str) {
    use super_ai::provider_config::{self, AddProvider, ProviderApi};

    let parts = arguments.split_whitespace().collect::<Vec<_>>();
    match parts.first().copied().unwrap_or("list") {
        "list" if parts.len() == 1 => match provider_config::list() {
            Ok(providers) if providers.is_empty() => app.cells.push(Cell::Notice(format!(
                "No custom providers configured.\n\n{}",
                provider_tui_usage()
            ))),
            Ok(providers) => {
                let rows = providers
                    .iter()
                    .map(|provider| {
                        format!(
                            "• {} · {} · {}\n  models: {}",
                            provider.id,
                            provider.api,
                            provider.base_url,
                            provider.models.join(", ")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                app.cells.push(Cell::Notice(format!(
                    "Custom providers\n\n{rows}\n\n{}",
                    provider_tui_usage()
                )));
            }
            Err(error) => app.cells.push(Cell::Error(format!(
                "could not list custom providers: {error:#}"
            ))),
        },
        "add" if (5..=6).contains(&parts.len()) => {
            let api = match parts[2].parse::<ProviderApi>() {
                Ok(api) => api,
                Err(error) => {
                    app.cells.push(Cell::Error(format!("{error:#}")));
                    return;
                }
            };
            let credential = parts.get(5).copied();
            let auth_provider = credential
                .and_then(|value| value.strip_prefix("auth:"))
                .map(str::to_owned);
            let api_key_env = credential
                .filter(|value| !value.starts_with("auth:") && *value != "--no-auth")
                .map(|value| value.trim_start_matches('$').to_owned());
            let id = parts[1].to_string();
            let result = provider_config::add(&AddProvider {
                id: id.clone(),
                name: None,
                base_url: parts[3].to_string(),
                api,
                model_id: parts[4].to_string(),
                model_name: None,
                api_key_env,
                auth_provider,
                no_auth: credential == Some("--no-auth"),
                headers: std::collections::BTreeMap::new(),
                reasoning: api != ProviderApi::ChatCompletions,
                context_window: 128_000,
                max_tokens: 16_384,
            });
            match result {
                Ok(_) => app.cells.push(Cell::Notice(format!(
                    "Saved provider {id}. Restart SUPER to load its models."
                ))),
                Err(error) => app
                    .cells
                    .push(Cell::Error(format!("could not save provider: {error:#}"))),
            }
        }
        "remove" if parts.len() == 2 => match provider_config::remove(parts[1]) {
            Ok(true) => app.cells.push(Cell::Notice(format!(
                "Removed provider {}. Restart SUPER to update the model list.",
                parts[1]
            ))),
            Ok(false) => app.cells.push(Cell::Notice(format!(
                "No custom provider named {}.",
                parts[1]
            ))),
            Err(error) => app
                .cells
                .push(Cell::Error(format!("could not remove provider: {error:#}"))),
        },
        _ => app.cells.push(Cell::Notice(provider_tui_usage().into())),
    }
}

fn provider_tui_usage() -> &'static str {
    "Usage:\n/provider add <id> <chat-completions|responses|codex> <base-url> <model> [KEY_ENV|auth:<provider>|--no-auth]\n/provider list\n/provider remove <id>"
}

fn webmcp_manager(
    settings: &super_coding::settings::WebMcpSettings,
) -> super_webmcp::WebMcpManager {
    super_webmcp::WebMcpManager::new(super_webmcp::WebMcpConfig {
        allowed_origins: settings.allowed_origins.clone(),
        disallowed_origins: settings.disallowed_origins.clone(),
        cdp: settings.cdp.clone(),
    })
}

fn start_webmcp(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    command: &str,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let manager = app.webmcp_manager.clone();
    let tx = command_tx.clone();
    match command {
        "" | "connect" => {
            session.remove_session_tool("webmcp");
            app.command_status = Some("connecting to Chrome WebMCP".into());
            tokio::spawn(async move {
                let result = manager
                    .connect()
                    .await
                    .map(|_| WebMcpCommandResult::Connected)
                    .map_err(|error| format!("{error:#}"));
                let _ = tx.send(CommandEvent::WebMcpFinished(result));
            });
        }
        "list" => {
            app.command_status = Some("reading Chrome WebMCP tools".into());
            tokio::spawn(async move {
                let result = if manager.is_connected().await {
                    Ok(WebMcpCommandResult::Listed(manager.tools().await))
                } else {
                    Err("not connected. Run /webmcp first".into())
                };
                let _ = tx.send(CommandEvent::WebMcpFinished(result));
            });
        }
        "disconnect" => {
            session.remove_session_tool("webmcp");
            app.command_status = Some("disconnecting Chrome WebMCP".into());
            tokio::spawn(async move {
                manager.disconnect().await;
                let _ = tx.send(CommandEvent::WebMcpFinished(Ok(
                    WebMcpCommandResult::Disconnected,
                )));
            });
        }
        _ => app.cells.push(Cell::Notice(
            "usage: /webmcp [connect|list|disconnect]".into(),
        )),
    }
}

fn run_slash_command(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    command: &str,
    args: &Args,
    resources: &mut InteractiveResources,
    running_task: &mut Option<tokio::task::JoinHandle<()>>,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) -> Flow {
    let mut parts = command.splitn(2, ' ');
    let name = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim().to_string();

    #[cfg(unix)]
    if let Some(flow) = attached::slash_command(app, session, name, &rest, resources, command_tx) {
        return flow;
    }
    match name {
        "quit" | "exit" => return Flow::Quit,
        "help" | "hotkeys" => {
            app.cells.push(Cell::Notice(hotkeys_text(&app.keybindings)));
        }
        "model" => {
            if rest.is_empty()
                || rest == "cursor"
                || rest.starts_with("cursor/")
                || (session.model().provider == "cursor" && !rest.contains('/'))
            {
                open_model_picker(
                    app,
                    session,
                    (!rest.is_empty()).then_some(rest.as_str()),
                    command_tx,
                );
            } else if let Some((model, thinking)) = session.registry().resolve(&rest, None) {
                let copilot_models = super_ai::auth::stored_oauth_model_ids("github-copilot");
                if account_allows_model(&model, copilot_models.as_deref()) {
                    session.set_model(model);
                    if let Some(thinking) = thinking {
                        session.set_thinking_level(thinking);
                        update_thinking_border(app, thinking);
                    }
                } else {
                    app.cells.push(Cell::Error(format!(
                        "model {rest} is not available for this GitHub Copilot account"
                    )));
                }
            } else {
                open_model_picker_with_filter(app, &session.registry(), Some(&rest));
            }
        }
        "thinking" => {
            if rest.is_empty() {
                open_thinking_picker(app, session);
            } else if !session.model().reasoning {
                app.cells
                    .push(Cell::Notice("this model has no thinking levels".into()));
            } else if let Some(level) = ThinkingLevel::parse(&rest) {
                session.set_thinking_level(level);
                commands::show(app, session, commands::Shown::ThinkingLevel(level));
            } else {
                app.cells.push(Cell::Error(format!(
                    "invalid thinking level: {rest}. Use off, minimal, low, medium, high, xhigh, or max"
                )));
            }
        }
        "fast"
            if rest.is_empty() && !session.fast_mode() && !session.model().supports_fast_mode() =>
        {
            app.cells.push(Cell::Error(format!(
                "fast mode is not available for {}/{}",
                session.model().provider,
                session.model().id
            )));
        }
        "fast" if rest.is_empty() => {
            let enabled = !session.fast_mode();
            session.set_fast_mode(enabled);
            let message = if enabled {
                "fast mode is on for this session. Provider costs can increase"
            } else {
                "fast mode is off for this session"
            };
            app.cells.push(Cell::Notice(message.into()));
        }
        "fast" => app.cells.push(Cell::Notice("usage: /fast".into())),
        "cache-usage" => {
            let values = rest.split_whitespace().collect::<Vec<_>>();
            let report = match values.as_slice() {
                [] => Ok(crate::cache::render_manager(
                    &session.manager.lock().unwrap(),
                    None,
                )),
                ["all"] => {
                    let session_dir = session.manager.lock().unwrap().session_dir().to_path_buf();
                    crate::cache::render_saved(&session_dir, None, None)
                }
                [provider] => Ok(crate::cache::render_manager(
                    &session.manager.lock().unwrap(),
                    Some(provider),
                )),
                ["all", provider] => {
                    let session_dir = session.manager.lock().unwrap().session_dir().to_path_buf();
                    crate::cache::render_saved(&session_dir, None, Some(provider))
                }
                _ => {
                    app.cells
                        .push(Cell::Notice("usage: /cache-usage [all] [provider]".into()));
                    return Flow::Continue;
                }
            };
            match report {
                Ok(report) => app.cells.push(Cell::Notice(report)),
                Err(error) => app.cells.push(Cell::Error(format!(
                    "could not read cache history: {error:#}"
                ))),
            }
        }
        "bug" => {
            const URL: &str = "https://github.com/chwzr/super/issues/new";
            if crate::auth_flow::open_browser(URL) {
                app.cells
                    .push(Cell::Notice("opened the SUPER bug report page".into()));
            } else {
                app.cells.push(Cell::Notice(format!(
                    "a browser is not available. Open a bug report here: {URL}"
                )));
            }
        }
        "scoped-models" => open_scoped_models_picker(app, session, resources),
        "settings" => open_settings_picker(app, session, resources),
        "voice" => {
            if let Some(backend) = crate::voice::Backend::parse(&rest) {
                if let Err(error) = crate::voice::check_setup(backend) {
                    app.cells
                        .push(Cell::Error(format!("voice unavailable: {error:#}")));
                    return Flow::Continue;
                }
                app.recording = None;
                app.voice_preview = None;
                app.voice_generation = app.voice_generation.wrapping_add(1);
                app.voice_busy = false;
                resources.settings.voice_backend = Some(backend.name().into());
                save_interactive_settings(app, session, resources);
                if app.voice_mode == VoiceMode::Off {
                    app.voice_mode = VoiceMode::Hold;
                }
                app.cells.push(Cell::Notice(format!(
                    "voice backend: {}. {}",
                    backend.name(),
                    if backend == crate::voice::Backend::Local {
                        "Audio stays local."
                    } else {
                        "Microphone audio is sent to this provider."
                    }
                )));
                return Flow::Continue;
            }
            match VoiceMode::parse(&rest) {
                Some(mode) => {
                    if mode != VoiceMode::Off
                        && let Err(error) = crate::voice::check_setup(
                            crate::voice::Backend::parse(
                                resources
                                    .settings
                                    .voice_backend
                                    .as_deref()
                                    .unwrap_or("local"),
                            )
                            .unwrap_or(crate::voice::Backend::Local),
                        )
                    {
                        app.cells
                            .push(Cell::Error(format!("voice unavailable: {error:#}")));
                        return Flow::Continue;
                    }
                    if mode == VoiceMode::Off {
                        app.recording = None;
                        app.voice_preview = None;
                        app.voice_generation = app.voice_generation.wrapping_add(1);
                        app.voice_busy = false;
                    }
                    app.voice_mode = mode;
                    let notice = match mode {
                        VoiceMode::Hold => {
                            "Voice mode enabled (hold). Hold space to record; release to transcribe. Requires a terminal with Kitty key-release support; use /voice tap otherwise."
                        }
                        VoiceMode::Tap => {
                            "Voice mode enabled (tap). Press space to start, then space to stop recording."
                        }
                        VoiceMode::Off => "Voice mode disabled.",
                    };
                    let backend = crate::voice::Backend::parse(
                        resources
                            .settings
                            .voice_backend
                            .as_deref()
                            .unwrap_or("local"),
                    )
                    .unwrap_or(crate::voice::Backend::Local);
                    app.cells.push(Cell::Notice(format!("{notice} Backend: {}{} Dictation language: {} (/config voice-language <code> to change).", backend.name(), if mode != VoiceMode::Off && backend != crate::voice::Backend::Local { " (microphone audio sent to provider)." } else { "." }, resources.settings.voice_language.as_deref().unwrap_or("en"))));
                }
                None => app.cells.push(Cell::Error(
                    "usage: /voice [hold|tap|off|local|deepgram|elevenlabs]".into(),
                )),
            }
        }
        "config" => {
            if let Some(lang) = rest.strip_prefix("voice-language ") {
                if lang == "auto"
                    || (2..=3).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_lowercase())
                {
                    resources.settings.voice_language = Some(lang.into());
                    save_interactive_settings(app, session, resources);
                    app.cells
                        .push(Cell::Notice(format!("dictation language: {lang}")));
                } else {
                    app.cells.push(Cell::Error(
                        "use a lowercase two- or three-letter language code (or auto)".into(),
                    ));
                }
            } else {
                app.cells.push(Cell::Notice(
                    "usage: /config voice-language <code> (for example en, es, or auto)".into(),
                ));
            }
        }
        "mcp" => open_mcp_picker(app, session, args, command_tx),
        "webmcp" => start_webmcp(app, session, &rest, command_tx),
        "provider" => run_provider_command(app, &rest),
        "providers" => run_provider_command(app, "list"),
        "btw" => {
            if rest.is_empty() {
                app.cells
                    .push(Cell::Notice("usage: /btw <question>".into()));
            } else {
                start_btw(app, session, rest, command_tx);
            }
        }
        "recap" => match rest.as_str() {
            "" | "now" => start_recap(app, session, false, command_tx),
            "on" => {
                resources.settings.auto_recap = Some(true);
                app.idle_recap_armed = true;
                app.last_user_activity = Instant::now();
                save_interactive_settings(app, session, resources);
                app.cells.push(Cell::Notice("automatic recap is on".into()));
            }
            "off" => {
                resources.settings.auto_recap = Some(false);
                app.idle_recap_armed = false;
                if app.recap_loading && app.recap_automatic {
                    if let Some(cancel) = app.recap_cancel.take() {
                        cancel.cancel();
                    }
                    app.recap_loading = false;
                    app.recap_automatic = false;
                    app.recap_request_id = app.recap_request_id.wrapping_add(1);
                }
                save_interactive_settings(app, session, resources);
                app.cells
                    .push(Cell::Notice("automatic recap is off".into()));
            }
            _ => app
                .cells
                .push(Cell::Notice("usage: /recap [now|on|off]".into())),
        },
        "workflow" => {
            if !session.workflows_enabled() {
                app.cells
                    .push(Cell::Notice(workflows_unavailable_notice(session)));
            } else if rest.is_empty() {
                app.cells
                    .push(Cell::Notice("usage: /workflow <prompt>".into()));
            } else {
                app.cells.push(Cell::Notice(
                    "dynamic workflow is active for this turn".into(),
                ));
                submit_in_mode(
                    app,
                    session,
                    rest,
                    PromptMode::Workflow,
                    running_task,
                    command_tx,
                );
            }
        }
        "workflows" => open_workflow_runs_picker(app, session),
        "loop" => start_or_open_job(app, session, super_coding::iterative::JobKind::Loop, &rest),
        "autoresearch" => start_or_open_job(
            app,
            session,
            super_coding::iterative::JobKind::Autoresearch,
            &rest,
        ),
        "jobs" => open_job_view(app, session),
        "tasks" => app.task_view = Some(TaskView::default()),
        "tree" => open_tree_picker(app, session),
        "fork" => open_fork_picker(app, session),
        "clone" => {
            if session.manager.lock().unwrap().leaf_id().is_none() {
                app.cells.push(Cell::Notice("nothing to clone yet".into()));
                return Flow::Continue;
            }
            let fork = {
                let manager = session.manager.lock().unwrap();
                manager.fork_active_branch(manager.leaf_id(), true)
            };
            match fork {
                Ok(manager) => {
                    session.replace_manager(manager);
                    sync_session_title(app, session);
                    app.cells = session_cells(session);
                    app.cell_render_cache.clear();
                    app.cells
                        .push(Cell::Notice("cloned to a new session".into()));
                    refresh_git_branch(app, session);
                }
                Err(error) => app
                    .cells
                    .push(Cell::Error(format!("clone failed: {error:#}"))),
            }
        }
        "trust" => open_trust_picker(app, session),
        "remote" | "rc" if rest.is_empty() => {
            remote_handover::start(app, session, args, resources, command_tx)
        }
        "remote" if rest == "cancel" => remote_handover::cancel(app),
        "sessions" => sessions_ui::open(app, session, command_tx),
        "remote" => run_remote_command(app, session, &rest, args, resources, command_tx),
        "accounts" => run_accounts_command(app, &rest),
        "login" => {
            app.pending_account_add = None;
            if rest.is_empty() {
                open_login_picker(app);
            } else {
                let provider = super_ai::registry::BUILTIN_PROVIDER_IDS
                    .iter()
                    .copied()
                    .chain(std::iter::once("llama.cpp"))
                    .find(|provider| provider.eq_ignore_ascii_case(&rest));
                if let Some(provider) = provider {
                    open_login_methods_picker(app, provider);
                } else {
                    open_login_picker_with_filter(app, Some(&rest));
                }
            }
        }
        "logout" => {
            if rest.is_empty() {
                open_logout_picker(app);
            } else if rest == crate::platform::PROVIDER {
                start_platform_sign_out(app, command_tx);
            } else {
                if rest == "cursor" {
                    app.model_catalog = None;
                }
                match super_ai::auth::remove_api_key(&rest) {
                    Ok(true) => app.cells.push(Cell::Notice(format!(
                        "removed stored credentials for {rest}"
                    ))),
                    Ok(false) => app
                        .cells
                        .push(Cell::Notice(format!("no stored credentials for {rest}"))),
                    Err(error) => app
                        .cells
                        .push(Cell::Error(format!("logout failed: {error:#}"))),
                }
            }
        }
        "name" => {
            if rest.is_empty() {
                let current = session.manager.lock().unwrap().session_name();
                app.cells.push(Cell::Notice(current.map_or_else(
                    || "usage: /name <session name>".into(),
                    |name| format!("session name: {name}"),
                )));
            } else {
                let named = session.manager.lock().unwrap().append_session_info(&rest);
                match named {
                    Ok(_) => commands::show(app, session, commands::Shown::SessionName(rest)),
                    Err(error) => app
                        .cells
                        .push(Cell::Error(format!("could not name session: {error:#}"))),
                }
            }
        }
        "session" => {
            let manager = session.manager.lock().unwrap();
            let totals = session.totals();
            let file = manager
                .session_file()
                .map(|f| f.display().to_string())
                .unwrap_or_else(|| "(in-memory)".into());
            let mut user = 0;
            let mut assistant = 0;
            let mut tools = 0;
            let mut shell = 0;
            let mut compactions = 0;
            for entry in manager.entries() {
                match entry {
                    super_coding::SessionEntry::Message { message, .. } => match message {
                        AgentMessage::User(_) => user += 1,
                        AgentMessage::Assistant(_) => assistant += 1,
                        AgentMessage::ToolResult(_) => tools += 1,
                        AgentMessage::BashExecution(_) => shell += 1,
                        _ => {}
                    },
                    super_coding::SessionEntry::Compaction { .. } => compactions += 1,
                    _ => {}
                }
            }
            let model = session.model();
            let info = format!(
                "Session {}\n  name: {}\n  cwd: {}\n  file: {}\n  entries: {} (user {user}, assistant {assistant}, tools {tools}, shell {shell}, compactions {compactions})\n  model: {}/{} · thinking {}\n  tokens: input {} · output {} · cache read {} · cache write {} · total {}\n  cost: ${:.4}",
                manager.session_id(),
                manager.session_name().unwrap_or_else(|| "(unnamed)".into()),
                manager.cwd().display(),
                file,
                manager.entries().len(),
                model.provider,
                model.id,
                session.thinking_level().as_str(),
                totals.input,
                totals.output,
                totals.cache_read,
                totals.cache_write,
                totals.total_tokens,
                totals.cost.total,
            );
            drop(manager);
            app.cells.push(Cell::Notice(info));
        }
        "compact" => {
            let session = session.clone();
            let instructions = if rest.is_empty() { None } else { Some(rest) };
            app.working = true;
            *running_task = Some(tokio::spawn(async move {
                session.compact(instructions, false).await;
            }));
        }
        "copy" => {
            copy_last_response(app);
        }
        "changelog" => app.cells.push(Cell::Notice(
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../CHANGELOG.md")).into(),
        )),
        "new" => {
            let manager = session.manager.lock().unwrap().create_sibling();
            match manager {
                Ok(new_manager) => {
                    session.replace_manager(new_manager);
                    commands::show(app, session, commands::Shown::NewSession);
                }
                Err(e) => app
                    .cells
                    .push(Cell::Error(format!("could not create session: {e:#}"))),
            }
        }
        "resume" => open_session_picker(app, session, false),
        "import" => {
            if let Some(path) = parse_path_argument(&rest) {
                let path = expand_user_path(&path);
                let items = vec![
                    SelectItem {
                        label: "Import into a new Super session".into(),
                        detail: Some(path.display().to_string()),
                        value: 0,
                    },
                    SelectItem {
                        label: "Cancel".into(),
                        detail: None,
                        value: 1,
                    },
                ];
                app.picker = Some(Picker {
                    kind: PickerKind::ImportConfirm(path),
                    list: SelectList::new("Confirm session import", items, app.theme.clone()),
                });
            } else {
                app.cells
                    .push(Cell::Notice("usage: /import <file.jsonl>".into()));
            }
        }
        "export" => {
            let manager = session.manager.lock().unwrap();
            let target = parse_path_argument(&rest)
                .unwrap_or_else(|| format!("session-{}.html", manager.session_id()));
            let exported = crate::export::export_session(&manager, std::path::Path::new(&target));
            drop(manager);
            match exported {
                Ok(()) => commands::show(app, session, commands::Shown::Exported(target)),
                Err(e) => app.cells.push(Cell::Error(format!("export failed: {e:#}"))),
            }
        }
        "share" => start_share_session(app, session, command_tx),
        "update" if rest.is_empty() => start_update(app, command_tx),
        "update" => app.cells.push(Cell::Notice("usage: /update".into())),
        "reload" => reload_interactive(app, session, args, resources),
        "llama" => start_llama_list(app, command_tx),
        other => {
            // Saved workflows as commands. These run their stored script
            // directly: the orchestration is already written, so there is
            // nothing for the model to decide.
            if let Some(workflow) = resources
                .saved_workflows
                .iter()
                .find(|workflow| workflow.name == other)
            {
                start_saved_workflow(app, session, workflow.path.clone(), &rest, command_tx);
                return Flow::Continue;
            }
            // Prompt templates and skills as commands.
            if let Some(template) = resources
                .prompt_templates
                .iter()
                .find(|template| template.name == other)
            {
                let args: Vec<&str> = rest.split_whitespace().collect();
                let expanded = super_coding::prompts::expand(&template.body, &args);
                if app.working {
                    session.queue_steering(AgentMessage::user(expanded));
                } else {
                    submit(app, session, expanded, running_task, command_tx);
                }
                return Flow::Continue;
            }
            if let Some(skill_name) = other.strip_prefix("skill:")
                && resources
                    .skills
                    .iter()
                    .any(|skill| skill.name == skill_name)
            {
                let display_text = format!(
                    "/skill:{skill_name}{}",
                    if rest.is_empty() {
                        String::new()
                    } else {
                        format!(" {rest}")
                    }
                );
                let submission = EditorSubmission {
                    display_text: display_text.clone(),
                    text: display_text.clone(),
                };
                match prepare_skill_input(&submission, resources) {
                    Ok(Some(model_text)) if app.working => queue_user_message(
                        session,
                        display_text,
                        model_text,
                        false,
                        PromptMode::Ordinary,
                    ),
                    Ok(Some(model_text)) => submit_with_display(
                        app,
                        session,
                        display_text,
                        model_text,
                        running_task,
                        command_tx,
                    ),
                    Ok(None) => app.cells.push(Cell::Error(format!(
                        "could not invoke skill `{skill_name}`"
                    ))),
                    Err(error) => app
                        .cells
                        .push(Cell::Error(format!("could not invoke skill: {error:#}"))),
                }
                return Flow::Continue;
            }
            app.cells.push(Cell::Notice(format!(
                "unknown command: /{other} (type / to list commands)"
            )));
        }
    }
    Flow::Continue
}

fn start_btw(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    question: String,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    if let Some(panel) = app.btw_panel.take()
        && let Some(cancel) = panel.cancel
    {
        cancel.cancel();
    }
    app.btw_request_id = app.btw_request_id.wrapping_add(1);
    let request_id = app.btw_request_id;
    let cancel = CancellationToken::new();
    app.btw_panel = Some(BtwPanel {
        request_id,
        question: question.clone(),
        answer: None,
        error: None,
        cancel: Some(cancel.clone()),
    });
    let session = session.clone();
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = session
            .answer_btw(&question, cancel)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(CommandEvent::BtwFinished { request_id, result });
    });
}

fn start_recap(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    automatic: bool,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    if let Some(cancel) = app.recap_cancel.take() {
        cancel.cancel();
    }
    app.recap_request_id = app.recap_request_id.wrapping_add(1);
    let request_id = app.recap_request_id;
    let cancel = CancellationToken::new();
    let previous = app.recap.clone();
    app.recap_loading = true;
    app.recap_automatic = automatic;
    app.recap_cancel = Some(cancel.clone());
    if automatic {
        app.idle_recap_armed = false;
    }
    let session = session.clone();
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = session
            .generate_recap(previous.as_deref(), cancel)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(CommandEvent::RecapFinished {
            request_id,
            automatic,
            result,
        });
    });
}

fn normalize_recap(text: &str) -> String {
    let mut recap = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lowercase = recap.to_ascii_lowercase();
    for prefix in ["※ recap:", "recap:"] {
        if lowercase.starts_with(prefix) {
            recap = recap[prefix.len()..].trim_start().to_string();
            break;
        }
    }
    if recap.chars().count() > 120 {
        recap = recap.chars().take(119).collect::<String>();
        recap.push('…');
    }
    recap
}

fn expand_user_path(value: &str) -> PathBuf {
    if let Ok(rest) = std::path::Path::new(value).strip_prefix("~")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(value)
}

fn parse_path_argument(value: &str) -> Option<String> {
    let value = value.trim_start();
    let first = value.chars().next()?;
    if matches!(first, '\'' | '"') {
        let rest = &value[first.len_utf8()..];
        let end = rest.find(first)?;
        return Some(rest[..end].to_string());
    }
    value.split_whitespace().next().map(str::to_string)
}

fn import_session(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    source: &std::path::Path,
) {
    let (fallback_cwd, session_dir) = {
        let manager = session.manager.lock().unwrap();
        (
            manager.cwd().to_path_buf(),
            manager.session_dir().to_path_buf(),
        )
    };
    let imported_cwd = super_coding::SessionManager::open(source)
        .ok()
        .map(|manager| PathBuf::from(&manager.header().cwd))
        .filter(|path| path.is_dir());
    let cwd = imported_cwd.unwrap_or_else(|| {
        app.cells.push(Cell::Notice(
            "the imported working directory is unavailable. Using the current project".into(),
        ));
        fallback_cwd
    });
    match super_coding::SessionManager::fork_from(source, &cwd, Some(session_dir)) {
        Ok(manager) => {
            session.replace_manager(manager);
            sync_session_title(app, session);
            app.cells = session_cells(session);
            app.cell_render_cache.clear();
            app.cells.push(Cell::Notice(format!(
                "imported {} into a new Super session",
                shorten_path(&source.display().to_string())
            )));
            update_thinking_border(app, session.thinking_level());
        }
        Err(error) => app
            .cells
            .push(Cell::Error(format!("could not import session: {error:#}"))),
    }
}

fn start_share_session(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    command_tx: &mpsc::UnboundedSender<CommandEvent>,
) {
    let (id, jsonl, target) = {
        let manager = session.manager.lock().unwrap();
        let id = manager.session_id().to_string();
        let jsonl = match manager.to_jsonl() {
            Ok(jsonl) => jsonl,
            Err(error) => {
                app.cells.push(Cell::Error(format!(
                    "could not prepare session share: {error:#}"
                )));
                return;
            }
        };
        let target = std::env::temp_dir().join(format!(
            "super-session-{}-{}.html",
            std::process::id(),
            chrono::Utc::now().timestamp_millis()
        ));
        if let Err(error) = crate::export::export_html(&manager, &target) {
            app.cells.push(Cell::Error(format!(
                "could not prepare session share: {error:#}"
            )));
            return;
        }
        (id, jsonl, target)
    };
    let cancel = CancellationToken::new();
    app.command_cancel = Some(cancel.clone());
    app.command_status = Some("sharing session".into());
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = share_session_async(&id, &jsonl, &target, &cancel)
            .await
            .map_err(|error| format!("session share failed: {error:#}"));
        let _ = std::fs::remove_file(&target);
        let _ = tx.send(CommandEvent::ShareFinished(result));
    });
}

fn start_update(app: &mut App, command_tx: &mpsc::UnboundedSender<CommandEvent>) {
    app.command_status = Some("updating SUPER".into());
    let tx = command_tx.clone();
    tokio::spawn(async move {
        let result = crate::update::run()
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(CommandEvent::UpdateFinished(result));
    });
}

async fn share_session_async(
    id: &str,
    jsonl: &str,
    html_path: &std::path::Path,
    cancel: &CancellationToken,
) -> Result<String> {
    if let Some(token) =
        super_ai::auth::resolve_api_key_async("radius", &Default::default()).await?
    {
        let gateway =
            std::env::var("RADIUS_GATEWAY").unwrap_or_else(|_| "https://radius.pi.dev".into());
        let mut url =
            reqwest::Url::parse(&format!("{}/v1/artifacts", gateway.trim_end_matches('/')))?;
        url.query_pairs_mut()
            .append_pair("visibility", "organization")
            .append_pair("title", "Super session");
        let response = tokio::select! {
            response = super_ai::stream::http_client()
                .post(url)
                .bearer_auth(token)
                .header("content-type", "application/x-ndjson")
                .body(jsonl.to_string())
                .send() => response?,
            _ = cancel.cancelled() => anyhow::bail!("share cancelled"),
        };
        let status = response.status();
        let body = response
            .json::<serde_json::Value>()
            .await
            .unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!(
                "Radius artifact upload returned HTTP {status}: {}",
                body["error"].as_str().unwrap_or("unknown error")
            );
        }
        return body
            .pointer("/artifact/canonical_url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("Radius artifact response has no canonical URL"));
    }

    let output = tokio::select! {
        output = tokio::process::Command::new("gh")
            .args([
                "gist",
                "create",
                "--filename",
                "super-session.html",
                "--desc",
                &format!("Super session {id}"),
            ])
            .arg(html_path)
            .output() => output.context("run GitHub CLI")?,
        _ = cancel.cancelled() => anyhow::bail!("share cancelled"),
    };
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        anyhow::bail!(if error.is_empty() {
            "GitHub gist sharing failed".into()
        } else {
            format!("GitHub gist sharing failed: {error}")
        });
    }
    let url = String::from_utf8(output.stdout)?.trim().to_string();
    if url.is_empty() {
        anyhow::bail!("GitHub CLI returned no gist URL");
    }
    Ok(url)
}

/// Saved workflows for this project and this user.
fn discover_saved_workflows(
    session: &Arc<super_coding::AgentSession>,
) -> Vec<super_coding::workflows::SavedWorkflow> {
    let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
    // A project workflow feeds child agents instructions, so it loads under the
    // same trust rule as project skills and prompts.
    let trusted = super_coding::trust::resolve_non_interactive(
        &cwd,
        None,
        session.settings().default_project_trust,
    );
    super_coding::workflows::discover(&cwd, trusted)
}

/// Build the system prompt again after the user changed the mode in
/// `/settings`, so that the next request starts from the prompt of that mode.
/// The tools follow the mode by themselves.
fn rebuild_system_prompt(
    session: &Arc<super_coding::AgentSession>,
    args: &Args,
    resources: &InteractiveResources,
) {
    let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
    let context = if args.no_context_files {
        Vec::new()
    } else {
        super_coding::context_files::discover(&cwd)
    };
    let prompt = crate::setup::system_prompt(
        args,
        &cwd,
        &session.settings(),
        &session.available_tool_names(),
        &context,
        &resources.skills,
    );
    session.set_system_prompt(prompt);
}

fn reload_interactive(
    app: &mut App,
    session: &Arc<super_coding::AgentSession>,
    args: &Args,
    resources: &mut InteractiveResources,
) {
    let cwd = session.manager.lock().unwrap().cwd().to_path_buf();
    let reloaded = match reload_runtime(args, &cwd) {
        Ok(reloaded) => reloaded,
        Err(error) => {
            app.cells
                .push(Cell::Error(format!("reload failed: {error:#}")));
            return;
        }
    };

    let patterns = {
        let command_line = Args::split_csv(&args.models);
        if command_line.is_empty() {
            reloaded.settings.enabled_models.clone().unwrap_or_default()
        } else {
            command_line
        }
    };
    resources.enabled_models = if patterns.is_empty() {
        Vec::new()
    } else {
        session.registry().match_patterns(&patterns)
    };
    resources.skills = reloaded.skills;
    resources.prompt_templates = reloaded.prompt_templates;
    resources.context_file_paths = reloaded.context_file_paths;
    session.remove_session_tool("webmcp");
    app.webmcp_manager = webmcp_manager(&reloaded.settings.webmcp);
    resources.settings = reloaded.settings.clone();
    session.reload_runtime(reloaded.settings, reloaded.system_prompt, reloaded.tools);
    session.set_agent_resources(reloaded.agent_resources);
    session.set_tool_selection(reloaded.tool_selection);
    resources.saved_workflows = discover_saved_workflows(session);
    resources.themes = reloaded.themes;

    app.apply_theme(reloaded.theme);
    app.hide_thinking = resources.settings.hide_thinking_block;
    app.mermaid_mode = mermaid_mode(resources.settings.markdown.mermaid);
    app.md.code_indent = resources
        .settings
        .markdown
        .code_block_indent
        .clone()
        .unwrap_or_else(|| "  ".into());
    app.idle_recap_armed = resources.settings.auto_recap_enabled();
    app.last_user_activity = Instant::now();
    app.keybindings = Keybindings::default();
    app.keybindings.load_overrides();
    update_thinking_border(app, session.thinking_level());
    refresh_git_branch(app, session);
    app.cells.push(Cell::Notice(format!(
        "reloaded {} skills, {} prompts, {} workflows, and {} context files",
        resources.skills.len(),
        resources.prompt_templates.len(),
        resources.saved_workflows.len(),
        resources.context_file_paths.len()
    )));
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use std::path::PathBuf;

    pub(super) fn test_app() -> App {
        let theme = Theme::dark();
        App {
            md: MarkdownRenderer::new(theme.clone()),
            editor: Editor::new(theme.clone()),
            voice_mode: VoiceMode::Off,
            voice_preview: None,
            recording: None,
            voice_busy: false,
            voice_generation: 0,
            theme,
            cells: Vec::new(),
            cell_render_cache: Vec::new(),
            keybindings: Keybindings::default(),
            startup_lines: Vec::new(),
            queue_note: None,
            working: false,
            compacting: false,
            spinner_frame: 0,
            session_title: None,
            terminal_title_dirty: false,
            title_generation_pending: false,
            picker: None,
            model_catalog: None,
            platform_models: None,
            command_menu: None,
            file_menu: None,
            file_search_request: None,
            file_search_pending: false,
            secret_prompt: None,
            command_status: None,
            command_cancel: None,
            ctrl_c_armed: false,
            escape_armed: false,
            hide_thinking: false,
            expand_tools: false,
            mermaid_mode: MermaidMode::Streaming,
            git_branch: None,
            btw_panel: None,
            btw_request_id: 0,
            recap: None,
            recap_loading: false,
            recap_automatic: false,
            recap_cancel: None,
            recap_request_id: 0,
            last_user_activity: Instant::now(),
            idle_recap_armed: true,
            mcp_manager: None,
            mcp_servers: Vec::new(),
            mcp_config_paths: None,
            webmcp_manager: webmcp_manager(&Default::default()),
            workflow_view: None,
            job_view: None,
            task_view: None,
            workflow_version: 0,
            workflow_outcomes: Vec::new(),
            pending_account_add: None,
            sdk: None,
            remote: None,
            remote_signed_in: false,
            open_approval: None,
            worktree_settled: false,
            quit_requested: false,
            exit_note: None,
            remote_record_key: None,
            remote_allowed: false,
            command_tx: None,
            handover: Default::default(),
            sessions: Default::default(),
            #[cfg(unix)]
            attached: None,
        }
    }

    fn key(key: Key) -> KeyEvent {
        KeyEvent {
            key,
            ..KeyEvent::default()
        }
    }

    fn open_menu(app: &mut App, text: &str) {
        app.editor.set_text(text);
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        sync_command_menu(app, &session, &[], &[], &[]);
    }

    pub(super) fn test_session(
        manager: super_coding::SessionManager,
    ) -> Arc<super_coding::AgentSession> {
        let registry = super_ai::Registry::from_builtin();
        test_session_with_registry(manager, registry)
    }

    fn test_session_with_registry(
        manager: super_coding::SessionManager,
        registry: super_ai::Registry,
    ) -> Arc<super_coding::AgentSession> {
        let model = registry.all().first().expect("built-in model").clone();
        super_coding::AgentSession::new(
            manager,
            Vec::new(),
            registry,
            super_coding::Settings::default(),
            "test prompt".into(),
            model,
            ThinkingLevel::Off,
            None,
            Arc::new(|_| {}),
        )
    }

    /// `super -r` opens the session browser at the start, as `/resume`
    /// does; without it nothing opens.
    #[test]
    fn the_resume_option_opens_the_session_browser_at_the_start() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        for text in ["FIRST-SESSION", "SECOND-SESSION"] {
            let mut stored =
                super_coding::SessionManager::create(directory.path(), Some(sessions.clone()))
                    .unwrap();
            stored.append_message(AgentMessage::user(text)).unwrap();
        }
        let session = test_session(
            super_coding::SessionManager::create(directory.path(), Some(sessions)).unwrap(),
        );
        let mut app = test_app();
        open_at_start(&mut app, &session, &Args::parse_from(["super"]));
        assert!(app.picker.is_none());
        open_at_start(&mut app, &session, &Args::parse_from(["super", "-r"]));
        match app.picker.as_ref().map(|picker| &picker.kind) {
            Some(PickerKind::Session(listings, false)) => assert!(listings.len() >= 2),
            _ => panic!("no session browser"),
        }
    }

    pub(super) fn test_resources() -> InteractiveResources {
        InteractiveResources {
            settings: super_coding::Settings::default(),
            skills: Vec::new(),
            prompt_templates: Vec::new(),
            context_file_paths: Vec::new(),
            enabled_models: Vec::new(),
            saved_workflows: Vec::new(),
            themes: vec![Theme::dark(), Theme::light()],
        }
    }

    async fn populate_file_menu(
        app: &mut App,
        session: &Arc<super_coding::AgentSession>,
    ) -> FileSearchService {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(tx);
        sync_file_menu(app, session, &mut file_search);
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        apply_file_search_result(app, result);
        file_search
    }

    fn run_command_for_test(
        app: &mut App,
        session: &Arc<super_coding::AgentSession>,
        resources: &mut InteractiveResources,
        command: &str,
    ) -> Flow {
        let args = Args::parse_from(["super"]);
        let mut task = None;
        let (tx, _rx) = mpsc::unbounded_channel();
        run_slash_command(app, session, command, &args, resources, &mut task, &tx)
    }

    fn session_with_cache_usage() -> Arc<super_coding::AgentSession> {
        let mut manager = super_coding::SessionManager::in_memory(Path::new("/synthetic"));
        let mut answer = super_ai::AssistantMessage::empty("openai-responses", "openai", "gpt-5");
        answer.usage = super_ai::Usage {
            input: 25,
            cache_read: 75,
            cache_read_available: true,
            ..Default::default()
        };
        manager
            .append_message(AgentMessage::Assistant(answer))
            .unwrap();
        test_session(manager)
    }

    #[test]
    fn a_task_notice_shows_as_a_notice_live_and_after_a_resume() {
        use crate::terminal_hosts::State;
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut search = FileSearchService::new(tx);
        let tasks = session.background_tasks();
        let handle = tasks
            .register(super_coding::TaskSpec::new(
                super_coding::TaskKind::Shell,
                "npm test",
            ))
            .unwrap();
        // The session is idle while only its tasks run, as in the daemon,
        // but it does not move to the daemon from under them.
        assert_eq!(terminal_host_state(&app, &session), State::Idle);
        assert!(remote_handover::busy(&app, &session));
        let id = handle.id().to_string();
        drop(handle);
        assert!(!remote_handover::busy(&app, &session));
        // A pending wake-up comes along to the daemon, which finds it in the
        // session's file; the terminal lets go of it first.
        let wakeups = session.wakeups();
        wakeups
            .schedule(super_coding::wakeup::WakeupRequest {
                delay_seconds: 600.0,
                prompt: Some("look again".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(session.has_background_work());
        assert!(!remote_handover::busy(&app, &session));
        let parked = wakeups.park().expect("the pending wake-up");
        assert_eq!(wakeups.pending(), None);
        assert!(!session.has_background_work());
        wakeups.unpark(parked.clone());
        assert_eq!(wakeups.pending(), Some(parked));
        wakeups.stop();

        let mut task = tasks.find(&id).unwrap();
        task.status = super_coding::TaskStatus::Completed;
        let notice = super_coding::task_notification(
            &task,
            &super_coding::TaskOutcome::completed("npm test ended"),
        );
        handle_session_event(
            &mut app,
            SessionEvent::Agent(Box::new(AgentEvent::MessageEnd {
                message: notice.clone(),
            })),
            &mut search,
            &session,
        );
        let line = format!("task {id} completed · npm test");
        assert!(matches!(app.cells.last(), Some(Cell::Notice(shown)) if *shown == line));
        // Not as something the user typed.
        assert!(!app.cells.iter().any(|cell| matches!(cell, Cell::User(_))));

        session
            .manager
            .lock()
            .unwrap()
            .append_message(notice)
            .unwrap();
        assert!(matches!(
            session_cells(&session).as_slice(),
            [Cell::Notice(shown)] if *shown == line
        ));
    }

    /// A waited agent's line shows its report, and `ListAgents` a line per
    /// agent, not the text made for the model.
    /// While `/remote` waits for background tasks and no turn runs, its line
    /// says it waits for them, not for a turn.
    #[test]
    fn the_remote_line_says_what_the_move_waits_for() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        assert!(remote_handover::ready_line(&app, &session).contains("once its work here is done"));
        // A request that writes the session is no turn.
        app.title_generation_pending = true;
        assert!(remote_handover::ready_line(&app, &session).contains("once its work here is done"));
        app.title_generation_pending = false;
        app.working = true;
        assert!(remote_handover::ready_line(&app, &session).contains("once the turn is over"));
        app.working = false;
        let _task = session
            .background_tasks()
            .register(super_coding::TaskSpec::new(
                super_coding::TaskKind::Shell,
                "sleep 20",
            ))
            .unwrap();
        assert_eq!(
            remote_handover::ready_line(&app, &session),
            "♦ the SUPER daemon is ready; this session moves there once its background tasks have ended · /remote cancel keeps it here"
        );
    }

    #[test]
    fn a_loaded_skill_reads_as_its_text() {
        let loaded = super_coding::skills::skill_text(
            "Skill.loaded",
            "workflow-authoring",
            None,
            "# Writing a dynamic workflow\nStep one.",
            None,
        );
        assert_eq!(
            shown_output("Skill", &[super_ai::ContentBlock::text(loaded)]),
            "# Writing a dynamic workflow\nStep one."
        );
        // A skill that ran in an agent shows the agent's report, without
        // the block of its id and usage.
        assert_eq!(
            shown_output("Skill", &[super_ai::ContentBlock::text("REPORT")]),
            "REPORT"
        );
        let forked = [
            super_ai::ContentBlock::text("FORKY-REPORT line one\nline two"),
            super_ai::ContentBlock::text(
                "<agent-result>\n<agent-id>af2pfq19y</agent-id>\n<usage><subagent_tokens>0</subagent_tokens></usage>\n</agent-result>",
            ),
        ];
        assert_eq!(
            shown_output("Skill", &forked),
            "FORKY-REPORT line one\nline two"
        );
    }

    #[test]
    fn agent_results_read_as_a_report_and_a_list() {
        let report = [
            super_ai::ContentBlock::text("CHILD-REPORT"),
            super_ai::ContentBlock::text(
                "<agent-result>\n<agent-id>az8ppyms5</agent-id>\n<usage></usage>\n</agent-result>",
            ),
        ];
        assert_eq!(shown_output("Agent", &report), "CHILD-REPORT");
        // The listing is printed to be read, and shown as the model gets it.
        let listing = "Subagents (2):\n  helper [3fa9c1]  ·  a1b2c3d4e  ·  general-purpose  ·  running\n  a5f6g7h8i [0c9d2e]  ·  checker  ·  completed";
        let content = [super_ai::ContentBlock::text(listing)];
        assert_eq!(shown_output("ListAgents", &content), listing);
        // Every other tool shows what the model gets.
        let plain = [
            super_ai::ContentBlock::text("one"),
            super_ai::ContentBlock::text("two"),
        ];
        assert_eq!(shown_output("Bash", &plain), "one\ntwo");
    }

    /// A terminal that attached during a call shows it from the history
    /// as running; the start the view makes up for it, without arguments,
    /// adds no second line, and its end goes under the line it has.
    #[test]
    fn a_call_shown_from_the_history_gets_no_second_line() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        app.cells.push(Cell::ToolCall {
            id: "call_r".into(),
            title: "Read r.txt".into(),
            output: String::new(),
            is_error: false,
            done: false,
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut search = FileSearchService::new(tx);
        for event in [
            AgentEvent::ToolExecutionStart {
                tool_call_id: "call_r".into(),
                tool_name: "Read".into(),
                args: serde_json::Value::Null,
            },
            AgentEvent::ToolExecutionEnd {
                tool_call_id: "call_r".into(),
                tool_name: "Read".into(),
                result: super_agent::ToolResult::text("1\tREAD-ME"),
                is_error: false,
            },
        ] {
            handle_session_event(
                &mut app,
                SessionEvent::Agent(Box::new(event)),
                &mut search,
                &session,
            );
        }
        let calls: Vec<(&str, &str, bool)> = app
            .cells
            .iter()
            .filter_map(|cell| match cell {
                Cell::ToolCall {
                    title,
                    output,
                    done,
                    ..
                } => Some((title.as_str(), output.as_str(), *done)),
                _ => None,
            })
            .collect();
        assert_eq!(calls, [("Read r.txt", "1\tREAD-ME", true)]);
    }

    #[test]
    fn each_tool_result_goes_to_the_call_it_belongs_to() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut search = FileSearchService::new(tx);
        let mut send = |event: AgentEvent| {
            handle_session_event(
                &mut app,
                SessionEvent::Agent(Box::new(event)),
                &mut search,
                &session,
            );
        };
        for (id, command) in [("call_a", "echo one"), ("call_b", "sleep 1; echo two")] {
            send(AgentEvent::ToolExecutionStart {
                tool_call_id: id.into(),
                tool_name: "Bash".into(),
                args: serde_json::json!({"command": command}),
            });
        }
        // The second call's output and the first call's result come first.
        send(AgentEvent::ToolExecutionUpdate {
            tool_call_id: "call_b".into(),
            tool_name: "Bash".into(),
            args: serde_json::json!({}),
            partial: super_agent::ToolResult::text("tw"),
        });
        send(AgentEvent::ToolExecutionEnd {
            tool_call_id: "call_a".into(),
            tool_name: "Bash".into(),
            result: super_agent::ToolResult::text("one"),
            is_error: false,
        });
        let shown = |app: &App| -> Vec<(String, String, bool)> {
            app.cells
                .iter()
                .filter_map(|cell| match cell {
                    Cell::ToolCall {
                        title,
                        output,
                        done,
                        ..
                    } => Some((title.clone(), output.clone(), *done)),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            shown(&app),
            [
                ("Bash echo one".to_string(), "one".to_string(), true),
                (
                    "Bash sleep 1; echo two".to_string(),
                    "tw".to_string(),
                    false
                ),
            ]
        );
        let mut send = |event: AgentEvent| {
            handle_session_event(
                &mut app,
                SessionEvent::Agent(Box::new(event)),
                &mut search,
                &session,
            );
        };
        send(AgentEvent::ToolExecutionEnd {
            tool_call_id: "call_b".into(),
            tool_name: "Bash".into(),
            result: super_agent::ToolResult::text("two"),
            is_error: false,
        });
        assert_eq!(
            shown(&app)[1],
            (
                "Bash sleep 1; echo two".to_string(),
                "two".to_string(),
                true
            )
        );
    }

    #[test]
    fn terminal_hosts_follow_compaction_queue_and_required_decisions() {
        use crate::terminal_hosts::State;
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut search = FileSearchService::new(tx);
        assert_eq!(terminal_host_state(&app, &session), State::Idle);
        handle_session_event(
            &mut app,
            SessionEvent::CompactionStart { auto: true },
            &mut search,
            &session,
        );
        handle_session_event(
            &mut app,
            SessionEvent::Agent(Box::new(AgentEvent::AgentEnd {
                messages: Vec::new(),
            })),
            &mut search,
            &session,
        );
        assert_eq!(terminal_host_state(&app, &session), State::Working);
        handle_session_event(
            &mut app,
            SessionEvent::CompactionEnd {
                summary: String::new(),
                tokens_before: 100,
                error: None,
            },
            &mut search,
            &session,
        );
        assert_eq!(terminal_host_state(&app, &session), State::Idle);
        handle_session_event(
            &mut app,
            SessionEvent::QueueUpdate {
                steering: Vec::new(),
                follow_up: vec!["next task".into()],
            },
            &mut search,
            &session,
        );
        assert_eq!(terminal_host_state(&app, &session), State::Working);
        let (reply, _answer) = tokio::sync::oneshot::channel();
        open_workflow_approval(
            &mut app,
            Box::new(super_coding::workflows::WorkflowPlan {
                name: "test".into(),
                description: "test".into(),
                phases: Vec::new(),
                estimated_agents: Some(1),
                source: "".into(),
            }),
            reply,
        );
        assert_eq!(
            terminal_host_state(&app, &session),
            State::Blocked("Workflow approval required")
        );
    }

    #[test]
    fn footer_shows_cache_rate_before_cost() {
        let app = test_app();
        let footer =
            super_tui::text::strip_ansi(&app.footer(160, &session_with_cache_usage()).join("\n"));
        let cache = footer.find("75.0% cache").unwrap();
        let cost = footer.find('$').unwrap();
        assert!(cache < cost);
    }

    #[test]
    fn cache_usage_slash_command_shows_current_session_history() {
        let mut app = test_app();
        let session = session_with_cache_usage();
        let mut resources = test_resources();
        run_command_for_test(&mut app, &session, &mut resources, "cache-usage");

        assert!(matches!(
            app.cells.last(),
            Some(Cell::Notice(report))
                if report.contains("Cache rate: session")
                    && report.contains("75.0%")
                    && report.contains("Provider history")
        ));
    }

    #[test]
    fn git_branch_is_read_from_a_nested_repository() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("src/deep");
        std::fs::create_dir_all(temp.path().join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            temp.path().join(".git/HEAD"),
            "ref: refs/heads/feature/footer\n",
        )
        .unwrap();

        assert_eq!(read_git_branch(&nested).as_deref(), Some("feature/footer"));
    }

    #[test]
    fn git_branch_supports_worktree_pointer_files_and_detached_head() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let git_dir = temp.path().join("main/.git/worktrees/topic");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
        assert_eq!(read_git_branch(&worktree).as_deref(), Some("topic"));

        std::fs::write(git_dir.join("HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(read_git_branch(&worktree), None);
    }

    #[test]
    fn thinking_border_tokens_and_shell_override_match_pi() {
        let mut app = test_app();
        let cases = [
            (ThinkingLevel::Off, "thinkingOff"),
            (ThinkingLevel::Minimal, "thinkingMinimal"),
            (ThinkingLevel::Low, "thinkingLow"),
            (ThinkingLevel::Medium, "thinkingMedium"),
            (ThinkingLevel::High, "thinkingHigh"),
            (ThinkingLevel::Xhigh, "thinkingXhigh"),
            (ThinkingLevel::Max, "thinkingMax"),
        ];
        for (level, token) in cases {
            update_thinking_border(&mut app, level);
            assert_eq!(app.editor.border_color_token, token);
        }
        app.editor.set_text("!git status");
        update_thinking_border(&mut app, ThinkingLevel::Max);
        assert_eq!(app.editor.border_color_token, "bashMode");
    }

    #[test]
    fn resize_waits_for_a_quiet_period_before_accepting_the_size() {
        let started = Instant::now();
        let mut resize = ResizeState::new((100, 30));

        resize.observe((120, 40), started);
        assert!(resize.pending());
        assert!(!resize.settle(started + RESIZE_SETTLE_DELAY - Duration::from_millis(1)));
        assert_eq!(resize.accepted, (100, 30));

        assert!(resize.settle(started + RESIZE_SETTLE_DELAY));
        assert_eq!(resize.accepted, (120, 40));
        assert!(!resize.pending());
    }

    #[test]
    fn resize_burst_moves_the_deadline_and_accepts_only_the_final_size() {
        let started = Instant::now();
        let mut resize = ResizeState::new((100, 30));

        resize.observe((110, 32), started);
        resize.observe((120, 34), started + Duration::from_millis(50));
        assert!(!resize.settle(started + RESIZE_SETTLE_DELAY));
        assert_eq!(resize.accepted, (100, 30));

        assert!(resize.settle(started + Duration::from_millis(50) + RESIZE_SETTLE_DELAY));
        assert_eq!(resize.accepted, (120, 34));
        assert!(!resize.settle(started + Duration::from_secs(1)));
    }

    #[test]
    fn resize_recheck_catches_a_late_terminal_size() {
        let started = Instant::now();
        let mut resize = ResizeState::new((100, 30));
        resize.observe((120, 40), started);
        let settled = started + RESIZE_SETTLE_DELAY;
        assert!(resize.settle(settled));

        resize.recheck((121, 40), settled + RESIZE_SETTLE_DELAY);

        assert!(resize.pending());
        assert_eq!(resize.accepted, (120, 40));
        assert!(resize.settle(settled + RESIZE_SETTLE_DELAY * 2));
        assert_eq!(resize.accepted, (121, 40));
    }

    #[test]
    fn ctrl_w_reaches_the_editor_and_deletes_the_previous_word() {
        let mut app = test_app();
        app.editor.set_text("one two");
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let args = Args::parse_from(["super"]);
        let mut resources = test_resources();
        let mut running_task = None;
        let (file_tx, _file_rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(file_tx);
        let (command_tx, _command_rx) = mpsc::unbounded_channel();

        let flow = handle_input(
            &mut app,
            &session,
            &InputEvent::Key(KeyEvent::ctrl('w')),
            &args,
            &mut resources,
            &mut running_task,
            &mut file_search,
            &command_tx,
        );

        assert!(matches!(flow, Flow::Continue));
        assert_eq!(app.editor.text(), "one ");
        assert!(app.workflow_view.is_none());
    }

    /// `/hotkeys` names the key copying is bound to, as it does for the key
    /// that stops the background tasks.
    #[test]
    fn the_key_help_names_the_bound_copy_key() {
        let mut keybindings = Keybindings::default();
        assert!(hotkeys_text(&keybindings).contains("Ctrl+X copy"));
        keybindings.bind(KeyEvent::ctrl('y'), Action::CopyLastResponse);
        let text = hotkeys_text(&keybindings);
        assert!(text.contains("Ctrl+Y copy"), "{text}");
        assert!(!text.contains("Ctrl+X copy"), "{text}");
        assert!(text.contains("Ctrl+B stop background tasks"), "{text}");
    }

    /// The warnings about tool names reach the transcript, where the
    /// full-screen terminal would draw over standard error.
    #[test]
    fn startup_warnings_are_lines_of_the_transcript() {
        let mut app = test_app();
        show_warnings(
            &mut app,
            vec!["unknown tool names ignored: read (use Read)".into()],
        );
        assert!(matches!(
            app.cells.last(),
            Some(Cell::Notice(text)) if text == "warning: unknown tool names ignored: read (use Read)"
        ));
    }

    /// A user's `!command` runs where the session's `Bash` runs: in the
    /// worktree the session entered.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_bang_command_runs_in_the_worktree_the_session_works_in() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let worktree = root.join(".super/worktrees/bangwt");
        std::fs::create_dir_all(&worktree).unwrap();
        let session = test_session(super_coding::SessionManager::in_memory(&root));
        session.enter_worktree(super_coding::EnteredWorktree {
            worktree: super_coding::worktree::Worktree {
                path: worktree.clone(),
                branch: "worktree-bangwt".into(),
                base: String::new(),
                project: root.clone(),
            },
            created: true,
            original: root.clone(),
            entered_at: 0,
        });
        let mut app = test_app();
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        start_shell_passthrough(&mut app, &session, "pwd -P".into(), &command_tx);
        let result = loop {
            match command_rx.recv().await.expect("the command ends") {
                CommandEvent::ShellFinished(result) => break result.expect("it ran"),
                _ => continue,
            }
        };
        assert_eq!(result.output.trim_end(), worktree.display().to_string());
    }

    #[test]
    fn the_stop_key_stops_every_background_task_and_leaves_copying_to_its_own_key() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let args = Args::parse_from(["super"]);
        let mut resources = test_resources();
        let mut running_task = None;
        let (file_tx, _file_rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(file_tx);
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let mut press = |app: &mut App, key: KeyEvent| {
            handle_input(
                app,
                &session,
                &InputEvent::Key(key),
                &args,
                &mut resources,
                &mut running_task,
                &mut file_search,
                &command_tx,
            )
        };
        let last_notice = |app: &App| match app.cells.last() {
            Some(Cell::Notice(text)) => text.clone(),
            _ => panic!("the last cell is no notice"),
        };

        // Nothing runs: Ctrl+B does nothing, and Ctrl+X copies the last
        // response as it always did.
        app.editor.set_text("draft");
        let cells = app.cells.len();
        assert!(matches!(
            press(&mut app, KeyEvent::ctrl('b')),
            Flow::Continue
        ));
        assert_eq!(app.cells.len(), cells);
        assert_eq!(app.editor.text(), "draft");
        press(&mut app, KeyEvent::ctrl('x'));
        assert_eq!(last_notice(&app), "nothing to copy");

        let tasks = session.background_tasks();
        let command = tasks
            .register(super_coding::TaskSpec::new(
                super_coding::TaskKind::Shell,
                "npm test",
            ))
            .unwrap();
        let agent = tasks
            .register(super_coding::TaskSpec::new(
                super_coding::TaskKind::Agent,
                "review the diff",
            ))
            .unwrap();
        let footer = |app: &App| {
            task_ui::progress_line(
                &session,
                &app.theme,
                80,
                app.keybindings.key_for(Action::StopBackgroundTasks),
            )
            .map(|line| super_tui::text::strip_ansi(&line))
        };
        assert_eq!(
            footer(&app).unwrap(),
            "● 2 background tasks running · Ctrl+B to stop"
        );
        assert!(hotkeys_text(&app.keybindings).contains("Ctrl+B stop background tasks"));
        assert!(hotkeys_text(&app.keybindings).contains("Ctrl+X copy"));

        // Ctrl+X copies while tasks run, too, and stops none of them.
        press(&mut app, KeyEvent::ctrl('x'));
        assert_eq!(last_notice(&app), "nothing to copy");
        assert!(!command.is_stopped() && !agent.is_stopped());

        // One press of Ctrl+B stops them all and says how many.
        press(&mut app, KeyEvent::ctrl('b'));
        assert!(command.is_stopped() && agent.is_stopped());
        assert_eq!(last_notice(&app), "stopped 2 background tasks");
        assert_eq!(footer(&app), None);

        // Bound to the key that copies, it stops the tasks while any run
        // and leaves the key to copying otherwise; the footer and the help
        // name that key.
        app.keybindings
            .bind(KeyEvent::ctrl('x'), Action::StopBackgroundTasks);
        let monitor = tasks
            .register(super_coding::TaskSpec::new(
                super_coding::TaskKind::Monitor,
                "watch the log",
            ))
            .unwrap();
        assert_eq!(
            footer(&app).unwrap(),
            "● 1 background task running · Ctrl+X to stop"
        );
        assert!(hotkeys_text(&app.keybindings).contains("Ctrl+X stop background tasks"));
        press(&mut app, KeyEvent::ctrl('b'));
        assert!(!monitor.is_stopped());
        press(&mut app, KeyEvent::ctrl('x'));
        assert!(monitor.is_stopped());
        assert_eq!(last_notice(&app), "stopped 1 background task");
        press(&mut app, KeyEvent::ctrl('x'));
        assert_eq!(last_notice(&app), "nothing to copy");
    }

    /// A repository with one commit, for a session that enters a worktree.
    #[cfg(unix)]
    fn git_repository() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let git = |arguments: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(arguments)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {arguments:?}");
        };
        git(&["init", "--quiet", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("README"), "hello\n").unwrap();
        git(&["add", "README"]);
        git(&["commit", "--quiet", "-m", "first"]);
        (directory, root)
    }

    #[cfg(unix)]
    fn enter_worktree(session: &super_coding::AgentSession, root: &Path, name: &str) -> PathBuf {
        let worktree = super_coding::worktree::create(root, name, None).unwrap();
        let path = worktree.path.clone();
        session.enter_worktree(super_coding::EnteredWorktree {
            worktree,
            created: true,
            original: root.to_path_buf(),
            entered_at: 0,
        });
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn quitting_in_a_worktree_asks_first_to_keep_or_remove_it() {
        let (_directory, root) = git_repository();
        let session = test_session(super_coding::SessionManager::in_memory(&root));
        let mut app = test_app();
        let (_, events) = super_sdk::mirrored_sink(64, None);
        let sdk = super_sdk::Session::attach(session.clone(), root.clone(), events);
        app.sdk = Some(sdk.clone());
        assert!(
            !ask_before_quitting(&mut app, &session),
            "in no worktree it quits at once"
        );

        let path = enter_worktree(&session, &root, "quit");
        let args = Args::parse_from(["super"]);
        let mut resources = test_resources();
        let mut running_task = None;
        let (file_tx, _file_rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(file_tx);
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let mut key = |app: &mut App, key: KeyEvent| {
            handle_input(
                app,
                &session,
                &InputEvent::Key(key),
                &args,
                &mut resources,
                &mut running_task,
                &mut file_search,
                &command_tx,
            )
        };
        let open_questions = || async {
            sdk.execute(super_sdk::Command::GetApprovals {})
                .await
                .data
                .unwrap()["approvals"]
                .as_array()
                .unwrap()
                .clone()
        };

        assert!(ask_before_quitting(&mut app, &session));
        let picker = app.picker.as_ref().unwrap();
        assert!(matches!(picker.kind, PickerKind::WorktreeExit));
        assert_eq!(
            picker.list.title,
            super_agent::placeholder::prompt_todo("Worktree.exit_question")
        );
        // Each row names the worktree.
        let folder = session
            .worktree()
            .unwrap()
            .worktree
            .path
            .display()
            .to_string();
        let rows: Vec<(String, Option<String>)> = picker
            .list
            .items
            .iter()
            .map(|item| (item.label.clone(), item.detail.clone()))
            .collect();
        assert_eq!(
            rows,
            [
                ("keep".to_string(), Some(folder.clone())),
                ("remove".to_string(), Some(folder))
            ]
        );
        assert_eq!(
            terminal_host_state(&app, &session),
            crate::terminal_hosts::State::Blocked("Worktree decision required")
        );
        // The apps see the same question.
        let questions = open_questions().await;
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0]["kind"], "worktree");
        assert_eq!(questions[0]["choices"][1]["label"], "remove");

        // Escape stays in the session and withdraws the question.
        let flow = key(
            &mut app,
            KeyEvent {
                key: Key::Escape,
                ..Default::default()
            },
        );
        assert!(matches!(flow, Flow::Continue));
        close_dismissed_approval(&mut app);
        assert!(app.picker.is_none());
        assert!(open_questions().await.is_empty());
        assert!(path.exists());

        // remove, chosen here: the worktree goes and the terminal quits.
        assert!(ask_before_quitting(&mut app, &session));
        key(
            &mut app,
            KeyEvent {
                key: Key::Down,
                ..Default::default()
            },
        );
        let flow = key(
            &mut app,
            KeyEvent {
                key: Key::Enter,
                ..Default::default()
            },
        );
        assert!(matches!(flow, Flow::Quit));
        assert!(!path.exists());
        assert!(
            app.exit_note.as_deref().unwrap().contains("are removed"),
            "{:?}",
            app.exit_note
        );
        assert!(open_questions().await.is_empty());
        assert!(!ask_before_quitting(&mut app, &session));

        // keep, chosen in an app: the terminal quits and the worktree stays.
        app.worktree_settled = false;
        let path = enter_worktree(&session, &root, "kept");
        assert!(ask_before_quitting(&mut app, &session));
        let id = app.open_approval.as_ref().unwrap().id.clone();
        resolve_remote_approval(&mut app, &session, &id, "keep");
        assert!(app.quit_requested);
        assert!(path.exists());
        assert_eq!(session.worktree(), None);
        assert!(app.exit_note.as_deref().unwrap().contains("are kept"));
    }

    #[test]
    fn mcp_tool_title_names_server_and_tool() {
        let cwd = Path::new("/work");
        assert_eq!(
            tool_title(
                "mcp",
                &serde_json::json!({"action": "call", "server": "linkup", "name": "linkup-search"}),
                cwd
            ),
            "mcp linkup.linkup-search"
        );
        assert_eq!(
            tool_title("mcp", &serde_json::json!({"action": "list"}), cwd),
            "mcp"
        );
        assert_eq!(
            tool_title("mcp", &serde_json::json!({"action": "call"}), cwd),
            "mcp"
        );
    }

    #[test]
    fn file_tool_titles_show_file_path_inside_the_session_folder() {
        let cwd = Path::new("/work");
        assert_eq!(
            tool_title(
                "Read",
                &serde_json::json!({"file_path": "/work/src/main.rs"}),
                cwd
            ),
            "Read src/main.rs"
        );
        assert_eq!(
            tool_title(
                "Edit",
                &serde_json::json!({"file_path": "/etc/hosts", "old_string": "a", "new_string": "b"}),
                cwd
            ),
            "Edit /etc/hosts"
        );
        // Search tools and sessions stored with the old parameter name.
        assert_eq!(
            tool_title("grep", &serde_json::json!({"path": "src"}), cwd),
            "grep src"
        );
        assert_eq!(
            tool_title("read", &serde_json::json!({"path": "file.rs"}), cwd),
            "read file.rs"
        );
    }

    #[test]
    fn monitor_and_task_stop_titles_name_their_source_and_task() {
        let cwd = Path::new("/work");
        assert_eq!(
            tool_title(
                "Monitor",
                &serde_json::json!({"description": "Watch", "timeout_ms": 1000, "command": "tail -f log"}),
                cwd
            ),
            "Monitor tail -f log"
        );
        assert_eq!(
            tool_title(
                "Monitor",
                &serde_json::json!({"description": "Watch", "timeout_ms": 1000, "ws": {"url": "ws://localhost:8080"}}),
                cwd
            ),
            "Monitor ws://localhost:8080"
        );
        assert_eq!(
            tool_title(
                "TaskStop",
                &serde_json::json!({"task_id": "b12345678"}),
                cwd
            ),
            "TaskStop b12345678"
        );
        assert_eq!(
            tool_title(
                "TaskStop",
                &serde_json::json!({"shell_id": "b12345678"}),
                cwd
            ),
            "TaskStop b12345678"
        );
        assert_eq!(
            tool_title(
                "Agent",
                &serde_json::json!({"description": "Review the diff", "prompt": "Look at it"}),
                cwd
            ),
            "Agent Review the diff"
        );
        assert_eq!(
            tool_title(
                "SendMessage",
                &serde_json::json!({"to": "a12345678", "message": "go on"}),
                cwd
            ),
            "SendMessage a12345678"
        );
        assert_eq!(
            tool_title("ListAgents", &serde_json::json!({}), cwd),
            "ListAgents"
        );
        assert_eq!(
            tool_title(
                "Skill",
                &serde_json::json!({"skill": "review", "args": "src/a.rs"}),
                cwd
            ),
            "Skill review"
        );
        assert_eq!(
            tool_title(
                "Workflow",
                &serde_json::json!({"name": "audit-routes"}),
                cwd
            ),
            "Workflow audit-routes"
        );
        assert_eq!(
            tool_title(
                "Workflow",
                &serde_json::json!({"scriptPath": "/s/wf_abcdefgh.js", "resumeFromRunId": "wf_abcdefgh"}),
                cwd
            ),
            "Workflow /s/wf_abcdefgh.js"
        );
        assert_eq!(
            tool_title(
                "ScheduleWakeup",
                &serde_json::json!({"delaySeconds": 300, "reason": "CI\nruns", "prompt": "check"}),
                cwd
            ),
            "ScheduleWakeup 300s · CI runs"
        );
        assert_eq!(
            tool_title(
                "ScheduleWakeup",
                &serde_json::json!({"delaySeconds": 60, "noop": true}),
                cwd
            ),
            "ScheduleWakeup 60s · noop"
        );
        assert_eq!(
            tool_title(
                "ScheduleWakeup",
                &serde_json::json!({"stop": true, "reason": "done"}),
                cwd
            ),
            "ScheduleWakeup stop · done"
        );
        assert_eq!(
            tool_title("EnterWorktree", &serde_json::json!({"name": "fix"}), cwd),
            "EnterWorktree fix"
        );
        assert_eq!(
            tool_title("EnterWorktree", &serde_json::json!({}), cwd),
            "EnterWorktree"
        );
        assert_eq!(
            tool_title(
                "ExitWorktree",
                &serde_json::json!({"action": "remove", "discard_changes": true}),
                cwd
            ),
            "ExitWorktree remove"
        );
    }

    #[test]
    fn ctrl_r_expands_collapsed_tool_output() {
        let mut app = test_app();
        app.cells.push(Cell::ToolCall {
            id: "call_1".into(),
            title: "mcp".into(),
            output: (1..=9)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
            is_error: false,
            done: true,
        });
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        assert!(app.render(80, &session).join("\n").contains("3 more lines"));

        let args = Args::parse_from(["super"]);
        let mut resources = test_resources();
        let mut running_task = None;
        let (file_tx, _file_rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(file_tx);
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        handle_input(
            &mut app,
            &session,
            &InputEvent::Key(KeyEvent::ctrl('r')),
            &args,
            &mut resources,
            &mut running_task,
            &mut file_search,
            &command_tx,
        );

        let expanded = super_tui::text::strip_ansi(&app.render(80, &session).join("\n"));
        assert!(expanded.contains("line 9"));
        assert!(!expanded.contains("more lines"));
    }

    /// Consecutive quiet ticks fold into one line with their count: live,
    /// and when the transcript is built from the session again.
    #[test]
    fn consecutive_quiet_ticks_fold_into_one_line_with_a_count() {
        let wakeup = |reason: &str, noop: bool| super_coding::WakeupInfo {
            id: 1,
            delay_seconds: 60,
            due_at: 0,
            reason: Some(reason.into()),
            noop,
            prompt: Some("check the deploy".into()),
            job: Some(1),
            round: None,
        };
        let round = |round: u32, woken_by: Option<super_coding::WakeupInfo>| {
            super_coding::notifications::loop_round(
                1,
                "check the deploy",
                round,
                100,
                woken_by.as_ref(),
            )
        };
        // What the agent does in a tick: it thinks, calls tools, answers.
        let work = |cells: &mut Vec<Cell>, answer: &str| {
            cells.push(Cell::Thinking("is it through?".into()));
            cells.push(Cell::ToolCall {
                id: "call".into(),
                title: "ScheduleWakeup 60s".into(),
                output: "The loop continues.".into(),
                is_error: false,
                done: true,
            });
            cells.push(Cell::AssistantFinal(answer.into()));
        };
        let shape = |cells: &[Cell]| -> Vec<String> {
            cells
                .iter()
                .map(|cell| match cell {
                    Cell::Notice(line) => line.clone(),
                    Cell::NoopTick { line, count } => task_ui::noop_line(line, *count),
                    Cell::AssistantFinal(text) => format!("answer: {text}"),
                    Cell::Thinking(_) => "thinking".into(),
                    Cell::ToolCall { .. } => "tool".into(),
                    Cell::User(text) => format!("user: {text}"),
                    _ => "other".into(),
                })
                .collect()
        };
        let mut cells = vec![Cell::Notice("started loop job #1".into())];
        assert_eq!(push_background_cell(&mut cells, &round(1, None)), Some(1));
        work(&mut cells, "rolling out");
        // The first round was quiet: the next line says so. One quiet tick
        // is not folded.
        assert_eq!(
            push_background_cell(&mut cells, &round(2, Some(wakeup("it rolls out", true)))),
            Some(5)
        );
        work(&mut cells, "still rolling out");
        // The second was quiet too: its line and its work go, and the new
        // line counts both.
        assert_eq!(
            push_background_cell(&mut cells, &round(3, Some(wakeup("no change", true)))),
            Some(5),
            "the cells from the folded tick on changed"
        );
        work(&mut cells, "no change");
        push_background_cell(&mut cells, &round(4, Some(wakeup("still none", true))));
        work(&mut cells, "it is through");
        assert_eq!(
            shape(&cells),
            [
                "started loop job #1",
                "loop round 1/100 · check the deploy",
                "thinking",
                "tool",
                "answer: rolling out",
                "loop round 4/100 · still none · noop ×3",
                "thinking",
                "tool",
                "answer: it is through",
            ]
        );
        // A tick that did something ends the run: its line is a plain one,
        // and the tick before it stays to read.
        push_background_cell(&mut cells, &round(5, Some(wakeup("it is through", false))));
        work(&mut cells, "checking the logs");
        push_background_cell(&mut cells, &round(6, Some(wakeup("logs are clean", true))));
        assert_eq!(
            shape(&cells)[5..],
            [
                "loop round 4/100 · still none · noop ×3",
                "thinking",
                "tool",
                "answer: it is through",
                "loop round 5/100 · it is through",
                "thinking",
                "tool",
                "answer: checking the logs",
                "loop round 6/100 · logs are clean · noop",
            ]
        );
        // A quiet tick that holds more than the agent's own work is not
        // folded: here the user wrote in it.
        work(&mut cells, "quiet");
        cells.push(Cell::User("how far is it?".into()));
        cells.push(Cell::AssistantFinal(
            "through, I am watching the logs".into(),
        ));
        push_background_cell(&mut cells, &round(7, Some(wakeup("logs are clean", true))));
        let shown = shape(&cells);
        assert_eq!(
            shown[shown.len() - 7..],
            [
                "loop round 6/100 · logs are clean · noop",
                "thinking",
                "tool",
                "answer: quiet",
                "user: how far is it?",
                "answer: through, I am watching the logs",
                "loop round 7/100 · logs are clean · noop",
            ]
        );
        // A tool call that still runs is not folded away either, and
        // wake-ups outside a loop fold the same way.
        let plain = |reason: &str| {
            let mut wakeup = wakeup(reason, true);
            wakeup.job = None;
            super_coding::notifications::wakeup_message(&wakeup)
        };
        let mut cells = Vec::new();
        push_background_cell(&mut cells, &plain("waiting for CI"));
        cells.push(Cell::AssistantFinal("still red".into()));
        push_background_cell(&mut cells, &plain("waiting for CI"));
        assert_eq!(shape(&cells), ["wake-up · waiting for CI · noop ×2"]);
        cells.push(Cell::ToolCall {
            id: "call".into(),
            title: "Bash".into(),
            output: String::new(),
            is_error: false,
            done: false,
        });
        push_background_cell(&mut cells, &plain("waiting for CI"));
        assert_eq!(
            shape(&cells),
            [
                "wake-up · waiting for CI · noop ×2",
                "tool",
                "wake-up · waiting for CI · noop"
            ]
        );

        // The folded line is drawn like the other lines of its kind.
        let mut app = test_app();
        app.cells = vec![Cell::NoopTick {
            line: "loop round 4/100 · still none".into(),
            count: 3,
        }];
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let drawn = super_tui::text::strip_ansi(&app.render(80, &session).join("\n"));
        assert!(
            drawn.contains("loop round 4/100 · still none · noop ×3"),
            "{drawn}"
        );

        // Built from the session's entries the transcript folds the same.
        let quiet = |round_number: u32| round(round_number, Some(wakeup("no change", true)));
        {
            let mut manager = session.manager.lock().unwrap();
            manager.append_message(round(1, None)).unwrap();
            for number in 2..=4 {
                manager
                    .append_message(AgentMessage::Assistant(super_ai::AssistantMessage::empty(
                        "openai-responses",
                        "scripted",
                        "scripted",
                    )))
                    .unwrap();
                manager.append_message(quiet(number)).unwrap();
            }
        }
        let rebuilt = session_cells(&session);
        assert_eq!(
            shape(&rebuilt),
            [
                "loop round 1/100 · check the deploy",
                "answer: ",
                "loop round 4/100 · no change · noop ×3",
            ]
        );
    }

    #[test]
    fn recap_is_one_line_without_a_duplicate_prefix_and_is_bounded() {
        assert_eq!(
            normalize_recap("Recap: merged the change\nthen ran tests"),
            "merged the change then ran tests"
        );
        let recap = normalize_recap(&"x".repeat(140));
        assert_eq!(recap.chars().count(), 120);
        assert!(recap.ends_with('…'));
    }

    #[test]
    fn automatic_recap_requires_five_idle_minutes_and_an_idle_ui() {
        let mut app = test_app();
        let settings = super_coding::Settings::default();
        let now = Instant::now();
        app.last_user_activity = now - AUTO_RECAP_IDLE;
        assert!(should_start_idle_recap(&app, &settings, now));

        app.working = true;
        assert!(!should_start_idle_recap(&app, &settings, now));
        app.working = false;
        app.idle_recap_armed = false;
        assert!(!should_start_idle_recap(&app, &settings, now));

        app.idle_recap_armed = true;
        let mut disabled = settings;
        disabled.auto_recap = Some(false);
        assert!(!should_start_idle_recap(&app, &disabled, now));
    }

    #[test]
    fn voice_command_and_keyboard_transitions() {
        assert_eq!(VoiceMode::parse(""), Some(VoiceMode::Hold));
        assert_eq!(VoiceMode::parse("tap"), Some(VoiceMode::Tap));
        assert_eq!(VoiceMode::parse("off"), Some(VoiceMode::Off));
        assert_eq!(VoiceMode::parse("oops"), None);
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut resources = test_resources();
        run_command_for_test(&mut app, &session, &mut resources, "voice nope");
        assert!(matches!(app.cells.last(), Some(Cell::Error(_))));
        run_command_for_test(&mut app, &session, &mut resources, "voice off");
        assert_eq!(app.voice_mode, VoiceMode::Off);
        assert_eq!(app.voice_generation, 1);
        assert_eq!(
            voice_space(&InputEvent::KeyRelease(KeyEvent::char(' '))),
            Some(false)
        );
        assert_eq!(
            voice_space(&InputEvent::Key(KeyEvent::char(' '))),
            Some(true)
        );
    }

    #[test]
    fn voice_result_edits_draft_without_sending() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut resources = test_resources();
        let (tx, _) = mpsc::unbounded_channel();
        let mut search = FileSearchService::new(tx);
        app.editor.set_text("before ");
        app.voice_busy = true;
        handle_command_event(
            &mut app,
            CommandEvent::VoiceFinished {
                generation: 0,
                result: Ok("hello".into()),
            },
            &mut resources,
            &mut search,
            &session,
        );
        assert_eq!(app.editor.text(), "before hello");
        assert!(!app.voice_busy);
        app.voice_generation = 1;
        handle_command_event(
            &mut app,
            CommandEvent::VoiceFinished {
                generation: 0,
                result: Ok("old".into()),
            },
            &mut resources,
            &mut search,
            &session,
        );
        assert_eq!(app.editor.text(), "before hello");
    }

    #[test]
    fn slash_opens_command_menu() {
        let mut app = test_app();
        open_menu(&mut app, "/");

        let menu = app.command_menu.as_mut().expect("command menu");
        assert_eq!(
            menu.list.current().map(|item| item.label.as_str()),
            Some("settings")
        );
    }

    #[test]
    fn command_menu_filters_from_editor_text() {
        let mut app = test_app();
        open_menu(&mut app, "/mod");

        let menu = app.command_menu.as_mut().expect("command menu");
        assert_eq!(
            menu.list.current().map(|item| item.label.as_str()),
            Some("model")
        );
    }

    #[test]
    fn command_menu_filters_login_and_logout() {
        let mut app = test_app();
        open_menu(&mut app, "/log");

        let menu = app.command_menu.as_mut().expect("command menu");
        let labels: Vec<&str> = menu
            .list
            .filtered_indices()
            .into_iter()
            .map(|index| menu.list.items[index].label.as_str())
            .collect();
        assert_eq!(&labels[..2], ["login", "logout"]);
    }

    #[test]
    fn command_menu_includes_mcp_management() {
        let mut app = test_app();
        open_menu(&mut app, "/mcp");

        let menu = app.command_menu.as_mut().expect("command menu");
        assert_eq!(
            menu.list.current().map(|item| item.label.as_str()),
            Some("mcp")
        );
    }

    #[test]
    fn mcp_panel_redacts_url_credentials_and_offers_claude_style_actions() {
        let redacted = redact_mcp_url("https://example.com/mcp?apiKey=secret&region=ca");
        assert!(!redacted.contains("secret"));
        assert!(redacted.contains("region=ca"));

        let mut app = test_app();
        app.mcp_servers.push(McpPanelServer {
            name: "example".into(),
            entry: super_mcp::ServerEntry {
                url: Some("https://example.com/mcp?apiKey=secret".into()),
                auth: Some(super_mcp::AuthSetting::Mode(super_mcp::AuthMode::OAuth)),
                ..Default::default()
            },
            state: McpPanelState::Connected,
            tools: Vec::new(),
            authenticated: true,
            source: "SUPER global".into(),
            scope: super_mcp::config::ConfigScope::User,
            error: None,
        });
        open_mcp_actions(&mut app, "example");
        let picker = app.picker.as_ref().expect("MCP action picker");
        let labels = picker
            .list
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            [
                "Re-authenticate",
                "Clear authentication",
                "Reconnect",
                "Disable"
            ]
        );
    }

    #[test]
    fn command_menu_moves_selection() {
        let mut app = test_app();
        open_menu(&mut app, "/");

        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Down)),
            Some(CommandMenuAction::Handled)
        );
        assert_eq!(
            app.command_menu
                .as_mut()
                .and_then(|menu| menu.list.current())
                .map(|item| item.label.as_str()),
            Some("model")
        );
        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Up)),
            Some(CommandMenuAction::Handled)
        );
        assert_eq!(
            app.command_menu
                .as_mut()
                .and_then(|menu| menu.list.current())
                .map(|item| item.label.as_str()),
            Some("settings")
        );
    }

    #[test]
    fn tab_completes_without_submitting() {
        let mut app = test_app();
        open_menu(&mut app, "/mod");

        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Tab)),
            Some(CommandMenuAction::Handled)
        );
        assert_eq!(app.editor.text(), "/model ");
        assert!(app.command_menu.is_none());
    }

    #[test]
    fn enter_submits_selected_command() {
        let mut app = test_app();
        open_menu(&mut app, "/mod");

        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Enter)),
            Some(CommandMenuAction::Submit(EditorSubmission {
                display_text: "/model ".to_string(),
                text: "/model ".to_string(),
            }))
        );
        assert!(app.editor.is_empty());
        assert!(app.command_menu.is_none());

        app.editor.history_prev();
        assert_eq!(app.editor.text(), "/model ");
    }

    #[test]
    fn escape_closes_menu_and_keeps_text() {
        let mut app = test_app();
        open_menu(&mut app, "/mod");

        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Escape)),
            Some(CommandMenuAction::Handled)
        );
        assert_eq!(app.editor.text(), "/mod");
        assert!(app.command_menu.is_none());
    }

    #[test]
    fn command_arguments_complete_for_pi_core_commands() {
        let mut app = test_app();
        open_menu(&mut app, "/thinking hi");

        let menu = app.command_menu.as_mut().expect("thinking arguments");
        assert_eq!(
            menu.list.current().map(|item| item.label.as_str()),
            Some("high")
        );
        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Tab)),
            Some(CommandMenuAction::Handled)
        );
        assert_eq!(app.editor.text(), "/thinking high");

        open_menu(&mut app, "/login anth");
        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Enter)),
            Some(CommandMenuAction::Submit(EditorSubmission {
                display_text: "/login anthropic".into(),
                text: "/login anthropic".into(),
            }))
        );
    }

    #[test]
    fn commands_without_argument_completion_close_the_menu() {
        let mut app = test_app();
        open_menu(&mut app, "/compact preserve details");

        assert!(app.command_menu.is_none());
    }

    #[test]
    fn unmatched_model_and_login_arguments_open_filtered_selectors() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut app = test_app();
        let mut resources = test_resources();

        run_command_for_test(&mut app, &session, &mut resources, "model missing-model");
        let picker = app.picker.as_ref().expect("filtered model picker");
        assert!(matches!(picker.kind, PickerKind::Model(_)));
        assert_eq!(picker.list.filter, "missing-model");

        run_command_for_test(&mut app, &session, &mut resources, "login missing-provider");
        let picker = app.picker.as_ref().expect("filtered login picker");
        assert!(matches!(picker.kind, PickerKind::LoginProviders(_)));
        assert_eq!(picker.list.filter, "missing-provider");
    }

    #[tokio::test]
    async fn refreshed_model_picker_selects_account_model_instead_of_startup_catalog() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = directory.path().join("models.json");
        std::fs::write(
            &catalog,
            r#"{"providers":{"cursor":{"baseUrl":"http://localhost","api":"cursor-agent","models":[{"id":"gpt-5.5-high"},{"id":"cursor-grok-4.7-high"}]}}}"#,
        ).unwrap();
        let registry = super_ai::Registry::load(Some(&catalog));
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let (file_tx, _file_rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(file_tx);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let initial_model = session.model();
        for pattern in [None, Some("cursor/gpt-5.5-high")] {
            session.set_model(initial_model.clone());
            let mut app = test_app();
            let mut resources = test_resources();
            handle_command_event(
                &mut app,
                CommandEvent::ModelCatalog {
                    result: Ok(Arc::new(registry.clone())),
                    pattern: pattern.map(str::to_owned),
                },
                &mut resources,
                &mut file_search,
                &session,
            );
            if pattern.is_none() {
                let picker = app.picker.take().unwrap();
                let PickerKind::Model(models) = &picker.kind else {
                    panic!("model picker")
                };
                assert!(
                    models
                        .iter()
                        .any(|model| model.id == "cursor-grok-4.7-high")
                );
                let value = models
                    .iter()
                    .position(|model| model.id == "gpt-5.5-high")
                    .unwrap();
                apply_picker_selection(
                    &mut app,
                    &session,
                    PickerSelection {
                        kind: picker.kind,
                        value,
                        filter: String::new(),
                    },
                    false,
                    &mut resources,
                    &tx,
                );
            }
            assert_eq!(session.model().provider, "cursor");
            assert_eq!(session.model().id, "gpt-5.5-high");
            for _ in 0..3 {
                open_model_picker(&mut app, &session, Some("cursor"), &tx);
                let event = rx
                    .try_recv()
                    .expect("cached model list must be ready without waiting for discovery");
                handle_command_event(&mut app, event, &mut resources, &mut file_search, &session);
                assert!(app.command_status.is_none());
                let picker = app.picker.as_ref().unwrap();
                let PickerKind::Model(models) = &picker.kind else {
                    panic!("model picker")
                };
                assert!(models.iter().any(|model| model.id == "gpt-5.5-high"));
                assert_eq!(picker.list.filter, "cursor");
            }
            handle_command_event(
                &mut app,
                CommandEvent::BrowserLoginFinished {
                    provider: "cursor".into(),
                    result: Ok(()),
                },
                &mut resources,
                &mut file_search,
                &session,
            );
            assert!(
                app.model_catalog.is_none(),
                "a new login must clear the previous account's list"
            );
            handle_command_event(
                &mut app,
                CommandEvent::ModelCatalog {
                    result: Err("discovery failed".into()),
                    pattern: None,
                },
                &mut resources,
                &mut file_search,
                &session,
            );
            assert!(
                app.model_catalog.is_none(),
                "failed discovery must remain eligible for retry"
            );
        }
    }

    #[test]
    fn name_without_an_argument_shows_the_current_session_name() {
        let mut manager = super_coding::SessionManager::in_memory(Path::new("/synthetic"));
        manager.append_session_info("parity audit").unwrap();
        let session = test_session(manager);
        let mut app = test_app();
        let mut resources = test_resources();

        run_command_for_test(&mut app, &session, &mut resources, "name");

        assert!(matches!(
            app.cells.last(),
            Some(Cell::Notice(message)) if message == "session name: parity audit"
        ));
    }

    #[test]
    fn generated_session_title_persists_without_overwriting_manual_name() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let session_id = session.manager.lock().unwrap().session_id().to_string();
        let mut app = test_app();
        let mut resources = test_resources();
        let (file_tx, _file_rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(file_tx);

        app.title_generation_pending = true;
        handle_command_event(
            &mut app,
            CommandEvent::SessionTitleFinished {
                session_id: session_id.clone(),
                result: Ok("Fix login flow".into()),
            },
            &mut resources,
            &mut file_search,
            &session,
        );
        assert_eq!(app.session_title.as_deref(), Some("Fix login flow"));
        assert_eq!(
            session.manager.lock().unwrap().session_name().as_deref(),
            Some("Fix login flow")
        );

        run_command_for_test(&mut app, &session, &mut resources, "name Manual title");
        handle_command_event(
            &mut app,
            CommandEvent::SessionTitleFinished {
                session_id,
                result: Ok("Late automatic title".into()),
            },
            &mut resources,
            &mut file_search,
            &session,
        );
        assert_eq!(app.session_title.as_deref(), Some("Manual title"));
        assert_eq!(
            session.manager.lock().unwrap().session_name().as_deref(),
            Some("Manual title")
        );
    }

    #[test]
    fn fast_command_toggles_session_state_for_supported_models() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let model = session
            .registry()
            .all()
            .iter()
            .find(|model| model.supports_fast_mode())
            .expect("fast-capable built-in model")
            .clone();
        session.set_model(model);
        let mut app = test_app();
        let mut resources = test_resources();

        run_command_for_test(&mut app, &session, &mut resources, "fast");
        assert!(session.fast_mode());
        run_command_for_test(&mut app, &session, &mut resources, "fast");
        assert!(!session.fast_mode());
        assert!(matches!(
            app.cells.last(),
            Some(Cell::Notice(message)) if message == "fast mode is off for this session"
        ));

        let mut unsupported = session.model();
        unsupported.provider = "unsupported".into();
        session.set_model(unsupported);
        run_command_for_test(&mut app, &session, &mut resources, "fast");
        assert!(!session.fast_mode());
        assert!(matches!(app.cells.last(), Some(Cell::Error(_))));
    }

    #[tokio::test]
    async fn update_command_uses_the_shared_updater() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut app = test_app();
        let mut resources = test_resources();
        let args = Args::parse_from(["super"]);
        let mut task = None;
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();

        run_slash_command(
            &mut app,
            &session,
            "update",
            &args,
            &mut resources,
            &mut task,
            &command_tx,
        );
        assert_eq!(app.command_status.as_deref(), Some("updating SUPER"));
        let event = command_rx.recv().await.expect("update result");
        assert!(
            matches!(&event, CommandEvent::UpdateFinished(Err(error)) if error.contains("not available in debug builds"))
        );

        let (file_tx, _file_rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(file_tx);
        handle_command_event(&mut app, event, &mut resources, &mut file_search, &session);
        assert!(app.command_status.is_none());
        assert!(
            matches!(app.cells.last(), Some(Cell::Error(error)) if error.starts_with("update failed:"))
        );
    }

    #[test]
    fn rebuilt_settings_picker_keeps_filter_selection_and_new_value() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut app = test_app();
        let mut resources = test_resources();
        open_settings_picker(&mut app, &session, &resources);

        let picker = app.picker.as_mut().expect("settings picker");
        picker.list.set_filter("automatic".into());
        assert!(picker.list.select_value(12));

        resources.settings.auto_recap = Some(false);
        reopen_settings_picker(&mut app, &session, &resources, "automatic".into(), 12);

        let picker = app.picker.as_mut().expect("rebuilt settings picker");
        assert_eq!(picker.list.filter, "automatic");
        assert_eq!(picker.list.current().map(|item| item.value), Some(12));
        assert_eq!(
            picker
                .list
                .current()
                .and_then(|item| item.detail.as_deref()),
            Some("off")
        );
    }

    #[test]
    fn jev_compaction_requires_typesafe_credentials_to_enable() {
        assert_eq!(next_compaction_mode(CompactionMode::Summary, false), None);
        assert_eq!(
            next_compaction_mode(CompactionMode::Summary, true),
            Some(CompactionMode::Jev)
        );
        assert_eq!(
            next_compaction_mode(CompactionMode::Jev, false),
            Some(CompactionMode::Summary)
        );
    }

    #[test]
    fn jev_reasoning_requires_typesafe_credentials_to_enable() {
        assert_eq!(
            next_reasoning_effort_mode(ReasoningEffortMode::Fixed, false),
            None
        );
        assert_eq!(
            next_reasoning_effort_mode(ReasoningEffortMode::Fixed, true),
            Some(ReasoningEffortMode::Jev)
        );
        assert_eq!(
            next_reasoning_effort_mode(ReasoningEffortMode::Jev, false),
            Some(ReasoningEffortMode::Fixed)
        );
    }

    #[test]
    fn settings_picker_shows_dynamic_reasoning_as_fixed_by_default() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut app = test_app();
        let resources = test_resources();

        open_settings_picker(&mut app, &session, &resources);
        let picker = app.picker.as_mut().expect("settings picker");
        assert!(picker.list.select_value(16));
        assert_eq!(picker.list.current().unwrap().label, "Dynamic reasoning");
        assert_eq!(
            picker.list.current().unwrap().detail.as_deref(),
            Some("fixed")
        );
    }

    #[test]
    fn settings_picker_shows_the_opt_in_subagent_toggle() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut app = test_app();
        let mut resources = test_resources();

        open_settings_picker(&mut app, &session, &resources);
        let picker = app.picker.as_mut().expect("settings picker");
        assert!(picker.list.select_value(13));
        assert_eq!(picker.list.current().unwrap().label, "Subagents");
        assert_eq!(
            picker.list.current().unwrap().detail.as_deref(),
            Some("off")
        );

        resources.settings.subagents.enabled = true;
        reopen_settings_picker(&mut app, &session, &resources, String::new(), 13);
        let picker = app.picker.as_mut().unwrap();
        assert_eq!(picker.list.current().map(|item| item.value), Some(13));
        assert_eq!(picker.list.current().unwrap().detail.as_deref(), Some("on"));
    }

    #[test]
    fn settings_picker_shows_the_mode_next_to_the_switches_it_overrides() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut app = test_app();
        let mut resources = test_resources();
        let detail = |app: &mut App, value: usize| {
            let picker = app.picker.as_mut().expect("settings picker");
            assert!(picker.list.select_value(value));
            let item = picker.list.current().unwrap();
            (item.label.clone(), item.detail.clone().unwrap_or_default())
        };

        open_settings_picker(&mut app, &session, &resources);
        assert_eq!(detail(&mut app, 17), ("Mode".into(), "Advanced".into()));
        let labels: Vec<String> = app
            .picker
            .as_ref()
            .unwrap()
            .list
            .items
            .iter()
            .map(|item| item.label.clone())
            .collect();
        let mode = labels.iter().position(|label| label == "Mode").unwrap();
        assert_eq!(labels[mode + 1], "Subagents");
        assert_eq!(labels[mode + 2], "Dynamic workflows");

        resources.settings.mode = Mode::Basic;
        resources.settings.subagents.enabled = true;
        reopen_settings_picker(&mut app, &session, &resources, String::new(), 17);
        assert_eq!(detail(&mut app, 17), ("Mode".into(), "Basic".into()));
        assert_eq!(detail(&mut app, 13).1, "on (needs Advanced mode)");
        assert_eq!(detail(&mut app, 14).1, "on (needs Advanced mode)");

        resources.settings.mode = Mode::Advanced;
        reopen_settings_picker(&mut app, &session, &resources, String::new(), 17);
        assert_eq!(detail(&mut app, 13).1, "on");
        assert_eq!(detail(&mut app, 14).1, "on · medium size");
    }

    /// The row sets `workflows.size`: each choice takes the next of small,
    /// medium, large and unrestricted, starting from the size in effect.
    #[test]
    fn settings_picker_sets_the_dynamic_workflow_size() {
        use super_coding::settings::WorkflowSize;
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut app = test_app();
        let mut resources = test_resources();
        let detail = |app: &mut App| {
            let picker = app.picker.as_mut().expect("settings picker");
            assert!(picker.list.select_value(18));
            let item = picker.list.current().unwrap();
            (item.label.clone(), item.detail.clone().unwrap_or_default())
        };

        // Nobody chose a size: the row shows the one in effect.
        assert_eq!(resources.settings.workflows.size, None);
        open_settings_picker(&mut app, &session, &resources);
        assert_eq!(
            detail(&mut app),
            ("Dynamic workflow size".into(), "medium".into())
        );
        let labels: Vec<String> = app
            .picker
            .as_ref()
            .unwrap()
            .list
            .items
            .iter()
            .map(|item| item.label.clone())
            .collect();
        let switch = labels
            .iter()
            .position(|label| label == "Dynamic workflows")
            .unwrap();
        assert_eq!(labels[switch + 1], "Dynamic workflow size");

        for (size, shown) in [
            (WorkflowSize::Large, "large"),
            (WorkflowSize::Unrestricted, "unrestricted"),
            (WorkflowSize::Small, "small"),
            (WorkflowSize::Medium, "medium"),
        ] {
            assert!(change_setting(&mut app, &session, &mut resources, 18));
            assert_eq!(resources.settings.workflows.size, Some(size));
            reopen_settings_picker(&mut app, &session, &resources, String::new(), 18);
            assert_eq!(detail(&mut app).1, shown);
        }
        // The row needs neither of the switches.
        assert!(!resources.settings.subagents.enabled);
    }

    #[test]
    fn a_new_mode_brings_the_system_prompt_of_that_mode() {
        let directory = tempfile::tempdir().unwrap();
        let session = test_session(super_coding::SessionManager::in_memory(directory.path()));
        let args = Args::parse_from(["super", "--no-context-files"]);
        let resources = test_resources();
        // A `SYSTEM.md` of the user's replaces the body in both modes.
        let replaced = super_coding::context_files::system_prompt_files(directory.path())
            .replace
            .is_some();
        let placeholder = super_agent::placeholder::prompt_todo("SystemPrompt.advanced");
        for mode in [Mode::Basic, Mode::Advanced] {
            let mut settings = session.settings();
            settings.mode = mode;
            session.update_settings(settings);
            rebuild_system_prompt(&session, &args, &resources);
            let prompt = session.system_prompt();
            assert!(prompt.ends_with(&format!(
                "Current working directory: {}",
                directory.path().display().to_string().replace('\\', "/")
            )));
            if !replaced {
                assert_eq!(prompt.starts_with(&placeholder), mode == Mode::Advanced);
                assert_eq!(
                    prompt.contains("expert coding assistant"),
                    mode == Mode::Basic
                );
            }
        }
    }

    #[test]
    fn rebuilt_scoped_models_picker_keeps_filter_and_selection() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = directory.path().join("models.json");
        std::fs::write(
            &catalog,
            r#"{"providers":{"local":{"baseUrl":"http://localhost","api":"openai-completions","models":[{"id":"local-model"}]}}}"#,
        )
        .unwrap();
        let registry = super_ai::Registry::load(Some(&catalog));
        let selected_value = registry
            .all()
            .iter()
            .position(|model| model.provider == "local")
            .unwrap();
        let selected = registry.all()[selected_value].clone();
        let session = test_session_with_registry(
            super_coding::SessionManager::in_memory(Path::new("/synthetic")),
            registry,
        );
        let mut app = test_app();
        let mut resources = test_resources();

        resources.enabled_models.push(selected);
        reopen_scoped_models_picker(
            &mut app,
            &session,
            &resources,
            String::new(),
            selected_value,
        );

        let picker = app.picker.as_mut().expect("scoped model picker");
        assert_eq!(
            picker.list.current().map(|item| item.value),
            Some(selected_value)
        );
        assert!(
            picker
                .list
                .current()
                .is_some_and(|item| item.label.starts_with("[x] "))
        );
    }

    #[test]
    fn saved_default_model_stays_in_an_active_scope() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut resources = test_resources();
        let first = session.registry().all()[0].clone();
        let selected = session
            .registry()
            .all()
            .iter()
            .find(|model| model.provider != first.provider || model.id != first.id)
            .unwrap()
            .clone();
        resources.enabled_models.push(first);

        assert!(keep_default_model_in_scope(&mut resources, &selected));
        assert!(!keep_default_model_in_scope(&mut resources, &selected));
        assert_eq!(
            resources
                .enabled_models
                .iter()
                .filter(|model| model.provider == selected.provider && model.id == selected.id)
                .count(),
            1
        );
        assert!(
            resources
                .settings
                .enabled_models
                .as_ref()
                .unwrap()
                .contains(&format!("{}/{}", selected.provider, selected.id))
        );
    }

    #[test]
    fn file_prefix_requires_a_token_boundary_and_supports_quotes() {
        let mut editor = Editor::new(Theme::dark());
        editor.set_text("review @src/ma");
        assert_eq!(file_completion_prefix(&editor).as_deref(), Some("@src/ma"));
        editor.set_text("review @\"folder with/sp");
        assert_eq!(
            file_completion_prefix(&editor).as_deref(),
            Some("@\"folder with/sp")
        );
        editor.set_text("mail@example.com");
        assert_eq!(file_completion_prefix(&editor), None);
        for wrapper in ["(", "[", "{", "<", "`"] {
            editor.set_text(&format!("review {wrapper}@src/ma"));
            assert_eq!(file_completion_prefix(&editor).as_deref(), Some("@src/ma"));
        }
        editor.set_text("review @app/[slug]/page");
        assert_eq!(
            file_completion_prefix(&editor).as_deref(),
            Some("@app/[slug]/page")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_menu_is_recursive_and_respects_gitignore() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("src/nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(temp.path().join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(temp.path().join("ignored.rs"), "ignored").unwrap();
        std::fs::write(nested.join("main.rs"), "fn main() {}\n").unwrap();
        let session = test_session(super_coding::SessionManager::in_memory(temp.path()));
        let mut app = test_app();
        app.editor.set_text("read @main");

        populate_file_menu(&mut app, &session).await;

        let menu = app.file_menu.as_ref().expect("file menu");
        assert!(
            menu.values
                .iter()
                .any(|value| value.path == "src/nested/main.rs")
        );
        assert!(menu.values.iter().all(|value| value.path != "ignored.rs"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_menu_preserves_home_and_parent_scopes() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let cwd = temp.path().join("work/one/two");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(home.join("home-only.rs"), "home").unwrap();
        std::fs::write(temp.path().join("work/ancestor-only.rs"), "ancestor").unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(tx);
        let mut app = test_app();
        app.editor.set_text("read @~/home-only");
        let home_query = FileSearchQuery::from_prefix(&cwd, Some(&home), "@~/home-only").unwrap();
        let ticket = file_search.search(home_query);
        app.file_search_request = Some(ticket.request_id);
        apply_file_search_result(
            &mut app,
            tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        let home_values = &app.file_menu.as_ref().unwrap().values;
        assert!(
            home_values
                .iter()
                .any(|value| value.path == "~/home-only.rs")
        );

        app.editor.set_text("read @../../ancestor-only");
        let parent_query =
            FileSearchQuery::from_prefix(&cwd, Some(&home), "@../../ancestor-only").unwrap();
        let ticket = file_search.search(parent_query);
        app.file_search_request = Some(ticket.request_id);
        apply_file_search_result(
            &mut app,
            tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        let parent_values = &app.file_menu.as_ref().unwrap().values;
        assert!(
            parent_values
                .iter()
                .any(|value| value.path == "../../ancestor-only.rs")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_menu_uses_base_name_as_the_primary_label() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("a/long/path");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("complete_file_name.rs"), "file").unwrap();
        let session = test_session(super_coding::SessionManager::in_memory(temp.path()));
        let mut app = test_app();
        app.editor.set_text("read @complete_file");

        populate_file_menu(&mut app, &session).await;

        let menu = app.file_menu.as_ref().expect("file menu");
        let item = menu
            .list
            .items
            .iter()
            .find(|item| item.label == "complete_file_name.rs")
            .expect("full file name label");
        assert_eq!(
            item.detail.as_deref(),
            Some("a/long/path/complete_file_name.rs")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_menu_enter_inserts_path_without_submitting() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("main.rs"), "fn main() {}\n").unwrap();
        let session = test_session(super_coding::SessionManager::in_memory(temp.path()));
        let mut app = test_app();
        app.editor.set_text("read @main");
        let mut file_search = populate_file_menu(&mut app, &session).await;

        assert!(handle_file_menu_key(
            &mut app,
            &session,
            &mut file_search,
            &key(Key::Enter)
        ));
        assert_eq!(app.editor.text(), "read @main.rs ");
        assert!(app.editor.history.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_menu_keeps_quotes_for_paths_with_spaces() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("folder with");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("file name.rs"), "file").unwrap();
        let session = test_session(super_coding::SessionManager::in_memory(temp.path()));
        let mut app = test_app();
        app.editor.set_text("read @\"folder with/file");
        let mut file_search = populate_file_menu(&mut app, &session).await;

        assert!(handle_file_menu_key(
            &mut app,
            &session,
            &mut file_search,
            &key(Key::Enter)
        ));
        assert_eq!(app.editor.text(), "read @\"folder with/file name.rs\" ");
        assert!(app.editor.history.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_menu_keeps_old_results_while_a_new_search_runs() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("alpha.rs"), "alpha").unwrap();
        std::fs::write(temp.path().join("beta.rs"), "beta").unwrap();
        let session = test_session(super_coding::SessionManager::in_memory(temp.path()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(tx);
        let mut app = test_app();

        app.editor.set_text("read @alpha");
        sync_file_menu(&mut app, &session, &mut file_search);
        apply_file_search_result(
            &mut app,
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        assert!(app.file_menu.is_some());

        app.editor.set_text("read @beta");
        sync_file_menu(&mut app, &session, &mut file_search);

        let menu = app.file_menu.as_ref().expect("old file menu");
        assert_eq!(menu.prefix, "@alpha");
        assert!(menu.values.iter().any(|value| value.path == "alpha.rs"));
        assert!(app.file_search_pending);
        assert!(handle_file_menu_key(
            &mut app,
            &session,
            &mut file_search,
            &key(Key::Enter)
        ));
        assert_eq!(app.editor.text(), "read @beta");

        apply_file_search_result(
            &mut app,
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        assert!(
            app.file_menu
                .as_ref()
                .unwrap()
                .values
                .iter()
                .any(|value| value.path == "beta.rs")
        );
    }

    #[test]
    fn stale_file_search_result_does_not_replace_the_current_menu() {
        let mut app = test_app();
        app.editor.set_text("read @new");
        app.file_search_request = Some(2);
        app.file_search_pending = true;

        apply_file_search_result(
            &mut app,
            FileSearchResult {
                request_id: 1,
                prefix: "@old".into(),
                values: vec![FileSearchMatch {
                    path: "old.rs".into(),
                    is_directory: false,
                    quoted: false,
                }],
                index_limited: false,
            },
        );

        assert!(app.file_menu.is_none());
        assert_eq!(app.file_search_request, Some(2));
        assert!(app.file_search_pending);
    }

    #[test]
    fn context_usage_cache_is_invalidated_by_session_changes() {
        let mut manager = super_coding::SessionManager::in_memory(Path::new("/synthetic"));
        manager
            .append_message(AgentMessage::user("small message"))
            .unwrap();
        let session = test_session(manager);
        let initial = session.context_usage().0;
        assert_eq!(session.context_usage().0, initial);

        session
            .manager
            .lock()
            .unwrap()
            .append_message(AgentMessage::user("larger message ".repeat(500)))
            .unwrap();

        assert!(session.context_usage().0 > initial);
    }

    #[test]
    fn delta_only_updates_build_the_streaming_cells() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(tx);
        let mut app = test_app();
        let mut partial = super_ai::AssistantMessage::empty("test", "test", "test");

        handle_session_event(
            &mut app,
            SessionEvent::Agent(Box::new(AgentEvent::MessageStart {
                message: AgentMessage::Assistant(partial.clone()),
            })),
            &mut file_search,
            &session,
        );
        for delta in ["hel", "lo"] {
            handle_session_event(
                &mut app,
                SessionEvent::Agent(Box::new(AgentEvent::MessageUpdate {
                    assistant_event: Box::new(AssistantEvent::TextDelta {
                        content_index: 0,
                        delta: delta.into(),
                    }),
                })),
                &mut file_search,
                &session,
            );
        }
        let _ = app.render(80, &session);
        assert_eq!(app.cell_render_cache.len(), 1);
        handle_session_event(
            &mut app,
            SessionEvent::Agent(Box::new(AgentEvent::MessageUpdate {
                assistant_event: Box::new(AssistantEvent::ThinkingDelta {
                    content_index: 1,
                    delta: "think".into(),
                }),
            })),
            &mut file_search,
            &session,
        );
        assert!(app.cell_render_cache.is_empty());
        partial.content = vec![ContentBlock::Text {
            text: "hello!".into(),
            text_signature: None,
        }];
        partial.stop_reason = StopReason::Stop;
        handle_session_event(
            &mut app,
            SessionEvent::Agent(Box::new(AgentEvent::MessageEnd {
                message: AgentMessage::Assistant(partial),
            })),
            &mut file_search,
            &session,
        );

        assert!(matches!(app.cells.first(), Some(Cell::Thinking(text)) if text == "think"));
        assert!(matches!(app.cells.get(1), Some(Cell::AssistantFinal(text)) if text == "hello!"));
    }

    #[test]
    fn verified_workflow_cancellation_is_shown_after_assistant_text() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(tx);
        let mut app = test_app();
        app.cells
            .push(Cell::AssistantFinal("the workflow completed".into()));

        handle_session_event(
            &mut app,
            SessionEvent::WorkflowOutcome {
                run: None,
                name: "audit".into(),
                status: super_coding::WorkflowTurnStatus::Cancelled,
            },
            &mut file_search,
            &session,
        );
        handle_session_event(
            &mut app,
            SessionEvent::Agent(Box::new(AgentEvent::AgentEnd {
                messages: Vec::new(),
            })),
            &mut file_search,
            &session,
        );

        assert!(matches!(
            app.cells.last(),
            Some(Cell::Notice(text))
                if text == "verified workflow `audit` was cancelled. No agents ran"
        ));
    }

    #[test]
    fn jev_reasoning_change_uses_the_matching_input_border_color() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(tx);
        let mut app = test_app();

        handle_session_event(
            &mut app,
            SessionEvent::ReasoningEffortChanged {
                level: ThinkingLevel::High,
                generations: 5,
            },
            &mut file_search,
            &session,
        );

        assert!(matches!(
            app.cells.last(),
            Some(Cell::ReasoningEffort {
                level: ThinkingLevel::High,
                generations: 5
            })
        ));
        let expected = app.theme.fg(
            thinking_color_token(ThinkingLevel::High),
            "◆ Jev changed reasoning to high for 5 generations",
        );
        assert!(app.render(80, &session).contains(&expected));
    }

    #[test]
    fn jev_reasoning_fallback_is_visible_in_the_conversation() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut file_search = FileSearchService::new(tx);
        let mut app = test_app();

        handle_session_event(
            &mut app,
            SessionEvent::ReasoningEffortFallback {
                level: ThinkingLevel::Medium,
                reason: "request timed out".into(),
            },
            &mut file_search,
            &session,
        );

        assert!(matches!(
            app.cells.last(),
            Some(Cell::Error(text))
                if text == "Jev could not select reasoning: request timed out. Using saved effort medium"
        ));
        assert!(
            app.render(120, &session)
                .iter()
                .any(|line| line.contains("Using saved effort medium"))
        );
    }

    #[test]
    fn command_menu_includes_templates_and_skills() {
        let templates = vec![super_coding::prompts::PromptTemplate {
            name: "review".to_string(),
            description: "Review this change".to_string(),
            argument_hint: None,
            body: "Review $@".to_string(),
            path: PathBuf::from("review.md"),
        }];
        let skills = vec![super_coding::skills::Skill {
            name: "release".to_string(),
            description: "Prepare a release".to_string(),
            file_path: PathBuf::from("release/SKILL.md"),
            disable_model_invocation: false,
        }];

        let labels: Vec<String> = command_items(&templates, &skills, &[])
            .0
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert!(labels.contains(&"review".to_string()));
        assert!(labels.contains(&"release".to_string()));
    }

    #[test]
    fn command_menu_includes_saved_workflows_without_shadowing_core_commands() {
        let workflows = vec![
            super_coding::workflows::SavedWorkflow {
                name: "audit-routes".into(),
                description: "Audit every route".into(),
                path: PathBuf::from("audit-routes.js"),
                from_project: true,
            },
            super_coding::workflows::SavedWorkflow {
                name: "workflow".into(),
                description: "Must not shadow /workflow".into(),
                path: PathBuf::from("workflow.js"),
                from_project: true,
            },
        ];
        let labels = command_items(&[], &[], &workflows)
            .0
            .into_iter()
            .map(|item| item.label)
            .collect::<Vec<_>>();

        assert!(labels.contains(&"audit-routes".to_string()));
        assert_eq!(
            labels
                .iter()
                .filter(|name| name.as_str() == "workflow")
                .count(),
            1
        );
    }

    #[test]
    fn workflow_keywords_match_only_complete_words_and_phrases() {
        for text in [
            "ultracode this audit",
            "Please USE A WORKFLOW for this",
            "run a workflow now",
            "do this as a workflow",
            "start a dynamic workflow",
        ] {
            assert!(workflow_trigger(text).is_some(), "{text}");
        }
        for text in [
            "myworkflow is a variable",
            "workflow_name is a setting",
            "src/workflows/run.rs",
            "mydynamic workflow label",
            "prefix_ultracode_suffix",
        ] {
            assert!(workflow_trigger(text).is_none(), "{text}");
        }
    }

    #[test]
    fn dollar_completion_opens_inline_and_preserves_prompt() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let skills = vec![super_coding::skills::Skill {
            name: "release".into(),
            description: "Prepare a release".into(),
            file_path: "release/SKILL.md".into(),
            disable_model_invocation: false,
        }];
        app.editor.set_text("hello $");
        sync_command_menu(&mut app, &session, &[], &skills, &[]);

        assert_eq!(
            app.command_menu
                .as_mut()
                .and_then(|menu| menu.list.current())
                .map(|item| item.label.as_str()),
            Some("release")
        );
        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Enter)),
            Some(CommandMenuAction::Handled)
        );
        assert_eq!(app.editor.text(), "hello $release ");
    }

    #[test]
    fn slash_skill_completion_uses_direct_name_and_allows_a_chain() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let skills = vec![
            super_coding::skills::Skill {
                name: "review".into(),
                description: "Review code".into(),
                file_path: "review/SKILL.md".into(),
                disable_model_invocation: false,
            },
            super_coding::skills::Skill {
                name: "tests".into(),
                description: "Test code".into(),
                file_path: "tests/SKILL.md".into(),
                disable_model_invocation: false,
            },
        ];
        app.editor.set_text("/rev");
        sync_command_menu(&mut app, &session, &[], &skills, &[]);
        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Enter)),
            Some(CommandMenuAction::Handled)
        );
        assert_eq!(app.editor.text(), "/review ");

        app.editor.insert("/te");
        sync_command_menu(&mut app, &session, &[], &skills, &[]);
        assert_eq!(
            handle_command_menu_key(&mut app, &key(Key::Tab)),
            Some(CommandMenuAction::Handled)
        );
        assert_eq!(app.editor.text(), "/review /tests ");
    }

    #[test]
    fn skill_preparation_hides_bodies_from_display_and_expands_pastes() {
        let dir = tempfile::tempdir().unwrap();
        let review_path = dir.path().join("review.md");
        let tests_path = dir.path().join("tests.md");
        std::fs::write(&review_path, "PRIVATE REVIEW BODY").unwrap();
        std::fs::write(&tests_path, "PRIVATE TEST BODY").unwrap();
        let mut resources = test_resources();
        resources.skills = vec![
            super_coding::skills::Skill {
                name: "review".into(),
                description: "Review code".into(),
                file_path: review_path,
                disable_model_invocation: false,
            },
            super_coding::skills::Skill {
                name: "tests".into(),
                description: "Test code".into(),
                file_path: tests_path,
                disable_model_invocation: false,
            },
        ];
        let mut editor = Editor::new(Theme::dark());
        editor.insert("$review /tests ");
        editor.paste("line one\nline two");
        let submission = editor.take_submission();

        // The terminal says that it is a skill command and hands on the
        // input with its paste, unexpanded: the session writes the skills
        // into the conversation.
        let model_text = prepare_skill_input(&submission, &resources)
            .unwrap()
            .expect("skill invocation");

        assert_eq!(
            submission.display_text,
            "$review /tests [Pasted text #1 17 chars]"
        );
        assert!(!submission.display_text.contains("PRIVATE"));
        assert!(!model_text.contains("PRIVATE"));
        assert!(model_text.starts_with("$review /tests "));
        assert!(model_text.contains("line one\nline two"));

        let inline = EditorSubmission {
            display_text: "please inspect this $review".into(),
            text: "please inspect this $review".into(),
        };
        let inline_model_text = prepare_skill_input(&inline, &resources)
            .unwrap()
            .expect("inline skill invocation");
        assert_eq!(inline_model_text, "please inspect this $review");

        // What the session makes of it: the skills for the model, and what
        // the user saw for every client.
        let stored = stored_user_text(&submission.display_text, &model_text);
        assert_eq!(visible_user_text(&stored), submission.display_text);
        let (display, text) = super_coding::user_text::split_display(&stored);
        let message = super_coding::skills::typed_command(
            &display.unwrap(),
            text,
            Vec::new(),
            &resources.skills,
            true,
        )
        .unwrap()
        .expect("a skill command");
        assert_eq!(
            super_coding::shown_user_text(&message),
            submission.display_text
        );
        let for_the_model = message.content.as_text();
        assert!(for_the_model.contains("PRIVATE REVIEW BODY"));
        assert!(for_the_model.contains("PRIVATE TEST BODY"));
        assert!(for_the_model.contains("<command-name>/review</command-name>"));
        assert!(for_the_model.contains("line one\nline two"));

        // A skill whose file is gone is told before anything is sent.
        std::fs::remove_file(&resources.skills[1].file_path).unwrap();
        assert!(prepare_skill_input(&submission, &resources).is_err());
    }

    #[test]
    fn slash_command_and_template_names_take_priority_over_skills() {
        let mut resources = test_resources();
        resources.skills = vec![
            super_coding::skills::Skill {
                name: "model".into(),
                description: "Conflicting skill".into(),
                file_path: "model/SKILL.md".into(),
                disable_model_invocation: false,
            },
            super_coding::skills::Skill {
                name: "review".into(),
                description: "Conflicting template skill".into(),
                file_path: "review/SKILL.md".into(),
                disable_model_invocation: false,
            },
        ];
        resources
            .prompt_templates
            .push(super_coding::prompts::PromptTemplate {
                name: "review".into(),
                description: String::new(),
                argument_hint: None,
                body: "template".into(),
                path: "review.md".into(),
            });

        let names = slash_invocable_skills(&resources)
            .into_iter()
            .map(|skill| skill.name)
            .collect::<Vec<_>>();
        assert!(!names.contains(&"model".to_string()));
        assert!(!names.contains(&"review".to_string()));
    }

    #[test]
    fn path_commands_accept_quoted_paths() {
        assert_eq!(
            parse_path_argument("\"folder with spaces/session.jsonl\" ignored"),
            Some("folder with spaces/session.jsonl".into())
        );
        assert_eq!(
            parse_path_argument("folder/session.jsonl ignored"),
            Some("folder/session.jsonl".into())
        );
    }

    #[test]
    fn accounts_commands_open_pickers_instead_of_usage_errors() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(
            std::path::Path::new("/tmp/project"),
        ));
        let mut resources = test_resources();
        let picker = |app: &App| match app.picker.as_ref().map(|picker| &picker.kind) {
            Some(PickerKind::AccountProviders(providers, action)) => {
                Some((providers.clone(), *action))
            }
            _ => None,
        };

        for command in ["accounts", "accounts list"] {
            run_command_for_test(&mut app, &session, &mut resources, command);
            let (providers, action) = picker(&app).expect("provider picker");
            assert_eq!(action, AccountAction::Manage);
            for featured in FEATURED_ACCOUNT_PROVIDERS {
                assert!(providers.iter().any(|provider| provider == featured));
            }
        }

        // A missing or unknown provider opens the picker filtered by the text.
        run_command_for_test(&mut app, &session, &mut resources, "accounts add codex");
        assert_eq!(picker(&app).unwrap().1, AccountAction::Add);
        assert_eq!(app.picker.as_ref().unwrap().list.filter, "codex");
        assert!(app.pending_account_add.is_none());

        // Selecting a provider in manage mode lists its accounts with an add row.
        let providers = {
            run_command_for_test(&mut app, &session, &mut resources, "accounts");
            picker(&app).unwrap().0
        };
        let index = providers.iter().position(|p| p == "meta").unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let kind = app.picker.take().unwrap().kind;
        apply_picker_selection(
            &mut app,
            &session,
            PickerSelection {
                kind,
                value: index,
                filter: String::new(),
            },
            false,
            &mut resources,
            &tx,
        );
        let picker = app.picker.as_ref().expect("accounts picker");
        assert!(
            matches!(&picker.kind, PickerKind::Accounts(provider, AccountAction::Manage) if provider == "meta")
        );
        assert!(
            picker
                .list
                .items
                .iter()
                .any(|item| item.value == ADD_ACCOUNT)
        );
    }

    #[test]
    fn account_helpers_resolve_providers_and_format_cooldowns() {
        assert_eq!(account_provider("openai-codex"), Some("openai-codex"));
        assert_eq!(account_provider("codex"), None);
        assert_eq!(format_duration_secs(42), "42s");
        assert_eq!(format_duration_secs(900), "15m");
        assert_eq!(format_duration_secs(7980), "2h13m");
        assert_eq!(format_duration_secs(7200), "2h");
    }

    #[test]
    fn adding_an_account_offers_only_per_account_login_methods() {
        let mut app = test_app();
        app.pending_account_add = Some(("google-vertex".into(), None));
        open_login_methods_picker(&mut app, "google-vertex");
        let Some(Picker {
            kind: PickerKind::LoginMethods(_, choices),
            ..
        }) = app.picker.as_ref()
        else {
            panic!("login methods picker");
        };
        assert!(!choices.iter().any(|choice| matches!(
            choice,
            LoginChoice::Method(super_ai::auth::LoginMethod::GoogleApplicationDefault)
        )));
        assert!(choices.iter().any(|choice| matches!(
            choice,
            LoginChoice::Method(super_ai::auth::LoginMethod::ApiKey)
        )));
    }

    #[test]
    fn pending_account_add_is_consumed_by_a_failed_login_for_that_provider() {
        let mut app = test_app();
        app.pending_account_add = Some(("openai-codex".into(), None));
        complete_account_add(&mut app, "anthropic", false);
        assert!(app.pending_account_add.is_some());
        complete_account_add(&mut app, "openai-codex", false);
        assert!(app.pending_account_add.is_none());
    }

    #[test]
    fn login_without_provider_opens_complete_provider_selector() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(
            std::path::Path::new("/tmp/project"),
        ));
        let mut resources = test_resources();

        run_command_for_test(&mut app, &session, &mut resources, "login");
        let Some(Picker {
            kind: PickerKind::LoginProviders(providers),
            ..
        }) = app.picker.as_ref()
        else {
            panic!("login picker");
        };
        assert!(providers.contains(&"openai-codex".to_string()));
        assert!(providers.contains(&"anthropic".to_string()));
        assert!(providers.contains(&"typesafe".to_string()));
        assert!(providers.contains(&"llama.cpp".to_string()));
    }

    #[test]
    fn openai_login_offers_subscription_and_api_key() {
        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(
            std::path::Path::new("/tmp/project"),
        ));
        let mut resources = test_resources();

        run_command_for_test(&mut app, &session, &mut resources, "login openai");
        let Some(Picker {
            kind: PickerKind::LoginMethods(provider, choices),
            ..
        }) = app.picker.as_ref()
        else {
            panic!("login method picker");
        };
        assert_eq!(provider, "openai");
        assert!(matches!(
            choices.first(),
            Some(LoginChoice::Method(
                super_ai::auth::LoginMethod::BrowserOAuth
            ))
        ));
        assert!(choices.iter().any(|choice| matches!(
            choice,
            LoginChoice::Method(super_ai::auth::LoginMethod::ApiKey)
        )));
    }

    #[test]
    fn export_jsonl_and_import_switch_active_session() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut manager =
            super_coding::SessionManager::create(&cwd, Some(temp.path().join("sessions"))).unwrap();
        manager
            .append_message(AgentMessage::user("portable"))
            .unwrap();
        let expected_id = manager.session_id().to_string();
        let session = test_session(manager);
        let mut app = test_app();
        let mut resources = test_resources();
        let exported = temp.path().join("exported.jsonl");

        run_command_for_test(
            &mut app,
            &session,
            &mut resources,
            &format!("export {}", exported.display()),
        );
        assert!(exported.is_file());

        let replacement = session.manager.lock().unwrap().create_sibling().unwrap();
        session.replace_manager(replacement);
        assert_ne!(session.manager.lock().unwrap().session_id(), expected_id);
        run_command_for_test(
            &mut app,
            &session,
            &mut resources,
            &format!("import {}", exported.display()),
        );
        let mut picker = app.picker.take().expect("import confirmation");
        let value = picker.list.current().unwrap().value;
        let (tx, _rx) = mpsc::unbounded_channel();
        apply_picker_selection(
            &mut app,
            &session,
            PickerSelection {
                kind: picker.kind,
                value,
                filter: String::new(),
            },
            false,
            &mut resources,
            &tx,
        );
        let manager = session.manager.lock().unwrap();
        assert_ne!(manager.session_id(), expected_id);
        assert_ne!(manager.session_file(), Some(exported.as_path()));
        let messages = manager.build_session_context().messages;
        assert!(matches!(
            messages.first(),
            Some(AgentMessage::User(user)) if user.content.as_text() == "portable"
        ));
    }

    #[test]
    fn expands_native_home_paths_and_keeps_literal_names() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_user_path("~"), home);
        assert_eq!(
            expand_user_path("~/sessions with spaces"),
            home.join("sessions with spaces")
        );
        if cfg!(windows) {
            assert_eq!(
                expand_user_path("~\\sessions with spaces"),
                home.join("sessions with spaces")
            );
        }
        assert_eq!(expand_user_path("~alice"), PathBuf::from("~alice"));
    }

    #[test]
    #[ignore = "release-mode performance benchmark"]
    fn benchmark_performance_transcript_and_context() {
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        let mut app = test_app();
        let paragraph = "A deterministic assistant paragraph has **styled text**, a source/path.rs name, and enough words to wrap across terminal rows.";
        for index in 0..360 {
            app.cells.push(Cell::AssistantFinal(format!(
                "## Result {index}\n\n{paragraph}\n\n{paragraph}"
            )));
        }
        let rendered_rows = app.render(100, &session).len();
        super_bench::measure(
            "app_transcript_full",
            11,
            2,
            &format!("{rendered_rows}_logical_rows"),
            || app.render(100, &session).len(),
        );

        app.working = true;
        super_bench::measure(
            "app_spinner_full",
            11,
            2,
            &format!("{rendered_rows}_logical_rows_spinner_only"),
            || {
                app.spinner_frame = app.spinner_frame.wrapping_add(1);
                app.render(100, &session).len()
            },
        );

        let mut manager = super_coding::SessionManager::in_memory(Path::new("/synthetic"));
        let message = "context accounting benchmark text ".repeat(120);
        for index in 0..225 {
            manager
                .append_message(AgentMessage::user(format!("{index}: {message}")))
                .unwrap();
        }
        let context_session = test_session(manager);
        super_bench::measure(
            "session_context_usage_225",
            15,
            20,
            "225_messages_approximately_900kb",
            || context_session.context_usage(),
        );
    }

    #[tokio::test]
    async fn shell_command_merges_output_and_keeps_context_mode() {
        let temp = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let result = run_shell_command(
            Some("sh"),
            "printf stdout; printf stderr >&2; exit 7",
            temp.path(),
            true,
            &cancel,
            &tx,
        )
        .await
        .unwrap();

        assert!(result.output.contains("stdout"));
        assert!(result.output.contains("stderr"));
        assert_eq!(result.exit_code, Some(7));
        assert!(result.exclude_from_context);
        assert!(!result.cancelled);
    }

    #[test]
    fn iterative_job_arguments_accept_optional_count_or_interval() {
        use super_coding::iterative::JobKind;

        assert_eq!(
            parse_job_request(JobKind::Loop, "fix the parser --iterations 7").unwrap(),
            JobRequest {
                goal: "fix the parser".into(),
                limit: Some(7),
                interval: None,
            }
        );
        assert_eq!(
            parse_job_request(JobKind::Loop, "2d4h measure startup time").unwrap(),
            JobRequest {
                goal: "measure startup time".into(),
                limit: None,
                interval: Some(Duration::from_secs(2 * 86_400 + 4 * 3_600)),
            }
        );
        assert_eq!(
            parse_job_request(JobKind::Autoresearch, "measure startup time").unwrap(),
            JobRequest {
                goal: "measure startup time".into(),
                limit: None,
                interval: None,
            }
        );
        assert!(parse_job_request(JobKind::Loop, "fix it --iterations 0").is_err());
        assert!(parse_job_request(JobKind::Loop, "--iterations 4").is_err());
        assert!(parse_job_request(JobKind::Loop, "15m fix it --iterations 4").is_err());
        assert!(parse_job_request(JobKind::Autoresearch, "15m fix it").is_err());
        assert!(parse_job_request(JobKind::Loop, "0s fix it").is_err());
        assert!(parse_job_request(JobKind::Loop, "2h30wat fix it").is_err());
    }

    #[test]
    fn only_a_loop_without_an_interval_in_the_advanced_mode_is_self_paced() {
        use super_coding::iterative::JobKind;
        use super_coding::settings::Mode;

        let request = |kind, arguments| parse_job_request(kind, arguments).unwrap();
        let plain = request(JobKind::Loop, "fix the parser");
        let capped = request(JobKind::Loop, "fix the parser --iterations 7");
        let every = request(JobKind::Loop, "15m fix the parser");
        let research = request(JobKind::Autoresearch, "make it faster");
        assert!(self_paced(JobKind::Loop, &plain, Mode::Advanced));
        assert!(self_paced(JobKind::Loop, &capped, Mode::Advanced));
        // With an interval, in the basic mode and for autoresearch it stays
        // the loop in a new session.
        assert!(!self_paced(JobKind::Loop, &every, Mode::Advanced));
        assert!(!self_paced(JobKind::Loop, &plain, Mode::Basic));
        assert!(!self_paced(JobKind::Loop, &capped, Mode::Basic));
        assert!(!self_paced(
            JobKind::Autoresearch,
            &research,
            Mode::Advanced
        ));
    }

    #[tokio::test]
    async fn the_loop_command_starts_a_self_paced_loop_in_the_advanced_mode_only() {
        use super_coding::iterative::JobKind;

        let mut app = test_app();
        let session = test_session(super_coding::SessionManager::in_memory(Path::new(
            "/synthetic",
        )));
        // Every request is answered at once, so no turn reaches a provider.
        session.set_stream_fn(Some(Arc::new(|_, _, _| {
            let mut message = super_ai::AssistantMessage::empty("fake", "fake", "fake");
            message
                .content
                .push(ContentBlock::text("done [goal-complete]"));
            message.stop_reason = StopReason::Stop;
            let (sink, stream) = super_ai::EventStream::channel();
            sink.send(super_ai::AssistantEvent::Start {
                partial: message.clone(),
            });
            sink.done(message);
            stream
        })));
        start_or_open_job(&mut app, &session, JobKind::Loop, "tidy the docs");
        let runtime = session.iterative_jobs().unwrap();
        let job = runtime.latest().unwrap();
        assert!(job.is_self_paced());
        assert_eq!(job.snapshot().limit, Some(100));
        let Some(Cell::Notice(notice)) = app.cells.last() else {
            panic!("expected a notice");
        };
        let notice = notice.clone();
        assert!(
            notice.starts_with("started loop job #1 in session ")
                && notice.ends_with(" · up to 100 iterations · /jobs opens the job view"),
            "{notice}"
        );
        job.stop();

        let mut basic = session.settings();
        basic.mode = super_coding::settings::Mode::Basic;
        session.update_settings(basic);
        start_or_open_job(&mut app, &session, JobKind::Loop, "tidy the docs");
        let child_loop = runtime.latest().unwrap();
        assert!(!child_loop.is_self_paced());
        child_loop.stop();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_command_can_be_cancelled() {
        let temp = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let future = run_shell_command(
            Some("sh"),
            "printf started; sleep 30",
            temp.path(),
            false,
            &cancel,
            &tx,
        );
        tokio::pin!(future);
        tokio::select! {
            result = &mut future => panic!("shell ended before cancellation: {result:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => cancel.cancel(),
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), future)
            .await
            .expect("cancelled shell must stop")
            .unwrap();
        assert!(result.cancelled);
    }
}
#[test]
fn startup_editor_keeps_draft_until_setup_is_ready() {
    let mut editor = Editor::new(Theme::dark());
    assert_eq!(
        handle_startup_input(&mut editor, &InputEvent::Paste("fix tests".into())),
        StartupInput::Continue
    );
    assert_eq!(editor.text(), "fix tests");
    assert_eq!(
        handle_startup_input(
            &mut editor,
            &InputEvent::Key(KeyEvent {
                key: Key::Enter,
                ctrl: false,
                alt: false,
                shift: false,
            })
        ),
        StartupInput::Submit
    );
    assert_eq!(editor.text(), "fix tests");
}
