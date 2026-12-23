//! The window side of [`crate::gui_host::Host`]: receives frames on the client
//! thread, keeps the cell grid for the renderer, and interprets the small set
//! of control sequences a host terminal would act on.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use winit::event_loop::EventLoopProxy;

use crate::client::WindowInput;
use crate::gui_host::{OpenCodeRequest, Preview, ShellContext};
use crate::protocol::{CellData, CursorState, FrameData, PaneSurfacePatchRow};

use super::theme::{Rgb, Theme};

#[derive(Debug)]
pub(crate) enum WindowRequest {
    Minimize,
    ToggleMaximize,
    Move,
    Close,
}

#[derive(Debug)]
pub(crate) enum UserEvent {
    /// The screen changed; draw on the next frame.
    Redraw,
    Window(WindowRequest),
    Title(String),
    ClientExited(Result<(), String>),
    /// Shell active tab / endpoint / pane geometry changed.
    ShellContextUpdated,
    /// User asked to open the native GUI Code view for a tab.
    OpenCode(OpenCodeRequest),
    /// A line from the `HERDRAPP_TEST_INPUT` test hook.
    Test(String),
}

pub(crate) struct Screen {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) cells: Vec<CellData>,
    pub(crate) cursor: Option<CursorState>,
    /// Bumped on every change, so the renderer rebuilds only when needed.
    pub(crate) generation: u64,
    pub(crate) preview: Option<Preview>,
    pub(crate) preview_generation: u64,
}

/// Host-terminal modes the client sets, read by the window's input encoders.
#[derive(Default)]
pub(crate) struct Modes {
    pub(crate) kitty_flags: AtomicU32,
    /// 0 off, 1000 press/release, 1002 drag, 1003 all motion.
    pub(crate) mouse_tracking: AtomicU32,
    pub(crate) sgr_mouse: AtomicBool,
    pub(crate) focus_events: AtomicBool,
    pub(crate) bracketed_paste: AtomicBool,
}

pub(crate) struct Shared {
    pub(crate) screen: Mutex<Screen>,
    pub(crate) shell_context: Mutex<ShellContext>,
    pub(crate) modes: Modes,
    proxy: EventLoopProxy<UserEvent>,
    redraw_pending: AtomicBool,
    input: Mutex<Option<Sender<WindowInput>>>,
    parser: Mutex<Parser>,
    kitty_stack: Mutex<Vec<u32>>,
    theme: Theme,
    /// Cell size in device pixels, packed width << 32 | height.
    cell_size: AtomicU64,
    grid_size: AtomicU64,
}

impl Shared {
    pub(crate) fn new(proxy: EventLoopProxy<UserEvent>, theme: Theme) -> Arc<Self> {
        Arc::new(Self {
            screen: Mutex::new(Screen {
                width: 0,
                height: 0,
                cells: Vec::new(),
                cursor: None,
                generation: 1,
                preview: None,
                preview_generation: 0,
            }),
            shell_context: Mutex::new(ShellContext::default()),
            modes: Modes::default(),
            proxy,
            redraw_pending: AtomicBool::new(false),
            input: Mutex::new(None),
            parser: Mutex::new(Parser::default()),
            kitty_stack: Mutex::new(Vec::new()),
            theme,
            cell_size: AtomicU64::new(0),
            grid_size: AtomicU64::new(0),
        })
    }

    pub(crate) fn set_input(&self, input: Sender<WindowInput>) {
        if let Ok(mut slot) = self.input.lock() {
            *slot = Some(input);
        }
    }

    pub(crate) fn send_input(&self, input: WindowInput) {
        if let Ok(slot) = self.input.lock() {
            if let Some(sender) = slot.as_ref() {
                let _ = sender.send(input);
            }
        }
    }

    pub(crate) fn set_geometry(&self, cols: u16, rows: u16, cell_width: u32, cell_height: u32) {
        self.cell_size.store(
            (u64::from(cell_width) << 32) | u64::from(cell_height),
            Ordering::Release,
        );
        self.grid_size
            .store((u64::from(cols) << 32) | u64::from(rows), Ordering::Release);
    }

    pub(crate) fn redraw_taken(&self) {
        self.redraw_pending.store(false, Ordering::Release);
    }

    pub(crate) fn request_redraw(&self) {
        if !self.redraw_pending.swap(true, Ordering::AcqRel) {
            let _ = self.proxy.send_event(UserEvent::Redraw);
        }
    }

    pub(crate) fn send_event(&self, event: UserEvent) {
        let _ = self.proxy.send_event(event);
    }

    /// Shows a message in place of the workspace (used when the client ends).
    pub(crate) fn show_message(&self, lines: &[&str]) {
        let Ok(mut screen) = self.screen.lock() else {
            return;
        };
        let (width, height) = (screen.width.max(1), screen.height.max(1));
        let blank = CellData {
            symbol: " ".into(),
            fg: 0,
            bg: 0,
            modifier: 0,
            skip: false,
            hyperlink: None,
        };
        let mut cells = vec![blank; usize::from(width) * usize::from(height)];
        for (row, line) in lines.iter().enumerate().take(usize::from(height)) {
            for (col, ch) in line.chars().enumerate().take(usize::from(width)) {
                cells[row * usize::from(width) + col].symbol = ch.to_string();
            }
        }
        screen.cells = cells;
        screen.width = width;
        screen.height = height;
        screen.cursor = None;
        screen.preview = None;
        screen.preview_generation += 1;
        screen.generation += 1;
        drop(screen);
        self.request_redraw();
    }

    fn color_report(rgb: Rgb) -> String {
        format!(
            "rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}",
            rgb[0], rgb[0], rgb[1], rgb[1], rgb[2], rgb[2]
        )
    }

    fn apply_kitty_flags(&self, stack: &[u32]) {
        self.modes
            .kitty_flags
            .store(stack.last().copied().unwrap_or(0), Ordering::Release);
    }

    fn handle_csi(&self, private: Option<u8>, params: &str, final_byte: u8) {
        let numbers: Vec<u32> = params
            .split(';')
            .map(|part| part.split(':').next().unwrap_or("").parse().unwrap_or(0))
            .collect();
        match (private, final_byte) {
            (Some(b'?'), b'h' | b'l') => {
                let on = final_byte == b'h';
                for mode in &numbers {
                    match mode {
                        1000 | 1002 | 1003 => {
                            if on {
                                self.modes.mouse_tracking.store(*mode, Ordering::Release);
                            } else if self.modes.mouse_tracking.load(Ordering::Acquire) == *mode {
                                self.modes.mouse_tracking.store(0, Ordering::Release);
                            }
                        }
                        1006 => self.modes.sgr_mouse.store(on, Ordering::Release),
                        1004 => self.modes.focus_events.store(on, Ordering::Release),
                        2004 => self.modes.bracketed_paste.store(on, Ordering::Release),
                        _ => {}
                    }
                }
            }
            (Some(b'>'), b'u') => {
                if let Ok(mut stack) = self.kitty_stack.lock() {
                    stack.push(numbers.first().copied().unwrap_or(0));
                    if stack.len() > 16 {
                        stack.remove(0);
                    }
                    self.apply_kitty_flags(&stack);
                }
            }
            (Some(b'<'), b'u') => {
                if let Ok(mut stack) = self.kitty_stack.lock() {
                    let count = numbers.first().copied().unwrap_or(1).max(1) as usize;
                    let keep = stack.len().saturating_sub(count);
                    stack.truncate(keep);
                    self.apply_kitty_flags(&stack);
                }
            }
            (Some(b'='), b'u') => {
                if let Ok(mut stack) = self.kitty_stack.lock() {
                    let flags = numbers.first().copied().unwrap_or(0);
                    let mode = numbers.get(1).copied().unwrap_or(1);
                    let current = stack.last().copied().unwrap_or(0);
                    let next = match mode {
                        2 => current | flags,
                        3 => current & !flags,
                        _ => flags,
                    };
                    match stack.last_mut() {
                        Some(top) => *top = next,
                        None => stack.push(next),
                    }
                    self.apply_kitty_flags(&stack);
                }
            }
            (Some(b'?'), b'u') => {
                let flags = self.modes.kitty_flags.load(Ordering::Acquire);
                self.reply(format!("\x1b[?{flags}u"));
            }
            (Some(b'?'), b'n') if numbers.first() == Some(&996) => {
                self.reply(format!(
                    "\x1b[?997;{}n",
                    if self.theme.dark { 1 } else { 2 }
                ));
            }
            (None, b't') => {
                let cell = self.cell_size.load(Ordering::Acquire);
                let (cell_width, cell_height) = ((cell >> 32) as u32, cell as u32);
                let grid = self.grid_size.load(Ordering::Acquire);
                let (cols, rows) = ((grid >> 32) as u32, grid as u32);
                match numbers.first() {
                    Some(16) => self.reply(format!("\x1b[6;{cell_height};{cell_width}t")),
                    Some(14) => self.reply(format!(
                        "\x1b[4;{};{}t",
                        cell_height * rows,
                        cell_width * cols
                    )),
                    Some(18) => self.reply(format!("\x1b[8;{rows};{cols}t")),
                    _ => {}
                }
            }
            (None, b'c') if numbers.first().copied().unwrap_or(0) == 0 => {
                self.reply("\x1b[?62;22;52c".to_owned());
            }
            _ => {}
        }
    }

    fn handle_osc(&self, body: &str, terminator: &str) {
        let (code, rest) = body.split_once(';').unwrap_or((body, ""));
        match code {
            "10" | "11" | "12" if rest == "?" => {
                let rgb = match code {
                    "10" => self.theme.foreground,
                    "11" => self.theme.background,
                    _ => self.theme.cursor,
                };
                self.reply(format!(
                    "\x1b]{code};{}{terminator}",
                    Self::color_report(rgb)
                ));
            }
            "4" => {
                let parts: Vec<&str> = rest.split(';').collect();
                for pair in parts.chunks(2) {
                    if let [index, "?"] = pair {
                        if let Ok(index) = index.parse::<u8>() {
                            let rgb = self.theme.indexed(index);
                            self.reply(format!(
                                "\x1b]4;{index};{}{terminator}",
                                Self::color_report(rgb)
                            ));
                        }
                    }
                }
            }
            "52" => {
                let Some((_, payload)) = rest.split_once(';') else {
                    return;
                };
                if payload == "?" {
                    return;
                }
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(payload) {
                    super::clipboard::copy(bytes);
                }
            }
            "666" => {
                if let Some(action) = rest.strip_prefix("vte.ext.herdr.window=") {
                    let request = match action {
                        "minimize" => WindowRequest::Minimize,
                        "maximize" => WindowRequest::ToggleMaximize,
                        "move" => WindowRequest::Move,
                        "close" => WindowRequest::Close,
                        _ => return,
                    };
                    self.send_event(UserEvent::Window(request));
                } else if rest == "vte.ext.herdr.preview" {
                    self.present_preview_inner(None);
                }
            }
            "0" | "2" => self.send_event(UserEvent::Title(rest.to_owned())),
            _ => {}
        }
    }

    fn reply(&self, bytes: String) {
        self.send_input(WindowInput::Bytes(bytes.into_bytes()));
    }

    fn present_preview_inner(&self, preview: Option<Preview>) {
        if let Ok(mut screen) = self.screen.lock() {
            if screen.preview.is_none() && preview.is_none() {
                return;
            }
            screen.preview = preview;
            screen.preview_generation += 1;
            screen.generation += 1;
        }
        self.request_redraw();
    }
}

#[derive(Default)]
enum ParserState {
    #[default]
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    /// DCS, APC, PM, SOS: skipped up to ST.
    String,
    StringEscape,
}

#[derive(Default)]
struct Parser {
    state: ParserState,
    buffer: Vec<u8>,
}

enum Parsed {
    Csi(Option<u8>, String, u8),
    Osc(String, &'static str),
}

impl Parser {
    fn feed(&mut self, bytes: &[u8], emit: &mut dyn FnMut(Parsed)) {
        for &byte in bytes {
            match self.state {
                ParserState::Ground => {
                    if byte == 0x1b {
                        self.state = ParserState::Escape;
                    }
                }
                ParserState::Escape => {
                    self.buffer.clear();
                    self.state = match byte {
                        b'[' => ParserState::Csi,
                        b']' => ParserState::Osc,
                        b'P' | b'_' | b'^' | b'X' => ParserState::String,
                        0x1b => ParserState::Escape,
                        _ => ParserState::Ground,
                    };
                }
                ParserState::Csi => {
                    if (0x40..=0x7e).contains(&byte) {
                        let (private, params) = match self.buffer.first() {
                            Some(&marker @ (b'?' | b'>' | b'<' | b'=')) => {
                                (Some(marker), &self.buffer[1..])
                            }
                            _ => (None, &self.buffer[..]),
                        };
                        // Intermediates (e.g. DECSCUSR's space) mark sequences we ignore.
                        if params
                            .iter()
                            .all(|b| b.is_ascii_digit() || *b == b';' || *b == b':')
                        {
                            emit(Parsed::Csi(
                                private,
                                String::from_utf8_lossy(params).into_owned(),
                                byte,
                            ));
                        }
                        self.state = ParserState::Ground;
                    } else if self.buffer.len() < 256 {
                        self.buffer.push(byte);
                    } else {
                        self.state = ParserState::Ground;
                    }
                }
                ParserState::Osc => match byte {
                    0x07 => {
                        emit(Parsed::Osc(
                            String::from_utf8_lossy(&self.buffer).into_owned(),
                            "\x07",
                        ));
                        self.state = ParserState::Ground;
                    }
                    0x1b => self.state = ParserState::OscEscape,
                    _ => {
                        if self.buffer.len() < 16 * 1024 * 1024 {
                            self.buffer.push(byte);
                        }
                    }
                },
                ParserState::OscEscape => {
                    if byte == b'\\' {
                        emit(Parsed::Osc(
                            String::from_utf8_lossy(&self.buffer).into_owned(),
                            "\x1b\\",
                        ));
                        self.state = ParserState::Ground;
                    } else {
                        self.state = ParserState::Escape;
                        self.feed(&[byte], emit);
                    }
                }
                ParserState::String => {
                    if byte == 0x1b {
                        self.state = ParserState::StringEscape;
                    } else if byte == 0x07 {
                        self.state = ParserState::Ground;
                    }
                }
                ParserState::StringEscape => {
                    self.state = if byte == b'\\' {
                        ParserState::Ground
                    } else {
                        ParserState::String
                    };
                }
            }
        }
    }
}

impl crate::gui_host::Host for Shared {
    fn present_frame(&self, frame: FrameData) {
        if let Ok(mut screen) = self.screen.lock() {
            screen.width = frame.width;
            screen.height = frame.height;
            screen.cells = frame.cells;
            screen.cursor = frame.cursor;
            screen.generation += 1;
        }
        self.request_redraw();
    }

    fn present_patch(&self, rows: Vec<PaneSurfacePatchRow>, cursor: Option<CursorState>) {
        if let Ok(mut screen) = self.screen.lock() {
            let width = usize::from(screen.width);
            for row in rows {
                let start = usize::from(row.y) * width + usize::from(row.x);
                let end = start + row.cells.len();
                if usize::from(row.x) + row.cells.len() > width || end > screen.cells.len() {
                    continue;
                }
                for (slot, cell) in screen.cells[start..end].iter_mut().zip(row.cells) {
                    *slot = cell;
                }
            }
            screen.cursor = cursor;
            screen.generation += 1;
        }
        self.request_redraw();
    }

    fn present_preview(&self, preview: Option<Preview>) {
        self.present_preview_inner(preview);
    }

    fn output(&self, bytes: &[u8]) {
        let mut parsed = Vec::new();
        if let Ok(mut parser) = self.parser.lock() {
            parser.feed(bytes, &mut |item| parsed.push(item));
        }
        for item in parsed {
            match item {
                Parsed::Csi(private, params, final_byte) => {
                    self.handle_csi(private, &params, final_byte)
                }
                Parsed::Osc(body, terminator) => self.handle_osc(&body, terminator),
            }
        }
    }

    fn sync_shell_context(&self, context: ShellContext) {
        let changed = if let Ok(mut slot) = self.shell_context.lock() {
            if *slot != context {
                *slot = context;
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            self.send_event(UserEvent::ShellContextUpdated);
        }
    }

    fn open_code(&self, request: OpenCodeRequest) {
        self.send_event(UserEvent::OpenCode(request));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_finds_csi_and_osc_across_chunks_and_skips_apc() {
        let mut parser = Parser::default();
        let mut seen = Vec::new();
        let mut collect = |item: Parsed| {
            seen.push(match item {
                Parsed::Csi(private, params, final_byte) => {
                    format!(
                        "csi {:?} {params} {}",
                        private.map(char::from),
                        final_byte as char
                    )
                }
                Parsed::Osc(body, _) => format!("osc {body}"),
            })
        };
        parser.feed(
            b"\x1b[?1003;1006h\x1b_Ga=d,i=1;\x1b\\\x1b]52;c;aGk=",
            &mut collect,
        );
        parser.feed(
            b"\x07\x1b[>7u\x1b[2 q\x1b]666;vte.ext.herdr.window=close\x1b\\",
            &mut collect,
        );
        assert_eq!(
            seen,
            [
                "csi Some('?') 1003;1006 h",
                "osc 52;c;aGk=",
                "csi Some('>') 7 u",
                "osc 666;vte.ext.herdr.window=close",
            ]
        );
    }
}
