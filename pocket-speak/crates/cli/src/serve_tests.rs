use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{
    Accepted, ClientError, Inner, Item, Mode, Queue, ServeOptions, Shared, decode, encode, handle,
    request, respond,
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
        },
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
            r#"{{"state":"speaking","text":"She said \"stop\"\\ and left.","source":"test","queued":0,"server":true,"pid":{},"error":"audio output stopped: \"x\""}}"#,
            std::process::id()
        )
    );
    let _ = std::fs::remove_dir_all(&dir);
}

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
