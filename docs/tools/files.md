# Reading files

## Where file tools reach

The tools that read, write and search files take paths inside the working
directory, or inside the user's scratch directory: `scratch` under the user's
cache directory, which is `$XDG_CACHE_HOME/scratch` or `~/.cache/scratch` on
Linux. Both are checked the same way: `.` and `..` are folded away and
symbolic links followed as far as the path exists, so a link or a `..` that
leads out of both is refused. Every other path is refused with an error that
names the two places, and `read` may also open the files that hold the whole
of a cut tool output. Approval works as it does for any other path.

## Reading code

`read` of a code file without a line selector returns an outline instead of
the text when the file has at least 200 lines and is written in Rust, Go,
TypeScript, JavaScript, Python, C, C++, Java or Lua. The file is parsed with
the same tree-sitter grammars as `ast_grep`. Imports, signatures, type, trait,
impl and class headers, constants and comments are shown with their real line
numbers, and every function or method body that would hide at least six lines
is folded to one unnumbered line such as `… 30 lines folded (120-149)`. A
Python docstring stays visible, and a callback that only calls other functions
with callbacks, such as a `describe` block, is opened so that each test inside
it is folded on its own. A footer lists the folded ranges as a selector, for
example `read src/lib.rs:120-149,200-260`, and `src/lib.rs:1-` reads the whole
text. A file is read whole as before when it is shorter, does not parse
cleanly, is larger than 4 MiB, or when folding would hide less than a quarter of
its lines. A selector always returns the text. A program that builds the
tools itself can turn outlines off with `Read::with_outline(sandbox, false)`.

An outline carries a tag of its own: the letter `O` and four hex digits, so it
can never be mistaken for the four digits of the text's tag. `edit` accepts
that tag, works out the outline's folds again from the file and refuses any
operation that touches a folded line, naming the range to read first. An edit
made with an outline's tag returns the outline tag of the new contents and
says so, so a chained edit still keeps off the folded lines. Reading a range
returns the plain tag, which allows edits anywhere, as does the tag an edit
made with a plain tag returns. The tag is checked before anything else in the
call, so a stale tag is reported as such. Each kind of read is kept apart when old reads are
left out: an outline is only made out of date by another bare read of the same
path, never by a read of a range, and a read of a range never by an outline.

A section that leaves the tag out, or cites a tag that was never one of this
file's, is not refused when the file is exactly as it was when the model last
got its plain tag: crab keeps the plain tags each `read`, `edit` and `write` of
the conversation gave for a file, and uses the latest when it still matches the
file, as the model could have copied it. A tag of an earlier state of the file
the model saw is still stale, and a file the model was never given a tag for,
or one that changed since, still needs the right tag.

A section whose tag is not the file's current one, an outline tag included, is
refused and nothing is written. The error says whether the file changed since
the tag was shown or the tag was never given for that file (for an outline tag,
that it is either), and carries the file's current whole-file tag and its
current text, numbered as `read` numbers it and clipped as `read` clips it, for
the lines each operation targets with three lines of context either side:
windows that touch are merged. That tag counts as given for those lines only:
a retry that cites it is accepted when every operation lies inside them, and
otherwise refused with the advice to `read` the file first; a `read` of the
file, or any later result that gives its tag, lifts the limit. When the lines
would pass 120, some are shown, no tag is given or noted, and the message says
to `read` the file. Operations that overlap are refused with the advice to
merge them into one operation, or for two `substitute`s on one line to use one
`replace`.

A successful `edit` answers with each file's new tag and a preview of what
changed: every changed region with one line of context either side, numbered as
`read` numbers it, at most 24 lines per file. What does not fit is left out
with a line such as `[... 17 more changed lines; read f.txt:34-51]`, so the
next edit can chain on the tag without a `read` unless it touches those lines.
A `grep` result is cut at 20,000 bytes, between a match and its context never
within, with a note saying how many of the matches found were shown; the tags
it lists are those of the files shown, and the data a script gets lists the
matches shown with `found` and `shown` counts.

`write` gives the new tag in its result, so an `edit` can follow without a
`read`. When it overwrites a text file of at least 20 lines and the new content
is at most twice as long and keeps at least 70% of it, counted as the lines
equal at the same position from the start plus from the end, the result also
says which lines of the old file differ, or after which line the new lines were
inserted when the old text is unchanged, and to `edit` next time; the write is
never refused for this.

### Changing part of a line

`{"op": "substitute", "line": 12, "find": "\"output\":128000", "text": "\"output\":129024"}`
swaps the exact text `find` for `text` within that line and keeps the rest of
the line byte for byte, so a long line is not retyped. `find` must occur in the
line exactly once, unless `"all": true` asks for every occurrence in the line
to be replaced, as in a rename; otherwise the call is refused, saying what the
line holds or how often `find` occurs in it, and nothing is written. A `find`
that starts and ends with a letter, digit or `_` matches only whole words, so
`ToolResult` does not match inside `ToolResults`, unless it occurs nowhere as
a whole word in the line.

### Merge conflicts

When the lines `read` returns include a merge conflict marker (`<<<<<<<`,
`|||||||`, `=======` or `>>>>>>>` at the start of a line), a note after them
lists every conflict in the file: its number, counting from 1 in file order,
its lines, and each side with its label and lines, the common ancestor's side
included for the diff3 and zdiff3 styles. A file with conflicts is never read
as an outline. `read src/lib.rs:conflicts` returns only the conflict blocks,
numbered, under the file's tag.

`edit` resolves a conflict by number without the model typing the block out:
`{"op": "resolve", "conflict": 2, "take": "theirs"}` replaces the whole block,
markers included, with one side, `ours`, `theirs`, `base` or `both` (ours then
theirs), or with `text` instead of `take`, where an empty text removes the
block. The number is checked against the tag like any other operation, so a
file changed since the read is refused rather than resolved in the wrong
place.

### Generated files

`edit`, `write` (when it would overwrite a file) and `ast_edit` refuse files
that a tool or package manager writes. A file counts as one when a comment in
its first 30 lines carries a generator's banner, such as `Code generated …
DO NOT EDIT`, any other line saying generated and do not edit or modify,
`@generated`, `This file was automatically generated` or `<auto-generated>`,
or when a comment in its first 10 lines says `generated by` protoc, gRPC, sqlc,
Swagger, OpenAPI Generator, FlatBuffers or Thrift. Comments are recognized in
the syntax of the file's extension: `#` in shell, Python, TOML and YAML, `//`
and `/* */` in C-like languages, only `<!-- -->` in Markdown, HTML and plain
text, so a Markdown heading or bullet never counts, and a passing mention such
as an id "auto-generated by the database" is no banner. A file also counts as
one when its name is a lockfile
(`Cargo.lock`, `package-lock.json`, `yarn.lock`, `pnpm-lock.yaml`, `go.sum` and
others) or one generators use (`*.pb.go`, `*_pb2.py`, `*.g.dart`,
`*.designer.cs` and others). The refusal names the evidence and tells the
model to change the source or the generator instead. When the user explicitly
asks for the file itself to change, the model sets `generated: true`: in the
file's section for `edit`, and as an argument of `write` and `ast_edit`. An
`ast_edit` over a directory leaves generated files unchanged and lists them.

### Mistyped paths

When `read` is given a path that does not exist, it looks for files in the
working directory, honoring `.gitignore`, whose path ends with the one given,
or matches it when case is ignored. If there is exactly one, it is read and the
result begins by saying which file was read instead; if there are several, the
error lists up to five. `edit` never follows such a path: its error names the
candidates. `write` refuses a new file whose directory does not exist when
existing files end with its path, and creates it anyway with `create: true`.

## Reading images, databases, archives and JSON

An image larger than 3.75 MB, or longer than 2000 pixels on a side, is not
refused but shrunk before it reaches the model: it is decoded, turned upright
by its EXIF orientation, scaled so its long side is at most 2000 pixels and
re-encoded, as PNG when it has transparent pixels and that stays small enough,
as JPEG at quality 80 otherwise. Lower JPEG qualities and then smaller sizes
are tried until it fits. The header names the original and shown sizes and
the factor to multiply coordinates by to map them back to the original.
Images that already fit are passed on unchanged; files over 64 MiB are
refused, and so is an image that must shrink but is more than 12000 pixels on
a side or whose pixels would take more than 256 MiB to decode, which is
checked from its header before any pixel is decoded, so a small file cannot
unpack into a huge bitmap. Shrinking scales by averaging blocks of pixels and
runs off the async runtime, for files and fetched URLs alike.

The text after a database, archive or JSON file's name and a `:` names what
to read inside it, and the usual line selectors page the result:

| Path                           | Result                                                    |
| ------------------------------ | --------------------------------------------------------- |
| `app.db`                       | tables and views, with row counts and `CREATE` statements |
| `app.db:users`                 | the schema and the first 50 rows, numbered from 1         |
| `app.db:users:51-100`, `:-20`  | other rows; `offset` and `limit` work too                 |
| `app.db:SELECT ...`            | a read-only query, paged the same way                     |
| `src.zip`                      | members with their sizes                                  |
| `src.zip:lib/a.rs:10-40`       | a member's text, numbered, without a tag                  |
| `src.zip:lib`                  | the members under a directory                             |
| `data.json:.items[0].name`     | the query's values, pretty-printed and numbered           |
| `data.json:.items[]:100-200`   | lines of that output                                      |

SQLite files are found by their header, whatever their name. The database is
opened read-only with `query_only` set, only `SELECT`, `WITH` and
`PRAGMA table_info` statements run, and a statement that would write is
refused. Every statement, the row counts of the table list and of a table
included, is interrupted at the 20-second deadline of the read, so the thread
running it stops too. Row ranges as large as the largest number are clamped,
not overflowed. Zip files are found by their header, tar files by their
header or `.tar` name, and gzipped tar files by a gzip header and a `.tar.gz`
or `.tgz` name. A member is unpacked only up to 32 MiB and a gzip stream only
up to 1 GiB, so a small archive cannot unpack into unbounded memory. The tar
stream is followed block by block as it is read, and a long name of more than
4096 bytes, an extended header of more than 64 KiB or a member path longer
than 4096 bytes is refused before it is loaded into memory. Binary members
are reported with their size; image and PDF members are shown as images and
PDF files are. A JSON file followed by a line selector such as
`data.json:20-40` is read as text, as before.

A JSON query is a small path language of `crab`'s own, not jq: a pipeline of
stages separated by `|`, each applied to every value the stage before it
yields. A stage is a path or a builtin:

- `.` is the value itself; `.name`, `."a key"` and `.["a key"]` take a key of
  an object, `.[2]` and `.[-1]` an element of an array, `.[2:5]` and `.[:-1]`
  part of an array or string, and `.[]` every element of an array or value of
  an object. Steps chain, as in `.items[0].name` or `.items[].tags[]`. A
  missing key or an index past the end gives `null`.
- `keys` (an object's keys, sorted, or an array's indexes), `length`, `type`,
  `first`, `last`, and `select(.path == literal)` or `select(.path != literal)`
  with a string, number, `true`, `false` or `null` literal.

Anything else, such as a function jq has but this language lacks, is refused
with the character it starts at. A query yields at most 100,000 values and
4 MB of output, and evaluation never recurses deeper than the query is long.
The document is parsed with a nesting limit of 128 levels, and a deeper one
is refused with a message saying so. A read inside a database, archive or
JSON file that takes more than 20 seconds is given up on and fails.
