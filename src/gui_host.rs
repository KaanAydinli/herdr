//! The seam between the Herdr client and an in-process window host (herdrapp).
//!
//! The terminal client writes frames as ANSI and its host-terminal modes as
//! escape sequences to stdout. When herdrapp runs the same client inside its
//! own window, it installs a [`Host`]: composed frames and previews then go to
//! the window as cells and pixels, and the remaining control output (mouse and
//! keyboard modes, clipboard, window requests, color queries) reaches the
//! window's small sequence interpreter instead of a terminal.

// Only the Linux herdrapp window installs a host; elsewhere these items stay
// unused, while the client keeps one code path for every platform.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::io::{self, Write};
use std::sync::{Arc, OnceLock};

use crate::protocol::{CursorState, FrameData, PaneSurfacePatchRow};

/// Code points the window draws as machine icons, two cells wide.
pub(crate) const ICON_COMPUTER: char = '\u{F5A00}';
pub(crate) const ICON_CLOUD: char = '\u{F5A01}';

/// A composited image preview, in device pixels relative to the cell grid.
pub(crate) struct Preview {
    pub(crate) x: u32,
    pub(crate) y: u32,
    /// The cell pitch the client used to place the image.
    pub(crate) cell: (u32, u32),
    pub(crate) image: image::RgbaImage,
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
