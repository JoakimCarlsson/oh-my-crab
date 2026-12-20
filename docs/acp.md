# Agent Client Protocol

`crab acp` makes crab an agent of the [Agent Client Protocol](https://agentclientprotocol.com)
(ACP), so that an editor or other client that speaks ACP can drive crab without
knowing crab's own [wire protocol](wire-protocol.md). It speaks ACP protocol
version 1 as JSON-RPC 2.0, one message per line, on standard input and output.
Nothing but those messages is written to standard output; diagnostics go to
standard error. The process ends with status 0 when standard input ends, after
closing every session.

```text
crab acp [--provider <id>] [--model <id>] [--yolo]
```

- **`--provider <id>`** opens every session with that provider, one of the ids
  `crab providers` lists, and offers only its sign-in methods. Without it a
  session uses the first provider the user is signed in to, and when there is
  none it fails with -32000, which a client answers by authenticating. The
  provider signs in as for `serve`: a key in the environment, or a login made
  with crab's own means (see
  [getting started](getting-started.md#sign-in-to-a-provider) and
  [Signing in](#signing-in)).
- **`--model <id>`** starts sessions with that model; without it the provider's
  default. The client can change it afterwards, see
  [Settings, modes and models](#settings-modes-and-models).
- **`--yolo`** runs the tools that change things without asking. Without it
  crab asks the client for each approval, as described below.

## Methods

| Method | What crab does |
| ------ | -------------- |
| `initialize` | Answers with protocol version 1, its capabilities, `agentInfo` (`crab` and its version) and the `authMethods` its client can use. |
| `authenticate` | Signs in through the client's reader, for the method crab runs itself; see [Signing in](#signing-in). |
| `session/options` | Answers the config options a session would start with, without starting one. |
| `session/set_title` | Names a session, open or saved, and answers with the title stored. |
| `session/new` | Opens a conversation in `cwd` and answers with a new `sessionId`, `configOptions`, `modes` and `models`. |
| `session/load` | Opens the saved conversation named `sessionId`, replays it, then answers with `configOptions`, `modes` and `models`. |
| `session/resume` | Opens the saved conversation named `sessionId` without replaying it, and answers as `session/load` does. |
| `session/list` | Lists the saved sessions, newest first, optionally of one `cwd`, in pages. |
| `session/close` | Ends one session on the connection. |
| `session/delete` | Deletes a saved session. |
| `session/prompt` | Runs one turn and answers with its `stopReason`. |
| `session/cancel` | Notification: stops the session's running turn. |
| `session/set_config_option` | Changes a setting; answers with every config option as it now stands. |
| `session/set_mode` | Changes the session's mode. For clients that predate config options. |
| `session/set_model` | Changes the session's model. For clients that predate config options; this method is still unstable in the protocol. |

Any other method is answered with error -32601. A line that is not JSON is
answered with -32700, a message that is not a JSON-RPC 2.0 request,
notification or response with -32600, and parameters a method cannot use with
-32602. Notifications for methods crab does not know are ignored.

### Capabilities

`initialize` reports:

- `loadSession`: true.
- `promptCapabilities`: `embeddedContext` true, `image` true, `audio` true.
- `mcpCapabilities`: `http` true, `sse` true.
- `sessionCapabilities`: `list`, `resume`, `close`, `delete`, `options`,
  `title`, `additionalDirectories` and `systemPrompt` (which takes `append`
  only); see [Saved sessions](#saved-sessions) and the paragraphs after
  [Sessions](#sessions).
- `authMethods`, for the client that is connected; see
  [Signing in](#signing-in).

### Sessions

Each session is one crab conversation, opened as `Open` does in the
[wire protocol](wire-protocol.md): the working folder is the `cwd` of the
request, which must be an absolute path, the conversation is saved under the
session id (so `session/load` can find it, and `crab history <id>` prints it),
and crab's own language services are used. Several sessions may be open on one
connection; every message carries its `sessionId`.

`mcpServers` become the conversation's tool servers: an entry without a `type`
is a program crab starts (`command`, `args`, `env`), one of type `http` is an
address it connects to (`url`, `headers`), and one of type `sse` is an address
it connects to over the older event stream transport, which the wire protocol
calls `Sse` (see [tool servers](extending/mcp.md)). Any other type is refused
with -32602.

An opening that fails is answered with a JSON-RPC error carrying the reason;
a signed-out account is error -32000 (`auth_required`).

`session/load` takes the same parameters as `session/new` plus the `sessionId`.
Before it answers, crab sends the saved conversation as `session/update`
notifications: a `user_message_chunk` for each past prompt, followed by what the
agent did for it as the updates below, and the conversation's name. Crab's saved
conversations keep each reply as one chunk, so a replayed message arrives
whole. A session that is already open on the connection cannot be loaded again.

After a session is created or loaded, crab sends an `available_commands_update`
listing the commands and skills the agent offers behind a slash. A prompt that
starts with `/` is sent to crab as written, so `/compact` works as it does
elsewhere.

A session can be set up with more than a folder, each as the protocol shapes it
and each with its capability in `sessionCapabilities`; they and the methods
after them, and the authentication methods, are in the schema of protocol
version 1 on agentclientprotocol.com as read on 19 December 2026, none marked
unstable:

- `additionalDirectories` (`additionalDirectories`): more workspace folders the
  agent may read and work in beside `cwd`, each an absolute path of a folder
  that exists, else -32602. Crab does not save them: send them again on
  `session/load` and `session/resume`, and they are not in `session/list`.
- `systemPrompt` (`systemPrompt`): `{ "content": [text blocks], "mode":
  "append" }`, which crab adds to its own instructions for this opening and
  does not save, so it too is sent again on load and resume. Another `mode`
  such as `override`, a block that is not text, no blocks or blank text is
  refused with -32602 before anything opens.
- `configOptions` (`options`): initial values for config options, `{ configId,
  value }` entries, with `type` `boolean` for a boolean value. An entry that is
  not an object with a `configId`, whose value is not a string (or a boolean
  for `type` `boolean`), or that repeats an id, is refused with -32602 before
  anything opens; an entry that names no option crab has, or a value the option
  does not allow, is ignored, as the protocol says, so what the response shows
  is what the session has. On `session/new` the entries are what the
  conversation is opened with (the model through the opening's model, the rest
  as its defaults), each checked against what the conversation would offer
  with the entries before it; on `session/load` and `session/resume`, where
  what was chosen in the saved conversation wins over defaults, they are set
  after it opens, one at a time, before the response.

`session/options` (`options`) answers `configOptions`, and `modes` for clients
that predate them, that a session would start with, without opening a
conversation, so nothing runs and nothing is saved. It takes `cwd`, which must
be absolute, optionally `additionalDirectories`, and optionally a `sessionId`.
Without one it is what a conversation opened with the provider and model of
`crab acp`'s flags would offer, from the model catalog crab keeps: a model that
only the signed-in account has is not among the values, and what a project's
files say counts only when the project is trusted. With one it is what the saved
session was last offered, with the choices made in it, which loading it would
show; a session nothing is saved under is -32002. With no `--provider` and no
provider signed in it is -32000.

`session/set_title` (`title`) names a session, and answers with the title it
stored, which is the title with its ends trimmed and runs of white space made
one space; a title that is empty then is -32602. A session open on the
connection is renamed through crab, the answer waits for crab to report the
name, and the `session_info_update` that follows is the one a name the agent
gives would send; a session that is only saved is renamed in its file; a
session nothing is saved under is -32002, and one another process has open is
refused with an error saying so, which crab will not overwrite.

### Turns

`session/prompt` turns the content blocks into one crab prompt:

- text blocks are kept as written;
- a `resource_link` to a `file://` address is attached as a file; any other link
  becomes a line naming it;
- an embedded text resource becomes its address followed by its contents in a
  fenced block; an embedded binary resource is mentioned by address only;
- an `image` or `audio` block is attached as a file, see [Images](#images) and
  [Audio](#audio);
- blocks are separated by a blank line.

While the turn runs crab sends `session/update` notifications:

| Crab | ACP update |
| ---- | ---------- |
| the agent's words | `agent_message_chunk` |
| the agent's reasoning | `agent_thought_chunk` |
| a tool call | `tool_call` the first time, then `tool_call_update`, with `kind`, `status`, `title`, `content`, `locations` and `rawInput` where crab knows them |
| the plan | `plan`, with every step `medium` priority |
| the commands behind a slash | `available_commands_update` |
| how full the context is, and what the conversation has cost | `usage_update`: `used` and `size` in tokens, and `cost` in US dollars when crab knows the models' prices |
| the conversation's name | `session_info_update` with its `title` |
| settings that changed by themselves | `config_option_update`, and `current_mode_update` when the mode changed |

A tool's `kind` is the one crab reports (`read`, `edit`, `search`, `execute`,
`fetch`), `think` for the plan tools, otherwise `other`. A file change is sent
as `diff` content with an absolute path, and its file as a location. Text a
tool printed is `content` text. Crab has no separate input for a
tool call, so `rawInput` is sent only for a command (`command`), a search
(`query`) and a fetch (`url`), and holds what the call works on.

Everything else crab reports, such as model fallbacks and fusion plans, has no
ACP counterpart and is not sent. A failure that happens while a turn is already
under way is written to standard error; the turn goes on.

The prompt request is answered when the turn ends:

- `stopReason` `end_turn` when it finished;
- `stopReason` `cancelled` when the client sent `session/cancel`, whatever else
  the turn then did;
- a JSON-RPC error with the reason when the turn failed, before it started or
  with a reason when it finished (-32603), or -32000 when the account is
  signed out.

Only one turn runs in a session at a time; a second `session/prompt` for it is
refused with -32600.

### Images

An `image` block that carries `data` is decoded and saved as a file in a folder
of the session's own, `oh-my-crab/acp/<session id>` under the user's cache
folder, and attached to the prompt like any other file, so the model is shown
it as crab shows the images it reads. The folder is removed when the session
closes, which also happens when standard input ends. The `mimeType` must be
`image/png`, `image/jpeg`, `image/gif` or `image/webp`, the data must be base64
of such an image, and the image must not be larger than crab accepts (larger
pictures are shrunk for the model, as `read` shrinks them); anything else is
refused with -32602 and the reason. An image block without data whose `uri` is
a `file://` address is attached as that file. A model that cannot take images
is told the image is attached and cannot be shown.

### Audio

An `audio` block is saved and attached exactly as an image is: base64 `data`
and a `mimeType`, saved in the session's folder with the extension of its
format. The formats are those crab plays to a model, which `omc_tools` lists:
`audio/wav` (also named `audio/x-wav` or `audio/wave`) and `audio/mpeg` (also
`audio/mp3`), up to 10 MiB, and the bytes must be what the type says; anything
else, and a block without data, is refused with -32602 and the reason. A model
whose catalog entry lists audio input is played the audio with the prompt;
for any other model the prompt says the audio is attached and could not be
played.

### Settings, modes and models

Crab reports what can be changed about a conversation as settings (see
[wire protocol](wire-protocol.md)). They reach an ACP client in three forms,
kept in step:

- **`configOptions`** in the `session/new` and `session/load` responses: one
  `select` option for each setting that has values to pick, in crab's order,
  with the setting's id as the option's id and its picks as the values. The
  category of a setting is `model`, `mode` or `thought_level` for those three
  (the model, the mode that picks asking, running freely or planning, and the
  effort), and `_crab_` followed by crab's own category for the others, such as
  the prompt cache or memory; a client may ignore categories it does not know.
  `session/set_config_option` with a `configId` and a `value` that is one of
  the option's values changes the setting and answers with the whole list once
  crab has reported the change. A setting that can only be on or off, such as
  the memory or the prompt cache's warming, is offered as a `boolean` option to
  a client that says it takes them (`clientCapabilities.session.configOptions.boolean`),
  whose `value` is then `true` or `false`; to any other client it is a select
  of `on` and `off`, and a boolean or a pick for the wrong kind of option is
  refused with -32602.
- **`modes`** and **`session/set_mode`**, from the setting of the mode
  category, with `current_mode_update` when the mode changes by itself, such as
  when a plan is approved.
- **`models`** and **`session/set_model`**, from the setting of the model
  category.

A setting that changes by itself, or because a prompt such as `/plan` was
sent, is told with a `config_option_update` holding the whole list. An unknown
id, or a value that is not one of the setting's values, is refused with
-32602. A change crab refuses, such as one a hook blocks, fails the request
with the reason, and one crab does not report within thirty seconds fails it
too.

### Saved sessions

Every session is saved in crab's own folder under its id, and a few methods
work on what is saved (crab's capabilities `sessionCapabilities.list`,
`resume`, `close` and `delete`, and `loadSession` for `session/load`):

- **`session/list`** lists the saved sessions, newest change first. The
  optional `cwd` (an absolute path) lists only those opened in that folder.
  Each entry has `sessionId`, `cwd`, `updatedAt` (an ISO 8601 time in UTC, to
  the second, of the last change) and, when the conversation has a name,
  `title`. ACP requires a `cwd` for every entry, so a conversation saved
  before crab recorded its folder is left out. A page holds at most 50
  sessions, a size that fills a picker in one request and keeps the message
  small; when more follow, `nextCursor` names where the page ended, by the time
  and id of its last session, so that the next page continues from the same
  place even if sessions were saved or deleted meanwhile. A cursor crab did
  not give is refused with -32602. A session that is open in another process
  is listed like any other.
- **`session/load`** opens a saved session and replays it; **`session/resume`**
  opens it without replaying it, for a client that has the conversation
  already. Both answer with `configOptions`, `modes` and `models`, fail when
  the session is already open on the connection, and, for an id nothing is
  saved under, start an empty session with it.
- **`session/close`** ends one session on the connection: the turn that runs
  in it is stopped, and its prompt request answers `cancelled`; its terminals
  are released, its conversation is closed and its images are removed. The
  session can be loaded or resumed again afterwards.
- **`session/delete`** removes a saved session and what crab kept for it. A
  session that is open on this connection is closed first, since asking to
  delete it settles that it is not wanted; one open in another process is
  refused with an error carrying the reason, and one nothing is saved under is
  deleted quietly.

The protocol published these methods and their capabilities in its stable
schema; `session/set_model` and `models` are the only unstable parts crab uses.

### Approvals

Unless `--yolo` is given, crab asks before a tool that changes things runs. It
sends the client `session/request_permission` for the tool call that waits: crab
reports a call and then waits for its approval before it reports the next, so
the request carries the `toolCallId` of the latest call that has not finished
(preferring the one that runs the same command), with status `pending` and no
other field but the plan when it is a plan to approve. Only when no call is
open, as for a trust request, does it describe a tool call of its own, with an
id starting `permission-`. It has an option for each answer crab offers:
allowing once is `allow_once`, allowing always `allow_always`, and refusing
`reject_once`. The option the client selects is crab's answer. A cancelled
outcome, or an error, declines.

`session/cancel` stops the turn and declines the session's approvals that are
still waiting; the client should answer those requests as cancelled.

When a project brings hooks, instruction files, skills or agents that crab
leaves out until the project is trusted (see [project trust](extending/project-trust.md)),
crab asks the same way with three options: trust for this conversation, always
trust, and do not trust. Cancelling leaves the question open.

Crab's requests for the client's language services are answered as
unsupported, and crab uses its own.

### Questions from the agent

The agent's `ask` tool puts one or more questions to the reader, each with a
header, the question, alternatives that have a label and what they mean, and
whether several may be picked. Crab asks them of the client in one of two ways,
tied to the `ask` tool call, which is the call that is open when the questions
arrive.

**As a form**, when the client's `initialize` has `clientCapabilities.elicitation.form`.
This follows the elicitation page and the `elicitation/create` schema of ACP
protocol version 1 on agentclientprotocol.com, as read on 19 December 2026,
where it is not marked unstable. All the questions go in one request with
`mode` `form`, the `sessionId` and the `toolCallId` of the `ask` call, and a
`requestedSchema` whose properties are, for question *n*:

- `q<n>`: for a single choice a string with `oneOf` of `{ const, title,
  description }` for each alternative, for a question that allows several an
  array whose `items` are `anyOf` the same; its `title` is the header (the
  question when there is none) and its `description` the question;
- `q<n>_other`: a string titled "Other", where the reader may say something
  else, which crab passes on as the answer typed in place of the choices.

No property is required, so the reader can leave a question unanswered. The
`message` is the question when there is one, otherwise a line saying how many
there are. An `accept` answer is read property by property, a value that is not
one of the alternatives counting as no answer; `decline`, `cancel` and an error
abandon the whole form.

**As permission requests**, for any other client: one
`session/request_permission` for each question, in order, after the last of
which the answers are given to the agent together. The question is the title of
the tool call, which also carries, as text, the header, "question *n* of *m*"
and what each alternative means; each alternative is an option named by its
label with the kind `allow_once`, which is the kind that fits choosing one
thing among several without judging it, and a last option, `Skip this question`
with the kind `reject_once`, leaves it unanswered. Only one answer can be given
this way, so a question that allows several asks for one and says so, a reader
cannot type an answer of their own, and a question with no alternatives to
choose from is not asked. A cancelled outcome, an error or `session/cancel` at
any point abandons the whole form, whatever was answered before.

The agent reads an abandoned form as `The user cancelled the questions.` and a
question left unanswered, by a skip or because it was not asked, as
`<question>: the user did not answer`, so it can tell the two apart. A form
still being asked when the turn is cancelled is dropped.

### The client's files

When the client's `initialize` says `fs.readTextFile` or `fs.writeTextFile`,
crab opens the session so that the harness asks the client for the files the
agent reads and has it write the files the agent writes (see `File` in the
[wire protocol](wire-protocol.md)):

- a read of a text file is `fs/read_text_file` with `sessionId`, `path`, and
  `line` and `limit` when crab asks for a part; the `content` the client
  answers is what the agent reads, unsaved editor changes included. An error
  answer makes crab read the file from the disk instead;
- a write is `fs/write_text_file` with `sessionId`, `path` and `content`, and
  nothing is written to the disk by crab: an error answer fails the agent's
  tool call.

A client that offers only one half gets the other half as if it had offered
neither: without `readTextFile` crab reads the disk, and without
`writeTextFile` crab itself writes the file, creating its folders, and tells
the agent it was written. Crab waits thirty seconds for an answer. A request the
client is still working on when the session ends is dropped, and so is the
answer to one the turn no longer waits for.

### The client's terminals

When the client's `initialize` says `terminal: true`, the foreground `bash`
commands of the agent run in terminals of the client, as the `Terminal`
requests of the [wire protocol](wire-protocol.md) say, each as the ACP method
of its name:

| Crab asks | ACP request |
| --------- | ----------- |
| to run a command | `terminal/create` with `command`, `args`, `env` as `{name, value}` pairs, `cwd` and `outputByteLimit` |
| for the output | `terminal/output`; the answer's `output`, `truncated` and `exitStatus` (`exitCode`, `signal`) are crab's |
| to wait for the end | `terminal/wait_for_exit`; the `exitCode` and `signal` answered |
| to stop the command | `terminal/kill` |
| to free the terminal | `terminal/release` |

Each request carries the `sessionId`. Crab releases every terminal itself, and
one the session leaves behind when it closes is released then. As soon as a
terminal exists the call's `tool_call_update` carries `{ "type": "terminal",
"terminalId": ... }` as its content, so the client shows the live terminal; the
later updates of the call keep it, and carry the text the command printed only
when the call failed. A subagent's call is reported under its nested id, the
terminal's report included.

A client that does not say it has terminals gets crab's own shell, as before.

### Signing in

Crab signs in to a provider with a login it keeps in its own folder (see
[getting started](getting-started.md#sign-in-to-a-provider)). A session that
finds no login fails with -32000 (`auth_required`), and so does one opened
without `--provider` when the user is signed in to no provider; with no
`--provider`, a session uses the first provider the user is signed in to, in
the order of `crab providers`.

`initialize` lists the ways to sign in in `authMethods`, for the provider
`--provider` names, or for every provider that has anything to sign in to, the
one the user is signed in to first, in the two shapes the protocol has:

- a **terminal** method, `login-<provider>`, for a client that says
  `clientCapabilities.auth.terminal`: its `args` are `login` and the provider,
  which the client appends to the command it started crab with, so that
  `crab acp --provider claude login claude` runs `crab login claude` in a
  terminal, where crab's own sign-in opens the page, shows the code or asks for
  the API key without echoing it, and exits with 0 when the login is kept. The
  client must not pass this method to `authenticate`, and one that does is
  refused with -32602. It is offered for every provider that signs in, an API
  key one included;
- an **agent** method, `signin-<provider>`, for a client that says
  `clientCapabilities.elicitation.url`, and for a provider that signs in with a
  browser or a code. `authenticate` with its id signs in inside crab: every page
  the sign-in wants opened, or page and code to enter, is put to the client as an
  `elicitation/create` of mode `url` tied to the `authenticate` request, with a
  message naming the provider (and the code, which is what the reader enters on
  the page), and the sign-in waits for the reader to finish. A client that
  declines, cancels or fails to answer one stops it, and a sign-in that fails
  answers -32000 with the reason; a sign-in that succeeds answers `{}`.

A client that can do neither is offered nothing. After either flow a new
`session/new` finds the login without crab being restarted, since the login is
read when a session opens. Crab sends no key or token to the client, writes
none to its standard output or logs, and the pages it names carry no secret of
crab's.

The protocol also has `auth/status` and `logout`; crab offers neither (see
below).
## What is not supported

- Sessions with no recorded folder in `session/list`, and the
  `additionalDirectories` of listed sessions, which crab does not save; see
  [Saved sessions](#saved-sessions).
- `session/options` for a saved session whose conversation was saved before
  crab kept what it was offered answers as for a new session.
- The `override` system prompt mode: crab's own instructions are what its
  tools and rules rest on, so only `append` is offered.
- Signing in through the client for a provider that signs in with an API key:
  that is asked for in a terminal, by the terminal method, or taken from the
  environment.
- `auth/status` and `logout`.
- Mockups: the HTML pictures the agent may give the alternatives of a
  question cannot be shown in a form or in a permission request, and are left
  out.
- Text files only: a client's `fs/read_text_file` serves the text crab reads
  and edits, while images, PDFs and other binary files are read from the disk.
- Commands the agent leaves running in the background, and the read-only
  `bash` of agents marked read-only, run in crab even when the client has
  terminals.
- Any other method not in the table above.

## Example client configuration

A client starts an agent as a program with arguments. In the shape most ACP
clients use:

```json
{
  "agent": {
    "name": "crab",
    "command": "crab",
    "args": ["acp", "--provider", "claude"],
    "env": {}
  }
}
```

A session by hand, as the client's lines (`>`) and crab's (`<`), where the
markers are not part of the protocol and long lines are cut:

```text
> {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"auth":{"terminal":true}}}}
< {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"list":{},"resume":{},"close":{},"delete":{},"options":{},"title":{},"additionalDirectories":{},"systemPrompt":{}},"promptCapabilities":{"image":true,"audio":true,"embeddedContext":true},"mcpCapabilities":{"http":true,"sse":true}},"agentInfo":{"name":"crab","title":"crab","version":"0.1.11"},"authMethods":[{"id":"login-claude","name":"Sign in to Claude in a terminal","type":"terminal","args":["login","claude"],…}]}}
> {"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/home/me/project","mcpServers":[]}}
< {"jsonrpc":"2.0","id":2,"result":{"sessionId":"crab-18a2f3c4d5e6f708-0","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"claude-haiku-5-5","options":[…]},…],"modes":{…},"models":{…}}}
> {"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"crab-18a2f3c4d5e6f708-0","configId":"effort","value":"high"}}
< {"jsonrpc":"2.0","id":3,"result":{"configOptions":[…]}}
> {"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"crab-18a2f3c4d5e6f708-0","prompt":[{"type":"text","text":"Reply with one word."}]}}
< {"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"crab-18a2f3c4d5e6f708-0","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello"}}}}
< {"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"crab-18a2f3c4d5e6f708-0","update":{"sessionUpdate":"usage_update","used":5210,"size":200000}}}
< {"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}
```
