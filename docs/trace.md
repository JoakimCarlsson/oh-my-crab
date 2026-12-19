# Traces

Every saved conversation keeps a record of what its agent did, beside its
history: `<id>.spans.jsonl` next to `<id>.jsonl`. Each line is one span, in
the shape the OpenTelemetry conventions for generative AI give them, written
when the span ends. Nothing leaves the machine; when telemetry is sent, the
same model requests and tool calls also go out as OpenTelemetry spans.

A conversation opened without an id is not saved, and keeps no trace either.

## A span

```json
{"trace_id":"…32 hex…","span_id":"…16 hex…","parent_span_id":"…","name":"execute_tool bash",
 "start_time_unix_nano":1765000000000000000,"end_time_unix_nano":1765000004200000000,
 "status":"error","status_message":"exit code: 101 …",
 "attributes":{"gen_ai.operation.name":"execute_tool","gen_ai.tool.name":"bash",
  "crab.tool.target":"cargo test","crab.tool.exit_code":101,"error.type":"exit_code"}}
```

`status` is `ok`, `error` or `unset`; `status_message` says why a span failed.

## What is recorded

Every turn is a trace: its `invoke_agent` span, and under it everything the
turn did.

| Operation | Name | Attributes |
| --- | --- | --- |
| `invoke_agent` | `invoke_agent` | `crab.turn.id` (the client's id of the turn), `crab.prompt.chars`, `crab.prompt.text` (the first 4,000 characters), `crab.instructions` (the instruction files the agent was given) and `crab.skills` (the skills it could load), `crab.turn.outcome`: `done`, `failed`, `unanswered`, `crashed`, `signed_out`, `handed_off` or `cancelled`. What ran it: `crab.version`, `gen_ai.provider.name`, `gen_ai.request.model`, `crab.mode`, `crab.effort`, `crab.fusion`, `crab.project`. What it did: `crab.turn.requests`, `crab.turn.failed_requests`, `crab.turn.tools`, `crab.turn.failed_tools`, `crab.turn.failed_edits`, `crab.turn.refused`, `crab.turn.tests`, `crab.turn.tests_passed` (how the last test run went), `crab.turn.compactions`, `crab.cost.usd`, and `crab.turn.failure_class` when it went wrong: `context_overflow`, `provider_error`, `output_limit`, `turn_error`, `stopped_by_reader`, `signed_out`, `looped` (one step failed three or more times), `tests_failing` (the last test run failed) or `edit_failures` |
| `chat` | `chat <model>` | `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `crab.usage.cache_read_tokens`, `crab.usage.cache_write_tokens`, `crab.cost.usd` at list prices when the model is priced, `gen_ai.response.finish_reasons` (`stop` or `length`), `crab.request.purpose` (`turn`, `aside` or `warm`), and what the model said: `crab.reply.text`, `crab.reply.thinking` and `crab.reply.tool_calls` (the tools it asked to run). A request that failed and was tried again is a span of its own |
| `execute_tool` | `execute_tool <tool>` | `gen_ai.tool.name`, `gen_ai.tool.call.id`, `crab.tool.target` (the command, file, query or site), `crab.tool.arguments` (the call's arguments as JSON) and `crab.tool.output` (what it printed or failed with), `crab.tool.exit_code` for `bash`, for a test run `crab.tool.purpose` (`test`), `crab.tool.tests_detected` and `crab.tool.tests_passed`: a run the agent marked with `tests: true` is `declared`, runs under `pipefail` and passed when it exited with 0, in any language; any other run whose command looks like a test runner is `guessed`, and passed when it exited with 0 and its output shows no failure, `crab.skill.name` for `skill`, `crab.rules.loaded` (the instruction files handed over with the result), `crab.subagent.id` and `crab.subagent.kind` for a subagent's calls |
| `compact` | `compact` | `crab.compact.trigger` (`manual` or `auto`), `crab.compact.summary_chars` |
| `permission` | `permission <tool>` | `crab.permission.tool`, `crab.permission.summary`, `crab.permission.decision`: `allow_once`, `allow_always`, `allow_and_keep` or `deny`; the span lasts as long as the reader took to answer |
| `turn_outcome` | `turn_outcome` | `crab.turn.id`, `crab.outcome`: `restored` (the files were put back to before the turn), `undone` (what the turn changed was taken out), `retried` (the turn was run again), `corrected` (the next prompt opened by saying it got something wrong: no, wrong, you skipped, still does not work…, with the words in `crab.correction.text`), `rated_good` or `rated_bad` (the reader's `Rate`, with `crab.feedback.note`) |

`error.type` names how a span failed: `provider_error` for a request,
`exit_code` for a command that exited with a code other than 0, `refused` for
a call turned down before it ran, `tests_failed` for a test run whose output says tests failed or did not build though it exited with 0, `tool_error` for one that failed, and the
turn's outcome for a turn.

Texts are kept up to 4,000 characters each; a longer one ends with a mark
saying how much was left out. With them, a trace says not only what went
wrong but why: what was asked, what the model thought and answered, what each
tool was given and gave back, which instructions it had, and what the reader
said when it was wrong.

## Reading traces back

The `omc-trace` crate reads span files (`omc_trace::read`) and works out what
keeps going wrong across many conversations (`omc_trace::insights::analyse`):
commands that fail again and again, steps an agent fails three or more times
in one turn, instructions typed in three or more conversations, errors that end
turns, calls the reader always allows, turns the reader took back and commands
that are slow, each with what to ask an agent so it is fixed for good, and the
totals: turns, requests, tool calls, time, cost, compactions, questions and
test runs. Pandemonium's project insights are this report.

## How good the turns were

`omc_trace::quality::judge` judges every turn by what became of it. A turn is
accepted when it answered and the reader neither corrected it, took it back,
ran it again nor rated it bad. The report counts turns, accepted turns,
failures, corrections, reverts, retries, ratings, tool calls, failed tool
calls, cost and time, in all and split by crab's version, model, mode, effort
and project, so a change to crab or a choice of model can be compared on the
same footing. It tallies the turns that went wrong by kind, from the failure
class and what the reader did, and names the latest bad turns with their
prompt, why they count as bad and the reader's note.
