//! A [`Device`] that is the Android the hand runs on, worked through the
//! tools in `/system/bin`. The hand must run as root, or as the shell user.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use super::image::{self, Frame};
use super::tree::{self, Node};
use super::window::{self, Window};
use super::{Act, Device, ScreenError};
use crate::BoxFuture;

/// Where the tools are.
const BIN: &str = "/system/bin";

/// Runs one program and gives what it wrote to stdout.
pub trait Run: Send + Sync {
    /// Runs `program` in `/system/bin` with `args`. A program that fails, or
    /// exits other than 0, is an error that says what it wrote.
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<u8>, String>>;
}

/// Runs programs as processes, each with a time limit.
#[derive(Clone, Debug)]
pub struct System {
    /// How long one program may run.
    pub timeout: Duration,
    /// The most bytes kept of its stdout. A screen capture of a 1440x3040
    /// screen is 17.5 MB.
    pub max_output: usize,
}

impl Default for System {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            max_output: 64 * 1024 * 1024,
        }
    }
}

impl Run for System {
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let mut command = Command::new(Path::new(BIN).join(program));
            command
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let output = tokio::time::timeout(self.timeout, command.output())
                .await
                .map_err(|_| format!("{program} ran longer than {} s", self.timeout.as_secs()))?
                .map_err(|error| format!("{program} could not run: {error}"))?;
            if !output.status.success() {
                let said = String::from_utf8_lossy(if output.stderr.is_empty() {
                    &output.stdout
                } else {
                    &output.stderr
                });
                let said = said.trim();
                return Err(format!(
                    "{program} failed ({}): {}",
                    output.status,
                    &said[..said.floor_char_boundary(500)]
                ));
            }
            // uiautomator says it failed only on stderr, and exits 0.
            if output.stdout.is_empty() && !output.stderr.is_empty() {
                let said = String::from_utf8_lossy(&output.stderr);
                let said = said.trim();
                return Err(format!(
                    "{program} failed: {}",
                    &said[..said.floor_char_boundary(500)]
                ));
            }
            if output.stdout.len() > self.max_output {
                return Err(format!(
                    "{program} wrote more than {} bytes",
                    self.max_output
                ));
            }
            Ok(output.stdout)
        })
    }
}

/// The phone the hand runs on.
#[derive(Clone, Debug, Default)]
pub struct Android<R = System> {
    run: R,
}

impl Android {
    /// The phone this process runs on, if it is one: `None` where there is
    /// no `/system/bin/screencap`.
    pub fn here() -> Option<Self> {
        Path::new(BIN)
            .join("screencap")
            .exists()
            .then(Self::default)
    }
}

impl<R: Run> Android<R> {
    /// A phone whose tools are run by `run`.
    pub fn with(run: R) -> Self {
        Self { run }
    }

    async fn text(&self, program: &str, args: &[&str]) -> Result<String, ScreenError> {
        let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
        let out = self
            .run
            .run(program, &args)
            .await
            .map_err(ScreenError::Failed)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Starts `package`'s launcher activity as the launcher does: its task
    /// comes to the front as it was left, or starts.
    async fn launch(&self, package: &str) -> Result<(), ScreenError> {
        const MAIN: [&str; 4] = [
            "-a",
            "android.intent.action.MAIN",
            "-c",
            "android.intent.category.LAUNCHER",
        ];
        let mut resolve = vec!["package", "resolve-activity", "--brief"];
        resolve.extend(MAIN);
        resolve.push(package);
        let said = self.text("cmd", &resolve).await?;
        let Some(component) = said
            .lines()
            .map(str::trim)
            .rfind(|line| line.contains('/') && !line.contains(' '))
        else {
            return Err(ScreenError::Failed(format!(
                "{package} has no app to launch"
            )));
        };
        // NEW_TASK and RESET_TASK_IF_NEEDED, as a launcher sends them.
        let mut start = vec!["activity", "start-activity"];
        start.extend(MAIN);
        start.extend(["-f", "0x10200000", "-n", component]);
        let said = self.text("cmd", &start).await?;
        match said.lines().find(|line| line.starts_with("Error")) {
            Some(error) => Err(ScreenError::Failed(format!(
                "{package} did not start: {error}"
            ))),
            None => Ok(()),
        }
    }

    async fn input(&self, args: &[&str]) -> Result<(), ScreenError> {
        let mut all = vec!["input"];
        all.extend_from_slice(args);
        self.text("cmd", &all).await.map(drop)
    }
}

impl<R: Run> Device for Android<R> {
    fn window(&self) -> BoxFuture<'_, Result<Window, ScreenError>> {
        Box::pin(async move {
            let text = self.text("dumpsys", &["window"]).await?;
            window::parse(&text).map_err(ScreenError::Failed)
        })
    }

    fn tree(&self, all: bool) -> BoxFuture<'_, Result<Vec<Node>, ScreenError>> {
        Box::pin(async move {
            let args: &[&str] = if all {
                &["dump", "/dev/stdout"]
            } else {
                &["dump", "--compressed", "/dev/stdout"]
            };
            let text = self.text("uiautomator", args).await.map_err(|error| match error {
                ScreenError::Failed(said) if said.contains("could not get idle state") => {
                    ScreenError::Failed(
                        "the screen's elements cannot be read now: something on it keeps moving, and \
                         uiautomator waits for it to stop. A screenshot still works."
                            .into(),
                    )
                }
                other => other,
            })?;
            tree::parse(&text).map_err(ScreenError::Failed)
        })
    }

    fn capture(&self) -> BoxFuture<'_, Result<Frame, ScreenError>> {
        Box::pin(async move {
            let raw = self
                .run
                .run("screencap", &[])
                .await
                .map_err(ScreenError::Failed)?;
            image::decode(&raw).map_err(ScreenError::Failed)
        })
    }

    fn act<'a>(&'a self, act: &'a Act) -> BoxFuture<'a, Result<(), ScreenError>> {
        Box::pin(async move {
            match act {
                Act::Tap { x, y } => self.input(&["tap", &x.to_string(), &y.to_string()]).await,
                Act::Swipe { from, to, ms } => {
                    let words = [from.0, from.1, to.0, to.1, *ms].map(|n| n.to_string());
                    let mut args = vec!["swipe"];
                    args.extend(words.iter().map(String::as_str));
                    self.input(&args).await
                }
                Act::Text(text) => self.input(&["text", &input_text(text)]).await,
                Act::Key(key) => self.input(&["keyevent", key.code()]).await,
                Act::Launch(package) => self.launch(package).await,
            }
        })
    }
}

/// `text` as `input text` takes it: `%s` for each space. [`Act::Text`]
/// holds only printable ASCII and never `%s`, so nothing else needs it.
fn input_text(text: &str) -> String {
    text.replace(' ', "%s")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::capabilities::screen::Key;

    /// Answers each program with canned output, and keeps what was run.
    #[derive(Default)]
    struct Fake {
        answers: Vec<(&'static str, Result<Vec<u8>, String>)>,
        ran: Mutex<Vec<String>>,
    }

    impl Run for Fake {
        fn run<'a>(
            &'a self,
            program: &'a str,
            args: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<u8>, String>> {
            self.ran.lock().unwrap().push(
                format!("{program} {}", args.join(" "))
                    .trim_end()
                    .to_owned(),
            );
            let answer = self
                .answers
                .iter()
                .find(|(prefix, _)| format!("{program} {}", args.join(" ")).starts_with(prefix))
                .map_or_else(|| Ok(Vec::new()), |(_, answer)| answer.clone());
            Box::pin(async move { answer })
        }
    }

    fn phone(answers: Vec<(&'static str, Result<Vec<u8>, String>)>) -> Android<Fake> {
        Android::with(Fake {
            answers,
            ..Fake::default()
        })
    }

    #[tokio::test]
    async fn each_act_runs_the_tool_that_does_it() {
        let phone = phone(vec![(
            "cmd package resolve-activity",
            Ok(b"priority=0 preferredOrder=0 match=0x108000 specificIndex=-1 isDefault=true\ncom.android.settings/.Settings\n".to_vec()),
        )]);
        for act in [
            Act::Tap { x: 10, y: 20 },
            Act::Swipe {
                from: (1, 2),
                to: (3, 4),
                ms: 300,
            },
            Act::Text("hi there".into()),
            Act::Key(Key::Back),
            Act::Launch("com.android.settings".into()),
        ] {
            phone.act(&act).await.unwrap();
        }
        assert_eq!(
            *phone.run.ran.lock().unwrap(),
            [
                "cmd input tap 10 20",
                "cmd input swipe 1 2 3 4 300",
                "cmd input text hi%sthere",
                "cmd input keyevent KEYCODE_BACK",
                "cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER com.android.settings",
                "cmd activity start-activity -a android.intent.action.MAIN -c android.intent.category.LAUNCHER -f 0x10200000 -n com.android.settings/.Settings",
            ]
        );
    }

    #[tokio::test]
    async fn a_launch_of_an_app_that_is_not_there_or_does_not_start_fails() {
        let missing = phone(vec![(
            "cmd package resolve-activity",
            Ok(b"No activity found\n".to_vec()),
        )]);
        let error = missing
            .act(&Act::Launch("org.example".into()))
            .await
            .unwrap_err();
        assert!(matches!(error, ScreenError::Failed(e) if e.contains("no app to launch")));
        let broken = phone(vec![
            (
                "cmd package resolve-activity",
                Ok(b"org.example/.Main\n".to_vec()),
            ),
            (
                "cmd activity start-activity",
                Ok(b"Starting: Intent { cmp=org.example/.Main }\nError type 3\n".to_vec()),
            ),
        ]);
        let error = broken
            .act(&Act::Launch("org.example".into()))
            .await
            .unwrap_err();
        assert!(matches!(error, ScreenError::Failed(e) if e.contains("did not start")));
    }

    #[tokio::test]
    async fn uiautomator_that_cannot_settle_says_a_screenshot_still_works() {
        let phone = phone(vec![(
            "uiautomator",
            Err("uiautomator failed: ERROR: could not get idle state.".into()),
        )]);
        let error = phone.tree(false).await.unwrap_err();
        assert!(matches!(error, ScreenError::Failed(e) if e.contains("A screenshot still works")));
    }

    #[tokio::test]
    async fn reads_are_parsed_and_failures_said() {
        let xml = r#"<hierarchy rotation="0"><node text="a" bounds="[0,0][10,10]" /></hierarchy>"#;
        let mut raw = Vec::new();
        for word in [1u32, 1, 1, 0] {
            raw.extend_from_slice(&word.to_le_bytes());
        }
        raw.extend_from_slice(&[9, 8, 7, 255]);
        let phone = phone(vec![
            ("uiautomator", Ok(xml.as_bytes().to_vec())),
            ("screencap", Ok(raw)),
            (
                "dumpsys",
                Err("dumpsys failed (exit status: 1): no service".into()),
            ),
        ]);
        assert_eq!(phone.tree(false).await.unwrap()[0].text, "a");
        assert_eq!(phone.capture().await.unwrap().rgb, vec![9, 8, 7]);
        assert!(
            matches!(phone.window().await, Err(ScreenError::Failed(e)) if e.contains("no service"))
        );
        phone.tree(true).await.unwrap();
        let ran = phone.run.ran.lock().unwrap();
        assert!(ran.contains(&"uiautomator dump --compressed /dev/stdout".to_owned()));
        assert!(ran.contains(&"uiautomator dump /dev/stdout".to_owned()));
    }

    #[tokio::test]
    async fn a_real_process_is_run_with_a_limit() {
        // /system/bin is not here; the runner says so rather than panicking.
        let error = System::default()
            .run("no-such-tool", &[])
            .await
            .unwrap_err();
        assert!(error.contains("could not run"), "{error}");
    }
}
