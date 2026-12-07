//! System clipboard through the desktop's own tools (wl-clipboard, else xclip).

use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};

fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Copies text to the clipboard without blocking the caller.
pub(crate) fn copy(bytes: Vec<u8>) {
    std::thread::spawn(move || {
        let mut command = if wayland() {
            let mut command = Command::new("wl-copy");
            command.arg("--type").arg("text/plain;charset=utf-8");
            command
        } else {
            let mut command = Command::new("xclip");
            command.args(["-selection", "clipboard", "-in"]);
            command
        };
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match child {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(&bytes);
                }
                let _ = child.wait();
            }
            Err(error) => tracing::warn!(%error, "clipboard copy tool unavailable"),
        }
    });
}

/// Reads clipboard text. Blocks: call it off the UI thread.
pub(crate) fn paste_text() -> Option<String> {
    let mut command = if wayland() {
        let mut command = Command::new("wl-paste");
        command.args(["--no-newline", "--type", "text"]);
        command
    } else {
        let mut command = Command::new("xclip");
        command.args(["-selection", "clipboard", "-out"]);
        command
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut text = Vec::new();
    child.stdout.take()?.read_to_end(&mut text).ok()?;
    let _ = child.wait();
    String::from_utf8(text).ok().filter(|text| !text.is_empty())
}
