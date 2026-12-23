//! Native right-side file explorer tree matching Herdr's sidebar & git graph aesthetic.
//!
//! Every row is strictly fixed-height, left-aligned, clipped to the sidebar width,
//! and truncated with an ellipsis when a filename is long — so filenames never
//! distort row widths, wrap awkwardly, or shrink neighboring controls.

use std::collections::{HashMap, HashSet};

use egui::{
    Align2, Color32, CornerRadius, FontId, Frame, Margin, Pos2, Rect, RichText, ScrollArea, Sense,
    Ui, Vec2,
};

use super::backend::{self, DirEntry};
use super::palette::{flat_button, truncate_to_width, CodePalette};

const ROW_HEIGHT: f32 = 22.0;

pub(crate) enum ExplorerAction {
    OpenFile(String),
    LoadDir(String),
    ChangeRoot(String),
    Refresh,
    NewFile(String),
    NewFolder(String),
    Rename { path: String, name: String },
    Delete { path: String, name: String },
}

pub(crate) struct FileExplorer {
    pub(crate) root: String,
    pub(crate) open_dirs: HashSet<String>,
    pub(crate) entries_by_dir: HashMap<String, Vec<DirEntry>>,
    pub(crate) loading_dirs: HashSet<String>,
    pub(crate) error: Option<String>,
    pub(crate) filter: String,
}

impl FileExplorer {
    pub(crate) fn new(root: String) -> Self {
        let mut open_dirs = HashSet::new();
        open_dirs.insert(root.clone());
        Self {
            root,
            open_dirs,
            entries_by_dir: HashMap::new(),
            loading_dirs: HashSet::new(),
            error: None,
            filter: String::new(),
        }
    }

    pub(crate) fn apply_dir(&mut self, requested: &str, canonical: String, entries: Vec<DirEntry>) {
        self.loading_dirs.remove(requested);
        self.loading_dirs.remove(&canonical);
        if requested == self.root && canonical != self.root {
            self.open_dirs.remove(&self.root);
            self.root = canonical.clone();
            self.open_dirs.insert(canonical.clone());
        }
        self.entries_by_dir.insert(canonical, entries);
        self.error = None;
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut Ui,
        active_file: Option<&str>,
        pal: &CodePalette,
    ) -> Option<ExplorerAction> {
        let mut action = None;
        let total_w = ui.available_width();
        let total_h = ui.available_height();

        Frame::NONE
            .fill(pal.sidebar_bg)
            .inner_margin(Margin::ZERO)
            .show(ui, |ui| {
                ui.set_min_size(Vec2::new(total_w, total_h));
                ui.set_max_size(Vec2::new(total_w, total_h));
                ui.spacing_mut().item_spacing = Vec2::new(2.0, 0.0);

                // Section header styled like Herdr's "spaces" / "agents" / "graph" headers.
                Frame::NONE
                    .fill(pal.sidebar_bg)
                    .inner_margin(Margin {
                        left: 10,
                        right: 6,
                        top: 6,
                        bottom: 4,
                    })
                    .show(ui, |ui| {
                        ui.set_width((total_w - 16.0).max(40.0));
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("files")
                                    .font(FontId::monospace(12.0))
                                    .strong()
                                    .color(pal.overlay0),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if flat_button(ui, "↻", false, true, pal)
                                        .on_hover_text("Refresh")
                                        .clicked()
                                    {
                                        action = Some(ExplorerAction::Refresh);
                                    }
                                    if flat_button(ui, "+d", false, true, pal)
                                        .on_hover_text("New folder")
                                        .clicked()
                                    {
                                        action = Some(ExplorerAction::NewFolder(self.root.clone()));
                                    }
                                    if flat_button(ui, "+f", false, true, pal)
                                        .on_hover_text("New file")
                                        .clicked()
                                    {
                                        action = Some(ExplorerAction::NewFile(self.root.clone()));
                                    }
                                    if let Some(parent) = backend::parent_dir(&self.root) {
                                        if flat_button(ui, "..", false, true, pal)
                                            .on_hover_text(format!("Up to {parent}"))
                                            .clicked()
                                        {
                                            action = Some(ExplorerAction::ChangeRoot(parent));
                                        }
                                    }
                                },
                            );
                        });
                    });

                // Current root folder label (strictly truncated so long names never shift layout)
                {
                    let root_name = backend::file_name(&self.root);
                    let font = FontId::monospace(12.0);
                    let label = truncate_to_width(ui, root_name, &font, (total_w - 20.0).max(20.0));
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(total_w, 18.0), Sense::hover());
                    ui.painter().text(
                        Pos2::new(rect.min.x + 10.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        label,
                        font,
                        pal.mauve,
                    );
                    resp.on_hover_text(&self.root);
                }

                // Compact flat filter input
                Frame::NONE
                    .inner_margin(Margin {
                        left: 8,
                        right: 8,
                        top: 3,
                        bottom: 5,
                    })
                    .show(ui, |ui| {
                        let input_w = (total_w - 16.0).max(40.0);
                        ui.add_sized(
                            Vec2::new(input_w, 22.0),
                            egui::TextEdit::singleline(&mut self.filter)
                                .font(FontId::monospace(12.0))
                                .hint_text(RichText::new("filter…").color(pal.overlay0)),
                        );
                    });

                // Subtle 1px divider (matching Herdr's ─ rule in sidebar/graph)
                let (div_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, 1.0), Sense::hover());
                ui.painter().rect_filled(div_rect, 0.0, pal.surface_dim);

                if let Some(err) = &self.error {
                    Frame::NONE.inner_margin(Margin::same(8)).show(ui, |ui| {
                        ui.label(
                            RichText::new(err)
                                .font(FontId::monospace(11.5))
                                .color(pal.red),
                        );
                    });
                }

                let filter = self.filter.trim().to_lowercase();
                let tree_h = ui.available_height().max(20.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(total_w, tree_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_clip_rect(ui.max_rect());
                        ScrollArea::vertical()
                            .id_salt(("explorer-tree", &self.root))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = Vec2::ZERO;
                                let root = self.root.clone();
                                self.show_dir(
                                    ui,
                                    &root,
                                    0,
                                    total_w,
                                    active_file,
                                    &filter,
                                    pal,
                                    &mut action,
                                );
                            });
                    },
                );
            });
        action
    }

    #[allow(clippy::too_many_arguments)]
    fn show_dir(
        &mut self,
        ui: &mut Ui,
        dir: &str,
        depth: usize,
        row_width: f32,
        active_file: Option<&str>,
        filter: &str,
        pal: &CodePalette,
        action: &mut Option<ExplorerAction>,
    ) {
        if self.loading_dirs.contains(dir) && !self.entries_by_dir.contains_key(dir) {
            let (rect, _) =
                ui.allocate_exact_size(Vec2::new(row_width, ROW_HEIGHT), Sense::hover());
            let indent = 10.0 + (depth.min(8) as f32) * 12.0;
            ui.painter().text(
                Pos2::new(rect.min.x + indent, rect.center().y),
                Align2::LEFT_CENTER,
                "Loading…",
                FontId::monospace(12.0),
                pal.overlay0,
            );
            return;
        }
        let Some(entries) = self.entries_by_dir.get(dir).cloned() else {
            return;
        };
        let font = FontId::monospace(12.5);
        let badge_font = FontId::monospace(10.5);

        for entry in entries {
            let matches_filter = filter.is_empty()
                || entry.name.to_lowercase().contains(filter)
                || (entry.is_dir && self.open_dirs.contains(&entry.path));
            if !matches_filter {
                continue;
            }
            let is_open = entry.is_dir && self.open_dirs.contains(&entry.path);
            let is_active = !entry.is_dir && active_file == Some(entry.path.as_str());

            let (rect, resp) =
                ui.allocate_exact_size(Vec2::new(row_width, ROW_HEIGHT), Sense::click());

            if ui.is_rect_visible(rect) {
                let bg = if is_active {
                    Some(pal.active_row_bg)
                } else if resp.hovered() {
                    Some(pal.surface0)
                } else {
                    None
                };
                if let Some(fill) = bg {
                    ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
                }
                if is_active {
                    // Crisp 2px accent indicator on the left edge of the active row.
                    let bar = Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height()));
                    ui.painter()
                        .rect_filled(bar, CornerRadius::ZERO, pal.accent);
                }

                let indent = 10.0 + (depth.min(10) as f32) * 12.0;
                let glyph_x = rect.min.x + indent;
                let text_x = glyph_x + 14.0;

                // Optional subtle right-aligned file type tag (pdf / doc / md / img)
                let badge = if entry.is_dir {
                    None
                } else {
                    file_tag(&entry.name, pal)
                };
                let right_reserved = if badge.is_some() { 38.0 } else { 10.0 };
                let avail_name_w = (rect.max.x - right_reserved - text_x).max(16.0);

                // Disclosure glyph or subtle dot
                if entry.is_dir {
                    ui.painter().text(
                        Pos2::new(glyph_x, rect.center().y),
                        Align2::LEFT_CENTER,
                        if is_open { "▾" } else { "▸" },
                        font.clone(),
                        pal.accent,
                    );
                } else if is_active {
                    ui.painter().text(
                        Pos2::new(glyph_x + 2.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        "●",
                        FontId::monospace(9.0),
                        pal.accent,
                    );
                }

                let name_color = if is_active {
                    pal.text
                } else if entry.is_dir {
                    pal.blue
                } else {
                    pal.subtext0
                };
                let display_name = truncate_to_width(ui, &entry.name, &font, avail_name_w);
                ui.painter().text(
                    Pos2::new(text_x, rect.center().y),
                    Align2::LEFT_CENTER,
                    display_name,
                    font.clone(),
                    name_color,
                );

                if let Some((tag, tag_color)) = badge {
                    ui.painter().text(
                        Pos2::new(rect.max.x - 8.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        tag,
                        badge_font.clone(),
                        tag_color,
                    );
                }
            }

            let resp = resp.on_hover_text(&entry.name);
            if resp.clicked() {
                if entry.is_dir {
                    if is_open {
                        self.open_dirs.remove(&entry.path);
                    } else {
                        self.open_dirs.insert(entry.path.clone());
                        if !self.entries_by_dir.contains_key(&entry.path) {
                            self.loading_dirs.insert(entry.path.clone());
                            *action = Some(ExplorerAction::LoadDir(entry.path.clone()));
                        }
                    }
                } else {
                    *action = Some(ExplorerAction::OpenFile(entry.path.clone()));
                }
            }
            if resp.double_clicked() && entry.is_dir {
                *action = Some(ExplorerAction::ChangeRoot(entry.path.clone()));
            }
            resp.context_menu(|ui| {
                let target_dir = if entry.is_dir {
                    entry.path.clone()
                } else {
                    backend::parent_dir(&entry.path).unwrap_or_else(|| self.root.clone())
                };
                if entry.is_dir && ui.button("Open as root").clicked() {
                    *action = Some(ExplorerAction::ChangeRoot(entry.path.clone()));
                    ui.close();
                }
                if ui.button("New file…").clicked() {
                    *action = Some(ExplorerAction::NewFile(target_dir.clone()));
                    ui.close();
                }
                if ui.button("New folder…").clicked() {
                    *action = Some(ExplorerAction::NewFolder(target_dir));
                    ui.close();
                }
                ui.separator();
                if ui.button("Rename…").clicked() {
                    *action = Some(ExplorerAction::Rename {
                        path: entry.path.clone(),
                        name: entry.name.clone(),
                    });
                    ui.close();
                }
                if ui.button("Delete…").clicked() {
                    *action = Some(ExplorerAction::Delete {
                        path: entry.path.clone(),
                        name: entry.name.clone(),
                    });
                    ui.close();
                }
            });

            if is_open {
                self.show_dir(
                    ui,
                    &entry.path,
                    depth + 1,
                    row_width,
                    active_file,
                    filter,
                    pal,
                    action,
                );
            }
        }
    }
}

fn file_tag(name: &str, pal: &CodePalette) -> Option<(&'static str, Color32)> {
    let ext = name.rsplit('.').next()?.to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => Some(("pdf", pal.red)),
        "docx" => Some(("doc", pal.blue)),
        "md" | "markdown" | "mdown" => Some(("md", pal.teal)),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" => Some(("img", pal.mauve)),
        _ => None,
    }
}
