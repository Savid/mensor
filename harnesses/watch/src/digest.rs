//! Many lines told in few: lines of a source that differ only in their numbers and ids are one kind. A kind is told
//! once, with an example and a count; later lines of it are only counted, so what is new stands out.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::{BuildHasher, RandomState};

/// Most kinds of one source that are remembered: past them, the one not seen for longest is forgotten.
pub(crate) const KINDS_MAX: usize = 1000;
/// How many lines of a kind since kinds were last told make it a usual one, which is told in full only once.
const USUAL: u64 = 10;
/// Most usual kinds told at a time, and most bytes shown of each.
const USUAL_MAX: usize = 6;
const USUAL_TEXT: usize = 160;
/// Most numbers of a line that may tell kinds apart.
const DIGITS_MAX: usize = 64;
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
    /// How many lines of it there were when kinds were last told.
    was: u64,
}

/// The lines that are the same but for their numbers: a kind for each combination of what may be statuses.
#[derive(Clone, Default)]
struct Shape {
    /// The numbers, by place, that have been something no status is, such as a duration's. They tell no kinds apart.
    plain: Vec<bool>,
    kinds: HashMap<Vec<u8>, Kind>,
}

/// What tells a kind of one source from another: its shape's hash, and what may be statuses.
pub(crate) type Id = (u64, Vec<u8>);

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
#[derive(Clone, Default)]
pub(crate) struct Digest {
    /// By the hash of their shape, which is as long as a line.
    shapes: HashMap<u64, Shape>,
    hasher: RandomState,
    kinds: usize,
    /// The lines since kinds were last told that are of kinds forgotten.
    forgotten: Rest,
}

/// What digests tell: the kinds that were asked for, and how much else there was.
#[derive(Default)]
pub(crate) struct Told {
    pub(crate) kinds: Vec<(String, Kind)>,
    /// The lines of kinds told before that are only counted, and how many kinds.
    pub(crate) known: (u64, usize),
    /// By source, the lines of new kinds that are not told.
    pub(crate) more: Vec<(String, Rest)>,
}

impl Digest {
    /// Counts a line: whether it is of a kind that is news.
    pub(crate) fn add(&mut self, n: u64, at: u64, text: &str) -> bool {
        !self.count(n, at, text).known
    }

    /// Takes a line as told, without counting it.
    pub(crate) fn show(&mut self, n: u64, at: u64, text: &str) {
        let kind = self.count(n, at, text);
        kind.count -= 1;
        (kind.told, kind.known) = (true, true);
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

    fn count(&mut self, n: u64, at: u64, text: &str) -> &mut Kind {
        let (shape, mut digits) = shape(text);
        let key = self.hasher.hash_one(&shape);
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
            self.kinds += 1;
            if self.kinds > KINDS_MAX {
                self.forget();
            }
        }
        let shape = self.shapes.entry(key).or_default();
        let kind = shape.kinds.entry(digits).or_default();
        if kind.count == 0 {
            kind.first = (n, at);
        }
        kind.text.clear();
        cut(&mut kind.text, text);
        kind.count += 1;
        kind.last = (n, at);
        kind
    }

    /// Forgets the kind not seen for longest, but for its lines since kinds were last told.
    fn forget(&mut self) {
        let of = |(key, s): (&u64, &Shape)| {
            let oldest = s.kinds.iter().min_by_key(|(_, k)| k.last)?;
            Some((oldest.1.last, *key, oldest.0.clone()))
        };
        let Some((_, key, digits)) = self.shapes.iter().filter_map(of).min() else {
            return;
        };
        let Some(shape) = self.shapes.get_mut(&key) else {
            return;
        };
        if let Some(kind) = shape.kinds.remove(&digits) {
            self.kinds -= 1;
            if kind.count > 0 {
                self.forgotten.add(kind.count, kind.first.0, kind.last.0);
                self.forgotten.kinds += 1;
            }
        }
        if shape.kinds.is_empty() {
            self.shapes.remove(&key);
        }
    }
}

/// Tells `most` kinds in all, of each source in turn, so that none crowds out another: those not told before first,
/// and those of the fewest lines; then, if `known` are to be told, those told before; and of the usual ones a few, in
/// short, those whose lines rose the most first. Then it begins to count again.
pub(crate) fn tell<'a>(
    digests: impl Iterator<Item = (&'a str, &'a mut Digest)>,
    most: usize,
    known: bool,
) -> Told {
    let mut told = Told::default();
    let mut all = Vec::new();
    for (source, digest) in digests {
        let rest = std::mem::take(&mut digest.forgotten);
        let shapes = digest.shapes.iter_mut();
        let kinds = shapes.flat_map(|(key, s)| s.kinds.iter_mut().map(|(d, k)| (*key, d, k)));
        let mut kinds: Vec<_> = kinds.filter(|(.., k)| k.count > 0).collect();
        // How many times the lines there were make those there are tells, whatever the time between, what rose.
        let rose = |k: &Kind| u64::MAX - k.count.saturating_mul(1000) / (k.was + 1);
        let order = |k: &Kind| if k.rank() == 2 { rose(k) } else { k.count };
        kinds.sort_unstable_by_key(|(.., k)| (k.rank(), order(k), Reverse(k.last)));
        all.push((source, rest, kinds.into_iter().peekable()));
    }
    // What is new comes first, of every source, and then what is known.
    for rank in 0..if known { 3 } else { 1 } {
        let most = if rank == 2 {
            most.min(told.kinds.len() + USUAL_MAX)
        } else {
            most
        };
        loop {
            let before = told.kinds.len();
            for (source, _, kinds) in &mut all {
                if told.kinds.len() < most
                    && let Some((key, digits, kind)) = kinds.next_if(|(.., k)| k.rank() == rank)
                {
                    kind.id = (key, digits.clone());
                    let mut tells = kind.clone();
                    if rank == 2 && tells.text.len() > USUAL_TEXT {
                        let kept = harness_kit::reply::clip(&tells.text, USUAL_TEXT).len();
                        tells.text.truncate(kept);
                        tells.text.push('…');
                    }
                    told.kinds.push(((*source).to_owned(), tells));
                    (kind.told, kind.known) = (true, true);
                    (kind.was, kind.count) = (kind.count, 0);
                }
            }
            if told.kinds.len() == before {
                break;
            }
        }
    }
    for (source, mut rest, kinds) in all {
        for (.., kind) in kinds {
            if kind.told {
                told.known.0 += kind.count;
                told.known.1 += 1;
            } else {
                rest.add(kind.count, kind.first.0, kind.last.0);
                rest.kinds += 1;
                // It is still new when it comes again, unless it is what the source prints all the time.
                kind.known |= kind.count >= USUAL;
            }
            (kind.was, kind.count) = (kind.count, 0);
        }
        if rest.lines > 0 {
            told.more.push((source.to_owned(), rest));
        }
    }
    told.kinds.sort_unstable_by_key(|(_, k)| k.first.0);
    told
}

impl Kind {
    /// 0 if it was not told yet, 1 if it was, and 2 if it is a usual one too.
    fn rank(&self) -> usize {
        usize::from(self.told) + usize::from(self.told && self.count >= USUAL)
    }

    fn merge(&mut self, other: Kind) {
        if self.count == 0 || other.count > 0 && other.first < self.first {
            self.first = other.first;
        }
        if other.last > self.last {
            (self.last, self.text) = (other.last, other.text);
        }
        self.count += other.count;
        self.was += other.was;
        self.told |= other.told;
        self.known |= other.known;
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
        if !c.is_alphanumeric() {
            out.push(c);
            rest = rest.get(c.len_utf8()..).unwrap_or_default();
            continue;
        }
        let end = rest.find(|c: char| !c.is_alphanumeric());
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
    digits.truncate(DIGITS_MAX);
    digits.shrink_to_fit();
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
        tell(std::iter::once(("a", digest)), 2, true)
    }

    /// The kinds told, each with its count and example.
    fn kinds(told: &Told) -> Vec<(u64, &str)> {
        let kinds = told.kinds.iter();
        kinds.map(|(_, k)| (k.count, k.text.as_str())).collect()
    }

    #[test]
    fn lines_that_differ_in_numbers_and_ids_are_one_kind() {
        let mut digest = Digest::default();
        let lines = [
            "2026-12-24T15:45:05.123Z req 0b9d1c2e-cdda-4f1e-9bad-aabbccddeeff 10.0.0.123:80 up in 1.5ms",
            "2026-12-25T01:02:03,456Z req deadbeef-1c2e-4f1e-abcd-0b9d1c2e3f4a 172.16.1.9:8443 up in 850µs",
            "pool exhausted",
        ];
        let first = told(&mut digest, &lines);
        assert_eq!(kinds(&first), [(2, lines[1]), (1, lines[2])]);
        // What is new goes before what is known, and what is not told is still new.
        let second = told(&mut digest, &[lines[0], "a", "b", "c", "c"]);
        assert_eq!(kinds(&second), [(1, "a"), (1, "b")]);
        assert_eq!(second.known, (1, 1));
        let rest = Rest {
            lines: 2,
            kinds: 1,
            first: 4,
            last: 5,
        };
        assert_eq!(second.more, [("a".to_owned(), rest)]);
        assert!(digest.add(9, 0, "c"));
    }

    #[test]
    fn of_usual_lines_those_that_rose_are_told_and_the_rest_are_counted() {
        let mut digest = Digest::default();
        let lines = |errors: usize| {
            let (usual, errors) = (vec!["GET 200"; 100], vec!["no connection"; errors]);
            [usual, errors, vec!["FAIL test 7"]].concat()
        };
        for line in lines(12) {
            digest.add(1, 0, line);
        }
        tell(std::iter::once(("a", &mut digest)), 9, true);
        let again = told(&mut digest, &lines(90));
        assert_eq!(kinds(&again), [(90, "no connection"), (1, "FAIL test 7")]);
        assert_eq!(again.known, (100, 1));
        // One that was never told, being too many, is no news either once it is usual.
        told(&mut digest, &[&["x", "y"], &["z"; 10][..]].concat());
        assert!(!digest.add(9, 0, "z"));
    }

    #[test]
    fn a_status_tells_kinds_apart_and_a_duration_does_not() {
        let mut digest = Digest::default();
        let line = |status: &str, ms: u32| format!("{{\"status\":{status},\"ms\":{ms}}}");
        let few = [line("200", 120), line("200", 340), line("200", 7)];
        let first = told(&mut digest, &few.each_ref().map(String::as_str));
        assert_eq!(kinds(&first), [(3, few[2].as_str())]);
        assert!(!digest.add(9, 0, &line("204", 480)));
        // A request that timed out has the status 000, and a 503 is still told from a 200.
        for status in ["000", "503"] {
            assert!(digest.add(9, 0, &line(status, 120)));
        }
    }

    #[test]
    fn a_kind_is_told_by_the_whole_line_and_its_level() {
        let mut digest = Digest::default();
        let long = "x ".repeat(2000);
        for line in [
            &format!("{long}served"),
            &format!("{long}lost"),
            "I1224 sync.go:12] reconcile",
            "F1225 sync.go:12] reconcile",
        ] {
            assert!(digest.add(1, 0, line), "{line}");
        }
        assert!(
            told(&mut digest, &[])
                .kinds
                .iter()
                .all(|(_, k)| k.text.len() < 500)
        );
    }

    #[test]
    fn past_the_most_kinds_the_one_not_seen_for_longest_is_forgotten_and_its_lines_are_counted() {
        let mut digest = Digest::default();
        let word = |i: usize| -> String {
            let letter = |d: usize| char::from(b'g' + u8::try_from(d % 16).unwrap());
            [letter(i / 256), letter(i / 16), letter(i)]
                .iter()
                .collect()
        };
        for i in 0..=KINDS_MAX {
            digest.add(i as u64, 0, &word(i));
            digest.add(i as u64, 0, "usual");
        }
        assert_eq!(digest.kinds, KINDS_MAX);
        let told = told(&mut digest, &[]);
        let more: u64 = told.more.iter().map(|(_, rest)| rest.lines).sum();
        let shown: u64 = told.kinds.iter().map(|(_, k)| k.count).sum();
        assert_eq!(told.known.0 + more + shown, 2 * (KINDS_MAX as u64 + 1));
        digest.learn();
        assert!(!digest.add(5000, 0, "usual"));
        assert!(!digest.add(5001, 0, &word(KINDS_MAX)));
        assert!(digest.add(5002, 0, &word(0)));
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
        let both = [("loud", &mut loud), ("quiet", &mut quiet)].into_iter();
        let told = tell(both, 2, true);
        let sources: Vec<&str> = told.kinds.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(sources, ["loud", "quiet"]);
    }
}
