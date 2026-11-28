use crate::repos::test_file::ExpectedLineExt;
use crate::test_utils::fixture_path;
use chrono::{DateTime, Utc};
use git_ai::commands::checkpoint_agent::presets::{ParsedHookEvent, resolve_preset};
use git_ai::metrics::db::MetricsDatabase;
use git_ai::streams::agent::get_agent;
use git_ai::streams::watermark::TimestampWatermark;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn with_kilo_storage<T>(run: impl FnOnce(&std::path::Path) -> T) -> T {
    let storage = tempfile::tempdir().unwrap();
    fs::copy(
        fixture_path("opencode-sqlite/opencode.db"),
        storage.path().join("kilo.db"),
    )
    .unwrap();

    let previous = std::env::var_os("GIT_AI_KILO_STORAGE_PATH");
    unsafe {
        std::env::set_var("GIT_AI_KILO_STORAGE_PATH", storage.path());
    }
    let result = run(storage.path());
    unsafe {
        match previous {
            Some(value) => std::env::set_var("GIT_AI_KILO_STORAGE_PATH", value),
            None => std::env::remove_var("GIT_AI_KILO_STORAGE_PATH"),
        }
    }
    result
}

#[test]
#[serial_test::serial]
fn test_kilo_preset_uses_kilo_identity_and_sqlite_transcript() {
    with_kilo_storage(|storage| {
        let input = json!({
            "hook_event_name": "PostToolUse",
            "session_id": "test-session-123",
            "cwd": "/Users/test/project",
            "tool_name": "edit",
            "tool_use_id": "call-sql-001",
            "tool_input": {"filePath": "/Users/test/project/index.ts"},
            "platform": "vscode",
            "editor_name": "Visual Studio Code"
        })
        .to_string();

        let events = resolve_preset("kilo")
            .unwrap()
            .parse(&input, "t_test")
            .unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            ParsedHookEvent::PostFileEdit(event) => {
                assert_eq!(event.context.agent_id.tool, "kilo");
                assert_eq!(event.context.agent_id.model, "gpt-5");
                assert_eq!(event.context.external_session_id, "test-session-123");
                assert_eq!(event.context.cwd, PathBuf::from("/Users/test/project"));
                assert_eq!(
                    event.context.metadata.get("platform").map(String::as_str),
                    Some("vscode")
                );
                assert_eq!(
                    event
                        .context
                        .metadata
                        .get("editor_name")
                        .map(String::as_str),
                    Some("Visual Studio Code")
                );
                let stream = event
                    .stream_source
                    .as_ref()
                    .expect("Kilo transcript source");
                assert_eq!(stream.path, storage.join("kilo.db"));
                assert_eq!(
                    stream.external_parent_session_id.as_deref(),
                    Some("parent-session-456")
                );
                assert_eq!(stream.external_session_id, "test-session-123");
            }
            _ => panic!("Expected PostFileEdit"),
        }
    });
}

#[test]
#[serial_test::serial]
fn test_kilo_preset_projects_all_supported_client_channels() {
    with_kilo_storage(|_| {
        for (platform, client, editor_name) in [
            ("vscode", "vscode", Some("Visual Studio Code")),
            ("jetbrains", "jetbrains", Some("IntelliJ IDEA")),
            ("cli", "cli", None),
        ] {
            let input = json!({
                "hook_event_name": "PostToolUse",
                "session_id": "test-session-123",
                "cwd": "/Users/test/project",
                "tool_name": "edit",
                "tool_use_id": format!("call-{platform}"),
                "tool_input": {"filePath": "/Users/test/project/index.ts"},
                "platform": platform,
                "client": client,
                "editor_name": editor_name
            })
            .to_string();

            let events = resolve_preset("kilo")
                .unwrap()
                .parse(&input, "t_channel")
                .unwrap();
            let ParsedHookEvent::PostFileEdit(event) = &events[0] else {
                panic!("Expected PostFileEdit");
            };
            assert_eq!(event.context.metadata["platform"], platform);
            assert_eq!(event.context.metadata["client"], client);
            assert_eq!(
                event
                    .context
                    .metadata
                    .get("editor_name")
                    .map(String::as_str),
                editor_name
            );
        }
    });
}

#[test]
fn test_kilo_stream_alias_reads_kilo_sqlite_without_losing_raw_events() {
    let fixture = fixture_path("opencode-sqlite/opencode.db");
    let agent = get_agent("kilo").expect("Kilo stream agent must be registered");
    let result = agent
        .read_incremental(
            &fixture,
            Box::new(TimestampWatermark::new(DateTime::<Utc>::UNIX_EPOCH)),
            "test-session-123",
        )
        .unwrap();

    assert!(!result.events.is_empty());
    assert!(result.events.iter().all(|event| {
        event
            .pointer("/message/session_id")
            .and_then(|value| value.as_str())
            == Some("test-session-123")
    }));
}

#[test]
#[serial_test::serial]
fn test_kilo_e2e_checkpoint_and_commit_marks_ai_authorship() {
    use crate::repos::test_repo::TestRepo;

    with_kilo_storage(|_| {
        let mut repo = TestRepo::new();
        repo.patch_git_ai_config(|patch| {
            patch.exclude_prompts_in_repositories = Some(vec![]);
        });

        let repo_root = repo.canonical_path();
        let file_path = repo_root.join("index.ts");
        fs::write(&file_path, "// initial\n").unwrap();
        repo.stage_all_and_commit("Initial commit").unwrap();

        let pre = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "test-session-123",
            "cwd": repo_root,
            "tool_name": "edit",
            "tool_use_id": "call-sql-001",
            "tool_input": {"filePath": file_path}
        })
        .to_string();
        repo.git_ai(&[
            "checkpoint",
            "kilo",
            "--strict-errors",
            "--hook-input",
            &pre,
        ])
        .unwrap();

        fs::write(&file_path, "// initial\n// Kilo AI edit\n").unwrap();

        let post = json!({
            "hook_event_name": "PostToolUse",
            "session_id": "test-session-123",
            "cwd": repo_root,
            "tool_name": "edit",
            "tool_use_id": "call-sql-001",
            "tool_input": {"filePath": file_path}
        })
        .to_string();
        repo.git_ai(&[
            "checkpoint",
            "kilo",
            "--strict-errors",
            "--hook-input",
            &post,
        ])
        .unwrap();

        let commit = repo.stage_all_and_commit("Add Kilo AI line").unwrap();
        let session = commit
            .authorship_log
            .metadata
            .sessions
            .values()
            .next()
            .expect("Kilo session record");
        assert_eq!(session.agent_id.tool, "kilo");
        assert_eq!(session.agent_id.model, "gpt-5");

        let mut committed = repo.filename("index.ts");
        committed.assert_committed_lines(crate::lines!["// initial", "// Kilo AI edit".ai()]);
    });
}

#[test]
#[serial_test::serial]
fn strict_kilo_hooks_report_admission_and_application_failures() {
    use crate::repos::test_repo::TestRepo;

    with_kilo_storage(|storage| {
        let db_path = storage.join("metrics.db");
        MetricsDatabase::open_at_path(&db_path).unwrap();
        let repo = TestRepo::new_with_daemon_env(&[(
            "GIT_AI_TEST_METRICS_DB_PATH",
            db_path.to_str().unwrap(),
        )]);
        let file = repo.canonical_path().join("target.ts");
        fs::write(&file, "original\n").unwrap();
        repo.stage_all_and_commit("initial").unwrap();
        fs::write(&file, "changed before the agent\n").unwrap();

        let run_hook = |event: &str, call: &str| {
            let input = json!({
                "hook_event_name": event,
                "session_id": "test-session-123",
                "cwd": repo.canonical_path(),
                "tool_name": "edit",
                "tool_use_id": call,
                "tool_input": {"filePath": file}
            })
            .to_string();
            repo.git_ai_without_pre_sync_for_test(&[
                "checkpoint",
                "kilo",
                "--strict-errors",
                "--hook-input",
                &input,
            ])
        };
        let error = run_hook("PostToolUse", "missing-pre")
            .expect_err("the daemon rejected this post before it could enter the FIFO");
        assert!(error.contains("no admitted pre checkpoint"), "{error}");

        run_hook("PreToolUse", "good-edit").unwrap();
        fs::write(&file, "changed before the agent\none Kilo line\n").unwrap();
        run_hook("PostToolUse", "good-edit").unwrap();
        let conn = git_ai::sqlite::open_with_memory_limits(&db_path).unwrap();
        let completed: i64 = conn.query_row(
            "SELECT count(*) FROM deferred_checkpoint_jobs WHERE external_tool_use_id='good-edit'
             AND state='done' AND working_log_applied=1
             AND (phase='pre' OR (phase='post' AND json_array_length(metric_ids_json)>0))",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(
            completed, 2,
            "both effects must be durable on return, before any sync"
        );

        // A real working-log read failure poisons the FIFO head. A second tool
        // must see the cause before editing, without adding another unusable pre.
        let initial = repo.current_working_logs().dir.join("INITIAL");
        fs::write(&initial, "broken baseline").unwrap();
        let error = run_hook("PreToolUse", "broken-pre")
            .expect_err("an admitted but unapplied pre must fail");
        assert!(error.contains("INITIAL"), "{error}");
        let error = run_hook("PreToolUse", "new-pre")
            .expect_err("the next pre must surface the existing evidence block");
        let (key, blocked, applied): (String, bool, bool) = conn.query_row(
            "SELECT job_key, blocked_evidence, working_log_applied FROM deferred_checkpoint_jobs
             WHERE external_tool_use_id='broken-pre'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert!(blocked && !applied);
        assert!(error.contains(&key) && error.contains("INITIAL"), "{error}");
        let new_rows: i64 = conn.query_row(
            "SELECT count(*) FROM deferred_checkpoint_jobs WHERE external_tool_use_id='new-pre'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(new_rows, 0);
        assert_eq!(fs::read_to_string(&initial).unwrap(), "broken baseline");

        // Advance the real Git ref without repairing or deleting the damaged
        // evidence. The next pre/post use a separate working log in this checkout.
        repo.git_without_test_sync_for_test(&["commit", "-am", "advance HEAD"], &[])
            .unwrap();
        run_hook("PreToolUse", "call-sql-001").expect("an independent baseline must continue");
        fs::write(
            &file,
            "changed before the agent\none Kilo line\nnew AI line\n",
        )
        .unwrap();
        run_hook("PostToolUse", "call-sql-001").unwrap();
        let recovered: i64 = conn.query_row(
            "SELECT count(*) FROM deferred_checkpoint_jobs WHERE external_tool_use_id='call-sql-001'
             AND state='done' AND working_log_applied=1
             AND (phase='pre' OR (phase='post' AND json_array_length(metric_ids_json)>0))",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(recovered, 2);
        let raw: String = conn.query_row(
            "SELECT m.event_json FROM deferred_checkpoint_jobs j, json_each(j.metric_ids_json) ids
             JOIN metrics m ON m.id=ids.value WHERE j.phase='post' AND j.external_tool_use_id='call-sql-001'
             AND m.event_kind=4", [], |row| row.get(0),
        ).unwrap();
        let metric: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(metric["v"]["1"], "ai_agent");
        assert_eq!(metric["v"]["3"], 1);
        assert_eq!(metric["a"]["20"], "kilo");
        assert_eq!(metric["a"]["21"], "gpt-5");
        let head = repo
            .git_without_test_sync_for_test(&["rev-parse", "HEAD"], &[])
            .unwrap();
        assert_eq!(metric["a"]["4"], head.trim());
        let preserved: bool = conn
            .query_row(
                "SELECT blocked_evidence=1 AND state='pending' AND length(request_json)>0
             FROM deferred_checkpoint_jobs WHERE job_key=?1",
                [&key],
                |row| row.get(0),
            )
            .unwrap();
        assert!(preserved);

        repo.git_without_test_sync_for_test(
            &["commit", "-am", "new edit after historical block"],
            &[],
        )
        .unwrap();
        let commit = repo
            .git_without_test_sync_for_test(&["rev-parse", "HEAD"], &[])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let stats = repo
                .git_ai_command_without_pre_sync_for_test(&["stats", commit.trim(), "--json"], &[])
                .output()
                .unwrap();
            let stats: serde_json::Value = serde_json::from_slice(&stats.stdout).unwrap();
            if stats["ai_additions"] == 1 {
                assert_eq!(stats["unknown_additions"], 0);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "new commit never acquired its AI attribution: {stats}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

#[test]
#[serial_test::serial]
fn kilo_rejected_edit_survives_unrelated_partial_and_amended_commits() {
    use crate::repos::test_repo::TestRepo;
    with_kilo_storage(|storage| {
        let db = storage.join("rejected-metrics.db");
        let env = [("GIT_AI_TEST_METRICS_DB_PATH", db.to_str().unwrap())];
        let mut repo = TestRepo::new_with_daemon_env(&env);
        let root = repo.canonical_path();
        let target = root.join("affected.txt");
        fs::write(&target, "base\n").unwrap();
        repo.stage_all_and_commit("base").unwrap();
        let send = |repo: &TestRepo, event: &str, call: &str| {
            let payload =
                json!({"hook_event_name":event,"session_id":"test-session-123","tool_use_id":call,
                "cwd":root,"tool_name":"edit","tool_input":{"filePath":target}})
                .to_string();
            repo.git_ai_without_pre_sync_for_test(&[
                "checkpoint",
                "kilo",
                "--strict-errors",
                "--hook-input",
                &payload,
            ])
        };
        send(&repo, "PreToolUse", "seed").unwrap();
        send(&repo, "PostToolUse", "seed").unwrap();
        repo.sync_daemon_force();
        let conn = git_ai::sqlite::open_with_memory_limits(&db).unwrap();
        // Older versions retained the blocked job but had no commit-side call row.
        conn.execute("INSERT INTO deferred_checkpoint_jobs(job_key,repo_identity,repository_workdir,integration,
          external_session_id,external_tool_use_id,phase,ordering_base,request_shape_sha256,request_evidence_sha256,
          request_json,metrics_context_json,observed_at_ms,created_at,updated_at,attempts,blocked_evidence,blocked_reason)
          SELECT 'legacy-blocker',repo_identity,repository_workdir,integration,'old-session','old-call','pre',ordering_base,
          'shape','evidence','{}','{}',1,1,1,1,1,'preserved baseline mismatch' FROM deferred_checkpoint_jobs
          WHERE external_tool_use_id='seed' AND phase='pre'",[]).unwrap();
        for call in ["rejected", "rejected", "another-rejected"] {
            assert!(
                send(&repo, "PreToolUse", call)
                    .unwrap_err()
                    .contains("legacy-blocker")
            );
        }
        assert_eq!(conn.query_row("SELECT count(*) FROM deferred_checkpoint_jobs WHERE external_tool_use_id LIKE '%rejected'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM uncollected_edit_paths", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        repo.restart_dedicated_daemon_with_env_for_test(&env);
        let git = |args: &[&str]| repo.git_without_test_sync_for_test(args, &[]).unwrap();
        let stats = || {
            let text = repo
                .git_ai_with_env_without_pre_sync_for_test(&["stats", "HEAD", "--json"], &env)
                .unwrap();
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        let check_missing = || {
            repo.sync_daemon_force();
            let value = stats();
            assert_eq!(value["attribution_status"], "evidence_missing", "{value}");
            assert!(value.get("ai_additions").is_none());
            let head = git(&["rev-parse", "HEAD"]);
            let formal: i64 = conn
                .query_row(
                    r#"SELECT count(*) FROM metrics WHERE event_kind IN (1,7)
                 AND json_extract(event_json,'$.a."3"')=?"#,
                    [head.trim()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(formal, 0);
        };
        fs::write(root.join("independent.txt"), "manual\n").unwrap();
        git(&["add", "independent.txt"]);
        git(&["commit", "-qm", "independent"]);
        repo.sync_daemon_force();
        assert_eq!(stats()["unknown_additions"], 1);
        fs::write(&target, "base\nfirst\n").unwrap();
        git(&["add", "affected.txt"]);
        fs::write(&target, "base\nfirst\nsecond\n").unwrap();
        git(&["commit", "-qm", "partially staged"]);
        check_missing();
        git(&["commit", "--amend", "-qm", "same missing lines"]);
        check_missing();
        git(&["commit", "-qam", "remaining edit"]);
        check_missing();
        git(&[
            "restore",
            "--source=HEAD^",
            "--staged",
            "--worktree",
            "affected.txt",
        ]);
        git(&[
            "commit",
            "--amend",
            "--allow-empty",
            "-qm",
            "drop affected change",
        ]);
        repo.sync_daemon_force();
        assert_eq!(stats()["git_diff_added_lines"], 0);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM uncollected_edit_paths", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        // A refused shell pre has no file list. Preserve new untracked files
        // across two separate submissions without generating any AI credit.
        let head = git(&["rev-parse", "HEAD"]);
        conn.execute(
            "UPDATE deferred_checkpoint_jobs SET ordering_base=? WHERE job_key='legacy-blocker'",
            [head.trim()],
        )
        .unwrap();
        let payload=json!({"hook_event_name":"PreToolUse","session_id":"test-session-123","tool_use_id":"rejected-bash",
            "cwd":root,"tool_name":"bash","tool_input":{"command":"bash batch.sh"}}).to_string();
        assert!(
            repo.git_ai_without_pre_sync_for_test(&[
                "checkpoint",
                "kilo",
                "--strict-errors",
                "--hook-input",
                &payload
            ])
            .unwrap_err()
            .contains("legacy-blocker")
        );
        for path in ["one.txt", "two.txt"] {
            fs::write(root.join(path), "unknown writer\n").unwrap();
        }
        for path in ["one.txt", "two.txt"] {
            git(&["add", path]);
            git(&["commit", "-qm", path]);
            check_missing();
        }
    });
}

#[test]
#[serial_test::serial]
fn kilo_parent_workspace_bash_counts_only_the_new_line_in_the_child() {
    use crate::repos::test_repo::TestRepo;
    with_kilo_storage(|storage| {
        let db = storage.join("shell-metrics.db");
        let mut repo =
            TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", db.to_str().unwrap())]);
        let child = repo.canonical_path();
        let file = child.join("shell.txt");
        fs::write(&file, "baseline\n").unwrap();
        repo.stage_all_and_commit("base").unwrap();
        fs::write(&file, "baseline\nmanual before Bash\n").unwrap();
        let env = repo.git_ai_command_without_pre_sync_for_test(&[], &[]);
        let plugin = storage.join("git-ai.mts");
        let source = git_ai::mdm::agents::KiloInstaller::generate_plugin_content(
            std::path::Path::new(env.get_program()),
        )
        .unwrap();
        fs::write(&plugin, source).unwrap();
        let mut cmd = std::process::Command::new("node");
        for (key, value) in env.get_envs() {
            if let Some(v) = value {
                cmd.env(key, v);
            } else {
                cmd.env_remove(key);
            }
        }
        cmd.env("KILO_PLATFORM", "jetbrains")
            .arg("--experimental-strip-types")
            .arg(fixture_path("kilo-parent-bash.mjs"))
            .arg(&plugin)
            .arg(&child);
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        repo.stage_all_and_commit("from workspace").unwrap();
        let stats = repo.git_ai(&["stats", "HEAD", "--json"]).unwrap();
        let stats: serde_json::Value = serde_json::from_str(&stats).unwrap();
        assert_eq!(
            stats["ai_additions"],
            1,
            "{stats}; {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(stats["git_diff_added_lines"], 2);
        assert_eq!(
            stats["tool_model_breakdown"]["kilo::gpt-5"]["ai_additions"],
            1
        );
        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;
        let mut shell = cmd
            .arg("race")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut message = String::new();
        BufReader::new(shell.stdout.take().unwrap())
            .read_line(&mut message)
            .unwrap();
        assert_eq!(message.trim(), "edited");
        repo.git_without_test_sync_for_test(&["commit", "--amend", "-am", "shell amend"], &[])
            .unwrap();
        repo.sync_daemon_force();
        repo.restart_dedicated_daemon_with_env_for_test(&[(
            "GIT_AI_TEST_METRICS_DB_PATH",
            db.to_str().unwrap(),
        )]);
        shell
            .stdin
            .take()
            .unwrap()
            .write_all(b"continue\n")
            .unwrap();
        assert!(shell.wait().unwrap().success());
        let timeout = Instant::now() + Duration::from_secs(12);
        loop {
            let stats: serde_json::Value =
                serde_json::from_str(&repo.git_ai(&["stats", "HEAD", "--json"]).unwrap()).unwrap();
            if stats["ai_additions"] == 2 {
                assert_eq!(stats["git_diff_added_lines"], 3);
                assert_eq!(
                    stats["tool_model_breakdown"]["kilo::gpt-5"]["ai_additions"],
                    2
                );
                break;
            }
            assert!(
                Instant::now() < timeout,
                "late child Bash after restart: {stats}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

#[test]
#[serial_test::serial]
fn kilo_indirect_helper_in_registered_submodule() {
    use crate::repos::test_repo::TestRepo;
    with_kilo_storage(|storage| {
        let db = storage.join("helper-metrics.db");
        let envs = [("GIT_AI_TEST_METRICS_DB_PATH", db.to_str().unwrap())];
        let repo = TestRepo::new_with_daemon_env(&envs);
        let root = repo.canonical_path();
        let child = root.join("ics-base");
        for f in ["shell.txt", "other.txt"] {
            fs::write(root.join(f), "base\n").unwrap();
        }
        repo.stage_all_and_commit("base").unwrap();
        let git = |args: &[&str]| repo.git_without_test_sync_for_test(args, &[]).unwrap();
        git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            root.to_str().unwrap(),
            "ics-base",
        ]);
        git(&["commit", "-qm", "register child"]);
        git(&["-C", "ics-base", "config", "user.name", "Test"]);
        git(&[
            "-C",
            "ics-base",
            "config",
            "user.email",
            "test@example.test",
        ]);
        git(&[
            "-C",
            "ics-base",
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/team/ics-base.git",
        ]);
        git(&["-C", "ics-base", "checkout", "-qb", "permission"]);
        fs::write(
            root.join("helper.sh"),
            r#"#!/bin/bash
printf 'indirect AI line\n' >> "ics-base/$1"
"#,
        )
        .unwrap();
        let env = repo.git_ai_command_without_pre_sync_for_test(&[], &envs);
        let plugin = storage.join("git-ai.mts");
        fs::write(
            &plugin,
            git_ai::mdm::agents::KiloInstaller::generate_plugin_content(std::path::Path::new(
                env.get_program(),
            ))
            .unwrap(),
        )
        .unwrap();
        for mode in [
            "helper",
            "overlap",
            "cold-post",
            "overlap-race",
            "new-file",
            "opaque",
            "read-only",
        ] {
            if mode == "opaque" {
                fs::write(
                    root.join("helper.sh"),
                    "p=ics-base/$1\nprintf 'unproven line\\n' >> \"$p\"\n",
                )
                .unwrap();
            }
            if mode == "read-only" {
                fs::write(root.join("helper.sh"), "cat \"ics-base/$1\" > /dev/null\n").unwrap();
            }
            let mut cmd = std::process::Command::new("node");
            for (key, value) in env.get_envs() {
                if let Some(v) = value {
                    cmd.env(key, v);
                } else {
                    cmd.env_remove(key);
                }
            }
            cmd.env("KILO_PLATFORM", "jetbrains")
                .arg("--experimental-strip-types")
                .arg(fixture_path("kilo-parent-bash.mjs"))
                .arg(&plugin)
                .arg(&child)
                .arg(mode);
            let output = if mode == "overlap-race" {
                use std::io::{BufRead, BufReader, Write};
                use std::process::Stdio;
                let mut shell = cmd
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut msg = String::new();
                BufReader::new(shell.stdout.take().unwrap())
                    .read_line(&mut msg)
                    .unwrap();
                assert_eq!(msg.trim(), "edited");
                git(&["-C", "ics-base", "commit", "-qam", mode]);
                let sha = git(&["-C", "ics-base", "rev-parse", "HEAD"]);
                let conn = git_ai::sqlite::open_with_memory_limits(&db).unwrap();
                let deadline = Instant::now() + Duration::from_secs(8);
                while !conn.query_row("SELECT EXISTS(SELECT 1 FROM pending_edit_commits WHERE sha=? AND state='waiting')",[sha.trim()],|r|r.get::<_,bool>(0)).unwrap(){
                    assert!(Instant::now()<deadline,"commit must overtake the tool callback");
                    std::thread::sleep(Duration::from_millis(20));
                }
                shell
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(b"continue\n")
                    .unwrap();
                shell.wait_with_output().unwrap()
            } else {
                cmd.output().unwrap()
            };
            assert!(output.status.success(), "{output:?}");
            if mode == "new-file" {
                git(&["-C", "ics-base", "add", "new.txt"]);
            }
            if mode != "overlap-race" {
                git(&["-C", "ics-base", "commit", "-qam", mode]);
            }
            repo.sync_daemon_force();
            let out = repo
                .git_ai_command_without_pre_sync_for_test(&["stats", "HEAD", "--json"], &envs)
                .current_dir(&child)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let stats: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            if matches!(mode, "helper" | "cold-post" | "new-file") {
                let sha = git(&["-C", "ics-base", "rev-parse", "HEAD"]);
                let event = crate::test_utils::committed_metric_for_commit(
                    db.to_str().unwrap(),
                    sha.trim(),
                );
                assert_eq!(
                    crate::test_utils::sparse_str(
                        &event.attrs,
                        git_ai::metrics::attrs::attr_pos::BRANCH
                    ),
                    Some("permission")
                );
                let pairs = event.values
                    [&git_ai::metrics::events::committed_pos::TOOL_MODEL_PAIRS.to_string()]
                    .as_array()
                    .unwrap();
                let index = pairs
                    .iter()
                    .position(|p| p == "kilo::gpt-5")
                    .expect("persisted tool and model");
                assert_eq!(
                    event.values[&git_ai::metrics::events::committed_pos::AI_ADDITIONS.to_string()]
                        [index],
                    1
                );
                assert_eq!(stats["ai_additions"], 1, "{stats}, {output:?}");
                assert_eq!(stats["unknown_additions"], 1);
                assert_eq!(
                    stats["tool_model_breakdown"]["kilo::gpt-5"]["ai_additions"],
                    1
                );
            } else if mode == "read-only" {
                assert_eq!(stats["ai_additions"], 0, "{stats}");
                assert_eq!(stats["unknown_additions"], 1, "{stats}");
            } else {
                assert_eq!(
                    stats["attribution_status"], "evidence_missing",
                    "{stats}, {output:?}"
                );
                if mode == "overlap-race" {
                    git(&[
                        "-C",
                        "ics-base",
                        "restore",
                        "--source=HEAD^",
                        "--staged",
                        "--worktree",
                        "shell.txt",
                    ]);
                    git(&[
                        "-C",
                        "ics-base",
                        "commit",
                        "--amend",
                        "--allow-empty",
                        "-qm",
                        "remove disputed lines",
                    ]);
                    let out = repo
                        .git_ai_command_without_pre_sync_for_test(
                            &["stats", "HEAD", "--json"],
                            &envs,
                        )
                        .current_dir(&child)
                        .output()
                        .unwrap();
                    let amended: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                    assert_eq!(amended["git_diff_added_lines"], 0, "{amended}");
                    fs::write(child.join("shell.txt"), "independent human replacement\n").unwrap();
                    git(&["-C", "ics-base", "commit", "-qam", "independent human edit"]);
                    let out = repo
                        .git_ai_command_without_pre_sync_for_test(
                            &["stats", "HEAD", "--json"],
                            &envs,
                        )
                        .current_dir(&child)
                        .output()
                        .unwrap();
                    let independent: serde_json::Value =
                        serde_json::from_slice(&out.stdout).unwrap();
                    assert_eq!(independent["unknown_additions"], 1, "{independent}");
                }
            }
        }
    })
}

#[test]
#[serial_test::serial]
fn kilo_commit_before_post_finalizes_original_sha_for_commit_and_amend() {
    use crate::repos::test_repo::TestRepo;
    with_kilo_storage(|storage| {
        let db_path = storage.join("race-metrics.db");
        MetricsDatabase::open_at_path(&db_path).unwrap();
        let mut repo = TestRepo::new_with_daemon_env(&[(
            "GIT_AI_TEST_METRICS_DB_PATH",
            db_path.to_str().unwrap(),
        )]);
        let metrics_env = [("GIT_AI_TEST_METRICS_DB_PATH", db_path.to_str().unwrap())];
        let file = repo.canonical_path().join("race.txt");
        fs::write(&file, "original\n").unwrap();
        repo.stage_all_and_commit("initial").unwrap();
        repo.git(&["checkout", "-b", "permission"]).unwrap();
        let hook = |repo: &TestRepo, phase: &str, call: &str, path: &std::path::Path| {
            let input = json!({"hook_event_name":phase,"session_id":"test-session-123","cwd":repo.canonical_path(),"tool_name":"edit","tool_use_id":call,"tool_input":{"filePath":path}}).to_string();
            repo.git_ai_without_pre_sync_for_test(&[
                "checkpoint",
                "kilo",
                "--strict-errors",
                "--hook-input",
                &input,
            ])
            .unwrap()
        };
        let conn = git_ai::sqlite::open_with_memory_limits(&db_path).unwrap();
        let mut contents = String::from("original\nhuman before tool\n");
        for (amend, call) in [(false, "call-sql-001"), (true, "amending")] {
            fs::write(&file, &contents).unwrap();
            hook(&repo, "PreToolUse", call, &file);
            if !amend {
                fs::write(repo.canonical_path().join("unrelated.txt"), "independent\n").unwrap();
                repo.git_without_test_sync_for_test(&["add", "unrelated.txt"], &[])
                    .unwrap();
                repo.git_without_test_sync_for_test(
                    &["commit", "-m", "unrelated while tool open"],
                    &[],
                )
                .unwrap();
                repo.sync_daemon_force();
                let sha = repo
                    .git_without_test_sync_for_test(&["rev-parse", "HEAD"], &[])
                    .unwrap();
                let waiting: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM pending_edit_commits WHERE sha=?",
                        [sha.trim()],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    waiting, 0,
                    "unrelated commit must proceed while this file edit is open"
                );
            }
            if !amend {
                let sibling = repo.canonical_path().join("fully-observed.txt");
                fs::write(&sibling, "").unwrap();
                hook(&repo, "PreToolUse", "early-edit", &sibling);
                fs::write(&sibling, "already confirmed AI edit\n").unwrap();
                hook(&repo, "PostToolUse", "early-edit", &sibling);
                repo.git_without_test_sync_for_test(&["add", "fully-observed.txt"], &[])
                    .unwrap();
            }
            contents.push_str(if amend {
                "second AI line\n"
            } else {
                "first AI line\n"
            });
            fs::write(&file, &contents).unwrap();
            let args = if amend {
                vec!["commit", "--amend", "-am", "amended"]
            } else {
                vec!["commit", "-am", "external"]
            };
            repo.git_without_test_sync_for_test(&args, &[]).unwrap();
            let sha = repo
                .git_without_test_sync_for_test(&["rev-parse", "HEAD"], &[])
                .unwrap();
            let sha = sha.trim();
            // Drain the commit actor before delivering the tool callback.
            repo.git_ai(&["await"]).ok();
            let count_formal = || {
                conn.query_row(
                "SELECT count(*) FROM metrics WHERE event_kind IN (1,7) AND json_extract(event_json,'$.a.\"3\"')=?1",
                [sha],|r|r.get::<_,i64>(0)).unwrap()
            };
            assert_eq!(
                count_formal(),
                0,
                "an unresolved call must not publish a final event"
            );
            let stats = repo
                .git_ai_with_env_without_pre_sync_for_test(
                    &["stats", sha, "--json"],
                    &[("GIT_AI_TEST_METRICS_DB_PATH", db_path.to_str().unwrap())],
                )
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&stats).unwrap()["attribution_status"],
                "pending"
            );
            let mut replacements = Vec::new();
            if !amend {
                for label in ["first replacement", "second replacement"] {
                    repo.git_without_test_sync_for_test(&["commit", "--amend", "-m", label], &[])
                        .unwrap();
                    repo.sync_daemon_force();
                    replacements.push(
                        repo.git_without_test_sync_for_test(&["rev-parse", "HEAD"], &[])
                            .unwrap(),
                    );
                }
                repo.sync_daemon_force();
                repo.restart_dedicated_daemon_with_env_for_test(&[(
                    "GIT_AI_TEST_METRICS_DB_PATH",
                    db_path.to_str().unwrap(),
                )]);
            }
            hook(&repo, "PostToolUse", call, &file);
            let deadline = Instant::now() + Duration::from_secs(12);
            loop {
                let _ = repo.git_ai_without_pre_sync_for_test(&["await"]);
                let stats = repo
                    .git_ai_with_env_without_pre_sync_for_test(
                        &["stats", sha, "--json"],
                        &metrics_env,
                    )
                    .unwrap();
                let stats: serde_json::Value = serde_json::from_str(&stats).unwrap();
                if stats["ai_additions"] == if amend { 3 } else { 2 } && count_formal() == 1 {
                    let raw:String=conn.query_row("SELECT event_json FROM metrics WHERE event_kind IN (1,7) AND json_extract(event_json,'$.a.\"3\"')=?", [sha],|r|r.get(0)).unwrap();
                    let event: serde_json::Value = serde_json::from_str(&raw).unwrap();
                    assert_eq!(event["e"], if amend { 7 } else { 1 });
                    assert!(
                        event["v"]["3"].to_string().contains("gpt-5")
                            && event["v"]["3"].to_string().contains("kilo"),
                        "{event}"
                    );
                    let checkpoint_key:String=conn.query_row("SELECT job_key FROM deferred_checkpoint_jobs WHERE phase='post' AND external_tool_use_id=?",[call],|r|r.get(0)).unwrap();
                    assert!(
                        event["v"]
                            .to_string()
                            .contains(&format!("checkpoint-job:{checkpoint_key}")),
                        "committed line must reference its real post-checkpoint"
                    );
                    assert_eq!(event["a"]["3"], sha);
                    assert_eq!(
                        event["a"]["5"], "permission",
                        "branch must be frozen: {event}"
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "late callback did not finalize {sha}: {stats}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            for replacement in replacements {
                let sha = replacement.trim();
                loop {
                    let stats: serde_json::Value = serde_json::from_str(
                        &repo
                            .git_ai_with_env_without_pre_sync_for_test(
                                &["stats", sha, "--json"],
                                &metrics_env,
                            )
                            .unwrap(),
                    )
                    .unwrap();
                    if stats["ai_additions"] == 2 {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "amended {sha} lost confirmed or pending attribution: {stats}"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    });
}

// The commit actor and the late-evidence worker can publish different SHAs
// in the same notes ref at the same time.
#[test]
fn concurrent_commit_and_late_callback_notes_survive_in_one_repository() {
    use crate::repos::test_repo::TestRepo;
    use git_ai::git::{notes_api, repository::discover_repository_in_path_no_git_exec};
    let checkout = TestRepo::new();
    let root = checkout.canonical_path();
    let mut commits = Vec::new();
    for i in 0..4 {
        std::fs::write(root.join("edit"), i.to_string()).unwrap();
        checkout
            .stage_all_and_commit(&format!("commit {i}"))
            .unwrap();
        commits.push(
            checkout
                .git(&["rev-parse", "HEAD"])
                .unwrap()
                .trim()
                .to_owned(),
        );
    }
    checkout.sync_daemon_force();
    let repo = discover_repository_in_path_no_git_exec(&root).unwrap();
    let start = std::sync::Barrier::new(commits.len());
    std::thread::scope(|scope| {
        for sha in &commits {
            let (repo, start) = (&repo, &start);
            scope.spawn(move || {
                start.wait();
                notes_api::write_note(repo, sha, &format!("proof {sha}")).unwrap();
            });
        }
    });
    for sha in commits {
        assert_eq!(
            notes_api::read_note(&repo, &sha).unwrap().trim(),
            format!("proof {sha}")
        );
    }
}

#[test]
#[serial_test::serial]
fn kilo_missing_callback_keeps_only_its_commit_unresolved() {
    use crate::repos::test_repo::TestRepo;
    with_kilo_storage(|storage| {
        let db = storage.join("missing.db");
        let repo =
            TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", db.to_str().unwrap())]);
        let cwd = repo.canonical_path();
        let path = cwd.join("aborted.txt");
        fs::write(&path, "before\n").unwrap();
        repo.stage_all_and_commit("initial").unwrap();
        let send = |event: &str, call: &str, path: &std::path::Path| {
            let payload=json!({"hook_event_name":event,"session_id":"test-session-123","tool_use_id":call,"cwd":cwd,"tool_name":"edit","tool_input":{"filePath":path}}).to_string();
            repo.git_ai_without_pre_sync_for_test(&[
                "checkpoint",
                "kilo",
                "--strict-errors",
                "--hook-input",
                &payload,
            ])
            .unwrap();
        };
        send("PreToolUse", "cancel-me", &path);
        fs::write(&path, "before\ninterrupted\n").unwrap();
        repo.git_without_test_sync_for_test(&["commit", "-am", "before cancellation"], &[])
            .unwrap();
        repo.sync_daemon_force();
        let sha = repo
            .git_without_test_sync_for_test(&["rev-parse", "HEAD"], &[])
            .unwrap();
        let sha = sha.trim();
        send("ToolCallClosed", "cancel-me", &path);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let stats: serde_json::Value = serde_json::from_str(
                &repo
                    .git_ai_with_env_without_pre_sync_for_test(
                        &["stats", sha, "--json"],
                        &[("GIT_AI_TEST_METRICS_DB_PATH", db.to_str().unwrap())],
                    )
                    .unwrap(),
            )
            .unwrap();
            if stats["attribution_status"] == "evidence_missing" {
                assert!(stats.get("ai_additions").is_none());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "unresolved cancellation: {stats}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let other = cwd.join("unaffected.txt");
        fs::write(&other, "").unwrap();
        send("PreToolUse", "fresh-edit", &other);
        fs::write(&other, "confirmed\n").unwrap();
        send("PostToolUse", "fresh-edit", &other);
        repo.stage_all_and_commit("fresh edit").unwrap();
        let stats: serde_json::Value =
            serde_json::from_str(&repo.git_ai(&["stats", "HEAD", "--json"]).unwrap()).unwrap();
        assert_eq!(stats["ai_additions"], 1);
        let conn = git_ai::sqlite::open_with_memory_limits(&db).unwrap();
        let emitted:i64=conn.query_row("SELECT count(*) FROM metrics WHERE event_kind IN (1,7) AND json_extract(event_json,'$.a.\"3\"')=?", [sha], |r|r.get(0)).unwrap();
        assert_eq!(emitted, 0);
    });
}
#[test]
#[serial_test::serial]
fn test_kilo_checkpoint_metric_precedes_token_snapshot_for_backend_context() {
    use crate::repos::test_repo::TestRepo;

    with_kilo_storage(|storage| {
        // The shared fixture intentionally uses fixed 2024 timestamps. Token
        // compaction prunes facts outside its retention window, so refresh only
        // this copied database to exercise the live Kilo ordering contract.
        let conn = git_ai::sqlite::open_with_memory_limits(storage.join("kilo.db")).unwrap();
        let now_millis = Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE message SET time_created = ?1, time_updated = ?1 WHERE id = 'msg-user-sql-001'",
            [now_millis - 2_000],
        )
        .unwrap();
        conn.execute(
            "UPDATE message SET time_created = ?1, time_updated = ?2 WHERE id = 'msg-assistant-sql-001'",
            rusqlite::params![now_millis - 1_500, now_millis - 1_000],
        )
        .unwrap();
        conn.execute(
            "UPDATE part SET time_created = ?1, time_updated = ?2 WHERE session_id = 'test-session-123'",
            rusqlite::params![now_millis - 1_500, now_millis - 1_000],
        )
        .unwrap();
        drop(conn);

        let metrics_dir = tempfile::tempdir().unwrap();
        let metrics_path = metrics_dir.path().join("metrics.db");
        MetricsDatabase::open_at_path(&metrics_path).unwrap();
        let metrics_path_string = metrics_path.to_string_lossy().to_string();
        let repo = TestRepo::new_with_daemon_env(&[(
            "GIT_AI_TEST_METRICS_DB_PATH",
            metrics_path_string.as_str(),
        )]);

        let repo_root = repo.canonical_path();
        let file_path = repo_root.join("ordered.ts");
        fs::write(&file_path, "// initial\n").unwrap();
        repo.stage_all_and_commit("Initial commit").unwrap();

        for (event_name, content) in [
            ("PreToolUse", "// initial\n"),
            ("PostToolUse", "// initial\n// Kilo ordered edit\n"),
        ] {
            fs::write(&file_path, content).unwrap();
            let input = json!({
                "hook_event_name": event_name,
                "session_id": "test-session-123",
                "cwd": repo_root,
                "tool_name": "edit",
                "tool_use_id": "call-ordering",
                "tool_input": {"filePath": file_path},
                "platform": "vscode"
            })
            .to_string();
            repo.git_ai(&["checkpoint", "kilo", "--hook-input", &input])
                .unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        let rows = loop {
            let conn = git_ai::sqlite::open_with_memory_limits(&metrics_path).unwrap();
            let mut statement = conn
                .prepare(
                    "SELECT id, event_kind FROM metrics \
                     WHERE event_kind IN (4, 9) ORDER BY id",
                )
                .unwrap();
            let rows = statement
                .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            if rows.iter().any(|(_, kind)| *kind == 4) && rows.iter().any(|(_, kind)| *kind == 9) {
                break rows;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Kilo checkpoint and token snapshot metrics: {rows:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        let checkpoint_id = rows
            .iter()
            .find(|(_, kind)| *kind == 4)
            .map(|(id, _)| *id)
            .unwrap();
        let first_token_snapshot_id = rows
            .iter()
            .find(|(_, kind)| *kind == 9)
            .map(|(id, _)| *id)
            .unwrap();
        assert!(
            checkpoint_id < first_token_snapshot_id,
            "checkpoint context must be durable before Kilo token snapshots: {rows:?}"
        );
    });
}

#[test]
fn test_kilo_installer_is_registered_separately_from_opencode() {
    let installers = git_ai::mdm::agents::get_all_installers();
    let ids: Vec<&str> = installers.iter().map(|installer| installer.id()).collect();
    assert!(ids.contains(&"kilo"));
    assert!(ids.contains(&"opencode"));
}
