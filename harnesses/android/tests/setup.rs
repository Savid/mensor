//! `setup.sh` under `sh`, with fake `settings`, `pm`, `cmd` and `id` that keep the phone's state in files.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/setup.sh");

const FAKES: &[(&str, &str)] = &[
    ("id", r#"echo "${FAKE_UID:-0}""#),
    (
        "settings",
        r#"echo "settings $*" >>"$STATE/log"
case $1 in get) cat "$STATE/$3" 2>/dev/null || echo null ;; put) echo "$4" >"$STATE/$3" ;; esac"#,
    ),
    (
        "pm",
        r#"echo "pm $*" >>"$STATE/log"
case $1 in path) echo "package:/data/app/$2/base.apk" ;;
art) echo "  [$3]"; echo "    arm64: [status=$(cat "$STATE/$3" 2>/dev/null || echo speed-profile)] [reason=install] [primary-abi]" ;; esac"#,
    ),
    (
        "cmd",
        r#"echo "cmd $*" >>"$STATE/log"
case "$1 $2" in
"package compile") [ -e "$STATE/broken" ] && { echo "Failure: dexopt"; exit 0; }; echo "$4" >"$STATE/$6"; echo Success ;;
"wifi force-low-latency-mode") echo "$3" >"$STATE/wifi" ;;
esac"#,
    ),
    ("dumpsys", "exit 0"),
];

struct Phone(PathBuf);

impl Phone {
    fn new() -> Phone {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = PathBuf::from(format!(
            "/tmp/android-setup-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["bin", "state", "service.d"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for (name, body) in FAKES {
            let path = root.join("bin").join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Phone(root)
    }

    /// Its exit code, what it printed, and what it said on stderr.
    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
        let path = format!(
            "{}:{}",
            self.0.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let out = Command::new("sh")
            .arg(SCRIPT)
            .args(args)
            .env("PATH", path)
            .env("STATE", self.0.join("state"))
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
        fs::read_to_string(self.0.join("state").join(key))
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    fn set(&self, key: &str, value: &str) {
        fs::write(self.0.join("state").join(key), value).unwrap();
    }

    fn calls(&self, prefix: &str) -> usize {
        self.state("log")
            .lines()
            .filter(|l| l.starts_with(prefix))
            .count()
    }

    fn hook(&self) -> PathBuf {
        self.0.join("service.d/setup-hook.sh")
    }

    fn copy(&self) -> PathBuf {
        self.0.join("setup-copy.sh")
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn lines(s: &str) -> usize {
    s.lines().count()
}

#[test]
fn it_changes_only_what_is_not_set_and_puts_back_what_it_changed() {
    let phone = Phone::new();
    phone.set("window_animation_scale", "1.0");

    let (code, out, err) = phone.run(&[], &[]);
    assert_eq!((code, lines(&out), err.as_str()), (0, 5, ""), "{out}");
    assert!(out.contains("window_animation_scale: 1.0 -> 0"), "{out}");
    assert!(
        out.contains("com.android.chrome: speed-profile -> speed"),
        "{out}"
    );
    assert_eq!(
        (phone.state("com.android.settings"), phone.state("wifi")),
        ("speed".into(), "enabled".into())
    );

    let compiles = phone.calls("cmd package compile");
    assert_eq!(phone.run(&[], &[]), (0, String::new(), String::new()));
    assert_eq!(phone.calls("cmd package compile"), compiles);

    let (code, out, _) = phone.run(&["--boot"], &[]);
    assert_eq!((code, lines(&out)), (0, 2), "{out}");
    assert_eq!(fs::read(phone.copy()).unwrap(), fs::read(SCRIPT).unwrap());
    assert!(
        fs::read_to_string(phone.hook())
            .unwrap()
            .contains(&format!("sh {}", phone.copy().display()))
    );
    assert_eq!(
        phone.run(&["--boot"], &[]),
        (0, String::new(), String::new())
    );
    fs::write(phone.hook(), "old").unwrap();
    assert_eq!(lines(&phone.run(&["--boot"], &[]).1), 1);

    let (code, out, _) = phone.run(&["--revert"], &[]);
    assert_eq!((code, lines(&out)), (0, 6), "{out}");
    assert_eq!(phone.state("animator_duration_scale"), "1");
    assert_eq!(phone.state("com.android.chrome"), "speed-profile");
    assert_eq!(phone.state("wifi"), "disabled");
    assert!(!phone.hook().exists() && !phone.copy().exists());

    phone.set("transition_animation_scale", "1.0");
    assert_eq!(
        phone.run(&["--revert"], &[]),
        (0, String::new(), String::new())
    );
}

#[test]
fn it_refuses_what_it_cannot_do_and_says_what_failed() {
    let phone = Phone::new();
    for args in [&["--bogus"][..], &["--boot", "--revert"]] {
        assert_eq!(phone.run(args, &[]).0, 64, "{args:?}");
    }
    assert_eq!(phone.run(&[], &[("FAKE_UID", "2000")]).0, 1);
    assert_eq!(phone.calls(""), 0, "nothing run before it refused");

    let (code, _, err) = phone.run(&["--boot"], &[("SETUP_HOOK", "/nonexistent/hook.sh")]);
    assert_eq!((code, phone.calls("")), (1, 0), "{err}");
    assert!(!phone.copy().exists());

    phone.set("broken", "");
    let (code, _, err) = phone.run(&[], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("com.android.chrome not compiled with speed"),
        "{err}"
    );
    assert_ne!(phone.state("com.android.chrome"), "speed");
}
