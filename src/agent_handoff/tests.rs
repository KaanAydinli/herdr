use std::path::Path;

use serde_json::json;

use super::digest::{clip_block, one_line, wrap_long_lines};
use super::*;

fn jsonl(records: &[serde_json::Value]) -> String {
    records
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn kinds(transcript: &Transcript) -> Vec<(EntryKind, &str)> {
    transcript
        .entries
        .iter()
        .map(|entry| (entry.kind, entry.text.as_str()))
        .collect()
}

fn fixed_now() -> time::OffsetDateTime {
    time::OffsetDateTime::from_unix_timestamp(1_796_400_000).expect("valid timestamp")
}

#[test]
fn claude_keeps_typed_messages_and_drops_harness_noise() {
    let text = jsonl(&[
        json!({"type": "ai-title", "aiTitle": "Handoff work"}),
        json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": "<local-command-caveat>x</local-command-caveat>"}}),
        json!({"type": "user", "message": {"role": "user", "content": "<command-name>/clear</command-name>\n<command-args></command-args>"}}),
        json!({"type": "user", "cwd": "/repo", "gitBranch": "main", "timestamp": "2026-12-04T16:28:21.337Z",
               "message": {"role": "user", "content": "<system-reminder>ignore me</system-reminder>Build the handoff"}}),
        json!({"type": "assistant", "message": {"model": "claude-test", "content": [
            {"type": "thinking", "thinking": "", "signature": "abc"},
            {"type": "text", "text": "On it."},
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test\n--all", "description": "Run tests"}},
            {"type": "tool_use", "id": "t2", "name": "Edit", "input": {"file_path": "/repo/src/a.rs"}},
            {"type": "tool_use", "id": "t3", "name": "Edit", "input": {"file_path": "/repo/src/a.rs"}},
            {"type": "tool_use", "id": "t4", "name": "AskUserQuestion", "input": {"questions": [{"question": "Ship it?"}]}},
            {"type": "tool_use", "id": "t5", "name": "TodoWrite", "input": {"todos": [{"content": "Parse", "status": "completed"}, {"content": "Render", "status": "in_progress"}]}}
        ]}}),
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": "error: boom", "is_error": true},
            {"type": "tool_result", "tool_use_id": "t2", "content": [{"type": "text", "text": "edited"}]},
            {"type": "tool_result", "tool_use_id": "t4", "content": "Your questions have been answered: \"Ship it?\"=\"Yes\""}
        ]}}),
        json!({"type": "assistant", "isSidechain": true, "message": {"content": [{"type": "text", "text": "subagent chatter"}]}}),
        json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt": "also update docs", "commandMode": "prompt", "origin": {"kind": "human"}}}),
        json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt": "task finished", "origin": {"kind": "task-notification"}}}),
        json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]}}),
        json!({"type": "user", "message": {"role": "user", "content": "<task-notification>\n<status>stopped</status>\n<summary>Build the page</summary>\n</task-notification>"}}),
        "not json".into(),
    ]);
    let transcript = claude::parse(&text);
    assert_eq!(
        kinds(&transcript),
        vec![
            (EntryKind::Note, "the user ran /clear"),
            (EntryKind::User, "Build the handoff"),
            (EntryKind::Assistant, "On it."),
            (EntryKind::ToolCall, "$ cargo test …   # Run tests"),
            (EntryKind::ToolCall, "edit /repo/src/a.rs"),
            (EntryKind::ToolCall, "edit /repo/src/a.rs"),
            (EntryKind::ToolCall, "asked the user: Ship it?"),
            (EntryKind::ToolCall, "updated the todo list (2 items)"),
            (EntryKind::ToolError, "error: boom"),
            (EntryKind::ToolOutput, "edited"),
            (
                EntryKind::Answer,
                "Your questions have been answered: \"Ship it?\"=\"Yes\""
            ),
            (EntryKind::User, "also update docs"),
            (EntryKind::Note, "the user interrupted the agent"),
            (EntryKind::Note, "background task: Build the page (stopped)"),
        ]
    );
    assert_eq!(transcript.title.as_deref(), Some("Handoff work"));
    assert_eq!(transcript.cwd.as_deref(), Some("/repo"));
    assert_eq!(transcript.git_branch.as_deref(), Some("main"));
    assert_eq!(transcript.model.as_deref(), Some("claude-test"));
    assert_eq!(
        transcript.files_changed,
        vec![("/repo/src/a.rs".to_owned(), 2)]
    );
    assert_eq!(transcript.plan.len(), 2);
    assert_eq!(transcript.plan[1].status, "in_progress");
}

#[test]
fn claude_compaction_summary_and_plan_are_kept() {
    let text = jsonl(&[
        json!({"type": "system", "subtype": "compact_boundary"}),
        json!({"type": "user", "isCompactSummary": true, "message": {"role": "user", "content": "Earlier we built X."}}),
        json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "p", "name": "ExitPlanMode", "input": {"plan": "1. do A\n2. do B"}}
        ]}}),
    ]);
    assert_eq!(
        kinds(&claude::parse(&text)),
        vec![
            (EntryKind::Note, "the agent compacted its context here"),
            (EntryKind::Summary, "Earlier we built X."),
            (EntryKind::Plan, "1. do A\n2. do B"),
        ]
    );
}

#[test]
fn antigravity_reads_requests_replies_and_tool_steps() {
    let text = jsonl(&[
        json!({"step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "created_at": "2026-12-02T22:10:43Z",
               "content": "<USER_REQUEST>\nFix the tab latency\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>"}),
        json!({"step_index": 1, "type": "PLANNER_RESPONSE", "model": "gemini-test", "thinking": "Latency comes from redraws.",
        "tool_calls": [
            {"name": "run_command", "args": {"CommandLine": "\"git status\"", "toolSummary": "Check git"}},
            {"name": "edit_file", "args": {"Path": "/repo/src/tab.rs", "Target": "a", "Replacement": "b"}},
            {"name": "update_steps", "args": {"steps": [{"status": "done", "title": "Profile"}, {"status": "in_progress", "title": "Fix"}]}}
        ]}),
        json!({"step_index": 2, "type": "GENERIC", "status": "DONE", "content": "Created At: x\nCompleted At: y\nCommand exited with code 0."}),
        json!({"step_index": 3, "type": "GENERIC", "status": "ERROR", "error": "invalid range", "content": "Created At: x\nEncountered error"}),
        json!({"step_index": 4, "type": "PLANNER_RESPONSE", "content": "Done: the tab switches instantly now."}),
    ]);
    let transcript = antigravity::parse(&text);
    assert_eq!(
        kinds(&transcript),
        vec![
            (EntryKind::User, "Fix the tab latency"),
            (EntryKind::Thinking, "Latency comes from redraws."),
            (EntryKind::ToolCall, "$ git status   # Check git"),
            (EntryKind::ToolCall, "edit /repo/src/tab.rs"),
            (EntryKind::ToolCall, "updated the plan (2 steps)"),
            (EntryKind::ToolOutput, "Command exited with code 0."),
            (EntryKind::ToolError, "invalid range\nEncountered error"),
            (
                EntryKind::Assistant,
                "Done: the tab switches instantly now."
            ),
        ]
    );
    assert_eq!(transcript.model.as_deref(), Some("gemini-test"));
    assert_eq!(
        transcript.files_changed,
        vec![("/repo/src/tab.rs".to_owned(), 1)]
    );
    assert_eq!(transcript.plan[0].title, "Profile");
}

fn meta<'a>() -> digest::Meta<'a> {
    digest::Meta {
        agent_name: "Claude Code",
        session_id: "abc",
        cwd: "/repo",
        transcript_path: "/out/transcript.md",
        token_budget: TOKEN_BUDGET,
    }
}

fn entry(kind: EntryKind, text: impl Into<String>) -> Entry {
    Entry {
        kind,
        text: text.into(),
        timestamp: None,
    }
}

fn long_session(turns: usize, message_bytes: usize) -> Transcript {
    let mut transcript = Transcript::default();
    for turn in 0..turns {
        let filler = "ş".repeat(message_bytes / 2);
        transcript
            .entries
            .push(entry(EntryKind::User, format!("request {turn} {filler}")));
        for call in 0..5 {
            transcript
                .entries
                .push(entry(EntryKind::ToolCall, format!("$ step {turn}.{call}")));
            transcript
                .entries
                .push(entry(EntryKind::ToolOutput, "x".repeat(10_000)));
        }
        transcript.entries.push(entry(
            EntryKind::Assistant,
            format!("reply {turn} {filler}"),
        ));
    }
    transcript
}

#[test]
fn digest_stays_inside_the_budget_and_keeps_the_anchors() {
    let transcript = long_session(200, 2_000);
    let budget = budget_bytes(TOKEN_BUDGET);
    let rendered = digest::render(&transcript, &meta(), budget);
    let digest = rendered.parts.concat();

    assert!(
        rendered.digest_bytes <= budget,
        "digest is {} bytes for a {budget} byte budget",
        rendered.digest_bytes
    );
    assert!(rendered.parts.len() > 1);
    for part in &rendered.parts {
        assert!(part.len() <= 56_000, "part has {} bytes", part.len());
        assert!(part.lines().count() <= 900);
        assert!(part.lines().all(|line| line.len() <= 1_500));
    }
    assert!(digest.contains("request 0 "), "first request is kept");
    assert!(digest.contains("request 199 "), "latest request is kept");
    assert!(digest.contains("reply 199 "), "latest reply is kept");
    assert!(digest.contains("$ step 199.4"), "the current turn is kept");
    assert!(digest.contains("left out to fit the budget"));
    assert!(
        !digest.contains("xxxxxxxxxx"),
        "tool outputs stay out of the digest"
    );
    assert!(rendered.omitted > 0);
    assert_eq!(rendered.included + rendered.omitted, 200 * 7);
    assert!(rendered.transcript.contains("## [#1] USER"));
    assert!(rendered.parts[1].starts_with("# Handoff from Claude Code, part 2 of"));
    assert!(rendered.parts[0].contains("(Continued in handoff-2.md: read it too.)"));
}

#[test]
fn every_user_message_survives_before_old_tool_calls() {
    let transcript = long_session(40, 200);
    let rendered = digest::render(&transcript, &meta(), 24_000);
    let digest = rendered.parts.concat();
    for turn in 0..40 {
        assert!(
            digest.contains(&format!("request {turn} ")),
            "request {turn} missing"
        );
    }
    assert!(rendered.omitted > 0, "the budget forces some items out");
    assert!(digest.contains("$ step 39.4"), "the current turn is kept");
}

#[test]
fn a_short_session_is_included_whole() {
    let mut transcript = long_session(2, 100);
    transcript.plan = vec![PlanStep {
        status: "in_progress".into(),
        title: "Render".into(),
    }];
    transcript.files_changed = vec![("/repo/a.rs".into(), 3)];
    let rendered = digest::render(&transcript, &meta(), budget_bytes(TOKEN_BUDGET));
    let digest = rendered.parts.concat();
    assert_eq!(rendered.parts.len(), 1);
    assert_eq!(rendered.omitted, 0);
    assert!(!digest.contains("left out to fit the budget"));
    assert!(digest.contains("- [in progress] Render"));
    assert!(digest.contains("- /repo/a.rs (3 edits)"));
    assert!(digest.contains("answered the user's latest message [#13] with [#24]"));
}

#[test]
fn an_unfinished_turn_is_reported() {
    let mut transcript = Transcript::default();
    transcript.entries.push(entry(EntryKind::User, "do it"));
    transcript
        .entries
        .push(entry(EntryKind::ToolCall, "$ make"));
    transcript.entries.push(entry(EntryKind::ToolOutput, "ok"));
    let rendered = digest::render(&transcript, &meta(), 50_000);
    assert!(rendered.parts[0].contains("when the handoff was made; its last actions were [#2]"));
}

#[test]
fn text_helpers_respect_multibyte_boundaries() {
    let text = "ğüşiöç".repeat(500);
    let clipped = clip_block(&text, 1_001, 7);
    assert!(clipped.contains("item [#7] in transcript.md"));
    assert!(clipped.len() < 1_200);
    assert_eq!(one_line("a\n  b\tc", 10), "a b c");
    assert!(one_line(&text, 11).ends_with('…'));
    let wrapped = wrap_long_lines(&format!("{} end", "word ".repeat(1_000)));
    assert!(wrapped.lines().all(|line| line.len() <= 1_500));
    assert!(wrapped.ends_with("end"));
    let unbroken = wrap_long_lines(&"ş".repeat(2_000));
    assert!(unbroken.lines().all(|line| line.len() <= 1_500));
    assert_eq!(unbroken.replace('\n', ""), "ş".repeat(2_000));
}

#[test]
fn session_ids_cannot_escape_the_transcript_directories() {
    assert!(valid_session_id("6bc5bcd1-9c89-4d41-be27-3e878a15458b"));
    assert!(!valid_session_id("../../etc/passwd"));
    assert!(!valid_session_id("a/b"));
    assert!(!valid_session_id(""));
    assert_eq!(
        claude_project_slug(Path::new("/home/kaan/.config/herdr")),
        "-home-kaan--config-herdr"
    );
}

#[test]
fn prepare_writes_the_digest_and_returns_a_prompt() {
    let dir = tempfile::tempdir().expect("temp dir");
    let transcript_path = dir.path().join("session.jsonl");
    std::fs::write(
        &transcript_path,
        jsonl(&[
            json!({"type": "user", "cwd": "/repo", "message": {"role": "user", "content": "Add the handoff"}}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Added."}]}}),
        ]),
    )
    .expect("write transcript");
    let source = HandoffSource {
        agent: SourceAgent::Claude,
        session_id: "6bc5bcd1-9c89".into(),
        cwd: "/elsewhere".into(),
    };
    let root = dir.path().join("handoffs");
    let handoff =
        prepare_from_transcript(&source, &transcript_path, &root, fixed_now()).expect("handoff");

    assert_eq!(
        handoff.directory.file_name().and_then(|name| name.to_str()),
        Some("20261204-160000-claude-6bc5bcd1")
    );
    assert_eq!(handoff.files, vec![handoff.directory.join("handoff.md")]);
    let digest = std::fs::read_to_string(&handoff.files[0]).expect("digest");
    assert!(digest.contains("Add the handoff"));
    assert!(digest.contains("- Working directory: /repo"));
    assert!(std::fs::read_to_string(&handoff.transcript)
        .expect("transcript")
        .contains("Added."));
    assert!(handoff
        .prompt
        .contains(&handoff.files[0].display().to_string()));
    assert!(handoff
        .prompt
        .contains("Claude Code, session 6bc5bcd1-9c89"));
    assert!(
        handoff
            .prompt
            .starts_with("Rules for this handoff:\n- Write in English"),
        "rules come before any history"
    );
    assert!(!handoff.prompt.contains("language I used"));
    assert!(digest.starts_with("# Handoff from Claude Code\n\nRules for this handoff:"));
    assert_eq!(handoff.omitted_items, 0);

    let again =
        prepare_from_transcript(&source, &transcript_path, &root, fixed_now()).expect("handoff");
    assert!(again
        .directory
        .ends_with("20261204-160000-claude-6bc5bcd1-2"));
}

#[test]
fn prepare_refuses_a_session_without_messages() {
    let dir = tempfile::tempdir().expect("temp dir");
    let transcript_path = dir.path().join("session.jsonl");
    std::fs::write(&transcript_path, "{\"type\":\"mode\"}\n").expect("write transcript");
    let source = HandoffSource {
        agent: SourceAgent::Claude,
        session_id: "abc".into(),
        cwd: "/repo".into(),
    };
    let error = prepare_from_transcript(&source, &transcript_path, dir.path(), fixed_now())
        .expect_err("empty session");
    assert!(error.contains("no messages"));
}

#[test]
fn pruning_keeps_the_newest_handoffs() {
    let dir = tempfile::tempdir().expect("temp dir");
    for minute in 0..(KEEP_HANDOFFS + 3) {
        std::fs::create_dir(
            dir.path()
                .join(format!("20261204-12{minute:02}00-claude-abc")),
        )
        .expect("create");
    }
    std::fs::create_dir(dir.path().join("unrelated")).expect("create");
    let newest = dir
        .path()
        .join(format!("20261204-12{:02}00-claude-abc", KEEP_HANDOFFS + 2));
    prune_old_handoffs(dir.path(), &newest);
    let mut left: Vec<String> = std::fs::read_dir(dir.path())
        .expect("read")
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    left.sort();
    assert_eq!(left.len(), KEEP_HANDOFFS + 1);
    assert!(left.contains(&"unrelated".to_owned()));
    assert!(!left.contains(&"20261204-120000-claude-abc".to_owned()));
    assert!(left.contains(&"20261204-120300-claude-abc".to_owned()));
}

#[test]
fn sessions_are_found_from_agent_files_without_hooks() {
    let dir = tempfile::tempdir().expect("temp dir");
    let session_file = dir.path().join("4242.json");
    std::fs::write(
        &session_file,
        r#"{"pid":4242,"sessionId":"8a1b8008-01be-426a","cwd":"/repo"}"#,
    )
    .expect("write session");
    assert_eq!(
        claude_session_from_file(&session_file).as_deref(),
        Some("8a1b8008-01be-426a")
    );
    std::fs::write(&session_file, r#"{"sessionId":"../escape"}"#).expect("write session");
    assert_eq!(claude_session_from_file(&session_file), None);

    let lock = Path::new("/home/u/.gemini/antigravity-cli/presence/93bf757f-f328.lock");
    assert_eq!(
        antigravity_session_from_lock(lock).as_deref(),
        Some("93bf757f-f328")
    );
    assert_eq!(
        antigravity_session_from_lock(Path::new("/tmp/presence/93bf757f.lock")),
        None
    );
    assert_eq!(
        antigravity_session_from_lock(Path::new(
            "/home/u/.gemini/antigravity-cli/conversations/93bf757f.db"
        )),
        None
    );
}
