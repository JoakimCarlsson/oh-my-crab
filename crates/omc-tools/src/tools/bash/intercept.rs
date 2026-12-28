//! Steering the model from shell commands to the dedicated tool that does the same job better.
//!
//! A command is turned away when a dedicated tool gives exactly the same result: `cat`, `less` or `more` of a few text files, `head` or `tail` of a number of lines of one text file, `sed -n` printing a range of lines of one text file, `ls` of one directory with no option but `-a`, `-A` or `-1`, a `grep`, `egrep`, `fgrep` or `rg` search of files whose flags and pattern the `grep` tool reproduces, and `echo`, `printf` or a `cat` here-document whose text the shell does not expand, written over one file. Every word must be literal, every path must lie inside the working directory or the other places the tools may reach, every option must be one the dedicated tool reproduces, and the line must be that one command alone, or that one command after a single `cd` into a literal directory, with no other control operator and not sent to the background.
//!
//! A whole line is also turned away when any command in it edits a file the file tools manage through the shell, wherever it stands: `sed -i` or `perl -i` on such a file, `echo`, `printf` or a `cat` or `tee` fed by a here-document writing or appending to one, and `python`, `node`, `ruby`, `perl` and the like running inline code that writes files. Such edits skip the snapshot checks of `edit` and show no change, so they are sent to `write`, `edit` or `ast_edit`.
//!
//! Anything else runs. Searches with other flags, `find` by name and `ls -R` run too, since the dedicated tools differ from them in what they see, and such a command, like a command that would be turned away when it stands inside a pipeline or a list, runs with a one-line tip naming the tool. Tips come only from the first command of each pipeline.

use std::io::{BufRead as _, Read as _};

use serde_json::{Value, json};

use super::super::read::{MAX_BYTES, MAX_LINE_CHARS, MAX_LINES, hides_entries};
use super::shell::{self, CommandLine, Simple, Word, program_name};
use crate::Sandbox;

/// Most files a `cat`, `less` or `more` may name and still be turned away, one `read` per file.
const MAX_FILES: usize = 4;

/// Most commands, not counting a leading `cd`, a line may hold and still be turned away as a batch of lookups.
const MAX_BATCH: usize = 8;

/// Most lines of context the `grep` tool shows before or after a match.
const MAX_CONTEXT: usize = 100;

/// Most matches the `grep` tool returns.
const MAX_LIMIT: usize = 500;

/// Lines `head` and `tail` show when given no count.
const DEFAULT_LINES: &str = "10";

/// Bytes from the start of a file looked at for a NUL byte, which marks it as binary rather than text.
const TEXT_PROBE_BYTES: u64 = 8 * 1024;

/// Most bytes of a file looked at to tell whether `read` gives the text a command prints.
const SCAN_BYTES: u64 = 4 * 1024 * 1024;

/// Bytes `read` adds to a line: its number, a tab and the newline, with some to spare.
const LINE_OVERHEAD: usize = 8;

/// The lines of a file a `read` is asked for.
#[derive(Clone, Copy)]
enum Window {
    /// From this line, counted from one, to this one, or to the end of the file when there is none.
    Between(u64, Option<u64>),
    /// The last this many lines.
    Last(u64),
}

/// The tip for a search of file contents.
const GREP_TIP: &str = "[tip: the `grep` tool searches file contents too, skipping ignored and binary files, and gives the snapshot tags `edit` needs]";

/// The tip for finding or listing files by name.
const GLOB_TIP: &str = "[tip: the `glob` tool finds files by name, skipping ignored files and listing the newest first]";

/// The tip for printing a range of lines of a file with `sed -n`.
const RANGE_TIP: &str = "[tip: the `read` tool shows a range of lines, as `{\"path\":\"file:10-20\"}`, and gives the snapshot tag `edit` needs]";

/// Directory names the `grep` tool skips, so that a shell search under one sees files it does not.
const SKIPPED_DIRECTORIES: &[&str] = &["node_modules", "target", "build", "dist"];

/// Programs that run code given inline, with `-c` or `-e` or fed on standard input.
const INTERPRETERS: &[&str] = &[
    "python", "python2", "python3", "pypy", "pypy3", "node", "nodejs", "bun", "deno", "ruby",
    "perl", "php", "lua",
];

/// Calls whose presence in inline code means it writes a file, beside `open(` together with `.write(`.
const WRITE_CALLS: &[&str] = &[
    ".write_text(",
    ".write_bytes(",
    "writeFileSync(",
    "writeFile(",
    "appendFileSync(",
    "File.write(",
    "file_put_contents(",
    "Bun.write(",
    "Deno.writeTextFile(",
    "fileinput.input(",
];

/// What to do with a command line.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Run it as it is.
    Run,
    /// Run it, and add this tip to its result.
    Hint(String),
    /// Do not run it; tell the model this instead.
    Refuse(String),
}

/// A dedicated tool that does exactly what a command does.
struct Redirection {
    /// The tool's name.
    tool: &'static str,
    /// Why the tool is the better choice, as a sentence.
    reason: &'static str,
    /// What to call instead, as a sentence.
    advice: String,
    /// The calls of the tool that give the result, one per file or directory the command names, as ready-to-send arguments; none for a write.
    calls: Vec<Value>,
    /// Whether the command only counts lines, which is cheap and exact in the shell, so that it is turned away as part of a batch but never alone.
    counting: bool,
}

/// Building a redirection.
impl Redirection {
    /// A redirection to `tool`, for `reason`, that does what the command does with `calls`, the advice naming each of them.
    fn calling(tool: &'static str, reason: &'static str, calls: Vec<Value>) -> Self {
        Self {
            tool,
            reason,
            advice: advise(tool, &calls),
            calls,
            counting: false,
        }
    }
}

/// The first command of `line` that writes a file inside `sandbox` through the shell: how it does, and the `write` call that does the same when there is one. Relative paths are taken from the directory a `cd` on the line moved to; once the line moves somewhere that cannot be told or lies outside, the commands after it are let run.
fn shell_edit(line: &CommandLine, sandbox: &Sandbox) -> Option<(String, String)> {
    let mut directory = None;
    for pipeline in &line.pipelines {
        if let Some(moved) = moved_to(pipeline) {
            directory = match (directory, moved) {
                (None, Some(moved)) => Some(moved),
                _ => return None,
            };
            continue;
        }
        let paths = Paths::starting_in(sandbox, directory)?;
        let found = pipeline
            .stages
            .iter()
            .find_map(|simple| scripted_edit(simple, &paths).map(|how| (how, simple)));
        if let Some((how, simple)) = found {
            let named = equivalent(simple, &paths, None)
                .filter(|redirection| redirection.tool == "write")
                .map_or_else(String::new, |redirection| {
                    format!(" {}", redirection.advice)
                });
            return Some((how, named));
        }
    }
    None
}

/// Decides whether `command` runs, runs with a tip, or is turned away in favour of a dedicated tool working inside `sandbox`.
pub(super) fn check(command: &str, sandbox: &Sandbox) -> Verdict {
    let line = shell::parse(command);
    if let Some(message) = refused_lookups(&line, sandbox) {
        return Verdict::Refuse(message);
    }
    if let Some((how, named)) = shell_edit(&line, sandbox) {
        return Verdict::Refuse(format!(
            "Not run, nothing on this line ran: it writes a file the file tools manage through the shell ({how}), which skips the snapshot checks and shows no change. Every shell way of writing a file is refused the same way (`sed -i`, `perl -i`, `echo`, `printf`, `cat` or `tee` with `>` or `>>`, here-documents, inline `python`, `node` or `ruby` code that writes), so retrying in another shell form fails too. Call `write` for a new file or a whole rewrite (scratch files included), `edit` for a change to an existing file (read it first for its tag), `ast_edit` for the same change at many sites.{named} A program that generates a file may still write it, such as `cargo run > out.txt`."
        ));
    }
    if line.unusual {
        return Verdict::Run;
    }
    line.pipelines
        .iter()
        .filter_map(|pipeline| pipeline.stages.first())
        .find_map(|first| tip(first, sandbox))
        .map_or(Verdict::Run, Verdict::Hint)
}

/// The in-place editor, `sed` or `perl`, that `words` run on files inside the working directory, as the program or as the command of a wrapper such as `xargs` or `find -exec`; nothing when there is none, or when it is given only files outside the working directory.
fn in_place_editor<'a>(words: &'a [Word], paths: &Paths) -> Option<&'a str> {
    words.iter().enumerate().find_map(|(at, word)| {
        let editor = program_name(word);
        let operands: Vec<&Word> = words[at + 1..]
            .iter()
            .take_while(|word| !matches!(word.text.as_str(), ";" | "+" | "{}"))
            .collect();
        let options: Vec<&str> = operands.iter().map(|word| word.text.as_str()).collect();
        let in_place = match editor {
            "sed" => edits_in_place(&options),
            "perl" => options
                .iter()
                .any(|word| short_options(word).is_some_and(|letters| letters.contains('i'))),
            _ => false,
        };
        if !in_place {
            return None;
        }
        let inside_file = operands.iter().any(|word| {
            paths
                .inside(&word.text)
                .is_some_and(|resolved| resolved.is_file() || (!word.literal && !resolved.is_dir()))
        });
        let outside = operands.iter().any(|word| {
            let pathlike = word.text.starts_with(['/', '~']) || word.text.starts_with("..");
            pathlike && paths.inside(&word.text).is_none()
        });
        (inside_file || !outside).then_some(editor)
    })
}

/// How `simple` edits a file inside the working directory through the shell, in a few words, when it does: an in-place `sed` or `perl`, also run by `xargs` or `find -exec`, text written into a file by `echo`, `printf` or a here-document, or inline interpreter code that writes files.
fn scripted_edit(simple: &Simple, paths: &Paths) -> Option<String> {
    if let Some(editor) = in_place_editor(simple.invocation(), paths) {
        return Some(format!("`{editor} -i`"));
    }
    let (program, words) = simple.invocation().split_first()?;
    let arguments: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
    let program = program_name(program);
    let here_doc = simple
        .redirects
        .iter()
        .any(|redirect| redirect.is_here_doc() || redirect.operator.ends_with("<<<"));
    let writes_text = match program {
        "echo" | "printf" => true,
        "cat" => here_doc && arguments.iter().all(|word| word.starts_with('-')),
        "tee" => here_doc,
        _ => false,
    };
    let into_file = simple.redirects.iter().any(|redirect| {
        redirect.writes_stdout()
            && redirect
                .target
                .as_ref()
                .is_some_and(|target| paths.file_inside(&target.text))
    });
    let tee_file = program == "tee"
        && arguments
            .iter()
            .any(|word| !word.starts_with('-') && paths.file_inside(word));
    if writes_text && (into_file || tee_file) {
        return Some(format!("`{program}` writing into a file"));
    }
    let interpreter = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    if INTERPRETERS.contains(&program) || INTERPRETERS.contains(&interpreter) {
        let inline = arguments
            .iter()
            .zip(arguments.iter().skip(1))
            .filter(|(flag, _)| matches!(**flag, "-c" | "-e" | "-E" | "--eval" | "-r"))
            .map(|(_, code)| *code);
        let fed = simple
            .redirects
            .iter()
            .filter(|redirect| !redirect.writes_stdout())
            .filter_map(|redirect| {
                redirect.body.as_deref().or_else(|| {
                    redirect
                        .operator
                        .ends_with("<<<")
                        .then(|| redirect.target.as_ref().map(|target| target.text.as_str()))
                        .flatten()
                })
            });
        if inline.chain(fed).any(writes_files) {
            return Some(format!("inline `{program}` code that writes files"));
        }
    }
    None
}

/// The letters of `word` when it is a cluster of short options, such as `-pi`, and not a long option.
fn short_options(word: &str) -> Option<&str> {
    word.strip_prefix('-').filter(|rest| !rest.starts_with('-'))
}

/// Whether inline `code` writes files: it calls one of [`WRITE_CALLS`], or opens a file and writes to it.
fn writes_files(code: &str) -> bool {
    WRITE_CALLS.iter().any(|call| code.contains(call))
        || (code.contains("open(") && code.contains(".write("))
}

/// The one command of `pipeline`, when it is a single command not sent to the background.
fn alone(pipeline: &shell::Pipeline) -> Option<&Simple> {
    match pipeline.stages.as_slice() {
        [simple] if !pipeline.background => Some(simple),
        _ => None,
    }
}

/// The directory `pipeline` moves to, when it is nothing but `cd` with one literal directory.
fn changed_directory(pipeline: &shell::Pipeline) -> Option<&str> {
    let simple = alone(pipeline)?;
    let [cd, directory] = simple.words.as_slice() else {
        return None;
    };
    (cd.text == "cd" && directory.literal && simple.redirects.is_empty())
        .then_some(directory.text.as_str())
}

/// Where `pipeline` moves the shell to, when it is nothing but `cd` or `pushd`: the directory when it is one literal word, and nothing inside when it cannot be told, so that the files the rest of the line names are not taken for files of the working directory.
fn moved_to(pipeline: &shell::Pipeline) -> Option<Option<&str>> {
    let simple = alone(pipeline)?;
    let (program, arguments) = simple.words.split_first()?;
    if !matches!(program.text.as_str(), "cd" | "pushd") {
        return None;
    }
    Some(match arguments {
        [directory] if program.text == "cd" && directory.literal && simple.redirects.is_empty() => {
            Some(directory.text.as_str())
        }
        _ => None,
    })
}

/// Whether `pipeline` is an `echo` of literal words with no redirection, which only marks a place in the output and is let pass between lookups.
fn is_marker(pipeline: &shell::Pipeline) -> bool {
    alone(pipeline).is_some_and(|simple| {
        simple.redirects.is_empty()
            && simple.words.iter().all(|word| word.literal)
            && simple.words.first().is_some_and(|word| word.text == "echo")
    })
}

/// Whether `redirect` only silences or merges the error stream, which the dedicated tools have no use for: `2>/dev/null` and `2>&1`.
fn ignorable(redirect: &shell::Redirect) -> bool {
    let target = redirect.target.as_ref().map(|target| target.text.as_str());
    matches!(
        (redirect.operator.as_str(), target),
        ("2>", Some("/dev/null")) | ("2>&", Some("1")) | ("2>&1", None)
    )
}

/// The number of lines a `head` stage `simple` keeps, when it is a plain `head`, `head -N`, `head -n N` or `head -nN` of its input with a positive count.
fn head_count(simple: &Simple) -> Option<usize> {
    if !simple.redirects.is_empty() || !simple.words.iter().all(|word| word.literal) {
        return None;
    }
    let (program, arguments) = simple.words.split_first()?;
    if program.text != "head" {
        return None;
    }
    let mut words = arguments.iter().map(|word| word.text.as_str());
    let count = match (words.next(), words.next(), words.next()) {
        (None, ..) => DEFAULT_LINES,
        (Some("-n"), Some(count), None) => count,
        (Some(flag), None, ..) => flag.strip_prefix("-n").or_else(|| flag.strip_prefix('-'))?,
        _ => return None,
    };
    if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    count.parse().ok().filter(|count| *count > 0)
}

/// The dedicated tool that does what `pipeline` does: one command, with `2>/dev/null` or `2>&1` ignored, and at most a trailing `head` stage the tool's own limit stands in for.
fn lookup(pipeline: &shell::Pipeline, paths: &Paths) -> Option<Redirection> {
    if pipeline.background {
        return None;
    }
    match pipeline.stages.as_slice() {
        [simple] => equivalent(simple, paths, None),
        [simple, filter] => equivalent(simple, paths, Some(head_count(filter)?)),
        _ => None,
    }
}

/// The refusal for `line` when, after at most one leading `cd` into a literal directory, every command on it, up to [`MAX_BATCH`], is a lookup the dedicated tools do or an `echo` marking the output; nothing when any command is something else, so that the whole line runs.
fn refused_lookups(line: &CommandLine, sandbox: &Sandbox) -> Option<String> {
    let pipelines = line.pipelines.as_slice();
    let operators = line
        .operators
        .iter()
        .all(|operator| matches!(*operator, ";" | "&&"));
    if line.unusual || !operators || line.operators.len() >= pipelines.len() {
        return None;
    }
    let (directory, commands) = pipelines
        .split_first()
        .and_then(|(first, rest)| Some((changed_directory(first)?, rest)))
        .map_or((None, pipelines), |(directory, rest)| {
            (Some(directory), rest)
        });
    if commands.is_empty() || commands.len() > MAX_BATCH {
        return None;
    }
    let paths = Paths::starting_in(sandbox, directory)?;
    let mut redirections = Vec::new();
    for pipeline in commands {
        if !is_marker(pipeline) {
            redirections.push(lookup(pipeline, &paths)?);
        }
    }
    let markers = commands.len() - redirections.len();
    match redirections.as_slice() {
        [] => None,
        _ if redirections.iter().all(|redirection| redirection.counting) => None,
        [only] if markers == 0 => Some(format!(
            "Not run: {} {}{} Anything the tool does differently, such as other options, pipelines or commands sent to the background, still runs with bash.",
            only.reason,
            only.advice,
            together(only.calls.len())
        )),
        _ if redirections
            .iter()
            .any(|redirection| redirection.tool == "write") =>
        {
            None
        }
        _ => Some(batch_message(&redirections)),
    }
}

/// The sentence telling the model to send `count` calls in one reply, or nothing when there is one.
fn together(count: usize) -> String {
    match count {
        0 | 1 => String::new(),
        count => format!(
            " Send all {count} calls together in ONE reply: lookups run concurrently, and each result carries the snapshot tag `edit` needs. Further lookups through `bash` are refused the same way; send them as `read`/`grep` calls too."
        ),
    }
}

/// The refusal for a line of several lookups: the call that does each, in order, and the instruction to send them all in one reply.
fn batch_message(redirections: &[Redirection]) -> String {
    let calls: Vec<String> = redirections
        .iter()
        .flat_map(|redirection| {
            redirection
                .calls
                .iter()
                .map(move |call| format!("`{}` with {call}", redirection.tool))
        })
        .collect();
    let together = together(calls.len());
    format!(
        "Not run: every command on this line only reads files, and the file tools do the same. Call {} instead.{together} Anything the tools do differently, such as other options or a real program on the line, still runs with bash.",
        calls.join(", and ")
    )
}

/// The one-line tip for `simple`, the first command of a pipeline, when a dedicated tool does the same job or a similar one; the program is found past assignments and wrappers such as `sudo`. Searches and plain listings that are not turned away get no tip of their own naming a call, only the general ones.
fn tip(simple: &Simple, sandbox: &Sandbox) -> Option<String> {
    let (program, arguments) = simple.invocation().split_first()?;
    let name = program_name(program);
    let arguments: Vec<&str> = arguments.iter().map(|word| word.text.as_str()).collect();
    let tip = match name {
        "grep" | "egrep" | "fgrep" | "rg" if !reads_stdin_redirect(simple) => GREP_TIP,
        "find" if finds_by_name(&arguments) => GLOB_TIP,
        "ls" if lists_recursively(&arguments) => GLOB_TIP,
        "grep" | "egrep" | "fgrep" | "rg" | "ls" => return None,
        _ => {
            let redirection = equivalent(simple, &Paths::new(sandbox), None)?;
            if redirection.counting {
                return None;
            }
            return Some(if name == "sed" {
                RANGE_TIP.to_owned()
            } else {
                format!(
                    "[tip: the `{}` tool does what `{}` did here, without the shell]",
                    redirection.tool, simple.words[0].text
                )
            });
        }
    };
    Some(tip.to_owned())
}

/// Whether `simple` reads its standard input from a redirection, so that it searches what it is fed rather than files.
fn reads_stdin_redirect(simple: &Simple) -> bool {
    simple.redirects.iter().any(|redirect| {
        matches!(
            redirect.operator.as_str(),
            "<" | "0<" | "<<" | "<<-" | "<<<" | "0<<" | "0<<-" | "0<<<"
        )
    })
}

/// Whether a `find` with `arguments` matches files by name or path.
fn finds_by_name(arguments: &[&str]) -> bool {
    arguments
        .iter()
        .any(|word| matches!(*word, "-name" | "-iname" | "-path" | "-ipath"))
}

/// Whether an `ls` with `arguments` lists directories recursively.
fn lists_recursively(arguments: &[&str]) -> bool {
    arguments.iter().any(|word| {
        *word == "--recursive"
            || (word.starts_with('-') && !word.starts_with("--") && word.contains('R'))
    })
}

/// Whether a `sed` with `arguments` edits its files in place: `-i`, a cluster of short options holding it such as `-Ei`, or `--in-place`.
fn edits_in_place(arguments: &[&str]) -> bool {
    arguments.iter().any(|word| {
        word.starts_with("--in-place")
            || short_options(word).is_some_and(|options| options.contains('i'))
    })
}

/// The dedicated tool that gives exactly what `simple` gives, when there is one; `head` is the line count of a `head` stage that follows it in a pipeline, which only `cat`, `less`, `more`, `sed -n` and the searches can have the tool honour. One word may be a shell glob, but only in a search.
fn equivalent(simple: &Simple, paths: &Paths, head: Option<usize>) -> Option<Redirection> {
    let (program, arguments) = simple.words.split_first()?;
    let program = program_name(program);
    let searching = matches!(program, "grep" | "egrep" | "fgrep" | "rg");
    let mut unexpanded = simple.words.iter().filter(|word| !word.literal);
    let glob = unexpanded.next();
    let targets_literal = simple
        .redirects
        .iter()
        .all(|redirect| redirect.target.as_ref().is_none_or(|target| target.literal));
    if unexpanded.next().is_some() || (glob.is_some() && !searching) || !targets_literal {
        return None;
    }
    let arguments: Vec<&str> = arguments.iter().map(|word| word.text.as_str()).collect();
    if !simple.redirects.iter().all(ignorable) {
        return match program {
            "echo" | "printf" | "cat" if head.is_none() => {
                written(simple, program, &arguments, paths)
            }
            _ => None,
        };
    }
    match program {
        "cat" | "less" | "more" => shown(program, &arguments, paths, head),
        "head" | "tail" if head.is_none() => sliced(program, &arguments, paths),
        "sed" => ranged(&arguments, paths, head),
        "ls" => listed(&arguments, paths, head),
        "wc" if head.is_none() => counted(&arguments, paths),
        _ if searching => searched(
            program,
            &arguments,
            glob.map(|word| word.text.as_str()),
            paths,
            head,
        ),
        _ => None,
    }
}

/// Checks paths against the working directory the dedicated tools are confined to, as seen from the directory a leading `cd` moved to, when there is one.
struct Paths<'a> {
    /// The sandbox the tools are confined to.
    sandbox: &'a Sandbox,
    /// The directory, relative to the working directory or absolute, that relative paths start from; the working directory when none.
    directory: Option<&'a str>,
}

/// Building and resolving the paths of a command.
impl<'a> Paths<'a> {
    /// Paths that start from the working directory.
    fn new(sandbox: &'a Sandbox) -> Self {
        Self {
            sandbox,
            directory: None,
        }
    }

    /// Paths that start from `directory`, when there is one; nothing when it is not a literal-looking directory inside the sandbox.
    fn starting_in(sandbox: &'a Sandbox, directory: Option<&'a str>) -> Option<Self> {
        let paths = Self::new(sandbox);
        if let Some(directory) = directory
            && (directory.is_empty()
                || directory.starts_with(['-', '~'])
                || !paths.inside(directory)?.is_dir())
        {
            return None;
        }
        Some(Self { sandbox, directory })
    }

    /// `path` as seen from the working directory: unchanged for an absolute path or when no directory was entered, else under that directory.
    fn joined<'p>(&self, path: &'p str) -> std::borrow::Cow<'p, str> {
        match self.directory {
            Some(directory) if !path.starts_with('/') => {
                std::borrow::Cow::Owned(format!("{directory}/{path}"))
            }
            _ => std::borrow::Cow::Borrowed(path),
        }
    }

    /// The path to give a tool for `path`: as written when no directory was entered, else relative to the working directory, or absolute when it lies outside it.
    fn name(&self, path: &str) -> String {
        let Some(resolved) = self.directory.and(self.inside(path)) else {
            return path.to_owned();
        };
        let shown = self.sandbox.display(&resolved);
        if shown.is_empty() {
            ".".to_owned()
        } else {
            shown
        }
    }

    /// Whether `path` names a regular text file the `grep` tool searches: a file whose first bytes hold no NUL byte.
    fn text_file(&self, path: &str) -> bool {
        if path.starts_with(['-', '~']) {
            return false;
        }
        let Ok(resolved) = self.sandbox.resolve_readable(&self.joined(path)) else {
            return false;
        };
        if !resolved.is_file() {
            return false;
        }
        let Ok(file) = std::fs::File::open(&resolved) else {
            return false;
        };
        let mut start = Vec::new();
        file.take(TEXT_PROBE_BYTES).read_to_end(&mut start).is_ok() && !start.contains(&0)
    }

    /// Whether `read` of `path` for `window` returns the very lines `cat`, `head`, `tail` or `sed -n` print: the path is a regular file, every line from the first one wanted to the last is UTF-8 without NUL bytes and no longer than `read` keeps, the lines fit one result, and the file is looked at in one pass over at most [`SCAN_BYTES`] bytes.
    fn reads(&self, path: &str, window: Window) -> bool {
        if path.starts_with(['-', '~']) {
            return false;
        }
        let Ok(resolved) = self.sandbox.resolve_readable(&self.joined(path)) else {
            return false;
        };
        if !resolved.is_file() {
            return false;
        }
        let Ok(file) = std::fs::File::open(&resolved) else {
            return false;
        };
        let mut reader = std::io::BufReader::new(file.take(SCAN_BYTES));
        let mut line = Vec::new();
        let mut kept = std::collections::VecDeque::new();
        let (mut number, mut scanned, mut shown, mut cost) = (0u64, 0u64, 0usize, 0usize);
        loop {
            line.clear();
            let Ok(read) = reader.read_until(b'\n', &mut line) else {
                return false;
            };
            if read == 0 {
                return scanned < SCAN_BYTES && shown > 0;
            }
            number += 1;
            scanned += read as u64;
            if line.contains(&0) {
                return false;
            }
            match window {
                Window::Between(_, Some(to)) if number > to => return true,
                Window::Between(from, _) if number < from => continue,
                _ => {}
            }
            let Ok(text) = std::str::from_utf8(&line) else {
                return false;
            };
            let text = text.trim_end_matches(['\n', '\r']);
            if text.len() > MAX_LINE_CHARS && text.chars().nth(MAX_LINE_CHARS).is_some() {
                return false;
            }
            shown += 1;
            cost += read + LINE_OVERHEAD;
            if let Window::Last(count) = window {
                kept.push_back(read + LINE_OVERHEAD);
                if kept.len() as u64 > count {
                    cost -= kept.pop_front().unwrap_or_default();
                    shown -= 1;
                }
            }
            if shown > MAX_LINES || cost >= MAX_BYTES {
                return false;
            }
        }
    }

    /// Whether the regular file `path` is not empty and its last byte is a newline, so that `wc -l` counts every line `read` numbers.
    fn ends_with_newline(&self, path: &str) -> bool {
        use std::io::{Seek as _, SeekFrom};
        let Ok(resolved) = self.sandbox.resolve_readable(&self.joined(path)) else {
            return false;
        };
        let Ok(mut file) = std::fs::File::open(&resolved) else {
            return false;
        };
        let mut last = [0u8];
        file.seek(SeekFrom::End(-1)).is_ok()
            && file.read_exact(&mut last).is_ok()
            && last[0] == b'\n'
    }

    /// Where `path` lies inside the working directory, when it does.
    fn inside(&self, path: &str) -> Option<std::path::PathBuf> {
        (!path.starts_with('-'))
            .then(|| self.sandbox.resolve(&self.joined(path)).ok())
            .flatten()
    }

    /// Whether `path` names a file, existing or not, inside the working directory: not a directory and not a device under `/dev/`.
    fn file_inside(&self, path: &str) -> bool {
        !path.starts_with("/dev/") && self.inside(path).is_some_and(|resolved| !resolved.is_dir())
    }

    /// Where `path`, an existing file or directory the `grep` tool would search, lies; nothing when it is missing, outside the sandbox, or under a hidden or build directory the tool skips.
    fn searchable(&self, path: &str) -> Option<std::path::PathBuf> {
        if path.starts_with('~') {
            return None;
        }
        let resolved = self.inside(path).filter(|resolved| resolved.exists())?;
        let shown = self.sandbox.display(&resolved);
        let skipped = std::path::Path::new(&shown).components().any(|part| {
            let name = part.as_os_str().to_str().unwrap_or_default();
            SKIPPED_DIRECTORIES.contains(&name) || (name.starts_with('.') && name.len() > 1)
        });
        (!skipped).then_some(resolved)
    }
}

/// A sentence telling the model to call `tool` once with each of `calls`.
fn advise(tool: &str, calls: &[Value]) -> String {
    let calls: Vec<String> = calls.iter().map(Value::to_string).collect();
    format!(
        "Call `{tool}` with {} instead.",
        calls.join(", and again with ")
    )
}

/// `cat`, with `-n` at most, or `less` or `more`, with no option, named `program`, of one to [`MAX_FILES`] text files, which `read` shows whole when asked for every line, or, when a `head` of `head` lines follows, of one file, its first `head` lines; nothing when `read` would not give the same text.
fn shown(
    program: &str,
    arguments: &[&str],
    paths: &Paths,
    head: Option<usize>,
) -> Option<Redirection> {
    let cat = program == "cat";
    let files: Vec<&str> = arguments
        .iter()
        .copied()
        .filter(|word| !(cat && *word == "-n"))
        .collect();
    let to = head.map(|count| count as u64);
    let readable = !files.is_empty()
        && files.len() <= MAX_FILES
        && (head.is_none() || files.len() == 1)
        && files
            .iter()
            .all(|file| paths.reads(file, Window::Between(1, to)));
    let reason = if cat {
        "`cat` on a text file is what the `read` tool is for: it numbers the lines and gives the snapshot tag `edit` needs."
    } else {
        "a pager on a text file is what the `read` tool is for: it numbers the lines and gives the snapshot tag `edit` needs."
    };
    readable.then(|| {
        Redirection::calling(
            "read",
            reason,
            files
                .iter()
                .map(|file| json!({ "path": format!("{}:{}", paths.name(file), span(1, to)) }))
                .collect(),
        )
    })
}

/// The file and the line count of a `head` or `tail` with `arguments`, read in any order, when they hold one file and no option but a line count.
fn head_or_tail_operands<'a>(arguments: &[&'a str]) -> Option<(&'a str, &'a str)> {
    let mut count = None;
    let mut file = None;
    let mut options_ended = false;
    let mut words = arguments.iter().copied();
    while let Some(word) = words.next() {
        if options_ended || !word.starts_with('-') || word == "-" {
            if file.replace(word).is_some() {
                return None;
            }
            continue;
        }
        let value = match word {
            "--" => {
                options_ended = true;
                continue;
            }
            "-n" | "--lines" => words.next()?,
            _ if word.starts_with("--lines=") => &word["--lines=".len()..],
            _ if word.starts_with("--") => return None,
            _ if word.starts_with("-n") => &word["-n".len()..],
            _ if word[1..].bytes().all(|byte| byte.is_ascii_digit()) => &word[1..],
            _ => return None,
        };
        if count.replace(value).is_some() {
            return None;
        }
    }
    Some((file?, count.unwrap_or(DEFAULT_LINES)))
}

/// `head` or `tail`, named `program`, of a number of lines of one text file, which `read` does with a line range; nothing when `read` of that range would not give the same text.
fn sliced(program: &str, arguments: &[&str], paths: &Paths) -> Option<Redirection> {
    let (file, count) = head_or_tail_operands(arguments)?;
    let lines = |text: &str| {
        text.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| text.parse::<u64>().ok())
            .flatten()
            .filter(|lines| *lines > 0)
    };
    let (range, window) = match (program, count.strip_prefix('+')) {
        ("tail", Some(from)) => {
            let from = lines(from)?;
            (format!("{from}-"), Window::Between(from, None))
        }
        ("tail", None) => {
            let last = lines(count)?;
            (format!("-{last}"), Window::Last(last))
        }
        ("head", None) => {
            let first = lines(count)?;
            (format!("1-{first}"), Window::Between(1, Some(first)))
        }
        _ => return None,
    };
    if !paths.reads(file, window) {
        return None;
    }
    Some(Redirection::calling(
        "read",
        "`head` and `tail` on a text file are what the `read` tool is for: give it a line range.",
        vec![json!({ "path": format!("{}:{range}", paths.name(file)) })],
    ))
}

/// `echo`, `printf` or a `cat` here-document, named `program`, whose text the shell passes on as written, sent over one file inside the working directory, which `write` does.
fn written(
    simple: &Simple,
    program: &str,
    arguments: &[&str],
    paths: &Paths,
) -> Option<Redirection> {
    let (outputs, inputs): (Vec<_>, Vec<_>) = simple
        .redirects
        .iter()
        .partition(|redirect| redirect.writes_stdout());
    let [output] = outputs.as_slice() else {
        return None;
    };
    if output.appends() {
        return None;
    }
    let here_doc = match inputs.as_slice() {
        [] => None,
        [input] if input.is_here_doc() => Some(input),
        _ => return None,
    };
    let fed_by_here_doc = program == "cat"
        && arguments.is_empty()
        && here_doc.is_some_and(|input| input.here_doc_verbatim());
    let printed = program != "cat" && here_doc.is_none();
    let target = output.target.as_ref()?.text.as_str();
    let inside = paths
        .inside(target)
        .is_some_and(|resolved| !resolved.is_dir());
    if !(fed_by_here_doc || printed) || !inside || target.starts_with("/dev/") {
        return None;
    }
    let plain_echo = program == "echo"
        && arguments
            .first()
            .is_none_or(|first| !first.starts_with('-'));
    let target = paths.name(target);
    let call = if plain_echo {
        json!({ "path": target, "content": format!("{}\n", arguments.join(" ")) })
    } else {
        json!({ "path": target, "content": "…" })
    };
    Some(Redirection {
        tool: "write",
        reason: "writing a file through the shell is what the `write` tool is for: it shows the change and keeps quoting out of the way.",
        advice: format!("Call `write` with {call} instead, the whole text as `content`."),
        calls: Vec::new(),
        counting: false,
    })
}

/// A `read` range from line `from` to line `to`, or to the end of the file when there is none: `5`, `10-20` or `3-`.
fn span(from: u64, to: Option<u64>) -> String {
    match to {
        Some(to) if to == from => from.to_string(),
        Some(to) => format!("{from}-{to}"),
        None => format!("{from}-"),
    }
}

/// Where the lines a `sed -n` script prints end.
#[derive(Clone, Copy)]
enum Last {
    /// At the first line, so that the script prints one line.
    Same,
    /// At this line.
    At(u64),
    /// At the end of the file.
    End,
}

/// The first line and the end of the lines a `sed -n` script such as `5p`, `10,20p`, `3,$p` or `5,+3p` prints; nothing for any other script, a range that runs backwards, or one that starts at line 0.
fn parse_range(script: &str) -> Option<(u64, Last)> {
    let number = |text: &str| {
        text.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| text.parse::<u64>().ok())
            .flatten()
    };
    let body = script.strip_suffix('p')?;
    let Some((from, to)) = body.split_once(',') else {
        return number(body)
            .filter(|line| *line > 0)
            .map(|line| (line, Last::Same));
    };
    let from = number(from).filter(|line| *line > 0)?;
    let last = if to == "$" {
        Last::End
    } else if let Some(count) = to.strip_prefix('+') {
        match number(count)? {
            0 => Last::Same,
            count => Last::At(from.checked_add(count)?),
        }
    } else {
        match number(to)? {
            to if to < from => return None,
            to if to == from => Last::Same,
            to => Last::At(to),
        }
    };
    Some((from, last))
}

/// The first line and the last line, when there is one, of the lines a `sed -n` script prints, cut to the first `head` lines when a `head` follows; nothing when the script is not a plain range.
fn line_range(script: &str, head: Option<usize>) -> Option<(u64, Option<u64>)> {
    let (from, last) = parse_range(script)?;
    let to = match last {
        Last::Same => Some(from),
        Last::At(to) => Some(to),
        Last::End => None,
    };
    let cap = head.map(|count| from.saturating_add(count as u64 - 1));
    let to = match (to, cap) {
        (Some(to), Some(cap)) => Some(to.min(cap)),
        (None, cap) => cap,
        (to, None) => to,
    };
    Some((from, to))
}

/// `sed -n` with one script printing a range of lines, of one text file, which `read` does with a line range, cut to the first `head` lines when a `head` follows; nothing when `read` of that range would not give the same text.
fn ranged(arguments: &[&str], paths: &Paths, head: Option<usize>) -> Option<Redirection> {
    let ["-n", script, file] = arguments else {
        return None;
    };
    let (from, to) = line_range(script, head)?;
    if file.contains(':') || !paths.reads(file, Window::Between(from, to)) {
        return None;
    }
    Some(Redirection::calling(
        "read",
        "`sed -n` on a range of lines is what the `read` tool is for: give it a line range, and it gives the snapshot tag `edit` needs.",
        vec![json!({ "path": format!("{}:{}", paths.name(file), span(from, to)) })],
    ))
}

/// `ls` of one to [`MAX_FILES`] directories, or of the current one, with no option but `-a`, `-A` and `-1`, which `read` does when given a directory, once for each; nothing when a listing would leave out an entry `ls` shows. When a `head` of `head` lines follows, nothing either unless the whole output fits in those lines, so that the `head` cuts nothing.
fn listed(arguments: &[&str], paths: &Paths, head: Option<usize>) -> Option<Redirection> {
    let mut directories: Vec<&str> = Vec::new();
    let mut all = false;
    let mut dots = false;
    for word in arguments {
        let option = word.len() > 1 && word.starts_with('-');
        if option
            && !word[1..]
                .chars()
                .all(|letter| matches!(letter, 'a' | 'A' | '1'))
        {
            return None;
        }
        all |= option && word.contains(['a', 'A']);
        dots |= option && word.contains('a');
        if !option {
            directories.push(word);
        }
    }
    if directories.is_empty() {
        directories.push(".");
    }
    if directories.len() > MAX_FILES {
        return None;
    }
    let mut lines = if directories.len() > 1 {
        directories.len() * 2 - 1
    } else {
        0
    };
    for directory in &directories {
        let resolved = paths
            .inside(directory)
            .filter(|resolved| resolved.is_dir())?;
        if directory.starts_with('~') || hides_entries(&resolved, all) {
            return None;
        }
        lines += entry_count(&resolved, all) + if dots { 2 } else { 0 };
    }
    if head.is_some_and(|count| lines > count) {
        return None;
    }
    Some(Redirection::calling(
        "read",
        "listing a directory is what the `read` tool does when given its path.",
        directories
            .iter()
            .map(|directory| json!({ "path": paths.name(directory) }))
            .collect(),
    ))
}

/// The number of entries `ls` prints for the directory `dir`, those whose names start with a dot counted only when `all`; zero when it cannot be read.
fn entry_count(dir: &std::path::Path, all: bool) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| all || !entry.file_name().to_string_lossy().starts_with('.'))
            .count()
    })
}

/// `wc -l` of one to [`MAX_FILES`] text files, which `read` answers with the number of the last line, `{"path":"file:-1"}`, once for each; nothing when a file does not end in a newline, which `wc` would not count, or when `read` would not show it whole.
fn counted(arguments: &[&str], paths: &Paths) -> Option<Redirection> {
    let files = arguments.strip_prefix(&["-l"])?;
    if files.is_empty()
        || files.len() > MAX_FILES
        || !files
            .iter()
            .all(|file| paths.ends_with_newline(file) && paths.reads(file, Window::Last(1)))
    {
        return None;
    }
    Some(Redirection {
        counting: true,
        ..Redirection::calling(
            "read",
            "the number of the last line `read` shows is the line count.",
            files
                .iter()
                .map(|file| json!({ "path": format!("{}:-1", paths.name(file)) }))
                .collect(),
        )
    })
}

/// How a search treats letter case.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    /// Letters match only themselves.
    Sensitive,
    /// Upper and lower case match each other.
    Insensitive,
    /// Insensitive unless the pattern holds an upper case letter.
    Smart,
}

/// The pattern language a search is written in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// `grep` basic regular expressions.
    Basic,
    /// `grep -E` extended regular expressions.
    Extended,
    /// `grep -F` fixed strings.
    Fixed,
    /// The Rust regex syntax `rg` and the `grep` tool use.
    Rust,
}

/// `pattern` with every character the Rust regex syntax gives a meaning escaped, so that it matches itself.
fn escape_regex(pattern: &str) -> String {
    let mut escaped = String::with_capacity(pattern.len());
    for c in pattern.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Copies the interval of a basic expression whose `\{` was just read, and whose rest is `chars`, into `out` as `{m}`, `{m,}` or `{m,n}`; nothing when it is not well formed, which leaves `out` in an unspecified state.
fn copy_interval(chars: &mut std::str::Chars, out: &mut String) -> Option<()> {
    let mut lead = 0usize;
    let mut comma = false;
    out.push('{');
    loop {
        match chars.next()? {
            digit @ '0'..='9' => {
                if !comma {
                    lead += 1;
                }
                out.push(digit);
            }
            ',' if lead > 0 && !comma => {
                comma = true;
                out.push(',');
            }
            '\\' if lead > 0 && chars.next()? == '}' => {
                out.push('}');
                return Some(());
            }
            _ => return None,
        }
    }
}

/// Whether the bracket expression whose `[` was just read, and whose rest is `chars`, holds only plain characters, ranges and `[:class:]` names, which mean the same in both syntaxes; `chars` is left after its `]`.
fn plain_bracket(chars: &mut std::str::Chars) -> bool {
    if chars.clone().next() == Some('^') {
        chars.next();
    }
    let mut previous = '\0';
    loop {
        let Some(c) = chars.next() else {
            return false;
        };
        match c {
            ']' if previous != '\0' => return true,
            '[' => {
                if chars.next() != Some(':') {
                    return false;
                }
                let mut named = false;
                loop {
                    match chars.next() {
                        Some(':') => break,
                        Some(letter) if letter.is_ascii_alphabetic() => named = true,
                        _ => return false,
                    }
                }
                if !named || chars.next() != Some(']') {
                    return false;
                }
            }
            '-' if previous == '-' => return false,
            _ if c.is_alphanumeric() || " _.,:/=!@%;<>'\"-".contains(c) => {}
            _ => return false,
        }
        previous = c;
    }
}

/// `pattern`, a `grep` basic expression, or an extended one when `extended`, written in the Rust regex syntax: operators are kept or turned into their Rust form, characters that are literal in the source but operators in Rust are escaped, and `\<`, `\>` become the word-start and word-end assertions `\b{start}` and `\b{end}`. Nothing for back-references, escapes without a Rust counterpart, bracket expressions that are not plain, and malformed intervals.
fn translate_posix(pattern: &str, extended: bool) -> Option<String> {
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut chars = pattern.chars();
    let mut at_start = true;
    let mut caret = false;
    while let Some(c) = chars.next() {
        let was_start = std::mem::replace(&mut at_start, false);
        let after_caret = std::mem::replace(&mut caret, false);
        match c {
            '\\' => match chars.next()? {
                next @ ('|' | '(') if !extended => {
                    out.push(next);
                    at_start = true;
                }
                ')' if !extended => out.push(')'),
                '{' if !extended => {
                    if was_start {
                        return None;
                    }
                    copy_interval(&mut chars, &mut out)?;
                }
                next @ ('+' | '?') if !extended => out.push(next),
                '<' => out.push_str("\\b{start}"),
                '>' => out.push_str("\\b{end}"),
                next @ ('b' | 'B' | 'w' | 'W' | 's' | 'S') => {
                    out.push('\\');
                    out.push(next);
                }
                next if next.is_ascii_punctuation() && !matches!(next, '\'' | '`') => {
                    out.push('\\');
                    out.push(next);
                }
                _ => return None,
            },
            '*' if was_start => {
                if extended {
                    return None;
                }
                out.push_str("\\*");
            }
            '^' if extended || (was_start && !after_caret) => {
                out.push('^');
                at_start = true;
                caret = true;
            }
            '^' => out.push_str("\\^"),
            '$' => {
                let rest = chars.as_str();
                if extended || rest.is_empty() || rest.starts_with("\\)") || rest.starts_with("\\|")
                {
                    out.push('$');
                } else {
                    out.push_str("\\$");
                }
            }
            '[' => {
                let before = chars.as_str();
                if !plain_bracket(&mut chars) {
                    return None;
                }
                out.push('[');
                out.push_str(&before[..before.len() - chars.as_str().len()]);
            }
            '(' | '|' if extended => {
                out.push(c);
                at_start = true;
            }
            ')' | '{' | '}' | '+' | '?' if extended => out.push(c),
            '(' | ')' | '{' | '}' | '|' | '+' | '?' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    Some(out)
}

/// The directory and the file name pattern of the shell glob `word` when it has one `*`, in its last component, which is more than that `*`, and nothing else a shell expands.
fn split_glob(word: &str) -> Option<(&str, &str)> {
    if word.contains(['?', '[', '{', '~', '$', '`', '(', '\\']) {
        return None;
    }
    let (directory, name) = word.rsplit_once('/').unwrap_or((".", word));
    let single = name.matches('*').count() == 1 && name != "*" && !directory.contains('*');
    (single && !directory.is_empty()).then_some((directory, name))
}

/// The number after a context flag, such as the `3` of `-A 3` or `-A3`, when it is a count the `grep` tool takes.
fn context_lines(text: &str) -> Option<usize> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|count| *count <= MAX_CONTEXT)
}

/// A `grep`, `egrep`, `fgrep` or `rg` search, named `program`, of files for a pattern, with flags, pattern and paths the `grep` tool reproduces, which the tool does with the pattern in its own regex syntax: one call for each of up to [`MAX_FILES`] paths, or one for a shell glob given as `unexpanded`, and, when a `head` of `head` lines follows, one path with that many matches at most.
fn searched(
    program: &str,
    arguments: &[&str],
    unexpanded: Option<&str>,
    paths: &Paths,
    head: Option<usize>,
) -> Option<Redirection> {
    let ripgrep = program == "rg";
    let mut dialect = match program {
        "rg" => Dialect::Rust,
        "egrep" => Dialect::Extended,
        "fgrep" => Dialect::Fixed,
        _ => Dialect::Basic,
    };
    let mut case = Case::Sensitive;
    let mut recursive = ripgrep;
    let mut glob: Option<&str> = None;
    let mut context: Option<usize> = None;
    let (mut before, mut after): (Option<usize>, Option<usize>) = (None, None);
    let mut operands: Vec<&str> = Vec::new();
    let mut options_ended = false;
    let mut words = arguments.iter().copied();
    while let Some(word) = words.next() {
        if options_ended || !word.starts_with('-') || word == "-" {
            operands.push(word);
            continue;
        }
        if word == "--" {
            options_ended = true;
            continue;
        }
        if let Some(long) = word.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            if value.is_some() && !matches!(name, "include" | "glob") {
                return None;
            }
            match (ripgrep, name) {
                (false, "recursive") => recursive = true,
                (_, "ignore-case") => case = Case::Insensitive,
                (true, "smart-case") => case = Case::Smart,
                (_, "line-number")
                | (true, "no-heading")
                | (false, "with-filename" | "no-messages") => {}
                (false, "extended-regexp") => dialect = Dialect::Extended,
                (false, "fixed-strings") => dialect = Dialect::Fixed,
                (false, "include") | (true, "glob") => {
                    let value = match value {
                        Some(value) => value,
                        None if ripgrep => words.next()?,
                        None => return None,
                    };
                    if glob.replace(value).is_some() {
                        return None;
                    }
                }
                _ => return None,
            }
            continue;
        }
        if ripgrep && word == "-g" {
            if glob.replace(words.next()?).is_some() {
                return None;
            }
            continue;
        }
        for (at, letter) in word[1..].char_indices() {
            match (ripgrep, letter) {
                (_, 'n') | (false, 'H' | 's' | 'I') => {}
                (false, 'r' | 'R') => recursive = true,
                (_, 'i') => case = Case::Insensitive,
                (false, 'E') => dialect = Dialect::Extended,
                (false, 'F') => dialect = Dialect::Fixed,
                (true, 'S') => case = Case::Smart,
                (_, 'A' | 'B' | 'C') => {
                    let rest = &word[1 + at + 1..];
                    let count = context_lines(if rest.is_empty() { words.next()? } else { rest })?;
                    match letter {
                        'A' => after = Some(count),
                        'B' => before = Some(count),
                        _ => context = Some(count),
                    }
                    break;
                }
                _ => return None,
            }
        }
    }
    let (pattern, rest) = operands.split_first()?;
    if pattern.is_empty() || pattern.contains('\n') || rest.len() > MAX_FILES {
        return None;
    }
    if head.is_some_and(|count| count > MAX_LIMIT) || (head.is_some() && rest.len() > 1) {
        return None;
    }
    if glob.is_some_and(|glob| {
        glob.is_empty() || (!ripgrep && (glob.starts_with('!') || glob.contains('/')))
    }) {
        return None;
    }
    if unexpanded.is_some_and(|word| rest != [word]) {
        return None;
    }
    let insensitive = match case {
        Case::Sensitive => false,
        Case::Insensitive => true,
        Case::Smart => {
            if !pattern
                .chars()
                .all(|c| c.is_alphanumeric() || c == ' ' || c == '_')
            {
                return None;
            }
            !pattern.chars().any(char::is_uppercase)
        }
    };
    let pattern = match dialect {
        Dialect::Fixed => escape_regex(pattern),
        Dialect::Rust => (*pattern).to_owned(),
        Dialect::Basic | Dialect::Extended => {
            translate_posix(pattern, dialect == Dialect::Extended)?
        }
    };
    grep_regex::RegexMatcherBuilder::new()
        .case_insensitive(insensitive)
        .build(&pattern)
        .ok()?;
    let before = before.or(context).unwrap_or(0);
    let after = after.or(context).unwrap_or(0);
    let mut base = serde_json::Map::new();
    base.insert("pattern".to_owned(), json!(pattern));
    if let Some(glob) = glob {
        base.insert("glob".to_owned(), json!(glob));
    }
    if insensitive {
        base.insert("case_insensitive".to_owned(), json!(true));
    }
    if before > 0 {
        base.insert("before".to_owned(), json!(before));
    }
    if after > 0 {
        base.insert("after".to_owned(), json!(after));
    }
    if let Some(count) = head {
        let lines_per_match = before + after + 1;
        base.insert(
            "limit".to_owned(),
            json!(count.div_ceil(lines_per_match).max(1)),
        );
    }
    let targets: &[&str] = if rest.is_empty() { &["."] } else { rest };
    let mut calls = Vec::with_capacity(targets.len());
    let mut searches_directory = false;
    for target in targets {
        let mut call = base.clone();
        if unexpanded.is_some() {
            if glob.is_some() {
                return None;
            }
            let (directory, name) = split_glob(target)?;
            let resolved = paths.searchable(directory)?;
            if !resolved.is_dir() {
                return None;
            }
            searches_directory = true;
            call.insert("glob".to_owned(), json!(format!("/{name}")));
            if !paths.sandbox.display(&resolved).is_empty() {
                call.insert("path".to_owned(), json!(paths.name(directory)));
            }
        } else {
            let resolved = paths.searchable(target)?;
            if resolved.is_dir() {
                if !recursive {
                    return None;
                }
                searches_directory = true;
            } else if glob.is_some() || !paths.text_file(target) {
                return None;
            }
            if !paths.sandbox.display(&resolved).is_empty() {
                call.insert("path".to_owned(), json!(paths.name(target)));
            }
        }
        calls.push(Value::Object(call));
    }
    let reason = if searches_directory {
        "searching files with `grep` or `rg` is what the `grep` tool is for: it skips ignored, hidden and binary files and gives the snapshot tags `edit` needs."
    } else {
        "searching files with `grep` or `rg` is what the `grep` tool is for: it skips ignored and binary files and gives the snapshot tags `edit` needs."
    };
    Some(Redirection::calling("grep", reason, calls))
}

#[cfg(all(test, unix))]
/// Tests for steering commands to dedicated tools.
mod tests {
    use super::*;
    use crate::testutil::scratch;

    /// A sandbox holding `src/main.rs`, `notes.txt`, a binary `image.bin` and an empty `docs` directory.
    fn sandbox(name: &str) -> Sandbox {
        let dir = scratch(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(
            dir.join("src/main.rs"),
            "fn main() {}\n".to_owned() + &"x\n".repeat(38),
        )
        .unwrap();
        std::fs::write(
            dir.join("notes.txt"),
            "a\nb\n".to_owned() + &"x\n".repeat(38),
        )
        .unwrap();
        std::fs::write(dir.join("image.bin"), b"PNG\0\x01\x02").unwrap();
        Sandbox::new(&dir).unwrap()
    }

    /// The refusal message for `command`, failing when it would run.
    fn refused(sandbox: &Sandbox, command: &str) -> String {
        match check(command, sandbox) {
            Verdict::Refuse(message) => message,
            other => panic!("`{command}` was not refused: {other:?}"),
        }
    }

    /// The tip `command` runs with, failing when it would be turned away or run without one.
    fn hinted(sandbox: &Sandbox, command: &str) -> String {
        match check(command, sandbox) {
            Verdict::Hint(tip) => tip,
            other => panic!("`{command}` did not run with a tip: {other:?}"),
        }
    }

    /// Reads of whole text files or of a number of their lines, and unexpanded text written over a file, are turned away with the call that does exactly the same.
    #[test]
    fn refuses_exact_equivalents_with_their_calls() {
        let sandbox = sandbox("intercept-refuse");
        for (command, call) in [
            (
                "cat src/main.rs",
                r#"`read` with {"path":"src/main.rs:1-"}"#,
            ),
            (
                "cat -n src/main.rs notes.txt",
                r#"{"path":"src/main.rs:1-"}, and again with {"path":"notes.txt:1-"}"#,
            ),
            ("less notes.txt", r#"{"path":"notes.txt:1-"}"#),
            (
                "more notes.txt src/main.rs",
                r#"{"path":"notes.txt:1-"}, and again with {"path":"src/main.rs:1-"}"#,
            ),
            ("head -n 50 src/main.rs", r#"{"path":"src/main.rs:1-50"}"#),
            ("head -20 src/main.rs", r#"{"path":"src/main.rs:1-20"}"#),
            ("head src/main.rs -n 3", r#"{"path":"src/main.rs:1-3"}"#),
            ("tail notes.txt", r#"{"path":"notes.txt:-10"}"#),
            ("tail -n +5 notes.txt", r#"{"path":"notes.txt:5-"}"#),
            ("tail --lines=2 notes.txt", r#"{"path":"notes.txt:-2"}"#),
            ("tail -- notes.txt", r#"{"path":"notes.txt:-10"}"#),
            (
                "cd src && sed -n '10,20p' main.rs",
                r#"{"path":"src/main.rs:10-20"}"#,
            ),
            ("cd src; cat main.rs", r#"{"path":"src/main.rs:1-"}"#),
            (
                "cd src && head -n 5 main.rs",
                r#"{"path":"src/main.rs:1-5"}"#,
            ),
            (
                "cd src && echo hi > new.txt",
                r#"`write` with {"content":"hi\n","path":"src/new.txt"}"#,
            ),
            ("sed -n 5p notes.txt", r#"{"path":"notes.txt:5"}"#),
            ("sed -n '3,$p' notes.txt", r#"{"path":"notes.txt:3-"}"#),
            ("sed -n '5,+3p' notes.txt", r#"{"path":"notes.txt:5-8"}"#),
            ("sed -n '7,7p' notes.txt", r#"{"path":"notes.txt:7"}"#),
            ("sed -n 1,5p notes.txt", r#"{"path":"notes.txt:1-5"}"#),
            ("ls", r#"`read` with {"path":"."}"#),
            ("ls src", r#"{"path":"src"}"#),
            ("ls -a docs", r#"{"path":"docs"}"#),
            ("ls -1A src", r#"{"path":"src"}"#),
            ("cd src && ls", r#"{"path":"src"}"#),
            ("cd src && ls -a ..", r#"{"path":"."}"#),
            (
                "grep -rn foo src",
                r#"`grep` with {"path":"src","pattern":"foo"}"#,
            ),
            (
                "grep foo notes.txt",
                r#"{"path":"notes.txt","pattern":"foo"}"#,
            ),
            ("grep -nHsI foo notes.txt", r#""pattern":"foo"}"#),
            (
                "grep -rni Foo .",
                r#"{"case_insensitive":true,"pattern":"Foo"}"#,
            ),
            ("grep -R foo", r#"{"pattern":"foo"}"#),
            ("grep --recursive foo src", r#""path":"src""#),
            ("grep -rF 'a.b(c)' src", r#""pattern":"a\\.b\\(c\\)""#),
            ("fgrep -r 'x+y' src", r#""pattern":"x\\+y""#),
            ("egrep -rn 'a|b' src", r#""pattern":"a|b""#),
            (
                "grep -E 'fn (a|b)+ x{2,3}' notes.txt",
                r#""pattern":"fn (a|b)+ x{2,3}""#,
            ),
            (
                "grep -n 'a.*[[:alpha:]]b$' notes.txt",
                r#""pattern":"a.*[[:alpha:]]b$""#,
            ),
            (
                "grep -rn foo --include='*.rs' src",
                r#"{"glob":"*.rs","path":"src","pattern":"foo"}"#,
            ),
            ("rg foo", r#"`grep` with {"pattern":"foo"}"#),
            (
                "rg -n 'fn \\w+' -g '*.rs'",
                r#"{"glob":"*.rs","pattern":"fn \\w+"}"#,
            ),
            (
                "rg -i foo src",
                r#"{"case_insensitive":true,"path":"src","pattern":"foo"}"#,
            ),
            ("rg -S foo", r#"{"case_insensitive":true,"pattern":"foo"}"#),
            ("rg -S Foo", r#"{"pattern":"Foo"}"#),
            ("rg --no-heading -n foo notes.txt", r#""path":"notes.txt""#),
            (
                "cd src && grep -rn foo .",
                r#"{"path":"src","pattern":"foo"}"#,
            ),
            (
                "cd src; rg foo main.rs",
                r#"{"path":"src/main.rs","pattern":"foo"}"#,
            ),
            (
                "echo hello world > notes.txt",
                r#"`write` with {"content":"hello world\n","path":"notes.txt"}"#,
            ),
            (
                "printf 'a b' > new.txt",
                r#"`write` with {"content":"…","path":"new.txt"}"#,
            ),
            (
                "cat > new.txt <<'EOF'\nhello $USER\nEOF",
                r#"`write` with {"content":"…","path":"new.txt"}"#,
            ),
            (
                "cat > new.txt <<EOF\nplain text\nEOF",
                r#"`write` with {"content":"…","path":"new.txt"}"#,
            ),
        ] {
            let message = refused(&sandbox, command);
            assert!(message.contains(call), "`{command}`: {message}");
            assert!(message.starts_with("Not run: "), "{message}");
        }
    }

    /// Anything the dedicated tools would do differently runs, with no tip.
    #[test]
    fn runs_everything_else() {
        let sandbox = sandbox("intercept-run");
        for command in [
            "cat missing.txt",
            "cat /etc/hostname",
            "cat src/*.rs",
            "cat $FILE",
            "cat",
            "cat a b c d e",
            "cat image.bin",
            "cat docs",
            "less -N notes.txt",
            "head -n 3 image.bin",
            "tail -f notes.txt",
            "tail -F notes.txt",
            "tail --follow notes.txt",
            "tail -n 5 -f notes.txt",
            "head -c 100 notes.txt",
            "head --bytes=3 notes.txt",
            "head -q notes.txt",
            "head -v notes.txt",
            "head -n 0 notes.txt",
            "head -n -2 notes.txt",
            "tail -n 5 -n 6 notes.txt",
            "head -n 5 notes.txt src/main.rs",
            "echo hi",
            "echo hi > /dev/null",
            "echo hi > ../outside.txt",
            "echo hi 2> err.txt",
            "sudo cat notes.txt",
            "cat notes.txt > copy.txt",
            "cat < notes.txt",
            "cat > new.txt",
            "grep x < notes.txt",
            "wc -l notes.txt | sort",
            "cargo test | grep -rn x src",
            "git status",
            "sed -i s/a/b/ ../outside.txt",
            "sed 's/a/b/' notes.txt",
            "perl -ne 'print' notes.txt",
            "python -c 'print(open(\"notes.txt\").read())'",
            "python3 -m unittest",
            "cargo run > out.txt",
            "cargo test 2>&1 | tee build.log",
            "sed -n '/x/p' notes.txt",
            "sed -n '1,5p' notes.txt src/main.rs",
            "sed -n '5,2p' notes.txt",
            "sed -n '0p' notes.txt",
            "sed -n '1,5p' image.bin",
            "sed -n '1,5p' ../outside.txt",
            "sed -n -e '1,5p' notes.txt",
            "sed '1,5p' notes.txt",
            "sed -n '1,5p'",
            "sed -n 1,$p notes.txt",
            "ls -la src",
            "ls -l",
            "ls src/*.rs",
            "ls notes.txt",
            "ls missing",
            "ls ../",
            "ls -- src",
            "cd src && ls -l",
            "cd missing && cat main.rs",
            "cd src && cat main.rs | wc -l",
            "cd $DIR && cat main.rs",
            "cd src && cat main.rs &",
            "cd src || cat main.rs",
            "cargo test 2>&1 | grep FAILED",
            "git grep foo",
            "git grep -n foo src",
            "ls | grep foo",
        ] {
            assert_eq!(check(command, &sandbox), Verdict::Run, "`{command}`");
        }
    }

    /// A file written through the shell after a `cd` out of the working directory, or to a directory that cannot be told, is not taken for a file of the working directory, and the command runs.
    #[test]
    fn writes_after_leaving_the_working_directory_run() {
        let sandbox = sandbox("intercept-moved");
        for command in [
            "cd .. && echo hi > notes.txt",
            "cd \"$HOME\" && echo $HOME > notes.txt",
            "cd src; cd ..; sed -i s/a/b/ notes.txt",
            "pushd /; sed -i s/a/b/ notes.txt",
        ] {
            assert!(
                !matches!(check(command, &sandbox), Verdict::Refuse(_)),
                "`{command}`"
            );
        }
    }

    /// Searches, finds and recursive listings run, with a tip naming the tool that does a similar job.
    #[test]
    fn runs_near_equivalents_with_a_tip() {
        let sandbox = sandbox("intercept-near");
        for (command, tool) in [
            ("grep -c foo notes.txt", "`grep`"),
            ("grep -rl x src", "`grep`"),
            ("grep -rnw main src", "`grep`"),
            ("grep -rn x /etc", "`grep`"),
            ("grep -rn x ../src", "`grep`"),
            ("grep -rn x .git", "`grep`"),
            ("grep -rn x node_modules", "`grep`"),
            ("grep -rn 'a.b' src --exclude=x", "`grep`"),
            ("grep -rn $X src", "`grep`"),
            ("grep -n foo", "`grep`"),
            ("grep -rn x image.bin", "`grep`"),
            ("grep -E 'a(b' notes.txt", "`grep`"),
            ("grep -E '\\1' notes.txt", "`grep`"),
            ("grep -E '*a' notes.txt", "`grep`"),
            ("grep -n '[\\w]' notes.txt", "`grep`"),
            ("grep -rn x src --include=*.rs --include=*.toml", "`grep`"),
            ("grep x notes.txt 2> err.txt", "`grep`"),
            ("rg -l foo", "`grep`"),
            ("rg -N foo", "`grep`"),
            ("rg -S 'a.b' src", "`grep`"),
            ("rg foo -g '*.rs' -g '*.toml'", "`grep`"),
            ("LC_ALL=C grep -r x .", "`grep`"),
            ("find . -name '*.rs' -type f", "`glob`"),
            ("find src -name main.rs", "`glob`"),
            ("ls -R docs", "`glob`"),
            ("ls -laR", "`glob`"),
            ("sed -n '1,5p' notes.txt | grep a", "`read`"),
        ] {
            let tip = hinted(&sandbox, command);
            assert!(tip.contains(tool), "`{command}`: {tip}");
        }
    }

    /// A line in which any command edits a file in the working directory through the shell is turned away whole, wherever that command stands.
    #[test]
    fn refuses_scripted_edits_anywhere_on_the_line() {
        let sandbox = sandbox("intercept-scripted");
        for (command, how) in [
            ("sed -i 's/main/start/' src/main.rs", "`sed -i`"),
            ("sed -Ei 's/a/b/' src/*.rs && git diff", "`sed -i`"),
            (
                "grep -rl get_total src | xargs sed -i 's/get_total/compute_total/g'",
                "`sed -i`",
            ),
            ("find . -name '*.rs' -exec sed -i 's/a/b/' {} +", "`sed -i`"),
            ("sed -i 's/\\bx\\b/y/g' notes.txt", "`sed -i`"),
            ("perl -pi -e 's/a/b/' notes.txt", "`perl -i`"),
            ("echo more >> notes.txt", "`echo` writing"),
            ("echo $HOME > notes.txt", "`echo` writing"),
            ("cd src && echo $HOME > new.rs", "`echo` writing"),
            ("touch a; cat > new.txt <<'EOF'\nx\nEOF", "`cat` writing"),
            ("cat > new.txt <<EOF\n$HOME\nEOF", "`cat` writing"),
            ("cat > new.txt <<< hello", "`cat` writing"),
            ("tee notes.txt <<'EOF'\nx\nEOF", "`tee` writing"),
            (
                "python3 - <<'EOF'\nimport pathlib\np = pathlib.Path('notes.txt')\np.write_text(p.read_text().replace('a', 'b'))\nEOF",
                "inline `python3`",
            ),
            (
                "python -c \"f = open('notes.txt', 'w'); f.write('x')\"",
                "inline `python`",
            ),
            (
                "node -e \"require('fs').writeFileSync('a.js', 'x')\"",
                "inline `node`",
            ),
        ] {
            let message = refused(&sandbox, command);
            assert!(message.contains(how), "`{command}`: {message}");
            assert!(message.contains("`edit`"), "{message}");
            assert!(message.contains("`write`"), "{message}");
            assert!(message.contains("`ast_edit`"), "{message}");
            assert!(
                message.contains("retrying in another shell form fails"),
                "{message}"
            );
            assert!(!message.contains("in the working directory"), "{message}");
        }
        let message = refused(&sandbox, "touch a; cat > new.txt <<'EOF'\nx\nEOF");
        assert!(
            message.contains(r#"`write` with {"content":"…","path":"new.txt"}"#),
            "{message}"
        );
        let message = refused(&sandbox, "cd src && sed -i s/a/b/ main.rs");
        assert!(message.contains("`sed -i`"), "{message}");
        let message = refused(&sandbox, "git status; echo hi > notes.txt");
        assert!(
            message.contains(r#"`write` with {"content":"hi\n","path":"notes.txt"}"#),
            "{message}"
        );
    }

    /// A command that would be turned away alone runs with a tip when it is sent to the background, followed by a control operator, or part of a pipeline or list.
    #[test]
    fn hints_when_not_alone() {
        let sandbox = sandbox("intercept-hint");
        for command in [
            "cat notes.txt &",
            "cat notes.txt;",
            "cat src/main.rs | wc -l",
            "head -n 3 notes.txt && git status",
            "cargo build; tail -n 5 notes.txt",
        ] {
            let tip = hinted(&sandbox, command);
            assert!(tip.contains("`read`"), "`{command}`: {tip}");
        }
        assert!(matches!(
            check("cargo build && grep -rn x src", &sandbox),
            Verdict::Hint(_)
        ));
        for (command, tip) in [
            ("grep x notes.txt | grep a", "`grep`"),
            ("cd src && grep -rn x . | wc -l", "`grep`"),
            ("sed -n '1,5p' notes.txt | grep a", "`read`"),
            ("sed -n '1,5p' notes.txt | grep a", "10-20"),
        ] {
            let hint = hinted(&sandbox, command);
            assert!(hint.contains(tip), "`{command}`: {hint}");
        }
        for command in [
            "cargo test 2>&1 | grep FAILED",
            "git grep foo",
            "git log | grep fix",
            "ls | wc -l",
            "ls -la src",
        ] {
            assert_eq!(check(command, &sandbox), Verdict::Run, "`{command}`");
        }
    }

    /// Writes a few files for the batch tests into `sandbox`: a source directory with several files, and two files at the top.
    fn batch_files(sandbox: &Sandbox) {
        let root = sandbox.root();
        for name in ["handler.rs", "snapshot.rs", "a.rs", "b.rs", "x.go", "y.go"] {
            let text = "fn place() {}\n".to_owned() + &"x\n".repeat(600);
            std::fs::write(root.join("src").join(name), text).unwrap();
        }
        std::fs::write(root.join("f"), "foo\nbar\n".to_owned() + &"x\n".repeat(38)).unwrap();
        std::fs::write(root.join("g"), "one\ntwo\n".to_owned() + &"x\n".repeat(38)).unwrap();
    }

    /// Lines made of lookups only, with `head` filters, `2>/dev/null`, markers, several files, directories or a glob, are turned away whole with one call each, in order, and the instruction to send them together.
    #[test]
    fn refuses_batches_of_lookups_with_one_call_each() {
        let sandbox = sandbox("intercept-batch");
        batch_files(&sandbox);
        for (command, calls) in [
            (
                "cd src && grep -n \"fn place\" -A10 handler.rs | head -14; grep -n \"fn now_ms\" *.rs | head -5",
                vec![
                    r#"`grep` with {"after":10,"limit":2,"path":"src/handler.rs","pattern":"fn place"}"#,
                    r#"`grep` with {"glob":"/*.rs","limit":5,"path":"src","pattern":"fn now_ms"}"#,
                ],
            ),
            (
                "cd src && sed -n 550,556p snapshot.rs; grep -n \"MarkdownPreview\" snapshot.rs main.rs",
                vec![
                    r#"`read` with {"path":"src/snapshot.rs:550-556"}"#,
                    r#"`grep` with {"path":"src/snapshot.rs","pattern":"MarkdownPreview"}"#,
                    r#"`grep` with {"path":"src/main.rs","pattern":"MarkdownPreview"}"#,
                ],
            ),
            (
                "cd src && sed -n 1,40p a.rs; sed -n 440,472p b.rs",
                vec![
                    r#"`read` with {"path":"src/a.rs:1-40"}"#,
                    r#"`read` with {"path":"src/b.rs:440-472"}"#,
                ],
            ),
            (
                "grep -n foo f | head -5; sed -n 1,5p g",
                vec![
                    r#"`grep` with {"limit":5,"path":"f","pattern":"foo"}"#,
                    r#"`read` with {"path":"g:1-5"}"#,
                ],
            ),
            (
                "cd src\necho '== a =='; cat a.rs; echo ---; cat b.rs",
                vec![
                    r#"`read` with {"path":"src/a.rs:1-"}"#,
                    r#"`read` with {"path":"src/b.rs:1-"}"#,
                ],
            ),
            (
                "ls src docs && cat f",
                vec![
                    r#"`read` with {"path":"src"}"#,
                    r#"`read` with {"path":"docs"}"#,
                    r#"`read` with {"path":"f:1-"}"#,
                ],
            ),
            (
                "grep -rn foo src notes.txt f",
                vec![
                    r#"`grep` with {"path":"src","pattern":"foo"}, and again with {"path":"notes.txt","pattern":"foo"}, and again with {"path":"f","pattern":"foo"}"#,
                ],
            ),
            (
                "cat f g; ls",
                vec![
                    r#"`read` with {"path":"f:1-"}, and `read` with {"path":"g:1-"}"#,
                    r#"`read` with {"path":"."}"#,
                ],
            ),
            (
                "grep -n foo f; grep -n bar g",
                vec!["{\"path\":\"f\",\"pattern\":\"foo\"}"],
            ),
            (
                "grep -n foo f; echo ok; echo ok2",
                vec!["Call `grep` with {\"path\":\"f\",\"pattern\":\"foo\"} instead."],
            ),
        ] {
            let message = refused(&sandbox, command);
            assert!(message.starts_with("Not run: "), "{message}");
            let mut from = 0;
            for call in calls {
                let at = message[from..]
                    .find(call)
                    .unwrap_or_else(|| panic!("`{command}`: {call} missing in order: {message}"));
                from += at + call.len();
            }
        }
        let message = refused(&sandbox, "cd src && sed -n 1,5p a.rs; sed -n 1,5p b.rs");
        assert!(
            message.contains("Send all 2 calls together in ONE reply"),
            "{message}"
        );
        assert!(message.contains("snapshot tag `edit` needs"), "{message}");
        let message = refused(&sandbox, "cat f; echo done");
        assert!(!message.contains("ONE reply"), "{message}");
        let eight = ["cat f"; 8].join("; ");
        assert!(refused(&sandbox, &eight).contains("Send all 8 calls"));
    }

    /// A single lookup keeps its own message, with a `head` stage, `2>/dev/null` or `2>&1` folded into the call.
    #[test]
    fn refuses_single_lookups_with_filters() {
        let sandbox = sandbox("intercept-single");
        batch_files(&sandbox);
        for (command, call) in [
            (
                "grep -rn foo src | head -20",
                r#"{"limit":20,"path":"src","pattern":"foo"}"#,
            ),
            (
                "grep -rn foo src | head",
                r#"{"limit":10,"path":"src","pattern":"foo"}"#,
            ),
            (
                "grep foo f | head -n 3",
                r#"{"limit":3,"path":"f","pattern":"foo"}"#,
            ),
            (
                "grep foo f | head -n3",
                r#"{"limit":3,"path":"f","pattern":"foo"}"#,
            ),
            ("grep foo f 2>/dev/null", r#"{"path":"f","pattern":"foo"}"#),
            ("grep foo f 2>&1", r#"{"path":"f","pattern":"foo"}"#),
            ("cat g 2>/dev/null | head -1", r#"{"path":"g:1"}"#),
            ("cat g | head", r#"{"path":"g:1-10"}"#),
            ("sed -n '10,20p' f | head -3", r#"{"path":"f:10-12"}"#),
            ("sed -n '10,12p' f | head -30", r#"{"path":"f:10-12"}"#),
            ("sed -n '10,$p' f | head -5", r#"{"path":"f:10-14"}"#),
            ("sed -n 7p f | head -5", r#"{"path":"f:7"}"#),
            (
                "grep -n foo -A3 f",
                r#"{"after":3,"path":"f","pattern":"foo"}"#,
            ),
            (
                "grep -n foo -B 2 f",
                r#"{"before":2,"path":"f","pattern":"foo"}"#,
            ),
            (
                "grep -nC5 foo f",
                r#"{"after":5,"before":5,"path":"f","pattern":"foo"}"#,
            ),
            (
                "grep -C 2 -n foo f",
                r#"{"after":2,"before":2,"path":"f","pattern":"foo"}"#,
            ),
            (
                "rg -A2 -B1 foo f",
                r#"{"after":2,"before":1,"path":"f","pattern":"foo"}"#,
            ),
            (
                "grep -n foo src/*.go",
                r#"{"glob":"/*.go","path":"src","pattern":"foo"}"#,
            ),
            (
                "cd src && grep -n foo *.go",
                r#"{"glob":"/*.go","path":"src","pattern":"foo"}"#,
            ),
            ("grep -n foo *", "never"),
        ] {
            if call == "never" {
                assert!(
                    !matches!(check(command, &sandbox), Verdict::Refuse(_)),
                    "`{command}`"
                );
                continue;
            }
            let message = refused(&sandbox, command);
            assert!(message.contains(call), "`{command}`: {message}");
            assert!(
                message.ends_with("still runs with bash.") && !message.contains("ONE reply"),
                "{message}"
            );
        }
    }

    /// POSIX basic patterns are translated for the tool, and the ones that cannot be, or that the tool would not compile, run with a tip.
    #[test]
    fn translates_basic_regular_expressions() {
        let sandbox = sandbox("intercept-regex");
        batch_files(&sandbox);
        for (command, pattern) in [
            ("grep -n 'a\\|b' f", r#""pattern":"a|b""#),
            ("grep -n \"a\\|b\" f", r#""pattern":"a|b""#),
            ("grep -n 'f(x)' f", r#""pattern":"f\\(x\\)""#),
            ("grep -n '\\(ab\\)*c' f", r#""pattern":"(ab)*c""#),
            ("grep -n 'a\\{2,3\\}' f", r#""pattern":"a{2,3}""#),
            ("grep -n 'a{2}' f", r#""pattern":"a\\{2\\}""#),
            ("grep -n 'a\\+b\\?' f", r#""pattern":"a+b?""#),
            ("grep -n 'a+b?' f", r#""pattern":"a\\+b\\?""#),
            ("grep -n 'x|y' f", r#""pattern":"x\\|y""#),
            (
                "grep -n '\\<word\\>' f",
                r#""pattern":"\\b{start}word\\b{end}""#,
            ),
            ("grep -n '\\bw\\w\\s' f", r#""pattern":"\\bw\\w\\s""#),
            ("grep -n '^foo$' f", r#""pattern":"^foo$""#),
            ("grep -n 'a^b$c' f", r#""pattern":"a\\^b\\$c""#),
            ("grep -n '*x' f", r#""pattern":"\\*x""#),
            ("grep -n 'a\\.b' f", r#""pattern":"a\\.b""#),
            ("grep -n '[[:space:]]x' f", r#""pattern":"[[:space:]]x""#),
            ("grep -n '[^a-z]' f", r#""pattern":"[^a-z]""#),
            ("grep -E 'a|b+' f", r#""pattern":"a|b+""#),
            ("egrep 'fn (a|b)' f", r#""pattern":"fn (a|b)""#),
            ("grep -E '\\<x\\>' f", r#""pattern":"\\b{start}x\\b{end}""#),
            ("grep -F 'a.b(c)' f", r#""pattern":"a\\.b\\(c\\)""#),
            ("rg 'a|b\\d' f", r#""pattern":"a|b\\d""#),
        ] {
            let message = refused(&sandbox, command);
            assert!(message.contains(pattern), "`{command}`: {message}");
        }
        for command in [
            "grep -n 'x\\1' f",
            "grep -n '\\(a\\)\\1' f",
            "grep -E '(a)\\1' f",
            "grep -E '*x' f",
            "grep -E 'a(b' f",
            "grep -n 'a\\{1' f",
            "grep -n '\\{1\\}' f",
            "grep -n '[\\w]' f",
            "grep -n '[a&&b]' f",
            "grep -n 'a\\Xb' f",
            "rg '(?=a)' f",
            "rg '(a' f",
        ] {
            let tip = hinted(&sandbox, command);
            assert!(tip.contains("`grep`"), "`{command}`: {tip}");
        }
    }

    /// Every pattern the interceptor passes on compiles in the regex syntax of the `grep` tool, with the same crate the tool uses.
    #[test]
    fn translated_patterns_compile_in_the_tools_regex_syntax() {
        for (pattern, extended) in [
            ("a\\|b", false),
            ("f(x)", false),
            ("[[:space:]]+", false),
            ("\\(a\\)\\{1,2\\}", false),
            ("^\\<x\\>$", false),
            ("(a|b)+[[:alpha:]]", true),
        ] {
            let translated = translate_posix(pattern, extended).unwrap();
            assert!(
                grep_regex::RegexMatcherBuilder::new()
                    .build(&translated)
                    .is_ok(),
                "{pattern} -> {translated}"
            );
        }
    }

    /// Lines with any command that is not a lookup, more than eight commands, a `head` the tool cannot reproduce, a `tail`, other filters, flags without a mapping or paths the tool would not see run, with a tip when one applies.
    #[test]
    fn runs_lines_that_are_not_all_lookups() {
        let sandbox = sandbox("intercept-mixed");
        batch_files(&sandbox);
        for command in [
            "cd src && git status; grep -n foo f",
            "git status; grep -n foo f",
            "echo $HOME; cat f",
            "cd src; cd ..; cat f",
            "cd src && cat a.rs || cat b.rs",
            "cat f; cat g &",
            "cat f; sleep 1; cat g",
            "for x in a b; do cat f; done",
            "cat f; cat $(echo g)",
            "cat f > copy.txt; cat g",
            "grep -c foo f",
            "grep -c foo f; cat g",
            "grep foo f | tail -3",
            "grep foo f | head -600",
            "grep foo f | head -c 5",
            "grep foo f | head -n x",
            "grep foo f | head | head",
            "grep foo f | cut -d: -f1",
            "grep foo f | wc -l",
            "cat f | grep foo",
            "cat f g | head",
            "head -n 5 f | head -2",
            "ls src/*.rs; cat f",
            "grep foo f g h i j",
            "grep foo f src | head",
            "grep -n foo src/*/x.rs",
            "grep -n foo ?.rs",
            "grep -n foo *.rs --include='*.rs'",
            "grep -n foo -A101 f",
            "grep -n foo -A f",
            "grep -n foo -Ax f",
            "grep -n foo -v f",
            "grep -n foo ../outside",
            "grep -n foo f 2>err.txt",
            "echo hi; echo there",
        ] {
            assert!(
                !matches!(check(command, &sandbox), Verdict::Refuse(_)),
                "`{command}` was refused"
            );
        }
        for command in [
            "cd src && git status; grep -n foo f",
            "git status; grep -n foo f",
        ] {
            assert!(hinted(&sandbox, command).contains("`grep`"), "`{command}`");
        }
        let nine = ["cat f"; 9].join("; ");
        assert!(matches!(check(&nine, &sandbox), Verdict::Hint(_)));
    }

    /// `ls` is turned away only when the listing `read` gives shows every entry `ls` would: nothing ignored, no `.git` for `-a`, no more than the cap.
    #[test]
    fn refuses_ls_only_when_the_listing_shows_everything() {
        let sandbox = sandbox("intercept-ls");
        let root = sandbox.root();
        for name in ["ign", "dotted", "gitd", "many"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        std::fs::write(root.join("ign/a.txt"), "").unwrap();
        std::fs::write(root.join("ign/x.log"), "").unwrap();
        std::fs::write(root.join("ign/.gitignore"), "*.log\n").unwrap();
        std::fs::write(root.join("dotted/a"), "").unwrap();
        std::fs::write(root.join("dotted/.env"), "").unwrap();
        std::fs::write(root.join("gitd/a"), "").unwrap();
        std::fs::create_dir(root.join("gitd/.git")).unwrap();
        for index in 0..501 {
            std::fs::write(root.join(format!("many/f{index:03}")), "").unwrap();
        }
        for command in ["ls dotted", "ls -a dotted", "ls gitd", "ls -1 src docs"] {
            assert!(refused(&sandbox, command).contains("`read`"), "`{command}`");
        }
        for command in [
            "ls ign",
            "ls -a ign",
            "ls -A gitd",
            "ls many",
            "ls dotted ign",
        ] {
            assert_eq!(check(command, &sandbox), Verdict::Run, "`{command}`");
        }
    }

    /// A file is turned away to `read` only when `read` of the advised range returns the same text: valid UTF-8 without NUL bytes, lines no longer than `read` keeps, a range within its line and byte limits, one bounded pass over the file.
    #[test]
    fn refuses_reads_only_when_read_returns_the_same_text() {
        let sandbox = sandbox("intercept-readable");
        let root = sandbox.root();
        std::fs::write(root.join("big"), "x\n".repeat(3000)).unwrap();
        std::fs::write(
            root.join("longline"),
            format!("a\nb\n{}\nc\n", "y".repeat(2500)),
        )
        .unwrap();
        std::fs::write(root.join("latin1"), b"caf\xe9\nok\n").unwrap();
        std::fs::write(root.join("nul"), b"a\0b\nok\n").unwrap();
        std::fs::write(
            root.join("wide"),
            format!("{}\n", "w".repeat(1000)).repeat(100),
        )
        .unwrap();
        std::fs::write(root.join("huge"), "x\n".repeat(3_000_000)).unwrap();
        for (command, call) in [
            ("sed -n 2500,2600p big", r#"{"path":"big:2500-2600"}"#),
            ("head -n 2000 big", r#"{"path":"big:1-2000"}"#),
            ("tail -n 5 big", r#"{"path":"big:-5"}"#),
            ("tail -n +2990 big", r#"{"path":"big:2990-"}"#),
            ("sed -n 1,2p longline", r#"{"path":"longline:1-2"}"#),
            ("sed -n 4p longline", r#"{"path":"longline:4"}"#),
            ("head -n 10 wide", r#"{"path":"wide:1-10"}"#),
            ("sed -n 1,3p latin1 | head -1", "never"),
            ("sed -n 2p latin1", r#"{"path":"latin1:2"}"#),
            ("sed -n 1,3p huge", r#"{"path":"huge:1-3"}"#),
        ] {
            if call == "never" {
                assert_eq!(check(command, &sandbox), Verdict::Run, "`{command}`");
                continue;
            }
            let message = refused(&sandbox, command);
            assert!(message.contains(call), "`{command}`: {message}");
        }
        for command in [
            "cat big",
            "head -n 2001 big",
            "sed -n 1,2001p big",
            "sed -n 5000,5001p big",
            "tail -n +5000 big",
            "cat longline",
            "sed -n 3p longline",
            "sed -n 1,5p longline",
            "cat latin1",
            "head -n 1 latin1",
            "cat nul",
            "cat wide",
            "head -n 100 wide",
            "cat huge",
            "sed -n 2900000,2900001p huge",
            "cat empty-missing",
        ] {
            assert_eq!(check(command, &sandbox), Verdict::Run, "`{command}`");
        }
    }

    /// A named pipe is never opened, so a command naming one returns at once.
    #[test]
    fn does_not_open_named_pipes() {
        let sandbox = sandbox("intercept-fifo");
        let fifo = sandbox.root().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if !made.is_ok_and(|status| status.success()) {
            return;
        }
        for command in [
            "cat pipe",
            "head -n 2 pipe",
            "sed -n 1,2p pipe",
            "grep -n x pipe",
        ] {
            assert!(
                !matches!(check(command, &sandbox), Verdict::Refuse(_)),
                "`{command}`"
            );
        }
    }

    /// `-A` and `-B` win over `-C` whatever the order, and each keeps its own count.
    #[test]
    fn explicit_context_flags_win_over_c() {
        let sandbox = sandbox("intercept-context");
        batch_files(&sandbox);
        for (command, call) in [
            (
                "grep -n -C 5 -A 1 foo f",
                r#"{"after":1,"before":5,"path":"f","pattern":"foo"}"#,
            ),
            (
                "grep -n -A 1 -C 5 foo f",
                r#"{"after":1,"before":5,"path":"f","pattern":"foo"}"#,
            ),
            (
                "grep -n -B2 -C6 foo f",
                r#"{"after":6,"before":2,"path":"f","pattern":"foo"}"#,
            ),
            (
                "grep -n -C6 -B 2 foo f",
                r#"{"after":6,"before":2,"path":"f","pattern":"foo"}"#,
            ),
            (
                "rg -C3 foo f",
                r#"{"after":3,"before":3,"path":"f","pattern":"foo"}"#,
            ),
        ] {
            let message = refused(&sandbox, command);
            assert!(message.contains(call), "`{command}`: {message}");
        }
    }

    /// `\<` and `\>` become the word-start and word-end assertions, which compile in the tool's regex engine and match only at word edges.
    #[test]
    fn word_edges_use_start_and_end_assertions() {
        assert_eq!(
            translate_posix("\\<ab\\>", false).unwrap(),
            "\\b{start}ab\\b{end}"
        );
        grep_regex::RegexMatcherBuilder::new()
            .build(&translate_posix("\\<ab\\>", false).unwrap())
            .unwrap();
        let matcher = regex::Regex::new(&translate_posix("\\<ab\\>", false).unwrap()).unwrap();
        assert!(matcher.is_match("x ab y"));
        assert!(!matcher.is_match("xab y"));
        assert!(!matcher.is_match("x aby"));
    }

    /// A refusal of a directory search says hidden files are skipped too; one of a file search does not.
    #[test]
    fn directory_searches_mention_hidden_files() {
        let sandbox = sandbox("intercept-hidden");
        batch_files(&sandbox);
        for command in ["grep -rn foo src", "rg foo", "grep -n foo src/*.go"] {
            assert!(
                refused(&sandbox, command).contains("ignored, hidden and binary"),
                "`{command}`"
            );
        }
        assert!(!refused(&sandbox, "grep -n foo f").contains("hidden"));
    }

    /// A single command that becomes several calls ends with the instruction to send them in one reply; one that becomes one call does not.
    #[test]
    fn single_commands_with_several_calls_say_to_send_them_together() {
        let sandbox = sandbox("intercept-several");
        batch_files(&sandbox);
        for (command, count) in [
            ("cat f g", 2),
            ("cat f g notes.txt", 3),
            ("ls src docs", 2),
            ("grep -rn foo src notes.txt f g", 4),
        ] {
            let message = refused(&sandbox, command);
            assert!(
                message.contains(&format!("Send all {count} calls together in ONE reply")),
                "`{command}`: {message}"
            );
        }
        assert!(!refused(&sandbox, "cat f").contains("ONE reply"));
    }

    /// With context flags `head` counts output lines, so the limit is that count divided by the lines each match brings, rounded up, at least 1.
    #[test]
    fn head_with_context_divides_the_limit() {
        let sandbox = sandbox("intercept-limit");
        batch_files(&sandbox);
        for (command, limit) in [
            ("grep -n foo -A4 f | head -20", 4),
            ("grep -n foo -A4 f | head -21", 5),
            ("grep -n foo -A10 f | head -3", 1),
            ("grep -n foo -B1 -A1 f | head -9", 3),
            ("grep -n foo -C2 f | head", 2),
            ("grep -n foo f | head -9", 9),
        ] {
            let message = refused(&sandbox, command);
            assert!(
                message.contains(&format!("\"limit\":{limit},")),
                "`{command}`: {message}"
            );
        }
    }

    /// `ls` followed by a `head` is turned away when the listing fits in the lines `head` keeps, so that nothing is cut, and runs when `head` would cut it.
    #[test]
    fn refuses_ls_with_head_only_when_nothing_is_cut() {
        let sandbox = sandbox("intercept-ls-head");
        let root = sandbox.root();
        for (name, count) in [("ten", 10), ("eleven", 11)] {
            std::fs::create_dir(root.join(name)).unwrap();
            for index in 0..count {
                std::fs::write(root.join(name).join(format!("f{index:02}")), "").unwrap();
            }
        }
        for (command, call) in [
            ("ls ten | head -10", r#"{"path":"ten"}"#),
            ("ls ten | head -150", r#"{"path":"ten"}"#),
            ("ls ten | head", r#"{"path":"ten"}"#),
            ("ls -1 ten eleven | head -40", r#"{"path":"eleven"}"#),
            ("cd ten && ls | head -n 12", r#"{"path":"ten"}"#),
        ] {
            let message = refused(&sandbox, command);
            assert!(message.contains(call), "`{command}`: {message}");
        }
        for command in [
            "ls ten | head -3",
            "ls eleven | head -10",
            "ls -a ten | head -10",
            "ls ten eleven | head -20",
            "ls ten | head -3; ls docs",
        ] {
            assert!(
                !matches!(check(command, &sandbox), Verdict::Refuse(_)),
                "`{command}` was refused"
            );
        }
    }

    /// `wc -l` of literal text files is a lookup that `read` answers with the last line, so it is turned away inside a batch of lookups, but runs alone, with a real program, or when its count would differ.
    #[test]
    fn counts_lines_as_a_lookup_only_inside_a_batch() {
        let sandbox = sandbox("intercept-wc");
        std::fs::write(sandbox.root().join("open"), "a\nb").unwrap();
        for (command, calls) in [
            (
                "sed -n 1,40p src/main.rs; wc -l src/main.rs",
                [
                    r#"{"path":"src/main.rs:1-40"}"#,
                    r#"{"path":"src/main.rs:-1"}"#,
                ],
            ),
            (
                "wc -l notes.txt src/main.rs; ls docs",
                [r#"{"path":"notes.txt:-1"}"#, r#"{"path":"src/main.rs:-1"}"#],
            ),
        ] {
            let message = refused(&sandbox, command);
            for call in calls {
                assert!(message.contains(call), "`{command}`: {message}");
            }
        }
        for command in [
            "wc -l notes.txt",
            "wc -l notes.txt src/main.rs",
            "wc -l notes.txt; wc -l src/main.rs",
            "wc -l notes.txt; echo done",
            "ls src; wc -l notes.txt; git status --short | head",
            "wc -l open; cat notes.txt",
            "wc -l image.bin; cat notes.txt",
            "wc -l missing; cat notes.txt",
            "wc -w notes.txt; cat src/main.rs",
            "wc -l *.txt; cat src/main.rs",
            "wc -l notes.txt | head -1; cat src/main.rs",
        ] {
            assert!(
                !matches!(check(command, &sandbox), Verdict::Refuse(_)),
                "`{command}` was refused"
            );
        }
    }

    /// A `cat` of a file with a `head` is advised as `read` of the first lines only, not of the whole file.
    #[test]
    fn advises_the_first_lines_for_cat_and_head() {
        let sandbox = sandbox("intercept-cat-head");
        batch_files(&sandbox);
        let message = refused(&sandbox, "cat src/a.rs | head -60");
        assert!(message.contains(r#"{"path":"src/a.rs:1-60"}"#), "{message}");
        assert!(!message.contains("a.rs:1-\""), "{message}");
    }

    /// A refusal that sends several calls warns that further lookups through `bash` are refused too.
    #[test]
    fn warns_that_further_lookups_are_refused_too() {
        let sandbox = sandbox("intercept-further");
        let sentence = "Further lookups through `bash` are refused the same way; send them as `read`/`grep` calls too.";
        assert!(refused(&sandbox, "cat notes.txt; cat src/main.rs").contains(sentence));
        assert!(refused(&sandbox, "cat notes.txt src/main.rs").contains(sentence));
        assert!(!refused(&sandbox, "cat notes.txt").contains(sentence));
    }
}
