//! Native collapsible/resizable file explorer tree for the GUI Code view.

use std::collections::{HashMap, HashSet};

use egui::{Color32, Frame, Margin, RichText, ScrollArea, Ui};

use super::backend::{self, DirEntry};

const PANEL_BG: Color32 = Color32::from_rgb(24, 25, 28);
const ACTIVE_ROW_BG: Color32 = Color32::from_rgb(38, 79, 120);
const DIR_COLOR: Color32 = Color32::from_rgb(122, 188, 252);
const FILE_COLOR: Color32 = Color32::from_rgb(208, 213, 222);
const MUTED_COLOR: Color32 = Color32::from_rgb(132, 140, 154);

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
    ) -> Option<ExplorerAction> {
        let mut action = None;
        Frame::NONE
            .fill(PANEL_BG)
            .inner_margin(Margin::symmetric(6, 6))
            .show(ui, |ui| {
                ui.set_min_height(ui.available_height());
                // Header: parent dir, current dir name, new file, new folder, refresh
                ui.horizontal(|ui| {
                    if let Some(parent) = backend::parent_dir(&self.root) {
                        if ui
                            .small_button("..")
                            .on_hover_text(format!("Go to {parent}"))
                            .clicked()
                        {
                            action = Some(ExplorerAction::ChangeRoot(parent));
                        }
                    }
                    let root_name = backend::file_name(&self.root);
                    ui.label(
                        RichText::new(root_name)
                            .strong()
                            .color(Color32::from_rgb(225, 230, 238)),
                    )
                    .on_hover_text(&self.root);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("↻").on_hover_text("Refresh tree").clicked() {
                            action = Some(ExplorerAction::Refresh);
                        }
                        if ui.small_button("+D").on_hover_text("New folder").clicked() {
                            action = Some(ExplorerAction::NewFolder(self.root.clone()));
                        }
                        if ui.small_button("+F").on_hover_text("New file").clicked() {
                            action = Some(ExplorerAction::NewFile(self.root.clone()));
                        }
                    });
                });
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .desired_width(ui.available_width())
                        .hint_text("Filter files…"),
                );
                ui.add_space(4.0);
                ui.separator();

                if let Some(err) = &self.error {
                    ui.colored_label(Color32::from_rgb(240, 128, 128), err);
                }

                let filter = self.filter.trim().to_lowercase();
                ScrollArea::vertical()
                    .id_salt(("explorer-tree", &self.root))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let root = self.root.clone();
                        self.show_dir(ui, &root, 0, active_file, &filter, &mut action);
                    });
            });
        action
    }

    fn show_dir(
        &mut self,
        ui: &mut Ui,
        dir: &str,
        depth: usize,
        active_file: Option<&str>,
        filter: &str,
        action: &mut Option<ExplorerAction>,
    ) {
        if self.loading_dirs.contains(dir) && !self.entries_by_dir.contains_key(dir) {
            ui.horizontal(|ui| {
                ui.add_space((depth as f32) * 14.0 + 8.0);
                ui.spinner();
                ui.label(RichText::new("Loading…").size(12.0).color(MUTED_COLOR));
            });
            return;
        }
        let Some(entries) = self.entries_by_dir.get(dir).cloned() else {
            return;
        };
        for entry in entries {
            let matches_filter = filter.is_empty()
                || entry.name.to_lowercase().contains(filter)
                || (entry.is_dir && self.open_dirs.contains(&entry.path));
            if !matches_filter {
                continue;
            }
            let is_open = entry.is_dir && self.open_dirs.contains(&entry.path);
            let is_active = !entry.is_dir && active_file == Some(entry.path.as_str());

            let prefix = if entry.is_dir {
                if is_open {
                    "▾ "
                } else {
                    "▸ "
                }
            } else {
                file_badge(&entry.name)
            };
            let label_text = format!("{prefix}{}", entry.name);
            let color = if is_active {
                Color32::WHITE
            } else if entry.is_dir {
                DIR_COLOR
            } else {
                FILE_COLOR
            };

            let row_resp = ui
                .horizontal(|ui| {
                    ui.add_space((depth as f32) * 14.0);
                    let btn = egui::Button::new(RichText::new(label_text).size(13.0).color(color))
                        .fill(if is_active {
                            ACTIVE_ROW_BG
                        } else {
                            Color32::TRANSPARENT
                        })
                        .frame(is_active)
                        .min_size(egui::vec2(ui.available_width(), 22.0));
                    ui.add(btn)
                })
                .inner;

            if row_resp.clicked() {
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
            if row_resp.double_clicked() && entry.is_dir {
                *action = Some(ExplorerAction::ChangeRoot(entry.path.clone()));
            }
            row_resp.context_menu(|ui| {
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
                self.show_dir(ui, &entry.path, depth + 1, active_file, filter, action);
            }
        }
    }
}

fn file_badge(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => "[PDF] ",
        "docx" => "[DOC] ",
        "md" | "markdown" => "[MD] ",
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" => "[IMG] ",
        _ => "  ",
    }
}
