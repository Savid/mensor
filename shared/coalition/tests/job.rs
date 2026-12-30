//! Real jobs under the user's own launchd. Every program they start ends by
//! itself within 30 seconds, whatever becomes of the test.
#![cfg(target_os = "macos")]

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use coalition::{END, Job, clear};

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
    format!("30.{}{test}", std::process::id())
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
    let owner = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "an_owner_that_dies", "--ignored"])
        .env("COALITION_JOBS", jobs.path())
        .env("COALITION_MARK", &left)
        .output()
        .unwrap();
    assert!(!owner.status.success(), "the owner was to die");
    assert_eq!(running(&left), 1, "{owner:?}");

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
#[ignore = "a_clear_ends_the_jobs_of_a_dead_owner_only runs it"]
fn an_owner_that_dies() {
    let jobs = std::env::var("COALITION_JOBS").unwrap();
    let mark = std::env::var("COALITION_MARK").unwrap();
    let detached = DETACHED.replace("30", &mark);
    let job = job(Path::new(&jobs), &format!("{detached}; echo up > up")).unwrap();
    said(job.folder(), "up");
    eventually("the program never ran", || running(&mark) == 1);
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
fn what_refuses_the_signal_is_told_once_and_removed() {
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
    assert_eq!(clear(jobs.path(), PREFIX).unwrap(), 0);
    let error = job.end().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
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
    let jobs = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let mark = mark(8);
    // The outer job's program is this test, as the owner of another job.
    let script = format!(
        "COALITION_JOBS='{}' COALITION_UP='{}' COALITION_MARK={mark} \
         '{}' --exact an_owner_that_waits --ignored",
        jobs.path().display(),
        other.path().join("up").display(),
        std::env::current_exe().unwrap().display()
    );
    let outer = job(jobs.path(), &script).unwrap();
    // The mark is in the arguments of both jobs from the start.
    said(other.path(), "up");
    assert!(running(&mark) >= 2);
    outer.end().unwrap();
    assert_eq!(running(&mark), 0);
    assert_eq!(
        fs::read_dir(jobs.path()).unwrap().count(),
        1,
        "but its lock"
    );
}

#[test]
#[ignore = "an_end_reaches_a_job_that_the_job_started runs it"]
fn an_owner_that_waits() {
    let jobs = std::env::var("COALITION_JOBS").unwrap();
    let mark = std::env::var("COALITION_MARK").unwrap();
    let job = job(
        Path::new(&jobs),
        &format!("sleep {mark} & echo up > up; wait"),
    )
    .unwrap();
    said(job.folder(), "up");
    fs::write(std::env::var("COALITION_UP").unwrap(), "up\n").unwrap();
    std::thread::sleep(Duration::from_secs(30));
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
    for process in coalition::processes(Some(coalition)).unwrap() {
        assert_eq!(process.name(), "sleep");
        assert!(process.kill().unwrap());
    }
    eventually("it lived on", || running(&mark) == 0);
}
