//! Exchanges and rules as text.

use std::fmt::Write as _;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use harness_kit::reply::clip;

use crate::frames::Message;
use crate::inflate;
use crate::record::{BODY_MAX, Exchange, Kind, Rule, Talk, close};

/// The most bytes of a target in a line.
const LINE_MAX: usize = 300;
/// The most bytes of each body shown with the rest of its exchange, and alone.
const PART: usize = 2000;
/// The most bytes shown of what is not text.
const HEX: usize = 64;
const PART_ALONE: usize = 16_000;

/// An exchange in one line.
pub(crate) fn line(x: &Exchange) -> String {
    let mut out = format!(
        "#{} {} {}",
        x.id,
        clock(x, x.began),
        clipped(&x.line, LINE_MAX)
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
    let does = match act.kind {
        Kind::Reset => "reset".to_owned(),
        Kind::Close => "close".to_owned(),
        Kind::Lose => "lose the response of".to_owned(),
        Kind::Status => format!("answer {} to", act.status.unwrap_or_default()),
        Kind::Hold => "hold".to_owned(),
    };
    let place = match act.after {
        Some(after) if rule.exchange.is_none() => {
            format!(", once {after} B of the response's body have passed")
        }
        Some(after) => format!(", once {after} B in all have passed"),
        None if matches!(act.kind, Kind::Lose | Kind::Status) || rule.exchange.is_some() => {
            String::new()
        }
        None => ", before the server gets it".to_owned(),
    };
    let place = match act.ms {
        Some(ms) => format!(" for {ms} ms{place}"),
        None => place,
    };
    if let Some(id) = rule.exchange {
        return format!("rule {}: {does} exchange #{id}{place}", rule.id);
    }
    let which = match &rule.matches {
        Some(text) => format!("exchanges with {text:?}"),
        None => "exchanges".to_owned(),
    };
    let skips = match rule.skip {
        0 => String::new(),
        skip => format!(", after {skip} let by ({} so far)", rule.skipped),
    };
    format!(
        "rule {}: {does} {which}{place}{skips}; {} of {} used",
        rule.id, rule.taken, rule.times
    )
}

/// An exchange's heads, and the start of its bodies or the last of its messages: of one side, if `only` names it. Beside
/// `before`, the exchange shown before it, only what differs.
pub(crate) fn whole(x: &Exchange, only: Option<&str>, before: Option<&Exchange>) -> String {
    let mut out = line(x);
    for (mark, name) in [('>', "request"), ('<', "response")] {
        if only.is_some_and(|only| only != name) {
            continue;
        }
        let now = x.side(name);
        let (had, id) = before.map_or(("", 0), |b| (b.side(name).head.as_str(), b.id));
        let differ = |head: &str, other: &str| -> Vec<String> {
            let lines = head
                .lines()
                .filter(|line| !other.lines().any(|o| o == *line));
            lines.map(|line| clipped(line, PART)).collect()
        };
        if !had.is_empty() && !now.head.is_empty() {
            let _ = write!(out, "\n{mark} the head of #{id}, but for:");
        }
        for text in differ(&now.head, had) {
            let _ = write!(out, "\n{mark} {text}");
        }
        if !now.head.is_empty() {
            for text in differ(had, &now.head) {
                let _ = write!(out, "\n{mark} without {text}");
            }
        }
        if x.talk.is_some() || now.size == 0 {
            continue;
        }
        let same = before.is_some_and(|b| {
            let had = b.side(name);
            had.size == now.size && had.body == now.body && had.coding == now.coding
        });
        let body = if same {
            format!("that of #{id}")
        } else {
            part(x, name, 0, PART)
        };
        let _ = write!(out, "\n{mark} body, {body}");
    }
    if let Some(talk) = &x.talk
        && only.is_none()
    {
        out.push('\n');
        out.push_str(&messages(x, talk, None));
    }
    out
}

/// One side of an exchange alone, from the byte `from` of its body, its head too if that is the first.
pub(crate) fn alone(x: &Exchange, name: &str, from: usize) -> String {
    let mut out = String::new();
    if from == 0 {
        for text in x.side(name).head.lines() {
            let _ = writeln!(out, "{}", clipped(text, PART));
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
        out.push_str(if side.size > 0 {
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
    let kept = x.hidden.mask(kept);
    let Some(text) = text(&kept) else {
        let rest = kept.get(from..).unwrap_or_default();
        let _ = write!(out, ", not text; from byte {from}:{}", hex(rest));
        return out;
    };
    let mut start = from.min(text.len());
    while !text.is_char_boundary(start) {
        start -= 1;
    }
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
    let mut room = if from.is_some() { PART_ALONE } else { 2 * PART };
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
