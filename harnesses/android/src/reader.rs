//! The fast reader: a helper, `helper/src/harness/Reader.java`, run once with `app_process` and kept running. It
//! connects one `UiAutomation` and writes the screen's elements as `uiautomator dump`'s XML whenever asked, in tens of
//! milliseconds where `uiautomator dump` takes seconds: that one starts a Java runtime and connects every time, and
//! then waits for the screen to stop for up to 10 s.
//!
//! The helper does not wait for the screen to stop forever. It waits a short while for a quiet spell without
//! accessibility events, and reads what is there either way, saying whether the screen had settled.
//!
//! One `UiAutomation` can be connected at a time: a `uiautomator dump` started while the helper runs would take its
//! connection, or lose its own. So the helper is closed, and waited for, before the harness falls back to
//! `uiautomator dump`. The helper is a child of the daemon, in the daemon's process group: it ends with the daemon,
//! at the end of its stdin, or after thirty idle minutes, when the next read starts it again.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

/// The helper, built by `helper/build.sh`.
pub const JAR: &[u8] = include_bytes!("../helper/reader.jar");

/// The helper's main class.
const CLASS: &str = "harness.Reader";

/// How long a quiet spell must be for the screen to count as settled. Accessibility sends content changes at most
/// every 100 ms, and gaps of up to about 150 ms come between those of one change.
pub const QUIET_MS: u64 = 200;
/// How long a read waits for that quiet spell before it reads anyway.
pub const MAX_WAIT_MS: u64 = 1500;
/// The quiet spell an act's wait ends with. Shorter than [`QUIET_MS`]: the read that follows waits out the rest,
/// while the window and the guard are read.
pub const SETTLE_QUIET_MS: u64 = 100;
/// How long the screen has to answer an act with an accessibility event before the act counts as changing
/// nothing. A tap that opens a page in Settings is answered in 170 to 360 ms.
pub const FIRST_MS: u64 = 450;
/// The most bytes one screenshot may be.
const MAX_JPEG: usize = 8 * 1024 * 1024;
/// How long the helper may take to start and connect.
const START_MS: u64 = 8000;
/// How long a read may take beyond its wait.
const READ_MS: u64 = 5000;
/// The most XML one read may give.
const MAX_XML: usize = 16 * 1024 * 1024;

/// The elements read, and whether the screen had stopped changing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dump {
    /// `uiautomator dump`'s XML.
    pub xml: String,
    /// The screen had gone quiet for [`QUIET_MS`] before the read.
    pub settled: bool,
}

/// What the helper injects: pixels, a key's Android name, or text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inject<'a> {
    /// A tap at a point, in pixels.
    Tap(u32, u32),
    /// A swipe from one point to another, in pixels, over milliseconds.
    Swipe((u32, u32), (u32, u32), u32),
    /// A key, by its `KEYCODE_` name.
    Key(&'a str),
    /// Text typed into whatever has focus.
    Text(&'a str),
}

/// A JPEG of the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shot {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The JPEG's bytes.
    pub jpeg: Vec<u8>,
}

/// Why the helper did not do something: it is not there or broke (`Lost`; the caller may do it another way), or it
/// answered that it could not (`Said`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failed {
    /// The helper is not there or broke.
    Lost(String),
    /// The helper answered that it could not, saying why.
    Said(String),
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failed::Lost(why) | Failed::Said(why) => f.write_str(why),
        }
    }
}

/// What reads and works the screen fast, from one process kept running.
pub trait Reader: Send {
    /// The elements of the window in front; with `all`, those that only lay out others too.
    fn dump(&mut self, all: bool) -> Result<Dump, String>;
    /// Ends the reader and waits until it has let its connection go. It may start again at the next read.
    fn close(&mut self);
    /// Injects a tap, swipe, key or text, as the input dispatcher's own.
    fn inject(&mut self, what: &Inject<'_>) -> Result<(), Failed> {
        let _ = what;
        Err(Failed::Lost("this reader injects nothing".to_owned()))
    }
    /// Counts now as the time of the last injection, for an act done another way.
    fn mark(&mut self) -> Result<(), Failed> {
        Err(Failed::Lost("this reader marks nothing".to_owned()))
    }
    /// Waits for the screen to answer the last injection: [`FIRST_MS`] for a first accessibility event, then
    /// [`SETTLE_QUIET_MS`] without one, with `package` in front when given, at most `max_ms` after it. Whether it settled.
    fn settle(&mut self, max_ms: u64, package: Option<&str>) -> Result<bool, Failed> {
        let _ = (max_ms, package);
        Err(Failed::Lost("this reader cannot wait".to_owned()))
    }
    /// Waits from now until no accessibility event has come for `quiet_ms`, at most `max_ms`. Whether it went quiet.
    fn quiet(&mut self, quiet_ms: u64, max_ms: u64) -> Result<bool, Failed> {
        let _ = (quiet_ms, max_ms);
        Err(Failed::Lost("this reader cannot wait".to_owned()))
    }
    /// What `dumpsys NAME ARGS` writes, from the service's own dump: `window` and `activity` only.
    fn dump_service(&mut self, name: &str, args: &[&str]) -> Result<String, Failed> {
        let _ = (name, args);
        Err(Failed::Lost("this reader dumps no service".to_owned()))
    }
    /// A setting from the settings provider; `None` when it is not set.
    fn setting(&mut self, namespace: &str, key: &str) -> Result<Option<String>, Failed> {
        let _ = (namespace, key);
        Err(Failed::Lost("this reader reads no settings".to_owned()))
    }
    /// The screen, or the `region` of it in pixels, scaled to `width` x `height`, as a JPEG.
    fn shot(&mut self, width: u32, height: u32, region: Option<[u32; 4]>) -> Result<Shot, Failed> {
        let _ = (width, height, region);
        Err(Failed::Lost("this reader takes no screenshots".to_owned()))
    }
    /// Lights the physical panel, or turns it off while the display stays on for everything else: apps draw, and
    /// reads, screenshots and acts work on a dark panel. About a millisecond when it is already so.
    fn panel(&mut self, on: bool) -> Result<(), Failed> {
        let _ = on;
        Err(Failed::Lost(
            "this reader cannot power the panel".to_owned(),
        ))
    }
}

/// The quality of a screenshot's JPEG: text stays sharp at about a tenth of the PNG's bytes.
pub const JPEG_QUALITY: u32 = 80;
/// The most characters one text injection takes.
const MAX_TEXT: usize = 4096;

/// One thing the helper wrote.
#[derive(Debug, PartialEq, Eq)]
enum Said {
    Ready,
    Ok,
    Dump(Dump),
    Settled(bool),
    Value(Option<String>),
    Text(String),
    Shot(Shot),
    Err(String),
    /// What it wrote could not be read: the stream is lost, and so is the helper.
    Broken(String),
}

/// The helper as a process.
pub struct Helper {
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    running: Option<Running>,
    /// The last wait for the screen ran out.
    busy: bool,
}

struct Running {
    child: Child,
    stdin: ChildStdin,
    said: Receiver<Said>,
}

impl Helper {
    /// The helper as `app_process` runs it, its jar written into `dir`.
    pub fn app_process(dir: &Path) -> Helper {
        let jar = dir.join("reader.jar");
        Helper {
            program: PathBuf::from("/system/bin/app_process"),
            args: vec!["/system/bin".to_owned(), CLASS.to_owned()],
            env: vec![("CLASSPATH".to_owned(), jar.display().to_string())],
            running: None,
            busy: false,
        }
    }

    /// Any program that speaks the helper's protocol, for tests.
    pub fn program(program: impl Into<PathBuf>, args: &[&str]) -> Helper {
        Helper {
            program: program.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: Vec::new(),
            running: None,
            busy: false,
        }
    }

    /// Writes the jar where `CLASSPATH` says, unless the same bytes are there.
    fn place_jar(&self) -> Result<(), String> {
        let Some((_, path)) = self.env.iter().find(|(name, _)| name == "CLASSPATH") else {
            return Ok(());
        };
        let path = Path::new(path);
        if std::fs::read(path).is_ok_and(|there| there == JAR) {
            return Ok(());
        }
        let part = path.with_extension("jar.part");
        std::fs::write(&part, JAR).map_err(|e| format!("the reader's jar was not written: {e}"))?;
        std::fs::rename(&part, path)
            .map_err(|e| format!("the reader's jar was not put in place: {e}"))
    }

    fn start(&mut self) -> Result<(), String> {
        self.place_jar()?;
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (name, value) in &self.env {
            command.env(name, value);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("the reader did not start: {e}"))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the reader's pipes were not made".to_owned());
        };
        let (tx, said) = mpsc::channel();
        thread::spawn(move || listen(BufReader::new(stdout), &tx));
        let mut running = Running { child, stdin, said };
        match running.said.recv_timeout(Duration::from_millis(START_MS)) {
            Ok(Said::Ready) => {
                self.running = Some(running);
                Ok(())
            }
            other => {
                running.end();
                Err(match other {
                    Ok(Said::Err(why)) => format!("the reader did not connect: {why}"),
                    Ok(said) => format!("the reader began with {said:?}"),
                    Err(RecvTimeoutError::Timeout) => {
                        format!("the reader was not ready within {START_MS} ms")
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        "the reader ended before it was ready".to_owned()
                    }
                })
            }
        }
    }
}

impl Running {
    /// Kills the helper and waits for it, so its `UiAutomation` is let go before anything else connects one.
    fn end(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Helper {
    /// Asks the running helper, starting it first if it is not running, and waits at most `wait_ms` beyond
    /// [`READ_MS`] for its answer. A helper that cannot be asked, or answers what it should not, is closed.
    fn ask(&mut self, request: &str, wait_ms: u64) -> Result<Said, Failed> {
        if let Some(running) = self.running.as_mut()
            && !running.alive()
        {
            // It ended on its own, idle; a new one is started.
            running.end();
            self.running = None;
        }
        if self.running.is_none() {
            self.start().map_err(Failed::Lost)?;
        }
        let Some(running) = self.running.as_mut() else {
            return Err(Failed::Lost("the reader is not running".to_owned()));
        };
        let answer = running
            .stdin
            .write_all(request.as_bytes())
            .and_then(|()| running.stdin.write_all(b"\n"))
            .and_then(|()| running.stdin.flush())
            .map_err(|e| format!("the reader was not asked: {e}"))
            .and_then(|()| {
                running
                    .said
                    .recv_timeout(Duration::from_millis(wait_ms + READ_MS))
                    .map_err(|e| match e {
                        RecvTimeoutError::Timeout => "the reader did not answer in time".to_owned(),
                        RecvTimeoutError::Disconnected => "the reader ended".to_owned(),
                    })
            });
        match answer {
            // An answer of its own, such as no window in front: the helper is fine.
            Ok(Said::Err(why)) => Err(Failed::Said(format!("the reader said: {why}"))),
            Ok(Said::Broken(why)) | Err(why) => {
                self.close();
                Err(Failed::Lost(why))
            }
            Ok(said) => Ok(said),
        }
    }

    fn unexpected<T>(&mut self, said: &Said) -> Result<T, Failed> {
        self.close();
        Err(Failed::Lost(format!("the reader answered {said:?}")))
    }
}

impl Reader for Helper {
    fn dump(&mut self, all: bool) -> Result<Dump, String> {
        // After a wait that ran out, the screen keeps changing: it is read now rather than waited for again.
        let wait = if std::mem::take(&mut self.busy) {
            0
        } else {
            MAX_WAIT_MS
        };
        let request = format!("dump {} {QUIET_MS} {wait}", u8::from(all));
        match self.ask(&request, wait) {
            Ok(Said::Dump(dump)) => Ok(dump),
            Ok(said) => self.unexpected(&said).map_err(|e| e.to_string()),
            Err(failed) => Err(failed.to_string()),
        }
    }

    fn close(&mut self) {
        if let Some(mut running) = self.running.take() {
            running.end();
        }
    }

    fn inject(&mut self, what: &Inject<'_>) -> Result<(), Failed> {
        let (request, wait) = match what {
            Inject::Tap(x, y) => (format!("tap {x} {y}"), 0),
            Inject::Swipe(from, to, ms) => (
                format!("swipe {} {} {} {} {ms}", from.0, from.1, to.0, to.1),
                u64::from(*ms),
            ),
            Inject::Key(name) => (format!("key {name}"), 0),
            Inject::Text(text) => {
                if text.chars().count() > MAX_TEXT {
                    return Err(Failed::Said(format!(
                        "text longer than {MAX_TEXT} characters"
                    )));
                }
                (format!("text {}", crate::image::base64(text.as_bytes())), 0)
            }
        };
        match self.ask(&request, wait)? {
            Said::Ok => Ok(()),
            said => self.unexpected(&said),
        }
    }

    fn mark(&mut self) -> Result<(), Failed> {
        match self.ask("mark", 0)? {
            Said::Ok => Ok(()),
            said => self.unexpected(&said),
        }
    }

    fn panel(&mut self, on: bool) -> Result<(), Failed> {
        match self.ask(if on { "panel 2" } else { "panel 0" }, 0)? {
            Said::Ok => Ok(()),
            said => self.unexpected(&said),
        }
    }

    fn settle(&mut self, max_ms: u64, package: Option<&str>) -> Result<bool, Failed> {
        let mut request = format!("settle {SETTLE_QUIET_MS} {FIRST_MS} {max_ms}");
        if let Some(package) = package {
            request.push(' ');
            request.push_str(package);
        }
        match self.ask(&request, max_ms)? {
            Said::Settled(settled) => {
                self.busy = !settled;
                Ok(settled)
            }
            said => self.unexpected(&said),
        }
    }

    fn quiet(&mut self, quiet_ms: u64, max_ms: u64) -> Result<bool, Failed> {
        // Counted from now: no act to answer, so the first event is waited for as long as the quiet after one.
        self.mark()?;
        match self.ask(&format!("settle {quiet_ms} {quiet_ms} {max_ms}"), max_ms)? {
            Said::Settled(settled) => {
                self.busy = !settled;
                Ok(settled)
            }
            said => self.unexpected(&said),
        }
    }

    fn dump_service(&mut self, name: &str, args: &[&str]) -> Result<String, Failed> {
        let word = |w: &str| !w.is_empty() && !w.contains(char::is_whitespace);
        if !matches!(name, "window" | "activity") || !args.iter().all(|a| word(a)) {
            return Err(Failed::Said(format!("no dump of {name} {args:?}")));
        }
        let mut request = format!("dump-service {name}");
        for arg in args {
            request.push(' ');
            request.push_str(arg);
        }
        match self.ask(&request, 0)? {
            Said::Text(text) => Ok(text),
            said => self.unexpected(&said),
        }
    }

    fn setting(&mut self, namespace: &str, key: &str) -> Result<Option<String>, Failed> {
        let word =
            |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !word(namespace) || !word(key) {
            return Err(Failed::Said(format!(
                "{namespace} {key} is not a setting's name"
            )));
        }
        match self.ask(&format!("setting {namespace} {key}"), 0)? {
            Said::Value(value) => Ok(value),
            said => self.unexpected(&said),
        }
    }

    fn shot(&mut self, width: u32, height: u32, region: Option<[u32; 4]>) -> Result<Shot, Failed> {
        let mut request = format!("shot {width} {height} {JPEG_QUALITY}");
        if let Some([x, y, w, h]) = region {
            let _ = write!(request, " {x} {y} {w} {h}");
        }
        match self.ask(&request, 0)? {
            Said::Shot(shot) if shot.width == width && shot.height == height => Ok(shot),
            said => self.unexpected(&said),
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.close();
    }
}

/// Reads what the helper writes until its stdout ends or the harness stops listening.
fn listen(mut out: impl BufRead, tx: &mpsc::Sender<Said>) {
    loop {
        match next(&mut out) {
            Ok(Some(said)) => {
                if tx.send(said).is_err() {
                    return;
                }
            }
            Ok(None) => return,
            Err(why) => {
                let _ = tx.send(Said::Broken(why));
                return;
            }
        }
    }
}

/// One thing the helper wrote: a line, and for a dump the XML after it. `None` at the end of its output.
fn next(out: &mut impl BufRead) -> Result<Option<Said>, String> {
    let mut line = String::new();
    let read = out
        .by_ref()
        .take(4096)
        .read_line(&mut line)
        .map_err(|e| format!("the reader's output was not read: {e}"))?;
    if read == 0 {
        return Ok(None);
    }
    let line = line.trim_end_matches(['\n', '\r']);
    let mut words = line.splitn(2, ' ');
    let said = match (words.next(), words.next()) {
        (Some("ready"), None) => Said::Ready,
        (Some("ok"), None) => Said::Ok,
        (Some("err"), why) => Said::Err(why.unwrap_or("").to_owned()),
        (Some("unset"), None) => Said::Value(None),
        (Some("value"), Some(data)) => {
            let bytes =
                crate::image::unbase64(data).ok_or_else(|| format!("the reader wrote {line:?}"))?;
            Said::Value(Some(String::from_utf8_lossy(&bytes).into_owned()))
        }
        (Some("text"), Some(rest)) => {
            let [bytes] = numbers(rest, line)?[..] else {
                return Err(format!("the reader wrote {line:?}"));
            };
            let text = body(out, bytes, MAX_XML)?;
            Said::Text(String::from_utf8_lossy(&text).into_owned())
        }
        (Some("settled"), Some(rest)) => match numbers(rest, line)?[..] {
            [settled, _age] => Said::Settled(settled == 1),
            _ => return Err(format!("the reader wrote {line:?}")),
        },
        (Some("jpeg"), Some(rest)) => {
            let [width, height, bytes] = numbers(rest, line)?[..] else {
                return Err(format!("the reader wrote {line:?}"));
            };
            let jpeg = body(out, bytes, MAX_JPEG)?;
            let edge = |n: u64| u32::try_from(n).map_err(|_| format!("the reader wrote {line:?}"));
            Said::Shot(Shot {
                width: edge(width)?,
                height: edge(height)?,
                jpeg,
            })
        }
        (Some("ok"), Some(rest)) => {
            let [settled, _age, bytes] = numbers(rest, line)?[..] else {
                return Err(format!("the reader wrote {line:?}"));
            };
            let xml = body(out, bytes, MAX_XML)?;
            let xml =
                String::from_utf8(xml).map_err(|_| "the reader's XML is not UTF-8".to_owned())?;
            Said::Dump(Dump {
                xml,
                settled: settled == 1,
            })
        }
        _ => return Err(format!("the reader wrote {line:?}")),
    };
    Ok(Some(said))
}

fn numbers(rest: &str, line: &str) -> Result<Vec<u64>, String> {
    rest.split(' ')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| format!("the reader wrote {line:?}"))
}

/// The `bytes` after an answer's line, at most `max`.
fn body(out: &mut impl BufRead, bytes: u64, max: usize) -> Result<Vec<u8>, String> {
    let bytes = usize::try_from(bytes)
        .ok()
        .filter(|n| *n <= max)
        .ok_or_else(|| format!("the reader would write {bytes} bytes"))?;
    let mut data = vec![0; bytes];
    out.read_exact(&mut data)
        .map_err(|e| format!("the reader's answer was cut short: {e}"))?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(text: &[u8]) -> Vec<Said> {
        let mut out = text;
        let mut all = Vec::new();
        while let Some(s) = next(&mut out).unwrap() {
            all.push(s);
        }
        all
    }

    #[test]
    fn the_helper_s_lines_are_read() {
        let xml = "<hierarchy><node text=\"a\"/></hierarchy>";
        let text = format!(
            "ready\nok\nok 1 420 {}\n{xml}err no window is active\n",
            xml.len()
        );
        assert_eq!(
            said(text.as_bytes()),
            vec![
                Said::Ready,
                Said::Ok,
                Said::Dump(Dump {
                    xml: xml.to_owned(),
                    settled: true
                }),
                Said::Err("no window is active".to_owned()),
            ]
        );
    }

    #[test]
    fn the_helper_s_other_answers_are_read() {
        let text = "settled 1 20\nsettled 0 3\nvalue Mg==\nunset\njpeg 2 1 3\nabctext 5\nhello";
        assert_eq!(
            said(text.as_bytes()),
            vec![
                Said::Settled(true),
                Said::Settled(false),
                Said::Value(Some("2".to_owned())),
                Said::Value(None),
                Said::Shot(Shot {
                    width: 2,
                    height: 1,
                    jpeg: b"abc".to_vec()
                }),
                Said::Text("hello".to_owned()),
            ]
        );
        assert!(next(&mut &b"value !!\n"[..]).is_err());
        assert!(next(&mut &b"jpeg 2 1 99999999999\n"[..]).is_err());
        assert!(next(&mut &b"settled 1\n"[..]).is_err());
    }

    /// A helper that works the screen: each request answered as the real one would, and each line written to
    /// `$LOG`.
    const WORKER: &str = r#"
echo ready
while read -r what rest; do
  echo "$what $rest" >> "$LOG"
  case "$what" in
    tap|swipe|key|text|mark) echo ok ;;
    settle) echo "settled 1 150" ;;
    setting) if [ "$rest" = "global zen_mode" ]; then echo "value MQ=="; else echo unset; fi ;;
    dump-service) printf 'text 2\nhi' ;;
    shot) set -- $rest; printf 'jpeg %s %s 2\nAB' "$1" "$2" ;;
    *) echo "err unknown request" ;;
  esac
done
"#;

    #[test]
    fn the_helper_injects_waits_reads_settings_dumps_and_shoots() {
        let log =
            std::path::Path::new("/tmp").join(format!("reader-worker-{}", std::process::id()));
        let _ = std::fs::remove_file(&log);
        let mut helper = fake(WORKER);
        helper
            .env
            .push(("LOG".to_owned(), log.display().to_string()));
        helper.inject(&Inject::Tap(10, 20)).unwrap();
        helper.inject(&Inject::Swipe((1, 2), (3, 4), 300)).unwrap();
        helper.inject(&Inject::Key("KEYCODE_BACK")).unwrap();
        helper.inject(&Inject::Text("a b%s")).unwrap();
        helper.mark().unwrap();
        assert!(helper.settle(1500, Some("com.android.settings")).unwrap());
        assert!(helper.quiet(1000, 3800).unwrap());
        assert_eq!(
            helper.setting("global", "zen_mode").unwrap(),
            Some("1".to_owned())
        );
        assert_eq!(helper.setting("global", "other").unwrap(), None);
        assert_eq!(helper.dump_service("window", &["-a"]).unwrap(), "hi");
        let shot = helper.shot(743, 1568, Some([0, 0, 10, 10])).unwrap();
        assert_eq!(
            (shot.width, shot.height, shot.jpeg),
            (743, 1568, b"AB".to_vec())
        );
        // Names that could smuggle a second request are refused before anything is asked.
        assert!(matches!(
            helper.setting("global", "a b"),
            Err(Failed::Said(_))
        ));
        assert!(matches!(
            helper.dump_service("package", &[]),
            Err(Failed::Said(_))
        ));
        helper.close();
        let lines = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_file(&log);
        assert_eq!(
            lines.lines().collect::<Vec<_>>(),
            [
                "tap 10 20",
                "swipe 1 2 3 4 300",
                "key KEYCODE_BACK",
                "text YSBiJXM=",
                "mark ",
                "settle 100 450 1500 com.android.settings",
                "mark ",
                "settle 1000 1000 3800",
                "setting global zen_mode",
                "setting global other",
                "dump-service window -a",
                "shot 743 1568 80 0 0 10 10",
            ]
        );
    }

    #[test]
    fn a_dump_that_has_not_settled_says_so() {
        let text = "ok 0 12 2\n<>";
        assert_eq!(
            said(text.as_bytes()),
            vec![Said::Dump(Dump {
                xml: "<>".to_owned(),
                settled: false
            })]
        );
    }

    #[test]
    fn garbage_and_a_cut_dump_are_errors() {
        assert!(next(&mut &b"hello\n"[..]).is_err());
        assert!(next(&mut &b"ok 1 2\n"[..]).is_err());
        assert!(next(&mut &b"ok 1 2 10\nshort"[..]).is_err());
        assert!(next(&mut &b"ok 1 2 999999999999\n"[..]).is_err());
    }

    /// A helper in a shell script: ready, then each `dump` answered with one element whose text says how many
    /// reads it has answered, and `settled` 0 when asked for all.
    const FAKE: &str = r#"
echo ready
n=0
while read -r what all quiet max; do
  n=$((n+1))
  case "$what" in
    dump)
      xml="<hierarchy><node text=\"read $n\" package=\"com.android.settings\" bounds=\"[0,0][10,10]\"/></hierarchy>"
      if [ "$all" = 1 ]; then s=0; else s=1; fi
      printf 'ok %s 5 %s\n%s' "$s" "${#xml}" "$xml" ;;
    *) echo "err unknown request" ;;
  esac
done
"#;

    fn fake(script: &str) -> Helper {
        Helper::program("/bin/sh", &["-c", script])
    }

    #[test]
    fn the_helper_is_started_once_and_answers_each_read() {
        let mut helper = fake(FAKE);
        let first = helper.dump(false).unwrap();
        assert!(first.settled);
        assert!(first.xml.contains("read 1"), "{}", first.xml);
        let second = helper.dump(true).unwrap();
        assert!(!second.settled);
        assert!(second.xml.contains("read 2"), "{}", second.xml);
        let nodes = crate::tree::parse(&second.xml).unwrap();
        assert_eq!(nodes[0].package, "com.android.settings");
    }

    #[test]
    fn a_helper_that_ended_is_started_again() {
        let mut helper = fake(
            "echo ready; read -r line; xml='<hierarchy/>'; printf 'ok 1 0 %s\\n%s' ${#xml} \"$xml\"; exit 0",
        );
        assert!(helper.dump(false).is_ok());
        // It exited after one read; the next read starts it again.
        thread::sleep(Duration::from_millis(100));
        assert!(helper.dump(false).is_ok());
    }

    #[test]
    fn a_helper_that_cannot_connect_says_why() {
        let mut helper = fake("echo 'err could not connect: SecurityException: no'; exit 1");
        let why = helper.dump(false).unwrap_err();
        assert!(why.contains("SecurityException"), "{why}");
        assert!(helper.running.is_none());
    }

    #[test]
    fn a_helper_that_breaks_mid_read_is_closed() {
        let mut helper = fake("echo ready; read -r line; echo garbage; sleep 30");
        let why = helper.dump(false).unwrap_err();
        assert!(why.contains("garbage"), "{why}");
        assert!(
            helper.running.is_none(),
            "a broken helper is killed and waited for"
        );
    }

    #[test]
    fn a_program_that_is_not_there_does_not_start() {
        let mut helper = Helper::program("/nonexistent/app_process", &[]);
        assert!(helper.dump(false).unwrap_err().contains("did not start"));
    }

    #[test]
    fn the_jar_is_written_beside_the_session_once() {
        let dir = std::path::Path::new("/tmp").join(format!("reader-jar-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let helper = Helper::app_process(&dir);
        helper.place_jar().unwrap();
        assert_eq!(std::fs::read(dir.join("reader.jar")).unwrap(), JAR);
        helper.place_jar().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
