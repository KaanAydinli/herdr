//! Open document tabs for the native GUI Code view.
//!
//! Handles text/code files, Markdown (Preview / Source / Split), DOCX (Page View
//! via LibreOffice + surgical Markdown editing via `crate::editor::docx`), PDF
//! (continuous multi-page GPU view + text extract), and Images.

use std::path::PathBuf;
use std::sync::Arc;

use super::backend::{self, FileData};
use super::code_editor::CodeEditorState;
use super::doc_viewer::{ImageViewer, PagedDocViewer};
use super::markdown::ParsedMarkdown;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DocKind {
    Code,
    Markdown,
    Docx,
    Pdf,
    Image,
}

impl DocKind {
    pub(crate) fn from_path(path: &str) -> Self {
        let ext = path.rsplit('.').next().unwrap_or("");
        if ext.eq_ignore_ascii_case("md")
            || ext.eq_ignore_ascii_case("markdown")
            || ext.eq_ignore_ascii_case("mdown")
        {
            Self::Markdown
        } else if ext.eq_ignore_ascii_case("docx") {
            Self::Docx
        } else if ext.eq_ignore_ascii_case("pdf") {
            Self::Pdf
        } else if matches!(
            ext.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp"
        ) {
            Self::Image
        } else {
            Self::Code
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MarkdownMode {
    Preview,
    Split,
    Source,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DocxMode {
    PageView,
    EditMarkdown,
}

pub(crate) struct OpenDocument {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) ext: String,
    pub(crate) kind: DocKind,
    pub(crate) loading: bool,
    pub(crate) saving: bool,
    pub(crate) error: Option<String>,
    pub(crate) dirty: bool,
    pub(crate) mtime_ms: i64,
    pub(crate) local_mirror: Option<PathBuf>,
    pub(crate) text: String,
    pub(crate) baseline: String,
    pub(crate) editor: CodeEditorState,
    pub(crate) markdown_mode: MarkdownMode,
    pub(crate) markdown_cache: ParsedMarkdown,
    pub(crate) docx_mode: DocxMode,
    pub(crate) paged: Option<PagedDocViewer>,
    pub(crate) image: Option<ImageViewer>,
}

impl OpenDocument {
    pub(crate) fn loading(path: String, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let name = backend::file_name(&path).to_owned();
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_owned())
            .unwrap_or_default();
        let kind = DocKind::from_path(&path);
        let paged =
            matches!(kind, DocKind::Pdf | DocKind::Docx).then(|| PagedDocViewer::new(wake.clone()));
        let image = (kind == DocKind::Image).then(|| ImageViewer::new(wake));
        Self {
            path,
            name,
            ext,
            kind,
            loading: true,
            saving: false,
            error: None,
            dirty: false,
            mtime_ms: 0,
            local_mirror: None,
            text: String::new(),
            baseline: String::new(),
            editor: CodeEditorState::default(),
            markdown_mode: MarkdownMode::Preview,
            markdown_cache: ParsedMarkdown::empty(),
            docx_mode: DocxMode::PageView,
            paged,
            image,
        }
    }

    pub(crate) fn apply_loaded(&mut self, data: Result<FileData, String>) {
        self.loading = false;
        let data = match data {
            Ok(data) => data,
            Err(err) => {
                self.error = Some(err);
                return;
            }
        };
        self.error = None;
        self.mtime_ms = data.mtime_ms;
        self.local_mirror = Some(data.local_mirror.clone());
        match self.kind {
            DocKind::Code | DocKind::Markdown => {
                if data.bytes.iter().take(4096).any(|&b| b == 0) {
                    self.error = Some("Binary file cannot be edited as text".into());
                    return;
                }
                let text = String::from_utf8_lossy(&data.bytes).replace("\r\n", "\n");
                self.baseline = text.clone();
                self.text = text;
                self.dirty = false;
                if self.kind == DocKind::Markdown {
                    self.markdown_cache.parse_if_needed(&self.text);
                }
            }
            DocKind::Docx => {
                match crate::editor::docx::extract_markdown(&data.local_mirror) {
                    Ok(md) => {
                        self.baseline = md.clone();
                        self.text = md;
                        self.dirty = false;
                    }
                    Err(err) => {
                        self.error = Some(format!("Could not extract DOCX text: {err}"));
                    }
                }
                if let Some(paged) = self.paged.as_mut() {
                    paged.load_docx(data.local_mirror, None);
                }
            }
            DocKind::Pdf => {
                if let Some(paged) = self.paged.as_mut() {
                    paged.load_pdf(data.local_mirror);
                }
            }
            DocKind::Image => {
                if let Some(image) = self.image.as_mut() {
                    image.load(data.local_mirror);
                }
            }
        }
    }

    pub(crate) fn is_editable(&self) -> bool {
        matches!(self.kind, DocKind::Code | DocKind::Markdown | DocKind::Docx)
    }

    pub(crate) fn poll(&mut self, ctx: &egui::Context) -> bool {
        let mut changed = false;
        if let Some(paged) = self.paged.as_mut() {
            changed |= paged.poll(ctx);
        }
        if let Some(image) = self.image.as_mut() {
            changed |= image.poll(ctx);
        }
        changed
    }

    pub(crate) fn build_save_bytes(&self) -> Result<Vec<u8>, String> {
        match self.kind {
            DocKind::Code | DocKind::Markdown => Ok(self.text.as_bytes().to_vec()),
            DocKind::Docx => {
                let mirror = self
                    .local_mirror
                    .as_ref()
                    .ok_or_else(|| "DOCX source not loaded".to_owned())?;
                crate::editor::docx::build_patched_docx(mirror, &self.text)
                    .map_err(|e| format!("DOCX patch failed: {e}"))
            }
            DocKind::Pdf | DocKind::Image => Err("Read-only document".into()),
        }
    }
}
