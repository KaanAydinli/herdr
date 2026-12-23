//! Rich native Markdown renderer styled with Herdr's active palette.
//!
//! Uses a proper recursive block model over `pulldown-cmark` so nested lists,
//! multi-paragraph list items, blockquotes containing lists/code blocks, tables
//! with header styling, clickable links, task lists, inline code pills, real
//! bold/italic fonts, and syntax-highlighted fenced code blocks render cleanly.

use egui::text::LayoutJob;
use egui::{
    Color32, CornerRadius, FontFamily, FontId, Frame, Margin, Pos2, Rect, RichText, Sense, Stroke,
    TextFormat, Ui, Vec2,
};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::editor::highlight::highlight_styled_lines;

use super::palette::{flat_button, mono_bold, sans_bold, CodePalette};

#[derive(Clone)]
struct InlineRun {
    text: String,
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: Option<String>,
}

#[derive(Clone)]
enum Block {
    Heading {
        level: u8,
        runs: Vec<InlineRun>,
    },
    Paragraph(Vec<InlineRun>),
    Quote(Vec<Block>),
    List(Vec<ListItem>),
    CodeBlock {
        lang: String,
        code: String,
    },
    Table {
        headers: Vec<Vec<InlineRun>>,
        rows: Vec<Vec<Vec<InlineRun>>>,
    },
    Rule,
}

#[derive(Clone)]
struct ListItem {
    bullet: String,
    blocks: Vec<Block>,
}

pub(crate) struct ParsedMarkdown {
    source_hash: u64,
    blocks: Vec<Block>,
}

impl ParsedMarkdown {
    pub(crate) fn parse_if_needed(&mut self, source: &str) {
        let hash = hash_str(source);
        if self.source_hash == hash {
            return;
        }
        self.source_hash = hash;
        self.blocks = parse_blocks(source);
    }

    pub(crate) fn empty() -> Self {
        Self {
            source_hash: 0,
            blocks: Vec::new(),
        }
    }

    pub(crate) fn show(&self, ui: &mut Ui, base_font_size: f32, pal: &CodePalette) {
        let avail = ui.available_width().max(260.0);
        let pad_x = 24.0;
        let content_width = (avail - pad_x * 2.0).max(220.0);
        Frame::NONE
            .inner_margin(Margin {
                left: pad_x as i8,
                right: pad_x as i8,
                top: 20,
                bottom: 48,
            })
            .show(ui, |ui| {
                ui.set_min_width(content_width);
                ui.set_max_width(content_width);
                render_blocks(ui, &self.blocks, base_font_size, pal, 0);
            });
    }
}

fn hash_str(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

enum Container {
    Root(Vec<Block>),
    Quote(Vec<Block>),
    List {
        next_num: Option<u64>,
        items: Vec<ListItem>,
    },
    Item {
        bullet: String,
        blocks: Vec<Block>,
    },
}

impl Container {
    fn push_block(&mut self, block: Block) {
        match self {
            Self::Root(blocks) | Self::Quote(blocks) | Self::Item { blocks, .. } => {
                blocks.push(block);
            }
            Self::List { items, .. } => {
                if let Some(last) = items.last_mut() {
                    last.blocks.push(block);
                }
            }
        }
    }
}

fn flush_runs(stack: &mut [Container], runs: &mut Vec<InlineRun>) {
    if runs.is_empty() {
        return;
    }
    let taken = std::mem::take(runs);
    if let Some(top) = stack.last_mut() {
        top.push_block(Block::Paragraph(taken));
    }
}

fn parse_blocks(source: &str) -> Vec<Block> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    let parser = Parser::new_ext(source, opts);

    let mut stack = vec![Container::Root(Vec::new())];
    let mut runs: Vec<InlineRun> = Vec::new();
    let mut bold = 0usize;
    let mut italic = 0usize;
    let mut strike = 0usize;
    let mut link_stack: Vec<String> = Vec::new();
    let mut in_heading: Option<u8> = None;
    let mut in_code_block: Option<(String, String)> = None;
    let mut in_image = false;

    let mut in_table = false;
    let mut in_table_head = false;
    let mut table_headers: Vec<Vec<InlineRun>> = Vec::new();
    let mut table_rows: Vec<Vec<Vec<InlineRun>>> = Vec::new();
    let mut current_row: Vec<Vec<InlineRun>> = Vec::new();

    let push_run = |runs: &mut Vec<InlineRun>,
                    text: String,
                    bold: bool,
                    italic: bool,
                    strike: bool,
                    code: bool,
                    link: Option<String>| {
        if text.is_empty() {
            return;
        }
        runs.push(InlineRun {
            text,
            bold,
            italic,
            strike,
            code,
            link,
        });
    };

    for event in parser {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                flush_runs(&mut stack, &mut runs);
                in_heading = Some(match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                });
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some(level) = in_heading.take() {
                    let taken = std::mem::take(&mut runs);
                    if let Some(top) = stack.last_mut() {
                        top.push_block(Block::Heading { level, runs: taken });
                    }
                }
            }
            Event::Start(Tag::Paragraph) => {
                flush_runs(&mut stack, &mut runs);
            }
            Event::End(TagEnd::Paragraph) => {
                flush_runs(&mut stack, &mut runs);
            }
            Event::Start(Tag::BlockQuote(_)) => {
                flush_runs(&mut stack, &mut runs);
                stack.push(Container::Quote(Vec::new()));
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush_runs(&mut stack, &mut runs);
                if let Some(Container::Quote(blocks)) = stack.pop() {
                    if let Some(top) = stack.last_mut() {
                        top.push_block(Block::Quote(blocks));
                    }
                }
            }
            Event::Start(Tag::List(start)) => {
                flush_runs(&mut stack, &mut runs);
                stack.push(Container::List {
                    next_num: start,
                    items: Vec::new(),
                });
            }
            Event::End(TagEnd::List(_)) => {
                flush_runs(&mut stack, &mut runs);
                if let Some(Container::List { items, .. }) = stack.pop() {
                    if let Some(top) = stack.last_mut() {
                        top.push_block(Block::List(items));
                    }
                }
            }
            Event::Start(Tag::Item) => {
                flush_runs(&mut stack, &mut runs);
                let bullet = match stack.last_mut() {
                    Some(Container::List {
                        next_num: Some(num),
                        ..
                    }) => {
                        let s = format!("{num}.");
                        *num += 1;
                        s
                    }
                    _ => "•".to_owned(),
                };
                stack.push(Container::Item {
                    bullet,
                    blocks: Vec::new(),
                });
            }
            Event::End(TagEnd::Item) => {
                flush_runs(&mut stack, &mut runs);
                if let Some(Container::Item { bullet, blocks }) = stack.pop() {
                    if let Some(Container::List { items, .. }) = stack.last_mut() {
                        items.push(ListItem { bullet, blocks });
                    }
                }
            }
            Event::TaskListMarker(checked) => {
                if let Some(Container::Item { bullet, .. }) = stack.last_mut() {
                    *bullet = if checked { "☑".into() } else { "☐".into() };
                }
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush_runs(&mut stack, &mut runs);
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split(|c: char| c.is_whitespace() || c == ',')
                        .next()
                        .unwrap_or("")
                        .to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                in_code_block = Some((lang, String::new()));
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((lang, code)) = in_code_block.take() {
                    if let Some(top) = stack.last_mut() {
                        top.push_block(Block::CodeBlock {
                            lang,
                            code: code.trim_end_matches('\n').to_owned(),
                        });
                    }
                }
            }
            Event::Start(Tag::Table(_)) => {
                flush_runs(&mut stack, &mut runs);
                in_table = true;
                table_headers.clear();
                table_rows.clear();
            }
            Event::End(TagEnd::Table) => {
                in_table = false;
                let block = Block::Table {
                    headers: std::mem::take(&mut table_headers),
                    rows: std::mem::take(&mut table_rows),
                };
                if let Some(top) = stack.last_mut() {
                    top.push_block(block);
                }
            }
            Event::Start(Tag::TableHead) => {
                in_table_head = true;
                current_row.clear();
            }
            Event::End(TagEnd::TableHead) => {
                in_table_head = false;
                table_headers = std::mem::take(&mut current_row);
            }
            Event::Start(Tag::TableRow) => current_row.clear(),
            Event::End(TagEnd::TableRow) => table_rows.push(std::mem::take(&mut current_row)),
            Event::Start(Tag::TableCell) => runs.clear(),
            Event::End(TagEnd::TableCell) => current_row.push(std::mem::take(&mut runs)),
            Event::Start(Tag::Strong) => bold += 1,
            Event::End(TagEnd::Strong) => bold = bold.saturating_sub(1),
            Event::Start(Tag::Emphasis) => italic += 1,
            Event::End(TagEnd::Emphasis) => italic = italic.saturating_sub(1),
            Event::Start(Tag::Strikethrough) => strike += 1,
            Event::End(TagEnd::Strikethrough) => strike = strike.saturating_sub(1),
            Event::Start(Tag::Link { dest_url, .. }) => link_stack.push(dest_url.into_string()),
            Event::End(TagEnd::Link) => {
                link_stack.pop();
            }
            Event::Start(Tag::Image { .. }) => in_image = true,
            Event::End(TagEnd::Image) => in_image = false,
            Event::Text(text) => {
                if let Some((_, ref mut code)) = in_code_block {
                    code.push_str(&text);
                } else if in_image {
                    push_run(
                        &mut runs,
                        format!("[image: {text}]"),
                        false,
                        true,
                        false,
                        false,
                        None,
                    );
                } else {
                    let is_bold = bold > 0 || (in_table && in_table_head);
                    push_run(
                        &mut runs,
                        text.into_string(),
                        is_bold,
                        italic > 0,
                        strike > 0,
                        false,
                        link_stack.last().cloned(),
                    );
                }
            }
            Event::Code(code) => {
                push_run(
                    &mut runs,
                    code.into_string(),
                    bold > 0,
                    italic > 0,
                    strike > 0,
                    true,
                    link_stack.last().cloned(),
                );
            }
            Event::InlineHtml(html) | Event::Html(html) => {
                let trimmed = html.trim();
                if !trimmed.is_empty() {
                    if let Some((_, ref mut code)) = in_code_block {
                        code.push_str(&html);
                    } else if trimmed.eq_ignore_ascii_case("<br>")
                        || trimmed.eq_ignore_ascii_case("<br/>")
                        || trimmed.eq_ignore_ascii_case("<br />")
                    {
                        push_run(&mut runs, "\n".into(), false, false, false, false, None);
                    } else {
                        push_run(
                            &mut runs,
                            trimmed.to_owned(),
                            false,
                            false,
                            false,
                            true,
                            None,
                        );
                    }
                }
            }
            Event::FootnoteReference(name) => {
                push_run(
                    &mut runs,
                    format!("[{name}]"),
                    false,
                    false,
                    false,
                    true,
                    None,
                );
            }
            Event::SoftBreak => {
                if let Some((_, ref mut code)) = in_code_block {
                    code.push('\n');
                } else {
                    push_run(
                        &mut runs,
                        " ".into(),
                        bold > 0,
                        italic > 0,
                        strike > 0,
                        false,
                        link_stack.last().cloned(),
                    );
                }
            }
            Event::HardBreak => {
                if let Some((_, ref mut code)) = in_code_block {
                    code.push('\n');
                } else {
                    push_run(&mut runs, "\n".into(), false, false, false, false, None);
                }
            }
            Event::Rule => {
                flush_runs(&mut stack, &mut runs);
                if let Some(top) = stack.last_mut() {
                    top.push_block(Block::Rule);
                }
            }
            _ => {}
        }
    }
    flush_runs(&mut stack, &mut runs);
    while stack.len() > 1 {
        let popped = stack.pop();
        if let (Some(top), Some(c)) = (stack.last_mut(), popped) {
            match c {
                Container::Quote(blocks) => top.push_block(Block::Quote(blocks)),
                Container::List { items, .. } => top.push_block(Block::List(items)),
                Container::Item { bullet, blocks } => {
                    if let Container::List { items, .. } = top {
                        items.push(ListItem { bullet, blocks });
                    }
                }
                Container::Root(_) => {}
            }
        }
    }
    match stack.pop() {
        Some(Container::Root(blocks)) => blocks,
        _ => Vec::new(),
    }
}

fn build_layout_job(
    runs: &[InlineRun],
    font_size: f32,
    default_color: Color32,
    force_bold: bool,
    pal: &CodePalette,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    for run in runs {
        let is_bold = run.bold || force_bold;
        let family = if run.code {
            if is_bold {
                mono_bold()
            } else {
                FontFamily::Monospace
            }
        } else if is_bold {
            sans_bold()
        } else {
            FontFamily::Proportional
        };
        let format = TextFormat {
            font_id: FontId::new(
                if run.code {
                    font_size * 0.90
                } else {
                    font_size
                },
                family,
            ),
            color: if run.code {
                Color32::from_rgb(0xCE, 0x91, 0x78)
            } else if run.link.is_some() {
                pal.accent
            } else if is_bold {
                pal.text
            } else {
                default_color
            },
            background: if run.code {
                pal.surface0
            } else {
                Color32::TRANSPARENT
            },
            italics: run.italic,
            underline: if run.link.is_some() {
                Stroke::new(1.0, pal.accent)
            } else {
                Stroke::NONE
            },
            strikethrough: if run.strike {
                Stroke::new(1.0, pal.overlay0)
            } else {
                Stroke::NONE
            },
            ..Default::default()
        };
        let text = if run.code {
            format!(" {} ", run.text)
        } else {
            run.text.clone()
        };
        job.append(&text, 0.0, format);
    }
    job
}

fn render_blocks(ui: &mut Ui, blocks: &[Block], base: f32, pal: &CodePalette, salt_prefix: usize) {
    ui.spacing_mut().item_spacing.y = (base * 0.62).clamp(6.0, 14.0);
    for (idx, block) in blocks.iter().enumerate() {
        let id = salt_prefix.wrapping_mul(31).wrapping_add(idx + 1);
        match block {
            Block::Heading { level, runs } => {
                let scale = match level {
                    1 => 1.65,
                    2 => 1.38,
                    3 => 1.18,
                    4 => 1.05,
                    _ => 0.98,
                };
                if idx > 0 {
                    ui.add_space(if *level <= 2 { base * 0.7 } else { base * 0.35 });
                }
                let color = match level {
                    1 => pal.tab_active_bg,
                    2 => pal.accent,
                    _ => pal.text,
                };
                let job = build_layout_job(runs, base * scale, color, true, pal);
                ui.add(egui::Label::new(job).selectable(true).wrap());
                if *level <= 2 {
                    let (rect, _) = ui
                        .allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                    ui.painter().rect_filled(rect, 0.0, pal.surface_dim);
                }
            }
            Block::Paragraph(runs) => {
                let job = build_layout_job(runs, base, pal.text, false, pal);
                ui.add(egui::Label::new(job).selectable(true).wrap());
            }
            Block::Quote(inner) => {
                let start = ui.cursor().min;
                let resp = Frame::NONE
                    .fill(pal.panel_bg)
                    .inner_margin(Margin {
                        left: 14,
                        right: 12,
                        top: 8,
                        bottom: 8,
                    })
                    .corner_radius(CornerRadius::same(2))
                    .show(ui, |ui| {
                        ui.set_min_width((ui.available_width() - 4.0).max(60.0));
                        render_blocks(ui, inner, base * 0.97, pal, id);
                    });
                let bar = Rect::from_min_size(start, Vec2::new(3.0, resp.response.rect.height()));
                ui.painter().rect_filled(bar, 0.0, pal.accent);
            }
            Block::List(items) => {
                ui.spacing_mut().item_spacing.y = (base * 0.35).clamp(4.0, 8.0);
                for (item_idx, item) in items.iter().enumerate() {
                    ui.horizontal_top(|ui| {
                        ui.add_space(6.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(base * 1.4, base * 1.3),
                            egui::Layout::left_to_right(egui::Align::Min),
                            |ui| {
                                ui.label(
                                    RichText::new(&item.bullet)
                                        .font(FontId::new(base, sans_bold()))
                                        .color(pal.accent),
                                );
                            },
                        );
                        ui.vertical(|ui| {
                            render_blocks(
                                ui,
                                &item.blocks,
                                base,
                                pal,
                                id.wrapping_mul(17).wrapping_add(item_idx),
                            );
                        });
                    });
                }
            }
            Block::CodeBlock { lang, code } => {
                Frame::NONE
                    .fill(pal.panel_bg)
                    .stroke(Stroke::new(1.0, pal.surface_dim))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(12, 9))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            if !lang.is_empty() {
                                ui.label(
                                    RichText::new(lang)
                                        .font(FontId::monospace(base * 0.80))
                                        .color(pal.overlay0),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if flat_button(ui, "copy", false, true, base * 0.78, pal)
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(code.clone());
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        let mut job = LayoutJob::default();
                        let font_size = base * 0.90;
                        let highlighted = highlight_styled_lines(lang, code);
                        for (line_idx, segs) in highlighted.iter().enumerate() {
                            if line_idx > 0 {
                                job.append(
                                    "\n",
                                    0.0,
                                    TextFormat::simple(FontId::monospace(font_size), pal.text),
                                );
                            }
                            for seg in segs {
                                let family = if seg.bold {
                                    mono_bold()
                                } else {
                                    FontFamily::Monospace
                                };
                                let mut fmt = TextFormat::simple(
                                    FontId::new(font_size, family),
                                    Color32::from_rgb(seg.rgb[0], seg.rgb[1], seg.rgb[2]),
                                );
                                fmt.italics = seg.italic;
                                job.append(&seg.text, 0.0, fmt);
                            }
                        }
                        egui::ScrollArea::horizontal()
                            .id_salt(("md-code", id))
                            .show(ui, |ui| {
                                ui.add(egui::Label::new(job).selectable(true).extend());
                            });
                    });
            }
            Block::Table { headers, rows } => {
                render_table(ui, id, headers, rows, base, pal);
            }
            Block::Rule => {
                ui.add_space(4.0);
                let (rect, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                let y = rect.center().y;
                ui.painter().line_segment(
                    [Pos2::new(rect.min.x, y), Pos2::new(rect.max.x, y)],
                    Stroke::new(1.0, pal.surface1),
                );
                ui.add_space(4.0);
            }
        }
    }
}

fn cell_plain_len(runs: &[InlineRun]) -> usize {
    runs.iter().map(|r| r.text.chars().count()).sum()
}

/// Renders a full-width Markdown table stretching across the view up to the sidebar,
/// distributing column widths proportionally to content so cells stay spacious and readable.
fn render_table(
    ui: &mut Ui,
    id: usize,
    headers: &[Vec<InlineRun>],
    rows: &[Vec<Vec<InlineRun>>],
    base: f32,
    pal: &CodePalette,
) {
    let col_count = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if col_count == 0 {
        return;
    }

    // Weight each column by its natural text length (clamped so one giant description
    // column doesn't starve short numeric/label columns, and short columns stay comfy).
    let mut weights = vec![6.0f32; col_count];
    for (col, cell) in headers.iter().enumerate() {
        weights[col] = weights[col].max((cell_plain_len(cell) as f32).clamp(6.0, 32.0));
    }
    for row in rows {
        for (col, cell) in row.iter().enumerate() {
            let len = (cell_plain_len(cell) as f32).clamp(6.0, 48.0);
            weights[col] = weights[col].max(len);
        }
    }

    let avail_w = ui.available_width().max(260.0);
    let min_col_w = 110.0f32;
    let total_w = avail_w.max(col_count as f32 * min_col_w);
    let weight_sum: f32 = weights.iter().sum::<f32>().max(1.0);
    let mut col_widths: Vec<f32> = weights
        .iter()
        .map(|w| (total_w * (w / weight_sum)).max(min_col_w))
        .collect();
    // Normalize so columns sum cleanly to `total_w` when they fit in the viewport.
    let current_sum: f32 = col_widths.iter().sum();
    if current_sum > 0.0 && current_sum <= total_w + 1.0 {
        let scale = total_w / current_sum;
        for w in &mut col_widths {
            *w *= scale;
        }
    }
    let table_w: f32 = col_widths.iter().sum();

    let cell_font = base * 0.94;
    let pad_x = 14.0f32;
    let pad_y = 9.0f32;

    let draw_row = |ui: &mut Ui, cells: &[Vec<InlineRun>], is_header: bool, row_idx: usize| {
        let bg = if is_header {
            pal.surface0
        } else if row_idx % 2 == 1 {
            pal.panel_bg
        } else {
            pal.bg
        };
        let fg = if is_header {
            pal.tab_active_bg
        } else {
            pal.text
        };

        // Pre-layout every cell to determine the exact uniform row height.
        let mut max_h = cell_font * 1.35;
        for (col, &col_w) in col_widths.iter().enumerate() {
            let inner_w = (col_w - pad_x * 2.0).max(24.0);
            let mut job = cells
                .get(col)
                .map(|runs| build_layout_job(runs, cell_font, fg, is_header, pal))
                .unwrap_or_default();
            job.wrap.max_width = inner_w;
            let galley = ui.fonts(|f| f.layout_job(job));
            max_h = max_h.max(galley.size().y);
        }
        let row_h = max_h + pad_y * 2.0;

        let (row_rect, _) = ui.allocate_exact_size(Vec2::new(table_w, row_h), Sense::hover());
        ui.painter().rect_filled(row_rect, CornerRadius::ZERO, bg);

        let mut x = row_rect.min.x;
        for (col, &col_w) in col_widths.iter().enumerate() {
            if col > 0 {
                ui.painter().line_segment(
                    [Pos2::new(x, row_rect.min.y), Pos2::new(x, row_rect.max.y)],
                    Stroke::new(1.0, pal.surface_dim),
                );
            }
            let cell_rect = Rect::from_min_size(
                Pos2::new(x + pad_x, row_rect.min.y + pad_y),
                Vec2::new((col_w - pad_x * 2.0).max(24.0), max_h),
            );
            let mut child_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(cell_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            if let Some(runs) = cells.get(col) {
                let job = build_layout_job(runs, cell_font, fg, is_header, pal);
                child_ui.add(egui::Label::new(job).selectable(true).wrap());
            }
            x += col_w;
        }
        // Bottom row divider
        let div_color = if is_header {
            pal.surface1
        } else {
            pal.surface_dim
        };
        ui.painter().line_segment(
            [
                Pos2::new(row_rect.min.x, row_rect.max.y),
                Pos2::new(row_rect.max.x, row_rect.max.y),
            ],
            Stroke::new(1.0, div_color),
        );
    };

    Frame::NONE
        .fill(pal.bg)
        .stroke(Stroke::new(1.0, pal.surface_dim))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ui.set_min_width(avail_w);
            egui::ScrollArea::horizontal()
                .id_salt(("md-table", id))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    if !headers.is_empty() {
                        draw_row(ui, headers, true, 0);
                    }
                    for (idx, row) in rows.iter().enumerate() {
                        draw_row(ui, row, false, idx);
                    }
                });
        });
}
