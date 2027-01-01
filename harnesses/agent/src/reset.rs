//! When a usage limit is over, by an agent's own words for that.

use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};

const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// The end of the minute that `words` begin with, such as `3:45pm`, `Mon 12:00am (Asia/Tokyo)` or `Jan 5th, 2027 3:45 PM`,
/// `now` or later, or that of one that has gone by not long ago. Nothing if they name no time, or a zone that is not known.
pub(crate) fn time(words: &str, now: &ZonedDateTime) -> Option<Timestamp> {
    let words = words.to_lowercase();
    let words = words.split(|c: char| c.is_whitespace() || c == ',');
    let words = words.map(|word| word.trim_end_matches('.'));
    let mut words = words
        .filter(|word| !word.is_empty() && *word != "at")
        .peekable();
    let (mut weekday, mut month, mut numbers) = (None, None, Vec::new());
    let time = loop {
        let word = words.next()?;
        if word.starts_with(|c: char| c.is_ascii_digit()) && word.ends_with(['m']) {
            break clock(word)?;
        }
        if let Some(half) = words.next_if(|next| ["am", "pm"].contains(next)) {
            break clock(&format!("{word}{half}"))?;
        }
        if let Some(day) = place(word, &DAYS) {
            weekday = Some(day);
        } else if let Some(one) = place(word, &MONTHS) {
            month = Some(one + 1);
        } else {
            let number = word.trim_end_matches(|c: char| c.is_ascii_lowercase());
            numbers.push(number.parse::<i16>().ok()?);
        }
    };
    let zone = words.next().and_then(|word| word.strip_prefix('('));
    let zone = match zone {
        Some(name) => TimeZone::get(name.trim_end_matches(')')).ok()?,
        None => now.time_zone().clone(),
    };
    let now = now.timestamp();
    let today = zone.to_datetime(now).date();
    let over = |date: Date| {
        // The later one of an hour that comes twice.
        let begins = zone.to_ambiguous_timestamp(date.to_datetime(time));
        let begins = begins.later().ok()?;
        Some(begins + SignedDuration::from_mins(1))
    };
    // One that has just gone by is not of another day or year.
    let just_now = now - SignedDuration::from_hours(1);
    let next = |date: Date| over(date).filter(|over| *over > just_now);
    if let Some(month) = month {
        let day = i8::try_from(*numbers.first()?).ok()?;
        let in_year = |year| Date::new(year, month, day).ok();
        return match numbers.get(1) {
            Some(year) => over(in_year(*year)?),
            // A year ago it may be another day's there, as at New Year.
            None => (-1..=1).find_map(|years| next(in_year(today.year() + years)?)),
        };
    }
    // At midnight that was yesterday.
    let mut days = std::iter::successors(today.yesterday().ok(), |day| day.tomorrow().ok())
        .take(9)
        .filter(|date| weekday.is_none_or(|day| date.weekday().to_monday_zero_offset() == day));
    days.find_map(next)
}

/// Which of the `names` the `word` begins with.
fn place(word: &str, names: &[&str]) -> Option<i8> {
    let at = names.iter().position(|name| word.starts_with(name))?;
    i8::try_from(at).ok()
}

/// The time of day that `word` is, such as `3:45pm` or `3pm`.
fn clock(word: &str) -> Option<Time> {
    let (digits, from) = match word.strip_suffix("pm") {
        Some(digits) => (digits, 12),
        None => (word.strip_suffix("am")?, 0),
    };
    let (hour, minute) = digits.split_once(':').unwrap_or((digits, "0"));
    let hour: i8 = hour.parse().ok()?;
    let hour = (1..=12).contains(&hour).then_some(hour % 12 + from)?;
    Time::new(hour, minute.parse().ok()?, 0, 0).ok()
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;
    use jiff::tz::offset;

    use super::*;

    /// As Claude Code and Codex write it. It was a Friday.
    #[test]
    fn a_reset_is_the_next_time_that_its_words_name() {
        let zone = TimeZone::fixed(offset(10));
        let now = date(2027, 1, 1).at(15, 44, 20, 0);
        let now = zone.to_zoned_datetime(now).unwrap();
        for (words, over) in [
            ("3:45pm", "2027-01-01T15:46:00"),
            ("3:44 PM.", "2027-01-01T15:45:00"),
            // That it has gone by is for others to judge.
            ("3:10pm", "2027-01-01T15:11:00"),
            ("12:00am", "2027-01-02T00:01:00"),
            ("Mon 12:00am", "2027-01-04T00:01:00"),
            ("Fri 9:00am", "2027-01-08T09:01:00"),
            ("Jan 5th, 2027 12:30 PM.", "2027-01-05T12:31:00"),
            ("Dec 31 at 3pm", "2027-12-31T15:01:00"),
            ("Jan 1, 3:10pm", "2027-01-01T15:11:00"),
            // An hour behind here, and ten, where it is the day before in the morning.
            ("3pm (Asia/Tokyo)", "2027-01-01T16:01:00"),
            ("Fri 6am (UTC)", "2027-01-01T16:01:00"),
            ("11pm (America/New_York)", "2027-01-02T14:01:00"),
        ] {
            let known = time(words, &now).map(|over| zone.to_datetime(over).to_string());
            assert_eq!(known.as_deref(), Some(over), "{words}");
        }
        let midnight = date(2027, 1, 1).at(0, 2, 0, 0);
        let midnight = zone.to_zoned_datetime(midnight).unwrap();
        for words in ["Dec 31, 11:59pm", "11:59pm", "Thu 11:59pm"] {
            let over = time(words, &midnight).unwrap();
            assert!(over < midnight.timestamp(), "{words}");
        }
        for words in ["", "later", "Dec 1", "13pm", "3pm (Nowhere/Here)"] {
            assert_eq!(time(words, &now), None, "{words}");
        }
    }
}
