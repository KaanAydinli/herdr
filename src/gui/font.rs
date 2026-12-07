//! Font discovery, cell metrics and glyph rasterization for the cell grid.
//!
//! Faces come from fontconfig's own answers (`fc-match`), so the primary font
//! and the fallback order match what Pango gives the VTE window.

use std::collections::HashMap;
use std::process::Command;

use swash::scale::image::{Content, Image};
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::Format;
use swash::FontRef;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Style {
    Regular = 0,
    Bold = 1,
    Italic = 2,
    BoldItalic = 3,
}

impl Style {
    pub(crate) fn new(bold: bool, italic: bool) -> Self {
        match (bold, italic) {
            (false, false) => Self::Regular,
            (true, false) => Self::Bold,
            (false, true) => Self::Italic,
            (true, true) => Self::BoldItalic,
        }
    }

    fn bold(self) -> bool {
        matches!(self, Self::Bold | Self::BoldItalic)
    }

    fn fc_pattern(self, family: &str) -> String {
        match self {
            Self::Regular => family.to_owned(),
            Self::Bold => format!("{family}:bold"),
            Self::Italic => format!("{family}:italic"),
            Self::BoldItalic => format!("{family}:bold:italic"),
        }
    }
}

struct Face {
    data: &'static [u8],
    index: u32,
    /// Weight axis setting when the face is variable.
    weight: Option<f32>,
    /// Embolden synthetically: a bold style with no bold face.
    embolden: bool,
}

impl Face {
    fn load(path: &str, index: u32) -> Option<Self> {
        let data: &'static [u8] = Box::leak(std::fs::read(path).ok()?.into_boxed_slice());
        FontRef::from_index(data, index as usize)?;
        Some(Self {
            data,
            index,
            weight: None,
            embolden: false,
        })
    }

    fn font(&self) -> FontRef<'static> {
        FontRef::from_index(self.data, self.index as usize).expect("validated at load")
    }

    fn has_weight_axis(&self) -> bool {
        self.font()
            .variations()
            .any(|axis| axis.tag() == swash::tag_from_bytes(b"wght"))
    }

    fn coords(&self) -> Vec<i16> {
        let font = self.font();
        match self.weight {
            Some(weight) => font
                .variations()
                .normalized_coords([("wght", weight)])
                .collect(),
            None => Vec::new(),
        }
    }
}

fn fc_match(pattern: &str) -> Option<(String, u32)> {
    let output = Command::new("fc-match")
        .args(["-f", "%{file}\t%{index}", pattern])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (file, index) = text.trim().split_once('\t')?;
    Some((file.to_owned(), index.trim().parse().unwrap_or(0)))
}

fn fc_sort(pattern: &str) -> Vec<(String, u32)> {
    let Ok(output) = Command::new("fc-match")
        .args(["-s", "-f", "%{file}\t%{index}\n", pattern])
        .output()
    else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (file, index) = line.split_once('\t')?;
            let entry = (file.to_owned(), index.trim().parse().unwrap_or(0));
            seen.insert(entry.clone()).then_some(entry)
        })
        .collect()
}

/// A rasterized glyph, positioned relative to the cell's top-left corner.
pub(crate) struct Raster {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// RGBA, premultiplied for color glyphs; coverage in alpha for masks.
    pub(crate) rgba: Vec<u8>,
    pub(crate) color: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CellMetrics {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Baseline offset from the cell top.
    pub(crate) ascent: u32,
    pub(crate) underline_offset: u32,
    pub(crate) stroke: u32,
    pub(crate) pixel_size: f32,
}

pub(crate) struct Fonts {
    primary: [Face; 4],
    fallback_list: Vec<(String, u32)>,
    fallback: Vec<Option<Face>>,
    /// char → index into `fallback`, or None when no face has it.
    fallback_for: HashMap<char, Option<usize>>,
    context: ScaleContext,
    pub(crate) metrics: CellMetrics,
}

impl Fonts {
    pub(crate) fn new(family: &str, pixel_size: f32) -> Option<Self> {
        let regular_path = fc_match(&Style::Regular.fc_pattern(family))?;
        let load_style = |style: Style| -> Option<Face> {
            let (path, index) = fc_match(&style.fc_pattern(family)).unwrap_or(regular_path.clone());
            let mut face =
                Face::load(&path, index).or_else(|| Face::load(&regular_path.0, regular_path.1))?;
            if face.has_weight_axis() {
                face.weight = Some(if style.bold() { 700.0 } else { 400.0 });
            } else if style.bold() && (path, index) == regular_path {
                face.embolden = true;
            }
            Some(face)
        };
        let primary = [
            load_style(Style::Regular)?,
            load_style(Style::Bold)?,
            load_style(Style::Italic)?,
            load_style(Style::BoldItalic)?,
        ];
        let fallback_list = fc_sort(family);
        let fallback = fallback_list.iter().map(|_| None).collect();
        let metrics = Self::measure(&primary[0], pixel_size);
        Some(Self {
            primary,
            fallback_list,
            fallback,
            fallback_for: HashMap::new(),
            context: ScaleContext::new(),
            metrics,
        })
    }

    /// Cell size the way VTE derives it from Pango: the rounded advance, and the
    /// rounded ascent plus the rounded descent.
    fn measure(face: &Face, pixel_size: f32) -> CellMetrics {
        let font = face.font();
        let coords = face.coords();
        let metrics = font.metrics(&coords).scale(pixel_size);
        let glyph_metrics = font.glyph_metrics(&coords).scale(pixel_size);
        let advance = ['0', 'M', 'W', 'm']
            .iter()
            .map(|&ch| glyph_metrics.advance_width(font.charmap().map(ch)))
            .fold(0.0f32, f32::max);
        let width = advance.round().max(1.0) as u32;
        let ascent = metrics.ascent.round().max(1.0) as u32;
        let descent = metrics.descent.round().max(0.0) as u32;
        let height = (ascent + descent).max(2);
        let stroke = (metrics.stroke_size.round() as u32).max(1);
        let underline_offset = ((metrics.ascent - metrics.underline_offset).round() as u32)
            .clamp(1, height.saturating_sub(stroke));
        CellMetrics {
            width,
            height,
            ascent,
            underline_offset,
            stroke,
            pixel_size,
        }
    }

    fn fallback_face(&mut self, ch: char) -> Option<usize> {
        if let Some(found) = self.fallback_for.get(&ch) {
            return *found;
        }
        let mut found = None;
        for index in 0..self.fallback_list.len() {
            if self.fallback[index].is_none() {
                let (path, face_index) = &self.fallback_list[index];
                self.fallback[index] = Face::load(path, *face_index);
                if self.fallback[index].is_none() {
                    // Mark unusable entries so they are not reopened.
                    self.fallback_list[index].0.clear();
                    continue;
                }
            }
            if let Some(face) = &self.fallback[index] {
                if face.font().charmap().map(ch) != 0 {
                    found = Some(index);
                    break;
                }
            }
        }
        self.fallback_for.insert(ch, found);
        found
    }

    /// Rasterizes a grapheme for a cell span `cells` wide.
    pub(crate) fn rasterize(&mut self, text: &str, style: Style, cells: u32) -> Option<Raster> {
        let mut chars = text.chars();
        let base = chars.next()?;
        let mut raster = self.rasterize_char(base, style, cells)?;
        // Combining marks: draw on the same origin.
        for mark in chars {
            if matches!(mark, '\u{FE0E}' | '\u{FE0F}' | '\u{200D}') {
                continue;
            }
            if let Some(extra) = self.rasterize_char(mark, style, cells) {
                raster = merge(raster, extra);
            }
        }
        Some(raster)
    }

    fn rasterize_char(&mut self, ch: char, style: Style, cells: u32) -> Option<Raster> {
        let metrics = self.metrics;
        let primary = &self.primary[style as usize];
        let (face_data, face_index, coords, embolden) = if primary.font().charmap().map(ch) != 0 {
            (
                primary.data,
                primary.index,
                primary.coords(),
                primary.embolden,
            )
        } else if let Some(index) = self.fallback_face(ch) {
            let face = self.fallback[index].as_ref()?;
            let mut coords = Vec::new();
            if face.has_weight_axis() {
                let weight = if style.bold() { 700.0 } else { 400.0 };
                coords = face
                    .font()
                    .variations()
                    .normalized_coords([("wght", weight)])
                    .collect();
            }
            (
                face.data,
                face.index,
                coords,
                style.bold() && !face.has_weight_axis(),
            )
        } else {
            return None;
        };
        let font = FontRef::from_index(face_data, face_index as usize)?;
        let glyph = font.charmap().map(ch);
        let mut scaler = self
            .context
            .builder(font)
            .size(metrics.pixel_size)
            .hint(false)
            .normalized_coords(&coords)
            .build();
        let mut render = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ]);
        render.format(Format::Alpha);
        if embolden {
            render.embolden(metrics.pixel_size / 24.0);
        }
        let image = render.render(&mut scaler, glyph)?;
        Some(to_raster(image, metrics, cells))
    }
}

fn to_raster(image: Image, metrics: CellMetrics, cells: u32) -> Raster {
    let width = image.placement.width;
    let height = image.placement.height;
    let color = image.content == Content::Color;
    let mut raster = Raster {
        left: image.placement.left,
        top: metrics.ascent as i32 - image.placement.top,
        width,
        height,
        rgba: Vec::new(),
        color,
    };
    match image.content {
        Content::Mask => {
            raster.rgba = image
                .data
                .iter()
                .flat_map(|&alpha| [255, 255, 255, alpha])
                .collect();
        }
        Content::SubpixelMask => {
            raster.rgba = image
                .data
                .chunks_exact(4)
                .flat_map(|px| {
                    let alpha =
                        ((u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2])) / 3) as u8;
                    [255, 255, 255, alpha]
                })
                .collect();
        }
        Content::Color => {
            // Premultiply, then fit bitmap emoji into the cell span like VTE.
            let mut rgba = image.data.clone();
            for px in rgba.chunks_exact_mut(4) {
                let alpha = u16::from(px[3]);
                for channel in &mut px[..3] {
                    *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
                }
            }
            raster.rgba = rgba;
            let span_width = metrics.width * cells.max(1);
            let span_height = metrics.height;
            if width > 0 && height > 0 && (width > span_width || height > span_height) {
                let scale =
                    (span_width as f32 / width as f32).min(span_height as f32 / height as f32);
                let new_width = ((width as f32 * scale).round() as u32).max(1);
                let new_height = ((height as f32 * scale).round() as u32).max(1);
                raster.rgba = resize_rgba(&raster.rgba, width, height, new_width, new_height);
                raster.width = new_width;
                raster.height = new_height;
                raster.left = ((span_width - new_width) / 2) as i32;
                raster.top = ((span_height - new_height) / 2) as i32;
            }
        }
    }
    raster
}

/// Box-filter downscale for color bitmaps.
fn resize_rgba(src: &[u8], width: u32, height: u32, new_width: u32, new_height: u32) -> Vec<u8> {
    let mut out = vec![0u8; (new_width * new_height * 4) as usize];
    for y in 0..new_height {
        let y0 = y * height / new_height;
        let y1 = ((y + 1) * height / new_height).max(y0 + 1);
        for x in 0..new_width {
            let x0 = x * width / new_width;
            let x1 = ((x + 1) * width / new_width).max(x0 + 1);
            let mut sum = [0u32; 4];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let i = ((sy * width + sx) * 4) as usize;
                    for c in 0..4 {
                        sum[c] += u32::from(src[i + c]);
                    }
                }
            }
            let count = (y1 - y0) * (x1 - x0);
            let o = ((y * new_width + x) * 4) as usize;
            for c in 0..4 {
                out[o + c] = (sum[c] / count) as u8;
            }
        }
    }
    out
}

/// Overlays `top` onto `base` (both cell-relative), growing the bounds.
fn merge(base: Raster, top: Raster) -> Raster {
    let left = base.left.min(top.left);
    let top_y = base.top.min(top.top);
    let right = (base.left + base.width as i32).max(top.left + top.width as i32);
    let bottom = (base.top + base.height as i32).max(top.top + top.height as i32);
    let width = (right - left).max(0) as u32;
    let height = (bottom - top_y).max(0) as u32;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    for layer in [&base, &top] {
        for y in 0..layer.height {
            for x in 0..layer.width {
                let src = ((y * layer.width + x) * 4) as usize;
                let dx = (layer.left - left) as u32 + x;
                let dy = (layer.top - top_y) as u32 + y;
                let dst = ((dy * width + dx) * 4) as usize;
                let alpha = u32::from(layer.rgba[src + 3]);
                for c in 0..4 {
                    let s = u32::from(layer.rgba[src + c]);
                    let d = u32::from(rgba[dst + c]);
                    rgba[dst + c] = (s + d * (255 - alpha) / 255).min(255) as u8;
                }
            }
        }
    }
    Raster {
        left,
        top: top_y,
        width,
        height,
        rgba,
        color: base.color || top.color,
    }
}
