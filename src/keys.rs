//! Reading the keys this client acts on, in every encoding a terminal may use for them.
//!
//! Input is passed through untouched, but the program in the pane may have turned on an
//! enhanced keyboard mode (Claude Code turns on both the kitty keyboard protocol and xterm's
//! modifyOtherKeys). Those modes reach the local terminal through the passthrough, so Ctrl-b
//! can arrive as `0x02`, `ESC[98;5u` (kitty) or `ESC[27;5;98~` (modifyOtherKeys), and Esc as
//! `ESC` or `ESC[27u`.

#[derive(Debug, PartialEq, Eq)]
pub enum Key {
    /// Ctrl-b, the prefix.
    Prefix,
    /// An unmodified ASCII key, such as `d` or Enter (`\r`).
    Char(u8),
    Escape,
    Up,
    Down,
    /// A key release (kitty protocol), which never ends a prefix.
    Release,
    Other,
}

/// Splits input into keys: whole escape sequences, or single bytes.
pub fn split(bytes: &[u8]) -> Vec<&[u8]> {
    let mut keys = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = match &bytes[at..] {
            [0x1b, b'[', rest @ ..] => rest
                .iter()
                .position(|b| (0x40..=0x7e).contains(b))
                .map_or(bytes.len() - at, |end| end + 3),
            [0x1b, b'O', _, ..] => 3,
            _ => 1,
        };
        keys.push(&bytes[at..at + len]);
        at += len;
    }
    keys
}

pub fn classify(key: &[u8]) -> Key {
    match key {
        [0x02] => return Key::Prefix,
        [0x1b] => return Key::Escape,
        b"\x1b[A" | b"\x1bOA" => return Key::Up,
        b"\x1b[B" | b"\x1bOB" => return Key::Down,
        [c] if c.is_ascii_graphic() || *c == b'\r' || *c == b'\n' => return Key::Char(*c),
        _ => {}
    }
    let Some(body) = key.strip_prefix(b"\x1b[") else { return Key::Other };
    let Some((&last, params)) = body.split_last() else { return Key::Other };
    let params = std::str::from_utf8(params).unwrap_or("");
    let field = |i: usize, sub: usize, default: u32| -> u32 {
        params
            .split(';')
            .nth(i)
            .and_then(|p| p.split(':').nth(sub))
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let (code, mods) = match last {
        // kitty: CSI code[:alternates] ; mods[:event] [; text] u
        b'u' => {
            if field(1, 1, 1) == 3 {
                return Key::Release;
            }
            (field(0, 0, 0), field(1, 0, 1))
        }
        // modifyOtherKeys: CSI 27 ; mods ; code ~
        b'~' if field(0, 0, 0) == 27 => (field(2, 0, 0), field(1, 0, 1)),
        // kitty: CSI 1 ; mods[:event] A, sent for arrows when a modifier or lock is on
        b'A' | b'B' if field(0, 0, 0) == 1 => {
            if field(1, 1, 1) == 3 {
                return Key::Release;
            }
            return match (last, without_locks(field(1, 0, 1))) {
                (b'A', 1) => Key::Up,
                (b'B', 1) => Key::Down,
                _ => Key::Other,
            };
        }
        _ => return Key::Other,
    };
    match (code, without_locks(mods)) {
        (98, 5) => Key::Prefix,
        (27, 1) => Key::Escape,
        (13, 1) => Key::Char(b'\r'),
        (c, 1) if c < 128 && (c as u8).is_ascii_graphic() => Key::Char(c as u8),
        _ => Key::Other,
    }
}

/// Drops Caps Lock (64) and Num Lock (128) from a modifier field, which is 1 plus the modifier
/// bits. The kitty protocol reports them like held modifiers, so with Num Lock on Ctrl-b is
/// `ESC[98;133u`.
fn without_locks(mods: u32) -> u32 {
    (mods.saturating_sub(1) & !(64 | 128)) + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_b_in_every_encoding() {
        for key in [&b"\x02"[..], b"\x1b[98;5u", b"\x1b[98;5:1u", b"\x1b[98::66;5u", b"\x1b[27;5;98~"] {
            assert_eq!(classify(key), Key::Prefix, "{key:?}");
        }
        assert_eq!(classify(b"\x1b[98;5:3u"), Key::Release);
    }

    #[test]
    fn plain_keys_and_escape() {
        assert_eq!(classify(b"d"), Key::Char(b'd'));
        assert_eq!(classify(b"\x1b[100u"), Key::Char(b'd'));
        assert_eq!(classify(b"\x1b[27;1;100~"), Key::Char(b'd'));
        assert_eq!(classify(b"\x1b[27u"), Key::Escape);
        assert_eq!(classify(b"\x1b"), Key::Escape);
        assert_eq!(classify(b"\x1b[100;5u"), Key::Other); // Ctrl-d is not d
    }

    #[test]
    fn lock_keys_are_ignored() {
        for key in [&b"\x1b[98;133u"[..], b"\x1b[98;69u", b"\x1b[98;197u", b"\x1b[98;133:1u"] {
            assert_eq!(classify(key), Key::Prefix, "{key:?}");
        }
        assert_eq!(classify(b"\x1b[98;133:3u"), Key::Release);
        assert_eq!(classify(b"\x1b[119;129u"), Key::Char(b'w'));
        assert_eq!(classify(b"\x1b[27;129u"), Key::Escape);
        assert_eq!(classify(b"\x1b[1;129A"), Key::Up);
        assert_eq!(classify(b"\x1b[1;129B"), Key::Down);
        assert_eq!(classify(b"\x1b[1;129:3B"), Key::Release);
        assert_eq!(classify(b"\x1b[1;133A"), Key::Other); // Ctrl-Up is not Up
        assert_eq!(classify(b"\x1b[98;134u"), Key::Other); // Ctrl-Shift-b is not Ctrl-b
    }

    #[test]
    fn split_keeps_sequences_whole() {
        assert_eq!(split(b"a\x1b[98;5ud\x1bOAx"), vec![&b"a"[..], b"\x1b[98;5u", b"d", b"\x1bOA", b"x"]);
    }
}
