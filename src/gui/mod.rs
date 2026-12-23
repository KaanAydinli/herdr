//! herdrapp: Herdr's own client in a native window instead of a terminal.
//!
//! The window runs the same client event loop as the terminal client (see
//! [`crate::client::run_window_client`]) and draws its frames with a GPU cell
//! renderer. The look copies the Herdr Victus VTE window: font, palette,
//! I-beam cursor, borderless maximized window with Herdr-drawn controls.

mod boxdraw;
mod clipboard;
mod code_view;
mod font;
mod host;
mod keys;
mod render;
mod theme;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window, WindowId};

use crate::client::{WindowInput, WindowLaunch};
use crate::gui_host::ShellContext;

use code_view::CodeViewManager;
use host::{Shared, UserEvent, WindowRequest};
use render::{EguiPaint, Renderer};
use theme::Theme;

/// The Victus window's default zoom (`set_font_scale(1.1)`).
const DEFAULT_ZOOM: f32 = 1.1;
const BLINK_HALF_PERIOD: Duration = Duration::from_millis(600);
const BLINK_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const APP_ID: &str = "dev.herdr.App";

/// Whether this process was started as herdrapp.
pub(crate) fn invoked(args: &[String]) -> bool {
    let program = args
        .first()
        .map(|arg| {
            std::path::Path::new(arg)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_owned()
        })
        .unwrap_or_default();
    program == "herdrapp" || args.get(1).is_some_and(|arg| arg == "gui")
}

struct Voice {
    child: std::process::Child,
}

impl Voice {
    /// The Victus window's voice client, unless one is already running.
    fn start() -> Option<Self> {
        let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
        let script = home.join("voice_client.py");
        if !script.is_file() || std::env::var_os("HERDRAPP_NO_VOICE").is_some() {
            return None;
        }
        let running = std::process::Command::new("pgrep")
            .args(["-f", "voice_client.py"])
            .output()
            .is_ok_and(|output| output.status.success());
        if running {
            tracing::info!("voice client already running; not starting another");
            return None;
        }
        let log_dir = home.join(".local/state/herdrapp");
        let _ = std::fs::create_dir_all(&log_dir);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("voice.log"))
            .ok()?;
        let mut command = std::process::Command::new("/usr/bin/python3");
        command
            .arg("-u")
            .arg(&script)
            .args(["--ssh", "victus"])
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().ok()?)
            .stderr(log);
        use std::os::unix::process::CommandExt as _;
        // SAFETY: setsid and prctl are async-signal-safe and touch only the child.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let child = command.spawn().ok()?;
        Some(Self { child })
    }

    fn stop(mut self) {
        let pid = self.child.id() as i32;
        // SAFETY: signalling the voice client's own process group.
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // SAFETY: as above.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

struct App {
    shared: Arc<Shared>,
    theme: Theme,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    egui_ctx: egui::Context,
    egui_winit: Option<egui_winit::State>,
    code_view: CodeViewManager,
    shell_context: ShellContext,
    egui_pointer_captured: bool,
    zoom: f32,
    grid: (u16, u16),
    geometry: (u16, u16, u32, u32),
    modifiers: ModifiersState,
    pointer: Option<(u16, u16)>,
    pointer_pixels: PhysicalPosition<f64>,
    buttons: Vec<u32>,
    wheel_pixels: (f64, f64),
    focused: bool,
    cursor_on: bool,
    blink_deadline: Option<Instant>,
    last_activity: Instant,
    should_quit: Arc<AtomicBool>,
    client: Option<std::thread::JoinHandle<()>>,
    voice: Option<Voice>,
    screenshot: Arc<AtomicBool>,
    exited: bool,
}

impl App {
    /// Pango's logical font size: points at 96 dpi, times the window's zoom.
    fn logical_size(&self) -> f32 {
        self.theme.font_points * 96.0 / 72.0 * self.zoom
    }

    fn load_fonts(&self, scale: f64) -> Option<font::Fonts> {
        let scale = scale as f32;
        font::Fonts::new(&self.theme.font_family, self.logical_size(), scale)
            .or_else(|| font::Fonts::new("monospace", self.logical_size(), scale))
    }

    fn compute_grid(&self) -> Option<(u16, u16, u32, u32)> {
        let renderer = self.renderer.as_ref()?;
        let metrics = renderer.metrics();
        let (width, height) = renderer.surface_size();
        let cols = font::CellMetrics::fit(width, metrics.pitch_x).min(u32::from(u16::MAX)) as u16;
        let rows = font::CellMetrics::fit(height, metrics.pitch_y).min(u32::from(u16::MAX)) as u16;
        let (cell_width, cell_height) = metrics.reported();
        Some((cols, rows, cell_width, cell_height))
    }

    /// Reports the grid to the client when the cell count or cell size changed.
    fn sync_grid(&mut self) {
        let Some(geometry) = self.compute_grid() else {
            return;
        };
        let (cols, rows, cell_width, cell_height) = geometry;
        self.shared
            .set_geometry(cols, rows, cell_width, cell_height);
        if geometry != self.geometry {
            self.geometry = geometry;
            self.grid = (cols, rows);
            self.shared.send_input(WindowInput::Resize {
                cols,
                rows,
                cell_width_px: cell_width,
                cell_height_px: cell_height,
            });
        }
    }

    fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom.clamp(0.25, 4.0);
        let Some(window) = self.window.clone() else {
            return;
        };
        if let Some(fonts) = self.load_fonts(window.scale_factor()) {
            if let Some(renderer) = self.renderer.as_mut() {
                renderer.set_fonts(fonts);
            }
        }
        self.sync_grid();
        window.request_redraw();
    }

    fn send(&self, bytes: Vec<u8>) {
        self.shared.send_input(WindowInput::Bytes(bytes));
    }

    fn activity(&mut self) {
        self.last_activity = Instant::now();
        self.cursor_on = true;
        self.blink_deadline = Some(self.last_activity + BLINK_HALF_PERIOD);
    }

    fn paste(&self) {
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            if let Some(text) = clipboard::paste_text() {
                shared.send_input(WindowInput::Bytes(paste_bytes(&shared, &text)));
            }
        });
    }

    fn mouse_report(&self, button: u32, release: bool) {
        let Some((col, row)) = self.pointer else {
            return;
        };
        if self.shared.modes.mouse_tracking.load(Ordering::Acquire) == 0 {
            return;
        }
        self.send(keys::encode_mouse(
            button,
            col,
            row,
            self.modifiers,
            release,
        ));
    }

    fn cell_at(&self, position: PhysicalPosition<f64>) -> Option<(u16, u16)> {
        let metrics = self.renderer.as_ref()?.metrics();
        let col = metrics.col_at(position.x).min(usize::from(u16::MAX)) as u16;
        let row = metrics.row_at(position.y).min(usize::from(u16::MAX)) as u16;
        Some((
            col.min(self.grid.0.saturating_sub(1)),
            row.min(self.grid.1.saturating_sub(1)),
        ))
    }

    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        self.should_quit.store(true, Ordering::Release);
        self.shared.send_input(WindowInput::Wake);
        if let Some(client) = self.client.take() {
            let deadline = Instant::now() + Duration::from_millis(800);
            while !client.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if let Some(voice) = self.voice.take() {
            voice.stop();
        }
        event_loop.exit();
    }

    fn launch_client(&mut self) {
        let Some((cols, rows, cell_width, cell_height)) = self.compute_grid() else {
            return;
        };
        self.grid = (cols, rows);
        self.geometry = (cols, rows, cell_width, cell_height);
        self.shared
            .set_geometry(cols, rows, cell_width, cell_height);
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        self.shared.set_input(input_tx);
        let launch = WindowLaunch {
            cols,
            rows,
            cell_width_px: cell_width,
            cell_height_px: cell_height,
            input: input_rx,
            should_quit: self.should_quit.clone(),
        };
        let shared = self.shared.clone();
        self.client = std::thread::Builder::new()
            .name("herdr-client".into())
            .spawn(move || {
                let result = crate::client::run_window_client(launch);
                shared.send_event(UserEvent::ClientExited(result));
            })
            .ok();
    }

    fn pane_rect_physical(&self) -> Option<[f32; 4]> {
        let renderer = self.renderer.as_ref()?;
        let metrics = renderer.metrics();
        let (x, y, w, h) = self.shell_context.pane_rect;
        if w == 0 || h == 0 {
            return None;
        }
        let (surf_w, surf_h) = renderer.surface_size();
        let px_x = metrics.x(usize::from(x));
        let px_y = metrics.y(usize::from(y));
        let px_right = metrics
            .x(usize::from(x.saturating_add(w)))
            .min(surf_w as f32);
        let px_bottom = metrics
            .y(usize::from(y.saturating_add(h)))
            .min(surf_h as f32);
        let px_w = (px_right - px_x).max(0.0);
        let px_h = (px_bottom - px_y).max(0.0);
        (px_w > 4.0 && px_h > 4.0).then_some([px_x, px_y, px_w, px_h])
    }

    fn overlay_scissor(&self) -> Option<[u32; 4]> {
        if !self.shell_context.has_overlay {
            return None;
        }
        let renderer = self.renderer.as_ref()?;
        let metrics = renderer.metrics();
        let (surf_w, surf_h) = renderer.surface_size();
        let (ox, oy, ow, oh) = self.shell_context.overlay_rect?;
        if ow == 0 || oh == 0 {
            return None;
        }
        let sx = (metrics.x(usize::from(ox)).max(0.0) as u32).min(surf_w);
        let sy = (metrics.y(usize::from(oy)).max(0.0) as u32).min(surf_h);
        let ex = (metrics.x(usize::from(ox.saturating_add(ow))).ceil() as u32).min(surf_w);
        let ey = (metrics.y(usize::from(oy.saturating_add(oh))).ceil() as u32).min(surf_h);
        let sw = ex.saturating_sub(sx);
        let sh = ey.saturating_sub(sy);
        (sw > 0 && sh > 0).then_some([sx, sy, sw, sh])
    }

    fn point_in_pane(&self, pos: PhysicalPosition<f64>) -> bool {
        let Some([x, y, w, h]) = self.pane_rect_physical() else {
            return false;
        };
        let px = pos.x as f32;
        let py = pos.y as f32;
        px >= x && py >= y && px < x + w && py < y + h
    }

    fn code_view_active(&self) -> bool {
        self.code_view.is_visible(&self.shell_context) && self.pane_rect_physical().is_some()
    }

    fn draw(&mut self) {
        let capture = self.screenshot.swap(false, Ordering::AcqRel);
        let Some(window) = self.window.clone() else {
            return;
        };
        if self.code_view.poll(&self.egui_ctx) {
            window.request_redraw();
        }
        let scale_factor = window.scale_factor() as f32;
        let pane_logical = if self.code_view_active() {
            self.pane_rect_physical().map(|[x, y, w, h]| {
                egui::Rect::from_min_size(
                    egui::pos2(x / scale_factor, y / scale_factor),
                    egui::vec2(w / scale_factor, h / scale_factor),
                )
            })
        } else {
            None
        };
        let overlay_scissor = self.overlay_scissor();
        let egui_output =
            if let (Some(pane_rect), Some(egui_winit)) = (pane_logical, self.egui_winit.as_mut()) {
                let raw_input = egui_winit.take_egui_input(&window);
                let mut still_visible = true;
                let full_output = self.egui_ctx.run(raw_input, |ctx| {
                    still_visible =
                        self.code_view
                            .show(ctx, &self.shell_context, &self.theme, pane_rect);
                });
                egui_winit.handle_platform_output(&window, full_output.platform_output);
                if !still_visible {
                    self.egui_pointer_captured = false;
                    window.set_cursor(CursorIcon::Default);
                    window.request_redraw();
                    None
                } else {
                    if full_output
                        .viewport_output
                        .values()
                        .any(|out| out.repaint_delay <= Duration::from_millis(50))
                    {
                        window.request_redraw();
                    }
                    let primitives = self
                        .egui_ctx
                        .tessellate(full_output.shapes, full_output.pixels_per_point);
                    Some((
                        full_output.textures_delta,
                        primitives,
                        full_output.pixels_per_point,
                    ))
                }
            } else {
                None
            };

        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        {
            let Ok(screen) = self.shared.screen.lock() else {
                return;
            };
            renderer.prepare(&screen, self.cursor_on, self.focused);
        }
        let (surf_w, surf_h) = renderer.surface_size();
        let image =
            if let Some((ref textures_delta, ref primitives, pixels_per_point)) = egui_output {
                renderer.render(
                    capture,
                    Some(EguiPaint {
                        textures_delta,
                        primitives,
                        screen_descriptor: egui_wgpu::ScreenDescriptor {
                            size_in_pixels: [surf_w, surf_h],
                            pixels_per_point,
                        },
                        overlay_scissor,
                    }),
                )
            } else {
                renderer.render(capture, None)
            };
        if let Some(image) = image {
            let path = std::env::var_os("HERDRAPP_SHOT")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    std::env::var_os("XDG_RUNTIME_DIR")
                        .map(|dir| std::path::PathBuf::from(dir).join("herdrapp-shot.png"))
                });
            if let Some(path) = path {
                // Write beside the target, then rename, so readers never see a partial file.
                let partial = path.with_extension("partial.png");
                let saved = image
                    .save(&partial)
                    .map_err(|error| error.to_string())
                    .and_then(|()| std::fs::rename(&partial, &path).map_err(|e| e.to_string()));
                if let Err(error) = saved {
                    tracing::warn!(%error, "screenshot failed");
                }
            }
        }
    }

    /// Test hook: `click COL ROW [BUTTON]`, `bytes ESCAPED`, `shot`.
    fn test_command(&mut self, line: &str) {
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("click") => {
                let col = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let row = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let button = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                self.send(keys::encode_mouse(
                    button,
                    col,
                    row,
                    ModifiersState::empty(),
                    false,
                ));
                self.send(keys::encode_mouse(
                    button,
                    col,
                    row,
                    ModifiersState::empty(),
                    true,
                ));
            }
            Some("move") => {
                let col = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let row = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                self.send(keys::encode_mouse(
                    35,
                    col,
                    row,
                    ModifiersState::empty(),
                    false,
                ));
            }
            Some("bytes") => {
                let rest = line
                    .trim_start()
                    .strip_prefix("bytes")
                    .unwrap_or("")
                    .trim_start();
                self.send(unescape(rest));
            }
            Some("shot") => {
                self.screenshot.store(true, Ordering::Release);
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            _ => {}
        }
    }
}

fn unescape(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            let mut buf = [0; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('e') => out.push(0x1b),
            Some('r') => out.push(b'\r'),
            Some('n') => out.push(b'\n'),
            Some('t') => out.push(b'\t'),
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                    out.push(byte);
                }
            }
            Some(other) => out.push(other as u8),
            None => {}
        }
    }
    out
}

fn paste_bytes(shared: &Shared, text: &str) -> Vec<u8> {
    if shared.modes.bracketed_paste.load(Ordering::Acquire) {
        let clean = text.replace("\x1b[201~", "");
        format!("\x1b[200~{clean}\x1b[201~").into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

/// Quotes a dropped path the way GTK terminals paste it.
fn quote_path(path: &std::path::Path) -> String {
    let text = path.to_string_lossy();
    if text
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || "/._-+,:@%".contains(ch))
    {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let mut attributes = Window::default_attributes()
            .with_title("Herdr")
            .with_decorations(false)
            .with_maximized(true)
            .with_inner_size(winit::dpi::LogicalSize::new(1200.0, 800.0));
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            attributes = winit::platform::wayland::WindowAttributesExtWayland::with_name(
                attributes, APP_ID, APP_ID,
            );
        } else {
            attributes =
                winit::platform::x11::WindowAttributesExtX11::with_name(attributes, APP_ID, APP_ID);
        }
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                eprintln!("herdrapp: cannot open a window: {error}");
                event_loop.exit();
                return;
            }
        };
        window.set_cursor(CursorIcon::Default);
        let Some(fonts) = self.load_fonts(window.scale_factor()) else {
            eprintln!("herdrapp: no usable monospace font");
            event_loop.exit();
            return;
        };
        match Renderer::new(window.clone(), fonts, self.theme.clone()) {
            Ok(renderer) => self.renderer = Some(renderer),
            Err(error) => {
                eprintln!("herdrapp: cannot start the GPU renderer: {error}");
                event_loop.exit();
                return;
            }
        }
        CodeViewManager::configure_egui(&self.egui_ctx, &self.theme.font_family);
        let egui_winit = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        self.egui_winit = Some(egui_winit);
        self.window = Some(window.clone());
        self.launch_client();
        self.voice = Voice::start();
        self.activity();
        window.request_redraw();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Redraw => {
                self.shared.redraw_taken();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            UserEvent::Window(request) => {
                let Some(window) = self.window.clone() else {
                    return;
                };
                match request {
                    WindowRequest::Minimize => window.set_minimized(true),
                    WindowRequest::ToggleMaximize => window.set_maximized(!window.is_maximized()),
                    WindowRequest::Move => {
                        let _ = window.drag_window();
                    }
                    WindowRequest::Close => self.quit(event_loop),
                }
            }
            UserEvent::Title(title) => {
                if let Some(window) = &self.window {
                    window.set_title(if title.is_empty() { "Herdr" } else { &title });
                }
            }
            UserEvent::ClientExited(result) => {
                self.client = None;
                match result {
                    Ok(()) => {
                        self.exited = true;
                        self.quit(event_loop);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "client ended");
                        self.shared.show_message(&[
                            "",
                            "  Herdr disconnected.",
                            "",
                            &format!("  {error}"),
                            "",
                            "  Close and reopen this window to reconnect.",
                        ]);
                    }
                }
            }
            UserEvent::ShellContextUpdated => {
                if let Ok(ctx) = self.shared.shell_context.lock() {
                    self.shell_context = ctx.clone();
                }
                self.code_view.sync_context(&self.shell_context);
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            UserEvent::OpenCode(request) => {
                self.code_view.open(request);
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            UserEvent::Test(line) => self.test_command(&line),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // Keep pointer coordinates and modifiers updated regardless of routing.
        if let WindowEvent::CursorMoved { position, .. } = &event {
            self.pointer_pixels = *position;
        }
        if let WindowEvent::ModifiersChanged(modifiers) = &event {
            self.modifiers = modifiers.state();
        }
        if self.code_view_active() && !self.shell_context.has_overlay {
            let route_to_egui = match &event {
                WindowEvent::CursorMoved { position, .. } => {
                    self.egui_pointer_captured || self.point_in_pane(*position)
                }
                WindowEvent::MouseInput { state, .. } => {
                    let inside = self.point_in_pane(self.pointer_pixels);
                    if *state == ElementState::Pressed && inside {
                        self.egui_pointer_captured = true;
                        true
                    } else if *state == ElementState::Released && self.egui_pointer_captured {
                        self.egui_pointer_captured = false;
                        true
                    } else {
                        inside
                    }
                }
                WindowEvent::MouseWheel { .. } => self.point_in_pane(self.pointer_pixels),
                WindowEvent::KeyboardInput { .. }
                | WindowEvent::Ime(_)
                | WindowEvent::ModifiersChanged(_) => true,
                _ => false,
            };
            if route_to_egui {
                if let (Some(window), Some(egui_winit)) =
                    (self.window.as_ref(), self.egui_winit.as_mut())
                {
                    let _ = egui_winit.on_window_event(window, &event);
                    window.request_redraw();
                }
                if !matches!(event, WindowEvent::ModifiersChanged(_)) {
                    return;
                }
            } else if matches!(event, WindowEvent::CursorMoved { .. }) {
                if let Some(window) = &self.window {
                    window.set_cursor(CursorIcon::Default);
                }
            }
        } else if self.egui_pointer_captured {
            self.egui_pointer_captured = false;
        }

        match event {
            WindowEvent::CloseRequested => self.quit(event_loop),
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size.width, size.height);
                }
                self.sync_grid();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(fonts) = self.load_fonts(scale_factor) {
                    if let Some(renderer) = self.renderer.as_mut() {
                        renderer.set_fonts(fonts);
                    }
                }
                self.sync_grid();
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if self.shared.modes.focus_events.load(Ordering::Acquire) {
                    self.send(if focused {
                        b"\x1b[I".to_vec()
                    } else {
                        b"\x1b[O".to_vec()
                    });
                }
                self.activity();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                if is_synthetic {
                    return;
                }
                let mods = self.modifiers;
                let pressed = event.state == ElementState::Pressed;
                if pressed && mods.control_key() && !mods.alt_key() {
                    let zoom = match &event.logical_key {
                        Key::Character(text) if !mods.shift_key() || text == "+" => {
                            match text.as_str() {
                                "+" | "=" => Some(self.zoom * 1.1),
                                "-" | "_" => Some(self.zoom / 1.1),
                                "0" => Some(DEFAULT_ZOOM),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some(zoom) = zoom {
                        self.set_zoom(zoom);
                        return;
                    }
                    if mods.shift_key() {
                        if let Key::Character(text) = event.key_without_modifiers_compat() {
                            match text.as_str() {
                                "v" => {
                                    self.paste();
                                    return;
                                }
                                // VTE's copy of its own selection: Herdr keeps
                                // its selection itself, so there is nothing to copy.
                                "c" => return,
                                _ => {}
                            }
                        }
                    }
                }
                if pressed && matches!(event.logical_key, Key::Named(NamedKey::Paste)) {
                    self.paste();
                    return;
                }
                let flags = self.shared.modes.kitty_flags.load(Ordering::Acquire);
                if let Some(bytes) = keys::encode_key(&event, mods, flags) {
                    self.send(bytes);
                }
                if pressed {
                    self.activity();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer_pixels = position;
                let cell = self.cell_at(position);
                if cell == self.pointer {
                    return;
                }
                self.pointer = cell;
                let tracking = self.shared.modes.mouse_tracking.load(Ordering::Acquire);
                match (tracking, self.buttons.last()) {
                    (1002 | 1003, Some(&button)) => self.mouse_report(32 + button, false),
                    (1003, None) => self.mouse_report(35, false),
                    _ => {}
                }
            }
            WindowEvent::CursorLeft { .. } => {}
            WindowEvent::MouseInput { state, button, .. } => {
                let code = match button {
                    MouseButton::Left => 0,
                    MouseButton::Middle => 1,
                    MouseButton::Right => 2,
                    MouseButton::Back => 128,
                    MouseButton::Forward => 129,
                    MouseButton::Other(_) => return,
                };
                if self.pointer.is_none() {
                    self.pointer = self.cell_at(self.pointer_pixels);
                }
                match state {
                    ElementState::Pressed => {
                        self.buttons.retain(|held| *held != code);
                        self.buttons.push(code);
                        self.mouse_report(code, false);
                    }
                    ElementState::Released => {
                        self.buttons.retain(|held| *held != code);
                        self.mouse_report(code, true);
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let Some(metrics) = self.renderer.as_ref().map(Renderer::metrics) else {
                    return;
                };
                let (lines_x, lines_y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (f64::from(x), f64::from(y)),
                    MouseScrollDelta::PixelDelta(pixels) => {
                        self.wheel_pixels.0 += pixels.x;
                        self.wheel_pixels.1 += pixels.y;
                        let step_x = f64::from(metrics.pitch_x);
                        let step_y = f64::from(metrics.pitch_y);
                        let lines_x = (self.wheel_pixels.0 / step_x).trunc();
                        let lines_y = (self.wheel_pixels.1 / step_y).trunc();
                        self.wheel_pixels.0 -= lines_x * step_x;
                        self.wheel_pixels.1 -= lines_y * step_y;
                        (lines_x, lines_y)
                    }
                };
                for _ in 0..(lines_y.abs().round() as u32).min(32) {
                    self.mouse_report(if lines_y > 0.0 { 64 } else { 65 }, false);
                }
                for _ in 0..(lines_x.abs().round() as u32).min(32) {
                    self.mouse_report(if lines_x > 0.0 { 67 } else { 66 }, false);
                }
            }
            WindowEvent::DroppedFile(path) => {
                let text = quote_path(&path);
                self.send(paste_bytes(&self.shared, &text));
            }
            WindowEvent::RedrawRequested => self.draw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let blinking = self.focused && now.duration_since(self.last_activity) < BLINK_TIMEOUT;
        if !blinking {
            if !self.cursor_on {
                self.cursor_on = true;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            self.blink_deadline = None;
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        let deadline = *self.blink_deadline.get_or_insert(now + BLINK_HALF_PERIOD);
        if now >= deadline {
            self.cursor_on = !self.cursor_on;
            self.blink_deadline = Some(now + BLINK_HALF_PERIOD);
            let blinks = self
                .shared
                .screen
                .lock()
                .ok()
                .and_then(|screen| screen.cursor.clone())
                .is_some_and(|cursor| cursor.visible && matches!(cursor.shape, 0 | 1 | 3 | 5));
            if blinks {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            } else {
                self.cursor_on = true;
            }
        }
        if let Some(deadline) = self.blink_deadline {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        }
    }
}

/// `key_without_modifiers` lives behind a platform trait; keep the call in one place.
trait KeyWithoutModifiers {
    fn key_without_modifiers_compat(&self) -> Key;
}

impl KeyWithoutModifiers for winit::event::KeyEvent {
    fn key_without_modifiers_compat(&self) -> Key {
        winit::platform::modifier_supplement::KeyEventExtModifierSupplement::key_without_modifiers(
            self,
        )
    }
}

fn ensure_local_server() {
    match crate::server::autodetect::is_server_listening() {
        Ok(true) => {}
        _ => {
            // Start the herdr binary next to herdrapp, so `ps` and updates see
            // the usual server process.
            let exe = std::env::current_exe().ok();
            let sibling = exe
                .as_ref()
                .and_then(|exe| exe.parent())
                .map(|dir| dir.join("herdr"))
                .filter(|path| path.is_file());
            let Some(server) = sibling.or(exe) else {
                return;
            };
            match crate::server::autodetect::spawn_server_daemon_from(server) {
                Ok(_) => {
                    let _ = crate::server::autodetect::wait_for_server_socket(
                        &crate::server::socket_paths::client_socket_path(),
                        crate::server::autodetect::SERVER_READY_TIMEOUT,
                    );
                }
                Err(error) => tracing::warn!(%error, "could not start the local server"),
            }
        }
    }
}

fn watch_test_input(proxy: EventLoopProxy<UserEvent>) {
    let Some(path) = std::env::var_os("HERDRAPP_TEST_INPUT") else {
        return;
    };
    std::thread::spawn(move || loop {
        let Ok(file) = std::fs::File::open(&path) else {
            return;
        };
        use std::io::BufRead as _;
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else {
                break;
            };
            if proxy.send_event(UserEvent::Test(line)).is_err() {
                return;
            }
        }
    });
}

pub(crate) fn run() -> std::io::Result<()> {
    ensure_local_server();
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(std::io::Error::other)?;
    let proxy = event_loop.create_proxy();
    let theme = Theme::load();
    let shared = Shared::new(proxy.clone(), theme.clone());
    crate::gui_host::install(shared.clone());

    let screenshot = Arc::new(AtomicBool::new(false));
    {
        let screenshot = screenshot.clone();
        let proxy = proxy.clone();
        if let Ok(mut signals) = signal_hook::iterator::Signals::new([signal_hook::consts::SIGUSR1])
        {
            std::thread::spawn(move || {
                for _ in signals.forever() {
                    screenshot.store(true, Ordering::Release);
                    let _ = proxy.send_event(UserEvent::Redraw);
                }
            });
        }
    }
    let wake_proxy = proxy.clone();
    let code_view = CodeViewManager::new(Arc::new(move || {
        let _ = wake_proxy.send_event(UserEvent::Redraw);
    }));
    watch_test_input(proxy);

    let mut app = App {
        shared,
        theme,
        window: None,
        renderer: None,
        egui_ctx: egui::Context::default(),
        egui_winit: None,
        code_view,
        shell_context: ShellContext::default(),
        egui_pointer_captured: false,
        zoom: DEFAULT_ZOOM,
        grid: (0, 0),
        geometry: (0, 0, 0, 0),
        modifiers: ModifiersState::empty(),
        pointer: None,
        pointer_pixels: PhysicalPosition::new(0.0, 0.0),
        buttons: Vec::new(),
        wheel_pixels: (0.0, 0.0),
        focused: true,
        cursor_on: true,
        blink_deadline: None,
        last_activity: Instant::now(),
        should_quit: Arc::new(AtomicBool::new(false)),
        client: None,
        voice: None,
        screenshot,
        exited: false,
    };
    event_loop
        .run_app(&mut app)
        .map_err(std::io::Error::other)?;
    let _ = app.exited;
    Ok(())
}
