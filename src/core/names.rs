//! File-name decoding (UTF-8 / CP866 / Windows-1251 / CP437) and path sanitising.

use std::path::{Path, PathBuf};

use encoding_rs::{Encoding, IBM866, WINDOWS_1251};

/// How to interpret non-UTF-8 file names stored in old archives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NameEncoding {
    /// UTF-8 if valid, otherwise guess between CP866 and Windows-1251.
    #[default]
    Auto,
    Utf8,
    Cp866,
    Windows1251,
    Cp437,
}

impl NameEncoding {
    pub const ALL: [NameEncoding; 5] = [
        NameEncoding::Auto,
        NameEncoding::Utf8,
        NameEncoding::Cp866,
        NameEncoding::Windows1251,
        NameEncoding::Cp437,
    ];

    pub fn label(self) -> &'static str {
        match self {
            NameEncoding::Auto => tr!("Автовизначення", "Auto-detect"),
            NameEncoding::Utf8 => "UTF-8",
            NameEncoding::Cp866 => "CP866 (DOS)",
            NameEncoding::Windows1251 => "Windows-1251",
            NameEncoding::Cp437 => "CP437",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            NameEncoding::Auto => "auto",
            NameEncoding::Utf8 => "utf8",
            NameEncoding::Cp866 => "cp866",
            NameEncoding::Windows1251 => "cp1251",
            NameEncoding::Cp437 => "cp437",
        }
    }

    pub fn from_key(s: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|e| e.key() == s)
            .unwrap_or_default()
    }
}

/// Decode a raw archive file name.
pub fn decode_name(raw: &[u8], enc: NameEncoding) -> String {
    match enc {
        NameEncoding::Utf8 => String::from_utf8_lossy(raw).into_owned(),
        NameEncoding::Cp866 => decode_with(IBM866, raw),
        NameEncoding::Windows1251 => decode_with(WINDOWS_1251, raw),
        NameEncoding::Cp437 => decode_cp437(raw),
        NameEncoding::Auto => {
            if let Ok(s) = std::str::from_utf8(raw) {
                return s.to_owned();
            }
            let dos = decode_with(IBM866, raw);
            let win = decode_with(WINDOWS_1251, raw);
            if cyrillic_score(&win) > cyrillic_score(&dos) {
                win
            } else {
                dos
            }
        }
    }
}

fn decode_with(enc: &'static Encoding, raw: &[u8]) -> String {
    let (s, _, _) = enc.decode(raw);
    s.into_owned()
}

/// Higher is "more plausible as a file name": letters score, box-drawing / pseudo-graphics
/// (typical of decoding 1251 text as CP866) are penalised.
fn cyrillic_score(s: &str) -> i64 {
    s.chars()
        .map(|c| match c {
            'а'..='я' | 'А'..='Я' | 'ё' | 'Ё' | 'і' | 'І' | 'ї' | 'Ї' | 'є' | 'Є' | 'ґ' | 'Ґ' => 2,
            '\u{2500}'..='\u{259F}' => -3,
            '\u{0080}'..='\u{00BF}' => -1,
            _ => 0,
        })
        .sum()
}

fn decode_cp437(raw: &[u8]) -> String {
    const HIGH: [char; 128] = [
        'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ',
        'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú',
        'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡',
        '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟',
        '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘',
        '┌', '█', '▄', '▌', '▐', '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ',
        '∞', 'φ', 'ε', '∩', '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²',
        '■', '\u{a0}',
    ];
    raw.iter()
        .map(|&b| {
            if b < 0x80 {
                b as char
            } else {
                HIGH[(b - 0x80) as usize]
            }
        })
        .collect()
}

/// Normalise an in-archive path: `/` separators, no leading/trailing slashes, no `.`.
pub fn normalize_entry_path(name: &str) -> String {
    name.split(['/', '\\'])
        .filter(|c| !c.is_empty() && *c != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// Is this path component a legacy Windows device name (`CON`, `NUL.txt`, `COM1`, ...)?
/// Windows treats these as devices regardless of extension or directory.
fn is_reserved_device_name(comp: &str) -> bool {
    let stem = comp.split('.').next().unwrap_or(comp).trim_end_matches(' ');
    let up = stem.to_ascii_uppercase();
    if matches!(up.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    match up.strip_prefix("COM").or_else(|| up.strip_prefix("LPT")) {
        Some(n) => matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "\u{b9}" | "\u{b2}" | "\u{b3}"),
        None => false,
    }
}

/// Turn an in-archive path into a safe relative filesystem path:
/// drops `..`, drive prefixes, replaces characters that are invalid on Windows and
/// prefixes reserved device names with `_`.
pub fn safe_relative_path(name: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in name.split(['/', '\\']) {
        if comp.is_empty() || comp == "." || comp == ".." {
            continue;
        }
        let cleaned: String = comp
            .chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
                c if (c as u32) < 0x20 => '_',
                c => c,
            })
            .collect();
        let cleaned = cleaned.trim_end_matches([' ', '.']);
        if cleaned.is_empty() {
            continue;
        }
        if is_reserved_device_name(cleaned) {
            out.push(format!("_{cleaned}"));
        } else {
            out.push(cleaned);
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Last path component of an in-archive path.
pub fn entry_file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Parent of an in-archive path (`""` for top level).
pub fn entry_parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

/// Join two in-archive paths.
pub fn entry_join(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_owned()
    } else if name.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{name}")
    }
}

/// Is `path` equal to `prefix` or located inside it?
pub fn entry_within(path: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || (path.len() > prefix.len()
            && path.starts_with(prefix)
            && path.as_bytes()[prefix.len()] == b'/')
}

/// Path relative to `base` turned into an archive name with `/` separators.
pub fn archive_name_for(path: &Path, base: &Path) -> String {
    let rel = path.strip_prefix(base).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

/// Name for an automatically renamed file: `name (1).ext`, `name (2).ext`, ...
pub fn auto_rename(path: &Path) -> PathBuf {
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    for i in 1u32..100_000 {
        let candidate = parent.join(format!("{stem} ({i}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_cp866_and_1251() {
        // "Привет" in CP866 and in Windows-1251
        let cp866 = [0x8F, 0xE0, 0xA8, 0xA2, 0xA5, 0xE2];
        let cp1251 = [0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2];
        assert_eq!(decode_name(&cp866, NameEncoding::Auto), "Привет");
        assert_eq!(decode_name(&cp1251, NameEncoding::Auto), "Привет");
        assert_eq!(decode_name("Файл.txt".as_bytes(), NameEncoding::Auto), "Файл.txt");
    }

    #[test]
    fn sanitizes_paths() {
        assert_eq!(
            safe_relative_path("../../etc/passwd"),
            Some(PathBuf::from("etc").join("passwd"))
        );
        assert_eq!(safe_relative_path("C:/a?b"), Some(PathBuf::from("C_").join("a_b")));
        assert_eq!(safe_relative_path("/"), None);
    }

    #[test]
    fn neutralises_windows_device_names() {
        // Opening `CON`, `NUL`, `COM1`... for writing talks to a device, not to a file:
        // the data would silently vanish (or block), so such components get a prefix.
        for (input, expected) in [
            ("CON", "_CON"),
            ("con", "_con"),
            ("nul.txt", "_nul.txt"),
            ("Aux.tar.gz", "_Aux.tar.gz"),
            ("COM1", "_COM1"),
            ("lpt9.log", "_lpt9.log"),
            ("COM\u{b9}", "_COM\u{b9}"),
            ("CONIN$", "_CONIN$"),
            ("CONOUT$", "_CONOUT$"),
            ("con. ", "_con"),
            ("PRN ", "_PRN"),
        ] {
            assert_eq!(safe_relative_path(input), Some(PathBuf::from(expected)), "{input:?}");
        }
        assert_eq!(
            safe_relative_path("dir/CON/file.txt"),
            Some(PathBuf::from("dir").join("_CON").join("file.txt"))
        );
        // Look-alikes that are ordinary names stay untouched.
        for ok in ["CONSOLE", "COM0", "COM10", "LPT", "nullable.txt", "xCON", "AU", "console.log"] {
            assert_eq!(safe_relative_path(ok), Some(PathBuf::from(ok)), "{ok:?}");
        }
    }

    #[test]
    fn within() {
        assert!(entry_within("a/b/c", "a/b"));
        assert!(entry_within("a/b", "a/b"));
        assert!(!entry_within("a/bc", "a/b"));
        assert!(entry_within("x", ""));
    }
}
