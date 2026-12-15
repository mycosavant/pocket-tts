use super::take_home;

#[test]
fn home_is_taken_from_anywhere() {
    let mut args: Vec<String> = ["toggle", "--home", "/k", "claude"]
        .map(String::from)
        .to_vec();
    assert_eq!(take_home(&mut args).unwrap(), Some("/k".into()));
    assert_eq!(args, ["toggle", "claude"]);
    let mut args = vec!["--home".to_string()];
    assert!(take_home(&mut args).is_err());
}

#[cfg(unix)]
#[test]
fn paste_reads_text_and_treats_a_failure_as_nothing() {
    use super::paste_with;
    use std::time::Duration;
    let dir = std::env::temp_dir().join(format!("paste-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = |name: &str, body: &str| {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path.to_string_lossy().into_owned()
    };
    // The flags wl-paste is given, and its text.
    let echo = script("echo", r#"printf 'café %s' "$*""#);
    assert_eq!(
        paste_with(&echo, &["--primary"], Duration::from_secs(2)).unwrap(),
        "café --primary --no-newline --type text"
    );
    // Nothing copied: wl-paste exits 1.
    let none = script("none", "echo 'No selection'; exit 1");
    assert_eq!(paste_with(&none, &[], Duration::from_secs(2)).unwrap(), "");
    // A hung source is given up on.
    let hung = script("hung", "exec sleep 30");
    let started = std::time::Instant::now();
    assert!(paste_with(&hung, &[], Duration::from_millis(300)).is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
    let _ = std::fs::remove_dir_all(&dir);
}
