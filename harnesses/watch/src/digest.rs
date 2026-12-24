//! Many lines told in few: lines of one source that differ only in their numbers and ids are one kind. A kind is told
//! once, with an example and a count; later lines of it are only counted, so what is new stands out.

use std::collections::HashMap;

use harness_kit::reply::clip;

/// Most bytes of a line that tell its kind.
const KIND_MAX: usize = 200;
/// Most kinds told apart; the lines of any others are only counted.
const KINDS_MAX: usize = 4000;

/// One kind of line, and its lines since kinds were last told.
#[derive(Clone, Debug, Default)]
pub(crate) struct Kind {
    pub(crate) count: u64,
    /// The newest line: its place in the timeline, when it came and its text.
    pub(crate) n: u64,
    pub(crate) at: u64,
    pub(crate) text: String,
    told: bool,
}

/// The lines of a source that are the same but for their numbers: a kind for each combination of what may be statuses.
#[derive(Default)]
struct Shape {
    /// The numbers, by place, that have been something no status is, such as a duration's. They tell no kinds apart.
    plain: Vec<bool>,
    kinds: HashMap<Vec<u8>, Kind>,
}

/// Every kind of line seen, by source and shape.
#[derive(Default)]
pub(crate) struct Digest {
    shapes: HashMap<(String, String), Shape>,
    kinds: usize,
    /// How many lines came since kinds were last told that are of none kept.
    others: u64,
}

/// What a digest tells: the kinds not told before that it was asked for, and how much else there was.
pub(crate) struct Told {
    pub(crate) new: Vec<(String, Kind)>,
    /// The lines of kinds told before, and how many kinds.
    pub(crate) known: (u64, usize),
    /// The lines of new kinds that were not asked for, and how many kinds.
    pub(crate) more: (u64, usize),
}

impl Digest {
    /// Counts a line: whether it is of a kind never counted before.
    pub(crate) fn add(&mut self, source: &str, n: u64, at: u64, text: &str) -> bool {
        let (shape, mut digits) = shape(text);
        let full = self.kinds >= KINDS_MAX;
        let shape = self.shapes.entry((source.to_owned(), shape)).or_default();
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
        if full && !shape.kinds.contains_key(&digits) {
            self.others += 1;
            return false;
        }
        let kinds = shape.kinds.len();
        let kind = shape.kinds.entry(digits).or_default();
        kind.count += 1;
        (kind.n, kind.at) = (n, at);
        kind.text.clear();
        kind.text.push_str(text);
        let first = shape.kinds.len() > kinds;
        self.kinds += usize::from(first);
        first
    }

    /// Tells the kinds not told before, the `most` of the fewest lines, and begins to count again.
    pub(crate) fn tell(&mut self, most: usize) -> Told {
        let mut told = Told {
            new: Vec::new(),
            known: (0, 0),
            more: (self.others, 0),
        };
        self.others = 0;
        let mut new = Vec::new();
        for ((source, _), shape) in &mut self.shapes {
            for kind in shape.kinds.values_mut().filter(|k| k.count > 0) {
                if kind.told {
                    told.known.0 += std::mem::take(&mut kind.count);
                    told.known.1 += 1;
                } else {
                    new.push((source, kind));
                }
            }
        }
        new.sort_unstable_by_key(|(_, k)| (k.count, std::cmp::Reverse(k.n)));
        for (i, (source, kind)) in new.into_iter().enumerate() {
            if i < most {
                kind.told = true;
                told.new.push((source.clone(), kind.clone()));
            } else {
                told.more.0 += kind.count;
                told.more.1 += 1;
            }
            kind.count = 0;
        }
        told
    }

    /// Forgets the kinds of `source`.
    pub(crate) fn forget(&mut self, source: &str) {
        self.shapes.retain(|(s, _), _| s != source);
        self.kinds = self.shapes.values().map(|s| s.kinds.len()).sum();
    }
}

impl Kind {
    fn merge(&mut self, other: Kind) {
        let (count, told) = (self.count + other.count, self.told || other.told);
        if other.n > self.n {
            *self = other;
        }
        (self.count, self.told) = (count, told);
    }
}

/// `text` with each number, id, date and address written `#`, and for each `#` the first digit of what may be a status,
/// a number from 100 to 599 that stands alone, or 0: a 500 is not of a kind with a 200. Only the first `KIND_MAX` bytes
/// count.
fn shape(text: &str) -> (String, Vec<u8>) {
    let joint = |c: char| matches!(c, '.' | ':' | ',' | '-' | '_');
    let digit = |c: char| c.is_ascii_digit();
    let mut out = String::with_capacity(text.len().min(KIND_MAX));
    let mut digits = Vec::new();
    let mut rest = clip(text, KIND_MAX);
    while let Some(c) = rest.chars().next() {
        if !c.is_ascii_alphanumeric() {
            out.push(c);
            rest = &rest[c.len_utf8()..];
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
        // Of an id in hexadecimal, some have no digit.
        let hex = word.len() >= 7 && word.bytes().all(|b| b.is_ascii_hexdigit());
        if !word.contains(digit) && !hex {
            out.push_str(word);
        } else if joined {
            out.pop();
            if let Some(last) = digits.last_mut() {
                *last = 0;
            }
        } else {
            out.push('#');
            digits.push(match word.as_bytes() {
                [first @ b'1'..=b'5', b'0'..=b'9', b'0'..=b'9'] if !goes_on => *first,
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
            digest.add("a", n, 0, line);
        }
        digest.tell(2)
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
            "2026-12-24T15:45:05.123Z pod-64bc5755d5-x 10.0.0.123:80 up in 1.5ms",
            "2026-12-25T01:02:03,456Z pod-deadbeef-x 172.16.1.9:8443 up in 35ms",
            "pool exhausted",
        ];
        let first = told(&mut digest, &lines);
        assert_eq!(new(&first), [(1, lines[2]), (2, lines[1])]);
        assert_eq!(first.known, (0, 0));
        let second = told(&mut digest, &[lines[0], lines[1], "a", "b", "c", "c"]);
        assert_eq!(new(&second), [(1, "b"), (1, "a")]);
        assert_eq!((second.known, second.more), ((2, 1), (2, 1)));
        // What was only counted is still new when it comes again.
        assert_eq!(new(&told(&mut digest, &["c"])), [(1, "c")]);
    }

    #[test]
    fn a_status_tells_kinds_apart_and_a_duration_does_not() {
        let mut digest = Digest::default();
        let line = |status: u32, ms: u32| format!("{{\"status\":{status},\"ms\":{ms}}}");
        let few = [line(200, 120), line(200, 340), line(200, 7)];
        let first = told(&mut digest, &few.each_ref().map(String::as_str));
        assert_eq!(new(&first), [(3, few[2].as_str())]);
        let failed = line(503, 120);
        let second = told(&mut digest, &[&line(204, 480), &failed]);
        assert_eq!(new(&second), [(1, failed.as_str())]);
        assert_eq!(second.known, (1, 1));
    }

    #[test]
    fn every_line_is_counted_when_there_are_too_many_kinds() {
        let mut digest = Digest::default();
        let word = |i: usize| -> String {
            let letter = |d: usize| char::from(b'a' + u8::try_from(d % 26).unwrap());
            [letter(i / 676), letter(i / 26), letter(i)]
                .iter()
                .collect()
        };
        for i in 0..KINDS_MAX + 5 {
            digest.add("a", i as u64, 0, &word(i));
        }
        let told = digest.tell(10);
        assert_eq!(
            (told.new.len(), told.more),
            (10, (KINDS_MAX as u64 - 5, KINDS_MAX - 10))
        );
    }
}
