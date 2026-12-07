//! Window key and mouse events → the bytes a kitty-protocol terminal sends.
//!
//! The client asks its host for the kitty keyboard protocol with
//! disambiguation, event types and alternate keys (and sometimes "report all
//! keys"). herdrapp answers as that host, so the client's existing input
//! parsing sees exactly what it sees from kitty or Ghostty.

use winit::event::{ElementState, KeyEvent};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

pub(crate) const EVENT_TYPES: u32 = 2;
pub(crate) const ALTERNATE_KEYS: u32 = 4;
pub(crate) const ALL_KEYS: u32 = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Press,
    Repeat,
    Release,
}

fn modifier_bits(mods: ModifiersState) -> u32 {
    let mut bits = 0;
    if mods.shift_key() {
        bits |= 1;
    }
    if mods.alt_key() {
        bits |= 2;
    }
    if mods.control_key() {
        bits |= 4;
    }
    if mods.super_key() {
        bits |= 8;
    }
    bits
}

/// A functional key: its kitty number and final byte.
fn functional(key: &Key, physical: PhysicalKey) -> Option<(u32, char)> {
    let Key::Named(named) = key else {
        return match physical {
            PhysicalKey::Code(KeyCode::NumpadEnter) => Some((13, 'u')),
            _ => None,
        };
    };
    Some(match named {
        NamedKey::Escape => (27, 'u'),
        NamedKey::Enter => (13, 'u'),
        NamedKey::Tab => (9, 'u'),
        NamedKey::Backspace => (127, 'u'),
        NamedKey::Insert => (2, '~'),
        NamedKey::Delete => (3, '~'),
        NamedKey::ArrowLeft => (1, 'D'),
        NamedKey::ArrowRight => (1, 'C'),
        NamedKey::ArrowUp => (1, 'A'),
        NamedKey::ArrowDown => (1, 'B'),
        NamedKey::PageUp => (5, '~'),
        NamedKey::PageDown => (6, '~'),
        NamedKey::Home => (1, 'H'),
        NamedKey::End => (1, 'F'),
        NamedKey::F1 => (1, 'P'),
        NamedKey::F2 => (1, 'Q'),
        NamedKey::F3 => (13, '~'),
        NamedKey::F4 => (1, 'S'),
        NamedKey::F5 => (15, '~'),
        NamedKey::F6 => (17, '~'),
        NamedKey::F7 => (18, '~'),
        NamedKey::F8 => (19, '~'),
        NamedKey::F9 => (20, '~'),
        NamedKey::F10 => (21, '~'),
        NamedKey::F11 => (23, '~'),
        NamedKey::F12 => (24, '~'),
        NamedKey::CapsLock => (57358, 'u'),
        NamedKey::ScrollLock => (57359, 'u'),
        NamedKey::NumLock => (57360, 'u'),
        NamedKey::PrintScreen => (57361, 'u'),
        NamedKey::Pause => (57362, 'u'),
        NamedKey::ContextMenu => (57363, 'u'),
        NamedKey::Space => (32, 'u'),
        NamedKey::Shift => (
            if physical == PhysicalKey::Code(KeyCode::ShiftRight) {
                57447
            } else {
                57441
            },
            'u',
        ),
        NamedKey::Control => (
            if physical == PhysicalKey::Code(KeyCode::ControlRight) {
                57448
            } else {
                57442
            },
            'u',
        ),
        NamedKey::Alt => (
            if physical == PhysicalKey::Code(KeyCode::AltRight) {
                57449
            } else {
                57443
            },
            'u',
        ),
        NamedKey::Super | NamedKey::Meta => (
            if physical == PhysicalKey::Code(KeyCode::SuperRight) {
                57450
            } else {
                57444
            },
            'u',
        ),
        _ => return None,
    })
}

fn is_modifier_key(key: &Key) -> bool {
    matches!(
        key,
        Key::Named(
            NamedKey::Shift | NamedKey::Control | NamedKey::Alt | NamedKey::Super | NamedKey::Meta
        )
    )
}

fn csi(number: u32, alternate: Option<u32>, mods: u32, kind: Kind, final_byte: char) -> Vec<u8> {
    let mut out = format!("\x1b[{number}");
    if let Some(alternate) = alternate {
        out.push_str(&format!(":{alternate}"));
    }
    let event = match kind {
        Kind::Press => None,
        Kind::Repeat => Some(2),
        Kind::Release => Some(3),
    };
    if mods != 0 || event.is_some() {
        out.push_str(&format!(";{}", mods + 1));
        if let Some(event) = event {
            out.push_str(&format!(":{event}"));
        }
    }
    out.push(final_byte);
    out.into_bytes()
}

/// Legacy (CSI letter) form when the number is 1 and nothing else is said.
fn functional_sequence(number: u32, final_byte: char, mods: u32, kind: Kind) -> Vec<u8> {
    if final_byte != 'u' && final_byte != '~' && mods == 0 && kind == Kind::Press {
        return format!("\x1b[{final_byte}").into_bytes();
    }
    csi(number, None, mods, kind, final_byte)
}

pub(crate) fn encode_key(event: &KeyEvent, mods: ModifiersState, flags: u32) -> Option<Vec<u8>> {
    let kind = match (event.state, event.repeat) {
        (ElementState::Released, _) => Kind::Release,
        (ElementState::Pressed, true) => Kind::Repeat,
        (ElementState::Pressed, false) => Kind::Press,
    };
    if kind == Kind::Release && flags & EVENT_TYPES == 0 {
        return None;
    }
    let all_keys = flags & ALL_KEYS != 0;
    let mod_bits = modifier_bits(mods);
    let key = &event.logical_key;
    if matches!(key, Key::Dead(_)) {
        return None;
    }
    if is_modifier_key(key) {
        if !all_keys {
            return None;
        }
        let (number, _) = functional(key, event.physical_key)?;
        return Some(csi(number, None, mod_bits, kind, 'u'));
    }
    let text = event.text.as_ref().map(|text| text.as_str()).unwrap_or("");
    let plain_text = !text.is_empty() && !text.chars().any(char::is_control) && mod_bits & !1 == 0;

    if let Some((number, final_byte)) = functional(key, event.physical_key) {
        if number == 32 {
            // Space behaves as a text key.
            if plain_text && !all_keys {
                return (kind != Kind::Release).then(|| b" ".to_vec());
            }
            return Some(csi(32, None, mod_bits, kind, 'u'));
        }
        if !all_keys && mod_bits == 0 {
            let legacy: Option<&[u8]> = match number {
                13 if final_byte == 'u' => Some(b"\r"),
                9 => Some(b"\t"),
                127 => Some(b"\x7f"),
                _ => None,
            };
            if let Some(legacy) = legacy {
                return (kind != Kind::Release).then(|| legacy.to_vec());
            }
        }
        return Some(functional_sequence(number, final_byte, mod_bits, kind));
    }

    // Text keys: plain text unless a modifier changes their meaning.
    if plain_text && !all_keys {
        return (kind != Kind::Release).then(|| text.as_bytes().to_vec());
    }
    let base = match event.key_without_modifiers() {
        Key::Character(chars) => chars.chars().next()?,
        _ => text.chars().next()?,
    };
    let base = base.to_lowercase().next().unwrap_or(base);
    let shifted = (flags & ALTERNATE_KEYS != 0 && mods.shift_key())
        .then(|| text.chars().next())
        .flatten()
        .filter(|shifted| *shifted != base && !shifted.is_control())
        .map(u32::from);
    if !all_keys && mod_bits & !1 == 0 && text.is_empty() {
        return None;
    }
    Some(csi(u32::from(base), shifted, mod_bits, kind, 'u'))
}

/// SGR mouse report. `button` follows xterm numbering (0 left, 1 middle,
/// 2 right, 64/65 wheel, +32 motion); `col`/`row` are zero-based cells.
pub(crate) fn encode_mouse(
    button: u32,
    col: u16,
    row: u16,
    mods: ModifiersState,
    release: bool,
) -> Vec<u8> {
    let mut code = button;
    if mods.shift_key() {
        code |= 4;
    }
    if mods.alt_key() {
        code |= 8;
    }
    if mods.control_key() {
        code |= 16;
    }
    format!(
        "\x1b[<{code};{};{}{}",
        u32::from(col) + 1,
        u32::from(row) + 1,
        if release { 'm' } else { 'M' }
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csi_u_carries_modifiers_alternates_and_event_types() {
        assert_eq!(csi(97, None, 4, Kind::Press, 'u'), b"\x1b[97;5u");
        assert_eq!(csi(97, Some(65), 5, Kind::Press, 'u'), b"\x1b[97:65;6u");
        assert_eq!(csi(27, None, 0, Kind::Press, 'u'), b"\x1b[27u");
        assert_eq!(csi(27, None, 0, Kind::Release, 'u'), b"\x1b[27;1:3u");
        assert_eq!(functional_sequence(1, 'A', 0, Kind::Press), b"\x1b[A");
        assert_eq!(functional_sequence(1, 'A', 4, Kind::Press), b"\x1b[1;5A");
        assert_eq!(functional_sequence(1, 'A', 0, Kind::Repeat), b"\x1b[1;1:2A");
        assert_eq!(functional_sequence(5, '~', 0, Kind::Press), b"\x1b[5~");
    }

    #[test]
    fn mouse_reports_are_sgr_and_one_based() {
        assert_eq!(
            encode_mouse(0, 0, 0, ModifiersState::empty(), false),
            b"\x1b[<0;1;1M"
        );
        assert_eq!(
            encode_mouse(64, 9, 4, ModifiersState::CONTROL, false),
            b"\x1b[<80;10;5M"
        );
        assert_eq!(
            encode_mouse(2, 3, 2, ModifiersState::empty(), true),
            b"\x1b[<2;4;3m"
        );
    }
}
