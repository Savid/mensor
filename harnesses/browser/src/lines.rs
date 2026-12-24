//! What of a page a reply shows: a window of its lines, those that changed, or those that hold a text.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use crate::snapshot::{Ref, clean};

/// The most bytes of a page one reply shows.
const WINDOW: usize = 24 * 1024;

/// How much shorter than the page what changed of it must be, to be shown instead: a small page is as well shown whole.
pub(crate) const SAVED: usize = 1024;

/// The most lines added and gone that are told apart from the page around them.
const CHANGES: usize = 1000;

/// The most lines shown of those that went from one place.
const GONE: usize = 10;

/// The most lines of a row or an item of a list that is shown whole for one of them: a cell alone does not say of what.
const ITEM: usize = 13;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) depth: usize,
    pub(crate) text: String,
    /// The element it names to be acted on.
    pub(crate) id: Option<Ref>,
}

impl Line {
    pub(crate) fn text(depth: usize, text: String) -> Line {
        Line {
            depth,
            text,
            id: None,
        }
    }

    /// What it says, if it is only text of the page's.
    pub(crate) fn said(&self) -> Option<&str> {
        self.text.strip_prefix("- text: ")
    }

    pub(crate) fn is_text(&self) -> bool {
        self.said().is_some()
    }

    fn write(&self, out: &mut String) {
        let _ = writeln!(out, "{:1$}{2}", "", self.depth * 2, self.text);
    }
}

/// A line of a page and of the one it was before, by its place in the one it is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Same(usize),
    New(usize),
    Gone(usize),
}

/// How `old` became `new`, with the fewest lines new and gone (Myers), unless those are more than [`CHANGES`].
fn steps(old: &[Line], new: &[Line]) -> Option<Vec<Step>> {
    let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (from, to) = (&old[start..], &new[start..]);
    let ends = from.iter().rev().zip(to.iter().rev());
    let end = ends.take_while(|(a, b)| a == b).count();
    let (from, to) = (&from[..from.len() - end], &to[..to.len() - end]);
    // How far into `from` each diagonal is reached, for each number of changes: a diagonal is how much further `from` is
    // read than `to`, and the one where they are read as far is at `middle`.
    let most = CHANGES.min(from.len() + to.len());
    let middle = most + 1;
    let mut reached = vec![0_usize; 2 * middle + 1];
    let mut rounds: Vec<Vec<usize>> = Vec::new();
    let down = |reached: &[usize], at: usize, changes: usize| {
        at == middle - changes || (at != middle + changes && reached[at - 1] < reached[at + 1])
    };
    let changes = (0..=most).find(|&changes| {
        rounds.push(reached.clone());
        (middle - changes..=middle + changes).step_by(2).any(|at| {
            let mut read = if down(&reached, at, changes) {
                reached[at + 1]
            } else {
                reached[at - 1] + 1
            };
            // Off the end of `to` there is nothing.
            while (read + middle).checked_sub(at).is_some_and(|other| {
                read < from.len() && other < to.len() && from[read] == to[other]
            }) {
                read += 1;
            }
            reached[at] = read;
            read >= from.len() && read + middle >= at + to.len()
        })
    })?;
    let mut found: Vec<Step> = (0..end)
        .map(|back| Step::Same(new.len() - 1 - back))
        .collect();
    let (mut read, mut other) = (from.len(), to.len());
    for changes in (0..=changes).rev() {
        let reached = &rounds[changes];
        let at = middle + read - other;
        let before = if changes == 0 {
            0
        } else if down(reached, at, changes) {
            reached[at + 1]
        } else {
            reached[at - 1] + 1
        };
        while read > before && other > 0 {
            (read, other) = (read - 1, other - 1);
            found.push(Step::Same(start + other));
        }
        if changes == 0 {
            break;
        }
        if down(reached, at, changes) {
            other -= 1;
            found.push(Step::New(start + other));
        } else {
            read -= 1;
            found.push(Step::Gone(start + read));
        }
    }
    found.extend((0..start).rev().map(Step::Same));
    found.reverse();
    align(&mut found, old, new);
    Some(found)
}

/// Has each run of lines new, or gone, begin with the least deep it can, as one more item of a list does: of lines that
/// are the same it does not matter which stayed.
fn align(steps: &mut [Step], old: &[Line], new: &[Line]) {
    let mut end = 0;
    while end < steps.len() {
        let from = end;
        let (lines, first) = match steps[from] {
            Step::Same(_) => {
                end += 1;
                continue;
            }
            Step::New(at) => (new, at),
            Step::Gone(at) => (old, at),
        };
        let alike = |step: &&Step| {
            matches!(
                (step, &steps[from]),
                (Step::New(_), Step::New(_)) | (Step::Gone(_), Step::Gone(_))
            )
        };
        let run = steps[from..].iter().take_while(alike).count();
        end = from + run;
        let (mut best, mut back) = (0, 0);
        while back < from.min(first)
            && matches!(steps[from - back - 1], Step::Same(_))
            && lines[first - back - 1] == lines[first - back - 1 + run]
        {
            back += 1;
            if lines[first - back].depth < lines[first - best].depth {
                best = back;
            }
        }
        // Each line that stayed is now the one that was its like, after the run.
        steps[from - best..end].rotate_left(best);
        for step in &mut steps[from - best..end] {
            match step {
                Step::New(at) | Step::Gone(at) => *at -= best,
                Step::Same(at) if std::ptr::eq(lines, new) => *at += run,
                Step::Same(_) => {}
            }
        }
    }
}

/// What a line is in: the nearest before it that is less deep.
fn parents(lines: &[Line]) -> Vec<Option<usize>> {
    let mut around: Vec<usize> = Vec::new();
    let mut parents = Vec::with_capacity(lines.len());
    for (at, line) in lines.iter().enumerate() {
        while around
            .last()
            .is_some_and(|&above| lines[above].depth >= line.depth)
        {
            around.pop();
        }
        parents.push(around.last().copied());
        around.push(at);
    }
    parents
}

/// The lines from `from` on, as many as one reply shows, and how many those are.
pub(crate) fn window(lines: &[Line], from: usize) -> (String, usize) {
    let from = from.min(lines.len());
    let mut text = String::new();
    if from > 0 {
        let _ = writeln!(text, "... {from} lines above: snapshot from 0 for them");
    }
    let mut shown = 0;
    for line in &lines[from..] {
        let before = text.len();
        line.write(&mut text);
        if text.len() > WINDOW {
            text.truncate(before);
            break;
        }
        shown += 1;
    }
    let end = from + shown;
    if end < lines.len() {
        let more = lines.len() - end;
        let _ = writeln!(
            text,
            "... {more} more lines: snapshot with from={end} for the rest, or find a text in them"
        );
    }
    if lines.is_empty() {
        text.push_str("(the page has nothing to show)\n");
    }
    (text, shown)
}

/// How a page changed since a reply showed it.
pub(crate) enum Changes {
    None,
    /// The lines new and gone, as text, and how many.
    Told(String, usize),
    /// Too many to tell: the first is at this line.
    From(usize),
}

/// What is new in `lines` and gone from them since they were `old`.
pub(crate) fn since(lines: &[Line], old: &[Line]) -> Changes {
    if old == lines {
        return Changes::None;
    }
    // An element that is only another way, as one that has the focus now is, is not where much begins.
    let alike = |(a, b): &(&Line, &Line)| a == b || a.id.is_some() && a.id == b.id;
    let first = old.iter().zip(lines).take_while(alike).count();
    let Some(steps) = steps(old, lines) else {
        return Changes::From(first);
    };
    let new: HashSet<Ref> = steps
        .iter()
        .filter_map(|step| match step {
            Step::New(at) => lines[*at].id,
            _ => None,
        })
        .collect();
    let outline = Outline::new(lines, old, true);
    let (text, told, changed) = outline.write(&steps, |step| match step {
        Step::Same(_) => false,
        Step::New(_) => true,
        // Of an element that changed, what it is now is enough.
        Step::Gone(at) => old[*at].id.is_none_or(|id| !new.contains(&id)),
    });
    if told < changed {
        return Changes::From(first);
    }
    Changes::Told(text, changed)
}

/// The lines that say `text`, in capitals or not, each with what it is in, and how many there are.
pub(crate) fn find(lines: &[Line], text: &str) -> (String, usize) {
    let text = clean(text).to_lowercase();
    let mut says: Vec<bool> = lines
        .iter()
        .map(|line| line.text.to_lowercase().contains(&text))
        .collect();
    // A long text is on several lines, and may say it from the end of one to the start of the next.
    for (at, pair) in lines.windows(2).enumerate() {
        if let ([Some(one), Some(next)], false, false) =
            ([pair[0].said(), pair[1].said()], says[at], says[at + 1])
            && pair[0].depth == pair[1].depth
            && format!("{one} {next}").to_lowercase().contains(&text)
        {
            (says[at], says[at + 1]) = (true, true);
        }
    }
    let steps: Vec<Step> = (0..lines.len()).map(Step::Same).collect();
    let outline = Outline::new(lines, &[], false);
    let (mut out, told, count) =
        outline.write(&steps, |step| matches!(step, Step::Same(at) if says[*at]));
    if told < count {
        let more = count - told;
        let _ = writeln!(
            out,
            "... {more} more lines say it: a longer text finds fewer"
        );
    }
    (out, count)
}

/// Lines written with what they are in.
struct Outline<'a> {
    lines: &'a [Line],
    old: &'a [Line],
    /// What each is in.
    parents: Vec<Option<usize>>,
    old_parents: Vec<Option<usize>>,
    /// Each line is marked as new, gone or neither.
    marked: bool,
}

impl<'a> Outline<'a> {
    fn new(lines: &'a [Line], old: &'a [Line], marked: bool) -> Outline<'a> {
        Outline {
            lines,
            old,
            parents: parents(lines),
            old_parents: parents(old),
            marked,
        }
    }

    /// The row or item of a list that the line `at` is in, or is, if it is short enough to be shown whole.
    fn item(&self, at: usize) -> Option<std::ops::Range<usize>> {
        let mut above = Some(at);
        while let Some(at) = above {
            let line = &self.lines[at];
            let role = line.text.trim_start_matches("- ");
            let role = role.split([' ', ':']).next().unwrap_or_default();
            if role == "row" || role == "listitem" {
                return Some(self.within(at)).filter(|item| item.len() <= ITEM);
            }
            above = self.parents[at];
        }
        None
    }

    /// The lines of what is in the line `at`, and of it.
    fn within(&self, at: usize) -> std::ops::Range<usize> {
        let deeper = |line: &&Line| line.depth > self.lines[at].depth;
        at..at + 1 + self.lines[at + 1..].iter().take_while(deeper).count()
    }

    /// What the line of `step` is in, as a line that stayed or came where it is one.
    fn above(&self, step: Step, stayed: &HashMap<usize, usize>) -> Option<Step> {
        match step {
            Step::Same(at) | Step::New(at) => self.parents[at].map(Step::Same),
            Step::Gone(at) => self.old_parents[at].map(|above| {
                let now = stayed.get(&above).copied();
                now.map_or(Step::Gone(above), Step::Same)
            }),
        }
    }

    /// The place now of each line of before that stayed, or whose element is there still, as deep.
    fn stayed(&self, steps: &[Step]) -> HashMap<usize, usize> {
        let lines = self.lines.iter().enumerate();
        let ids: HashMap<Ref, usize> = lines
            .filter_map(|(at, line)| Some((line.id?, at)))
            .collect();
        let old = self.old.iter().enumerate();
        let mut stayed: HashMap<usize, usize> = old
            .filter_map(|(at, line)| Some((at, *ids.get(&line.id?)?, line.depth)))
            .filter(|&(_, now, depth)| self.lines[now].depth == depth)
            .map(|(at, now, _)| (at, now))
            .collect();
        let mut before = 0;
        for step in steps {
            if let Step::Same(at) = step {
                stayed.insert(before, *at);
            }
            before += usize::from(!matches!(step, Step::New(_)));
        }
        stayed
    }

    /// The lines of `steps` that `tells` picks, as many as one reply shows, each after the number of the line where it is,
    /// under what it is in, and with the rest of its row or item; how many of them are told, and how many there are.
    fn write(&self, steps: &[Step], tells: impl Fn(&Step) -> bool) -> (String, usize, usize) {
        let stayed = self.stayed(steps);
        let above = |step: Step| self.above(step, &stayed);
        // The rest of the items those are in, and what they came to or went from.
        let mut with: HashSet<usize> = HashSet::new();
        let mut moved: HashSet<usize> = HashSet::new();
        for &step in steps.iter().filter(|step| tells(step)) {
            let around = above(step);
            moved.extend(around.and_then(|around| match around {
                Step::Same(at) => Some(at),
                _ => None,
            }));
            let ((Step::Same(place) | Step::New(place), _)
            | (Step::Gone(_), Some(Step::Same(place)))) = (step, around)
            else {
                continue;
            };
            with.extend(self.item(place).into_iter().flatten());
            // What was there before is in something new.
            if let Step::New(at) = step {
                moved.insert(at);
                let inner = self
                    .within(at)
                    .filter(|&inner| self.parents[inner] == Some(at));
                let short = inner
                    .map(|inner| self.within(inner))
                    .filter(|inner| inner.len() <= ITEM);
                with.extend(short.flatten());
            }
        }
        let shows =
            |step: &Step| tells(step) || matches!(step, Step::Same(at) if with.contains(at));
        // How many more elements are in those, which the reply would seem to say are gone.
        let mut more: HashMap<usize, usize> = HashMap::new();
        for step in steps.iter().filter(|step| !shows(step)) {
            if let (Step::Same(at), Some(Step::Same(above))) = (step, above(*step))
                && self.marked
                && moved.contains(&above)
                && !self.lines[*at].is_text()
            {
                *more.entry(above).or_default() += 1;
            }
        }

        let count = steps.iter().filter(|step| tells(step)).count();
        let mut out = String::new();
        // The last line written, and what it is in from the outside in.
        let mut around: Vec<Step> = Vec::new();
        let (mut at, mut next, mut told, mut gone) = (0, usize::MAX, 0, 0);
        for (place, &step) in steps.iter().enumerate() {
            let (here, start) = (at, out.len());
            let goes = matches!(step, Step::Gone(_));
            at += usize::from(!goes);
            if !goes {
                gone = 0;
            }
            if !shows(&step) {
                continue;
            }
            gone += usize::from(goes);
            if gone <= GONE {
                let (mark, line) = match step {
                    Step::Same(_) => ("  ", step),
                    Step::New(at) => ("+ ", Step::Same(at)),
                    Step::Gone(_) => ("- ", step),
                };
                let mut chain: Vec<Step> =
                    std::iter::successors(Some(line), |&step| above(step)).collect();
                chain.reverse();
                let known = around.iter().zip(&chain).take_while(|(a, b)| a == b);
                let known = known.count().min(chain.len() - 1);
                if here != next {
                    let _ = writeln!(out, "@ line {here}");
                }
                for &above in &chain[known..chain.len() - 1] {
                    let mark = if matches!(above, Step::Gone(_)) {
                        "- "
                    } else {
                        "  "
                    };
                    self.line(&mut out, above, mark, &more);
                }
                self.line(&mut out, line, mark, &more);
                around = chain;
            } else if gone == GONE + 1 {
                let rest = steps[place..].iter();
                let rest = rest.take_while(|step| matches!(step, Step::Gone(_)));
                let _ = writeln!(
                    out,
                    "- ... and {} more lines",
                    rest.filter(|step| tells(step)).count()
                );
            }
            if out.len() > WINDOW {
                out.truncate(start);
                break;
            }
            told += usize::from(tells(&step));
            next = at;
        }
        (out, told, count)
    }

    fn line(&self, out: &mut String, step: Step, mark: &str, more: &HashMap<usize, usize>) {
        let (line, more) = match step {
            Step::Same(at) | Step::New(at) => (&self.lines[at], more.get(&at)),
            Step::Gone(at) => (&self.old[at], None),
        };
        if self.marked {
            out.push_str(mark);
        }
        line.write(out);
        if let Some(more) = more {
            let _ = writeln!(
                out,
                "  {:1$}= {more} more in it as before",
                "",
                line.depth * 2 + 2
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page of these lines, each two spaces deeper than the last for each two spaces it begins with.
    fn of<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<Line> {
        let lines = lines.into_iter().map(|line| {
            let text = line.trim_start();
            let named = text
                .split_once("[r")
                .and_then(|(_, rest)| rest.split_once(']'));
            Line {
                depth: (line.len() - text.len()) / 2,
                text: text.to_owned(),
                id: named.and_then(|(id, _)| Ref::parse(id)),
            }
        });
        lines.collect()
    }

    fn told(old: &str, new: &str) -> String {
        match since(&of(new.lines()), &of(old.lines())) {
            Changes::Told(text, _) => text,
            Changes::None => "none".to_owned(),
            Changes::From(at) => format!("from {at}"),
        }
    }

    /// A list of `count` items with a button each.
    fn list(count: usize) -> String {
        let items = (0..count).map(|n| {
            let button = 1000 + n;
            format!("  - listitem\n    - text: Item {n}\n    - button \"Save\" [r{button}]\n")
        });
        format!("- list\n{}", items.collect::<Vec<_>>().concat())
    }

    #[test]
    fn a_long_page_is_cut_and_can_be_read_from_where_it_was_cut() {
        let page = of(list(2000).lines());
        let (first, shown) = window(&page, 0);
        assert!(first.len() < 25 * 1024 && shown < page.len());
        assert!(first.contains(&format!("snapshot with from={shown} for the rest")));
        let (rest, _) = window(&page, shown);
        assert!(rest.starts_with(&format!("... {shown} lines above")));
        assert!(rest.lines().nth(1).unwrap().ends_with(&page[shown].text));
        assert_eq!(window(&page, 9999).1, 0);
    }

    #[test]
    fn a_change_is_told_with_the_item_it_is_in_and_what_that_is_in() {
        let old = list(300);
        // One item is another way, and a dialog comes at the end, past what a reply shows of the page.
        let new = old.replace("\"Save\" [r1001]", "\"Saved\" [r1001]")
            + "- dialog \"Sure?\"\n  - button \"Yes\" [r1]\n";
        assert_eq!(
            told(&old, &new),
            "@ line 4\n  - list\n    - listitem\n      - text: Item 1\n+     - button \"Saved\" [r1001]\n\
             @ line 901\n+ - dialog \"Sure?\"\n+   - button \"Yes\" [r1]\n"
        );
        assert_eq!(told(&old, &old), "none");
        // A page that is all new is not told by its changes.
        assert_eq!(told("", &list(400)), "from 0");
        assert_eq!(told(&old, &(old.clone() + &list(400))), "from 901");
    }

    #[test]
    fn a_list_that_lost_some_items_says_how_many_it_kept() {
        let old = list(6);
        let item = |n: usize| {
            let button = 1000 + n;
            format!("  - listitem\n    - text: Item {n}\n    - button \"Save\" [r{button}]\n")
        };
        let new = old.replace(&item(1), "").replace(&item(4), "");
        let said = told(&old, &new);
        assert!(
            said.contains("- list\n    = 4 more in it as before\n"),
            "{said}"
        );
        for n in [1, 4] {
            let gone = format!("-   - listitem\n-     - text: Item {n}\n");
            assert!(said.contains(&gone), "{said}");
        }
        // Of many that went, the first are shown and the rest counted.
        let said = told(&list(20), &list(5));
        assert!(said.contains("- ... and 35 more lines\n"), "{said}");
    }

    #[test]
    fn what_came_is_told_under_what_it_is_in_when_something_else_went() {
        let old = "- region \"Basket\"\n  - text: Tea\n- region \"Later\"\n- text: Total: 30\n";
        let new = "- region \"Basket\"\n- region \"Later\"\n  - text: Tea\n- text: Total: 12\n";
        let said = told(old, new);
        let lines: Vec<&str> = said.lines().filter(|line| !line.starts_with('@')).collect();
        assert_eq!(
            lines,
            [
                "  - region \"Basket\"",
                "-   - text: Tea",
                "- - text: Total: 30",
                "  - region \"Later\"",
                "+   - text: Tea",
                "+ - text: Total: 12",
            ]
        );
    }

    #[test]
    fn a_text_is_found_with_the_row_it_is_in() {
        let page = of(list(2000).lines());
        let (found, count) = find(&page, "ITEM 1234");
        assert_eq!(count, 1);
        assert_eq!(
            found,
            "@ line 3703\n- list\n  - listitem\n    - text: Item 1234\n    - button \"Save\" [r2234]\n"
        );
        // A long text goes on in the next line.
        let long = of([
            "- text: one two",
            "- text: three four",
            "- heading \"five\"",
        ]);
        let across = "@ line 0\n- text: one two\n- text: three four\n";
        assert_eq!(find(&long, "Two Three"), (across.to_owned(), 2));
        assert_eq!(find(&long, "four five").1, 0);
        let (many, count) = find(&page, "save");
        assert!(count == 2000 && many.len() < 26 * 1024);
        assert!(many.contains("more lines say it"), "{many}");
    }

    #[test]
    fn the_steps_between_two_pages_are_the_fewest() {
        // Every two pages of up to five lines, each of one of two texts.
        let pages = (0..63_u32).map(|n| {
            let bits = (n + 1).ilog2();
            of((0..bits).map(|bit| {
                if (n + 1) >> bit & 1 == 1 {
                    "- a"
                } else {
                    "- b"
                }
            }))
        });
        let pages: Vec<Vec<Line>> = pages.collect();
        for old in &pages {
            for new in &pages {
                let steps = steps(old, new).unwrap();
                let (mut from, mut to) = (old.iter(), new.iter());
                for step in &steps {
                    match *step {
                        Step::Same(at) => {
                            assert_eq!(from.next(), new.get(at));
                            assert!(std::ptr::eq(to.next().unwrap(), &raw const new[at]));
                        }
                        Step::New(at) => assert_eq!(to.next(), new.get(at)),
                        Step::Gone(at) => assert_eq!(from.next(), old.get(at)),
                    }
                }
                assert!(from.next().is_none() && to.next().is_none());
                let mut common = vec![vec![0; new.len() + 1]; old.len() + 1];
                for (i, a) in old.iter().enumerate() {
                    for (j, b) in new.iter().enumerate() {
                        common[i + 1][j + 1] = if a == b {
                            common[i][j] + 1
                        } else {
                            common[i][j + 1].max(common[i + 1][j])
                        };
                    }
                }
                let same = steps.iter().filter(|step| matches!(step, Step::Same(_)));
                assert_eq!(same.count(), common[old.len()][new.len()]);
            }
        }
    }
}
