//! One run of one script.

use crate::interp::{Interp, RunError};
use crate::progress::{RunSnapshot, RunState, RunStatus};
use crate::runner::{AgentId, AgentRunner, Journal, Limits};
use crate::script::Script;
use serde_json::Value as Json;
use std::sync::Arc;
use tokio::sync::watch;

/// A prepared run.
///
/// Building a workflow starts nothing. [`Workflow::run`] does the work, while
/// the control methods and [`Workflow::snapshot`] can be called from another
/// task at any time, which is what lets a user interface watch and steer a run
/// that is already going.
pub struct Workflow {
    script: Arc<Script>,
    state: Arc<RunState>,
    interp: Interp,
}

impl Workflow {
    pub fn new(
        script: Script,
        args: Json,
        cwd: String,
        runner: Arc<dyn AgentRunner>,
        limits: Limits,
    ) -> Workflow {
        Workflow::with_journal(script, args, cwd, runner, limits, Journal::default())
    }

    /// Build a run that reuses results from an earlier run of the same script.
    pub fn with_journal(
        script: Script,
        args: Json,
        cwd: String,
        runner: Arc<dyn AgentRunner>,
        limits: Limits,
        journal: Journal,
    ) -> Workflow {
        let limits = limits.sanitized();
        let script = Arc::new(script);
        let state = RunState::new(script.declared_phases());
        let interp = Interp::new(
            script.clone(),
            state.clone(),
            runner,
            limits,
            args,
            cwd,
            journal,
        );
        Workflow {
            script,
            state,
            interp,
        }
    }

    pub fn script(&self) -> &Script {
        &self.script
    }

    /// Run the script to completion.
    ///
    /// A stopped run is not an error: it returns whatever the script had
    /// produced, so completed work is not thrown away. A run stopped while
    /// its last agent call was in flight, whose script then returned, is
    /// stopped too, not completed.
    pub async fn run(&self) -> Result<Json, RunError> {
        let result = self.interp.run().await;
        match &result {
            Ok(_) if self.state.stop_token().is_cancelled() => {
                self.state.finish(RunStatus::Stopped, None)
            }
            Ok(_) => self.state.finish(RunStatus::Completed, None),
            Err(error) if self.state.stop_token().is_cancelled() => {
                self.state.finish(RunStatus::Stopped, None);
                return Ok(Json::Null);
            }
            Err(error) => self
                .state
                .finish(RunStatus::Failed, Some(error.to_string())),
        }
        result
    }

    /// Results worth keeping if this run is launched again.
    pub fn journal(&self) -> Journal {
        self.interp.journal()
    }

    pub fn snapshot(&self) -> Arc<RunSnapshot> {
        self.state.snapshot()
    }

    /// A receiver that changes whenever the run's state does, so a viewer
    /// redraws on change instead of polling.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.state.subscribe()
    }

    pub fn pause(&self) {
        self.state.pause();
    }

    pub fn resume(&self) {
        self.state.resume();
    }

    pub fn is_paused(&self) -> bool {
        self.state.is_paused()
    }

    /// Stop the whole run, cancelling every agent still working.
    pub fn stop(&self) {
        self.state.stop();
    }

    /// Stop one agent. Its `agent()` call returns null, and the script carries
    /// on.
    pub fn stop_agent(&self, id: AgentId) {
        self.state.stop_agent(id);
    }

    /// Restart one queued or running agent with the same request.
    pub fn restart_agent(&self, id: AgentId) {
        self.state.restart_agent(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{AgentOutcome, AgentRequest};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio_util::sync::CancellationToken;

    /// A runner that answers immediately and records what it was asked.
    #[derive(Default)]
    struct FakeRunner {
        seen: Mutex<Vec<AgentRequest>>,
        calls: AtomicU32,
        /// Prompts that should fail rather than answer.
        fail_on: Vec<String>,
        /// Prompts a usage limit refuses.
        refuse_on: Vec<String>,
        /// Prompts whose agent works until it is stopped.
        hang_on: Vec<String>,
        /// What the journal told the host, in order.
        changes: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        fn shared() -> Arc<FakeRunner> {
            Arc::new(FakeRunner::default())
        }

        fn prompts(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|request| request.prompt.clone())
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl AgentRunner for FakeRunner {
        async fn run_agent(
            &self,
            request: AgentRequest,
            cancel: CancellationToken,
        ) -> AgentOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let prompt = request.prompt.clone();
            self.seen.lock().unwrap().push(request);
            let named = |needles: &[String]| needles.iter().any(|needle| prompt.contains(needle));
            if named(&self.fail_on) {
                return AgentOutcome::Failed("the agent failed".into());
            }
            if named(&self.refuse_on) {
                return AgentOutcome::Refused("the usage limit is reached".into());
            }
            if named(&self.hang_on) {
                cancel.cancelled().await;
                return AgentOutcome::Stopped;
            }
            AgentOutcome::Done(Json::String(format!("answer to {prompt}")))
        }

        fn tokens_used(&self, _index: AgentId) -> u64 {
            10
        }

        fn journal_changed(&self, change: crate::JournalChange<'_>) {
            let line = match change {
                crate::JournalChange::Started { index, key } => {
                    format!("{index} {} started", key.prompt)
                }
                crate::JournalChange::Completed { index, key, value } => {
                    format!("{index} {} = {value}", key.prompt)
                }
                crate::JournalChange::Failed { index, key } => {
                    format!("{index} {} failed", key.prompt)
                }
                crate::JournalChange::Invalidated { from } => format!("from {from} forgotten"),
            };
            self.changes.lock().unwrap().push(line);
        }
    }

    async fn run_script(source: &str) -> Result<Json, RunError> {
        run_with(source, FakeRunner::shared(), Json::Null).await
    }

    async fn run_with(source: &str, runner: Arc<FakeRunner>, args: Json) -> Result<Json, RunError> {
        let script = Script::parse(source).expect("script parses");
        Workflow::new(script, args, "/repo".into(), runner, Limits::default())
            .run()
            .await
    }

    const HEADER: &str = "export const meta = { name: 'test', description: 'A test workflow' }\n";

    fn script(body: &str) -> String {
        format!("{HEADER}{body}")
    }

    #[tokio::test]
    async fn a_script_returns_the_value_it_returns() {
        let result = run_script(&script("return 1 + 2")).await.unwrap();
        assert_eq!(result, serde_json::json!(3));
    }

    #[tokio::test]
    async fn an_agent_answer_flows_into_the_script() {
        let result = run_script(&script("const a = await agent('read the file')\nreturn a"))
            .await
            .unwrap();
        assert_eq!(result, Json::String("answer to read the file".into()));
    }

    #[tokio::test]
    async fn parallel_keeps_input_order() {
        let runner = FakeRunner::shared();
        let result = run_with(
            &script(
                "const out = await parallel([\n\
                 () => agent('one'),\n\
                 () => agent('two'),\n\
                 () => agent('three'),\n\
                 ])\nreturn out",
            ),
            runner.clone(),
            Json::Null,
        )
        .await
        .unwrap();
        let answers: Vec<&str> = result
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(
            answers,
            ["answer to one", "answer to two", "answer to three"]
        );
        assert_eq!(runner.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn pipeline_carries_each_item_through_every_stage() {
        let runner = FakeRunner::shared();
        let result = run_with(
            &script(
                "const out = await pipeline(['a.rs', 'b.rs'],\n\
                 file => agent(`audit ${file}`),\n\
                 finding => agent(`verify ${finding}`),\n\
                 )\nreturn out",
            ),
            runner.clone(),
            Json::Null,
        )
        .await
        .unwrap();
        assert_eq!(result.as_array().map(Vec::len), Some(2));
        let prompts = runner.prompts();
        assert!(prompts.contains(&"audit a.rs".to_string()));
        assert!(prompts.contains(&"verify answer to audit a.rs".to_string()));
        assert!(prompts.contains(&"verify answer to audit b.rs".to_string()));
    }

    #[tokio::test]
    async fn a_failed_agent_becomes_null_and_the_script_continues() {
        let runner = Arc::new(FakeRunner {
            fail_on: vec!["b.rs".into()],
            ..FakeRunner::default()
        });
        let result = run_with(
            &script(
                "const out = await pipeline(['a.rs', 'b.rs'], file => agent(`audit ${file}`))\n\
                 return out",
            ),
            runner,
            Json::Null,
        )
        .await
        .unwrap();
        let items = result.as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items[0].is_string());
        assert!(items[1].is_null());
    }

    #[tokio::test]
    async fn filter_boolean_drops_the_nulls_a_failure_leaves() {
        let runner = Arc::new(FakeRunner {
            fail_on: vec!["b.rs".into()],
            ..FakeRunner::default()
        });
        let result = run_with(
            &script(
                "const out = await pipeline(['a.rs', 'b.rs'], file => agent(`audit ${file}`))\n\
                 return out.filter(Boolean)",
            ),
            runner,
            Json::Null,
        )
        .await
        .unwrap();
        assert_eq!(result.as_array().map(Vec::len), Some(1));
    }

    #[tokio::test]
    async fn a_stage_after_a_failure_is_skipped() {
        let runner = Arc::new(FakeRunner {
            fail_on: vec!["audit b.rs".into()],
            ..FakeRunner::default()
        });
        run_with(
            &script(
                "const out = await pipeline(['a.rs', 'b.rs'],\n\
                 file => agent(`audit ${file}`),\n\
                 finding => agent(`verify ${finding}`),\n\
                 )\nreturn out",
            ),
            runner.clone(),
            Json::Null,
        )
        .await
        .unwrap();
        // Three calls, not four: the verify stage never ran for b.rs.
        assert_eq!(runner.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn args_reach_the_script_as_structured_data() {
        let result = run_with(
            &script("return args.issues.length"),
            FakeRunner::shared(),
            serde_json::json!({"issues": [1, 2, 3]}),
        )
        .await
        .unwrap();
        assert_eq!(result, serde_json::json!(3));
    }

    #[tokio::test]
    async fn phases_group_the_agents_that_follow_them() {
        let script_text = script(
            "phase('Discover')\nconst a = await agent('find')\n\
             phase('Audit')\nconst b = await agent('check')\nreturn [a, b]",
        );
        let parsed = Script::parse(&script_text).unwrap();
        let workflow = Workflow::new(
            parsed,
            Json::Null,
            "/repo".into(),
            FakeRunner::shared(),
            Limits::default(),
        );
        workflow.run().await.unwrap();
        let snapshot = workflow.snapshot();
        assert_eq!(snapshot.phases.len(), 2);
        assert_eq!(snapshot.phases[0].title, "Discover");
        assert_eq!(snapshot.phases[0].agents.len(), 1);
        assert_eq!(snapshot.phases[1].agents.len(), 1);
        assert_eq!(snapshot.status, RunStatus::Completed);
        assert_eq!(snapshot.tokens, 20);
    }

    #[tokio::test]
    async fn log_lines_reach_the_progress_view() {
        let parsed = Script::parse(&script("log('starting the sweep')\nreturn 1")).unwrap();
        let workflow = Workflow::new(
            parsed,
            Json::Null,
            "/repo".into(),
            FakeRunner::shared(),
            Limits::default(),
        );
        workflow.run().await.unwrap();
        assert_eq!(workflow.snapshot().log, ["starting the sweep"]);
    }

    // ----- determinism ------------------------------------------------------

    #[tokio::test]
    async fn the_clock_and_the_random_generator_are_unavailable() {
        let error = run_script(&script("return Date.now()")).await.unwrap_err();
        assert!(error.message.contains("repeatable"));
        assert!(error.message.contains("through `args`"));

        let error = run_script(&script("return Math.random()"))
            .await
            .unwrap_err();
        assert!(error.message.contains("repeatable"));

        let error = run_script(&script("return new Date()")).await.unwrap_err();
        assert!(error.message.contains("repeatable"));
    }

    // ----- limits -----------------------------------------------------------

    #[tokio::test]
    async fn an_oversized_fan_out_is_refused_rather_than_truncated() {
        let parsed = Script::parse(&script(
            "const items = []\n\
             while (items.length < 10) { items.push(items.length) }\n\
             return await pipeline(items, item => agent(`check ${item}`))",
        ))
        .unwrap();
        let workflow = Workflow::new(
            parsed,
            Json::Null,
            "/repo".into(),
            FakeRunner::shared(),
            Limits {
                max_fanout: 4,
                ..Limits::default()
            },
        );
        let error = workflow.run().await.unwrap_err();
        assert!(error.message.contains("more than the limit of 4"));
        assert!(error.message.contains("smaller batches"));
    }

    #[tokio::test]
    async fn the_agent_cap_stops_a_runaway_script() {
        let parsed = Script::parse(&script(
            "let count = 0\nwhile (true) { await agent(`check ${count}`)\ncount = count + 1 }",
        ))
        .unwrap();
        let workflow = Workflow::new(
            parsed,
            Json::Null,
            "/repo".into(),
            FakeRunner::shared(),
            Limits {
                max_agents: 5,
                ..Limits::default()
            },
        );
        let error = workflow.run().await.unwrap_err();
        assert!(error.message.contains("limit of 5 agents"));
    }

    #[tokio::test]
    async fn the_step_cap_stops_a_loop_that_never_ends() {
        let parsed = Script::parse(&script("while (true) { const a = 1 }")).unwrap();
        let workflow = Workflow::new(
            parsed,
            Json::Null,
            "/repo".into(),
            FakeRunner::shared(),
            Limits {
                max_steps: 5_000,
                ..Limits::default()
            },
        );
        let error = workflow.run().await.unwrap_err();
        assert!(error.message.contains("steps and was stopped"));
    }

    #[tokio::test]
    async fn endless_recursion_is_an_error_not_a_crash() {
        let error = run_script(&script("const f = x => f(x)\nreturn f(1)"))
            .await
            .unwrap_err();
        assert!(error.message.contains("deep"));
    }

    // ----- nesting ----------------------------------------------------------

    /// Answers a call that asks for structured data with two findings, and
    /// every other call with text.
    #[derive(Default)]
    struct ReviewRunner {
        prompts: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl AgentRunner for ReviewRunner {
        async fn run_agent(
            &self,
            request: AgentRequest,
            _cancel: CancellationToken,
        ) -> AgentOutcome {
            self.prompts.lock().unwrap().push(request.prompt.clone());
            if request.schema.is_some() {
                AgentOutcome::Done(serde_json::json!({"findings": [
                    {"title": format!("{} one", request.prompt)},
                    {"title": format!("{} two", request.prompt)},
                ]}))
            } else {
                AgentOutcome::Done(Json::String(format!("checked {}", request.prompt)))
            }
        }
    }

    /// The shape a review workflow is first written in: an agent call inside
    /// two functions inside `map`, `parallel` and a stage of `pipeline`.
    #[tokio::test]
    async fn an_agent_call_inside_two_functions_inside_map_parallel_and_a_pipeline_stage_runs() {
        let source = script(
            "const results = await pipeline(\n\
             \x20 ['bugs', 'perf'],\n\
             \x20 d => agent(`review ${d}`, {label: `review:${d}`, phase: 'Review', schema: {type: 'object'}}),\n\
             \x20 review => parallel(review.findings.map(f => () =>\n\
             \x20   agent(`verify ${f.title}`, {label: `verify:${f.title}`, phase: 'Verify'})\n\
             \x20 ))\n\
             )\n\
             return results.flat()",
        );
        let runner = Arc::new(ReviewRunner::default());
        let workflow = Workflow::new(
            Script::parse(&source).expect("the shape parses"),
            Json::Null,
            "/repo".into(),
            runner.clone(),
            Limits::default(),
        );
        assert_eq!(
            workflow.run().await.unwrap(),
            serde_json::json!([
                "checked verify review bugs one",
                "checked verify review bugs two",
                "checked verify review perf one",
                "checked verify review perf two",
            ])
        );
        assert_eq!(runner.prompts.lock().unwrap().len(), 6);
    }

    /// The stack of a thread a workflow is parsed and run on: the worker
    /// threads of the runtime the binary builds have tokio's default, 2 MiB.
    const WORKFLOW_THREAD_STACK: usize = 2 * 1024 * 1024;

    /// Parse `source` and run it, on a thread with the stack a workflow has.
    fn parse_and_run_on_a_workflow_thread(source: String) -> Result<Json, String> {
        std::thread::Builder::new()
            .stack_size(WORKFLOW_THREAD_STACK)
            .spawn(move || {
                let script = Script::parse(&source).map_err(|error| error.message)?;
                let workflow = Workflow::new(
                    script,
                    Json::Null,
                    "/repo".into(),
                    FakeRunner::shared(),
                    Limits::default(),
                );
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime")
                    .block_on(workflow.run())
                    .map_err(|error| error.message)
            })
            .expect("a thread")
            .join()
            .expect("the thread ends without a panic")
    }

    /// One way to nest: a script nested `levels` deep in it, and what the
    /// script returns.
    type Nesting = fn(usize) -> (String, Json);

    /// `open` and `close` around `inner`, `levels` times.
    fn wrapped(levels: usize, open: &str, inner: &str, close: &str) -> String {
        format!("{}{inner}{}", open.repeat(levels), close.repeat(levels))
    }

    fn groups(levels: usize) -> (String, Json) {
        (
            format!("return {}", wrapped(levels, "(", "1", ")")),
            serde_json::json!(1),
        )
    }

    fn arrays(levels: usize) -> (String, Json) {
        let mut value = serde_json::json!(1);
        for _ in 0..levels {
            value = serde_json::json!([value]);
        }
        (format!("return {}", wrapped(levels, "[", "1", "]")), value)
    }

    fn objects(levels: usize) -> (String, Json) {
        let mut value = serde_json::json!(1);
        for _ in 0..levels {
            value = serde_json::json!({"a": value});
        }
        (
            format!("return {}", wrapped(levels, "{a: ", "1", "}")),
            value,
        )
    }

    /// The tokenizer has its own limit for strings inside strings, 16, so
    /// the levels beyond it are groups inside the innermost string.
    fn templates(levels: usize) -> (String, Json) {
        let strings = levels.min(16);
        let inner = wrapped(levels - strings, "(", "1", ")");
        (
            format!("return {}", wrapped(strings, "`a${", &inner, "}`")),
            Json::String(format!("{}1", "a".repeat(strings))),
        )
    }

    fn arguments(levels: usize) -> (String, Json) {
        (
            format!(
                "const same = value => value\nreturn {}",
                wrapped(levels, "same(", "1", ")")
            ),
            serde_json::json!(1),
        )
    }

    fn blocks(levels: usize) -> (String, Json) {
        (
            wrapped(levels, "if (true) { ", "return 1", " }"),
            serde_json::json!(1),
        )
    }

    /// A function called where it is written costs three steps: the group
    /// around it, its body, and the expression that is its body.
    fn functions(levels: usize) -> (String, Json) {
        (
            format!("return {}", wrapped(levels, "(() => ", "1", ")()")),
            serde_json::json!(1),
        )
    }

    /// A statement costs one step, a function's body one, and each
    /// expression inside another one: the operators of an expression cost
    /// none. A script at the limit of 64 steps parses and runs on the stack
    /// a workflow has, and one step more is refused.
    #[test]
    fn a_script_at_the_nesting_limit_parses_and_runs_and_one_step_more_is_refused() {
        // The `return` and its expression are two steps; an `if` is one
        // step, and so is the `return` in the innermost one.
        let shapes: [(&str, Nesting, usize); 7] = [
            ("groups", groups, 62),
            ("arrays", arrays, 62),
            ("objects", objects, 62),
            ("templates", templates, 62),
            ("arguments", arguments, 62),
            ("blocks", blocks, 62),
            ("functions", functions, 20),
        ];
        for (name, shape, levels) in shapes {
            let (body, expected) = shape(levels);
            assert_eq!(
                parse_and_run_on_a_workflow_thread(script(&body)),
                Ok(expected),
                "{name} nested {levels} deep"
            );
            let (body, _) = shape(levels + 1);
            assert_eq!(
                parse_and_run_on_a_workflow_thread(script(&body)),
                Err("this script nests too deeply".to_string()),
                "{name} nested {} deep",
                levels + 1
            );
        }
    }

    /// Every operator level in one expression, at the deepest place a
    /// script may have: the levels take no step of their own.
    #[test]
    fn the_operators_of_an_expression_cost_no_nesting_step() {
        let operators = "1 + 2 * 3 - 4 / 2 % 5 < 9 && !false || null ?? 7 === 7 ? 1 : 0";
        let body = format!("return {}", wrapped(61, "(", operators, ")"));
        assert_eq!(
            parse_and_run_on_a_workflow_thread(script(&body)),
            Ok(serde_json::json!(1))
        );
    }

    // ----- resume -----------------------------------------------------------

    #[tokio::test]
    async fn a_relaunched_run_reuses_results_up_to_the_first_changed_prompt() {
        let first_source = script(
            "const a = await agent('step one')\n\
             const b = await agent('step two')\n\
             const c = await agent('step three')\n\
             return [a, b, c]",
        );
        let runner = FakeRunner::shared();
        let workflow = Workflow::new(
            Script::parse(&first_source).unwrap(),
            Json::Null,
            "/repo".into(),
            runner.clone(),
            Limits::default(),
        );
        workflow.run().await.unwrap();
        assert_eq!(runner.calls.load(Ordering::SeqCst), 3);
        let journal = workflow.journal();
        assert_eq!(journal.len(), 3);

        // The second agent's prompt changes, so it and everything after it run
        // again while the first is replayed.
        let edited_source = script(
            "const a = await agent('step one')\n\
             const b = await agent('step two, revised')\n\
             const c = await agent('step three')\n\
             return [a, b, c]",
        );
        let second_runner = FakeRunner::shared();
        let resumed = Workflow::with_journal(
            Script::parse(&edited_source).unwrap(),
            Json::Null,
            "/repo".into(),
            second_runner.clone(),
            Limits::default(),
            journal,
        );
        resumed.run().await.unwrap();
        assert_eq!(second_runner.calls.load(Ordering::SeqCst), 2);
        assert_eq!(second_runner.prompts(), ["step two, revised", "step three"]);

        let snapshot = resumed.snapshot();
        let statuses: Vec<_> = snapshot.phases[0]
            .agents
            .iter()
            .map(|agent| agent.status)
            .collect();
        assert_eq!(statuses[0], crate::progress::AgentStatus::Reused);
        assert_eq!(statuses[1], crate::progress::AgentStatus::Completed);
    }

    #[tokio::test]
    async fn the_host_hears_of_each_journal_change_as_it_is_made() {
        let source = |second: &str| {
            script(&format!(
                "const a = await agent('one')\n\
                 const b = await agent('{second}')\n\
                 const c = await agent('three')\n\
                 return [a, b, c]"
            ))
        };
        let runner = FakeRunner::shared();
        let first = Workflow::new(
            Script::parse(&source("two")).unwrap(),
            Json::Null,
            "/repo".into(),
            runner.clone(),
            Limits::default(),
        );
        first.run().await.unwrap();
        assert_eq!(
            *runner.changes.lock().unwrap(),
            [
                "0 one started",
                "0 one = \"answer to one\"",
                "1 two started",
                "1 two = \"answer to two\"",
                "2 three started",
                "2 three = \"answer to three\"",
            ]
        );

        // A changed prompt forgets it and what follows, before the new
        // calls start.
        let runner = FakeRunner::shared();
        let resumed = Workflow::with_journal(
            Script::parse(&source("two, revised")).unwrap(),
            Json::Null,
            "/repo".into(),
            runner.clone(),
            Limits::default(),
            first.journal(),
        );
        resumed.run().await.unwrap();
        assert_eq!(
            *runner.changes.lock().unwrap(),
            [
                "from 1 forgotten",
                "1 two, revised started",
                "1 two, revised = \"answer to two, revised\"",
                "2 three started",
                "2 three = \"answer to three\"",
            ]
        );
    }

    /// The three calls of the next tests, one after another.
    fn three_steps(second: &str) -> String {
        script(&format!(
            "const a = await agent('one')\n\
             const b = await agent('two'{second})\n\
             const c = await agent('three')\n\
             return [a, b, c]"
        ))
    }

    /// Run `source` anew with `runner`, and return the run.
    async fn first_run(source: &str, runner: Arc<FakeRunner>) -> Workflow {
        let workflow = Workflow::new(
            Script::parse(source).unwrap(),
            Json::Null,
            "/repo".into(),
            runner,
            Limits::default(),
        );
        workflow.run().await.unwrap();
        workflow
    }

    /// Run `source` from `journal` with a runner that answers everything,
    /// and return the prompts that ran again and what the host heard.
    async fn resumed(source: &str, journal: Journal) -> (Vec<String>, Vec<String>, Json) {
        let runner = FakeRunner::shared();
        let workflow = Workflow::with_journal(
            Script::parse(source).unwrap(),
            Json::Null,
            "/repo".into(),
            runner.clone(),
            Limits::default(),
            journal,
        );
        let result = workflow.run().await.unwrap();
        let changes = runner.changes.lock().unwrap().clone();
        (runner.prompts(), changes, result)
    }

    /// A call is the same call only with the same options that change its
    /// answer: the schema, the model and the effort. Its label, its phase,
    /// its time limit and its retries do not matter.
    #[tokio::test]
    async fn a_call_whose_schema_model_or_effort_changed_runs_again_with_the_calls_after_it() {
        let options = "{model: 'sonnet', effort: 'low', schema: {type: 'string'}, label: 'second'}";
        let first = first_run(&three_steps(&format!(", {options}")), FakeRunner::shared()).await;

        // Other options of the call changed: nothing runs again.
        let shown = options.replace(
            "label: 'second'",
            "label: 'b', phase: 'B', timeoutMs: 5, retries: 2",
        );
        let (ran, _, _) = resumed(&three_steps(&format!(", {shown}")), first.journal()).await;
        assert!(ran.is_empty(), "{ran:?}");

        for changed in [
            options.replace("'sonnet'", "'haiku'"),
            options.replace("'low'", "'high'"),
            options.replace("'string'", "'object'"),
            options.replace("model: 'sonnet', ", ""),
            options.replace("effort: 'low', ", ""),
            options.replace("schema: {type: 'string'}, ", ""),
        ] {
            let (ran, changes, _) =
                resumed(&three_steps(&format!(", {changed}")), first.journal()).await;
            assert_eq!(ran, ["two", "three"], "{changed}");
            assert_eq!(changes[0], "from 1 forgotten", "{changed}");
        }
    }

    #[tokio::test]
    async fn a_failed_call_ends_reuse_for_the_calls_after_it() {
        let runner = Arc::new(FakeRunner {
            fail_on: vec!["two".into()],
            ..FakeRunner::default()
        });
        let first = first_run(&three_steps(""), runner.clone()).await;
        assert_eq!(
            *runner.changes.lock().unwrap(),
            [
                "0 one started",
                "0 one = \"answer to one\"",
                "1 two started",
                "1 two failed",
                "2 three started",
                "2 three = \"answer to three\"",
            ]
        );

        // The third call finished and matches, and still runs again: it
        // came after the one that failed.
        let (ran, changes, result) = resumed(&three_steps(""), first.journal()).await;
        assert_eq!(ran, ["two", "three"]);
        assert_eq!(changes[0], "from 1 forgotten");
        assert_eq!(
            result,
            serde_json::json!(["answer to one", "answer to two", "answer to three"])
        );
    }

    #[tokio::test]
    async fn a_call_a_usage_limit_refused_runs_again_and_what_finished_after_it_is_reused() {
        let runner = Arc::new(FakeRunner {
            refuse_on: vec!["two".into()],
            ..FakeRunner::default()
        });
        let first = first_run(&three_steps(""), runner.clone()).await;
        // For the script the call failed: it got null and went on.
        assert_eq!(
            first.snapshot().phases[0].agents[1].status,
            crate::progress::AgentStatus::Failed
        );
        assert_eq!(
            *runner.changes.lock().unwrap(),
            [
                "0 one started",
                "0 one = \"answer to one\"",
                "1 two started",
                "2 three started",
                "2 three = \"answer to three\"",
            ]
        );

        let (ran, changes, result) = resumed(&three_steps(""), first.journal()).await;
        assert_eq!(ran, ["two"]);
        assert_eq!(changes, ["1 two = \"answer to two\""]);
        assert_eq!(
            result,
            serde_json::json!(["answer to one", "answer to two", "answer to three"])
        );
    }

    #[tokio::test]
    async fn a_call_still_out_when_the_run_stopped_runs_again_and_what_finished_beside_it_is_reused()
     {
        let source = script(
            "return await parallel([\n\
             () => agent('one'),\n\
             () => agent('two'),\n\
             () => agent('three'),\n\
             ])",
        );
        let runner = Arc::new(FakeRunner {
            hang_on: vec!["two".into()],
            ..FakeRunner::default()
        });
        let workflow = Arc::new(Workflow::new(
            Script::parse(&source).unwrap(),
            Json::Null,
            "/repo".into(),
            runner.clone(),
            Limits::default(),
        ));
        let run = {
            let workflow = workflow.clone();
            tokio::spawn(async move { workflow.run().await })
        };
        while workflow.journal().completed().len() < 2 {
            tokio::task::yield_now().await;
        }
        workflow.stop();
        run.await.unwrap().unwrap();
        assert_eq!(workflow.snapshot().status, RunStatus::Stopped);
        assert_eq!(
            workflow
                .journal()
                .calls()
                .into_iter()
                .map(|(index, _, state)| (index, state.clone()))
                .collect::<Vec<_>>(),
            [
                (
                    0,
                    crate::CallState::Completed(Json::String("answer to one".into()))
                ),
                (1, crate::CallState::Unfinished),
                (
                    2,
                    crate::CallState::Completed(Json::String("answer to three".into()))
                ),
            ]
        );

        let (ran, _, result) = resumed(&source, workflow.journal()).await;
        assert_eq!(ran, ["two"]);
        assert_eq!(
            result,
            serde_json::json!(["answer to one", "answer to two", "answer to three"])
        );

        // The call that was out is no longer the same call: reuse ends there.
        let (ran, changes, _) = resumed(
            &source.replace("'two'", "'two, revised'"),
            workflow.journal(),
        )
        .await;
        assert_eq!(ran, ["two, revised", "three"]);
        assert_eq!(changes[0], "from 1 forgotten");
    }

    /// In a `pipeline` the calls of one stage take their positions while
    /// the agents of the stage before work, so the first run numbers the
    /// first stage of every item before any second stage. A reused call
    /// answers at once; it still steps aside once, so the resumed run
    /// numbers its calls the same way and reuses all of them.
    #[tokio::test]
    async fn a_resumed_pipeline_gives_out_its_positions_in_the_order_of_the_first_run() {
        /// Works for one step of the run before it answers, as an agent
        /// that waits for a model does.
        #[derive(Default)]
        struct WaitingRunner {
            prompts: Mutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl AgentRunner for WaitingRunner {
            async fn run_agent(
                &self,
                request: AgentRequest,
                _cancel: CancellationToken,
            ) -> AgentOutcome {
                self.prompts.lock().unwrap().push(request.prompt.clone());
                tokio::task::yield_now().await;
                AgentOutcome::Done(Json::String(format!("answer to {}", request.prompt)))
            }
        }

        let source = script(
            "return await pipeline(['a', 'b', 'c'],\n\
             item => agent(`review ${item}`),\n\
             review => agent(`verify ${review}`),\n\
             )",
        );
        let run = |journal: Journal| {
            let runner = Arc::new(WaitingRunner::default());
            let workflow = Workflow::with_journal(
                Script::parse(&source).unwrap(),
                Json::Null,
                "/repo".into(),
                runner.clone(),
                Limits::default(),
                journal,
            );
            async move {
                let result = workflow.run().await.unwrap();
                let prompts = runner.prompts.lock().unwrap().clone();
                (result, prompts, workflow.journal())
            }
        };
        let (first, prompts, journal) = run(Journal::default()).await;
        assert_eq!(prompts.len(), 6);
        let positions: Vec<&str> = journal
            .completed()
            .into_iter()
            .map(|(_, prompt, _)| prompt)
            .collect();
        assert_eq!(
            positions[..3],
            ["review a", "review b", "review c"],
            "the first stage of every item comes first"
        );

        let (again, prompts, _) = run(journal.clone()).await;
        assert_eq!(again, first);
        assert!(prompts.is_empty(), "nothing runs again: {prompts:?}");
    }

    #[tokio::test]
    async fn an_unchanged_relaunch_starts_no_agents_at_all() {
        let source = script("const a = await agent('one')\nreturn a");
        let first = Workflow::new(
            Script::parse(&source).unwrap(),
            Json::Null,
            "/repo".into(),
            FakeRunner::shared(),
            Limits::default(),
        );
        let original = first.run().await.unwrap();

        let runner = FakeRunner::shared();
        let again = Workflow::with_journal(
            Script::parse(&source).unwrap(),
            Json::Null,
            "/repo".into(),
            runner.clone(),
            Limits::default(),
            first.journal(),
        );
        assert_eq!(again.run().await.unwrap(), original);
        assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    }

    // ----- control ----------------------------------------------------------

    #[tokio::test]
    async fn stopping_a_run_ends_it_without_losing_finished_work() {
        let parsed = Script::parse(&script(
            "const out = []\n\
             for (const item of args) { out.push(await agent(`check ${item}`)) }\n\
             return out",
        ))
        .unwrap();
        let workflow = Arc::new(Workflow::new(
            parsed,
            serde_json::json!([1, 2, 3, 4, 5]),
            "/repo".into(),
            FakeRunner::shared(),
            Limits::default(),
        ));
        workflow.stop();
        let result = workflow.run().await.unwrap();
        assert_eq!(result, Json::Null);
        assert_eq!(workflow.snapshot().status, RunStatus::Stopped);
    }

    /// A run stopped during its last agent call, whose script returns the
    /// stopped call's value, ends stopped.
    #[tokio::test]
    async fn a_run_stopped_during_its_last_agent_call_ends_stopped() {
        struct StopDuringCall {
            workflow: std::sync::OnceLock<std::sync::Weak<Workflow>>,
        }

        #[async_trait::async_trait]
        impl AgentRunner for StopDuringCall {
            async fn run_agent(
                &self,
                _request: AgentRequest,
                cancel: CancellationToken,
            ) -> AgentOutcome {
                if let Some(workflow) = self.workflow.get().and_then(|weak| weak.upgrade()) {
                    workflow.stop();
                }
                cancel.cancelled().await;
                AgentOutcome::Stopped
            }

            fn tokens_used(&self, _index: AgentId) -> u64 {
                0
            }
        }

        let runner = Arc::new(StopDuringCall {
            workflow: std::sync::OnceLock::new(),
        });
        let workflow = Arc::new(Workflow::new(
            Script::parse(&script("return await agent('K-ONE work')")).unwrap(),
            Json::Null,
            "/repo".into(),
            runner.clone(),
            Limits::default(),
        ));
        runner.workflow.set(Arc::downgrade(&workflow)).unwrap();
        workflow.run().await.unwrap();
        assert_eq!(workflow.snapshot().status, RunStatus::Stopped);
    }

    #[tokio::test]
    async fn a_running_agent_can_be_restarted() {
        struct RestartRunner {
            calls: AtomicU32,
            first_started: tokio::sync::Notify,
        }

        #[async_trait::async_trait]
        impl AgentRunner for RestartRunner {
            async fn run_agent(
                &self,
                _request: AgentRequest,
                cancel: CancellationToken,
            ) -> AgentOutcome {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.first_started.notify_one();
                    cancel.cancelled().await;
                    AgentOutcome::Stopped
                } else {
                    AgentOutcome::Done(Json::String("answer after restart".into()))
                }
            }

            fn tokens_used(&self, _index: AgentId) -> u64 {
                5
            }
        }

        let runner = Arc::new(RestartRunner {
            calls: AtomicU32::new(0),
            first_started: tokio::sync::Notify::new(),
        });
        let workflow = Arc::new(Workflow::new(
            Script::parse(&script("return await agent('check')")).unwrap(),
            Json::Null,
            "/repo".into(),
            runner.clone(),
            Limits::default(),
        ));
        let run = {
            let workflow = workflow.clone();
            tokio::spawn(async move { workflow.run().await })
        };
        runner.first_started.notified().await;
        workflow.restart_agent(0);

        assert_eq!(
            run.await.unwrap().unwrap(),
            Json::String("answer after restart".into())
        );
        assert_eq!(runner.calls.load(Ordering::SeqCst), 2);
        assert_eq!(workflow.snapshot().phases[0].agents.len(), 1);
        assert_eq!(
            workflow.snapshot().phases[0].agents[0].status,
            crate::progress::AgentStatus::Completed
        );
    }

    #[tokio::test]
    async fn a_run_reports_the_line_that_failed() {
        let error = run_script(&script("const a = 1\nreturn a.missingMethod()"))
            .await
            .unwrap_err();
        // Line 1 is the meta block, so the failure is on line 3.
        assert_eq!(error.line, 3);
        assert!(error.message.contains("missingMethod"));
    }

    #[tokio::test]
    async fn reading_a_field_from_a_failed_agent_explains_the_null() {
        let runner = Arc::new(FakeRunner {
            fail_on: vec!["find".into()],
            ..FakeRunner::default()
        });
        let error = run_with(
            &script("const found = await agent('find files')\nreturn found.files"),
            runner,
            Json::Null,
        )
        .await
        .unwrap_err();
        assert!(error.message.contains("an agent that failed returns null"));
    }
}

#[cfg(test)]
mod benchmarks {
    use super::*;
    use crate::runner::{AgentOutcome, AgentRequest};
    use tokio_util::sync::CancellationToken;

    /// Answers instantly, so a measurement is interpreter time and nothing else.
    struct InstantRunner;

    #[async_trait::async_trait]
    impl AgentRunner for InstantRunner {
        async fn run_agent(&self, _r: AgentRequest, _c: CancellationToken) -> AgentOutcome {
            AgentOutcome::Done(Json::String("ok".into()))
        }
    }

    #[test]
    #[ignore = "release-mode performance benchmark"]
    fn benchmark_performance_workflow_interpreter() {
        // One thousand orchestrated agents against a runner that returns at
        // once. Everything measured here is local work: the real cost of a run
        // is the model calls this deliberately leaves out.
        let source = format!(
            "{}\nconst out = await pipeline(args, item => agent(`check ${{item}}`))\n\
             return out.filter(Boolean).length",
            "export const meta = { name: 'bench', description: 'Interpreter benchmark' }",
        );
        let args = Json::Array((0..1000).map(Json::from).collect());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("benchmark runtime");

        super_bench::measure(
            "workflow_interpreter_1000_agents",
            9,
            1,
            "pipeline_over_1000_items_instant_runner",
            || {
                runtime.block_on(async {
                    let workflow = Workflow::new(
                        Script::parse(&source).expect("benchmark script parses"),
                        args.clone(),
                        "/repo".into(),
                        Arc::new(InstantRunner),
                        Limits::default(),
                    );
                    workflow.run().await.expect("the benchmark run succeeds")
                })
            },
        );
    }

    #[test]
    #[ignore = "release-mode performance benchmark"]
    fn benchmark_performance_workflow_snapshot() {
        // The terminal rebuilds a snapshot once per change, so this is the
        // per-frame cost of watching a large run.
        let state = crate::progress::RunState::new(&[
            "Discover".into(),
            "Audit".into(),
            "Verify".into(),
            "Rank".into(),
            "Report".into(),
        ]);
        for phase in ["Discover", "Audit", "Verify", "Rank", "Report"] {
            state.set_phase(phase);
            for index in 0..100u32 {
                state.register_agent(index, format!("{phase} agent {index}"), "prompt".into());
                state.agent_started(index);
                state.agent_finished(
                    index,
                    crate::progress::AgentStatus::Completed,
                    Some("a result".into()),
                    None,
                    1234,
                );
            }
        }
        assert_eq!(state.snapshot().total_agents(), 500);

        super_bench::measure(
            "workflow_snapshot_500_agents",
            21,
            200,
            "rebuild_snapshot_5_phases_500_agents",
            || {
                // A change first, so each sample builds a snapshot rather than
                // returning the cached one.
                state.log("tick".into());
                state.snapshot()
            },
        );
    }
}
