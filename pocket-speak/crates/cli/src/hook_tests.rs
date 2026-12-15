use super::{host_path, reply_of, short_hash, transcript_reply};

fn none(_: &str) {}

#[test]
fn last_assistant_message_comes_first() {
    let input = serde_json::json!({
        "last_assistant_message": "The reply — café",
        "transcript_path": "/nowhere"
    });
    assert_eq!(
        reply_of(&input, None, &none).as_deref(),
        Some("The reply — café")
    );
}

#[test]
fn an_empty_message_falls_back_to_the_transcript() {
    let dir = std::env::temp_dir().join(format!("hook-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.jsonl");
    std::fs::write(
        &path,
        [
            r#"{"type":"user","message":{"content":"q"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"old"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"one"},{"type":"tool_use"}]}}"#,
            "not json",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"two"}]}}"#,
        ]
        .join("\n"),
    )
    .unwrap();
    let input = serde_json::json!({
        "last_assistant_message": " ",
        "transcript_path": path.to_str().unwrap()
    });
    assert_eq!(reply_of(&input, None, &none).as_deref(), Some("one\n\ntwo"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nothing_to_read_is_none() {
    assert_eq!(reply_of(&serde_json::json!({}), None, &none), None);
    assert_eq!(transcript_reply(""), "");
    let missing = serde_json::json!({"transcript_path": "/no/such/file.jsonl"});
    assert_eq!(reply_of(&missing, None, &none), None);
}

#[test]
fn the_hash_is_claude_save_ps1s() {
    // claude-save.ps1 hashed the saved file: the reply and a newline.
    assert_eq!(short_hash(b"").len(), 16);
    assert_eq!(short_hash(b"abc"), "ba7816bf8f01cfea");
}

#[test]
fn a_wsl_path_goes_under_the_root_on_windows() {
    let linux = "/home/effatha/.claude/projects/x/y.jsonl";
    let mapped = host_path(linux, Some(r"\\wsl.localhost\Ubuntu\"));
    if cfg!(windows) {
        assert_eq!(
            mapped.unwrap().to_str().unwrap(),
            r"\\wsl.localhost\Ubuntu\home\effatha\.claude\projects\x\y.jsonl"
        );
        assert_eq!(host_path(linux, None), None);
    } else {
        assert_eq!(mapped.unwrap().to_str().unwrap(), linux);
    }
    assert_eq!(
        host_path(r"C:\Users\x\t.jsonl", None)
            .unwrap()
            .to_str()
            .unwrap(),
        r"C:\Users\x\t.jsonl"
    );
}
