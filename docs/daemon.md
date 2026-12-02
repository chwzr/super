# The SUPER daemon

`super daemon run` keeps every SUPER session on a machine alive in one
long-running process. Clients (the terminal, the macOS app, `super daemon
status`) connect to it over a local Unix socket, attach to a session, and
speak the RPC protocol from [rpc.md](rpc.md) to it. A session outlives the
client that started it; any client can attach to any session; a session the
daemon unloaded can always be resumed.

On macOS the SUPER app bundles the daemon and registers it with launchd. On
Linux `super install` registers a systemd user unit (see
[On Linux](#on-linux-a-systemd-user-service)). Signed in to the platform,
`super` in a terminal attaches to the daemon (see
[The terminal](#the-terminal)); running `super` without a daemon or without
an account works as it always did.

## Commands

| Command | What it does |
| --- | --- |
| `super daemon run [--socket PATH]` | Run in the foreground until `shutdown`, SIGTERM or SIGINT. Exit 0 on a deliberate stop, 1 on any error. Refuses to start while another daemon holds `~/.super/run/daemon.lock`. |
| `super daemon status [--socket PATH]` | Print version, pid, uptime, sessions and the clients connected besides itself. Exit 1 when no daemon answers, 2 when it refuses the protocol. |
| `super daemon stop [--socket PATH]` | Ask the daemon to shut down, or send SIGTERM to the pid in the lock file when the socket is dead or the daemon speaks another protocol version. |
| `super install` | Linux: write the systemd user unit, enable it and start the daemon. |
| `super uninstall` | Linux: stop and disable the unit and remove it. |

Without `--socket` every command uses `SUPER_DAEMON_SOCKET` when it is set,
else `~/.super/run/daemon.sock`; the lock sits beside a socket given either
way. `SUPER_DAEMON_PROTOCOL_VERSIONS=3-4 super daemon run` makes a daemon
advertise another protocol range, to see what clients say to a newer or
older daemon.

## Files

| Path | Purpose |
| --- | --- |
| `~/.super/run/daemon.sock` | The socket. Directory mode 0700, socket 0600; a peer with another uid is refused. |
| `~/.super/run/daemon.lock` | Exclusive lock with the daemon's pid inside. |
| `~/.super/agent/logs/daemon.log` | Log, rotated at 5 MiB keeping `daemon.log.1`. `SUPER_LOG=daemon=debug` adds detail. Never contains tokens, prompts or record bodies. |
| `~/.super/agent/sessions/` | The session files, shared with the terminal. |
| `~/.super/agent/machine.json` | `{"machineId": "01J…", "name": "mbp", "platform": "macos"}`: which machine this is, created when the daemon or a signed-in `super` first starts and shared between them. `/remote name <name>` changes the name. When only `host.json`, the file of earlier versions, exists, its id is taken over once and `host.json` is left where it is. |
| `~/.super/agent/settings.json` | `{"daemon": {"idleUnloadMinutes": 60, "attach": true}}`: minutes an idle, unattached session stays loaded (`0` keeps sessions loaded until stopped); whether `super` in a terminal attaches to the daemon when signed in. `mode` (`advanced` or `basic`, with the `subagents` and `workflows` switches) is read when the daemon creates or loads a session. A change of these three in `/settings` of an attached terminal reaches the session the terminal shows at once (the terminal sends `set_mode`), as it does for a session the terminal runs itself; the daemon's other sessions keep theirs until they are loaded again. |
| `~/.super/agent/agents/`, `.super/agents/` | Agent type definition files, the project's only in a trusted project: read when the daemon creates or loads a session. |
| `~/.config/systemd/user/super-daemon.service` | Linux: the unit `super install` writes (`$XDG_CONFIG_HOME/systemd/user` when that is set). |

The daemon is started by launchd or systemd with a bare environment, so it
reads the login shell's PATH once at start and uses it for every session's
tools. `Bash` and `Monitor` also start their shell from the user's profile
(a login shell, or for Bash and `sh` the files a login shell reads), so a
command reads the profile as it would in a terminal; the folders of
the daemon's PATH come first again after the profile, and the profile's
other folders follow them.

## On Linux: a systemd user service

```sh
super install     # write the unit, enable it, start the daemon
super uninstall   # stop and disable the unit, remove it
```

`super install` writes `~/.config/systemd/user/super-daemon.service`:

```ini
# Written by `super install`; `super uninstall` removes it.
[Unit]
Description=SUPER daemon: hosts this user's SUPER sessions
Documentation=https://github.com/chwzr/super/blob/main/docs/daemon.md

[Service]
ExecStart=/home/felix/.local/bin/super daemon run
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
```

then runs `systemctl --user daemon-reload` and `systemctl --user enable --now
super-daemon`, waits up to ten seconds for the daemon to answer on its
socket, and prints the unit path, the binary it runs and the unit's state.
`ExecStart` is the binary you ran `super install` with, or the `super` on
your PATH when that is a symlink to it (Homebrew), so an upgrade keeps the
unit working. A path with spaces is quoted; systemd cannot run one with a
quote, a backslash or a `$` in it, so `super install` refuses those before
writing anything. Running `super install` again is safe: the same unit is
only enabled and started, a different one (super moved) replaces it and
restarts the daemon.

The daemon now starts with your systemd user manager, which runs from your
first login to your last logout. On an always-on machine (a server, a box you
reach over SSH) keep the manager, and the daemon, running without a login:

```sh
loginctl enable-linger <user>    # may ask for sudo
```

- `super daemon status` ends with the unit's line, for example
  `service  enabled, active (/home/felix/.config/systemd/user/super-daemon.service)`,
  also when no daemon answers.
- `Restart=on-failure` brings the daemon back five seconds after a crash.
  `super daemon stop` and `systemctl --user stop super-daemon` exit 0, which
  systemd takes as a deliberate stop: the daemon stays down until the next
  login or `systemctl --user start super-daemon`.
- After `super update`, `systemctl --user restart super-daemon` runs the new
  version.
- Start failures are in `journalctl --user -u super-daemon`; the daemon's own
  log is `~/.super/agent/logs/daemon.log`.
- A daemon you started by hand keeps the lock: the unit retries every five
  seconds until `super daemon stop` ends the other one.

`super uninstall` runs `systemctl --user disable --now super-daemon`, removes
the unit file, reloads systemd and clears a failed state. With nothing
installed it says so. Without a reachable user manager it removes the unit
file and its `default.target.wants` link and says that nothing was stopped.

Without systemd, or without a user manager for your login (inside many
containers, or after `su`), `super install` writes nothing and says what is
missing; run `super daemon run` under the service manager you use instead.
On macOS `super install` refuses: the daemon ships with the SUPER app, which
registers it with launchd.

## The connection

One JSON object per line, `\n` separated, exactly as in [rpc.md](rpc.md).
The first line must be `hello`; anything else is answered with an error and
the connection closes.

```json
{"id":"1","type":"hello","client":"tui","name":"Terminal","version":"0.0.40","protocolVersions":[2,2]}
{"type":"response","id":"1","command":"hello","success":true,"data":{"protocolVersion":2,"daemonVersion":"0.0.41","machineId":"01J…","machineName":"mbp","platform":"macos","pid":4242,"startedAt":"2026-10-29T09:00:00Z"}}
```

`client` is `tui`, `cli`, `macos`, `ios` or `other`. `name` is what other
clients see as the origin of your commands and approvals (`by: "Terminal"`).
`taskControls: true` says that the client shows a stop control for each
background task: its `abort` then cancels the turn only, and it stops a
task with `stop_task`. A client that leaves it out also stops the session's
background tasks with `abort` ([rpc.md](rpc.md#background-tasks)). The
full-screen terminal says `true`, the line-based front end leaves it out.
`protocolVersions` is `[min, max]`; the daemon answers with the highest
version both sides speak. With no overlap the response fails with
`"this SUPER daemon speaks protocol 3 to 4; this client speaks 2"` and
`data.protocolVersions` naming the daemon's range, then the connection closes.
Additive changes (new commands, optional fields, events) never bump the
version; a breaking change bumps it and the daemon keeps the previous version
for one release. The version is 2. It names the machine, `machineId` and
`machineName` where version 1 said `hostId` and `hostName`, and it is the
exception to that rule: no daemon speaks version 1 any more, so the daemon
and its clients are updated together.

A connection is attached to at most one session. After `attach`, session
commands (`prompt`, `get_state`, `get_entries`, `answer_approval`, ...) go to
that session unchanged and its events come back unchanged. A session command
on an unattached connection fails with `not attached to a session`. The
daemon refuses `switch_session` and `new_session`, which would put another
file, or none, under the hosted session: a client opens another session with
`resume_session` or `attach` and starts one with `create_session`.
Daemon-level commands work at any time; daemon-level events reach every
connection.

## Daemon-level commands

| Command | Payload | Response `data` |
| --- | --- | --- |
| `status` | | `daemonVersion`, `protocolVersions`, `machineId`, `machineName`, `platform`, `pid`, `startedAt`, `uptimeSeconds`, `hostedSessions`, `storedSessions`, `clients`, `socketPath`, `sessionDir` |
| `list_sessions` | `cwd?` | `sessions`: hosted and stored sessions, newest first |
| `list_workspaces` | | `workspaces`: `{path, name, sessionCount, latestState, latestModifiedAt}` derived from the sessions' directories |
| `list_directories` | `path` | `path`, `directories`: `{name, path}` for the subdirectories, hidden ones skipped |
| `create_session` | `cwd`, `model?`, `provider?`, `thinkingLevel?`, `name?` | `session` |
| `resume_session` | `sessionId` | `session`; loads a stored session |
| `attach` | `sessionId` | `session`, `previousSessionId`; loads the session when stored, switches when already attached |
| `detach` | | `sessionId` |
| `stop_session` | `sessionId` | `sessionId`; aborts the turn and unloads, the file stays; a session in a worktree it made asks first (below) |
| `subscribe_agent` | `agent` | `agent`, `sessionId`; from now on this connection gets the events of the attached session's agent at the path `agent` as `agent_event` lines (below) |
| `unsubscribe_agent` | `agent` | `agent`, `subscribed`: whether its events were sent |
| `shutdown` | | the daemon exits 0 |

A session:

```json
{"sessionId":"a1b2c3d4","cwd":"/Users/felix/dev/super","workspace":"/Users/felix/dev/super",
 "sessionFile":"/Users/felix/.super/agent/sessions/--Users-felix-dev-super--/2026…_a1b2c3d4.jsonl",
 "name":null,"firstMessage":"Fix the login bug","state":"working","blockedReason":null,
 "hosted":true,"attachedClients":2,"model":"super/gpt-5","thinkingLevel":"medium",
 "modifiedAt":"2026-10-29T11:58:03Z"}
```

`state` is `idle`, `working` or `blocked` (an approval is waiting;
`blockedReason` is its title) for a hosted session and `ended` for a stored
one. Ended means "not loaded", never "gone". `model` and `thinkingLevel` are
null for a stored session.

## Daemon-level events

| Event | Payload | When |
| --- | --- | --- |
| `session_created` | `session` | after `create_session` |
| `session_updated` | `session` | state, name, model, thinking level or attached-client count changed |
| `session_ended` | `sessionId`, `reason` (`stopped`, `idle`, `shutdown`) | the session was unloaded; attached connections become unattached |
| `daemon_shutdown` | `reason` | the daemon is about to exit |

### An agent's events

A connection attached to a session follows one of its agents live with
`subscribe_agent`. `agent` is the agent's `path` as `get_agents` gives it:
the agent's id, or the ids from the session down joined by `/` for an agent
at any depth ([rpc.md](rpc.md#agents)); a stored agent is loaded for it.
From then on each event of the agent's session reaches the connection as
one line,

```json
{"type":"agent_event","agent":"a1b2c3d4e/a5f6g7h8i","event":{"type":"message_end","message":{…}}}
```

where `event` is exactly what the agent's session emits and what its nested
`events` stream on the platform carries (`agent_start` … `agent_settled`),
for every later run of the agent too. Only the connection that subscribed
gets them, so a client that never subscribes sees nothing new. The
subscription ends with `unsubscribe_agent`, `detach`, another `attach`, the
session's end and the end of the connection. Subscribing on an unattached
connection fails with `not attached to a session`, and to a path no agent
has with the sentence `get_agent_entries` gives. Read the agent's
transcript so far with `get_agent_entries`; the events come from the moment
of the subscription. These are new commands, so the protocol version stays
2. Over the platform the two commands answer `not available over the
platform`: a remote client follows the agent's nested `events` stream.

## Lifecycle

- `create_session` writes the session file (its header) at once, so a
  session stopped before its first message can be resumed and attached to by
  id. Once unloaded, such an empty session is left out of the listings, as
  the terminal's session picker leaves it out.
- A hosted session with no attached client, in state `idle`, with no command
  or event for `idleUnloadMinutes` is unloaded and reported as `ended`.
  `attach` or `resume_session` loads it again with its full history. A
  `working` or `blocked` session is never unloaded, and neither is one with
  a running background task, a pending wake-up or a task's notice that waits
  for a turn. A notice that arrives while the session is idle starts a run
  in the daemon, which every attached client sees like any other run.
- While hosting a session the daemon holds `<file>.jsonl.lock` beside it and
  refuses a file another process holds (`session a1b2c3d4 is open in another
  process`). A `super` running the engine in-process (terminal, `-p`,
  `--mode json`, `--mode rpc`, `super acp`) holds the same lock on the file
  it writes, so the two never append to one file: it refuses to start on a
  file the daemon hosts, and the session picker, `switch_session` and ACP
  `session/load` refuse to open one. A session the daemon hosts takes no
  `switch_session`, so it never opens a file another process holds.
- `shutdown`, SIGTERM and SIGINT abort in-flight turns, unload every session
  and exit 0. After a restart nothing is hosted; sessions load lazily.
- Workflow approvals are asked as `approval_request` events and answered with
  `answer_approval` from any attached client; `approval_resolved.by` names the
  client's `hello.name`. A workflow the model starts then runs in the
  daemon's session as a background task, so the daemon keeps the session
  loaded until it ends; its script and journal are stored in the folder
  beside the session's file (`<file without .jsonl>/workflows/`), the
  journal call by call as each starts and ends, and a run the session started before
  it was loaded again can be resumed from there. A run that a `shutdown` or
  `stop_session` cut off is announced once, as stopped, when the daemon
  loads the session again.
- The daemon builds a session's skills with it, as the terminal does; in the
  advanced mode the model loads them with `Skill`. A prompt that names
  skills (`/name` at its start, `$name`) is expanded by the daemon's session,
  whichever client sent it, and every client shows the prompt as typed (the
  message's `typed`). `firstMessage` of a session is what was typed too.
- A wake-up the model schedules with `ScheduleWakeup` runs in the daemon's
  session: it keeps the session loaded until it is due, then queues its
  prompt, which starts a run that every attached client sees. It is stored
  with the session, and so is a self-paced loop. When the daemon shuts down
  while wake-ups are pending, it writes when each is due to
  `daemon-wakeups.json` in the folder of sessions; the next daemon loads each
  of those sessions at that time (at once when it has passed), and the
  session's wake-up fires. A session a client loads again brings its
  wake-up back too.
- A session that moved into a worktree with `EnterWorktree` works there
  until `ExitWorktree`. When a client stops it with `stop_session` while it
  works in a worktree it made, the daemon first asks every client an
  `approval_request` of kind `worktree` with the choices `keep` and
  `remove`, and unloads the session once one answers or after a minute
  without an answer, keeping the worktree then. A session unloaded while
  idle, or by `shutdown`, keeps its worktree without asking, and works in it
  again when the daemon loads it again: the worktree is stored with the
  session. If its folder is gone by then, the session works in its own
  folder and says so once (`worktree_changed` with `missing`).
- The agents a hosted session starts run inside it, in the daemon, and are
  stored in the folder beside its file (`<file without .jsonl>/agents/`).
  They are not sessions of their own: `list_sessions`, `status`'s
  `storedSessions`, `resume_session` and the platform's registry leave them
  out. A session the daemon loads again rebuilds its agents from that
  folder, so the model's `ListAgents` lists them and `SendMessage` resumes
  one; a client lists them with `get_agents` and reads one's transcript with
  `get_agent_entries` on the session ([rpc.md](rpc.md#agents)). The agents
  of the session's workflow runs and the child sessions of its loop and
  autoresearch jobs are stored, listed, read and mirrored the same way, with
  an `origin` that names the run or the job. An agent that still ran when the
  daemon stopped counts as `stopped`.

## The terminal

`super` in a terminal attaches to the daemon instead of running the engine
itself when all of these hold:

- it is signed in to the SUPER platform, `remote.enabled` is not false and
  `daemon.attach` is not false;
- it is a plain interactive run: no `-p`, `--mode`, subcommand, `--no-remote`
  or `--no-session`, and none of the options that shape how the engine is
  built (`--tools`, `--skill`, `--system-prompt`, `--approve`,
  `--session-dir`, `--resume`, `--fork`, ...);
- a daemon answers on the socket, or one is registered to start (below).

It then picks a session in the current directory: `super` joins the newest
session the daemon is running there, else creates one (with `--model`,
`--provider`, `--thinking` and `--name` when given, which always create a
new session); `super -c` attaches to the newest session there, loading a
stored one; `super --session <id or file>` attaches to that session.
Message arguments, `@file` included, become the first prompt.

In a terminal `super` then runs its usual TUI on the daemon's session: the
same editor, slash commands, pickers and rendering, with the engine in the
daemon. The TUI builds its own tools, settings and skills as always, and its
session becomes a view of the daemon's:

- On attach it reads the daemon's entries (`get_entries`) and shows the
  whole transcript, the way the apps show it: messages, thinking, tool calls
  with their output, `!` commands, compactions. A turn in flight streams in
  from its next event; a question the daemon is waiting on opens as a
  picker.
- Prompts, steers, follow-ups, esc and ctrl+c (abort, with the queued text
  back in the editor), `/model`, `/thinking`, shift+tab, `/compact` and
  `/name` go to the daemon over the socket, in the order they were made.
  Esc and ctrl+c cancel the turn only: the session's background tasks keep
  running in the daemon. `/tasks` lists the running ones, as the daemon
  reports them, and `x` there stops one (`stop_task`). The footer line
  counts them and names the key that stops them all (`Ctrl+B` unless
  `stopBackgroundTasks` is bound to another key), which sends `stop_task`
  for each.
  The session's events come back and are rendered by the same code that
  renders an in-process run, so the footer, the context meter and the cost
  follow what the daemon records. After `EnterWorktree` the footer names the
  worktree's branch, as it does in-process (`worktree_changed`, and
  `get_state` for a terminal that attaches later).
- `!command` runs in the daemon, in the session's directory, or in its
  worktree while it works in one, with the daemon's environment, which
  records it for the next model request; `!!command` stays out of the
  context and runs in the terminal, in the same folder.
- `/session` names the daemon's session file and `/remote` reports the
  attachment: the daemon, not the terminal, keeps the session visible in the
  apps.
- `/sessions` switches to any other session, on this machine or another one
  (below). `/new` starts a new session in the daemon and switches to it.
  `/resume`, `/fork`, `/clone`, `/tree`, `/import`, `/fast`, `/loop`,
  `/autoresearch`, `/jobs` and saved workflows work on a session in the
  terminal's own process and say so while attached; `super --no-remote`
  runs one.
- ctrl+d, `/quit` and closing the terminal (SIGHUP) detach: the session keeps
  running in the daemon, a turn in flight included, and `super` in the same
  directory attaches to it again with the full transcript.

Several clients can be attached to one session. Every client receives every
event, and after each command a client sends the daemon announces it to all
of them as `command_applied` ([rpc.md](rpc.md#events)) with the client's
`hello.name`: the terminal calls itself `Terminal (ttys003)` after its tty.
Every terminal shows a command another client ran exactly as the same
command typed there: a prompt that started a run is the user message, a
queued one appears when the run takes it, `set_thinking_level` reads
`thinking level set to low` as after `/thinking low`, `set_session_name` as
after `/name`, `bash` as after `!`; model
changes, compactions and aborts show through their events, as typed ones do.
The title a terminal generates from the first prompt goes to the daemon as
`set_session_name` with `auto: true`; the other terminals take it as the
title without a line, as a title generated in-process never shows one.
The internal command name and the origin never appear in the transcript, so
a resumed session, whose file records no origins, reads like the live one.
An approval the daemon asks (a workflow's cost gate, or the question whether
to keep a session's worktree when a client stops the session) opens as a
picker in every attached terminal; the first answer wins, the daemon names the
answering client in `approval_resolved.by`, and every terminal closes its
picker and shows the answer the same way (`workflow cancelled`). Esc on the
picker answers `cancel`.

When the connection drops (the daemon crashed, was restarted or stopped),
the TUI says so, marks the footer `♦ daemon…` and reconnects for about eight
seconds, starting a registered daemon on demand, attaches to the same
session again (a restarted daemon loads it from its file) and redraws the
transcript from the daemon's entries. When no daemon comes back it offers to
continue in this process: the TUI opens the session file itself, holds its
lock as an in-process `super` does, and goes on from there. If another
process holds the file by then, it says so instead. Quitting without taking
the session in says that the daemon is gone and that `super -c` resumes the
session. When another client stops the session, the next message loads it
again.

With piped input or output `super` uses a line-based front end instead: the
reply streams as it arrives, every tool call is one line named as the
full-screen terminal names it (a file tool by its file, relative to the
session's folder inside it, an `Agent` call by its description), a task's
notice, a monitor's event, an agent's message, a wake-up and a loop's round
are one line each (live and in the recent history it shows on attaching),
an approval is asked as numbered choices (also one that was waiting when it
attached) and each line is sent as a prompt,
or as a steer while the session works. It exits once the session settles after the last
line; Ctrl+C aborts the turn, and while no turn runs it stops the session's
background tasks ("stopped N background tasks"), as this front end has no
stop control for one task, and detaches when none runs. `/detach` and end of
input detach, `/stop` stops the session, `/sessions` switches to another one
(below).

When no daemon answers and none can be started, `super` runs in-process as
it always did (`--verbose` says why). When the daemon speaks another
protocol version, `super` stops with the skew message below; `super
--no-remote` runs without the daemon until the update.

### Starting on demand

When the default socket is dead, the client asks the service manager that
owns the daemon to start it, so the daemon keeps one supervisor however it
was started:

- macOS: `launchctl kickstart gui/<uid>/io.flxkpe.super.daemon` when
  `launchctl print gui/<uid>/io.flxkpe.super.daemon` finds the agent the
  SUPER app registers;
- Linux: `systemctl --user start super-daemon.service` when
  `systemctl --user cat super-daemon.service` finds the unit `super install`
  writes.

It then waits up to five seconds for the socket. Nothing registered means
no daemon, and nothing is started. A socket named by `SUPER_DAEMON_SOCKET`
other than the default is connected to, never started.

### Version skew

A daemon and a client with no protocol version in common cannot talk. The
client names both ranges and the update that fixes it, read from how this
`super` was installed:

```
the SUPER daemon speaks protocol 3 to 4, this build speaks 2: run `brew upgrade chwzr/tap/super`
```

| This `super` is | The hint |
| --- | --- |
| a symlink into (or inside) `SUPER.app/Contents/Helpers` | `managed by the SUPER app: update the app` |
| in a Homebrew cellar | ``run `brew upgrade chwzr/tap/super` `` |
| in `~/.local/bin` (or `SUPER_INSTALL_DIR`) from `install.sh`, or anywhere else | ``run `super update` `` |
| in `~/.cargo/bin` | ``run `cargo install --git https://github.com/chwzr/super super` `` |
| a build in a checkout's `target/` | `rebuild it from an up-to-date checkout` |

When the daemon is the older side the hint is about the daemon instead:
`update the SUPER app, which runs the daemon` on macOS, a restart on the
current build elsewhere. `super daemon status` prints the same message and
exits 2. `super update` refuses to replace a binary inside the app bundle
and says the app manages it.

### Moving a running session to the daemon: `/remote`

A `super` that runs its session in-process (no daemon when it started,
signed out, `--no-remote`, `daemon.attach: false`) hands that session to the
daemon with `/remote`, alias `/rc`. The apps then see it, and it keeps
running after the terminal closes. In order:

1. Signed out, it signs in to the platform first, with the device code flow
   `/login super` uses.
2. It connects to the daemon, or makes one available:
   - a daemon answering on the socket is used as it is;
   - a daemon registered with launchd or systemd is started there, as above;
   - on Linux with nothing registered it does what `super install` does and
     says so; without a systemd user manager it starts `super daemon run` in
     the background instead;
   - on macOS without the SUPER app's agent it explains that the app
     provides the daemon and stops;
   - a socket named by `SUPER_DAEMON_SOCKET` is connected to, never started.
3. It waits until the turn, queued messages, background requests that write
   the session, its background tasks, a self-paced loop and open questions
   are done: a session never moves mid-turn. The line it shows meanwhile
   says whether it waits for the turn, for the background tasks (which the
   stop key stops) or for the rest. `/remote cancel` keeps the
   session where it is. A pending wake-up does not hold it up: it comes along
   in the session's file, and the terminal lets go of it.
4. The terminal stops mirroring the session itself, lets go of the session
   file's lock, the daemon loads the session from its file
   (`resume_session`), and the terminal attaches to it. A new session with
   nothing written yet has no file; the daemon starts one in the same
   directory with the same model instead.

What the session read comes along: the daemon's copy takes its record of
reads back from the transcript, so its `Edit` and `Write` take a file the
session read while nobody changed it since ([README](../README.md#file-tools)).
The same holds whenever the daemon loads a session from its file. The folder
a `cd` left the shell in stays behind: the daemon's first `Bash` command
starts in the session folder ([README](../README.md#shell-tools)).

On screen that is one line, `♦ session a1b2c3d4 now runs in the SUPER daemon
(pid 4242) and shows up in the apps; this terminal is attached to it`, and the
same TUI carries on as the attached TUI described above, with the transcript
and the editor where they were: ctrl+d now detaches and leaves the session
running. The apps list the session a few seconds later.

A failure at any step (the sign-in, no daemon, a session file outside the
daemon's session directory, the daemon refusing to load it) is reported and
leaves the session running in the terminal as before, with its lock taken
back and its mirror restarted. Should another process hold the file by then
(a daemon that loaded it after the terminal stopped waiting for it), the
terminal exits instead of writing beside it, and `super` attaches to the
session where it runs. `--no-session` sessions are refused (there is
no file to resume), and so is `remote.enabled: false` (the apps would not see
the session). In a terminal attached already, `/remote` and `/rc` report the
session and the daemon it is attached to. `/remote status`, `on`, `off` and `name`
still control the terminal's own mirror of an in-process session.

### Switching sessions: `/sessions`

`/sessions` lists every session the terminal can reach, grouped by machine,
then by workspace, with the apps' status model:

```
Sessions
● mbp  this machine
  super  /Users/felix/dev/super
→   ◐ working         Fix the login bug  current · 2m
    ○ idle            Add tests for the parser  1h
    + new session in super
  + new workspace on mbp…
● linuxbox  online
  api  /home/felix/api
    ? needs an answer Migrate the schema  Workflow approval required · 5m
↑/↓ move · enter open · type to filter · esc close
```

- This machine comes first, its sessions from the daemon over the socket
  (`list_sessions`). Signed in, other machines follow from the platform's
  registry, read with one `GET /api/registry`, online ones first. The
  platform says which machines are online (it heard from them in the last
  90 seconds) and which of them run a daemon; the terminal shows both as
  the platform says them. A session is `working`, `needs an answer`
  (blocked), `idle` or `ended` (not loaded); on a machine that is offline,
  a session that has not ended reads `offline`, since its last state may be
  stale. The time on a row is the session's last activity: `modifiedAt` on
  this machine, `lastActivityAt` on another one.
- Typing filters by title, workspace and machine; Enter opens the row under
  the cursor; Esc clears the filter, then closes.
- A session on this machine: the connection attaches to it and its last
  messages are replayed. The previous session keeps running in the daemon.
  An ended session is loaded.
- A session on another machine: the terminal drives it through the platform
  the way the apps do. Commands go to
  `sessions/{machineId}/{sessionId}/commands` with `t`, `from` (the device
  id of this terminal's sign-in), `name` (`Terminal on <machine>`) and `exp`
  headers; events and the answers come from its `events` stream and are
  rendered like a local session's. An ended session there is resumed first
  with `resume_session` on `machines/{machineId}/commands`, which needs a
  daemon on that machine. `/stop` stops it through its daemon; `/detach`
  stops following it and leaves it running.
- `+ new session in <workspace>` starts a session in that directory
  (`create_session`, over the socket or through
  `machines/{machineId}/commands`). `+ new workspace on <machine>…` browses
  the machine's directories with `list_directories`, starting at the parent
  of its newest workspace (the home directory on this machine), and starts
  a session in the one chosen. Both are offered for this machine when its
  daemon answers, and for another machine when the registry says that it is
  online and runs a daemon.
- When the daemon refuses the session picked (another process has its file
  open, say), the terminal stays attached to the session it showed.

In the full-screen TUI, in-process or attached, `/sessions` looks the same,
in place of the editor. Picking a session on this machine turns the TUI into
the attached TUI on it, in place as after `/remote`, with its transcript: a
session the TUI ran in-process stays saved (it is listed as ended and can
be picked again), one it was attached to keeps running in the daemon. A
session on another machine is shown by the line-based front end, which
takes over below the TUI's last frame on the same terminal. Switching waits
for no turn: while one runs it is refused.

## The client library

`super_daemon::client::DaemonClient` is the Rust client the terminal uses:

- `DaemonClient::connect(&info)` finds the socket (`SUPER_DAEMON_SOCKET`,
  else `~/.super/run/daemon.sock`) and says `hello` with `info`'s kind
  (`tui`, `cli`, ...), name, version and protocol range; `hello()` and
  `protocol_version()` report what the daemon answered.
  `connect_or_start(&info)` adds the start on demand.
- Typed calls for every daemon-level command: `status`, `list_sessions`,
  `list_workspaces`, `list_directories`, `create_session`,
  `resume_session`, `attach`, `detach`, `stop_session`, `shutdown`.
  `execute(command)` sends a session command to the attached session and
  returns its response.
- `take_events()` returns the connection's event stream: daemon-level
  events as `ClientEvent::Daemon`, the attached session's events, exactly
  as `--mode rpc` emits them, as `ClientEvent::Session`. `closed()`
  resolves when the daemon closes the connection.
- Errors say what happened: `NotRunning`, `Unavailable` (with the reason
  nothing was started), `Skew` (the message above), `Command` (a command
  that came back with `success: false`), `Closed`, `Timeout`, and
  `ForeignSocket`: the client only talks to a daemon running as the same
  user, wherever `SUPER_DAEMON_SOCKET` points.

`super_daemon::attached::RemoteSession` is what the TUI runs on: it takes an
attached `DaemonClient` and the TUI's own `AgentSession` and makes the
session a view of the daemon's. It implements `super_coding::SessionBackend`
(prompts, queued messages, abort, model, thinking level and compaction go
to the daemon in order), feeds the session's events, decoded with
`super_sdk::events::decode_session_event`, to the view's sink, keeps the
view's `SessionManager` a mirror of the daemon's entries
(`SessionManager::mirror`, `AgentSession::absorb_entries`), reports
approvals, `command_applied`, the connection and the session's end as
`AttachedNotice`s, reconnects on its own, and gives the engine back with
`release()` when no daemon comes back.

## Through the platform

While the user is signed in to the SUPER platform (and `remote.enabled` is
not false), the daemon keeps a link to it, checked every 30 seconds:

- The registry, which is rows in the platform's database, written over
  HTTP with the sign-in's bearer token:
  - `PUT /api/machines/{machineId}` with `{"name", "platform", "daemon":
    true}` announces the machine when the link starts, before anything
    else. `"daemon": true` lets the apps know that the daemon runs there
    before it has a session.
  - `PUT /api/machines/{machineId}/sessions` then carries the complete
    list of the sessions the daemon knows, `{"sessions": [{"id", …}]}`,
    hosted ones with their live state and stored ones as `ended`, in one
    request. The platform creates or replaces every session in it and
    removes this machine's daemon sessions that are not in it. The list
    goes out again only when the daemon lost events of its own.
  - `PUT /api/machines/{machineId}/sessions/{sessionId}` carries a session
    whenever it changed. The daemon keeps the newest state per session and
    tries a failed call again every 5 seconds.
  - `DELETE /api/machines/{machineId}/sessions/{sessionId}` takes a session
    out of the registry when it ends with nothing said in it (no first
    message and no name): there is nothing of it to open again.
  - `POST /api/machines/{machineId}/heartbeat` with `{"daemon": true}`
    follows every 30 seconds, on its own timer, whatever else is being
    sent. The platform lists a machine as online for 90 seconds after it
    last heard from it. While the machine is online it lists it as running
    a daemon for 90 seconds after the last announcement or heartbeat that
    said so; a machine that is off keeps what it said last, so the apps
    know that sessions can be started on it once it is back.

  A call the platform answers with 404 (it does not know the machine, or
  the machine was removed there) is followed by a new announcement and the
  complete list; a 401 stops the link like any rejected token. A session
  the platform refuses for what it says (another 4xx) is not sent again
  until it changes and holds up no other session; a list it refuses is
  sent session by session instead. Nothing is sent again on a schedule:
  the platform keeps a machine and its sessions until they are removed.

  A session carries `workspace`, `cwd`, `state`, `blockedReason`, `model`,
  `thinkingLevel`, `name`, `firstMessage`, `"daemon": true`, `"resumeArgv":
  ["super", "--session", <file>]` and `lastActivityAt`: when something was
  last said in it, RFC 3339 in UTC, which is its file's modification time
  (the `modifiedAt` of `list_sessions`). A state that differs from the one
  the platform has only in `lastActivityAt` is not sent, so the time moves
  with the next change: when a turn ends, not while it runs.

  ```
  PUT /api/machines/01J…/sessions/a1b2c3d4
  {"workspace":"/Users/felix/dev/super","cwd":"/Users/felix/dev/super","state":"idle",
   "blockedReason":null,"model":"super/gpt-5","thinkingLevel":"medium","name":null,
   "firstMessage":"Fix the login bug",
   "resumeArgv":["super","--session","/Users/felix/.super/agent/sessions/…_a1b2c3d4.jsonl"],
   "headless":false,"daemon":true,"lastActivityAt":"2026-11-12T16:00:12Z"}
  ```

  When the link stops, every session that had not ended is sent once more
  as `ended` (within three seconds); there is no goodbye for the machine,
  which goes offline when its heartbeats stop. A `super` that runs a
  session in-process writes the registry the same way for its one session:
  the announcement and the heartbeats without `daemon`, the session with
  `"daemon": false` and no complete list. When it exits, a session with
  something said in it stays listed as `ended`, with the `resumeArgv` that
  opens it again; one nothing was said in has no file and is removed.

- `sessions/{machineId}/{sessionId}/{events,entries,commands}`: every
  hosted session is mirrored exactly like a terminal session, from the
  moment it loads until it unloads. Its agents are mirrored the same way to
  streams nested under it,
  `sessions/{machineId}/{sessionId}/agents/{agentId}/{events,entries,commands}`
  (one level further for an agent's agent), from the moment an agent's
  session is loaded: when it starts, or when a stored one is resumed or
  read. An agent's `commands` stream answers reading commands only
  ([rpc.md](rpc.md#agents-1)). The registry gets no record for an agent.
- `machines/{machineId}/commands`: controllers append daemon-level commands
  here with the same headers as session commands (`t`, `from`, `name`,
  `exp`). `status`, `list_sessions`, `list_workspaces`, `list_directories`,
  `create_session`, `resume_session` and `stop_session` run exactly as over
  the socket; `hello`, `attach`, `detach`, `subscribe_agent`,
  `unsubscribe_agent` and `shutdown` answer
  `not available over the platform`. Expired commands are dropped and the
  cursor in `~/.super/agent/remote/cursors/` keeps a restarted daemon from
  running recent commands again.
- `machines/{machineId}/events`: the response to every machine command
  (with its `id`, also on a parse error) and every daemon-level event
  (`session_created`, `session_updated`, `session_ended`, `daemon_shutdown`).

Signing out, or a token the platform rejects, stops the link; signing in
again starts it within 30 seconds. The daemon never rewrites an event body,
so a platform error inside a model response (`budget_exceeded`,
`model_not_available`) reaches every client as it is.
