use super::*;
use crate::background::ShellDirectory;
#[cfg(unix)]
use crate::background::TaskHost;
#[cfg(unix)]
use std::sync::Mutex;

fn tool() -> BashTool {
    BashTool::new(std::env::temp_dir())
}

/// A Bash tool for `directory` in a session whose `cd` carries over.
fn main_session_tool(directory: &Path) -> BashTool {
    let mut tool = BashTool::new(directory.to_path_buf());
    tool.session.shell = Some(Arc::new(ShellDirectory::new()));
    tool
}

async fn run(tool: &BashTool, args: Value) -> anyhow::Result<ToolResult> {
    tool.execute("call_1", args, CancellationToken::new(), None)
        .await
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap()
}

/// The folder the next command of `bash` starts in.
#[cfg(unix)]
async fn pwd(bash: &BashTool) -> String {
    run(bash, json!({"command": "pwd -P"}))
        .await
        .unwrap()
        .output_text()
}

#[test]
fn the_schema_has_exactly_the_reference_parameters_with_placeholders() {
    let schema = tool().parameters();
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], json!(["command"]));
    let properties = schema["properties"].as_object().unwrap();
    let names: Vec<&str> = properties.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "command",
            "timeout",
            "description",
            "run_in_background",
            "dangerouslyDisableSandbox"
        ]
    );
    for (name, property) in properties {
        assert_eq!(
            property["description"],
            placeholder::tool_parameter("Bash", name)
        );
    }
    assert_eq!(properties["timeout"]["type"], "number");
    assert_eq!(tool().description(), placeholder::tool_description("Bash"));
    // The old cwd parameter fails validation.
    assert!(
        crate::validate::validate_arguments(&schema, &json!({"command": "ls", "cwd": "src"}))
            .is_err()
    );
    assert!(
        crate::validate::validate_arguments(
            &schema,
            &json!({"command": "ls", "timeout": 1000, "description": "List", "run_in_background": false, "dangerouslyDisableSandbox": true})
        )
        .is_ok()
    );
}

#[test]
fn each_shell_family_has_its_own_description_placeholder() {
    for (shell, key) in [
        ("pwsh.exe", "Bash.description.pwsh"),
        ("powershell.exe", "Bash.description.powershell"),
        ("cmd.exe", "Bash.description.cmd"),
        ("/bin/zsh", "Bash.description"),
        ("bash", "Bash.description"),
    ] {
        let mut tool = tool();
        tool.shell_path = Some(shell.into());
        assert_eq!(tool.description(), placeholder::prompt_todo(key), "{shell}");
    }
}

#[test]
fn timeouts_are_milliseconds_with_a_default_and_a_most() {
    assert_eq!(time_limit(None, false).unwrap(), 120_000);
    assert_eq!(time_limit(Some(5_000.0), false).unwrap(), 5_000);
    assert_eq!(time_limit(Some(1.5), false).unwrap(), 2);
    assert_eq!(time_limit(Some(600_000.0), false).unwrap(), 600_000);
    assert_eq!(time_limit(Some(10_000_000.0), false).unwrap(), 600_000);
    assert_eq!(time_limit(None, true).unwrap(), 600_000);
    assert_eq!(time_limit(Some(3_600_000.0), true).unwrap(), 3_600_000);
    assert_eq!(time_limit(Some(10_000_000.0), true).unwrap(), 7_200_000);
    for bad in [0.0, -5.0, f64::NAN, f64::INFINITY] {
        assert!(time_limit(Some(bad), false).is_err(), "{bad}");
    }
    let prepared = tool().prepare_arguments(json!({"command": "ls", "timeout": "2500", "run_in_background": "false", "description": null}));
    assert_eq!(
        prepared,
        json!({"command": "ls", "timeout": 2500.0, "run_in_background": false})
    );
}

#[tokio::test]
async fn a_timeout_is_counted_in_milliseconds() {
    // The limit leaves a login shell time to read its profile: on a CI
    // runner with bash completion in /etc/profile.d, 300 ms were too few.
    let start = std::time::Instant::now();
    let error = run(
        &tool(),
        json!({"command": "echo started; sleep 10; echo never", "timeout": 2000}),
    )
    .await
    .unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(10));
    let text = format!("{error:#}");
    // A login shell on Windows may still read its profile after 2 seconds.
    #[cfg(unix)]
    assert!(text.contains("started"), "{text}");
    assert!(text.contains("timed out after 2000 ms"), "{text}");
    assert!(!text.contains("never"), "{text}");
}

#[tokio::test]
async fn captures_stdout_and_stderr_in_the_session_folder() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("marker.txt"), "session directory").unwrap();
    let result = run(
        &BashTool::new(directory.path().to_path_buf()),
        json!({"command": "echo out; echo err 1>&2; cat marker.txt", "description": "Show the marker", "dangerouslyDisableSandbox": true}),
    )
    .await
    .unwrap();
    let text = result.output_text();
    assert!(text.contains("out"));
    assert!(text.contains("err"));
    assert!(text.contains("session directory"));
    assert_eq!(result.details["exitCode"], 0);
}

/// bash reads the files a login shell reads: `/etc/profile`, then the
/// first of `~/.bash_profile`, `~/.bash_login` and `~/.profile`.
#[cfg(unix)]
#[tokio::test]
async fn the_shell_starts_from_the_profile() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut bash = tool();
    bash.shell_path = Some(bash_with_home(directory.path(), &home));
    for (file, name) in [
        (".profile", "profile"),
        (".bash_login", "bash_login"),
        (".bash_profile", "bash_profile"),
    ] {
        std::fs::write(home.join(file), format!("FROM={name}\n")).unwrap();
        let result = run(&bash, json!({"command": "echo \"$FROM\""}))
            .await
            .unwrap();
        assert_eq!(result.output_text(), name);
    }
}

/// A command that signals its own shell, as the usual `die` function does
/// with `kill $$`, ends there with the signal's exit code, in the
/// foreground and in the background, and nothing after the signal runs.
#[cfg(unix)]
#[tokio::test]
async fn a_command_that_signals_its_own_shell_ends_with_it() {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path().canonicalize().unwrap();
    std::fs::write(work.join("keep.txt"), "keep\n").unwrap();
    let host = FakeHost::new(&work);
    let bash = background_tool(&work, &host);
    let result = run(&bash, json!({"command": "echo a; kill -9 $$; echo b"}))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.output_text(), "Exit code 137\na");
    let result = run(
        &bash,
        json!({"command": "die() { echo \"$1\" >&2; kill $$; }; [ -f no-such-config ] || die 'no config'; rm keep.txt; echo removed"}),
    )
    .await
    .unwrap();
    assert_eq!(result.output_text(), "Exit code 143\nno config");
    assert!(work.join("keep.txt").exists());

    run(
        &bash,
        json!({"command": "echo a; kill -9 $$; sleep 1; echo late > late.txt", "run_in_background": true, "description": "die"}),
    )
    .await
    .unwrap();
    let end = host.end_of("b0").await;
    assert_eq!(end.summary, "die (exit code 137)");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!work.join("late.txt").exists(), "the command went on");
    assert_eq!(
        std::fs::read_to_string(work.join("b0.output")).unwrap(),
        "a\n"
    );
}

/// A profile that sends the shell's output elsewhere, or its output and its
/// errors, lets the command run, and the result says that it ran: its
/// output went where the profile sent it.
#[cfg(unix)]
#[tokio::test]
async fn a_profile_that_sends_the_output_elsewhere_still_runs_the_command() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let work = directory.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let mut bash = main_session_tool(&work);
    bash.shell_path = Some(bash_with_home(directory.path(), &home));
    for profile in [
        "echo before; exec >/dev/null\n",
        "echo before; exec >>\"$HOME/profile.log\" 2>&1\n",
    ] {
        std::fs::write(home.join(".bash_profile"), profile).unwrap();
        let _ = std::fs::remove_file(work.join("ran-marker"));
        let result = run(
            &bash,
            json!({"command": "touch ran-marker; echo hi; echo oops >&2"}),
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{profile}: {}", result.output_text());
        assert_eq!(result.output_text(), "(no output)", "{profile}");
        assert!(work.join("ran-marker").exists(), "{profile}");
    }
    // Errors sent elsewhere leave the output.
    std::fs::write(home.join(".bash_profile"), "exec 2>/dev/null\n").unwrap();
    let result = run(&bash, json!({"command": "echo hi; echo oops >&2"}))
        .await
        .unwrap();
    assert_eq!(result.output_text(), "hi\noops");
}

/// A background command whose shell cannot start leaves its output file
/// empty.
#[cfg(unix)]
#[tokio::test]
async fn a_background_command_whose_shell_cannot_start_leaves_an_empty_file() {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path().canonicalize().unwrap();
    let not_a_program = work.join("bash");
    std::fs::write(&not_a_program, "not a program\n").unwrap();
    let host = FakeHost::new(&work);
    let mut bash = background_tool(&work, &host);
    bash.shell_path = Some(not_a_program.display().to_string());
    let error = run(
        &bash,
        json!({"command": "echo bg", "run_in_background": true}),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("Could not start shell"),
        "{error:#}"
    );
    assert_eq!(std::fs::read(work.join("b0.output")).unwrap(), b"");
}

#[cfg(unix)]
#[tokio::test]
async fn a_cd_carries_over_in_the_main_session_while_it_stays_inside() {
    let directory = tempfile::tempdir().unwrap();
    let root = canonical(directory.path());
    std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
    let bash = main_session_tool(directory.path());

    run(&bash, json!({"command": "cd sub"})).await.unwrap();
    assert_eq!(pwd(&bash).await, root.join("sub").display().to_string());
    run(&bash, json!({"command": "cd deeper && echo moved"}))
        .await
        .unwrap();
    assert_eq!(
        pwd(&bash).await,
        root.join("sub/deeper").display().to_string()
    );

    // A command that ends outside the session folder puts the shell back.
    let result = run(&bash, json!({"command": "cd / && echo left"}))
        .await
        .unwrap();
    let text = result.output_text();
    assert!(text.starts_with("left\nThe shell is back in"), "{text}");
    assert_eq!(pwd(&bash).await, root.display().to_string());

    run(&bash, json!({"command": "cd sub"})).await.unwrap();
    let result = run(&bash, json!({"command": "cd ../.. && echo up"}))
        .await
        .unwrap();
    assert!(result.output_text().contains("The shell is back in"));
    assert_eq!(pwd(&bash).await, root.display().to_string());

    // Back at the session folder itself is not outside.
    run(&bash, json!({"command": "cd sub"})).await.unwrap();
    let result = run(&bash, json!({"command": "cd .."})).await.unwrap();
    assert_eq!(result.output_text(), "(no output)");

    // A folder that is gone sends the next command to the session folder.
    run(&bash, json!({"command": "cd sub/deeper"}))
        .await
        .unwrap();
    std::fs::remove_dir_all(root.join("sub")).unwrap();
    let text = run(&bash, json!({"command": "pwd -P"}))
        .await
        .unwrap()
        .output_text();
    assert!(
        text.starts_with(&format!("{}\nThe shell is back in", root.display())),
        "{text}"
    );
}

/// Only a command that ends with exit code 0 moves the shell. After any
/// other the shell stays where it was, also when the command ended outside
/// the session folder and when its exit code 1 is an answer.
#[cfg(unix)]
#[tokio::test]
async fn a_failing_commands_cd_does_not_carry_over() {
    let directory = tempfile::tempdir().unwrap();
    let root = canonical(directory.path());
    std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
    std::fs::create_dir(root.join("other")).unwrap();
    std::fs::write(root.join("other/notes.txt"), "hay\n").unwrap();
    let bash = main_session_tool(directory.path());

    let result = run(&bash, json!({"command": "cd other && false"}))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(pwd(&bash).await, root.display().to_string());

    run(&bash, json!({"command": "cd sub"})).await.unwrap();
    for command in [
        "cd deeper; exit 3",
        "cd deeper && false",
        "cd / && false",
        "cd ../other && grep needle notes.txt",
    ] {
        let result = run(&bash, json!({"command": command})).await.unwrap();
        let text = result.output_text();
        assert!(!text.contains("The shell is back in"), "{command}: {text}");
        assert_ne!(result.details["exitCode"], 0, "{command}");
        assert_eq!(
            pwd(&bash).await,
            root.join("sub").display().to_string(),
            "{command}"
        );
    }
    // The same commands move the shell once they succeed.
    run(&bash, json!({"command": "cd deeper && true"}))
        .await
        .unwrap();
    assert_eq!(
        pwd(&bash).await,
        root.join("sub/deeper").display().to_string()
    );
}

/// A `cd` carries over under Bash on every system. On Windows that is Git
/// Bash, which names the folder it is in as Windows does with `pwd -W`;
/// the folders are compared as the system names them.
#[tokio::test]
async fn a_cd_carries_over_under_bash_on_every_system() {
    let directory = tempfile::tempdir().unwrap();
    let root = canonical(directory.path());
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let bash = main_session_tool(directory.path());
    if shell::kind(&bash.shell()) != ShellKind::Posix {
        eprintln!("no Bash is installed; its cd carry-over is not checked here");
        return;
    }
    let print_folder = if cfg!(windows) { "pwd -W" } else { "pwd -P" };
    let folder = |text: String| canonical(Path::new(text.trim()));

    run(&bash, json!({"command": "cd sub"})).await.unwrap();
    let result = run(&bash, json!({"command": print_folder})).await.unwrap();
    assert_eq!(folder(result.output_text()), root.join("sub"));

    // A command that fails leaves the shell where it was.
    let result = run(&bash, json!({"command": "cd .. && false"}))
        .await
        .unwrap();
    assert!(result.is_error);
    let result = run(&bash, json!({"command": print_folder})).await.unwrap();
    assert_eq!(folder(result.output_text()), root.join("sub"));

    // A command that ends outside the session folder puts the shell back.
    let result = run(&bash, json!({"command": "cd / && echo left"}))
        .await
        .unwrap();
    let text = result.output_text();
    assert!(text.starts_with("left\nThe shell is back in"), "{text}");
    let result = run(&bash, json!({"command": print_folder})).await.unwrap();
    assert_eq!(folder(result.output_text()), root);
}

/// A command's own `EXIT` trap does not lose its `cd`, and a command that
/// removes the folder it is in gets no error it did not print.
#[cfg(unix)]
#[tokio::test]
async fn a_cd_carries_over_past_the_commands_own_exit_trap() {
    let directory = tempfile::tempdir().unwrap();
    let root = canonical(directory.path());
    std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
    let bash = main_session_tool(directory.path());
    let result = run(
        &bash,
        json!({"command": "cd sub; trap 'echo cleanup-ran' EXIT; echo body"}),
    )
    .await
    .unwrap();
    assert_eq!(result.output_text(), "body\ncleanup-ran");
    assert_eq!(pwd(&bash).await, root.join("sub").display().to_string());
    // The command's own exit code stays, and with it the shell where it
    // was: only a command that succeeded moves it.
    let result = run(&bash, json!({"command": "cd deeper; (exit 3)"}))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.output_text(), "Exit code 3");
    assert_eq!(pwd(&bash).await, root.join("sub").display().to_string());
    run(&bash, json!({"command": "cd deeper"})).await.unwrap();
    assert_eq!(
        pwd(&bash).await,
        root.join("sub/deeper").display().to_string()
    );
    let result = run(
        &bash,
        json!({"command": format!("rmdir {}", root.join("sub/deeper").display())}),
    )
    .await
    .unwrap();
    assert_eq!(result.output_text(), "(no output)");
}

/// fish on the `PATH`, if it is installed.
#[cfg(unix)]
fn installed_fish() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join("fish"))
        .find(|path| path.is_file())
}

#[cfg(unix)]
#[tokio::test]
async fn a_cd_carries_over_in_fish_too() {
    let Some(fish) = installed_fish() else {
        eprintln!("fish is not installed; its cd carry-over is checked by its script only");
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let root = canonical(directory.path());
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let mut bash = main_session_tool(directory.path());
    bash.shell_path = Some(fish.display().to_string());
    run(&bash, json!({"command": "cd sub"})).await.unwrap();
    assert_eq!(pwd(&bash).await, root.join("sub").display().to_string());
    let result = run(&bash, json!({"command": "cd /; and echo left"}))
        .await
        .unwrap();
    assert!(
        result
            .output_text()
            .starts_with("left\nThe shell is back in"),
        "{}",
        result.output_text()
    );
    assert_eq!(pwd(&bash).await, root.display().to_string());
}

#[cfg(unix)]
#[tokio::test]
async fn a_cd_does_not_carry_over_outside_the_main_session() {
    let directory = tempfile::tempdir().unwrap();
    let root = canonical(directory.path());
    std::fs::create_dir(root.join("sub")).unwrap();
    // A child session's tool, or one outside a session, has no shell state.
    let bash = BashTool::new(directory.path().to_path_buf());
    run(&bash, json!({"command": "cd sub"})).await.unwrap();
    let text = run(&bash, json!({"command": "pwd -P"}))
        .await
        .unwrap()
        .output_text();
    assert_eq!(text, root.display().to_string());
    let result = run(&bash, json!({"command": "cd / && echo left"}))
        .await
        .unwrap();
    assert_eq!(result.output_text(), "left");
}

#[tokio::test]
async fn a_command_that_starts_with_a_long_sleep_is_refused_in_the_foreground() {
    let started = std::time::Instant::now();
    for (command, seconds) in [
        ("sleep 25", "25"),
        (" sleep 300 ; ", "300"),
        ("sleep 25.5 && echo done", "25.5"),
        ("sleep 30 | cat", "30"),
    ] {
        for args in [
            json!({"command": command}),
            json!({"command": command, "run_in_background": false}),
        ] {
            let error = format!("{:#}", run(&tool(), args).await.unwrap_err());
            assert!(
                error.contains(&format!("starts with a sleep of {seconds};")),
                "{command}: {error}"
            );
            assert!(
                error.contains("set run_in_background"),
                "{command}: {error}"
            );
        }
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    // A shorter sleep runs, alone or in a longer command.
    let result = run(&tool(), json!({"command": "sleep 0.1"})).await.unwrap();
    assert_eq!(result.output_text(), "(no output)");
    let result = run(&tool(), json!({"command": "sleep 0.1 && echo done"}))
        .await
        .unwrap();
    assert_eq!(result.output_text(), "done");
}

/// The shell the tool runs decides what counts as a sleep: `Start-Sleep`
/// does under PowerShell only. The refusal comes before any shell starts.
#[tokio::test]
async fn start_sleep_is_refused_like_a_sleep_under_powershell() {
    for shell in ["pwsh", "powershell.exe"] {
        let mut tool = tool();
        tool.shell_path = Some(shell.into());
        for (command, seconds) in [
            ("Start-Sleep -Seconds 30", "30"),
            ("Start-Sleep -Milliseconds 45000; Get-Date", "45"),
        ] {
            let error = run(&tool, json!({"command": command})).await.unwrap_err();
            assert!(
                format!("{error:#}").contains(&format!("starts with a sleep of {seconds};")),
                "{shell} {command}: {error:#}"
            );
        }
    }
    let result = run(&tool(), json!({"command": "echo Start-Sleep 30"}))
        .await
        .unwrap();
    assert_eq!(result.output_text(), "Start-Sleep 30");
}

#[tokio::test]
async fn an_exit_code_other_than_zero_is_an_error_with_the_output() {
    let result = run(&tool(), json!({"command": "echo boom; exit 3"}))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.output_text(), "Exit code 3\nboom");
    assert_eq!(result.details["exitCode"], 3);

    let result = run(&tool(), json!({"command": "false"})).await.unwrap();
    assert!(result.is_error);
    assert_eq!(result.output_text(), "Exit code 1");
}

#[cfg(unix)]
#[tokio::test]
async fn exit_code_one_of_a_search_or_comparison_is_no_error() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("a.txt"), "one\n").unwrap();
    std::fs::write(directory.path().join("b.txt"), "two\n").unwrap();
    let bash = BashTool::new(directory.path().to_path_buf());
    for command in [
        "grep needle a.txt",
        "printf 'hay\\n' | grep needle",
        "test -f missing.txt",
        "[ -f missing.txt ]",
        "find missing-folder",
    ] {
        let result = run(&bash, json!({"command": command})).await.unwrap();
        assert!(!result.is_error, "{command}: {}", result.output_text());
        assert_eq!(result.details["exitCode"], 1, "{command}");
    }
    let result = run(&bash, json!({"command": "diff a.txt b.txt"}))
        .await
        .unwrap();
    assert!(!result.is_error);
    assert!(result.output_text().contains("< one"));

    // Exit code 2 and above is an error, also for grep.
    let result = run(&bash, json!({"command": "grep needle missing.txt"}))
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.output_text().starts_with("Exit code 2\n"));
    // A search that is not the last command does not count.
    let result = run(&bash, json!({"command": "grep needle a.txt && echo found"}))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.output_text(), "Exit code 1");
}

#[cfg(unix)]
#[tokio::test]
async fn long_output_goes_to_a_file_with_a_preview() {
    // Exactly the most characters still come back with the result.
    let result = run(
        &tool(),
        json!({"command": format!("head -c {MAX_INLINE_CHARS} /dev/zero | tr '\\0' a")}),
    )
    .await
    .unwrap();
    assert_eq!(result.output_text(), "a".repeat(MAX_INLINE_CHARS));
    assert!(result.details.get("fullOutputPath").is_none());

    // Characters count, not bytes: 20,000 two-byte characters fit.
    let result = run(
        &tool(),
        json!({"command": "yes é | head -n 20000 | tr -d '\\n'"}),
    )
    .await
    .unwrap();
    assert_eq!(result.output_text().chars().count(), 20_000);

    for total in [MAX_INLINE_CHARS + 1, 1_000_000] {
        let result = run(
            &tool(),
            json!({"command": format!("head -c {total} /dev/zero | tr '\\0' b; exit 4")}),
        )
        .await
        .unwrap();
        assert!(result.is_error);
        let text = result.output_text();
        let path = result.details["fullOutputPath"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(std::fs::read(&path).unwrap().len(), total);
        assert_eq!(
            text,
            format!(
                "Exit code 4\n{}\n<large-output>\n<output-file>{path}</output-file>\n<total-bytes>{total}</total-bytes>\n<preview>\n{}\n</preview>\n</large-output>",
                placeholder::prompt_todo("Bash.notice.large_output"),
                "b".repeat(PREVIEW_BYTES)
            )
        );
        std::fs::remove_file(path).unwrap();
    }
}

#[tokio::test]
async fn cancel_aborts() {
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        c2.cancel();
    });
    let err = tool()
        .execute("1", json!({"command": "sleep 5; echo never"}), cancel, None)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("aborted"));
}

/// A registry double: records how each task ended.
#[cfg(unix)]
struct FakeHost {
    directory: PathBuf,
    started: Mutex<Vec<(String, String, CancellationToken)>>,
    ends: Arc<Mutex<Vec<(String, TaskEnd)>>>,
}

#[cfg(unix)]
impl FakeHost {
    fn new(directory: &Path) -> Arc<Self> {
        Arc::new(FakeHost {
            directory: directory.to_path_buf(),
            started: Mutex::new(Vec::new()),
            ends: Arc::default(),
        })
    }

    async fn end_of(&self, id: &str) -> TaskEnd {
        for _ in 0..400 {
            if let Some((_, end)) = self
                .ends
                .lock()
                .unwrap()
                .iter()
                .find(|(task, _)| task == id)
            {
                return end.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("task {id} did not end");
    }
}

#[cfg(unix)]
struct FakeTask {
    id: String,
    output: PathBuf,
    stop: CancellationToken,
    ends: Arc<Mutex<Vec<(String, TaskEnd)>>>,
}

#[cfg(unix)]
impl TaskHost for FakeHost {
    fn start_shell(
        &self,
        description: &str,
        tool_use_id: &str,
    ) -> Result<Box<dyn HostedTask>, String> {
        let mut started = self.started.lock().unwrap();
        let id = format!("b{}", started.len());
        let stop = CancellationToken::new();
        started.push((
            description.to_string(),
            tool_use_id.to_string(),
            stop.clone(),
        ));
        Ok(Box::new(FakeTask {
            output: self.directory.join(format!("{id}.output")),
            id,
            stop,
            ends: self.ends.clone(),
        }))
    }
}

#[cfg(unix)]
impl HostedTask for FakeTask {
    fn id(&self) -> &str {
        &self.id
    }

    fn output_file(&self) -> &Path {
        &self.output
    }

    fn stop_signal(&self) -> CancellationToken {
        self.stop.clone()
    }

    fn finish(self: Box<Self>, end: TaskEnd) {
        self.ends.lock().unwrap().push((self.id.clone(), end));
    }
}

#[cfg(unix)]
fn background_tool(directory: &Path, host: &Arc<FakeHost>) -> BashTool {
    let mut bash = BashTool::new(directory.to_path_buf());
    bash.session.tasks = Some(host.clone());
    bash
}

#[cfg(unix)]
#[tokio::test]
async fn a_background_command_returns_at_once_and_its_end_is_reported() {
    let directory = tempfile::tempdir().unwrap();
    let host = FakeHost::new(directory.path());
    let bash = background_tool(directory.path(), &host);

    let started = std::time::Instant::now();
    let result = run(
        &bash,
        json!({"command": "echo first; echo to-stderr 1>&2; sleep 0.3; echo last; exit 3", "run_in_background": true, "description": "Count to three"}),
    )
    .await
    .unwrap();
    assert!(started.elapsed() < Duration::from_millis(250));
    let output = directory.path().join("b0.output");
    assert_eq!(
        result.output_text(),
        format!(
            "The command runs in the background as task b0. Its output is written to {}.",
            output.display()
        )
    );
    assert_eq!(result.details["backgroundTaskId"], "b0");
    {
        let started = host.started.lock().unwrap();
        assert_eq!(started[0].0, "Count to three");
        assert_eq!(started[0].1, "call_1");
    }
    let end = host.end_of("b0").await;
    assert_eq!(end.status, TaskEndStatus::Failed);
    assert_eq!(end.summary, "Count to three (exit code 3)");
    let written = std::fs::read_to_string(&output).unwrap();
    assert!(written.contains("first\n"), "{written}");
    assert!(written.contains("to-stderr\n"), "{written}");
    assert!(written.contains("last\n"), "{written}");

    // A search that finds nothing completes; a lone sleep may wait here.
    run(
        &bash,
        json!({"command": "grep needle b0.output", "run_in_background": true}),
    )
    .await
    .unwrap();
    let end = host.end_of("b1").await;
    assert_eq!(end.status, TaskEndStatus::Completed);
    assert_eq!(end.summary, "grep needle b0.output (exit code 1)");
    run(
        &bash,
        json!({"command": "sleep 0.1", "run_in_background": true}),
    )
    .await
    .unwrap();
    assert_eq!(host.end_of("b2").await.status, TaskEndStatus::Completed);
}

/// A background command's `cd` moves only its own shell. The result of one
/// that holds a `cd` says where the session's shell stays, with the text of
/// its slot, and the next command starts there.
#[cfg(unix)]
#[tokio::test]
async fn a_background_command_that_holds_a_cd_is_told_where_the_shell_stays() {
    let directory = tempfile::tempdir().unwrap();
    let root = canonical(directory.path());
    std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
    let host = FakeHost::new(directory.path());
    let mut bash = background_tool(directory.path(), &host);
    bash.session.shell = Some(Arc::new(ShellDirectory::new()));
    let started = |task: &str| {
        format!(
            "The command runs in the background as task {task}. Its output is written to {}.",
            directory.path().join(format!("{task}.output")).display()
        )
    };

    let result = run(
        &bash,
        json!({"command": "cd sub && pwd -P", "run_in_background": true}),
    )
    .await
    .unwrap();
    assert_eq!(
        result.output_text(),
        format!(
            "{}\n{}",
            started("b0"),
            background_cd_notice(directory.path())
        )
    );
    assert_eq!(host.end_of("b0").await.status, TaskEndStatus::Completed);
    assert_eq!(
        std::fs::read_to_string(directory.path().join("b0.output")).unwrap(),
        format!("{}\n", root.join("sub").display())
    );
    assert_eq!(pwd(&bash).await, root.display().to_string());

    // After a cd in the foreground the shell stays in that folder.
    run(&bash, json!({"command": "cd sub"})).await.unwrap();
    let result = run(
        &bash,
        json!({"command": "(cd deeper; pwd -P)", "run_in_background": true}),
    )
    .await
    .unwrap();
    assert_eq!(
        result.output_text(),
        format!(
            "{}\n{}",
            started("b1"),
            background_cd_notice(&root.join("sub"))
        )
    );
    host.end_of("b1").await;
    assert_eq!(pwd(&bash).await, root.join("sub").display().to_string());

    // A command without a cd gets no such note, and neither does a
    // command in the foreground.
    let result = run(
        &bash,
        json!({"command": "echo 'cd deeper'", "run_in_background": true}),
    )
    .await
    .unwrap();
    assert_eq!(result.output_text(), started("b2"));
    let result = run(&bash, json!({"command": "cd deeper && echo moved"}))
        .await
        .unwrap();
    assert_eq!(result.output_text(), "moved");
}

/// The folder takes the place the text gives it, or follows a text that
/// names no place for it.
#[test]
fn the_note_on_a_background_cd_carries_the_folder() {
    let folder = Path::new("/work/sub");
    assert_eq!(
        with_folder("Still in {folder}, as before.", folder),
        "Still in /work/sub, as before."
    );
    assert_eq!(
        with_folder("The shell did not move.", folder),
        "The shell did not move.\n<folder>/work/sub</folder>"
    );
    assert_eq!(
        background_cd_notice(folder),
        with_folder(
            &placeholder::prompt_todo("Bash.notice.background_cd"),
            folder
        )
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_background_command_ends_at_its_time_limit_or_when_stopped() {
    let directory = tempfile::tempdir().unwrap();
    let host = FakeHost::new(directory.path());
    let bash = background_tool(directory.path(), &host);
    run(
        &bash,
        json!({"command": "echo begun; sleep 30", "run_in_background": true, "timeout": 200}),
    )
    .await
    .unwrap();
    let end = host.end_of("b0").await;
    assert_eq!(end.status, TaskEndStatus::Stopped);
    assert_eq!(
        end.summary,
        "echo begun; sleep 30 (stopped at its time limit of 200 ms)"
    );

    // Stopped from outside: the process ends and no end is reported.
    let marker = directory.path().join("marker");
    run(
        &bash,
        json!({"command": format!("sleep 1; touch {}", marker.display()), "run_in_background": true}),
    )
    .await
    .unwrap();
    host.started.lock().unwrap()[1].2.cancel();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!marker.exists(), "the stopped command went on");
    assert!(
        !host
            .ends
            .lock()
            .unwrap()
            .iter()
            .any(|(task, _)| task == "b1")
    );
}

#[tokio::test]
async fn a_background_command_needs_a_session() {
    let error = run(
        &tool(),
        json!({"command": "echo hi", "run_in_background": true}),
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("run_in_background needs a session"));
}

/// A Bash shell that starts with its profile in `home`: a script named
/// `bash` in `directory` that runs `/bin/bash` with that `HOME`.
#[cfg(unix)]
fn bash_with_home(directory: &Path, home: &Path) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    let shell = directory.join("bin/bash");
    std::fs::create_dir_all(shell.parent().unwrap()).unwrap();
    std::fs::write(
        &shell,
        format!(
            "#!/bin/sh\nHOME={} exec /bin/bash \"$@\"\n",
            shell::posix_quote(&home.display().to_string())
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    shell.display().to_string()
}

/// A profile that ends the shell leaves the command unrun, and that is
/// what the result and a background command's end say, with what the
/// profile printed, whatever exit code the shell ended with.
#[cfg(unix)]
#[tokio::test]
async fn a_profile_that_ends_the_shell_is_reported_as_a_command_that_did_not_run() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let work = directory.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let host = FakeHost::new(&work);
    let mut bash = background_tool(&work, &host);
    bash.shell_path = Some(bash_with_home(directory.path(), &home));
    for (profile, code, printed) in [
        ("echo bye-profile; exit 0\n", 0, "\nbye-profile"),
        ("echo bye3 >&2; exit 3\n", 3, "\nbye3"),
        ("set -e\nfalse\n", 1, ""),
    ] {
        std::fs::write(home.join(".bash_profile"), profile).unwrap();
        let result = run(&bash, json!({"command": "echo RAN; touch ran-marker"}))
            .await
            .unwrap();
        assert!(result.is_error, "{profile}");
        assert_eq!(
            result.output_text(),
            format!(
                "The command did not run, because the shell ended while it ran the profile (exit code {code}).{printed}"
            ),
            "{profile}"
        );
        assert!(!work.join("ran-marker").exists(), "{profile}");
    }

    std::fs::write(home.join(".bash_profile"), "echo bye-profile; exit 0\n").unwrap();
    run(
        &bash,
        json!({"command": "echo BGRAN; touch bg-marker", "run_in_background": true, "description": "bg"}),
    )
    .await
    .unwrap();
    let end = host.end_of("b0").await;
    assert_eq!(end.status, TaskEndStatus::Failed);
    assert_eq!(
        end.summary,
        "bg (the shell ended while it ran the profile, so the command did not run)"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("b0.output")).unwrap(),
        "bye-profile\n"
    );
    assert!(!work.join("bg-marker").exists());

    // A profile that lets the command run leaves only the command's output.
    std::fs::write(home.join(".bash_profile"), "echo PROFILE\n").unwrap();
    run(
        &bash,
        json!({"command": "echo BGRAN", "run_in_background": true, "description": "bg"}),
    )
    .await
    .unwrap();
    assert_eq!(host.end_of("b1").await.status, TaskEndStatus::Completed);
    assert_eq!(
        std::fs::read_to_string(work.join("b1.output")).unwrap(),
        "BGRAN\n"
    );
}

/// What a command writes to its output and to its errors comes back in the
/// order it wrote it, every time.
#[cfg(unix)]
#[tokio::test]
async fn output_and_errors_come_back_in_the_order_they_were_written() {
    let directory = tempfile::tempdir().unwrap();
    let bash = BashTool::new(directory.path().to_path_buf());
    for _ in 0..10 {
        let result = run(
            &bash,
            json!({"command": "echo 1; echo 2 >&2; echo 3; ls /nonexistent-super-test; echo 5"}),
        )
        .await
        .unwrap();
        let text = result.output_text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5, "{text}");
        assert_eq!(lines[..3], ["1", "2", "3"], "{text}");
        assert!(lines[3].contains("nonexistent-super-test"), "{text}");
        assert_eq!(lines[4], "5", "{text}");
    }
}

fn mode_of(bash: &BashTool, args: Value) -> ExecutionMode {
    bash.execution_mode_for(&bash.prepare_arguments(args))
}

/// A Bash tool whose commands would run in the shell named `shell`.
fn tool_for(shell: &str) -> BashTool {
    let mut bash = tool();
    bash.shell_path = Some(shell.into());
    bash
}

#[test]
fn a_command_that_only_reads_may_run_together_with_other_calls() {
    let bash = tool_for("/bin/zsh");
    // Nothing is known of a call without its arguments: it runs alone.
    assert_eq!(bash.execution_mode(), ExecutionMode::Sequential);
    for command in [
        "ls -la",
        "git log --oneline -5 | head -3",
        "test -f a.txt && cat a.txt",
        "rg -n 'fn main' . | head -20",
    ] {
        assert_eq!(
            mode_of(&bash, json!({"command": command})),
            ExecutionMode::Parallel,
            "{command}"
        );
    }
    for command in [
        "rm a.txt",
        "ls > out.txt",
        "echo $HOME",
        "cargo build",
        "git commit -m x",
        "",
        "   ",
    ] {
        assert_eq!(
            mode_of(&bash, json!({"command": command})),
            ExecutionMode::Sequential,
            "{command}"
        );
    }
    // A call without a command, or with one that is no text.
    assert_eq!(mode_of(&bash, json!({})), ExecutionMode::Sequential);
    assert_eq!(
        mode_of(&bash, json!({"command": 5})),
        ExecutionMode::Sequential
    );
}

#[test]
fn a_command_with_cd_and_one_in_the_background_run_alone() {
    let bash = tool_for("bash");
    // Each of these is read-only by the check, and the call after it must
    // see where the shell is.
    for command in ["cd sub", "cd sub && ls", "ls; cd ..", "builtin cd sub"] {
        assert_eq!(
            mode_of(&bash, json!({"command": command})),
            ExecutionMode::Sequential,
            "{command}"
        );
    }
    assert_eq!(
        mode_of(&bash, json!({"command": "ls"})),
        ExecutionMode::Parallel
    );
    for background in [json!(true), json!("true")] {
        assert_eq!(
            mode_of(
                &bash,
                json!({"command": "ls", "run_in_background": background})
            ),
            ExecutionMode::Sequential
        );
    }
    assert_eq!(
        mode_of(&bash, json!({"command": "ls", "run_in_background": false})),
        ExecutionMode::Parallel
    );
}

#[test]
fn under_powershell_cmd_and_an_unknown_shell_every_command_runs_alone() {
    for shell in [
        "pwsh.exe",
        "powershell.exe",
        "cmd.exe",
        "nu",
        "/opt/bin/elvish",
    ] {
        for command in ["ls", "dir", "Get-ChildItem", "git status"] {
            assert_eq!(
                mode_of(&tool_for(shell), json!({"command": command})),
                ExecutionMode::Sequential,
                "{shell}: {command}"
            );
        }
    }
    // fish is read like a POSIX shell, with its own reading of quotes.
    let fish = tool_for("/usr/local/bin/fish");
    assert_eq!(
        mode_of(&fish, json!({"command": "ls -la"})),
        ExecutionMode::Parallel
    );
    assert_eq!(
        mode_of(&fish, json!({"command": r"echo 'a\'b'"})),
        ExecutionMode::Sequential
    );
    // A shell without `[[` as a keyword runs what stands inside.
    assert_eq!(
        mode_of(&tool_for("zsh"), json!({"command": "[[ -f a.txt ]]"})),
        ExecutionMode::Parallel
    );
    assert_eq!(
        mode_of(&tool_for("/bin/dash"), json!({"command": "[[ -f a.txt ]]"})),
        ExecutionMode::Sequential
    );
}

/// A Bash tool for `directory` in a session that runs only commands that
/// read.
fn read_only_tool(directory: &Path) -> BashTool {
    let mut bash = BashTool::new(directory.to_path_buf());
    bash.session.read_only_commands = true;
    bash
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_that_only_reads_gets_a_writing_command_refused_before_it_runs() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("a.txt"), "one\n").unwrap();
    let bash = read_only_tool(directory.path());
    let shell = bash.shell();

    for command in [
        "touch made.txt",
        "ls && echo x > made.txt",
        "cat a.txt; rm a.txt",
        "f=made.txt; touch $f",
    ] {
        let error = run(&bash, json!({"command": command}))
            .await
            .expect_err(command)
            .to_string();
        let found = command_check::not_read_only(command, &shell).expect(command);
        assert_eq!(
            error,
            command_check::refusal_text("Bash", &found),
            "{command}"
        );
    }
    // Nothing of them ran.
    assert!(!directory.path().join("made.txt").exists());
    assert!(directory.path().join("a.txt").exists());

    // A command that only reads runs, and so does a `cd`.
    let read = run(&bash, json!({"command": "cat a.txt"})).await.unwrap();
    assert_eq!(read.output_text(), "one");
    let moved = run(&bash, json!({"command": "cd / && pwd"})).await.unwrap();
    assert_eq!(moved.output_text(), "/");
}

#[cfg(unix)]
#[tokio::test]
async fn a_refused_command_starts_no_background_task() {
    let directory = tempfile::tempdir().unwrap();
    let host = FakeHost::new(directory.path());
    let mut bash = background_tool(directory.path(), &host);
    bash.session.read_only_commands = true;
    let shell = bash.shell();

    let command = "touch made.txt";
    let error = run(
        &bash,
        json!({"command": command, "run_in_background": true}),
    )
    .await
    .unwrap_err()
    .to_string();
    let found = command_check::not_read_only(command, &shell).unwrap();
    assert_eq!(error, command_check::refusal_text("Bash", &found));
    assert!(host.started.lock().unwrap().is_empty());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!directory.path().join("made.txt").exists());

    // A command that only reads may run in the background.
    let result = run(&bash, json!({"command": "ls", "run_in_background": true}))
        .await
        .unwrap();
    assert_eq!(result.details["backgroundTaskId"], "b0");
    host.end_of("b0").await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_that_is_not_held_to_reading_runs_every_command() {
    let directory = tempfile::tempdir().unwrap();
    let bash = BashTool::new(directory.path().to_path_buf());
    assert!(!bash.session.read_only_commands);
    run(&bash, json!({"command": "touch made.txt"}))
        .await
        .unwrap();
    assert!(directory.path().join("made.txt").exists());
}

#[tokio::test]
async fn under_a_shell_the_check_does_not_read_nothing_is_refused() {
    // Neither shell is there to run, so each call fails at its start, with
    // what the system says of the program and not with the refusal.
    for shell in [
        "/nonexistent-super-test/pwsh.exe",
        "/nonexistent-super-test/powershell.exe",
        "/nonexistent-super-test/cmd.exe",
        "/nonexistent-super-test/nu",
    ] {
        let mut bash = read_only_tool(&std::env::temp_dir());
        bash.shell_path = Some(shell.into());
        let command = "Remove-Item made.txt";
        assert_eq!(
            command_check::refusal("Bash", command, &bash.shell()),
            None,
            "{shell}"
        );
        let error = run(&bash, json!({"command": command}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("nonexistent-super-test"), "{shell}: {error}");
    }
    // A POSIX shell that is not there refuses first.
    let mut bash = read_only_tool(&std::env::temp_dir());
    bash.shell_path = Some("/nonexistent-super-test/bash".into());
    let error = run(&bash, json!({"command": "rm made.txt"}))
        .await
        .unwrap_err()
        .to_string();
    let found = command_check::not_read_only("rm made.txt", &bash.shell()).unwrap();
    assert_eq!(error, command_check::refusal_text("Bash", &found));
}
