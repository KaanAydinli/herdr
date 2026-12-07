//! Runs the terminal client inside the herdrapp window instead of a terminal.
//!
//! The event loop is the same one the terminal client runs. Only its edges
//! differ: input arrives from the window as the bytes a kitty-protocol terminal
//! would send, geometry comes from the window, and output goes to the
//! installed [`crate::gui_host::Host`].

// Only the herdrapp window drives this client; server-only builds leave out
// the gui feature.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use super::*;

/// Input from the window to the client loop.
pub(crate) enum WindowInput {
    /// Bytes a host terminal would have written to the client's stdin.
    Bytes(Vec<u8>),
    Resize {
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    },
    /// Wakes the loop so it notices `should_quit`.
    Wake,
}

pub(crate) struct WindowLaunch {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) cell_width_px: u32,
    pub(crate) cell_height_px: u32,
    pub(crate) input: std::sync::mpsc::Receiver<WindowInput>,
    pub(crate) should_quit: Arc<AtomicBool>,
}

pub(super) fn window_input_loop(
    input: std::sync::mpsc::Receiver<WindowInput>,
    events: tokio::sync::mpsc::Sender<ClientLoopEvent>,
    should_quit: &AtomicBool,
) {
    while let Ok(input) = input.recv() {
        let event = match input {
            WindowInput::Bytes(bytes) => ClientLoopEvent::StdinInput(bytes),
            // VTE preview hosts report device-pixel cells with grid mouse
            // reports; the window keeps that contract (not an exact geometry).
            WindowInput::Resize {
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            } => ClientLoopEvent::Resize(cols, rows, cell_width_px, cell_height_px, false),
            WindowInput::Wake => ClientLoopEvent::Timer,
        };
        if events.blocking_send(event).is_err() || should_quit.load(Ordering::Acquire) {
            break;
        }
    }
    should_quit.store(true, Ordering::Release);
    let _ = events.blocking_send(ClientLoopEvent::Timer);
}

/// Runs the client for the window until it detaches, quits or loses Local.
pub(crate) fn run_window_client(launch: WindowLaunch) -> Result<(), String> {
    init_logging();
    let loaded_config = crate::config::Config::load();
    let socket_path = client_socket_path();
    let keybinding_source = client_shell_keybinding_source();
    let startup_config_diagnostic =
        if keybinding_source == shell::ClientShellKeybindingSource::Endpoint {
            crate::config::config_diagnostic_summary_without_keybindings(&loaded_config.diagnostics)
        } else {
            crate::config::config_diagnostic_summary(&loaded_config.diagnostics)
        };
    let shell_config = shell::ClientShellConfig::from_config(&loaded_config.config)
        .with_startup_config_diagnostic(startup_config_diagnostic)
        .with_startup_onboarding(loaded_config.config.should_show_onboarding())
        .with_keybinding_source(keybinding_source)
        .with_process_endpoint_preferences(&socket_path);
    info!(
        machine_switcher = crate::gui_host::active(),
        "window client shell config"
    );
    let mouse_capture = loaded_config.config.ui.mouse_capture;
    let endpoint_keybindings = shell_config.uses_endpoint_keybindings();
    let kitty_graphics_enabled = loaded_config.config.kitty_graphics_enabled();
    let terminal_guard = TerminalGuard::for_window();
    let mouse_scroll_lines = loaded_config.config.ui.mouse_scroll_lines();
    let remote_image_paste_key = client_remote_image_paste_key(&loaded_config.config);
    let loop_config = ClientLoopConfig {
        sound_config: loaded_config.config.ui.sound,
        mouse_scroll_lines,
        redraw_on_focus_gained: loaded_config.config.ui.redraw_on_focus_gained,
        host_cursor: loaded_config.config.ui.host_cursor,
        kitty_graphics_enabled,
        pixel_geometry_enabled: kitty_graphics_enabled,
        pixel_geometry_fallback: kitty_graphics_enabled,
        mouse_capture_active: mouse_capture,
        host_escape_disambiguation_active: terminal_guard.host_escape_disambiguation_active(),
        host_sgr_pixel_mouse: terminal_guard.host_sgr_pixel_mouse(),
        initial_host_input: Vec::new(),
        endpoint_keybindings,
        remote_image_paste_key,
        shell_config: Some(shell_config),
        window_input: None,
    };

    crate::logging::startup("client");
    info!(path = %socket_path.display(), "window client connecting to server");

    let endpoint_catalog = endpoint::EndpointCatalog::load().unwrap_or_else(|error| {
        warn!(%error, "saved SSH endpoint catalog is unavailable");
        endpoint::EndpointCatalog::default()
    });
    let federated = endpoint_catalog.has_enabled_ssh();

    let WindowLaunch {
        cols,
        rows,
        cell_width_px,
        cell_height_px,
        input,
        should_quit,
    } = launch;
    let shell_surface_size = loop_config
        .shell_config
        .as_ref()
        .map(|shell| shell.initial_surface_size(cols, rows));

    let initial = match crate::ipc::connect_local_stream(&socket_path) {
        Ok(mut stream) => match do_handshake(
            &mut stream,
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            HandshakePixelCapabilities {
                exact_geometry: false,
                sgr_mouse: false,
            },
            shell_surface_size,
            endpoint_keybindings,
            loop_config.mouse_capture_active,
            true,
            true,
            &AtomicBool::new(false),
        ) {
            Ok(handshake) => Some((stream, handshake)),
            Err(error) if federated => {
                warn!(%error, "Local handshake failed; keeping saved machines available");
                None
            }
            Err(error) => return Err(error.to_string()),
        },
        Err(error) if federated => {
            warn!(%error, "Local is unavailable; keeping saved machines available");
            None
        }
        Err(error) => return Err(ClientError::ConnectionFailed(error).to_string()),
    };

    // The modes a terminal client enables during setup, said to the window.
    {
        let mut out = crate::gui_host::stdout();
        let _ = crossterm::execute!(
            out,
            crossterm::event::PushKeyboardEnhancementFlags(
                crate::input::ime_compatible_keyboard_enhancement_flags()
            ),
            crossterm::event::EnableBracketedPaste,
            crossterm::event::EnableFocusChange
        );
    }
    let _ = set_mouse_capture(mouse_capture, false);

    let mut loop_config = loop_config;
    loop_config.window_input = Some(input);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let result = rt.block_on(async {
        run_client_loop(
            initial,
            endpoint_catalog,
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            false,
            should_quit,
            loop_config,
            None,
            &terminal_guard,
        )
        .await
    });
    let _ = terminal_guard.restore();
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::logging::shutdown("client");
    match result {
        Ok(()) => Ok(()),
        Err(ClientError::ServerShutdown {
            reason: Some(reason),
        }) if reason == "detached" => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}
