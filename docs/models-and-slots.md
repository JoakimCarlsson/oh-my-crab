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
| `review`   | Reviews: a plan before the reader sees it, and a goal's completion before it ends, while the `review` setting is on; the judge and critics of [fusion](#fusion). |
| `vision`   | Reserved for describing images to a model that cannot read them; crab does not do that yet.                          |
| `routine`  | The cheap model of [fusion](#fusion), which drafts or answers simple work.                                           |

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
default), `standard`, `high` or `max`. With it `off` nothing below happens:
no prompt is rated, no `Fusion` event is sent, and the conversation's own
model answers every prompt.

### The planner

With fusion on, each prompt is first rated by the `fast` slot's model, or by
the conversation's own when `fast` sets none, in one short request without
tools at low effort. It scores what the request needs of a model, each from 1
to 5: `reasoning`, `code_generation`, `debugging` and `tool_use`, replying
with a small JSON object. A rating that cannot be had or read, or takes longer
than a minute, plans the conversation's model alone.

The level's decision table, shipped with crab and checked by its tests, turns
the scores into a plan: the first rule whose bounds the scores meet names a
pattern and the role of each model. In short:

| Level      | Plans                                                                                                                                 |
| ---------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| `standard` | Code-heavy work is cascaded; hard reasoning or debugging goes to the conversation's model alone; the rest to the cheap model alone.     |
| `high`     | Hard reasoning or debugging is critiqued by one critic; code work is cascaded; heavy tool use goes to the conversation's model; the rest to the cheap model. |
| `max`      | Reasoning or debugging of any weight is critiqued by up to two critics; most code work is cascaded; trivial work goes to the cheap model, the rest to the conversation's model. |

### Patterns

- **Single**: one model, the `solver`, runs the turn with its tools as
  usual.
- **Cascade**: the cheap model, the `drafter`, runs the turn with its tools.
  Then the `judge`, without tools, is shown the request, the diff of the
  files the turn changed so far, the last three commands the turn ran
  (`bash` and `eval`) with the end of their output, and the final answer,
  and scores it from 1 to 5 with short reasons. Work that could have been
  checked and was not scores lower, a check that failed and was left failing
  scores at most 2, and work whose checks pass is accepted. A score of 3 or
  more keeps the draft. Below 3, the conversation's model, the `repairer`,
  goes on in the same turn, told the judge's findings and asked to repair
  and finish.
- **Critique**: the `drafter`, the conversation's model, runs the turn. Then
  one or two `critic`s, side by side and read-only, are shown the same request,
  diff, commands and answer and report blocking and non-blocking issues,
  never style; a check among the commands that failed and was left failing
  is blocking. When any reports a blocking issue, the drafter goes on in the
  same turn, told the issues, and revises once; otherwise the draft stands.

Everything a leg does is part of the turn and of the conversation's history:
the follow-up message a repairer or reviser is given shows as the reader's
message inside the turn, then its work. Drafts are written at medium effort,
reviews and repairs at high effort, each within what the model takes. The
judge and critics get at most five minutes; one that fails, is late, or
replies with something that cannot be read keeps the draft, so a review never
fails a turn. A leg that runs the turn gets at most an hour. Cancelling the
turn stops whichever leg is running.

When the model of a leg that runs the turn (solver, drafter, repairer or
reviser) declines to answer, the leg is played again by the `review` slot's
model when another provider serves it. That model goes on with the same
turn from where it stood: the prompt, or the repairer's or reviser's
message, and every step finished before the refusal stay in the history,
and the refused request leaves nothing behind. The `Fusion` event shows it
as one more leg of the same role, right after the refused one, with that
model and the note `fallback after refusal`. Without a `review` model of
another provider the refusal ends the turn as it does without fusion, and
`/retry` asks again.

### Roles and slots

| Role               | Model                                                              |
| ------------------ | ------------------------------------------------------------------ |
| root               | The conversation's own model.                                      |
| cheap              | The `routine` slot's model, else the root.                         |
| judge, critic      | The `review` slot's model, else the root.                          |

A critique at `max` asks the `review` slot's model and the root as critics,
the one of another provider than the conversation's first, and each model
once. Point `review` at another provider's model, such as
`codex/gpt-6.2-sol` under a Claude conversation, to have work checked by a
model that does not share the drafter's blind spots.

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

On ten tasks of the [benchmark](benchmark.md), two runs each, with Opus 5.5
as the conversation's model, Sonnet 5.5 as `routine`, Haiku 5.5 as `fast` and
Codex `gpt-6.2-sol` as `review`, every run passed at every level. At list
prices Opus alone cost $1.69, `standard` $0.93 and `high` $1.45; the median
run took 10.0, 8.3 and 18.5 seconds.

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
