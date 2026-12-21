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
| `invoke_agent` | `invoke_agent` | `crab.turn.id` (the client's id of the turn), `crab.prompt.chars`, `crab.prompt.text` (the first 4,000 characters), `crab.instructions` (the instruction files the agent was given) and `crab.skills` (the skills it could load), and what the fixed prefix of every request of the turn weighs, in estimated tokens (four bytes to a token, three for the JSON schemas of tools) of what a request carries before the conversation: `crab.prefix.tokens` (all of it), `crab.prefix.system_tokens` (the system prompt without the next two parts), `crab.prefix.instruction_tokens` (the instruction files, which are never cut), `crab.prefix.skill_tokens` (the skills list, cut at 6,000 bytes), `crab.prefix.tool_tokens` (the specifications of the built-in tools on the tool list, `load_tools` and its list of hidden tools among them), `crab.prefix.mcp_tool_tokens` (those of tool-server tools on the tool list; 0 when they are hidden) and `crab.prefix.hidden_tools` (how many tools are hidden until `load_tools` loads them), `crab.turn.outcome`: `done`, `failed`, `unanswered`, `crashed`, `signed_out`, `handed_off` or `cancelled`. What ran it: `crab.version`, `gen_ai.provider.name`, `gen_ai.request.model`, `crab.mode`, `crab.effort`, `crab.fusion`, `crab.project`. What it did: `crab.turn.requests`, `crab.turn.failed_requests`, `crab.turn.tools`, `crab.turn.failed_tools`, `crab.turn.failed_edits`, `crab.turn.refused`, `crab.turn.tests`, `crab.turn.tests_passed` (how the last test run went), `crab.turn.compactions`, `crab.turn.reductions` (the `reduce` spans: prunes, shakes and compactions, of subagents too), `crab.turn.tokens_reduced` (the tokens those took out, by their own counts), `crab.turn.declined_reductions` (how many times the context was weighed for a reduction and left alone because it would not pay; these write no span), `crab.cost.usd`, and `crab.turn.failure_class` when it went wrong: `context_overflow`, `provider_error`, `output_limit`, `turn_error`, `stopped_by_reader`, `signed_out`, `looped` (one step failed three or more times), `tests_failing` (the last test run failed) or `edit_failures` |
| `chat` | `chat <model>` | `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `crab.usage.cache_read_tokens`, `crab.usage.cache_write_tokens`, `crab.cost.usd` at list prices when the model is priced, `gen_ai.response.finish_reasons` (`stop` or `length`), `crab.request.purpose` (`turn`, `aside` or `warm`), and what the model said: `crab.reply.text`, `crab.reply.thinking` and `crab.reply.tool_calls` (the tools it asked to run), `crab.subagent.id` and `crab.subagent.kind` for a request made for a subagent, and, for a `warm` request, `crab.warm.conversation` (the conversation it keeps warm: `main`, `plan` or the subagent's id), `crab.warm.reason` (`turn`: a turn is running, so the next request is expected; `idle`: the conversation waits for the reader) and `crab.warm.ping` (which warm request since that conversation's last real request it is, from 1). A request that failed and was tried again is a span of its own |
| `execute_tool` | `execute_tool <tool>` | `gen_ai.tool.name`, `gen_ai.tool.call.id`, `crab.tool.target` (the command, file, query or site), `crab.tool.arguments` (the call's arguments as JSON) and `crab.tool.output` (what it printed or failed with), `crab.tool.exit_code` for `bash`, for a test run `crab.tool.purpose` (`test`), `crab.tool.tests_detected` and `crab.tool.tests_passed`: a run the agent marked with `tests: true` is `declared`, runs under `pipefail` and passed when it exited with 0, in any language; any other run whose command looks like a test runner is `guessed`, and passed when it exited with 0 and its output shows no failure, `crab.skill.name` for `skill`, `crab.rules.loaded` (the instruction files handed over with the result), `crab.subagent.id` and `crab.subagent.kind` for a subagent's calls |
| `compact` | `compact` | `crab.compact.trigger` (`manual` or `auto`), `crab.compact.summary_chars`, `crab.compact.summary_tokens` (the summary alone, about four characters a token), and `crab.subagent.id` and `crab.subagent.kind` when a subagent's context was compacted |
| `reduce` | `reduce <kind>` | One span for each step that made a context smaller, the main agent's or a subagent's, in the turn it happened in: `crab.reduce.kind` (`prune`, `shake` or `compact`), `crab.reduce.cause` (`grew`: the context passed the ceiling and the reduction was worth its cost; `limit`: it passed the window's limit, so the cost did not matter; `overflow`: the provider refused a request as too long; `cold`: the next request was about to find the prompt cache empty (its last request, real or warm, was older than the cache entry lives, or the model had changed), so the whole context was going to be written again anyway, and reducing it first cost only the summary, if any; a leaving out of old outputs is made from 80,000 tokens when it halves the context, and a summary only for a context of at least 150,000 tokens that it brings to a third or less, never in the middle of a turn, whatever the ceiling, with `crab.reduce.predicted_cost` the summary alone; `manual`: the reader sent `/compact`), `crab.reduce.tokens_before` and `crab.reduce.tokens_after` (the whole request as the provider counts it, system prompt and tools included: the size before is the count the provider gave for the latest request plus an estimate of what followed it, and the size after is an estimate of the whole request scaled by the ratio of the provider's count to the estimate of the latest request it counted), `crab.reduce.trigger_tokens` (the size at which the context is looked at: the ceiling or the window's threshold), `crab.reduce.predicted_saving` and `crab.reduce.predicted_cost` (what the reduction was expected to save and to cost, in token-reads: the cost of reading one token of the cached context for one reply; left out for `manual`), `crab.reduce.growth_tokens` (how many tokens the context was taken to grow by with each reply), `crab.reduce.elided` (tool outputs left out) and `crab.reduce.excised` (fenced blocks cut out), `crab.reduce.replies_since_previous` (how many replies the history held since the step before it that reduced the context, left out for the first), `crab.reduce.summary_tokens` (a compaction's summary with the file lists after it), and `crab.subagent.id` and `crab.subagent.kind` for a subagent's. A compaction writes a `reduce compact` span and a `compact` span |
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

## Tool-call statistics

`omc_trace::stats` reads exported span files (`from_paths`, one streaming pass
per file) and counts how much work the tool calls wasted: calls per turn reply
and serial lookup pairs, per-tool calls, failures and output bytes, bash used
as a file tool (search, `sed -n` range reads, `cat`/`head`/`tail` reads,
listings, in any command and as the whole line), refused bash calls, `edit`
failures by cause (including tags never given), operations per edit, tag
`0000` citations, `write` overwrites and rewrite hints, lookup refusals
(single or batch, and whether the next reply made as many calls as the refusal
named) and the tips and lookup-streak nudges added to results. Both the old and
the new refusal and error texts are recognised.
Shell lines are split on `;`, `&&`, `||` and newlines and then on
`|`, respecting quotes; `$(...)`, backticks, subshells and here-document bodies
are not parsed. Cost and token sums cover all chat spans; reply figures cover
`turn` chats. Print the figures, or compare exports before and after a change
(the first file is the baseline):

    cargo run -p omc-trace --release --example trace_stats -- [--json] <file.jsonl>...
    cargo run -p omc-trace --release --example trace_stats -- --compare <before.jsonl> <after.jsonl>

### What the requests cost

The same report explains cost, so two exports can be compared on money per
session and not only on the shape of tool calls. Nothing is priced: the trace
records the cost of each request, and the report sums it and counts tokens.

- **Cost by model and purpose**: requests, input, output, cache-read and
  cache-write tokens and recorded cost for each model, split into `turn`, `warm`
  and other requests; the mean and median cost of a session.
- **Conversations**: the chat spans of a session interleave the main
  conversation and its subagents. A request that names its conversation (`crab.subagent.id`,
  or a `crab.warm.conversation` other than `main`) joins the chain of that name. Any other
  request joins the chain whose last context (input + cache read + cache write) its cache read
  equals within 256 tokens and 1%, so old traces without those attributes are rebuilt too.
  A request that matches none but does not overlap a chain's last request and carries its
  context on (not smaller by more than 2%, larger by at most 20k tokens or a fifth) is that
  chain's miss; a request that fell by more than a fifth from a context of 150k or more while
  still reading at least 30% of it is that chain's reduction; anything else starts a chain.
  The report gives the number of chains, a length histogram and the start and peak context.
  Only the live chains of each session are kept (at most 48), so memory stays bounded. Side
  questions (`aside`) are left out of the chains.
- **Context**: median, 90th percentile and maximum of a request's context, the median growth
  from one turn reply to the next, and the share of requests and of cost in each band: under
  100k, 100-200k, 200-300k, 300-500k and over 500k (percentiles come from 256-token bins).
- **Cache misses**: a request whose cache read is under half of the previous context of its
  chain, unless the context fell by more than a fifth (a reduction). The report gives their
  count, the tokens they wrote, their recorded cost and a histogram of the idle gap before
  misses and before hits (under 1 minute, 1-5, 5-10, 10-30, 30-60 minutes, over an hour). A
  partial rewrite read at least half but fell short of the whole context, so part was written
  again; those under a minute after the request before are counted apart. Warm-up requests are
  counted with their cost, in all and by model.
- **Reductions**: `reduce` spans by kind (`prune`, `shake`, `compact`) with the tokens before
  and after (the whole request as the provider counts it), the mean size taken from and to,
  the saving and cost the gate expected (`crab.reduce.predicted_saving` and
  `predicted_cost`, in millions of token-reads), the growth it assumed
  (`crab.reduce.growth_tokens`) and the causes; the weighings that found a reduction would
  not pay, from `crab.turn.declined_reductions` of the turn spans; and, for traces that
  record no reduction, the falls of more than 20% within a chain, which stand in for them in
  the comparison.
- **Tool output weight**: per tool, outputs over 10,000 and over 30,000 bytes and outputs
  carrying a cut or spill note. A trace keeps at most 4,000 characters of an output followed by
  `… [N more characters]`; the size is the kept text plus N, but a note placed after the
  kept part is not seen.

The comparison adds cost per session (mean and median), cache-read tokens per reply, median
and 90th percentile context, the share of cost above 200k, misses per 100 replies,
cache-write tokens per reply, the share of cost spent on warm-ups, reductions and declined
reductions per session and outputs over 10k per 100 tool calls. Its headings are the file
names without directory and extension, cut from the left only past 20 characters.

### What if the ceiling had been different

    cargo run -p omc-trace --release --example trace_stats -- --simulate-ceiling <tokens|sweep> <file.jsonl>...

The example reads the files twice and replays every conversation chain (named by its subagent
id, otherwise rebuilt by the cache rule as above) under the harness's reduction gate (see
[long conversations](long-conversations.md)): `150k` or `1m` name one ceiling, `sweep` the
ceilings 100k, 150k, 200k, 300k and 400k, with a sensitivity table. It prints recorded and
simulated cost, the saving in dollars and percent, the reductions made and the weighings
declined, by model and for the ten dearest chains with their recorded and simulated peak
context. The result is in `cost.simulation` of `--json`.

**This is a model, not a measurement.** It assumes the conversation would have gone on the
same way after a reduction: the same replies, tool outputs, growth and cache misses. What it
assumes:

- The gate is the harness's. A context is eligible at the lower of the ceiling (at least 50k)
  and 850k, the threshold of an assumed 1,000,000-token window (the trace does not record
  the window); a declined weighing is repeated only after growth by a tenth of that size;
  the growth `g` is the mean rise of the simulated context over the last 20 turn replies (at
  least 500, and 2,000 when fewer than five replies say); the reduction is made when
  `(B - A)^2 / (2g)` is at least twice `(A - P) x ratio`, or at once at the window threshold.
- `P` is the smallest cache read of at least 1,000 tokens that the chain shows after its
  first request, else its first request's context, and never more than that; `A` is
  `P + 4,500 + 20,000`.
- Prices come from the spans of each model: the cost over the tokens of spans that are 99.9%
  cache read gives the read price, and of spans that are 99.9% cache write the write price.
  When one is missing the ratio is 12.5; when both are, the cost of all spans is spread at that
  ratio. The prices are printed.
- A reduction decided after a turn reply applies from the next request: the simulated
  context is the recorded context less the tokens removed so far, so growth keeps following
  the recorded differences. The tokens come off the cache read of a request, and off the
  cache write of a recorded miss. It is charged `A - P` tokens at the write price instead of
  the read price, and its summary: up to 200,000 tokens of the span it replaces as uncached
  input at the input price, and 3,000 tokens at the output price, of the model the trace
  shows writing summaries (the one that made most of the requests that were no turn's or
  warm-up's), else of the conversation's model. Input and output prices are derived like the
  cache prices, from spans that are 99.9% of that class, else 10 and 50 times the read price.
  When a reduction takes effect on a request that is a recorded miss the rewrite is not
  charged, since that request writes its whole context anyway. A reduction must leave at most
  90% of the context. Warm-up requests are cheaper by the same cut.
- The cold rule. A turn request that is a cache miss in its chain by the rule above is a cold
  request, and before it, whatever the ceiling, a context of at least 150,000 tokens that is at
  least three times `A` is summarized down to `A` when `(B - A) x ratio + (B - A)^2 / (2g)`
  is at least twice the summary, which is the only cost. The request then writes `A` instead
  of `B`. The output lists apart how many of the reductions were cold and the gain the gate
  expected of them in dollars (the tokens not written and the later reads, less the summary);
  that figure is the gate's, not a measured difference, and the cold reductions are included
  in the totals above it (`cold_reductions` and `cold_saving_usd` of each row of
  `cost.simulation`).
- Not modelled: the lossless leaving out of old tool outputs, which the harness prefers and
  makes from 80,000 tokens when it halves the context, so the saving of both kinds of
  reduction is understated for conversations that have outputs to leave out; and whether a
  request is in the middle of a turn, where the harness never summarizes at a miss, so cold
  summaries are overstated. The constants copied from the harness are checked against it by a
  test.
- Requests outside any chain (side questions) and models with no recorded cost are left as
  recorded.

What makes it unreliable: a model that has lost old tool outputs reads them again (`recall`,
rereads), which makes later contexts grow faster than recorded, and none of that is
modelled, so the saving is an upper bound; chains rebuilt by the cache rule can join the
requests of two conversations, or split one at a miss; the prefix `P` looks ahead over the
whole chain; the recorded context is what the provider counted, without the estimate of
what followed; prices are derived and not recorded, and a model with few pure spans (a small
one) falls back to the ratio of 12.5; the gap before a request decides whether a real cache
would have been warm, and a reduction changes that timing too.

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
