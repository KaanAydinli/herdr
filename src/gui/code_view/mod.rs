//! Native GPU-accelerated Code & Document View for `herdrapp`.
//!
//! Styled strictly with Herdr's live shell palette, scaled to match the
//! terminal's font size (`base_px`), with a clean minimal top bar, lighter-blue
//! file tabs, and a readable right-side file explorer.

mod backend;
mod code_editor;
mod doc_viewer;
mod document;
mod explorer;
mod markdown;
mod palette;

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    Frame, Key, Layout, Margin, Order, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, TextEdit,
    Ui, Vec2,
};

use crate::gui::theme::Theme;
use crate::gui_host::{OpenCodeRequest, ShellContext};

use backend::{BackendTarget, DirEntry, FileData, SearchHit};
use document::{DocKind, DocxMode, MarkdownMode, OpenDocument};
use explorer::{ExplorerAction, FileExplorer};
use palette::{flat_button, mono_bold, truncate_to_width, CodePalette};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TabKey {
    endpoint_id: String,
    tab_id: String,
}

enum SessionEvent {
    DirLoaded {
        requested: String,
        result: Result<(String, Vec<DirEntry>), String>,
    },
    FileLoaded {
        path: String,
        result: Result<FileData, String>,
    },
    FileSaved {
        path: String,
        result: Result<i64, String>,
    },
    FsOpDone {
        message: Result<String, String>,
        refresh_dir: Option<String>,
        open_after: Option<String>,
        remove_doc: Option<String>,
        rename_doc: Option<(String, String)>,
    },
    SearchResults {
        serial: u64,
        result: Result<Vec<SearchHit>, String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchKind {
    Files,
    Workspace,
}

struct SearchModal {
    kind: SearchKind,
    query: String,
    hits: Vec<SearchHit>,
    selected: usize,
    loading: bool,
    error: Option<String>,
    serial: u64,
    focus_input: bool,
}

enum TreeModal {
    NewFile {
        dir: String,
        name: String,
        focus: bool,
    },
    NewFolder {
        dir: String,
        name: String,
        focus: bool,
    },
    Rename {
        path: String,
        name: String,
        focus: bool,
    },
    Delete {
        path: String,
        name: String,
    },
}

struct CodeSession {
    target: BackendTarget,
    explorer: FileExplorer,
    show_explorer: bool,
    explorer_width: f32,
    docs: Vec<OpenDocument>,
    active_doc: usize,
    /// Relative zoom multiplier for code/markdown text (1.0 matches terminal size).
    doc_zoom: f32,
    status: Option<(String, Instant)>,
    search_modal: Option<SearchModal>,
    tree_modal: Option<TreeModal>,
    close_confirm: Option<usize>,
    search_serial: u64,
    tx: mpsc::Sender<SessionEvent>,
    rx: mpsc::Receiver<SessionEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl CodeSession {
    fn new(target: BackendTarget, root_dir: String, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut session = Self {
            target,
            explorer: FileExplorer::new(root_dir.clone()),
            show_explorer: true,
            explorer_width: 290.0,
            docs: Vec::new(),
            active_doc: 0,
            doc_zoom: 1.0,
            status: None,
            search_modal: None,
            tree_modal: None,
            close_confirm: None,
            search_serial: 0,
            tx,
            rx,
            wake,
        };
        session.load_dir(root_dir);
        session
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now() + Duration::from_secs(4)));
    }

    fn load_dir(&mut self, dir: String) {
        self.explorer.loading_dirs.insert(dir.clone());
        let target = self.target.clone();
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let result = backend::list_dir(&target, &dir).map_err(|e| e.to_string());
            let _ = tx.send(SessionEvent::DirLoaded {
                requested: dir,
                result,
            });
            wake();
        });
    }

    fn open_file(&mut self, path: String, jump_line: Option<usize>) {
        if let Some(idx) = self.docs.iter().position(|d| d.path == path) {
            self.active_doc = idx;
            if let Some(line) = jump_line {
                if self.docs[idx].kind == DocKind::Markdown {
                    self.docs[idx].markdown_mode = MarkdownMode::Source;
                }
                self.docs[idx].editor.jump_to_line = Some(line);
            }
            return;
        }
        let mut doc = OpenDocument::loading(path.clone(), self.wake.clone());
        if let Some(line) = jump_line {
            if doc.kind == DocKind::Markdown {
                doc.markdown_mode = MarkdownMode::Source;
            }
            doc.editor.jump_to_line = Some(line);
        }
        self.docs.push(doc);
        self.active_doc = self.docs.len() - 1;
        self.fetch_file(path);
    }

    fn fetch_file(&self, path: String) {
        let target = self.target.clone();
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let result = backend::read_file(&target, &path).map_err(|e| e.to_string());
            let _ = tx.send(SessionEvent::FileLoaded { path, result });
            wake();
        });
    }

    fn reload_active(&mut self) {
        let Some(doc) = self.docs.get_mut(self.active_doc) else {
            return;
        };
        if doc.kind == DocKind::Docx {
            if let Some(mirror) = doc.local_mirror.as_ref() {
                crate::editor::docx::invalidate_pdf_cache(mirror);
            }
        }
        doc.loading = true;
        doc.error = None;
        let path = doc.path.clone();
        self.fetch_file(path);
    }

    fn save_active(&mut self) {
        let Some(doc) = self.docs.get_mut(self.active_doc) else {
            return;
        };
        if !doc.is_editable() || doc.saving {
            return;
        }
        let bytes = match doc.build_save_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                self.set_status(err);
                return;
            }
        };
        doc.saving = true;
        let name = doc.name.clone();
        let path = doc.path.clone();
        let target = self.target.clone();
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        self.set_status(format!("saving {name}…"));
        thread::spawn(move || {
            let result = backend::write_file(&target, &path, &bytes).map_err(|e| e.to_string());
            let _ = tx.send(SessionEvent::FileSaved { path, result });
            wake();
        });
    }

    fn start_search(&mut self, kind: SearchKind) {
        self.search_serial += 1;
        let serial = self.search_serial;
        self.search_modal = Some(SearchModal {
            kind,
            query: String::new(),
            hits: Vec::new(),
            selected: 0,
            loading: kind == SearchKind::Files,
            error: None,
            serial,
            focus_input: true,
        });
        if kind == SearchKind::Files {
            self.trigger_search_query();
        }
    }

    fn trigger_search_query(&mut self) {
        let Some(modal) = self.search_modal.as_mut() else {
            return;
        };
        self.search_serial += 1;
        let serial = self.search_serial;
        modal.serial = serial;
        modal.selected = 0;
        modal.error = None;
        if modal.kind == SearchKind::Workspace && modal.query.trim().is_empty() {
            modal.hits.clear();
            modal.loading = false;
            return;
        }
        modal.loading = true;
        let kind = modal.kind;
        let query = modal.query.clone();
        let root = self.explorer.root.clone();
        let target = self.target.clone();
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let result = match kind {
                SearchKind::Files => backend::search_files(&target, &root, &query),
                SearchKind::Workspace => backend::search_text(&target, &root, &query),
            }
            .map_err(|e| e.to_string());
            let _ = tx.send(SessionEvent::SearchResults { serial, result });
            wake();
        });
    }

    fn refresh_open_dirs(&mut self) {
        let dirs: Vec<String> = self.explorer.open_dirs.iter().cloned().collect();
        for dir in dirs {
            self.load_dir(dir);
        }
    }

    fn close_doc(&mut self, idx: usize) {
        if idx >= self.docs.len() {
            return;
        }
        self.docs.remove(idx);
        if self.active_doc >= self.docs.len() {
            self.active_doc = self.docs.len().saturating_sub(1);
        } else if idx < self.active_doc {
            self.active_doc = self.active_doc.saturating_sub(1);
        }
        self.close_confirm = None;
    }

    fn poll(&mut self, ctx: &Context) -> bool {
        let mut changed = false;
        while let Ok(ev) = self.rx.try_recv() {
            changed = true;
            match ev {
                SessionEvent::DirLoaded { requested, result } => match result {
                    Ok((canonical, entries)) => {
                        self.explorer.apply_dir(&requested, canonical, entries);
                    }
                    Err(err) => {
                        self.explorer.loading_dirs.remove(&requested);
                        self.explorer.error = Some(err);
                    }
                },
                SessionEvent::FileLoaded { path, result } => {
                    if let Some(doc) = self.docs.iter_mut().find(|d| d.path == path) {
                        doc.apply_loaded(result);
                    }
                }
                SessionEvent::FileSaved { path, result } => {
                    let mut saved_notice = None;
                    let mut reload_docx = None;
                    if let Some(doc) = self.docs.iter_mut().find(|d| d.path == path) {
                        doc.saving = false;
                        match result {
                            Ok(mtime_ms) => {
                                doc.mtime_ms = mtime_ms;
                                doc.baseline = doc.text.clone();
                                doc.dirty = false;
                                saved_notice = Some(format!("saved {}", doc.name));
                                if doc.kind == DocKind::Docx {
                                    reload_docx = Some(doc.path.clone());
                                }
                            }
                            Err(err) => {
                                saved_notice = Some(format!("save failed: {err}"));
                            }
                        }
                    }
                    if let Some(msg) = saved_notice {
                        self.set_status(msg);
                    }
                    if let Some(p) = reload_docx {
                        self.fetch_file(p);
                    }
                }
                SessionEvent::FsOpDone {
                    message,
                    refresh_dir,
                    open_after,
                    remove_doc,
                    rename_doc,
                } => {
                    match message {
                        Ok(msg) => self.set_status(msg),
                        Err(err) => self.set_status(format!("error: {err}")),
                    }
                    if let Some(dir) = refresh_dir {
                        self.load_dir(dir);
                    }
                    if let Some(removed) = remove_doc {
                        if let Some(idx) = self.docs.iter().position(|d| d.path == removed) {
                            self.close_doc(idx);
                        }
                    }
                    if let Some((old, new)) = rename_doc {
                        if let Some(doc) = self.docs.iter_mut().find(|d| d.path == old) {
                            doc.path = new.clone();
                            doc.name = backend::file_name(&new).to_owned();
                        }
                    }
                    if let Some(open_path) = open_after {
                        self.open_file(open_path, None);
                    }
                }
                SessionEvent::SearchResults { serial, result } => {
                    if let Some(modal) = self.search_modal.as_mut() {
                        if modal.serial == serial {
                            modal.loading = false;
                            match result {
                                Ok(hits) => modal.hits = hits,
                                Err(err) => modal.error = Some(err),
                            }
                        }
                    }
                }
            }
        }
        for doc in &mut self.docs {
            changed |= doc.poll(ctx);
        }
        changed
    }

    fn handle_shortcuts(&mut self, ctx: &Context) -> bool {
        let mut close_code_view = false;
        let (ctrl, shift) = ctx.input(|i| (i.modifiers.ctrl, i.modifiers.shift));
        if ctrl {
            if ctx.input(|i| i.key_pressed(Key::S)) {
                self.save_active();
            } else if ctx.input(|i| i.key_pressed(Key::P)) {
                self.start_search(SearchKind::Files);
            } else if ctx.input(|i| i.key_pressed(Key::F)) {
                if shift {
                    self.start_search(SearchKind::Workspace);
                } else if let Some(doc) = self.docs.get_mut(self.active_doc) {
                    if doc.is_editable() {
                        if doc.kind == DocKind::Markdown
                            && doc.markdown_mode == MarkdownMode::Preview
                        {
                            doc.markdown_mode = MarkdownMode::Source;
                        } else if doc.kind == DocKind::Docx && doc.docx_mode == DocxMode::PageView {
                            doc.docx_mode = DocxMode::EditMarkdown;
                        }
                        doc.editor.open_find();
                    }
                }
            } else if ctx.input(|i| i.key_pressed(Key::B)) {
                self.show_explorer = !self.show_explorer;
            } else if ctx.input(|i| i.key_pressed(Key::W)) && !self.docs.is_empty() {
                let idx = self.active_doc;
                if self.docs[idx].dirty {
                    self.close_confirm = Some(idx);
                } else {
                    self.close_doc(idx);
                }
            } else if ctx.input(|i| i.key_pressed(Key::Q)) {
                if self.docs.iter().all(|d| !d.dirty) {
                    close_code_view = true;
                } else {
                    self.set_status("save edited files before closing");
                }
            } else if ctx.input(|i| i.key_pressed(Key::Equals) || i.key_pressed(Key::Plus)) {
                // Gentle 1.1x zoom step matching the terminal (never double-zooms egui).
                self.zoom_active(1.1);
            } else if ctx.input(|i| i.key_pressed(Key::Minus)) {
                self.zoom_active(1.0 / 1.1);
            } else if ctx.input(|i| i.key_pressed(Key::Num0)) {
                self.reset_zoom_active();
            }
        }
        if ctx.input(|i| i.key_pressed(Key::F5)) {
            self.reload_active();
        }
        close_code_view
    }

    fn zoom_active(&mut self, factor: f32) {
        if let Some(doc) = self.docs.get_mut(self.active_doc) {
            match doc.kind {
                DocKind::Pdf => {
                    if let Some(p) = doc.paged.as_mut() {
                        p.zoom_by(factor);
                        return;
                    }
                }
                DocKind::Docx if doc.docx_mode == DocxMode::PageView => {
                    if let Some(p) = doc.paged.as_mut() {
                        p.zoom_by(factor);
                        return;
                    }
                }
                DocKind::Image => {
                    if let Some(img) = doc.image.as_mut() {
                        img.zoom_by(factor);
                        return;
                    }
                }
                _ => {}
            }
        }
        self.doc_zoom = (self.doc_zoom * factor).clamp(0.7, 2.2);
    }

    fn reset_zoom_active(&mut self) {
        if let Some(doc) = self.docs.get_mut(self.active_doc) {
            match doc.kind {
                DocKind::Pdf => {
                    if let Some(p) = doc.paged.as_mut() {
                        p.reset_zoom();
                        return;
                    }
                }
                DocKind::Docx if doc.docx_mode == DocxMode::PageView => {
                    if let Some(p) = doc.paged.as_mut() {
                        p.reset_zoom();
                        return;
                    }
                }
                DocKind::Image => {
                    if let Some(img) = doc.image.as_mut() {
                        img.reset_zoom();
                        return;
                    }
                }
                _ => {}
            }
        }
        self.doc_zoom = 1.0;
    }

    fn show(&mut self, ctx: &Context, pane_rect: Rect, base_px: f32, pal: &CodePalette) -> bool {
        let mut close_requested = self.handle_shortcuts(ctx);
        let mut save_clicked = false;
        let mut request_close_idx: Option<usize> = None;

        // Expire transient status toast
        if self
            .status
            .as_ref()
            .is_some_and(|(_, expires)| Instant::now() >= *expires)
        {
            self.status = None;
        }

        let total_w = pane_rect.width().max(100.0);
        let total_h = pane_rect.height().max(80.0);
        let top_bar_h = (base_px * 2.15).clamp(30.0, 44.0);
        let ui_px = (base_px * 0.88).clamp(13.0, 20.0);

        egui::Area::new(egui::Id::new("herdr-code-root"))
            .fixed_pos(pane_rect.min)
            .order(Order::Background)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_clip_rect(pane_rect);
                ui.set_min_size(Vec2::new(total_w, total_h));
                ui.set_max_size(Vec2::new(total_w, total_h));

                Frame::NONE.fill(pal.bg).show(ui, |ui| {
                    ui.set_min_size(Vec2::new(total_w, total_h));
                    ui.set_max_size(Vec2::new(total_w, total_h));
                    ui.spacing_mut().item_spacing = Vec2::ZERO;

                    // ── Ultra-clean top bar: lighter-blue file tabs on left, minimal controls on right ──
                    Frame::NONE
                        .fill(pal.panel_bg)
                        .inner_margin(Margin::symmetric(8, 0))
                        .show(ui, |ui| {
                            ui.set_min_size(Vec2::new(total_w - 16.0, top_bar_h));
                            ui.set_max_size(Vec2::new(total_w - 16.0, top_bar_h));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 0.0);

                                if flat_button(ui, "×", false, true, ui_px * 1.05, pal)
                                    .on_hover_text("Return to terminal (Ctrl+Q)")
                                    .clicked()
                                {
                                    close_requested = true;
                                }
                                if flat_button(ui, "files", self.show_explorer, true, ui_px, pal)
                                    .on_hover_text("Toggle files sidebar (Ctrl+B)")
                                    .clicked()
                                {
                                    self.show_explorer = !self.show_explorer;
                                }
                                let can_save = self
                                    .docs
                                    .get(self.active_doc)
                                    .is_some_and(|d| d.is_editable() && d.dirty);
                                if can_save
                                    && flat_button(ui, "save", true, true, ui_px, pal)
                                        .on_hover_text("Save (Ctrl+S)")
                                        .clicked()
                                {
                                    save_clicked = true;
                                }

                                let tabs_w = (ui.available_width() - 8.0).max(40.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(tabs_w, top_bar_h),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.set_clip_rect(ui.max_rect());
                                        ScrollArea::horizontal()
                                            .id_salt("code-open-tabs")
                                            .scroll_bar_visibility(
                                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                            )
                                            .show(ui, |ui| {
                                                ui.horizontal_centered(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        Vec2::new(5.0, 0.0);
                                                    self.show_file_tabs(
                                                        ui,
                                                        base_px,
                                                        pal,
                                                        &mut request_close_idx,
                                                    );
                                                });
                                            });
                                    },
                                );
                            });
                        });

                    let (top_div, _) =
                        ui.allocate_exact_size(Vec2::new(total_w, 1.0), Sense::hover());
                    ui.painter().rect_filled(top_div, 0.0, pal.surface_dim);

                    // ── Main body: Document/Code on LEFT, Files sidebar on RIGHT ──
                    let body_h = (total_h - top_bar_h - 1.0).max(40.0);
                    let mut explorer_action: Option<ExplorerAction> = None;

                    let splitter_w = if self.show_explorer { 4.0 } else { 0.0 };
                    let exp_w = if self.show_explorer {
                        self.explorer_width
                            .clamp(200.0, (total_w * 0.44).max(200.0))
                    } else {
                        0.0
                    };
                    let main_w = (total_w - exp_w - splitter_w).max(120.0);

                    ui.allocate_ui_with_layout(
                        Vec2::new(total_w, body_h),
                        Layout::left_to_right(Align::Min),
                        |ui| {
                            ui.spacing_mut().item_spacing = Vec2::ZERO;

                            // Left: active document / editor
                            ui.allocate_ui_with_layout(
                                Vec2::new(main_w, body_h),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_clip_rect(ui.max_rect());
                                    ui.set_min_size(Vec2::new(main_w, body_h));
                                    ui.set_max_size(Vec2::new(main_w, body_h));
                                    self.show_active_document(ui, base_px, pal);
                                },
                            );

                            // Right: draggable divider + Files sidebar
                            if self.show_explorer {
                                let (sep_rect, sep_resp) = ui.allocate_exact_size(
                                    Vec2::new(splitter_w, body_h),
                                    Sense::drag(),
                                );
                                if sep_resp.dragged() {
                                    self.explorer_width = (self.explorer_width
                                        - sep_resp.drag_delta().x)
                                        .clamp(200.0, (total_w * 0.48).max(200.0));
                                }
                                let line_color = if sep_resp.hovered() || sep_resp.dragged() {
                                    ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                                    pal.tab_active_bg
                                } else {
                                    pal.surface_dim
                                };
                                let line_rect = Rect::from_min_size(
                                    Pos2::new(sep_rect.center().x.floor(), sep_rect.min.y),
                                    Vec2::new(1.0, body_h),
                                );
                                ui.painter().rect_filled(line_rect, 0.0, line_color);

                                let active_path =
                                    self.docs.get(self.active_doc).map(|d| d.path.as_str());
                                ui.allocate_ui_with_layout(
                                    Vec2::new(exp_w, body_h),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.set_clip_rect(ui.max_rect());
                                        ui.set_min_size(Vec2::new(exp_w, body_h));
                                        ui.set_max_size(Vec2::new(exp_w, body_h));
                                        explorer_action =
                                            self.explorer.show(ui, active_path, base_px, pal);
                                    },
                                );
                            }
                        },
                    );

                    if let Some(action) = explorer_action {
                        self.handle_explorer_action(action);
                    }
                });
            });

        // Subtle transient toast (only shown briefly on save / fs error)
        if let Some((msg, _)) = &self.status {
            let toast_pos = Pos2::new(pane_rect.min.x + 14.0, pane_rect.max.y - 34.0);
            egui::Area::new(egui::Id::new("herdr-code-toast"))
                .fixed_pos(toast_pos)
                .order(Order::Foreground)
                .interactable(false)
                .show(ctx, |ui| {
                    Frame::NONE
                        .fill(pal.panel_bg)
                        .stroke(Stroke::new(1.0, pal.surface1))
                        .corner_radius(CornerRadius::same(2))
                        .inner_margin(Margin::symmetric(10, 4))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(msg)
                                    .font(FontId::monospace(ui_px * 0.9))
                                    .color(pal.yellow),
                            );
                        });
                });
        }

        if save_clicked {
            self.save_active();
        }
        if let Some(idx) = request_close_idx {
            if self.docs.get(idx).is_some_and(|d| d.dirty) {
                self.close_confirm = Some(idx);
            } else {
                self.close_doc(idx);
            }
        }

        self.show_search_modal(ctx, pane_rect, base_px, pal);
        self.show_tree_modal(ctx, pane_rect, base_px, pal);
        self.show_close_confirm_modal(ctx, pane_rect, base_px, pal);

        close_requested
    }

    fn show_file_tabs(
        &mut self,
        ui: &mut Ui,
        base_px: f32,
        pal: &CodePalette,
        request_close_idx: &mut Option<usize>,
    ) {
        let tab_px = (base_px * 0.88).clamp(12.5, 19.0);
        let tab_h = (base_px * 1.55).clamp(22.0, 32.0);
        let tab_min_w = (base_px * 5.2).clamp(80.0, 110.0);
        let tab_max_w = (base_px * 13.0).clamp(180.0, 240.0);
        let font = FontId::monospace(tab_px);
        let active_font = FontId::new(tab_px, mono_bold());

        for idx in 0..self.docs.len() {
            let is_active = idx == self.active_doc;
            let dirty = self.docs[idx].dirty;
            let raw_label = if dirty {
                format!("{} •", self.docs[idx].name)
            } else {
                self.docs[idx].name.clone()
            };
            let chosen_font = if is_active { &active_font } else { &font };
            let text_w = ui.fonts(|f| {
                f.layout_no_wrap(raw_label.clone(), chosen_font.clone(), Color32::WHITE)
                    .size()
                    .x
            });
            let close_w = tab_px * 1.5;
            let pad_x = 10.0;
            let tab_w = (text_w + close_w + pad_x * 2.0).clamp(tab_min_w, tab_max_w);
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(tab_w, tab_h), Sense::click());

            let close_rect = Rect::from_min_max(
                Pos2::new(rect.max.x - close_w - 2.0, rect.min.y),
                Pos2::new(rect.max.x - 2.0, rect.max.y),
            );
            let pointer_in_close = resp.hover_pos().is_some_and(|pos| close_rect.contains(pos));

            // Lighter blue active tab & soft blue-tinted inactive tabs to clearly
            // differentiate opened files from Herdr's darker top terminal tabs.
            let bg = if is_active {
                pal.tab_active_bg
            } else if resp.hovered() {
                pal.tab_hover_bg
            } else {
                pal.tab_inactive_bg
            };
            let fg = if is_active {
                pal.tab_active_fg
            } else {
                pal.text
            };
            ui.painter().rect_filled(rect, CornerRadius::same(2), bg);

            let avail_text_w = (tab_w - close_w - pad_x - 6.0).max(16.0);
            let shown = truncate_to_width(ui, &raw_label, chosen_font, avail_text_w);
            ui.painter().text(
                Pos2::new(rect.min.x + 9.0, rect.center().y),
                Align2::LEFT_CENTER,
                shown,
                chosen_font.clone(),
                fg,
            );
            ui.painter().text(
                close_rect.center(),
                Align2::CENTER_CENTER,
                "×",
                FontId::monospace(tab_px * 1.05),
                if pointer_in_close {
                    if is_active {
                        pal.tab_active_fg
                    } else {
                        pal.red
                    }
                } else if is_active {
                    pal.tab_active_fg
                } else {
                    pal.overlay1
                },
            );

            if resp.clicked() {
                let clicked_close = resp
                    .interact_pointer_pos()
                    .is_some_and(|pos| close_rect.contains(pos));
                if clicked_close {
                    *request_close_idx = Some(idx);
                } else {
                    self.active_doc = idx;
                }
            }
            if resp.middle_clicked() {
                *request_close_idx = Some(idx);
            }
            resp.on_hover_text(&self.docs[idx].path);
        }
    }

    fn show_active_document(&mut self, ui: &mut Ui, base_px: f32, pal: &CodePalette) {
        let doc_font_px = (base_px * 0.96 * self.doc_zoom).clamp(11.0, 32.0);
        let ui_px = (base_px * 0.85).clamp(12.0, 18.0);
        let Some(doc) = self.docs.get_mut(self.active_doc) else {
            Frame::NONE.fill(pal.bg).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("select a file on the right")
                            .font(FontId::monospace(base_px * 0.92))
                            .color(pal.overlay0),
                    );
                });
            });
            return;
        };

        if doc.loading {
            Frame::NONE.fill(pal.bg).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                ui.centered_and_justified(|ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(format!("Loading {}…", doc.name))
                                .font(FontId::monospace(base_px * 0.9))
                                .color(pal.overlay1),
                        );
                    });
                });
            });
            return;
        }

        if let Some(err) = &doc.error {
            Frame::NONE
                .fill(pal.bg)
                .inner_margin(Margin::same(24))
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    ui.colored_label(pal.red, err);
                });
            return;
        }

        match doc.kind {
            DocKind::Pdf => {
                if let Some(paged) = doc.paged.as_mut() {
                    paged.show(ui, true, base_px, pal);
                }
            }
            DocKind::Image => {
                if let Some(img) = doc.image.as_mut() {
                    img.show(ui, base_px, pal);
                }
            }
            DocKind::Markdown => {
                // Minimal 2-button toggle: preview | source
                Frame::NONE
                    .fill(pal.panel_bg)
                    .inner_margin(Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            if flat_button(
                                ui,
                                "preview",
                                doc.markdown_mode == MarkdownMode::Preview,
                                true,
                                ui_px,
                                pal,
                            )
                            .clicked()
                            {
                                doc.markdown_mode = MarkdownMode::Preview;
                            }
                            if flat_button(
                                ui,
                                "source",
                                doc.markdown_mode == MarkdownMode::Source,
                                true,
                                ui_px,
                                pal,
                            )
                            .clicked()
                            {
                                doc.markdown_mode = MarkdownMode::Source;
                            }
                        });
                    });
                let (div, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(div, 0.0, pal.surface_dim);

                match doc.markdown_mode {
                    MarkdownMode::Preview => {
                        doc.markdown_cache.parse_if_needed(&doc.text);
                        Frame::NONE.fill(pal.bg).show(ui, |ui| {
                            ScrollArea::vertical()
                                .id_salt(("md-preview", &doc.path))
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    doc.markdown_cache.show(ui, doc_font_px, pal);
                                });
                        });
                    }
                    MarkdownMode::Source => {
                        let id = doc.path.clone();
                        let name = doc.name.clone();
                        if doc
                            .editor
                            .show(ui, &id, &name, &mut doc.text, doc_font_px, false, pal)
                        {
                            doc.dirty = doc.text != doc.baseline;
                        }
                    }
                }
            }
            DocKind::Docx => {
                let mut refresh_draft = false;
                Frame::NONE
                    .fill(pal.panel_bg)
                    .inner_margin(Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            if flat_button(
                                ui,
                                "pages",
                                doc.docx_mode == DocxMode::PageView,
                                true,
                                ui_px,
                                pal,
                            )
                            .clicked()
                            {
                                doc.docx_mode = DocxMode::PageView;
                                if doc.dirty {
                                    refresh_draft = true;
                                }
                            }
                            if flat_button(
                                ui,
                                "edit",
                                doc.docx_mode == DocxMode::EditMarkdown,
                                true,
                                ui_px,
                                pal,
                            )
                            .clicked()
                            {
                                doc.docx_mode = DocxMode::EditMarkdown;
                            }
                        });
                    });
                let (div, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(div, 0.0, pal.surface_dim);

                if refresh_draft {
                    if let (Some(mirror), Some(paged)) =
                        (doc.local_mirror.clone(), doc.paged.as_mut())
                    {
                        paged.load_docx(mirror, Some(doc.text.clone()));
                    }
                }
                match doc.docx_mode {
                    DocxMode::PageView => {
                        if let Some(paged) = doc.paged.as_mut() {
                            paged.show(ui, false, base_px, pal);
                        }
                    }
                    DocxMode::EditMarkdown => {
                        let id = doc.path.clone();
                        if doc
                            .editor
                            .show(ui, &id, "md", &mut doc.text, doc_font_px, false, pal)
                        {
                            doc.dirty = doc.text != doc.baseline;
                        }
                    }
                }
            }
            DocKind::Code => {
                let id = doc.path.clone();
                let name = doc.name.clone();
                if doc
                    .editor
                    .show(ui, &id, &name, &mut doc.text, doc_font_px, false, pal)
                {
                    doc.dirty = doc.text != doc.baseline;
                }
            }
        }
    }

    fn handle_explorer_action(&mut self, action: ExplorerAction) {
        match action {
            ExplorerAction::OpenFile(path) => self.open_file(path, None),
            ExplorerAction::LoadDir(dir) => self.load_dir(dir),
            ExplorerAction::ChangeRoot(dir) => {
                self.explorer = FileExplorer::new(dir.clone());
                self.load_dir(dir);
            }
            ExplorerAction::Refresh => self.refresh_open_dirs(),
            ExplorerAction::NewFile(dir) => {
                self.tree_modal = Some(TreeModal::NewFile {
                    dir,
                    name: String::new(),
                    focus: true,
                });
            }
            ExplorerAction::NewFolder(dir) => {
                self.tree_modal = Some(TreeModal::NewFolder {
                    dir,
                    name: String::new(),
                    focus: true,
                });
            }
            ExplorerAction::Rename { path, name } => {
                self.tree_modal = Some(TreeModal::Rename {
                    path,
                    name,
                    focus: true,
                });
            }
            ExplorerAction::Delete { path, name } => {
                self.tree_modal = Some(TreeModal::Delete { path, name });
            }
        }
    }

    fn show_search_modal(
        &mut self,
        ctx: &Context,
        pane_rect: Rect,
        base_px: f32,
        pal: &CodePalette,
    ) {
        let Some(modal) = self.search_modal.as_mut() else {
            return;
        };
        let mut close = false;
        let mut query_changed = false;
        let mut chosen: Option<(String, Option<usize>)> = None;
        let ui_px = (base_px * 0.88).clamp(12.5, 19.0);

        let title = match modal.kind {
            SearchKind::Files => "open file",
            SearchKind::Workspace => "search workspace",
        };
        let width = (pane_rect.width() * 0.62).clamp(340.0, 680.0);
        let pos = Pos2::new(pane_rect.center().x - width * 0.5, pane_rect.min.y + 42.0);

        egui::Window::new(
            RichText::new(title)
                .font(FontId::monospace(ui_px))
                .color(pal.text),
        )
        .fixed_pos(pos)
        .fixed_size(Vec2::new(width, 380.0))
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                let resp = ui.add(
                    TextEdit::singleline(&mut modal.query)
                        .font(FontId::monospace(ui_px))
                        .desired_width(ui.available_width() - 32.0)
                        .hint_text(match modal.kind {
                            SearchKind::Files => "type file name…",
                            SearchKind::Workspace => "search text across files…",
                        }),
                );
                if modal.focus_input {
                    resp.request_focus();
                    modal.focus_input = false;
                }
                if resp.changed() {
                    query_changed = true;
                }
                if flat_button(ui, "×", false, true, ui_px, pal).clicked() {
                    close = true;
                }
            });
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                close = true;
            }
            if ui.input(|i| i.key_pressed(Key::ArrowDown)) && !modal.hits.is_empty() {
                modal.selected = (modal.selected + 1).min(modal.hits.len() - 1);
            }
            if ui.input(|i| i.key_pressed(Key::ArrowUp)) {
                modal.selected = modal.selected.saturating_sub(1);
            }
            if ui.input(|i| i.key_pressed(Key::Enter)) {
                if let Some(hit) = modal.hits.get(modal.selected) {
                    let line = (modal.kind == SearchKind::Workspace).then_some(hit.row);
                    chosen = Some((hit.path.clone(), line));
                }
            }
            ui.add_space(4.0);
            if modal.loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("searching…").color(pal.overlay0));
                });
            } else if let Some(err) = &modal.error {
                ui.colored_label(pal.red, err);
            } else {
                let font = FontId::monospace(ui_px * 0.95);
                let row_h = (ui_px * 1.75).clamp(24.0, 34.0);
                let row_w = ui.available_width();
                ScrollArea::vertical()
                    .id_salt("code-search-hits")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = Vec2::ZERO;
                        for (idx, hit) in modal.hits.iter().enumerate() {
                            let selected = idx == modal.selected;
                            let label = if modal.kind == SearchKind::Workspace {
                                format!("{}:{}  {}", hit.rel_path, hit.row + 1, hit.preview)
                            } else {
                                hit.rel_path.clone()
                            };
                            let (rect, resp) =
                                ui.allocate_exact_size(Vec2::new(row_w, row_h), Sense::click());
                            if selected || resp.hovered() {
                                ui.painter().rect_filled(
                                    rect,
                                    CornerRadius::same(2),
                                    if selected {
                                        pal.active_row_bg
                                    } else {
                                        pal.surface0
                                    },
                                );
                            }
                            let shown =
                                truncate_to_width(ui, &label, &font, (row_w - 14.0).max(20.0));
                            ui.painter().text(
                                Pos2::new(rect.min.x + 8.0, rect.center().y),
                                Align2::LEFT_CENTER,
                                shown,
                                font.clone(),
                                if selected { pal.text } else { pal.subtext0 },
                            );
                            if resp.clicked() {
                                let line = (modal.kind == SearchKind::Workspace).then_some(hit.row);
                                chosen = Some((hit.path.clone(), line));
                            }
                        }
                    });
            }
        });

        if query_changed {
            self.trigger_search_query();
        }
        if let Some((path, line)) = chosen {
            self.search_modal = None;
            self.open_file(path, line);
        } else if close {
            self.search_modal = None;
        }
    }

    fn show_tree_modal(&mut self, ctx: &Context, pane_rect: Rect, base_px: f32, pal: &CodePalette) {
        let Some(modal) = self.tree_modal.as_mut() else {
            return;
        };
        let mut cancel = false;
        let mut confirm = false;
        let ui_px = (base_px * 0.88).clamp(12.5, 19.0);

        let title = match modal {
            TreeModal::NewFile { .. } => "new file",
            TreeModal::NewFolder { .. } => "new folder",
            TreeModal::Rename { .. } => "rename",
            TreeModal::Delete { .. } => "delete",
        };
        let width = 360.0;
        let pos = Pos2::new(pane_rect.center().x - width * 0.5, pane_rect.min.y + 80.0);
        egui::Window::new(
            RichText::new(title)
                .font(FontId::monospace(ui_px))
                .color(pal.text),
        )
        .fixed_pos(pos)
        .fixed_size(Vec2::new(width, 108.0))
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            match modal {
                TreeModal::NewFile { name, focus, .. }
                | TreeModal::NewFolder { name, focus, .. }
                | TreeModal::Rename { name, focus, .. } => {
                    let resp = ui.add(
                        TextEdit::singleline(name)
                            .font(FontId::monospace(ui_px))
                            .desired_width(ui.available_width()),
                    );
                    if *focus {
                        resp.request_focus();
                        *focus = false;
                    }
                    if ui.input(|i| i.key_pressed(Key::Enter)) {
                        confirm = true;
                    }
                }
                TreeModal::Delete { name, .. } => {
                    ui.label(
                        RichText::new(format!("Delete \"{name}\"? This cannot be undone."))
                            .color(pal.subtext0),
                    );
                }
            }
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                cancel = true;
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if flat_button(ui, "confirm", true, true, ui_px, pal).clicked() {
                    confirm = true;
                }
                if flat_button(ui, "cancel", false, true, ui_px, pal).clicked() {
                    cancel = true;
                }
            });
        });

        if cancel {
            self.tree_modal = None;
            return;
        }
        if !confirm {
            return;
        }
        let Some(modal) = self.tree_modal.take() else {
            return;
        };
        let target = self.target.clone();
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        match modal {
            TreeModal::NewFile { dir, name, .. } => {
                let name = name.trim().to_owned();
                if name.is_empty() {
                    return;
                }
                let path = backend::join_path(&dir, &name);
                thread::spawn(move || {
                    let res = backend::create_file(&target, &path);
                    let _ = tx.send(SessionEvent::FsOpDone {
                        message: res
                            .as_ref()
                            .map(|_| format!("created {name}"))
                            .map_err(|e| e.to_string()),
                        refresh_dir: Some(dir),
                        open_after: res.is_ok().then_some(path),
                        remove_doc: None,
                        rename_doc: None,
                    });
                    wake();
                });
            }
            TreeModal::NewFolder { dir, name, .. } => {
                let name = name.trim().to_owned();
                if name.is_empty() {
                    return;
                }
                let path = backend::join_path(&dir, &name);
                thread::spawn(move || {
                    let res = backend::create_dir(&target, &path);
                    let _ = tx.send(SessionEvent::FsOpDone {
                        message: res
                            .map(|_| format!("created {name}/"))
                            .map_err(|e| e.to_string()),
                        refresh_dir: Some(dir),
                        open_after: None,
                        remove_doc: None,
                        rename_doc: None,
                    });
                    wake();
                });
            }
            TreeModal::Rename { path, name, .. } => {
                let name = name.trim().to_owned();
                if name.is_empty() {
                    return;
                }
                let parent =
                    backend::parent_dir(&path).unwrap_or_else(|| self.explorer.root.clone());
                let new_path = backend::join_path(&parent, &name);
                thread::spawn(move || {
                    let res = backend::rename_path(&target, &path, &new_path);
                    let ok = res.is_ok();
                    let _ = tx.send(SessionEvent::FsOpDone {
                        message: res
                            .map(|_| format!("renamed to {name}"))
                            .map_err(|e| e.to_string()),
                        refresh_dir: Some(parent),
                        open_after: None,
                        remove_doc: None,
                        rename_doc: ok.then_some((path, new_path)),
                    });
                    wake();
                });
            }
            TreeModal::Delete { path, name } => {
                let parent =
                    backend::parent_dir(&path).unwrap_or_else(|| self.explorer.root.clone());
                thread::spawn(move || {
                    let res = backend::delete_path(&target, &path);
                    let ok = res.is_ok();
                    let _ = tx.send(SessionEvent::FsOpDone {
                        message: res
                            .map(|_| format!("deleted {name}"))
                            .map_err(|e| e.to_string()),
                        refresh_dir: Some(parent),
                        open_after: None,
                        remove_doc: ok.then_some(path),
                        rename_doc: None,
                    });
                    wake();
                });
            }
        }
    }

    fn show_close_confirm_modal(
        &mut self,
        ctx: &Context,
        pane_rect: Rect,
        base_px: f32,
        pal: &CodePalette,
    ) {
        let Some(idx) = self.close_confirm else {
            return;
        };
        let Some(name) = self.docs.get(idx).map(|d| d.name.clone()) else {
            self.close_confirm = None;
            return;
        };
        let mut discard = false;
        let mut cancel = false;
        let ui_px = (base_px * 0.88).clamp(12.5, 19.0);
        let width = 340.0;
        let pos = Pos2::new(pane_rect.center().x - width * 0.5, pane_rect.min.y + 90.0);
        egui::Window::new(
            RichText::new("unsaved changes")
                .font(FontId::monospace(ui_px))
                .color(pal.text),
        )
        .fixed_pos(pos)
        .fixed_size(Vec2::new(width, 100.0))
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.label(RichText::new(format!("\"{name}\" has unsaved changes.")).color(pal.subtext0));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if flat_button(ui, "discard & close", true, true, ui_px, pal).clicked() {
                    discard = true;
                }
                if flat_button(ui, "cancel", false, true, ui_px, pal).clicked()
                    || ui.input(|i| i.key_pressed(Key::Escape))
                {
                    cancel = true;
                }
            });
        });
        if discard {
            self.close_doc(idx);
        } else if cancel {
            self.close_confirm = None;
        }
    }
}

/// Manages all per-tab native GUI Code View sessions across all endpoints (Local + SSH).
pub(crate) struct CodeViewManager {
    sessions: HashMap<TabKey, CodeSession>,
    dismissed_legacy: HashSet<TabKey>,
    applied_palette: Option<CodePalette>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl CodeViewManager {
    pub(crate) fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            sessions: HashMap::new(),
            dismissed_legacy: HashSet::new(),
            applied_palette: None,
            wake,
        }
    }

    pub(crate) fn configure_egui(ctx: &Context, mono_family: &str) {
        // Ensure egui's built-in Ctrl+/Ctrl- UI zoom is always off.
        ctx.options_mut(|o| {
            o.zoom_with_keyboard = false;
        });

        let mut fonts = FontDefinitions::default();
        if let Some(bytes) = load_fc_font("sans-serif") {
            fonts
                .font_data
                .insert("system-sans".into(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "system-sans".into());
        }
        // Real bold proportional font for Markdown headings, **bold** runs, and table headers
        let sans_bold_bytes =
            load_fc_font("sans-serif:bold").or_else(|| load_fc_font("sans-serif"));
        if let Some(bytes) = sans_bold_bytes {
            fonts.font_data.insert(
                "system-sans-bold".into(),
                Arc::new(FontData::from_owned(bytes)),
            );
            let mut chain = vec!["system-sans-bold".to_owned()];
            if let Some(prop) = fonts.families.get(&FontFamily::Proportional) {
                chain.extend(prop.iter().cloned());
            }
            fonts
                .families
                .insert(FontFamily::Name("sans-bold".into()), chain);
        }
        if let Some(bytes) = load_fc_font(mono_family).or_else(|| load_fc_font("monospace")) {
            fonts
                .font_data
                .insert("system-mono".into(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, "system-mono".into());
        }
        // Real bold monospace font for active tabs, folders, and bold syntax tokens
        let mono_bold_pattern = format!("{mono_family}:bold");
        let mono_bold_bytes = load_fc_font(&mono_bold_pattern)
            .or_else(|| load_fc_font("monospace:bold"))
            .or_else(|| load_fc_font(mono_family));
        if let Some(bytes) = mono_bold_bytes {
            fonts.font_data.insert(
                "system-mono-bold".into(),
                Arc::new(FontData::from_owned(bytes)),
            );
            let mut chain = vec!["system-mono-bold".to_owned()];
            if let Some(mono) = fonts.families.get(&FontFamily::Monospace) {
                chain.extend(mono.iter().cloned());
            }
            fonts
                .families
                .insert(FontFamily::Name("mono-bold".into()), chain);
        }
        ctx.set_fonts(fonts);
    }

    pub(crate) fn open(&mut self, req: OpenCodeRequest) {
        let key = TabKey {
            endpoint_id: req.endpoint_id,
            tab_id: req.tab_id,
        };
        self.dismissed_legacy.remove(&key);
        let target = match req.ssh_target {
            Some(host) => BackendTarget::Ssh(host),
            None => BackendTarget::Local,
        };
        self.sessions
            .entry(key)
            .or_insert_with(|| CodeSession::new(target, req.root_dir, self.wake.clone()));
    }

    pub(crate) fn sync_context(&mut self, ctx: &ShellContext) {
        if !ctx.is_legacy_code_tab {
            return;
        }
        let Some(tab_id) = ctx.tab_id.clone() else {
            return;
        };
        let key = TabKey {
            endpoint_id: ctx.endpoint_id.clone(),
            tab_id,
        };
        if self.dismissed_legacy.contains(&key) || self.sessions.contains_key(&key) {
            return;
        }
        let target = match ctx.ssh_target.clone() {
            Some(host) => BackendTarget::Ssh(host),
            None => BackendTarget::Local,
        };
        let root_dir = ctx.tab_cwd.clone().unwrap_or_else(|| ".".to_owned());
        self.sessions
            .insert(key, CodeSession::new(target, root_dir, self.wake.clone()));
    }

    fn active_key(shell: &ShellContext) -> Option<TabKey> {
        let tab_id = shell.tab_id.as_ref()?;
        Some(TabKey {
            endpoint_id: shell.endpoint_id.clone(),
            tab_id: tab_id.clone(),
        })
    }

    pub(crate) fn is_visible(&self, shell: &ShellContext) -> bool {
        let Some(key) = Self::active_key(shell) else {
            return false;
        };
        shell.pane_rect.2 > 0 && shell.pane_rect.3 > 0 && self.sessions.contains_key(&key)
    }

    pub(crate) fn poll(&mut self, ctx: &Context) -> bool {
        let mut changed = false;
        for session in self.sessions.values_mut() {
            changed |= session.poll(ctx);
        }
        changed
    }

    pub(crate) fn show(
        &mut self,
        ctx: &Context,
        shell: &ShellContext,
        theme: &Theme,
        base_px: f32,
        pane_rect: Rect,
    ) -> bool {
        let pal = CodePalette::from_shell(&shell.palette, theme);
        if self.applied_palette != Some(pal) {
            pal.apply_to_egui(ctx);
            self.applied_palette = Some(pal);
        }
        let Some(key) = Self::active_key(shell) else {
            return false;
        };
        let Some(session) = self.sessions.get_mut(&key) else {
            return false;
        };
        let close = session.show(ctx, pane_rect, base_px, &pal);
        if close {
            self.sessions.remove(&key);
            if shell.is_legacy_code_tab {
                self.dismissed_legacy.insert(key);
            }
            return false;
        }
        true
    }
}

fn load_fc_font(pattern: &str) -> Option<Vec<u8>> {
    let output = Command::new("fc-match")
        .args(["-f", "%{file}", pattern])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if path.is_empty() {
        return None;
    }
    std::fs::read(path).ok()
}
