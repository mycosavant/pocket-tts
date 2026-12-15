use super::{Action, Desk, KEYS, Source, key_for, perform};
use crate::kit::Kit;

#[derive(Default)]
struct FakeDesk {
    selection: String,
    notes: Vec<(String, String)>,
}

impl Desk for FakeDesk {
    fn selection(&mut self, _copy_key: Option<&str>) -> Result<(String, String), String> {
        Ok((self.selection.clone(), "fake".into()))
    }
    fn clipboard(&mut self) -> Result<String, String> {
        Ok(String::new())
    }
    fn note(&mut self, title: &str, body: &str) {
        self.notes.push((title.into(), body.into()));
    }
    fn open_folder(&mut self, _path: &std::path::Path) {}
}

fn kit(name: &str) -> Kit {
    let root = std::env::temp_dir().join(format!("actions-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("run")).unwrap();
    Kit::at(root)
}

#[test]
fn the_keys_are_the_linux_desks() {
    let names: Vec<&str> = KEYS.iter().map(|k| k.name).collect();
    assert_eq!(
        names,
        [
            "F10",
            "Shift+F10",
            "Win+F10",
            "Win+Shift+F10",
            "Win+Alt+F10"
        ]
    );
    let mut combos: Vec<(u32, u32)> = KEYS.iter().map(|k| (k.modifiers, k.vk)).collect();
    combos.dedup();
    assert_eq!(combos.len(), KEYS.len());
    assert_eq!(key_for(&Action::Toggle(Source::Claude)), Some("Win+F10"));
    assert_eq!(key_for(&Action::Read(Source::Claude)), Some("Win+F10"));
    assert_eq!(key_for(&Action::Read(Source::Clipboard)), Some("Shift+F10"));
    assert_eq!(key_for(&Action::Stop), None);
}

#[test]
fn auto_toggles_the_state_file() {
    let kit = kit("auto");
    let mut desk = FakeDesk::default();
    assert!(!kit.auto());
    perform(&kit, &mut desk, &Action::AutoToggle);
    assert!(kit.auto());
    assert_eq!(std::fs::read_to_string(kit.auto_file()).unwrap(), "on\n");
    perform(&kit, &mut desk, &Action::AutoToggle);
    assert!(!kit.auto());
    let titles: Vec<&str> = desk.notes.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(titles, ["Auto-speak on", "Auto-speak off"]);
    let _ = std::fs::remove_dir_all(&kit.root);
}

#[test]
fn auto_length_flips_and_keeps_the_rest_of_the_config() {
    let kit = kit("length");
    std::fs::write(kit.config_file(), "voice=alba\r\nauto_length=full\r\n").unwrap();
    let mut desk = FakeDesk::default();
    perform(&kit, &mut desk, &Action::AutoLengthToggle);
    assert_eq!(
        std::fs::read_to_string(kit.config_file()).unwrap(),
        "voice=alba\nauto_length=paragraph\n"
    );
    perform(&kit, &mut desk, &Action::AutoLengthToggle);
    assert!(kit.config().auto_full());
    let _ = std::fs::remove_dir_all(&kit.root);
}

#[test]
fn nothing_selected_is_a_note_not_a_read() {
    let kit = kit("empty");
    let mut desk = FakeDesk {
        selection: "  \n".into(),
        ..Default::default()
    };
    perform(&kit, &mut desk, &Action::Read(Source::Selection));
    perform(&kit, &mut desk, &Action::Read(Source::Claude));
    assert_eq!(
        desk.notes,
        [
            (
                "Nothing to read".to_string(),
                "The selection is empty.".to_string()
            ),
            (
                "Nothing to read".to_string(),
                "No Claude reply saved yet.".to_string()
            ),
        ]
    );
    let _ = std::fs::remove_dir_all(&kit.root);
}

#[test]
fn a_terminal_with_nothing_selected_reads_a_recent_copy() {
    use super::terminal_copy_counts;
    use std::time::Duration;
    let wt = "uia XAML/TermControl";
    let secs = |s| Some(Duration::from_secs(s));
    // Windows Terminal, nothing selected, a copy 2 s ago: Claude Code copied it.
    assert!(terminal_copy_counts(wt, "", secs(2)));
    // An old copy, or none since the tray started, is not the selection.
    assert!(!terminal_copy_counts(wt, "", secs(60)));
    assert!(!terminal_copy_counts(wt, "", None));
    // A selection the terminal has is read as it is.
    assert!(!terminal_copy_counts(wt, "bravo", secs(2)));
    // Other apps' empty answers mean nothing is selected.
    assert!(!terminal_copy_counts(
        "uia Win32/RichEditD2DPT",
        "",
        secs(2)
    ));
}
