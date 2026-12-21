# Tools

Every tool the agent can have, grouped by what it is for. `crab tools`
prints the built-in ones with the first sentence of each description; the
tools marked *sometimes* below appear only in some conversations and are not
in that list. How calls are checked, approved and cut is in
[how tool calls run](calls.md).

The columns:

- **Asks** says whether a call asks the reader first outside yolo mode, and
  what an "always allow" answer covers. See
  [tool calls and approvals](../concepts.md#tool-calls-and-approvals) and
  [permission rules](../extending/permissions.md), which can also stop or
  allow calls of any tool.
- **Plan** says whether plan mode allows the tool. Plan mode keeps every tool
  on the list but refuses calls to the others without running them. See
  [modes](../concepts.md#modes).

A few rarely used tools are hidden: they are not on the tool list sent with
each request, but `load_tools` names them, each with a one-line summary. See
[hidden tools](#hidden-tools).

## Files

| Tool       | What it does                                                                                     | Asks           | Plan | Detail                    |
| ---------- | ------------------------------------------------------------------------------------------------ | -------------- | ---- | ------------------------- |
| `read`     | Reads a file or folder; outlines of long code files; images, PDFs, SQLite, archives and JSON queries | no, for files  | yes  | [files](files.md)         |
| `edit`     | Changes files by line number against the tag of the last read, and resolves merge conflicts      | yes, per folder | no   | [files](files.md)         |
| `write`    | Creates a file or overwrites it whole                                                            | yes, per folder | no   | [files](files.md)         |
| `ast_edit` | Rewrites code by syntax tree across files                                                        | yes, per folder | no   | [files](files.md#generated-files) |

An `edit` insert at line 0 puts text at the top of a file. A file whose every
operation is such an insert needs no tag, so a line can be added to the top of
files that were never read.

The text of an `edit` operation is its lines with newlines between them, so
each newline at its end adds a blank line: `"x\n\n"` is the line `x` and two
blank lines.

After `edit` and `write`, the file is formatted and its diagnostics are added
to the result; see [language services](../language-services.md).

## Search

| Tool       | What it does                                                         | Asks | Plan |
| ---------- | -------------------------------------------------------------------- | ---- | ---- |
| `grep`     | Searches file contents with a regular expression                     | no   | yes  |
| `glob`     | Finds files by glob pattern                                          | no   | yes  |
| `ast_grep` | Searches code by syntax tree, ignoring formatting and comments       | no   | yes  |

A `grep` result of 20 matches or fewer says which function each match in a
code file is in, as `path:line in name:text`, so that matches that look alike
can be told apart without reading the file. A match in a JSON or YAML file
names the key it stands under the same way, such as `models.json:918 in zai:`.
A match on the line a function starts on, outside any function or key, or in
any other file is shown as `path:line:text`.

With `before` or `after` (each at most 100), a `grep` result also shows that many
lines of context around each match, as `path-line-text`, with `--` between
groups that are not adjacent; the `limit` counts matches only.

## Code intelligence

| Tool  | What it does                                                                                                   | Asks                                 | Plan                           | Detail                                                  |
| ----- | -------------------------------------------------------------------------------------------------------------- | ------------------------------------ | ------------------------------ | ------------------------------------------------------- |
| `lsp` | Asks a file's language server for definitions, references, implementations, hovers, symbols, diagnostics and code actions, renames a symbol across files, applies code actions, formats files, moves a file with its imports, and shows and restarts the servers | for changes, per action (`lsp rename`, `lsp code_actions`, `lsp format`, `lsp rename_file`) | yes, but changes only as dry runs | [language services](../language-services.md#the-lsp-tool) |

## Shell

| Tool   | What it does                                                                                       | Asks          | Plan | Detail             |
| ------ | -------------------------------------------------------------------------------------------------- | ------------- | ---- | ------------------ |
| `bash` | Runs a shell command in the working folder; condenses noisy output; `background: true` returns a handle at once, and `watch` reports the matching lines of its output as they come; `tests: true` marks a run of the project's tests, which runs with `pipefail` so its exit code says whether they passed | yes, per command | no   | [calls](calls.md), [background runs](../concepts.md#background-runs) |
| `wait` | Watches the background `bash` commands and `task` subagents: `wait` (the default) blocks until the next ends and returns its result, `list` lists them, `output` reads what a command printed so far, `cancel` stops one | `cancel` only | yes, but not `cancel` | [background runs](../concepts.md#background-runs) |
| `eval` | Runs Python or JavaScript in a kernel that keeps its state between calls | yes, per language | no   | [eval](eval.md)    |

## Web

| Tool         | What it does                                                                      | Asks              | Plan | Detail                                  |
| ------------ | --------------------------------------------------------------------------------- | ----------------- | ---- | --------------------------------------- |
| `read`       | Given a URL, `pr://`, `issue://` or `gh://` path, reads a web page or GitHub      | yes, per site     | yes  | [web and GitHub](web-and-github.md)     |
| `web_search` | Sends one query to a search service and returns ranked results                    | yes, all searches | yes  | [web and GitHub](web-and-github.md)     |
| `github`     | Views, diffs and checks out pull requests, views issues, searches GitHub and waits for Actions runs, through `gh` | yes; checkout apart | yes, but not `pr_checkout` | [web and GitHub](web-and-github.md#the-github-tool) |
| `dependency_audit` | Gives the kept audit of the project's lockfiles, or audits them against the OSV vulnerability database and the package registries when there is none: vulnerable packages with CVEs and fixed versions, and outdated or deprecated direct dependencies | yes, when it audits | yes | [configuration](../configuration.md) |

## Debug

| Tool    | What it does                                                                    | Asks                        | Plan | Detail              |
| ------- | ------------------------------------------------------------------------------- | --------------------------- | ---- | ------------------- |
| `debug` | Drives lldb-dap, gdb, Delve or debugpy over the Debug Adapter Protocol          | when launching or attaching | no   | [debugging](debug.md) |

## Script

| Tool     | What it does                                                                                        | Asks                     | Plan                        | Detail               |
| -------- | --------------------------------------------------------------------------------------------------- | ------------------------ | --------------------------- | -------------------- |
| `script` | Runs a short JavaScript program that calls the other tools; only what it prints and returns comes back | each call, as if direct | yes, calling only what plan mode allows | [scripts](script.md) |

## Subagents

| Tool            | What it does                                                                                 | Asks | Plan                       | Detail                     |
| --------------- | -------------------------------------------------------------------------------------------- | ---- | -------------------------- | -------------------------- |
| `task`          | Runs up to 32 subagents on self-contained assignments, optionally in worktrees or the background | no   | yes, with read-only subagents | [subagents](subagents.md) |
| `agent_spawn`   | Starts a named long-lived subagent that keeps its conversation across turns                     | no   | yes, with read-only subagents | [long-lived subagents](subagents.md#long-lived-subagents) |
| `agent_send`    | Sends a follow-up message to a live long-lived subagent                                          | no   | yes, to read-only subagents | [long-lived subagents](subagents.md#long-lived-subagents) |
| `agent_wait`    | Blocks for the next reply of a long-lived subagent, with a timeout                               | no   | yes  | [long-lived subagents](subagents.md#long-lived-subagents) |
| `agent_kill`    | Ends a long-lived subagent                                                                       | no   | yes  | [long-lived subagents](subagents.md#long-lived-subagents) |
| `agent_list`    | Lists the long-lived subagents and how each stands                                               | no   | yes  | [long-lived subagents](subagents.md#long-lived-subagents) |
| `crew_tasks`    | *Sometimes.* The task list the main agent and its long-lived subagents share: add, list, claim, done, release, assign | no   | yes  | [crews](subagents.md#crews) |
| `crew_message`  | *Sometimes.* Sends a short message from one long-lived subagent to another, to all of them or to the main agent | no   | yes  | [crews](subagents.md#crews) |
| `crew_members`  | *Sometimes.* Lists the crew to one of its long-lived subagents                                   | no   | yes  | [crews](subagents.md#crews) |
| `submit_result` | *Sometimes.* Hands a subagent's typed result back, checked against the call's `output_schema` | no   | yes                        | [subagents](subagents.md) |

`submit_result` is given only to a subagent asked for a typed result.
`crew_message` and `crew_members` are given only to long-lived subagents, and
`crew_tasks` to them and to the main agent once it has started one.

## Memory

| Tool            | What it does                                                         | Asks | Plan | Detail             |
| --------------- | -------------------------------------------------------------------- | ---- | ---- | ------------------ |
| `remember`      | Saves one durable fact or lesson for later conversations             | no   | yes  | [memory](../memory.md) |
| `memory_search` | Searches the saved memories of the project and the user              | no   | yes  | [memory](../memory.md) |
| `memory_edit`   | Corrects or forgets a memory by id                                   | no   | yes  | [memory](../memory.md) |

None of the three exists with the `memory` setting off or `OMC_MEMORY=0`.

## Conversation control

| Tool             | What it does                                                                                  | Asks | Plan | Detail |
| ---------------- | --------------------------------------------------------------------------------------------- | ---- | ---- | ------ |
| `ask`            | Asks the reader a form of questions and waits for the answers                                 | no   | yes  | [`Inquire`](../wire-protocol.md#inquire) |
| `show`           | *Sometimes.* Puts a Mermaid diagram or a self-contained HTML prototype in front of the reader and goes on without waiting; given only to a client that set `exhibits` in `Open` | no   | yes  | [`Show`](../wire-protocol.md#show) |
| `todo`           | Keeps the todo list the reader sees, sent to the client as `Plan`                              | no   | yes  | [troubleshooting](../troubleshooting.md) |
| `set_title`      | *Sometimes.* Names the conversation; given only while it has no name                          | no   | yes  | [history](../concepts.md#history-saved-and-reopened-by-id) |
| `goal`           | Reads the goal, pauses it when blocked on the reader, or ends it as achieved; nothing else ends goal mode | no   | yes  | [goals](../goals.md) |
| `exit_plan_mode` | Hands the plan to the reader for approval and ends plan mode when approved, in the same context or a fresh one; saves every plan; refused outside it | no   | only | [plans](../concepts.md#plans) |
| `skill`          | Loads a skill's instructions; listed even when there are no skills                             | no   | yes  | [skills](../extending/skills-and-agents.md#skills) |
| `load_tools`     | *Sometimes.* Hands over the description and parameters of hidden tools so they can be called   | no   | yes  | [hidden tools](#hidden-tools) |
| `context_notes`  | Reads or replaces the conversation's notebook, which is saved with it                          | no   | yes  | [context management](../concepts.md#context-management) |
| `new_context`    | Starts a fresh context window holding only the notebook                                       | no   | yes  | [context management](../concepts.md#context-management) |
| `checkpoint`     | *Sometimes.* Marks a point before a long investigation                                        | no   | yes  | [context management](../concepts.md#context-management) |
| `rewind`         | *Sometimes.* Replaces everything since the checkpoint with a report; files are not restored   | no   | yes  | [context management](../concepts.md#context-management) |
| `recall`         | *Sometimes.* Reads back tool output or messages that pruning or compaction left out           | no   | yes  | [long conversations](../long-conversations.md) |

`checkpoint` and `rewind` exist with the `checkpoints` setting on. `recall`
is on the main agent's list from the first turn, so that the list never
changes, and answers once something has been left out.

## Hidden tools

Some tools are hidden from the tool list to keep it, and the prompt, short.
A hidden tool is still the agent's: `load_tools` names every hidden tool with
the first sentence of its description, and when the model calls it with the
names it wants, it returns their whole descriptions and parameter schemas.
The model then calls them by name like any other tool. Their calls are checked
against the schema, put to the permission rules, asked about, shown to the
hooks and scheduled exactly as calls of listed tools are; a call made without
loading the tool first runs too, as long as its arguments fit; when they do
not, the error ends with the tool's description and parameters as `load_tools`
would show them, so the retry needs no lookup. The system
prompt's tool list names hidden tools too, each marked as needing `load_tools`
first.

A loaded tool's description and schema are an old tool output like any other:
when the conversation is pruned or compacted they go, and the note that
replaces them names the tools and says to call `load_tools` with the same names
again; a compaction's summary ends with a line naming the tools that had been
loaded.

Hiding never changes the tool list in the middle of a conversation, so it
keeps the [prompt cache](../long-conversations.md#prompt-cache): the hidden
tools, and `load_tools` with its list, are fixed when the tool list is made,
on the first turn, and loading a tool only adds a tool result to the
conversation. A tool server that connects later is not added to that list, and
what the first turn hid stays hidden whatever the tools weigh later.
`load_tools` exists only when some tool is hidden.

By default these are hidden:

| Tool            | Why                                                        |
| --------------- | ---------------------------------------------------------- |
| `agent_*`       | Long-lived subagents are rare; `task` covers most delegation |
| `ast_edit`      | Rewrites by syntax tree are rare; `edit` covers most edits |
| `ast_grep`      | Searches by syntax tree are rare; `grep` covers most       |
| `debug`         | Driving a debugger is rare, and its description is long    |
| `eval`          | A kept Python or JavaScript kernel is rare; `bash` runs one-off scripts |
| `github`        | `read` covers pull requests, issues and files; actions and searches are rare |
| `lsp`           | A language server answers better than `grep`, but only where one is installed for the project; the tool is hidden unless the client or the program running the conversation has one, or a server of crab's own is installed for a language the project's files say it is written in; the system prompt tells the model to load it first when it is hidden |
| `mcp_resources` | Tool-server resources are seldom needed                    |
| `memory_edit`   | Correcting a memory is rare                                |

`task`, `script`, `wait` and `recall` stay on the tool list however long they
are: delegation, scripts and background runs are how work is organised, and
`recall` is how a reduced conversation is read back. Their descriptions say
what the arguments do and leave out what the system prompt already says.

`OMC_DEFERRED_TOOLS` changes the set: a comma-separated list of tool names and
of name prefixes ending in `*`, with `default` standing for the set above.
`OMC_DEFERRED_TOOLS=default,mcp__*` hides every tool-server tool as well,
`OMC_DEFERRED_TOOLS=debug,web_search` hides only those two, and `0` (or an
empty value, `none`, `off`) hides nothing. `load_tools`, `exit_plan_mode` and
`submit_result` are never hidden. See [configuration](../configuration.md).

Subagents hide the same tools among the ones they get, except those their
kind's definition names, with a `load_tools` of their own when any is left. A
script's description gives the signatures of listed tools only and names the
hidden ones, a tool server's as one `mcp__<server>__*` with their number; a
script can call them like the rest as `tools.<name>(args)` without loading
them first, since loading only shows their parameters. `crab tools` lists
hidden tools with the rest, and `load_tools` when some are hidden.

## Tool-server tools

Tools of the [tool servers](../extending/mcp.md), the ones the client passes
in `Open` and the ones set up in files, are added beside these as
`mcp__<server>__<tool>`. Every call asks, the scope being that one tool, and
plan mode refuses them.

### Hidden by weight

A tool server's tools come with long descriptions and schemas, which every
request of the conversation carries again. When the descriptions and schemas
of all the tool-server tools together weigh more than 8,000 tokens (the name
and description counted as four bytes to a token, the JSON schema as three,
since JSON takes more tokens), whole servers are hidden, the heaviest first and
by name among equals, until what is left on the tool list fits; lighter
servers stay loaded. Nothing is hidden for weight when the total is within the
budget, or when `OMC_DEFERRED_TOOLS` is set.

Hidden tool-server tools are listed in `load_tools` under the name of their
server, one line each with the first sentence of the description, cut at 100
characters:

```text
Tool server `browser`, 28 tools; `mcp__browser__*` loads them all:
- `mcp__browser__click`: Click an element, given by `ref` or `selector`, or a point.
```

The system prompt's tool list has one line per server rather than one per
tool, marked as needing `load_tools` first. The model loads a whole server in
one call with a name ending in `*`, `load_tools` with
`{"names": ["mcp__browser__*"]}`, or single tools by their names; any name
ending in `*` loads every hidden tool that starts with it.

Setting `OMC_DEFERRED_TOOLS` to anything, `default` included, turns the weight
rule off, in both directions: `OMC_DEFERRED_TOOLS=default` keeps every
tool-server tool on the tool list however heavy, and
`OMC_DEFERRED_TOOLS=default,mcp__*` hides them however light.

Subagents never have tool-server tools on their tool list, whatever the
weight: each starts with its own copy of the whole prefix, and most never use
them. A subagent whose kind has `load_tools` (every kind that lists no tools)
loads them like the main agent. A kind that lists tools gets exactly those on
its tool list, loaded, even a tool hidden by default or one of a tool server,
and `load_tools` only when something it may use is still hidden; so `scout`,
which lists `ast_grep`, has `ast_grep` loaded.

When a server offers resources, `mcp_resources` comes with them: without a
`uri` it lists the resources and templates of every server, or of `server`;
with one it reads that resource. It only reads, so it never asks and plan
mode allows it.

## What subagents and scripts do not get

A client can deny any tool by name in `Open`; a denied tool is given to no
one, subagents and scripts included.

**Subagents** never get `exit_plan_mode`, `ask`, `show`, `todo`, `context_notes`,
`new_context`, `checkpoint`, `rewind`, `wait`, the `agent_*` tools, `debug`, `set_title`, `goal`,
`remember` or `memory_edit`: the tools that talk to the reader, steer the
conversation, change memory, or hold state that belongs to the conversation.
They get a `task` tool of their own, which cannot start background runs, only
above the deepest level of subagents allowed (see
[nesting](subagents.md#nesting)). Their `bash` cannot start background runs. A
kind whose definition lists tools gets only those. In plan mode subagents get
only the tools plan mode allows. Subagents and scripts do get `lsp`; in plan
mode it is the copy that refuses changes other than dry runs.

**Scripts** never get `script` itself, `task`, the `agent_*` tools, `ask`, `show`, `exit_plan_mode`,
`todo`, `context_notes`, `new_context`, `checkpoint`, `rewind`, `wait`,
`set_title`, `goal`, `submit_result`, `recall`, `skill`, `remember`,
`memory_edit` or `load_tools`. A subagent's script calls only that subagent's tools. See
[scripts](script.md).
