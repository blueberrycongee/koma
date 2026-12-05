//! koma's preferences: one small file, parsed and written by hand.
//!
//! `~/.config/koma/config.toml` (or `$KOMA_CONFIG`) holds the handful of
//! settings a screenshot tool needs. The file is deliberately *not* read
//! through a serialization framework: koma's resident agent must stay in
//! its 10–15 MB budget, and a TOML key/value table this small does not
//! justify one. The parser is lenient in the same spirit as the product:
//! an unknown key is ignored, a bad value falls back to its default with a
//! warning, and a missing or unreadable file simply yields the defaults.
//! Nothing here can panic on user input.
//!
//! Writes are atomic (`tmp` + `rename`), so a crash or a full disk never
//! leaves a truncated config behind. A successful write also bumps the
//! tiny reload stamp next to the config ([`notify_reload`]), which the
//! agent polls to pick the new values up without a restart.
//!
//! This module is pure `std`: it builds and its tests run on every host,
//! which is also why the Carbon key codes are plain numbers here.

use std::{
    fmt,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// Environment variable that overrides the config file's path (tests, a
/// second profile, a portable install).
pub const CONFIG_ENV: &str = "KOMA_CONFIG";

/// The file next to the config that records a reload request.
pub const RELOAD_FILE: &str = "reload";

/// Carbon's modifier masks (`RegisterEventHotKey`): the values the agent
/// hands to the system and the settings window edits.
pub const MOD_CMD: u32 = 1 << 8;
pub const MOD_SHIFT: u32 = 1 << 9;
pub const MOD_OPTION: u32 = 1 << 11;
pub const MOD_CONTROL: u32 = 1 << 12;

/// Every modifier this config can hold.
pub const MOD_ALL: u32 = MOD_CONTROL | MOD_OPTION | MOD_SHIFT | MOD_CMD;

/// The real modifiers a global shortcut needs: Shift alone would take a
/// letter away from every app.
const MOD_REQUIRED: u32 = MOD_CONTROL | MOD_OPTION | MOD_CMD;

/// The default shortcut: ⌃⌘A, the one koma has always registered first
/// (WeChat's screenshot shortcut).
pub const DEFAULT_HOTKEY: Hotkey = Hotkey {
    key_code: 0x00, // ANSI A
    modifiers: MOD_CONTROL | MOD_CMD,
};

/// A global shortcut: a Carbon virtual key code and Carbon modifier
/// masks. Plain data so it can be compared, stored and handed to Carbon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hotkey {
    /// `kVK_*`: the physical key, not the character the layout produces.
    pub key_code: u32,
    /// [`MOD_*`] masks.
    pub modifiers: u32,
}

impl Hotkey {
    /// The four presets koma offers, in the order the agent used to fall
    /// back through them. The first is [`DEFAULT_HOTKEY`].
    pub const PRESETS: [Hotkey; 4] = [
        DEFAULT_HOTKEY,
        Hotkey {
            key_code: 0x00,
            modifiers: MOD_OPTION | MOD_CMD,
        },
        Hotkey {
            key_code: 0x00,
            modifiers: MOD_CONTROL | MOD_SHIFT,
        },
        Hotkey {
            key_code: 0x00,
            modifiers: MOD_CMD | MOD_SHIFT,
        },
    ];

    /// A shortcut of `key` (an ANSI letter or digit) with `modifiers`.
    pub const fn new(key_code: u32, modifiers: u32) -> Self {
        Self {
            key_code,
            modifiers: modifiers & MOD_ALL,
        }
    }

    /// Whether the shortcut has a modifier that keeps it from stealing
    /// ordinary typing.
    pub fn has_required_modifier(self) -> bool {
        self.modifiers & MOD_REQUIRED != 0
    }

    /// The shortcut built from a key name (`"A"`, `"5"`, `"F5"`,
    /// `"Space"`) and modifier masks.
    pub fn from_key_name(name: &str, modifiers: u32) -> Option<Self> {
        let hotkey = Self::new(key_code(name)?, modifiers);
        hotkey.has_required_modifier().then_some(hotkey)
    }

    /// The shortcut a DOM `KeyboardEvent.code` and modifier masks name:
    /// what the settings window's recorder receives.
    pub fn from_dom_code(code: &str, modifiers: u32) -> Option<Self> {
        let name = dom_code_name(code)?;
        let hotkey = Self::new(key_code(name)?, modifiers);
        hotkey.has_required_modifier().then_some(hotkey)
    }

    /// The key's canonical name (`"A"`, `"F5"`, `"Space"`), when it is one
    /// this config knows.
    pub fn key_name(self) -> Option<&'static str> {
        key_name(self.key_code)
    }

    /// The Carbon label macOS shows in menus and documentation: `⌃⌥⇧⌘`
    /// in Apple's order, then the key.
    pub fn label(self) -> String {
        let mut out = String::with_capacity(6);
        if self.modifiers & MOD_CONTROL != 0 {
            out.push('⌃');
        }
        if self.modifiers & MOD_OPTION != 0 {
            out.push('⌥');
        }
        if self.modifiers & MOD_SHIFT != 0 {
            out.push('⇧');
        }
        if self.modifiers & MOD_CMD != 0 {
            out.push('⌘');
        }
        out.push_str(key_glyph(self.key_code).unwrap_or("?"));
        out
    }
}

impl Default for Hotkey {
    fn default() -> Self {
        DEFAULT_HOTKEY
    }
}

impl fmt::Display for Hotkey {
    /// The canonical, editable spelling: `Ctrl+Opt+Shift+Cmd+A`, modifiers
    /// in that stable order so a round trip is byte-identical.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for (mask, name) in [
            (MOD_CONTROL, "Ctrl"),
            (MOD_OPTION, "Opt"),
            (MOD_SHIFT, "Shift"),
            (MOD_CMD, "Cmd"),
        ] {
            if self.modifiers & mask != 0 {
                if !first {
                    f.write_str("+")?;
                }
                first = false;
                f.write_str(name)?;
            }
        }
        if !first {
            f.write_str("+")?;
        }
        f.write_str(self.key_name().unwrap_or("?"))
    }
}

impl std::str::FromStr for Hotkey {
    type Err = HotkeyError;

    /// Parses a human spelling: `Ctrl+Cmd+A`, `cmd+shift+a`, `Opt-Cmd-K`,
    /// `⌃⌘A`. Modifier order is free; the key is one ANSI letter or digit,
    /// a function key, a named key (`Space`, `Return`, `Escape`, arrows)
    /// or punctuation named as on the web (`Minus`, `Semicolon`, ...).
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if text.is_empty() {
            return Err(HotkeyError("empty shortcut".to_owned()));
        }
        let mut modifiers = 0u32;
        let mut key: Option<String> = None;

        if text.contains('+') || text.contains('-') {
            for part in text.split(['+', '-']) {
                parse_hotkey_token(text, &mut modifiers, &mut key, part)?;
            }
        } else {
            // Apple's spelling has no separators: peel the modifier
            // glyphs, then the key's.
            let mut rest = text;
            while let Some(prefix) = rest.chars().next() {
                let Some(mask) = modifier_mask(&prefix.to_string()) else {
                    break;
                };
                modifiers |= mask;
                rest = &rest[prefix.len_utf8()..];
            }
            if rest.is_empty() {
                return Err(HotkeyError(format!("`{text}` names no key")));
            }
            parse_hotkey_token(text, &mut modifiers, &mut key, rest)?;
        }

        let key = key.ok_or_else(|| HotkeyError(format!("`{text}` names no key")))?;
        let hotkey = Self::new(
            key_code(&key).ok_or_else(|| HotkeyError(format!("unknown key `{key}`")))?,
            modifiers,
        );
        if !hotkey.has_required_modifier() {
            return Err(HotkeyError(format!(
                "`{text}` needs Ctrl, Opt or Cmd so it does not steal typing"
            )));
        }
        Ok(hotkey)
    }
}

/// One `+`-separated part of a shortcut: a modifier mask or the key.
fn parse_hotkey_token(
    text: &str,
    modifiers: &mut u32,
    key: &mut Option<String>,
    raw: &str,
) -> Result<(), HotkeyError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(HotkeyError(format!("`{text}` has an empty part")));
    }
    if let Some(mask) = modifier_mask(raw) {
        *modifiers |= mask;
        return Ok(());
    }
    if key.is_some() {
        return Err(HotkeyError(format!("`{text}` names more than one key")));
    }
    *key = Some(raw.to_owned());
    Ok(())
}

/// Why a shortcut string is not one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotkeyError(pub String);

impl fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HotkeyError {}

/// The modifier mask a spelling names, if it names one.
fn modifier_mask(name: &str) -> Option<u32> {
    Some(match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "⌃" => MOD_CONTROL,
        "opt" | "option" | "alt" | "⌥" => MOD_OPTION,
        "shift" | "⇧" => MOD_SHIFT,
        "cmd" | "command" | "meta" | "super" | "⌘" => MOD_CMD,
        _ => return None,
    })
}

/// The Mac key code of a key name, case-insensitively.
pub fn key_code(name: &str) -> Option<u32> {
    let name = name.trim();
    let lower = name.to_ascii_lowercase();
    Some(match lower.as_str() {
        // ANSI letters (the Mac's virtual key codes, not alphabetical).
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "9" => 0x19,
        "7" => 0x1A,
        "8" => 0x1C,
        "0" => 0x1D,
        "o" => 0x1F,
        "u" => 0x20,
        "i" => 0x22,
        "p" => 0x23,
        "l" => 0x25,
        "j" => 0x26,
        "k" => 0x28,
        "n" => 0x2D,
        "m" => 0x2E,
        // Named keys.
        "return" | "enter" | "⏎" => 0x24,
        "tab" | "⇥" => 0x30,
        "space" | "spacebar" | "␣" => 0x31,
        "escape" | "esc" | "⎋" => 0x35,
        "backspace" | "delete" | "⌫" => 0x33,
        "forwarddelete" | "fdel" | "⌦" => 0x75,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" | "pgup" => 0x74,
        "pagedown" | "pgdn" => 0x79,
        "left" | "arrowleft" | "←" => 0x7B,
        "right" | "arrowright" | "→" => 0x7C,
        "down" | "arrowdown" | "↓" => 0x7D,
        "up" | "arrowup" | "↑" => 0x7E,
        // Punctuation, named as the web's `KeyboardEvent.code` names it.
        "minus" => 0x1B,
        "equal" => 0x18,
        "bracketleft" => 0x21,
        "bracketright" => 0x1E,
        "backslash" => 0x2A,
        "semicolon" => 0x29,
        "quote" => 0x27,
        "comma" => 0x2B,
        "period" => 0x2F,
        "slash" => 0x2C,
        "backquote" => 0x32,
        // Function keys.
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        "f13" => 0x69,
        "f14" => 0x6B,
        "f15" => 0x71,
        "f16" => 0x6A,
        "f17" => 0x40,
        "f18" => 0x4F,
        "f19" => 0x50,
        "f20" => 0x5A,
        _ => return None,
    })
}

/// The canonical name of a Mac key code.
pub fn key_name(code: u32) -> Option<&'static str> {
    Some(match code {
        0x00 => "A",
        0x01 => "S",
        0x02 => "D",
        0x03 => "F",
        0x04 => "H",
        0x05 => "G",
        0x06 => "Z",
        0x07 => "X",
        0x08 => "C",
        0x09 => "V",
        0x0B => "B",
        0x0C => "Q",
        0x0D => "W",
        0x0E => "E",
        0x0F => "R",
        0x10 => "Y",
        0x11 => "T",
        0x12 => "1",
        0x13 => "2",
        0x14 => "3",
        0x15 => "4",
        0x16 => "6",
        0x17 => "5",
        0x18 => "Equal",
        0x19 => "9",
        0x1A => "7",
        0x1B => "Minus",
        0x1C => "8",
        0x1D => "0",
        0x1E => "BracketRight",
        0x1F => "O",
        0x20 => "U",
        0x21 => "BracketLeft",
        0x22 => "I",
        0x23 => "P",
        0x24 => "Return",
        0x25 => "L",
        0x26 => "J",
        0x27 => "Quote",
        0x28 => "K",
        0x29 => "Semicolon",
        0x2A => "Backslash",
        0x2B => "Comma",
        0x2C => "Slash",
        0x2D => "N",
        0x2E => "M",
        0x2F => "Period",
        0x30 => "Tab",
        0x31 => "Space",
        0x32 => "Backquote",
        0x33 => "Backspace",
        0x35 => "Escape",
        0x40 => "F17",
        0x4F => "F18",
        0x50 => "F19",
        0x5A => "F20",
        0x60 => "F5",
        0x61 => "F6",
        0x62 => "F7",
        0x63 => "F3",
        0x64 => "F8",
        0x65 => "F9",
        0x67 => "F11",
        0x69 => "F13",
        0x6A => "F16",
        0x6B => "F14",
        0x6D => "F10",
        0x6F => "F12",
        0x71 => "F15",
        0x73 => "Home",
        0x74 => "PageUp",
        0x75 => "ForwardDelete",
        0x76 => "F4",
        0x77 => "End",
        0x78 => "F2",
        0x79 => "PageDown",
        0x7A => "F1",
        0x7B => "Left",
        0x7C => "Right",
        0x7D => "Down",
        0x7E => "Up",
        _ => return None,
    })
}

/// The single glyph Apple's shortcut labels use for a key, if it has one.
fn key_glyph(code: u32) -> Option<&'static str> {
    Some(match code {
        0x24 => "⏎",
        0x30 => "⇥",
        0x31 => "␣",
        0x33 => "⌫",
        0x35 => "⎋",
        0x75 => "⌦",
        0x7B => "←",
        0x7C => "→",
        0x7D => "↓",
        0x7E => "↑",
        _ => return key_name(code),
    })
}

/// The key name a DOM `KeyboardEvent.code` names (`"KeyA"` → `"A"`).
fn dom_code_name(code: &str) -> Option<&'static str> {
    Some(match code {
        "KeyA" => "A",
        "KeyB" => "B",
        "KeyC" => "C",
        "KeyD" => "D",
        "KeyE" => "E",
        "KeyF" => "F",
        "KeyG" => "G",
        "KeyH" => "H",
        "KeyI" => "I",
        "KeyJ" => "J",
        "KeyK" => "K",
        "KeyL" => "L",
        "KeyM" => "M",
        "KeyN" => "N",
        "KeyO" => "O",
        "KeyP" => "P",
        "KeyQ" => "Q",
        "KeyR" => "R",
        "KeyS" => "S",
        "KeyT" => "T",
        "KeyU" => "U",
        "KeyV" => "V",
        "KeyW" => "W",
        "KeyX" => "X",
        "KeyY" => "Y",
        "KeyZ" => "Z",
        "Digit0" => "0",
        "Digit1" => "1",
        "Digit2" => "2",
        "Digit3" => "3",
        "Digit4" => "4",
        "Digit5" => "5",
        "Digit6" => "6",
        "Digit7" => "7",
        "Digit8" => "8",
        "Digit9" => "9",
        "Minus" => "Minus",
        "Equal" => "Equal",
        "BracketLeft" => "BracketLeft",
        "BracketRight" => "BracketRight",
        "Backslash" => "Backslash",
        "Semicolon" => "Semicolon",
        "Quote" => "Quote",
        "Comma" => "Comma",
        "Period" => "Period",
        "Slash" => "Slash",
        "Backquote" => "Backquote",
        "Space" => "Space",
        "Enter" => "Return",
        "NumpadEnter" => "Return",
        "Tab" => "Tab",
        "Escape" => "Escape",
        "Backspace" => "Backspace",
        "Delete" => "ForwardDelete",
        "ArrowLeft" => "Left",
        "ArrowRight" => "Right",
        "ArrowUp" => "Up",
        "ArrowDown" => "Down",
        "Home" => "Home",
        "End" => "End",
        "PageUp" => "PageUp",
        "PageDown" => "PageDown",
        "F1" => "F1",
        "F2" => "F2",
        "F3" => "F3",
        "F4" => "F4",
        "F5" => "F5",
        "F6" => "F6",
        "F7" => "F7",
        "F8" => "F8",
        "F9" => "F9",
        "F10" => "F10",
        "F11" => "F11",
        "F12" => "F12",
        "F13" => "F13",
        "F14" => "F14",
        "F15" => "F15",
        "F16" => "F16",
        "F17" => "F17",
        "F18" => "F18",
        "F19" => "F19",
        "F20" => "F20",
        _ => return None,
    })
}

/// The image format a capture is saved in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

impl ImageFormat {
    /// The spelling the config file and the settings window use.
    pub fn as_str(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpeg",
        }
    }

    /// The file extension a saved capture gets.
    pub fn extension(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
        }
    }

    /// The pasteboard/UTI type, for callers that hand a format to AppKit.
    pub fn uti(self) -> &'static str {
        match self {
            ImageFormat::Png => "public.png",
            ImageFormat::Jpeg => "public.jpeg",
        }
    }

    /// Parses `png`, `jpeg` or the common `jpg` alias, case-insensitively.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "png" => Some(ImageFormat::Png),
            "jpeg" | "jpg" => Some(ImageFormat::Jpeg),
            _ => None,
        }
    }
}

impl fmt::Display for ImageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Everything koma remembers between launches.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// The global screenshot shortcut.
    pub hotkey: Hotkey,
    /// Where "save" writes, before the user picks a file. `~` is expanded
    /// when a consumer calls [`Config::save_dir_path`].
    pub save_dir: PathBuf,
    /// The stem of a generated filename (`koma-20240101-120000.png`).
    pub file_prefix: String,
    /// PNG or JPEG.
    pub image_format: ImageFormat,
    /// JPEG quality, 1–100 (only meaningful for JPEG).
    pub jpeg_quality: u8,
    /// Where the AI/pin hand-off files go.
    pub temp_dir: PathBuf,
    /// The default annotation colour: an index into
    /// `annotations::PRESETS`, 0–5.
    pub default_color: u8,
    /// The default annotation weight: 0 thin, 1 medium, 2 thick.
    pub default_weight: u8,
    /// Whether the capture overlay shows its pixel magnifier.
    pub show_magnifier: bool,
    /// Whether koma starts when the user logs in (the LaunchAgent).
    pub launch_at_login: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: DEFAULT_HOTKEY,
            save_dir: home_dir()
                .map(|home| home.join("Desktop"))
                .unwrap_or_else(|| PathBuf::from("Desktop")),
            file_prefix: "koma".to_owned(),
            image_format: ImageFormat::Png,
            jpeg_quality: 90,
            temp_dir: PathBuf::from("/tmp/koma"),
            default_color: 0,
            default_weight: 1,
            show_magnifier: true,
            launch_at_login: false,
        }
    }
}

impl Config {
    /// Reads the config (or `$KOMA_CONFIG`); never fails: a missing,
    /// unreadable or damaged file yields the defaults, field by field.
    pub fn load() -> Self {
        Self::load_from(&config_path())
    }

    /// [`Config::load`] for an explicit path (tests, a second profile).
    pub fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                log::warn!(
                    "config: cannot read {}: {error}; using defaults",
                    path.display()
                );
                Self::default()
            }
        }
    }

    /// Parses the file's text. Unknown keys are ignored, wrong values fall
    /// back to their field's default, and a malformed line is skipped.
    pub fn parse(text: &str) -> Self {
        let mut config = Config::default();
        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            // TOML tables are not needed; accepting and skipping them keeps
            // hand-edited files from turning into a wall of warnings.
            if line.starts_with('[') {
                continue;
            }
            let Some((key, value)) = split_entry(line) else {
                log::warn!("config: line {} is not a key = value entry", number + 1);
                continue;
            };
            match key {
                "hotkey" => match value_str(&value) {
                    Some(text) => match text.parse::<Hotkey>() {
                        Ok(hotkey) => config.hotkey = hotkey,
                        Err(error) => log::warn!("config: hotkey: {error}; keeping default"),
                    },
                    None => log::warn!("config: hotkey needs a string"),
                },
                "save_dir" => match value_str(&value) {
                    Some(text) if !text.trim().is_empty() => config.save_dir = PathBuf::from(text),
                    Some(_) => log::warn!("config: save_dir is empty; keeping default"),
                    None => log::warn!("config: save_dir needs a string"),
                },
                "file_prefix" => match value_str(&value) {
                    Some(text) => config.file_prefix = text.to_owned(),
                    None => log::warn!("config: file_prefix needs a string"),
                },
                "image_format" => match value_str(&value).and_then(ImageFormat::parse) {
                    Some(format) => config.image_format = format,
                    None => log::warn!("config: image_format is not png or jpeg"),
                },
                "jpeg_quality" => match value_int(&value) {
                    Some(quality) if quality <= 0 => {
                        log::warn!("config: jpeg_quality is out of range; using 90")
                    }
                    Some(quality) => config.jpeg_quality = quality.min(100) as u8,
                    None => log::warn!("config: jpeg_quality needs an integer"),
                },
                "temp_dir" => match value_str(&value) {
                    Some(text) if !text.trim().is_empty() => config.temp_dir = PathBuf::from(text),
                    Some(_) => log::warn!("config: temp_dir is empty; keeping default"),
                    None => log::warn!("config: temp_dir needs a string"),
                },
                "default_color" => match value_int(&value) {
                    Some(index) => config.default_color = index.clamp(0, 5) as u8,
                    None => log::warn!("config: default_color needs an integer"),
                },
                "default_weight" => match value_int(&value) {
                    Some(index) => config.default_weight = index.clamp(0, 2) as u8,
                    None => log::warn!("config: default_weight needs an integer"),
                },
                "show_magnifier" => match value_bool(&value) {
                    Some(on) => config.show_magnifier = on,
                    None => log::warn!("config: show_magnifier needs true or false"),
                },
                "launch_at_login" => match value_bool(&value) {
                    Some(on) => config.launch_at_login = on,
                    None => log::warn!("config: launch_at_login needs true or false"),
                },
                other => log::debug!("config: ignoring unknown key `{other}`"),
            }
        }
        config.normalize();
        config
    }

    /// Clamps indices and quality, repairs an unusable prefix and empty
    /// directories, and keeps only Carbon's known modifier bits.
    pub fn normalize(&mut self) {
        self.hotkey.modifiers &= MOD_ALL;
        // A hand-edited file can carry an odd key code; the parser cannot
        // produce one, but the settings window never does either.
        self.default_color = self.default_color.min(5);
        self.default_weight = self.default_weight.min(2);
        self.jpeg_quality = match self.jpeg_quality {
            0 => 90,
            quality => quality.min(100),
        };
        self.file_prefix = sanitize_prefix(&self.file_prefix);
        if self.save_dir.as_os_str().is_empty() {
            self.save_dir = Config::default().save_dir;
        }
        if self.temp_dir.as_os_str().is_empty() {
            self.temp_dir = Config::default().temp_dir;
        }
    }

    /// The file this config lives in (or would be written to).
    pub fn path() -> PathBuf {
        config_path()
    }

    /// Writes the config atomically to the default path.
    pub fn save(&self) -> io::Result<()> {
        self.save_to(&config_path())
    }

    /// Writes the config atomically to `path`, creating its directory.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        atomic_write(path, self.to_toml().as_bytes())
    }

    /// The config file's text: stable order, one entry per line, quoted
    /// strings. Never fails and always parses back to an equal config
    /// (after [`Config::normalize`]).
    pub fn to_toml(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push_str("# koma preferences — edit by hand or with `koma --settings`.\n");
        out.push_str(
            "# Every value is optional; a missing or invalid one falls back to its default.\n\n",
        );
        out.push_str("hotkey = ");
        out.push_str(&quote(&self.hotkey.to_string()));
        out.push('\n');
        out.push_str("save_dir = ");
        out.push_str(&quote(&path_text(&self.save_dir)));
        out.push('\n');
        out.push_str("file_prefix = ");
        out.push_str(&quote(&self.file_prefix));
        out.push('\n');
        out.push_str("image_format = ");
        out.push_str(&quote(self.image_format.as_str()));
        out.push('\n');
        out.push_str(&format!("jpeg_quality = {}\n", self.jpeg_quality));
        out.push_str("temp_dir = ");
        out.push_str(&quote(&path_text(&self.temp_dir)));
        out.push('\n');
        out.push_str(&format!("default_color = {}\n", self.default_color));
        out.push_str(&format!("default_weight = {}\n", self.default_weight));
        out.push_str(&format!("show_magnifier = {}\n", self.show_magnifier));
        out.push_str(&format!("launch_at_login = {}\n", self.launch_at_login));
        out
    }

    /// [`Config::save_dir`] with a leading `~` expanded: the directory a
    /// capture writer should use.
    pub fn save_dir_path(&self) -> PathBuf {
        expand_tilde(&self.save_dir)
    }

    /// [`Config::temp_dir`] with a leading `~` expanded.
    pub fn temp_dir_path(&self) -> PathBuf {
        expand_tilde(&self.temp_dir)
    }
}

/// The config file's path: `$KOMA_CONFIG`, else `~/.config/koma/config.toml`.
pub fn config_path() -> PathBuf {
    resolve_config_path(
        std::env::var_os(CONFIG_ENV).as_deref(),
        home_dir().as_deref(),
    )
}

/// [`config_path`] from explicit inputs (the environment, home).
pub fn resolve_config_path(
    override_path: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> PathBuf {
    if let Some(path) = override_path.filter(|path| !path.is_empty()) {
        return PathBuf::from(path);
    }
    match home {
        Some(home) => home.join(".config").join("koma").join("config.toml"),
        None => PathBuf::from(".config/koma/config.toml"),
    }
}

/// The user's home directory, if the environment names one.
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// Expands a leading `~` or `~/` against [`home_dir`]; other paths (and
/// `~user`) are returned unchanged.
pub fn expand_tilde(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return home_dir().unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = text.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// The path of the reload stamp belonging to `config`'s file.
pub fn reload_path_for(config: &Path) -> PathBuf {
    config.with_file_name(RELOAD_FILE)
}

/// The reload stamp next to the default config.
pub fn reload_path() -> PathBuf {
    reload_path_for(&config_path())
}

/// Asks a running agent to pick the config up: writes the reload stamp
/// next to the config. The agent polls [`reload_epoch`] (a few bytes every
/// couple of seconds) and re-registers its shortcut when the number moves.
pub fn notify_reload() -> io::Result<()> {
    notify_reload_at(&config_path())
}

/// [`notify_reload`] for an explicit config path (tests, profiles).
pub fn notify_reload_at(config: &Path) -> io::Result<()> {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(1);
    atomic_write(
        &reload_path_for(config),
        format!("{epoch} {}\n", std::process::id()).as_bytes(),
    )
}

/// The last reload request's stamp, or 0 when there is none (or it is
/// unreadable): the agent compares it with the one it saw last.
pub fn reload_epoch() -> u64 {
    reload_epoch_at(&config_path())
}

/// [`reload_epoch`] for an explicit config path.
pub fn reload_epoch_at(config: &Path) -> u64 {
    let Ok(text) = fs::read_to_string(reload_path_for(config)) else {
        return 0;
    };
    text.split(|c: char| !c.is_ascii_digit())
        .find(|part| !part.is_empty())
        .and_then(|part| part.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Writes `contents` to `path` through a sibling temp file and a rename, so
/// readers see either the old file or the complete new one. Creates the
/// parent directory and leaves no temp file behind on failure.
pub fn atomic_write(path: &Path, contents: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let directory = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    if let Some(directory) = directory {
        fs::create_dir_all(directory)?;
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_owned());
    let tmp = path.with_file_name(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// One parsed value of the file's small TOML subset.
enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
}

/// `key = value` with the key trimmed; `None` for a line without `=`.
fn split_entry(line: &str) -> Option<(&str, Value)> {
    let (key, raw) = line.split_once('=')?;
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    // A quoted key (`[a.b]`, "key") is not part of the subset.
    if key.starts_with('"') || key.contains(char::is_whitespace) || key.contains('.') {
        return None;
    }
    let value = parse_value(raw)?;
    Some((key, value))
}

/// A string, integer or boolean, with a trailing comment allowed.
fn parse_value(raw: &str) -> Option<Value> {
    let raw = raw.trim_start();
    if let Some(rest) = raw.strip_prefix('"') {
        let (text, consumed) = parse_quoted(rest)?;
        let tail = rest[consumed..].trim_start();
        if !tail.is_empty() && !tail.starts_with('#') {
            return None;
        }
        return Some(Value::Str(text));
    }
    let raw = raw.split('#').next().unwrap_or("").trim();
    match raw {
        "true" => Some(Value::Bool(true)),
        "false" => Some(Value::Bool(false)),
        _ => raw.parse::<i64>().ok().map(Value::Int),
    }
}

/// The body of a quoted string (after its opening quote), with escapes
/// resolved; also the byte length consumed including the closing quote.
fn parse_quoted(text: &str) -> Option<(String, usize)> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.char_indices();
    while let Some((index, c)) = chars.next() {
        match c {
            '"' => return Some((out, index + 1)),
            '\\' => {
                let (_, escaped) = chars.next()?;
                match escaped {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut hex = String::with_capacity(4);
                        for _ in 0..4 {
                            let (_, digit) = chars.next()?;
                            hex.push(digit);
                        }
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                    }
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
    }
    None
}

fn value_str(value: &Value) -> Option<&str> {
    match value {
        Value::Str(text) => Some(text),
        _ => None,
    }
}

fn value_int(value: &Value) -> Option<i64> {
    match value {
        Value::Int(number) => Some(*number),
        _ => None,
    }
}

fn value_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(on) => Some(*on),
        _ => None,
    }
}

/// A string as a quoted TOML string.
fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A path's text for the file (lossy on the rare non-UTF-8 path).
fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A filename stem that cannot escape its directory or vanish.
fn sanitize_prefix(prefix: &str) -> String {
    let cleaned: String = prefix
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '\0' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .take(64)
        .collect();
    let cleaned = cleaned.trim_matches(['.', ' ', '-']);
    if cleaned.is_empty() {
        "koma".to_owned()
    } else {
        cleaned.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    /// A unique empty directory under the system temp dir.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "koma-config-test-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create the test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn config(&self) -> PathBuf {
            self.0.join("config.toml")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read the test directory")
            .map(|entry| {
                entry
                    .expect("directory entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_presets_are_the_documented_chords() {
        assert_eq!(
            Hotkey::PRESETS.map(|hotkey| hotkey.label()),
            [
                "⌃⌘A".to_owned(),
                "⌥⌘A".to_owned(),
                "⌃⇧A".to_owned(),
                "⇧⌘A".to_owned()
            ]
        );
        assert_eq!(Hotkey::PRESETS[0], DEFAULT_HOTKEY);
        for preset in Hotkey::PRESETS {
            assert!(preset.has_required_modifier());
            assert_eq!(
                preset.to_string().parse::<Hotkey>().expect("round trip"),
                preset
            );
        }
    }

    #[test]
    fn the_defaults_are_the_documented_ones() {
        let config = Config::default();
        assert_eq!(config.hotkey, DEFAULT_HOTKEY);
        assert_eq!(config.hotkey.to_string(), "Ctrl+Cmd+A");
        assert_eq!(config.file_prefix, "koma");
        assert_eq!(config.image_format, ImageFormat::Png);
        assert_eq!(config.jpeg_quality, 90);
        assert_eq!(config.temp_dir, PathBuf::from("/tmp/koma"));
        assert_eq!(config.default_color, 0);
        assert_eq!(config.default_weight, 1);
        assert!(config.show_magnifier);
        assert!(!config.launch_at_login);
        assert!(config.save_dir.ends_with("Desktop"));
    }

    #[test]
    fn hotkey_strings_round_trip_through_carbon_codes() {
        for text in [
            "Ctrl+Cmd+A",
            "Opt+Cmd+A",
            "Shift+Cmd+A",
            "Ctrl+Shift+A",
            "Ctrl+Opt+Shift+Cmd+A",
            "Shift+Cmd+F5",
            "Ctrl+Cmd+Space",
            "Ctrl+Cmd+Left",
            "Ctrl+Cmd+Minus",
        ] {
            let hotkey: Hotkey = text.parse().expect(text);
            assert_eq!(hotkey.to_string(), text, "{text}");
            assert!(hotkey.has_required_modifier());
            assert_eq!(hotkey, hotkey.to_string().parse().expect(text));
        }
    }

    #[test]
    fn hotkey_parsing_accepts_case_aliases_and_apple_glyphs() {
        let ctrl_cmd_a = Hotkey {
            key_code: 0x00,
            modifiers: MOD_CONTROL | MOD_CMD,
        };
        for text in ["ctrl+cmd+a", "⌃⌘A", "Cmd+Ctrl+A", "control+command+A"] {
            assert_eq!(text.parse::<Hotkey>().expect(text), ctrl_cmd_a, "{text}");
        }
        assert_eq!(ctrl_cmd_a.label(), "⌃⌘A");
        assert_eq!(
            ctrl_cmd_a.label().parse::<Hotkey>().expect("glyph label"),
            ctrl_cmd_a
        );
        assert_eq!(
            "⌥⌘K".parse::<Hotkey>().expect("glyph").to_string(),
            "Opt+Cmd+K"
        );
        assert_eq!(
            "ctrl-cmd-k"
                .parse::<Hotkey>()
                .expect("- separator")
                .key_code,
            0x28
        );
    }

    #[test]
    fn hotkey_parsing_rejects_unsafe_or_malformed_shortcuts() {
        for text in [
            "",
            "A",
            "Shift+A",
            "Ctrl+Shift",
            "Ctrl+",
            "Ctrl+Cmd+Zq",
            "Hyper+Cmd+A",
            "Ctrl+Cmd+A+B",
        ] {
            assert!(text.parse::<Hotkey>().is_err(), "{text:?} parsed");
        }
    }

    #[test]
    fn every_key_name_maps_back_to_its_code() {
        for code in 0..0x80u32 {
            if let Some(name) = key_name(code) {
                assert_eq!(key_code(name), Some(code), "{name} 0x{code:02X}");
            }
        }
        for (name, code) in [
            ("A", 0x00),
            ("Z", 0x06),
            ("0", 0x1D),
            ("9", 0x19),
            ("F1", 0x7A),
            ("F20", 0x5A),
            ("Return", 0x24),
            ("Space", 0x31),
            ("Escape", 0x35),
            ("Backspace", 0x33),
        ] {
            assert_eq!(key_code(name), Some(code), "{name}");
        }
        assert_eq!(key_code("nosuchkey"), None);
        assert_eq!(key_name(0x999), None);
    }

    #[test]
    fn recorder_dom_codes_become_carbon_shortcuts() {
        let ctrl_cmd_a = Hotkey::from_dom_code("KeyA", MOD_CONTROL | MOD_CMD).expect("KeyA");
        assert_eq!(ctrl_cmd_a, DEFAULT_HOTKEY);
        assert_eq!(
            Hotkey::from_dom_code("Digit5", MOD_OPTION | MOD_CMD).expect("Digit5"),
            Hotkey {
                key_code: 0x17,
                modifiers: MOD_OPTION | MOD_CMD
            }
        );
        assert_eq!(
            Hotkey::from_dom_code("ArrowLeft", MOD_CMD).expect("ArrowLeft"),
            Hotkey {
                key_code: 0x7B,
                modifiers: MOD_CMD
            }
        );
        assert_eq!(
            Hotkey::from_dom_code("F5", MOD_CONTROL)
                .expect("F5")
                .key_code,
            0x60
        );
        // Shift alone must not take a key from every app; unknown codes
        // and codes this table does not cover are refused.
        assert_eq!(Hotkey::from_dom_code("KeyA", MOD_SHIFT), None);
        assert_eq!(Hotkey::from_dom_code("KeyA", 0), None);
        assert_eq!(Hotkey::from_dom_code("KeyZq", MOD_CMD), None);
        assert_eq!(Hotkey::from_dom_code("Numpad7", MOD_CMD), None);
    }

    #[test]
    fn a_partial_file_fills_in_defaults() {
        let config = Config::parse(
            r#"
# only two settings
hotkey = "Opt+Cmd+K"
save_dir = "/tmp/shots"
"#,
        );
        assert_eq!(config.hotkey.key_code, 0x28);
        assert_eq!(config.save_dir, PathBuf::from("/tmp/shots"));
        assert_eq!(config.file_prefix, "koma");
        assert_eq!(config.default_weight, 1);
        assert!(config.show_magnifier);
    }

    #[test]
    fn a_damaged_file_never_panics_and_falls_back_per_field() {
        let config = Config::parse(
            r#"
hotkey = "not a shortcut"
save_dir = 42
file_prefix = "shots # not a comment"
image_format = "gif"
jpeg_quality = "high"
default_color = 99
default_weight = -3
show_magnifier = maybe
launch_at_login = true
this line has no equals sign
[ignored.table]
unknown_key = "ignored"
save_dir = "/tmp/good"
"#,
        );
        assert_eq!(config.hotkey, DEFAULT_HOTKEY);
        assert_eq!(config.save_dir, PathBuf::from("/tmp/good"));
        assert_eq!(config.file_prefix, "shots # not a comment");
        assert_eq!(config.image_format, ImageFormat::Png);
        assert_eq!(config.jpeg_quality, 90);
        assert_eq!(config.default_color, 5);
        assert_eq!(config.default_weight, 0);
        assert!(config.show_magnifier);
        assert!(config.launch_at_login);
    }

    #[test]
    fn an_unterminated_string_is_skipped_without_losing_the_rest() {
        let config = Config::parse("save_dir = \"unterminated\nfile_prefix = \"mine\"\n");
        assert_eq!(config.file_prefix, "mine");
        assert!(config.save_dir.ends_with("Desktop"));
    }

    #[test]
    fn writing_and_reading_the_file_round_trips_everything() {
        let dir = TempDir::new("roundtrip");
        let path = dir.config();
        let config = Config {
            hotkey: "Opt+Shift+Cmd+K".parse().expect("shortcut"),
            save_dir: PathBuf::from("/tmp/koma shots/截图"),
            file_prefix: "my 截图".to_owned(),
            image_format: ImageFormat::Jpeg,
            jpeg_quality: 83,
            temp_dir: PathBuf::from("/tmp/koma temp"),
            default_color: 4,
            default_weight: 2,
            show_magnifier: false,
            launch_at_login: true,
        };

        config.save_to(&path).expect("save");
        let read = Config::load_from(&path);
        assert_eq!(read, config);
        // One file, no temp files left behind.
        assert_eq!(file_names(dir.path()), ["config.toml"]);

        let text = fs::read_to_string(&path).expect("read back");
        assert!(text.contains("hotkey = \"Opt+Shift+Cmd+K\""));
        assert!(text.contains("image_format = \"jpeg\""));
        assert!(text.contains("jpeg_quality = 83"));
        assert!(text.contains("show_magnifier = false"));
    }

    #[test]
    fn strings_with_quotes_backslashes_and_newlines_survive_quoting() {
        let dir = TempDir::new("quoting");
        let path = dir.config();
        let config = Config {
            file_prefix: "a\"b".to_owned(),
            save_dir: PathBuf::from("/tmp/a\"b\\c\n"),
            temp_dir: PathBuf::from("/tmp/tab\there"),
            ..Config::default()
        };
        config.save_to(&path).expect("save");
        assert_eq!(Config::load_from(&path), config);
        let text = fs::read_to_string(&path).expect("read back");
        assert!(text.contains("a\\\"b"));
        assert!(text.contains("/tmp/tab\\there"));
    }

    #[test]
    fn atomic_write_replaces_and_creates_directories() {
        let dir = TempDir::new("atomic");
        let path = dir.path().join("nested/deeper/file.txt");
        atomic_write(&path, b"first").expect("first write");
        assert_eq!(fs::read(&path).expect("read"), b"first");
        atomic_write(&path, b"second").expect("second write");
        assert_eq!(fs::read(&path).expect("read"), b"second");
        assert_eq!(file_names(&dir.path().join("nested/deeper")), ["file.txt"]);
    }

    #[test]
    fn normalize_clamps_and_repairs() {
        let mut config = Config {
            file_prefix: "  a/b\\c: .  ".to_owned(),
            jpeg_quality: 200,
            default_color: 9,
            default_weight: 4,
            save_dir: PathBuf::new(),
            temp_dir: PathBuf::new(),
            ..Config::default()
        };
        config.normalize();
        assert_eq!(config.file_prefix, "a-b-c");
        assert_eq!(config.jpeg_quality, 100);
        assert_eq!(config.default_color, 5);
        assert_eq!(config.default_weight, 2);
        assert!(config.save_dir.ends_with("Desktop"));
        assert_eq!(config.temp_dir, PathBuf::from("/tmp/koma"));

        let mut empty = Config {
            file_prefix: "///".to_owned(),
            jpeg_quality: 0,
            ..Config::default()
        };
        empty.normalize();
        assert_eq!(empty.file_prefix, "koma");
        assert_eq!(empty.jpeg_quality, 90);
    }

    #[test]
    fn paths_expand_only_a_leading_tilde() {
        let home = home_dir();
        let expanded = expand_tilde(Path::new("~/Pictures/koma"));
        if let Some(home) = home {
            assert_eq!(expanded, home.join("Pictures/koma"));
            assert_eq!(expand_tilde(Path::new("~")), home);
        }
        assert_eq!(
            expand_tilde(Path::new("/tmp/~/shots")),
            PathBuf::from("/tmp/~/shots")
        );
        assert_eq!(
            expand_tilde(Path::new("~someone/Desktop")),
            PathBuf::from("~someone/Desktop")
        );
    }

    #[test]
    fn the_environment_or_home_decides_the_path() {
        use std::ffi::OsStr;
        let home = Path::new("/Users/tester");
        assert_eq!(
            resolve_config_path(None, Some(home)),
            PathBuf::from("/Users/tester/.config/koma/config.toml")
        );
        assert_eq!(
            resolve_config_path(Some(OsStr::new("/tmp/koma.toml")), Some(home)),
            PathBuf::from("/tmp/koma.toml")
        );
        assert_eq!(
            resolve_config_path(Some(OsStr::new("")), Some(home)),
            PathBuf::from("/Users/tester/.config/koma/config.toml")
        );
        assert_eq!(
            resolve_config_path(None, None),
            PathBuf::from(".config/koma/config.toml")
        );
    }

    #[test]
    fn the_reload_stamp_sits_next_to_the_config_and_moves() {
        let dir = TempDir::new("reload");
        let config = dir.config();
        assert_eq!(reload_path_for(&config), dir.path().join("reload"));
        assert_eq!(reload_epoch_at(&config), 0);
        notify_reload_at(&config).expect("notify");
        let first = reload_epoch_at(&config);
        assert!(first > 0);
        assert_eq!(file_names(dir.path()), ["reload"]);
        // A second request is a different stamp (and still readable).
        notify_reload_at(&config).expect("notify again");
        let second = reload_epoch_at(&config);
        assert_ne!(first, second);
    }

    #[test]
    fn a_damaged_reload_stamp_reads_as_no_request() {
        let dir = TempDir::new("bad-reload");
        let config = dir.config();
        fs::write(reload_path_for(&config), "not a number").expect("write");
        assert_eq!(reload_epoch_at(&config), 0);
        fs::write(reload_path_for(&config), "171234 999\n").expect("write");
        assert_eq!(reload_epoch_at(&config), 171234);
    }

    #[test]
    fn image_formats_parse_their_aliases() {
        assert_eq!(ImageFormat::parse("png"), Some(ImageFormat::Png));
        assert_eq!(ImageFormat::parse("JPEG"), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::parse(" jpg "), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::parse("gif"), None);
        assert_eq!(ImageFormat::Jpeg.extension(), "jpg");
        assert_eq!(ImageFormat::Jpeg.uti(), "public.jpeg");
    }
}
