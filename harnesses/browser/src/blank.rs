//! The secrets the daemon was given, and blanking them in a text, however a page writes them.

use std::sync::Mutex;

use serde_json::Value;

use crate::cdp::lock;
use crate::snapshot::clean;

/// What stands where a secret was.
pub(crate) const BLANK: &str = "[secret]";

/// How something may be written in a text.
#[derive(Clone, Copy)]
enum Written {
    /// Percent-encoded this many times: as it is, if none.
    Percent(u8),
    Json,
}

/// The ways one is looked for.
const WAYS: [Written; 4] = [
    Written::Percent(0),
    Written::Percent(1),
    // An address in another's query, as in `?next=`.
    Written::Percent(2),
    Written::Json,
];

/// What a secret looks like in one of its forms.
#[derive(PartialEq)]
struct Form {
    /// Its bytes: in base64, one that also tells of what stands beside the secret is any letter.
    bytes: Vec<Option<u8>>,
    base64: bool,
    /// One more letter tells of its end, unless it was the last.
    more: bool,
}

/// The secrets the daemon was given. They outlive the browser, as its profile may.
#[derive(Default)]
pub(crate) struct Secrets(Mutex<Vec<Form>>);

impl Secrets {
    /// Blanks `secret` in all the browser says from now on.
    pub(crate) fn keep(&self, secret: &str) {
        let plain = |secret: String| Form {
            bytes: secret.bytes().map(Some).collect(),
            base64: false,
            more: false,
        };
        // An input of numbers, or a slider, tells one as an `f32`.
        let digits = secret.bytes().all(|byte| byte.is_ascii_digit());
        let rounded = secret.parse::<f32>().ok().filter(|_| digits);
        let rounded = rounded.map(|number| f64::from(number).to_string());
        let rounded = rounded.filter(|number| number.len() >= secret.len());
        let base64 = [0, 1, 2].map(|before| Form::base64(secret.as_bytes(), before));
        let mut forms = lock(&self.0);
        let plain = [secret.to_owned(), clean(secret)]
            .into_iter()
            .chain(rounded)
            .map(plain);
        for form in plain.chain(base64) {
            if !forms.contains(&form) {
                forms.push(form);
            }
        }
    }

    pub(crate) fn none(&self) -> bool {
        lock(&self.0).is_empty()
    }

    /// `text` on one line, as [`clean`] makes it, with each secret blanked: it may be whole only then.
    pub(crate) fn clean(&self, text: &str) -> String {
        self.blank(clean(text))
    }

    /// `text` with each secret blanked.
    pub(crate) fn blank(&self, text: String) -> String {
        let forms = lock(&self.0);
        // No way of writing one is shorter.
        let shortest = forms.iter().map(|form| form.bytes.len()).min();
        if shortest.is_none_or(|shortest| text.len() < shortest) {
            return text;
        }
        let bytes = text.as_bytes();
        let mut out = String::new();
        let (mut from, mut at) = (0, 0);
        while at < bytes.len() {
            let ends = forms
                .iter()
                .flat_map(|form| WAYS.map(|written| form.end(bytes, at, written)));
            match ends.flatten().max() {
                Some(end) => {
                    out.push_str(&text[from..at]);
                    out.push_str(BLANK);
                    (from, at) = (end, end);
                }
                None => at += 1,
            }
        }
        if from == 0 {
            return text;
        }
        out + &text[from..]
    }

    /// Blanks them in every text of `value`.
    pub(crate) fn blank_in(&self, value: &mut Value) {
        if self.none() {
            return;
        }
        match value {
            Value::String(text) => *text = self.blank(std::mem::take(text)),
            Value::Array(values) => values.iter_mut().for_each(|value| self.blank_in(value)),
            Value::Object(fields) => fields.values_mut().for_each(|value| self.blank_in(value)),
            _ => {}
        }
    }
}

impl Form {
    /// `secret` in base64, where `before` bytes stand between it and the last three that were written together.
    fn base64(secret: &[u8], before: usize) -> Form {
        let letters: Vec<u8> = (b'A'..=b'Z')
            .chain(b'a'..=b'z')
            .chain(b'0'..=b'9')
            .chain(*b"+/")
            .collect();
        let bytes = [&[0; 2][..before], secret].concat();
        // Six bits a letter, of which the first and the last may be in part of what is beside it.
        let whole = |at: usize| at * 6 >= before * 8 && (at + 1) * 6 <= bytes.len() * 8;
        let letter = |at: usize| {
            let bits = (0..6).map(|bit| at * 6 + bit).fold(0, |bits, bit| {
                let one = bytes[bit / 8] >> (7 - bit % 8) & 1;
                bits << 1 | usize::from(one)
            });
            letters[bits]
        };
        let first = before * 8 / 6;
        Form {
            bytes: (first..bytes.len() * 8 / 6)
                .map(|at| whole(at).then(|| letter(at)))
                .collect(),
            base64: true,
            more: bytes.len() % 3 != 0,
        }
    }

    /// Where this ends in `text`, if it is there from `at` on, `written` so.
    fn end(&self, text: &[u8], at: usize, written: Written) -> Option<usize> {
        let any = |byte: u8| byte.is_ascii_alphanumeric() || b"+/".contains(&byte);
        let read = |at, space| {
            let (byte, next) = written.read(text, at, space)?;
            let byte = match byte {
                b'-' if self.base64 => b'+',
                b'_' if self.base64 => b'/',
                byte => byte,
            };
            Some((byte, next))
        };
        let mut at = (at, 0);
        for byte in &self.bytes {
            let (is, next) = read(at, *byte == Some(b' '))?;
            if !byte.map_or_else(|| any(is), |byte| byte == is) {
                return None;
            }
            at = next;
        }
        let more = read(at, false).filter(|(byte, _)| self.more && any(*byte));
        Some(more.map_or(at, |(_, next)| next).0)
    }
}

impl Written {
    /// The byte of `text` at `at`, and where the next one is: each where in the text, and how many bytes of the character
    /// escaped there come before. With `space`, a `+` may stand for one.
    fn read(
        self,
        text: &[u8],
        (at, before): (usize, usize),
        space: bool,
    ) -> Option<(u8, (usize, usize))> {
        let rest = text.get(at..)?;
        match self {
            Written::Percent(times) => {
                let (byte, next) = percent(text, at, times, space)?;
                Some((byte, (next, 0)))
            }
            Written::Json => match (escaped(rest), rest) {
                (Some((character, long)), _) => {
                    let mut bytes = [0; 4];
                    let bytes = character.encode_utf8(&mut bytes).as_bytes();
                    let last = before + 1 == bytes.len();
                    let next = if last {
                        (at + long, 0)
                    } else {
                        (at, before + 1)
                    };
                    Some((*bytes.get(before)?, next))
                }
                (None, [b'\\', byte, ..]) => Some((*byte, (at + 2, 0))),
                (None, _) => Some((*rest.first()?, (at + 1, 0))),
            },
        }
    }
}

/// The byte of `text` at `at`, percent-encoded `times` times, and where the next one is. With `space`, a `+` stands for one.
fn percent(text: &[u8], at: usize, times: u8, space: bool) -> Option<(u8, usize)> {
    let Some(times) = times.checked_sub(1) else {
        return Some((*text.get(at)?, at + 1));
    };
    let digit = |at| {
        let (digit, next) = percent(text, at, times, false)?;
        Some((char::from(digit).to_digit(16)?, next))
    };
    let encoded = |at| {
        let (high, at) = digit(at)?;
        let (low, at) = digit(at)?;
        Some((u8::try_from(high * 16 + low).ok()?, at))
    };
    let (byte, next) = percent(text, at, times, space)?;
    match byte {
        b'%' => encoded(next).or(Some((byte, next))),
        b'+' if space => Some((b' ', next)),
        _ => Some((byte, next)),
    }
}

/// The character JSON writes as `\u` and four digits where `text` begins, or as two of those, or a script as `\x` and two,
/// and how long that is.
fn escaped(text: &[u8]) -> Option<(char, usize)> {
    let code = |digits: &[u8]| u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok();
    if let [b'\\', b'x', high, low, ..] = text {
        return Some((char::from_u32(code(&[*high, *low])?.into())?, 4));
    }
    let unit = |at: usize| code(text.get(at..at + 6)?.strip_prefix(b"\\u")?);
    let units = [unit(0)?].into_iter().chain(unit(6));
    let character = char::decode_utf16(units).next()?.ok()?;
    Some((character, character.len_utf16() * 6))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_blanked_however_a_page_writes_it() {
        let secrets = Secrets::default();
        secrets.keep("p\"a s?s>~");
        for written in [
            "p\"a s?s>~",
            r#"p\"a s?s>~"#,
            "p%22a%20s%3Fs%3E~",
            "p%22a+s%3Fs%3E%7E",
            r"p\u0022a s?s\u003e~",
            r"p\x22a s?s\x3E~",
            // As an address in another's query.
            "p%2522a%2520s%253Fs%253E~",
            "p%2522a%2Bs%253Fs%253E%257E",
            // In part, and in small letters.
            "p\"a%20s?s%3e~",
            "cCJhIHM/cz5+",
            "cCJhIHM_cz5-",
            "cCJhIHM%2Fcz5%2B",
        ] {
            let said = secrets.blank(format!("user=mé&pass={written}&go=1"));
            assert_eq!(said, format!("user=mé&pass={BLANK}&go=1"), "{written}");
        }
        // `u:` and `me:` before it, and `;` after: a letter that is in part of another byte goes too.
        for (written, blanked) in [
            ("dTpwImEgcz9zPn4=", "dT[secret]="),
            ("bWU6cCJhIHM/cz5+Ow==", "bWU6[secret]Ow=="),
            ("bTpwImEgcz9zPn47", "bT[secret]7"),
            ("dXM6cCJhIHM/cz5+", "dXM6[secret]"),
            ("dXNlOnAiYSBzP3M+fjs=", "dXNlO[secret]s="),
        ] {
            assert_eq!(secrets.blank(written.to_owned()), blanked);
        }
        assert_eq!(secrets.blank("p\"a s?s>".to_owned()), "p\"a s?s>");

        // Characters JSON writes as one escape, or as two, and a secret that looks encoded itself.
        secrets.keep("clé🐎 50%25");
        for written in [
            r#""cl\u00e9\ud83d\uDC0E 50%25""#,
            "\"clé🐎 50%25\"",
            "\"cl%C3%A9%F0%9F%90%8E+50%2525\"",
        ] {
            assert_eq!(secrets.blank(written.to_owned()), "\"[secret]\"");
        }

        // A number, as an input of numbers tells it.
        secrets.keep("12345678901");
        for written in ["12345678901", "12345678848"] {
            assert_eq!(secrets.blank(written.to_owned()), BLANK);
        }
    }
}
