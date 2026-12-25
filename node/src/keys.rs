//! Encode named special keys into the byte sequences a terminal application expects.

pub const ESC: u8 = 0x1b;

/// Return the byte sequence for a named key (case-insensitive, `-`/`_`/space tolerant).
/// Supports: enter, return, tab, backtab, escape, esc, backspace, delete, insert,
/// up, down, left, right, home, end, pageup, pagedown, f1..f12, ctrl+<letter>,
/// alt+<char>, space.
pub fn encode_key(name: &str) -> Option<Vec<u8>> {
    let norm = name.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    if norm.is_empty() {
        return None;
    }

    if let Some(rest) = norm.strip_prefix("ctrl+").or_else(|| norm.strip_prefix("c-")) {
        return encode_ctrl(rest);
    }

    let fixed: Option<&[u8]> = match norm.as_str() {
        "enter" | "return" | "cr" => Some(b"\r"),
        "tab" => Some(b"\t"),
        "backtab" | "shift-tab" | "shift+tab" => Some(b"\x1b[Z"),
        "escape" | "esc" => Some(b"\x1b"),
        "backspace" | "bs" => Some(b"\x7f"),
        "delete" | "del" => Some(b"\x1b[3~"),
        "insert" | "ins" => Some(b"\x1b[2~"),
        "up" | "arrow-up" | "arrowup" => Some(b"\x1b[A"),
        "down" | "arrow-down" | "arrowdown" => Some(b"\x1b[B"),
        "right" | "arrow-right" | "arrowright" => Some(b"\x1b[C"),
        "left" | "arrow-left" | "arrowleft" => Some(b"\x1b[D"),
        "home" => Some(b"\x1b[H"),
        "end" => Some(b"\x1b[F"),
        "pageup" | "pgup" | "page-up" | "pg-up" => Some(b"\x1b[5~"),
        "pagedown" | "pgdn" | "page-down" | "pg-down" | "pg-dn" => Some(b"\x1b[6~"),
        "f1" => Some(b"\x1bOP"),
        "f2" => Some(b"\x1bOQ"),
        "f3" => Some(b"\x1bOR"),
        "f4" => Some(b"\x1bOS"),
        "f5" => Some(b"\x1b[15~"),
        "f6" => Some(b"\x1b[17~"),
        "f7" => Some(b"\x1b[18~"),
        "f8" => Some(b"\x1b[19~"),
        "f9" => Some(b"\x1b[20~"),
        "f10" => Some(b"\x1b[21~"),
        "f11" => Some(b"\x1b[23~"),
        "f12" => Some(b"\x1b[24~"),
        "space" => Some(b" "),
        _ => None,
    };
    if let Some(bytes) = fixed {
        return Some(bytes.to_vec());
    }

    if let Some(rest) = norm.strip_prefix("alt+") {
        let ch = single_char(rest)?;
        let mut out = vec![ESC];
        out.extend_from_slice(ch.to_string().as_bytes());
        return Some(out);
    }

    None
}

fn encode_ctrl(key: &str) -> Option<Vec<u8>> {
    match key {
        "space" | "@" | "2" => return Some(vec![0x00]),
        "[" | "3" => return Some(vec![0x1b]),
        "\\" | "4" => return Some(vec![0x1c]),
        "]" | "5" => return Some(vec![0x1d]),
        "^" | "6" => return Some(vec![0x1e]),
        "?" | "7" | "/" => return Some(vec![0x1f]),
        _ => {}
    }
    let ch = single_char(key)?;
    let lower = ch.to_ascii_lowercase();
    if lower.is_ascii_lowercase() {
        return Some(vec![(lower as u8) & 0x1f]);
    }
    None
}

fn single_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_and_editing_keys() {
        assert_eq!(encode_key("Enter").unwrap(), b"\r");
        assert_eq!(encode_key("tab").unwrap(), b"\t");
        assert_eq!(encode_key("shift+tab").unwrap(), b"\x1b[Z");
        assert_eq!(encode_key("escape").unwrap(), b"\x1b");
        assert_eq!(encode_key("backspace").unwrap(), b"\x7f");
        assert_eq!(encode_key("delete").unwrap(), b"\x1b[3~");
        assert_eq!(encode_key("insert").unwrap(), b"\x1b[2~");
    }

    #[test]
    fn arrow_keys() {
        assert_eq!(encode_key("up").unwrap(), b"\x1b[A");
        assert_eq!(encode_key("down").unwrap(), b"\x1b[B");
        assert_eq!(encode_key("right").unwrap(), b"\x1b[C");
        assert_eq!(encode_key("left").unwrap(), b"\x1b[D");
        assert_eq!(encode_key("home").unwrap(), b"\x1b[H");
        assert_eq!(encode_key("end").unwrap(), b"\x1b[F");
        assert_eq!(encode_key("pageup").unwrap(), b"\x1b[5~");
        assert_eq!(encode_key("pagedown").unwrap(), b"\x1b[6~");
    }

    #[test]
    fn function_keys() {
        assert_eq!(encode_key("F1").unwrap(), b"\x1bOP");
        assert_eq!(encode_key("f4").unwrap(), b"\x1bOS");
        assert_eq!(encode_key("f5").unwrap(), b"\x1b[15~");
        assert_eq!(encode_key("f10").unwrap(), b"\x1b[21~");
        assert_eq!(encode_key("f12").unwrap(), b"\x1b[24~");
    }

    #[test]
    fn ctrl_and_alt_combinations() {
        assert_eq!(encode_key("ctrl+c").unwrap(), vec![0x03]);
        assert_eq!(encode_key("Ctrl+C").unwrap(), vec![0x03]);
        assert_eq!(encode_key("ctrl+a").unwrap(), vec![0x01]);
        assert_eq!(encode_key("ctrl+d").unwrap(), vec![0x04]);
        assert_eq!(encode_key("ctrl+l").unwrap(), vec![0x0c]);
        assert_eq!(encode_key("ctrl+z").unwrap(), vec![0x1a]);
        assert_eq!(encode_key("ctrl+space").unwrap(), vec![0x00]);
        assert_eq!(encode_key("alt+x").unwrap(), vec![0x1b, b'x']);
    }

    #[test]
    fn page_and_arrow_aliases_match_canonical_sequences() {
        assert_eq!(encode_key("page_up").unwrap(), b"\x1b[5~");
        assert_eq!(encode_key("page-down").unwrap(), b"\x1b[6~");
        assert_eq!(encode_key("pg-up").unwrap(), b"\x1b[5~");
        assert_eq!(encode_key("pg_dn").unwrap(), b"\x1b[6~");
        assert_eq!(encode_key("arrow-up").unwrap(), b"\x1b[A");
        assert_eq!(encode_key("arrow_down").unwrap(), b"\x1b[B");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(encode_key("").is_none());
        assert!(encode_key("not-a-key").is_none());
        assert!(encode_key("f13").is_none());
    }
}
