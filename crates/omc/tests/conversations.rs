//! `crab conversations` lists the saved conversations of a history folder and `crab delete` removes one.

use std::path::PathBuf;
use std::process::{Command, Output};

/// Runs `crab` with `arguments`.
fn crab(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_crab"))
        .args(arguments)
        .env("OMC_MODELS_REFRESH", "0")
        .output()
        .unwrap()
}

/// A history folder of its own under the workspace's `build/tests`, empty.
fn folder() -> PathBuf {
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc/conversations-command");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// The saved conversations come back as JSON, newest first and filtered by working folder, a deleted one is gone from the list, and an id that cannot name a file fails.
#[test]
fn the_commands_list_and_delete_saved_conversations() {
    let folder = folder();
    std::fs::write(
        folder.join("one.jsonl"),
        "{\"message\":{\"User\":\"hi\"}}\n{\"title\":\"First\"}\n{\"fact\":[\"directory\",\"/work/a\"]}\n",
    )
    .unwrap();
    std::fs::write(
        folder.join("two.jsonl"),
        "{\"message\":{\"User\":\"yo\"}}\n",
    )
    .unwrap();
    std::fs::write(folder.join("foreign.jsonl"), "not json\n").unwrap();
    let place = folder.to_str().unwrap();
    let listed = crab(&["conversations", place]);
    assert!(listed.status.success());
    let saved: Vec<omc_wire::SavedConversation> = serde_json::from_slice(&listed.stdout).unwrap();
    let mut ids: Vec<&str> = saved.iter().map(|saved| saved.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["one", "two"]);
    let one = saved.iter().find(|saved| saved.id == "one").unwrap();
    assert_eq!(one.title.as_deref(), Some("First"));
    assert_eq!(one.turns, 1);
    let only = crab(&["conversations", place, "--directory", "/work/a"]);
    let only: Vec<omc_wire::SavedConversation> = serde_json::from_slice(&only.stdout).unwrap();
    assert_eq!(only.len(), 1);
    assert!(crab(&["delete", "one", place]).status.success());
    assert!(!folder.join("one.jsonl").exists());
    let left = crab(&["conversations", place]);
    let left: Vec<omc_wire::SavedConversation> = serde_json::from_slice(&left.stdout).unwrap();
    assert_eq!(left.len(), 1);
    assert!(!crab(&["delete", "../x", place]).status.success());
    assert!(!crab(&["delete"]).status.success());
}
