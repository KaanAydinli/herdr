//! Pixel previews travel through the pane's existing Kitty graphics channel.
//! Each page/image is uploaded once as a compact PNG; zooming, panning, and
//! viewport resizes update only the ~58-byte Kitty source-rectangle placement.
use std::{
    collections::VecDeque,
    io::{self, Write},
    sync::atomic::{AtomicU32, Ordering},
};

use image::{
    codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder},
    imageops::FilterType,
    metadata::Orientation,
    DynamicImage, ImageEncoder,
};
use ratatui::layout::Rect;

const MAX_UPLOADED_IMAGES: usize = 8;
const MAX_UPLOAD_DIM: u32 = 2200;
static NEXT_BITMAP_ID: AtomicU32 = AtomicU32::new(1);

fn next_bitmap_id() -> u32 {
    loop {
        let id = NEXT_BITMAP_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CellPixels {
    width: u32,
    height: u32,
}

impl CellPixels {
    pub fn read() -> Self {
        if let Ok(size) = crossterm::terminal::window_size() {
            if size.columns > 0
                && size.rows > 0
                && size.width >= size.columns
                && size.height >= size.rows
            {
                let width = u32::from(size.width / size.columns);
                let height = u32::from(size.height / size.rows);
                if width <= 256 && height <= 512 {
                    return Self { width, height };
                }
            }
        }
        Self {
            width: 8,
            height: 16,
        }
    }

    pub fn pixel_size(self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Target rasterization bounds for a crisp page upload (~1.5x viewport, capped at 2200px)
    /// so zooming up to 200%+ stays sharp without re-rasterizing or re-uploading.
    pub fn render_bounds(self, area: Rect) -> (u32, u32) {
        let vw = (self.width * u32::from(area.width)).max(1);
        let vh = (self.height * u32::from(area.height)).max(1);
        let w = (vw.saturating_mul(3) / 2).clamp(800, MAX_UPLOAD_DIM);
        let h = (vh.saturating_mul(3) / 2).clamp(800, MAX_UPLOAD_DIM);
        (w, h)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ViewportPlacement {
    pub dest: Rect,
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
}

pub(super) struct Bitmap {
    id: u32,
    png: Vec<u8>,
    width: u32,
    height: u32,
    fit_upscale: bool,
}

fn encode_fast_png(image: DynamicImage) -> io::Result<(Vec<u8>, u32, u32)> {
    let width = image.width();
    let height = image.height();
    let mut png = Vec::new();
    let encoder = PngEncoder::new_with_quality(&mut png, CompressionType::Fast, PngFilterType::Sub);
    if image.color().has_alpha() {
        let rgba = image.into_rgba8();
        encoder
            .write_image(&rgba, width, height, image::ExtendedColorType::Rgba8)
            .map_err(io::Error::other)?;
    } else {
        let rgb = image.into_rgb8();
        encoder
            .write_image(&rgb, width, height, image::ExtendedColorType::Rgb8)
            .map_err(io::Error::other)?;
    }
    Ok((png, width, height))
}

impl Bitmap {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn from_image(mut image: DynamicImage, orientation: Orientation) -> io::Result<Self> {
        if image.width() > MAX_UPLOAD_DIM || image.height() > MAX_UPLOAD_DIM {
            image = image.resize(MAX_UPLOAD_DIM, MAX_UPLOAD_DIM, FilterType::Triangle);
        }
        image.apply_orientation(orientation);
        let (png, width, height) = encode_fast_png(image)?;
        Ok(Self {
            id: next_bitmap_id(),
            png,
            width,
            height,
            fit_upscale: false,
        })
    }

    /// Zero-decode, zero-reencode wrapper for a PNG produced by Poppler (`pdftoppm`).
    pub fn from_pdf_png(png: Vec<u8>) -> io::Result<Self> {
        let (width, height) =
            image::ImageReader::with_format(io::Cursor::new(&png), image::ImageFormat::Png)
                .into_dimensions()
                .map_err(io::Error::other)?;
        if width == 0 || height == 0 {
            return Err(io::Error::other("Empty PDF page image"));
        }
        Ok(Self {
            id: next_bitmap_id(),
            png,
            width,
            height,
            fit_upscale: true,
        })
    }

    /// Computes virtual zoomed dimensions `(virt_w, virt_h)` and visible pixel area `(dest_w, dest_h)`.
    pub fn zoom_metrics(&self, area: Rect, cell: CellPixels, zoom: u16) -> (f64, f64, f64, f64) {
        let vw = f64::from((u32::from(area.width) * cell.width).max(1));
        let vh = f64::from((u32::from(area.height) * cell.height).max(1));
        let img_w = f64::from(self.width.max(1));
        let img_h = f64::from(self.height.max(1));
        let mut fit = (vw / img_w).min(vh / img_h);
        if !self.fit_upscale {
            fit = fit.min(1.0);
        }
        let scale = fit * (f64::from(zoom.clamp(25, 400)) / 100.0);
        let virt_w = (img_w * scale).max(1.0);
        let virt_h = (img_h * scale).max(1.0);
        let cols = (virt_w.min(vw) / f64::from(cell.width))
            .round()
            .clamp(1.0, f64::from(area.width.max(1)));
        let rows = (virt_h.min(vh) / f64::from(cell.height))
            .round()
            .clamp(1.0, f64::from(area.height.max(1)));
        (
            virt_w,
            virt_h,
            cols * f64::from(cell.width),
            rows * f64::from(cell.height),
        )
    }

    pub fn placement(
        &self,
        area: Rect,
        cell: CellPixels,
        zoom: u16,
        pan_x: f64,
        pan_y: f64,
    ) -> ViewportPlacement {
        let (virt_w, virt_h, dest_w, dest_h) = self.zoom_metrics(area, cell, zoom);
        let cols = (dest_w / f64::from(cell.width))
            .round()
            .clamp(1.0, f64::from(area.width)) as u16;
        let rows = (dest_h / f64::from(cell.height))
            .round()
            .clamp(1.0, f64::from(area.height)) as u16;
        let dest = Rect::new(
            area.x + (area.width - cols) / 2,
            area.y + (area.height - rows) / 2,
            cols,
            rows,
        );
        let frac_w = (dest_w / virt_w).min(1.0);
        let frac_h = (dest_h / virt_h).min(1.0);
        let src_w = ((f64::from(self.width) * frac_w).round() as u32).clamp(1, self.width);
        let src_h = ((f64::from(self.height) * frac_h).round() as u32).clamp(1, self.height);
        let max_x = self.width.saturating_sub(src_w);
        let max_y = self.height.saturating_sub(src_h);
        let src_x = ((f64::from(max_x) * pan_x.clamp(0.0, 1.0)).round() as u32).min(max_x);
        let src_y = ((f64::from(max_y) * pan_y.clamp(0.0, 1.0)).round() as u32).min(max_y);
        ViewportPlacement {
            dest,
            src_x,
            src_y,
            src_w,
            src_h,
        }
    }
}

#[derive(Default)]
pub(super) struct Display {
    placed: Option<(u32, ViewportPlacement)>,
    uploaded: VecDeque<u32>,
}

fn source_rect_params(img: &Bitmap, vp: ViewportPlacement) -> String {
    if vp.src_x == 0 && vp.src_y == 0 && vp.src_w == img.width && vp.src_h == img.height {
        String::new()
    } else {
        format!(
            ",x={},y={},w={},h={}",
            vp.src_x, vp.src_y, vp.src_w, vp.src_h
        )
    }
}

impl Display {
    pub fn sync(
        &mut self,
        out: &mut impl Write,
        image: Option<(&Bitmap, u16, f64, f64)>,
        area: Rect,
        cell: CellPixels,
    ) -> io::Result<()> {
        let next = image
            .filter(|_| !area.is_empty())
            .map(|(img, zoom, pan_x, pan_y)| {
                (img.id(), img.placement(area, cell, zoom, pan_x, pan_y))
            });
        if self.placed == next {
            return Ok(());
        }
        let mut out = io::BufWriter::new(out);
        if let Some((old_id, _)) = self.placed {
            let same_image = next.is_some_and(|(new_id, _)| new_id == old_id);
            if !same_image {
                // Lowercase d=i removes only the visible placement while keeping the uploaded
                // image resident in Ghostty and the remote client's offscreen cache.
                write!(out, "\x1b_Ga=d,d=i,i={old_id},p=1,q=2;\x1b\\")?;
            }
        }
        if let (Some((id, vp)), Some((img, _, _, _))) = (next, image) {
            let src = source_rect_params(img, vp);
            write!(out, "\x1b7\x1b[{};{}H", vp.dest.y + 1, vp.dest.x + 1)?;
            if let Some(pos) = self.uploaded.iter().position(|&cached| cached == id) {
                self.uploaded.remove(pos);
                self.uploaded.push_back(id);
                // Re-placing (i=id, p=1) atomically updates zoom/pan in-place in ~58 bytes.
                write!(
                    out,
                    "\x1b_Ga=p,i={id},p=1{src},c={},r={},C=1,q=2;\x1b\\",
                    vp.dest.width, vp.dest.height
                )?;
            } else {
                while self.uploaded.len() >= MAX_UPLOADED_IMAGES {
                    if let Some(evicted) = self.uploaded.pop_front() {
                        write!(out, "\x1b_Ga=d,d=I,i={evicted},q=2;\x1b\\")?;
                    }
                }
                let control = format!(
                    "a=T,f=100,i={id},p=1{src},c={},r={},C=1,q=2",
                    vp.dest.width, vp.dest.height
                );
                crate::kitty_graphics::write_kitty_data(&mut out, &control, &img.png)?;
                self.uploaded.push_back(id);
            }
            out.write_all(b"\x1b8")?;
        }
        out.flush()?;
        self.placed = next;
        Ok(())
    }

    pub fn clear_all(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.placed.is_none() && self.uploaded.is_empty() {
            return Ok(());
        }
        let mut out = io::BufWriter::new(out);
        for id in self.uploaded.drain(..) {
            write!(out, "\x1b_Ga=d,d=I,i={id},q=2;\x1b\\")?;
        }
        if let Some((id, _)) = self.placed.take() {
            write!(out, "\x1b_Ga=d,d=I,i={id},q=2;\x1b\\")?;
        }
        out.flush()
    }
}
