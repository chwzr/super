//! Monitor tool: watch a script's output or a WebSocket in the background
//! and hand each event to the agent through the session's queue.
//!
//! - `command` runs a script in the same shell environment as `Bash`: the
//!   same shell, profile and prefix, and the folder a `cd` left the main
//!   session in. Every line it writes to stdout is an event; what it writes
//!   to stderr goes to the task's output file only, where stdout goes too.
//!   In a session that runs only commands that read, a command that is not
//!   read-only is refused before it runs, as `Bash` refuses it
//!   ([`command_check::refusal`]).
//! - `ws` opens a WebSocket. Every text frame is an event; a binary frame
//!   becomes a short marker line; a close from the server ends the watch.
//!   An error on the socket is told in a notice of its own before the
//!   notice of the close.
//!
//! Events that arrive within [`GROUP_WINDOW`] of the first one are delivered
//! together, as one [`crate::notifications::monitor_event`] queued at
//! [`Priority::Next`]. A monitor has a budget of events ([`EVENT_BUDGET`],
//! one more every [`BUDGET_REFILL`]): an event beyond it is dropped and
//! counted, the next event that passes is preceded by a notice of how many
//! were dropped, and a monitor whose events were dropped for longer than
//! [`DROP_LIMIT`] is stopped. A monitor ends after `timeout_ms`,
//! [`DEFAULT_TIMEOUT_MS`] by default and at most [`MAX_TIMEOUT_MS`]. However
//! it ends by itself, the agent gets one last notice; a monitor stopped
//! through the registry (by `TaskStop`, a client, or the session ending)
//! gets none.
//!
//! What the monitor itself says is prompt text, a slot each
//! (`Monitor.notice.*`), with its values filled in by [`fill`]. What it
//! says while it runs comes as an event
//! ([`crate::notifications::monitor_notice`]); what it says at its end is
//! the `<result>` of its last notice.

use crate::notifications::{Priority, monitor_event, monitor_notice};
use crate::session_runner::AgentSession;
use crate::tasks::{TaskHandle, TaskKind, TaskOutcome, TaskSpec};
use anyhow::Context as _;
use futures::StreamExt as _;
use serde_json::{Value, json};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::Duration;
use super_agent::placeholder;
use super_agent::tools::command_check;
use super_agent::tools::command_rules;
use super_agent::tools::shell::{self, ShellProcess};
use super_agent::{AgentTool, ToolResult, ToolUpdateSink};
use tokio::io::AsyncReadExt as _;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::{HeaderValue, header};
use tokio_tungstenite::tungstenite::{Error as SocketError, Message};
use tokio_util::sync::CancellationToken;

/// How long a monitor watches when `timeout_ms` is not set.
pub const DEFAULT_TIMEOUT_MS: u64 = 300_000;
/// The longest a monitor watches.
pub const MAX_TIMEOUT_MS: u64 = 600_000;
/// Lines that arrive within this time of the first one form one event.
pub const GROUP_WINDOW: Duration = Duration::from_millis(200);
/// The events a monitor may deliver at once: its budget when it is full.
/// Every delivered event takes one, and an event that finds none is
/// dropped.
pub const EVENT_BUDGET: u32 = 10;
/// The budget gains one event in this time, up to [`EVENT_BUDGET`].
pub const BUDGET_REFILL: Duration = Duration::from_secs(2);
/// A monitor whose events have been dropped for longer than this is
/// stopped.
pub const DROP_LIMIT: Duration = Duration::from_secs(30);
/// A pause between two events longer than this starts [`DROP_LIMIT`] anew,
/// and so does a budget that is full again.
pub const QUIET_PAUSE: Duration = Duration::from_secs(6);
/// The most characters of lines one event carries. The rest of its lines
/// are counted in `<omitted-lines>`, what is cut from a line longer than
/// this in `<omitted-characters>`, and all of it is in the output file.
pub const MAX_EVENT_CHARS: usize = 10_000;
/// A line longer than this is cut into lines of this many bytes.
const MAX_LINE_BYTES: usize = 16 * 1024;
/// How long opening a WebSocket may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The close code of a close frame that names none (RFC 6455, 7.4.1).
const CLOSED_WITHOUT_STATUS: u16 = 1005;
/// The close code of a connection that ended without a close frame.
const CLOSED_ABNORMALLY: u16 = 1006;

pub struct MonitorTool {
    session: Weak<AgentSession>,
    limits: Limits,
}

impl MonitorTool {
    pub(crate) fn new(session: Weak<AgentSession>) -> Self {
        MonitorTool {
            session,
            limits: Limits::default(),
        }
    }

    /// A monitor with other limits, so tests need not wait for the real ones.
    #[cfg(test)]
    pub(crate) fn with_limits(session: Weak<AgentSession>, limits: Limits) -> Self {
        MonitorTool { session, limits }
    }
}

/// How a monitor groups its events and how many it may deliver.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub group_window: Duration,
    /// The events of a full budget.
    pub budget: u32,
    /// The time in which the budget gains one event.
    pub refill: Duration,
    /// How long events may be dropped before the monitor is stopped.
    pub drop_limit: Duration,
    /// The pause between two events that starts `drop_limit` anew.
    pub quiet_pause: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            group_window: GROUP_WINDOW,
            budget: EVENT_BUDGET,
            refill: BUDGET_REFILL,
            drop_limit: DROP_LIMIT,
            quiet_pause: QUIET_PAUSE,
        }
    }
}

/// What a monitor watches.
enum Source {
    Command(String),
    Socket { url: String, protocols: Vec<String> },
}

#[async_trait::async_trait]
impl AgentTool for MonitorTool {
    fn name(&self) -> &str {
        "Monitor"
    }

    fn advanced_only(&self) -> bool {
        true
    }

    fn description(&self) -> String {
        placeholder::tool_description("Monitor")
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": placeholder::tool_parameter("Monitor", "description"),
                },
                "timeout_ms": {
                    "default": DEFAULT_TIMEOUT_MS,
                    "type": "number",
                    "minimum": 1000,
                    "maximum": 3_600_000,
                    "description": placeholder::tool_parameter("Monitor", "timeout_ms"),
                },
                "command": {
                    "type": "string",
                    "description": placeholder::tool_parameter("Monitor", "command"),
                },
                "ws": {
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": placeholder::tool_parameter("Monitor", "ws.url"),
                        },
                        "protocols": {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "pattern": "^[!#$%&'*+.^_`|~0-9A-Za-z-]+$",
                            },
                            "description": placeholder::tool_parameter("Monitor", "ws.protocols"),
                        },
                    },
                    "required": ["url"],
                    "additionalProperties": false,
                    "description": placeholder::tool_parameter("Monitor", "ws"),
                },
            },
            "required": ["description", "timeout_ms"],
            "additionalProperties": false,
        })
    }

    fn prepare_arguments(&self, mut args: Value) -> Value {
        if let Some(object) = args.as_object_mut() {
            super_agent::tools::arguments::drop_nulls(object, &["timeout_ms", "command", "ws"]);
            super_agent::tools::arguments::integer(object, "timeout_ms");
            // The schema lists `timeout_ms` as required, and a call without
            // it is taken all the same: it watches for the default time.
            object
                .entry("timeout_ms")
                .or_insert_with(|| json!(DEFAULT_TIMEOUT_MS));
            if let Some(Value::Object(ws)) = object.get_mut("ws") {
                super_agent::tools::arguments::drop_nulls(ws, &["protocols"]);
            }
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
        let session = self
            .session
            .upgrade()
            .context("The session has ended, so nothing can be monitored.")?;
        let description = args["description"].as_str().unwrap_or_default().trim();
        if description.is_empty() {
            anyhow::bail!("description is empty; say in a few words what the monitor watches.");
        }
        let timeout_ms = match args["timeout_ms"].as_f64() {
            None => DEFAULT_TIMEOUT_MS,
            Some(timeout) if timeout.is_finite() && timeout >= 1000.0 => {
                (timeout as u64).min(MAX_TIMEOUT_MS)
            }
            Some(_) => anyhow::bail!(
                "timeout_ms must be at least 1000; leave it out for {DEFAULT_TIMEOUT_MS}."
            ),
        };
        let command = args["command"]
            .as_str()
            .map(str::trim)
            .filter(|command| !command.is_empty());
        let source = match (command, args.get("ws").filter(|ws| !ws.is_null())) {
            (Some(_), Some(_)) => {
                anyhow::bail!("Give either command or ws, not both; a monitor watches one source.")
            }
            (None, None) => {
                anyhow::bail!("Give a command to run or a ws source to watch.")
            }
            (Some(command), None) => Source::Command(command.to_string()),
            (None, Some(ws)) => Source::Socket {
                url: ws["url"].as_str().unwrap_or_default().trim().to_string(),
                protocols: ws["protocols"]
                    .as_array()
                    .map(|protocols| {
                        protocols
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            },
        };

        let tasks = session.background_tasks();
        let id = tasks.new_id(TaskKind::Monitor);
        let output = tasks.output_file_for(&id);
        let open_output = || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&output)
                .map_err(|e| anyhow::anyhow!("Could not open {}: {e}.", output.display()))
        };
        let spec = TaskSpec::new(TaskKind::Monitor, description)
            .with_id(id.clone())
            .with_tool_use_id(tool_call_id)
            .with_output_file(&output);
        let timeout = Duration::from_millis(timeout_ms);
        match source {
            Source::Command(command) => {
                let settings = session.settings();
                let shell_path = settings
                    .shell_path
                    .as_deref()
                    .filter(|path| !path.trim().is_empty());
                if session.tool_session().read_only_commands
                    && let Some(refusal) =
                        command_check::refusal(self.name(), &command, &shell::resolve(shell_path))
                {
                    anyhow::bail!("{refusal}");
                }
                let file = open_output()?;
                let directory = session
                    .tool_session()
                    .shell
                    .as_ref()
                    .and_then(|shell| shell.get())
                    .filter(|directory| directory.is_dir())
                    .unwrap_or_else(|| session.working_folder());
                let mut process = shell::script(
                    shell_path,
                    &command,
                    settings.shell_command_prefix.as_deref(),
                    &directory,
                    None,
                    Some(&output),
                    false,
                );
                let errors = file
                    .try_clone()
                    .map_err(|e| anyhow::anyhow!("Could not open {}: {e}.", output.display()))?;
                process.stdout(Stdio::piped()).stderr(Stdio::from(errors));
                let mut process = ShellProcess::start(process)?;
                let stdout = process.child.stdout.take().expect("piped stdout");
                let profile = shell::ProfileOutput::new(shell::marks_output(shell_path));
                let handle = tasks.register(spec).map_err(|e| anyhow::anyhow!("{e}"))?;
                let events =
                    Events::new(&session, &handle, file, &output, description, self.limits);
                tokio::spawn(watch_command(
                    process, stdout, profile, command, handle, events, timeout,
                ));
            }
            Source::Socket { url, protocols } => {
                let socket = tokio::select! {
                    socket = connect(&url, &protocols) => socket?,
                    _ = cancel.cancelled() => anyhow::bail!("Monitor aborted"),
                };
                let file = open_output()?;
                let handle = tasks.register(spec).map_err(|e| anyhow::anyhow!("{e}"))?;
                let events =
                    Events::new(&session, &handle, file, &output, description, self.limits);
                tokio::spawn(watch_socket(socket, handle, events, timeout));
            }
        }
        Ok(ToolResult {
            content: vec![super_ai::ContentBlock::text(format!(
                "The monitor runs as task {id} for up to {timeout_ms} ms. Its output is written to {}.",
                output.display()
            ))],
            details: json!({"taskId": id, "outputFile": output.display().to_string(), "timeoutMs": timeout_ms}),
            ..Default::default()
        })
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Open the WebSocket at `url`, asking for `protocols`. A server that
/// refuses the upgrade is told with the text of the slot
/// `Monitor.notice.ws_upgrade_rejected`, which names the HTTP status.
async fn connect(url: &str, protocols: &[String]) -> anyhow::Result<Socket> {
    let parsed = reqwest::Url::parse(url)
        .ok()
        .filter(|parsed| matches!(parsed.scheme(), "ws" | "wss"));
    if parsed.is_none() {
        anyhow::bail!("ws.url must be a ws:// or wss:// address, and '{url}' is not.");
    }
    super_ai::stream::ensure_tls_crypto_provider();
    let mut request = url
        .into_client_request()
        .map_err(|e| anyhow::anyhow!("Could not open the WebSocket {url}: {e}."))?;
    if !protocols.is_empty() {
        let value = HeaderValue::from_str(&protocols.join(", "))
            .map_err(|e| anyhow::anyhow!("ws.protocols cannot be sent: {e}."))?;
        request
            .headers_mut()
            .insert(header::SEC_WEBSOCKET_PROTOCOL, value);
    }
    match tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request)).await {
        Ok(Ok((socket, _))) => Ok(socket),
        // The server answered and refused to become a WebSocket.
        Ok(Err(SocketError::Http(response))) => {
            anyhow::bail!(upgrade_rejected_notice(response.status().as_u16(), url))
        }
        Ok(Err(e)) => anyhow::bail!("Could not open the WebSocket {url}: {e}."),
        Err(_) => anyhow::bail!(
            "Could not open the WebSocket {url} within {} seconds; check that the server runs.",
            CONNECT_TIMEOUT.as_secs()
        ),
    }
}

/// Watch a script until it ends, reaches its time limit, has its events
/// dropped for too long or is stopped.
async fn watch_command(
    mut process: ShellProcess,
    mut stdout: tokio::process::ChildStdout,
    mut profile: shell::ProfileOutput,
    command: String,
    handle: TaskHandle,
    mut events: Events,
    timeout: Duration,
) {
    let stop = handle.stop_signal();
    let deadline = Instant::now() + timeout;
    let mut buffer = [0u8; 8192];
    let mut lines = Lines::default();
    let mut open = true;
    loop {
        let flush_at = events.flush_at;
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                process.kill();
                return;
            }
            _ = tokio::time::sleep_until(deadline) => {
                process.kill();
                events.push_all(lines.rest());
                events.end_at_time_limit(handle, timeout);
                return;
            }
            _ = sleep_until(flush_at), if flush_at.is_some() => {
                if let Err(stop) = events.flush(&handle) {
                    process.kill();
                    events.end_for_output(handle, stop);
                    return;
                }
            }
            read = stdout.read(&mut buffer), if open => match read {
                Ok(0) | Err(_) => {
                    open = false;
                    let held = profile.finish();
                    events.record(&held);
                    // Without the mark the shell ended in its profile, and
                    // what it printed is no event of the command's.
                    if !profile.missed_mark() {
                        events.push_all(lines.feed(&held));
                        events.push_all(lines.rest());
                    }
                }
                Ok(n) => {
                    let bytes = profile.feed(&buffer[..n]);
                    events.record(&bytes);
                    events.push_all(lines.feed(&bytes));
                }
            },
            status = process.child.wait(), if !open => {
                let code = status.ok().and_then(|status| status.code());
                if profile.missed_mark() {
                    let summary = format!("{} ({})", events.description, shell::NEVER_RAN_SUMMARY);
                    events.end(handle, TaskOutcome::failed(summary));
                    return;
                }
                let summary = match code {
                    Some(code) => format!("{} (exit code {code})", events.description),
                    None => format!("{} (no exit code)", events.description),
                };
                // Exit codes count as they count for Bash.
                let completed = code.is_some_and(|code| !command_rules::is_error_exit(&command, code));
                events.end(handle, if completed {
                    TaskOutcome::completed(summary)
                } else {
                    TaskOutcome::failed(summary)
                });
                return;
            }
        }
    }
}

/// Watch a WebSocket until it closes, the time limit is reached, its events
/// are dropped for too long or it is stopped. An error on the socket is
/// told in a notice of its own, and the notice of the close follows it.
async fn watch_socket(
    mut socket: Socket,
    handle: TaskHandle,
    mut events: Events,
    timeout: Duration,
) {
    let stop = handle.stop_signal();
    let deadline = Instant::now() + timeout;
    loop {
        let flush_at = events.flush_at;
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep_until(deadline) => {
                events.end_at_time_limit(handle, timeout);
                let _ = tokio::time::timeout(Duration::from_secs(1), socket.close(None)).await;
                return;
            }
            _ = sleep_until(flush_at), if flush_at.is_some() => {
                if let Err(stop) = events.flush(&handle) {
                    events.end_for_output(handle, stop);
                    return;
                }
            }
            message = socket.next() => {
                let line = match message {
                    Some(Ok(Message::Text(text))) => text.to_string(),
                    Some(Ok(Message::Binary(bytes))) => {
                        format!("[binary frame, {} bytes]", bytes.len())
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let (summary, code, reason) = match frame {
                            Some(frame) if frame.reason.is_empty() => (
                                format!(
                                    "{} (the server closed the connection with code {})",
                                    events.description,
                                    u16::from(frame.code)
                                ),
                                u16::from(frame.code),
                                String::new(),
                            ),
                            Some(frame) => (
                                format!(
                                    "{} (the server closed the connection with code {}: {})",
                                    events.description,
                                    u16::from(frame.code),
                                    frame.reason
                                ),
                                u16::from(frame.code),
                                frame.reason.to_string(),
                            ),
                            None => (
                                format!("{} (the server closed the connection)", events.description),
                                CLOSED_WITHOUT_STATUS,
                                String::new(),
                            ),
                        };
                        events.end_closed(handle, TaskOutcome::completed(summary), code, &reason);
                        return;
                    }
                    None | Some(Err(SocketError::ConnectionClosed | SocketError::AlreadyClosed)) => {
                        let summary = format!("{} (the connection ended)", events.description);
                        events.end_closed(
                            handle,
                            TaskOutcome::completed(summary),
                            CLOSED_ABNORMALLY,
                            "",
                        );
                        return;
                    }
                    Some(Err(error)) => {
                        // The error first, after the events that came before
                        // it, then the close: the socket is of no use now.
                        let error = error.to_string();
                        if let Err(stop) = events.flush(&handle) {
                            events.end_for_output(handle, stop);
                            return;
                        }
                        events.socket_error(&error);
                        let summary = format!("{} (the connection failed: {error})", events.description);
                        events.end_closed(handle, TaskOutcome::failed(summary), CLOSED_ABNORMALLY, "");
                        let _ = tokio::time::timeout(Duration::from_secs(1), socket.close(None)).await;
                        return;
                    }
                    Some(Ok(_)) => continue,
                };
                events.record_line(&line);
                events.push(line);
            }
        }
    }
}

/// Sleep until `at`; never wakes for `None`.
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The lines of a monitor waiting to be delivered, its budget of events,
/// and what it delivered and wrote down so far.
struct Events {
    session: Weak<AgentSession>,
    task_id: String,
    description: String,
    /// Where everything the monitor watches is written.
    file: std::fs::File,
    output: PathBuf,
    /// The bytes this monitor wrote there: what it watched. A command
    /// writes its errors there itself, so a longer file holds those too.
    recorded: u64,
    pending: Vec<String>,
    /// When the pending lines are delivered: [`GROUP_WINDOW`] after the
    /// first of them arrived.
    flush_at: Option<Instant>,
    budget: Budget,
    /// The events delivered so far.
    delivered: u64,
}

/// Events of a monitor were dropped for longer than it may go on: how many
/// since the last notice of dropped events, and for how many seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TooMuchOutput {
    pub dropped: u64,
    pub seconds: u64,
}

/// What a monitor's budget says to an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admitted {
    /// It is delivered. `dropped` events before it were not, and nothing
    /// told of them yet.
    Passed { dropped: u64 },
    /// The budget is used up: it is dropped and counted.
    Dropped,
    /// It is dropped too, and events have been dropped for too long.
    Stop(TooMuchOutput),
}

/// A monitor's budget of events. It holds [`Limits::budget`] events when it
/// is full and gains one every [`Limits::refill`]. An event takes one; an
/// event that finds none is dropped and counted. Once events have been
/// dropped for longer than [`Limits::drop_limit`] the monitor is to be
/// stopped; a pause between two events longer than [`Limits::quiet_pause`]
/// and a budget that is full again start that time anew.
struct Budget {
    limits: Limits,
    /// The events it may deliver now.
    left: u32,
    /// Since when the next event is being gained.
    gaining_since: Instant,
    /// When the last event came, delivered or dropped.
    last_event: Option<Instant>,
    /// Since when events are being dropped.
    dropping_since: Option<Instant>,
    /// The events dropped that no notice told of yet.
    dropped: u64,
}

impl Budget {
    fn new(limits: Limits, now: Instant) -> Self {
        Budget {
            limits,
            left: limits.budget,
            gaining_since: now,
            last_event: None,
            dropping_since: None,
            dropped: 0,
        }
    }

    /// An event comes at `now`: deliver it or drop it.
    fn admit(&mut self, now: Instant) -> Admitted {
        if self
            .last_event
            .is_some_and(|last| now.duration_since(last) > self.limits.quiet_pause)
        {
            self.dropping_since = None;
        }
        self.last_event = Some(now);
        if self.left < self.limits.budget {
            let refill = self.limits.refill.as_nanos().max(1);
            let gained = now.duration_since(self.gaining_since).as_nanos() / refill;
            let gained = u32::try_from(gained).unwrap_or(u32::MAX);
            self.left = self.left.saturating_add(gained).min(self.limits.budget);
            self.gaining_since += self.limits.refill.saturating_mul(gained);
        }
        if self.left >= self.limits.budget {
            // A full budget gains nothing: the next gain counts from now.
            self.gaining_since = now;
            self.dropping_since = None;
        }
        if self.left > 0 {
            self.left -= 1;
            return Admitted::Passed {
                dropped: std::mem::take(&mut self.dropped),
            };
        }
        self.dropped += 1;
        let since = *self.dropping_since.get_or_insert(now);
        let lasted = now.duration_since(since);
        if lasted > self.limits.drop_limit {
            Admitted::Stop(TooMuchOutput {
                dropped: self.dropped,
                seconds: lasted.as_secs(),
            })
        } else {
            Admitted::Dropped
        }
    }
}

impl Events {
    fn new(
        session: &Arc<AgentSession>,
        handle: &TaskHandle,
        file: std::fs::File,
        output: &Path,
        description: &str,
        limits: Limits,
    ) -> Self {
        Events {
            session: Arc::downgrade(session),
            task_id: handle.id().to_string(),
            description: description.to_string(),
            file,
            output: output.to_path_buf(),
            recorded: 0,
            pending: Vec::new(),
            flush_at: None,
            budget: Budget::new(limits, Instant::now()),
            delivered: 0,
        }
    }

    /// Write output to the output file.
    fn record(&mut self, bytes: &[u8]) {
        if self.file.write_all(bytes).is_ok() {
            self.recorded += bytes.len() as u64;
        }
    }

    fn record_line(&mut self, line: &str) {
        self.record(line.as_bytes());
        self.record(b"\n");
    }

    /// Add a line to the next event. A blank line is no event.
    fn push(&mut self, line: String) {
        if line.trim().is_empty() {
            return;
        }
        if self.pending.is_empty() {
            self.flush_at = Some(Instant::now() + self.budget.limits.group_window);
        }
        self.pending.push(line);
    }

    fn push_all(&mut self, lines: impl IntoIterator<Item = String>) {
        for line in lines {
            self.push(line);
        }
    }

    /// The session and the monitor's task while it runs.
    fn running(&self) -> Option<(Arc<AgentSession>, crate::tasks::TaskInfo)> {
        let session = self.session.upgrade()?;
        let task = session
            .background_tasks()
            .find(&self.task_id)
            .filter(|task| task.status.is_running())?;
        Some((session, task))
    }

    /// Deliver the pending lines as one event, when the budget has one
    /// left, after a notice of the events dropped before it; else drop
    /// them. Fails when events have been dropped for too long.
    fn flush(&mut self, handle: &TaskHandle) -> Result<(), TooMuchOutput> {
        self.flush_at = None;
        if self.pending.is_empty() {
            return Ok(());
        }
        let lines = std::mem::take(&mut self.pending);
        match self.budget.admit(Instant::now()) {
            Admitted::Passed { dropped } => self.tell_dropped(dropped),
            Admitted::Dropped => return Ok(()),
            Admitted::Stop(stop) => return Err(stop),
        }
        self.delivered += 1;
        let event = event_text(&lines);
        let Some((session, task)) = self.running() else {
            return Ok(());
        };
        if let Some(last) = lines.last() {
            handle.set_progress(Some(last.chars().take(120).collect()));
        }
        session.queue_entry(
            monitor_event(
                &task,
                &event.text,
                event.omitted_lines,
                event.omitted_characters,
            ),
            Priority::Next,
        );
        Ok(())
    }

    /// Say something of the monitor's own while it runs: `text` reaches
    /// the agent as an event, and clients show `shown`.
    fn tell(&self, text: &str, shown: &str) {
        if let Some((session, task)) = self.running() {
            session.queue_entry(monitor_notice(&task, text, shown), Priority::Next);
        }
    }

    /// The notice of `dropped` events that were dropped; none for zero.
    fn tell_dropped(&self, dropped: u64) {
        if dropped == 0 {
            return;
        }
        let noun = if dropped == 1 { "event" } else { "events" };
        self.tell(
            &dropped_notice(dropped),
            &format!("{dropped} {noun} dropped"),
        );
    }

    /// The notice of an error on the socket.
    fn socket_error(&self, error: &str) {
        self.tell(
            &socket_error_notice(error),
            &format!("socket error: {error}"),
        );
    }

    /// Deliver what is pending and tell of the dropped events nothing told
    /// of yet, before the monitor's last notice.
    fn settle(&mut self, handle: &TaskHandle) -> Result<(), TooMuchOutput> {
        self.flush(handle)?;
        let dropped = std::mem::take(&mut self.budget.dropped);
        self.tell_dropped(dropped);
        Ok(())
    }

    /// Deliver what is pending and end the task with `outcome`.
    fn end(mut self, handle: TaskHandle, outcome: TaskOutcome) {
        match self.settle(&handle) {
            Ok(()) => {
                handle.finish(outcome);
            }
            Err(stop) => self.end_for_output(handle, stop),
        }
    }

    /// End at the time limit `timeout`. The last notice names the limit as
    /// a duration and the events delivered, or says that there were none;
    /// then it also says so when the command wrote errors.
    fn end_at_time_limit(mut self, handle: TaskHandle, timeout: Duration) {
        if let Err(stop) = self.settle(&handle) {
            return self.end_for_output(handle, stop);
        }
        let summary = format!(
            "{} (stopped at its time limit of {} ms)",
            self.description,
            timeout.as_millis()
        );
        let wrote_errors = self
            .file
            .metadata()
            .is_ok_and(|file| file.len() > self.recorded);
        let notice = expiry_notice(
            timeout,
            self.delivered,
            wrote_errors.then_some(self.output.as_path()),
            &self.description,
        );
        handle.finish(TaskOutcome::stopped(summary).with_result(notice));
    }

    /// End because the socket closed: the last notice carries the close
    /// `code` and the `reason`, when there is one.
    fn end_closed(self, handle: TaskHandle, outcome: TaskOutcome, code: u16, reason: &str) {
        self.end(handle, outcome.with_result(closed_notice(code, reason)));
    }

    /// End because events were dropped for too long.
    fn end_for_output(self, handle: TaskHandle, stop: TooMuchOutput) {
        let summary = format!("{} (stopped for too much output)", self.description);
        let notice = stopped_notice(stop, &self.description);
        handle.finish(TaskOutcome::stopped(summary).with_result(notice));
    }
}

/// What a monitor says before the next event it delivers, after it dropped
/// `dropped` events: the text of `Monitor.notice.suppressed` with `events`
/// and `s` (the plural's letter).
pub(crate) fn dropped_notice(dropped: u64) -> String {
    fill(
        &placeholder::prompt_todo("Monitor.notice.suppressed"),
        &[("events", &dropped.to_string())],
        &[("s", plural(dropped))],
    )
}

/// What the last notice of a monitor says that is stopped because its
/// events were dropped for too long: the text of
/// `Monitor.notice.stopped_for_output` with `events`, the events dropped
/// since the last notice of dropped events, `seconds`, how long events
/// have been dropped, and `s` (the plural's letter of `events`).
pub(crate) fn stopped_notice(stop: TooMuchOutput, description: &str) -> String {
    fill(
        &placeholder::prompt_todo("Monitor.notice.stopped_for_output"),
        &[
            ("events", &stop.dropped.to_string()),
            ("seconds", &stop.seconds.to_string()),
        ],
        &[("s", plural(stop.dropped)), ("description", description)],
    )
}

/// What a monitor says of an error on its socket: the text of
/// `Monitor.notice.ws_error` with `error`.
pub(crate) fn socket_error_notice(error: &str) -> String {
    fill(
        &placeholder::prompt_todo("Monitor.notice.ws_error"),
        &[("error", error)],
        &[],
    )
}

/// The letter that makes a noun after `count` plural: nothing for one.
fn plural(count: u64) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// `text`, the text of a slot, with its values. Each value stands in place
/// of `{name}` where the text has that. A value of `needed` the text has no
/// place for follows the text on a line of its own, as `name: value`, so
/// that it reaches the model whatever the text says; a value of `offered`
/// is left out then. What a value holds is not read again.
pub(crate) fn fill(text: &str, needed: &[(&str, &str)], offered: &[(&str, &str)]) -> String {
    let mut filled = String::with_capacity(text.len());
    let mut placed = vec![false; needed.len()];
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        filled.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let name = after.find('}').map(|close| &after[..close]);
        let value = name.and_then(|name| {
            if let Some(index) = needed.iter().position(|(needed, _)| *needed == name) {
                placed[index] = true;
                return Some(needed[index].1);
            }
            offered
                .iter()
                .find(|(offered, _)| *offered == name)
                .map(|(_, value)| *value)
        });
        match (name, value) {
            (Some(name), Some(value)) => {
                filled.push_str(value);
                rest = &after[name.len() + 1..];
            }
            _ => {
                filled.push('{');
                rest = after;
            }
        }
    }
    filled.push_str(rest);
    for ((name, value), placed) in needed.iter().zip(placed) {
        if !placed {
            filled.push_str(&format!("\n{name}: {value}"));
        }
    }
    filled
}

/// A time limit as a duration: `45s`, `5m`, `1m 30s`. Parts of a second
/// are left out.
fn duration_text(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let parts = [
        (seconds / 3_600, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ];
    let text = parts
        .iter()
        .filter(|(amount, _)| *amount > 0)
        .map(|(amount, unit)| format!("{amount}{unit}"))
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() { "0s".into() } else { text }
}

/// What the last notice of a monitor says that reached its time limit
/// `timeout` after `delivered` events: the text of `Monitor.notice.expired`
/// with `duration`, `events` and `s` (the plural's letter), or the text of
/// `Monitor.notice.expired_without_events` with `duration`. When no event
/// was delivered and the command wrote errors, which are in `errors_in`,
/// the sentence of `Monitor.notice.expired_without_events.stderr` comes
/// along, with that file as `output_file`: in place of `{stderr}` with a
/// space after it, or after the text.
pub(crate) fn expiry_notice(
    timeout: Duration,
    delivered: u64,
    errors_in: Option<&Path>,
    description: &str,
) -> String {
    let duration = duration_text(timeout);
    if delivered > 0 {
        return fill(
            &placeholder::prompt_todo("Monitor.notice.expired"),
            &[("duration", &duration), ("events", &delivered.to_string())],
            &[("s", plural(delivered)), ("description", description)],
        );
    }
    let mut text = placeholder::prompt_todo("Monitor.notice.expired_without_events");
    let sentence = errors_in.map(|file| {
        fill(
            &placeholder::prompt_todo("Monitor.notice.expired_without_events.stderr"),
            &[],
            &[("output_file", &file.display().to_string())],
        )
    });
    let stderr = match sentence {
        Some(sentence) if text.contains("{stderr}") => format!("{sentence} "),
        Some(sentence) => {
            text.push_str(" {stderr}");
            sentence
        }
        None => String::new(),
    };
    fill(
        &text,
        &[("duration", &duration)],
        &[("stderr", &stderr), ("description", description)],
    )
}

/// What the last notice of a monitor says whose socket closed: the text of
/// `Monitor.notice.ws_closed` with `close`, the close code and, after a
/// space, the reason when there is one. `code` and `reason` name the two
/// alone.
pub(crate) fn closed_notice(code: u16, reason: &str) -> String {
    let code = code.to_string();
    let close = if reason.is_empty() {
        code.clone()
    } else {
        format!("{code} {reason}")
    };
    let text = placeholder::prompt_todo("Monitor.notice.ws_closed");
    let values = [
        ("close", close.as_str()),
        ("code", &code),
        ("reason", reason),
    ];
    if text.contains("{code}") || text.contains("{reason}") {
        // The text places the two itself.
        fill(&text, &[], &values)
    } else {
        fill(&text, &values[..1], &[])
    }
}

/// What a call says whose server refused to become a WebSocket: the text
/// of `Monitor.notice.ws_upgrade_rejected` with `status`, the HTTP status,
/// and `url`.
pub(crate) fn upgrade_rejected_notice(status: u16, url: &str) -> String {
    fill(
        &placeholder::prompt_todo("Monitor.notice.ws_upgrade_rejected"),
        &[("status", &status.to_string())],
        &[("url", url)],
    )
}

/// The text of one event and what was left out of it.
#[derive(Debug, PartialEq, Eq)]
struct EventText {
    text: String,
    /// Lines that did not fit.
    omitted_lines: usize,
    /// Characters cut from a line longer than [`MAX_EVENT_CHARS`].
    omitted_characters: usize,
}

/// The text of one event: its lines, as many as fit in
/// [`MAX_EVENT_CHARS`], how many lines were left out, and how many
/// characters were cut from a line that alone is longer than that.
fn event_text(lines: &[String]) -> EventText {
    let mut event = EventText {
        text: String::new(),
        omitted_lines: 0,
        omitted_characters: 0,
    };
    let mut chars = 0;
    for (index, line) in lines.iter().enumerate() {
        let length = line.chars().count();
        if index > 0 && chars + 1 + length > MAX_EVENT_CHARS {
            event.omitted_lines = lines.len() - index;
            break;
        }
        if index > 0 {
            event.text.push('\n');
            chars += 1;
        }
        if length > MAX_EVENT_CHARS {
            event.text.extend(line.chars().take(MAX_EVENT_CHARS));
            event.omitted_characters = length - MAX_EVENT_CHARS;
            chars += MAX_EVENT_CHARS;
        } else {
            event.text.push_str(line);
            chars += length;
        }
    }
    event
}

/// Bytes of output cut into lines.
#[derive(Default)]
struct Lines {
    partial: Vec<u8>,
}

impl Lines {
    /// The lines `bytes` completes. A line longer than [`MAX_LINE_BYTES`]
    /// is cut.
    fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for &byte in bytes {
            if byte == b'\n' {
                lines.push(decode(std::mem::take(&mut self.partial)));
            } else {
                self.partial.push(byte);
                if self.partial.len() >= MAX_LINE_BYTES {
                    lines.push(decode(std::mem::take(&mut self.partial)));
                }
            }
        }
        lines
    }

    /// The last line, when the output did not end with a line break.
    fn rest(&mut self) -> Option<String> {
        (!self.partial.is_empty()).then(|| decode(std::mem::take(&mut self.partial)))
    }
}

fn decode(mut bytes: Vec<u8>) -> String {
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_cut_into_lines() {
        let mut lines = Lines::default();
        assert_eq!(lines.feed(b"one\ntw"), ["one"]);
        assert_eq!(lines.feed(b"o\r\nthree"), ["two"]);
        assert_eq!(lines.rest(), Some("three".to_string()));
        assert_eq!(lines.rest(), None);
        let long = vec![b'x'; MAX_LINE_BYTES + 10];
        let cut = lines.feed(&long);
        assert_eq!(cut.len(), 1);
        assert_eq!(cut[0].len(), MAX_LINE_BYTES);
        assert_eq!(lines.rest().unwrap().len(), 10);
    }

    #[test]
    fn an_event_carries_what_fits_and_counts_the_rest() {
        let lines: Vec<String> = vec![
            "a".repeat(6_000),
            "b".repeat(3_000),
            "c".repeat(2_000),
            "d".into(),
        ];
        let event = event_text(&lines);
        assert_eq!(
            event.text,
            format!("{}\n{}", "a".repeat(6_000), "b".repeat(3_000))
        );
        assert_eq!((event.omitted_lines, event.omitted_characters), (2, 0));
        // A line that alone is too long is cut, and the event says by how
        // many characters; the lines after it do not fit.
        let event = event_text(&["x".repeat(MAX_EVENT_CHARS + 5)]);
        assert_eq!(event.text.len(), MAX_EVENT_CHARS);
        assert_eq!((event.omitted_lines, event.omitted_characters), (0, 5));
        let event = event_text(&["é".repeat(MAX_EVENT_CHARS + 340), "next".into()]);
        assert_eq!(event.text.chars().count(), MAX_EVENT_CHARS);
        assert_eq!((event.omitted_lines, event.omitted_characters), (1, 340));
        let event = event_text(&["short".to_string(), "x".repeat(MAX_EVENT_CHARS + 5)]);
        assert_eq!(event.text, "short");
        assert_eq!((event.omitted_lines, event.omitted_characters), (1, 0));
    }

    fn limits() -> Limits {
        Limits::default()
    }

    /// The events `budget` delivers of those that come at `times`, in
    /// milliseconds after `start`: `Some(dropped)` for one that passes.
    fn admitted(budget: &mut Budget, start: Instant, times: &[u64]) -> Vec<Admitted> {
        times
            .iter()
            .map(|at| budget.admit(start + Duration::from_millis(*at)))
            .collect()
    }

    #[test]
    fn the_budget_holds_ten_events_and_gains_one_every_two_seconds() {
        let start = Instant::now();
        let mut budget = Budget::new(limits(), start);
        // Ten at once pass, the eleventh is dropped.
        let burst = admitted(&mut budget, start, &[0; 11]);
        assert_eq!(burst[..10], [Admitted::Passed { dropped: 0 }; 10]);
        assert_eq!(burst[10], Admitted::Dropped);
        // Two seconds after the first event one more has been gained: the
        // event that takes it comes with the number dropped before it.
        assert_eq!(
            admitted(&mut budget, start, &[1_000, 1_999, 2_000, 2_001, 4_000]),
            [
                Admitted::Dropped,
                Admitted::Dropped,
                Admitted::Passed { dropped: 3 },
                Admitted::Dropped,
                Admitted::Passed { dropped: 1 },
            ]
        );
        // It gains no more than it holds: after a long quiet time ten pass.
        let later = admitted(&mut budget, start, &[600_000; 11]);
        assert_eq!(later[..10], [Admitted::Passed { dropped: 0 }; 10]);
        assert_eq!(later[10], Admitted::Dropped);
    }

    #[test]
    fn events_dropped_for_more_than_thirty_seconds_stop_the_monitor() {
        let start = Instant::now();
        let mut budget = Budget::new(limits(), start);
        admitted(&mut budget, start, &[0; 10]);
        // Four events a second: one passes every two seconds, the others
        // are dropped, from the first quarter second on.
        let mut stopped = None;
        let mut passed = 0;
        for tick in 1..=200u64 {
            let at = tick * 250;
            match budget.admit(start + Duration::from_millis(at)) {
                Admitted::Passed { dropped } => {
                    passed += 1;
                    assert_eq!(dropped, 7, "at {at} ms");
                }
                Admitted::Dropped => {}
                Admitted::Stop(stop) => {
                    stopped = Some((at, stop));
                    break;
                }
            }
        }
        // The first was dropped at 250 ms, so the one dropped at 30,250 ms
        // is not yet more than 30 seconds later and the next one is. The
        // events that passed in between did not start the time anew. The
        // stop counts the two dropped since the last one that passed.
        let (at, stop) = stopped.expect("the monitor is stopped");
        assert_eq!(at, 30_500);
        assert_eq!(passed, 15);
        assert_eq!(
            stop,
            TooMuchOutput {
                dropped: 2,
                seconds: 30
            }
        );
    }

    #[test]
    fn a_pause_or_a_full_budget_starts_the_thirty_seconds_anew() {
        let start = Instant::now();
        let mut budget = Budget::new(limits(), start);
        admitted(&mut budget, start, &[0; 10]);
        assert_eq!(admitted(&mut budget, start, &[100]), [Admitted::Dropped]);
        // 25 seconds of dropping, then a pause of more than six seconds:
        // the event after it passes (the budget gained three), and events
        // dropped after it count their thirty seconds from their own first.
        let busy: Vec<u64> = (1..=100).map(|tick| 100 + tick * 250).collect();
        assert!(
            !admitted(&mut budget, start, &busy)
                .iter()
                .any(|admitted| matches!(admitted, Admitted::Stop(_)))
        );
        let after_pause = 25_100 + 6_001;
        assert!(matches!(
            budget.admit(start + Duration::from_millis(after_pause)),
            Admitted::Passed { .. }
        ));
        let again: Vec<u64> = (1..=100).map(|tick| after_pause + tick * 250).collect();
        assert!(
            !admitted(&mut budget, start, &again)
                .iter()
                .any(|admitted| matches!(admitted, Admitted::Stop(_))),
            "25 seconds after the pause is not yet too long"
        );
        // A pause no longer than six seconds does not: it goes on counting.
        let mut budget = Budget::new(limits(), start);
        admitted(&mut budget, start, &[0; 11]);
        let slow: Vec<u64> = (1..=5).map(|tick| tick * 6_000).collect();
        // One event every six seconds finds the budget gaining three each
        // time, so nothing is dropped and the budget fills up again.
        assert!(
            admitted(&mut budget, start, &slow)
                .iter()
                .all(|admitted| matches!(admitted, Admitted::Passed { .. }))
        );
        // A full budget ends the dropping time as well.
        let mut budget = Budget::new(limits(), start);
        admitted(&mut budget, start, &[0; 11]);
        assert!(budget.dropping_since.is_some());
        // Twenty seconds later the budget is full again.
        assert_eq!(
            admitted(&mut budget, start, &[20_000]),
            [Admitted::Passed { dropped: 1 }]
        );
        assert_eq!(budget.dropping_since, None);
    }

    #[test]
    fn a_text_gets_its_values_where_it_names_them_and_after_it_where_it_does_not() {
        let needed = [("events", "3"), ("seconds", "31")];
        let offered = [("s", "s")];
        assert_eq!(
            fill("{events} event{s} in {seconds}s", &needed, &offered),
            "3 events in 31s"
        );
        // A value the text has no place for follows it; an offered one
        // does not.
        assert_eq!(
            fill("some text for {events}", &needed, &offered),
            "some text for 3\nseconds: 31"
        );
        assert_eq!(
            fill("no place at all", &needed, &offered),
            "no place at all\nevents: 3\nseconds: 31"
        );
        // Other braces stay, and a value is not read again.
        assert_eq!(
            fill("{other} {events} {", &[("events", "{seconds}")], &[]),
            "{other} {seconds} {"
        );
        assert_eq!(fill("", &[], &[]), "");
    }

    #[test]
    fn a_time_limit_is_named_as_a_duration() {
        for (ms, text) in [
            (1_000, "1s"),
            (2_500, "2s"),
            (45_000, "45s"),
            (60_000, "1m"),
            (61_000, "1m 1s"),
            (90_000, "1m 30s"),
            (300_000, "5m"),
            (600_000, "10m"),
            (3_600_000, "1h"),
            (3_723_000, "1h 2m 3s"),
            (400, "0s"),
        ] {
            assert_eq!(duration_text(Duration::from_millis(ms)), text);
        }
    }

    /// A notice is the text of its slot with the values it needs: here
    /// with the text the slot has, whatever that is.
    fn holds(notice: &str, key: &str, values: &[(&str, &str)]) {
        let text = placeholder::prompt_todo(key);
        let fixed = text.split('{').next().unwrap();
        assert!(notice.contains(fixed), "{key}: {notice}");
        for (name, value) in values {
            assert!(
                notice.contains(value),
                "{key} lacks {name} = {value}: {notice}"
            );
            assert!(!notice.contains(&format!("{{{name}}}")), "{key}: {notice}");
        }
    }

    #[test]
    fn the_notices_of_dropped_events_carry_their_slots_text_and_their_numbers() {
        holds(
            &dropped_notice(5),
            "Monitor.notice.suppressed",
            &[("events", "5")],
        );
        assert_ne!(dropped_notice(5), dropped_notice(6));
        let stop = TooMuchOutput {
            dropped: 4,
            seconds: 31,
        };
        holds(
            &stopped_notice(stop, "watch"),
            "Monitor.notice.stopped_for_output",
            &[("events", "4"), ("seconds", "31")],
        );
    }

    #[test]
    fn the_notice_at_the_time_limit_carries_its_slots_text_the_duration_and_the_events() {
        let limit = Duration::from_secs(90);
        holds(
            &expiry_notice(limit, 3, None, "watch"),
            "Monitor.notice.expired",
            &[("duration", "1m 30s"), ("events", "3")],
        );
        // With events the errors are not mentioned.
        let file = Path::new("/tmp/tasks/m1.output");
        assert_eq!(
            expiry_notice(limit, 3, Some(file), "watch"),
            expiry_notice(limit, 3, None, "watch")
        );
        let quiet = expiry_notice(limit, 0, None, "watch");
        holds(
            &quiet,
            "Monitor.notice.expired_without_events",
            &[("duration", "1m 30s")],
        );
        assert!(!quiet.contains("{stderr}"), "{quiet}");
        let with_errors = expiry_notice(limit, 0, Some(file), "watch");
        holds(
            &with_errors,
            "Monitor.notice.expired_without_events",
            &[("duration", "1m 30s")],
        );
        let sentence = placeholder::prompt_todo("Monitor.notice.expired_without_events.stderr");
        assert!(
            with_errors.contains(sentence.split('{').next().unwrap()),
            "{with_errors}"
        );
        assert_ne!(with_errors, quiet);
        assert!(!with_errors.contains("{stderr}"), "{with_errors}");
        assert!(!with_errors.contains("{output_file}"), "{with_errors}");
    }

    #[test]
    fn the_notices_of_a_socket_carry_their_slots_text_and_their_values() {
        holds(
            &socket_error_notice("the line is dead"),
            "Monitor.notice.ws_error",
            &[("error", "the line is dead")],
        );
        holds(
            &closed_notice(1000, "done"),
            "Monitor.notice.ws_closed",
            &[("code", "1000"), ("reason", "done")],
        );
        let abnormal = closed_notice(CLOSED_ABNORMALLY, "");
        holds(&abnormal, "Monitor.notice.ws_closed", &[("code", "1006")]);
        assert!(!abnormal.contains("{close}"), "{abnormal}");
        holds(
            &upgrade_rejected_notice(403, "ws://localhost:1/feed"),
            "Monitor.notice.ws_upgrade_rejected",
            &[("status", "403")],
        );
    }

    /// The sentence on errors stands where the text of the notice has
    /// `{stderr}`, with a space after it, and after the text otherwise.
    #[test]
    fn values_are_placed_as_a_text_asks() {
        assert_eq!(
            fill(
                "Quiet for {duration}. {stderr}Arm it again.",
                &[("duration", "2s")],
                &[("stderr", "It wrote errors. ")]
            ),
            "Quiet for 2s. It wrote errors. Arm it again."
        );
        assert_eq!(
            fill(
                "Quiet for {duration}. {stderr}Arm it again.",
                &[("duration", "2s")],
                &[("stderr", "")]
            ),
            "Quiet for 2s. Arm it again."
        );
    }
}
