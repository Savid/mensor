//! Many lines told in few: lines of a source that differ only in their numbers and ids are one kind. A kind is told
//! once, with an example and a count; later lines of it are only counted, so what is new stands out.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::{BuildHasher, RandomState};

/// Most kinds told apart of one source; the lines of any others are only counted.
pub(crate) const KINDS_MAX: usize = 1000;
/// How many lines of a kind that is not told make it a usual one.
const USUAL: u64 = 10;
/// Most bytes shown of a kind's example: its beginning and its end.
const HEAD: usize = 240;
const TAIL: usize = 160;

/// One kind of line, and its lines since kinds were last told.
#[derive(Clone, Debug, Default)]
pub(crate) struct Kind {
    pub(crate) count: u64,
    /// The first and the newest line: each one's place in the timeline, and when it came.
    pub(crate) first: (u64, u64),
    pub(crate) last: (u64, u64),
    /// The newest line's text, cut.
    pub(crate) text: String,
    /// What tells it from others, once it is told.
    pub(crate) id: Id,
    /// Whether it was told, and whether it is no news: told, or passed over.
    told: bool,
    known: bool,
}

/// The lines that are the same but for their numbers: a kind for each combination of what may be statuses.
#[derive(Default)]
struct Shape {
    /// The numbers, by place, that have been something no status is, such as a duration's. They tell no kinds apart.
    plain: Vec<bool>,
    kinds: HashMap<Vec<u8>, Kind>,
}

/// What tells a kind of one source from another: its shape's hash, and what may be statuses.
pub(crate) type Id = (u64, Vec<u8>);

/// What a line is to its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Newness {
    New,
    Known,
    /// The source has printed more kinds than are told apart, and this may be another.
    Unjudged,
}

/// Lines that are only counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rest {
    pub(crate) lines: u64,
    pub(crate) kinds: usize,
    /// The places of the first and the last of them.
    pub(crate) first: u64,
    pub(crate) last: u64,
}

impl Rest {
    fn add(&mut self, lines: u64, first: u64, last: u64) {
        self.first = if self.lines == 0 {
            first
        } else {
            self.first.min(first)
        };
        self.last = self.last.max(last);
        self.lines += lines;
    }
}

/// Every kind of line one source has printed, as far as they were looked at.
#[derive(Default)]
pub(crate) struct Digest {
    /// By the hash of their shape, which is as long as a line.
    shapes: HashMap<u64, Shape>,
    hasher: RandomState,
    kinds: usize,
    /// The lines since kinds were last told that are of none kept.
    others: Rest,
}

/// What digests tell: the kinds not told before that were asked for, and how much else there was.
#[derive(Default)]
pub(crate) struct Told {
    pub(crate) new: Vec<(String, Kind)>,
    /// The lines of kinds told before, and how many kinds.
    pub(crate) known: (u64, usize),
    /// By source, the lines of new kinds that are not told.
    pub(crate) more: Vec<(String, Rest)>,
}

impl Digest {
    /// Counts a line, and says what it is.
    pub(crate) fn add(&mut self, n: u64, at: u64, text: &str) -> Newness {
        self.count(n, at, text).map_or(Newness::Unjudged, |kind| {
            if kind.known {
                Newness::Known
            } else {
                Newness::New
            }
        })
    }

    /// Takes a line as told, without counting it.
    pub(crate) fn show(&mut self, n: u64, at: u64, text: &str) {
        if let Some(kind) = self.count(n, at, text) {
            kind.count -= 1;
            (kind.told, kind.known) = (true, true);
        }
    }

    /// Makes every kind so far no news.
    pub(crate) fn learn(&mut self) {
        let shapes = self.shapes.values_mut();
        shapes
            .flat_map(|s| s.kinds.values_mut())
            .for_each(|k| k.known = true);
    }

    /// What kind a line is, as far as is known, and whether that is no news.
    pub(crate) fn kind(&self, text: &str) -> (Id, bool) {
        let (shape, mut digits) = shape(text);
        let key = self.hasher.hash_one(&shape);
        let shape = self.shapes.get(&key);
        for (digit, _) in (digits.iter_mut())
            .zip(shape.iter().flat_map(|s| &s.plain))
            .filter(|(_, plain)| **plain)
        {
            *digit = 0;
        }
        let known = shape
            .and_then(|s| s.kinds.get(&digits))
            .is_some_and(|k| k.known);
        ((key, digits), known)
    }

    /// Whether it tells no more kinds apart.
    pub(crate) fn full(&self) -> bool {
        self.kinds >= KINDS_MAX
    }

    fn count(&mut self, n: u64, at: u64, text: &str) -> Option<&mut Kind> {
        let (shape, mut digits) = shape(text);
        let key = self.hasher.hash_one(&shape);
        let full = self.full();
        if full && !self.shapes.contains_key(&key) {
            self.others.add(1, n, n);
            return None;
        }
        let shape = self.shapes.entry(key).or_default();
        shape.plain.resize(digits.len(), false);
        let mut wider = false;
        for (plain, digit) in shape.plain.iter_mut().zip(&mut digits) {
            wider |= *digit == 0 && !*plain;
            *plain |= *digit == 0;
            if *plain {
                *digit = 0;
            }
        }
        // A place that turns out to hold any number makes one kind of those it told apart.
        if wider && !shape.kinds.is_empty() {
            self.kinds -= shape.kinds.len();
            for (mut digits, kind) in std::mem::take(&mut shape.kinds) {
                for (_, digit) in shape.plain.iter().zip(&mut digits).filter(|(p, _)| **p) {
                    *digit = 0;
                }
                shape.kinds.entry(digits).or_default().merge(kind);
            }
            self.kinds += shape.kinds.len();
        }
        if !shape.kinds.contains_key(&digits) {
            if full {
                self.others.add(1, n, n);
                return None;
            }
            self.kinds += 1;
        }
        let kind = shape.kinds.entry(digits).or_default();
        if kind.count == 0 {
            kind.first = (n, at);
        }
        kind.count += 1;
        kind.last = (n, at);
        kind.text.clear();
        cut(&mut kind.text, text);
        Some(kind)
    }
}

/// Tells the kinds not told before, `most` in all, of each source in turn those of the fewest lines, so that none
/// crowds out another; and begins to count again.
pub(crate) fn tell<'a>(
    digests: impl Iterator<Item = (&'a str, &'a mut Digest)>,
    most: usize,
) -> Told {
    let mut told = Told::default();
    let mut new = Vec::new();
    for (source, digest) in digests {
        let rest = std::mem::take(&mut digest.others);
        let mut kinds = Vec::new();
        let shapes = digest.shapes.iter_mut();
        let all = shapes.flat_map(|(key, s)| s.kinds.iter_mut().map(|(d, k)| (*key, d, k)));
        for (key, digits, kind) in all {
            match kind.count {
                0 => {}
                _ if kind.told => {
                    told.known.0 += std::mem::take(&mut kind.count);
                    told.known.1 += 1;
                }
                _ => {
                    kind.id = (key, digits.clone());
                    kinds.push(kind);
                }
            }
        }
        kinds.sort_unstable_by_key(|k| (k.count, Reverse(k.last.0)));
        new.push((source, rest, kinds.into_iter()));
    }
    let mut left = most;
    while left > 0 {
        let before = left;
        for (source, _, kinds) in &mut new {
            if left > 0
                && let Some(kind) = kinds.next()
            {
                left -= 1;
                told.new.push(((*source).to_owned(), kind.clone()));
                (kind.count, kind.told, kind.known) = (0, true, true);
            }
        }
        if left == before {
            break;
        }
    }
    for (source, mut rest, kinds) in new {
        for kind in kinds {
            rest.add(kind.count, kind.first.0, kind.last.0);
            rest.kinds += 1;
            // What is not told is still new when it comes again, unless it is what the source prints all the time.
            kind.known |= kind.count >= USUAL;
            kind.count = 0;
        }
        if rest.lines > 0 {
            told.more.push((source.to_owned(), rest));
        }
    }
    told.new.sort_unstable_by_key(|(_, k)| k.first.0);
    told
}

impl Kind {
    fn merge(&mut self, other: Kind) {
        let first = match (self.count, other.count) {
            (0, _) => other.first,
            (_, 0) => self.first,
            _ => self.first.min(other.first),
        };
        let (count, told) = (self.count + other.count, self.told || other.told);
        let known = self.known || other.known;
        if other.last > self.last {
            *self = other;
        }
        (self.count, self.first, self.told, self.known) = (count, first, told, known);
    }
}

/// Appends `text` to `out`, but the middle of a long one, saying how much that was.
pub(crate) fn cut(out: &mut String, text: &str) {
    if text.len() <= HEAD + TAIL + 40 {
        out.push_str(text);
        return;
    }
    let head = harness_kit::reply::clip(text, HEAD);
    let mut tail = text.len() - TAIL;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    out.push_str(head);
    let _ = write!(out, " …({} bytes)… ", tail - head.len());
    out.push_str(text.get(tail..).unwrap_or_default());
}

/// `text` with each number, id, date and address written `#`, and for each `#` what tells kinds apart: the first digit
/// of what may be a status, a number from 100 to 599, 000 or 0 that stands alone, or else 0. So a 500 is not of a kind
/// with a 200.
fn shape(text: &str) -> (String, Vec<u8>) {
    let joint = |c: char| matches!(c, '.' | ':' | ',' | '-' | '_');
    let digit = |c: char| c.is_ascii_digit();
    let mut out = String::with_capacity(text.len());
    let mut digits = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if !c.is_ascii_alphanumeric() {
            out.push(c);
            rest = rest.get(c.len_utf8()..).unwrap_or_default();
            continue;
        }
        let end = rest.find(|c: char| !c.is_ascii_alphanumeric());
        let (word, after) = rest.split_at(end.unwrap_or(rest.len()));
        rest = after;
        // What follows a number and a joint is of the same value, as a date's parts are: they are one `#`.
        let joined = out.strip_suffix(joint).is_some_and(|o| o.ends_with('#'));
        let goes_on = after
            .strip_prefix(joint)
            .is_some_and(|a| a.starts_with(digit));
        // Of an id in hexadecimal, or of its groups, some have no digit.
        let hex = word.bytes().all(|b| b.is_ascii_hexdigit());
        let id = hex && (word.len() >= 7 || word.len() >= 4 && joined && out.ends_with('-'));
        if !word.contains(digit) && !id {
            out.push_str(word);
        } else if joined {
            out.pop();
            if let Some(last) = digits.last_mut() {
                *last = 0;
            }
        } else {
            // Capitals before a number are a word of their own, such as a level's: E1224, SIG11.
            let number = word.trim_start_matches(|c: char| c.is_ascii_uppercase());
            if number.bytes().all(|b| b.is_ascii_digit()) {
                out.push_str(&word[..word.len() - number.len()]);
            }
            out.push('#');
            digits.push(match word.as_bytes() {
                [first @ b'1'..=b'5', b'0'..=b'9', b'0'..=b'9'] if !goes_on => *first,
                [b'0'] | [b'0', b'0', b'0'] if !goes_on => b'0',
                _ => 0,
            });
        }
    }
    (out, digits)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a digest tells of `lines`, two kinds at most.
    fn told(digest: &mut Digest, lines: &[&str]) -> Told {
        for (n, line) in (1..).zip(lines) {
            digest.add(n, 0, line);
        }
        tell(std::iter::once(("a", digest)), 2)
    }

    /// The kinds told as new, each with its count and example.
    fn new(told: &Told) -> Vec<(u64, &str)> {
        let new = told.new.iter();
        new.map(|(_, k)| (k.count, k.text.as_str())).collect()
    }

    #[test]
    fn lines_that_differ_in_numbers_and_ids_are_one_kind_told_once() {
        let mut digest = Digest::default();
        let lines = [
            "2026-12-24T15:45:05.123Z req 0b9d1c2e-cdda-4f1e-9bad-aabbccddeeff 10.0.0.123:80 up in 1.5ms",
            "2026-12-25T01:02:03,456Z req deadbeef-1c2e-4f1e-abcd-0b9d1c2e3f4a 172.16.1.9:8443 up in 35ms",
            "pool exhausted",
        ];
        let first = told(&mut digest, &lines);
        assert_eq!(new(&first), [(2, lines[1]), (1, lines[2])]);
        assert_eq!(first.known, (0, 0));
        let second = told(&mut digest, &[lines[0], lines[1], "a", "b", "c", "c"]);
        assert_eq!(new(&second), [(1, "a"), (1, "b")]);
        assert_eq!(second.known, (2, 1));
        let rest = Rest {
            lines: 2,
            kinds: 1,
            first: 5,
            last: 6,
        };
        assert_eq!(second.more, [("a".to_owned(), rest)]);
        // What was only counted is still new when it comes again, unless it is a usual line.
        assert_eq!(digest.add(9, 0, "c"), Newness::New);
        let many = ["a", "b", "x", "y"].into_iter().chain(["usual"; 10]);
        told(&mut digest, &many.collect::<Vec<_>>());
        assert_eq!(digest.add(9, 0, "usual"), Newness::Known);
    }

    #[test]
    fn a_status_tells_kinds_apart_and_a_duration_does_not() {
        let mut digest = Digest::default();
        let line = |status: &str, ms: u32| format!("{{\"status\":{status},\"ms\":{ms}}}");
        let few = [line("200", 120), line("200", 340), line("200", 7)];
        let first = told(&mut digest, &few.each_ref().map(String::as_str));
        assert_eq!(new(&first), [(3, few[2].as_str())]);
        assert_eq!(digest.add(9, 0, &line("204", 480)), Newness::Known);
        // A request that timed out has the status 000, and a 503 is still told from a 200.
        for status in ["000", "503"] {
            assert_eq!(digest.add(9, 0, &line(status, 120)), Newness::New);
        }
    }

    #[test]
    fn a_kind_is_told_by_the_whole_line_and_its_level() {
        let mut digest = Digest::default();
        let long = "x ".repeat(2000);
        for (line, newness) in [
            (format!("{long}served"), Newness::New),
            (format!("{long}lost"), Newness::New),
            ("I1224 sync.go:12] reconcile".to_owned(), Newness::New),
            ("F1225 sync.go:12] reconcile".to_owned(), Newness::New),
        ] {
            assert_eq!(digest.add(1, 0, &line), newness, "{line}");
        }
        let told = told(&mut digest, &[]);
        assert!(told.new.iter().all(|(_, k)| k.text.len() < 500));
    }

    #[test]
    fn past_the_most_kinds_a_line_is_not_judged_and_is_counted() {
        let mut digest = Digest::default();
        let word = |i: usize| -> String {
            let letter = |d: usize| char::from(b'g' + u8::try_from(d % 16).unwrap());
            [letter(i / 256), letter(i / 16), letter(i)]
                .iter()
                .collect()
        };
        for i in 0..KINDS_MAX {
            assert_eq!(digest.add(i as u64, 0, &word(i)), Newness::New);
        }
        assert_eq!(digest.add(5000, 0, &word(KINDS_MAX)), Newness::Unjudged);
        assert_eq!(digest.add(5001, 0, &word(0)), Newness::New);
        let told = told(&mut digest, &[]);
        assert_eq!(told.more[0].1.lines, KINDS_MAX as u64);
    }

    #[test]
    fn no_source_crowds_another_out() {
        let (mut loud, mut quiet) = (Digest::default(), Digest::default());
        for (n, line) in (1..).zip(["a", "b", "c", "d"]) {
            loud.add(n, 0, line);
        }
        for n in 5..9 {
            quiet.add(n, 0, "upstream timed out");
        }
        let told = tell([("loud", &mut loud), ("quiet", &mut quiet)].into_iter(), 2);
        let sources: Vec<&str> = told.new.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(sources, ["loud", "quiet"]);
    }
}
