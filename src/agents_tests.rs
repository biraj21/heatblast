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
        home: None,
        program: None,
        interpreter: None,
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

/// As pnpm installs itself: what runs is a path with a version in it, which
/// an update removes. Only what was typed says it was by name.
#[test]
fn a_program_is_named_as_it_was_typed() {
    let path = "/Users/me/Library/pnpm/bin/../global/v11/8285/node_modules/pnpm/pnpm";
    let line = |argv: &[&str], typed: &str| {
        let argv = os(argv);
        let running = classify(&as_typed(&argv, typed), None, None).unwrap();
        shlex::split(&running.command_line().unwrap()).unwrap()
    };
    let ran = [path, "run", "dev", "a b"];
    for typed in ["pnpm run dev 'a b'", "  pnpm  run dev a\\ b "] {
        assert_eq!(line(&ran, typed), ["pnpm", "run", "dev", "a b"]);
    }
    let by_path = format!("{path} run dev 'a b'");
    for typed in [
        "",
        by_path.as_str(),
        // Another command, or not the whole of it.
        "pnpm run build 'a b'",
        "pnpm run dev",
        "pnpm run dev 'a b' c",
        "npm run dev 'a b'",
        "cd web && pnpm run dev 'a b'",
        "pnpm run dev 'a b",
    ] {
        assert_eq!(line(&ran, typed), ran, "{typed:?}");
    }
    assert_eq!(line(&["git", "pull"], "git pull"), ["git", "pull"]);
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
    // Started by a path, which is kept to start it the same way.
    let by = |running: Running, path: &str| match running {
        Running::Agent { program, .. } => assert_eq!(program.as_deref(), Some(path)),
        other => panic!("not an agent: {other:?}"),
    };
    let claude = run(&["node", "/opt/homebrew/bin/claude", "-r", ID]).unwrap();
    assert_eq!(claude.agent(), Some(Agent::Claude));
    by(claude, "/opt/homebrew/bin/claude");
    let codex = run(&[
        "node",
        "/x/node_modules/@openai/codex/bin/codex.js",
        "resume",
        ID,
    ])
    .unwrap();
    assert_eq!(codex.agent(), Some(Agent::Codex));
    by(codex, "/x/node_modules/@openai/codex/bin/codex.js");
    let opencode = run(&["bun", "/Users/me/.bun/bin/opencode"]).unwrap();
    assert_eq!(opencode.agent(), Some(Agent::OpenCode));
    by(opencode, "/Users/me/.bun/bin/opencode");
    let local = run(&["/Users/me/.local/bin/claude"]).unwrap();
    by(local, "/Users/me/.local/bin/claude");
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
    // A saved file can hold any id; the 8th byte here is inside a
    // character, which slicing would panic on.
    assert_eq!(
        agent(Agent::Claude, Some("日本語x"), &[]).label(),
        "Claude Code session 日本語x"
    );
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
    // One dash per UTF-16 unit, as Claude's JavaScript counts: `é` is
    // one, an emoji two.
    assert_eq!(
        claude_project_dir(home, Path::new("/Users/me/café🚀x")).unwrap(),
        home.join("projects/-Users-me-caf---x")
    );
    let h = Some(OsStr::new("/h"));
    assert_eq!(
        Agent::Claude.sessions_home(Some("/c"), h),
        Some(PathBuf::from("/c"))
    );
    assert_eq!(
        Agent::Claude.sessions_home(None, h),
        Some(PathBuf::from("/h/.claude"))
    );
    assert_eq!(
        Agent::Claude.sessions_home(Some(""), h),
        Some(PathBuf::from("/h/.claude"))
    );
    assert_eq!(
        Agent::Codex.sessions_home(None, h),
        Some(PathBuf::from("/h/.codex"))
    );
    assert_eq!(Agent::OpenCode.sessions_home(None, h), None);
}

// ---------- Where an agent keeps its sessions ----------

/// `claude` started as `CLAUDE_CONFIG_DIR=… claude`, the way an alias for a
/// second account runs it, in the folder `/work`. These paths are Unix's:
/// on Windows `/work` has no drive, so isn't absolute.
#[cfg(unix)]
fn with_env(words: &[&str], vars: &[(&str, &str)]) -> Running {
    run(words).unwrap().with_process(
        |name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| v.into()),
        || Some(PathBuf::from("/work")),
    )
}

#[test]
#[cfg(unix)]
fn an_agent_started_with_another_home_resumes_from_it() {
    let mine = with_env(
        &["claude", "--resume", ID],
        &[("CLAUDE_CONFIG_DIR", "/Users/me/.claude-mine")],
    );
    // Through `env`, so an alias named `claude` can't set it again.
    assert_eq!(
        mine.command_line().unwrap(),
        format!("env CLAUDE_CONFIG_DIR=/Users/me/.claude-mine claude --resume {ID}")
    );
    assert_eq!(
        mine.label(),
        format!("Claude Code (.claude-mine) session {}", &ID[..8])
    );

    let quoted = with_env(&["claude"], &[("CLAUDE_CONFIG_DIR", "/srv/my claude")]);
    assert_eq!(
        quoted.command_line().unwrap(),
        "env CLAUDE_CONFIG_DIR='/srv/my claude' claude --resume"
    );
    // A relative folder is the agent's folder's: Codex takes it that way.
    let codex = with_env(&["codex", "resume", ID], &[("CODEX_HOME", "./profile")]);
    assert_eq!(
        codex.command_line().unwrap(),
        format!("env CODEX_HOME=/work/profile codex resume {ID}")
    );
    let unknown = run(&["codex"])
        .unwrap()
        .with_process(|_| Some("profile".into()), || None);
    assert_eq!(unknown, agent(Agent::Codex, None, &[]));
    // Asked for only when needed.
    let absolute = run(&["codex"])
        .unwrap()
        .with_process(|_| Some("/srv/codex".into()), || panic!("not needed"));
    assert_eq!(
        absolute.command_line().unwrap(),
        "env CODEX_HOME=/srv/codex codex resume"
    );

    // Not moved: typed as before, and saved as before.
    let plain = with_env(&["claude", "--resume", ID], &[("CODEX_HOME", "/x")]);
    assert_eq!(plain, agent(Agent::Claude, Some(ID), &[]));
    assert_eq!(
        serde_json::to_string(&plain).unwrap(),
        format!(r#"{{"kind":"agent","agent":"claude","session":"{ID}","flags":[]}}"#)
    );
    // OpenCode has no such variable; a plain command keeps none.
    assert_eq!(
        with_env(&["opencode"], &[("CLAUDE_CONFIG_DIR", "/c")]),
        agent(Agent::OpenCode, None, &[])
    );
    assert_eq!(
        with_env(&["ls"], &[("CLAUDE_CONFIG_DIR", "/c")]),
        run(&["ls"]).unwrap()
    );
}

#[test]
#[cfg(unix)]
fn a_path_is_typed_absolute_and_quoted() {
    assert_eq!(
        path_word("/Users/me/.claude-mine").unwrap(),
        "/Users/me/.claude-mine"
    );
    assert_eq!(path_word("/Users/me/a b").unwrap(), "'/Users/me/a b'");
    assert_eq!(path_word("/a$(rm -rf ~)").unwrap(), "'/a$(rm -rf ~)'");
    assert_eq!(path_word("relative"), None);
    assert_eq!(path_word("/a\x1b"), None);
    assert_eq!(
        absolute_path("../p", Some(Path::new("/work/x"))).as_deref(),
        Some("/work/x/../p")
    );
    assert_eq!(absolute_path("/a/./b//c", None).as_deref(), Some("/a/b/c"));
}

/// An agent an alias starts by its path comes back by that path, if it's
/// still a program; a version's own binary comes back by its name.
#[test]
#[cfg(unix)]
fn an_agent_started_by_its_path_comes_back_by_it() {
    let dir = tempfile::tempdir().unwrap();
    let tools = dir.path().join("tools");
    script(&tools.join("claude"), "#!/bin/sh\n");
    let claude = tools.join("claude");
    let claude = claude.to_str().unwrap();
    let by_path = with_env(&[claude, "--resume", ID], &[("CLAUDE_CONFIG_DIR", "/mine")]);
    assert_eq!(
        by_path.command_line().unwrap(),
        format!("env CLAUDE_CONFIG_DIR=/mine {claude} --resume {ID}")
    );
    // Relative, from the agent's folder.
    let relative = run(&["./tools/claude"])
        .unwrap()
        .with_process(|_| None, || Some(dir.path().to_path_buf()));
    assert_eq!(
        relative.command_line().unwrap(),
        format!("{claude} --resume")
    );

    // Gone, or not a program: by its name.
    let gone = dir.path().join("gone/claude");
    let gone = with_env(&[gone.to_str().unwrap()], &[]);
    assert_eq!(gone.command_line().unwrap(), "claude --resume");
    fs::write(dir.path().join("codex"), "").unwrap();
    let plain_file = dir.path().join("codex");
    let plain_file = with_env(&[plain_file.to_str().unwrap()], &[]);
    assert_eq!(plain_file.command_line().unwrap(), "codex resume");
    // Its own installer's versioned binary is removed by an update.
    let versions = dir.path().join(".local/share/claude/versions");
    script(&versions.join("2.1.353"), "#!/bin/sh\n");
    let exe = versions.join("2.1.353");
    let versioned = classify(&os(&[exe.to_str().unwrap()]), Some(&exe), None)
        .unwrap()
        .with_process(|_| None, || None);
    assert_eq!(versioned.command_line().unwrap(), "claude --resume");

    // A saved path is typed only if it names this agent.
    let saved = |program: &str| -> Running {
        serde_json::from_str(&format!(
            r#"{{"kind":"agent","agent":"claude","program":{}}}"#,
            serde_json::to_string(program).unwrap()
        ))
        .unwrap()
    };
    assert!(saved("/opt/claude").is_valid());
    assert!(saved("/opt/my tools/claude").is_valid());
    assert!(!saved("/bin/sh").is_valid());
    assert!(!saved("claude").is_valid());
    assert!(!saved("/opt/codex").is_valid());
}

/// The line as typed runs the same agent with the same folder as the
/// alias did: even where an alias or function named `claude` sets the
/// variable itself, and for an agent an alias started from outside `PATH`.
#[test]
#[cfg(unix)]
fn the_typed_line_runs_what_the_alias_ran() {
    let dir = tempfile::tempdir().unwrap();
    // Each says which it is and the folder it was given.
    let report = |which: &str| format!("#!/bin/sh\necho {which} \"$CLAUDE_CONFIG_DIR\"\n");
    let on_path = dir.path().join("bin");
    script(&on_path.join("claude"), &report("on-path"));
    let outside = dir.path().join("tools/claude");
    script(&outside, &report("outside"));
    let outside = outside.to_str().unwrap();
    let cases = [
        (
            "alias claude='CLAUDE_CONFIG_DIR=/work claude'",
            with_env(&["claude"], &[("CLAUDE_CONFIG_DIR", "/mine")]),
            "on-path /mine\n",
        ),
        (
            "true",
            with_env(&[outside], &[("CLAUDE_CONFIG_DIR", "/mine")]),
            "outside /mine\n",
        ),
    ];
    for (alias, running, ran) in cases {
        let line = running.command_line().unwrap();
        for shell in ["/bin/zsh", "/bin/bash"] {
            if !Path::new(shell).exists() {
                continue;
            }
            let setup = format!("shopt -s expand_aliases 2>/dev/null; {alias}");
            let out = Command::new(shell)
                // `eval`, so the alias is defined before zsh reads the line.
                .args([
                    "-c",
                    &format!("{setup}\neval {}", shlex::try_quote(&line).unwrap()),
                ])
                // A user's startup file can put the real claude ahead of the test script.
                .env("ZDOTDIR", dir.path())
                .env_remove("BASH_ENV")
                .env("PATH", format!("{}:/usr/bin:/bin", on_path.display()))
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                ran,
                "{shell}: {line}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

#[test]
#[cfg(unix)]
fn a_saved_home_is_checked_before_it_is_typed() {
    let saved = |agent: &str, home: &str| -> Running {
        serde_json::from_str(&format!(
            r#"{{"kind":"agent","agent":"{agent}","home":{}}}"#,
            serde_json::to_string(home).unwrap()
        ))
        .unwrap()
    };
    assert!(saved("claude", "/c").is_valid());
    assert!(!saved("claude", "c").is_valid());
    assert!(!saved("claude", "/c\r\nrm -rf ~").is_valid());
    assert!(!saved("opencode", "/c").is_valid());
    assert_eq!(
        saved("claude", "/a;b").command_line().unwrap(),
        "env CLAUDE_CONFIG_DIR='/a;b' claude --resume"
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

fn terminal(
    key: u8,
    started: SystemTime,
    printed: bool,
    session: Option<&str>,
) -> ClaudeTerminal<u8> {
    ClaudeTerminal {
        key,
        started,
        printed,
        session: session.map(str::to_string),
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
        folder.observe(&files, &[terminal(1, start, false, None)]),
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
            .observe(&files, &[terminal(1, start, false, None)])
            .is_empty()
    );
    let grown = [
        transcript(ID2, 10, start + Duration::from_secs(5)),
        transcript(ID, 50, start + Duration::from_secs(20)),
    ];
    assert_eq!(
        folder.observe(&grown, &[terminal(1, start, true, None)]),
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
        terminal(1, start, false, None),
        terminal(2, start, false, None),
    ];
    assert!(folder.observe(&files, &quiet).is_empty());

    // Both print while both files grow: no telling which is which.
    let files = [transcript(ID, 9, at(3)), transcript(ID2, 9, at(3))];
    let both = [
        terminal(1, start, true, None),
        terminal(2, start, true, None),
    ];
    assert!(folder.observe(&files, &both).is_empty());

    // Only the second prints, and only one file grows: that's its file.
    let files = [transcript(ID, 9, at(3)), transcript(ID2, 20, at(4))];
    let second = [
        terminal(1, start, false, None),
        terminal(2, start, true, None),
    ];
    assert_eq!(folder.observe(&files, &second), [(2, ID2.to_string())]);

    // `/clear` in the first: a new file appears as only it prints, and
    // grows again as it prints later. Once could be another Claude's.
    let id3 = "11111111-2222-3333-4444-555555555555";
    let files = [
        transcript(ID, 9, at(3)),
        transcript(ID2, 20, at(4)),
        transcript(id3, 1, at(5)),
    ];
    let first = [
        terminal(1, start, true, Some(ID)),
        terminal(2, start, false, Some(ID2)),
    ];
    assert!(folder.observe(&files, &first).is_empty());
    let files = [
        transcript(ID, 9, at(3)),
        transcript(ID2, 20, at(4)),
        transcript(id3, 7, at(6)),
    ];
    assert_eq!(folder.observe(&files, &first), [(1, id3.to_string())]);

    // One prints, but two files grow (a Claude outside Heatblast?): no guess.
    let first = [
        terminal(1, start, true, Some(id3)),
        terminal(2, start, false, Some(ID2)),
    ];
    let files = [
        transcript(ID, 30, at(7)),
        transcript(ID2, 30, at(7)),
        transcript(id3, 7, at(6)),
    ];
    assert!(folder.observe(&files, &first).is_empty());
}

#[test]
fn a_transcript_older_than_the_process_is_not_its_own() {
    let start = SystemTime::now();
    let mut folder = ClaudeFolder::<u8>::default();
    let old = start - Duration::from_secs(600);
    folder.observe(&[transcript(ID, 5, old)], &[]);
    let grown = [transcript(ID, 9, old)];
    assert!(
        folder
            .observe(&grown, &[terminal(1, start, true, None)])
            .is_empty()
    );
}

/// Terminal 1's Claude waits on a long reply: its spinner prints but its
/// file doesn't grow, while another Claude in the folder (the VS Code
/// extension, `claude -p` from a hook) writes its own. That isn't a switch.
#[test]
fn a_known_session_is_not_given_away_to_a_file_growing_elsewhere() {
    let start = SystemTime::now() - Duration::from_secs(100);
    let at = |s| start + Duration::from_secs(s);
    let mut folder = ClaudeFolder::default();
    let waiting = [terminal(1, start, true, Some(ID))];
    let quiet = [terminal(1, start, false, Some(ID))];
    folder.observe(&[transcript(ID, 5, at(1))], &waiting);
    let other = "11111111-2222-3333-4444-555555555555";
    let files = [transcript(ID, 5, at(1)), transcript(other, 3, at(2))];
    assert!(folder.observe(&files, &waiting).is_empty());
    // Its reply lands: its own file grows, so the other was never its.
    let files = [transcript(ID, 9, at(3)), transcript(other, 3, at(2))];
    assert!(folder.observe(&files, &waiting).is_empty());
    let files = [transcript(ID, 9, at(3)), transcript(other, 6, at(4))];
    assert!(folder.observe(&files, &waiting).is_empty());
    // The other grows while this terminal is quiet: someone else's.
    let files = [transcript(ID, 9, at(3)), transcript(other, 8, at(5))];
    assert!(folder.observe(&files, &quiet).is_empty());
    let files = [transcript(ID, 9, at(3)), transcript(other, 10, at(6))];
    assert!(folder.observe(&files, &waiting).is_empty());
}

/// A real switch, `/clear` and a short exchange, may grow the new file
/// only once per reply, with quiet looks between: it still counts.
#[test]
fn a_new_session_in_a_terminal_is_taken_on_its_second_growth() {
    let start = SystemTime::now() - Duration::from_secs(100);
    let at = |s| start + Duration::from_secs(s);
    let mut folder = ClaudeFolder::default();
    let printing = [terminal(1, start, true, Some(ID))];
    let quiet = [terminal(1, start, false, Some(ID))];
    folder.observe(&[transcript(ID, 5, at(1))], &quiet);
    let new = "11111111-2222-3333-4444-555555555555";
    let files = [transcript(ID, 5, at(1)), transcript(new, 3, at(2))];
    assert!(folder.observe(&files, &printing).is_empty());
    assert!(folder.observe(&files, &quiet).is_empty());
    assert!(folder.observe(&files, &quiet).is_empty());
    let files = [transcript(ID, 5, at(1)), transcript(new, 9, at(3))];
    assert_eq!(folder.observe(&files, &printing), [(1, new.to_string())]);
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
    // The command itself exited, so what it printed (nothing) is its answer.
    assert_eq!(
        run_with_timeout(
            Command::new("sh").args(["-c", "sleep 8 & exit 0"]),
            Duration::from_millis(250)
        ),
        Some(Vec::new())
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

/// An agent an interpreter ran comes back behind it: a script without a
/// `#!` line, which runs only through it, still runs the same way. The
/// shell would run such a file by itself as a shell script, so each says
/// which way it ran. The interpreter is typed by where the agent's `PATH`
/// found it, so the restored shell needn't have it on its own.
#[test]
#[cfg(unix)]
fn an_agent_started_by_an_interpreter_comes_back_behind_it() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    script(&bin.join("node"), "#!/bin/sh\necho node \"$@\"\n");
    let node = bin.join("node");
    let node = node.to_str().unwrap();
    let codex = dir.path().join("tools/codex.js");
    script(&codex, "echo by itself\n");
    let codex = codex.to_str().unwrap();
    let agent_path = format!("{}:/usr/bin:/bin", bin.display());
    let running = run(&["node", codex, "resume", ID2]).unwrap().with_process(
        |name| (name == "PATH").then(|| agent_path.clone().into()),
        || None,
    );
    let line = running.clone().rechecked().command_line().unwrap();
    assert_eq!(line, format!("{node} {codex} resume {ID2}"));
    for shell in ["/bin/zsh", "/bin/bash"] {
        if !Path::new(shell).exists() {
            continue;
        }
        // Not on the restored shell's `PATH`.
        let out = Command::new(shell)
            .args(["-c", &line])
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("node {codex} resume {ID2}\n"),
            "{shell}: {line}"
        );
    }

    // Not on the agent's `PATH` either, or saved by its name alone: by the
    // agent's name, since nothing says the restored shell has it.
    let unfound = run(&["node", codex]).unwrap().with_process(
        |name| (name == "PATH").then(|| "/usr/bin:/bin".into()),
        || None,
    );
    assert_eq!(unfound.command_line().unwrap(), "codex resume");
    let unknown = run(&["node", codex])
        .unwrap()
        .with_process(|_| None, || None);
    assert_eq!(unknown.command_line().unwrap(), "codex resume");
    let by_name: Running = serde_json::from_str(&format!(
        r#"{{"kind":"agent","agent":"codex","interpreter":"node","program":{}}}"#,
        serde_json::to_string(codex).unwrap()
    ))
    .unwrap();
    assert_eq!(by_name.rechecked().command_line().unwrap(), "codex resume");

    // By the interpreter's path, if it was started by one; a script in the
    // agent's folder by its absolute path. Not executable is fine: the
    // interpreter only reads it.
    fs::write(dir.path().join("claude.js"), "").unwrap();
    let relative = run(&[node, "claude.js"])
        .unwrap()
        .with_process(|_| None, || Some(dir.path().to_path_buf()));
    assert_eq!(
        relative.command_line().unwrap(),
        format!("{node} {} --resume", dir.path().join("claude.js").display())
    );

    // A script whose `#!` line names it runs by itself, as it was typed.
    let opencode = bin.join("opencode");
    script(&opencode, "#!/usr/bin/env node\n");
    let argv = os(&["node", opencode.to_str().unwrap()]);
    let by_name = classify(&argv, None, Some(bin.as_os_str()))
        .unwrap()
        .with_process(|_| None, || None);
    assert_eq!(by_name.command_line().unwrap(), "opencode");

    // Its script gone: by the agent's name.
    let gone = run(&["node", "/gone/codex.js"])
        .unwrap()
        .with_process(|_| None, || None);
    assert_eq!(gone.command_line().unwrap(), "codex resume");

    // A saved interpreter is typed only if it's one, and only in front of
    // its script.
    let saved = |interpreter: &str, program: Option<&str>| -> Running {
        let mut json = format!(
            r#"{{"kind":"agent","agent":"codex","interpreter":{}"#,
            serde_json::to_string(interpreter).unwrap()
        );
        if let Some(program) = program {
            json.push_str(&format!(
                r#","program":{}"#,
                serde_json::to_string(program).unwrap()
            ));
        }
        serde_json::from_str(&(json + "}")).unwrap()
    };
    assert!(saved("node", Some("/x/codex.js")).is_valid());
    assert!(saved("/opt/bun", Some("/x/codex.js")).is_valid());
    assert!(!saved("node", None).is_valid());
    assert!(!saved("python", Some("/x/codex.js")).is_valid());
    assert!(!saved("/bin/sh", Some("/x/codex.js")).is_valid());
    assert!(!saved("bin/node", Some("/x/codex.js")).is_valid());
    assert!(!saved("node;rm", Some("/x/codex.js")).is_valid());
}

/// A path that ran when it was saved but is gone when the terminal is
/// restored, as after an update, gives way to the agent's name.
#[test]
#[cfg(unix)]
fn a_saved_path_that_no_longer_runs_gives_way_to_the_name() {
    let dir = tempfile::tempdir().unwrap();
    let claude = dir.path().join("claude");
    script(&claude, "#!/bin/sh\n");
    let saved = with_env(&[claude.to_str().unwrap(), "--resume", ID], &[]);
    assert_eq!(
        saved.clone().rechecked().command_line().unwrap(),
        format!("{} --resume {ID}", claude.display())
    );
    fs::remove_file(&claude).unwrap();
    assert_eq!(
        saved.rechecked().command_line().unwrap(),
        format!("claude --resume {ID}")
    );

    // Its script, or the interpreter it was started by.
    let node = dir.path().join("node");
    script(&node, "#!/bin/sh\n");
    let codex = dir.path().join("codex.js");
    fs::write(&codex, "").unwrap();
    let saved = run(&[node.to_str().unwrap(), codex.to_str().unwrap()])
        .unwrap()
        .with_process(|_| None, || None);
    assert!(
        saved
            .clone()
            .rechecked()
            .command_line()
            .unwrap()
            .starts_with(node.to_str().unwrap())
    );
    fs::remove_file(&node).unwrap();
    assert_eq!(
        saved.clone().rechecked().command_line().unwrap(),
        "codex resume"
    );
    script(&node, "#!/bin/sh\n");
    fs::remove_file(&codex).unwrap();
    assert_eq!(saved.rechecked().command_line().unwrap(), "codex resume");
}

/// A relative folder on the agent's `PATH` is where the shell that started
/// it looked first, from the folder it ran in: the interpreter saved is the
/// one the shell ran.
#[test]
#[cfg(unix)]
fn an_interpreter_on_a_relative_path_folder_is_the_one_that_ran() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    script(&work.join("rel/node"), "#!/bin/sh\necho rel\n");
    script(&work.join("node"), "#!/bin/sh\necho here\n");
    let abs = dir.path().join("abs");
    script(&abs.join("node"), "#!/bin/sh\necho abs\n");
    let codex = dir.path().join("codex.js");
    fs::write(&codex, "").unwrap();
    let codex = codex.to_str().unwrap();
    let saved = |path: &str, folder: Option<&Path>| {
        run(&["node", codex])
            .unwrap()
            .with_process(
                |name| (name == "PATH").then(|| path.into()),
                || folder.map(Path::to_path_buf),
            )
            .rechecked()
            .command_line()
            .unwrap()
    };
    for (path, ran) in [
        (format!("rel:{}", abs.display()), "rel"),
        // An empty entry is the folder itself.
        (format!(":{}", abs.display()), "here"),
        (format!("missing:{}", abs.display()), "abs"),
    ] {
        let line = saved(&path, Some(&work));
        let node = shlex::split(&line).unwrap().remove(0);
        for shell in ["/bin/zsh", "/bin/bash"] {
            if !Path::new(shell).exists() {
                continue;
            }
            let run = |command: &str| {
                let out = Command::new(shell)
                    .args(["-c", command])
                    .current_dir(&work)
                    .env("PATH", format!("{path}:/usr/bin:/bin"))
                    .output()
                    .unwrap();
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            assert_eq!(run("node"), format!("{ran}\n"), "{shell}: PATH={path}");
            assert_eq!(
                run(&shlex::try_quote(&node).unwrap()),
                format!("{ran}\n"),
                "{shell}: {line}"
            );
        }
    }
    // Its folder unknown: which ran can't be told, so by the agent's name.
    assert_eq!(
        saved(&format!("rel:{}", abs.display()), None),
        "codex resume"
    );
}

/// A launcher runs its program by a path nobody typed, so what's shown has
/// only its name. What's typed back keeps the path, which is sure to run.
#[test]
fn a_program_is_shown_without_its_folder() {
    for (line, shown) in [
        (
            "/Users/me/Library/pnpm/bin/../global/v11/8285/node_modules/pnpm/pnpm run dev",
            "pnpm run dev",
        ),
        (
            "/Applications/Xcode.app/Contents/Developer/usr/bin/git pull",
            "git pull",
        ),
        (
            "'/Users/me/My Tools/serve' --port 3000",
            "serve --port 3000",
        ),
        ("git pull", "git pull"),
        ("./dev.sh", "./dev.sh"),
        ("vim /Users/me/notes.md", "vim /Users/me/notes.md"),
    ] {
        let running = Running::Command { line: line.into() };
        assert_eq!(running.label(), shown);
        assert_eq!(running.command_line().as_deref(), Some(line));
    }
}
