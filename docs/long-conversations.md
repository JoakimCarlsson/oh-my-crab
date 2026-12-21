# Long conversations

Every request sends the whole context again, so the longer a conversation's
context, the more each reply costs, and most of what a long conversation costs
is spent in requests with a very large context. `crab` therefore reduces the
context well before the model's window is full, and does it rarely and by a lot,
since each reduction rewrites the provider's prompt cache from the first message
it changes, which costs many times what reading it does.

## The ceiling and when a reduction pays

The context is looked at for a reduction when it passes the lower of two
sizes: the window's threshold, which is the window less 15% of it (on a window
over 65,536 tokens at least 16,384 tokens below the window), and the ceiling,
200,000 tokens by default. On a 1,000,000-token window that is 200,000; on a
200,000-token window it is the threshold, 170,000. The `context_ceiling`
setting changes the ceiling for a conversation (`off`, or a number of tokens;
`off` or `0` leaves only the window's threshold), and `OMC_CONTEXT_CEILING`
sets it for every conversation of a process and wins over the setting, which
is then not offered; a `Set` of it is refused with a message naming the
variable. A value of the variable that is not a number or `off` is ignored, and
said once on standard error. A ceiling below 50,000 tokens is raised to 50,000.
Subagents, at every level, are looked at the same way, with the window of the
model each of them asks.

Reaching the ceiling does not make a reduction: it makes the conversation
eligible. A reduction rewrites the provider's prompt cache from the first
message it changes, which is paid for at the price of writing, many times the
price of reading; it pays back by making every later request smaller, until the
context has grown to what it was. So `crab` weighs it, with every size the whole
request as the provider counts it, system prompt and tools included. With a
fixed prefix of `P` tokens, a context of `B` growing `g` tokens a reply, and a
reduction to `A`, the saving is about `(B - A)^2 / (2 g)` token-reads, since
the context grows back linearly to `B`, and the cost is `(A - P)` token-writes,
with the request that writes the summary added when there is one. The prices
are the model's own, its cache read and write prices (a ratio of 12.5 to 1 when
they are not known); `g` is the mean growth of the counted context per reply
over the last 20 replies, at least 500 tokens and 2,000 when fewer than five
replies say. The reduction is made when the saving is at least twice the cost,
and when it is not nothing is done and the context is weighed again only after
it has grown by a tenth of the ceiling more.

Two examples at 25 to 1, the ratio of an Opus model. A context of 200,000
tokens with a prefix of 20,000 growing 1,200 a reply, reduced to 45,000, saves
about ten million token-reads for a cost of 0.6 million: it is made. A context
of 100,000 growing 5,000 a reply, reduced to 70,000, saves 0.09 million for a
cost of over a million: it is left, and a summary to 45,000 would save 0.3
million for 0.6 million, so that is left too, until the context is far larger.
A conversation that grows slowly is reduced rarely and deeply, one that grows
fast waits until a reduction pays; and a context just reduced cannot pass the
weighing for another reduction for a good many replies.

A reduction is deep or it does not happen, and is planned before anything is
rewritten, so that the cache is rewritten once. `crab` works out what leaving
out old tool outputs would leave of the request: every output of at least 50
tokens outside the most recent tool output (40,000 tokens, or a fifth of the
size at which the context is looked at when that is less), every read a later
read of the same file covers (the later one asked for every line the earlier one
did and its output was not cut at the line or byte limit, nor had a line
clipped, nor was a page fetched only in part; a read from a file's first line to
the end covers a bare read of it, which is an outline for a large code file, but
an outline covers nothing), every read of a file a later `edit` or `write`
changed, and the images but the most recent three. The notes that take their
place say which, and `recall` still reads them all; a read whose covering read
is itself left out as old stays, so that one copy is left. When that leaves more
than half of the request, outside the most recent messages it would keep in a
summary every tool output of at least 100 tokens and every fenced block of at
least 400 tokens in an earlier prompt or reply is cut out too, in the same
rewrite, with a note such as `[120 lines of bash output removed to save room.
Call recall with call_id "c1" to read it again.]`. Outputs of `skill`,
`context_notes` and `todo` are kept. When that is still more than half of the
request, `crab` summarizes instead, in the same pass: it asks the model, the
`fast` slot's when it is set (see [models and slots](models-and-slots.md)), for
a structured summary of the older messages: the goal and constraints, decisions,
what is done, in progress and blocked, the files changed and what changed in
each, the errors still open exactly as they appear, the user's last unanswered
question word for word, and the next steps. The summary is held to about 3,000
tokens (12,000 characters): when an earlier summary exists the new one replaces
it, merged and condensed rather than appended, so that it does not grow with
each compaction; a summary over the cap is handed back once to be condensed
and, if it is still over, cut at a line break. After the summary `crab` itself
lists the files read and the files changed, taken from the tool calls of the
messages it replaces and carried from one compaction to the next, the 60 used
last of each. The note that introduces the summary says that earlier tool
output is still there to read with `recall` by call id and that the files
changed are listed after it. The latest messages of about 20,000 tokens (a
quarter of the size at which the context is looked at when that is less) stay
as they are. A summary that cannot be made gives way to the leaving out that
was planned beside it. The arguments of old tool calls, such as the content of a
`write` or a large `edit`, are not shortened by any of these: they stay in the
conversation until a summary replaces the messages they are in. A read made
again is not left out on its own between reductions: that would rewrite the
cache for a small saving.

The window's own limit, and a provider's refusal of a request as too long, are
not weighed: past the limit, or when a request was refused, a reduction is made
whatever it costs, by the same plan.

### When the cache is already gone

The provider keeps what it cached only for five minutes after the last request
that used it (or an hour, where `cache` says so), and `crab` keeps it alive by
sending cheap warm-up requests while that pays. When nothing was sent for
longer, say after the reader went to lunch, the next request finds nothing
cached and writes the whole context again at the write price, many times the
price of reading. That rewrite is paid whatever `crab` does, so a reduction
right before such a request costs nothing extra for it: it only makes what is
written smaller, and every later request cheaper. `crab` knows when each
model's last request in a conversation, real or warm-up, was sent and how long
its entry lives (counted from the request, as the provider counts it), and it
treats the next request as cold when that entry has expired, with the same few
seconds of margin the warm-up requests keep, or when the model is one the
conversation has not asked yet while another it has (so switching to plan mode
and back does not make either look cold: each model is judged by its own last
request, and each subagent has its own). A conversation with no request yet
answered is never taken as cold.

Before a cold request the reduction is weighed on its own terms, with no
ceiling needed, and the lossless one is preferred. Leaving out old tool
outputs, which `recall` brings back, is considered from 80,000 tokens, when it
would at least halve the context. A summary loses more, so it needs more: a
context of at least 150,000 tokens that the summary brings to a third or less,
and a request that does not come in the middle of a turn, that is right after
tools ran, since the summary would then cover the turn under way; a pause of a
few minutes at 100,000 tokens, or a long tool in the middle of a task, therefore
only ever gets the prune. As always, a summary never cuts between a call and its
result. The saving is the `(B - A)` tokens that are not written, at the write
price, besides the later reads they save as above; the cost is only the request
that writes a summary, when there is one, since the rewrite of what is left is
paid anyway. It is made when the saving is at least twice that. When the cold
reduction is not made the usual weighing against the ceiling still follows, and
a request that is sent again after a failure is not weighed a second time. A
context that is both cold and over the ceiling is reduced once, as cold. The
trace marks these reductions with the cause `cold`, and the warm-up requests for
the old entry are stopped as after any reduction. The
[simulation](trace.md#what-if-the-ceiling-had-been-different) counts them
apart.

### What a reduction must leave

A leaving out that would leave more than the size at which the context is
looked at, say 500,000 tokens brought to 240,000 against a ceiling of 200,000,
would be followed by another rewrite on the next request, so when a summary can
be made, `crab` makes that in the same pass and keeps the leaving out only as
what to do if the summary fails. That fall back is weighed like any reduction
and made only when it pays or when the reduction is unconditional; otherwise the
reduction is left, shown as declined, and the summary is not tried again until
the context has grown by a tenth more. A failed summary of a reduction that is
not unconditional (a cold one, or one the weighing passed) is reported to the
reader and nothing more: it does not stop the later reductions of the turn,
which only a failed unconditional one does. Whatever the cause, a plan that
would leave more than 90% of the request is no reduction and is not made, so a
huge kept tail does not cost a summary for nothing; a reduction that cannot be
made so is reported as nothing to reduce. The growth of the context a reply adds
is taken from pairs of replies with no reduction between them, and the size a
plan leaves is the provider's count less only the tokens the plan removes, as
estimated.

On a model whose window is 200,000 tokens or less, the size at which the context
is looked at is the window's own threshold, so every look is past the limit and
the reduction is made unweighed, as it always was; the weighing applies to
larger windows.

When a provider still refuses a request as too long, `crab` compacts and sends
the request again, once a turn. Sending `/compact`, optionally followed by what
the summary should keep in particular, compacts on demand; it takes no files.
`PreCompact` [hooks](extending/hooks.md) run before every summary, and may
block it or add to what it should keep.

The reminder to save notes with `context_notes` is sent only when the
conversation could not be reduced by itself, because no summary could be
written or there was nothing to leave out or summarize: a reduction loses
nothing the model needs, since `recall` reads every left-out output or
summarized message again and the summary says what was done, so there is
nothing to prepare for. The reminder then comes once the context is at 80% of
the trigger.

A reduction also leaves out the images of all but the most recent three. The
note that stands in for the images of a tool result says that `recall` with its
call id shows them again; the note for the images of a prompt says they cannot
be shown again.

## What is kept

A compaction deletes nothing. It is recorded at the point it happened, the
summary goes to the model in place of the older messages, and the whole
conversation stays saved and is still shown when it is opened again, with the
compaction as a finished `compact` step holding the summary. When the todo
list the model last wrote is hidden by a compaction and still has open items,
they are listed again after the summary; a list the model wrote after that,
which it still sees, takes its place. A `/compact` the
reader sent comes back as a turn of its own, and one that failed comes back
with its reason.

Nothing left out or summarized is lost to the model either. Once a
conversation has been pruned or compacted, the model can call `recall` to read
the whole history again: the full output of one tool call, the lines that
contain some text, or a range of messages by number. `recall` is on the tool
list from the first turn, so the list does not change and cost the prompt
cache when it becomes useful; called before anything was left out, it says
there is nothing to read yet.

## What a result costs

Every tool result is read again by each request after it, so results are
bounded: the model gets a result that says what was left out and how to get
it, and the whole text is saved in a file it can `read`. The limits are 16,000
bytes for one `bash` call (both streams), 20,000 bytes for `grep`, 600 lines or
20,000 bytes for a web page or remote file per `read`, 24 lines of preview per
file for `edit` and 16,000 bytes for a subagent's report; see
[tool calls](tools/calls.md#output).

Images are the other heavy part. When a reduction runs, the images of every
tool result and prompt but the most recent three are left out of what the model
is given; their text stays, with a note where they were. Nothing is changed
between reductions, so the prompt cache is not disturbed by this.

## Prompt cache

Providers cache the start of a request, tools then system prompt then
messages, only while it stays byte for byte the same. `crab` therefore makes
the system prompt and the tool list once per conversation, when its first
turn starts, and sends them unchanged after that; they are made again only
when the model changes or the checkpoint tools or memory are turned on or
off. What changes later reaches the agent as a short notice at the start of
the next prompt instead:

- today's date and the git branch, on the first prompt, again when either
  changes, and again after a compaction or a fresh context window has dropped
  the earlier notice;
- plan mode turning on, with its rules and the tools it allows, and turning
  off;
- skills, subagent kinds and instruction files that were added, changed or
  removed on disk since the system prompt was written; the notice only points
  at tools the agent is offered;
- the digest of the memories earlier conversations saved, on the first prompt
  and again after a compaction or a fresh context window has dropped it.
- what the `SessionStart` [hooks](extending/hooks.md) said when the
  conversation opened or resumed, on the first prompt, and what they say after
  each compaction, on the prompt after it.

The `skill` tool is on the list even when no skill exists yet, so that a skill
added later can be loaded without changing the list; until then a call to it
says there are no skills.

The system prompt carries an outline of the working directory, so the agent
need not list folders before it starts: three levels deep, folders first and
by name, at most 25 entries for the working directory itself and 15 for any
folder below it, with a line counting the rest. Entries that `.gitignore`,
`.ignore` or git's exclude files leave out are not shown, in a repository or
not, nor are hidden entries or the folders of version control, builds and
vendored packages (`.git`, `target`, `build`, `dist`, `node_modules`,
`vendor`, `.venv` and the like). When the outline would pass 120 lines, the
deepest folders are left closed, a level at a time from the top, so the upper
levels are always whole. A walk that finds more than 20,000 entries is tried
again a level shallower, and one that takes longer than 300 milliseconds, on
a network mount say, gives no outline at all; the walk runs on a thread of its
own, so it never holds up the rest of `crab`. The outline is made once, when
the conversation's first turn starts, and kept unchanged for the rest of it,
also when the system prompt is made again for another model; the prompt says
it is a snapshot from the start of the conversation. Subagents get the same
outline in their own system prompts.

Rarely used tools are kept off the list without changing it: they are
[hidden until looked up](tools/README.md#hidden-tools). `load_tools`, which
names each hidden tool with a one-line summary, is on the list from the first
request, and loading a tool only adds a tool result to the conversation, so
the list and everything before the new messages stay cached.

Plan mode no longer takes tools off the list. The tools that change things
stay listed, and a call to one while plan mode is on is refused with a
message naming the tools that are allowed; it is never run and never asks for
approval. Outside plan mode `exit_plan_mode` is refused the same way.

The plan the agent submits is kept in its context through all of this: an
`exit_plan_mode` output is never pruned or shaken out, and a compaction that
summarizes the part holding the latest plan restates it whole after the
summary. A plan approved with `fresh` starts a fresh context window seeded
with the plan, which is never shaken out either. See [plans](concepts.md#plans).

Two settings shape the cache on Claude:

- `cache` (`5m` or `1h`) is how long cached context lives after each request.
  An hour costs twice the input price to write instead of a quarter more, and
  pays off when replies come more than five minutes apart.
- `cache_warming` (`on` by default, or `off`). Shortly before cached context
  would expire, at nine tenths of its life, `crab` sends the last request again
  asking for no output, which keeps the cache alive at the price of reading it.
  Every conversation that holds cached context is warmed on its own: the main
  agent's, the plan model's and each subagent's, so a subagent that waits on a
  long build or test, or an agent that waits on subagents, keeps its cache
  while its turn runs. A conversation is warmed only when the expected saving,
  the chance of another request before expiry times the extra cost of a miss,
  less the cost of the refresh, is at least $0.02.

  While a turn runs the chance is taken as certain, and warming goes on until
  an hour after the conversation's last real request or until the warm requests
  in a row have cost as much as the miss they prevent, whichever comes first.
  A warm request costs the prompt at the read price; a miss costs it at the
  write price less the read price. Where a read costs a tenth of input and a
  five-minute write a quarter more, a miss is worth eleven warm requests, about
  fifty minutes at one every four and a half; where a read costs a twentieth,
  twenty-four, and the hour comes first. The hour and the count are kept for
  each conversation, so a subagent that started late is warmed for as long as
  its own last request is young.

  After a turn ends the chance is that the reader sends something before the
  next refresh is due. It is 15% until three idle periods of the conversation
  have ended; after that it is read from them: of the earlier idle periods still
  going at that point, the share that ended within the next refresh interval,
  blended with the 15% as if that had been seen three times, so that a few
  periods do not decide it. A reader who always stays away for more than half an
  hour is then no longer warmed for, and one who returns within minutes is. At
  most six warm requests are sent in one idle period, which also ends half an
  hour after the last real request.

  Warming also stops when the model, the effort, the checkpoint setting or a
  cache setting of the main conversation changes; when the turn is cancelled or
  fails; when the history is made smaller, by a prune, a shake or a compaction,
  since the request before it is no longer the start of the next one; when the
  conversation is closed; and for models that think within a fixed token
  budget (Claude 3.7 to 4.5 at any effort), because the API wants `max_tokens`
  above the budget, so a replay cannot ask for no output; with the budget as
  its limit it would think and be billed at the output price, more than the
  read it is meant to buy, and with another budget it would read nothing, since
  a changed budget invalidates the cached messages. Models that think
  adaptively (4.6 and later), and any model not asked to think, are warmed.
  Nothing is warmed while a request is on its way, since that request reads the
  cache itself; a warm request that is on its way when the next real request
  starts is left to end, so that what it cost is counted, and sends nothing
  after it. A warm request that fails with a failure that may pass (a rate
  limit, a failing server, a dropped connection) is tried again twice, about ten
  seconds apart, while the cached context lives; a refusal that waiting does not
  cure (a bad key, a request the provider will not take) is not. Each
  conversation warms a few seconds before the nine tenths of the lifetime, by an
  amount that is fixed for it and differs between conversations, so that
  subagents started together do not send their requests in the same instant. A
  warm request the timer sends late, because something held up the thread it
  runs on, is still sent while the context can be read. What warming cost is
  saved with the conversation under `cache_warming`, counted from nothing for a
  conversation that is opened and taken back from the saved one when it is
  resumed; a subagent's warm requests count toward that subagent's cost and
  budget. Each warm request is a `chat` span of the [trace](trace.md) that says
  which conversation it keeps warm and why.

  Warm requests of every conversation of the process together may cost at most
  five dollars in any hour. A conversation of 150,000 tokens costs about three
  to five cents to warm once, so a dozen warm requests an hour for each of nine
  such conversations stays under the cap, and many subagents all warming for an
  hour does not run away. When the next warm request of a conversation would
  pass the cap, that conversation is not warmed any more until its next real
  request, which starts warming again once the hour has moved on.

  The idle gaps that tell how likely the reader is to come back are those of
  turns the reader started; turns crab starts itself, for finished background
  runs, a goal or a queued prompt, leave the reader's absence going.

Prices per model and cache lifetimes are in `crates/omc-providers/src/models.rs`.
The requests that summarize a conversation for a compaction write nothing to
the cache, since they are never sent again.

A provider looks back only about twenty content blocks from a cache breakpoint
for an entry an earlier request wrote, and a step with many parallel tool calls
adds more than that: thirty calls and their results are sixty-one blocks. On
Claude `crab` therefore marks two breakpoints on the messages: the last
content block, which the next request finds when its step is short, and the
last block of the message the request before ended with, which it finds
whatever the step added, since that is exactly the entry the last request
wrote. The second stays on the same block until the conversation grows past
it. With the system prompt's one or two, that is three breakpoints with an API
key and four with a subscription, the most the provider allows.

## What a conversation costs

Every model request is priced as it is answered and added up for each model:
the conversation's model, the plan model, the models of subagents, summaries
and cache warming. The client is told the total with a
[`Spent`](wire-protocol.md#spent) event after each request, and it is saved
with the conversation under `spent`, so a conversation opened again goes on
counting from where it was. Going back to before a turn does not take back
what the turns left behind cost, and a fork starts at nothing.

The prices are list prices, so a conversation paid for by a subscription shows
what it would have cost with an API key. A model whose prices are not known is
counted in tokens only.

The total also says how much was paid for cache misses. A request of the main
loop that reads from the cache less of the conversation than the request
before it sent, by more than 2,048 tokens, missed: the cached context expired
while the conversation waited, or a compaction rewrote it. What the part that
was not read cost beyond reading it from the cache counts as the miss. Requests
of subagents and of the plan model are not watched for misses.
