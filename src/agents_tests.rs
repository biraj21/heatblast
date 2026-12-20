use std::process::Command;

use super::*;

const ID: &str = "2dbcb360-c06d-4eef-81e9-2f88946b5593";
const ID2: &str = "01a28f73-585f-7892-b2ff-b4090da92d94";

fn os(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

fn run(words: &[&str]) -> Option<Running> {
    classify(&os(words), None, None)
}

fn line(words: &[&str]) -> Option<String> {
    run(words).and_then(|r| r.command_line())
}

fn agent(agent: Agent, session: Option<&str>, flags: &[&str]) -> Running {
    Running::Agent {
        agent,
        session: session.map(str::to_string),
        flags: flags.iter().map(|f| f.to_string()).collect(),
    }
}

/// An executable file at `path` holding `text`.
fn script(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

// ---------- Plain commands ----------

#[test]
fn plain_commands_come_back_as_typed() {
    assert_eq!(
        line(&["pnpm", "run", "dev"]).as_deref(),
        Some("pnpm run dev")
    );
    assert_eq!(line(&["vim"]).as_deref(), Some("vim"));
}

#[test]
fn odd_arguments_are_quoted_so_the_shell_reads_them_back() {
    let words = ["grep", "-r", "a b", "it's", "$HOME", "*.rs", "", "日本"];
    let typed = line(&words).unwrap();
    assert_eq!(shlex::split(&typed).unwrap(), words);
}

#[test]
fn arguments_with_control_characters_or_bad_text_are_not_typed() {
    assert_eq!(run(&["echo", "a\nrm -rf ~"]), None);
    assert_eq!(run(&["echo", "\x1b[31m"]), None);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let argv = vec![OsString::from("cat"), OsString::from_vec(vec![0xff, 0xfe])];
        assert_eq!(classify(&argv, None, None), None);
    }
    assert_eq!(run(&[]), None);
    let long = "x".repeat(MAX_LINE + 1);
    assert_eq!(run(&["echo", &long]), None);
}

#[cfg(unix)]
#[test]
fn scripts_started_through_their_shebang_are_named_as_typed() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let pnpm = bin.join("pnpm");
    script(&pnpm, "#!/usr/bin/env node\nconsole.log(1)\n");
    let pnpm_arg = pnpm.to_str().unwrap();
    let path = bin.as_os_str();

    let argv = os(&["node", pnpm_arg, "run", "dev"]);
    let typed = classify(&argv, None, Some(path)).unwrap();
    assert_eq!(typed.command_line().as_deref(), Some("pnpm run dev"));

    // Not on PATH: the path, as the shell passed it.
    let elsewhere = dir.path().join("other");
    let typed = classify(&argv, None, Some(elsewhere.as_os_str())).unwrap();
    assert_eq!(
        shlex::split(&typed.command_line().unwrap()).unwrap(),
        [pnpm_arg, "run", "dev"]
    );

    // PATH has another file by that name: the path, not the name.
    script(&elsewhere.join("pnpm"), "#!/usr/bin/env node\n");
    let typed = classify(&argv, None, Some(elsewhere.as_os_str())).unwrap();
    assert_eq!(
        shlex::split(&typed.command_line().unwrap()).unwrap(),
        [pnpm_arg, "run", "dev"]
    );

    // A shebang for another interpreter: `node script` was typed as such.
    let sh = bin.join("tool");
    script(&sh, "#!/bin/sh\n");
    let typed = classify(&os(&["node", sh.to_str().unwrap()]), None, Some(path)).unwrap();
    assert_eq!(
        shlex::split(&typed.command_line().unwrap()).unwrap(),
        ["node", sh.to_str().unwrap()]
    );

    // Not executable, so it can't have run through its shebang.
    let plain = bin.join("plain.js");
    fs::write(&plain, "#!/usr/bin/env node\n").unwrap();
    let typed = classify(&os(&["node", plain.to_str().unwrap()]), None, Some(path)).unwrap();
    assert!(typed.command_line().unwrap().starts_with("node "));

    // The interpreter's own flags from the shebang line come first.
    let flagged = bin.join("flagged");
    script(&flagged, "#!/usr/bin/env -S node --no-warnings\n");
    let argv = os(&["node", "--no-warnings", flagged.to_str().unwrap(), "x"]);
    let typed = classify(&argv, None, Some(path)).unwrap();
    assert_eq!(typed.command_line().as_deref(), Some("flagged x"));

    // A relative script keeps its path: `./dev.sh`.
    let typed = typed_argv(&os(&["/bin/sh", "./nope.sh"]), Some(path));
    assert_eq!(typed, os(&["/bin/sh", "./nope.sh"]));
}

// ---------- Agents ----------

#[test]
fn agents_come_back_as_their_resume_command() {
    assert_eq!(run(&["claude"]), Some(agent(Agent::Claude, None, &[])));
    assert_eq!(line(&["claude"]).as_deref(), Some("claude --resume"));
    assert_eq!(
        line(&["claude", "--resume", ID]),
        Some(format!("claude --resume {ID}"))
    );
    assert_eq!(
        line(&["claude", "-r", ID, "--model", "opus", "fix the bug"]),
        Some(format!("claude --model opus --resume {ID}"))
    );
    assert_eq!(
        line(&[
            "claude",
            &format!("--session-id={ID}"),
            "--dangerously-skip-permissions"
        ]),
        Some(format!(
            "claude --dangerously-skip-permissions --resume {ID}"
        ))
    );
    // A prompt given at the start is never typed back.
    assert_eq!(
        line(&["claude", "delete everything"]).as_deref(),
        Some("claude --resume")
    );

    assert_eq!(line(&["codex"]).as_deref(), Some("codex resume"));
    assert_eq!(
        line(&["codex", "resume", ID]),
        Some(format!("codex resume {ID}"))
    );
    assert_eq!(
        line(&["codex", "resume", "-c", "k=v", "-m", "o3", ID]),
        Some(format!("codex resume -m o3 {ID}"))
    );
    assert_eq!(
        line(&["codex", "resume", "--last"]).as_deref(),
        Some("codex resume")
    );
    assert_eq!(
        line(&[
            "codex",
            "--dangerously-bypass-approvals-and-sandbox",
            "write tests"
        ])
        .as_deref(),
        Some("codex resume --dangerously-bypass-approvals-and-sandbox")
    );

    assert_eq!(line(&["opencode"]).as_deref(), Some("opencode"));
    assert_eq!(
        line(&["opencode", "-s", "ses_34791bd81ffeCi9jA3HkkJCn7i"]).as_deref(),
        Some("opencode -s ses_34791bd81ffeCi9jA3HkkJCn7i")
    );
    assert_eq!(
        line(&["opencode", "--session=ses_abc", "--auto"]).as_deref(),
        Some("opencode --auto -s ses_abc")
    );
}

#[test]
fn agents_through_wrappers_and_versioned_paths_are_found() {
    assert_eq!(
        run(&["node", "/opt/homebrew/bin/claude", "-r", ID]),
        Some(agent(Agent::Claude, Some(ID), &[]))
    );
    assert_eq!(
        run(&[
            "node",
            "/x/node_modules/@openai/codex/bin/codex.js",
            "resume",
            ID
        ]),
        Some(agent(Agent::Codex, Some(ID), &[]))
    );
    assert_eq!(
        run(&["bun", "/Users/me/.bun/bin/opencode"]),
        Some(agent(Agent::OpenCode, None, &[]))
    );
    assert_eq!(
        run(&["/Users/me/.local/bin/claude"]),
        Some(agent(Agent::Claude, None, &[]))
    );
    let exe = Path::new("/Users/me/.local/share/claude/versions/2.1.353");
    assert_eq!(
        classify(&os(&["2.1.353", "--resume", ID]), Some(exe), None),
        Some(agent(Agent::Claude, Some(ID), &[]))
    );
    // A program that only shares the number isn't Claude.
    assert_eq!(
        line(&["2.1.353"]).as_deref(),
        Some("2.1.353"),
        "without the versions folder it's a plain program"
    );
}

#[test]
fn agent_subcommands_and_one_off_runs_are_plain_commands() {
    assert_eq!(
        line(&["claude", "mcp", "list"]).as_deref(),
        Some("claude mcp list")
    );
    assert_eq!(
        line(&["claude", "-p", "hi"]).as_deref(),
        Some("claude -p hi")
    );
    assert_eq!(
        line(&["claude", "--version"]).as_deref(),
        Some("claude --version")
    );
    assert_eq!(
        line(&["codex", "exec", "x"]).as_deref(),
        Some("codex exec x")
    );
    assert_eq!(
        line(&["opencode", "run", "x"]).as_deref(),
        Some("opencode run x")
    );
    assert_eq!(
        line(&["opencode", "serve"]).as_deref(),
        Some("opencode serve")
    );
}

#[test]
fn a_forked_session_is_found_from_files_not_arguments() {
    assert_eq!(
        line(&["codex", "fork", ID]).as_deref(),
        Some("codex resume")
    );
    assert_eq!(
        line(&["codex", "-m", "o3", "fork", ID]).as_deref(),
        Some("codex resume -m o3")
    );
    assert_eq!(
        run(&["claude", "--resume", ID, "--fork-session"]),
        Some(agent(Agent::Claude, None, &[]))
    );
}

#[test]
fn session_ids_must_match_their_pattern() {
    for bad in [
        "$(rm -rf ~)",
        "--model",
        "x y",
        "2dbcb360-c06d-4eef-81e9-2f88946b559",
        "",
    ] {
        assert_eq!(
            run(&["claude", "--resume", bad]),
            Some(agent(Agent::Claude, None, &[])),
            "{bad:?}"
        );
    }
    assert!(Agent::Claude.valid_session(ID));
    assert!(Agent::Codex.valid_session(ID2));
    assert!(Agent::OpenCode.valid_session("ses_34791bd81ffeCi9jA3HkkJCn7i"));
    assert!(!Agent::OpenCode.valid_session("ses_"));
    assert!(!Agent::OpenCode.valid_session("ses_a;b"));
    assert!(!Agent::OpenCode.valid_session(ID));
    // Flag values too.
    assert_eq!(
        run(&["claude", "--model", "$(id)"]),
        Some(agent(Agent::Claude, None, &[]))
    );
}

#[test]
fn what_was_saved_is_checked_again_before_typing() {
    assert!(agent(Agent::Claude, Some(ID), &["--model", "opus"]).is_valid());
    assert!(!agent(Agent::Claude, Some("x; rm -rf ~"), &[]).is_valid());
    assert!(!agent(Agent::Claude, None, &["--model", "a b"]).is_valid());
    assert!(!agent(Agent::Claude, None, &["--model"]).is_valid());
    assert!(!agent(Agent::Claude, None, &["--evil"]).is_valid());
    assert!(!agent(Agent::Claude, None, &["--resume", ID]).is_valid());
    assert!(!agent(Agent::Codex, Some("ses_abc"), &[]).is_valid());
    assert!(
        !Running::Command {
            line: "ls\nrm -rf ~".into()
        }
        .is_valid()
    );
    assert!(!Running::Command { line: "  ".into() }.is_valid());
    assert!(
        Running::Command {
            line: "pnpm dev".into()
        }
        .is_valid()
    );
}

#[test]
fn labels_say_what_was_running() {
    assert_eq!(
        Running::Command {
            line: "pnpm run dev".into()
        }
        .label(),
        "pnpm run dev"
    );
    assert_eq!(
        agent(Agent::Claude, Some(ID), &[]).label(),
        "Claude Code session 2dbcb360"
    );
    assert_eq!(agent(Agent::Codex, None, &[]).label(), "Codex");
    let long = Running::Command {
        line: "x".repeat(100),
    };
    assert_eq!(long.label().chars().count(), 61);
}

#[test]
fn saved_form_round_trips() {
    for running in [
        agent(Agent::OpenCode, Some("ses_abc"), &["--auto"]),
        Running::Command {
            line: "make watch".into(),
        },
    ] {
        let json = serde_json::to_string(&running).unwrap();
        assert_eq!(serde_json::from_str::<Running>(&json).unwrap(), running);
    }
}

// ---------- Real processes ----------

/// Starts a script named like an agent, on a PATH of its own, and reads
/// back what the OS says about it.
#[cfg(unix)]
fn classify_real(name: &str, args: &[&str]) -> Option<Running> {
    use crate::terminal::foreground;
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join(name);
    script(&program, "#!/bin/sh\nsleep 30\n");
    let mut child = Command::new(&program)
        .args(args)
        .env("PATH", dir.path())
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let started = std::time::Instant::now();
    let process = loop {
        if let Some(p) = foreground::process(pid).filter(|p| p.argv.len() > args.len()) {
            break p;
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = child.kill();
    let _ = child.wait();
    classify(
        &process.argv,
        process.exe.as_deref(),
        process
            .env("PATH")
            .map(|p| p.as_os_str())
            .or(Some(dir.path().as_os_str())),
    )
}

#[cfg(unix)]
#[test]
fn real_processes_named_like_agents_are_recognised() {
    assert_eq!(
        classify_real("claude", &["--resume", ID]),
        Some(agent(Agent::Claude, Some(ID), &[]))
    );
    assert_eq!(
        classify_real("codex", &["resume", ID]),
        Some(agent(Agent::Codex, Some(ID), &[]))
    );
    assert_eq!(
        classify_real("opencode", &["-s", "ses_abc123"]),
        Some(agent(Agent::OpenCode, Some("ses_abc123"), &[]))
    );
    assert_eq!(
        classify_real("devserver", &["--port", "3000"])
            .and_then(|r| r.command_line())
            .as_deref(),
        Some("devserver --port 3000")
    );
}

// ---------- Session files ----------

#[test]
fn claude_names_project_folders_from_the_path() {
    let home = Path::new("/h/.claude");
    assert_eq!(
        claude_project_dir(home, Path::new("/Users/me/my.app_x")).unwrap(),
        home.join("projects/-Users-me-my-app-x")
    );
    assert_eq!(
        claude_home(Some(OsStr::new("/c")), Some(OsStr::new("/h"))),
        Some(PathBuf::from("/c"))
    );
    assert_eq!(
        claude_home(None, Some(OsStr::new("/h"))),
        Some(PathBuf::from("/h/.claude"))
    );
    assert_eq!(
        codex_home(None, Some(OsStr::new("/h"))),
        Some(PathBuf::from("/h/.codex"))
    );
}

#[test]
fn long_claude_project_folders_are_found_by_their_start() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = PathBuf::from(format!("/{}", "a".repeat(250)));
    let start: String = format!("-{}", "a".repeat(199));
    let real = dir.path().join("projects").join(format!("{start}-1x2y3z"));
    fs::create_dir_all(&real).unwrap();
    assert_eq!(claude_project_dir(dir.path(), &cwd), Some(real));
}

#[test]
fn claude_transcripts_are_listed_since_a_time() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(format!("{ID}.jsonl")), "{}\n").unwrap();
    fs::write(dir.path().join("notes.jsonl"), "{}\n").unwrap();
    fs::create_dir(dir.path().join(ID)).unwrap();
    let found = claude_transcripts(dir.path(), SystemTime::now() - Duration::from_secs(60));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, ID);
    assert_eq!(found[0].size, 3);
    let later = claude_transcripts(dir.path(), SystemTime::now() + Duration::from_secs(60));
    assert!(later.is_empty());
}

fn transcript(id: &str, size: u64, at: SystemTime) -> Transcript {
    Transcript {
        id: id.into(),
        size,
        modified: at,
    }
}

fn terminal(key: u8, started: SystemTime, printed: bool, known: bool) -> ClaudeTerminal<u8> {
    ClaudeTerminal {
        key,
        started,
        printed,
        known,
    }
}

#[test]
fn one_claude_in_a_folder_gets_the_transcript_written_since_it_started() {
    let start = SystemTime::now() - Duration::from_secs(100);
    let mut folder = ClaudeFolder::default();
    let old = start - Duration::from_secs(3600);
    // An old session and one written since it started.
    let files = [
        transcript(ID2, 10, old),
        transcript(ID, 5, start + Duration::from_secs(10)),
    ];
    assert_eq!(
        folder.observe(&files, &[terminal(1, start, false, false)]),
        [(1, ID.to_string())]
    );
    // Two written since: it can't tell without one growing as it prints.
    let mut folder = ClaudeFolder::default();
    let files = [
        transcript(ID2, 10, start + Duration::from_secs(5)),
        transcript(ID, 5, start + Duration::from_secs(10)),
    ];
    assert!(
        folder
            .observe(&files, &[terminal(1, start, false, false)])
            .is_empty()
    );
    let grown = [
        transcript(ID2, 10, start + Duration::from_secs(5)),
        transcript(ID, 50, start + Duration::from_secs(20)),
    ];
    assert_eq!(
        folder.observe(&grown, &[terminal(1, start, true, false)]),
        [(1, ID.to_string())]
    );
}

#[test]
fn two_claudes_in_a_folder_are_told_apart_only_by_growing_in_step() {
    let start = SystemTime::now() - Duration::from_secs(100);
    let at = |s| start + Duration::from_secs(s);
    let mut folder = ClaudeFolder::default();
    let files = [transcript(ID, 5, at(1)), transcript(ID2, 5, at(2))];
    let quiet = [
        terminal(1, start, false, false),
        terminal(2, start, false, false),
    ];
    assert!(folder.observe(&files, &quiet).is_empty());

    // Both print while both files grow: no telling which is which.
    let files = [transcript(ID, 9, at(3)), transcript(ID2, 9, at(3))];
    let both = [
        terminal(1, start, true, false),
        terminal(2, start, true, false),
    ];
    assert!(folder.observe(&files, &both).is_empty());

    // Only the second prints, and only one file grows: that's its file.
    let files = [transcript(ID, 9, at(3)), transcript(ID2, 20, at(4))];
    let second = [
        terminal(1, start, false, false),
        terminal(2, start, true, false),
    ];
    assert_eq!(folder.observe(&files, &second), [(2, ID2.to_string())]);

    // `/clear` in the first: a new file appears as only it prints.
    let id3 = "11111111-2222-3333-4444-555555555555";
    let files = [
        transcript(ID, 9, at(3)),
        transcript(ID2, 20, at(4)),
        transcript(id3, 1, at(5)),
    ];
    let first = [
        terminal(1, start, true, true),
        terminal(2, start, false, true),
    ];
    assert_eq!(folder.observe(&files, &first), [(1, id3.to_string())]);

    // One prints, but two files grow (a Claude outside Heatblast?): no guess.
    let files = [
        transcript(ID, 30, at(6)),
        transcript(ID2, 30, at(6)),
        transcript(id3, 1, at(5)),
    ];
    assert!(folder.observe(&files, &first).is_empty());
}

#[test]
fn a_transcript_older_than_the_process_is_not_its_own() {
    let start = SystemTime::now();
    let mut folder = ClaudeFolder::default();
    let old = start - Duration::from_secs(600);
    folder.observe::<u8>(&[transcript(ID, 5, old)], &[]);
    let grown = [transcript(ID, 9, old)];
    assert!(
        folder
            .observe(&grown, &[terminal(1, start, true, false)])
            .is_empty()
    );
}

fn rollout(home: &Path, when: jiff::Zoned, id: &str, cwd: &Path, parent: bool) -> PathBuf {
    let day = home
        .join("sessions")
        .join(when.strftime("%Y/%m/%d").to_string());
    fs::create_dir_all(&day).unwrap();
    let path = day.join(format!(
        "rollout-{}-{id}.jsonl",
        when.strftime("%Y-%m-%dT%H-%M-%S")
    ));
    let meta = serde_json::json!({
        "timestamp": when.timestamp().to_string(),
        "type": "session_meta",
        "payload": {
            "id": id,
            "timestamp": when.timestamp().to_string(),
            "cwd": cwd,
            "parent_thread_id": if parent { serde_json::json!("x") } else { serde_json::Value::Null },
        }
    });
    fs::write(&path, format!("{meta}\n{{}}\n")).unwrap();
    path
}

#[test]
fn codex_sessions_are_found_by_open_file_then_by_folder_and_time() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cwd = Path::new("/work/app");
    let started = SystemTime::now() - Duration::from_secs(30);
    let now = jiff::Zoned::now();

    // Nothing yet.
    assert_eq!(codex_session(home, cwd, started, &[], true), None);

    // One from before it started, one elsewhere, a subagent's, and its own.
    let before = now
        .checked_sub(jiff::SignedDuration::from_hours(2))
        .unwrap();
    let old = rollout(
        home,
        before,
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        cwd,
        false,
    );
    // Written to recently, but started before the process.
    fs::write(&old, fs::read(&old).unwrap()).unwrap();
    rollout(
        home,
        now.clone(),
        "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        Path::new("/elsewhere"),
        false,
    );
    rollout(
        home,
        now.clone(),
        "cccccccc-cccc-cccc-cccc-cccccccccccc",
        cwd,
        true,
    );
    rollout(home, now.clone(), ID2, cwd, false);
    assert_eq!(
        codex_session(home, cwd, started, &[], true).as_deref(),
        Some(ID2)
    );

    assert_eq!(codex_session(home, cwd, started, &[], false), None);
    rollout(home, now, ID, cwd, false);
    assert_eq!(codex_session(home, cwd, started, &[], true), None);
    // The file it has open wins.
    let open = [PathBuf::from("/dev/null"), old.clone()];
    assert_eq!(
        codex_session(home, cwd, started, &open, false).as_deref(),
        Some("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
    );
}

#[test]
fn opencode_picks_the_session_updated_in_its_folder_since_it_started() {
    let started = SystemTime::UNIX_EPOCH + Duration::from_millis(1_772_600_000_000);
    let json = br#"[
        {"id":"ses_new","updated":1772621020457,"directory":"/w/app"},
        {"id":"ses_other","updated":1772621029999,"directory":"/w/other"},
        {"id":"ses_older","updated":1772609632832,"directory":"/w/app"},
        {"id":"ses_before","updated":1772500000000,"directory":"/w/app"},
        {"id":"bad id","updated":1772629999999,"directory":"/w/app"}
    ]"#;
    assert_eq!(
        opencode_pick(json, Path::new("/w/app"), started).as_deref(),
        Some("ses_new")
    );
    let late = SystemTime::UNIX_EPOCH + Duration::from_millis(1_772_700_000_000);
    assert_eq!(opencode_pick(json, Path::new("/w/app"), late), None);
    assert_eq!(
        opencode_pick(b"not json", Path::new("/w/app"), started),
        None
    );
}

#[cfg(unix)]
#[test]
fn slow_programs_are_stopped() {
    let started = std::time::Instant::now();
    assert_eq!(
        run_with_timeout(
            Command::new("sh").args(["-c", "sleep 10"]),
            Duration::from_millis(200)
        ),
        None
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        run_with_timeout(
            Command::new("sh").args(["-c", "echo hi"]),
            Duration::from_secs(5)
        ),
        Some(b"hi\n".to_vec())
    );
    assert_eq!(
        run_with_timeout(
            Command::new("sh").args(["-c", "exit 3"]),
            Duration::from_secs(5)
        ),
        None
    );
}

/// Starts and quits the real agents, when installed, to check they're
/// recognised as they really run. It never sends a prompt.
///
/// ```sh
/// cargo test real_agents -- --ignored
/// ```
#[cfg(unix)]
#[test]
#[ignore]
fn real_agents_are_recognised() {
    use crate::terminal::foreground;
    for (name, args, want) in [
        ("claude", vec!["--resume", ID], Agent::Claude),
        ("codex", vec!["resume", ID], Agent::Codex),
        ("opencode", vec!["-s", "ses_abc123"], Agent::OpenCode),
    ] {
        let Ok(mut child) = Command::new(name)
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            eprintln!("{name} isn't installed");
            continue;
        };
        std::thread::sleep(Duration::from_millis(500));
        let process = foreground::process(child.id() as i32);
        let _ = child.kill();
        let _ = child.wait();
        let Some(process) = process else {
            eprintln!("{name} ended at once");
            continue;
        };
        let running = classify(
            &process.argv,
            process.exe.as_deref(),
            process.env("PATH").map(|p| p.as_os_str()),
        );
        assert_eq!(
            running.and_then(|r| r.agent()),
            Some(want),
            "{name}: {process:?}"
        );
    }
}

/// Stands in for an agent in tests: the test binary, linked under an
/// agent's name, runs this to wait like one.
#[test]
#[ignore]
fn sleeper_for_tests() {
    if std::env::var_os("HEATBLAST_SLEEPER").is_some() {
        std::thread::sleep(Duration::from_secs(30));
    }
}

#[test]
fn credentials_never_become_resume_commands() {
    for words in [
        ["tool", "--token=abc"],
        ["curl", "https://me:pw@host/path"],
        ["env", "AWS_SECRET_ACCESS_KEY=abc"],
    ] {
        assert!(line(&words).is_none());
        assert!(
            !Running::Command {
                line: words.join(" ")
            }
            .is_valid()
        );
    }
}

#[cfg(unix)]
#[test]
fn inherited_stdout_does_not_defeat_the_deadline() {
    let start = std::time::Instant::now();
    assert!(
        run_with_timeout(
            Command::new("sh").args(["-c", "sleep 8 & exit 0"]),
            Duration::from_millis(250)
        )
        .is_none()
    );
    assert!(start.elapsed() < Duration::from_secs(4));
}

#[test]
fn ordinary_flags_and_code_are_preserved_in_commands_and_history() {
    for text in [
        "python -u app.py",
        "git push -u origin main",
        "sort -u file",
        "git log --author=Sam",
        "pip install --user package",
        "let max_tokens = 4000;",
        "fn check_password(secret: &str) {}",
        "print password",
        "+    password: String,",
        "let secret: &str = value;",
        "tool --token",
        "daily_highs_count = 3",
        "ghp_short",
        "task-0123456789abcdefghij",
        "curl -s https://example.com | sort -u",
        "curl -s https://example.com; ls -u",
        "curl -s https://example.com && sort -u file",
        "curl -s https://example.org|sort -u file",
        "mysql -e 'SELECT 1;'&&tool -print",
    ] {
        assert!(!sensitive(text), "{text}");
        assert!(Running::Command { line: text.into() }.is_valid(), "{text}");
        assert_eq!(crate::terminal::snapshot::redact(text), text);
    }
}

#[test]
fn credential_flags_and_key_prefixes_are_filtered() {
    for text in [
        "mysql -pPASS",
        "curl -u name:pass",
        "tool --password 'with spaces'",
        "cmd --token=abc",
        "AWS_ACCESS_KEY_ID=AKIA1234567890123456",
        "AKIA1234567890123456",
        "glpat-example",
        "xoxp-example",
        "Authorization: Bearer value",
        "curl --user=user:pass",
        "curl -u name:pass | sort",
        "mysql -e 'SELECT 1;' -pExamplePass",
        "curl 'https://example.org/?a=1&' -u name:pass",
        r#"curl -d "a|" --user name:pass"#,
        r"curl https://example.org/\& -u name:pass",
        "curl 2>&1 -u name:pass",
        "echo ok|curl -u name:pass",
        "export TOKEN_VALUE ghs_0123456789abcdefghijABCDEFGHIJ012345",
        "ghu_0123456789abcdefghijABCDEFGHIJ012345",
        "key sk-0123456789abcdefABCD",
        "OPENAI=sk-0123456789abcdefABCD",
    ] {
        assert!(sensitive(text), "{text}");
        assert!(!Running::Command { line: text.into() }.is_valid(), "{text}");
        assert!(!crate::terminal::snapshot::redact(text).contains(text));
    }
}
