use crate::agent_handoff::{HandoffSource, SourceAgent};
use crate::agent_resume::AgentSessionRefKind;
use crate::api::schema::{AgentHandoffInfo, Method, Request, ResponseResult};
use crate::app::App;

use super::responses::{encode_error, encode_success};

impl App {
    /// Prepares a handoff of a pane's agent conversation. Reading and digesting
    /// the transcript runs on its own thread, so a large session never stalls
    /// the server loop.
    pub(crate) fn handle_deferred_agent_handoff_request(
        &mut self,
        request: Request,
        respond_to: std::sync::mpsc::Sender<String>,
    ) {
        let Method::PaneAgentHandoff(target) = request.method else {
            return;
        };
        let id = request.id;
        let (pane_id, pending) = match self.agent_handoff_source(&target.pane_id) {
            Ok(found) => found,
            Err((code, message)) => {
                let _ = respond_to.send(encode_error(id, code, message));
                return;
            }
        };
        let output_root = crate::config::state_dir().join("handoffs");
        let failure_respond_to = respond_to.clone();
        let failure_id = id.clone();
        let spawned = crate::thread_spawn::spawn_named("herdr-agent-handoff", move || {
            let source = match pending.resolve() {
                Ok(source) => source,
                Err(message) => {
                    let _ = respond_to.send(encode_error(id, "agent_session_unknown", message));
                    return;
                }
            };
            let now = time::OffsetDateTime::now_utc();
            let response = match crate::agent_handoff::prepare(&source, &output_root, now) {
                Ok(handoff) => encode_success(
                    id,
                    ResponseResult::AgentHandoff {
                        handoff: AgentHandoffInfo {
                            pane_id,
                            agent: source.agent.label().to_owned(),
                            session_id: source.session_id.clone(),
                            prompt: handoff.prompt,
                            directory: handoff.directory.display().to_string(),
                            files: handoff
                                .files
                                .iter()
                                .map(|file| file.display().to_string())
                                .collect(),
                            transcript: handoff.transcript.display().to_string(),
                            estimated_tokens: handoff.estimated_tokens as u64,
                            included_items: handoff.included_items as u64,
                            omitted_items: handoff.omitted_items as u64,
                        },
                    },
                ),
                Err(message) => {
                    tracing::warn!(%message, "agent handoff failed");
                    encode_error(id, "agent_handoff_unavailable", message)
                }
            };
            let _ = respond_to.send(response);
        });
        if let Err(err) = spawned {
            tracing::warn!(%err, "failed to spawn agent handoff thread");
            let _ = failure_respond_to.send(encode_error(
                failure_id,
                "agent_handoff_unavailable",
                format!("could not start the handoff: {err}"),
            ));
        }
    }

    /// What is known about the pane's agent session on the server loop. When
    /// the agent never reported its session, it is looked up from the pane's
    /// processes on the handoff thread.
    fn agent_handoff_source(
        &self,
        pane_id: &str,
    ) -> Result<(String, PendingHandoffSource), (&'static str, String)> {
        let (ws_idx, pane) = self
            .parse_pane_id(pane_id)
            .ok_or_else(|| ("pane_not_found", format!("pane {pane_id} not found")))?;
        let terminal = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|workspace| workspace.pane_state(pane))
            .and_then(|pane| self.state.terminals.get(&pane.attached_terminal_id))
            .ok_or_else(|| ("pane_not_found", format!("pane {pane_id} not found")))?;
        let public_pane_id = self
            .public_pane_id(ws_idx, pane)
            .unwrap_or_else(|| pane_id.to_owned());
        let reported = terminal
            .current_agent_session()
            .filter(|(_, _, kind, _)| *kind == AgentSessionRefKind::Id);
        let agent_label = reported
            .as_ref()
            .map(|(_, label, _, _)| label.clone())
            .or_else(|| {
                terminal
                    .detected_agent
                    .map(|agent| crate::detect::agent_label(agent).to_owned())
            })
            .ok_or_else(|| {
                (
                    "agent_handoff_unsupported",
                    "no agent is running in this pane".to_owned(),
                )
            })?;
        let agent = SourceAgent::from_label(&agent_label).ok_or_else(|| {
            (
                "agent_handoff_unsupported",
                format!(
                    "handoff supports Claude Code and Antigravity sessions; this pane runs {agent_label}"
                ),
            )
        })?;
        let shell_pid = self
            .lookup_runtime(ws_idx, pane)
            .and_then(|(runtime, _)| runtime.child_pid());
        Ok((
            public_pane_id,
            PendingHandoffSource {
                agent,
                session_id: reported.map(|(_, _, _, session_id)| session_id),
                shell_pid,
                cwd: terminal.cwd.clone(),
            },
        ))
    }
}

struct PendingHandoffSource {
    agent: SourceAgent,
    session_id: Option<String>,
    shell_pid: Option<u32>,
    cwd: std::path::PathBuf,
}

impl PendingHandoffSource {
    fn resolve(self) -> Result<HandoffSource, String> {
        let session_id = match self.session_id {
            Some(session_id) => session_id,
            None => {
                let pids: Vec<u32> = self
                    .shell_pid
                    .and_then(crate::detect::foreground_job)
                    .map(|job| job.processes.iter().map(|process| process.pid).collect())
                    .unwrap_or_default();
                crate::agent_handoff::session_id_from_processes(self.agent, &pids).ok_or_else(
                    || {
                        format!(
                            "Herdr could not find this {} session. Install its Herdr integration \
                             (herdr integration install {}) and send it one message.",
                            self.agent.display_name(),
                            match self.agent {
                                SourceAgent::Claude => "claude",
                                SourceAgent::Antigravity => "antigravity-cli",
                            }
                        )
                    },
                )?
            }
        };
        Ok(HandoffSource {
            agent: self.agent,
            session_id,
            cwd: self.cwd,
        })
    }
}
