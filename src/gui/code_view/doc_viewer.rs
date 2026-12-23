//! GPU-accelerated continuous multi-page PDF/DOCX viewer and smooth Image viewer.
//!
//! Pages are rasterized lazily via `pdftoppm` on background threads and cached
//! as GPU `egui::TextureHandle` textures. Zooming scales existing textures
//! immediately at 60fps and upgrades DPI seamlessly in the background so pages
//! never blank out or disappear.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;

use egui::{
    Color32, ColorImage, Frame, Margin, Pos2, Rect, RichText, Sense, Stroke, TextureHandle,
    TextureOptions, Ui, Vec2,
};
use image::{ImageDecoder, ImageReader, Limits};

const MAX_CACHED_TEXTURES: usize = 24;
const PAGE_GAP: f32 = 16.0;
const CANVAS_PAD: f32 = 24.0;
const CANVAS_BG: Color32 = Color32::from_rgb(24, 24, 27);
const TOOLBAR_BG: Color32 = Color32::from_rgb(33, 35, 40);
const PAGE_SHADOW: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 95);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ZoomMode {
    FitWidth,
    FitPage,
    Manual,
}

pub(crate) enum PdfEvent {
    Metadata {
        doc_gen: u64,
        pdf_path: PathBuf,
        pages: Vec<(f32, f32)>,
        error: Option<String>,
    },
    PageRendered {
        doc_gen: u64,
        page: u32,
        dpi: u32,
        image: Result<ColorImage, String>,
    },
    TextExtracted {
        doc_gen: u64,
        text: Result<String, String>,
    },
}

struct CachedPage {
    dpi: u32,
    texture: TextureHandle,
    last_used: u64,
}

pub(crate) struct PagedDocViewer {
    doc_gen: u64,
    pub(crate) pdf_path: Option<PathBuf>,
    /// Page sizes in PDF points `(width_pt, height_pt)`.
    pub(crate) pages: Vec<(f32, f32)>,
    pub(crate) loading_meta: bool,
    pub(crate) meta_error: Option<String>,
    pub(crate) zoom: f32,
    pub(crate) zoom_mode: ZoomMode,
    pub(crate) current_page: u32,
    page_jump_input: String,
    jump_to_page: Option<u32>,
    pub(crate) text_mode: bool,
    extracted_text: Option<Result<String, String>>,
    extracting_text: bool,
    textures: HashMap<u32, CachedPage>,
    in_flight: HashSet<(u32, u32)>,
    frame_tick: u64,
    scroll_offset: Vec2,
    tx: mpsc::Sender<PdfEvent>,
    rx: mpsc::Receiver<PdfEvent>,
    wake: std::sync::Arc<dyn Fn() + Send + Sync>,
}

impl PagedDocViewer {
    pub(crate) fn new(wake: std::sync::Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            doc_gen: 0,
            pdf_path: None,
            pages: Vec::new(),
            loading_meta: false,
            meta_error: None,
            zoom: 1.0,
            zoom_mode: ZoomMode::FitWidth,
            current_page: 1,
            page_jump_input: "1".to_owned(),
            jump_to_page: None,
            text_mode: false,
            extracted_text: None,
            extracting_text: false,
            textures: HashMap::new(),
            in_flight: HashSet::new(),
            frame_tick: 0,
            scroll_offset: Vec2::ZERO,
            tx,
            rx,
            wake,
        }
    }

    pub(crate) fn load_pdf(&mut self, pdf_path: PathBuf) {
        self.doc_gen += 1;
        let gen = self.doc_gen;
        self.pdf_path = Some(pdf_path.clone());
        self.pages.clear();
        self.loading_meta = true;
        self.meta_error = None;
        self.textures.clear();
        self.in_flight.clear();
        self.extracted_text = None;
        self.extracting_text = false;
        self.current_page = 1;
        self.page_jump_input = "1".to_owned();
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let res = read_pdf_metadata(&pdf_path);
            let event = match res {
                Ok(pages) => PdfEvent::Metadata {
                    doc_gen: gen,
                    pdf_path,
                    pages,
                    error: None,
                },
                Err(err) => PdfEvent::Metadata {
                    doc_gen: gen,
                    pdf_path,
                    pages: Vec::new(),
                    error: Some(err.to_string()),
                },
            };
            let _ = tx.send(event);
            wake();
        });
    }

    pub(crate) fn load_docx(&mut self, docx_path: PathBuf, draft_markdown: Option<String>) {
        self.doc_gen += 1;
        let gen = self.doc_gen;
        self.pdf_path = None;
        self.loading_meta = true;
        self.meta_error = None;
        self.in_flight.clear();
        self.extracted_text = None;
        self.extracting_text = false;
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let converted =
                crate::editor::docx::convert_to_pdf(&docx_path, draft_markdown.as_deref());
            let event = match converted {
                Ok(pdf_path) => match read_pdf_metadata(&pdf_path) {
                    Ok(pages) => PdfEvent::Metadata {
                        doc_gen: gen,
                        pdf_path,
                        pages,
                        error: None,
                    },
                    Err(err) => PdfEvent::Metadata {
                        doc_gen: gen,
                        pdf_path,
                        pages: Vec::new(),
                        error: Some(err.to_string()),
                    },
                },
                Err(err) => PdfEvent::Metadata {
                    doc_gen: gen,
                    pdf_path: docx_path,
                    pages: Vec::new(),
                    error: Some(format!("DOCX page preview failed: {err}")),
                },
            };
            let _ = tx.send(event);
            wake();
        });
    }

    pub(crate) fn poll(&mut self, ctx: &egui::Context) -> bool {
        let mut changed = false;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                PdfEvent::Metadata {
                    doc_gen,
                    pdf_path,
                    pages,
                    error,
                } if doc_gen == self.doc_gen => {
                    self.loading_meta = false;
                    self.pdf_path = Some(pdf_path);
                    self.pages = pages;
                    self.meta_error = error;
                    self.textures.clear();
                    self.in_flight.clear();
                    changed = true;
                }
                PdfEvent::PageRendered {
                    doc_gen,
                    page,
                    dpi,
                    image,
                } if doc_gen == self.doc_gen => {
                    self.in_flight.remove(&(page, dpi));
                    if let Ok(color_image) = image {
                        let keep = self.textures.get(&page).is_none_or(|old| dpi >= old.dpi);
                        if keep {
                            let handle = ctx.load_texture(
                                format!("pdf-{doc_gen}-p{page}-d{dpi}"),
                                color_image,
                                TextureOptions::LINEAR,
                            );
                            self.textures.insert(
                                page,
                                CachedPage {
                                    dpi,
                                    texture: handle,
                                    last_used: self.frame_tick,
                                },
                            );
                            self.evict_old_textures();
                        }
                    }
                    changed = true;
                }
                PdfEvent::TextExtracted { doc_gen, text } if doc_gen == self.doc_gen => {
                    self.extracting_text = false;
                    self.extracted_text = Some(text);
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }

    fn evict_old_textures(&mut self) {
        if self.textures.len() <= MAX_CACHED_TEXTURES {
            return;
        }
        let mut order: Vec<(u64, u32)> = self
            .textures
            .iter()
            .map(|(&p, entry)| (entry.last_used, p))
            .collect();
        order.sort_unstable();
        let drop_count = self.textures.len().saturating_sub(MAX_CACHED_TEXTURES);
        for (_, page) in order.into_iter().take(drop_count) {
            self.textures.remove(&page);
        }
    }

    fn request_page(&mut self, page: u32, dpi: u32) {
        let Some(pdf_path) = self.pdf_path.clone() else {
            return;
        };
        if self.textures.get(&page).is_some_and(|c| c.dpi >= dpi) {
            return;
        }
        if !self.in_flight.insert((page, dpi)) {
            return;
        }
        let gen = self.doc_gen;
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let image = render_pdf_page_image(&pdf_path, page, dpi).map_err(|e| e.to_string());
            let _ = tx.send(PdfEvent::PageRendered {
                doc_gen: gen,
                page,
                dpi,
                image,
            });
            wake();
        });
    }

    fn ensure_text_extracted(&mut self) {
        if self.extracted_text.is_some() || self.extracting_text {
            return;
        }
        let Some(pdf_path) = self.pdf_path.clone() else {
            return;
        };
        self.extracting_text = true;
        let gen = self.doc_gen;
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let text = extract_pdf_text(&pdf_path).map_err(|e| e.to_string());
            let _ = tx.send(PdfEvent::TextExtracted { doc_gen: gen, text });
            wake();
        });
    }

    pub(crate) fn zoom_by(&mut self, factor: f32) {
        self.zoom_mode = ZoomMode::Manual;
        self.zoom = (self.zoom * factor).clamp(0.25, 4.0);
    }

    pub(crate) fn reset_zoom(&mut self) {
        self.zoom_mode = ZoomMode::FitWidth;
        self.zoom = 1.0;
    }

    pub(crate) fn show(&mut self, ui: &mut Ui, allow_text_toggle: bool) {
        self.frame_tick += 1;

        // Viewer toolbar
        Frame::NONE
            .fill(TOOLBAR_BG)
            .inner_margin(Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let total = self.pages.len() as u32;
                    if total > 0 && !self.text_mode {
                        if ui
                            .add_enabled(self.current_page > 1, egui::Button::new("◀"))
                            .clicked()
                        {
                            self.jump_to_page = Some(self.current_page.saturating_sub(1).max(1));
                        }
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.page_jump_input)
                                .desired_width(38.0),
                        );
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            if let Ok(p) = self.page_jump_input.trim().parse::<u32>() {
                                self.jump_to_page = Some(p.clamp(1, total));
                            } else {
                                self.page_jump_input = self.current_page.to_string();
                            }
                        }
                        ui.label(
                            RichText::new(format!("/ {total}"))
                                .color(Color32::from_rgb(165, 172, 184)),
                        );
                        if ui
                            .add_enabled(self.current_page < total, egui::Button::new("▶"))
                            .clicked()
                        {
                            self.jump_to_page = Some((self.current_page + 1).min(total));
                        }
                        ui.separator();
                    }

                    if !self.text_mode {
                        if ui.button("−").on_hover_text("Zoom out (Ctrl+-)").clicked() {
                            self.zoom_by(1.0 / 1.2);
                        }
                        let pct = format!("{}%", (self.zoom * 100.0).round() as u32);
                        if ui.button(&pct).on_hover_text("Reset to 100%").clicked() {
                            self.zoom_mode = ZoomMode::Manual;
                            self.zoom = 1.0;
                        }
                        if ui.button("+").on_hover_text("Zoom in (Ctrl++)").clicked() {
                            self.zoom_by(1.2);
                        }
                        if ui
                            .selectable_label(self.zoom_mode == ZoomMode::FitWidth, "Fit Width")
                            .clicked()
                        {
                            self.zoom_mode = ZoomMode::FitWidth;
                        }
                        if ui
                            .selectable_label(self.zoom_mode == ZoomMode::FitPage, "Fit Page")
                            .clicked()
                        {
                            self.zoom_mode = ZoomMode::FitPage;
                        }
                    }

                    if allow_text_toggle {
                        ui.separator();
                        if ui
                            .selectable_label(
                                self.text_mode,
                                if self.text_mode {
                                    "Page View"
                                } else {
                                    "Text View"
                                },
                            )
                            .clicked()
                        {
                            self.text_mode = !self.text_mode;
                            if self.text_mode {
                                self.ensure_text_extracted();
                            }
                        }
                    }

                    if self.loading_meta || !self.in_flight.is_empty() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spinner();
                        });
                    }
                });
            });

        // Handle Ctrl+Wheel / pinch zoom inside the viewer area.
        let hovered_rect = ui.available_rect_before_wrap();
        if ui.rect_contains_pointer(hovered_rect) && !self.text_mode {
            let (zoom_delta, ctrl, scroll_y) =
                ui.input(|i| (i.zoom_delta(), i.modifiers.ctrl, i.smooth_scroll_delta.y));
            if (zoom_delta - 1.0).abs() > 0.001 {
                self.zoom_by(zoom_delta);
            } else if ctrl && scroll_y.abs() > 0.1 {
                let factor = (1.0 + scroll_y * 0.003).clamp(0.75, 1.35);
                self.zoom_by(factor);
            }
        }

        if let Some(err) = &self.meta_error {
            Frame::NONE
                .fill(CANVAS_BG)
                .inner_margin(Margin::same(24))
                .show(ui, |ui| {
                    ui.colored_label(Color32::from_rgb(240, 128, 128), err);
                });
            return;
        }

        if self.loading_meta && self.pages.is_empty() {
            Frame::NONE
                .fill(CANVAS_BG)
                .inner_margin(Margin::same(24))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Rendering document…");
                    });
                });
            return;
        }

        if self.text_mode {
            self.ensure_text_extracted();
            Frame::NONE
                .fill(Color32::from_rgb(30, 30, 30))
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    egui::ScrollArea::both()
                        .id_salt(("pdf-text", self.doc_gen))
                        .auto_shrink([false, false])
                        .show(ui, |ui| match &self.extracted_text {
                            None => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label("Extracting text…");
                                });
                            }
                            Some(Err(err)) => {
                                ui.colored_label(Color32::from_rgb(240, 128, 128), err);
                            }
                            Some(Ok(text)) => {
                                let mut buf = text.as_str();
                                ui.add(
                                    egui::TextEdit::multiline(&mut buf)
                                        .font(egui::FontId::monospace(13.5))
                                        .frame(false)
                                        .desired_width(ui.available_width()),
                                );
                            }
                        });
                });
            return;
        }

        if self.pages.is_empty() {
            Frame::NONE.fill(CANVAS_BG).show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label("Empty document");
                });
            });
            return;
        }

        let viewport = ui.available_size();
        let first_pt = self.pages[0];
        let base_fit_width = ((viewport.x - CANVAS_PAD * 2.0).max(200.0)
            / (first_pt.0 * (96.0 / 72.0)))
            .clamp(0.25, 4.0);
        let base_fit_page = {
            let w = (viewport.x - CANVAS_PAD * 2.0).max(200.0) / (first_pt.0 * (96.0 / 72.0));
            let h = (viewport.y - CANVAS_PAD * 2.0).max(200.0) / (first_pt.1 * (96.0 / 72.0));
            w.min(h).clamp(0.25, 4.0)
        };
        match self.zoom_mode {
            ZoomMode::FitWidth => self.zoom = base_fit_width,
            ZoomMode::FitPage => self.zoom = base_fit_page,
            ZoomMode::Manual => {}
        }

        // Layout every page in logical pixels.
        let pts_to_px = (96.0 / 72.0) * self.zoom;
        let mut page_rects: Vec<(f32, Vec2)> = Vec::with_capacity(self.pages.len());
        let mut max_w = viewport.x.max(200.0);
        let mut y = CANVAS_PAD;
        for &(w_pt, h_pt) in &self.pages {
            let size = Vec2::new((w_pt * pts_to_px).max(40.0), (h_pt * pts_to_px).max(40.0));
            max_w = max_w.max(size.x + CANVAS_PAD * 2.0);
            page_rects.push((y, size));
            y += size.y + PAGE_GAP;
        }
        let total_height = (y + CANVAS_PAD).max(viewport.y);

        // Compute target DPI tier for crisp GPU rendering without thrashing.
        let ppp = ui.ctx().pixels_per_point();
        let desired_dpi = (96.0 * self.zoom * ppp).clamp(96.0, 240.0);
        let dpi_tier = if desired_dpi <= 115.0 {
            110
        } else if desired_dpi <= 165.0 {
            155
        } else if desired_dpi <= 210.0 {
            200
        } else {
            240
        };

        let mut scroll = egui::ScrollArea::both()
            .id_salt(("pdf-pages", self.doc_gen))
            .auto_shrink([false, false])
            .scroll_offset(self.scroll_offset);
        if let Some(target_page) = self.jump_to_page.take() {
            if let Some(&(target_y, _)) = page_rects.get(target_page.saturating_sub(1) as usize) {
                self.scroll_offset.y = (target_y - CANVAS_PAD * 0.5).max(0.0);
                scroll = scroll.vertical_scroll_offset(self.scroll_offset.y);
            }
        }

        let mut pages_to_request = Vec::new();
        let mut most_visible_page = self.current_page;
        let mut best_overlap = 0.0f32;

        Frame::NONE.fill(CANVAS_BG).show(ui, |ui| {
            let output = scroll.show_viewport(ui, |ui, visible_rect| {
                let (canvas_rect, resp) =
                    ui.allocate_exact_size(Vec2::new(max_w, total_height), Sense::drag());
                if resp.dragged() {
                    let delta = resp.drag_delta();
                    self.scroll_offset.x = (self.scroll_offset.x - delta.x).max(0.0);
                    self.scroll_offset.y = (self.scroll_offset.y - delta.y).max(0.0);
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                } else if resp.hovered() && self.zoom > base_fit_width * 1.05 {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                }

                let painter = ui.painter();
                let vis_top = visible_rect.min.y;
                let vis_bottom = visible_rect.max.y;

                for (idx, &(page_y, page_size)) in page_rects.iter().enumerate() {
                    let page_num = (idx + 1) as u32;
                    let page_top = page_y;
                    let page_bottom = page_y + page_size.y;
                    let is_visible = page_bottom >= vis_top - 40.0 && page_top <= vis_bottom + 40.0;
                    let is_prefetch = page_bottom >= vis_top - page_size.y * 1.5
                        && page_top <= vis_bottom + page_size.y * 2.0;

                    if is_visible {
                        let overlap =
                            (page_bottom.min(vis_bottom) - page_top.max(vis_top)).max(0.0);
                        if overlap > best_overlap {
                            best_overlap = overlap;
                            most_visible_page = page_num;
                        }
                    }

                    if is_prefetch {
                        pages_to_request.push(page_num);
                    }
                    if !is_visible {
                        continue;
                    }

                    let left = canvas_rect.min.x + ((max_w - page_size.x) * 0.5).max(CANVAS_PAD);
                    let rect =
                        Rect::from_min_size(Pos2::new(left, canvas_rect.min.y + page_y), page_size);
                    // Drop shadow + crisp white paper background
                    painter.rect_filled(rect.translate(Vec2::new(0.0, 3.0)), 2.0, PAGE_SHADOW);
                    painter.rect_filled(rect, 2.0, Color32::WHITE);

                    if let Some(cached) = self.textures.get_mut(&page_num) {
                        cached.last_used = self.frame_tick;
                        painter.image(
                            cached.texture.id(),
                            rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        painter.text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            format!("Loading page {page_num}…"),
                            egui::FontId::proportional(14.0),
                            Color32::from_rgb(100, 105, 115),
                        );
                    }
                    painter.rect_stroke(
                        rect,
                        2.0,
                        Stroke::new(1.0, Color32::from_rgba_premultiplied(255, 255, 255, 24)),
                        egui::StrokeKind::Outside,
                    );
                }
            });
            self.scroll_offset = output.state.offset;
        });

        if most_visible_page != self.current_page {
            self.current_page = most_visible_page;
            if !ui.memory(|m| m.focused().is_some()) {
                self.page_jump_input = self.current_page.to_string();
            } else {
                self.page_jump_input = self.current_page.to_string();
            }
        }

        // Request visible pages first, then prefetch neighbors.
        for page_num in pages_to_request {
            self.request_page(page_num, dpi_tier);
        }
    }
}

pub(crate) struct ImageViewer {
    texture: Option<TextureHandle>,
    dimensions: Option<(u32, u32)>,
    error: Option<String>,
    loading: bool,
    zoom: f32,
    fit: bool,
    scroll_offset: Vec2,
    tx: mpsc::Sender<Result<(ColorImage, u32, u32), String>>,
    rx: mpsc::Receiver<Result<(ColorImage, u32, u32), String>>,
    wake: std::sync::Arc<dyn Fn() + Send + Sync>,
}

impl ImageViewer {
    pub(crate) fn new(wake: std::sync::Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            texture: None,
            dimensions: None,
            error: None,
            loading: false,
            zoom: 1.0,
            fit: true,
            scroll_offset: Vec2::ZERO,
            tx,
            rx,
            wake,
        }
    }

    pub(crate) fn load(&mut self, path: PathBuf) {
        self.loading = true;
        self.error = None;
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let res = decode_image(&path).map_err(|e| e.to_string());
            let _ = tx.send(res);
            wake();
        });
    }

    pub(crate) fn poll(&mut self, ctx: &egui::Context) -> bool {
        let mut changed = false;
        while let Ok(res) = self.rx.try_recv() {
            self.loading = false;
            match res {
                Ok((img, w, h)) => {
                    self.dimensions = Some((w, h));
                    self.texture =
                        Some(ctx.load_texture("img-viewer", img, TextureOptions::LINEAR));
                    self.error = None;
                }
                Err(err) => {
                    self.error = Some(err);
                }
            }
            changed = true;
        }
        changed
    }

    pub(crate) fn zoom_by(&mut self, factor: f32) {
        self.fit = false;
        self.zoom = (self.zoom * factor).clamp(0.1, 8.0);
    }

    pub(crate) fn reset_zoom(&mut self) {
        self.fit = true;
        self.zoom = 1.0;
    }

    pub(crate) fn show(&mut self, ui: &mut Ui) {
        Frame::NONE
            .fill(TOOLBAR_BG)
            .inner_margin(Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("−").clicked() {
                        self.zoom_by(1.0 / 1.25);
                    }
                    let pct = format!("{}%", (self.zoom * 100.0).round() as u32);
                    if ui.button(&pct).clicked() {
                        self.fit = false;
                        self.zoom = 1.0;
                    }
                    if ui.button("+").clicked() {
                        self.zoom_by(1.25);
                    }
                    if ui.selectable_label(self.fit, "Fit").clicked() {
                        self.fit = true;
                    }
                    if let Some((w, h)) = self.dimensions {
                        ui.separator();
                        ui.label(
                            RichText::new(format!("{w} × {h}"))
                                .color(Color32::from_rgb(160, 168, 180)),
                        );
                    }
                });
            });

        let hovered = ui.available_rect_before_wrap();
        if ui.rect_contains_pointer(hovered) {
            let (zoom_delta, ctrl, scroll_y) =
                ui.input(|i| (i.zoom_delta(), i.modifiers.ctrl, i.smooth_scroll_delta.y));
            if (zoom_delta - 1.0).abs() > 0.001 {
                self.zoom_by(zoom_delta);
            } else if ctrl && scroll_y.abs() > 0.1 {
                self.zoom_by((1.0 + scroll_y * 0.003).clamp(0.75, 1.35));
            }
        }

        if let Some(err) = &self.error {
            Frame::NONE
                .fill(CANVAS_BG)
                .inner_margin(Margin::same(24))
                .show(ui, |ui| {
                    ui.colored_label(Color32::from_rgb(240, 128, 128), err);
                });
            return;
        }
        let Some(texture) = &self.texture else {
            Frame::NONE
                .fill(CANVAS_BG)
                .inner_margin(Margin::same(24))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if self.loading {
                            ui.spinner();
                            ui.label("Loading image…");
                        }
                    });
                });
            return;
        };

        let (w, h) = self.dimensions.unwrap_or((1, 1));
        let viewport = ui.available_size();
        if self.fit {
            let sx = ((viewport.x - 32.0).max(32.0)) / (w as f32);
            let sy = ((viewport.y - 32.0).max(32.0)) / (h as f32);
            self.zoom = sx.min(sy).min(1.0).max(0.05);
        }
        let display_size = Vec2::new(
            (w as f32 * self.zoom).max(8.0),
            (h as f32 * self.zoom).max(8.0),
        );
        let canvas_size = Vec2::new(
            (display_size.x + 32.0).max(viewport.x),
            (display_size.y + 32.0).max(viewport.y),
        );

        Frame::NONE.fill(CANVAS_BG).show(ui, |ui| {
            let out = egui::ScrollArea::both()
                .id_salt("img-scroll")
                .auto_shrink([false, false])
                .scroll_offset(self.scroll_offset)
                .show(ui, |ui| {
                    let (canvas_rect, resp) = ui.allocate_exact_size(canvas_size, Sense::drag());
                    if resp.dragged() {
                        let d = resp.drag_delta();
                        self.scroll_offset.x = (self.scroll_offset.x - d.x).max(0.0);
                        self.scroll_offset.y = (self.scroll_offset.y - d.y).max(0.0);
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    }
                    let pos = Pos2::new(
                        canvas_rect.min.x + (canvas_size.x - display_size.x) * 0.5,
                        canvas_rect.min.y + (canvas_size.y - display_size.y) * 0.5,
                    );
                    let rect = Rect::from_min_size(pos, display_size);
                    ui.painter().image(
                        texture.id(),
                        rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                });
            self.scroll_offset = out.state.offset;
        });
    }
}

fn read_pdf_metadata(path: &Path) -> io::Result<Vec<(f32, f32)>> {
    let output = Command::new("pdfinfo")
        .arg(path)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut page_count = 0u32;
    let mut default_size = (612.0f32, 792.0f32);
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Pages:") {
            page_count = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("Page size:") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 3 && parts[1] == "x" {
                if let (Ok(w), Ok(h)) = (parts[0].parse::<f32>(), parts[2].parse::<f32>()) {
                    if w > 10.0 && h > 10.0 {
                        default_size = (w, h);
                    }
                }
            }
        }
    }
    if page_count == 0 {
        return Err(io::Error::other("Could not read PDF page count"));
    }
    // For modest PDFs, query per-page sizes in one fast pdfinfo call for accurate mixed orientations.
    if page_count <= 200 {
        if let Ok(all) = Command::new("pdfinfo")
            .args(["-f", "1", "-l", &page_count.to_string()])
            .arg(path)
            .stdin(Stdio::null())
            .output()
        {
            if all.status.success() {
                let mut sizes = vec![default_size; page_count as usize];
                for line in String::from_utf8_lossy(&all.stdout).lines() {
                    if let Some(rest) = line.strip_prefix("Page ") {
                        // Format: "Page    1 size: 612 x 792 pts (letter)"
                        let mut iter = rest.split_whitespace();
                        if let (Some(num), Some("size:"), Some(w), Some("x"), Some(h)) = (
                            iter.next(),
                            iter.next(),
                            iter.next(),
                            iter.next(),
                            iter.next(),
                        ) {
                            if let (Ok(idx), Ok(w), Ok(h)) =
                                (num.parse::<usize>(), w.parse::<f32>(), h.parse::<f32>())
                            {
                                if idx >= 1 && idx <= sizes.len() && w > 10.0 && h > 10.0 {
                                    sizes[idx - 1] = (w, h);
                                }
                            }
                        }
                    }
                }
                return Ok(sizes);
            }
        }
    }
    Ok(vec![default_size; page_count as usize])
}

fn render_pdf_page_image(path: &Path, page: u32, dpi: u32) -> io::Result<ColorImage> {
    let output = Command::new("pdftoppm")
        .args([
            "-png",
            "-singlefile",
            "-r",
            &dpi.to_string(),
            "-f",
            &page.to_string(),
            "-l",
            &page.to_string(),
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    let img = image::load_from_memory_with_format(&output.stdout, image::ImageFormat::Png)
        .map_err(io::Error::other)?;
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    Ok(ColorImage::from_rgba_unmultiplied(
        [w as usize, h as usize],
        rgba.as_raw(),
    ))
}

fn extract_pdf_text(path: &Path) -> io::Result<String> {
    let output = Command::new("pdftotext")
        .args(["-layout"])
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn decode_image(path: &Path) -> io::Result<(ColorImage, u32, u32)> {
    let mut reader = ImageReader::open(path)?;
    reader = reader.with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(io::Error::other)?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
    img.apply_orientation(orientation);
    let (w, h) = (img.width(), img.height());
    // Cap GPU texture upload to 4096px max edge to respect WebGL2/downlevel GPU limits.
    if w > 4096 || h > 4096 {
        img = img.resize(4096, 4096, image::imageops::FilterType::Triangle);
    }
    let rgba = img.into_rgba8();
    let (tw, th) = rgba.dimensions();
    Ok((
        ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], rgba.as_raw()),
        w,
        h,
    ))
}
