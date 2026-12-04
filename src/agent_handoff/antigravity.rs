//! Antigravity CLI transcripts:
//! `~/.gemini/antigravity-cli/brain/<conversation>/.system_generated/logs/transcript_full.jsonl`.
//!
//! One JSON record per step. `USER_INPUT` holds the user's request inside
//! `<USER_REQUEST>` tags; `PLANNER_RESPONSE` holds the model's reply text,
//! readable thinking and tool calls; each `GENERIC` step that follows is one
//! tool result, in call order.

use serde_json::Value;

use super::claude::compact_json;
use super::{EntryKind, PlanStep, Transcript};

pub(super) fn parse(text: &str) -> Transcript {
    let mut transcript = Transcript::default();
    for line in text.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let timestamp = str_field(&record, "created_at");
        match str_field(&record, "type") {
            Some("USER_INPUT") => {
                let content = str_field(&record, "content").unwrap_or_default();
                transcript.push(EntryKind::User, user_request(content), timestamp);
            }
            Some("PLANNER_RESPONSE") => {
                if let Some(model) = str_field(&record, "model") {
                    transcript.model = Some(model.to_owned());
                }
                if let Some(thinking) = str_field(&record, "thinking") {
                    transcript.push(EntryKind::Thinking, thinking, timestamp);
                }
                if let Some(content) = str_field(&record, "content") {
                    transcript.push(EntryKind::Assistant, content, timestamp);
                }
                for call in record
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let name = str_field(call, "name").unwrap_or("tool");
                    let args = call.get("args").unwrap_or(&Value::Null);
                    push_tool_call(&mut transcript, name, args, timestamp);
                }
            }
            Some("GENERIC") => {
                let output = strip_step_times(str_field(&record, "content").unwrap_or_default());
                let failed = str_field(&record, "status") == Some("ERROR")
                    || record.get("error").is_some_and(|error| !error.is_null());
                if failed {
                    let error = str_field(&record, "error").unwrap_or_default();
                    let text = if error.is_empty() || output.contains(error) {
                        output
                    } else {
                        format!("{error}\n{output}")
                    };
                    transcript.push(EntryKind::ToolError, text, timestamp);
                } else {
                    transcript.push(EntryKind::ToolOutput, output, timestamp);
                }
            }
            // Background task completions and other harness messages.
            Some("SYSTEM_MESSAGE") => {
                let content = str_field(&record, "content").unwrap_or_default();
                transcript.push(EntryKind::ToolOutput, content, timestamp);
            }
            _ => {}
        }
    }
    transcript
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// The typed request without the metadata blocks the CLI wraps around it.
fn user_request(content: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    if let Some(start) = content.find(OPEN) {
        let body = &content[start + OPEN.len()..];
        let end = body.find(CLOSE).unwrap_or(body.len());
        return body[..end].trim().to_owned();
    }
    content.trim().to_owned()
}

/// Drops the `Created At:` / `Completed At:` lines every tool result starts with.
fn strip_step_times(content: &str) -> String {
    content
        .lines()
        .filter(|line| !line.starts_with("Created At: ") && !line.starts_with("Completed At: "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Some transcript variants store a command line as a JSON-quoted string.
fn unquote(text: &str) -> &str {
    text.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(text)
}

fn push_tool_call(transcript: &mut Transcript, name: &str, args: &Value, timestamp: Option<&str>) {
    let field = |key: &str| str_field(args, key).unwrap_or_default();
    let summary = field("toolSummary");
    let line = match name {
        "run_command" => {
            let command = unquote(field("CommandLine"));
            let command = match command.trim().lines().next() {
                Some(first) if command.trim().lines().nth(1).is_some() => format!("{first} …"),
                Some(first) => first.to_owned(),
                None => String::new(),
            };
            if summary.is_empty() {
                format!("$ {command}")
            } else {
                format!("$ {command}   # {summary}")
            }
        }
        "read_file" | "view_file" => format!("read {}", field("Path")),
        "edit_file" | "write_file" | "replace_file_content" | "multi_replace_file_content" => {
            let path = [field("Path"), field("TargetFile"), field("AbsolutePath")]
                .into_iter()
                .find(|path| !path.is_empty())
                .unwrap_or_default();
            transcript.touch_file(path);
            let verb = if name == "write_file" {
                "write"
            } else {
                "edit"
            };
            format!("{verb} {path}")
        }
        "update_steps" => {
            let steps = args
                .get("steps")
                .and_then(Value::as_array)
                .map(|steps| {
                    steps
                        .iter()
                        .map(|step| PlanStep {
                            status: str_field(step, "status").unwrap_or("pending").to_owned(),
                            title: str_field(step, "title").unwrap_or_default().to_owned(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let line = format!("updated the plan ({} steps)", steps.len());
            transcript.plan = steps;
            line
        }
        _ if !summary.is_empty() => format!("{name}: {summary}"),
        _ => format!("{name} {}", compact_json(args)),
    };
    transcript.push(EntryKind::ToolCall, line, timestamp);
}
