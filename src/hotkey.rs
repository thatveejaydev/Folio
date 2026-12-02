//! Global hotkey text ("Alt+Space", "Ctrl+Shift+F") <-> Windows modifier bits and virtual keys.

use crate::tray::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};

pub const DEFAULT: &str = "Alt+Space";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: u32,
    pub vk: u32,
}

const NAMED_KEYS: &[(&str, u32)] = &[
    ("Space", 0x20),
    ("Enter", 0x0d),
    ("Tab", 0x09),
    ("Esc", 0x1b),
    ("Insert", 0x2d),
    ("Delete", 0x2e),
    ("Home", 0x24),
    ("End", 0x23),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("`", 0xc0),
    ("-", 0xbd),
    ("=", 0xbb),
    (";", 0xba),
    ("'", 0xde),
    (",", 0xbc),
    (".", 0xbe),
    ("/", 0xbf),
    ("\\", 0xdc),
    ("[", 0xdb),
    ("]", 0xdd),
];

fn key_from_name(name: &str) -> Option<u32> {
    if let Some((_, vk)) = NAMED_KEYS.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
        return Some(*vk);
    }
    let upper = name.to_ascii_uppercase();
    if upper.len() == 1 {
        let c = upper.as_bytes()[0];
        if c.is_ascii_alphanumeric() {
            return Some(c as u32);
        }
    }
    if let Some(n) = upper.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(0x70 + n - 1);
        }
    }
    None
}

fn key_name(vk: u32) -> Option<String> {
    if let Some((n, _)) = NAMED_KEYS.iter().find(|(_, v)| *v == vk) {
        return Some((*n).to_string());
    }
    match vk {
        0x30..=0x39 | 0x41..=0x5a => Some((vk as u8 as char).to_string()),
        0x70..=0x87 => Some(format!("F{}", vk - 0x70 + 1)),
        _ => None,
    }
}

impl Hotkey {
    /// Parses "Alt+Space"-style text (case-insensitive, `+` separated). A modifier is
    /// required unless the key is F1–F24, so typing can't be swallowed system-wide.
    pub fn parse(text: &str) -> Result<Hotkey, String> {
        let mut modifiers = 0;
        let mut vk = None;
        for part in text.split('+').map(str::trim) {
            if part.is_empty() {
                return Err("Use a form like Alt+Space or Ctrl+Shift+F.".into());
            }
            match part.to_ascii_lowercase().as_str() {
                "alt" => modifiers |= MOD_ALT,
                "ctrl" | "control" => modifiers |= MOD_CONTROL,
                "shift" => modifiers |= MOD_SHIFT,
                "win" | "windows" | "super" => modifiers |= MOD_WIN,
                _ if vk.is_some() => return Err(format!("\"{text}\" has more than one key.")),
                _ => vk = Some(key_from_name(part).ok_or_else(|| format!("\"{part}\" isn't a key Ferrule knows."))?),
            }
        }
        let vk = vk.ok_or("Add a key after the modifiers, like Alt+Space.")?;
        let function_key = (0x70..=0x87).contains(&vk);
        if modifiers == 0 && !function_key {
            return Err("Add Alt, Ctrl, Shift or Win so normal typing isn't captured.".into());
        }
        if modifiers == MOD_SHIFT && !function_key {
            return Err("Shift alone would capture capital letters; add Alt, Ctrl or Win.".into());
        }
        Ok(Hotkey { modifiers, vk })
    }

    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers & MOD_CONTROL != 0 {
            parts.push("Ctrl".to_string());
        }
        if self.modifiers & MOD_ALT != 0 {
            parts.push("Alt".to_string());
        }
        if self.modifiers & MOD_SHIFT != 0 {
            parts.push("Shift".to_string());
        }
        if self.modifiers & MOD_WIN != 0 {
            parts.push("Win".to_string());
        }
        parts.push(key_name(self.vk).unwrap_or_else(|| format!("Key {:#x}", self.vk)));
        parts.join("+")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats() {
        let k = Hotkey::parse("alt + space").unwrap();
        assert_eq!(k, Hotkey { modifiers: MOD_ALT, vk: 0x20 });
        assert_eq!(k.label(), "Alt+Space");
        assert_eq!(Hotkey::parse(DEFAULT).unwrap(), k);
        assert_eq!(Hotkey::parse("Shift+Ctrl+f").unwrap().label(), "Ctrl+Shift+F");
        assert_eq!(Hotkey::parse("Win+`").unwrap().label(), "Win+`");
        assert_eq!(Hotkey::parse("F13").unwrap().label(), "F13");
    }

    #[test]
    fn rejects_unsafe_or_malformed() {
        assert!(Hotkey::parse("Space").is_err(), "no modifier");
        assert!(Hotkey::parse("Shift+A").is_err());
        assert!(Hotkey::parse("Alt+").is_err());
        assert!(Hotkey::parse("Alt").is_err());
        assert!(Hotkey::parse("Alt+A+B").is_err());
        assert!(Hotkey::parse("Alt+Banana").is_err());
    }
}
