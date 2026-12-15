#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
use super::handle;
use super::{
    Accepted, ClientError, Inner, Item, Mode, Queue, ServeOptions, Shared, decode, encode,
    read_request, request, respond,
};

fn item(text: &str) -> Item {
    Item {
        text: text.into(),
        source: "test".into(),
        voice: None,
        model: None,
        plain: false,
        id: None,
    }
}

/// Puts the first waiting item on as playing, as the reader does.
fn start(queue: &mut Queue) -> pocket_tts_engine::Cancel {
    let next = queue.waiting.pop_front().expect("something waiting");
    let cancel = pocket_tts_engine::Cancel::new();
    queue.playing = Some((next, cancel.clone()));
    cancel
}

fn texts(queue: &Queue) -> Vec<&str> {
    queue.waiting.iter().map(|i| i.text.as_str()).collect()
}

#[test]
fn a_queued_reply_waits_for_the_one_playing() {
    let mut queue = Queue::default();
    assert_eq!(queue.say(item("one"), Mode::Queue, 3), Accepted::Now);
    let playing = start(&mut queue);
    assert_eq!(queue.say(item("two"), Mode::Queue, 3), Accepted::Queued(1));
    assert!(!playing.is_cancelled());
    assert_eq!(texts(&queue), ["two"]);
}

#[test]
fn replace_cuts_off_the_read_and_drops_the_queue() {
    let mut queue = Queue::default();
    queue.say(item("one"), Mode::Queue, 3);
    let playing = start(&mut queue);
    queue.say(item("two"), Mode::Queue, 3);
    assert_eq!(queue.say(item("now"), Mode::Replace, 3), Accepted::Now);
    assert!(playing.is_cancelled());
    assert_eq!(texts(&queue), ["now"]);
}

#[test]
fn the_same_text_twice_is_queued_once() {
    let mut queue = Queue::default();
    queue.say(item("one"), Mode::Queue, 3);
    start(&mut queue);
    assert_eq!(
        queue.say(item("one\n"), Mode::Queue, 3),
        Accepted::Duplicate
    );
    queue.say(item("two"), Mode::Queue, 3);
    assert_eq!(queue.say(item("two"), Mode::Queue, 3), Accepted::Duplicate);
    assert_eq!(texts(&queue), ["two"]);
}

#[test]
fn past_the_limit_the_oldest_waiting_reply_goes() {
    let mut queue = Queue::default();
    queue.say(item("playing"), Mode::Queue, 2);
    let playing = start(&mut queue);
    for text in ["a", "b", "c"] {
        queue.say(item(text), Mode::Queue, 2);
    }
    assert_eq!(texts(&queue), ["b", "c"]);
    assert!(!playing.is_cancelled());
}

#[test]
fn skip_ends_the_read_and_keeps_the_queue_stop_empties_it() {
    let mut queue = Queue::default();
    queue.say(item("one"), Mode::Queue, 3);
    let first = start(&mut queue);
    queue.say(item("two"), Mode::Queue, 3);
    queue.skip();
    assert!(first.is_cancelled());
    assert_eq!(texts(&queue), ["two"]);
    let second = start(&mut queue);
    queue.say(item("three"), Mode::Queue, 3);
    queue.stop();
    assert!(second.is_cancelled());
    assert!(queue.waiting.is_empty());
}

#[test]
fn header_values_survive_spaces_equals_and_unicode() {
    for value in [
        "plain",
        "a b=c%d",
        "/home/x/My Voices/v.safetensors",
        "naïve\tvoix",
        "",
    ] {
        let encoded = encode(value);
        assert!(!encoded.contains([' ', '=', '\t', '\n']), "{encoded}");
        assert_eq!(decode(&encoded), value);
    }
}

fn shared(dir: &std::path::Path) -> Shared {
    Shared {
        inner: Mutex::new(Inner {
            queue: Queue::default(),
            quitting: false,
            last_active: Instant::now(),
            last_error: None,
        }),
        wake: Condvar::new(),
        options: ServeOptions {
            socket: dir.join("socket"),
            state: Some(dir.join("state.json")),
            idle_exit: None,
            model: "english_2026-10".into(),
            model_dir: None,
            voice: None,
            threads: 2,
            quantize: true,
            max_queue: 3,
            on_error: None,
            log: None,
            events: None,
            watch_selections: None,
        },
        stopped: std::sync::atomic::AtomicBool::new(false),
        open: std::sync::atomic::AtomicUsize::new(0),
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("pocket-speak-serve-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn requests_change_the_queue_and_the_state_file() {
    let dir = scratch("requests");
    let shared = shared(&dir);
    assert_eq!(
        respond(&shared, "say mode=queue source=claude-auto", "Hello there."),
        "ok playing"
    );
    // Nothing has started it yet: it is waiting, and the state says so.
    assert_eq!(respond(&shared, "say mode=queue", "Second."), "ok queued 2");
    let state = std::fs::read_to_string(dir.join("state.json")).unwrap();
    assert!(state.contains("\"state\":\"speaking\""), "{state}");
    assert!(state.contains("\"queued\":2"), "{state}");
    assert_eq!(
        respond(&shared, "say mode=sideways", "x"),
        "err unknown mode \"sideways\""
    );
    assert_eq!(respond(&shared, "say", "  \n"), "err nothing to say");
    assert_eq!(respond(&shared, "stop", ""), "ok");
    let state = std::fs::read_to_string(dir.join("state.json")).unwrap();
    assert!(state.starts_with("{\"state\":\"idle\""), "{state}");
    assert_eq!(respond(&shared, "quit", ""), "ok");
    // The client turns `err exiting` into exit 3, "no server": start one.
    assert!(respond(&shared, "say", "late").starts_with("err exiting"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_snippet_and_error_are_escaped_json() {
    let dir = scratch("json");
    let shared = shared(&dir);
    {
        let mut inner = shared.inner.lock().unwrap();
        inner.queue.playing = Some((
            item("She said \"stop\"\\ \n\n and   left."),
            pocket_tts_engine::Cancel::new(),
        ));
        inner.last_error = Some("audio output stopped: \"x\"".into());
    }
    let reply = respond(&shared, "status", "");
    let json = reply.strip_prefix("ok ").unwrap();
    assert_eq!(
        json,
        format!(
            r#"{{"state":"speaking","text":"She said \"stop\"\\ and left.","source":"test","queued":0,"server":true,"pid":{},"version":"{}","error":"audio output stopped: \"x\""}}"#,
            std::process::id(),
            crate::version()
        )
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_client_talks_to_a_listener_and_reports_none() {
    let dir = scratch("client");
    let shared = std::sync::Arc::new(shared(&dir));
    let socket = dir.join("socket");
    assert!(matches!(
        request(&socket, "status", "", Duration::ZERO),
        Err(ClientError::NoServer)
    ));
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn({
        let shared = shared.clone();
        move || {
            for stream in listener.incoming().flatten() {
                let _ = handle(&shared, stream);
            }
        }
    });
    let reply = request(
        &socket,
        "say mode=queue source=a%20b",
        "Hi.",
        Duration::ZERO,
    )
    .ok()
    .unwrap();
    assert_eq!(reply, "ok playing");
    let inner = shared.inner.lock().unwrap();
    assert_eq!(inner.queue.waiting[0].source, "a b");
    assert_eq!(inner.queue.waiting[0].text, "Hi.");
    drop(inner);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same exchange over the Windows pipe, through the server's own
/// listener: a request with `length=`, a reply read back, and exit 3's
/// "no server" before the pipe exists.
#[cfg(windows)]
#[test]
fn a_client_talks_to_the_pipe_and_reports_none() {
    let dir = scratch("pipe");
    let shared = std::sync::Arc::new(shared(&dir));
    let socket = dir.join("socket");
    assert!(matches!(
        request(&socket, "status", "", Duration::ZERO),
        Err(ClientError::NoServer)
    ));
    super::listen(&shared).unwrap();
    let body = "Hi, \u{e9}t\u{e9}.\nTwo lines.";
    let reply = request(&socket, "say mode=queue source=a%20b", body, Duration::ZERO)
        .ok()
        .unwrap();
    assert_eq!(reply, "ok playing");
    {
        let inner = shared.inner.lock().unwrap();
        assert_eq!(inner.queue.waiting[0].source, "a b");
        assert_eq!(inner.queue.waiting[0].text, body);
    }
    // Several at once: each gets its own instance of the pipe.
    let clients: Vec<_> = (0..8)
        .map(|_| {
            let socket = socket.clone();
            std::thread::spawn(move || request(&socket, "status", "", Duration::ZERO).ok())
        })
        .collect();
    for client in clients {
        let reply = client.join().unwrap().expect("a reply");
        assert!(reply.starts_with("ok {"), "{reply}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_length_ends_the_body_without_the_end_of_the_stream() {
    // What follows the declared length is not read: a pipe client cannot
    // close its side, so the server must not wait for it.
    let request = read_request(&b"say length=5 source=x\nhello and more"[..]).unwrap();
    assert_eq!(request, "say length=5 source=x\nhello");
}

#[test]
fn without_a_length_the_body_runs_to_the_end() {
    let request = read_request(&b"say source=x\nhello\nthere"[..]).unwrap();
    assert_eq!(request, "say source=x\nhello\nthere");
    assert_eq!(read_request(&b"status"[..]).unwrap(), "status");
}

#[test]
fn a_length_counts_bytes_not_characters() {
    let request = read_request("say length=4\n\u{e9}\u{e9}xyz".as_bytes()).unwrap();
    assert_eq!(request, "say length=4\n\u{e9}\u{e9}");
}

#[test]
fn an_id_decides_the_duplicate_check_when_both_have_one() {
    let with_id = |text: &str, id: &str| Item {
        id: Some(id.into()),
        ..item(text)
    };
    let mut queue = Queue::default();
    queue.say(with_id("First paragraph.", "s1:abc"), Mode::Queue, 3);
    start(&mut queue);
    // Two replies whose first paragraph is the same are not duplicates...
    assert_eq!(
        queue.say(with_id("First paragraph.", "s1:def"), Mode::Queue, 3),
        Accepted::Queued(1)
    );
    // ...and one reply sent twice is, whatever text was sent.
    assert_eq!(
        queue.say(with_id("Other text.", "s1:def"), Mode::Queue, 3),
        Accepted::Duplicate
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_dead_readers_speaking_state_is_settled_idle() {
    use super::settle_state;
    let dir = scratch("settle");
    let path = dir.join("state.json");
    // No file: idle, and no reader.
    let none: serde_json::Value = serde_json::from_str(&settle_state(&path)).unwrap();
    assert_eq!(none["state"], "idle");
    assert_eq!(none["server"], false);
    assert!(path.exists(), "written for a bar to watch");
    // A reader that died mid-read: reset, and the file too.
    let mut dead = std::process::Command::new("true").spawn().unwrap();
    let pid = dead.id();
    dead.wait().unwrap();
    std::fs::write(
        &path,
        format!(r#"{{"state":"speaking","text":"x","queued":1,"server":true,"pid":{pid}}}"#),
    )
    .unwrap();
    let settled: serde_json::Value = serde_json::from_str(&settle_state(&path)).unwrap();
    assert_eq!(settled["state"], "idle");
    assert_eq!(settled["error"], "the reader exited mid-read");
    let file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(file["state"], "idle");
    // An idle state is kept as it is.
    std::fs::write(&path, r#"{"state":"idle","text":"","pid":1}"#).unwrap();
    let idle: serde_json::Value = serde_json::from_str(&settle_state(&path)).unwrap();
    assert_eq!(idle["pid"], 1);
    assert_eq!(idle["server"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_lock_let_go_within_the_wait_is_taken() {
    use super::take_lock;
    use std::time::Duration;
    let dir = scratch("lock");
    let path = dir.join("server.lock");
    let not_serving = || false;
    let holder = take_lock(&path, Duration::ZERO, not_serving)
        .unwrap()
        .unwrap();
    // Held and not let go: no lock, after the wait.
    assert!(
        take_lock(&path, Duration::from_millis(100), not_serving)
            .unwrap()
            .is_none()
    );
    // A reader that is exiting lets go 300 ms in: the new one gets it.
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(holder);
    });
    assert!(
        take_lock(&path, Duration::from_secs(3), not_serving)
            .unwrap()
            .is_some()
    );
    releaser.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_lock_held_by_a_server_that_answers_is_not_waited_for() {
    use super::take_lock;
    let dir = scratch("lock-serving");
    let path = dir.join("server.lock");
    let _holder = take_lock(&path, Duration::ZERO, || false).unwrap().unwrap();
    let started = Instant::now();
    assert!(
        take_lock(&path, Duration::from_secs(30), || true)
            .unwrap()
            .is_none()
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_say_keeps_an_idle_server_up() {
    let dir = scratch("idle");
    let shared = shared(&dir);
    let long_ago = Instant::now() - Duration::from_secs(60);
    let active = || shared.inner.lock().unwrap().last_active;
    shared.inner.lock().unwrap().last_active = long_ago;
    for verb in ["status", "skip", "stop", "bogus"] {
        respond(&shared, verb, "");
        assert_eq!(active(), long_ago, "{verb} counted as activity");
    }
    respond(&shared, "say", "Read this.");
    assert!(active() > long_ago);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_read_drops_only_what_waited_when_it_began() {
    let mut queue = Queue::default();
    queue.say(item("one"), Mode::Queue, 5);
    queue.say(item("two"), Mode::Queue, 5);
    start(&mut queue);
    let began = queue.pushed;
    // Accepted while the device was failing.
    queue.say(item("three"), Mode::Queue, 5);
    queue.drop_waiting_from_before(began);
    assert_eq!(texts(&queue), ["three"]);
    // Nothing new: all of it goes.
    queue.say(item("four"), Mode::Queue, 5);
    let began = queue.pushed;
    queue.drop_waiting_from_before(began);
    assert!(queue.waiting.is_empty());
}

#[test]
fn a_body_past_the_limit_is_cut_at_a_character() {
    use super::{MAX_REQUEST, fit_body};
    assert_eq!(fit_body("say", "short"), "short");
    let long = "é".repeat(MAX_REQUEST as usize);
    let cut = fit_body("say x=1", &long);
    assert!(cut.len() + "say x=1".len() + 32 <= MAX_REQUEST as usize);
    assert!(cut.len() + 2 > MAX_REQUEST as usize - "say x=1".len() - 32);
}

#[test]
fn a_live_readers_speaking_state_is_kept() {
    let dir = scratch("settle-alive");
    let path = dir.join("state.json");
    std::fs::write(&path, r#"{"state":"speaking","text":"x","pid":42}"#).unwrap();
    let kept: serde_json::Value =
        serde_json::from_str(&super::settle_state_with(&path, |_| true)).unwrap();
    assert_eq!(kept["state"], "speaking");
    assert_eq!(kept["server"], false);
    let settled: serde_json::Value =
        serde_json::from_str(&super::settle_state_with(&path, |_| false)).unwrap();
    assert_eq!(settled["state"], "idle");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn the_state_file_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("mode");
    let path = dir.join("state.json");
    super::settle_state(&path);
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn a_reader_is_known_by_this_programs_name_however_installed() {
    use super::comm_names;
    use std::path::Path;
    assert!(comm_names(
        "pocket-speak",
        Path::new("/usr/bin/pocket-speak")
    ));
    assert!(comm_names("ps-dev", Path::new("/tmp/ps-dev")));
    // The kernel keeps 15 bytes of the name.
    assert!(comm_names(
        "pocket-speak-de",
        Path::new("/x/pocket-speak-dev")
    ));
    assert!(!comm_names("bash", Path::new("/usr/bin/pocket-speak")));
    assert!(!comm_names("", Path::new("/")));
    // The test binary itself is alive by this rule.
    assert!(super::reader_alive(u64::from(std::process::id())));
}
