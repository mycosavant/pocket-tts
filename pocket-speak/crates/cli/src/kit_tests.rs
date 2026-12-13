use super::{Config, first_paragraph};

#[test]
fn config_reads_speak_ps1_files() {
    let config = Config::parse(
        "voice=alba\r\nmodel=english_2026-10\r\nauto_length=full\r\n# x\r\nBAD=1\r\n",
    );
    assert_eq!(config.get("voice"), Some("alba"));
    assert_eq!(config.model(), "english_2026-10");
    assert!(config.auto_full());
    assert!(config.auto_queues());
    assert_eq!(config.queue_max(), 3);
    assert_eq!(config.threads(), 2);
    assert_eq!(config.copy_key(), Some("ctrl+insert"));
    assert_eq!(config.get("BAD"), None);
    assert!(config.notes());
}

#[test]
fn the_last_line_for_a_key_wins_and_empty_is_unset() {
    let config =
        Config::parse("voice=alba\nvoice=marius\ncopy_key=none\nauto_policy=replace\nthreads=\n");
    assert_eq!(config.get("voice"), Some("marius"));
    assert_eq!(config.copy_key(), None);
    assert!(!config.auto_queues());
    assert_eq!(config.threads(), 2);
}

#[test]
fn setting_a_key_keeps_the_others() {
    let text = "voice=alba\r\nmodel=english_2026-10\r\nauto_length=full\r\nfuture_key=x\r\n";
    let out = Config::set_in(text, "auto_length", "paragraph");
    assert_eq!(
        out,
        "voice=alba\nmodel=english_2026-10\nfuture_key=x\nauto_length=paragraph\n"
    );
    assert!(!Config::parse(&out).auto_full());
    assert_eq!(Config::set_in("", "voice", "jean"), "voice=jean\n");
}

#[test]
fn first_paragraph_skips_headings_tables_and_code() {
    let text = "# Title\n| a | b |\n```\ncode\n```\n\nFirst line\nsecond line\n\nNext para";
    assert_eq!(first_paragraph(text), "First line\nsecond line");
    assert_eq!(first_paragraph("Prose\n```\ncode\n```"), "Prose");
    assert_eq!(first_paragraph("one\r\n\r\ntwo"), "one");
    assert_eq!(first_paragraph(""), "");
}

#[test]
fn a_kit_root_has_one_spelling() {
    let root = |s: &str| super::Kit::locate(Some(s.into())).unwrap().root;
    assert_eq!(root("/x/kit/"), root("/x/kit"));
    if cfg!(windows) {
        assert_eq!(root(r"C:\x\kit\"), std::path::PathBuf::from(r"C:\x\kit"));
        assert_eq!(root("C:/x/kit"), std::path::PathBuf::from(r"C:\x\kit"));
        assert_eq!(root(r"C:\"), std::path::PathBuf::from(r"C:\"));
    }
}
