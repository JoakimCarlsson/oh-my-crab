# Models and slots

A conversation asks more than one model. Its own model answers the prompts,
plans in plan mode included, and other work can go to other models:
summaries to a fast, cheap one, reviews to a strong one. Crab names each of
these jobs a **slot**, and each slot holds
the model it asks, with backups for when that model keeps failing.

## The slots

| Slot       | What asks it                                                                                                        |
| ---------- | ------------------------------------------------------------------------------------------------------------------- |
| `main`     | The turns of the conversation. It is always the conversation's model, the `model` setting.                          |
| `fast`     | Compaction summaries, questions on the side (`/btw`) and the prompt `/handoff` writes.                              |
| `review`   | Reviews: a plan before the reader sees it, and a goal's completion before it ends, while the `review` setting is on; when set by the reader, the judge and first critic of [fusion](#fusion). |
| `vision`   | Reserved for describing images to a model that cannot read them; crab does not do that yet.                          |
| `routine`  | When set by the reader, the drafter of [fusion](#fusion) in place of the pool's model.                               |

A slot holds an assignment for each provider, such as `claude` or `codex`,
and one for any provider. A conversation uses the assignment of its own
provider when a file sets one, else the any-provider assignment, so a Claude
conversation and a Codex one can each have their own `fast` model.

A slot that no file or variable sets takes the model crab
[recommends](#recommended-models) for it, and when there is none resolves to
`main`, the conversation's model. Crab does not name conversations with a
model, so no slot is used for titles.

Users may add slots of their own, named with letters, digits, `-` and `_`,
and use them anywhere a model is named, such as in an agent definition. Every
slot other than the five above is one of the user's own, named as `@name`.

## Selectors

A slot's model and backups are **selectors**: `model` or `provider/model`,
with `:effort` after it to set how hard it thinks, as in `claude/haiku:low`
or `codex/gpt-5:high`. The part after the last `:` is an effort only when it
is one (`low`, `medium`, `high`, `xhigh`, `max`), so ids such as
`ollama/llama3:8b` read as they are. The model is looked up as subagent models
are (see [Subagents](tools/subagents.md#models)): an id of the provider's
list, an alias such as `haiku`, or a model of another provider the reader is
signed in to, after its id and a `/`.

## Fusion

Fusion answers a prompt with several models working together inside one
turn. It is set per conversation with the `fusion` setting: `off` (the
default), `standard`, `high` or `max`. With it `off` no prompt is rated, no
`Fusion` event is sent, and the conversation's own model answers every
prompt; only a [refusal](#refusals-and-long-legs) is still played again by
another model.

### The planner

With fusion on, each prompt is first rated by the `fast` slot's model, or by
the conversation's own when `fast` sets none, in one short request without
tools at low effort. It is shown the prompt, the reader's last three requests
before it (each cut to 600 characters, Fusion's own repair notices left out),
the last answer before it (cut to 1,500 characters) and the id of the rule
the previous prompt was planned with. A follow-up, a question about the last
answer and a complaint about the work are rated as the task they belong to.
It scores how hard the request is in each of four ways, not how much of the
request each is: 3 is ordinary work, which is most requests, planning or
talking through an ordinary feature included, and 5 only what most engineers
would struggle with. The scores, each from 1 to 5, are `reasoning`,
`code_generation`, `debugging` and `tool_use`, and says with `shift` whether
the prompt starts a different task, replying with a small JSON object. A
rating that cannot be had or read, or takes longer than a minute, plans the
conversation's model alone, labelled `fallback.root`.

### Plans and the policy

The policy table turns the scores into a plan. Each level holds rules tried
in order; the first whose bounds the scores meet fires. A rule has a stable
`id`, such as `standard.trivial`, `standard.default` or `max.default`, a
pattern, and for each role a tier (`small`,
`mid`, `frontier`, or `root` for the conversation's own model) and the
reasoning effort it thinks at. A role without an effort keeps the
conversation's effort on its own model and the model's default on another.
The last rule of each level has no bounds: it is the level's default.

| Level      | Plans                                                                                                                                 |
| ---------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| `standard` | The economy level. Exactly one model per prompt: a mid model at medium effort for nearly all work, a small model at low effort for trivial work, and the conversation's own only when reasoning or debugging is rated 5. |
| `high`     | The conversation's own model answers every prompt, and one mid critic checks work that changed files or ran commands; the model revises once when the critic finds a blocking issue. |
| `max`      | As `high` with two critics, a mid and a small one. The slowest level. |

What the levels are worth was measured on a benchmark; see
[Benchmark](benchmark.md). In short: `standard` costs about a third less
than the conversation's frontier model alone and solves about a tenth fewer
hard tasks; `high` and `max` solve what the frontier model alone does,
within the noise of a run, and cost up to a fifth more, so the review is not
shown to pay for itself.

The table ships with crab as `version` 1 and is checked when a conversation
opens: an unknown field, role, tier, need or effort, a level without rules or
without a default rule last, two rules sharing an id, a standard rule that is
not `single`, or more critics than the level allows (two at `high`, three at
`max`) makes it invalid. A file `fusion-policy.json` in the user's config
folder (`~/.config/oh-my-crab/` on Linux) replaces the shipped table, and one
in a trusted project's `.oh-my-crab/` folder replaces both. A file that is not
valid is ignored with a warning on standard error, and the next one, or the
shipped table, is used.

### The pool

Roles are played by models of the conversation provider's pool, listed in
crab's recommendations with a tier, a family and a relative cost:

| Provider  | Small                        | Mid                              | Frontier                         |
| --------- | ---------------------------- | -------------------------------- | -------------------------------- |
| `claude`  | Haiku 5.5                    | Sonnet 5.5                       | Opus 5.5                         |
| `codex`   | GPT-6 Luna, then GPT-5.6 Luna | GPT-6.1 Terra, then GPT-5.6 Terra | GPT-6.2 Sol, then GPT-6.1 Sol    |
| `copilot` | Claude Haiku 5.5, GPT-6 Luna | Claude Sonnet 5.5, GPT-6.1 Terra | Claude Opus 5.5, GPT-6.1 Sol     |

A role of a tier takes the first usable, healthy model of that tier; `root`
is always the conversation's own model. A model the reader set in a slots
file or with `OMC_MODEL_<SLOT>` pins a role: `routine` the drafter and
`review` the judge and the first critic. A recommended slot model pins
nothing.

Critics are told apart by family. Each critic is the healthy model, not yet a
critic, that is of another family than the drafter's when the pool has one
(the Copilot pool mixes Anthropic and OpenAI models), then of the tier
nearest the rule's, then the cheapest. On a pool of one family the critics
are the provider's other models, such as Sonnet and Haiku critiquing Opus.
The drafter critiques its own draft only when no other model is healthy.

### Stickiness

A plan is kept from one prompt to the next. When the table picks a
different rule than the previous prompt's at the same level for the same
conversation model, the previous plan stays unless the planner says the task
shifted or a score rose by two or more; the kept plan is told with `sticky`.
Scores that fall never replace a plan: a short follow-up in the middle of
hard work stays on the model doing that work until the task shifts.
The last plan (its rule, level, conversation model and scores) is saved with
the conversation, so it is kept across restarts: a resumed conversation
keeps its plan for the next closely related prompt. A saved plan whose rule
the policy table no longer has is dropped.

Switching models has a price: a provider bills a conversation it holds in
its cache at a fraction of what the same history costs a model that has not
seen it. So while the conversation holds 30,000 tokens or more and its last
leg ended within five minutes, a new plan whose drafter is of a lower tier
than the last one's is taken only when it is cheaper at the models' list
prices: the last drafter reading the history from its cache on each request
is weighed against the new one writing it once and reading it after, over
the requests the turn is expected to take (two when `tool_use` is rated 1,
doubling with each step up to 32). Light work after hard work therefore
moves to a small model, whose price for the whole history is below the
strong model's cached read, while a few requests of routine work stay: the
last drafter answers alone, told as the rule `cache.held` with `sticky`. A
move to a stronger drafter is always taken, a model without a known price is
never held for, and after a compaction or five idle minutes, when the cache
holds nothing to lose, the plan moves freely.

### Health

Before a plan runs, each model it names is checked. A model the provider did
not list (or, when it listed none, the catalog does not know), or of a
provider the reader is not signed in to, is not used. Fusion also records
the outcome of every request of the planner, judges, critics and legs, the
latest ten per model, each with the time it ended; a model that failed
at least half of them, after two or more, is not used either. The outcomes
are kept across restarts in `~/.cache/oh-my-crab/fusion-health.json`,
rewritten after each one, and outcomes older than an hour are dropped when
crab reads the file back; a file it cannot read is ignored. A role whose
model is not used takes the next healthy model of its tier. When a role
finds none, the plan
falls back to a single model, labelled `health.single`: the conversation's
own when it is healthy, else the healthy model of the highest tier with the
lowest error rate, then the lowest cost.

### Patterns

- **Single**: one model, the `solver`, runs the turn with its tools as
  usual.
- **Cascade**: the `drafter` runs the turn with its tools. Then the `judge`,
  without tools, is shown the request, the diff of the files the turn
  changed so far, the last three commands the turn ran (`bash` and `eval`)
  with the end of their output, and the final answer, and scores it from 1
  to 5 with short reasons. Work that could have been checked and was not
  scores lower, a check that failed and was left failing scores at most 2,
  and work whose checks pass is accepted. A score of 3 or more keeps the
  draft. Below 3, the `repairer` goes on in the same turn, told the judge's
  findings and asked to repair and finish.
- **Critique**: the `drafter` runs the turn. Then the `critic`s, side by side
  and read-only, are shown the same request, diff, commands and answer and
  report blocking and non-blocking issues, never style; a check among the
  commands that failed and was left failing is blocking. When any reports a
  blocking issue, the drafter goes on in the same turn at high effort, told
  the issues, and revises once; otherwise the draft stands.

Everything a leg does is part of the turn and of the conversation's history:
the follow-up message a repairer or reviser is given shows as the reader's
message inside the turn, then its work. Each leg thinks at the effort its
rule sets, within what the model takes, and the `Fusion` event tells it. The
judge and critics get at most five minutes; one that fails, is late, or
replies with something that cannot be read keeps the draft, so a review never
fails a turn. A turn that changed no file and ran no command has nothing to
review: its answer is given as it is, and the judge, critics and repairer
are told as skipped. Cancelling the turn stops whichever leg is running.

### Refusals and long legs

When the model of a leg that runs the turn (solver, drafter, repairer or
reviser) declines to answer, the leg is played again by another model: the
`review` slot's when another provider serves it, then each other usable
model of the conversation provider's pool, the most capable first, until one
answers. Models of one provider do not all decline the same requests, so a
smaller model often answers what a larger one refused. The next model goes
on with the same turn from where it stood: the prompt, or the repairer's or
reviser's message, and every step finished before the refusal stay in the
history, and the refused request leaves nothing behind. The `Fusion` event
shows each as one more leg of the same role, right after the refused one,
with that model and the note `fallback after refusal`. When every one
declines, the refusal ends the turn as it does without fusion, and `/retry`
asks again.

A refusal is played again in the same way with fusion `off`. No `Fusion`
event is sent then; each change of model is told as a `ModelFallback` of
the `main` slot.

A prompt is rated before any work is done, and the rating can be wrong.
With `OMC_FUSION_HANDOVER` set to a number of seconds, a leg of a model
weaker than the conversation's that is still running after that time is
taken as harder than it was rated: it stops at its next step, and the
conversation's model goes on with the same turn from there, at the
conversation's effort. The `Fusion` event shows the first leg as done and
the conversation's model as one more leg of the same role, both with the
note `handed over after running long`. A leg of the conversation's own
model, or of one as capable, runs as long as it takes. This is off unless
the variable is set: in the three benchmark trials where a leg was handed
over after ten minutes, the conversation's model solved none of them, so it
is not shown to help.

### Rule labels

Every `Fusion` event carries the `rule` that fired, the `level`, `sticky`
when the plan was kept, and each leg's `effort`. Besides the table's ids,
`fallback.root` marks a prompt that could not be rated and `health.single` a
plan that fell back to one model.

With `OMC_FUSION_TRACE` set to a file's path, crab also appends one line of
JSON to that file for every prompt it rates: the `level`, the planner's
`scores` and `shift`, the rule the table `chosen`, the `rule` answered with
and whether it was `sticky`. It is what a benchmark reads to see how the
planner rated each task:

```json
{"level":"standard","scores":{"reasoning":2,"code_generation":4,"debugging":1,"tool_use":3},"shift":false,"chosen":"standard.default","rule":"standard.default","sticky":false}
```

### The prompt cache

A model reads the conversation without its prompt cache the first time it is
asked in it, and again after another model ran a turn, so switching the
turn's model costs a full read. Fusion keeps the conversation's own model
wherever the plan does not name another, and every switch is shown in the
`Fusion` event. Every request of every leg, the planner's, judge's and
critics' included, is counted in the conversation's spending under its own
model.

Each plan and every change of a leg is reported with a
[`Fusion`](wire-protocol.md#fusion) event.

## `@name`

Wherever a model is named, `@name` names the model of the slot `name`:

- the `model` and `plan_model` settings, through `Set` and `Open`'s
  `defaults` in the [wire protocol](wire-protocol.md#settings-round-trips);
- `Open`'s `model`, and so `crab exec --model @fast`;
- an agent definition's front matter, as `model: @fast`
  ([skills and agents](extending/skills-and-agents.md));
- a `task` or `agent_spawn` call's `model`.

A slot that does not exist is an error naming the slots there are. For the
conversation's `model`, the slot's model must be one of the conversation's
provider; `@main` names the model the files set for `main`.

## Where slots are kept

| Layer       | Where                                                                                      | Wins over       |
| ----------- | ------------------------------------------------------------------------------------------ | --------------- |
| Environment | `OMC_MODEL_<SLOT>`, as `OMC_MODEL_FAST=claude/haiku`: the any-provider model only          | every file      |
| Project     | `.oh-my-crab/slots.json` in the working folder, read once the project is trusted            | the user's file |
| User        | `<config>/slots.json`, or the file `OMC_SLOTS_FILE` names                                  | nothing         |

The project wins assignment by assignment: an assignment the project's file
sets takes its model and backups from there, and the others come from the
user's file. Resolution then goes, for the conversation's provider: that
provider's assignment, then the any-provider assignment (with the
environment's model over it), then the [recommended model](#recommended-models),
then `main`. The backups are those of the
assignment that applies. The files
are read again for every turn, so a change applies from the next request.

```json
{
  "slots": {
    "fast": {
      "model": "openai/gpt-5-mini",
      "providers": {
        "claude": { "model": "claude/haiku:low", "backups": ["claude/sonnet"] },
        "codex": { "model": "codex/gpt-5-mini" }
      }
    },
    "review": { "model": "claude/opus:high" },
    "main": { "backups": ["openai/gpt-5"] },
    "docs": { "model": "claude/sonnet" }
  },
  "presets": {
    "cheap": {
      "slots": { "fast": { "model": "claude/haiku" } },
      "effort": "low"
    }
  }
}
```

A slot's own `model` and `backups` are its any-provider assignment, so files
written before slots had providers read as they are. `providers` holds the
assignment of each provider by id.

A `main` model in a file is the model a conversation opened without one
starts with. A client changes the files with the `SetSlot` and `ClearSlot`
commands, giving a `provider` to change one provider's assignment, and reads
every slot, each provider's assignment, the model it resolves to and where
that comes from with `Slots`.

## Recommended models

Out of the box every job slot but `main` and `vision` has a model: crab
bundles a recommendation for each slot of the providers it knows well, and a
slot no layer sets takes it. `Slots` shows such a slot with `source`
`Recommended` and `inherited` false.

| Slot       | Claude              | Codex                         | Copilot                       |
| ---------- | ------------------- | ----------------------------- | ----------------------------- |
| `fast`     | `claude-haiku-5-5`  | `gpt-6-luna`                  | `claude-haiku-5.5`            |
| `review`   | `claude-opus-5-5`   | `gpt-6.2-sol`                 | `gpt-6.1-sol`                 |
| `routine`  | `claude-sonnet-5-5` | `gpt-6.1-terra`               | `claude-sonnet-5.5`           |

Each entry is a list of candidates, best first, and the first the reader can
use wins: for the conversation's provider, one of the models it listed when
the conversation opened (or, when it listed none, one the
[model catalog](providers/supported.md#model-catalog) knows); for another
provider, one the reader is signed in to or has a key for, that the catalog
knows when it describes that provider. So a Codex account without
`gpt-6.2-sol` gets `gpt-6.1-sol`.

Other providers have no recommendations, and their slots resolve to `main` as
before. The order is therefore: environment, project file, user file,
recommended, `main`. Setting a slot in a file overrides its recommendation;
clearing it with `ClearSlot` returns it to the recommendation.

`Slots` also says, under `providers`, what a conversation of each provider the
reader can use takes for each slot (`resolved`) and where it comes from
(`source`): that provider's own assignment, the any-provider one, its
recommendation, or `Main` when it falls to the conversation's model. crab
fills these before `Open` too, so a client's settings can show the models in
use with no conversation open.

## Backups

When a request fails, crab first sends it again to the same model, with
growing waits, as [troubleshooting](troubleshooting.md) describes. When it
still fails, and the failure is one another model may not meet (the provider
is overloaded, rate limited or failing inside, or the model cannot be had),
the turn moves to the slot's next backup that can be found, tells the client
with a `ModelFallback` event, and asks it for the rest of the turn. The next
turn starts with the slot's own model again. Sign-in failures, refused or
malformed requests and context overflows never move to a backup.

Backups are tried for the conversation's turns, under `main`, the plan
model's included while it plans. Subagents have no slot: the main agent names
the model of each one it starts (see [Subagents](tools/subagents.md#models)).

## Presets

A preset is a named snapshot of every slot's assignments, per provider and
for any provider, and of the
default effort. `SavePreset` keeps the slots as they stand now, with the
conversation's effort or one given, in the user's file; `ApplyPreset`
replaces every slot of one file with the preset's and sets the conversation's
effort, and its model when the preset sets `main`; `DeletePreset` forgets it.
