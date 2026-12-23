//! Parse forward in short batches. Preserve multiline grammar state at block boundaries.
use ratatui::style::Color;
use std::{
    path::Path,
    sync::LazyLock,
    time::{Duration, Instant},
};
use syntect::{
    easy::HighlightLines,
    highlighting::{Color as Rgb, HighlightState, StyleModifier, Theme, ThemeItem},
    parsing::{ParseState, SyntaxDefinition, SyntaxSet},
};

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_nonewlines);
static TOML: LazyLock<SyntaxSet> = LazyLock::new(|| {
    let mut builder = syntect::parsing::SyntaxSetBuilder::new();
    builder.add(
        SyntaxDefinition::load_from_str(include_str!("toml.sublime-syntax"), false, None)
            .expect("bundled TOML grammar"),
    );
    builder.build()
});
static THEME: LazyLock<Theme> = LazyLock::new(|| {
    let mut theme = Theme::default();
    theme.settings.foreground = Some(Rgb {
        r: 204,
        g: 204,
        b: 204,
        a: 255,
    });
    let rules: Vec<(&str, &str)> =
        serde_json::from_str(include_str!("dark-modern.json")).expect("bundled Dark Modern colors");
    for (selector, hex) in rules {
        let Ok(rgb) = u32::from_str_radix(hex.trim_start_matches('#'), 16) else {
            continue;
        };
        let foreground = Rgb {
            r: (rgb >> 16) as u8,
            g: (rgb >> 8) as u8,
            b: rgb as u8,
            a: 255,
        };
        for name in selector.split(',') {
            if let Ok(scope) = name.trim().parse() {
                theme.scopes.push(ThemeItem {
                    scope,
                    style: StyleModifier {
                        foreground: Some(foreground),
                        ..Default::default()
                    },
                });
            }
        }
    }
    theme
});

pub fn warm_up() {
    let _ = &*SYNTAXES;
    let _ = &*TOML;
    let _ = &*THEME;
}

const BLOCK: usize = 64;
#[derive(Default)]
pub struct Colors {
    spans: Vec<Vec<(usize, Color)>>,
    checkpoints: Vec<(HighlightState, ParseState)>,
    parser: Option<HighlightLines<'static>>,
    pub pending: bool,
}

impl Colors {
    pub fn invalidate(&mut self, row: usize) {
        if row >= self.spans.len() {
            return;
        }
        let block = row / BLOCK;
        self.spans.truncate(block * BLOCK);
        self.checkpoints.truncate(block);
        self.parser = self
            .checkpoints
            .last()
            .cloned()
            .map(|(h, p)| HighlightLines::from_state(&THEME, h, p));
    }

    pub fn advance(&mut self, path: &Path, lines: &[String], end: usize) {
        let end = end.min(lines.len());
        self.pending = false;
        if self.spans.len() >= end {
            return;
        }
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        let ext = if ext.eq_ignore_ascii_case("docx") {
            "md"
        } else {
            ext
        };
        let set = if ext == "toml" { &*TOML } else { &*SYNTAXES };
        let Some(syntax) = set.find_syntax_by_extension(ext) else {
            return;
        };
        let mut parser = self
            .parser
            .take()
            .unwrap_or_else(|| HighlightLines::new(syntax, &THEME));
        let start = Instant::now();
        for line in &lines[self.spans.len()..end] {
            let mut offset = 0;
            let mut spans = Vec::new();
            // Keep minified or generated lines from monopolizing the input loop.
            if line.len() <= 16 * 1024 {
                if let Ok(parts) = parser.highlight_line(line, set) {
                    for (style, text) in parts {
                        offset += text.len();
                        let c = style.foreground;
                        spans.push((offset, Color::Rgb(c.r, c.g, c.b)));
                    }
                }
            }
            self.spans.push(spans);
            if self.spans.len().is_multiple_of(BLOCK) {
                let (h, p) = parser.state();
                self.checkpoints.push((h.clone(), p.clone()));
                parser = HighlightLines::from_state(&THEME, h, p);
            }
            if start.elapsed() >= Duration::from_millis(4) {
                break;
            }
        }
        self.parser = Some(parser);
        self.pending = self.spans.len() < end;
    }
    pub fn line(&self, row: usize) -> &[(usize, Color)] {
        self.spans.get(row).map_or(&[], Vec::as_slice)
    }
}

/// A highlighted span for native GUI rendering: text, RGB color, bold, italic.
#[cfg(all(target_os = "linux", feature = "gui"))]
#[derive(Clone, Debug)]
pub(crate) struct StyledSegment {
    pub(crate) text: String,
    pub(crate) rgb: [u8; 3],
    pub(crate) bold: bool,
    pub(crate) italic: bool,
}

#[cfg(all(target_os = "linux", feature = "gui"))]
static GUI_THEME: LazyLock<Theme> = LazyLock::new(|| {
    use syntect::highlighting::FontStyle;
    let mut theme = Theme::default();
    // VS Code Dark Modern / Dark+ syntax theme with complete scope coverage
    // across Markdown, Rust, Python, JS/TS, JSON, YAML, TOML, Shell, C/C++, HTML, CSS.
    theme.settings.foreground = Some(Rgb {
        r: 212,
        g: 212,
        b: 212,
        a: 255,
    });
    let rules: &[(&str, &str, Option<FontStyle>)] = &[
        // Comments
        (
            "comment, punctuation.definition.comment",
            "#6A9955",
            Some(FontStyle::ITALIC),
        ),
        // Strings & escapes
        (
            "string, string.quoted, string.template, string.interpolated, string.unquoted.plain, string.value, meta.embedded.assembly",
            "#CE9178",
            None,
        ),
        ("constant.character.escape", "#D7BA7D", None),
        ("string.regexp, constant.regexp", "#D16969", None),
        // Numbers & numeric units
        (
            "constant.numeric, keyword.other.unit",
            "#B5CEA8",
            None,
        ),
        // Language constants (true, false, null, None) & storage/type declarations (fn, def, let, class, struct)
        (
            "constant.language, constant.character, storage, storage.type, storage.modifier, keyword, keyword.other, keyword.operator.logical, keyword.operator.wordlike, keyword.operator.new, keyword.operator.expression, keyword.operator.cast, keyword.operator.sizeof, keyword.operator.alignof, keyword.operator.instanceof, variable.language, entity.name.tag, meta.preprocessor, entity.name.function.preprocessor",
            "#569CD6",
            None,
        ),
        // Control-flow keywords (if, else, for, while, return, match, import, from, async, await, try, except)
        (
            "keyword.control, keyword.other.using, keyword.other.directive.using, keyword.other.import, keyword.control.import",
            "#C586C0",
            None,
        ),
        // Operators & punctuation
        ("keyword.operator, punctuation.accessor", "#D4D4D4", None),
        // Functions, methods, macros
        (
            "entity.name.function, support.function, meta.function-call, variable.function, support.macro, entity.name.macro, entity.name.operator.custom-literal",
            "#DCDCAA",
            None,
        ),
        // Types, classes, structs, enums, traits, interfaces, namespaces
        (
            "entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, entity.name.trait, entity.name.interface, entity.name.namespace, support.type, support.class, entity.other.inherited-class, meta.type.cast.expr, meta.type.new.expr",
            "#4EC9B0",
            None,
        ),
        // Variables, parameters, JSON/YAML/TOML/dict keys, HTML attributes, properties
        (
            "variable, variable.parameter, meta.definition.variable.name, support.variable, entity.name.variable, support.type.property-name, meta.object-literal.key, entity.name.tag.yaml, entity.other.attribute-name, meta.structure.dictionary.key, variable.other.property, variable.other.member, meta.mapping.key",
            "#9CDCFE",
            None,
        ),
        // Constants & enum members
        (
            "variable.other.constant, variable.other.enummember, constant.other",
            "#4FC1FF",
            None,
        ),
        // CSS selectors & tags / decorators / annotations
        (
            "entity.name.tag.css, entity.other.attribute-name.class.css, entity.other.attribute-name.id.css, meta.annotation, meta.decorator, punctuation.definition.annotation",
            "#D7BA7D",
            None,
        ),
        // Invalid / errors
        ("invalid, invalid.illegal", "#F44747", None),
        // Diff
        ("markup.inserted, meta.diff.header.to-file", "#B5CEA8", None),
        ("markup.deleted, meta.diff.header.from-file", "#CE9178", None),
        ("markup.changed, meta.diff.header, meta.diff.range", "#569CD6", None),
        // Markdown source highlighting (VS Code Dark+)
        (
            "markup.heading, entity.name.section.markdown, punctuation.definition.heading.markdown",
            "#569CD6",
            Some(FontStyle::BOLD),
        ),
        (
            "markup.bold, punctuation.definition.bold.markdown",
            "#569CD6",
            Some(FontStyle::BOLD),
        ),
        (
            "markup.italic, punctuation.definition.italic.markdown",
            "#C586C0",
            Some(FontStyle::ITALIC),
        ),
        ("markup.strikethrough", "#808080", None),
        (
            "markup.raw, markup.inline.raw, markup.fenced_code, punctuation.definition.raw.markdown",
            "#CE9178",
            None,
        ),
        (
            "markup.underline.link, meta.link, string.other.link.title.markdown, string.other.link.description.markdown",
            "#9CDCFE",
            None,
        ),
        (
            "markup.quote, punctuation.definition.quote.begin.markdown",
            "#6A9955",
            Some(FontStyle::ITALIC),
        ),
        (
            "markup.list, punctuation.definition.list.begin.markdown, punctuation.definition.list_item.markdown",
            "#6796E6",
            None,
        ),
        ("meta.separator.markdown", "#808080", None),
    ];

    for &(selector, hex, font_style) in rules {
        let Ok(rgb) = u32::from_str_radix(hex.trim_start_matches('#'), 16) else {
            continue;
        };
        let foreground = Rgb {
            r: (rgb >> 16) as u8,
            g: (rgb >> 8) as u8,
            b: rgb as u8,
            a: 255,
        };
        for name in selector.split(',') {
            if let Ok(scope) = name.trim().parse() {
                theme.scopes.push(ThemeItem {
                    scope,
                    style: StyleModifier {
                        foreground: Some(foreground),
                        font_style,
                        ..Default::default()
                    },
                });
            }
        }
    }
    theme
});

#[cfg(all(target_os = "linux", feature = "gui"))]
fn canonical_syntax_ext<'a>(ext_or_name: &'a str) -> &'a str {
    let lower = ext_or_name.trim();
    if lower.eq_ignore_ascii_case("dockerfile") {
        return "sh";
    }
    if lower.eq_ignore_ascii_case("makefile") || lower.eq_ignore_ascii_case("justfile") {
        return "make";
    }
    if lower.eq_ignore_ascii_case("cargo.lock") {
        return "toml";
    }
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or(lower);
    match ext.to_ascii_lowercase().as_str() {
        "ts" | "tsx" | "mts" | "cts" | "jsx" | "mjs" | "cjs" => "js",
        "pyi" | "pyw" | "python" | "python3" => "py",
        "yml" => "yaml",
        "bash" | "zsh" | "fish" | "shell" | "env" | "bashrc" | "zshrc" | "profile" => "sh",
        "jsonc" | "jsonl" | "geojson" => "json",
        "mdx" | "mdown" | "mkd" | "markdown" | "docx" => "md",
        "h" | "hpp" | "hh" | "hxx" | "cc" | "cxx" | "cu" | "cuh" | "c++" => "cpp",
        "rust" | "wgsl" => "rs",
        "toml" => "toml",
        "text" | "txt" | "log" | "plain" => "",
        _ => ext,
    }
}

/// Highlights an entire text buffer for the given filename or language token,
/// returning styled segments (color + bold/italic) per line.
#[cfg(all(target_os = "linux", feature = "gui"))]
pub(crate) fn highlight_styled_lines(ext_or_name: &str, text: &str) -> Vec<Vec<StyledSegment>> {
    use syntect::highlighting::FontStyle;
    let mapped = canonical_syntax_ext(ext_or_name);
    let default_rgb = [212, 212, 212];
    let plain = || {
        text.split('\n')
            .map(|line| {
                vec![StyledSegment {
                    text: line.to_owned(),
                    rgb: default_rgb,
                    bold: false,
                    italic: false,
                }]
            })
            .collect()
    };
    if mapped.is_empty() {
        return plain();
    }
    let set = if mapped.eq_ignore_ascii_case("toml") {
        &*TOML
    } else {
        &*SYNTAXES
    };
    let Some(syntax) = set
        .find_syntax_by_extension(mapped)
        .or_else(|| set.find_syntax_by_token(mapped))
    else {
        return plain();
    };
    let mut parser = HighlightLines::new(syntax, &GUI_THEME);
    text.split('\n')
        .map(|line| {
            if line.len() > 16 * 1024 {
                return vec![StyledSegment {
                    text: line.to_owned(),
                    rgb: default_rgb,
                    bold: false,
                    italic: false,
                }];
            }
            match parser.highlight_line(line, set) {
                Ok(parts) if !parts.is_empty() => parts
                    .into_iter()
                    .map(|(style, seg)| {
                        let c = style.foreground;
                        StyledSegment {
                            text: seg.to_owned(),
                            rgb: [c.r, c.g, c.b],
                            bold: style.font_style.contains(FontStyle::BOLD),
                            italic: style.font_style.contains(FontStyle::ITALIC),
                        }
                    })
                    .collect(),
                _ => vec![StyledSegment {
                    text: line.to_owned(),
                    rgb: default_rgb,
                    bold: false,
                    italic: false,
                }],
            }
        })
        .collect()
}
