//! EnterWorktree and ExitWorktree: a session moves into a git worktree, its
//! Bash, file tools and prompt work there, and it comes back keeping or
//! removing the worktree.

use crate::agent_tools_tests::{core_tools, lanes, last_tool_result, texts};
use crate::background_tests::{model, text, tool_call};
use crate::session::manager::SessionManager;
use crate::session_runner::AgentSession;
use crate::settings::{Settings, WorktreeBaseRef};
use crate::tasks::{TaskKind, TaskSpec};
use crate::tools::worktree::{EnterWorktreeTool, ExitWorktreeTool};
use crate::worktree::tests::{branches, init_repository, run, with_remote};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use super_agent::{AgentMessage, AgentTool, StreamFn, ToolResult};
use super_ai::{Registry, ThinkingLevel};
use tokio_util::sync::CancellationToken;

struct Repository {
    root: PathBuf,
    _directory: tempfile::TempDir,
}

/// A git repository with one commit; `remote` gives it an `origin` whose
/// `main` lacks the repository's last commit (`local.txt`).
fn repository(remote: bool) -> Repository {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("project");
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    init_repository(&root);
    if remote {
        with_remote(&root);
    }
    Repository {
        root,
        _directory: directory,
    }
}

fn settings(base_ref: WorktreeBaseRef) -> Settings {
    let mut settings = Settings {
        retry: crate::settings::RetrySettings {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    settings.worktree.base_ref = base_ref;
    settings
}

fn prompt_in(folder: &Path) -> String {
    format!(
        "main prompt\n\nCurrent working directory: {}",
        folder.display()
    )
}

fn session_in(root: &Path, settings: Settings, stream: Option<StreamFn>) -> Arc<AgentSession> {
    let session = AgentSession::new(
        SessionManager::in_memory(root),
        core_tools(root),
        Registry::from_builtin(),
        settings,
        prompt_in(root),
        model(),
        ThinkingLevel::Off,
        None,
        Arc::new(|_| {}),
    );
    session.set_stream_fn(stream);
    session
}

async fn call(tool: &dyn AgentTool, args: Value) -> Result<ToolResult, String> {
    tool.execute(
        "call",
        tool.prepare_arguments(args),
        CancellationToken::new(),
        None,
    )
    .await
    .map_err(|error| format!("{error:#}"))
}

async fn enter(session: &Arc<AgentSession>, args: Value) -> Result<ToolResult, String> {
    call(&EnterWorktreeTool::new(Arc::downgrade(session)), args).await
}

async fn exit(session: &Arc<AgentSession>, args: Value) -> Result<ToolResult, String> {
    call(&ExitWorktreeTool::new(Arc::downgrade(session)), args).await
}

fn result_text(result: &ToolResult) -> String {
    result.output_text()
}

#[tokio::test]
async fn a_new_worktree_moves_bash_the_file_tools_and_the_prompt_into_it() {
    let repository = repository(true);
    let root = &repository.root;
    let (stream, seen) = lanes(vec![(
        "go",
        vec![
            Some(tool_call("c1", "EnterWorktree", json!({"name": "feature"}))),
            Some(tool_call("c2", "Bash", json!({"command": "pwd -P; ls"}))),
            Some(tool_call("c3", "Read", json!({"file_path": "README"}))),
            Some(text("done")),
        ],
    )]);
    let session = session_in(root, settings(WorktreeBaseRef::Fresh), Some(stream));
    session.prompt(vec![AgentMessage::user("go")]).await;

    let worktree = root.join(".super/worktrees/feature");
    let requests = seen.of("go");
    assert_eq!(requests.len(), 4);
    let system = |index: usize| {
        requests[index]
            .context
            .system_prompt
            .clone()
            .unwrap_or_default()
    };
    assert!(system(0).ends_with(&format!("Current working directory: {}", root.display())));
    let entered = texts(&last_tool_result(&requests[1].context)).join("\n");
    assert_eq!(
        entered,
        format!(
            "The session works in the worktree {} on the branch worktree-feature now. The branch starts from origin/main.",
            worktree.display()
        )
    );
    // From the next request on, the prompt names the worktree.
    assert!(
        system(1).ends_with(&format!(
            "Current working directory: {}",
            worktree.display()
        )),
        "{}",
        system(1)
    );
    // Bash runs there, on the remote's default branch: the local commit is
    // not in it.
    let listing = texts(&last_tool_result(&requests[2].context)).join("\n");
    assert!(
        listing.starts_with(&worktree.display().to_string()),
        "{listing}"
    );
    assert!(listing.contains("README"), "{listing}");
    assert!(!listing.contains("local.txt"), "{listing}");
    // The file tools name the worktree as the folder a relative path is in.
    let read = texts(&last_tool_result(&requests[3].context)).join("\n");
    assert!(
        read.contains(&format!("{}/README", worktree.display())),
        "{read}"
    );
    assert!(branches(root).contains("worktree-feature"));
    assert_eq!(session.working_folder(), worktree);
    let state = session.worktree().unwrap();
    assert!(state.created);
    assert_eq!(state.original, *root);
    assert_eq!(
        state.worktree.base,
        run(root, &["rev-parse", "origin/main"])
    );
}

#[tokio::test]
async fn a_new_worktree_starts_from_head_when_the_setting_says_so() {
    let repository = repository(true);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);
    let entered = enter(&session, json!({"name": "local"})).await.unwrap();
    assert!(result_text(&entered).ends_with("The branch starts from HEAD."));
    let worktree = root.join(".super/worktrees/local");
    assert!(worktree.join("local.txt").exists());
    assert_eq!(
        session.worktree().unwrap().worktree.base,
        run(root, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        entered.details["worktree"]["worktree"]["branch"],
        "worktree-local"
    );
    assert_eq!(entered.details["start"], Value::Null);
}

/// A session that works in a linked worktree of the user's makes its
/// worktree in the main working tree's folder of worktrees, as an agent's
/// worktree is, not inside the linked one, starting from the linked
/// worktree's `HEAD`.
#[tokio::test]
async fn a_worktree_made_from_a_linked_worktree_goes_to_the_main_tree() {
    let repository = repository(false);
    let root = &repository.root;
    let linked = root.parent().unwrap().join("linked");
    run(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "user-branch",
            &linked.display().to_string(),
        ],
    );
    let linked = linked.canonicalize().unwrap();
    std::fs::write(linked.join("linked.txt"), "on the user's branch\n").unwrap();
    run(&linked, &["add", "linked.txt"]);
    run(&linked, &["commit", "--quiet", "-m", "linked"]);
    let session = session_in(&linked, settings(WorktreeBaseRef::Head), None);
    let entered = enter(&session, json!({"name": "mine"})).await.unwrap();
    assert!(result_text(&entered).ends_with("The branch starts from HEAD."));
    let made = &session.worktree().unwrap().worktree;
    assert_eq!(made.path, root.join(".super/worktrees/mine"));
    assert!(!linked.join(".super/worktrees/mine").exists());
    assert!(made.path.join("linked.txt").exists());
    assert_eq!(made.base, run(&linked, &["rev-parse", "HEAD"]));
    // Leaving it takes the session back to the linked worktree.
    exit(&session, json!({"action": "remove"})).await.unwrap();
    assert_eq!(session.working_folder(), linked);
    assert!(!made.path.exists());
}

/// A linked worktree of a bare repository has no main working tree to make
/// a worktree in: the worktree goes into the linked worktree's own folder
/// of worktrees, for the session and for an isolated agent.
#[tokio::test]
async fn a_worktree_made_from_a_linked_worktree_of_a_bare_repository_goes_there() {
    let repository = repository(false);
    let root = &repository.root;
    let bare = root.parent().unwrap().join("repo.git");
    run(
        root.parent().unwrap(),
        &[
            "clone",
            "--quiet",
            "--bare",
            &root.display().to_string(),
            &bare.display().to_string(),
        ],
    );
    let linked = root.parent().unwrap().join("wt-main");
    run(
        &bare,
        &[
            "worktree",
            "add",
            "--quiet",
            &linked.display().to_string(),
            "main",
        ],
    );
    let linked = linked.canonicalize().unwrap();
    assert_eq!(
        crate::worktree::main_tree(&linked).unwrap(),
        crate::worktree::top(&linked).unwrap()
    );
    let session = session_in(&linked, settings(WorktreeBaseRef::Head), None);
    enter(&session, json!({"name": "lb"})).await.unwrap();
    let made = &session.worktree().unwrap().worktree;
    assert_eq!(made.path, linked.join(".super/worktrees/lb"));
    assert!(made.path.is_dir());
    exit(&session, json!({"action": "remove"})).await.unwrap();
    assert_eq!(session.working_folder(), linked);
}

#[tokio::test]
async fn a_worktree_without_a_name_gets_one_and_fresh_falls_back_to_head_without_a_remote() {
    let repository = repository(false);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Fresh), None);
    let entered = enter(&session, json!({"name": null})).await.unwrap();
    let state = session.worktree().unwrap();
    let name = state
        .worktree
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert_eq!(name.len(), 8, "{name}");
    assert!(name.chars().all(|c| c.is_ascii_alphanumeric()), "{name}");
    assert_eq!(
        state.worktree.path,
        root.join(".super/worktrees").join(&name)
    );
    assert_eq!(state.worktree.branch, format!("worktree-{name}"));
    assert!(result_text(&entered).ends_with("The branch starts from HEAD."));
    // The project's own status does not list the worktrees.
    assert_eq!(run(root, &["status", "--porcelain"]), "");
}

/// A name with `/` makes one folder and one branch, with `+` where the name
/// has `/`, and the session works there.
#[tokio::test]
async fn a_name_with_a_slash_makes_a_folder_and_a_branch_with_a_plus() {
    let repository = repository(false);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);
    let entered = enter(&session, json!({"name": "feature/x"})).await.unwrap();
    let worktree = root.join(".super/worktrees/feature+x");
    assert_eq!(
        result_text(&entered),
        format!(
            "The session works in the worktree {} on the branch worktree-feature+x now. The branch starts from HEAD.",
            worktree.display()
        )
    );
    assert_eq!(session.working_folder(), worktree);
    assert!(worktree.join("README").exists());
    assert!(!root.join(".super/worktrees/feature").exists());
    assert!(branches(root).contains("worktree-feature+x"));
    let state = session.worktree().unwrap();
    assert!(state.created);
    assert_eq!(state.worktree.branch, "worktree-feature+x");
    // It is removed like any other, folder and branch.
    exit(&session, json!({"action": "remove"})).await.unwrap();
    assert!(!worktree.exists());
    assert!(!branches(root).contains("worktree-feature+x"));
    assert_eq!(session.working_folder(), *root);
}

/// A worktree the session entered by its path is not the session's to
/// remove: `remove` is refused and names `keep`, and `keep` takes the
/// session back to the folder it came from.
#[tokio::test]
async fn an_existing_worktree_is_entered_by_its_path_and_only_keep_leaves_it() {
    let repository = repository(false);
    let root = &repository.root;
    let other = root.parent().unwrap().join("other");
    run(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "other-branch",
            &other.display().to_string(),
        ],
    );
    let other = other.canonicalize().unwrap();
    let session = session_in(root, settings(WorktreeBaseRef::Fresh), None);
    // Relative to the session folder.
    let entered = enter(&session, json!({"path": "../other"})).await.unwrap();
    assert_eq!(
        result_text(&entered),
        format!(
            "The session works in the worktree {} on the branch other-branch now.",
            other.display()
        )
    );
    let state = session.worktree().unwrap();
    assert!(!state.created);
    assert_eq!(session.working_folder(), other);

    // The session entered it by its path, so it does not remove it, also not
    // with discard_changes.
    std::fs::write(other.join("work.txt"), "work\n").unwrap();
    for discard in [false, true] {
        let refused = exit(
            &session,
            json!({"action": "remove", "discard_changes": discard}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            refused,
            format!(
                "The session entered the worktree {} by its path, so ExitWorktree does not remove it. Use action keep to go back to {}; git worktree remove deletes a worktree.",
                other.display(),
                root.display()
            )
        );
        assert_eq!(session.working_folder(), other);
        assert!(session.worktree().is_some());
    }

    // keep is the way back, and the worktree stays as it is.
    let kept = exit(&session, json!({"action": "keep"})).await.unwrap();
    assert!(!kept.is_error);
    assert_eq!(
        result_text(&kept),
        format!(
            "The session works in {} again. The worktree {} stays as it is.",
            root.display(),
            other.display()
        )
    );
    assert_eq!(kept.details["action"], "keep");
    assert_eq!(kept.details["left"], true);
    assert_eq!(kept.details["worktree"]["created"], false);
    assert_eq!(session.worktree(), None);
    assert_eq!(session.working_folder(), *root);
    assert!(other.join("work.txt").exists());
    assert!(branches(root).contains("other-branch"));
    assert!(run(root, &["worktree", "list"]).contains(&other.display().to_string()));

    // Back in its own folder the session can enter it again.
    enter(&session, json!({"path": other})).await.unwrap();
    assert_eq!(session.working_folder(), other);
}

/// The session's tools follow it back from a worktree it entered by its
/// path.
#[tokio::test]
async fn after_keep_bash_and_the_prompt_are_back_in_the_session_folder() {
    let repository = repository(false);
    let root = &repository.root;
    let other = root.parent().unwrap().join("other");
    run(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "other-branch",
            &other.display().to_string(),
        ],
    );
    let other = other.canonicalize().unwrap();
    let (stream, seen) = lanes(vec![(
        "go",
        vec![
            Some(tool_call("c1", "EnterWorktree", json!({"path": other}))),
            Some(tool_call("c2", "Bash", json!({"command": "pwd -P"}))),
            Some(tool_call("c3", "ExitWorktree", json!({"action": "keep"}))),
            Some(tool_call("c4", "Bash", json!({"command": "pwd -P"}))),
            Some(text("done")),
        ],
    )]);
    let session = session_in(root, settings(WorktreeBaseRef::Head), Some(stream));
    session.prompt(vec![AgentMessage::user("go")]).await;
    let requests = seen.of("go");
    assert_eq!(requests.len(), 5);
    let result = |index: usize| texts(&last_tool_result(&requests[index].context)).join("\n");
    let system = |index: usize| {
        requests[index]
            .context
            .system_prompt
            .clone()
            .unwrap_or_default()
    };
    assert_eq!(result(2), other.display().to_string());
    assert!(system(2).ends_with(&format!("Current working directory: {}", other.display())));
    assert_eq!(result(4), root.display().to_string());
    assert!(system(4).ends_with(&format!("Current working directory: {}", root.display())));
    assert_eq!(session.working_folder(), *root);
}

/// While the session is in a worktree, `path` switches it into another
/// worktree under `.super/worktrees/` of the same repository. The earlier
/// one stays on disk, untouched, and only the new one is the session's
/// worktree from then on: `keep` goes back to the folder the session
/// started in, and `remove` is refused, since the session entered it by its
/// path.
#[tokio::test]
async fn in_a_worktree_path_switches_into_another_one_and_the_earlier_one_stays() {
    let repository = repository(false);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);
    let first = root.join(".super/worktrees/first");
    let second = root.join(".super/worktrees/second");

    enter(&session, json!({"name": "second"})).await.unwrap();
    exit(&session, json!({"action": "keep"})).await.unwrap();
    enter(&session, json!({"name": "first"})).await.unwrap();
    std::fs::write(first.join("work.txt"), "work\n").unwrap();

    // Relative to the worktree the session is in.
    let switched = enter(&session, json!({"path": "../second"})).await.unwrap();
    assert_eq!(
        result_text(&switched),
        format!(
            "The session works in the worktree {} on the branch worktree-second now. The worktree {} stays as it is.",
            second.display(),
            first.display()
        )
    );
    assert_eq!(session.working_folder(), second);
    let state = session.worktree().unwrap();
    assert_eq!(state.worktree.path, second);
    assert_eq!(state.worktree.branch, "worktree-second");
    assert!(!state.created, "entered by its path");
    assert_eq!(state.original, *root, "the folder the session started in");
    assert_eq!(switched.details["worktree"]["created"], false);
    assert_eq!(
        switched.details["worktree"]["original"],
        json!(root.display().to_string())
    );
    // The earlier worktree is as it was, with its branch and its file.
    assert!(first.join("work.txt").exists());
    assert!(branches(root).contains("worktree-first"));
    assert_eq!(
        run(&first, &["status", "--porcelain"]),
        "?? work.txt",
        "untouched"
    );

    // And back again, by an absolute path.
    enter(&session, json!({"path": first})).await.unwrap();
    assert_eq!(session.working_folder(), first);
    let state = session.worktree().unwrap();
    assert!(
        !state.created,
        "the session made it, but it came back by its path"
    );
    assert_eq!(state.original, *root);

    // Only the worktree the session is in now is its worktree. The session
    // made it and came back to it by its path, and the refusal says no more
    // than that: remove is refused for it, and keep takes the session to
    // where it started.
    let refused = exit(
        &session,
        json!({"action": "remove", "discard_changes": true}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        refused,
        format!(
            "The session entered the worktree {} by its path, so ExitWorktree does not remove it. Use action keep to go back to {}; git worktree remove deletes a worktree.",
            first.display(),
            root.display()
        )
    );
    assert!(session.worktree().is_some());
    assert!(first.exists());
    let kept = exit(&session, json!({"action": "keep"})).await.unwrap();
    assert_eq!(
        result_text(&kept),
        format!(
            "The session works in {} again. The worktree {} stays as it is.",
            root.display(),
            first.display()
        )
    );
    assert_eq!(session.working_folder(), *root);
    assert!(first.join("work.txt").exists());
    assert!(second.join("README").exists());
}

/// From a worktree the session switches only into a worktree under
/// `.super/worktrees/` of the same repository.
#[tokio::test]
async fn in_a_worktree_path_refuses_what_is_not_under_the_folder_of_worktrees() {
    let repository = repository(false);
    let root = &repository.root;
    // A worktree of the user's beside the project, and a second repository
    // with a worktree in its own folder of worktrees.
    let beside = root.parent().unwrap().join("beside");
    run(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "beside-branch",
            &beside.display().to_string(),
        ],
    );
    let beside = beside.canonicalize().unwrap();
    let foreign = root.parent().unwrap().join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    let foreign = foreign.canonicalize().unwrap();
    init_repository(&foreign);
    let foreign_worktree = crate::worktree::create(&foreign, "theirs", None)
        .unwrap()
        .path;

    let session = session_in(root, settings(WorktreeBaseRef::Head), None);
    enter(&session, json!({"name": "other"})).await.unwrap();
    exit(&session, json!({"action": "keep"})).await.unwrap();
    enter(&session, json!({"name": "mine"})).await.unwrap();
    let mine = root.join(".super/worktrees/mine");
    std::fs::create_dir(root.join(".super/worktrees/plain")).unwrap();

    let refusal = |target: &Path| {
        format!(
            "{} is not a worktree under .super/worktrees/ of the repository that the session's worktree {} belongs to. From a worktree the session can only switch into such a worktree; ExitWorktree with action keep takes it back to {} first.",
            target.display(),
            mine.display(),
            root.display()
        )
    };
    for target in [
        // A worktree of the same repository that is somewhere else.
        beside.clone(),
        // The project's own working tree.
        root.clone(),
        // A folder under the folder of worktrees that is no worktree.
        root.join(".super/worktrees/plain"),
        // A worktree under the folder of worktrees of another repository.
        foreign_worktree.clone(),
    ] {
        let refused = enter(&session, json!({"path": target})).await.unwrap_err();
        assert_eq!(refused, refusal(&target));
        assert_eq!(session.working_folder(), mine);
    }
    let itself = enter(&session, json!({"path": "."})).await.unwrap_err();
    assert_eq!(
        itself,
        format!(
            "{} is the worktree this session works in already.",
            mine.display()
        )
    );
    let missing = enter(&session, json!({"path": "../nowhere"}))
        .await
        .unwrap_err();
    assert!(
        missing.ends_with(
            "does not exist; give the folder of a worktree that git worktree list shows."
        ),
        "{missing}"
    );
    let both = enter(&session, json!({"name": "a", "path": "../other"}))
        .await
        .unwrap_err();
    assert!(both.starts_with("Give name or path, not both"), "{both}");
    assert_eq!(session.worktree().unwrap().worktree.path, mine);
    assert!(session.worktree().unwrap().created);

    // From a worktree the session entered by its path, outside the folder
    // of worktrees, it switches into one under it as well.
    exit(&session, json!({"action": "keep"})).await.unwrap();
    enter(&session, json!({"path": beside})).await.unwrap();
    enter(&session, json!({"path": mine})).await.unwrap();
    assert_eq!(session.working_folder(), mine);
    assert_eq!(session.worktree().unwrap().original, *root);
}

/// The switch moves Bash and the prompt like the first entry does.
#[tokio::test]
async fn after_a_switch_bash_and_the_prompt_work_in_the_new_worktree() {
    let repository = repository(false);
    let root = &repository.root;
    let first = root.join(".super/worktrees/first");
    let second = crate::worktree::create(root, "second", None).unwrap().path;
    let (stream, seen) = lanes(vec![(
        "go",
        vec![
            Some(tool_call("c1", "EnterWorktree", json!({"name": "first"}))),
            Some(tool_call(
                "c2",
                "EnterWorktree",
                json!({"path": "../second"}),
            )),
            Some(tool_call("c3", "Bash", json!({"command": "pwd -P"}))),
            Some(text("done")),
        ],
    )]);
    let session = session_in(root, settings(WorktreeBaseRef::Head), Some(stream));
    session.prompt(vec![AgentMessage::user("go")]).await;
    let requests = seen.of("go");
    assert_eq!(requests.len(), 4);
    let system = |index: usize| {
        requests[index]
            .context
            .system_prompt
            .clone()
            .unwrap_or_default()
    };
    assert!(system(1).ends_with(&format!("Current working directory: {}", first.display())));
    assert!(system(2).ends_with(&format!("Current working directory: {}", second.display())));
    assert_eq!(
        texts(&last_tool_result(&requests[3].context)),
        [second.display().to_string()]
    );
    assert!(first.exists());
}

/// A folder that is no repository itself and holds the repositories `a` and
/// `b`, each with one commit, and beside it a repository `outside`.
struct Workspace {
    folder: PathBuf,
    outside: PathBuf,
    _directory: tempfile::TempDir,
}

fn workspace() -> Workspace {
    let directory = tempfile::tempdir().unwrap();
    let make = |path: PathBuf| {
        std::fs::create_dir_all(&path).unwrap();
        path.canonicalize().unwrap()
    };
    let folder = make(directory.path().join("workspace"));
    for name in ["a", "b"] {
        init_repository(&make(folder.join(name)));
    }
    let outside = make(directory.path().join("outside"));
    init_repository(&outside);
    Workspace {
        folder,
        outside,
        _directory: directory,
    }
}

/// A session started in a folder that only holds repositories enters a
/// worktree of one of them by its path, wherever that worktree lies, and
/// `keep` takes it back to the folder it started in.
#[tokio::test]
async fn from_a_folder_of_repositories_path_enters_a_worktree_of_one_of_them() {
    let workspace = workspace();
    let folder = &workspace.folder;
    let a = folder.join("a");
    let inside = crate::worktree::create(&a, "feature", None).unwrap().path;
    // A worktree of `a` that lies outside the session's folder.
    let away = workspace.outside.parent().unwrap().join("a-away");
    run(
        &a,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "away-branch",
            &away.display().to_string(),
        ],
    );
    let away = away.canonicalize().unwrap();
    let session = session_in(folder, settings(WorktreeBaseRef::Fresh), None);

    // Relative to the session's folder.
    let entered = enter(&session, json!({"path": "a/.super/worktrees/feature"}))
        .await
        .unwrap();
    assert_eq!(
        result_text(&entered),
        format!(
            "The session works in the worktree {} on the branch worktree-feature now.",
            inside.display()
        )
    );
    let state = session.worktree().unwrap();
    assert!(!state.created);
    assert_eq!(state.original, *folder);
    assert_eq!(state.worktree.path, inside);
    assert_eq!(state.worktree.project, a, "its own repository's commands");
    assert_eq!(session.working_folder(), inside);
    let kept = exit(&session, json!({"action": "keep"})).await.unwrap();
    assert_eq!(
        result_text(&kept),
        format!(
            "The session works in {} again. The worktree {} stays as it is.",
            folder.display(),
            inside.display()
        )
    );
    assert_eq!(session.working_folder(), *folder);

    // The repository is nested in the folder; its worktree need not be.
    enter(&session, json!({"path": away})).await.unwrap();
    assert_eq!(session.working_folder(), away);
    assert_eq!(session.worktree().unwrap().worktree.branch, "away-branch");
    // From there the session switches into a worktree under the folder of
    // worktrees of that same repository, and goes back to where it started.
    enter(&session, json!({"path": inside})).await.unwrap();
    assert_eq!(session.working_folder(), inside);
    exit(&session, json!({"action": "keep"})).await.unwrap();
    assert_eq!(session.working_folder(), *folder);

    // A nested repository's main working tree is in its list as well.
    enter(&session, json!({"path": "b"})).await.unwrap();
    assert_eq!(session.working_folder(), folder.join("b"));
    assert_eq!(session.worktree().unwrap().worktree.branch, "main");
    exit(&session, json!({"action": "keep"})).await.unwrap();
}

/// A path that neither the session's repository nor a repository nested in
/// the session's folder lists is rejected.
#[tokio::test]
async fn path_rejects_what_no_repository_of_the_session_folder_lists() {
    let workspace = workspace();
    let folder = &workspace.folder;
    let foreign = crate::worktree::create(&workspace.outside, "theirs", None)
        .unwrap()
        .path;
    std::fs::create_dir(folder.join("a/src")).unwrap();
    std::fs::create_dir(folder.join("plain")).unwrap();
    let session = session_in(folder, settings(WorktreeBaseRef::Fresh), None);
    for target in [
        // A worktree of a repository that is not inside the folder, and that
        // repository itself.
        foreign.clone(),
        workspace.outside.clone(),
        // A folder inside a nested repository that is no working tree.
        folder.join("a/src"),
        // A folder in no repository, and the session's folder itself.
        folder.join("plain"),
        folder.clone(),
    ] {
        let refused = enter(&session, json!({"path": target})).await.unwrap_err();
        assert_eq!(
            refused,
            format!(
                "{} is not a worktree of a repository inside {}; git worktree list shows a repository's worktrees.",
                target.display(),
                folder.display()
            )
        );
        assert_eq!(session.worktree(), None);
    }
    // Nothing is made there: the folder is no repository.
    let refused = enter(&session, json!({"name": "new"})).await.unwrap_err();
    assert_eq!(
        refused,
        format!(
            "Could not make the worktree: {} is not in a git repository.",
            folder.display()
        )
    );
}

/// A session in a repository enters a worktree of its own repository as
/// before, and one of a repository nested inside its folder; a repository
/// beside its folder stays out.
#[tokio::test]
async fn from_a_repository_path_enters_a_worktree_of_a_repository_nested_in_it() {
    let repository = repository(false);
    let root = &repository.root;
    let nested = root.join("vendor/lib");
    std::fs::create_dir_all(&nested).unwrap();
    init_repository(&nested);
    let theirs = crate::worktree::create(&nested, "fix", None).unwrap().path;
    let beside = root.parent().unwrap().join("beside");
    std::fs::create_dir(&beside).unwrap();
    let beside = beside.canonicalize().unwrap();
    init_repository(&beside);
    let foreign = crate::worktree::create(&beside, "theirs", None)
        .unwrap()
        .path;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);

    let refused = enter(&session, json!({"path": foreign})).await.unwrap_err();
    assert_eq!(
        refused,
        format!(
            "{} is not a worktree of the repository at {root} or of a repository inside {root}; git worktree list shows a repository's worktrees.",
            foreign.display(),
            root = root.display()
        )
    );

    enter(&session, json!({"path": "vendor/lib/.super/worktrees/fix"}))
        .await
        .unwrap();
    let state = session.worktree().unwrap();
    assert_eq!(state.worktree.path, theirs);
    assert_eq!(state.worktree.branch, "worktree-fix");
    assert_eq!(state.worktree.project, nested);
    assert_eq!(state.original, *root);
    // In a worktree, the same repository is the nested one: a worktree of
    // the session's own repository is not under its folder of worktrees.
    let mine = crate::worktree::create(root, "mine", None).unwrap().path;
    let refused = enter(&session, json!({"path": mine})).await.unwrap_err();
    assert!(
        refused.contains("is not a worktree under .super/worktrees/ of the repository"),
        "{refused}"
    );
    exit(&session, json!({"action": "keep"})).await.unwrap();
    assert_eq!(session.working_folder(), *root);
    // Back in its folder, its own repository's worktree is entered as ever.
    enter(&session, json!({"path": mine})).await.unwrap();
    assert_eq!(session.worktree().unwrap().worktree.project, *root);
}

#[tokio::test]
async fn exit_keeps_or_removes_the_worktree_and_the_session_goes_back() {
    let repository = repository(false);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);

    enter(&session, json!({"name": "kept"})).await.unwrap();
    std::fs::write(root.join(".super/worktrees/kept/work.txt"), "work\n").unwrap();
    let kept = exit(&session, json!({"action": "keep"})).await.unwrap();
    let path = root.join(".super/worktrees/kept");
    assert_eq!(
        result_text(&kept),
        format!(
            "The session works in {} again. The worktree {} and its branch worktree-kept are kept.",
            root.display(),
            path.display()
        )
    );
    assert!(path.join("work.txt").exists());
    assert!(branches(root).contains("worktree-kept"));
    assert_eq!(session.worktree(), None);
    assert_eq!(session.working_folder(), *root);

    enter(&session, json!({"name": "gone"})).await.unwrap();
    let removed = exit(&session, json!({"action": "remove"})).await.unwrap();
    let path = root.join(".super/worktrees/gone");
    assert_eq!(
        result_text(&removed),
        format!(
            "The worktree {} and its branch worktree-gone are removed. The session works in {} again.",
            path.display(),
            root.display()
        )
    );
    assert!(!path.exists());
    assert!(!branches(root).contains("worktree-gone"));
    assert_eq!(session.working_folder(), *root);
    assert_eq!(removed.details["removed"], true);
    assert!(removed.details.get("branchKept").is_none());
}

/// git does not delete a branch that another working tree has checked out.
/// The worktree is removed all the same, the branch stays, the result says
/// so, and the session is back in its own folder, not bound to a folder
/// that is gone.
#[tokio::test]
async fn remove_keeps_a_branch_git_refuses_to_delete_and_the_session_goes_back() {
    let repository = repository(false);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);
    enter(&session, json!({"name": "held"})).await.unwrap();
    let path = root.join(".super/worktrees/held");
    // The worktree moves off its branch, and the project checks it out.
    run(&path, &["checkout", "--quiet", "--detach"]);
    run(root, &["checkout", "--quiet", "worktree-held"]);

    let removed = exit(&session, json!({"action": "remove"})).await.unwrap();
    assert!(!removed.is_error);
    let said = result_text(&removed);
    assert!(
        said.starts_with(&format!(
            "The worktree {} is removed. Its branch worktree-held is kept, because git did not delete it: git branch failed",
            path.display()
        )),
        "{said}"
    );
    assert!(
        said.ends_with(&format!(" The session works in {} again.", root.display())),
        "{said}"
    );
    assert_eq!(removed.details["action"], "remove");
    assert_eq!(removed.details["left"], true);
    assert_eq!(removed.details["removed"], true);
    assert_eq!(removed.details["branchKept"], true);
    assert!(!path.exists());
    assert!(branches(root).contains("worktree-held"));
    assert_eq!(session.worktree(), None);
    assert_eq!(session.working_folder(), *root);
    // The session can enter a worktree again.
    run(root, &["checkout", "--quiet", "main"]);
    enter(&session, json!({"name": "next"})).await.unwrap();
    assert_eq!(session.working_folder(), root.join(".super/worktrees/next"));
}

#[tokio::test]
async fn remove_is_refused_for_changes_and_running_work_unless_changes_are_discarded() {
    let repository = repository(false);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);
    // A task that runs from before the session entered is not in it.
    let earlier = session
        .background_tasks()
        .register(TaskSpec::new(TaskKind::Shell, "earlier"))
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    enter(&session, json!({"name": "busy"})).await.unwrap();
    let path = root.join(".super/worktrees/busy");

    std::fs::write(path.join("new.txt"), "new\n").unwrap();
    std::fs::write(path.join("README"), "changed\n").unwrap();
    let refused = exit(&session, json!({"action": "remove"}))
        .await
        .unwrap_err();
    assert_eq!(
        refused,
        format!(
            "The worktree {} has 2 uncommitted files; set discard_changes to remove it with them, or keep the worktree.",
            path.display()
        )
    );
    run(&path, &["add", "-A"]);
    run(&path, &["commit", "--quiet", "-m", "work"]);
    let refused = exit(&session, json!({"action": "remove"}))
        .await
        .unwrap_err();
    assert!(
        refused.ends_with(
            "has 1 commit after the one it started from; set discard_changes to remove it with them, or keep the worktree."
        ),
        "{refused}"
    );
    assert!(path.exists());
    assert!(session.worktree().is_some());

    // Work started in the worktree that still runs: refused even with
    // discard_changes.
    let running = session
        .background_tasks()
        .register(TaskSpec::new(TaskKind::Shell, "npm run dev"))
        .unwrap();
    let refused = exit(
        &session,
        json!({"action": "remove", "discard_changes": "true"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        refused,
        format!(
            "Background work still runs in the worktree {}: {}. Stop it with TaskStop first, or keep the worktree.",
            path.display(),
            running.id()
        )
    );
    session.stop_task(running.id()).unwrap();

    let removed = exit(
        &session,
        json!({"action": "remove", "discard_changes": true}),
    )
    .await
    .unwrap();
    assert!(!removed.is_error);
    assert!(!path.exists());
    assert!(!branches(root).contains("worktree-busy"));
    assert_eq!(session.working_folder(), *root);
    assert!(!earlier.is_stopped());
}

#[tokio::test]
async fn enter_and_exit_refuse_what_does_not_fit() {
    let repository = repository(false);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);

    let nothing = exit(&session, json!({"action": "keep"})).await.unwrap();
    assert_eq!(
        result_text(&nothing),
        "This session works in no worktree that EnterWorktree made, so ExitWorktree did nothing."
    );
    let both = enter(&session, json!({"name": "a", "path": "/tmp"}))
        .await
        .unwrap_err();
    assert_eq!(
        both,
        "Give name or path, not both: name makes a new worktree, path enters one that exists."
    );
    let missing = enter(&session, json!({"path": "nowhere"}))
        .await
        .unwrap_err();
    assert_eq!(
        missing,
        format!(
            "{}/nowhere does not exist; give the folder of a worktree that git worktree list shows.",
            root.display()
        )
    );
    let itself = enter(&session, json!({"path": root})).await.unwrap_err();
    assert_eq!(
        itself,
        format!(
            "{} is the working tree this session works in already.",
            root.display()
        )
    );
    std::fs::create_dir(root.join("plain")).unwrap();
    let plain = enter(&session, json!({"path": "plain"})).await.unwrap_err();
    assert_eq!(
        plain,
        format!(
            "{root}/plain is not a worktree of the repository at {root} or of a repository inside {root}; git worktree list shows a repository's worktrees.",
            root = root.display()
        )
    );
    let bad_name = enter(&session, json!({"name": "../up"})).await.unwrap_err();
    assert!(
        bad_name.starts_with("Could not make the worktree: '../up' cannot name a worktree"),
        "{bad_name}"
    );
    assert_eq!(session.worktree(), None);
    assert!(!root.join(".super/worktrees").exists());

    // In a worktree no new one is made, with a name or without.
    enter(&session, json!({"name": "first"})).await.unwrap();
    for args in [json!({"name": "second"}), json!({})] {
        let again = enter(&session, args).await.unwrap_err();
        assert_eq!(
            again,
            format!(
                "This session works in the worktree {} already; leave it with ExitWorktree before you make a new one, or give path to switch into a worktree under .super/worktrees/ of the same repository.",
                root.join(".super/worktrees/first").display()
            )
        );
    }
    assert!(!root.join(".super/worktrees/second").exists());
    assert_eq!(
        session.working_folder(),
        root.join(".super/worktrees/first")
    );
    let unknown = exit(&session, json!({"action": "drop"})).await.unwrap_err();
    assert_eq!(unknown, "action must be keep or remove.");

    // Outside a repository nothing can be made.
    let plain = tempfile::tempdir().unwrap();
    let folder = plain.path().canonicalize().unwrap();
    let outside = session_in(&folder, settings(WorktreeBaseRef::Fresh), None);
    let refused = enter(&outside, json!({})).await.unwrap_err();
    assert_eq!(
        refused,
        format!(
            "Could not make the worktree: {} is not in a git repository.",
            folder.display()
        )
    );
}

#[tokio::test]
async fn a_new_conversation_starts_in_the_session_folder_and_keeps_the_worktree() {
    let repository = repository(false);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);
    enter(&session, json!({"name": "left"})).await.unwrap();
    session.replace_manager(SessionManager::in_memory(root));
    assert_eq!(session.worktree(), None);
    assert_eq!(session.working_folder(), *root);
    assert!(root.join(".super/worktrees/left").exists());
}

#[tokio::test]
async fn the_worktree_tools_are_offered_to_the_main_session_in_the_advanced_mode_only() {
    let repository = repository(false);
    let root = &repository.root;
    let session = session_in(root, settings(WorktreeBaseRef::Head), None);
    let names = session.available_tool_names();
    for name in ["ScheduleWakeup", "EnterWorktree", "ExitWorktree"] {
        assert!(names.iter().any(|known| known == name), "{names:?}");
    }
    let mut basic = session.settings();
    basic.mode = crate::settings::Mode::Basic;
    session.update_settings(basic);
    let names = session.available_tool_names();
    for name in ["ScheduleWakeup", "EnterWorktree", "ExitWorktree"] {
        assert!(!names.iter().any(|known| known == name), "{names:?}");
    }
    // The schemas are the interface's.
    let enter = EnterWorktreeTool::new(Arc::downgrade(&session));
    assert_eq!(
        enter.parameters(),
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": super_agent::placeholder::tool_parameter("EnterWorktree", "name")},
                "path": {"type": "string", "description": super_agent::placeholder::tool_parameter("EnterWorktree", "path")},
            },
            "additionalProperties": false,
        })
    );
    assert_eq!(
        enter.description(),
        super_agent::placeholder::tool_description("EnterWorktree")
    );
    let exit = ExitWorktreeTool::new(Arc::downgrade(&session));
    assert_eq!(
        exit.parameters(),
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["keep", "remove"], "description": super_agent::placeholder::tool_parameter("ExitWorktree", "action")},
                "discard_changes": {"type": "boolean", "description": super_agent::placeholder::tool_parameter("ExitWorktree", "discard_changes")},
            },
            "required": ["action"],
            "additionalProperties": false,
        })
    );
    assert_eq!(
        exit.description(),
        super_agent::placeholder::tool_description("ExitWorktree")
    );
}
