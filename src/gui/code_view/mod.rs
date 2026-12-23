//! Native GPU-accelerated Code & Document View for `herdrapp`.
//!
//! Styled strictly with Herdr's live shell palette (Catppuccin / Terminal / custom)
//! so its chrome, right-side file explorer, tabs, and document/code surfaces match
//! Herdr's workspace sidebar, tab bar, and git graph.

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

use egui::{
    Align, Align2, Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    Frame, Key, Layout, Margin, Order, Pos2, Rect, RichText, ScrollArea, Sense, TextEdit, Ui, Vec2,
};

use crate::gui::theme::Theme;
use crate::gui_host::{OpenCodeRequest, ShellContext};

use backend::{BackendTarget, DirEntry, FileData, SearchHit};
use document::{DocKind, DocxMode, MarkdownMode, OpenDocument};
use explorer::{ExplorerAction, FileExplorer};
use palette::{flat_button, path_tail, truncate_to_width, CodePalette};

const TOP_BAR_HEIGHT: f32 = 28.0;
const STATUS_BAR_HEIGHT: f32 = 22.0;
const TAB_MAX_WIDTH: f32 = 176.0;
const TAB_MIN_WIDTH: f32 = 72.0;
const TAB_HEIGHT: f32 = 20.0;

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
    endpoint_label: String,
    target: BackendTarget,
    explorer: FileExplorer,
    show_explorer: bool,
    explorer_width: f32,
    docs: Vec<OpenDocument>,
    active_doc: usize,
    font_size: f32,
    status: String,
    search_modal: Option<SearchModal>,
    tree_modal: Option<TreeModal>,
    close_confirm: Option<usize>,
    search_serial: u64,
    tx: mpsc::Sender<SessionEvent>,
    rx: mpsc::Receiver<SessionEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl CodeSession {
    fn new(
        endpoint_label: String,
        target: BackendTarget,
        root_dir: String,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut session = Self {
            endpoint_label,
            target,
            explorer: FileExplorer::new(root_dir.clone()),
            show_explorer: true,
            explorer_width: 248.0,
            docs: Vec::new(),
            active_doc: 0,
            font_size: 13.5,
            status: String::new(),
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
                self.status = err;
                return;
            }
        };
        doc.saving = true;
        let path = doc.path.clone();
        let target = self.target.clone();
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        self.status = format!("saving {}…", doc.name);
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
                    if let Some(doc) = self.docs.iter_mut().find(|d| d.path == path) {
                        doc.saving = false;
                        match result {
                            Ok(mtime_ms) => {
                                doc.mtime_ms = mtime_ms;
                                doc.baseline = doc.text.clone();
                                doc.dirty = false;
                                self.status = format!("saved {}", doc.name);
                                if doc.kind == DocKind::Docx {
                                    let p = doc.path.clone();
                                    self.fetch_file(p);
                                }
                            }
                            Err(err) => {
                                self.status = format!("save failed: {err}");
                            }
                        }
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
                        Ok(msg) => self.status = msg,
                        Err(err) => self.status = format!("error: {err}"),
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
                            doc.markdown_mode = MarkdownMode::Split;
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
                    self.status = "save edited files before closing".into();
                }
            } else if ctx.input(|i| i.key_pressed(Key::Equals) || i.key_pressed(Key::Plus)) {
                self.zoom_active(1.15);
            } else if ctx.input(|i| i.key_pressed(Key::Minus)) {
                self.zoom_active(1.0 / 1.15);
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
        self.font_size = (self.font_size * factor).clamp(10.0, 26.0);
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
        self.font_size = 13.5;
    }

    fn show(&mut self, ctx: &Context, pane_rect: Rect, pal: &CodePalette) -> bool {
        let mut close_requested = self.handle_shortcuts(ctx);
        let mut save_clicked = false;
        let mut reload_clicked = false;
        let mut open_quick_files = false;
        let mut open_workspace_search = false;
        let mut request_close_idx: Option<usize> = None;

        let total_w = pane_rect.width().max(100.0);
        let total_h = pane_rect.height().max(80.0);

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

                    // ── Top bar (matches Herdr's flat panel_bg tab strip) ──
                    Frame::NONE
                        .fill(pal.panel_bg)
                        .inner_margin(Margin::symmetric(8, 0))
                        .show(ui, |ui| {
                            ui.set_min_size(Vec2::new(total_w - 16.0, TOP_BAR_HEIGHT));
                            ui.set_max_size(Vec2::new(total_w - 16.0, TOP_BAR_HEIGHT));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 0.0);

                                // Right-aligned compact Herdr-style controls (never squished by long filenames)
                                if flat_button(ui, "terminal ✕", false, true, pal)
                                    .on_hover_text("Return to terminal (Ctrl+Q)")
                                    .clicked()
                                {
                                    close_requested = true;
                                }
                                if flat_button(ui, "files", self.show_explorer, true, pal)
                                    .on_hover_text("Toggle right file sidebar (Ctrl+B)")
                                    .clicked()
                                {
                                    self.show_explorer = !self.show_explorer;
                                }
                                ui.label(RichText::new("│").color(pal.surface_dim));
                                if flat_button(ui, "↻", false, !self.docs.is_empty(), pal)
                                    .on_hover_text("Reload file (F5)")
                                    .clicked()
                                {
                                    reload_clicked = true;
                                }
                                let can_save = self
                                    .docs
                                    .get(self.active_doc)
                                    .is_some_and(|d| d.is_editable() && d.dirty);
                                if flat_button(ui, "save", can_save, can_save, pal)
                                    .on_hover_text("Save (Ctrl+S)")
                                    .clicked()
                                {
                                    save_clicked = true;
                                }
                                if flat_button(ui, "search", false, true, pal)
                                    .on_hover_text("Search workspace (Ctrl+Shift+F)")
                                    .clicked()
                                {
                                    open_workspace_search = true;
                                }
                                if flat_button(ui, "open", false, true, pal)
                                    .on_hover_text("Quick open (Ctrl+P)")
                                    .clicked()
                                {
                                    open_quick_files = true;
                                }

                                // Remaining width on the left belongs strictly to scrollable file tabs
                                let tabs_w = (ui.available_width() - 8.0).max(40.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(tabs_w, TOP_BAR_HEIGHT),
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
                                                        Vec2::new(4.0, 0.0);
                                                    self.show_file_tabs(
                                                        ui,
                                                        pal,
                                                        &mut request_close_idx,
                                                    );
                                                });
                                            });
                                    },
                                );
                            });
                        });

                    // 1px bottom border under top bar
                    let (top_div, _) =
                        ui.allocate_exact_size(Vec2::new(total_w, 1.0), Sense::hover());
                    ui.painter().rect_filled(top_div, 0.0, pal.surface_dim);

                    // ── Main body: Document/Editor on LEFT, Explorer sidebar on RIGHT ──
                    let body_h = (total_h - TOP_BAR_HEIGHT - STATUS_BAR_HEIGHT - 2.0).max(40.0);
                    let mut explorer_action: Option<ExplorerAction> = None;

                    let splitter_w = if self.show_explorer { 3.0 } else { 0.0 };
                    let exp_w = if self.show_explorer {
                        self.explorer_width
                            .clamp(170.0, (total_w * 0.42).max(170.0))
                    } else {
                        0.0
                    };
                    let main_w = (total_w - exp_w - splitter_w).max(120.0);

                    ui.allocate_ui_with_layout(
                        Vec2::new(total_w, body_h),
                        Layout::left_to_right(Align::Min),
                        |ui| {
                            ui.spacing_mut().item_spacing = Vec2::ZERO;

                            // Left: active document / code viewer
                            ui.allocate_ui_with_layout(
                                Vec2::new(main_w, body_h),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_clip_rect(ui.max_rect());
                                    ui.set_min_size(Vec2::new(main_w, body_h));
                                    ui.set_max_size(Vec2::new(main_w, body_h));
                                    self.show_active_document(ui, pal);
                                },
                            );

                            // Right: draggable splitter + File Explorer sidebar
                            if self.show_explorer {
                                let (sep_rect, sep_resp) = ui
                                    .allocate_exact_size(Vec2::new(splitter_w, body_h), Sense::drag());
                                if sep_resp.dragged() {
                                    self.explorer_width = (self.explorer_width
                                        - sep_resp.drag_delta().x)
                                        .clamp(170.0, (total_w * 0.45).max(180.0));
                                }
                                let line_color = if sep_resp.hovered() || sep_resp.dragged() {
                                    ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                                    pal.accent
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
                                        explorer_action = self.explorer.show(ui, active_path, pal);
                                    },
                                );
                            }
                        },
                    );

                    if let Some(action) = explorer_action {
                        self.handle_explorer_action(action);
                    }

                    // 1px top border above status bar
                    let (bot_div, _) =
                        ui.allocate_exact_size(Vec2::new(total_w, 1.0), Sense::hover());
                    ui.painter().rect_filled(bot_div, 0.0, pal.surface_dim);

                    // ── Bottom status bar ──
                    Frame::NONE
                        .fill(pal.panel_bg)
                        .inner_margin(Margin::symmetric(10, 0))
                        .show(ui, |ui| {
                            ui.set_min_size(Vec2::new(total_w - 20.0, STATUS_BAR_HEIGHT));
                            ui.set_max_size(Vec2::new(total_w - 20.0, STATUS_BAR_HEIGHT));
                            ui.horizontal_centered(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);
                                let badge = match &self.target {
                                    BackendTarget::Local => self.endpoint_label.to_lowercase(),
                                    BackendTarget::Ssh(host) => format!("ssh:{host}"),
                                };
                                ui.label(
                                    RichText::new(badge)
                                        .font(FontId::monospace(11.5))
                                        .color(pal.accent),
                                );
                                ui.label(RichText::new("│").color(pal.surface_dim));
                                let path_text = self
                                    .docs
                                    .get(self.active_doc)
                                    .map(|d| d.path.as_str())
                                    .unwrap_or(&self.explorer.root);
                                let max_chars = ((total_w - 260.0) / 7.5).clamp(24.0, 110.0) as usize;
                                ui.label(
                                    RichText::new(path_tail(path_text, max_chars))
                                        .font(FontId::monospace(11.5))
                                        .color(pal.overlay1),
                                )
                                .on_hover_text(path_text);
                                if !self.status.is_empty() {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(&self.status)
                                                .font(FontId::monospace(11.5))
                                                .color(pal.yellow),
                                        );
                                    });
                                }
                            });
                        });
                });
            });

        if save_clicked {
            self.save_active();
        }
        if reload_clicked {
            self.reload_active();
        }
        if open_quick_files {
            self.start_search(SearchKind::Files);
        }
        if open_workspace_search {
            self.start_search(SearchKind::Workspace);
        }
        if let Some(idx) = request_close_idx {
            if self.docs.get(idx).is_some_and(|d| d.dirty) {
                self.close_confirm = Some(idx);
            } else {
                self.close_doc(idx);
            }
        }

        self.show_search_modal(ctx, pane_rect, pal);
        self.show_tree_modal(ctx, pane_rect, pal);
        self.show_close_confirm_modal(ctx, pane_rect, pal);

        close_requested
    }

    fn show_file_tabs(
        &mut self,
        ui: &mut Ui,
        pal: &CodePalette,
        request_close_idx: &mut Option<usize>,
    ) {
        let font = FontId::monospace(12.0);
        for idx in 0..self.docs.len() {
            let is_active = idx == self.active_doc;
            let dirty = self.docs[idx].dirty;
            let raw_label = if dirty {
                format!("{} •", self.docs[idx].name)
            } else {
                self.docs[idx].name.clone()
            };
            let text_w = ui.fonts(|f| {
                f.layout_no_wrap(raw_label.clone(), font.clone(), Color32::WHITE)
                    .size()
                    .x
            });
            // Uniform bounded tab width so long filenames truncate cleanly instead of stretching/squishing.
            let close_w = 18.0;
            let pad_x = 10.0;
            let tab_w = (text_w + close_w + pad_x * 2.0).clamp(TAB_MIN_WIDTH, TAB_MAX_WIDTH);
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(tab_w, TAB_HEIGHT), Sense::click());

            let close_rect = Rect::from_min_max(
                Pos2::new(rect.max.x - close_w - 2.0, rect.min.y),
                Pos2::new(rect.max.x - 2.0, rect.max.y),
            );
            let pointer_in_close = resp.hover_pos().is_some_and(|pos| close_rect.contains(pos));

            let bg = if is_active {
                pal.accent
            } else if resp.hovered() {
                pal.surface1
            } else {
                pal.surface0
            };
            let fg = if is_active {
                pal.accent_fg
            } else if resp.hovered() {
                pal.text
            } else {
                pal.overlay1
            };
            ui.painter().rect_filled(rect, CornerRadius::same(2), bg);

            let avail_text_w = (tab_w - close_w - pad_x - 6.0).max(16.0);
            let shown = truncate_to_width(ui, &raw_label, &font, avail_text_w);
            ui.painter().text(
                Pos2::new(rect.min.x + 8.0, rect.center().y),
                Align2::LEFT_CENTER,
                shown,
                font.clone(),
                fg,
            );
            ui.painter().text(
                close_rect.center(),
                Align2::CENTER_CENTER,
                "×",
                FontId::monospace(12.5),
                if pointer_in_close {
                    if is_active {
                        pal.accent_fg
                    } else {
                        pal.red
                    }
                } else if is_active {
                    pal.accent_fg
                } else {
                    pal.overlay0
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

    fn show_active_document(&mut self, ui: &mut Ui, pal: &CodePalette) {
        let font_size = self.font_size;
        let Some(doc) = self.docs.get_mut(self.active_doc) else {
            Frame::NONE.fill(pal.bg).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("select a file on the right, or press ctrl+p")
                            .font(FontId::monospace(13.0))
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
                                .font(FontId::monospace(12.5))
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
                    paged.show(ui, true, pal);
                }
            }
            DocKind::Image => {
                if let Some(img) = doc.image.as_mut() {
                    img.show(ui, pal);
                }
            }
            DocKind::Markdown => {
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
                                pal,
                            )
                            .clicked()
                            {
                                doc.markdown_mode = MarkdownMode::Preview;
                            }
                            if flat_button(
                                ui,
                                "split",
                                doc.markdown_mode == MarkdownMode::Split,
                                true,
                                pal,
                            )
                            .clicked()
                            {
                                doc.markdown_mode = MarkdownMode::Split;
                            }
                            if flat_button(
                                ui,
                                "source",
                                doc.markdown_mode == MarkdownMode::Source,
                                true,
                                pal,
                            )
                            .clicked()
                            {
                                doc.markdown_mode = MarkdownMode::Source;
                            }
                            ui.label(RichText::new("│").color(pal.surface_dim));
                            if flat_button(ui, "find", doc.editor.find_open, true, pal)
                                .on_hover_text("Find in file (Ctrl+F)")
                                .clicked()
                            {
                                if doc.markdown_mode == MarkdownMode::Preview {
                                    doc.markdown_mode = MarkdownMode::Split;
                                }
                                doc.editor.open_find();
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
                                    doc.markdown_cache.show(ui, font_size, pal);
                                });
                        });
                    }
                    MarkdownMode::Source => {
                        let id = doc.path.clone();
                        let ext = doc.ext.clone();
                        if doc
                            .editor
                            .show(ui, &id, &ext, &mut doc.text, font_size, false, pal)
                        {
                            doc.dirty = doc.text != doc.baseline;
                        }
                    }
                    MarkdownMode::Split => {
                        let total = ui.available_size();
                        let half = (total.x * 0.5 - 1.0).max(100.0);
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::ZERO;
                            ui.allocate_ui_with_layout(
                                Vec2::new(half, total.y),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_clip_rect(ui.max_rect());
                                    ui.set_min_size(Vec2::new(half, total.y));
                                    ui.set_max_size(Vec2::new(half, total.y));
                                    let id = doc.path.clone();
                                    let ext = doc.ext.clone();
                                    if doc.editor.show(
                                        ui,
                                        &id,
                                        &ext,
                                        &mut doc.text,
                                        font_size,
                                        false,
                                        pal,
                                    ) {
                                        doc.dirty = doc.text != doc.baseline;
                                    }
                                },
                            );
                            let (vdiv, _) =
                                ui.allocate_exact_size(Vec2::new(1.0, total.y), Sense::hover());
                            ui.painter().rect_filled(vdiv, 0.0, pal.surface_dim);
                            let right_w = (total.x - half - 1.0).max(100.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(right_w, total.y),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_clip_rect(ui.max_rect());
                                    doc.markdown_cache.parse_if_needed(&doc.text);
                                    Frame::NONE.fill(pal.bg).show(ui, |ui| {
                                        ScrollArea::vertical()
                                            .id_salt(("md-split-preview", &doc.path))
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                doc.markdown_cache.show(ui, font_size, pal);
                                            });
                                    });
                                },
                            );
                        });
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
                                "page view",
                                doc.docx_mode == DocxMode::PageView,
                                true,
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
                                "edit markdown",
                                doc.docx_mode == DocxMode::EditMarkdown,
                                true,
                                pal,
                            )
                            .clicked()
                            {
                                doc.docx_mode = DocxMode::EditMarkdown;
                            }
                            if doc.dirty {
                                ui.label(RichText::new("│").color(pal.surface_dim));
                                ui.label(
                                    RichText::new("edited · ctrl+s patches docx")
                                        .font(FontId::monospace(11.5))
                                        .color(pal.yellow),
                                );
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
                            paged.show(ui, false, pal);
                        }
                    }
                    DocxMode::EditMarkdown => {
                        let id = doc.path.clone();
                        if doc
                            .editor
                            .show(ui, &id, "md", &mut doc.text, font_size, false, pal)
                        {
                            doc.dirty = doc.text != doc.baseline;
                        }
                    }
                }
            }
            DocKind::Code => {
                let id = doc.path.clone();
                let ext = doc.ext.clone();
                if doc
                    .editor
                    .show(ui, &id, &ext, &mut doc.text, font_size, false, pal)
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

    fn show_search_modal(&mut self, ctx: &Context, pane_rect: Rect, pal: &CodePalette) {
        let Some(modal) = self.search_modal.as_mut() else {
            return;
        };
        let mut close = false;
        let mut query_changed = false;
        let mut chosen: Option<(String, Option<usize>)> = None;

        let title = match modal.kind {
            SearchKind::Files => "open file",
            SearchKind::Workspace => "search workspace",
        };
        let width = (pane_rect.width() * 0.62).clamp(320.0, 640.0);
        let pos = Pos2::new(pane_rect.center().x - width * 0.5, pane_rect.min.y + 40.0);

        egui::Window::new(
            RichText::new(title)
                .font(FontId::monospace(12.5))
                .color(pal.text),
        )
        .fixed_pos(pos)
        .fixed_size(Vec2::new(width, 360.0))
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                let resp = ui.add(
                    TextEdit::singleline(&mut modal.query)
                        .font(FontId::monospace(12.5))
                        .desired_width(ui.available_width() - 28.0)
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
                if flat_button(ui, "✕", false, true, pal).clicked() {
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
                let font = FontId::monospace(12.0);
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
                                ui.allocate_exact_size(Vec2::new(row_w, 22.0), Sense::click());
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
                                truncate_to_width(ui, &label, &font, (row_w - 12.0).max(20.0));
                            ui.painter().text(
                                Pos2::new(rect.min.x + 6.0, rect.center().y),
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

    fn show_tree_modal(&mut self, ctx: &Context, pane_rect: Rect, pal: &CodePalette) {
        let Some(modal) = self.tree_modal.as_mut() else {
            return;
        };
        let mut cancel = false;
        let mut confirm = false;

        let title = match modal {
            TreeModal::NewFile { .. } => "new file",
            TreeModal::NewFolder { .. } => "new folder",
            TreeModal::Rename { .. } => "rename",
            TreeModal::Delete { .. } => "delete",
        };
        let width = 340.0;
        let pos = Pos2::new(pane_rect.center().x - width * 0.5, pane_rect.min.y + 80.0);
        egui::Window::new(
            RichText::new(title)
                .font(FontId::monospace(12.5))
                .color(pal.text),
        )
        .fixed_pos(pos)
        .fixed_size(Vec2::new(width, 96.0))
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            match modal {
                TreeModal::NewFile { name, focus, .. }
                | TreeModal::NewFolder { name, focus, .. }
                | TreeModal::Rename { name, focus, .. } => {
                    let resp = ui.add(
                        TextEdit::singleline(name)
                            .font(FontId::monospace(12.5))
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
                if flat_button(ui, "confirm", true, true, pal).clicked() {
                    confirm = true;
                }
                if flat_button(ui, "cancel", false, true, pal).clicked() {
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

    fn show_close_confirm_modal(&mut self, ctx: &Context, pane_rect: Rect, pal: &CodePalette) {
        let Some(idx) = self.close_confirm else {
            return;
        };
        let Some(name) = self.docs.get(idx).map(|d| d.name.clone()) else {
            self.close_confirm = None;
            return;
        };
        let mut discard = false;
        let mut cancel = false;
        let width = 320.0;
        let pos = Pos2::new(pane_rect.center().x - width * 0.5, pane_rect.min.y + 90.0);
        egui::Window::new(
            RichText::new("unsaved changes")
                .font(FontId::monospace(12.5))
                .color(pal.text),
        )
        .fixed_pos(pos)
        .fixed_size(Vec2::new(width, 92.0))
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.label(RichText::new(format!("\"{name}\" has unsaved changes.")).color(pal.subtext0));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if flat_button(ui, "discard & close", true, true, pal).clicked() {
                    discard = true;
                }
                if flat_button(ui, "cancel", false, true, pal).clicked()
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
        self.sessions.entry(key).or_insert_with(|| {
            CodeSession::new(req.endpoint_label, target, req.root_dir, self.wake.clone())
        });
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
        self.sessions.insert(
            key,
            CodeSession::new(
                ctx.endpoint_label.clone(),
                target,
                root_dir,
                self.wake.clone(),
            ),
        );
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
        let close = session.show(ctx, pane_rect, &pal);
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
