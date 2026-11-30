//! The guide the model works from when it writes a workflow script.
//!
//! The guide is the content of the built-in skill `workflow-authoring`,
//! which the model loads with the `Skill` tool when it needs it, because it
//! is long and most turns do not need it. It has to be accurate: it is the
//! only description of the language the model gets, and every inaccuracy
//! costs a round trip through a parse error. Its text is the slot
//! `Skill.workflow-authoring.text`, in which these names stand for values:
//!
//! - `{size_advice}`: the sentence on how many agents to aim for, the slot
//!   `Skill.workflow-authoring.size_advice` with the number in place of
//!   `{agents}`, or `Skill.workflow-authoring.size_advice.unrestricted`;
//! - `{max_agents}` and `{max_fanout}`: the limits of a run;
//! - `{example.<name>}`: the script of the slot
//!   `Skill.workflow-authoring.example.<name>`.
//!
//! A script the guide shows is an example slot, never text of the guide
//! itself: the tests at the bottom parse every example slot with the real
//! parser, so the guide cannot drift away from the implementation.

use crate::settings::WorkflowSize;
use crate::tools::monitor::fill;
use super_agent::placeholder::{SLOTS, prompt_todo};

/// Find the complete word or phrase that asks for a dynamic workflow.
///
/// This function is shared by interactive, print, and JSON prompt entry
/// points, so the same user text has the same meaning in every mode.
pub fn workflow_trigger(text: &str) -> Option<&'static str> {
    let lowered = text.to_lowercase();
    let words = lowered
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    for (phrase, phrase_words) in [
        ("use a workflow", &["use", "a", "workflow"][..]),
        ("run a workflow", &["run", "a", "workflow"][..]),
        ("as a workflow", &["as", "a", "workflow"][..]),
        ("dynamic workflow", &["dynamic", "workflow"][..]),
    ] {
        if words
            .windows(phrase_words.len())
            .any(|window| window == phrase_words)
        {
            return Some(phrase);
        }
    }
    words.contains(&"ultracode").then_some("ultracode")
}

/// The keys of the slots that hold the guide's example scripts start with
/// this; what follows it is the example's name.
const EXAMPLE_SLOTS: &str = "Skill.workflow-authoring.example.";

/// Every example script of the guide, as (name, script).
pub(crate) fn examples() -> Vec<(&'static str, &'static str)> {
    SLOTS
        .iter()
        .filter_map(|(key, text)| Some((key.strip_prefix(EXAMPLE_SLOTS)?, *text)))
        .collect()
}

/// Build the instructions, including the size advice the user chose.
pub fn authoring_prompt(size: WorkflowSize, max_agents: u32, max_fanout: usize) -> String {
    let size_advice = match size.target_agents() {
        Some(target) => fill(
            &prompt_todo("Skill.workflow-authoring.size_advice"),
            &[("agents", &target.to_string())],
            &[],
        ),
        None => prompt_todo("Skill.workflow-authoring.size_advice.unrestricted"),
    };
    let max_agents = max_agents.to_string();
    let max_fanout = max_fanout.to_string();
    let examples: Vec<(String, &str)> = examples()
        .into_iter()
        .map(|(name, script)| (format!("example.{name}"), script))
        .collect();
    let mut values: Vec<(&str, &str)> = vec![
        ("size_advice", &size_advice),
        ("max_agents", &max_agents),
        ("max_fanout", &max_fanout),
    ];
    values.extend(
        examples
            .iter()
            .map(|(name, script)| (name.as_str(), *script)),
    );
    // A guide that leaves a value out is sent without it.
    fill(&prompt_todo("Skill.workflow-authoring.text"), &[], &values)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The script of the example slot `name`.
    fn example(name: &str) -> &'static str {
        examples()
            .into_iter()
            .find(|(known, _)| *known == name)
            .map(|(_, script)| script)
            .unwrap_or_else(|| panic!("the guide has an example named {name}"))
    }

    #[test]
    fn every_example_of_the_guide_parses_with_the_real_parser() {
        // The instructions are the only description of the language the model
        // receives. If an example here stopped parsing, every workflow would
        // start with a wasted round trip.
        let examples = examples();
        assert!(!examples.is_empty());
        for (name, source) in examples {
            let script = super_workflow::Script::parse(source)
                .unwrap_or_else(|error| panic!("the {name} example must parse: {error}"));
            assert!(!script.meta().name.is_empty());
            assert!(!script.meta().description.is_empty());
        }
    }

    /// A script written into the guide's own text would be out of the test
    /// above. Every script of the guide is an example slot, and every
    /// example the text names exists.
    #[test]
    fn the_guide_shows_scripts_through_its_example_slots_only() {
        let text = prompt_todo("Skill.workflow-authoring.text");
        assert!(
            !text.contains("export const meta"),
            "put the script into a slot Skill.workflow-authoring.example.<name> and write {{example.<name>}} in its place"
        );
        let known: Vec<&str> = examples().into_iter().map(|(name, _)| name).collect();
        for named in text.split("{example.").skip(1) {
            let name = named.split('}').next().unwrap_or_default();
            assert!(known.contains(&name), "no example slot is named {name}");
        }
        // Each example reaches the guide the model reads.
        let guide = authoring_prompt(WorkflowSize::Medium, 1000, 4096);
        assert!(!guide.contains("{example."));
        for (name, script) in examples() {
            if text.contains(&format!("{{example.{name}}}")) {
                assert!(guide.contains(script), "{name}");
            }
        }
    }

    /// The script in the description of the `Workflow` tool: its lines from
    /// `export const meta` on, which are indented by two spaces there. `None`
    /// when the description holds no script.
    fn description_example() -> Option<String> {
        let description = super_agent::placeholder::tool_description("Workflow");
        let start = description.find("  export const meta")?;
        Some(
            description[start..]
                .lines()
                .take_while(|line| line.starts_with("  "))
                .map(|line| format!("{}\n", &line[2..]))
                .collect(),
        )
    }

    /// Answers a review with three findings named after the call's label,
    /// and a verification by its finding's title: one is real, one is not,
    /// and the agent of the third fails.
    struct ReviewAgents;

    #[async_trait::async_trait]
    impl super_workflow::AgentRunner for ReviewAgents {
        async fn run_agent(
            &self,
            request: super_workflow::AgentRequest,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> super_workflow::AgentOutcome {
            use super_workflow::AgentOutcome;
            let label = request.label.unwrap_or_default();
            if request.phase == "Review" {
                return AgentOutcome::Done(serde_json::json!({"findings": [
                    {"title": format!("{label} is real"), "file": "a.rs"},
                    {"title": format!("{label} is none"), "file": "b.rs"},
                    {"title": format!("{label} fails"), "file": "c.rs"},
                ]}));
            }
            if request.prompt.ends_with("fails") {
                return AgentOutcome::Failed("the agent failed".into());
            }
            AgentOutcome::Done(serde_json::json!({"isReal": request.prompt.ends_with("is real")}))
        }
    }

    /// The example the tool's description shows is a script the model
    /// copies, so it has to parse and run as it stands. It leaves its two
    /// schemas open; the test defines them.
    #[tokio::test]
    async fn the_example_in_the_tools_description_parses_and_runs() {
        let Some(example) = description_example() else {
            return;
        };
        let source = format!(
            "const FINDINGS_SCHEMA = {{type: 'object', required: ['findings']}}\n\
             const VERDICT_SCHEMA = {{type: 'object', required: ['isReal']}}\n\
             {example}"
        );
        let script = super_workflow::Script::parse(&source)
            .unwrap_or_else(|error| panic!("the example must parse: {error}\n{example}"));
        let workflow = super_workflow::Workflow::new(
            script,
            serde_json::Value::Null,
            "/repo".into(),
            std::sync::Arc::new(ReviewAgents),
            super_workflow::Limits::default(),
        );
        let result = workflow
            .run()
            .await
            .unwrap_or_else(|error| panic!("the example must run: {error}\n{example}"));
        assert_eq!(
            result,
            serde_json::json!({"confirmed": [
                {"title": "review:bugs is real", "file": "a.rs", "verdict": {"isReal": true}},
                {"title": "review:perf is real", "file": "a.rs", "verdict": {"isReal": true}},
            ]})
        );
    }

    #[test]
    fn the_fan_out_example_declares_the_phases_it_uses() {
        let script = super_workflow::Script::parse(example("fan_out")).unwrap();
        assert_eq!(script.declared_phases(), ["Discover", "Audit", "Report"]);
        // Its fan-out depends on a list fetched at run time, so the agent count
        // is deliberately not predicted.
        assert_eq!(script.estimated_agents(), None);
    }

    #[test]
    fn the_perspectives_example_has_a_known_agent_count() {
        let script = super_workflow::Script::parse(example("perspectives")).unwrap();
        // Three drafts plus the one that chooses between them.
        assert_eq!(script.estimated_agents(), Some(4));
    }

    /// The guide is the text of its slot with the values in their places:
    /// the advice for the size, with the size's number, and the limits.
    #[test]
    fn the_size_guideline_and_the_limits_reach_the_instructions() {
        let text = prompt_todo("Skill.workflow-authoring.text");
        let advice = prompt_todo("Skill.workflow-authoring.size_advice");
        for size in [
            WorkflowSize::Small,
            WorkflowSize::Medium,
            WorkflowSize::Large,
        ] {
            let agents = size.target_agents().unwrap().to_string();
            let guide = authoring_prompt(size, 123, 4567);
            assert!(!guide.contains("{size_advice}") && !guide.contains("{agents}"));
            if text.contains("{size_advice}") {
                assert!(
                    guide.contains(&advice.replace("{agents}", &agents)),
                    "{size:?}"
                );
            }
            if text.contains("{max_agents}") && text.contains("{max_fanout}") {
                assert!(guide.contains("123") && guide.contains("4567"));
            }
            assert!(!guide.contains("{max_agents}") && !guide.contains("{max_fanout}"));
        }

        let unrestricted = authoring_prompt(WorkflowSize::Unrestricted, 1000, 4096);
        if text.contains("{size_advice}") {
            assert!(unrestricted.contains(&prompt_todo(
                "Skill.workflow-authoring.size_advice.unrestricted"
            )));
        }
        // What is around the values is the slot's text, unchanged.
        let before = text.split("{size_advice}").next().unwrap();
        assert!(unrestricted.starts_with(before));
    }

    /// `name` selects a saved workflow, and a name no saved workflow has is
    /// an error, so the guide must not tell the model to give one beside its
    /// script.
    #[test]
    fn the_instructions_do_not_ask_for_a_name_beside_the_script() {
        let text = authoring_prompt(WorkflowSize::Medium, 1000, 4096);
        assert!(!text.contains("kebab-case `name`"));
        assert!(text.contains("Give `Workflow` a one-sentence `description` and the `script`."));
    }

    #[test]
    fn the_instructions_state_the_two_rules_that_break_scripts() {
        let text = authoring_prompt(WorkflowSize::Medium, 1000, 4096);
        assert!(text.contains("filter(Boolean)"));
        assert!(text.contains("schema"));
        assert!(text.contains("Date.now()"));
        // The template placeholder must survive formatting rather than being
        // eaten as a format argument.
        assert!(text.contains("${...}"));
    }
}
