//! Exchanges and rules as text.

use std::fmt::Write as _;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use harness_kit::reply::clip;

use crate::frames::Message;
use crate::inflate;
use crate::record::{BODY_MAX, Exchange, Kind, Rule, Side, Talk, close};

/// The most bytes of a target in a line.
const LINE_MAX: usize = 300;
/// The most bytes of each body shown with the rest of its exchange, and alone.
pub(crate) const PART: usize = 1000;
/// The most bytes shown of a head's line.
const HEAD_LINE: usize = 2000;
/// The most bytes shown of what is not text.
const HEX: usize = 64;
pub(crate) const PART_ALONE: usize = 16_000;
/// An exchange's sides, each with the mark its lines begin with.
const SIDES: [(char, &str); 2] = [('>', "request"), ('<', "response")];

/// An exchange in one line.
pub(crate) fn line(x: &Exchange) -> String {
    let mut out = format!(
        "#{} {} {}",
        x.id,
        clock(x, x.began),
        clipped(&x.hidden.text(&x.line), LINE_MAX)
    );
    if let Some(status) = x.status {
        let _ = write!(out, " {status}");
    }
    if let Some(talk) = &x.talk {
        let (sent, got) = (talk.sent, talk.got);
        let _ = write!(out, " WebSocket, {sent} messages sent, {got} received");
    } else {
        if x.request.size > 0 {
            let _ = write!(out, ", sent {} B", x.request.size);
        }
        let _ = write!(out, ", got {} B", x.answer.size);
    }
    if let Some(first) = x.first {
        let _ = write!(out, ", first byte {} ms", first.as_millis());
    }
    let rule = x.rule.as_ref().map(|(rule, _)| rule);
    let _ = match (&x.ended, rule) {
        (Some((took, how)), _) => {
            write!(out, ", {} ms, {}", took.as_millis(), x.hidden.text(how))
        }
        (None, Some(rule)) if x.held => {
            write!(
                out,
                ", held by rule {rule}, {} ms so far",
                x.began.elapsed().as_millis()
            )
        }
        (None, _) => write!(out, ", open, {} ms so far", x.began.elapsed().as_millis()),
    };
    if let (Some(due), Some(rule)) = (x.due, rule) {
        let _ = write!(out, "; rule {rule} acts once {due} B have come");
    }
    // A rule that only delayed it shows nowhere else.
    if let Some((rule, act)) = &x.rule
        && let (Kind::Hold, Some(ms)) = (act.kind, act.ms)
    {
        let _ = write!(out, "; rule {rule} holds {ms} ms");
    }
    out
}

/// A rule in one line.
pub(crate) fn rule(rule: &Rule) -> String {
    let act = &rule.act;
    let mut out = format!("rule {}: ", rule.id);
    let _ = match act.kind {
        Kind::Reset => write!(out, "reset"),
        Kind::Close => write!(out, "close"),
        Kind::Lose => write!(out, "lose the response"),
        Kind::Status => write!(out, "answer {}", act.status.unwrap_or_default()),
        Kind::Hold => write!(out, "hold"),
        Kind::Pass => write!(out, "pass"),
    };
    if let Some(ms) = act.ms {
        let _ = write!(out, " for {ms} ms");
    }
    if let Some(after) = act.after {
        let _ = write!(out, " after {after} B of the response's body");
    } else if matches!(act.kind, Kind::Reset | Kind::Close | Kind::Hold) {
        out.push_str(" before the server gets it");
    }
    let _ = write!(out, ", the next {}", rule.times - rule.taken);
    if let Some(text) = &rule.matches {
        let _ = write!(out, " with {text:?}");
    }
    out
}

/// An exchange's heads, and the start of its bodies, `most` bytes of each, or the last of its messages. A request like one
/// in `shown`, those shown with it, or a response of the same status as one's, is what differs from the latest such.
pub(crate) fn whole(x: &Exchange, shown: &[&Exchange], most: usize) -> String {
    let mut out = line(x);
    out.push_str(&sides(x, &SIDES, shown, most));
    if let Some(talk) = &x.talk {
        out.push('\n');
        out.push_str(&messages(x, talk, None));
    }
    out
}

/// The head and the start of the body of `which` of the sides of `x`.
fn sides(x: &Exchange, which: &[(char, &str)], shown: &[&Exchange], most: usize) -> String {
    let mut out = String::new();
    for &(mark, name) in which {
        let now = x.side(name);
        let mut like = shown.iter().rev().filter(|b| {
            let headed = !b.side(name).head.is_empty() && !now.head.is_empty();
            headed && (name == "request" || b.status == x.status)
        });
        let before = like.clone().find(|b| b.line == x.line).or(like.next());
        let body = x.talk.is_none() && now.size > 0;
        let mut same = false;
        if let Some(b) = before {
            let had = b.side(name);
            same = now.whole() && had.body == now.body && had.coding == now.coding;
            let differs = x.hidden.text(&differs(now, had));
            let but = if differs.is_empty() { "" } else { ", but:" };
            let _ = write!(out, "\n{mark} {name} as #{}'s{but}{differs}", b.id);
            if had.size > 0 && now.size == 0 {
                out.push_str(if differs.is_empty() {
                    ", with no body"
                } else {
                    "\n  no body"
                });
            }
        } else {
            for text in now.head.lines() {
                let _ = write!(out, "\n{mark} {}", clipped(&x.hidden.text(text), HEAD_LINE));
            }
        }
        if body && !same {
            let _ = write!(out, "\n{mark} body, {}", part(x, name, 0, most));
        }
    }
    out
}

/// The lines of the head of `now` that `had` has not, and the names of those it has besides. A date, or a length that is
/// the body's, says nothing its exchange's line does not.
fn differs(now: &Side, had: &Side) -> String {
    let name = |line: &str| {
        line.split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let told = |side: &Side, line: &str| match name(line).as_str() {
        "date" => true,
        "content-length" => line.ends_with(&format!(": {}", side.size)),
        _ => false,
    };
    let mut out = String::new();
    for line in now.head.lines() {
        if !told(now, line) && !had.head.lines().any(|other| other == line) {
            let _ = write!(out, "\n  {}", clipped(line, HEAD_LINE));
        }
    }
    for line in had.head.lines().skip(1) {
        if !told(had, line) && !now.head.lines().any(|other| name(other) == name(line)) {
            let _ = write!(out, "\n  no {}", name(line));
        }
    }
    out
}

/// An exchange that was shown before, `seen` of its messages with it: its line, and what has come since.
pub(crate) fn since(x: &Exchange, seen: u64) -> String {
    let mut out = line(x);
    match &x.talk {
        Some(talk) if talk.sent + talk.got > seen => {
            out.push('\n');
            out.push_str(&messages(x, talk, Some(seen + 1)));
        }
        None if x.ended.is_some() => out.push_str(&sides(x, &SIDES[1..], &[], PART)),
        _ => {}
    }
    out
}

/// One side of an exchange alone, from the byte `from` of its body, its head too if that is the first.
pub(crate) fn alone(x: &Exchange, name: &str, from: usize) -> String {
    let mut out = String::new();
    if from == 0 {
        for text in x.side(name).head.lines() {
            let _ = writeln!(out, "{}", clipped(&x.hidden.text(text), HEAD_LINE));
        }
    }
    let _ = write!(out, "body, {}", part(x, name, from, PART_ALONE));
    out
}

/// One side's body from the byte `from`, at most `most` bytes of it: its size, then it.
fn part(x: &Exchange, name: &str, from: usize, most: usize) -> String {
    let side = x.side(name);
    let mut out = format!("{} B", side.size);
    if side.body.is_empty() {
        out.push_str(if side.dropped || side.size > 0 {
            ", no longer kept"
        } else {
            ""
        });
        return out;
    }
    let inflated;
    let mut kept = side.body.as_slice();
    if !matches!(side.coding.as_str(), "" | "identity") {
        let Some(plain) = inflate::body(&side.coding, kept, BODY_MAX) else {
            let _ = write!(out, " of {}, which is not read here", side.coding);
            return out;
        };
        let _ = write!(out, " of {}, {} B unpacked", side.coding, plain.len());
        inflated = plain;
        kept = &inflated;
    }
    if side.size > side.body.len() as u64 {
        let _ = write!(out, ", the first {} B kept", side.body.len());
    }
    let mut hidden = x.hidden.clone();
    let looser;
    if side.loose {
        looser = hidden.loose(kept);
        kept = &looser;
    }
    let kept = hidden.mask(kept);
    let Some(text) = text(&kept) else {
        let rest = kept.get(from..).unwrap_or_default();
        let _ = write!(out, ", not text; from byte {from}:{}", hex(rest));
        return out;
    };
    if from >= text.len() && from > 0 {
        let _ = write!(out, ", nothing from byte {from} on");
        return out;
    }
    let mut start = from;
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    // A little more is shown rather than asked for.
    let most = if text.len() - start <= most + most / 2 {
        text.len()
    } else {
        most
    };
    let shown = clip(&text[start..], most);
    let _ = write!(
        out,
        "{}:\n{}",
        if start > 0 {
            format!(", from byte {start}")
        } else {
            String::new()
        },
        plain(shown)
    );
    let next = start + shown.len();
    if next < text.len() {
        let _ = write!(
            out,
            "\n[{} B more: show --exchange {} --part {name} --from {next}]",
            text.len() - next,
            x.id
        );
    }
    out
}

/// A WebSocket's messages, one a line: from number `from` on, or the last that fit.
pub(crate) fn messages(x: &Exchange, talk: &Talk, from: Option<u64>) -> String {
    let all = talk.sent + talk.got;
    let first = all + 1 - talk.messages.len() as u64;
    let mut lines: Vec<(u64, String)> = (talk.messages.iter().zip(first..))
        .filter(|(_, number)| from.is_none_or(|from| *number >= from))
        .map(|((at, client, message), number)| {
            let mark = if *client { '>' } else { '<' };
            let text = format!("{mark} {number} {} {}", clock(x, *at), says(x, message));
            (number, text)
        })
        .collect();
    let mut room = if from.is_some() { PART_ALONE } else { 4 * PART };
    let mut fits = |text: &str| {
        let fits = text.len() < room;
        room = room.saturating_sub(text.len());
        fits
    };
    if from.is_some() {
        let fit = lines.iter().take_while(|(_, text)| fits(text)).count();
        if let Some((next, _)) = lines.get(fit) {
            let more = format!(
                "[{} more: show --exchange {} --from {next}]",
                lines.len() - fit,
                x.id
            );
            lines.truncate(fit);
            lines.push((0, more));
        }
    } else {
        let fit = lines
            .iter()
            .rev()
            .take_while(|(_, text)| fits(text))
            .count();
        lines.drain(..lines.len() - fit);
        let before = all - fit as u64;
        if before > 0 {
            let from = before.saturating_sub(19).max(first);
            lines.insert(
                0,
                (
                    0,
                    format!("[{before} earlier: show --exchange {} --from {from}]", x.id),
                ),
            );
        }
    }
    let lines: Vec<String> = lines.into_iter().map(|(_, text)| text).collect();
    lines.join("\n")
}

fn says(x: &Exchange, message: &Message) -> String {
    let head = format!("{} {} B", message.kind, message.size);
    let Some(start) = &message.start else {
        return format!("{head}, compressed");
    };
    if message.kind == "close" {
        return format!("{head}: {}", x.hidden.text(&close(message)));
    }
    if start.is_empty() {
        return head;
    }
    let start = x.hidden.mask(start);
    let Some(text) = text(&start) else {
        return format!("{head}, not text:{}", hex(&start));
    };
    let cut = if message.cut { " …" } else { "" };
    format!("{head}: {}{cut}", plain(&text).replace('\n', " "))
}

/// The first of `bytes` in hex.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in bytes.iter().take(HEX) {
        let _ = write!(out, " {byte:02x}");
    }
    out.push_str(if bytes.len() > HEX { " …" } else { "" });
    out
}

/// `bytes` as text, if they are but for a character cut at their end.
fn text(bytes: &[u8]) -> Option<String> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    (!text.contains('\0')).then(|| text.to_owned())
}

/// `text` with no control character that a terminal would act on.
fn plain(text: &str) -> String {
    let shown = |c: char| {
        if c.is_control() && !matches!(c, '\n' | '\t') {
            '\u{fffd}'
        } else {
            c
        }
    };
    text.replace("\r\n", "\n").chars().map(shown).collect()
}

fn clipped(text: &str, most: usize) -> String {
    let shown = clip(text, most);
    let cut = if shown.len() < text.len() { "…" } else { "" };
    format!("{}{cut}", plain(shown).replace('\n', " "))
}

/// The time of day, UTC, that `at` was.
fn clock(x: &Exchange, at: Instant) -> String {
    let at = x.at + at.saturating_duration_since(x.began);
    let ms = SystemTime::duration_since(&at, UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let (hours, minutes, seconds) = (ms / 3_600_000 % 24, ms / 60_000 % 60, ms / 1000 % 60);
    format!("{hours:02}:{minutes:02}:{seconds:02}.{:03}", ms % 1000)
}
