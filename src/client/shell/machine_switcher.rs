//! The herdrapp machine switcher: one icon per machine above the spaces list.
//!
//! With several machines, the terminal client lists every machine's
//! workspaces in one grouped sidebar. herdrapp instead shows one machine at a
//! time, exactly as that machine's own Herdr would, and switches between them
//! from a row of icons: a computer for Local, a cloud for each SSH machine.

use super::render::put_text;
use super::*;

use crate::gui_host::{ICON_CLOUD, ICON_COMPUTER};

/// Icon row plus a spacer row.
pub(super) const ROWS: u16 = 2;
const SLOT_WIDTH: u16 = 4;
const SLOT_GAP: u16 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MachineSwitchHit {
    pub(super) rect: Rect,
    pub(super) endpoint_id: ClientEndpointId,
}

/// The most urgent agent state on a machine the user is not looking at.
fn attention(endpoint: &ClientShellEndpoint) -> Option<crate::api::schema::AgentStatus> {
    use crate::api::schema::AgentStatus;
    endpoint
        .snapshot
        .as_deref()?
        .workspaces
        .iter()
        .map(|workspace| workspace.agent_status)
        .filter(|status| {
            matches!(
                status,
                AgentStatus::Blocked | AgentStatus::Done | AgentStatus::Working
            )
        })
        .max_by_key(|status| status_priority(*status))
}

/// Draws the icon row at the top of `area` and returns the area below it.
/// `vertical` stacks the icons for the collapsed sidebar.
pub(super) fn render(
    buffer: &mut Buffer,
    area: Rect,
    config: &ClientShellConfig,
    endpoints: &[ClientShellEndpoint],
    active: &ClientEndpointId,
    hits: &mut ShellHitMap,
    vertical: bool,
) -> Rect {
    let palette = &config.palette;
    let rows = if vertical {
        (endpoints.len() as u16).saturating_add(1)
    } else {
        ROWS
    }
    .min(area.height);
    let strip = Rect::new(area.x, area.y, area.width, rows);
    super::render::render_sidebar_background(buffer, strip, palette);
    let selected_bg = if palette.selection_bg == ratatui::style::Color::Reset {
        palette.active_row_bg
    } else {
        palette.selection_bg
    };
    for (index, endpoint) in endpoints.iter().enumerate() {
        let index = index as u16;
        let (x, y) = if vertical {
            (area.x, area.y.saturating_add(index))
        } else {
            (
                area.x
                    .saturating_add(1)
                    .saturating_add(index.saturating_mul(SLOT_WIDTH + SLOT_GAP)),
                area.y,
            )
        };
        let width = if vertical { area.width } else { SLOT_WIDTH };
        if y >= strip.bottom() || x.saturating_add(width) > area.right() {
            break;
        }
        let rect = Rect::new(x, y, width, 1);
        let is_active = &endpoint.endpoint_id == active;
        let online =
            endpoint.endpoint_id.is_local() || endpoint.status == ClientEndpointStatus::Online;
        let fg = if is_active {
            palette.text
        } else if online {
            palette.overlay1
        } else {
            palette.overlay0
        };
        let mut style = Style::default().fg(fg);
        if is_active {
            style = style.bg(selected_bg);
            buffer.set_style(rect, Style::default().bg(selected_bg));
        }
        let icon = if endpoint.endpoint_id.is_local() {
            ICON_COMPUTER
        } else {
            ICON_CLOUD
        };
        let icon_x = x.saturating_add(width.saturating_sub(2) / 2);
        put_text(buffer, icon_x, y, 2, &format!("{icon} "), style);
        let badge = if is_active {
            None
        } else if !online {
            let (glyph, _, color) = endpoint_status_presentation(endpoint.status, palette);
            Some((glyph.to_owned(), color))
        } else {
            attention(endpoint)
                .map(|status| (status_dot(status).to_owned(), status_color(status, palette)))
        };
        if let Some((glyph, color)) = badge {
            let badge_x = icon_x.saturating_add(2);
            if badge_x < rect.right() {
                let mut badge_style = Style::default().fg(color);
                if is_active {
                    badge_style = badge_style.bg(selected_bg);
                }
                put_text(buffer, badge_x, y, 1, &glyph, badge_style);
            }
        }
        hits.machine_switch.push(MachineSwitchHit {
            rect,
            endpoint_id: endpoint.endpoint_id.clone(),
        });
    }
    Rect::new(
        area.x,
        area.y.saturating_add(rows),
        area.width,
        area.height.saturating_sub(rows),
    )
}

impl ClientShellState {
    /// Whether the sidebar shows one machine at a time behind the icon row.
    pub(super) fn machine_switcher_active(&self) -> bool {
        self.config.machine_switcher && self.endpoints.len() > 1
    }

    pub(super) fn handle_machine_switch_click(
        &mut self,
        point: (u16, u16),
        outcome: &mut ClientShellInput,
    ) -> bool {
        let Some(hit) = self
            .hits
            .machine_switch
            .iter()
            .find(|hit| super::contains(hit.rect, point))
        else {
            return false;
        };
        let endpoint_id = hit.endpoint_id.clone();
        if endpoint_id == self.active_endpoint_id {
            return true;
        }
        if endpoint_id.is_local() || self.endpoint_is_online(&endpoint_id) {
            outcome.actions.push(ClientShellAction::ActivateEndpoint {
                endpoint_id,
                target: None,
            });
        } else {
            self.select_unready_machine(&endpoint_id, outcome);
        }
        outcome.repaint = true;
        true
    }
}
