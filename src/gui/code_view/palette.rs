//! Theme bridge between Herdr's live shell `Palette` + `Theme` and the native
//! GUI Code View. Every surface, border, button, tab, and text color derives
//! from Herdr's active palette so the Code View matches the sidebar & git graph.

use egui::{Color32, Context, CornerRadius, FontId, RichText, Stroke, Style, Visuals};

use crate::gui::theme::{Rgb, Theme};
use crate::gui_host::{GuiColor, ShellPalette};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodePalette {
    pub(crate) dark: bool,
    pub(crate) bg: Color32,
    pub(crate) panel_bg: Color32,
    pub(crate) sidebar_bg: Color32,
    pub(crate) active_row_bg: Color32,
    pub(crate) selection_bg: Color32,
    pub(crate) surface0: Color32,
    pub(crate) surface1: Color32,
    pub(crate) surface_dim: Color32,
    pub(crate) accent: Color32,
    pub(crate) accent_fg: Color32,
    pub(crate) text: Color32,
    pub(crate) subtext0: Color32,
    pub(crate) overlay0: Color32,
    pub(crate) overlay1: Color32,
    pub(crate) mauve: Color32,
    pub(crate) green: Color32,
    pub(crate) yellow: Color32,
    pub(crate) red: Color32,
    pub(crate) blue: Color32,
    pub(crate) teal: Color32,
}

fn c32(rgb: Rgb) -> Color32 {
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

fn resolve(color: GuiColor, fallback: Rgb, theme: &Theme) -> Color32 {
    match color {
        GuiColor::Reset => c32(fallback),
        GuiColor::Indexed(idx) => c32(theme.indexed(idx)),
        GuiColor::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}

impl CodePalette {
    pub(crate) fn from_shell(shell: &ShellPalette, theme: &Theme) -> Self {
        let bg = c32(theme.background);
        let panel_bg = resolve(shell.panel_bg, theme.background, theme);
        let sidebar_bg = resolve(shell.sidebar_bg, theme.background, theme);
        let active_row_bg = resolve(shell.active_row_bg, theme.background, theme);
        let selection_bg = resolve(shell.selection_bg, theme.palette[8], theme);
        let surface0 = resolve(shell.surface0, theme.background, theme);
        let surface1 = resolve(shell.surface1, theme.palette[8], theme);
        let surface_dim = resolve(shell.surface_dim, theme.palette[8], theme);
        let accent = resolve(shell.accent, theme.palette[4], theme);
        let accent_fg = resolve(shell.accent_fg, theme.background, theme);
        let text = resolve(shell.text, theme.foreground, theme);
        let subtext0 = resolve(shell.subtext0, theme.foreground, theme);
        let overlay0 = resolve(shell.overlay0, theme.palette[8], theme);
        let overlay1 = resolve(shell.overlay1, theme.foreground, theme);
        let mauve = resolve(shell.mauve, theme.palette[5], theme);
        let green = resolve(shell.green, theme.palette[2], theme);
        let yellow = resolve(shell.yellow, theme.palette[3], theme);
        let red = resolve(shell.red, theme.palette[1], theme);
        let blue = resolve(shell.blue, theme.palette[4], theme);
        let teal = resolve(shell.teal, theme.palette[6], theme);

        Self {
            dark: theme.dark,
            bg,
            panel_bg,
            sidebar_bg,
            active_row_bg,
            selection_bg,
            surface0,
            surface1,
            surface_dim,
            accent,
            accent_fg,
            text,
            subtext0,
            overlay0,
            overlay1,
            mauve,
            green,
            yellow,
            red,
            blue,
            teal,
        }
    }

    /// Configures `egui` visuals and spacing to match Herdr's flat, crisp TUI/GUI chrome.
    pub(crate) fn apply_to_egui(&self, ctx: &Context) {
        let mut visuals = if self.dark {
            Visuals::dark()
        } else {
            Visuals::light()
        };
        visuals.panel_fill = self.bg;
        visuals.window_fill = self.panel_bg;
        visuals.extreme_bg_color = self.panel_bg;
        visuals.faint_bg_color = self.active_row_bg;
        visuals.code_bg_color = self.panel_bg;
        visuals.override_text_color = Some(self.text);
        visuals.hyperlink_color = self.accent;
        visuals.warn_fg_color = self.yellow;
        visuals.error_fg_color = self.red;
        visuals.window_corner_radius = CornerRadius::same(2);
        visuals.window_stroke = Stroke::new(1.0, self.accent);
        visuals.window_shadow = egui::epaint::Shadow::NONE;
        visuals.popup_shadow = egui::epaint::Shadow::NONE;
        visuals.menu_corner_radius = CornerRadius::same(2);

        visuals.selection.bg_fill = self.selection_bg;
        visuals.selection.stroke = Stroke::new(1.0, self.accent);

        // Flat, borderless-at-rest widgets matching Herdr's tab bar and sidebar.
        let r = CornerRadius::same(2);
        visuals.widgets.noninteractive.bg_fill = self.panel_bg;
        visuals.widgets.noninteractive.weak_bg_fill = self.panel_bg;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, self.surface_dim);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.subtext0);
        visuals.widgets.noninteractive.corner_radius = r;

        visuals.widgets.inactive.bg_fill = self.surface0;
        visuals.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        visuals.widgets.inactive.bg_stroke = Stroke::NONE;
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, self.overlay1);
        visuals.widgets.inactive.corner_radius = r;

        visuals.widgets.hovered.bg_fill = self.surface1;
        visuals.widgets.hovered.weak_bg_fill = self.surface0;
        visuals.widgets.hovered.bg_stroke = Stroke::NONE;
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, self.text);
        visuals.widgets.hovered.corner_radius = r;
        visuals.widgets.hovered.expansion = 0.0;

        visuals.widgets.active.bg_fill = self.accent;
        visuals.widgets.active.weak_bg_fill = self.accent;
        visuals.widgets.active.bg_stroke = Stroke::NONE;
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, self.accent_fg);
        visuals.widgets.active.corner_radius = r;
        visuals.widgets.active.expansion = 0.0;

        visuals.widgets.open.bg_fill = self.surface0;
        visuals.widgets.open.weak_bg_fill = self.surface0;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0, self.surface1);
        visuals.widgets.open.fg_stroke = Stroke::new(1.0, self.text);
        visuals.widgets.open.corner_radius = r;

        let mut style = Style {
            visuals,
            ..Default::default()
        };
        style.spacing.item_spacing = egui::vec2(4.0, 2.0);
        style.spacing.button_padding = egui::vec2(6.0, 2.0);
        style.spacing.scroll = egui::style::ScrollStyle {
            floating: true,
            bar_width: 6.0,
            handle_min_length: 20.0,
            bar_inner_margin: 2.0,
            bar_outer_margin: 2.0,
            floating_width: 4.0,
            floating_allocated_width: 0.0,
            foreground_color: false,
            dormant_background_opacity: 0.0,
            active_background_opacity: 0.15,
            interact_background_opacity: 0.25,
            dormant_handle_opacity: 0.28,
            active_handle_opacity: 0.55,
            interact_handle_opacity: 0.85,
        };
        ctx.set_style(style);
    }
}

/// Flat toolbar button styled like Herdr's tab bar controls.
pub(crate) fn flat_button(
    ui: &mut egui::Ui,
    text: &str,
    active: bool,
    enabled: bool,
    pal: &CodePalette,
) -> egui::Response {
    let fg = if !enabled {
        pal.overlay0
    } else if active {
        pal.accent_fg
    } else {
        pal.overlay1
    };
    let fill = if active {
        pal.accent
    } else {
        Color32::TRANSPARENT
    };
    let btn = egui::Button::new(RichText::new(text).font(FontId::monospace(12.0)).color(fg))
        .fill(fill)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(2));
    ui.add_enabled(enabled, btn)
}

/// Truncates `text` to fit within `max_width` logical pixels, appending `…` cleanly.
pub(crate) fn truncate_to_width(
    ui: &egui::Ui,
    text: &str,
    font_id: &FontId,
    max_width: f32,
) -> String {
    if max_width <= 8.0 || text.is_empty() {
        return String::new();
    }
    let measure = |s: &str| {
        ui.fonts(|f| {
            f.layout_no_wrap(s.to_owned(), font_id.clone(), Color32::WHITE)
                .size()
                .x
        })
    };
    if measure(text) <= max_width {
        return text.to_owned();
    }
    let ellipsis = "…";
    let ellipsis_w = measure(ellipsis);
    if ellipsis_w >= max_width {
        return ellipsis.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect();
        if measure(&candidate) + ellipsis_w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push('…');
    out
}

/// Keeps the trailing end of a long path (`…/depression/report.pdf`).
pub(crate) fn path_tail(path: &str, max_chars: usize) -> String {
    let count = path.chars().count();
    if count <= max_chars || max_chars < 4 {
        return path.to_owned();
    }
    let tail: String = path.chars().skip(count - (max_chars - 1)).collect();
    format!("…{tail}")
}
