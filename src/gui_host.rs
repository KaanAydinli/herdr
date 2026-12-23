//! The seam between the Herdr client and an in-process window host (herdrapp).
//!
//! The terminal client writes frames as ANSI and its host-terminal modes as
//! escape sequences to stdout. When herdrapp runs the same client inside its
//! own window, it installs a [`Host`]: composed frames and previews then go to
//! the window as cells and pixels, and the remaining control output (mouse and
//! keyboard modes, clipboard, window requests, color queries) reaches the
//! window's small sequence interpreter instead of a terminal.

// Only the Linux herdrapp window (gui feature) installs a host; elsewhere these
// items stay unused, while the client keeps one code path for every platform.
#![cfg_attr(not(all(target_os = "linux", feature = "gui")), allow(dead_code))]

use std::io::{self, Write};
use std::sync::{Arc, OnceLock};

use crate::protocol::{CursorState, FrameData, PaneSurfacePatchRow};

/// Code points the window draws as machine icons, two cells wide.
pub(crate) const ICON_COMPUTER: char = '\u{F5A00}';
pub(crate) const ICON_CLOUD: char = '\u{F5A01}';

/// One image placement: a rectangle of a decoded source drawn into a
/// rectangle of the grid. The window scales it on the GPU, so panning and
/// zooming change only rectangles, never pixels.
pub(crate) struct PreviewLayer {
    /// Decoded source, shared with the client's decode cache. The same `Arc`
    /// means the same pixels, so the window uploads each source once.
    pub(crate) image: Arc<image::RgbaImage>,
    /// `[x, y, width, height]` in source pixels.
    pub(crate) source: [u32; 4],
    /// `[x, y, width, height]` in the client's cell-pixel coordinates.
    pub(crate) dest: [u32; 4],
}

/// The images over the cells, bottom to top.
pub(crate) struct Preview {
    /// The cell size the client placed them with.
    pub(crate) cell: (u32, u32),
    pub(crate) layers: Vec<PreviewLayer>,
}

/// Shell layout and active-tab context synced to the native GUI host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ShellContext {
    pub(crate) endpoint_id: String,
    pub(crate) endpoint_label: String,
    pub(crate) ssh_target: Option<String>,
    pub(crate) workspace_id: Option<String>,
    pub(crate) tab_id: Option<String>,
    pub(crate) tab_label: Option<String>,
    pub(crate) tab_cwd: Option<String>,
    /// Pane surface rect in cell coordinates `(x, y, width, height)`.
    pub(crate) pane_rect: (u16, u16, u16, u16),
    /// Active Herdr shell overlay rect in cell coordinates, if any.
    pub(crate) overlay_rect: Option<(u16, u16, u16, u16)>,
    pub(crate) has_overlay: bool,
    /// True when the active tab is a legacy server-spawned "Code" tab.
    pub(crate) is_legacy_code_tab: bool,
}

/// Request from the shell UI to open the native GUI Code view for a tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenCodeRequest {
    pub(crate) endpoint_id: String,
    pub(crate) endpoint_label: String,
    pub(crate) ssh_target: Option<String>,
    pub(crate) tab_id: String,
    pub(crate) root_dir: String,
}

pub(crate) trait Host: Send + Sync {
    /// A complete frame replaces the window's cells.
    fn present_frame(&self, frame: FrameData);
    /// Changed cell spans, in frame coordinates, on top of the last frame.
    fn present_patch(&self, rows: Vec<PaneSurfacePatchRow>, cursor: Option<CursorState>);
    /// Replaces (or clears) the image preview drawn above the cells.
    fn present_preview(&self, preview: Option<Preview>);
    /// Control output the client would write to its host terminal.
    fn output(&self, bytes: &[u8]);
    /// Updates the host with the current active tab, endpoint, and pane geometry.
    fn sync_shell_context(&self, _context: ShellContext) {}
    /// Opens the native GUI Code view for the requested tab.
    fn open_code(&self, _request: OpenCodeRequest) {}
}

static HOST: OnceLock<Arc<dyn Host>> = OnceLock::new();

/// Installs the window host for this process. Only the first call wins.
pub(crate) fn install(host: Arc<dyn Host>) -> bool {
    HOST.set(host).is_ok()
}

pub(crate) fn get() -> Option<&'static Arc<dyn Host>> {
    HOST.get()
}

pub(crate) fn active() -> bool {
    HOST.get().is_some()
}

pub(crate) fn sync_shell_context(context: ShellContext) {
    if let Some(host) = HOST.get() {
        host.sync_shell_context(context);
    }
}

pub(crate) fn open_code(request: OpenCodeRequest) {
    if let Some(host) = HOST.get() {
        host.open_code(request);
    }
}

/// The client's host-terminal output: the real stdout, or the window host.
pub(crate) fn stdout() -> Stdout {
    match HOST.get() {
        Some(host) => Stdout::Window {
            host,
            pending: Vec::new(),
        },
        None => Stdout::Terminal(io::stdout()),
    }
}

pub(crate) enum Stdout {
    Terminal(io::Stdout),
    Window {
        host: &'static Arc<dyn Host>,
        pending: Vec<u8>,
    },
}

impl Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Terminal(stdout) => stdout.write(buf),
            Self::Window { pending, .. } => {
                pending.extend_from_slice(buf);
                Ok(buf.len())
            }
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            Self::Terminal(stdout) => stdout.write_all(buf),
            Self::Window { pending, .. } => {
                pending.extend_from_slice(buf);
                Ok(())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Terminal(stdout) => stdout.flush(),
            Self::Window { host, pending } => {
                if !pending.is_empty() {
                    host.output(pending);
                    pending.clear();
                }
                Ok(())
            }
        }
    }
}

impl Drop for Stdout {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}
