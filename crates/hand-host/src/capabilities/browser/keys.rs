//! Keys by name, as `Input.dispatchKeyEvent` wants them, and the size of a
//! PNG from the start of its base64.

/// One key: its DOM `key` (`dom`) and `code`, its Windows key code, and the text it
/// types, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub(crate) dom: String,
    pub(crate) code: String,
    pub(crate) virtual_code: u32,
    pub(crate) text: Option<String>,
}

const NAMED: &[(&str, &str, u32, Option<&str>)] = &[
    ("Enter", "Enter", 13, Some("\r")),
    ("Tab", "Tab", 9, None),
    ("Escape", "Escape", 27, None),
    ("Backspace", "Backspace", 8, None),
    ("Delete", "Delete", 46, None),
    ("ArrowUp", "ArrowUp", 38, None),
    ("ArrowDown", "ArrowDown", 40, None),
    ("ArrowLeft", "ArrowLeft", 37, None),
    ("ArrowRight", "ArrowRight", 39, None),
    ("PageUp", "PageUp", 33, None),
    ("PageDown", "PageDown", 34, None),
    ("Home", "Home", 36, None),
    ("End", "End", 35, None),
    (" ", "Space", 32, Some(" ")),
];

/// The key called `name`: one of the names above, `Space`, `Esc`, or a
/// single character.
pub(crate) fn key(name: &str) -> Option<Key> {
    let name = match name {
        "Space" | "space" => " ",
        "Esc" | "esc" => "Escape",
        "Return" | "return" | "enter" => "Enter",
        other => other,
    };
    if let Some(&(key, code, virtual_code, text)) = NAMED
        .iter()
        .find(|(key, ..)| key.eq_ignore_ascii_case(name))
    {
        return Some(Key {
            dom: key.into(),
            code: code.into(),
            virtual_code,
            text: text.map(Into::into),
        });
    }
    let mut chars = name.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return None;
    };
    let upper = c.to_ascii_uppercase();
    let (code, virtual_code) = if c.is_ascii_alphabetic() {
        (format!("Key{upper}"), u32::from(upper))
    } else if c.is_ascii_digit() {
        (format!("Digit{c}"), u32::from(c))
    } else {
        (String::new(), 0)
    };
    Some(Key {
        dom: c.to_string(),
        code,
        virtual_code,
        text: Some(c.to_string()),
    })
}

/// The modifier bits CDP takes: alt 1, ctrl 2, meta 4, shift 8.
pub(crate) fn modifiers(names: &[String]) -> Result<u8, String> {
    let mut bits = 0;
    for name in names {
        bits |= match name.to_ascii_lowercase().as_str() {
            "alt" => 1,
            "ctrl" | "control" => 2,
            "meta" | "cmd" | "command" => 4,
            "shift" => 8,
            other => return Err(format!("{other} is not alt, ctrl, meta or shift")),
        };
    }
    Ok(bits)
}

/// The width and height of a PNG, read from the first 32 characters of its
/// standard base64: the signature, then the IHDR chunk.
pub(crate) fn png_size(base64: &str) -> Option<(u32, u32)> {
    let mut bytes = Vec::with_capacity(24);
    let mut bits = 0u32;
    let mut count = 0;
    for c in base64.bytes().take(32) {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push(u8::try_from((bits >> count) & 0xff).ok()?);
        }
    }
    if bytes.len() < 24 || bytes[..8] != *b"\x89PNG\r\n\x1a\n" || bytes[12..16] != *b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_by_name_and_by_character() {
        assert_eq!(key("enter").unwrap().text.as_deref(), Some("\r"));
        assert_eq!(key("Esc").unwrap().dom, "Escape");
        assert_eq!(key("PAGEDOWN").unwrap().virtual_code, 34);
        let a = key("a").unwrap();
        assert_eq!(
            (a.code.as_str(), a.virtual_code, a.text.as_deref()),
            ("KeyA", 65, Some("a"))
        );
        assert_eq!(key("7").unwrap().code, "Digit7");
        assert_eq!(key("é").unwrap().text.as_deref(), Some("é"));
        assert_eq!(key("F13"), None);
        assert_eq!(modifiers(&["Ctrl".into(), "shift".into()]), Ok(10));
        assert!(modifiers(&["hyper".into()]).is_err());
    }

    #[test]
    fn a_png_tells_its_size_in_its_first_bytes() {
        // A 64×32 PNG's first 32 base64 characters.
        let start = "iVBORw0KGgoAAAANSUhEUgAAAEAAAAAgCAIAAAD";
        assert_eq!(png_size(start), Some((64, 32)));
        assert_eq!(png_size("/9j/4AAQSkZJRgABAQAAAQABAAD"), None);
        assert_eq!(png_size("iVBO"), None);
    }
}
