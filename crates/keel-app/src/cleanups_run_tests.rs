//! `run` waiting and cancel, confirmation per exact command, drives (task w35-2).

use super::*;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
fn prepared(command: &str) -> (tempfile::TempDir, Prepared) {
    let dir = tempfile::tempdir().unwrap();
    let c = UserCleanup {
        command: command.into(),
        ..UserCleanup::default()
    };
    let prep = prepare(0, &c, &[(dir.path().to_path_buf(), true)]).unwrap();
    assert_eq!(prep.runs.len(), 1);
    (dir, prep)
}

#[cfg(unix)]
#[test]
fn a_background_child_holding_stderr_does_not_hang_the_run() {
    let (_dir, prep) = prepared("sh -c 'sleep 20 & exit 0'");
    let start = Instant::now();
    run(&prep, &|_| {}, &AtomicBool::new(false)).unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn a_failed_run_still_says_its_last_stderr_line() {
    let (_dir, prep) = prepared("sh -c 'echo first >&2; echo gone wrong >&2; exit 3'");
    let e = run(&prep, &|_| {}, &AtomicBool::new(false)).unwrap_err();
    assert!(e.to_string().ends_with("exit code 3: gone wrong"), "{e:#}");
}

#[cfg(unix)]
#[test]
fn cancel_stops_a_running_cleanup() {
    let (_dir, prep) = prepared("sleep 30");
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let start = Instant::now();
    let e = run(&prep, &|_| {}, &cancel).unwrap_err();
    assert_eq!(e.to_string(), "operation cancelled");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn a_changed_command_asks_again() {
    let mut c = UserCleanup {
        command: "echo A %p".into(),
        ask: false,
        ..UserCleanup::default()
    };
    let mut confirmed = Confirmed::default();
    assert!(confirmed.asks(&c), "never confirmed");
    confirmed.add(&c.command);
    assert!(!confirmed.asks(&c));
    c.command = "echo B %p".into();
    assert!(confirmed.asks(&c), "a changed command");
    c.command = "echo A %p".into();
    assert!(!confirmed.asks(&c), "back to the confirmed one");
    c.ask = true;
    assert!(confirmed.asks(&c), "Ask before running always asks");
}

#[test]
fn confirmed_in_config_toml_is_ignored() {
    let text = "[[cleanups]]\ntitle = 'x'\ncommand = 'echo %p'\nconfirmed = true\nask = false\n";
    let (s, dropped) = crate::settings::parse_lenient(text).unwrap();
    assert!(dropped.is_empty());
    assert!(Confirmed::default().asks(&s.cleanups[0]));
    let back = toml::to_string(&s).unwrap();
    assert!(!back.contains("confirmed"), "{back}");
}

#[test]
fn the_root_is_a_drive_and_a_plain_folder_is_not() {
    let root = if cfg!(windows) { r"C:\" } else { "/" };
    assert_eq!(Target::of(Path::new(root), true).kind, TargetKind::Drive);
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    assert_eq!(Target::of(&sub, true).kind, TargetKind::Folder);
    assert_eq!(Target::of(&sub, false).kind, TargetKind::File);
    // A mounted volume (devfs) has a parent but is a drive too.
    #[cfg(unix)]
    assert_eq!(Target::of(Path::new("/dev"), true).kind, TargetKind::Drive);
}
