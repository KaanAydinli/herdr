//! Cross-agent handoff: continue one agent's conversation in another harness.
//!
//! The server reads the source agent's own transcript from disk, turns it into
//! a digest that fits a fixed token budget, writes the digest and a full
//! readable transcript to the herdr state directory, and returns a short
//! prompt. Pasting that prompt into another agent makes it read the digest and
//! continue where the conversation stopped. No model is called: the selection
//! is deterministic, like T3 Code's provider handoff, and the full transcript
//! stays available for anything the digest leaves out.
//!
//! Parsing and rendering are pure; `prepare` is the only part that touches the
//! filesystem, and callers run it off the server loop.

mod antigravity;
mod claude;
mod digest;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

/// Size of everything the receiving agent is asked to read in full
/// (Kaan, 2026-12-04: T3 Code's 16k felt too small).
pub(crate) const TOKEN_BUDGET: usize = 32_000;

/// Tokens are estimated at 3.5 bytes each. English prose runs near four bytes
/// per token, but Turkish text and code run lower, so this errs on the side of
/// staying inside the budget.
pub(crate) fn estimate_tokens(bytes: usize) -> usize {
    bytes.saturating_mul(2).div_ceil(7)
}

fn budget_bytes(tokens: usize) -> usize {
    tokens.saturating_mul(7) / 2
}

/// Handoff directories kept under the output root; older ones are pruned.
const KEEP_HANDOFFS: usize = 30;
/// Transcripts larger than this are refused rather than read into memory.
const MAX_TRANSCRIPT_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceAgent {
    Claude,
    Antigravity,
}

impl SourceAgent {
    pub(crate) fn from_label(label: &str) -> Option<Self> {
        match label {
            "claude" => Some(Self::Claude),
            "agy" => Some(Self::Antigravity),
            _ => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Antigravity => "agy",
        }
    }

    pub(crate) fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Antigravity => "Antigravity CLI",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandoffSource {
    pub agent: SourceAgent,
    pub session_id: String,
    /// The pane's working directory, used when the transcript records none.
    pub cwd: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Handoff {
    pub prompt: String,
    pub directory: PathBuf,
    /// Digest parts, in reading order.
    pub files: Vec<PathBuf>,
    pub transcript: PathBuf,
    pub estimated_tokens: usize,
    pub included_items: usize,
    pub omitted_items: usize,
}

/// What one transcript item is, independent of the agent that wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    /// A message the user typed.
    User,
    /// The user's answer to a question the agent asked through a tool.
    Answer,
    /// Text the agent showed the user.
    Assistant,
    /// Readable reasoning summary (Antigravity writes these; Claude's are encrypted).
    Thinking,
    /// One-line description of a tool call.
    ToolCall,
    /// A failed tool call's error.
    ToolError,
    /// Tool output; kept only in the full transcript.
    ToolOutput,
    /// A plan the agent proposed for approval.
    Plan,
    /// A summary the agent wrote when it compacted its own context.
    Summary,
    /// Harness events: slash commands, interruptions, compaction boundaries.
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub kind: EntryKind,
    pub text: String,
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanStep {
    pub status: String,
    pub title: String,
}

/// An agent session reduced to what another agent needs to continue it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Transcript {
    pub entries: Vec<Entry>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub model: Option<String>,
    /// The latest todo list or step plan.
    pub plan: Vec<PlanStep>,
    /// Files the agent edited or wrote, in first-touch order, with edit counts.
    pub files_changed: Vec<(String, usize)>,
}

impl Transcript {
    fn push(&mut self, kind: EntryKind, text: impl Into<String>, timestamp: Option<&str>) {
        let text = text.into();
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        self.entries.push(Entry {
            kind,
            text: text.to_owned(),
            timestamp: timestamp.map(str::to_owned),
        });
    }

    fn touch_file(&mut self, path: &str) {
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        if let Some((_, count)) = self.files_changed.iter_mut().find(|(seen, _)| seen == path) {
            *count += 1;
        } else {
            self.files_changed.push((path.to_owned(), 1));
        }
    }
}

/// Builds the handoff for `source` under `output_root` and returns the prompt to paste.
pub(crate) fn prepare(
    source: &HandoffSource,
    output_root: &Path,
    now: time::OffsetDateTime,
) -> Result<Handoff, String> {
    let transcript_path = locate_transcript(source)?;
    prepare_from_transcript(source, &transcript_path, output_root, now)
}

fn prepare_from_transcript(
    source: &HandoffSource,
    transcript_path: &Path,
    output_root: &Path,
    now: time::OffsetDateTime,
) -> Result<Handoff, String> {
    let size = std::fs::metadata(transcript_path)
        .map_err(|err| format!("cannot read {}: {err}", transcript_path.display()))?
        .len();
    if size > MAX_TRANSCRIPT_BYTES {
        return Err(format!(
            "the session transcript is too large to hand off ({} MB)",
            size / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(transcript_path)
        .map_err(|err| format!("cannot read {}: {err}", transcript_path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let transcript = match source.agent {
        SourceAgent::Claude => claude::parse(&text),
        SourceAgent::Antigravity => antigravity::parse(&text),
    };
    if !transcript
        .entries
        .iter()
        .any(|entry| matches!(entry.kind, EntryKind::User | EntryKind::Assistant))
    {
        return Err("the session has no messages to hand off yet".into());
    }

    let directory = create_handoff_dir(output_root, source, now)?;
    let transcript_file = directory.join("transcript.md");
    let cwd = transcript
        .cwd
        .clone()
        .unwrap_or_else(|| source.cwd.display().to_string());
    let rendered = digest::render(
        &transcript,
        &digest::Meta {
            agent_name: source.agent.display_name(),
            session_id: &source.session_id,
            cwd: &cwd,
            transcript_path: &transcript_file.display().to_string(),
            token_budget: TOKEN_BUDGET,
        },
        budget_bytes(TOKEN_BUDGET),
    );

    let mut files = Vec::with_capacity(rendered.parts.len());
    for (index, part) in rendered.parts.iter().enumerate() {
        let path = directory.join(digest::part_file_name(index));
        write_file(&path, part)?;
        files.push(path);
    }
    write_file(&transcript_file, &rendered.transcript)?;
    prune_old_handoffs(output_root, &directory);

    let estimated_tokens = estimate_tokens(rendered.digest_bytes);
    let prompt = digest::prompt(
        source.agent.display_name(),
        &source.session_id,
        &cwd,
        &files,
        &transcript_file,
        estimated_tokens,
    );
    Ok(Handoff {
        prompt,
        directory,
        files,
        transcript: transcript_file,
        estimated_tokens,
        included_items: rendered.included,
        omitted_items: rendered.omitted,
    })
}

/// Finds a running agent's session from its processes, for panes whose agent
/// never reported one because its Herdr integration is not installed.
///
/// Claude Code writes `<config>/sessions/<pid>.json` for every interactive
/// session; Antigravity CLI holds `antigravity-cli/presence/<id>.lock` open
/// for the conversation it is in.
pub(crate) fn session_id_from_processes(agent: SourceAgent, pids: &[u32]) -> Option<String> {
    match agent {
        SourceAgent::Claude => {
            let sessions = crate::integration::claude_dir().ok()?.join("sessions");
            pids.iter()
                .find_map(|pid| claude_session_from_file(&sessions.join(format!("{pid}.json"))))
        }
        SourceAgent::Antigravity => pids.iter().find_map(|pid| {
            crate::platform::process_open_file_paths(*pid)
                .iter()
                .find_map(|path| antigravity_session_from_lock(path))
        }),
    }
}

fn claude_session_from_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let id = value.get("sessionId")?.as_str()?;
    valid_session_id(id).then(|| id.to_owned())
}

fn antigravity_session_from_lock(path: &Path) -> Option<String> {
    if path.extension()? != "lock" {
        return None;
    }
    let presence = path.parent()?;
    if presence.file_name()? != "presence" || presence.parent()?.file_name()? != "antigravity-cli" {
        return None;
    }
    let id = path.file_stem()?.to_str()?;
    valid_session_id(id).then(|| id.to_owned())
}

fn write_file(path: &Path, contents: &str) -> Result<(), String> {
    std::fs::write(path, contents).map_err(|err| format!("cannot write {}: {err}", path.display()))
}

/// Session ids become path components, so only plain id characters are accepted.
fn valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 128
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn locate_transcript(source: &HandoffSource) -> Result<PathBuf, String> {
    if !valid_session_id(&source.session_id) {
        return Err(format!(
            "unexpected session id {:?}; cannot locate its transcript",
            source.session_id
        ));
    }
    let candidates = match source.agent {
        SourceAgent::Claude => {
            let projects = crate::integration::claude_dir()
                .map_err(|err| format!("cannot find the Claude config directory: {err}"))?
                .join("projects");
            claude_transcript_candidates(&projects, &source.cwd, &source.session_id)
        }
        SourceAgent::Antigravity => {
            let brain = crate::integration::home_dir()
                .map_err(|err| format!("cannot find the home directory: {err}"))?
                .join(".gemini")
                .join("antigravity-cli")
                .join("brain");
            antigravity_transcript_candidates(&brain, &source.session_id)
        }
    };
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            format!(
                "no transcript found for {} session {}",
                source.agent.display_name(),
                source.session_id
            )
        })
}

/// Claude Code names a project folder after its directory, with every
/// character other than a letter or digit turned into `-`.
fn claude_project_slug(cwd: &Path) -> String {
    cwd.display()
        .to_string()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

fn claude_transcript_candidates(projects: &Path, cwd: &Path, session_id: &str) -> Vec<PathBuf> {
    let file_name = format!("{session_id}.jsonl");
    let mut candidates = vec![projects.join(claude_project_slug(cwd)).join(&file_name)];
    // The session may have started in another directory than the pane's current one.
    if let Ok(entries) = std::fs::read_dir(projects) {
        candidates.extend(entries.flatten().map(|entry| entry.path().join(&file_name)));
    }
    candidates
}

fn antigravity_transcript_candidates(brain: &Path, session_id: &str) -> Vec<PathBuf> {
    let logs = brain
        .join(session_id)
        .join(".system_generated")
        .join("logs");
    // transcript.jsonl truncates long fields; the full one keeps them.
    vec![
        logs.join("transcript_full.jsonl"),
        logs.join("transcript.jsonl"),
    ]
}

fn handoff_dir_name(source: &HandoffSource, now: time::OffsetDateTime) -> String {
    let short_id: String = source.session_id.chars().take(8).collect();
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{}-{}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        source.agent.label(),
        short_id
    )
}

fn create_handoff_dir(
    output_root: &Path,
    source: &HandoffSource,
    now: time::OffsetDateTime,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(output_root)
        .map_err(|err| format!("cannot create {}: {err}", output_root.display()))?;
    let base = handoff_dir_name(source, now);
    for attempt in 1..100 {
        let name = if attempt == 1 {
            base.clone()
        } else {
            format!("{base}-{attempt}")
        };
        let path = output_root.join(name);
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("cannot create {}: {err}", path.display())),
        }
    }
    Err(format!(
        "cannot create a new handoff directory under {}",
        output_root.display()
    ))
}

/// A handoff directory name: `YYYYMMDD-HHMMSS-<agent>-<id>`, optionally `-<n>`.
fn is_handoff_dir_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 16
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'-'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'-'
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Keeps the newest handoffs; names sort by creation time.
fn prune_old_handoffs(output_root: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(output_root) else {
        return;
    };
    let mut handoffs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| entry.file_name().to_str().is_some_and(is_handoff_dir_name))
        .map(|entry| entry.path())
        .collect();
    if handoffs.len() <= KEEP_HANDOFFS {
        return;
    }
    handoffs.sort();
    let excess = handoffs.len() - KEEP_HANDOFFS;
    for path in handoffs.into_iter().take(excess) {
        if path == keep {
            continue;
        }
        if let Err(err) = std::fs::remove_dir_all(&path) {
            tracing::warn!(path = %path.display(), %err, "failed to prune old agent handoff");
        }
    }
}
