//! The `grep` tool: regex search over files, honoring `.gitignore`.

use std::io;
use std::path::Path;

use async_trait::async_trait;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

use super::read::{Named, named_functions};
use super::snapshot::tag_file;
use crate::tool::parse_args;
use crate::{Sandbox, Tool, ToolError, ToolOutput};

/// Matches returned when the caller gives no limit.
const DEFAULT_LIMIT: usize = 100;

/// Most bytes of matches the result shows; what comes after is left out with a note.
const MAX_RESULT_BYTES: usize = 20_000;

/// Largest limit a caller may ask for.
const MAX_LIMIT: usize = 500;

/// Most lines of context a caller may ask for before or after each match.
const MAX_CONTEXT: usize = 100;

/// The most matches a result may hold for each match in a function to be given the function's name; a longer result is a survey, where the names would cost more than they tell.
const NAMED_LIMIT: usize = 20;

/// Longest matched line kept, in characters.
const MAX_LINE_CHARS: usize = 500;

/// Searches file contents with a regular expression.
pub struct Grep {
    /// The directory paths are confined to.
    sandbox: Sandbox,
}

impl Grep {
    /// Creates the tool confined to `sandbox`.
    pub fn new(sandbox: Sandbox) -> Self {
        Self { sandbox }
    }
}

/// Arguments of a `grep` call.
#[derive(Deserialize)]
struct Args {
    /// Regular expression to look for.
    pattern: String,
    /// File or directory to search; defaults to the working directory.
    path: Option<String>,
    /// Glob that file paths must match, such as `*.rs`.
    glob: Option<String>,
    /// Whether to ignore case.
    case_insensitive: Option<bool>,
    /// Most matches to return.
    limit: Option<usize>,
    /// Lines of context to show before each match.
    before: Option<usize>,
    /// Lines of context to show after each match.
    after: Option<usize>,
}

#[async_trait]
impl Tool for Grep {
    /// Returns `grep`.
    fn name(&self) -> &'static str {
        "grep"
    }

    /// Reading changes nothing.
    fn read_only(&self) -> bool {
        true
    }

    /// Describes the tool to the model.
    fn description(&self) -> &'static str {
        "Search file contents with a regular expression. Honors .gitignore and skips binary \
         files. Returns matches as path:line:text, capped at the limit, with `before` and `after` lines of context as path-line-text, followed by the snapshot \
         tag of each file with matches; pass a tag to edit. In a short result, a match inside a \
         function of a code file names it before the text, as path:line in name:text, and a \
         match in a JSON or YAML file names the key it stands under the same way: check that \
         name before editing one of several lines that look alike."
    }

    /// Returns the argument schema.
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regular expression (Rust regex syntax)." },
                "path": { "type": "string", "description": "File or directory to search. Defaults to the working directory." },
                "glob": { "type": "string", "description": "Only search files whose path matches this glob, e.g. \"*.rs\" or \"src/**/*.ts\"." },
                "case_insensitive": { "type": "boolean", "description": "Ignore case. Defaults to false." },
                "limit": { "type": "integer", "minimum": 1, "description": "Maximum matches. Defaults to 100, at most 500." },
                "before": { "type": "integer", "minimum": 0, "description": "Lines of context before each match, at most 100. Defaults to 0." },
                "after": { "type": "integer", "minimum": 0, "description": "Lines of context after each match, at most 100. Defaults to 0." }
            },
            "required": ["pattern"]
        })
    }

    /// Shows the pattern and the searched path.
    fn describe(&self, args: &Value) -> String {
        let pattern = args["pattern"].as_str().unwrap_or("?");
        match args["path"].as_str() {
            Some(path) => format!("{pattern} in {path}"),
            None => pattern.to_string(),
        }
    }

    /// The matches shown as a list, whether the limit or the size of the result cut it, how many matches were found (at least that many when the limit cut the search) and how many are in the list.
    fn data_shape(&self) -> Option<&'static str> {
        Some(
            "{ matches: { path: string; line: number; text: string; within?: string }[]; truncated: boolean; found: number; shown: number }",
        )
    }

    /// Runs the search on a blocking thread.
    async fn call(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let args: Args = parse_args(args)?;
        let target = self.sandbox.resolve(args.path.as_deref().unwrap_or("."))?;
        if !target.exists() {
            return Err(ToolError::Failed(format!(
                "{} does not exist",
                args.path.as_deref().unwrap_or(".")
            )));
        }
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let sandbox = self.sandbox.clone();
        let (text, data) =
            tokio::task::spawn_blocking(move || search(&sandbox, &target, &args, limit))
                .await
                .map_err(|e| ToolError::Failed(e.to_string()))??;
        Ok(ToolOutput::new(text).with_data(data))
    }
}

/// One matching line, or a line of context around one.
struct Match {
    /// Display path of the file.
    path: String,
    /// The line number, counted from one.
    line: u64,
    /// The line, cut to [`MAX_LINE_CHARS`] characters.
    text: String,
    /// The name of the function the line is in, when the result is short enough to say and the line is in one.
    within: Option<String>,
    /// Whether the line is context around a match rather than a match.
    context: bool,
}

impl Match {
    /// The line as `path:line:text` for a match, with the function it is in after the line number when that is known, so that the text stays the line as it is to its end, and as `path-line-text` for context.
    fn shown(&self) -> String {
        match &self.within {
            Some(name) => format!("{}:{} in {name}:{}", self.path, self.line, self.text),
            None if self.context => format!("{}-{}-{}", self.path, self.line, self.text),
            None => format!("{}:{}:{}", self.path, self.line, self.text),
        }
    }

    /// The match as a JSON object with `path`, `line` and `text`, and `within` when the function it is in is known.
    fn value(&self) -> Value {
        match &self.within {
            Some(name) => {
                json!({ "path": self.path, "line": self.line, "text": self.text, "within": name })
            }
            None => json!({ "path": self.path, "line": self.line, "text": self.text }),
        }
    }
}

/// Collects matches and their context lines of one file into a shared list, stopping at the limit of matches.
struct Collector<'a> {
    /// Display path of the file being searched.
    path: String,
    /// Lines gathered so far, across files.
    found: &'a mut Vec<Match>,
    /// Matches among them.
    matches: &'a mut usize,
    /// Most matches to gather.
    limit: usize,
    /// Lines of context after a match.
    after: u64,
    /// The last line whose context is still wanted once the limit is reached; nothing before that.
    cutoff: Option<u64>,
}

/// Recording matches and context lines.
impl Collector<'_> {
    /// Records line `line` with `bytes` as its text, as a match or as context.
    fn push(&mut self, line: u64, bytes: &[u8], context: bool) {
        let text = String::from_utf8_lossy(bytes);
        self.found.push(Match {
            path: self.path.clone(),
            line,
            text: clip(text.trim_end_matches(['\n', '\r'])),
            within: None,
            context,
        });
    }
}

/// Receives each line the searcher finds and hands it to the collector.
impl Sink for Collector<'_> {
    /// Searching a file can fail only on reading it.
    type Error = io::Error;

    /// Records the match. At the limit of matches the search goes on only as far as the last match's trailing context reaches; a match inside that stretch is shown as context and counts for nothing.
    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        let line = mat.line_number().unwrap_or(0);
        if let Some(end) = self.cutoff {
            if line > end {
                return Ok(false);
            }
            self.push(line, mat.bytes(), true);
            return Ok(true);
        }
        self.push(line, mat.bytes(), false);
        *self.matches += 1;
        if *self.matches >= self.limit {
            self.cutoff = Some(line + self.after);
            return Ok(self.after > 0);
        }
        Ok(true)
    }

    /// Records a line of context around a match; once the limit is reached, stops at the first line past the last match's trailing context.
    fn context(&mut self, _searcher: &Searcher, ctx: &SinkContext<'_>) -> Result<bool, io::Error> {
        let line = ctx.line_number().unwrap_or(0);
        if self.cutoff.is_some_and(|end| line > end) {
            return Ok(false);
        }
        self.push(line, ctx.bytes(), true);
        Ok(true)
    }
}

/// Gives each match in `found` the name of what its line is in: the function, when its file is code and the line is inside a named function but is not the line the function starts on, or the enclosing key, when its file is JSON or YAML, so that identical lines under different keys can be told apart. `files` lists the files with matches, each with the place in `found` its matches start at.
fn name_functions(found: &mut [Match], files: &[(std::path::PathBuf, usize)]) {
    for (index, (path, start)) in files.iter().enumerate() {
        let end = files.get(index + 1).map_or(found.len(), |(_, next)| *next);
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let data = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| matches!(extension, "json" | "jsonc" | "yaml" | "yml"));
        if data {
            let lines: Vec<&str> = text.lines().collect();
            for found in found[*start..end].iter_mut().filter(|found| !found.context) {
                found.within = enclosing_key(&lines, found.line as usize);
            }
            continue;
        }
        let functions = named_functions(path, &text);
        for found in found[*start..end].iter_mut().filter(|found| !found.context) {
            found.within =
                innermost(&functions, found.line as usize).map(|named| named.name.clone());
        }
    }
}

/// The key that line `line`, counted from one, of the JSON or YAML text `lines` stands under: the key of the nearest line above it that is indented less and opens a block, such as `"zai": {` or `zai:`; nothing for a line at the top level or under no such line.
fn enclosing_key(lines: &[&str], line: usize) -> Option<String> {
    let indent = |text: &str| text.len() - text.trim_start().len();
    let own = lines.get(line.checked_sub(1)?)?;
    let depth = indent(own);
    lines[..line - 1]
        .iter()
        .rev()
        .filter(|above| !above.trim().is_empty())
        .find(|above| indent(above) < depth)
        .and_then(|above| {
            let above = above.trim().trim_start_matches("- ");
            let (key, rest) = above.split_once(':')?;
            let opens = matches!(rest.trim(), "" | "{" | "[");
            let key = key.trim().trim_matches(['"', '\'']);
            (opens && !key.is_empty()).then(|| key.to_owned())
        })
}

/// The function in `functions` that holds `line` most closely, the one that starts last, unless `line` is the line it starts on, which names it already.
fn innermost(functions: &[Named], line: usize) -> Option<&Named> {
    functions
        .iter()
        .rfind(|named| named.first <= line && line <= named.last)
        .filter(|named| named.first != line)
}

/// Cuts `line` to [`MAX_LINE_CHARS`] characters, marking the cut.
fn clip(line: &str) -> String {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((end, _)) => format!("{}… [line truncated]", &line[..end]),
        None => line.to_string(),
    }
}

/// Walks `target` and searches every file, returning the formatted result and the matches as data.
///
/// # Errors
///
/// Returns [`ToolError::InvalidArguments`] for a bad regex or glob.
fn search(
    sandbox: &Sandbox,
    target: &Path,
    args: &Args,
    limit: usize,
) -> Result<(String, Value), ToolError> {
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(args.case_insensitive.unwrap_or(false))
        .build(&args.pattern)
        .map_err(|e| ToolError::InvalidArguments(format!("invalid regex: {e}")))?;
    let mut walker = WalkBuilder::new(target);
    walker.require_git(false).sort_by_file_path(|a, b| a.cmp(b));
    if let Some(glob) = &args.glob {
        let overrides = OverrideBuilder::new(target)
            .add(glob)
            .and_then(|builder| builder.build())
            .map_err(|e| ToolError::InvalidArguments(format!("invalid glob: {e}")))?;
        walker.overrides(overrides);
    }
    let context_before = args.before.unwrap_or(0).min(MAX_CONTEXT);
    let context_after = args.after.unwrap_or(0).min(MAX_CONTEXT);
    let mut searcher = SearcherBuilder::new()
        .binary_detection(BinaryDetection::quit(0))
        .before_context(context_before)
        .after_context(context_after)
        .line_number(true)
        .build();
    let mut found = Vec::new();
    let mut matches = 0;
    let mut tags: Vec<(String, String)> = Vec::new();
    let mut files: Vec<(std::path::PathBuf, usize)> = Vec::new();
    for entry in walker.build().flatten() {
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = sandbox.display(entry.path());
        let before = found.len();
        let sink = Collector {
            path: path.clone(),
            found: &mut found,
            matches: &mut matches,
            limit,
            after: context_after as u64,
            cutoff: None,
        };
        let _ = searcher.search_path(&matcher, entry.path(), sink);
        if found.len() > before {
            files.push((entry.path().to_path_buf(), before));
            if let Ok(file_tag) = tag_file(entry.path()) {
                tags.push((path, file_tag));
            }
        }
        if matches >= limit {
            break;
        }
    }
    let truncated = matches >= limit;
    if matches <= NAMED_LIMIT {
        name_functions(&mut found, &files);
    }
    if matches == 0 {
        let data = json!({ "matches": [], "truncated": false, "found": 0, "shown": 0 });
        return Ok(("No matches found".to_string(), data));
    }
    let spaced = context_before + context_after > 0;
    let rendered: Vec<String> = found.iter().map(Match::shown).collect();
    let adjacent = |index: usize| {
        index > 0
            && found[index - 1].path == found[index].path
            && found[index - 1].line + 1 == found[index].line
    };
    let mut shown_count = found.len();
    let mut used = 0;
    let mut group = 0;
    for (index, line) in rendered.iter().enumerate() {
        if index == 0 || !spaced || !adjacent(index) {
            group = index;
        }
        used += line.len() + 4;
        if used > MAX_RESULT_BYTES && index > 0 {
            shown_count = if group == 0 { index } else { group };
            break;
        }
    }
    let cut = shown_count < found.len();
    let shown = &found[..shown_count];
    let shown_matches = shown.iter().filter(|found| !found.context).count();
    let mut text = String::new();
    let mut shown_files: Vec<&str> = Vec::new();
    for (index, entry) in shown.iter().enumerate() {
        if index > 0 {
            text.push('\n');
            if spaced && !adjacent(index) {
                text.push_str("--\n");
            }
        }
        text.push_str(&rendered[index]);
        if shown_files.last() != Some(&entry.path.as_str()) {
            shown_files.push(&entry.path);
        }
    }
    if cut {
        let at_least = if truncated { "at least " } else { "" };
        text.push_str(&format!(
            "\n[results cut at {MAX_RESULT_BYTES} bytes: showing {shown_matches} of {at_least}{matches} matches found; narrow the pattern, path or glob to see the rest]"
        ));
    } else if truncated {
        text.push_str(&format!(
            "\n[results truncated at {limit} matches; narrow the pattern, path or glob]"
        ));
    }
    text.push_str("\n[tags]");
    for (path, tag) in tags {
        if shown_files.contains(&path.as_str()) {
            text.push_str(&format!("\n{path}: {tag}"));
        }
    }
    let data = json!({
        "matches": shown.iter().filter(|found| !found.context).map(Match::value).collect::<Vec<_>>(),
        "truncated": truncated || cut,
        "found": matches,
        "shown": shown_matches,
    });
    Ok((text, data))
}

#[cfg(test)]
mod tests {
    use super::super::snapshot::tag;
    use super::*;
    use crate::testutil::scratch;

    /// Builds a `grep` tool rooted at the scratch directory `name`.
    fn tool(name: &str) -> (Grep, std::path::PathBuf) {
        let dir = scratch(name);
        (Grep::new(Sandbox::new(&dir).unwrap()), dir)
    }

    /// Matches come back as path:line:text and the glob filters files.
    #[tokio::test]
    async fn finds_matches_with_paths_and_lines() {
        let (tool, dir) = tool("grep-basic");
        std::fs::write(dir.join("a.rs"), "fn main() {}\nlet needle = 1;\n").unwrap();
        std::fs::write(dir.join("b.txt"), "needle here\n").unwrap();
        let all = tool.call(json!({ "pattern": "needle" })).await.unwrap();
        assert!(
            all.text
                .starts_with("a.rs:2:let needle = 1;\nb.txt:1:needle here\n[tags]\n")
        );
        assert!(all.text.contains(&format!(
            "a.rs: {}",
            tag(b"fn main() {}\nlet needle = 1;\n")
        )));
        assert!(
            all.text
                .contains(&format!("b.txt: {}", tag(b"needle here\n")))
        );
        let only_rs = tool
            .call(json!({ "pattern": "needle", "glob": "*.rs" }))
            .await
            .unwrap();
        assert!(
            only_rs
                .text
                .starts_with("a.rs:2:let needle = 1;\n[tags]\na.rs: ")
        );
        assert!(!only_rs.text.contains("b.txt"));
    }

    /// A match inside a named function of a code file says which, in the text and in the data, while the line a function starts on, a match outside any function and a match in a file that is not code say nothing; a long result names no functions.
    #[tokio::test]
    async fn matches_name_the_function_they_are_in() {
        let (tool, dir) = tool("grep-within");
        std::fs::write(
            dir.join("a.rs"),
            "const KEY: u32 = 1;\nfn outer() {\n    let key = KEY;\n    fn inner() {\n        let key = 2;\n    }\n}\n",
        )
        .unwrap();
        std::fs::write(dir.join("b.txt"), "key\n").unwrap();
        let out = tool
            .call(json!({ "pattern": "(?i)key|fn outer" }))
            .await
            .unwrap();
        assert!(out.text.starts_with(
            "a.rs:1:const KEY: u32 = 1;\na.rs:2:fn outer() {\na.rs:3 in outer:    let key = KEY;\na.rs:5 in inner:        let key = 2;\nb.txt:1:key\n[tags]"
        ));
        let matches = out.data.unwrap()["matches"].clone();
        assert_eq!(matches[2]["within"], "outer");
        assert!(matches[0].get("within").is_none());
        let many = "fn f() {\n".to_owned() + &"    let key = 1;\n".repeat(NAMED_LIMIT + 1) + "}\n";
        std::fs::write(dir.join("c.rs"), many).unwrap();
        let long = tool
            .call(json!({ "pattern": "key", "glob": "c.rs" }))
            .await
            .unwrap();
        assert!(!long.text.contains(" in f:"));
    }

    /// A match in a JSON or YAML file names the key it stands under, so that identical lines under different keys can be told apart.
    #[tokio::test]
    async fn names_the_key_a_data_line_is_under() {
        let (tool, dir) = tool("grep-key");
        std::fs::write(
            dir.join("m.json"),
            "{\n  \"zai\": {\n    \"glm\": {\"output\":1}\n  },\n  \"zai-plan\": {\n    \"glm\": {\"output\":1}\n  }\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("s.yaml"),
            "web:\n  replicas: 2\nworker:\n  replicas: 2\n",
        )
        .unwrap();
        let out = tool
            .call(json!({ "pattern": "glm|replicas" }))
            .await
            .unwrap();
        for line in [
            "m.json:3 in zai:",
            "m.json:6 in zai-plan:",
            "s.yaml:2 in web:",
            "s.yaml:4 in worker:",
        ] {
            assert!(out.text.contains(line), "{line}: {}", out.text);
        }
    }

    /// The result is capped at the limit and says so.
    #[tokio::test]
    async fn caps_results_at_the_limit() {
        let (tool, dir) = tool("grep-limit");
        std::fs::write(dir.join("many.txt"), "hit\n".repeat(50)).unwrap();
        let out = tool
            .call(json!({ "pattern": "hit", "limit": 5 }))
            .await
            .unwrap();
        assert_eq!(
            out.text
                .lines()
                .filter(|l| l.starts_with("many.txt:") && !l.starts_with("many.txt: "))
                .count(),
            5
        );
        assert!(out.text.contains("truncated at 5 matches"));
    }

    /// A result longer than the byte cap is cut at a match, says how many matches it shows of how many were found, and lists the tags of the files it shows only.
    #[tokio::test]
    async fn caps_results_at_the_byte_limit() {
        let (tool, dir) = tool("grep-bytes");
        let line = format!("hit {}\n", "x".repeat(190));
        std::fs::write(dir.join("a.txt"), line.repeat(200)).unwrap();
        std::fs::write(dir.join("b.txt"), line.repeat(5)).unwrap();
        let out = tool.call(json!({ "pattern": "hit" })).await.unwrap();
        assert!(out.text.len() < MAX_RESULT_BYTES + 1_000);
        assert!(out.text.contains(
            "of at least 100 matches found; narrow the pattern, path or glob to see the rest]"
        ));
        assert!(out.text.contains("[results cut at 20000 bytes: showing 9"));
        assert!(out.text.contains("\na.txt: "));
        assert!(!out.text.contains("\nb.txt: "));
        assert!(!out.text.contains("truncated at"));
    }

    /// The byte cut falls between groups of a match and its context, and the data lists the matches the text shows with how many were found and shown.
    #[tokio::test]
    async fn the_byte_cut_keeps_groups_whole_and_the_data_agrees() {
        let (tool, dir) = tool("grep-groups");
        let body: String = (1..=400)
            .map(|n| {
                let word = if n % 10 == 0 { "hit" } else { "pad" };
                format!("{word} {n} {}\n", "x".repeat(190))
            })
            .collect();
        std::fs::write(dir.join("a.txt"), body).unwrap();
        let out = tool
            .call(json!({ "pattern": "^hit", "before": 1, "after": 1 }))
            .await
            .unwrap();
        let (shown, note) = out.text.split_once("\n[results cut at").unwrap();
        let last = shown.lines().last().unwrap();
        let number: u64 = last.split('-').nth(1).unwrap().parse().unwrap();
        assert!(last.starts_with("a.txt-") && number % 10 == 1, "{last}");
        let data = out.data.unwrap();
        let listed = data["matches"].as_array().unwrap().len();
        assert_eq!(listed as u64, data["shown"].as_u64().unwrap());
        assert_eq!(data["found"], 40);
        assert!(note.contains(&format!("showing {listed} of 40 matches found")));
        assert_eq!(data["truncated"], true);
    }

    /// Files named in `.gitignore` and binary files are skipped.
    #[tokio::test]
    async fn skips_ignored_and_binary_files() {
        let (tool, dir) = tool("grep-ignore");
        std::fs::write(dir.join(".gitignore"), "secret.txt\n").unwrap();
        std::fs::write(dir.join("secret.txt"), "needle\n").unwrap();
        std::fs::write(dir.join("bin.dat"), b"needle\0\x01\x02").unwrap();
        std::fs::write(dir.join("ok.txt"), "needle\n").unwrap();
        let out = tool.call(json!({ "pattern": "needle" })).await.unwrap();
        assert!(out.text.starts_with("ok.txt:1:needle\n[tags]\nok.txt: "));
        assert!(!out.text.contains("secret") && !out.text.contains("bin.dat"));
    }

    /// No match, a bad regex and an escaping path are reported plainly.
    #[tokio::test]
    async fn reports_empty_invalid_and_escaping_searches() {
        let (tool, dir) = tool("grep-errors");
        std::fs::write(dir.join("a.txt"), "x\n").unwrap();
        let none = tool.call(json!({ "pattern": "zzz" })).await.unwrap();
        assert_eq!(none.text, "No matches found");
        let bad = tool.call(json!({ "pattern": "(" })).await;
        assert!(matches!(bad, Err(ToolError::InvalidArguments(_))));
        let escape = tool.call(json!({ "pattern": "x", "path": ".." })).await;
        assert!(matches!(escape, Err(ToolError::OutsidePath(_))));
    }

    /// Context lines come as path-line-text around the path:line:text matches, groups that are not adjacent are separated by `--`, the limit counts matches only, and the data lists matches only.
    #[tokio::test]
    async fn shows_context_around_matches() {
        let (tool, dir) = tool("grep-context");
        std::fs::write(dir.join("a.txt"), "1\nhit\n3\n4\n5\n6\nhit\n8\n").unwrap();
        let out = tool
            .call(json!({ "pattern": "hit", "before": 1, "after": 1 }))
            .await
            .unwrap();
        assert!(
            out.text.starts_with(
                "a.txt-1-1\na.txt:2:hit\na.txt-3-3\n--\na.txt-6-6\na.txt:7:hit\na.txt-8-8\n[tags]"
            ),
            "{}",
            out.text
        );
        assert_eq!(out.data.unwrap()["matches"].as_array().unwrap().len(), 2);
        let adjacent = tool
            .call(json!({ "pattern": "hit", "after": 4 }))
            .await
            .unwrap();
        assert!(
            adjacent.text.starts_with(
                "a.txt:2:hit\na.txt-3-3\na.txt-4-4\na.txt-5-5\na.txt-6-6\na.txt:7:hit"
            ),
            "{}",
            adjacent.text
        );
        let plain = tool.call(json!({ "pattern": "hit" })).await.unwrap();
        assert!(plain.text.starts_with("a.txt:2:hit\na.txt:7:hit\n[tags]"));
        let limited = tool
            .call(json!({ "pattern": "hit", "after": 1, "limit": 1 }))
            .await
            .unwrap();
        assert!(limited.text.contains("truncated at 1 matches"));
    }

    /// A glob with a leading slash matches only files directly under the searched directory, as a shell glob does.
    #[tokio::test]
    async fn anchored_glob_skips_nested_files() {
        let (tool, dir) = tool("grep-anchored");
        std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
        std::fs::write(dir.join("sub/a.txt"), "hit\n").unwrap();
        std::fs::write(dir.join("sub/deep/b.txt"), "hit\n").unwrap();
        std::fs::write(dir.join("sub/c.rs"), "hit\n").unwrap();
        let out = tool
            .call(json!({ "pattern": "hit", "path": "sub", "glob": "/*.txt" }))
            .await
            .unwrap();
        assert!(
            out.text.starts_with("sub/a.txt:1:hit\n[tags]"),
            "{}",
            out.text
        );
    }

    /// At the limit the last match still gets its trailing context, and neither a later match nor the context before it is recorded; the truncation is still reported.
    #[tokio::test]
    async fn limit_keeps_the_last_matchs_trailing_context() {
        let (tool, dir) = tool("grep-limit-context");
        std::fs::write(dir.join("a.txt"), "hit\nx\ny\nz\nw\nv\nu\nt\nhit\ns\n").unwrap();
        let out = tool
            .call(json!({ "pattern": "hit", "after": 2, "limit": 1 }))
            .await
            .unwrap();
        assert!(
            out.text
                .starts_with("a.txt:1:hit\na.txt-2-x\na.txt-3-y\n[results truncated at 1 matches"),
            "{}",
            out.text
        );
        assert_eq!(out.data.unwrap()["matches"].as_array().unwrap().len(), 1);
        let close = tool
            .call(json!({ "pattern": "hit|y", "after": 2, "limit": 1, "before": 3 }))
            .await
            .unwrap();
        assert!(
            close
                .text
                .starts_with("a.txt:1:hit\na.txt-2-x\na.txt-3-y\n[results truncated"),
            "{}",
            close.text
        );
    }

    /// Huge `before` and `after` values are clamped, not added up unclamped.
    #[tokio::test]
    async fn huge_context_values_do_not_overflow() {
        let (tool, dir) = tool("grep-huge-context");
        std::fs::write(dir.join("a.txt"), "hit\nx\n").unwrap();
        let out = tool
            .call(json!({ "pattern": "hit", "before": usize::MAX, "after": usize::MAX }))
            .await
            .unwrap();
        assert!(
            out.text.starts_with("a.txt:1:hit\na.txt-2-x\n"),
            "{}",
            out.text
        );
    }
}
