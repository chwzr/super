//! The boundary between a workflow script and real agents.
//!
//! This crate never starts an agent itself. It hands a request to an
//! [`AgentRunner`] the host supplies. Tests supply a fake runner, so the whole
//! language is exercised without a model.

use serde_json::Value as Json;
use std::collections::HashMap;
use tokio_util::sync::CancellationToken;

/// Identifies one `agent()` call site by its position in the run.
///
/// Because the interpreter is deterministic, the same script with the same
/// arguments issues the same sequence of calls, so the position is a stable key
/// for [`Journal`] without any bookkeeping in the script itself.
pub type AgentId = u32;

/// One child agent to start.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRequest {
    /// Position of this `agent()` call in the run, counting from zero.
    pub index: AgentId,
    pub prompt: String,
    /// Display name for the progress view. Falls back to the phase and index.
    pub label: Option<String>,
    pub phase: String,
    /// A model pattern for the host to resolve, such as `sonnet` or
    /// `anthropic/claude-sonnet-5`.
    pub model: Option<String>,
    /// A thinking level name, such as `low` or `high`.
    pub effort: Option<String>,
    /// A JSON Schema the answer must satisfy. When set, the call returns parsed
    /// data instead of text.
    pub schema: Option<Json>,
    pub timeout_ms: Option<u64>,
}

/// How one child agent ended.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentOutcome {
    /// The agent answered. The value is text unless the request carried a
    /// schema, in which case it is the parsed structured answer.
    Done(Json),
    /// The user stopped this agent, or the whole run.
    Stopped,
    /// The agent failed after any retries the host applied.
    Failed(String),
    /// A usage limit refused the call before the agent could answer. The
    /// script gets null, as for a failure, but the call did not fail on its
    /// own account: a run that resumes this one runs it again and goes on
    /// reusing what finished after it ([`CallState::Unfinished`]).
    Refused(String),
}

/// Starts one child agent and waits for its answer.
#[async_trait::async_trait]
pub trait AgentRunner: Send + Sync + 'static {
    async fn run_agent(&self, request: AgentRequest, cancel: CancellationToken) -> AgentOutcome;

    /// Tokens this agent used, for the progress view. Hosts that do not track
    /// usage may leave this at zero.
    fn tokens_used(&self, _index: AgentId) -> u64 {
        0
    }

    /// The run's [`Journal`] changed. Called once per change, in the order
    /// the changes are made and before the next one: a host that writes the
    /// journal down as the run goes, so that a run cut off by the end of its
    /// process can be resumed, does it here. Hosts that keep the journal in
    /// memory only leave this alone.
    fn journal_changed(&self, _change: JournalChange<'_>) {}
}

/// What decides the answer of one `agent()` call besides its position in
/// the run: its prompt and the options that change the answer. A resumed
/// run reuses a remembered answer only for a call with the same key.
///
/// The other options of a call (`label`, `phase`, `timeoutMs`, `retries`)
/// change how it is shown or how long it may take, not what it answers, so
/// they are not part of the key.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CallKey {
    pub prompt: String,
    /// The JSON Schema the answer must satisfy.
    pub schema: Option<Json>,
    /// The model the script named for the call.
    pub model: Option<String>,
    /// The thinking level the script named for the call.
    pub effort: Option<String>,
}

impl CallKey {
    /// The key of the call `request` asks for.
    pub fn of(request: &AgentRequest) -> CallKey {
        CallKey {
            prompt: request.prompt.clone(),
            schema: request.schema.clone(),
            model: request.model.clone(),
            effort: request.effort.clone(),
        }
    }
}

/// A call with this prompt and no option that changes its answer.
impl From<&str> for CallKey {
    fn from(prompt: &str) -> CallKey {
        CallKey {
            prompt: prompt.to_string(),
            ..CallKey::default()
        }
    }
}

/// How far one call came in the run a [`Journal`] is of.
#[derive(Debug, Clone, PartialEq)]
pub enum CallState {
    /// It finished with this answer. A resumed run reuses the answer while
    /// the call's key is the same.
    Completed(Json),
    /// It failed. A resumed run runs it again, and every call after it:
    /// the script went on with a null a second attempt may replace.
    Failed,
    /// It started and never finished: it was still out when the run
    /// stopped, or a usage limit refused it. A resumed run runs it again
    /// and still reuses the calls that finished after it.
    Unfinished,
}

/// One change of a run's [`Journal`], for [`AgentRunner::journal_changed`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JournalChange<'a> {
    /// The call at `index` started; until another change says how it
    /// ended, it is unfinished.
    Started { index: AgentId, key: &'a CallKey },
    /// The call at `index` finished with `value`.
    Completed {
        index: AgentId,
        key: &'a CallKey,
        value: &'a Json,
    },
    /// The call at `index` failed.
    Failed { index: AgentId, key: &'a CallKey },
    /// Every position from `from` on was forgotten: the call there is not
    /// the one the journal knew, or it had failed.
    Invalidated { from: AgentId },
}

/// Bounds on one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Agents running at once.
    pub max_concurrency: usize,
    /// Agents started over the whole run, which bounds the cost of a runaway
    /// script.
    pub max_agents: u32,
    /// Items one `parallel()` or `pipeline()` call may accept. A longer list is
    /// an error rather than a silent truncation, because dropping part of the
    /// work without saying so is worse than refusing it.
    pub max_fanout: usize,
    /// Interpreter steps, which stops a loop that never terminates.
    pub max_steps: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_concurrency: default_concurrency(),
            max_agents: 1000,
            max_fanout: 4096,
            max_steps: 50_000_000,
        }
    }
}

/// Sixteen at once, or fewer on a machine or container with fewer cores.
fn default_concurrency() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4);
    cores.clamp(2, 16)
}

impl Limits {
    /// Clamp caller-supplied limits into a range the runtime can honor.
    pub fn sanitized(mut self) -> Limits {
        self.max_concurrency = self.max_concurrency.clamp(1, 16);
        self.max_agents = self.max_agents.clamp(1, 1000);
        self.max_fanout = self.max_fanout.clamp(1, 4096);
        self.max_steps = self.max_steps.max(1000);
        self
    }
}

/// What a run knows of its `agent()` calls, kept so that a later run of the
/// same script resumes it instead of starting over.
///
/// Each call is known by its position, with its [`CallKey`] and how far it
/// came ([`CallState`]). A resumed run goes through its calls in order:
///
/// - a call that finished, with the same key, gives its answer again;
/// - a call that started and never finished, with the same key, runs again,
///   and the calls after it are still reused;
/// - any other call ends the reuse: one that failed, one whose key differs
///   (the script was edited, or an earlier agent answered differently), one
///   the journal does not know. It runs again, and so does every call after
///   it, also where its own key is unchanged.
#[derive(Debug, Clone, Default)]
pub struct Journal {
    entries: HashMap<AgentId, (CallKey, CallState)>,
}

/// What a resumed run does with one call ([`Journal::replay`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Replay {
    /// Give this answer again.
    Reuse(Json),
    /// Run the call again and keep what the journal knows after it.
    Again,
    /// Run the call again and forget what the journal knows from it on.
    Stale,
}

impl Journal {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many calls the journal knows, in whatever state.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Remember one finished call for a later deterministic replay.
    ///
    /// Hosts normally obtain a journal from [`crate::Workflow::journal`]. This
    /// constructor is also useful for imported runs and for tests that need a
    /// large completed run without starting real child sessions.
    pub fn record_completed(&mut self, index: AgentId, key: impl Into<CallKey>, value: Json) {
        self.entries
            .insert(index, (key.into(), CallState::Completed(value)));
    }

    /// Remember that the call at `index` failed.
    pub fn record_failed(&mut self, index: AgentId, key: impl Into<CallKey>) {
        self.entries.insert(index, (key.into(), CallState::Failed));
    }

    /// Remember that the call at `index` started; it is unfinished until
    /// [`Journal::record_completed`] or [`Journal::record_failed`] says how
    /// it ended.
    pub fn record_started(&mut self, index: AgentId, key: impl Into<CallKey>) {
        self.entries
            .insert(index, (key.into(), CallState::Unfinished));
    }

    /// Every call the journal knows, by position: what a host writes down
    /// so that a run can be resumed after the process that ran it has
    /// ended. The three `record_` functions read each one back.
    pub fn calls(&self) -> Vec<(AgentId, &CallKey, &CallState)> {
        let mut calls: Vec<(AgentId, &CallKey, &CallState)> = self
            .entries
            .iter()
            .map(|(index, (key, state))| (*index, key, state))
            .collect();
        calls.sort_by_key(|(index, _, _)| *index);
        calls
    }

    /// Every finished call as (position, prompt, answer), by position.
    pub fn completed(&self) -> Vec<(AgentId, &str, &Json)> {
        self.calls()
            .into_iter()
            .filter_map(|(index, key, state)| match state {
                CallState::Completed(value) => Some((index, key.prompt.as_str(), value)),
                _ => None,
            })
            .collect()
    }

    /// What a resumed run does with the call at `index` whose key is `key`.
    pub(crate) fn replay(&self, index: AgentId, key: &CallKey) -> Replay {
        match self.entries.get(&index) {
            Some((recorded, CallState::Completed(value))) if recorded == key => {
                Replay::Reuse(value.clone())
            }
            Some((recorded, CallState::Unfinished)) if recorded == key => Replay::Again,
            _ => Replay::Stale,
        }
    }

    /// Whether anything is remembered at this position or a later one.
    pub(crate) fn has_from(&self, index: AgentId) -> bool {
        self.entries.keys().any(|recorded| *recorded >= index)
    }

    /// Forget this position and every later one.
    ///
    /// Called where the reuse ends: everything after a call that is not the
    /// one the journal knew, or that had failed, is no longer trustworthy,
    /// even if it completed. A host that reads a journal back from what
    /// [`AgentRunner::journal_changed`] reported replays a
    /// [`JournalChange::Invalidated`] with it.
    pub fn invalidate_from(&mut self, index: AgentId) {
        self.entries.retain(|recorded, _| *recorded < index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(text: &str) -> Json {
        Json::String(text.into())
    }

    #[test]
    fn a_finished_call_is_reused_while_its_key_is_the_same() {
        let mut journal = Journal::default();
        journal.record_completed(4, "audit a.rs", done("ok"));
        assert_eq!(
            journal.replay(4, &"audit a.rs".into()),
            Replay::Reuse(done("ok"))
        );
        assert_eq!(journal.replay(4, &"audit b.rs".into()), Replay::Stale);
        assert_eq!(journal.replay(5, &"audit a.rs".into()), Replay::Stale);
    }

    /// The options that change a call's answer are part of its key; a call
    /// that differs in one of them is another call.
    #[test]
    fn the_schema_the_model_and_the_effort_are_part_of_a_calls_key() {
        let key = CallKey {
            prompt: "audit a.rs".into(),
            schema: Some(serde_json::json!({"type": "object"})),
            model: Some("sonnet".into()),
            effort: Some("high".into()),
        };
        let mut journal = Journal::default();
        journal.record_completed(0, key.clone(), done("ok"));
        assert_eq!(journal.replay(0, &key), Replay::Reuse(done("ok")));
        for changed in [
            CallKey {
                schema: Some(serde_json::json!({"type": "array"})),
                ..key.clone()
            },
            CallKey {
                schema: None,
                ..key.clone()
            },
            CallKey {
                model: Some("haiku".into()),
                ..key.clone()
            },
            CallKey {
                model: None,
                ..key.clone()
            },
            CallKey {
                effort: Some("low".into()),
                ..key.clone()
            },
            CallKey {
                effort: None,
                ..key.clone()
            },
            "audit a.rs".into(),
        ] {
            assert_eq!(journal.replay(0, &changed), Replay::Stale, "{changed:?}");
        }
    }

    #[test]
    fn a_failed_call_ends_reuse_and_an_unfinished_one_only_runs_again() {
        let mut journal = Journal::default();
        journal.record_completed(0, "a", done("one"));
        journal.record_failed(1, "b");
        journal.record_started(2, "c");
        assert_eq!(journal.len(), 3);
        assert_eq!(journal.replay(1, &"b".into()), Replay::Stale);
        assert_eq!(journal.replay(2, &"c".into()), Replay::Again);
        // An unfinished call that is no longer the same call ends reuse too.
        assert_eq!(journal.replay(2, &"c, revised".into()), Replay::Stale);
        // A call that ends is no longer unfinished.
        journal.record_completed(2, "c", done("three"));
        assert_eq!(journal.replay(2, &"c".into()), Replay::Reuse(done("three")));
    }

    #[test]
    fn the_calls_read_back_by_position_in_their_states() {
        let mut journal = Journal::default();
        journal.record_completed(2, "c", done("three"));
        journal.record_completed(0, "a", done("one"));
        journal.record_failed(1, "b");
        journal.record_started(3, "d");
        let calls: Vec<(AgentId, String, CallState)> = journal
            .calls()
            .into_iter()
            .map(|(index, key, state)| (index, key.prompt.clone(), state.clone()))
            .collect();
        assert_eq!(
            calls,
            [
                (0, "a".to_string(), CallState::Completed(done("one"))),
                (1, "b".to_string(), CallState::Failed),
                (2, "c".to_string(), CallState::Completed(done("three"))),
                (3, "d".to_string(), CallState::Unfinished),
            ]
        );
        let completed: Vec<(AgentId, String, Json)> = journal
            .completed()
            .into_iter()
            .map(|(index, prompt, value)| (index, prompt.to_string(), value.clone()))
            .collect();
        assert_eq!(
            completed,
            [
                (0, "a".to_string(), done("one")),
                (2, "c".to_string(), done("three")),
            ]
        );
    }

    #[test]
    fn invalidating_a_position_drops_everything_after_it() {
        let mut journal = Journal::default();
        for index in 0..5 {
            journal.record_completed(index, "p", Json::Null);
        }
        assert!(journal.has_from(4) && !journal.has_from(5));
        journal.invalidate_from(2);
        assert_eq!(journal.len(), 2);
        assert_eq!(journal.replay(1, &"p".into()), Replay::Reuse(Json::Null));
        assert_eq!(journal.replay(2, &"p".into()), Replay::Stale);
    }

    #[test]
    fn limits_are_clamped_into_a_range_the_runtime_can_honor() {
        let limits = Limits {
            max_concurrency: 500,
            max_agents: 100_000,
            max_fanout: usize::MAX,
            max_steps: 1,
        }
        .sanitized();
        assert_eq!(limits.max_concurrency, 16);
        assert_eq!(limits.max_agents, 1000);
        assert_eq!(limits.max_fanout, 4096);
        assert_eq!(limits.max_steps, 1000);
    }

    #[test]
    fn the_default_concurrency_stays_within_bounds() {
        let limits = Limits::default();
        assert!((2..=16).contains(&limits.max_concurrency));
    }
}
