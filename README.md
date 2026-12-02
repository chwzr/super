# ♦ SUPER

[![Rust](https://img.shields.io/badge/Rust-stable-orange?logo=rust)](https://github.com/chwzr/super/blob/main/rust-toolchain.toml)
[![Downloads](https://img.shields.io/github/downloads/chwzr/super/total)](https://github.com/chwzr/super/releases)
[![npm SDK downloads](https://img.shields.io/npm/dm/@chwzr/super-agent-sdk?label=npm%20SDK%20downloads)](https://www.npmjs.com/package/@chwzr/super-agent-sdk)
[![npm WASM downloads](https://img.shields.io/npm/dm/@chwzr/super-agent-sdk-wasm?label=npm%20WASM%20downloads)](https://www.npmjs.com/package/@chwzr/super-agent-sdk-wasm)
[![crates.io SDK downloads](https://img.shields.io/crates/d/super-agent-sdk?label=crates.io%20SDK%20downloads)](https://crates.io/crates/super-agent-sdk)


A [ridiculously fast](#performance) terminal coding agent that keeps the interface simple and gives you
control of the model, tools, sessions, and automation.

SUPER has 45 built-in providers. These include the SUPER platform
(`supersovereign.eu`), OpenAI Codex (ChatGPT subscription), OpenAI API,
Anthropic OAuth (Claude subscription), Anthropic API, Meta Muse, Cursor,
Google, OpenRouter, Bedrock, Databricks, Snowflake, and GitHub Copilot.

You can also add OpenAI-compatible providers.

SUPER is built in Rust and based on incredible work from
[Pi](https://github.com/earendil-works/pi).

## Why SUPER

- **Start quickly.** The native terminal interface reaches its first warm frame
  in about 5 ms.
- **Keep your work.** Resume, branch, compact, import, and export persistent
  sessions.
- **Use your preferred model.** Choose from more than 1,000 catalog models or
  add your own compatible provider.
- **Automate long tasks.** Run scheduled loops, measured autoresearch, parallel
  subagents, and dynamic workflows.
- **Connect your tools.** Use local and remote MCP servers, including OAuth
  servers.
- **Build on it.** Embed SUPER through Rust, Python, TypeScript, WebAssembly,
  JSONL RPC, or WebSocket RPC.
- **Private by design.** The SUPER harness runs locally and collects no
  telemetry.

SUPER uses four focused tools by default: `Read`, `Write`, `Edit`, and `Bash`.
Super Neo Citrus Dark is the default dark theme.

## Install

macOS and Linux:

```bash
curl -LsSf https://raw.githubusercontent.com/chwzr/super/main/install.sh | sh
```

Windows, including ARM64:

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/chwzr/super/main/install.ps1 | iex"
```

The installer selects the correct release, verifies its SHA-256 checksum, and
installs `super` in your user binary directory.

On Linux, if the glibc release needs a newer `GLIBC_*` version than your
system provides, the installer uses the matching musl release.

On macOS and Linux, the installer adds `~/.local/bin` to your shell's startup
file (bash, zsh, fish, or sh). Open a new terminal after installation, or run
`~/.local/bin/super` immediately.

Update later with:

```bash
super update
```

Homebrew on macOS and Linux:

```bash
brew install chwzr/tap/super
```

Homebrew owns this binary, so update it with
`brew upgrade chwzr/tap/super` instead of `super update`.

## Start in two commands

Sign in with a ChatGPT subscription and open SUPER:

```bash
super login openai
super
```

For a server or SSH session, use the legacy Codex device login:

```bash
super login openai-codex --device-auth
```

For Cursor on Windows or Linux without a browser, use:

```bash
super login cursor --no-browser
```

Keep SUPER running. Open the complete printed URL on a computer with a browser
and sign in. SUPER checks for completion and saves the credentials. No local
callback port is required. The request times out after ten minutes.

Anthropic login and credential import are also available:

```bash
super login anthropic
super auth import
```

Use the interactive terminal or run one task:

```bash
super "explain this repository"
super -p "summarize the current changes"
cat error.log | super -p "find the cause"
```

## Work in the terminal

- Type `/` to find commands.
- Type `@` to find and attach files.
- Type `!command` to run a shell command.
- Press `Shift+Tab` to change reasoning effort.
- Press `Esc` or `Ctrl+C` to stop active work.
- Press `Ctrl+R` to expand or collapse long tool results.
- Press `Ctrl+D` on an empty input to exit.
- Use the Up arrow to restore earlier prompts.

SUPER renders bold Markdown, cyan underlined terminal links, bare web links, and
syntax colors for fenced code.

Send a new instruction while the agent works. Press `Enter` to steer the
current task, or `Alt+Enter` to queue the instruction for later.

`Esc` or `Ctrl+C` cancels the current turn. Work the agent started in the
background keeps running and reports back when it ends, which starts a new
turn if the agent is idle. While background tasks run, the line under the
input says how many and which key stops them all: `Ctrl+B`, which does
nothing while none runs. Bind `stopBackgroundTasks` in
`~/.super/agent/keybindings.json` to give it another key. `/tasks`
lists the running background tasks; select one and press `x` to stop it.
A run with `-p` waits for its
background tasks and for a pending wake-up before it prints the answer, and
stops them on `Ctrl+C`.

Common commands:

- **Setup:** `/login`, `/model`, `/provider`, `/mcp`, `/settings`, `/hotkeys`.
- **Sessions:** `/compact`, `/resume`, `/export`, `/cache-usage`.
- **Automation:** `/loop`, `/autoresearch`, `/jobs`, `/tasks`.
- **Support:** `/bug`, `/fast`, `/update`.

Use `/fast` to toggle the low-latency tier for a supported provider. This
setting applies only to the current session, and provider costs can increase.
Use `/update` to update the installed SUPER binary.

### Track cache efficiency

Prompt caching can reduce the cost of repeated context. SUPER shows the current
cache rate beside the session cost, so you can see when a workload benefits.

Choose a cache report:

- `/cache-usage`: Show the current session trend.
- `/cache-usage all`: Compare cache efficiency across saved sessions.
- `/cache-usage <provider>`: Show results for one provider.

Every chart uses the same scale, so you can compare the results.

Use the same report in scripts and CI:

```bash
super cache-usage
super cache-usage --provider anthropic
super cache-usage --session <session-id-or-jsonl-file>
```

SUPER also protects valuable prompt caches during long-running work when a
refresh is expected to save money. This is automatic.

To change this behavior, set `cacheWarming` to `off` to disable refreshes, or
to `idle` to protect the cache while you decide what to do next.

### Jev options

Enable the [Jev](https://typesafe.ai/) features in `/settings`:

- **Compaction method → Jev:** Selects which older tool interactions to keep,
  shorten, or remove.
- **Dynamic reasoning → Jev:** Selects the reasoning effort for supported
  reasoning models.

To sign in, run `/login` and select **TypeSafe**, or run `/login typesafe`.
You can also set `TYPESAFE_API_KEY`.

Both features send conversation context to Jev. They are opt-in. The default
settings are summary compaction and fixed reasoning effort.

<img width="432" height="62" alt="image" src="https://github.com/user-attachments/assets/3a3ce46e-3b70-49ce-ba7c-d02996a64630" />

## Continue work from another agent

Run `/resume` to continue a SUPER, Pi, Claude Code, or OpenAI Codex session.
The picker starts with sessions from the current working directory. Press
`Ctrl+G` to switch between project and global results.

If SUPER fails, run `/bug` to open the GitHub issue form. In a headless
environment, SUPER prints
`https://github.com/chwzr/super/issues/new` instead.

## Automate long tasks

### Loop and autoresearch

Use a loop for repeated work:

```text
/loop make the parser tests pass
```

In the advanced mode, a loop without an interval is self-paced and runs in the
session itself. The first round is a turn with your goal. At the end of a
round the agent calls `ScheduleWakeup` to say when the next round starts,
between one minute and one hour later, and with which prompt, which is meant
to be your goal again, or that the loop is over. The loop also ends when a
round leaves nothing running and no wake-up pending, and after 100 rounds at
most. Your own prompts and the notices of background tasks can come between
rounds; a wake-up scheduled in them continues the loop too. Rounds after
which the agent reports that nothing changed fold into one line of the
transcript, with their count. See
[Wake-ups and worktrees](#wake-ups-and-worktrees).

In the basic mode, a loop without an interval runs its iterations back to back
until the goal is complete or you stop it.

Put an interval before the goal to wait between turns. The first turn starts
immediately. Compound intervals support days, hours, minutes, seconds,
milliseconds, microseconds, and nanoseconds:

```text
/loop 15m check the deployment and fix new errors
/loop 2d4h review dependency updates
```

Use `--iterations` for a fixed number of turns; a self-paced loop runs at most
that many rounds:

```text
/loop make the parser tests pass --iterations 8
```

Autoresearch establishes a baseline, tests one small change at a time, keeps
improvements, and reverts regressions. It is also unlimited by default:

```text
/autoresearch reduce Markdown render time and verify it with the existing benchmark
/autoresearch reduce Markdown render time and verify it with the existing benchmark --iterations 20
```

Limits:

- A loop accepts an interval or `--iterations`, but not both.
- Autoresearch does not accept an interval.
- The maximum explicit iteration limit is 100.

Each job with an interval, every job in the basic mode and every autoresearch
job branches from the current conversation into a persistent SUPER session.
That session is saved and sent like a subagent's (see
[Subagents](#subagents)): it is no session of its own in `/resume`, and the
apps list it among the session's agents. A job that is the first thing in a
new session saves that session too, so `super -c` and `/resume` open it
again with its job's session. A self-paced loop runs in the
session itself, one at a time. Run `/jobs`, `/loop`
without a goal, or `/autoresearch` without a goal to manage jobs; stopping a
self-paced loop there cancels its pending wake-up.

| Key            | Action                                   |
| -------------- | ---------------------------------------- |
| Up or Down     | Select a job or scroll its latest result |
| Enter or Right | Open the selected job                    |
| `p`            | Pause or resume between iterations       |
| `x`            | Stop the selected job                    |
| Escape or Left | Return or close the view                 |

### Subagents

Subagents let one task branch into focused child agents. Open `/settings` and
set `Subagents` to `on`. SUPER then gives the main agent `Agent`, which starts
a child agent, `SendMessage`, which writes to one, and `ListAgents`, which
lists them; `TaskStop` stops one that runs in the background. Subagents need
the advanced mode; see [Mode](#mode).

- A child runs in the background by default. When it ends, its report
  reaches the main agent in a notice, which starts a new turn if the main
  agent is idle. With `run_in_background` set to `false`, the main agent waits
  for the report instead.
- `subagent_type` chooses the kind of child: `general-purpose`, the default;
  `Explore` and `Plan`, which read but do not edit files and start no agents;
  and `fork`, which starts with a copy of the whole conversation, tool calls
  and their results included, and runs on the same model and thinking level,
  whatever `model` and `effort` its call names. `fork` is there only while
  `enableForkSubagents` is on in your settings or a trusted project's; it is
  off unless you set it. While it is off, the agent is not told of the
  type, and a call that asks for it is refused. A fork that exists goes on
  as one when you switch the setting off.
- An `Explore` or `Plan` agent runs only shell commands that read. SUPER
  reads each command before it runs, in `Bash` and in `Monitor`, and refuses
  one that is not read-only, with the part that did not pass; see
  [Commands that only read](#commands-that-only-read) for what counts. A
  `cd` is no reason to refuse. Only the two built-in types are checked: a
  type from a definition file is not, also one that replaces `Explore` or
  `Plan`. Under PowerShell and cmd nothing is checked, and these agents are
  held to reading by their instructions alone.
- More types come from Markdown files in `.super/agents/` of a trusted
  project and in `~/.super/agent/agents/`. The frontmatter gives `name`,
  `description`, `model`, `effort` and `tools`, and the text below it is the
  type's instructions. A project's file wins over yours of the same name, and
  a file can replace a built-in type except `fork`. A type whose `tools`
  names its tools gets those and no other: `tools: Read, Bash` gives a child
  `Read` and `Bash`, without `SendMessage`, `Skill`, `Monitor` or `TaskStop`.
  `Monitor` and `TaskStop` come when the list names them, also without
  `Bash`; `ListAgents` only with `Agent`, since a child that starts no agents
  has none to list. Without `tools`, or with `*`, a child gets every tool its
  parent has. A value written without quotes that has `: ` in it, such as
  `description: Reviews code: read only`, is read as its text, and a
  comment such as `tools: Read, Bash # no edits` stays a comment; a file whose
  frontmatter is not YAML even so is left out, so that a type never gets
  every tool because its `tools` could not be read. Skills read their
  frontmatter the same way.
- `model` takes any model SUPER knows, and `effort` a thinking level that the
  model accepts; a call with one it does not accept fails and names the
  levels it does.
- A child whose call and type name no model runs on the model that
  `subagentModel` names in your settings or a trusted project's, written as
  for `--model`, and on the model of the agent that starts it while the
  setting is unset. A thinking level after the model's name, as in
  `sonnet:high`, is the child's level. `inherit`, in the call, in the
  type's file or as the setting, is the model of the agent that starts the
  child. The agents of a dynamic workflow that name no model follow the
  setting too; a `/loop` or `/autoresearch` job runs your own prompt and
  stays on the session's model. A setting that names no model SUPER knows
  fails the calls that would need it, with a sentence that names the
  setting.
- `SendMessage` reaches a running child at its next step and resumes one that
  has ended, in the background. `to` is the child's id, or its name when its
  `Agent` call gave it one with `name`. A name is letters, digits,
  underscores and hyphens, starts with a letter or a digit, has at most 64
  characters, is not `main` and is not the id of an agent or of a task of
  the session (an id is looked up first).
  The `description` of the call says what the child does and is no name. A
  name several children were given addresses the newest of them; an earlier
  one is reached by its id. The agent is shown the `name` parameter only
  while `enableAgentTeams` is on; a call may give a `name` either way.
- `to` set to `main` writes to the session's main conversation, from any
  child, also from the child of a child. The message names the id of the
  child that sent it, and the main agent answers that id while the child
  runs. A child answers the child that started it by its id in the same
  way. The `summary` of a call stays with the sender, for whoever watches
  it: the receiver gets the message only. A summary longer than 200
  characters is cut to 200.
- `ListAgents` prints the children the agent started that run, or stopped
  running in the last 30 seconds: a heading with their number, such as
  `Subagents (2):`, and a row for each with its name and ref, its id, its
  type and its status. A child without a name has its id in the name's
  place. The ref is six hex digits in brackets, and `to` set to a name or
  an id with its ref after it, such as `worker [3fa9c1]`, reaches exactly
  the child of that row, also one whose name a newer child was given. A
  long listing comes in pages of 50, and its last line gives the `cursor`
  of the next page. A child that has left the listing is still reached by
  its id or its name, and a message resumes it.
- Each child's conversation is saved beside its session, in the folder named
  after the session's file, and is no session of its own in `/resume` or the
  apps. A session you open again knows its children: `SendMessage` resumes
  one where it left off, by its id or its name, and `ListAgents` lists it
  again once it runs. A child whose folder
  is gone since, such as a worktree the session worked in and removed, goes
  on in the session's folder. A child whose type is no longer defined, or
  whose model is no longer in the model list, is not resumed: the message is
  refused with a sentence that names the type or the model, since the child
  would go on with other instructions, tools or model. A type counts as the
  one the child ran as only when it comes from the same place: when your
  file that replaced a built-in type is gone, the built-in type of that
  name does not resume the child, nor does a file added later resume a
  child of the built-in type, and the refusal says where the type is
  defined now.
- A child's own background commands and monitors belong to its run: their
  notices and events reach the child, and so does a message sent to it in
  the meantime. Its report comes when it has answered the last of them and
  nothing of its own runs any more.
- At most 20 children of a session run at once, and children nest three
  levels deep.
- `Esc` and `Ctrl+C` stop the turn and the child the main agent waits for.
  Children in the background keep running; `/tasks` and `TaskStop` stop them.
- With `isolation` set to `worktree`, a child works in a git worktree of its
  own, `.super/worktrees/agent-<id>` at the top of the project, also while
  the session works in a worktree, on the new branch `worktree-agent-<id>`,
  which starts where `worktree.baseRef` says (see
  [Wake-ups and worktrees](#wake-ups-and-worktrees)), else at the commit the
  session's folder is at. When it ends with
  nothing changed, the worktree and the branch are removed; otherwise they
  stay, and its report names them. `remote` is not available.

Every other child uses the same working directory. Project settings cannot
enable subagents, and `--no-tools` keeps them off.

```json
{ "subagentModel": "super/gpt-5", "enableForkSubagents": true }
```

`enableAgentTeams`, off unless you set it in your own settings, chooses
what the agent is told about `SendMessage` and `ListAgents`. While it is
off, the agent is told that it reaches the children it started,
`SendMessage` has no `notify_when_idle`, and `Agent` does not show its
`name` parameter. While it is on, the agent is told
of teammates and of messages to other sessions as well, which SUPER does
not have yet: leave it off. A project's settings cannot change it.

### Dynamic workflows

A dynamic workflow coordinates many child agents with a short generated
script. The script holds the plan, while only final results return to the main
conversation. Enable subagents first, then use:

```text
/workflow audit every tool file for missing path checks
use a workflow to compare the provider adapters
```

Run `/workflows` to inspect, pause, resume, stop, restart, or save a workflow.
A saved workflow becomes a reusable slash command after `/reload`.

While `Subagents` and `Dynamic workflows` are on in the advanced mode, the
main agent has the `Workflow` tool on every request. The guide to writing a
script is the built-in skill `workflow-authoring`, which the agent loads with
`Skill`; see [Skills](#skills). SUPER still asks before a run starts while
`workflows.confirm` is on: the terminal, `--mode rpc`, the daemon's clients
and an ACP client are asked. `super -p` and `--mode json` have nobody to ask
and start the run; turn `Dynamic workflows` off there to keep runs out.

- A run starts in the background and the call returns at once with the run's
  id, `wf_` and eight letters or digits. The run is a background task with
  that id, named by the `meta.name` of its script while no other running
  task has that name: `/tasks` and `TaskStop` stop it by either,
  and when it ends its answer
  reaches the agent in a notice, which starts a new turn if the agent is
  idle. `Esc` stops the turn, not the run.
- The script comes from `script`, from a file with `scriptPath`, or, with
  `name` alone, from a saved workflow in `.super/workflows/` of a trusted
  project or in `~/.super/agent/workflows/`. The project is the one SUPER
  found the session's skills in, trusted as they are (`--approve` counts),
  also while the session works in a worktree. `name` selects a saved
  workflow also along with `script`: the text of `script` is then what runs,
  and a name no saved workflow has is an error. Along with `scriptPath` it
  is not looked at. `args` reaches the script as `args`. `description` and
  `title` are accepted and not used.
- Every run saves its script in the session's folder, as
  `<session file without .jsonl>/workflows/<run id>.js`, and the call names
  the file, so a later call can run it again with `scriptPath`. A script
  the agent wrote in its call counts as read where the run saved it, so
  `Edit` and `Write` change that file without a `Read` first. The run's
  agent calls are kept next to it in `<run id>.journal.jsonl`, each
  as soon as it starts and again as soon as it ends, so a run that was cut
  off when SUPER ended can be resumed after a restart. Such a run is
  announced once, as stopped, when the session is opened again.
- `resumeFromRunId` starts a run that replays the finished agent calls of an
  earlier run of the session, also one from before the session was opened
  again. A call is the same call while its position, its prompt and its
  `schema`, `model` and `effort` are the same. The replay ends at the first
  call that is another call or that failed in the earlier run: that call and
  every call after it run again. A call that was still out when the earlier
  run stopped, or that a usage limit refused, only runs again itself, and
  the calls that finished after it are still replayed. A run that is still
  running cannot be resumed.

`workflows.size` is how many agents the agent is advised to aim for in one
workflow: `small` is fewer than 5, `medium` fewer than 10, `large` fewer
than 50, and `unrestricted` gives no number. It is advice, not a limit.
While you have set none, it is `medium`. `/settings` has the row
`Dynamic workflow size` for it. A session tells the agent of the size it
started with; when you change the size while it runs, the agent hears of
the new one with your next message. In a terminal attached to the SUPER
daemon, the session takes a new size when the daemon loads it again.

One workflow can start up to 1,000 agents, with 16 active at once. A script
may nest 64 steps deep: a statement is one step, the body of a function is
one, and so is each expression inside another, such as an argument of a
call. Workflow
scripts cannot read files, use the network, load modules, or start processes.
Only their child agents use SUPER tools. Each one is saved and sent like a
subagent (see [Subagents](#subagents)), so the apps list it among the
session's agents and show its conversation; `ListAgents` and `SendMessage`
reach only the agents the main agent started itself.

### Skills

A skill is a Markdown file with instructions for one kind of task. SUPER
finds skills in `~/.super/agent/skills/`, in `~/.agents/skills/`, and, in a
trusted project, in `.super/skills/` and `.agents/skills/`. You call one
with `/name` at the start of a prompt, with `/skill:name` there, or with
`$name` anywhere in it, and you can name several. The session then writes
each named skill into the conversation with the rest of the prompt as its
arguments, so the agent has it without loading it. That works the same in
the full-screen terminal, with `super -p`, `--mode json`, `--mode rpc`, ACP,
the SDK, `super attach` and the apps; everywhere the transcript shows the
prompt as you typed it. In the full-screen terminal a `/name` that is also a
command or a prompt template is that command; use `/skill:name` or `$name`
for the skill.

- In the basic mode the system prompt lists each skill with its file, and the
  agent reads the file with `Read`, as before.
- In the advanced mode the agent has the `Skill` tool, alongside `Read` or
  `Bash`. The skills are listed without their files, and `Skill` loads one by
  its name; `args` fills in `$ARGUMENTS` in the skill's text. A skill whose
  frontmatter has `disable-model-invocation: true` is yours to call only: it
  is not in the list, and `Skill` loads it only in a turn whose prompt holds
  its `/name`.
- A skill with `context: fork` in its frontmatter runs in an agent of its own
  instead, named after the skill when the skill's name can name an agent
  (see [Subagents](#subagents)); `agent` chooses the agent type
  (`general-purpose` by default), and `model` and `effort` work as for
  `Agent`. The call waits for the agent's report, or, with `background: true`,
  returns at once with the agent's name and id, and a notice brings the report
  when it ends. Such a skill needs `Subagents` on.

## Models and integrations

### Diagnose installation and network access

Run a full health report before you use a provider, or when a corporate
firewall stops a connection:

```bash
super doctor
super doctor --summary
```

The full report shows each provider connection type, host, port, HTTP result,
and elapsed time. It lists separate SSE, WebSocket, AWS event-stream, and login
destinations. You can send the failed rows to a network team as a firewall
allowlist request. The summary report shows one row for each provider.

Read the results as follows:

- **An HTTP status:** The destination is reachable. For example, `401` is
  normal because the probe does not send a credential.
- **`SKIP`:** The provider needs local configuration, such as an Azure resource
  name or a Google Cloud location.

The command checks network access. It does not check credential validity,
send a prompt, use provider credentials, or create model cost.

### Login and model selection

SUPER supports browser and headless OAuth, API keys, environment variables, and
cloud credentials. It can import compatible credentials from OpenAI Codex,
Claude Code, Pi, OpenCode, OpenClaw, and Hermes.

Use your ChatGPT subscription with `super login openai`. Complete the login in
your browser, then select an OpenAI model. SUPER saves the login and refreshes
it automatically when needed.

You can also use an OpenAI API key. For a server or SSH session, use
`super login openai-codex --device-auth` to sign in through the legacy Codex
provider.

```bash
super login openai
super login anthropic --device-auth
super login anthropic --api-key YOUR_KEY
super auth
super logout openai
super --list-models
super --model sonnet:high
```

#### SUPER platform

One sign-in to the SUPER platform gives you its model list and inference
gateway. `/login` lists `♦ SUPER` first; from the command line:

```bash
super login super
super --model super/gpt-5
super logout super
```

Sign-in uses a device code: SUPER prints the verification URL and a code
such as `ABCD-EFGH`, opens the browser when one is available, and waits for
your approval. Esc cancels. The last line of a successful sign-in reads
`Signed in to SUPER as you@example.com · 12 models`.

The platform's models appear in `/model` under `super/…` and stream through
the OpenAI-compatible gateway, including tool calls, images, and reasoning
effort. SUPER refreshes the list on sign-in and once per start, in the
background after the first frame; offline, the list from the last refresh is
used. The sign-in refreshes itself one minute before it expires. When it can
no longer be refreshed, SUPER keeps working with your other providers and
shows `SUPER sign-in expired. /login to restore remote control.`

`super logout super` revokes this device on the platform and removes the
`super` models. Signed out, SUPER never contacts the platform.

The platform URL is `https://supersovereign.eu`. For development, set the
`platform.url` setting or the `SUPER_PLATFORM_URL` environment variable.
See [docs/super-platform.md](docs/super-platform.md).

#### Corporate proxies

Set `HTTPS_PROXY` to your HTTP proxy URL. Use `NO_PROXY` for hosts that must
connect directly. Install the corporate root certificate in the operating
system trust store, or set `SSL_CERT_FILE` to a PEM certificate file.
SUPER checks server certificates for HTTP and WebSocket connections. Bedrock
uses the AWS SDK proxy settings from the environment.

The automatic test suite checks each built-in provider with a local TLS
interception proxy.

#### Cursor

Use your Cursor subscription in SUPER:

```bash
super login cursor
super --model cursor/auto
```

Start with Auto, or use `/model cursor` to choose from the models available
to your account. You can also sign in with `CURSOR_ACCESS_TOKEN`.

SUPER selects the connection type automatically. If your corporate proxy requires HTTP/1,
set `SUPER_CURSOR_TRANSPORT=http1` (`$env:SUPER_CURSOR_TRANSPORT = "http1"`
in PowerShell).

### Multiple accounts with rate-limit failover

Add more than one account to a provider to continue work when an account
reaches its usage limit. SUPER sends the request again with the next available
account and shows a notice when it switches. The footer shows the active
account, for example `⇄ 2/4 personal`.

Use `/accounts` to add, select, or remove accounts:

```text
/accounts
/accounts add
/accounts add openai-codex work
/accounts use openai-codex 2
/accounts remove openai-codex 1
```

To add an account from the command line, use `--add-account`. Use a label
such as `personal` or `work` to identify the account:

```bash
super login openai-codex --add-account --account-label personal
super login google --api-key KEY_TWO --add-account
```

You can add accounts for any provider that supports SUPER login, including
OpenAI Codex, Anthropic, Cursor, Google, Meta, and xAI.

SUPER switches accounts for rate limits and exhausted quotas. It does not
switch for server errors. An account becomes available again at the reset
time reported by the provider, or after 15 minutes if no reset time is given.
Keys supplied through environment variables or the command-line `--api-key`
option are not rotated. `/logout PROVIDER` removes all saved accounts for
that provider.

### Your own OpenAI-compatible provider

Connect SUPER to a local model server or an API proxy. Add the server URL,
API type, and model ID. The model then appears in the model selector:

```bash
super provider add local \
  --base-url http://127.0.0.1:8000/v1 \
  --api chat-completions \
  --model local-model
super provider list
super --model local/local-model
super provider remove local
```

Set `--api` to `chat-completions`, `responses`, or `codex` to match the
server. If it requires a key, use `--api-key-env NAME` to read the key from
an environment variable, or save it with
`super login <provider> --api-key KEY`.

Use `--no-auth` when the proxy manages authentication. For CodexLB:

```bash
super provider add codex-lb \
  --base-url http://127.0.0.1:2455/backend-api/codex \
  --api codex \
  --model gpt-6.1-sol \
  --no-auth \
  --reasoning
super --model codex-lb/gpt-6.1-sol
```

This setup requires no SUPER login or environment variable. If CodexLB
requires a key, replace `--no-auth` with `--api-key-env CODEX_LB_API_KEY`.
To use your saved OpenAI Codex login, run `super login openai-codex` and omit
`--no-auth`.

Use `--auth-provider PROVIDER` to share another provider's saved login.
Choose one authentication option: `--no-auth`, `--api-key-env`, or
`--auth-provider`. Add `--header KEY=VALUE` for each custom header the
server requires.

Codex providers also support WebSocket transport, including custom proxies.
The built-in OpenAI and Azure OpenAI providers support it too. Use `auto`
to try WebSocket with an SSE fallback, or `sse` for HTTP streaming.
`websocket-cached` reuses the connection and sends only new input after a
successful response.

To manage providers in the terminal interface, use `/provider`:

```text
/provider add <id> <chat-completions|responses|codex> <base-url> <model> [KEY_ENV|auth:<provider>|--no-auth]
/provider list
/provider remove <id>
```

Restart SUPER after you add or remove a provider to update the model list.

### MCP

Add local or remote MCP servers:

```bash
super mcp add local -- bunx @modelcontextprotocol/server-everything
super mcp add remote --url https://example.com/mcp --auth oauth
super mcp login remote
super mcp list
super mcp test local
```

- Use `--scope project` to save a server in `.mcp.json`.
- Use `super mcp login remote --no-browser` for headless OAuth.
- Use `/mcp` to manage servers in the terminal interface.

### WebMCP

SUPER can discover and call tools that Chrome pages expose through the
experimental [WebMCP API](https://webmachinelearning.github.io/webmcp/).

Set up Chrome:

1. Enable `chrome://flags/#enable-webmcp-testing`.
2. Enable `chrome://flags/#devtools-webmcp-support`, if available.
3. Restart Chrome.
4. Enable remote debugging at `chrome://inspect/#remote-debugging`.
5. Open a WebMCP page.

See the [Chrome guide](https://developer.chrome.com/docs/ai/webmcp) for current
browser requirements and demos.

Use WebMCP in the interactive TUI:

```text
/webmcp
/webmcp connect
/webmcp list
/webmcp disconnect
```

`/webmcp` and `/webmcp connect` add one session-only agent tool. It can list,
describe, and call page tools. The list omits descriptions. SUPER follows page
tool changes, navigation, and tab changes. `/webmcp disconnect` closes the
connection and removes the agent tool.

Limit access to known sites in `~/.super/agent/settings.json` or a trusted
project's `.super/settings.json`:

```json
{
  "webmcp": {
    "allowedOrigins": ["https://example.com"],
    "disallowedOrigins": ["blocked.example"],
    "cdp": 9222
  }
}
```

Settings:

- `allowedOrigins` and `disallowedOrigins` accept a complete origin or a host
  name. Without an allow list, SUPER permits normal page origins after you
  connect. The deny list always takes priority.
- `cdp` accepts a local debugging port, a complete `ws://` loopback URL, or a
  complete `wss://` browser WebSocket URL.

SUPER does not connect until the user runs `/webmcp`. Calls require the exact
origin and tool name. SUPER ignores internal browser pages, treats page metadata
and results as untrusted, and limits page output sent to the model to 100,000
bytes. Calls time out after 60 seconds and send a browser cancellation request
when canceled.

### Agent Client Protocol

SUPER is a native [Agent Client Protocol](https://agentclientprotocol.com/)
agent. It implements stable ACP v1 directly over JSON-RPC standard input and
output. ACP clients run:

```bash
super acp
```

The command waits for a client and does not open the TUI.

Add SUPER to the Zed settings file:

```json
{
  "agent_servers": {
    "SUPER": {
      "type": "custom",
      "command": "super",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

If Zed cannot find `super`, use its full path in `command`.

Global SUPER options must come before `acp`. In the example above, change
`args` to `["--model", "sonnet:high", "acp"]` to select a model and thinking
level, or to `["--no-session", "acp"]` to disable session history.

Persistent sessions are the default. Clients can list, load, resume, close,
and delete them. Clients can also change the model and thinking level.

SUPER accepts text, images, resource links, and embedded resources. It streams
answers, reasoning, tool status, usage, file locations, and diffs.

Tools run in the working directory that the client supplies. Cancellation
stops active and queued work. When background work ends, or a monitor sees
an event, while no prompt runs, the session answers it in a turn of its own,
and its updates reach the client as `session/update` notifications without a
prompt. While `workflows.confirm` is on, the client is asked with
`session/request_permission` before a workflow run starts, and the run waits
for the answer.

Client-provided stdio and streamable-HTTP MCP servers apply only to the ACP
session and are not saved. Draft ACP v2, audio, legacy MCP SSE, and client
filesystem or terminal delegation are not supported.

## Build with SUPER

SUPER provides SDKs for Rust, Python 3.11+, TypeScript on Node, Bun, and Deno,
and browser applications through WebAssembly. All SDKs use the same streaming
event protocol.

### Rust

Add the [Rust SDK crate from crates.io](https://crates.io/crates/super-agent-sdk)
to your project.

```bash
cargo add super-agent-sdk
```

```rust
let session = super_sdk::Session::builder().tools(["Read", "Bash"]).build().await?;
session.prompt("What files are here?").await?;
```

### Python

Install the [Python SDK from PyPI](https://pypi.org/project/super-agent-sdk/).
It requires Python 3.11 or later.

```bash
uv add super-agent-sdk
```

```python
import super_sdk

async with await super_sdk.Session.create(tools=[super_sdk.ToolName.READ]) as session:
    await session.prompt('What files are here?')
    stats = await session.session_stats()
    print(
        stats['tokens']['cacheRead'],
        stats['tokens']['cacheWrite'],
        stats['tokens']['cacheWrite1h'],
    )
```

### Node, Bun, and Deno

Install the [native JavaScript SDK from npm](https://www.npmjs.com/package/@chwzr/super-agent-sdk)
to use SUPER in a Node, Bun, or Deno application.

```bash
bun add @chwzr/super-agent-sdk
```

```typescript
import { Session } from "@chwzr/super-agent-sdk"

const session = await Session.create({ tools: ["Read", "Bash"] })
await session.prompt("What files are here?")
const stats = await session.sessionStats()
console.log(stats.tokens.cacheRead, stats.tokens.cacheWrite, stats.tokens.cacheWrite1h)
```

### Browser WebAssembly

Install the [browser SDK from npm](https://www.npmjs.com/package/@chwzr/super-agent-sdk-wasm)
to run the agent and model/tool loop in your browser without a SUPER server.

```bash
bun add @chwzr/super-agent-sdk-wasm
```

For applications that need native filesystem and shell tools, use the
`@super-sdk/wasm` remote client. See the [SDK guide](docs/sdk.md#remote-native-agent)
for its build and connection instructions.

Use cached-token totals in product analytics, cost dashboards, or alerts.
Python, Node, and RPC WASM return cumulative totals through session statistics.
Core WASM returns `cacheRead`, `cacheWrite`, `cacheWrite1h`, and
`cacheReadAvailable` in `PromptResult.usage`.

### JSONL RPC

For other languages, start JSONL RPC over standard input and output:

```bash
super --mode rpc --no-session
```

### RPC over WebSocket

For browser and remote clients, start the WebSocket transport:

```bash
super --mode rpc --rpc-listen 127.0.0.1:9944 --no-session
```

Connect to `ws://127.0.0.1:9944`. WebSocket clients use the same JSON commands
and events as JSONL RPC. All connected clients share one SUPER session.

### The daemon

`super daemon run` hosts every session on the machine in one long-running
process and serves them over `~/.super/run/daemon.sock`, so the terminal and
the SUPER app can attach to the same session and a session outlives the
client that started it. `super daemon status` and `super daemon stop` talk to
it. Signed in, `super` in a terminal attaches to the daemon's session for
the directory (starting a registered daemon on demand) and detaching leaves
it running; without a daemon it runs in-process as before. On Linux,
`super install` runs it as a systemd user service that starts at login, and
`super uninstall` removes it again. See [docs/daemon.md](docs/daemon.md).

See the [SDK guide](docs/sdk.md), [RPC protocol](docs/rpc.md), and
[browser WebAssembly guide](crates/super-core-wasm/README.md).

### Remote control

Signed in to the SUPER platform (`/login`, provider `SUPER`), every saved
session is mirrored to your account: the SUPER app for iOS and macOS and the
web at supersovereign.eu show it live, and they can steer it, queue follow-ups,
stop it, change the model, and answer workflow and trust questions. Signed
out, nothing is mirrored and no request leaves the machine.

The footer shows `♦ remote` while mirrored, `♦ remote…` while reconnecting,
and `♦ local` while signed in but not mirrored. Whatever the app does reads
as if it was typed here: a prompt is the user message, a steer is queued and
delivered like one typed while the agent works, a thinking level change is
`thinking level set to low` as after `/thinking low`, an answered workflow
approval is `workflow cancelled`. The transcript does not say which device
did what, live or after a resume. Commands that
arrive after their expiry (five minutes by default) are dropped and counted
in one notice.

- `/remote` shows the status; `/remote off` and `/remote on` toggle it for the
  session; `/remote name <name>` renames this machine.
- `--no-remote` starts a session without mirroring. `--no-session` sessions
  are never mirrored.
- Settings: `remote.enabled` (default on while signed in), `remote.allowShell`
  (default on) to accept the RPC `bash` command from controllers, and
  `platform.url` or `SUPER_PLATFORM_URL` for a different platform.
- `super --mode rpc` mirrors too, so a desktop app can drive a headless
  session over stdio while phones follow along.
- One `super` process mirrors a session file at a time; a second one runs
  locally and says so.
- `SUPER_LOG=remote` writes transport diagnostics to
  `~/.super/agent/logs/remote.log` without tokens or message bodies.

The machine identity lives in `~/.super/agent/machine.json`.

## Performance

SUPER benchmarks local work, not model or network latency. Results below are
from a recorded full release benchmark run.

### Startup and memory

| Measure                     |            Mean |
| --------------------------- | --------------: |
| Warm time to first frame    |        5.037 ms |
| Warm time to first input    |        5.094 ms |
| One idle session            |  15.802 MiB RSS |
| Ten idle sessions           | 159.010 MiB RSS |
| Extra RSS per added session |      15.912 MiB |

Startup results use ten launches after one warm-up. Memory results use three
trials. RSS is the resident memory reported by macOS. Do not compare these
values directly with Linux proportional set size.

### Core operations

| User action              | Test size                         |       p95 |
| ------------------------ | --------------------------------- | --------: |
| File search              | 100,000 files, three warm queries |  4.889 ms |
| File search              | 500,000 files, three warm queries |  7.690 ms |
| SSE parsing              | 10,000 events                     |  0.973 ms |
| Grep                     | 1,000 files and 200 matches       |  8.340 ms |
| Incremental Markdown     | 200 streaming prefix renders      | 12.576 ms |
| Rust syntax highlighting | One 200-line fence                |  6.165 ms |
| Unchanged frame          | 10,000 logical rows               |  0.885 ms |

### SDK, RPC, and browser WebAssembly

These tests use an immediate local model or `ping`. They do not call an
external model.

| Surface      | Work                                              |      Mean |
| ------------ | ------------------------------------------------- | --------: |
| Native SDK   | Shared in-process command dispatch                |    113 ns |
| JSONL RPC    | Encode, decode, in-memory transport, and dispatch | 14.439 us |
| Browser WASM | Warm full-agent prompt, 100 samples               |  0.077 ms |
| Browser WASM | 25 isolated agents in parallel, 11 batches        |  0.749 ms |

Fresh WebAssembly module initialization averaged 11.269 ms per Deno process.
The release module is 574,734 bytes raw and 209,375 bytes gzip. It starts with
17 linear-memory pages, or 1,114,112 bytes.

### Agent automation

Subagents are off by default. Session setup had no measured slowdown when they
were enabled. The six control tools of an earlier version added 71 ns to
request preparation; the three agent tools that replaced them have not been
measured yet.

| Measure                    | State or size         |        p95 |
| -------------------------- | --------------------- | ---------: |
| Subagent session setup     | Off                   | 364.466 us |
| Subagent session setup     | On                    | 361.740 us |
| Request preparation        | Subagents off         |     177 ns |
| Request preparation        | Subagents on          |     249 ns |
| Workflow script parsing    | 200 lines             |  59.922 us |
| Workflow interpreter       | 1,000 agent calls     |   2.423 ms |
| Workflow progress snapshot | 500 agents, 5 phases  |  64.816 us |
| Workflow phase view        | 500 agents, 5 phases  |  12.207 us |
| Workflow agent detail      | One prompt and result |   5.021 us |
| Workflow unchanged view    | 500 agents, cached    |     317 ns |
| Job detail view            | Long goal and result  |  46.595 us |

The workflow interpreter used 2.185 us per agent call. Arming a workflow added
651 ns to request preparation and kept the total below 1 us; that was measured
when arming added the workflow tool and its guide. The tool and the list of
skills are now part of every request while dynamic workflows are on, which has
not been measured yet. Loop and autoresearch jobs sleep between model turns
and update the TUI through small events.

### TUI rendering and resize

| Measure                   | Test size           |      p95 |
| ------------------------- | ------------------- | -------: |
| Full renderer             | 1,800 logical rows  | 0.436 ms |
| Unchanged renderer        | 10,000 logical rows | 0.885 ms |
| Last-row update           | 10,000 logical rows | 0.916 ms |
| Cached transcript render  | 2,885 logical rows  | 0.063 ms |
| Spinner transcript render | 2,885 logical rows  | 0.057 ms |
| Full resize redraw        | 1,800 logical rows  | 0.477 ms |

SUPER combines rapid resize events and redraws once 75 ms after the final
change. The full resize test wrote 178,231 bytes.

### Profile-guided release builds

| Measure                | Standard build | Optimized build |         Change |
| ---------------------- | -------------: | --------------: | -------------: |
| `super --help` startup  |       3.696 ms |        3.676 ms |   0.52% faster |
| Geometric mean latency |         1.000x |          0.985x |   1.51% faster |
| Executable size        |      17.16 MiB |       14.87 MiB | 13.37% smaller |
| gzip size              |       8.17 MiB |        7.36 MiB |  9.94% smaller |

### Method

The tests use release builds and local deterministic fixtures. The startup
test used a 160 by 40 terminal and `super --no-session` on macOS 26.5.1 with an
Apple M4. Startup values are the mean of ten warm launches. Memory values are
the mean of three idle samples. Core, SDK, RPC, and WebAssembly tests also ran
on the Apple M4. Profile-guided results use separate held-out runs. Lower is
better.

Run the complete native and browser suite with `just bench`. It requires
cargo-nextest, wasm-pack, Deno, and Node. Harness results are written to
`target/harness-benchmark.json`.

## Voice dictation

Use `/voice` in the terminal interface to enable dictation:

- **`/voice`:** Hold Space to record. Release Space to transcribe.
- **`/voice tap`:** Press Space to start recording. Press it again to stop.
  Use this mode if your terminal does not report key releases.
- **`/voice off`:** Restore normal Space input.
- **Esc:** Cancel a recording.

SUPER inserts the transcript at the editor cursor. Press Enter to send it.
If Space does not stop a hold recording, press Esc and use `/voice tap`.

### Set up local dictation

The default backend, `/voice local`, processes audio on your machine. It
transcribes when you stop recording.

1. Install `ffmpeg` and make sure it is in `PATH`.
2. Install whisper.cpp's `whisper-cli`.
3. Download a whisper.cpp GGML model. SUPER does not download it for you.
4. Set `SUPER_VOICE_MODEL` to the model's absolute path before you start SUPER.

For example, on macOS:

```bash
brew install ffmpeg whisper-cpp
export SUPER_VOICE_MODEL=/absolute/path/to/ggml-base.en.bin
super
```

### Set up cloud dictation

Cloud dictation also requires `ffmpeg` in `PATH`. Set your API key, then select
the service:

- **Deepgram:** Set `DEEPGRAM_API_KEY` and run `/voice deepgram`.
- **ElevenLabs:** Set `ELEVENLABS_API_KEY` and run `/voice elevenlabs`.

Selecting a cloud service permits SUPER to send microphone audio to that
service. Cloud transcripts appear as you speak. Run `/voice local` to return
to local processing.

SUPER saves the selected backend in user settings. It does not save credentials
there. If the selected provider is unavailable, SUPER reports an error. It does
not send audio to another backend without your selection.

### Select a microphone and language

The default microphone input depends on your system:

| System  | Audio source | Default input   |
| ------- | ------------ | --------------- |
| macOS   | avfoundation | `:0`            |
| Linux   | PulseAudio   | `default`       |
| Windows | DirectShow   | `audio=default` |

If the default input is not your microphone, set `SUPER_VOICE_INPUT` to the
ffmpeg device name. Use these commands to find devices:

| System  | Command                                           |
| ------- | ------------------------------------------------- |
| macOS   | `ffmpeg -f avfoundation -list_devices true -i ""` |
| Linux   | `pactl list sources short`                        |
| Windows | `ffmpeg -list_devices true -f dshow -i dummy`     |

Give your terminal microphone permission if your system requires it.

Use `/config voice-language es` to select Spanish. The default is `en`.
`auto` is also available. SUPER saves the language in user settings.

## Configuration

### Herdr and cmux

Run `super` in a Herdr or cmux pane to enable native support. No hook script
is required. SUPER reports when it is working, idle, or waiting for a workflow
approval, project trust decision, or login input. Reports include active
workflows and jobs. Each cmux surface has its own SUPER status entry and
receives notifications when work finishes or a decision is required.

For saved sessions, SUPER registers `super --session <file>` with the current
model and reasoning level. The command changes when you switch sessions or
models. `--no-session` does not register a resume command. SUPER removes its
status and resume data when you exit. A host failure does not stop SUPER.

Herdr session resume requires version 0.9.2 or later. Herdr cannot accept
resume arguments with apostrophes or control characters, or commands with
more than 64 arguments or 8 KiB of argument data. For these commands, SUPER
reports state without session resume.

cmux stores the resume command for the current surface. To permit automatic
resume, approve the SUPER command prefix in **Settings > Terminal > Resume
Commands**. SUPER does not change these approvals. The cmux CLI must be on
`PATH` and the socket must be enabled.

Resume commands do not contain the original user prompt or an `--api-key`
override. Use saved credentials or environment variables for sessions that
must resume. This integration applies to interactive terminal mode.

SUPER stores user configuration in `~/.super/agent`. It loads project
configuration only after you trust the project.

| Path                          | Purpose                          |
| ----------------------------- | -------------------------------- |
| `~/.super/agent/settings.json` | User settings                    |
| `.super/settings.json`         | Project settings                 |
| `~/.super/agent/models.json`   | Custom providers and models      |
| `~/.super/agent/mcp.json`      | User MCP servers                 |
| `.mcp.json`                   | Project MCP servers              |
| `~/.super/agent/skills/`       | User skills                      |
| `.super/skills/`               | Project skills                   |
| `~/.super/agent/workflows/`    | Personal workflow scripts        |
| `.super/workflows/`            | Trusted project workflow scripts |

Open `/settings` for common TUI settings. Run `super --help` for all command-line
options.

### Themes

Place theme JSON files in `~/.super/agent/themes/` or `.super/themes/`, list
them under `themes` in `settings.json`, or pass `--theme <file>` on the command
line. Set `"theme"` to a theme's `name` (or `dark` / `light`) to select it. When
`--theme` is given and no `theme` setting matches, the first `--theme` file is
used.

```json
{
  "name": "my-theme",
  "vars": { "primary": "#00aaff" },
  "colors": { "accent": "primary", "error": "#ff0000", "text": "" }
}
```

### Mode

The `mode` setting chooses between two sets of tools and system prompts. Open
`/settings` and change `Mode`, or set `"mode"` to `"advanced"` or `"basic"` in
your user settings.

- `advanced`, the default, offers every tool. The `Subagents` and `Dynamic
  workflows` switches decide whether the agent tools and the workflow tool are
  among them. Skills are loaded with the `Skill` tool. The lists of skills
  and agent types reach the model in a system message after your first
  prompt, not in the system prompt, which stays the same from turn to turn.
- `basic` offers only the core tools `Read`, `Write`, `Edit`, and `Bash`, and
  whichever of `grep`, `find`, `ls`, `mcp`, and `webmcp` you configured, with
  the simple system prompt, which lists the skills with their files.
  Subagents and dynamic workflows are off in this mode, whatever their
  switches say.

A change in `/settings` applies to the next request, also the next request
of a run that goes on and in a terminal
attached to the daemon. Only your user settings decide the mode; a project's
settings cannot change it.

### Tool selection

Choose which tools are available when a session starts with `defaultTools` in
your settings. For example, `["Read", "Bash"]` starts sessions with `Read` and
`Bash` of the four core tools, and without `grep`, `find`, `ls` and `mcp`; the
tools of the advanced mode that come with them are added as the next
paragraph says.

Tool names are case-sensitive. `Read`, `Write`, `Edit`, and `Bash` start with a
capital letter, and their lower-case names from earlier versions are no longer
recognized: SUPER leaves out a name no tool has and says so when a session
starts, with the tool's name in its new case: on standard error, in the
transcript of the full-screen terminal, and in the daemon's log for a session
the daemon starts. A name in the `tools` of an agent type that no tool has is
named the same way. The other tools of the
advanced mode are not added here: `Monitor` and `TaskStop` come with `Bash`
(see [Shell tools](#shell-tools)), or when `--tools` names them, `Skill`,
`ScheduleWakeup`, `EnterWorktree` and `ExitWorktree` with `Read` or `Bash`
(see [Wake-ups and worktrees](#wake-ups-and-worktrees)), and the agent tools
and `Workflow` with their switches. A `-` entry such as `"-Monitor"` leaves
one of them out.

To adjust the default selection, use `+` to add a tool and `-` to remove one.
For example, `["+grep", "-Write"]` adds search and removes the Write tool. Add
`"+mcp"` to keep access to your configured MCP servers.

Save this selection in your user settings to use it across projects. A trusted
project can provide its own selection or adjust yours with `+` and `-` entries.
For a single run, `--tools` selects the tools, `--exclude-tools` removes tools,
and `--no-tools` disables them all. These options override your saved selection.
`--tools` and `--exclude-tools` apply to every tool by its name, so
`--tools Read` offers `Read` and nothing else, and `--exclude-tools Monitor`
leaves out `Monitor`. Agents a session starts get no tool it left out.

### File tools

`Read`, `Edit`, and `Write` work the same way in both modes. Each takes an
absolute `file_path`; a relative path is refused.

- `Read` returns numbered lines, 2,000 by default. `offset` and `limit` choose
  the lines. A read of a whole file is refused above 256 KB, and a read
  returns at most 25,000 tokens, counted at about four bytes a token: a read
  of a whole file above that returns its first part and says where to go on;
  a read with `offset` or `limit` above it is refused. `allow_large` raises
  both limits to 70% of the free room in the context. Images (PNG, JPEG, GIF,
  WebP) are sent as images; one larger than 2,000 pixels on a side or 5 MB in
  base64 is scaled down and, if it is still too heavy, saved again as JPEG.
  A PDF is read by its pages, each sent as an image: `pages` takes one page
  (`"3"`) or a range (`"1-5"`), at most 20 pages a read, and a PDF of more
  than 10 pages is not read without it. This needs `pdfinfo` and `pdftoppm`
  of [poppler](https://poppler.freedesktop.org) on the `PATH`; without them
  the read fails and says what to install. Every other file, notebooks
  among them, is read as text.
- `Edit` replaces `old_string` with `new_string`, one replacement per call;
  `replace_all` replaces every occurrence. It keeps a file's byte-order mark
  and Windows line endings. When `old_string` is not in the file as given,
  curly quotes count as straight ones on both sides; the text that is in the
  file is replaced, and where it has curly quotes the straight quotes of
  `new_string` are written curly in the same style.
- `Write` writes `content` to a file and creates missing folders.

A session remembers what it read. Inside the session folder `Edit` and
`Write` change a file the session has not read; outside it they refuse one,
so the agent reads it first. `Write` asks for more than `Edit`: outside the
session folder only a read of the whole file counts, a file the session
read only in part is refused inside it too until the whole file is read,
and a notebook (`.ipynb`) is overwritten only after a read of the whole
file, wherever it is. A read of the whole file still counts when a read of
a part of the file came after it while the file did not change. Both refuse
a file that changed on disk since the session read it, so the agent reads
it again. The session's own edits keep this record current. A new file
needs no read. A subagent keeps its own record, a fork
starts with a copy of its parent's, and a new conversation starts with an
empty one. A session opened again (`super -c`, `--session`, the daemon)
takes the record back from its transcript: each file it read, or changed
itself, counts as read while its modification time and size on disk are what
they were then, and one that changed since is refused as changed on disk.
Moving back in the conversation (`/tree`, `fork` over RPC) does the same with
the branch it moves to, so what was read only on the branch it left counts
no more.

When one answer makes several calls, `Edit` and `Write` each run alone, in
their place: the calls before one have ended when it starts, and the calls
after it start when it has ended. So does a `Bash` call, unless its command
only reads (see [Commands that only read](#commands-that-only-read)). So do
`SendMessage`, `ListAgents`, `TaskStop` and `Workflow`, so that they find an
agent or a task a call before them started, and two messages reach an agent
in their order, and so does `ScheduleWakeup`, so that a stop after a wake-up
cancels it and the second of two wake-ups replaces the first.
Calls of other tools next to each other, such as several reads, several
`Agent` calls or several `Bash` calls whose commands only read, run at the
same time. Their results come back in the order of the calls.

### Shell tools

`Bash` runs a command in the shell from `shellPath`, Bash unless you choose
PowerShell or cmd, and works the same way in both modes.

- The shell starts from your profile: zsh, the other POSIX shells and fish
  start as login shells, and Bash and `sh` read the files a login shell
  reads (`/etc/profile`, then `~/.bash_profile`, `~/.bash_login` or
  `~/.profile`; `sh` reads `/etc/profile` and `~/.profile`) and run the
  command in that same shell, so `$$` is the shell that runs it and
  `kill $$` ends the command. What the profile prints is left out of the
  command's output, a background command's output file and a monitor's
  events (on macOS and Linux), and a job the profile starts with its output
  sent elsewhere, such as an agent, does not hold up the command. A `cd`,
  `pwd` or `printf` function the profile defines, or a zsh `chpwd` hook,
  does not run for SUPER's own change of folder, and an `EXIT` trap the
  profile sets and `~/.bash_logout` print nothing, also for a command that
  ends with `exit`. The folders of the `PATH` SUPER runs with come first,
  in their order, and the profile's other folders after them, so that a
  system profile such as macOS's `path_helper` does not put `/usr/bin` in
  front of Homebrew or an activated virtual environment. A profile that
  ends the shell, such as one that runs `exit` or `exec` of another shell,
  leaves the command unrun, and the result, a background command's end and
  a monitor's end say that it did not run; one that only sends the shell's
  output elsewhere, such as `exec >/dev/null`, lets it run. A profile that
  traces commands (`set -x`) traces the command, not SUPER's work on
  `PATH`. A POSIX shell runs the command with `eval`, so a syntax error in
  it comes back with the shell's message and the command's own line
  numbers. Its output and errors
  come back together in the order it wrote them. PowerShell and cmd start
  as before.
- `timeout` is in milliseconds, 120,000 (two minutes) by default and 600,000
  at most. A command that starts with a sleep of 25 seconds or more, such as
  `sleep 30` or `sleep 60 && make`, is refused; it can wait in the background
  instead. A shorter sleep runs. Under PowerShell `Start-Sleep` counts as a
  sleep too.
- In the main session a `cd` carries over to the next command while it stays
  inside the session folder, with a POSIX shell or fish on macOS and Linux
  and with Git Bash on Windows.
  Only a command that ends with exit code 0 moves the shell: one that ends
  outside the session folder puts the shell back in it, and after a command
  that failed the shell stays where it was.
  A command that sets its own `EXIT` trap keeps its `cd` too, unless it also
  ends with `exit`. A subagent's commands always start in the session folder, and so does a
  new or resumed conversation. PowerShell and cmd start every command in
  the session folder. A command with a `cd` runs alone among the calls of
  one answer, so a `cd` in one command reaches the next.
- Several `Bash` calls of one answer run at the same time when the command
  of each only reads; every other command runs alone, in its place. See
  [Commands that only read](#commands-that-only-read).
- Up to 30,000 characters of output come back to the agent. Longer output is
  saved to a file, and the agent gets its path and the first 2,000 bytes.
- An exit code other than 0 is an error that starts with `Exit code N`. For
  `grep`, `rg`, `egrep`, `fgrep`, `find`, `findstr`, `diff`, `test`, `[`,
  `git grep` and `git diff` as the last command, exit code 1 is an answer,
  not an error.
- With `run_in_background` the command runs as a background task, for ten
  minutes by default and two hours at most. Its output goes to the task's
  output file, and the agent is told when it ends or reaches its limit. A
  `cd` in it moves only the command's own shell; when the command holds one,
  its result tells the agent the folder the session's shell stays in.
- `dangerouslyDisableSandbox` is accepted and has no effect, because SUPER
  has no sandbox.

In the advanced mode two tools come with `Bash`:

- `Monitor` watches a script or a WebSocket in the background. Each line the
  script writes to its standard output reaches the agent as an event, and
  lines that arrive within 200 ms come as one; standard error goes only to
  the monitor's output file. With `ws`, each text frame is an event, a binary
  frame shows as `[binary frame, N bytes]`, and a close from the server ends
  the watch; an error on the socket is told first, in a notice of its own. A
  monitor ends after `timeout_ms`, five minutes when the call names none and
  ten at most. A monitor has a budget of events: ten at once, and one more
  every two seconds. An event beyond the budget is dropped and counted, the
  agent is told how many before the next event that passes, and a monitor
  whose events have been dropped for more than 30 seconds is stopped; all of
  it stays in the output file. The agent is told when a monitor ends. At its
  time limit the notice names the limit and the events delivered, and the
  notice of a socket's close its close code and reason.
- `TaskStop` stops a background task by its id or its name: a command, a
  monitor, an agent or a workflow run. A command's and a monitor's name is
  the `description` its call gave it. An agent is stopped by the `name` its
  call gave it, which names the newest agent that was given it, and by its
  `description` as well. A name or description several running tasks share
  is refused, and the running one is stopped when a task that ended has the
  same name. It does not touch `/loop` and `/autoresearch` jobs. For an agent it answers once the agent's run has stopped (it waits
  up to ten seconds), so a `SendMessage` after it in the same answer
  resumes the agent.

#### Commands that only read

Before a command runs, SUPER asks one question about it: does it only read?
It reads the whole line with a shell grammar, follows every single command
in it, and says yes only when it is sure. Everything it cannot follow counts
as not read-only. The answer is used twice:

- **Run together.** `Bash` calls of one answer run at the same time when the
  command of each is read-only. A command with `cd`, `pushd`, `popd` or
  `chdir` runs alone all the same, because the next call must see where the
  shell is, and so does a call with `run_in_background`.
- **Refuse.** An `Explore` or `Plan` agent gets a command that is not
  read-only refused before it runs, in `Bash` and as the `command` of
  `Monitor`. The refusal names the first single command that did not pass,
  cut to 80 characters, or nothing when the line as a whole could not be
  followed. Its wording is a placeholder until it is written.

| Counts as read-only | Example |
| --- | --- |
| Reading commands joined by `;`, `&&`, `\|\|` or a pipe, or negated with `!` | `test -f a.txt && cat a.txt` |
| `git` with a reading subcommand, also in another folder | `git log --oneline -5`, `git -C sub status`, `cd sub && git diff` |
| Input from a file, output to `/dev/null`, a copy of an output | `ls 2>/dev/null`, `ls 2>&1` |
| A file pattern with a command that cannot write | `cat *.txt`, `wc -l *.txt` |
| Tests, and `if`, `while` and `until` over commands that pass | `[ -f a.txt ]`, `[[ -f a.txt ]]` |
| A `for` loop that does not use its variable | `for f in a b; do ls; done` |
| A here-document with a quoted start word, a here-string, arithmetic on numbers | `wc -l <<< hello`, `echo $((1+2))` |
| `xargs` in front of a reading command | `ls \| xargs wc -l` |
| `cd`, also in front of a reading command | `cd sub && ls` |

| Does not count as read-only | Example |
| --- | --- |
| Output to a file | `ls >> out.txt` |
| A program or an option that is not on the lists of reading ones | `cargo build`, `npm ls`, `awk …`, `sort -o`, `sed -i`, `find -delete`, `env` |
| Every `$name` and `${…}`, also for a name the shell always has | `echo $HOME`, `cat "$PWD/a.txt"` |
| A loop variable that is used, a variable the line sets and then uses | `for f in *.txt; do cat "$f"; done` |
| A nested command as a whole argument | `cat $(echo a.txt)` |
| `case`, `while read`, groups in parentheses or braces, functions, `&` | `(cd sub && ls)`, `ls &` |
| An assignment alone, `export` and the other declarations | `X=1` |
| `git` with another option before its subcommand | `git --no-pager log` |

So an agent that is held to reading writes `ls *.rs | xargs wc -l` where it
would have written a loop over `"$f"`, or uses `Read`.

The check is for the POSIX shells (Bash, zsh, `sh` and their relatives) and
fish. In fish a line with a nested command, with a backslash before `'` or
`\` inside single quotes, or with a word that begins with `^` is not
read-only, because fish reads those in its own way. In a shell that does not
have `[[` as a keyword (`sh`, dash, ash, yash, fish) a line with a `[[` test
is not read-only, because that shell runs what stands inside. Under
PowerShell, cmd and a shell SUPER does not know no command counts as
read-only: no `Bash` call runs together with others there, and nothing is
refused. A line of more than 10,000 characters is not read-only. A
`shellCommandPrefix` is not part of what is read. The check reads only the
command's text; it does not look at files, and it does not know what an
alias or a function of your profile makes of a name.

### Wake-ups and worktrees

In the advanced mode the main session has three more tools alongside `Read`
or `Bash`. A subagent has none of them.

- `ScheduleWakeup` brings the agent back later. `delaySeconds` is kept
  between 60 and 3,600. The wake-up brings back its `prompt`: during a
  self-paced `/loop` as the loop's next round, and `stop` ends the loop;
  outside a loop as a turn of its own, and `stop` cancels it. A call without
  `stop` needs `delaySeconds`, `reason` and `prompt`. A session has one
  pending wake-up at a time, and a new one replaces it. When it comes due it
  starts a turn, or waits for the turn that runs. `reason` and `noop` are
  shown in the transcript and kept in the session; they change nothing else.
  The terminal folds consecutive wake-ups and rounds marked `noop` into one
  line with their count, `loop round 5/100 · still waiting · noop ×4`. The
  session remembers its wake-up and its self-paced loop: opened again, a
  wake-up whose time has passed comes at once and a later one at its time,
  and the loop goes on. The daemon keeps a session loaded while its wake-up
  is pending, and after a restart loads it again when the wake-up is due.
  `super -p` and `--mode json` wait for a pending wake-up and the turn it
  starts before they exit; `Ctrl+C` ends the wait, and the wake-up stays
  with the session.
- `EnterWorktree` moves the session into a git worktree. With `name`, or with
  neither `name` nor `path`, it makes one, `.super/worktrees/<name>` at the
  top of the project (the main working tree, also when the session works in
  a linked worktree of yours, where `HEAD` is that worktree's; that linked
  worktree itself when the repository is bare and has no main working
  tree), on the new
  branch `worktree-<name>`; without a name it gets eight
  random letters and digits. A name may hold `/`: each part between slashes
  takes letters, digits, dots, underscores and dashes, and the whole name
  at most 64 characters. The folder and the branch get `+` in place of `/`,
  so `feature/x` gets the folder `.super/worktrees/feature+x` and the branch
  `worktree-feature+x`. With `path` it enters a worktree that exists and
  that `git worktree list` shows: one of the session's repository, or one
  of a repository nested inside the session's folder, also when that folder
  is no repository itself and only holds repositories. From then on `Bash`,
  the file tools and the working directory in the system prompt use the
  worktree, and so do the subagents the session starts, your `!command` and
  a client's `bash` command. A session in a worktree makes no new one. With
  `path` it switches into another worktree under `.super/worktrees/` of the
  same repository; the earlier one stays as it is, and only the new one is
  the session's worktree from then on. The session remembers its worktree:
  opened again (`super -c`, `--session`, the daemon), it works there again,
  or in its own folder with a line that says so when the worktree's folder
  is gone.
- `ExitWorktree` takes the session back to the folder it worked in before
  it entered a worktree. `action` `keep` leaves the worktree and its branch.
  `remove` deletes both, and is only for a worktree `EnterWorktree` made in
  this session: for one the session entered by its path it is refused, also
  when the session made it earlier and came back to it by its path, and
  `keep` is the way back. `remove` is also refused while the worktree has
  uncommitted files or commits after the one it started from, unless
  `discard_changes` is set, and while a background task started in it still
  runs. When git refuses to delete the branch, for example because another
  working tree has it checked out, the worktree is removed, the branch is
  kept, and the result says so.

`worktree.baseRef` chooses where a new worktree's branch starts, for
`EnterWorktree` and for subagents with `isolation` set to `worktree`:

- `fresh`, the default, starts from the default branch of the `origin`
  remote, which SUPER fetches first for at most 30 seconds; at that limit
  the fetch is stopped with everything it started, such as `git
  remote-http` or `ssh`. A repository without such a branch starts from
  `HEAD`.
- `head` starts from `HEAD`, the state your folder is in.

```json
{ "worktree": { "baseRef": "head" } }
```

When you quit the terminal while the session works in a worktree it made,
SUPER asks whether to keep or remove the worktree, and each choice names its
folder; `Esc` goes back to the session. Remote controllers see the same question and may answer it. A
session stopped from an app or with `stop_session` asks its clients the same
way and keeps the worktree when nobody answers within a minute. A session
the daemon unloads while idle, `super -p`, `--mode json`, `--mode rpc` and
the editor mode keep the worktree without asking; the daemon's session is in
it again when it is loaded, and the others say at their end where it is:
`super -p` and the editor mode in a line on standard error, `--mode json` and
`--mode rpc` with a last `worktree_kept` event. A new conversation starts in the session
folder; a session opened again works in its worktree again.

## Experimental context file

For long tasks, let the model decide which conversation details to keep.
This experimental mode gives it an editable context file, so it can replace
old logs and failed attempts with task notes as it works.

Enable it for one run:

```bash
super --experimental-context-file
```

Ask the model to keep important facts, current progress, and remaining checks
in its context file. SUPER applies valid edits before the next model request
and keeps new user messages and tool results. If an edit is invalid, SUPER
keeps the previous context and asks the model to repair it. Automatic
compaction remains available.

Saved sessions retain the full conversation record and restore accepted
context edits when you resume. Use `--no-session` to work without saving.

The default is off. Set `"experimentalContextFile": true` in
`~/.super/agent/settings.json` to enable it for future sessions. Project
settings cannot change this choice.

The method comes from [Context Language Models](https://arxiv.org/abs/2609.37725).
Benefits over the SUPER baseline have not been measured. Context edits can
reduce provider cache reuse and increase cost.

## Compatibility

SUPER tracks [Pi v0.99.1](https://github.com/earendil-works/pi/releases/tag/v0.99.1).
You can continue compatible Pi sessions and use the updated model catalog,
core commands, and conversation compaction. SUPER also supports OpenAI
Responses over WebSocket.

SUPER does not include Pi's TypeScript extension runtime or JavaScript codemode.
The tracked Pi release is recorded in `Cargo.toml`.

## Development

Use Rust stable and cargo-nextest:

```bash
cargo nextest run --workspace --all-targets
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
just pgo-test
just pgo-bench
```

## Release

1. Set `[workspace.package].version` in `Cargo.toml`.
2. Add release notes to `CHANGELOG.md`.
3. Run `cargo check --workspace` to update `Cargo.lock`.
4. Run `just release-check VERSION`.
5. Commit the version, lock file, and changelog.
6. Run `just release VERSION` from a clean `main` branch.

The release command runs all checks, creates the tag, and starts the GitHub
release workflow.

## License

MIT. SUPER is inspired by Pi, which is also licensed under MIT.
