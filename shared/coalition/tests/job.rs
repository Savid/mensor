//! Real jobs under the user's own launchd. Every program they start ends by
//! itself within 30 seconds, whatever becomes of the test.
#![cfg(target_os = "macos")]

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use coalition::{END, Job, clear, clear_job, processes};

const PREFIX: &str = "coalition-test";

/// Two forks and a `setsid` between them, then a program of Apple's.
const DETACHED: &str = "/usr/bin/perl -MPOSIX -e \
    'exit if fork; POSIX::setsid(); exit if fork; exec \"/bin/sleep\", \"30\"'";

/// Starts `script` as a job, once `go` is in its folder.
fn job(jobs: &Path, script: &str) -> io::Result<Job> {
    let job = Job::start(jobs, PREFIX, |folder| {
        let wait = "cd \"$1\"; for i in {1..1000}; do [ -e go ] && break; sleep 0.02; done";
        Ok(vec![
            "/bin/bash".into(),
            "-c".into(),
            format!("{wait}; {script}"),
            "bash".into(),
            folder.to_str().unwrap().into(),
        ])
    })?;
    fs::write(job.folder().join("go"), "")?;
    Ok(job)
}

/// A line for bash that runs `test` of this program's, the owner of a job
/// under `jobs` that runs `script`. That is in the file `at`, so that its marks
/// are in no other program's arguments.
fn owner(at: &Path, jobs: &Path, test: &str, script: &str) -> String {
    fs::write(at, script).unwrap();
    format!(
        "COALITION_JOBS='{}' COALITION_SCRIPT='{}' '{}' --exact {test} --ignored",
        jobs.display(),
        at.display(),
        std::env::current_exe().unwrap().display()
    )
}

/// The job such an owner is to start, and the file its script is in.
fn owned() -> (Job, String) {
    let jobs = std::env::var("COALITION_JOBS").unwrap();
    let at = std::env::var("COALITION_SCRIPT").unwrap();
    let job = job(Path::new(&jobs), &format!(". '{at}'")).unwrap();
    said(job.folder(), "up");
    (job, at)
}

/// Leaves a job under `jobs` whose owner died, and in it one process that
/// sleeps for `mark`.
fn leave_one(jobs: &Path, mark: &str) {
    let other = tempfile::tempdir().unwrap();
    let script = format!("{}; echo up > up", DETACHED.replace("30", mark));
    let line = owner(
        &other.path().join("at"),
        jobs,
        "an_owner_that_dies",
        &script,
    );
    let owner = Command::new("/bin/bash").args(["-c", &line]).output();
    let owner = owner.unwrap();
    assert!(!owner.status.success(), "the owner was to die");
    eventually(&format!("{owner:?}"), || {
        running(&format!("sleep {mark}")) == 1
    });
}

/// Waits for what the job writes to `name` in its folder.
fn said(folder: &Path, name: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let said = fs::read_to_string(folder.join(name)).unwrap_or_default();
        if said.ends_with('\n') {
            return said.trim().to_owned();
        }
        assert!(Instant::now() < deadline, "the job never wrote {name}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The processes whose arguments hold `mark`.
fn running(mark: &str) -> usize {
    let listed = Command::new("/bin/ps").args(["-axo", "args="]).output();
    String::from_utf8_lossy(&listed.unwrap().stdout)
        .lines()
        .filter(|line| line.contains(mark))
        .count()
}

/// Seconds to sleep that no other test sleeps, which mark its processes.
fn mark(test: u32) -> String {
    format!("30.{}{test:02}", std::process::id())
}

fn eventually(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !holds() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_end_reaches_what_left_its_parent_group_and_session() {
    let jobs = tempfile::tempdir().unwrap();
    let mark = mark(1);
    let detached = DETACHED.replace("30", &mark);
    let job = job(
        jobs.path(),
        &format!("sleep {mark} & {detached}; echo up > up; wait"),
    )
    .unwrap();
    said(job.folder(), "up");
    let sleeps = format!("sleep {mark}");
    eventually("the job's programs never ran", || running(&sleeps) >= 2);
    job.end().unwrap();
    assert_eq!(running(&mark), 0);
    drop(job);
    assert_eq!(
        fs::read_dir(jobs.path()).unwrap().count(),
        1,
        "but its lock"
    );
}

#[test]
fn an_end_reaches_what_outlived_the_jobs_program() {
    let jobs = tempfile::tempdir().unwrap();
    let mark = mark(2);
    let detached = DETACHED.replace("30", &mark);
    let job = job(jobs.path(), &format!("{detached}; echo up > up")).unwrap();
    said(job.folder(), "up");
    eventually("the job's program never ended", || !job.is_running());
    eventually("nothing outlived it", || running(&mark) == 1);
    drop(job);
    assert_eq!(running(&mark), 0);
}

#[test]
fn a_clear_ends_the_jobs_of_a_dead_owner_only() {
    let jobs = tempfile::tempdir().unwrap();
    let (left, kept) = (mark(3), mark(4));
    let live = job(jobs.path(), &format!("sleep {kept}")).unwrap();
    eventually("the live job never ran", || running(&kept) >= 1);
    leave_one(jobs.path(), &left);

    assert_eq!(clear(jobs.path(), "another-test").unwrap(), 0);
    assert_eq!(running(&left), 1);
    // One that cannot be entered is told of, and the rest are cleared.
    let bad = jobs.path().join(format!("{PREFIX}.{}", "0".repeat(32)));
    fs::DirBuilder::new().mode(0o000).create(&bad).unwrap();
    let error = clear(jobs.path(), PREFIX).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    assert_eq!(running(&left), 0);
    assert!(live.is_running());
    assert!(running(&kept) >= 1);
}

#[test]
#[ignore = "others run it"]
fn an_owner_that_dies() {
    let _job = owned();
    std::process::abort();
}

#[test]
fn a_jobs_own_program_ends_what_it_left() {
    let jobs = tempfile::tempdir().unwrap();
    let mark = mark(5);
    let detached = DETACHED.replace("30", &mark);
    // Which the job's own arguments do not hold.
    let sleeps = format!("sleep {mark}");
    fs::write(jobs.path().join("end"), END).unwrap();
    let end = jobs.path().join("end");
    let job = job(
        jobs.path(),
        &format!(
            "{detached}; until [ -e on ]; do sleep 0.02; done; exec /usr/bin/perl '{}'",
            end.display()
        ),
    )
    .unwrap();
    eventually("nothing was left", || running(&sleeps) == 1);
    fs::write(job.folder().join("on"), "").unwrap();
    eventually("it lived on", || running(&sleeps) == 0);
    eventually("its end never ended", || !job.is_running());
}

#[test]
fn a_program_outlives_its_jobs_first_process_and_ends_what_it_left() {
    let jobs = tempfile::tempdir().unwrap();
    let mark = mark(7);
    let detached = DETACHED.replace("30", &mark);
    let sleeps = format!("sleep {mark}");
    let end = jobs.path().join("end");
    fs::write(&end, END).unwrap();
    let job = job(
        jobs.path(),
        &format!(
            "echo $PPID > first; {detached}; until [ -e on ]; do sleep 0.02; done; \
             exec /usr/bin/perl '{}'",
            end.display()
        ),
    )
    .unwrap();
    eventually("nothing was left", || running(&sleeps) == 1);
    let first = said(job.folder(), "first");
    // As `killall -9` does to an app and to every job of its.
    let killed = Command::new("/bin/kill").args(["-9", &first]).status();
    assert!(killed.unwrap().success());
    eventually("the job lived on", || !job.is_running());
    assert_eq!(running(&sleeps), 1);
    fs::write(job.folder().join("on"), "").unwrap();
    eventually("nothing ended it", || running(&sleeps) == 0);
}

#[test]
#[ignore = "it needs sudo without a password, as CI's Mac has"]
fn what_refuses_the_signal_is_told_until_it_is_gone() {
    let jobs = tempfile::tempdir().unwrap();
    let mark = mark(6);
    let job = job(
        jobs.path(),
        // launchd, which is root, ends the first process's group with it.
        &format!("set -m; sudo -n sh -c 'echo up > up; exec sleep {mark}' & wait"),
    )
    .unwrap();
    said(job.folder(), "up");
    let ending = Instant::now();
    let error = job.end().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    assert!(ending.elapsed() < Duration::from_secs(3), "it was retried");
    drop(job);
    let error = clear(jobs.path(), PREFIX).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    let mut kill = Command::new("sudo");
    kill.args(["-n", "pkill", "-9", "-f", &format!("sleep {mark}")]);
    assert!(kill.status().unwrap().success());
    eventually("it is told of still", || clear(jobs.path(), PREFIX).is_ok());
    assert_eq!(fs::read_dir(jobs.path()).unwrap().count(), 1);
}

#[test]
fn an_end_reaches_a_program_that_keeps_forking() {
    let jobs = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let beats = other.path().join("beats");
    let count = || fs::metadata(&beats).map_or(0, |beats| beats.len());
    // Each process leaves a beat, starts the next and exits, for 20 seconds
    // at most. None lives long enough for `ps` to show it.
    let hops = "$end = time + 20; while (time < $end) \
                { $pid = fork; exit unless defined $pid; exit if $pid; \
                open F, \">>$ARGV[0]\"; print F \"x\"; close F; \
                select undef, undef, undef, 0.002 }";
    let beats_at = beats.to_str().unwrap();
    let job = job(
        jobs.path(),
        // The program stays, so that only the end can stop them.
        &format!("/usr/bin/perl -e '{hops}' '{beats_at}'; sleep 20"),
    )
    .unwrap();
    eventually("nothing forked", || count() > 20);
    let ending = Instant::now();
    job.end().unwrap();
    let took = ending.elapsed();
    assert!(
        took < Duration::from_secs(10),
        "it may have ended itself: {took:?}"
    );
    let ended = count();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(count(), ended, "it forks on");
}

#[test]
fn an_end_reaches_a_job_that_the_job_started() {
    let (jobs, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mark = mark(8);
    // The outer job's program is this test, as the owner of another job.
    let at = other.path().join("at");
    let script = format!("sleep {mark} & echo up > up; wait");
    let line = owner(&at, jobs.path(), "an_owner_that_waits", &script);
    let outer = job(jobs.path(), &line).unwrap();
    said(other.path(), "at.up");
    assert!(running(&mark) >= 1);
    outer.end().unwrap();
    assert_eq!(running(&mark), 0);
}

#[test]
#[ignore = "others run it"]
fn an_owner_that_waits() {
    let (_job, at) = owned();
    fs::write(at + ".up", "up\n").unwrap();
    std::thread::sleep(Duration::from_secs(30));
}

#[test]
fn an_owner_has_time_to_clean_up_after_its_job() {
    let (jobs, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let at = |name: &str| other.path().join(name);
    let further = owner(
        &at("further"),
        jobs.path(),
        "an_owner_that_waits",
        "echo up > up; sleep 30",
    );
    let further = format!(
        "{further} & until [ -e '{}' ]; do sleep 0.02; done; echo up > up; wait",
        at("further.up").display()
    );
    // The second has an owner in its job that does not end by itself.
    for (name, script) in [("near", "echo up > up; sleep 30"), ("far", &further)] {
        let line = owner(&at(name), jobs.path(), "an_owner_that_cleans_up", script);
        let outer = job(jobs.path(), &line).unwrap();
        said(other.path(), &format!("{name}.up"));
        outer.end().unwrap();
        let clean = at(&format!("{name}.clean"));
        assert!(clean.exists(), "{name}: it was killed first");
    }
}

#[test]
#[ignore = "an_owner_has_time_to_clean_up_after_its_job runs it"]
fn an_owner_that_cleans_up() {
    let (job, at) = owned();
    fs::write(format!("{at}.up"), "up\n").unwrap();
    eventually("nothing ended its job", || !job.is_running());
    job.end().unwrap();
    drop(job);
    // Longer than a sweep takes to look, in a program it runs and by itself.
    let slept = Command::new("/bin/sleep").arg("0.3").status().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(slept.success(), "what it runs was killed");
    fs::write(at + ".clean", "").unwrap();
}

#[test]
fn what_is_no_record_delays_and_hides_nothing() {
    let (jobs, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (nested, left) = (mark(10), mark(15));
    let junk = [
        "mkfifo record",
        "mkdir record",
        "ln -s /dev/zero record",
        "ln -s record record",
        "/usr/bin/perl -e 'open F, q(>record); truncate F, 1 << 40'",
        "/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Local => q(record), Listen => 1)'",
        "mkfifo lock",
        "ln -s /dev/zero lock",
    ];
    for (at, make) in junk.iter().enumerate() {
        // Some are listed before the real ones, and some after.
        let folder = format!("{PREFIX}.{at:x}{}", at.to_string().repeat(31));
        let folder = jobs.path().join(folder);
        fs::create_dir(&folder).unwrap();
        let made = Command::new("/bin/bash")
            .args(["-c", make])
            .current_dir(&folder)
            .status();
        assert!(made.unwrap().success(), "{make}");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1, "{make}");
    }
    let script = format!("{}; echo up > up", DETACHED.replace("30", &nested));
    let line = owner(
        &other.path().join("at"),
        jobs.path(),
        "an_owner_that_dies",
        &script,
    );
    let outer = job(jobs.path(), &format!("{line}; echo up > up; sleep 20")).unwrap();
    said(outer.folder(), "up");
    let sleeps = format!("sleep {nested}");
    eventually("the nested job never ran", || running(&sleeps) == 1);
    let ending = Instant::now();
    outer.end().unwrap();
    assert!(ending.elapsed() < Duration::from_secs(2), "it was delayed");
    assert_eq!(running(&sleeps), 0);

    leave_one(jobs.path(), &left);
    let ending = Instant::now();
    let told = clear(jobs.path(), PREFIX);
    assert!(told.is_err(), "it said nothing of what it cannot read");
    assert!(ending.elapsed() < Duration::from_secs(4), "it was delayed");
    assert_eq!(running(&left), 0);
}

#[test]
fn an_empty_job_hides_none_that_it_started() {
    let (jobs, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mark = mark(16);
    let at = |name| other.path().join(name);
    let nested = format!("{}; echo up > up", DETACHED.replace("30", &mark));
    let nested = owner(&at("nested"), jobs.path(), "an_owner_that_dies", &nested);
    let script = format!("pwd > '{}'; {nested}; echo up > up", at("outer").display());
    let line = owner(&at("script"), jobs.path(), "an_owner_that_dies", &script);
    let _ = Command::new("/bin/bash").args(["-c", &line]).output();
    let outer = said(other.path(), "outer");
    let record = fs::read_to_string(Path::new(&outer).join("record")).unwrap();
    let coalition = record.split(' ').nth(1).unwrap().parse().unwrap();
    eventually("the outer job is not empty", || {
        processes(Some(coalition)).unwrap().is_empty()
    });
    let sleeps = format!("sleep {mark}");
    eventually("the nested job never ran", || running(&sleeps) == 1);
    let label = Path::new(&outer).file_name().unwrap().to_str().unwrap();
    assert!(clear_job(jobs.path(), label).unwrap());
    assert_eq!(running(&sleeps), 0);
    assert_eq!(clear(jobs.path(), PREFIX).unwrap(), 1, "the nested job");
}

#[test]
fn an_end_reaches_its_own_when_it_cannot_look_for_others() {
    let folder = tempfile::tempdir().unwrap();
    let jobs = folder.path().join("jobs");
    let mark = mark(11);
    let job = job(&jobs, &format!("sleep {mark} & echo up > up; wait")).unwrap();
    said(job.folder(), "up");
    let allow = |mode| fs::set_permissions(&jobs, fs::Permissions::from_mode(mode)).unwrap();
    allow(0o000);
    let ended = job.end();
    let left = running(&mark);
    allow(0o700);
    let error = ended.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    assert_eq!(left, 0, "{error}");
    job.end().unwrap();
}

#[test]
fn a_planted_record_ends_nothing_that_is_not_the_jobs() {
    let (jobs, others) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mark = mark(12);
    // Of a coalition that is neither this process's nor of a job here.
    let other = job(others.path(), &format!("sleep {mark} & echo up > up; wait")).unwrap();
    said(other.folder(), "up");
    let outer = job(jobs.path(), "echo up > up; sleep 20").unwrap();
    said(outer.folder(), "up");
    let boot = Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .output()
        .unwrap();
    let boot = String::from_utf8(boot.stdout).unwrap();
    let inside = outer.coalition();
    let owner = processes(Some(inside)).unwrap()[0];
    for (name, victim) in [
        (format!("{PREFIX}.{}", "a".repeat(32)), other.coalition()),
        ("com.example.agent".to_owned(), other.coalition()),
    ] {
        let folder = jobs.path().join(name);
        fs::create_dir(&folder).unwrap();
        let record = format!(
            "{} {victim} {} {} {inside}\n",
            boot.trim(),
            owner.pid(),
            owner.version()
        );
        fs::write(folder.join("record"), record).unwrap();
    }
    let told = outer.end();
    assert!(running(&mark) >= 1, "the end of a job reached another");
    assert!(told.is_err(), "it said nothing of what it left");
    let told = clear(jobs.path(), PREFIX);
    assert!(running(&mark) >= 1, "a clear ended what is no job here");
    assert!(told.is_err(), "it said nothing of what it left");
}

#[test]
fn a_changed_record_ends_nothing_that_is_not_the_jobs() {
    let (jobs, others) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (left, mark) = (mark(13), mark(14));
    let other = job(others.path(), &format!("sleep {mark} & echo up > up; wait")).unwrap();
    said(other.folder(), "up");
    leave_one(jobs.path(), &left);
    let mut folders = fs::read_dir(jobs.path()).unwrap().flatten();
    let record = folders.find_map(|entry| Some(entry.path()).filter(|path| path.is_dir()));
    let record = record.unwrap().join("record");
    let real = fs::read_to_string(&record).unwrap();
    let mut words: Vec<_> = real.split_whitespace().map(str::to_owned).collect();
    words[1] = other.coalition().to_string();
    fs::write(&record, words.join(" ")).unwrap();
    let told = clear(jobs.path(), PREFIX);
    assert!(running(&mark) >= 1, "it ended another job");
    assert!(told.is_err(), "it said nothing of what it left");
    fs::write(&record, real).unwrap();
    assert_eq!(clear(jobs.path(), PREFIX).unwrap(), 1);
    assert_eq!(running(&left), 0);
}

#[test]
fn a_job_that_is_left_leaves_what_it_started() {
    let jobs = tempfile::tempdir().unwrap();
    let mark = mark(9);
    let job = job(jobs.path(), &format!("sleep {mark} & echo up > up")).unwrap();
    said(job.folder(), "up");
    eventually("its program never ended", || !job.is_running());
    let coalition = job.coalition();
    job.leave().unwrap();
    assert_eq!(running(&mark), 1);
    for process in processes(Some(coalition)).unwrap() {
        assert_eq!(process.name(), "sleep");
        assert!(process.kill().unwrap());
    }
    eventually("it lived on", || running(&mark) == 0);
}
