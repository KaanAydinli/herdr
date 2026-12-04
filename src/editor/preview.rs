//! Workspace-host previews. Only compact PNGs or styled lines reach the pane;
//! zooming and panning update only Kitty source-rectangle placements.
use image::{metadata::Orientation, DynamicImage, ImageDecoder, ImageReader, Limits};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::Paragraph,
    Frame,
};
use std::{
    collections::VecDeque,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{
    bitmap::{Bitmap, CellPixels},
    docx, Document,
};

const MAX_CACHED_PAGES: usize = 8;
const ZOOM_STEPS: &[u16] = &[50, 75, 100, 125, 150, 175, 200, 250, 300, 350, 400];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Markdown,
    Image,
    Pdf,
    Docx,
}

impl Format {
    pub fn is_paged(self) -> bool {
        matches!(self, Self::Pdf | Self::Docx)
    }

    pub fn is_zoomable(self) -> bool {
        matches!(self, Self::Image | Self::Pdf | Self::Docx)
    }
}

fn format(path: &Path) -> Option<Format> {
    let ext = path.extension()?.to_str()?;
    let matches = |extensions: &[&str]| extensions.iter().any(|e| ext.eq_ignore_ascii_case(e));
    if matches(&["md", "markdown", "mdown"]) {
        Some(Format::Markdown)
    } else if matches(&["png", "jpg", "jpeg", "webp", "gif", "bmp"]) {
        Some(Format::Image)
    } else if ext.eq_ignore_ascii_case("pdf") {
        Some(Format::Pdf)
    } else if ext.eq_ignore_ascii_case("docx") {
        Some(Format::Docx)
    } else {
        None
    }
}

pub enum FileTab {
    Source {
        doc: Box<Document>,
        preview: Option<Preview>,
        show_preview: bool,
    },
    Media {
        path: PathBuf,
        preview: Preview,
    },
}

impl FileTab {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let kind = format(&path);
        if let Some(kind @ (Format::Pdf | Format::Image)) = kind {
            if !path.metadata()?.is_file() {
                return Err(io::Error::other("Choose a regular file"));
            }
            return Ok(Self::Media {
                path,
                preview: Preview::new(kind),
            });
        }
        let preview = kind.map(Preview::new);
        let show_preview = preview.is_some();
        Ok(Self::Source {
            doc: Box::new(Document::open(path)?),
            preview,
            show_preview,
        })
    }
    pub fn path(&self) -> &Path {
        match self {
            Self::Source { doc, .. } => &doc.path,
            Self::Media { path, .. } => path,
        }
    }
    pub fn relocate(&mut self, old: &Path, new: &Path) {
        let Ok(relative) = self.path().strip_prefix(old) else {
            return;
        };
        let next = if relative.as_os_str().is_empty() {
            new.to_owned()
        } else {
            new.join(relative)
        };
        match self {
            Self::Source {
                doc,
                preview,
                show_preview,
            } => {
                if doc.path.extension() != next.extension() {
                    doc.colors = Default::default();
                    let next_kind =
                        format(&next).filter(|k| matches!(k, Format::Markdown | Format::Docx));
                    *preview = next_kind.map(Preview::new);
                    *show_preview = preview.is_some();
                } else if let Some(p) = preview {
                    p.invalidate_all();
                }
                doc.path = next;
            }
            Self::Media { path, preview } => {
                *path = next;
                if let Some(kind @ (Format::Image | Format::Pdf)) = format(path) {
                    if preview.kind != kind {
                        *preview = Preview::new(kind);
                    }
                }
                preview.invalidate_all();
            }
        }
    }
    pub fn doc(&self) -> Option<&Document> {
        match self {
            Self::Source { doc, .. } => Some(doc),
            _ => None,
        }
    }
    pub fn doc_mut(&mut self) -> Option<&mut Document> {
        match self {
            Self::Source { doc, .. } => Some(doc),
            _ => None,
        }
    }
    pub fn preview(&self) -> Option<&Preview> {
        match self {
            Self::Source {
                preview,
                show_preview: true,
                ..
            } => preview.as_ref(),
            Self::Source { .. } => None,
            Self::Media { preview, .. } => Some(preview),
        }
    }
    pub fn preview_mut(&mut self) -> Option<&mut Preview> {
        match self {
            Self::Source {
                preview,
                show_preview: true,
                ..
            } => preview.as_mut(),
            Self::Source { .. } => None,
            Self::Media { preview, .. } => Some(preview),
        }
    }
    pub fn any_preview_mut(&mut self) -> Option<&mut Preview> {
        match self {
            Self::Source { preview, .. } => preview.as_mut(),
            Self::Media { preview, .. } => Some(preview),
        }
    }
    pub fn markdown(&self) -> bool {
        format(self.path()) == Some(Format::Markdown)
    }
    pub fn docx(&self) -> bool {
        format(self.path()) == Some(Format::Docx)
    }
    pub fn has_native_bitmap(&self) -> bool {
        self.preview()
            .is_some_and(|p| p.bitmap_view().is_some() || (p.kind.is_zoomable() && !p.text_mode))
    }
    pub fn toggle_source_preview(&mut self) {
        if let Self::Source {
            doc,
            preview,
            show_preview,
        } = self
        {
            if let Some(kind @ (Format::Markdown | Format::Docx)) = format(&doc.path) {
                if *show_preview {
                    *show_preview = false;
                } else {
                    if preview.is_none() {
                        *preview = Some(Preview::new(kind));
                    }
                    *show_preview = true;
                }
            }
        }
    }
    pub fn show_source(&mut self) {
        if let Self::Source { show_preview, .. } = self {
            *show_preview = false;
        }
    }
    pub fn mark_source_edited(&mut self) {
        if let Self::Source {
            preview: Some(preview),
            ..
        } = self
        {
            preview.invalidate_content_only();
        }
    }
    pub fn dirty(&self) -> bool {
        self.doc().is_some_and(|d| d.dirty)
    }
    pub fn refresh(&mut self) -> io::Result<()> {
        if let Some(doc) = self.doc_mut() {
            doc.refresh()?;
        }
        if let Some(preview) = self.any_preview_mut() {
            preview.invalidate_all();
        }
        Ok(())
    }
}

#[derive(Clone)]
enum Content {
    Lines(Arc<Vec<Line<'static>>>),
    Pixels(Arc<Bitmap>),
}

/// Cache key: pixel previews are resolution-independent (zoom/pan/resize use Kitty source rects),
/// while wrapped text previews key by viewport width.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CacheKey {
    page: u32,
    text_mode: bool,
    wrap_width: u16,
}

pub struct Rendered {
    content: Content,
    pages: Option<u32>,
    page: u32,
    page_size: Option<(f64, f64)>,
}

pub struct Preview {
    pub kind: Format,
    pub page: u32,
    pub pages: Option<u32>,
    pub text_mode: bool,
    pub zoom: u16,
    pan_x: f64,
    pan_y: f64,
    page_size: Option<(f64, f64)>,
    scroll: usize,
    // Absolute wrapped row and display column, in the current text preview.
    selection: Option<std::ops::Range<(usize, usize)>>,
    request: Option<(u64, CacheKey)>,
    rendered_key: Option<CacheKey>,
    rendered: Option<Result<Content, String>>,
    cache: VecDeque<(CacheKey, Content)>,
    prefetching: Option<CacheKey>,
}

impl Preview {
    fn new(kind: Format) -> Self {
        Self {
            kind,
            page: 1,
            pages: None,
            text_mode: false,
            zoom: 100,
            pan_x: 0.5,
            pan_y: 0.0,
            page_size: None,
            scroll: 0,
            selection: None,
            request: None,
            rendered_key: None,
            rendered: None,
            cache: VecDeque::new(),
            prefetching: None,
        }
    }

    pub fn is_zoomable(&self) -> bool {
        self.kind.is_zoomable() && !self.text_mode
    }

    pub fn is_zoomed(&self) -> bool {
        self.is_zoomable() && self.zoom > 100
    }

    pub fn can_pan(&self, area: Rect, cell: CellPixels) -> bool {
        let Some(Ok(Content::Pixels(img))) = &self.rendered else {
            return false;
        };
        let (virt_w, virt_h, dest_w, dest_h) = img.zoom_metrics(area, cell, self.zoom);
        virt_w > dest_w + 1.0 || virt_h > dest_h + 1.0
    }

    pub fn can_pan_x(&self, area: Rect, cell: CellPixels) -> bool {
        let Some(Ok(Content::Pixels(img))) = &self.rendered else {
            return false;
        };
        let (virt_w, _, dest_w, _) = img.zoom_metrics(area, cell, self.zoom);
        virt_w > dest_w + 1.0
    }

    fn current_key(&self, r: Rect) -> CacheKey {
        let is_text = self.kind == Format::Markdown || self.text_mode;
        let page = if self.kind == Format::Docx && self.text_mode {
            1
        } else {
            self.page
        };
        CacheKey {
            page,
            text_mode: self.text_mode,
            wrap_width: if is_text { r.width } else { 0 },
        }
    }

    pub fn invalidate_content_only(&mut self) {
        self.request = None;
        self.rendered_key = None;
        self.rendered = None;
        self.selection = None;
        self.cache.clear();
        self.prefetching = None;
        self.pages = None;
        self.page_size = None;
    }

    pub fn invalidate_all(&mut self) {
        self.invalidate_content_only();
        self.pan_x = 0.5;
        self.pan_y = 0.0;
    }

    pub fn is_loading(&self) -> bool {
        self.request.is_some() && self.rendered_key != self.request.map(|(_, k)| k)
    }

    /// Zooming only updates `self.zoom` — `Display::sync` updates Kitty's source rectangle
    /// in ~58 bytes with zero re-rendering and zero image bytes over SSH.
    pub fn zoom_step(&mut self, delta: i32) {
        if !self.is_zoomable() {
            return;
        }
        let next = next_zoom_step(self.zoom, delta);
        if next == self.zoom {
            return;
        }
        self.zoom = next;
        if self.zoom <= 100 {
            self.pan_x = 0.5;
            self.pan_y = 0.0;
        }
    }

    pub fn reset_zoom(&mut self) {
        self.zoom = 100;
        self.pan_x = 0.5;
        self.pan_y = 0.0;
    }

    /// Pans the zoomed viewport by `(dx_px, dy_px)` host pixels in O(1) with zero image re-upload.
    pub fn pan_by(&mut self, dx_px: f64, dy_px: f64, area: Rect, cell: CellPixels) -> bool {
        let Some(Ok(Content::Pixels(img))) = &self.rendered else {
            return false;
        };
        let (virt_w, virt_h, dest_w, dest_h) = img.zoom_metrics(area, cell, self.zoom);
        let max_x = (virt_w - dest_w).max(0.0);
        let max_y = (virt_h - dest_h).max(0.0);
        if max_x <= 1.0 && max_y <= 1.0 {
            return false;
        }
        if max_x > 1.0 {
            self.pan_x = (self.pan_x + dx_px / max_x).clamp(0.0, 1.0);
        }
        if max_y > 1.0 {
            self.pan_y = (self.pan_y + dy_px / max_y).clamp(0.0, 1.0);
        }
        true
    }

    pub fn set_page(&mut self, delta: i32) {
        if !self.kind.is_paged() {
            return;
        }
        if self.kind == Format::Docx && self.text_mode {
            return;
        }
        let next = self
            .page
            .saturating_add_signed(delta)
            .clamp(1, self.pages.unwrap_or(1));
        if next != self.page {
            self.page = next;
            self.scroll = 0;
            self.pan_y = 0.0;
            self.selection = None;
            self.request = None;
        }
    }

    pub fn toggle_pdf(&mut self) {
        if self.kind == Format::Pdf {
            self.text_mode = !self.text_mode;
            self.scroll = 0;
            self.pan_x = 0.5;
            self.pan_y = 0.0;
            self.selection = None;
            self.request = None;
        }
    }

    pub fn scroll(&mut self, delta: isize, area: Rect, cell: CellPixels) {
        if let Some(Ok(Content::Lines(lines))) = &self.rendered {
            self.scroll = self
                .scroll
                .saturating_add_signed(delta)
                .min(lines.len().saturating_sub(usize::from(area.height)));
        } else if self.is_zoomed() && self.can_pan(area, cell) {
            let (_, ch) = cell.pixel_size();
            let step = (delta as f64) * f64::from(ch.max(8)) * 2.0;
            self.pan_by(0.0, step, area, cell);
        } else if self.kind.is_paged() {
            self.set_page(delta.signum() as i32);
        }
    }

    pub fn scroll_horizontal(&mut self, delta: isize, area: Rect, cell: CellPixels) {
        if self.is_zoomed() && self.can_pan_x(area, cell) {
            let (cw, _) = cell.pixel_size();
            let step = (delta as f64) * f64::from(cw.max(8)) * 4.0;
            self.pan_by(step, 0.0, area, cell);
        }
    }

    fn lookup_cache(&mut self, key: CacheKey) -> Option<Content> {
        let pos = self.cache.iter().position(|(k, _)| *k == key)?;
        let entry = self.cache.remove(pos)?;
        let content = entry.1.clone();
        self.cache.push_back(entry);
        Some(content)
    }

    fn store_cache(&mut self, key: CacheKey, content: Content) {
        if !self.kind.is_paged() && self.kind != Format::Image {
            return;
        }
        if let Some(pos) = self.cache.iter().position(|(k, _)| *k == key) {
            self.cache.remove(pos);
        }
        while self.cache.len() >= MAX_CACHED_PAGES {
            self.cache.pop_front();
        }
        self.cache.push_back((key, content));
    }

    pub fn try_apply_cache(&mut self, r: Rect) -> bool {
        if r.is_empty() {
            return false;
        }
        let key = self.current_key(r);
        if self.rendered_key == Some(key) {
            self.request = None;
            return true;
        }
        if let Some(content) = self.lookup_cache(key) {
            if let Content::Lines(lines) = &content {
                self.scroll = self
                    .scroll
                    .min(lines.len().saturating_sub(usize::from(r.height)));
            }
            self.rendered = Some(Ok(content));
            self.rendered_key = Some(key);
            self.request = None;
            self.selection = None;
            return true;
        }
        false
    }

    pub fn needs_render(&self, r: Rect) -> bool {
        if r.is_empty() {
            return false;
        }
        let key = self.current_key(r);
        if self.rendered_key == Some(key) {
            return false;
        }
        self.request.is_none_or(|(_, req_key)| req_key != key)
    }

    pub fn matches_request(&self, id: u64) -> bool {
        self.request.is_some_and(|(req, _)| req == id)
    }

    pub fn accept(&mut self, id: u64, area_height: u16, result: io::Result<Rendered>) {
        let Some((req, key)) = self.request else {
            return;
        };
        if req != id {
            return;
        }
        self.request = None;
        self.rendered_key = Some(key);
        self.rendered = Some(
            result
                .map(|r| {
                    if let Some(pages) = r.pages {
                        self.pages = Some(pages);
                    }
                    if r.page_size.is_some() {
                        self.page_size = r.page_size;
                    }
                    if !self.text_mode || self.kind == Format::Pdf {
                        self.page = r.page;
                    }
                    if let Content::Lines(lines) = &r.content {
                        self.scroll = self
                            .scroll
                            .min(lines.len().saturating_sub(usize::from(area_height)));
                    }
                    self.store_cache(key, r.content.clone());
                    r.content
                })
                .map_err(|e| e.to_string()),
        );
    }

    pub fn accept_prefetch(&mut self, key: CacheKey, result: io::Result<Rendered>) {
        if self.prefetching == Some(key) {
            self.prefetching = None;
        }
        if let Ok(r) = result {
            if let Some(pages) = r.pages {
                self.pages = Some(pages);
            }
            if r.page_size.is_some() {
                self.page_size = r.page_size;
            }
            self.store_cache(key, r.content);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        id: u64,
        path: PathBuf,
        source: Option<String>,
        draft_docx: bool,
        r: Rect,
        cell: CellPixels,
        tx: std::sync::mpsc::Sender<super::Message>,
    ) {
        let key = self.current_key(r);
        self.request = Some((id, key));
        self.selection = None;
        let (kind, page, pages, text_mode, page_size) = (
            self.kind,
            self.page,
            self.pages,
            self.text_mode,
            self.page_size,
        );
        thread::spawn(move || {
            let result = render_preview(
                kind,
                &path,
                source.as_deref(),
                draft_docx,
                page,
                pages,
                page_size,
                text_mode,
                r,
                cell,
            );
            let _ = tx.send(super::Message::Preview(id, result));
        });
    }

    pub fn maybe_prefetch(
        &mut self,
        path: PathBuf,
        draft_source: Option<String>,
        r: Rect,
        cell: CellPixels,
        tx: std::sync::mpsc::Sender<super::Message>,
    ) {
        if !self.kind.is_paged() || self.text_mode || self.request.is_some() || r.is_empty() {
            return;
        }
        let Some(pages) = self.pages else {
            return;
        };
        if self.page >= pages {
            return;
        }
        let next_page = self.page + 1;
        let key = CacheKey {
            page: next_page,
            text_mode: false,
            wrap_width: 0,
        };
        if self.prefetching == Some(key) || self.cache.iter().any(|(k, _)| *k == key) {
            return;
        }
        self.prefetching = Some(key);
        let (kind, page_size) = (self.kind, self.page_size);
        let tab_path = path.clone();
        let draft_docx = draft_source.is_some();
        thread::spawn(move || {
            let result = render_preview(
                kind,
                &path,
                draft_source.as_deref(),
                draft_docx,
                next_page,
                Some(pages),
                page_size,
                false,
                r,
                cell,
            );
            let _ = tx.send(super::Message::Prefetch(tab_path, key, result));
        });
    }

    pub fn bitmap_view(&self) -> Option<(&Bitmap, u16, f64, f64)> {
        if let Some(Ok(Content::Pixels(img))) = &self.rendered {
            Some((img.as_ref(), self.zoom, self.pan_x, self.pan_y))
        } else {
            None
        }
    }

    pub fn select_at(&mut self, row: usize, col: usize, begin: bool) -> bool {
        let Some(Ok(Content::Lines(lines))) = &self.rendered else {
            return false;
        };
        let Some(last) = lines.len().checked_sub(1) else {
            return false;
        };
        let row = (self.scroll + row).min(last);
        let mut cell = 0;
        for g in lines[row].styled_graphemes(Style::default()) {
            let next = cell + g.symbol.width();
            if next > col {
                break;
            }
            cell = next;
        }
        let point = (row, cell);
        if begin {
            self.selection = Some(point..point);
        } else if let Some(range) = &mut self.selection {
            range.end = point;
        }
        true
    }

    fn selected_range(&self) -> Option<std::ops::Range<(usize, usize)>> {
        let r = self.selection.as_ref()?;
        (r.start != r.end).then(|| r.start.min(r.end)..r.start.max(r.end))
    }

    pub fn selected_text(&self) -> Option<String> {
        let r = self.selected_range()?;
        let Some(Ok(Content::Lines(lines))) = &self.rendered else {
            return None;
        };
        let mut text = String::new();
        for row in r.start.0..=r.end.0 {
            if row > r.start.0 {
                text.push('\n');
            }
            let mut col = 0;
            for g in lines[row].styled_graphemes(Style::default()) {
                if (row, col) >= r.end {
                    break;
                }
                if (row, col) >= r.start {
                    text.push_str(g.symbol);
                }
                col += g.symbol.width();
            }
        }
        Some(text)
    }

    pub fn draw(&self, f: &mut Frame<'_>, r: Rect) {
        match &self.rendered {
            None => f.render_widget(Paragraph::new("Loading preview…"), r),
            Some(Err(err)) => f.render_widget(
                Paragraph::new(err.as_str()).wrap(ratatui::widgets::Wrap { trim: false }),
                r,
            ),
            Some(Ok(Content::Lines(lines))) => {
                let selected = self.selected_range();
                for (line, y) in lines.iter().skip(self.scroll).zip(r.y..r.bottom()) {
                    f.render_widget(line, Rect::new(r.x, y, r.width, 1));
                    let row = self.scroll + usize::from(y - r.y);
                    if let Some(range) = selected
                        .as_ref()
                        .filter(|s| (s.start.0..=s.end.0).contains(&row))
                    {
                        let first = if row == range.start.0 {
                            range.start.1
                        } else {
                            0
                        };
                        let last = if row == range.end.0 {
                            range.end.1
                        } else {
                            line.width()
                        };
                        let first = first.min(usize::from(r.width)) as u16;
                        let last = last.min(usize::from(r.width)) as u16;
                        f.buffer_mut().set_style(
                            Rect::new(r.x + first, y, last.saturating_sub(first), 1),
                            Style::new().bg(Color::Rgb(38, 79, 120)),
                        );
                    }
                }
            }
            Some(Ok(Content::Pixels(_))) => {}
        }
    }
}

fn next_zoom_step(current: u16, delta: i32) -> u16 {
    if delta > 0 {
        ZOOM_STEPS
            .iter()
            .copied()
            .find(|&step| step > current)
            .unwrap_or(*ZOOM_STEPS.last().unwrap_or(&400))
    } else if delta < 0 {
        ZOOM_STEPS
            .iter()
            .rev()
            .copied()
            .find(|&step| step < current)
            .unwrap_or(*ZOOM_STEPS.first().unwrap_or(&50))
    } else {
        current
    }
}

#[allow(clippy::too_many_arguments)]
fn render_preview(
    kind: Format,
    path: &Path,
    source: Option<&str>,
    draft_docx: bool,
    page: u32,
    pages: Option<u32>,
    page_size: Option<(f64, f64)>,
    text_mode: bool,
    r: Rect,
    cell: CellPixels,
) -> io::Result<Rendered> {
    match kind {
        Format::Markdown => Ok(Rendered {
            content: Content::Lines(Arc::new(markdown(source.unwrap_or(""), r.width))),
            pages: None,
            page: 1,
            page_size: None,
        }),
        Format::Image => load_image(path).map(|bitmap| Rendered {
            content: Content::Pixels(Arc::new(bitmap)),
            pages: None,
            page: 1,
            page_size: None,
        }),
        Format::Pdf => render_pdf(path, page, pages, page_size, text_mode, r, cell),
        Format::Docx => render_docx(path, source, draft_docx, page, pages, page_size, r, cell),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_docx(
    path: &Path,
    source: Option<&str>,
    draft_docx: bool,
    requested: u32,
    known_pages: Option<u32>,
    known_size: Option<(f64, f64)>,
    r: Rect,
    cell: CellPixels,
) -> io::Result<Rendered> {
    let draft = draft_docx.then_some(source).flatten();
    let fallback_markdown = || -> io::Result<Rendered> {
        let md = match source {
            Some(text) => text.to_owned(),
            None => docx::extract_markdown(path)?,
        };
        Ok(Rendered {
            content: Content::Lines(Arc::new(markdown(&md, r.width))),
            pages: None,
            page: 1,
            page_size: None,
        })
    };
    match docx::convert_to_pdf(path, draft) {
        Ok(pdf_path) => match render_pdf(
            &pdf_path,
            requested,
            known_pages,
            known_size,
            false,
            r,
            cell,
        ) {
            Ok(rendered) => Ok(rendered),
            Err(_) => fallback_markdown(),
        },
        Err(_) => fallback_markdown(),
    }
}

#[derive(Clone)]
struct MarkdownStyle;
impl tui_markdown::StyleSheet for MarkdownStyle {
    fn heading(&self, level: u8) -> Style {
        let color = if level <= 2 {
            Color::White
        } else {
            Color::Rgb(156, 220, 254)
        };
        Style::new().fg(color).add_modifier(Modifier::BOLD)
    }
    fn code(&self) -> Style {
        Style::new()
            .fg(Color::Rgb(206, 145, 120))
            .bg(Color::Rgb(40, 40, 40))
    }
    fn link(&self) -> Style {
        Style::new()
            .fg(Color::Rgb(117, 190, 255))
            .add_modifier(Modifier::UNDERLINED)
    }
    fn blockquote(&self) -> Style {
        Style::new().fg(Color::Rgb(157, 157, 157))
    }
    fn heading_marker(&self, _level: u8) -> &str {
        ""
    }
    fn code_block_fence(&self) -> &str {
        ""
    }
}

fn markdown(source: &str, width: u16) -> Vec<Line<'static>> {
    let options = tui_markdown::Options::new(MarkdownStyle)
        .table_width(width)
        .table_row_dividers(true);
    wrap(tui_markdown::from_str_with_options(source, &options), width)
}

// Wrap once on the worker, retaining emphasis and Unicode display widths.
fn wrap(text: Text<'_>, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let mut output = Vec::new();
    for line in text.lines {
        let mut spans = Vec::new();
        let mut column = 0;
        for span in line.spans {
            let style = text.style.patch(line.style).patch(span.style);
            let mut chunk = String::new();
            for word in span.content.split_word_bounds() {
                let word_width = word.width();
                if column > 0 && word_width <= width && column + word_width > width {
                    spans.push(Span::styled(std::mem::take(&mut chunk), style));
                    output.push(Line::from(std::mem::take(&mut spans)));
                    column = 0;
                    if word.chars().all(char::is_whitespace) {
                        continue;
                    }
                }
                for g in word.graphemes(true) {
                    let g = if g == "\t" {
                        "    "
                    } else if g.chars().any(char::is_control) {
                        continue;
                    } else {
                        g
                    };
                    if column > 0 && column + g.width() > width {
                        spans.push(Span::styled(std::mem::take(&mut chunk), style));
                        output.push(Line::from(std::mem::take(&mut spans)));
                        column = 0;
                    }
                    chunk.push_str(g);
                    column += g.width();
                }
            }
            if !chunk.is_empty() {
                spans.push(Span::styled(chunk, style));
            }
        }
        output.push(Line::from(spans));
    }
    output
}

fn load_image(path: &Path) -> io::Result<Bitmap> {
    if path.metadata()?.len() > 96 * 1024 * 1024 {
        return Err(io::Error::other("Image exceeds 96 MiB"));
    }
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(io::Error::other)?;
    limits
        .reserve(decoder.total_bytes())
        .map_err(io::Error::other)?;
    decoder.set_limits(limits).map_err(io::Error::other)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let image = DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
    Bitmap::from_image(image, orientation)
}

// Poppler runs on the workspace host. Bound the runtime and captured output of each page.
fn poppler(program: &str, args: &[&str], path: &Path) -> io::Result<Vec<u8>> {
    let mut output = tempfile::tempfile()?;
    let mut cmd = crate::noninteractive_process::command(program);
    cmd.env("LC_ALL", "C").args(args).arg(path);
    if program == "pdftotext" {
        cmd.arg("-");
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("PDF preview requires {program} (Poppler) on the workspace host"),
                )
            } else {
                e
            }
        })?;
    let start = Instant::now();
    const LIMIT: u64 = 16 * 1024 * 1024;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(io::Error::other(
                    "Could not read PDF page (damaged or encrypted document)",
                ));
            }
            break;
        }
        if start.elapsed() > Duration::from_secs(12) || output.metadata()?.len() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("PDF page exceeds preview limits"));
        }
        thread::sleep(Duration::from_millis(15));
    }
    if output.metadata()?.len() > LIMIT {
        return Err(io::Error::other("PDF page exceeds preview limits"));
    }
    output.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    output.take(LIMIT).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn parse_pdfinfo(output: &str) -> (Option<u32>, Option<(f64, f64)>) {
    let mut pages = None;
    let mut size = None;
    let mut rot = 0u32;
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("Pages:") {
            pages = rest.trim().parse::<u32>().ok().filter(|&n| n > 0);
        } else if let Some(rest) = line.strip_prefix("Page size:") {
            let mut parts = rest.split_whitespace();
            if let (Some(w), Some("x"), Some(h)) = (parts.next(), parts.next(), parts.next()) {
                if let (Ok(w), Ok(h)) = (w.parse::<f64>(), h.parse::<f64>()) {
                    if w > 0.0 && h > 0.0 {
                        size = Some((w, h));
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("Page rot:") {
            rot = rest.trim().parse::<u32>().unwrap_or(0);
        }
    }
    let size = size.map(|(w, h)| if rot % 180 == 90 { (h, w) } else { (w, h) });
    (pages, size)
}

fn pdf_scale_args(bounds: (u32, u32), page_size: Option<(f64, f64)>) -> (String, String) {
    let w = bounds.0.clamp(1, 2200);
    let h = bounds.1.clamp(1, 2200);
    if let Some((pw, ph)) = page_size {
        if pw > 0.0 && ph > 0.0 {
            // Constrain the limiting axis and pass -1 on the other so Poppler
            // preserves aspect ratio even on mixed-orientation pages.
            if f64::from(w) / pw <= f64::from(h) / ph {
                return (w.to_string(), "-1".into());
            } else {
                return ("-1".into(), h.to_string());
            }
        }
    }
    let fit = w.min(h).to_string();
    (fit.clone(), fit)
}

fn render_pdf(
    path: &Path,
    requested: u32,
    known_pages: Option<u32>,
    known_size: Option<(f64, f64)>,
    text_mode: bool,
    r: Rect,
    cell: CellPixels,
) -> io::Result<Rendered> {
    let (pages, page_size) = match (known_pages, known_size) {
        (Some(n), size) => (n, size),
        (None, _) => {
            let raw = poppler("pdfinfo", &[], path)?;
            let text = String::from_utf8_lossy(&raw);
            let (pages, size) = parse_pdfinfo(&text);
            let pages = pages.ok_or_else(|| io::Error::other("PDF page count unavailable"))?;
            (pages, size)
        }
    };
    let page = requested.clamp(1, pages);
    let n = page.to_string();
    let content = if text_mode {
        let bytes = pdf_text(path, &n)?;
        let text = String::from_utf8_lossy(&bytes);
        let text = if text.trim().is_empty() {
            "No selectable text on this page. Switch to Page view."
        } else {
            text.trim_end()
        };
        Content::Lines(Arc::new(wrap(Text::from(text), r.width)))
    } else {
        let bounds = cell.render_bounds(r);
        let bytes = if page_size.is_some() {
            let (sx, sy) = pdf_scale_args(bounds, page_size);
            poppler(
                "pdftoppm",
                &[
                    "-f",
                    &n,
                    "-l",
                    &n,
                    "-singlefile",
                    "-scale-to-x",
                    &sx,
                    "-scale-to-y",
                    &sy,
                    "-png",
                ],
                path,
            )?
        } else {
            let scale = bounds.0.min(bounds.1).clamp(1, 2200).to_string();
            poppler(
                "pdftoppm",
                &[
                    "-f",
                    &n,
                    "-l",
                    &n,
                    "-singlefile",
                    "-scale-to",
                    &scale,
                    "-png",
                ],
                path,
            )?
        };
        Content::Pixels(Arc::new(Bitmap::from_pdf_png(bytes)?))
    };
    Ok(Rendered {
        content,
        pages: Some(pages),
        page,
        page_size,
    })
}

fn pdf_text(path: &Path, n: &str) -> io::Result<Vec<u8>> {
    poppler(
        "pdftotext",
        &["-f", n, "-l", n, "-layout", "-nopgbrk", "-enc", "UTF-8"],
        path,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_docx_and_pdf_as_paged_formats() {
        assert_eq!(format(Path::new("report.docx")), Some(Format::Docx));
        assert_eq!(format(Path::new("REPORT.DOCX")), Some(Format::Docx));
        assert_eq!(format(Path::new("paper.pdf")), Some(Format::Pdf));
        assert!(Format::Docx.is_paged());
        assert!(Format::Pdf.is_paged());
        assert!(!Format::Markdown.is_paged());
        assert!(!Format::Image.is_paged());
    }

    #[test]
    fn zoom_steps_advance_and_clamp_cleanly() {
        assert_eq!(next_zoom_step(100, 1), 125);
        assert_eq!(next_zoom_step(125, 1), 150);
        assert_eq!(next_zoom_step(400, 1), 400);
        assert_eq!(next_zoom_step(100, -1), 75);
        assert_eq!(next_zoom_step(50, -1), 50);
    }

    #[test]
    fn parses_pdfinfo_page_count_size_and_rotation() {
        let info =
            "Title: Demo\nPages:          12\nPage size:      612 x 792 pts (letter)\nPage rot:       0\n";
        assert_eq!(parse_pdfinfo(info), (Some(12), Some((612.0, 792.0))));

        let rotated = "Pages: 3\nPage size: 612 x 792 pts\nPage rot: 90\n";
        assert_eq!(parse_pdfinfo(rotated), (Some(3), Some((792.0, 612.0))));
    }

    #[test]
    fn pdf_scale_constrains_limiting_axis_without_overrendering() {
        assert_eq!(
            pdf_scale_args((1800, 900), Some((612.0, 792.0))),
            ("-1".into(), "900".into())
        );
        assert_eq!(
            pdf_scale_args((600, 1200), Some((792.0, 612.0))),
            ("600".into(), "-1".into())
        );
    }
}
