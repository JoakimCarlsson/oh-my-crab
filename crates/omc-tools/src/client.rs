//! The text files and terminals a client serves, so that the tools can use them instead of the disk and their own shell.
//!
//! The tools never talk to a client themselves. They ask whatever services their [`crate::Sandbox`] was given, which whoever runs the agent provides: the client the harness talks to when it serves files or runs commands, or a program embedding the crates with its own. A sandbox given none reads and writes the disk and runs commands itself.

use std::time::Duration;

use async_trait::async_trait;
use omc_wire::{FileAnswer, FileAsk, TerminalAnswer, TerminalAsk};

/// How long a tool waits for the client to read or write a file, or to answer a question about a terminal that is not about the command ending.
pub const CLIENT_WAIT: Duration = Duration::from_secs(30);

/// Text files served by a client.
#[async_trait]
pub trait FileService: Send + Sync + std::fmt::Debug {
    /// Asks the client `ask` and waits for its answer; nothing when it does not answer in time or is gone.
    async fn ask(&self, ask: FileAsk) -> Option<FileAnswer>;
}

/// Terminals run by a client.
#[async_trait]
pub trait TerminalService: Send + Sync + std::fmt::Debug {
    /// Asks the client `ask` and waits up to `patience` for its answer; nothing when it does not answer in time or is gone.
    async fn ask(&self, ask: TerminalAsk, patience: Duration) -> Option<TerminalAnswer>;
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use omc_wire::FileAsk;
    use serde_json::json;

    use crate::testutil::{FakeFiles, scratch};
    use crate::tools::snapshot_tag;
    use crate::{AstEdit, Edit, Read, Sandbox, Tool, ToolError, Write};

    /// A sandbox over the scratch folder `name` whose files are served by a fake client, with the client and the folder.
    fn served(name: &str) -> (Sandbox, Arc<FakeFiles>, PathBuf) {
        let dir = scratch(name);
        let files = Arc::new(FakeFiles::default());
        let sandbox = Sandbox::new(&dir).unwrap().with_files(files.clone());
        (sandbox, files, dir)
    }

    /// What the fake client was asked to read, as file names.
    fn reads(files: &FakeFiles) -> Vec<String> {
        files
            .asks
            .lock()
            .unwrap()
            .iter()
            .filter_map(|ask| match ask {
                FileAsk::Read { path, .. } => path.file_name().map(|n| n.to_string_lossy().into()),
                FileAsk::Write { .. } => None,
            })
            .collect()
    }

    /// `read` gives the text the client holds, unsaved changes and files only the client has included, falls back to the disk for a file the client fails to give, and never asks for a file that is not text.
    #[tokio::test]
    async fn read_prefers_the_clients_text_and_falls_back_to_the_disk() {
        let (sandbox, files, dir) = served("client-read");
        std::fs::write(dir.join("a.txt"), "on disk\n").unwrap();
        std::fs::write(dir.join("b.txt"), "only disk\n").unwrap();
        std::fs::write(dir.join("pic.png"), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();
        for (name, text) in [
            ("a.txt", "unsaved\n"),
            ("new.txt", "not on disk\n"),
            ("pic.png", "text\n"),
        ] {
            files
                .held
                .lock()
                .unwrap()
                .insert(dir.join(name), text.to_owned());
        }
        let read = Read::new(sandbox);
        let held = read.call(json!({ "path": "a.txt" })).await.unwrap().text;
        assert!(
            held.contains("unsaved") && !held.contains("on disk"),
            "{held}"
        );
        assert!(held.starts_with(&format!("[tag {}]", snapshot_tag(b"unsaved\n"))));
        let ranged = read
            .call(json!({ "path": "a.txt:1-1" }))
            .await
            .unwrap()
            .text;
        assert!(ranged.contains("unsaved"));
        let fallback = read.call(json!({ "path": "b.txt" })).await.unwrap().text;
        assert!(fallback.contains("only disk"), "{fallback}");
        let unsaved = read.call(json!({ "path": "new.txt" })).await.unwrap().text;
        assert!(unsaved.contains("not on disk"), "{unsaved}");
        let _ = read.call(json!({ "path": "pic.png" })).await;
        assert!(!reads(&files).contains(&"pic.png".to_owned()));
        assert!(reads(&files).contains(&"b.txt".to_owned()));
    }

    /// `write` has the client write the file, creating nothing on the disk, and a client that fails the write fails the call without leaving a file behind.
    #[tokio::test]
    async fn write_goes_through_the_client_and_fails_when_it_does() {
        let (sandbox, files, dir) = served("client-write");
        let write = Write::new(sandbox);
        let out = write
            .call(json!({ "path": "deep/a.txt", "content": "hi\n", "create": true }))
            .await
            .unwrap();
        assert!(out.text.starts_with("Created deep/a.txt"), "{}", out.text);
        assert_eq!(
            files.held.lock().unwrap().get(&dir.join("deep/a.txt")),
            Some(&"hi\n".to_owned())
        );
        assert!(!dir.join("deep").exists());
        files.refuse_writes.store(true, Ordering::Relaxed);
        let Err(ToolError::Failed(reason)) = write
            .call(json!({ "path": "b.txt", "content": "no\n", "create": true }))
            .await
        else {
            panic!("the write should fail");
        };
        assert!(reason.contains("read only") && reason.contains("nothing was written"));
        assert!(!dir.join("b.txt").exists());
    }

    /// `edit` works on the text the client holds, checks the tag of that text, writes the result through the client and reports the client's old text in its diff; a client that fails the write fails the call, and the disk keeps what it had.
    #[tokio::test]
    async fn edit_works_through_the_client() {
        let (sandbox, files, dir) = served("client-edit");
        std::fs::write(dir.join("f.txt"), "stale\n").unwrap();
        let path = dir.join("f.txt");
        files
            .held
            .lock()
            .unwrap()
            .insert(path.clone(), "one\ntwo\n".to_owned());
        let edit = Edit::new(sandbox);
        let call = |tag: String| json!({ "files": [{ "path": "f.txt", "tag": tag, "ops": [{ "op": "replace", "line": 2, "text": "TWO" }] }] });
        files.refuse_writes.store(true, Ordering::Relaxed);
        assert!(edit.call(call(snapshot_tag(b"one\ntwo\n"))).await.is_err());
        assert_eq!(files.held.lock().unwrap()[&path], "one\ntwo\n");
        files.refuse_writes.store(false, Ordering::Relaxed);
        assert!(edit.call(call(snapshot_tag(b"stale\n"))).await.is_err());
        let out = edit.call(call(snapshot_tag(b"one\ntwo\n"))).await.unwrap();
        assert_eq!(files.held.lock().unwrap()[&path], "one\nTWO\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "stale\n");
        assert_eq!(out.changes[0].old, "one\ntwo\n");
        assert_eq!(out.changes[0].new, "one\nTWO\n");
    }

    /// `ast_edit` writes through the client, and refuses to write over a file whose text the client holds with changes the disk does not.
    #[tokio::test]
    async fn ast_edit_writes_through_the_client() {
        let (sandbox, files, dir) = served("client-ast-edit");
        let path = dir.join("a.rs");
        let code = "fn k() { z.unwrap() }\n";
        std::fs::write(&path, code).unwrap();
        let tool = AstEdit::new(sandbox);
        let args = json!({ "pattern": "$X.unwrap()", "rewrite": "$X.expect(\"p\")" });
        files.held.lock().unwrap().insert(
            path.clone(),
            "fn k() { unsaved(); z.unwrap() }\n".to_owned(),
        );
        assert!(tool.call(args.clone()).await.is_err());
        files
            .held
            .lock()
            .unwrap()
            .insert(path.clone(), code.to_owned());
        tool.call(args).await.unwrap();
        assert_eq!(
            files.held.lock().unwrap()[&path],
            "fn k() { z.expect(\"p\") }\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), code);
    }
}
