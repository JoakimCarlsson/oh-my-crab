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
  `crab providers` lists. Without it crab's default provider is used, as for
  `crab exec`. The provider signs in as for `serve`: a key in the environment,
  or a login made with crab's own means (see
  [getting started](getting-started.md#sign-in-to-a-provider)).
- **`--model <id>`** starts sessions with that model; without it the provider's
  default.
- **`--yolo`** runs the tools that change things without asking. Without it
  crab asks the client for each approval, as described below.

## Methods

| Method | What crab does |
| ------ | -------------- |
| `initialize` | Answers with protocol version 1, `agentInfo` (`crab` and its version) and no `authMethods`. |
| `authenticate` | Fails: crab offers no authentication methods. Sign in with crab's own means before starting it. |
| `session/new` | Opens a conversation in `cwd` and answers with a new `sessionId`. |
| `session/load` | Opens the saved conversation named `sessionId`, replays it, then answers. |
| `session/prompt` | Runs one turn and answers with its `stopReason`. |
| `session/cancel` | Notification: stops the session's running turn. |

Any other method is answered with error -32601. A line that is not JSON is
answered with -32700, a message that is not a JSON-RPC 2.0 request,
notification or response with -32600, and parameters a method cannot use with
-32602. Notifications for methods crab does not know are ignored.

### Capabilities

`initialize` reports:

- `loadSession`: true.
- `promptCapabilities`: `embeddedContext` true; `image` and `audio` false,
  because a crab prompt is text and files. A prompt with an image or audio
  block is refused with -32602.
- `mcpCapabilities`: `http` true, `sse` false.

### Sessions

Each session is one crab conversation, opened as `Open` does in the
[wire protocol](wire-protocol.md): the working folder is the `cwd` of the
request, which must be an absolute path, the conversation is saved under the
session id (so `session/load` can find it, and `crab history <id>` prints it),
and crab's own language services are used. Several sessions may be open on one
connection; every message carries its `sessionId`.

`mcpServers` become the conversation's tool servers: an entry without a `type`
is a program crab starts (`command`, `args`, `env`), one of type `http` is an
address it connects to (`url`, `headers`). One of type `sse` is refused with
-32602.

An opening that fails is answered with a JSON-RPC error carrying the reason;
a signed-out account is error -32000 (`auth_required`).

`session/load` takes the same parameters as `session/new` plus the `sessionId`.
Before it answers, crab sends the saved conversation as `session/update`
notifications: a `user_message_chunk` for each past prompt, followed by what the
agent did for it as the updates below. Crab's saved conversations keep each
reply as one chunk, so a replayed message arrives whole. A session that is
already open on the connection cannot be loaded again.

After a session is created or loaded, crab sends an `available_commands_update`
listing the commands and skills the agent offers behind a slash. A prompt that
starts with `/` is sent to crab as written, so `/compact` works as it does
elsewhere.

### Turns

`session/prompt` turns the content blocks into one crab prompt:

- text blocks are kept as written;
- a `resource_link` to a `file://` address is attached as a file; any other link
  becomes a line naming it;
- an embedded text resource becomes its address followed by its contents in a
  fenced block; an embedded binary resource is mentioned by address only;
- blocks are separated by a blank line.

While the turn runs crab sends `session/update` notifications:

| Crab | ACP update |
| ---- | ---------- |
| the agent's words | `agent_message_chunk` |
| the agent's reasoning | `agent_thought_chunk` |
| a tool call | `tool_call` the first time, then `tool_call_update`, with `kind`, `status`, `title`, `content`, `locations` and `rawInput` where crab knows them |
| the plan | `plan`, with every step `medium` priority |
| the commands behind a slash | `available_commands_update` |

A tool's `kind` is the one crab reports (`read`, `edit`, `search`, `execute`,
`fetch`), `think` for the plan tools, otherwise `other`. A file change is sent
as `diff` content with an absolute path, and its file as a location. Text a
tool printed is `content` text. Crab has no separate input for a
tool call, so `rawInput` is sent only for a command (`command`), a search
(`query`) and a fetch (`url`), and holds what the call works on.

Everything else crab reports, such as token use, cost, settings, model
fallbacks and fusion plans, has no ACP counterpart and is not sent. A failure
that happens while a turn is already under way is written to standard error;
the turn goes on.

The prompt request is answered when the turn ends:

- `stopReason` `end_turn` when it finished;
- `stopReason` `cancelled` when the client sent `session/cancel`, whatever else
  the turn then did;
- a JSON-RPC error with the reason when the turn failed, before it started or
  with a reason when it finished (-32603), or -32000 when the account is
  signed out.

Only one turn runs in a session at a time; a second `session/prompt` for it is
refused with -32600.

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

Crab's own forms of questions to the reader (the `ask` tool) have no ACP
counterpart and are abandoned, so the agent carries on without an answer.
Crab's requests for the client's language services are answered as
unsupported, and crab uses its own.

## What is not supported

- Images and audio in prompts.
- `sse` tool servers.
- Session modes, model selection and other configuration options: crab's
  settings are not offered through ACP; use `--provider` and `--model`.
- Client file system and terminal methods (`fs/*`, `terminal/*`): crab reads
  and writes files and runs commands itself.
- `session/list`, `session/set_mode` and any other method not in the table
  above.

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
markers are not part of the protocol:

```text
> {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}
< {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":false,"audio":false,"embeddedContext":true},"mcpCapabilities":{"http":true,"sse":false}},"agentInfo":{"name":"crab","title":"crab","version":"0.1.11"},"authMethods":[]}}
> {"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/home/me/project","mcpServers":[]}}
< {"jsonrpc":"2.0","id":2,"result":{"sessionId":"crab-18a2f3c4d5e6f708-0"}}
> {"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"crab-18a2f3c4d5e6f708-0","prompt":[{"type":"text","text":"Reply with one word."}]}}
< {"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"crab-18a2f3c4d5e6f708-0","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello"}}}}
< {"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}
```
