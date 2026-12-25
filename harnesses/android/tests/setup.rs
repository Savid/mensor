//! `setup.sh` under `sh`, with fake `settings`, `cmd`, `getprop`, `sleep` and `id` that keep the phone's state in files.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const FAKES: &[(&str, &str)] = &[
    ("id", r#"echo "${FAKE_UID:-0}""#),
    (
        "settings",
        r#"echo "settings $*" >>"$STATE/log"
case $1 in get) cat "$STATE/$3" 2>/dev/null || echo null ;;
put) [ -e "$STATE/read-only" ] && exit 1; echo "$4" >"$STATE/$3" ;; esac"#,
    ),
    (
        "cmd",
        r#"echo "cmd $*" >>"$STATE/log"
case "$1 $2" in
"wifi force-low-latency-mode") [ -e "$STATE/no-wifi" ] && { echo "Can't find service: wifi"; exit 20; }
  [ -e "$STATE/wifi-fails" ] && { echo "Command execution failed"; exit 0; }
  echo "$3" >"$STATE/wifi" ;;
esac"#,
    ),
    (
        "getprop",
        r#"echo "getprop $*" >>"$STATE/log"
if [ -e "$STATE/booted" ]; then echo 1; else echo 0; fi"#,
    ),
    (
        "sleep",
        r#"echo "sleep $*" >>"$STATE/log"; : >"$STATE/booted""#,
    ),
];

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("setup.sh")
}

struct Phone(tempfile::TempDir);

impl Phone {
    fn new() -> Phone {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for dir in ["bin", "state", "service.d"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for (name, body) in FAKES {
            let path = root.join("bin").join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Phone(dir)
    }

    /// Its exit code, what it printed, and what it said on stderr.
    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
        self.sh(&script(), args, env)
    }

    fn sh(&self, file: &Path, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
        let path = format!(
            "{}:{}",
            self.0.path().join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let out = Command::new("sh")
            .arg(file)
            .args(args)
            .env("PATH", path)
            .env("STATE", self.0.path().join("state"))
            .env("SETUP_HOOK", self.hook())
            .env("SETUP_COPY", self.copy())
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (
            out.status.code().unwrap(),
            text(&out.stdout),
            text(&out.stderr),
        )
    }

    fn state(&self, key: &str) -> String {
        fs::read_to_string(self.0.path().join("state").join(key))
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    fn set(&self, key: &str, value: &str) {
        fs::write(self.0.path().join("state").join(key), value).unwrap();
    }

    fn log(&self) -> Vec<String> {
        self.state("log").lines().map(str::to_owned).collect()
    }

    fn calls(&self, prefix: &str) -> usize {
        self.log().iter().filter(|l| l.starts_with(prefix)).count()
    }

    fn hook(&self) -> PathBuf {
        self.0.path().join("service.d/setup-hook.sh")
    }

    fn copy(&self) -> PathBuf {
        self.0.path().join("setup-copy.sh")
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn ok(out: &str) -> (i32, String, String) {
    (0, out.to_owned(), String::new())
}

#[test]
fn setup_changes_only_what_is_not_already_fast() {
    let phone = Phone::new();
    phone.set("window_animation_scale", "1.0");
    phone.set("transition_animation_scale", "0.0");

    assert_eq!(
        phone.run(&[], &[]),
        ok("window_animation_scale: 1.0 -> 0\n\
            animator_duration_scale: null -> 0\n")
    );
    assert_eq!(phone.state("wifi"), "enabled");
}

#[test]
fn setup_run_again_changes_nothing() {
    let phone = Phone::new();
    assert_eq!(phone.run(&[], &[]).0, 0);
    assert_eq!(phone.run(&[], &[]), ok(""));
}

#[test]
fn setup_reports_each_failed_step_and_exits_1() {
    let phone = Phone::new();
    phone.set("read-only", "");
    phone.set("no-wifi", "");

    let (code, _, err) = phone.run(&[], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("animator_duration_scale not set")
            && err.contains("wifi low-latency mode not enabled: Can't find service"),
        "{err}"
    );

    fs::remove_file(phone.0.path().join("state/no-wifi")).unwrap();
    phone.set("wifi-fails", "");
    let (code, _, err) = phone.run(&[], &[]);
    assert!(
        code == 1 && err.contains("wifi low-latency mode not enabled: Command execution failed"),
        "{err}"
    );
}

#[test]
fn boot_hooks_a_root_only_copy_that_runs_once_boot_completes() {
    let phone = Phone::new();

    let (code, out, _) = phone.run(&["--boot"], &[]);
    assert_eq!((code, out.matches("boot: ").count()), (0, 2), "{out}");
    assert_eq!(fs::read(phone.copy()).unwrap(), fs::read(script()).unwrap());
    assert_eq!((mode(&phone.copy()), mode(&phone.hook())), (0o700, 0o700));

    phone.set("window_animation_scale", "1");
    fs::remove_file(phone.0.path().join("state/log")).unwrap();
    assert_eq!(phone.sh(&phone.hook(), &[], &[]), ok(""));
    let log = phone.log();
    assert_eq!(
        log[..3],
        [
            "getprop sys.boot_completed",
            "sleep 5",
            "getprop sys.boot_completed"
        ]
    );
    assert!(log[3].starts_with("settings"), "{log:?}");
    assert_eq!(
        fs::read_to_string(phone.0.path().join("setup-copy.log")).unwrap(),
        "window_animation_scale: 1 -> 0\n"
    );
}

#[test]
fn boot_again_rewrites_only_a_stale_or_loose_hook() {
    let phone = Phone::new();
    assert_eq!(phone.run(&["--boot"], &[]).0, 0);
    let hook = fs::read(phone.hook()).unwrap();

    assert_eq!(phone.run(&["--boot"], &[]), ok(""));
    fs::write(phone.hook(), "old").unwrap();
    assert_eq!(phone.run(&["--boot"], &[]).1.lines().count(), 1);
    fs::set_permissions(phone.hook(), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(phone.copy(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(phone.run(&["--boot"], &[]).1.lines().count(), 2);
    assert_eq!(fs::read(phone.hook()).unwrap(), hook);
    assert_eq!((mode(&phone.copy()), mode(&phone.hook())), (0o700, 0o700));
}

#[test]
fn revert_resets_what_setup_made_fast_and_removes_the_hook() {
    let phone = Phone::new();
    assert_eq!(phone.run(&["--boot"], &[]).0, 0);

    let (code, out, _) = phone.run(&["--revert"], &[]);
    assert_eq!((code, out.lines().count()), (0, 4), "{out}");
    assert_eq!(phone.state("animator_duration_scale"), "1");
    assert_eq!(phone.state("wifi"), "disabled");
    assert!(!phone.hook().exists() && !phone.copy().exists());

    phone.set("transition_animation_scale", "1.0");
    assert_eq!(phone.run(&["--revert"], &[]), ok(""));
}

#[test]
fn setup_refuses_bad_arguments_and_non_root_before_running_anything() {
    let phone = Phone::new();
    for args in [&["--bogus"][..], &["--boot", "--revert"]] {
        assert_eq!(phone.run(args, &[]).0, 64, "{args:?}");
    }
    assert_eq!(phone.run(&[], &[("FAKE_UID", "2000")]).0, 1);
    let (code, _, err) = phone.run(&["--boot"], &[("SETUP_HOOK", "/nonexistent/hook.sh")]);
    assert_eq!(code, 1, "{err}");

    assert_eq!(phone.calls(""), 0, "nothing run before it refused");
    assert!(!phone.copy().exists());
}
