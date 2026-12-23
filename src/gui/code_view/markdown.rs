//! Rich native Markdown renderer styled with Herdr's active palette.

use egui::text::LayoutJob;
use egui::{Color32, FontFamily, FontId, Frame, Margin, RichText, Stroke, TextFormat, Ui};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::editor::highlight::highlight_text_by_extension;

use super::palette::{flat_button, CodePalette};

#[derive(Clone)]
struct InlineRun {
    text: String,
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: bool,
}

#[derive(Clone)]
enum Block {
    Heading {
        level: u8,
        runs: Vec<InlineRun>,
    },
    Paragraph {
        runs: Vec<InlineRun>,
        quote_depth: usize,
    },
    ListItem {
        depth: usize,
        bullet: String,
        runs: Vec<InlineRun>,
    },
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
        let avail = ui.available_width().max(240.0);
        let max_width = (avail - 40.0).clamp(220.0, 900.0);
        let left_margin = ((avail - max_width) * 0.5).clamp(16.0, 120.0);
        Frame::NONE
            .inner_margin(Margin {
                left: left_margin as i8,
                right: 20,
                top: 18,
                bottom: 40,
            })
            .show(ui, |ui| {
                ui.set_max_width(max_width);
                ui.spacing_mut().item_spacing.y = 8.0;
                for (idx, block) in self.blocks.iter().enumerate() {
                    render_block(ui, idx, block, base_font_size, pal);
                }
            });
    }
}

fn hash_str(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn parse_blocks(source: &str) -> Vec<Block> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    let parser = Parser::new_ext(source, opts);

    let mut blocks = Vec::new();
    let mut runs: Vec<InlineRun> = Vec::new();
    let mut bold = false;
    let mut italic = false;
    let mut strike = false;
    let mut link = false;
    let mut quote_depth: usize = 0;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut in_heading: Option<u8> = None;
    let mut in_code_block: Option<(String, String)> = None;
    let mut in_list_item = false;
    let mut list_item_bullet = String::new();

    let mut in_table = false;
    let mut in_table_head = false;
    let mut table_headers: Vec<Vec<InlineRun>> = Vec::new();
    let mut table_rows: Vec<Vec<Vec<InlineRun>>> = Vec::new();
    let mut current_row: Vec<Vec<InlineRun>> = Vec::new();
    let mut in_cell = false;

    let push_run = |runs: &mut Vec<InlineRun>, text: String, bold, italic, strike, code, link| {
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
                runs.clear();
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
                    blocks.push(Block::Heading {
                        level,
                        runs: std::mem::take(&mut runs),
                    });
                }
            }
            Event::Start(Tag::Paragraph) => {
                if !in_list_item {
                    runs.clear();
                }
            }
            Event::End(TagEnd::Paragraph) => {
                if in_list_item {
                    if !runs.is_empty() {
                        blocks.push(Block::ListItem {
                            depth: list_stack.len().saturating_sub(1),
                            bullet: std::mem::take(&mut list_item_bullet),
                            runs: std::mem::take(&mut runs),
                        });
                    }
                } else if !runs.is_empty() {
                    blocks.push(Block::Paragraph {
                        runs: std::mem::take(&mut runs),
                        quote_depth,
                    });
                }
            }
            Event::Start(Tag::BlockQuote(_)) => quote_depth += 1,
            Event::End(TagEnd::BlockQuote(_)) => quote_depth = quote_depth.saturating_sub(1),
            Event::Start(Tag::List(start)) => {
                if in_list_item && !runs.is_empty() {
                    blocks.push(Block::ListItem {
                        depth: list_stack.len().saturating_sub(1),
                        bullet: std::mem::take(&mut list_item_bullet),
                        runs: std::mem::take(&mut runs),
                    });
                }
                list_stack.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                list_stack.pop();
            }
            Event::Start(Tag::Item) => {
                in_list_item = true;
                runs.clear();
                list_item_bullet = match list_stack.last_mut() {
                    Some(Some(num)) => {
                        let s = format!("{num}.");
                        *num += 1;
                        s
                    }
                    _ => "•".to_owned(),
                };
            }
            Event::End(TagEnd::Item) => {
                if !runs.is_empty() {
                    blocks.push(Block::ListItem {
                        depth: list_stack.len().saturating_sub(1),
                        bullet: std::mem::take(&mut list_item_bullet),
                        runs: std::mem::take(&mut runs),
                    });
                }
                in_list_item = false;
            }
            Event::TaskListMarker(checked) => {
                list_item_bullet = if checked {
                    "☑".to_owned()
                } else {
                    "☐".to_owned()
                };
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                in_code_block = Some((lang, String::new()));
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((lang, code)) = in_code_block.take() {
                    blocks.push(Block::CodeBlock {
                        lang,
                        code: code.trim_end_matches('\n').to_owned(),
                    });
                }
            }
            Event::Start(Tag::Table(_)) => {
                in_table = true;
                table_headers.clear();
                table_rows.clear();
            }
            Event::End(TagEnd::Table) => {
                in_table = false;
                blocks.push(Block::Table {
                    headers: std::mem::take(&mut table_headers),
                    rows: std::mem::take(&mut table_rows),
                });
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
            Event::Start(Tag::TableCell) => {
                in_cell = true;
                runs.clear();
            }
            Event::End(TagEnd::TableCell) => {
                in_cell = false;
                current_row.push(std::mem::take(&mut runs));
            }
            Event::Start(Tag::Strong) => bold = true,
            Event::End(TagEnd::Strong) => bold = false,
            Event::Start(Tag::Emphasis) => italic = true,
            Event::End(TagEnd::Emphasis) => italic = false,
            Event::Start(Tag::Strikethrough) => strike = true,
            Event::End(TagEnd::Strikethrough) => strike = false,
            Event::Start(Tag::Link { .. }) => link = true,
            Event::End(TagEnd::Link) => link = false,
            Event::Text(text) => {
                if let Some((_, ref mut code)) = in_code_block {
                    code.push_str(&text);
                } else {
                    let is_bold = bold || (in_table && in_table_head && in_cell);
                    push_run(
                        &mut runs,
                        text.into_string(),
                        is_bold,
                        italic,
                        strike,
                        false,
                        link,
                    );
                }
            }
            Event::Code(code) => {
                push_run(
                    &mut runs,
                    code.into_string(),
                    bold,
                    italic,
                    strike,
                    true,
                    link,
                );
            }
            Event::SoftBreak => {
                if let Some((_, ref mut code)) = in_code_block {
                    code.push('\n');
                } else {
                    push_run(&mut runs, " ".into(), bold, italic, strike, false, link);
                }
            }
            Event::HardBreak => {
                if let Some((_, ref mut code)) = in_code_block {
                    code.push('\n');
                } else {
                    push_run(&mut runs, "\n".into(), bold, italic, strike, false, link);
                }
            }
            Event::Rule => blocks.push(Block::Rule),
            _ => {}
        }
    }
    if !runs.is_empty() {
        blocks.push(Block::Paragraph { runs, quote_depth });
    }
    blocks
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
        let format = TextFormat {
            font_id: FontId::new(
                if run.code { font_size * 0.9 } else { font_size },
                if run.code {
                    FontFamily::Monospace
                } else {
                    FontFamily::Proportional
                },
            ),
            color: if run.code {
                pal.yellow
            } else if run.link {
                pal.accent
            } else if run.bold || force_bold {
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
            underline: if run.link {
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

fn render_block(ui: &mut Ui, idx: usize, block: &Block, base: f32, pal: &CodePalette) {
    match block {
        Block::Heading { level, runs } => {
            let scale = match level {
                1 => 1.65,
                2 => 1.38,
                3 => 1.18,
                4 => 1.06,
                _ => 1.0,
            };
            if idx > 0 {
                ui.add_space(if *level <= 2 { 10.0 } else { 5.0 });
            }
            let color = if *level == 1 { pal.accent } else { pal.text };
            let job = build_layout_job(runs, base * scale, color, true, pal);
            ui.add(egui::Label::new(job).selectable(true).wrap());
            if *level <= 2 {
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 1.0),
                    egui::Sense::hover(),
                );
                ui.painter().rect_filled(rect, 0.0, pal.surface_dim);
            }
        }
        Block::Paragraph { runs, quote_depth } => {
            if *quote_depth > 0 {
                let indent = (*quote_depth as f32) * 10.0;
                Frame::NONE
                    .fill(pal.panel_bg)
                    .inner_margin(Margin {
                        left: (indent as i8).saturating_add(10),
                        right: 12,
                        top: 6,
                        bottom: 6,
                    })
                    .stroke(Stroke::new(1.0, pal.surface_dim))
                    .corner_radius(2.0)
                    .show(ui, |ui| {
                        let job = build_layout_job(runs, base, pal.subtext0, false, pal);
                        ui.add(egui::Label::new(job).selectable(true).wrap());
                    });
            } else {
                let job = build_layout_job(runs, base, pal.subtext0, false, pal);
                ui.add(egui::Label::new(job).selectable(true).wrap());
            }
        }
        Block::ListItem {
            depth,
            bullet,
            runs,
        } => {
            ui.horizontal_top(|ui| {
                ui.add_space((*depth as f32) * 16.0 + 4.0);
                ui.label(RichText::new(bullet).size(base).color(pal.accent));
                let job = build_layout_job(runs, base, pal.subtext0, false, pal);
                ui.add(egui::Label::new(job).selectable(true).wrap());
            });
        }
        Block::CodeBlock { lang, code } => {
            Frame::NONE
                .fill(pal.panel_bg)
                .stroke(Stroke::new(1.0, pal.surface_dim))
                .corner_radius(2.0)
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if !lang.is_empty() {
                            ui.label(
                                RichText::new(lang)
                                    .font(FontId::monospace(base * 0.8))
                                    .color(pal.overlay0),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if flat_button(ui, "copy", false, true, pal).clicked() {
                                ui.ctx().copy_text(code.clone());
                            }
                        });
                    });
                    ui.add_space(4.0);
                    let mut job = LayoutJob::default();
                    let font = FontId::monospace(base * 0.9);
                    let highlighted = highlight_text_by_extension(lang, code);
                    for (line_idx, segs) in highlighted.iter().enumerate() {
                        if line_idx > 0 {
                            job.append("\n", 0.0, TextFormat::simple(font.clone(), pal.text));
                        }
                        for (seg, rgb) in segs {
                            let color = if *rgb == [204, 204, 204] {
                                pal.text
                            } else {
                                Color32::from_rgb(rgb[0], rgb[1], rgb[2])
                            };
                            job.append(seg, 0.0, TextFormat::simple(font.clone(), color));
                        }
                    }
                    egui::ScrollArea::horizontal()
                        .id_salt(("md-code", idx))
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(job).selectable(true).extend());
                        });
                });
        }
        Block::Table { headers, rows } => {
            Frame::NONE
                .fill(pal.panel_bg)
                .stroke(Stroke::new(1.0, pal.surface_dim))
                .corner_radius(2.0)
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt(("md-table", idx))
                        .show(ui, |ui| {
                            egui::Grid::new(("md-table-grid", idx))
                                .striped(true)
                                .spacing([16.0, 6.0])
                                .show(ui, |ui| {
                                    if !headers.is_empty() {
                                        for cell in headers {
                                            let job = build_layout_job(
                                                cell,
                                                base * 0.95,
                                                pal.text,
                                                true,
                                                pal,
                                            );
                                            ui.add(egui::Label::new(job).selectable(true).wrap());
                                        }
                                        ui.end_row();
                                    }
                                    for row in rows {
                                        for cell in row {
                                            let job = build_layout_job(
                                                cell,
                                                base * 0.95,
                                                pal.subtext0,
                                                false,
                                                pal,
                                            );
                                            ui.add(egui::Label::new(job).selectable(true).wrap());
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                });
        }
        Block::Rule => {
            ui.add_space(4.0);
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 0.0, pal.surface_dim);
            ui.add_space(4.0);
        }
    }
}
