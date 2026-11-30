//! A run's journal on disk, so that a later run can resume it
//! (`resumeFromRunId`) after the run's record left the session's memory or
//! the process that ran it ended, also when that process ended in the
//! middle of the run.
//!
//! The file holds the `agent()` calls of the run: for each its position,
//! its prompt, the options that change its answer (`schema`, `model`,
//! `effort`) and how far it came. A resumed run goes by them
//! ([`super_workflow::Journal`]): a finished call with the same prompt and
//! options gives its answer again, one that started and never finished runs
//! again, and the first call that failed or is no longer the same call ends
//! the reuse.
//!
//! It is JSON Lines, written as the run goes: a first line `{"runId": …}`
//! with the calls the run started from, then one line per change of the
//! journal. A call's line is `{"index", "prompt"}` with `schema`, `model`
//! and `effort` where the call has them, and with `"state": "started"` when
//! the call started, `"state": "failed"` when it failed, or `"result"` when
//! it finished; a later line of a position replaces an earlier one.
//! `{"invalidateFrom": n}` says that the calls from a position on were
//! forgotten. When the run ends the file is written again with one line
//! for each call. Reading it replays the lines in order; a line cut off
//! half-way, as the end of a process can leave it, is left out.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use super_workflow::{CallKey, CallState, Journal, JournalChange};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    run_id: String,
}

/// `state` of a call that started and has not ended.
const STARTED: &str = "started";

/// `state` of a call that failed.
const FAILED: &str = "failed";

/// Where the journal of the run `run_id` is kept in `directory`.
pub(crate) fn path_in(directory: &Path, run_id: &str) -> PathBuf {
    directory.join(format!("{run_id}.journal.jsonl"))
}

/// The line of the call at `index`: `state` for one that started or
/// failed, `result` for one that finished.
fn call_line(index: u32, key: &CallKey, state: Option<&str>, result: Option<&Value>) -> String {
    let mut line = Map::new();
    line.insert("index".into(), json!(index));
    line.insert("prompt".into(), json!(key.prompt));
    if let Some(schema) = &key.schema {
        line.insert("schema".into(), schema.clone());
    }
    if let Some(model) = &key.model {
        line.insert("model".into(), json!(model));
    }
    if let Some(effort) = &key.effort {
        line.insert("effort".into(), json!(effort));
    }
    if let Some(state) = state {
        line.insert("state".into(), json!(state));
    }
    if let Some(result) = result {
        line.insert("result".into(), result.clone());
    }
    Value::Object(line).to_string()
}

/// Write `journal` of the run `run_id` to `path` as a whole, through a
/// temporary file so that a reader never sees half of it: at the start of
/// a run, with the calls it resumes, and at its end.
pub(crate) fn save(path: &Path, run_id: &str, journal: &Journal) -> anyhow::Result<()> {
    let mut text = serde_json::to_string(&Header {
        run_id: run_id.to_string(),
    })?;
    text.push('\n');
    for (index, key, state) in journal.calls() {
        text.push_str(&match state {
            CallState::Completed(result) => call_line(index, key, None, Some(result)),
            CallState::Failed => call_line(index, key, Some(FAILED), None),
            CallState::Unfinished => call_line(index, key, Some(STARTED), None),
        });
        text.push('\n');
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("jsonl.tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

/// Add one change of a running run's journal to the file [`save`] began.
pub(crate) fn append(path: &Path, change: JournalChange<'_>) -> anyhow::Result<()> {
    let mut line = match change {
        JournalChange::Started { index, key } => call_line(index, key, Some(STARTED), None),
        JournalChange::Completed { index, key, value } => call_line(index, key, None, Some(value)),
        JournalChange::Failed { index, key } => call_line(index, key, Some(FAILED), None),
        JournalChange::Invalidated { from } => json!({"invalidateFrom": from}).to_string(),
    };
    line.push('\n');
    let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// Replay one line of the file into `journal`; a line that is none of the
/// file's lines changes nothing.
fn replay(journal: &mut Journal, line: &str) {
    let Ok(Value::Object(line)) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let position = |name: &str| {
        line.get(name)
            .and_then(Value::as_u64)
            .and_then(|position| u32::try_from(position).ok())
    };
    if let Some(from) = position("invalidateFrom") {
        journal.invalidate_from(from);
        return;
    }
    let (Some(index), Some(prompt)) = (position("index"), line.get("prompt")) else {
        return;
    };
    let Some(prompt) = prompt.as_str() else {
        return;
    };
    let text = |name: &str| line.get(name).and_then(Value::as_str).map(str::to_string);
    let key = CallKey {
        prompt: prompt.to_string(),
        schema: line.get("schema").cloned(),
        model: text("model"),
        effort: text("effort"),
    };
    match (
        line.get("state").and_then(Value::as_str),
        line.get("result"),
    ) {
        (Some(STARTED), _) => journal.record_started(index, key),
        (Some(FAILED), _) => journal.record_failed(index, key),
        (None, Some(result)) => journal.record_completed(index, key, result.clone()),
        _ => {}
    }
}

/// Read the journal that [`save`] and [`append`] wrote.
pub(crate) fn load(path: &Path) -> anyhow::Result<Journal> {
    let text = std::fs::read_to_string(path)?;
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let header = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("the file is empty"))?;
    serde_json::from_str::<Header>(header)?;
    let mut journal = Journal::default();
    for line in lines {
        replay(&mut journal, line);
    }
    Ok(journal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(journal: &Journal) -> Vec<(u32, String, Value)> {
        journal
            .completed()
            .into_iter()
            .map(|(index, prompt, value)| (index, prompt.to_string(), value.clone()))
            .collect()
    }

    #[test]
    fn a_saved_journal_reads_back_with_every_finished_call() {
        let directory = tempfile::tempdir().unwrap();
        let mut journal = Journal::default();
        journal.record_completed(0, "step one", Value::String("one".into()));
        journal.record_completed(3, "step four", serde_json::json!({"files": ["a.rs"]}));
        let path = path_in(&directory.path().join("workflows"), "wf_abcdefgh");
        save(&path, "wf_abcdefgh", &journal).unwrap();
        assert!(path.ends_with("workflows/wf_abcdefgh.journal.jsonl"));

        let loaded = load(&path).unwrap();
        assert_eq!(
            entries(&loaded),
            [
                (0, "step one".to_string(), Value::String("one".into())),
                (
                    3,
                    "step four".to_string(),
                    serde_json::json!({"files": ["a.rs"]})
                ),
            ]
        );
    }

    #[test]
    fn changes_written_as_the_run_goes_read_back_in_order_and_a_cut_line_is_left_out() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(directory.path(), "wf_running1");
        let mut resumed = Journal::default();
        resumed.record_completed(0, "one", Value::String("1".into()));
        resumed.record_completed(1, "two", Value::String("2".into()));
        save(&path, "wf_running1", &resumed).unwrap();
        append(&path, JournalChange::Invalidated { from: 1 }).unwrap();
        let value = Value::String("2 again".into());
        let revised = CallKey::from("two, revised");
        append(
            &path,
            JournalChange::Started {
                index: 1,
                key: &revised,
            },
        )
        .unwrap();
        append(
            &path,
            JournalChange::Completed {
                index: 1,
                key: &revised,
                value: &value,
            },
        )
        .unwrap();
        // The process ended in the middle of a line.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"index\":2,\"prom").unwrap();
        drop(file);

        assert_eq!(
            entries(&load(&path).unwrap()),
            [
                (0, "one".to_string(), Value::String("1".into())),
                (1, "two, revised".to_string(), value),
            ]
        );
    }

    /// Every call reads back as it was: with the options that are part of
    /// its key, and as finished, failed or never finished, whether the file
    /// was written as the run went or as a whole at its end.
    #[test]
    fn a_call_reads_back_with_its_options_and_with_how_far_it_came() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(directory.path(), "wf_states01");
        save(&path, "wf_states01", &Journal::default()).unwrap();
        let with_options = CallKey {
            prompt: "one".into(),
            schema: Some(serde_json::json!({"type": "object"})),
            model: Some("sonnet".into()),
            effort: Some("high".into()),
        };
        let plain = |prompt: &str| CallKey::from(prompt);
        let answer = serde_json::json!({"files": []});
        // A finished call whose answer is null is still a finished call.
        let changes = [
            JournalChange::Started {
                index: 0,
                key: &with_options,
            },
            JournalChange::Completed {
                index: 0,
                key: &with_options,
                value: &answer,
            },
            JournalChange::Started {
                index: 1,
                key: &plain("two"),
            },
            JournalChange::Failed {
                index: 1,
                key: &plain("two"),
            },
            JournalChange::Started {
                index: 2,
                key: &plain("three"),
            },
            JournalChange::Started {
                index: 3,
                key: &plain("four"),
            },
            JournalChange::Completed {
                index: 3,
                key: &plain("four"),
                value: &Value::Null,
            },
        ];
        for change in changes {
            append(&path, change).unwrap();
        }
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains(r#"{"index":2,"prompt":"three","state":"started"}"#),
            "{written}"
        );

        let states = |journal: &Journal| -> Vec<(u32, CallKey, CallState)> {
            journal
                .calls()
                .into_iter()
                .map(|(index, key, state)| (index, key.clone(), state.clone()))
                .collect()
        };
        let expected = vec![
            (
                0,
                with_options.clone(),
                CallState::Completed(answer.clone()),
            ),
            (1, plain("two"), CallState::Failed),
            (2, plain("three"), CallState::Unfinished),
            (3, plain("four"), CallState::Completed(Value::Null)),
        ];
        let loaded = load(&path).unwrap();
        assert_eq!(states(&loaded), expected);

        // Written again as a whole, as at the end of a run, it is the same.
        save(&path, "wf_states01", &loaded).unwrap();
        assert_eq!(states(&load(&path).unwrap()), expected);
    }

    /// A journal an earlier version wrote has finished calls only, without
    /// options.
    #[test]
    fn a_journal_of_finished_calls_only_still_reads() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(directory.path(), "wf_earlier1");
        std::fs::write(
            &path,
            "{\"runId\":\"wf_earlier1\"}\n{\"index\":0,\"prompt\":\"one\",\"result\":\"1\"}\n{\"invalidateFrom\":4}\n",
        )
        .unwrap();
        assert_eq!(
            entries(&load(&path).unwrap()),
            [(0, "one".to_string(), Value::String("1".into()))]
        );
    }
}
