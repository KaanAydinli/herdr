//! The terminal look herdrapp copies from the Herdr Victus window: the Ptyxis
//! profile's font and palette, read the same way `app.py` reads them.

use std::process::Command;

pub(crate) type Rgb = [u8; 3];

#[derive(Clone, Debug)]
pub(crate) struct Theme {
    pub(crate) font_family: String,
    /// Font size in points before the window's zoom.
    pub(crate) font_points: f32,
    pub(crate) foreground: Rgb,
    pub(crate) background: Rgb,
    pub(crate) cursor: Rgb,
    pub(crate) palette: [Rgb; 16],
    pub(crate) bold_is_bright: bool,
    pub(crate) dark: bool,
}

/// The "VS Code" dark palette the Victus window uses, for when Ptyxis is absent.
const VS_CODE_DARK: [Rgb; 16] = [
    [0x6A, 0x78, 0x7A],
    [0xE9, 0x65, 0x3B],
    [0x39, 0xE9, 0xA8],
    [0xE5, 0xB6, 0x84],
    [0x44, 0xAA, 0xE6],
    [0xE1, 0x75, 0x99],
    [0x3D, 0xD5, 0xE7],
    [0xC3, 0xDD, 0xE1],
    [0x59, 0x84, 0x89],
    [0xE6, 0x50, 0x29],
    [0x00, 0xFF, 0x9A],
    [0xE8, 0x94, 0x40],
    [0x00, 0x9A, 0xFB],
    [0xFF, 0x57, 0x8F],
    [0x5F, 0xFF, 0xFF],
    [0xD9, 0xFB, 0xFF],
];

impl Default for Theme {
    fn default() -> Self {
        Self {
            font_family: "Ubuntu Sans Mono".into(),
            font_points: 11.0,
            foreground: [0xCC, 0xCC, 0xCC],
            background: [0x1E, 0x1E, 0x1E],
            cursor: [0xCC, 0xCC, 0xCC],
            palette: VS_CODE_DARK,
            bold_is_bright: false,
            dark: true,
        }
    }
}

fn gsettings(schema: &str, key: &str) -> Option<String> {
    let output = Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn unquote(value: &str) -> String {
    value.trim().trim_matches('\'').to_owned()
}

/// "Ubuntu Sans Mono 11" → ("Ubuntu Sans Mono", 11.0)
fn parse_font(description: &str) -> Option<(String, f32)> {
    let (family, size) = description.trim().rsplit_once(' ')?;
    Some((family.trim().to_owned(), size.parse().ok()?))
}

fn parse_hex(value: &str) -> Option<Rgb> {
    let hex = value.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?])
}

fn read_palette_text(name: &str) -> Option<String> {
    let local = std::env::var_os("HOME").map(|home| {
        std::path::PathBuf::from(home)
            .join(".local/share/org.gnome.Ptyxis/palettes")
            .join(format!("{name}.palette"))
    });
    if let Some(text) = local.and_then(|path| std::fs::read_to_string(path).ok()) {
        return Some(text);
    }
    let output = Command::new("gresource")
        .args([
            "extract",
            "/usr/bin/ptyxis",
            &format!("/org/gnome/Ptyxis/palettes/{name}.palette"),
        ])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn apply_palette(theme: &mut Theme, text: &str, dark: bool) {
    let wanted = if dark { "[Dark]" } else { "[Light]" };
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line == wanted;
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Some(color) = parse_hex(value) else {
            continue;
        };
        match key.trim() {
            "Foreground" => theme.foreground = color,
            "Background" => theme.background = color,
            "Cursor" => theme.cursor = color,
            key => {
                if let Some(index) = key
                    .strip_prefix("Color")
                    .and_then(|index| index.parse::<usize>().ok())
                    .filter(|index| *index < 16)
                {
                    theme.palette[index] = color;
                }
            }
        }
    }
}

impl Theme {
    /// Reads the Ptyxis default profile, falling back to the Victus defaults.
    pub(crate) fn load() -> Self {
        let mut theme = Self::default();
        let use_system_font = gsettings("org.gnome.Ptyxis", "use-system-font")
            .map(|value| value == "true")
            .unwrap_or(true);
        let font = if use_system_font {
            gsettings("org.gnome.desktop.interface", "monospace-font-name")
        } else {
            gsettings("org.gnome.Ptyxis", "font-name")
        };
        if let Some((family, points)) = font.as_deref().map(unquote).and_then(|f| parse_font(&f)) {
            theme.font_family = family;
            theme.font_points = points;
        }
        let style = gsettings("org.gnome.Ptyxis", "interface-style").map(|s| unquote(&s));
        let scheme = gsettings("org.gnome.desktop.interface", "color-scheme").map(|s| unquote(&s));
        theme.dark = match style.as_deref() {
            Some("dark") => true,
            Some("light") => false,
            _ => scheme.as_deref() != Some("default") && scheme.as_deref() != Some("prefer-light"),
        };
        let Some(uuid) = gsettings("org.gnome.Ptyxis", "default-profile-uuid").map(|u| unquote(&u))
        else {
            return theme;
        };
        let profile = format!("org.gnome.Ptyxis.Profile:/org/gnome/Ptyxis/Profiles/{uuid}/");
        if let Some(value) = gsettings(&profile, "bold-is-bright") {
            theme.bold_is_bright = value == "true";
        }
        if let Some(name) = gsettings(&profile, "palette").map(|n| unquote(&n)) {
            if let Some(text) = read_palette_text(&name) {
                let dark = theme.dark;
                apply_palette(&mut theme, &text, dark);
            }
        }
        theme
    }

    /// The xterm 256-color table on top of this palette.
    pub(crate) fn indexed(&self, index: u8) -> Rgb {
        match index {
            0..=15 => self.palette[usize::from(index)],
            16..=231 => {
                let i = index - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                [level(i / 36), level((i / 6) % 6), level(i % 6)]
            }
            232..=255 => {
                let v = 8 + (index - 232) * 10;
                [v, v, v]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_font_descriptions_and_palettes() {
        assert_eq!(
            parse_font("Ubuntu Sans Mono 11"),
            Some(("Ubuntu Sans Mono".to_owned(), 11.0))
        );
        let mut theme = Theme::default();
        apply_palette(
            &mut theme,
            "[Light]\nBackground=#FFFFFF\n[Dark]\nBackground=#101010\nColor3=#010203\n",
            true,
        );
        assert_eq!(theme.background, [0x10, 0x10, 0x10]);
        assert_eq!(theme.palette[3], [1, 2, 3]);
        assert_eq!(theme.indexed(16), [0, 0, 0]);
        assert_eq!(theme.indexed(231), [255, 255, 255]);
        assert_eq!(theme.indexed(244), [128, 128, 128]);
    }
}
