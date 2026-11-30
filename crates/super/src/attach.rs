//! `super` attached to the SUPER daemon.
//!
//! Signed in to the platform, with a daemon running or registered to start
//! on demand, a plain `super` in a terminal does not run the engine itself:
//! it attaches to the daemon's session for the current directory, so the
//! session is the one the apps see and it keeps running after the terminal
//! closes. Without an account, without a daemon, with `--no-remote` or
//! `daemon.attach: false`, `super` runs in-process exactly as before.
//!
//! In a terminal the full TUI runs against the daemon's session (see
//! `modes::interactive::run_attached`). With piped input or output the front
//! end here is line based: it streams the reply, names each tool call, asks
//! approvals as numbered choices and sends each line as a prompt (a steer
//! while the session works). `/sessions` switches what it shows, also to a
//! session on another machine through the platform ([`crate::session_link`]);
//! the full TUI continues here when it switches to one.

use crate::args::Args;
use crate::modes::interactive::tool_title;
use crate::session_link::Link;
use anyhow::Result;
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{IsTerminal as _, Write as _};
use std::path::Path;
use super_coding::Settings;
use super_daemon::client::{
    Attached, ClientError, ClientEvent, ClientInfo, DaemonClient, NewSession,
};
use super_sdk::daemon::{ClientKind, DaemonEvent, SessionSummary};
use super_sdk::protocol::{Command, StreamingBehavior};
use tokio::io::AsyncBufReadExt as _;
use tokio::sync::mpsc::UnboundedReceiver;

/// Whether this invocation goes to the daemon. Only a plain interactive
/// `super` does: options that shape how the engine is built (tools, skills,
/// prompts, trust, themes, another session directory) and modes other than
/// the terminal keep running in-process, where they mean what they always
/// meant.
pub fn wanted(args: &Args, settings: &Settings, signed_in: bool) -> bool {
    let terminal_mode = args.command.is_none()
        && args.mode.is_none()
        && !args.print
        && args.rpc_listen.is_none()
        && args.export.is_none()
        && args.list_models.is_none();
    let engine_options = args.resume
        || args.fork.is_some()
        || args.api_key.is_some()
        || args.models.is_some()
        || args.session_dir.is_some()
        || args.experimental_context_file
        || args.tools.is_some()
        || args.exclude_tools.is_some()
        || args.no_tools
        || !args.skills.is_empty()
        || args.no_skills
        || !args.prompt_templates.is_empty()
        || args.no_prompt_templates
        || !args.themes.is_empty()
        || args.no_themes
        || args.no_context_files
        || args.system_prompt.is_some()
        || args.append_system_prompt.is_some()
        || args.approve
        || args.no_approve;
    // Model options configure a new session; they do not apply to one that
    // is resumed, so that combination stays in-process too.
    let resumes_with_new_options =
        (args.continue_recent || args.session.is_some()) && configures_new_session(args);
    let opted_out = args.no_remote
        || args.no_session
        || !settings.remote.is_enabled()
        || !settings.daemon.attach_enabled();
    terminal_mode && signed_in && !(engine_options || resumes_with_new_options || opted_out)
}

fn configures_new_session(args: &Args) -> bool {
    args.model.is_some()
        || args.provider.is_some()
        || args.thinking.is_some()
        || args.name.is_some()
}

/// The session to attach to without creating one: `--continue` takes the
/// newest session in the directory, hosted or stored; a plain `super` joins
/// the newest one the daemon is running there. `None` creates a session.
fn existing_session(args: &Args, sessions: &[SessionSummary]) -> Option<String> {
    if args.continue_recent {
        return sessions.first().map(|session| session.session_id.clone());
    }
    if configures_new_session(args) {
        return None;
    }
    sessions
        .iter()
        .find(|session| session.hosted)
        .map(|session| session.session_id.clone())
}

/// What this invocation does after looking for the daemon.
pub enum Outcome {
    /// Run the engine in this process, exactly as without a daemon.
    InProcess,
    /// The line-based front end ran (or the daemon refused); exit with this.
    Exit(i32),
    /// Run the full TUI on the attached session.
    Tui(Box<Target>),
}

/// A connection attached to the session the TUI shows.
pub struct Target {
    pub client: DaemonClient,
    pub events: UnboundedReceiver<ClientEvent>,
    pub attached: Attached,
    pub info: ClientInfo,
}

/// What a failed connection means for this invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectFailure {
    /// No daemon and none to start: run in-process, saying why only with
    /// `--verbose`, as `super` without a daemon always did.
    Quiet(String),
    /// Something unexpected: run in-process with a warning.
    Warn(String),
    /// The daemon speaks another protocol: stop with the update hint.
    Stop(String),
}

pub fn connect_failure(error: &ClientError) -> ConnectFailure {
    match error {
        ClientError::Skew(skew) => ConnectFailure::Stop(skew.to_string()),
        ClientError::NotRunning { .. } | ClientError::Unavailable(_) => {
            ConnectFailure::Quiet(error.to_string())
        }
        other => ConnectFailure::Warn(other.to_string()),
    }
}

/// The name this terminal gives the daemon: what the apps and other
/// terminals see as the origin of its commands and approvals, such as
/// `Terminal (ttys003)`, so two terminals on one machine tell apart.
pub fn client_name() -> String {
    // SAFETY: ttyname has no preconditions; the string it returns lives in
    // a static buffer that is copied before anything else calls it.
    let tty = unsafe {
        let name = libc::ttyname(libc::STDIN_FILENO);
        (!name.is_null()).then(|| {
            std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned()
        })
    };
    terminal_name(tty.as_deref())
}

fn terminal_name(tty: Option<&str>) -> String {
    match tty.map(|tty| tty.trim_start_matches("/dev/")) {
        Some(tty) if !tty.is_empty() => format!("Terminal ({tty})"),
        _ => "Terminal".to_string(),
    }
}

/// Look for the daemon and attach. Signed out, opted out, or with no daemon
/// to talk to, the answer is [`Outcome::InProcess`].
pub async fn try_run(args: &Args) -> Result<Outcome> {
    let cwd = std::env::current_dir()?;
    let settings = Settings::load(&cwd, false);
    if !wanted(args, &settings, crate::remote::signed_in()) {
        return Ok(Outcome::InProcess);
    }
    let full_screen = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    // `@file` arguments are sent with the file's contents and shown as typed.
    let initial = if full_screen {
        None
    } else {
        crate::setup::initial_message(args, &cwd)?.map(|message| (args.messages.join(" "), message))
    };
    // The full-screen TUI stops a background task in `/tasks`, so its
    // interrupt spares them; the line-based front end has no such view.
    let info = ClientInfo::new(ClientKind::Tui, client_name()).with_task_controls(full_screen);
    let mut client = match DaemonClient::connect_or_start(&info).await {
        Ok(client) => client,
        Err(error) => match connect_failure(&error) {
            ConnectFailure::Stop(message) => {
                eprintln!("error: {message}");
                eprintln!("`super --no-remote` runs without the daemon until then.");
                return Ok(Outcome::Exit(2));
            }
            ConnectFailure::Quiet(message) => {
                if args.verbose {
                    eprintln!("{message}; running in this process");
                }
                return Ok(Outcome::InProcess);
            }
            ConnectFailure::Warn(message) => {
                eprintln!("warning: {message}; running in this process");
                return Ok(Outcome::InProcess);
            }
        },
    };
    let Some(events) = client.take_events() else {
        return Ok(Outcome::InProcess);
    };
    let attached = match choose_and_attach(&client, args, &cwd).await {
        Ok(attached) => attached,
        Err(error) => {
            eprintln!(
                "warning: could not attach through the SUPER daemon: {error}; running in this process"
            );
            return Ok(Outcome::InProcess);
        }
    };
    if full_screen {
        return Ok(Outcome::Tui(Box::new(Target {
            client,
            events,
            attached,
            info,
        })));
    }
    // Tool names that are no tool's, as every other way to start says.
    for warning in crate::setup::tool_name_warnings_in(args, &cwd) {
        eprintln!("warning: {warning}");
    }
    let input: Input = Box::new(tokio::io::BufReader::new(tokio::io::stdin()));
    run(
        Link::local(client, events),
        attached.session,
        initial,
        input,
    )
    .await
    .map(Outcome::Exit)
}

/// Lines typed into the line-based front end.
pub(crate) type Input = Box<dyn tokio::io::AsyncBufRead + Unpin + Send>;

/// What `/sessions` in the full-screen TUI switched to: the link showing the
/// session picked.
pub(crate) struct Continuation {
    pub link: Link,
    pub session: SessionSummary,
}

/// Carry on line based after the full-screen TUI switched to a session on
/// another machine, which only this front end shows, with that session's
/// header and last messages.
pub(crate) async fn run_continued(continuation: Continuation, input: Input) -> Result<i32> {
    let Continuation { link, session } = continuation;
    run(link, session, None, input).await
}

async fn choose_and_attach(
    client: &DaemonClient,
    args: &Args,
    cwd: &Path,
) -> Result<Attached, ClientError> {
    let existing = match &args.session {
        // A partial id names whichever session it starts; the daemon wants
        // the whole id for one it hosts.
        Some(reference) => {
            let id = session_reference(reference);
            let sessions = client.list_sessions(None).await?;
            Some(
                sessions
                    .into_iter()
                    .find(|session| session.session_id.starts_with(&id))
                    .map(|session| session.session_id)
                    .unwrap_or(id),
            )
        }
        None => existing_session(args, &client.list_sessions(Some(cwd)).await?),
    };
    let session_id = match existing {
        Some(id) => id,
        None => {
            client
                .create_session(NewSession {
                    cwd: cwd.to_path_buf(),
                    model: args.model.clone(),
                    provider: args.provider.clone(),
                    thinking_level: args.thinking.clone(),
                    name: args.name.clone(),
                })
                .await?
                .session_id
        }
    };
    client.attach(&session_id).await
}

/// `--session` takes a file or a (partial) id; the daemon wants the id.
fn session_reference(reference: &str) -> String {
    let path = Path::new(reference);
    if path.is_file()
        && let Ok(manager) = super_coding::SessionManager::open(path)
    {
        return manager.session_id().to_string();
    }
    reference.to_string()
}

/// An approval waiting for a numbered answer.
struct OpenApproval {
    id: String,
    choices: Vec<(String, String)>,
}

struct Screen {
    color: bool,
    interactive: bool,
    /// The reply is streaming mid-line.
    mid_line: bool,
    /// The cursor waits after `› `; output starts on the next line.
    at_prompt: bool,
}

impl Screen {
    fn dim(&self, text: &str) -> String {
        if self.color {
            format!("\x1b[2m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn line(&mut self, text: &str) {
        let mut out = std::io::stdout().lock();
        if self.mid_line || self.at_prompt {
            let _ = writeln!(out);
            self.mid_line = false;
            self.at_prompt = false;
        }
        let _ = writeln!(out, "{text}");
        let _ = out.flush();
    }

    fn meta(&mut self, text: &str) {
        let text = self.dim(text);
        self.line(&text);
    }

    fn stream(&mut self, delta: &str) {
        let mut out = std::io::stdout().lock();
        if self.at_prompt {
            let _ = writeln!(out);
            self.at_prompt = false;
        }
        let _ = write!(out, "{delta}");
        let _ = out.flush();
        self.mid_line = !delta.ends_with('\n');
    }

    fn end_reply(&mut self) {
        if self.mid_line || self.at_prompt {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out);
            let _ = out.flush();
            self.mid_line = false;
            self.at_prompt = false;
        }
    }

    fn prompt(&mut self) {
        if self.interactive && !self.at_prompt {
            self.end_reply();
            let mut out = std::io::stdout().lock();
            let _ = write!(out, "› ");
            let _ = out.flush();
            self.at_prompt = true;
        }
    }

    /// The user pressed enter: the terminal moved to the next line.
    fn entered(&mut self) {
        self.at_prompt = false;
    }
}

const HELP: &str = "enter sends (a steer while it works) · ctrl+c aborts the turn, or when idle stops the background tasks or, with none running, detaches · /detach or ctrl+d leaves it running · /stop stops the session · /sessions switches";

/// How many of the tasks in a `get_tasks` answer run.
fn running_tasks(data: Option<&Value>) -> usize {
    data.and_then(|data| data["tasks"].as_array())
        .map_or(0, |tasks| {
            tasks
                .iter()
                .filter(|task| task["status"] == "running")
                .count()
        })
}

/// Introduce the session shown: a header line, the help when `help`, and
/// its last messages. Returns whether it is working.
async fn show_session(
    link: &Link,
    session: &SessionSummary,
    screen: &mut Screen,
    help: bool,
    approval: &mut Option<OpenApproval>,
) -> bool {
    let mut header = format!(
        "attached to session {} in {} · {}",
        short_id(&session.session_id),
        session.cwd,
        link.describe()
    );
    if let Some(model) = &session.model {
        header.push_str(&format!(" · {model}"));
    }
    screen.meta(&header);
    if help && screen.interactive {
        screen.meta(HELP);
    }
    let mut working = false;
    if let Ok(Some(state)) = link.execute_ok(Command::GetState {}).await {
        working = state["isStreaming"].as_bool().unwrap_or(false);
    }
    if let Ok(Some(data)) = link.execute_ok(Command::GetMessages {}).await
        && let Some(messages) = data["messages"].as_array()
    {
        print_recent(screen, messages, 6);
    }
    // A question asked before this terminal came is asked here too.
    if let Ok(Some(data)) = link.execute_ok(Command::GetApprovals {}).await {
        for open in data["approvals"].as_array().into_iter().flatten() {
            show_open_approval(screen, open, Path::new(&session.cwd), approval);
        }
    }
    working
}

/// Show an approval that waited before this terminal attached (an entry of
/// `get_approvals`) as its `approval_request` event shows, so that a number
/// answers it.
fn show_open_approval(
    screen: &mut Screen,
    open: &Value,
    cwd: &Path,
    approval: &mut Option<OpenApproval>,
) {
    let mut event = open.clone();
    if let Value::Object(map) = &mut event {
        map.insert("type".into(), Value::from("approval_request"));
    }
    render(screen, &event, cwd, &mut VecDeque::new(), approval);
}

async fn run(
    mut link: Link,
    mut session: SessionSummary,
    initial: Option<(String, String)>,
    input: Input,
) -> Result<i32> {
    let interactive = std::io::stdin().is_terminal();
    let mut screen = Screen {
        color: std::io::stdout().is_terminal(),
        interactive,
        mid_line: false,
        at_prompt: false,
    };
    let mut approval: Option<OpenApproval> = None;
    let mut working = show_session(&link, &session, &mut screen, true, &mut approval).await;

    let mut own_prompts: VecDeque<String> = VecDeque::new();
    if let Some((shown, message)) = initial {
        screen.line(&format!("› {shown}"));
        send_prompt(&link, &mut screen, &mut own_prompts, message, working).await;
        working = true;
    } else if !working {
        screen.prompt();
    }

    let mut input = input.lines();
    let mut input_open = true;
    let code = loop {
        tokio::select! {
            line = input.next_line(), if input_open => {
                let line = match line {
                    Ok(Some(line)) => {
                        screen.entered();
                        line
                    }
                    Ok(None) | Err(_) => {
                        input_open = false;
                        // Piped input waits for the turn it started.
                        if interactive || !working {
                            break 0;
                        }
                        continue;
                    }
                };
                let text = line.trim().to_string();
                if text.is_empty() {
                    if !working {
                        screen.prompt();
                    }
                    continue;
                }
                if let Some(open) = &approval {
                    match pick_choice(&open.choices, &text) {
                        Some(choice) => {
                            let answer = link
                                .execute_ok(Command::AnswerApproval {
                                    approval_id: open.id.clone(),
                                    choice,
                                })
                                .await;
                            if let Err(error) = answer {
                                screen.meta(&format!("could not answer: {error}"));
                            }
                            approval = None;
                        }
                        None => screen.meta(&format!(
                            "answer with a number from 1 to {}",
                            open.choices.len()
                        )),
                    }
                    continue;
                }
                match text.as_str() {
                    "/detach" | "/exit" | "/quit" => break 0,
                    "/help" => {
                        screen.meta(HELP);
                        screen.prompt();
                    }
                    "/remote" | "/rc" | "/remote status" => {
                        screen.meta(&link.status(&session.session_id));
                        screen.prompt();
                    }
                    "/sessions" => {
                        screen.end_reply();
                        let picked = crate::sessions::pick_inline(
                            &mut link,
                            &session.session_id,
                            input.get_mut(),
                        )
                        .await;
                        match picked {
                            Ok(Some(next)) => {
                                session = next;
                                approval = None;
                                own_prompts.clear();
                                working = show_session(
                                    &link,
                                    &session,
                                    &mut screen,
                                    false,
                                    &mut approval,
                                )
                                .await;
                            }
                            Ok(None) => {}
                            Err(error) => screen.meta(&format!("/sessions: {error}")),
                        }
                        if !working {
                            screen.prompt();
                        }
                    }
                    "/abort" => {
                        let _ = link.execute(Command::Abort {}).await;
                    }
                    "/stop" => {
                        match link.stop_session(&session.session_id).await {
                            Ok(()) => screen.meta("stopped; the session can be resumed with `super -c`"),
                            Err(error) => screen.meta(&format!("could not stop: {error}")),
                        }
                        break 0;
                    }
                    _ => {
                        send_prompt(&link, &mut screen, &mut own_prompts, text, working).await;
                        working = true;
                    }
                }
            }
            event = link.recv() => {
                let Some(event) = event else {
                    screen.meta(if link.remote().is_some() {
                        "the session's events stopped coming through the platform"
                    } else {
                        "the SUPER daemon closed the connection"
                    });
                    break 1;
                };
                match event {
                    ClientEvent::Daemon(DaemonEvent::SessionEnded { session_id, reason })
                        if session_id == session.session_id =>
                    {
                        screen.meta(&format!(
                            "the session was unloaded ({}); `super -c` resumes it",
                            serde_json::to_value(reason)
                                .ok()
                                .and_then(|value| value.as_str().map(str::to_string))
                                .unwrap_or_default()
                        ));
                        break 0;
                    }
                    ClientEvent::Daemon(DaemonEvent::DaemonShutdown { .. }) => {
                        screen.meta("the SUPER daemon is shutting down");
                        break 0;
                    }
                    ClientEvent::Daemon(_) => {}
                    ClientEvent::Session(event) => {
                        let kind = event.event_type().to_string();
                        render(
                            &mut screen,
                            &event.0,
                            Path::new(&session.cwd),
                            &mut own_prompts,
                            &mut approval,
                        );
                        match kind.as_str() {
                            "agent_start" => working = true,
                            "agent_settled" => {
                                working = false;
                                if !input_open {
                                    break 0;
                                }
                                screen.prompt();
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                if working {
                    screen.meta("aborting");
                    let _ = link.execute(Command::Abort {}).await;
                } else {
                    // This front end has no stop control per task, so its
                    // interrupt stops the session's background tasks (the
                    // daemon's `abort` does that for it); with none running
                    // it detaches.
                    let tasks = link.execute_ok(Command::GetTasks {}).await.ok().flatten();
                    let running = running_tasks(tasks.as_ref());
                    if running == 0 {
                        break 0;
                    }
                    let _ = link.execute(Command::Abort {}).await;
                    screen.meta(&crate::task_ui::stopped_line(running));
                    screen.prompt();
                }
            }
        }
    };
    screen.end_reply();
    if !link.is_closed() {
        let remote = link.remote().is_some();
        link.detach().await;
        if code == 0 && remote {
            screen.meta(&format!(
                "detached from {}; it keeps running on its machine",
                short_id(&session.session_id)
            ));
        } else if code == 0 {
            screen.meta(&format!(
                "detached from {}; it keeps running in the SUPER daemon and `super` here attaches again",
                short_id(&session.session_id)
            ));
        }
    }
    Ok(code)
}

async fn send_prompt(
    link: &Link,
    screen: &mut Screen,
    own_prompts: &mut VecDeque<String>,
    message: String,
    working: bool,
) {
    own_prompts.push_back(message.clone());
    if own_prompts.len() > 16 {
        own_prompts.pop_front();
    }
    let command = Command::Prompt {
        message,
        images: Vec::new(),
        streaming_behavior: working.then_some(StreamingBehavior::Steer),
    };
    if let Err(error) = link.execute_ok(command).await {
        screen.meta(&format!("not sent: {error}"));
    }
}

/// Print one session event the way a reader wants to see it. `cwd` is the
/// session's folder, which tool calls name their files relative to.
fn render(
    screen: &mut Screen,
    event: &Value,
    cwd: &Path,
    own_prompts: &mut VecDeque<String>,
    approval: &mut Option<OpenApproval>,
) {
    match event["type"].as_str().unwrap_or("") {
        "message_update" => {
            let delta = &event["assistantMessageEvent"];
            if delta["type"] == "text_delta"
                && let Some(text) = delta["delta"].as_str()
            {
                screen.stream(text);
            }
        }
        "message_start" if event["message"]["role"] == "user" => {
            let text = message_text(&event["message"]);
            // What this terminal typed is on screen already.
            if let Some(position) = own_prompts.iter().position(|sent| *sent == text) {
                own_prompts.remove(position);
            } else if !text.is_empty() {
                screen.line(&format!("› {text}"));
            }
        }
        // A task's notice, a monitor's event, an agent's message, a wake-up
        // or a loop's round: one line, as the full-screen terminal shows it.
        "message_end" if event["message"]["role"] == "custom" => {
            if let Some(line) = background_text(&event["message"]) {
                screen.meta(&line);
            }
        }
        "message_end" if event["message"]["role"] == "assistant" => {
            screen.end_reply();
            if event["message"]["stopReason"] == "error" {
                let error = event["message"]["errorMessage"]
                    .as_str()
                    .unwrap_or("the model request failed");
                screen.line(&format!("error: {error}"));
            }
        }
        "tool_execution_start" => {
            let name = event["toolName"].as_str().unwrap_or("tool");
            screen.meta(&format!("• {}", tool_title(name, &event["args"], cwd)));
        }
        "tool_execution_end" if event["isError"] == true => {
            let name = event["toolName"].as_str().unwrap_or("tool");
            screen.meta(&format!("  {name} failed"));
        }
        "approval_request" => {
            let choices: Vec<(String, String)> = event["choices"]
                .as_array()
                .map(|choices| {
                    choices
                        .iter()
                        .filter_map(|choice| {
                            Some((
                                choice["id"].as_str()?.to_string(),
                                choice["label"]
                                    .as_str()
                                    .or_else(|| choice["id"].as_str())?
                                    .to_string(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            screen.line(&format!(
                "? {}",
                event["title"].as_str().unwrap_or("approval needed")
            ));
            if let Some(detail) = event["detail"].as_str() {
                screen.meta(detail);
            }
            let listed: Vec<String> = choices
                .iter()
                .enumerate()
                .map(|(index, (_, label))| format!("{}) {label}", index + 1))
                .collect();
            screen.line(&format!("  {}", listed.join("  ")));
            *approval = event["approvalId"].as_str().map(|id| OpenApproval {
                id: id.to_string(),
                choices,
            });
        }
        "approval_resolved" => {
            let resolved_here = approval
                .as_ref()
                .is_some_and(|open| event["approvalId"].as_str() == Some(open.id.as_str()));
            if resolved_here {
                *approval = None;
            }
            screen.meta(&format!(
                "{} by {}",
                event["choice"].as_str().unwrap_or("answered"),
                event["by"].as_str().unwrap_or("another client")
            ));
        }
        "compaction_start" => screen.meta("compacting the context"),
        "retry" => screen.meta(&format!(
            "retrying ({}/{})",
            event["attempt"].as_u64().unwrap_or(0),
            event["max"].as_u64().unwrap_or(0)
        )),
        "event_lag" => screen.meta("some output was skipped; the transcript is complete"),
        _ => {}
    }
}

/// How a message of the recent history is shown.
enum Recent {
    User(String),
    Assistant(String),
    /// A notice, an event or a round that reached the agent from outside.
    Background(String),
}

/// The last `count` user and assistant messages, shortened, and the lines
/// of the notices, events, wake-ups and rounds among them.
fn print_recent(screen: &mut Screen, messages: &[Value], count: usize) {
    let readable: Vec<Recent> = messages
        .iter()
        .filter_map(|message| {
            let text = match message["role"].as_str()? {
                "custom" => return background_text(message).map(Recent::Background),
                "user" => Recent::User(message_text(message)),
                "assistant" => Recent::Assistant(message_text(message)),
                _ => return None,
            };
            match &text {
                Recent::User(shown) | Recent::Assistant(shown) if shown.trim().is_empty() => None,
                _ => Some(text),
            }
        })
        .collect();
    let skip = readable.len().saturating_sub(count);
    for recent in &readable[skip..] {
        match recent {
            Recent::User(text) => screen.line(&format!("› {}", shorten(text, 400))),
            Recent::Assistant(text) => screen.line(&shorten(text, 400)),
            Recent::Background(line) => screen.meta(line),
        }
    }
}

/// The line of a custom message that reached the agent from outside a tool
/// call (a task's notice, a monitor's event, an agent's message, a wake-up,
/// a loop's round), from its wire form; `None` for any other message.
fn background_text(message: &Value) -> Option<String> {
    let message: super_agent::AgentMessage = serde_json::from_value(message.clone()).ok()?;
    crate::task_ui::background_line(&message)
}

/// The readable text of a stored message: a user's string or text blocks,
/// an assistant's text blocks.
fn message_text(message: &Value) -> String {
    let text = match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    if message["role"] == "user" {
        // What the user typed, where the content is what was made of it.
        match message["typed"].as_str() {
            Some(typed) => typed.to_string(),
            None => crate::modes::interactive::visible_user_text(&text),
        }
    } else {
        text
    }
}

fn pick_choice(choices: &[(String, String)], answer: &str) -> Option<String> {
    if let Ok(number) = answer.parse::<usize>() {
        return number
            .checked_sub(1)
            .and_then(|index| choices.get(index))
            .map(|(id, _)| id.clone());
    }
    choices
        .iter()
        .find(|(id, label)| id.eq_ignore_ascii_case(answer) || label.eq_ignore_ascii_case(answer))
        .map(|(id, _)| id.clone())
}

fn short_id(session_id: &str) -> &str {
    session_id.get(..8).unwrap_or(session_id)
}

fn shorten(text: &str, limit: usize) -> String {
    let flat = text.trim();
    if flat.chars().count() <= limit {
        return flat.to_string();
    }
    let cut: String = flat.chars().take(limit).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use serde_json::json;
    use super_sdk::daemon::SessionState;

    fn args(argv: &[&str]) -> Args {
        Args::parse_from(std::iter::once("super").chain(argv.iter().copied()))
    }

    #[test]
    fn a_plain_signed_in_super_attaches() {
        let settings = Settings::default();
        assert!(wanted(&args(&[]), &settings, true));
        assert!(wanted(&args(&["fix", "the", "tests"]), &settings, true));
        assert!(wanted(&args(&["see", "@notes.md"]), &settings, true));
        assert!(wanted(&args(&["-c"]), &settings, true));
        assert!(wanted(&args(&["--model", "mock/mock-1"]), &settings, true));
    }

    #[test]
    fn signed_out_or_opted_out_runs_in_process() {
        let settings = Settings::default();
        assert!(!wanted(&args(&[]), &settings, false));
        assert!(!wanted(&args(&["--no-remote"]), &settings, true));
        assert!(!wanted(&args(&["--no-session"]), &settings, true));
        let off: Settings = serde_json::from_str(r#"{"remote":{"enabled":false}}"#).unwrap();
        assert!(!wanted(&args(&[]), &off, true));
        let no_attach: Settings = serde_json::from_str(r#"{"daemon":{"attach":false}}"#).unwrap();
        assert!(!wanted(&args(&[]), &no_attach, true));
    }

    /// `super` with no account behaves exactly as before the daemon: it
    /// never even looks for one, whatever the arguments.
    #[test]
    fn without_an_account_nothing_attaches() {
        let settings = Settings::default();
        for argv in [
            &[][..],
            &["fix", "the", "tests"],
            &["-c"],
            &["--session", "abc"],
            &["--model", "mock/mock-1"],
            &["--name", "x"],
        ] {
            assert!(!wanted(&args(argv), &settings, false), "{argv:?}");
        }
    }

    /// Without a daemon to talk to (none running, none registered to
    /// start) `super` runs in-process and says nothing unless asked;
    /// anything stranger is a warning, and only a protocol mismatch stops.
    #[test]
    fn a_missing_daemon_means_in_process_and_only_skew_stops() {
        let not_running = ClientError::NotRunning {
            socket: "/tmp/none.sock".into(),
            source: std::io::Error::from(std::io::ErrorKind::NotFound),
        };
        assert!(matches!(
            connect_failure(&not_running),
            ConnectFailure::Quiet(_)
        ));
        assert!(matches!(
            connect_failure(&ClientError::Unavailable("nothing registered".into())),
            ConnectFailure::Quiet(_)
        ));
        assert!(matches!(
            connect_failure(&ClientError::Refused("odd".into())),
            ConnectFailure::Warn(_)
        ));
        assert!(matches!(
            connect_failure(&ClientError::Timeout("hello".into())),
            ConnectFailure::Warn(_)
        ));
        let skew = super_daemon::client::SkewError::new([2, 3], [1, 1], None);
        match connect_failure(&ClientError::Skew(skew)) {
            ConnectFailure::Stop(message) => assert!(message.contains("protocol 2 to 3")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn other_modes_and_engine_options_run_in_process() {
        let settings = Settings::default();
        for argv in [
            &["-p", "hi"][..],
            &["--mode", "rpc"],
            &["daemon", "status"],
            &["--tools", "Read"],
            &["--skill", "x"],
            &["--approve"],
            &["--resume"],
            &["--fork", "abc"],
            &["--session-dir", "/tmp/x"],
            &["-c", "--model", "mock/mock-1"],
        ] {
            assert!(!wanted(&args(argv), &settings, true), "{argv:?}");
        }
    }

    fn summary(id: &str, hosted: bool) -> SessionSummary {
        SessionSummary {
            session_id: id.into(),
            cwd: "/w".into(),
            workspace: "/w".into(),
            session_file: format!("/s/{id}.jsonl"),
            name: None,
            first_message: None,
            state: if hosted {
                SessionState::Idle
            } else {
                SessionState::Ended
            },
            blocked_reason: None,
            hosted,
            attached_clients: 0,
            model: None,
            thinking_level: None,
            modified_at: "2026-10-30T00:00:00Z".into(),
        }
    }

    #[test]
    fn super_joins_the_running_session_and_continue_takes_the_newest() {
        let newest_stored_then_hosted = [summary("stored01", false), summary("hosted01", true)];
        assert_eq!(
            existing_session(&args(&[]), &newest_stored_then_hosted).as_deref(),
            Some("hosted01")
        );
        assert_eq!(
            existing_session(&args(&["-c"]), &newest_stored_then_hosted).as_deref(),
            Some("stored01")
        );
        assert_eq!(
            existing_session(&args(&[]), &[summary("stored01", false)]),
            None
        );
        assert_eq!(
            existing_session(&args(&["--name", "new"]), &newest_stored_then_hosted),
            None,
            "options for a new session create one"
        );
        assert_eq!(existing_session(&args(&["-c"]), &[]), None);
    }

    #[test]
    fn a_terminal_is_named_after_its_tty() {
        assert_eq!(terminal_name(Some("/dev/ttys003")), "Terminal (ttys003)");
        assert_eq!(terminal_name(Some("/dev/pts/4")), "Terminal (pts/4)");
        assert_eq!(terminal_name(None), "Terminal");
    }

    /// A question that waited before the front end attached, as
    /// `get_approvals` lists it, is shown and answered by its number.
    #[test]
    fn a_question_that_waited_before_attaching_is_open_to_a_numbered_answer() {
        let mut screen = Screen {
            color: false,
            interactive: false,
            mid_line: false,
            at_prompt: false,
        };
        let mut approval = None;
        show_open_approval(
            &mut screen,
            &serde_json::json!({
                "approvalId": "a7",
                "title": "Run workflow askflow?",
                "choices": [{"id": "approve", "label": "Run it"}, {"id": "cancel", "label": "Cancel"}],
            }),
            Path::new("/work"),
            &mut approval,
        );
        let open = approval.expect("the question is open");
        assert_eq!(open.id, "a7");
        assert_eq!(pick_choice(&open.choices, "1").as_deref(), Some("approve"));
    }

    #[test]
    fn approvals_are_answered_by_number_or_name() {
        let choices = vec![
            ("approve".to_string(), "Run it".to_string()),
            ("cancel".to_string(), "Cancel".to_string()),
        ];
        assert_eq!(pick_choice(&choices, "1").as_deref(), Some("approve"));
        assert_eq!(pick_choice(&choices, "cancel").as_deref(), Some("cancel"));
        assert_eq!(pick_choice(&choices, "run it").as_deref(), Some("approve"));
        assert_eq!(pick_choice(&choices, "3"), None);
        assert_eq!(pick_choice(&choices, "0"), None);
    }

    #[test]
    fn tools_and_messages_read_short() {
        // Tool calls read as in the full-screen terminal: a file tool by its
        // path, relative to the session's folder inside it, an agent by
        // its description, the other new tools by what they act on.
        let cwd = Path::new("/work");
        let title = |name: &str, args: Value| tool_title(name, &args, cwd);
        assert_eq!(
            title("Bash", json!({"command": "cargo test\necho done"})),
            "Bash cargo test echo done"
        );
        assert_eq!(
            title("Read", json!({"file_path": "/work/src/main.rs"})),
            "Read src/main.rs"
        );
        assert_eq!(
            title(
                "Edit",
                json!({"file_path": "/elsewhere/notes.md", "old_string": "a"})
            ),
            "Edit /elsewhere/notes.md"
        );
        assert_eq!(
            title("grep", json!({"pattern": "fn main", "path": "src"})),
            "grep src"
        );
        assert_eq!(
            title(
                "Agent",
                json!({"description": "Review the diff", "prompt": "Look at it\nclosely", "subagent_type": "Explore"})
            ),
            "Agent Review the diff"
        );
        assert_eq!(
            title(
                "SendMessage",
                json!({"to": "a1b2c3d4e", "message": "go on"})
            ),
            "SendMessage a1b2c3d4e"
        );
        assert_eq!(
            title(
                "Monitor",
                json!({"description": "Watch", "timeout_ms": 1000, "command": "tail -f log"})
            ),
            "Monitor tail -f log"
        );
        assert_eq!(
            title("TaskStop", json!({"task_id": "b12345678"})),
            "TaskStop b12345678"
        );
        assert_eq!(title("Skill", json!({"skill": "review"})), "Skill review");
        assert_eq!(
            title("Workflow", json!({"script": "return 1", "name": "audit"})),
            "Workflow audit"
        );
        assert_eq!(
            title(
                "ScheduleWakeup",
                json!({"delaySeconds": 300, "reason": "CI runs"})
            ),
            "ScheduleWakeup 300s · CI runs"
        );
        assert_eq!(
            title("ExitWorktree", json!({"action": "keep"})),
            "ExitWorktree keep"
        );
        assert_eq!(title("ListAgents", json!({})), "ListAgents");
        assert_eq!(title("todo", Value::Null), "todo");
        assert_eq!(
            message_text(&json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hmm"},
                {"type": "text", "text": "Done."}
            ]})),
            "Done."
        );
        assert_eq!(
            message_text(&json!({"role": "user", "content": "hi"})),
            "hi"
        );
        // A typed skill command is shown as typed, not as the skill.
        assert_eq!(
            message_text(&json!({
                "role": "user",
                "content": [{"type": "text", "text": "the skill's text"}],
                "typed": "/review src",
            })),
            "/review src"
        );
        assert_eq!(shorten("abcdef", 3), "abc…");
        assert_eq!(short_id("a1b2c3d4-e5f6"), "a1b2c3d4");
    }

    /// A custom message on the wire, as events and `get_messages` carry it.
    fn wire(message: &super_agent::AgentMessage) -> Value {
        serde_json::to_value(message).unwrap()
    }

    fn task(kind: super_coding::TaskKind, description: &str) -> super_coding::TaskInfo {
        super_coding::TaskInfo {
            id: "b12345678".into(),
            name: None,
            kind,
            description: description.into(),
            status: super_coding::TaskStatus::Running,
            tool_use_id: None,
            output_file: None,
            progress: None,
            summary: None,
            started_at: 0,
            ended_at: None,
        }
    }

    #[test]
    fn notices_events_wake_ups_and_rounds_read_as_lines() {
        let mut ended = task(super_coding::TaskKind::Shell, "npm test");
        ended.status = super_coding::TaskStatus::Completed;
        let notice = super_coding::task_notification(
            &ended,
            &super_coding::TaskOutcome::completed("npm test (exit code 0)"),
        );
        assert_eq!(
            background_text(&wire(&notice)).unwrap(),
            "task b12345678 completed · npm test"
        );
        let event = super_coding::monitor_event(
            &task(super_coding::TaskKind::Monitor, "watch the log"),
            "error: disk full\nretrying",
            0,
            0,
        );
        assert_eq!(
            background_text(&wire(&event)).unwrap(),
            "monitor b12345678 · error: disk full (+1 lines)"
        );
        let wakeup = super_coding::WakeupInfo {
            id: 1,
            delay_seconds: 300,
            due_at: 0,
            reason: Some("CI runs for five minutes".into()),
            noop: false,
            prompt: Some("check CI".into()),
            job: None,
            round: None,
        };
        assert_eq!(
            background_text(&wire(&super_coding::notifications::wakeup_message(&wakeup))).unwrap(),
            "wake-up · CI runs for five minutes"
        );
        let round = super_coding::notifications::loop_round(1, "tidy the docs", 2, 100, None);
        assert_eq!(
            background_text(&wire(&round)).unwrap(),
            "loop round 2/100 · tidy the docs"
        );
        let message = super_coding::agent_message("a1234abcd", "main", None, "found it");
        assert_eq!(
            background_text(&wire(&message)).unwrap(),
            "message from a1234abcd · found it"
        );
        assert_eq!(
            background_text(&json!({"role": "user", "content": "hi", "timestamp": 0})),
            None
        );
        assert_eq!(background_text(&json!({"role": "custom"})), None);
    }
}
