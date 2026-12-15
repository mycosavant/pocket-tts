#[cfg(not(windows))]
#[test]
fn a_shell_word_survives_quotes_and_spaces() {
    use super::sh_quote;
    assert_eq!(sh_quote("/a b/c"), "'/a b/c'");
    assert_eq!(sh_quote("it's"), r"'it'\''s'");
    let out = std::process::Command::new("sh")
        .args(["-c", &format!("printf %s {}", sh_quote("a 'b' $HOME"))])
        .output();
    if let Ok(out) = out {
        assert_eq!(String::from_utf8_lossy(&out.stdout), "a 'b' $HOME");
    }
}

#[cfg(not(windows))]
#[test]
fn the_reader_is_resident_unless_the_config_says() {
    let root = std::env::temp_dir().join(format!("reader-args-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let kit = crate::kit::Kit::at(root.clone());
    let args = |kit: &crate::kit::Kit| -> Vec<String> {
        super::serve_args(kit, std::path::Path::new("/bin/pocket-speak"))
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    };
    let after = |args: &[String], flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .map(|i| args[i + 1].clone())
    };
    let first = args(&kit);
    assert_eq!(after(&first, "--idle-exit").as_deref(), Some("0"));
    assert_eq!(
        after(&first, "--socket").as_deref(),
        Some(root.join("run").join("server.sock").to_str().unwrap())
    );
    assert_eq!(
        after(&first, "--on-error").as_deref(),
        Some("'/bin/pocket-speak' _note 'Read aloud failed'")
    );
    assert_eq!(after(&first, "--voice"), None);
    // The reader watches the selections, marking beside its socket.
    assert_eq!(
        after(&first, "--watch-selections").as_deref(),
        Some(root.join("run").to_str().unwrap())
    );
    std::fs::write(kit.config_file(), "idle_exit=900\nvoice=jean\n").unwrap();
    let second = args(&kit);
    assert_eq!(after(&second, "--idle-exit").as_deref(), Some("900"));
    // Clients name the voice; the reader is not started with one.
    assert_eq!(after(&second, "--voice"), None);
    let _ = std::fs::remove_dir_all(&root);
}
