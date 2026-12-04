//! Claude Code session transcripts: `~/.claude/projects/<project>/<session>.jsonl`.
//!
//! One JSON record per line. Conversation records are `user` and `assistant`
//! messages in Anthropic API shape; the rest is harness bookkeeping (titles,
//! attachments, file history) that matters only where noted below.

use std::collections::HashMap;

use serde_json::Value;

use super::{EntryKind, PlanStep, Transcript};

pub(super) fn parse(text: &str) -> Transcript {
    let mut transcript = Transcript::default();
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut ai_title = None;
    let mut custom_title = None;

    for line in text.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = str_field(&record, "type").unwrap_or_default();
        match kind {
            "ai-title" => ai_title = str_field(&record, "aiTitle").map(str::to_owned),
            "custom-title" => {
                custom_title = str_field(&record, "customTitle")
                    .or_else(|| str_field(&record, "title"))
                    .map(str::to_owned)
            }
            _ => {}
        }
        // Subagent work happens in its own context; the parent sees only its result.
        if record.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(cwd) = str_field(&record, "cwd") {
            transcript.cwd = Some(cwd.to_owned());
        }
        if let Some(branch) = str_field(&record, "gitBranch").filter(|branch| !branch.is_empty()) {
            transcript.git_branch = Some(branch.to_owned());
        }
        let timestamp = str_field(&record, "timestamp");
        match kind {
            "user" => parse_user(&mut transcript, &record, timestamp, &tool_names),
            "assistant" => parse_assistant(&mut transcript, &record, timestamp, &mut tool_names),
            "attachment" => parse_attachment(&mut transcript, &record, timestamp),
            "system" if str_field(&record, "subtype") == Some("compact_boundary") => {
                transcript.push(
                    EntryKind::Note,
                    "the agent compacted its context here",
                    timestamp,
                );
            }
            _ => {}
        }
    }
    transcript.title = custom_title.or(ai_title);
    transcript
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn parse_user(
    transcript: &mut Transcript,
    record: &Value,
    timestamp: Option<&str>,
    tool_names: &HashMap<String, String>,
) {
    let Some(content) = record.pointer("/message/content") else {
        return;
    };
    if record.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
        transcript.push(EntryKind::Summary, content_text(content), timestamp);
        return;
    }
    // Harness-injected context (command caveats, reminders), not typed by the user.
    if record.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return;
    }
    match content {
        Value::String(text) => push_user_text(transcript, text, timestamp),
        Value::Array(blocks) => {
            let mut typed = String::new();
            for block in blocks {
                match str_field(block, "type") {
                    Some("text") => {
                        if let Some(text) = str_field(block, "text") {
                            if !typed.is_empty() {
                                typed.push('\n');
                            }
                            typed.push_str(text);
                        }
                    }
                    Some("image") => {
                        if !typed.is_empty() {
                            typed.push('\n');
                        }
                        typed.push_str("[image attached]");
                    }
                    Some("tool_result") => {
                        push_tool_result(transcript, block, timestamp, tool_names);
                    }
                    _ => {}
                }
            }
            if !typed.is_empty() {
                push_user_text(transcript, &typed, timestamp);
            }
        }
        _ => {}
    }
}

fn push_tool_result(
    transcript: &mut Transcript,
    block: &Value,
    timestamp: Option<&str>,
    tool_names: &HashMap<String, String>,
) {
    let tool = str_field(block, "tool_use_id")
        .and_then(|id| tool_names.get(id))
        .map(String::as_str);
    let output = block.get("content").map(content_text).unwrap_or_default();
    if tool == Some("AskUserQuestion") {
        transcript.push(EntryKind::Answer, output, timestamp);
        return;
    }
    let kind = if block.get("is_error").and_then(Value::as_bool) == Some(true) {
        EntryKind::ToolError
    } else {
        EntryKind::ToolOutput
    };
    transcript.push(kind, output, timestamp);
}

/// Text of a message or tool-result `content`, which is a string or a list of blocks.
fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| match str_field(block, "type") {
                Some("text") => str_field(block, "text").map(str::to_owned),
                Some("image") => Some("[image]".to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Removes every `<tag>…</tag>` block.
fn strip_tag_blocks(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        out.push_str(&rest[..start]);
        match rest[start..].find(&close) {
            Some(end) => rest = &rest[start + end + close.len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

fn tag_content<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].trim())
}

fn push_user_text(transcript: &mut Transcript, text: &str, timestamp: Option<&str>) {
    let text = strip_tag_blocks(text, "system-reminder");
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<local-command-stdout>")
        || trimmed.starts_with("<local-command-stderr>")
        || trimmed.starts_with("<local-command-caveat>")
    {
        return;
    }
    if let Some(command) = tag_content(trimmed, "command-name") {
        let args = tag_content(trimmed, "command-args").unwrap_or_default();
        let note = if args.is_empty() {
            format!("the user ran {command}")
        } else {
            format!("the user ran {command} {args}")
        };
        transcript.push(EntryKind::Note, note, timestamp);
        return;
    }
    if let Some(command) = tag_content(trimmed, "bash-input") {
        transcript.push(
            EntryKind::Note,
            format!("the user ran a shell command: {command}"),
            timestamp,
        );
        return;
    }
    if trimmed.starts_with("<bash-stdout>") || trimmed.starts_with("<bash-stderr>") {
        let output = [
            tag_content(trimmed, "bash-stdout"),
            tag_content(trimmed, "bash-stderr"),
        ]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        transcript.push(EntryKind::ToolOutput, output, timestamp);
        return;
    }
    // Background task reports are delivered as user messages but written by the harness.
    if trimmed.starts_with("<task-notification>") {
        let summary = tag_content(trimmed, "summary").unwrap_or("a background task reported back");
        let status = tag_content(trimmed, "status")
            .map(|status| format!(" ({status})"))
            .unwrap_or_default();
        transcript.push(
            EntryKind::Note,
            format!("background task: {summary}{status}"),
            timestamp,
        );
        return;
    }
    if trimmed.starts_with("[Request interrupted by user") {
        transcript.push(EntryKind::Note, "the user interrupted the agent", timestamp);
        return;
    }
    transcript.push(EntryKind::User, trimmed, timestamp);
}

fn parse_assistant(
    transcript: &mut Transcript,
    record: &Value,
    timestamp: Option<&str>,
    tool_names: &mut HashMap<String, String>,
) {
    if let Some(model) = record
        .pointer("/message/model")
        .and_then(Value::as_str)
        .filter(|model| !model.starts_with('<'))
    {
        transcript.model = Some(model.to_owned());
    }
    let Some(blocks) = record.pointer("/message/content").and_then(Value::as_array) else {
        return;
    };
    for block in blocks {
        match str_field(block, "type") {
            Some("text") => {
                let text = str_field(block, "text").unwrap_or_default();
                if text.trim() != "(no content)" {
                    transcript.push(EntryKind::Assistant, text, timestamp);
                }
            }
            // Claude Code stores thinking as an encrypted signature with empty text;
            // keep it only if a version ever writes it in the clear.
            Some("thinking") => {
                let thinking = str_field(block, "thinking").unwrap_or_default();
                transcript.push(EntryKind::Thinking, thinking, timestamp);
            }
            Some("tool_use") => {
                let name = str_field(block, "name").unwrap_or("tool");
                if let Some(id) = str_field(block, "id") {
                    tool_names.insert(id.to_owned(), name.to_owned());
                }
                let input = block.get("input").unwrap_or(&Value::Null);
                push_tool_call(transcript, name, input, timestamp);
            }
            _ => {}
        }
    }
}

fn push_tool_call(transcript: &mut Transcript, name: &str, input: &Value, timestamp: Option<&str>) {
    let field = |key: &str| str_field(input, key).unwrap_or_default();
    let line = match name {
        "Bash" => {
            let command = first_line(field("command"));
            match field("description") {
                "" => format!("$ {command}"),
                description => format!("$ {command}   # {description}"),
            }
        }
        "Read" => format!("read {}", field("file_path")),
        "Edit" | "MultiEdit" | "Write" => {
            let path = field("file_path");
            transcript.touch_file(path);
            let verb = if name == "Write" { "write" } else { "edit" };
            format!("{verb} {path}")
        }
        "NotebookEdit" => {
            let path = field("notebook_path");
            transcript.touch_file(path);
            format!("edit {path}")
        }
        "Grep" => match field("path") {
            "" => format!("grep {:?}", field("pattern")),
            path => format!("grep {:?} in {path}", field("pattern")),
        },
        "Glob" => format!("glob {}", field("pattern")),
        "WebFetch" => format!("fetch {}", field("url")),
        "WebSearch" => format!("web search {:?}", field("query")),
        "TodoWrite" => {
            let steps = input
                .get("todos")
                .and_then(Value::as_array)
                .map(|todos| {
                    todos
                        .iter()
                        .map(|todo| PlanStep {
                            status: str_field(todo, "status").unwrap_or("pending").to_owned(),
                            title: str_field(todo, "content").unwrap_or_default().to_owned(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let line = format!("updated the todo list ({} items)", steps.len());
            transcript.plan = steps;
            line
        }
        "ExitPlanMode" => {
            transcript.push(EntryKind::Plan, field("plan"), timestamp);
            return;
        }
        "AskUserQuestion" => {
            let questions = input
                .get("questions")
                .and_then(Value::as_array)
                .map(|questions| {
                    questions
                        .iter()
                        .filter_map(|question| str_field(question, "question"))
                        .collect::<Vec<_>>()
                        .join(" | ")
                })
                .unwrap_or_default();
            format!("asked the user: {questions}")
        }
        "Agent" | "Task" => format!(
            "started a subagent ({}): {}",
            field("subagent_type"),
            field("description")
        ),
        "Skill" => format!("loaded skill {}", field("skill")),
        _ => format!("{name} {}", compact_json(input)),
    };
    transcript.push(EntryKind::ToolCall, line, timestamp);
}

fn first_line(text: &str) -> String {
    let mut lines = text.trim().lines();
    let first = lines.next().unwrap_or_default();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first.to_owned()
    }
}

pub(super) fn compact_json(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        _ => value.to_string(),
    }
}

fn parse_attachment(transcript: &mut Transcript, record: &Value, timestamp: Option<&str>) {
    let Some(attachment) = record.get("attachment") else {
        return;
    };
    // Messages the user typed while the agent was busy arrive as queued commands.
    if str_field(attachment, "type") != Some("queued_command") {
        return;
    }
    let human = attachment
        .pointer("/origin/kind")
        .and_then(Value::as_str)
        .is_none_or(|kind| kind == "human");
    let prompt_mode = str_field(attachment, "commandMode").is_none_or(|mode| mode == "prompt");
    if human && prompt_mode {
        if let Some(prompt) = str_field(attachment, "prompt") {
            push_user_text(transcript, prompt, timestamp);
        }
    }
}
