//! The `write` tool: create or overwrite a file.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::snapshot::tag;
use super::{generated, lookalike};
use crate::language::{Languages, Written, settle};
use crate::tool::{marked_lines, parse_args};
use crate::{Sandbox, Subject, Tool, ToolError, ToolOutput};

/// Fewest lines an existing file has for an overwrite that keeps most of it to be pointed at `edit`.
const HINT_MIN_LINES: usize = 20;

/// Creates a file or replaces its whole content.
pub struct Write {
    /// The directory paths are confined to.
    sandbox: Sandbox,
    /// The language service that formats the written file and says what is wrong with it.
    languages: Languages,
}

impl Write {
    /// Creates the tool confined to `sandbox`, with no language service.
    pub fn new(sandbox: Sandbox) -> Self {
        Self::with_languages(sandbox, Languages::default())
    }

    /// Creates the tool confined to `sandbox`, which has the files it writes formatted by `languages` and reports what it says is wrong with them.
    pub fn with_languages(sandbox: Sandbox, languages: Languages) -> Self {
        Self { sandbox, languages }
    }
}

/// Arguments of a `write` call.
#[derive(Deserialize)]
struct Args {
    /// File to write, relative to the working directory.
    path: String,
    /// The complete new content.
    content: String,
    /// Whether the user explicitly asked for this file to be overwritten although it is generated.
    #[serde(default)]
    generated: bool,
    /// Whether to create the file even though its directory is missing and files with a path ending like it exist.
    #[serde(default)]
    create: bool,
}

#[async_trait]
impl Tool for Write {
    /// Returns `write`.
    fn name(&self) -> &'static str {
        "write"
    }

    /// Describes the tool to the model.
    fn description(&self) -> &'static str {
        "Create a file, or overwrite it completely, with the given content. Missing parent \
         directories are created. Prefer edit for changing part of an existing file. The result gives the new \
         snapshot tag, so edit can follow without a read. The user \
         is asked to approve each write.\n\
         Overwriting a generated file (a generator's banner near the top, generated names like \
         *.pb.go, or a lockfile) is refused: change its source or generator instead, and set \
         generated: true only when the user explicitly asked to change that file itself.\n\
         When the parent directory does not exist but files whose path ends with the given \
         path do, the write is refused and names them, since the path is likely mistyped; set \
         create: true to create the new file anyway."
    }

    /// Returns the argument schema.
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File to write, relative to the working directory." },
                "content": { "type": "string", "description": "The complete file content." },
                "generated": { "type": "boolean", "description": "Allow overwriting a generated file or lockfile. Only when the user explicitly asked to change this file itself." },
                "create": { "type": "boolean", "description": "Create the file even though files whose path ends with this path exist elsewhere." }
            },
            "required": ["path", "content"]
        })
    }

    /// Writes change files, so they need approval.
    fn needs_approval(&self) -> bool {
        true
    }

    /// The file written, where it points.
    fn subject(&self, args: &Value) -> Subject {
        Subject::Files(vec![
            self.sandbox
                .locate(args["path"].as_str().unwrap_or_default()),
        ])
    }

    /// Shows the file, the size of the content and all of it.
    fn describe(&self, args: &Value) -> String {
        let path = self.sandbox.describe(args["path"].as_str().unwrap_or("?"));
        let content = args["content"].as_str().unwrap_or_default();
        format!(
            "{path} ({} lines, {} bytes)\n{}",
            content.lines().count(),
            content.len(),
            marked_lines('+', content)
        )
    }

    /// Prepares the write on a blocking thread, writes the file, then has the language service format it and say what is wrong with it.
    async fn call(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let args: Args = parse_args(args)?;
        let path = self.sandbox.resolve(&args.path)?;
        let mut file = Written {
            path: path.clone(),
            shown: args.path.clone(),
            text: args.content.clone(),
            formatted: false,
        };
        let sandbox = self.sandbox.clone();
        let (mut text, span) = tokio::task::spawn_blocking(move || {
            check(&sandbox, &path, &args)?;
            prepare(&sandbox, &path, &args)
        })
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))??;
        self.sandbox.store(&file.path, &file.text).await?;
        let diagnostics = settle(
            &self.sandbox,
            &self.languages,
            std::slice::from_mut(&mut file),
        )
        .await;
        let shown = tag(file.text.as_bytes());
        self.sandbox.note_shown(&file.path, &shown);
        if file.formatted {
            text.push_str(&format!(
                "; formatted by the language server to {} bytes, tag {shown}",
                file.text.len()
            ));
        } else {
            text.push_str(&format!(", tag {shown}"));
        }
        if let Some(hint) = span.filter(|_| !file.formatted) {
            text.push_str(&hint.sentence());
        }
        if !diagnostics.is_empty() {
            text.push_str("\n\n");
            text.push_str(&diagnostics);
        }
        Ok(ToolOutput::new(text))
    }
}

/// Refuses a write of `args` to `path` that would overwrite a generated file,
/// or create a file in a missing directory when files whose path ends like
/// it exist, unless the arguments say to go ahead.
///
/// # Errors
///
/// Returns [`ToolError::Failed`] naming the generated file's evidence, or the
/// existing files the path probably meant.
fn check(sandbox: &Sandbox, path: &std::path::Path, args: &Args) -> Result<(), ToolError> {
    generated::refuse_existing(path, &args.path, args.generated, "\"generated\": true")?;
    if args.create || path.exists() || path.parent().is_none_or(std::path::Path::exists) {
        return Ok(());
    }
    let candidates = lookalike::lookalikes(sandbox, &args.path);
    if candidates.is_empty() {
        return Ok(());
    }
    Err(ToolError::Failed(format!(
        "{} Nothing was written. To create a new file at {} anyway, call write again with \
         \"create\": true.",
        lookalike::missing(&args.path, &candidates),
        args.path
    )))
}

/// Prepares the write of `args.content` to `path`, creating missing parent
/// directories on the disk unless the client writes the file, and returns the
/// report of the write, with how the content differs from the old file when it
/// keeps most of a file read from the disk.
///
/// # Errors
///
/// Returns [`ToolError::Failed`] when `path` is a directory and
/// [`ToolError::Io`] when the folders cannot be made.
fn prepare(
    sandbox: &Sandbox,
    path: &std::path::Path,
    args: &Args,
) -> Result<(String, Option<Hint>), ToolError> {
    if path.is_dir() {
        return Err(ToolError::Failed(format!(
            "{} is a directory, not a file",
            args.path
        )));
    }
    let existed = path.exists();
    let span = if existed && !sandbox.serves_files() {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|old| rewrite_hint(&old, &args.content))
    } else {
        None
    };
    if !sandbox.serves_files()
        && let Some(parent) = path.parent()
    {
        std::fs::create_dir_all(parent)?;
    }
    let verb = if existed { "Overwrote" } else { "Created" };
    Ok((
        format!("{verb} {} ({} bytes)", args.path, args.content.len()),
        span,
    ))
}

/// How a write that keeps most of an existing file differs from it.
#[derive(Debug, PartialEq, Eq)]
enum Hint {
    /// The lines of the old file from the first to the last, 1-indexed, differ.
    Differ(usize, usize),
    /// The old text is unchanged and new lines were inserted after this line of it; 0 is the top.
    Insert(usize),
}

/// Phrasing the hint.
impl Hint {
    /// The sentence that tells the model to use `edit` next time.
    fn sentence(&self) -> String {
        match self {
            Self::Differ(first, last) => format!(
                ". Only lines {first}-{last} of the old file differ; next time `edit` those lines instead of rewriting the file."
            ),
            Self::Insert(line) => format!(
                ". The old text is unchanged; next time insert the new lines after line {line} with `edit` instead of rewriting the file."
            ),
        }
    }
}

/// How `new` differs from `old`, when `old` has at least [`HINT_MIN_LINES`] lines, `new` is at most twice as long and the lines they share at the same position from the start and from the end make up at least 70% of `old`; none when it is smaller, mostly rewritten, grown more, or unchanged.
fn rewrite_hint(old: &str, new: &str) -> Option<Hint> {
    let total = old.lines().count();
    let new_total = new.lines().count();
    if total < HINT_MIN_LINES || new_total > total * 2 {
        return None;
    }
    let head = old
        .lines()
        .zip(new.lines())
        .take_while(|(a, b)| a == b)
        .count();
    let tail = old
        .lines()
        .rev()
        .zip(new.lines().rev())
        .take(total.min(new_total) - head)
        .take_while(|(a, b)| a == b)
        .count();
    if (head + tail) * 10 < total * 7 {
        return None;
    }
    match head + tail {
        kept if kept == total && new_total == total => None,
        kept if kept == total => Some(Hint::Insert(head)),
        _ => Some(Hint::Differ(head + 1, total - tail)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::scratch;

    /// Builds a `write` tool rooted at the scratch directory `name`.
    fn tool(name: &str) -> (Write, std::path::PathBuf) {
        let dir = scratch(name);
        (Write::new(Sandbox::new(&dir).unwrap()), dir)
    }

    /// A new file is created with its parent directories, then overwritten.
    #[tokio::test]
    async fn creates_then_overwrites() {
        let (tool, dir) = tool("write-basic");
        let created = tool
            .call(json!({ "path": "a/b/c.txt", "content": "one" }))
            .await
            .unwrap();
        assert!(created.text.starts_with("Created"));
        let overwritten = tool
            .call(json!({ "path": "a/b/c.txt", "content": "two" }))
            .await
            .unwrap();
        assert!(overwritten.text.starts_with("Overwrote"));
        assert_eq!(
            std::fs::read_to_string(dir.join("a/b/c.txt")).unwrap(),
            "two"
        );
    }

    /// Paths outside the working directory and directories are rejected.
    #[tokio::test]
    async fn rejects_escapes_and_directories() {
        let (tool, dir) = tool("write-reject");
        std::fs::create_dir(dir.join("d")).unwrap();
        let escape = tool
            .call(json!({ "path": "../outside.txt", "content": "x" }))
            .await;
        assert!(matches!(escape, Err(ToolError::OutsidePath(_))));
        let directory = tool.call(json!({ "path": "d", "content": "x" })).await;
        assert!(matches!(directory, Err(ToolError::Failed(_))));
    }

    /// A dangling symlink pointing outside cannot be used to write outside.
    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_writing_through_a_dangling_symlink() {
        let (tool, dir) = tool("write-dangling");
        let outside = scratch("write-dangling-target");
        std::os::unix::fs::symlink(outside.join("new.txt"), dir.join("link")).unwrap();
        let result = tool
            .call(json!({ "path": "link", "content": "escaped" }))
            .await;
        assert!(matches!(result, Err(ToolError::OutsidePath(_))));
        assert!(!outside.join("new.txt").exists());
    }

    /// A language service formats the written file, and the result gives the tag of what is on disk and what is wrong with it; without one, the result is as it always was.
    #[tokio::test]
    async fn formats_and_reports_diagnostics() {
        use crate::language::tests::{Fake, diagnostic};
        use crate::{Languages, Severity};
        let dir = scratch("write-languages");
        let fake = Fake {
            formats: true,
            ..Fake::default()
        };
        fake.diagnostics.lock().unwrap().push(diagnostic(
            &dir.join("m.rs"),
            1,
            Severity::Warning,
            "unused",
        ));
        let tool = Write::with_languages(
            Sandbox::new(&dir).unwrap(),
            Languages::new(Some(std::sync::Arc::new(fake))),
        );
        let out = tool
            .call(json!({ "path": "m.rs", "content": "fn x() {}\n" }))
            .await
            .unwrap();
        let on_disk = std::fs::read_to_string(dir.join("m.rs")).unwrap();
        assert_eq!(on_disk, "FN X() {}\n");
        assert_eq!(
            out.text,
            format!(
                "Created m.rs (10 bytes); formatted by the language server to 10 bytes, tag {}\n\nDiagnostics: 0 error(s), 1 warning(s)\nm.rs:1:5 warning: unused (rustc)",
                tag(on_disk.as_bytes())
            )
        );
        let (plain, _) = tool_without_languages(&dir);
        let out = plain
            .call(json!({ "path": "m.rs", "content": "fn x() {}\n" }))
            .await
            .unwrap();
        assert_eq!(
            out.text,
            format!("Overwrote m.rs (10 bytes), tag {}", tag(b"fn x() {}\n"))
        );
    }

    /// Overwriting a generated file is refused unless allowed; creating a file
    /// with a lockfile's name is not overwriting one.
    #[tokio::test]
    async fn refuses_to_overwrite_generated_files() {
        let (tool, dir) = tool("write-generated");
        std::fs::write(dir.join("Cargo.lock"), "# lock\n").unwrap();
        let refused = tool
            .call(json!({ "path": "Cargo.lock", "content": "x" }))
            .await;
        assert!(
            matches!(&refused, Err(ToolError::Failed(m)) if m.contains("Cargo.lock is a generated file") && m.contains("lockfile")),
            "{refused:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.lock")).unwrap(),
            "# lock\n"
        );
        tool.call(json!({ "path": "Cargo.lock", "content": "x", "generated": true }))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.lock")).unwrap(),
            "x"
        );
        tool.call(json!({ "path": "sub/go.sum", "content": "y" }))
            .await
            .unwrap();
    }

    /// A new file in a missing directory is refused when its path is the end
    /// of an existing file's path, unless create is set; in an existing
    /// directory it is created.
    #[tokio::test]
    async fn refuses_likely_mistyped_new_paths() {
        let (tool, dir) = tool("write-lookalike");
        std::fs::create_dir_all(dir.join("crates/a/src")).unwrap();
        std::fs::write(dir.join("crates/a/src/lib.rs"), "old\n").unwrap();
        let refused = tool
            .call(json!({ "path": "a/src/lib.rs", "content": "new\n" }))
            .await;
        assert!(
            matches!(&refused, Err(ToolError::Failed(m)) if m.contains("crates/a/src/lib.rs") && m.contains("\"create\": true")),
            "{refused:?}"
        );
        assert!(!dir.join("a").exists());
        tool.call(json!({ "path": "a/src/lib.rs", "content": "new\n", "create": true }))
            .await
            .unwrap();
        assert!(dir.join("a/src/lib.rs").exists());
        std::fs::remove_file(dir.join("a/src/lib.rs")).unwrap();
        tool.call(json!({ "path": "a/src/lib.rs", "content": "new\n" }))
            .await
            .unwrap();
    }

    /// A `write` tool rooted at `dir` with no language service.
    fn tool_without_languages(dir: &std::path::Path) -> (Write, std::path::PathBuf) {
        (Write::new(Sandbox::new(dir).unwrap()), dir.to_path_buf())
    }

    /// The result of a write gives the new tag, which an `edit` then accepts without a read.
    #[tokio::test]
    async fn the_result_gives_the_tag() {
        let (tool, dir) = tool("write-tag");
        let created = tool
            .call(json!({ "path": "t.txt", "content": "one\n" }))
            .await
            .unwrap();
        assert_eq!(
            created.text,
            format!("Created t.txt (4 bytes), tag {}", tag(b"one\n"))
        );
        let overwritten = tool
            .call(json!({ "path": "t.txt", "content": "two\n" }))
            .await
            .unwrap();
        assert_eq!(
            overwritten.text,
            format!("Overwrote t.txt (4 bytes), tag {}", tag(b"two\n"))
        );
        let edit = crate::tools::Edit::new(Sandbox::new(&dir).unwrap());
        let out = edit
            .call(json!({ "files": [{ "path": "t.txt", "tag": tag(b"two\n"), "ops": [{ "op": "replace", "line": 1, "text": "three" }] }] }))
            .await;
        assert!(out.is_ok(), "{out:?}");
    }

    /// A rewrite that keeps most of a long file points at the lines that changed; small files, rewrites and new files get no hint.
    #[tokio::test]
    async fn a_rewrite_of_most_of_the_same_file_is_pointed_at_edit() {
        let (tool, _dir) = tool("write-hint");
        let lines = |changed: &[usize]| -> String {
            (1..=30)
                .map(|n| {
                    if changed.contains(&n) {
                        format!("new{n}\n")
                    } else {
                        format!("l{n}\n")
                    }
                })
                .collect()
        };
        tool.call(json!({ "path": "a.txt", "content": lines(&[]) }))
            .await
            .unwrap();
        let out = tool
            .call(json!({ "path": "a.txt", "content": lines(&[10, 12]) }))
            .await
            .unwrap();
        assert!(
            out.text.ends_with(
                ". Only lines 10-12 of the old file differ; next time `edit` those lines instead of rewriting the file."
            ),
            "{}",
            out.text
        );
        let all: Vec<usize> = (1..=30).collect();
        let out = tool
            .call(json!({ "path": "a.txt", "content": lines(&all) }))
            .await
            .unwrap();
        assert!(!out.text.contains("Only lines"), "{}", out.text);
        tool.call(json!({ "path": "b.txt", "content": "a\nb\n" }))
            .await
            .unwrap();
        let out = tool
            .call(json!({ "path": "b.txt", "content": "a\nc\n" }))
            .await
            .unwrap();
        assert!(!out.text.contains("Only lines"), "{}", out.text);
    }

    /// The hint names the old lines that differ, or the line after which new lines were inserted when the old text is unchanged; it is not given for small files, mostly rewritten ones, files that more than double, or identical text.
    #[test]
    fn measures_the_change() {
        let old: String = (1..=20).map(|n| format!("{n}\n")).collect();
        let new = old.replace("\n10\n", "\nten\n");
        assert_eq!(rewrite_hint(&old, &new), Some(Hint::Differ(10, 10)));
        assert_eq!(rewrite_hint(&old, &old), None);
        assert_eq!(rewrite_hint(&old, "x\n"), None);
        assert_eq!(rewrite_hint("a\nb\n", "a\nc\n"), None);
        let middle = old.replace("\n10\n", "\n10\nextra\n");
        assert_eq!(rewrite_hint(&old, &middle), Some(Hint::Insert(10)));
        let top = format!("first\n{old}");
        assert_eq!(rewrite_hint(&old, &top), Some(Hint::Insert(0)));
        let append = format!("{old}last\n");
        assert_eq!(rewrite_hint(&old, &append), Some(Hint::Insert(20)));
        let doubled = format!("{old}{old}x\n");
        assert_eq!(rewrite_hint(&old, &doubled), None);
    }

    /// The result words the hint for each kind of change.
    #[tokio::test]
    async fn the_hint_is_worded_for_the_kind_of_change() {
        let (tool, _dir) = tool("write-hint-words");
        let old: String = (1..=20).map(|n| format!("{n}\n")).collect();
        tool.call(json!({ "path": "a.txt", "content": old }))
            .await
            .unwrap();
        let appended = tool
            .call(json!({ "path": "a.txt", "content": format!("{old}last\n") }))
            .await
            .unwrap();
        assert!(
            appended.text.ends_with(
                ". The old text is unchanged; next time insert the new lines after line 20 with `edit` instead of rewriting the file."
            ),
            "{}",
            appended.text
        );
        tool.call(json!({ "path": "a.txt", "content": old }))
            .await
            .unwrap();
        let changed = tool
            .call(json!({ "path": "a.txt", "content": old.replace("\n5\n", "\nfive\n") }))
            .await
            .unwrap();
        assert!(
            changed.text.ends_with(
                ". Only lines 5-5 of the old file differ; next time `edit` those lines instead of rewriting the file."
            ),
            "{}",
            changed.text
        );
    }
}
