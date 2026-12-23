//! Native syntax-highlighted code editor widget styled with Herdr's active palette.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use egui::text::LayoutJob;
use egui::{
    Color32, FontFamily, FontId, Frame, Margin, RichText, Stroke, TextEdit, TextFormat, Ui,
};

use crate::editor::highlight::highlight_styled_lines;

use super::palette::{flat_button, mono_bold, CodePalette};

pub(crate) struct CodeEditorState {
    pub(crate) find_open: bool,
    pub(crate) find_query: String,
    pub(crate) find_index: usize,
    pub(crate) focus_find: bool,
    pub(crate) jump_to_line: Option<usize>,
    cached_key: (u64, u64, u32, usize),
    cached_job: Option<LayoutJob>,
}

impl Default for CodeEditorState {
    fn default() -> Self {
        Self {
            find_open: false,
            find_query: String::new(),
            find_index: 0,
            focus_find: false,
            jump_to_line: None,
            cached_key: (0, 0, 0, 0),
            cached_job: None,
        }
    }
}

impl CodeEditorState {
    pub(crate) fn open_find(&mut self) {
        self.find_open = true;
        self.focus_find = true;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn show(
        &mut self,
        ui: &mut Ui,
        id_salt: &str,
        file_name_or_ext: &str,
        text: &mut String,
        font_size: f32,
        read_only: bool,
        pal: &CodePalette,
    ) -> bool {
        let mut modified = false;

        let matches = if self.find_open && !self.find_query.is_empty() {
            find_matches(text, &self.find_query)
        } else {
            Vec::new()
        };
        if !matches.is_empty() {
            self.find_index %= matches.len();
        } else {
            self.find_index = 0;
        }

        if self.find_open {
            let ui_px = (font_size * 0.88).clamp(12.0, 18.0);
            Frame::NONE
                .fill(pal.panel_bg)
                .stroke(Stroke::new(1.0, pal.surface_dim))
                .inner_margin(Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("find")
                                .font(FontId::monospace(ui_px))
                                .color(pal.overlay0),
                        );
                        let resp = ui.add(
                            TextEdit::singleline(&mut self.find_query)
                                .font(FontId::monospace(ui_px))
                                .desired_width(240.0)
                                .hint_text("search in file…"),
                        );
                        if self.focus_find {
                            resp.request_focus();
                            self.focus_find = false;
                        }
                        let enter =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let shift = ui.input(|i| i.modifiers.shift);
                        if enter && !matches.is_empty() {
                            if shift {
                                self.find_index =
                                    (self.find_index + matches.len() - 1) % matches.len();
                            } else {
                                self.find_index = (self.find_index + 1) % matches.len();
                            }
                            self.jump_to_line =
                                Some(byte_offset_to_line(text, matches[self.find_index].0));
                            resp.request_focus();
                        }
                        if resp.changed() && !matches.is_empty() {
                            self.find_index = 0;
                            self.jump_to_line = Some(byte_offset_to_line(text, matches[0].0));
                        }
                        if flat_button(ui, "◀", false, !matches.is_empty(), ui_px, pal).clicked()
                        {
                            self.find_index = (self.find_index + matches.len() - 1) % matches.len();
                            self.jump_to_line =
                                Some(byte_offset_to_line(text, matches[self.find_index].0));
                        }
                        if flat_button(ui, "▶", false, !matches.is_empty(), ui_px, pal).clicked()
                        {
                            self.find_index = (self.find_index + 1) % matches.len();
                            self.jump_to_line =
                                Some(byte_offset_to_line(text, matches[self.find_index].0));
                        }
                        let count_label = if self.find_query.is_empty() {
                            String::new()
                        } else if matches.is_empty() {
                            "0/0".to_owned()
                        } else {
                            format!("{}/{}", self.find_index + 1, matches.len())
                        };
                        ui.label(
                            RichText::new(count_label)
                                .font(FontId::monospace(ui_px * 0.92))
                                .color(pal.overlay1),
                        );
                        if flat_button(ui, "×", false, true, ui_px, pal).clicked()
                            || ui.input(|i| i.key_pressed(egui::Key::Escape))
                        {
                            self.find_open = false;
                        }
                    });
                });
        }

        let line_count = text.bytes().filter(|&b| b == b'\n').count() + 1;
        let line_height = ui.fonts(|f| f.row_height(&FontId::monospace(font_size)));
        let gutter_digits = line_count.to_string().len().max(3);
        let gutter_width = (gutter_digits as f32 * font_size * 0.62) + 20.0;

        let key = (
            hash_str(text),
            hash_str(if self.find_open { &self.find_query } else { "" }),
            font_size.to_bits(),
            self.find_index,
        );
        if self.cached_key != key || self.cached_job.is_none() {
            let job = build_highlighted_job(
                file_name_or_ext,
                text,
                font_size,
                &matches,
                self.find_index,
                pal,
            );
            self.cached_key = key;
            self.cached_job = Some(job);
        }
        let cached_job = self.cached_job.clone();

        let mut scroll = egui::ScrollArea::both()
            .id_salt(("code-scroll", id_salt))
            .auto_shrink([false, false]);
        if let Some(target_row) = self.jump_to_line.take() {
            let y = (target_row.saturating_sub(4) as f32) * line_height;
            scroll = scroll.vertical_scroll_offset(y);
        }

        Frame::NONE.fill(pal.bg).show(ui, |ui| {
            scroll.show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    Frame::NONE
                        .fill(pal.panel_bg)
                        .inner_margin(Margin {
                            left: 10,
                            right: 12,
                            top: 8,
                            bottom: 8,
                        })
                        .show(ui, |ui| {
                            ui.set_min_width(gutter_width);
                            let mut nums = String::with_capacity(line_count * (gutter_digits + 1));
                            for i in 1..=line_count {
                                if i > 1 {
                                    nums.push('\n');
                                }
                                use std::fmt::Write as _;
                                let _ = write!(nums, "{i:>gutter_digits$}");
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(nums)
                                        .font(FontId::monospace(font_size))
                                        .color(pal.overlay0),
                                )
                                .selectable(false),
                            );
                        });

                    let avail_w = ui.available_width().max(400.0);
                    let avail_h = ui
                        .available_height()
                        .max(line_count as f32 * line_height + 40.0);
                    let pal_copy = *pal;
                    let mut layouter = |ui: &Ui, buf: &dyn egui::TextBuffer, _wrap_width: f32| {
                        let job = if let Some(ref job) = cached_job {
                            if job.text.len() == buf.as_str().len() {
                                job.clone()
                            } else {
                                build_highlighted_job(
                                    file_name_or_ext,
                                    buf.as_str(),
                                    font_size,
                                    &[],
                                    0,
                                    &pal_copy,
                                )
                            }
                        } else {
                            build_highlighted_job(
                                file_name_or_ext,
                                buf.as_str(),
                                font_size,
                                &[],
                                0,
                                &pal_copy,
                            )
                        };
                        ui.fonts(|f| f.layout_job(job))
                    };
                    let mut edit = TextEdit::multiline(text)
                        .id_salt(("code-edit", id_salt))
                        .font(FontId::monospace(font_size))
                        .code_editor()
                        .lock_focus(true)
                        .frame(false)
                        .margin(Margin {
                            left: 12,
                            right: 18,
                            top: 8,
                            bottom: 28,
                        })
                        .desired_width(avail_w)
                        .desired_rows((avail_h / line_height.max(1.0)).ceil() as usize)
                        .layouter(&mut layouter);
                    if read_only {
                        edit = edit.interactive(true);
                    }
                    let resp = ui.add(edit);
                    if resp.changed() && !read_only {
                        modified = true;
                        self.cached_job = None;
                    }
                });
            });
        });

        modified
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn find_matches(text: &str, query: &str) -> Vec<(usize, usize)> {
    let q = query.to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let lower = text.to_lowercase();
    if lower.len() != text.len() {
        let mut out = Vec::new();
        let bytes = text.as_bytes();
        let qb = query.as_bytes();
        if qb.is_empty() || qb.len() > bytes.len() {
            return out;
        }
        let mut i = 0;
        while i + qb.len() <= bytes.len() {
            if bytes[i..i + qb.len()].eq_ignore_ascii_case(qb) {
                out.push((i, i + qb.len()));
                i += qb.len();
            } else {
                i += 1;
            }
        }
        return out;
    }
    let mut out = Vec::new();
    let mut start = 0;
    while let Some(pos) = lower[start..].find(&q) {
        let abs = start + pos;
        out.push((abs, abs + q.len()));
        start = abs + q.len().max(1);
        if out.len() >= 2000 {
            break;
        }
    }
    out
}

fn byte_offset_to_line(text: &str, offset: usize) -> usize {
    let end = offset.min(text.len());
    text.as_bytes()[..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
}

fn build_highlighted_job(
    file_name_or_ext: &str,
    text: &str,
    font_size: f32,
    matches: &[(usize, usize)],
    active_match: usize,
    pal: &CodePalette,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;

    if text.len() > 512 * 1024 {
        let font = FontId::monospace(font_size);
        append_with_matches(
            &mut job,
            text,
            0,
            pal.text,
            &font,
            false,
            matches,
            active_match,
            pal,
        );
        return job;
    }

    let lines = highlight_styled_lines(file_name_or_ext, text);
    let mut cursor = 0usize;
    for (idx, segs) in lines.iter().enumerate() {
        if idx > 0 {
            job.append(
                "\n",
                0.0,
                TextFormat::simple(FontId::monospace(font_size), pal.text),
            );
            cursor += 1;
        }
        for seg in segs {
            let color = Color32::from_rgb(seg.rgb[0], seg.rgb[1], seg.rgb[2]);
            let family = if seg.bold {
                mono_bold()
            } else {
                FontFamily::Monospace
            };
            let font = FontId::new(font_size, family);
            append_with_matches(
                &mut job,
                &seg.text,
                cursor,
                color,
                &font,
                seg.italic,
                matches,
                active_match,
                pal,
            );
            cursor += seg.text.len();
        }
    }
    job
}

#[allow(clippy::too_many_arguments)]
fn append_with_matches(
    job: &mut LayoutJob,
    seg: &str,
    seg_start: usize,
    fg: Color32,
    font: &FontId,
    italic: bool,
    matches: &[(usize, usize)],
    active_match: usize,
    pal: &CodePalette,
) {
    if seg.is_empty() {
        return;
    }
    let make_fmt = |color: Color32, bg: Color32| {
        let mut fmt = TextFormat::simple(font.clone(), color);
        fmt.italics = italic;
        fmt.background = bg;
        fmt
    };
    if matches.is_empty() {
        job.append(seg, 0.0, make_fmt(fg, Color32::TRANSPARENT));
        return;
    }
    let seg_end = seg_start + seg.len();
    let mut pos = seg_start;
    for (idx, &(m_start, m_end)) in matches.iter().enumerate() {
        if m_end <= seg_start {
            continue;
        }
        if m_start >= seg_end {
            break;
        }
        let overlap_start = m_start.max(pos);
        let overlap_end = m_end.min(seg_end);
        if overlap_start > pos {
            let slice = &seg[pos - seg_start..overlap_start - seg_start];
            job.append(slice, 0.0, make_fmt(fg, Color32::TRANSPARENT));
        }
        if overlap_end > overlap_start {
            let slice = &seg[overlap_start - seg_start..overlap_end - seg_start];
            let (color, bg) = if idx == active_match {
                (pal.tab_active_fg, pal.tab_active_bg)
            } else {
                (pal.text, pal.selection_bg)
            };
            job.append(slice, 0.0, make_fmt(color, bg));
            pos = overlap_end;
        }
    }
    if pos < seg_end {
        let slice = &seg[pos - seg_start..];
        job.append(slice, 0.0, make_fmt(fg, Color32::TRANSPARENT));
    }
}
