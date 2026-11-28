//! Proof that RPC mode is a working, language-neutral interface.
//!
//! The test drives the same server loop `super --mode rpc` runs, over an
//! in-memory pipe, and checks the exact JSON lines a client in any language
//! would see.

#![cfg(all(feature = "mock", feature = "rpc"))]

use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use super_sdk::mock::{MockProvider, MockScript, MockTurn};
use super_sdk::protocol::{Incoming, Response, decode_line};
use super_sdk::{Session, SessionOptions};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

struct Harness {
    _provider: MockProvider,
    _directory: tempfile::TempDir,
    input: tokio::io::DuplexStream,
    output: BufReader<tokio::io::DuplexStream>,
}

impl Harness {
    async fn start(script: MockScript) -> Harness {
        let directory = tempfile::tempdir().expect("temp dir");
        let provider = MockProvider::start(directory.path(), script)
            .await
            .expect("mock provider starts");
        let session: Arc<Session> = Session::create(SessionOptions {
            cwd: directory.path().to_path_buf(),
            model: Some("mock/mock-1".into()),
            models_file: Some(provider.catalog_path()),
            no_context_files: true,
            ..Default::default()
        })
        .await
        .expect("session builds");

        // `client_write` -> server input, server output -> `client_read`.
        let (client_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, client_read) = tokio::io::duplex(1024 * 1024);
        tokio::spawn(async move {
            let _ = super_sdk::rpc::serve_streams(session, server_read, server_write).await;
        });

        Harness {
            _provider: provider,
            _directory: directory,
            input: client_write,
            output: BufReader::new(client_read),
        }
    }

    async fn send(&mut self, command: Value) {
        let line = format!("{command}\n");
        self.input
            .write_all(line.as_bytes())
            .await
            .expect("write command");
        self.input.flush().await.expect("flush");
    }

    async fn next_line(&mut self) -> Value {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(20), self.output.read_line(&mut line))
            .await
            .expect("the server answered in time")
            .expect("read a line");
        assert!(read > 0, "the server closed the connection");
        serde_json::from_str(line.trim_end()).unwrap_or_else(|error| {
            panic!("server sent a line that is not JSON: {line:?} ({error})")
        })
    }

    /// Read lines until one matches `predicate`, collecting the rest.
    async fn read_until(&mut self, mut predicate: impl FnMut(&Value) -> bool) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let value = self.next_line().await;
            let matched = predicate(&value);
            seen.push(value);
            if matched {
                return seen;
            }
        }
    }
}

#[tokio::test]
async fn ping_answers_immediately_with_a_correlated_response() {
    let mut harness = Harness::start(MockScript::text("hi")).await;
    harness.send(json!({"id": "1", "type": "ping"})).await;
    let line = harness.next_line().await;
    assert_eq!(
        line,
        json!({
            "type": "response",
            "id": "1",
            "command": "ping",
            "success": true,
            "data": {"pong": true}
        })
    );
}

#[tokio::test]
async fn an_unknown_command_is_reported_without_closing_the_connection() {
    let mut harness = Harness::start(MockScript::text("hi")).await;
    harness.send(json!({"type": "teleport"})).await;
    let line = harness.next_line().await;
    assert_eq!(line["type"], "response");
    assert_eq!(line["command"], "parse");
    assert_eq!(line["success"], false);
    assert!(
        line["error"].as_str().unwrap().contains("teleport"),
        "{line}"
    );

    // The connection is still usable.
    harness.send(json!({"type": "ping"})).await;
    assert_eq!(harness.next_line().await["success"], true);
}

#[tokio::test]
async fn malformed_json_is_reported_without_closing_the_connection() {
    let mut harness = Harness::start(MockScript::text("hi")).await;
    harness
        .input
        .write_all(b"{not json at all}\n")
        .await
        .expect("write");
    let line = harness.next_line().await;
    assert_eq!(line["command"], "parse");
    assert_eq!(line["success"], false);

    harness.send(json!({"type": "ping"})).await;
    assert_eq!(harness.next_line().await["success"], true);
}

#[tokio::test]
async fn a_prompt_streams_events_and_ends_with_agent_settled() {
    let mut harness = Harness::start(MockScript::text("Hello from the mock provider.")).await;
    harness
        .send(json!({"id": "1", "type": "prompt", "message": "say hi"}))
        .await;

    let lines = harness
        .read_until(|value| value["type"] == "agent_settled")
        .await;

    // The command was accepted before the run finished.
    let acceptance = lines
        .iter()
        .find(|value| value["type"] == "response")
        .expect("an acceptance response");
    assert_eq!(acceptance["command"], "prompt");
    assert_eq!(acceptance["success"], true);
    assert_eq!(acceptance["id"], "1");
    assert_eq!(acceptance["data"]["disposition"], "started");

    let types: Vec<&str> = lines
        .iter()
        .filter_map(|value| value["type"].as_str())
        .collect();
    for expected in [
        "agent_start",
        "turn_start",
        "message_start",
        "message_update",
        "message_end",
        "agent_end",
        "agent_settled",
    ] {
        assert!(types.contains(&expected), "missing {expected}: {types:?}");
    }

    let streamed: String = lines
        .iter()
        .filter(|value| value["type"] == "message_update")
        .filter_map(|value| {
            let inner = &value["assistantMessageEvent"];
            (inner["type"] == "text_delta")
                .then(|| inner["delta"].as_str().unwrap_or_default().to_string())
        })
        .collect();
    assert_eq!(streamed, "Hello from the mock provider.");
}

#[tokio::test]
async fn a_tool_call_reaches_the_client_and_the_filesystem() {
    // The file tools take absolute paths, anywhere on the machine.
    let target = tempfile::tempdir().expect("temp dir");
    let path = target.path().join("note.txt");
    let script = MockScript {
        turns: vec![
            vec![MockTurn::ToolCall {
                id: "call_1".into(),
                name: "Write".into(),
                arguments: json!({"file_path": path, "content": "written over rpc\n"}),
            }],
            vec![MockTurn::Text("Wrote it.".into())],
        ],
    };
    let mut harness = Harness::start(script).await;

    harness
        .send(json!({"type": "prompt", "message": "write a note"}))
        .await;
    let lines = harness
        .read_until(|value| value["type"] == "agent_settled")
        .await;

    let start = lines
        .iter()
        .find(|value| value["type"] == "tool_execution_start")
        .expect("tool_execution_start");
    assert_eq!(start["toolName"], "Write");
    let end = lines
        .iter()
        .find(|value| value["type"] == "tool_execution_end")
        .expect("tool_execution_end");
    assert_eq!(end["isError"], false);
    assert_eq!(start["toolCallId"], end["toolCallId"]);

    assert_eq!(
        std::fs::read_to_string(&path).expect("the file was written"),
        "written over rpc\n"
    );

    harness
        .send(json!({"type": "get_last_assistant_text"}))
        .await;
    let response = harness
        .read_until(|value| value["type"] == "response")
        .await
        .pop()
        .unwrap();
    assert_eq!(response["data"]["text"], "Wrote it.");
}

// On several threads, as `super --mode rpc` runs it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_answer_to_abort_comes_after_the_events_of_the_turn_it_ended() {
    let script = MockScript {
        turns: vec![vec![MockTurn::ToolCall {
            id: "call_1".into(),
            name: "Bash".into(),
            arguments: json!({"command": "sleep 20; echo LONG-DONE"}),
        }]],
    };
    let mut harness = Harness::start(script).await;
    harness
        .send(json!({"type": "prompt", "message": "go"}))
        .await;
    harness
        .read_until(|value| value["type"] == "tool_execution_start")
        .await;
    harness.send(json!({"id": "a", "type": "abort"})).await;
    let lines = harness
        .read_until(|value| value["type"] == "response" && value["id"] == "a")
        .await;
    let kinds: Vec<&str> = lines
        .iter()
        .filter_map(|value| value["type"].as_str())
        .collect();
    for kind in ["tool_execution_end", "agent_end", "agent_settled"] {
        assert!(
            kinds.contains(&kind),
            "no {kind} before the answer: {kinds:?}"
        );
    }
}

#[tokio::test]
async fn direct_bash_updates_carry_the_request_id() {
    let mut harness = Harness::start(MockScript::text("hi")).await;
    harness
        .send(json!({"id": "shell-7", "type": "bash", "command": "printf streamed"}))
        .await;
    let mut saw_update = false;
    let mut saw_response = false;
    let lines = harness
        .read_until(|value| {
            saw_update |= value["type"] == "bash_execution_update";
            saw_response |= value["type"] == "response" && value["command"] == "bash";
            saw_update && saw_response
        })
        .await;
    let update = lines
        .iter()
        .find(|value| value["type"] == "bash_execution_update")
        .expect("a streaming shell update");
    assert_eq!(update["id"], "shell-7");
    assert_eq!(update["delta"], "streamed");
    let response = lines
        .iter()
        .find(|value| value["type"] == "response" && value["command"] == "bash")
        .unwrap();
    assert_eq!(response["id"], "shell-7");
    assert_eq!(response["data"]["exitCode"], 0);
}

#[tokio::test]
async fn responses_are_decodable_with_the_shipped_client_helper() {
    let mut harness = Harness::start(MockScript::text("hi")).await;
    harness.send(json!({"id": "9", "type": "get_state"})).await;
    let line = harness.next_line().await.to_string();
    match decode_line(&line).expect("decodes") {
        Incoming::Response(Response {
            id,
            command,
            success,
            data,
            ..
        }) => {
            assert_eq!(id.as_deref(), Some("9"));
            assert_eq!(command, "get_state");
            assert!(success);
            assert_eq!(data.unwrap()["model"]["provider"], "mock");
        }
        other => panic!("expected a response, got {other:?}"),
    }
}

#[tokio::test]
async fn a_stored_worktree_that_is_gone_is_announced_to_the_client_of_a_deferred_session() {
    let directory = tempfile::tempdir().expect("temp dir");
    let root = directory.path().canonicalize().unwrap();
    let provider = MockProvider::start(&root, MockScript::text("hi"))
        .await
        .expect("mock provider starts");
    // A session stored while it worked in a worktree that is gone since.
    let gone = root.join("gone-worktree");
    let mut manager = super_coding::SessionManager::create(&root, Some(root.join("sessions")))
        .expect("a stored session");
    manager
        .append_message(super_agent::AgentMessage::user("hi"))
        .unwrap();
    let entered = super_coding::EnteredWorktree {
        worktree: super_coding::worktree::Worktree {
            path: gone.clone(),
            branch: "worktree-gone".into(),
            base: "0000000".into(),
            project: root.clone(),
        },
        created: true,
        original: root.clone(),
        entered_at: 0,
    };
    manager
        .append_custom("session_worktree", Some(json!({"worktree": entered})))
        .unwrap();
    let file = manager.session_file().unwrap().to_path_buf();
    drop(manager);

    let session: Arc<Session> = Session::create(SessionOptions {
        cwd: root.clone(),
        model: Some("mock/mock-1".into()),
        models_file: Some(provider.catalog_path()),
        no_context_files: true,
        session: super_sdk::SessionSource::Open(file),
        defer_stored_work: true,
        ..Default::default()
    })
    .await
    .expect("session builds");
    let (client_write, server_read) = tokio::io::duplex(64 * 1024);
    let (server_write, client_read) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(async move {
        let _ = super_sdk::rpc::serve_streams(session, server_read, server_write).await;
    });
    let mut harness = Harness {
        _provider: provider,
        _directory: directory,
        input: client_write,
        output: BufReader::new(client_read),
    };
    harness.send(json!({"id": "1", "type": "ping"})).await;
    let seen = harness.read_until(|line| line["type"] == "response").await;
    let moved = seen
        .iter()
        .find(|line| line["type"] == "worktree_changed")
        .unwrap_or_else(|| panic!("no worktree_changed in {seen:?}"));
    assert_eq!(moved["missing"], json!(gone.display().to_string()));
    assert_eq!(moved["worktree"], Value::Null);
    assert_eq!(moved["folder"], json!(root.display().to_string()));
}
