use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mensor_hand::{CallFuture, Capability};
use mensor_protocol::{CapabilityDecl, OperationDecl, Reply};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::capture::Capture;

#[cfg(not(target_os = "macos"))]
mod group;
#[cfg(target_os = "macos")]
mod job;

#[cfg(not(target_os = "macos"))]
use group::Started;
#[cfg(target_os = "macos")]
use job::Started;

/// How long output is read after a command exits. A process the command left
/// running may hold its pipes open for as long as it lives.
const DRAIN: Duration = Duration::from_millis(250);

/// How long a command that was killed may take to end.
const KILLED: Duration = Duration::from_secs(5);

/// The `commands` capability: runs shell commands on the hand's machine.
///
/// Its one operation, `bash`, runs a command with `bash -c` in the hand's
/// directory, in a process group of its own. A command that is cancelled or
/// runs out of time is killed with everything it started. What a finished
/// command leaves running lives on until the last copy of these commands is
/// dropped, which is when its hand ends: then every group they started is
/// killed. [`Commands::end`] does that sooner, waits for it and tells whether
/// it worked.
///
/// On macOS they run in a launchd job of the hand's own, and its end kills
/// everything they started, in those groups or not. If that cannot be made
/// sure of, no command runs. It needs macOS 14.2, and the hand's user logged
/// in at the screen.
#[derive(Clone, Debug)]
pub struct Commands {
    directory: PathBuf,
    hidden: Vec<String>,
    started: Arc<Started>,
    /// The most bytes kept of each of a command's output streams.
    pub max_output: usize,
    /// How long a command may run when its call does not say.
    pub timeout: Duration,
}

impl Commands {
    /// Commands that run in `directory`.
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            hidden: Vec::new(),
            started: Arc::default(),
            max_output: 64 * 1024,
            timeout: Duration::from_mins(10),
        }
    }

    /// Keeps these environment variables out of every command. A hand's own
    /// credentials belong here: a command the model writes inherits whatever
    /// the hand's process has. This removes them from a command's
    /// environment only. It is no sandbox, and a command may still be able
    /// to read them from the hand's process where the machine allows it.
    #[must_use]
    pub fn hide(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.hidden.extend(names.into_iter().map(Into::into));
        self
    }

    /// Kills whatever these commands and every copy of them have running, or
    /// left running, and waits until it has ended. That is all the drop of the
    /// last copy would kill, a command just cancelled included. One that is
    /// called after this returns runs as ever.
    ///
    /// # Errors
    ///
    /// When some of it refuses to be killed, as root's does, or is still there
    /// after a few seconds, or it cannot be told. The next call tries again,
    /// and tells of it for as long as it is there.
    pub async fn end(&self) -> io::Result<()> {
        self.started.end().await
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bash {
    command: String,
    timeout_ms: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Ran {
    /// The exit code, when the command exited.
    #[serde(skip_serializing_if = "Option::is_none")]
    exit: Option<i32>,
    /// Whether the command was killed for running out of time.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    timed_out: bool,
    stdout: String,
    stderr: String,
    /// Whether part of the output was left out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
}

impl Capability for Commands {
    fn declare(&self) -> CapabilityDecl {
        CapabilityDecl {
            name: "commands".into(),
            operations: vec![OperationDecl {
                name: "bash".into(),
                description: "Run a shell command with bash in the working directory. Returns \
                              its exit code, stdout and stderr."
                    .into(),
                input: json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "The command to run."},
                        "timeoutMs": {
                            "type": "integer",
                            "description": "Kill the command after this many milliseconds.",
                        },
                    },
                    "required": ["command"],
                }),
            }],
        }
    }

    fn call(&self, operation: &str, input: Value) -> CallFuture<'_> {
        let operation = operation.to_owned();
        Box::pin(async move {
            if operation != "bash" {
                return Reply::Error(format!("commands has no operation named {operation}"));
            }
            match mensor_hand::input::<Bash>(&operation, input) {
                Ok(bash) => self.bash(bash).await,
                Err(reply) => reply,
            }
        })
    }
}

impl Commands {
    async fn bash(&self, bash: Bash) -> Reply {
        // `PWD` names the directory too: a shell trusts it when it matches
        // where it starts, and otherwise finds its way up the parents
        // itself, which some builds (Android's bash, below /data) cannot.
        let directory =
            std::path::absolute(&self.directory).unwrap_or_else(|_| self.directory.clone());
        let started = self
            .started
            .start(&bash.command, &directory, &self.hidden)
            .await;
        let mut running = match started {
            Ok(running) => running,
            Err(error) => return Reply::Error(format!("the command could not start: {error}")),
        };

        let stdout = Arc::new(Mutex::new(Capture::new(self.max_output)));
        let stderr = Arc::new(Mutex::new(Capture::new(self.max_output)));
        let mut readers = Vec::new();
        let (out, err) = running.output();
        if let Some(pipe) = out {
            readers.push(tokio::spawn(read(pipe, Arc::clone(&stdout))));
        }
        if let Some(pipe) = err {
            readers.push(tokio::spawn(read(pipe, Arc::clone(&stderr))));
        }
        let mut readers = Readers(readers);

        // If this future is dropped, `running` kills the command and
        // everything it started.
        let limit = bash.timeout_ms.map_or(self.timeout, Duration::from_millis);
        let (exit, timed_out) = match timeout(limit, running.wait()).await {
            Ok(Ok(exit)) => (exit, false),
            Ok(Err(error)) => {
                return Reply::Error(format!("the command could not be waited on: {error}"));
            }
            Err(_) => {
                running.kill();
                if timeout(KILLED, running.wait()).await.is_err() {
                    tracing::warn!("a command that ran out of time may still be running");
                }
                (None, true)
            }
        };
        readers.drain().await;

        let (stdout, cut_out) = lock(&stdout).text();
        let (stderr, cut_err) = lock(&stderr).text();
        let ran = Ran {
            exit,
            timed_out,
            stdout,
            stderr,
            truncated: cut_out || cut_err,
        };
        Reply::Output(serde_json::to_value(ran).expect("a command's result is JSON"))
    }
}

async fn read(mut pipe: impl AsyncRead + Unpin, into: Arc<Mutex<Capture>>) {
    let mut buffer = vec![0u8; 16 * 1024];
    while let Ok(read) = pipe.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        lock(&into).push(&buffer[..read]);
    }
}

fn lock(capture: &Mutex<Capture>) -> std::sync::MutexGuard<'_, Capture> {
    capture.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The tasks that read a command's output.
struct Readers(Vec<JoinHandle<()>>);

impl Readers {
    /// Gives the readers a moment to finish, then stops them.
    async fn drain(&mut self) {
        let readers = std::mem::take(&mut self.0);
        let aborts: Vec<_> = readers.iter().map(JoinHandle::abort_handle).collect();
        let all = async {
            for reader in readers {
                let _ = reader.await;
            }
        };
        if timeout(DRAIN, all).await.is_err() {
            for abort in aborts {
                abort.abort();
            }
        }
    }
}

impl Drop for Readers {
    fn drop(&mut self) {
        for reader in &self.0 {
            reader.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    async fn bash(commands: &Commands, input: Value) -> Value {
        match commands.call("bash", input).await {
            Reply::Output(output) => output,
            Reply::Error(error) => panic!("bash failed: {error}"),
            Reply::Shown { .. } => panic!("bash gave images"),
        }
    }

    fn here() -> (tempfile::TempDir, Commands) {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::new(dir.path());
        (dir, commands)
    }

    #[tokio::test]
    async fn a_command_returns_its_exit_code_and_both_streams() {
        let (_dir, commands) = here();
        let ran = bash(
            &commands,
            json!({"command": "echo out; echo err >&2; exit 3"}),
        )
        .await;
        assert_eq!(
            ran,
            json!({"exit": 3, "stdout": "out\n", "stderr": "err\n"})
        );
    }

    #[tokio::test]
    async fn a_command_is_told_its_directory_in_pwd() {
        // Through a link, so the shell's `PWD` shows whether it was told
        // the directory (the link) or had to find it (the target).
        let (dir, _) = here();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let commands = Commands::new(&link);
        let ran = bash(&commands, json!({"command": "printf %s \"$PWD\""})).await;
        assert_eq!(ran["stdout"], json!(link.to_str().unwrap()));
        assert_eq!(ran["stderr"], json!(""));
    }

    #[tokio::test]
    async fn a_command_out_of_time_is_killed() {
        let (_dir, commands) = here();
        // The first command may wait for what runs them all.
        bash(&commands, json!({"command": "true"})).await;
        let started = Instant::now();
        let ran = bash(
            &commands,
            json!({"command": "echo started; sleep 30", "timeoutMs": 2000}),
        )
        .await;
        assert_eq!(ran["timedOut"], json!(true));
        assert_eq!(ran["stdout"], json!("started\n"));
        assert!(ran.get("exit").is_none());
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[tokio::test]
    async fn a_dropped_call_kills_its_command() {
        let (dir, commands) = here();
        // The shell may exec its last command: the child it starts in the
        // background shows the whole group is killed.
        let pid = dropped(&dir, &commands, "sleep 30 & echo $! > pid; wait").await;
        until_gone(&[pid]).await;
    }

    /// Calls `command`, drops the call once it has written `pid`, and gives
    /// that.
    async fn dropped(dir: &tempfile::TempDir, commands: &Commands, command: &str) -> String {
        let mut call = Box::pin(commands.call("bash", json!({"command": command})));
        loop {
            tokio::select! {
                _ = &mut call => panic!("the command ended"),
                () = tokio::time::sleep(Duration::from_millis(10)) => {
                    let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap_or_default();
                    if pid.ends_with('\n') {
                        break pid.trim().to_owned();
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn what_a_finished_command_leaves_running_does_not_hold_its_result() {
        let (dir, commands) = here();
        // The leftover waits for `go`, which comes only once the result is
        // back: a result that waited on it would never come.
        let leftover = "(until [ -e go ]; do sleep 0.01; done; touch later) & echo started";
        // The first command may wait for what runs them all.
        bash(&commands, json!({"command": "true"})).await;
        let ran = timeout(
            Duration::from_secs(10),
            bash(&commands, json!({"command": leftover})),
        )
        .await
        .expect("the result waited on the leftover");
        assert_eq!(
            (ran["exit"].clone(), ran["stdout"].clone()),
            (json!(0), json!("started\n"))
        );
        std::fs::write(dir.path().join("go"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.path().join("later").exists() {
            assert!(Instant::now() < deadline, "the leftover was killed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Whether the process `pid` is gone: ended, if not yet reaped.
    fn gone(pid: &str) -> bool {
        let state = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout).trim().to_owned();
        state.is_empty() || state.starts_with('Z')
    }

    #[tokio::test]
    async fn what_commands_leave_running_ends_when_their_hand_does() {
        let (_dir, commands) = here();
        let leftover = "sleep 30 >/dev/null 2>&1 & echo $!";
        let first = bash(&commands, json!({"command": leftover})).await;
        let second = bash(&commands.clone(), json!({"command": leftover})).await;
        let pids: Vec<String> = [first, second]
            .iter()
            .map(|ran| ran["stdout"].as_str().unwrap().trim().to_owned())
            .collect();
        assert!(pids.iter().all(|pid| !gone(pid)), "{pids:?}");

        drop(commands);
        until_gone(&pids).await;
    }

    #[tokio::test]
    async fn an_end_has_ended_everything_and_new_commands_go_on() {
        let (dir, commands) = here();
        #[cfg(target_os = "macos")]
        let leftover = DETACHES;
        #[cfg(not(target_os = "macos"))]
        let leftover = "sleep 30 >/dev/null 2>&1 & echo $!";
        let left = bash(&commands, json!({"command": leftover})).await;
        let started = "sleep 30 & echo $! > pid; wait";
        let pid = dropped(&dir, &commands, started).await;

        commands.clone().end().await.unwrap();
        let left = left["stdout"].as_str().unwrap().trim();
        assert!(gone(left) && gone(&pid), "{left} or {pid} lives on");

        let ran = bash(&commands, json!({"command": "echo on"})).await;
        assert_eq!(ran["stdout"], json!("on\n"));
        commands.end().await.unwrap();
        commands.end().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "it needs sudo without a password, as CI has"]
    async fn an_end_tells_of_what_refuses_it_for_as_long_as_it_is_there() {
        let (_dir, commands) = here();
        let root = "sudo -n sh -c 'echo up; exec sleep 8' 2>/dev/null & sleep 1";
        let ran = bash(&commands, json!({"command": root})).await;
        assert_eq!(ran["stdout"], json!("up\n"));
        for _ in 0..2 {
            let error = commands.end().await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while let Err(error) = commands.end().await {
            assert!(Instant::now() < deadline, "{error}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Leaves a program in a session of its own, and prints its pid.
    #[cfg(target_os = "macos")]
    const DETACHES: &str = "/usr/bin/perl -MPOSIX -e 'exit if fork; POSIX::setsid(); \
                            if ($pid = fork) { print \"$pid\\n\"; exit } \
                            close STDOUT; close STDERR; exec \"/bin/sleep\", \"30\"'";

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn what_a_command_detaches_ends_with_its_hand() {
        let (_dir, commands) = here();
        let ran = bash(&commands, json!({"command": DETACHES})).await;
        // The first parent may end before the second prints.
        let ran = match ran["stdout"].as_str().unwrap().trim() {
            "" => panic!("no pid: {ran}"),
            pid => pid.to_owned(),
        };
        assert!(!gone(&ran));
        drop(commands);
        until_gone(&[ran]).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_command_longer_than_a_pipe_holds_is_run_whole() {
        let (_dir, commands) = here();
        let long = format!("printf %s '{}' | wc -c", "x".repeat(300_000));
        let ran = bash(&commands, json!({"command": long})).await;
        assert_eq!(ran["stdout"].as_str().unwrap().trim(), "300000", "{ran}");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_killed_keeper_ends_nothing_and_new_commands_go_on() {
        let (_dir, commands) = here();
        // The command's parent starts it, and that one's parent, the rest.
        let kill = "sleep 30 >/dev/null 2>&1 & keeper=$(ps -o ppid= -p $PPID); \
                    echo $! $keeper; kill -9 $keeper";
        let ran = bash(&commands, json!({"command": kill})).await;
        let pids = ran["stdout"].as_str().unwrap().split_whitespace();
        let [leftover, keeper] = pids.collect::<Vec<_>>()[..] else {
            panic!("{ran}");
        };
        until_gone(&[keeper.to_owned()]).await;
        let ran = bash(&commands, json!({"command": "echo on"})).await;
        assert_eq!(ran["stdout"], json!("on\n"));
        assert!(!gone(leftover), "the leftover was killed");
        drop(commands);
        until_gone(&[leftover.to_owned()]).await;
    }

    #[tokio::test]
    async fn a_command_that_signals_its_own_group_is_waited_for() {
        let (_dir, commands) = here();
        let ran = bash(
            &commands,
            json!({"command": "trap '' TERM; kill 0; sleep 0.5; echo on; exit 3"}),
        )
        .await;
        assert_eq!(ran, json!({"exit": 3, "stdout": "on\n", "stderr": ""}));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_killed_hands_commands_end_without_another_hand() {
        // This test again, as the hand that dies.
        if let Some(pids) = std::env::var_os("MENSOR_TEST_DIES") {
            let commands = Commands::new("/");
            let ran = bash(&commands, json!({"command": DETACHES})).await;
            std::fs::write(pids, ran["stdout"].as_str().unwrap()).unwrap();
            std::process::abort();
        }
        let (dir, _) = here();
        let pids = dir.path().join("pids");
        let hand = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("a_killed_hands_commands_end_without_another_hand")
            .env("MENSOR_TEST_DIES", &pids)
            .output()
            .unwrap();
        let pid = std::fs::read_to_string(&pids).unwrap_or_default();
        assert!(!pid.trim().is_empty(), "{hand:?}");
        until_gone(&[pid.trim().to_owned()]).await;
    }

    #[tokio::test]
    async fn commands_run_at_once_keep_their_own_output() {
        let (_dir, commands) = here();
        let echo = |word| {
            bash(
                &commands,
                json!({"command": format!("sleep 0.1; echo {word}")}),
            )
        };
        let (one, two, three) = tokio::join!(echo("one"), echo("two"), echo("three"));
        assert_eq!(
            [&one["stdout"], &two["stdout"], &three["stdout"]],
            [&json!("one\n"), &json!("two\n"), &json!("three\n")]
        );
    }

    /// Waits until every process in `pids` is gone, five seconds at most.
    async fn until_gone(pids: &[String]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pids.iter().all(|pid| gone(pid)) {
            assert!(Instant::now() < deadline, "{pids:?} lived on");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_hidden_variable_is_not_in_a_commands_environment() {
        // HOME stands in for a credential: bash gives it no default.
        assert!(
            std::env::var_os("HOME").is_some(),
            "the test needs HOME set"
        );
        let (_dir, commands) = here();
        let seen = bash(&commands, json!({"command": "echo ${HOME:+set}"})).await;
        assert_eq!(seen["stdout"], json!("set\n"));

        let commands = commands.hide(["HOME"]);
        let hidden = bash(&commands, json!({"command": "echo ${HOME:-unset}"})).await;
        assert_eq!(hidden["stdout"], json!("unset\n"));
    }

    #[tokio::test]
    async fn long_output_keeps_its_two_ends() {
        let (_dir, mut commands) = here();
        commands.max_output = 20;
        let command = "printf '%s' 0123456789abcdefghijKLMNOPQRST";
        let ran = bash(&commands, json!({"command": command})).await;
        assert_eq!(
            ran["stdout"],
            json!("0123456789\n... 10 bytes omitted ...\nKLMNOPQRST")
        );
        assert_eq!(ran["truncated"], json!(true));
    }

    #[tokio::test]
    async fn bad_input_and_unknown_operations_are_errors() {
        let (_dir, commands) = here();
        let bad = commands.call("bash", json!({"cmd": "ls"})).await;
        assert!(matches!(bad, Reply::Error(error) if error.contains("not valid")));
        let unknown = commands.call("zsh", json!({})).await;
        assert!(matches!(unknown, Reply::Error(error) if error.contains("zsh")));
    }
}
