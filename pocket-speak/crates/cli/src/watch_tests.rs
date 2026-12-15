use super::{Which, changed_ago, clipboard_counts, mark_path, start_with};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn secs(s: u64) -> Option<Duration> {
    Some(Duration::from_secs(s))
}

#[test]
fn the_clipboard_counts_only_when_newer_than_the_primary_and_recent() {
    // A copy 3 s ago, the primary selection set 10 s ago: the copy.
    assert!(clipboard_counts(secs(10), secs(3)));
    // No primary change seen at all: a recent copy counts.
    assert!(clipboard_counts(None, secs(3)));
    // The primary selection is newer: it.
    assert!(!clipboard_counts(secs(2), secs(3)));
    // Older than the 15 s window: never, even with no primary change.
    assert!(!clipboard_counts(None, secs(16)));
    assert!(!clipboard_counts(secs(60), secs(16)));
    // Just inside the window.
    assert!(clipboard_counts(None, secs(15)));
    // No copy seen: the primary selection.
    assert!(!clipboard_counts(secs(1), None));
    assert!(!clipboard_counts(None, None));
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("watch-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_mark_is_read_as_how_long_ago() {
    let dir = scratch("marks");
    let now = SystemTime::now();
    assert_eq!(changed_ago(&dir, Which::Clipboard, now), None);
    let at = now - Duration::from_secs(4);
    let millis = at.duration_since(UNIX_EPOCH).unwrap().as_millis();
    std::fs::write(mark_path(&dir, Which::Clipboard), millis.to_string()).unwrap();
    let ago = changed_ago(&dir, Which::Clipboard, now).unwrap();
    assert!(ago.abs_diff(Duration::from_secs(4)) < Duration::from_millis(2));
    // A mark ahead of the clock, or not a number, is no mark.
    let ahead = (now + Duration::from_secs(60)).duration_since(UNIX_EPOCH);
    std::fs::write(
        mark_path(&dir, Which::Primary),
        ahead.unwrap().as_millis().to_string(),
    )
    .unwrap();
    assert_eq!(changed_ago(&dir, Which::Primary, now), None);
    std::fs::write(mark_path(&dir, Which::Primary), "x").unwrap();
    assert_eq!(changed_ago(&dir, Which::Primary, now), None);
    let _ = std::fs::remove_dir_all(&dir);
}

fn script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path.to_string_lossy().into_owned()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Drops `value` on another thread; panics if that takes over `limit`.
fn drop_within<T: Send + 'static>(value: T, limit: Duration) {
    let (done, dropped) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(value);
        let _ = done.send(());
    });
    assert!(
        dropped.recv_timeout(limit).is_ok(),
        "the watchers did not stop within {limit:?}"
    );
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks the pid.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// A stand-in for `wl-paste --watch`: what it was asked, then the state
/// lines a real one prints (the first for what was there at the start),
/// each after the test says so, then it waits as a real one would.
fn fake_watch(dir: &Path) -> String {
    let d = dir.display();
    script(
        dir,
        "fake-wl-paste",
        &format!(
            r#"which=clipboard; [ "$1" = --primary ] && which=primary
echo "$*" > "{d}/args.$which"
echo data
while [ ! -e "{d}/go1" ]; do sleep 0.02; done
echo data
while [ ! -e "{d}/go2" ]; do sleep 0.02; done
echo sensitive
echo $$ > "{d}/pid.$which"
exec sleep 30"#
        ),
    )
}

#[test]
fn watchers_mark_changes_skip_the_first_and_stop_with_their_children() {
    let dir = scratch("live");
    // A stale mark from an earlier reader is not this one's.
    std::fs::write(mark_path(&dir, Which::Clipboard), "1").unwrap();
    let watchers = start_with(&dir, &fake_watch(&dir));
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    wait_for("both watchers", || {
        !read("args.primary").is_empty() && !read("args.clipboard").is_empty()
    });
    assert_eq!(
        read("args.primary").trim(),
        format!("--primary --watch sh -c {}", super::ON_CHANGE)
    );
    assert!(read("args.clipboard").starts_with("--watch sh -c "));
    // What was there when the watch began is not a change.
    std::thread::sleep(Duration::from_millis(200));
    for which in [Which::Primary, Which::Clipboard] {
        assert!(
            !mark_path(&dir, which).exists(),
            "{which:?} marked at start"
        );
    }
    assert!(
        super::watching(&dir),
        "no `watching` while the watchers run"
    );
    let before_go = SystemTime::now();
    std::fs::write(dir.join("go1"), "").unwrap();
    wait_for("both marks", || {
        mark_path(&dir, Which::Primary).exists() && mark_path(&dir, Which::Clipboard).exists()
    });
    // Stamped by the change, not by the first event (which came earlier).
    for which in [Which::Primary, Which::Clipboard] {
        let millis: u128 = std::fs::read_to_string(mark_path(&dir, which))
            .unwrap()
            .parse()
            .unwrap();
        let go = before_go.duration_since(UNIX_EPOCH).unwrap().as_millis();
        assert!(millis >= go, "{which:?} marked before the change");
    }
    let ago = changed_ago(&dir, Which::Clipboard, SystemTime::now()).unwrap();
    assert!(ago < Duration::from_secs(5));
    // Something sensitive (a password manager's copy) removes the mark.
    std::fs::write(dir.join("go2"), "").unwrap();
    wait_for("marks removed", || {
        !mark_path(&dir, Which::Primary).exists() && !mark_path(&dir, Which::Clipboard).exists()
    });
    wait_for("pids", || {
        !read("pid.primary").is_empty() && !read("pid.clipboard").is_empty()
    });
    let pids: Vec<i32> = ["pid.primary", "pid.clipboard"]
        .map(|f| read(f).trim().parse().unwrap())
        .to_vec();
    assert!(pids.iter().all(|&p| alive(p)));
    drop_within(watchers, Duration::from_secs(3));
    // Killed and reaped: the pid is gone, not a zombie.
    assert!(
        pids.iter().all(|&p| !alive(p)),
        "a watcher outlived the drop"
    );
    assert!(!super::watching(&dir), "`watching` outlived the drop");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failing_watcher_waits_before_trying_again_and_stops_mid_wait() {
    let dir = scratch("failing");
    let d = dir.display();
    let failing = script(
        &dir,
        "fails",
        &format!(r#"echo x >> "{d}/runs.$#"; exit 1"#),
    );
    let watchers = start_with(&dir, &failing);
    let runs = || -> usize {
        ["runs.4", "runs.5"]
            .iter()
            .map(|f| {
                std::fs::read_to_string(dir.join(f))
                    .unwrap_or_default()
                    .lines()
                    .count()
            })
            .sum()
    };
    wait_for("both first runs", || runs() == 2);
    // The first pause is 2 s: nothing more for a second.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(runs(), 2, "a failing watcher was restarted without a pause");
    // Neither reached the compositor: not watching.
    assert!(!super::watching(&dir), "`watching` with no watcher running");
    drop_within(watchers, Duration::from_millis(500));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_recent_copy_counts_only_in_a_known_terminal() {
    let terminals: Vec<String> = ["foot", "dev.hypha.term"].map(String::from).to_vec();
    assert!(super::terminal_focused(
        &Ok("dev.hypha.term".into()),
        &terminals
    ));
    assert!(!super::terminal_focused(&Ok("zen".into()), &terminals));
    // Case matters: Hyprland's classes are exact.
    assert!(!super::terminal_focused(&Ok("Foot".into()), &terminals));
    // Not knowing is not a terminal.
    assert!(!super::terminal_focused(
        &Err("no hyprctl".into()),
        &terminals
    ));
}

#[test]
fn the_focused_class_comes_from_hyprctl_or_not_at_all() {
    use super::focused_class;
    let dir = scratch("class");
    let wait = Duration::from_millis(300);
    let ok = script(
        &dir,
        "ok",
        r#"[ "$*" = "activewindow -j" ] || exit 9; echo '{"class": "dev.hypha.term", "title": "x"}'"#,
    );
    assert_eq!(focused_class(&ok, wait).unwrap(), "dev.hypha.term");
    // Nothing focused: Hyprland prints an empty object.
    let none = script(&dir, "none", "echo '{}'");
    assert!(focused_class(&none, wait).is_err());
    let garbage = script(&dir, "garbage", "echo 'Invalid'");
    assert!(focused_class(&garbage, wait).is_err());
    let fails = script(&dir, "fails", r#"echo '{"class": "foot"}'; exit 1"#);
    assert!(focused_class(&fails, wait).is_err());
    let hung = script(&dir, "hung", "exec sleep 30");
    let started = Instant::now();
    assert!(focused_class(&hung, wait).is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(focused_class(&dir.join("absent").to_string_lossy(), wait).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn watching_names_a_live_reader_and_a_drop_removes_only_its_own() {
    let dir = scratch("own");
    let path = dir.join(super::WATCHING);
    // A reader killed outright left its pid: no such process now.
    std::fs::write(&path, "999999999").unwrap();
    assert!(!super::watching(&dir));
    std::fs::write(&path, "garbage").unwrap();
    assert!(!super::watching(&dir));
    // The reader that took over (pid 1 stands in, alive) wrote its own.
    std::fs::write(&path, "1").unwrap();
    assert!(super::watching(&dir));
    let failing = script(&dir, "fails", "exit 1");
    drop_within(start_with(&dir, &failing), Duration::from_secs(3));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "1");
    let _ = std::fs::remove_dir_all(&dir);
}
