# How tool calls run

Arguments the model gets slightly wrong are put right against the tool's
schema before the tool runs, for built-in tools and tool-server tools alike: a
number or boolean sent as a string, a single value where a list is wanted, an
object or list sent as JSON text, and `null` for an optional argument.
Arguments that are one item of the list a tool requires become that list: an
`edit` call that sends one file's `path`, `tag` and `ops` without the `files`
list around them means that one file, and one that sends `ops` beside a
`files` list of one section without its own `ops` means that section's. When the arguments still do not fit, the
call is turned away with every place that is wrong and what was expected
there.

A call whose name is a tool's name with stray characters around it, such as a
space or an underscore in front, is taken as a call of that tool.

## Which calls run at once

When one reply asks for several calls, every call is checked, shown to the
hooks and, when it needs approval, asked about first, in the model's order.
Only once every question is answered do the calls run, still in the model's
order, each tool having a class:

- **Shared** calls only look and may overlap: a run of shared calls next to
  each other runs at once.
- **Exclusive** calls change files or have some other effect, and run alone:
  each waits for every call before it to end and holds back every call after
  it.

So `read a`, `read b`, `edit a`, `read a` reads both files at once, then edits,
then reads again, and the edit sees nothing the reads have not finished with.
A call that was denied or refused never runs and holds nothing back. The
results come back in the model's order whatever order the calls ended in.

| Class     | Tools |
| --------- | ----- |
| Shared    | `read` (files and the web), `grep`, `glob`, `ast_grep`, `web_search`, `lsp` except the actions that write files (rename, applying a code action, format, rename_file), `memory_search`, `skill`, `wait` except `cancel`, `mcp_resources`, `recall`, and `task` when every subagent it starts is of a kind that only looks (or in plan mode) |
| Exclusive | `bash`, `edit`, `write`, `ast_edit`, `lsp` renames, `debug`, `script` outside plan mode, other `task` calls, tool-server tools, and the tools that steer the conversation or talk to the reader: `ask`, `show`, `todo`, `context_notes`, `new_context`, `checkpoint`, `rewind`, `remember`, `memory_edit`, `set_title`, `exit_plan_mode` |

A tool-server tool is shared when its server marks it with the `readOnlyHint`
annotation; the hint only lets its calls overlap, and it still asks first and
plan mode still refuses it. A `script` whose tools all only look, as in plan
mode, is shared. The calls a script makes follow the same classes among
themselves: shared calls started with `Promise.all` overlap, while an
exclusive call, or one that needs approval, waits for the calls started before
it and runs alone.

## Output

Long output is not lost. `bash` shows at most 16,000 bytes of a call in all, both
streams together: when both are cut, stderr keeps at least a third of that and
stdout the rest, and each stream shows its first quarter (at most 4,000 bytes)
and its end, where errors and summaries are, cut at line breaks. The note after
each cut stream says how many bytes it held, which lines were left out, such as
`lines 120-4800 left out`, and where the whole stream is saved. `grep` stops
at 20,000 bytes of matches and says how many of the matches found it showed,
listing the tags of the files shown only. `read` of a web page or a remote
GitHub file shows 600 lines or 20,000 bytes, and a long subagent result is cut
to its first 12,000 and last 4,000 bytes. A tool server's text is cut to its first and
last 10 KB; the whole output is saved to a file the result names, which the
model can read in parts with `read`. The files go under
`oh-my-crab/output/<conversation id>` in the user's cache folder, so they stay
readable when the conversation is opened again. On Unix the folders are made
readable by the user alone (`0700`) and the files too (`0600`). When a
conversation opens, other conversations' folders none of whose files was
written for seven days are removed; the folder of the conversation being
opened is always kept and marked as written to now, so what an earlier run
saved stays while the conversation is in use. A `read` of a saved file that
is gone says the output has expired and the command must be run again. When
output cannot be saved, each `bash` stream shows up to its kept 4,000 first and
12,000 last bytes instead of the shared budget.

`bash` condenses the output of noisy commands before the model reads it: git
(status hints, and push, pull, fetch and clone progress), cargo, npm, pnpm,
yarn and bun, make and ninja, gcc and clang, go, pytest, docker and podman, and
apt and dnf. Build steps, downloads and passing tests are counted on one line
("… 143 Compiling lines"), progress and bookkeeping lines are dropped, colour
codes and progress bars redrawn in place are cleaned up, and a line repeated
straight after itself is counted. Lines that report an error or a warning are
always kept, and every line that is kept is shown byte for byte as printed.
`git log`, `git show` and `git diff` are never condensed, nor are the version
changes `cargo update` and `cargo add` report or compiler include chains. The
command is recognised from the last command of the last pipeline only, past
variable assignments, `sudo`, `env`, `time` and the like: `cd x && cargo build`
is condensed, while `cargo build && ./target/debug/app` and
`cargo test | grep FAILED` are left alone. Whenever condensing leaves a line
out, the raw output is saved whole, however short, and the result ends with a
note such as `[stderr condensed: 412 lines → 38; the whole output is in <path>;
…]`; when it only cleaned up colour codes, redraws or blank lines, the raw
output is shown instead. The rules are TOML files, one per family of tools, in
`crates/omc-tools/src/tools/bash/rules`. Set `OMC_BASH_CONDENSE=0` to show all
output as it is.

`bash` also steers the model to the dedicated tools, turning a command away
only when the tool gives exactly the same result. A command line is not run
when every command on it, after at most one leading `cd <directory>` and up to
eight commands joined by `&&`, `;` or newlines, is one of the following, where
`echo` of literal words with no redirection may stand between them and is
ignored:

- `cat`, `less` or `more` of one to four text files, and `head` or `tail` of a
  number of lines of one text file (`read` with `path:1-` or a line range);
- `sed -n 'A,Bp' file`, `sed -n 'Ap' file`, `sed -n 'A,$p' file` and
  `sed -n 'A,+Np' file` on a text file (`read` with `path:A-B`);
- `ls` of one to four directories with no option but `-a`, `-A` or `-1`
  (`read` with each directory); with a `| head -N` the listing, one line per
  entry, plus a header and a blank line per extra directory and `.` and `..`
  with `-a`, must fit in N lines (10 without a count), else the line runs;
- `wc -l` of one to four text files that end in a newline (`read` with
  `path:-1`, whose last line number is the count). It counts as a lookup only
  inside a batch with other lookups; alone, or with a real program, it runs;
- `grep`, `egrep`, `fgrep` or `rg` over one to four files or directories, or
  one shell glob with a single `*` in its last component (`*.rs`,
  `src/*.go`), with no flag but `-n`, `-H`, `-r`, `-R`, `-i`, `-E`, `-F`, `-s`,
  `-I`, `-A`, `-B`, `-C` and one `--include` for `grep`, and `-n`, `-i`, `-S`,
  `--no-heading`, `-A`, `-B`, `-C` and one `-g` for `rg`, outside hidden,
  `node_modules`, `target`, `build` and `dist` directories (`grep` with the
  ready-to-send arguments). A POSIX basic or extended pattern is translated
  into the tool's regex syntax (`a\|b` becomes `a|b`, a bare `(` is escaped)
  and the result must compile; back-references and anything uncertain run;
- `echo`, `printf` or a `cat` here-document writing text the shell does not
  expand over a file, as a line by itself (the delimiter quoted, or no `$`,
  backtick or backslash in the body) (`write`).

A command may end in `| head`, `| head -N` or `| head -n N` (a `grep` gets
`limit`, divided by the lines each match brings when it has context flags,
since `head` counts lines; a `cat` or `sed -n` read gets its range cut to the
first lines) and may carry `2>/dev/null` or `2>&1`; any other pipe stage,
`tail` included, makes the line run. `-A` and `-B` win over `-C` whatever the
order. A line of one lookup gets the call that does the same; a line of
several calls, or one command that names several files, gets one call each,
in order, and is told to send them all together in one reply, since lookups
run concurrently and each result carries the snapshot tag `edit` needs. The refusal adds that further lookups through `bash` are refused the same way and are to be sent as `read` or `grep` calls too. If any
command on the line is something else (`git`, `cargo`, `echo $VAR`, a loop,
`$(...)`), the whole line runs as before. Every word must be literal (apart
from the glob), every path inside the working directory or the scratch
directory, and every option one the tool reproduces. A file is read by `read`
only when it gives the same text: the file is a regular file of UTF-8 text
without NUL bytes, no line in the range is longer than `read` keeps (2000
characters), and the range fits one result (2000 lines, about 50 KB), so `cat`
of a long file runs while `sed -n` of a short range of it does not. A
directory is listed by `read` only when the listing shows every entry `ls`
would (nothing ignored by `.gitignore`, no `.git` with `-a`, at most 500
entries). A directory search says that hidden files are skipped too.

A whole command line is also turned away, wherever the command stands in it,
when any command edits a file the file tools manage through the shell: `sed -i`
or `perl -i` on such a file, also through `xargs` or `find -exec` (only files
outside the working directory are let through), `echo` or `printf` writing or
appending to one, a `cat` or `tee` fed by a here-document or here-string
writing to one, and `python`, `node`, `ruby`, `perl` and similar interpreters
running inline code (`-c`, `-e` or fed on standard input) that writes files.
The result says that every shell form of writing a file is refused, and points
to `write` for a new file or a whole rewrite, `edit` for a change to an existing
file and `ast_edit` for the same change at many sites. Programs that generate a
file, such as `cargo run > out.txt`, still run.

Everything else runs: searches and listings with other options, `find`,
`ls -R`, `git grep`, pipelines, lists and commands sent to the background with
`&`. A command that starts a pipeline runs with a one-line tip naming the tool
when a tool does a similar job (`grep` or `rg`, `find -name`, `ls -R`, and
`sed -n` ranges); filters over command output, such as
`cargo test 2>&1 | grep FAILED`, get none. Set `OMC_BASH_INTERCEPT=0` to run
every command.
