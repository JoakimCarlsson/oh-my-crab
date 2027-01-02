# oh-my-crab

`crab` is a coding-agent harness built to be driven by other programs: the
agent loop, the tools and the model providers for one conversation, with no
interface of its own. It speaks JSON lines on standard input and output, so
any front end can drive it. It solves 94% of Terminal-Bench 2.1 with Opus 5.6,
it can run routine work on cheaper models for about a quarter less per solved
task, and it does not give up when a model refuses.

It is the engine of [pandemonium](https://github.com/JoakimCarlsson/pandemonium),
which starts one `crab` per agent session and draws the conversation itself.
`crab exec` runs one prompt from a script or a CI job, and `crab acp` makes it
an Agent Client Protocol agent for an editor.

## Why crab

- **It scores, in the open.** On all 89 tasks of
  [Terminal-Bench 2.1](https://www.tbench.ai/), two passes, Opus 5.6 solved
  167 of 178 (94%) for $52 and Sonnet 5.6 solved 82 of 89 (92%) for $12.65, at
  list prices. [The benchmark page](docs/benchmark.md) has every run, what each
  change was, which tasks still fail and why, and the scripts in `bench/` to
  run all of it yourself.
- **It spends less on routine work.** Fusion picks the model prompt by prompt.
  The economy level costs 27% less than Opus alone and each solved task about
  a quarter less.
- **A refusal does not end a turn.** When a model declines to answer, the turn
  goes on with the provider's other models from where it stood, and the model
  you chose takes over again two minutes later. This recovered six of the nine
  tasks Opus 5.5 declined outright.
- **Any front end can drive it.** One small protocol of a few commands and
  events carries streamed replies, tool calls, approvals, questions, plans,
  queued prompts and every decision the harness makes. Nothing is private to
  one client.
- **A conversation is a tree.** Go back to any turn and branch; the turns you
  left stay saved and can be switched back to or forked into a conversation of
  their own.
- **It keeps a long conversation cheap and sane.** The prompt prefix stays
  byte for byte stable so the provider's cache holds, old output is pruned
  before anything is summarized, and nothing is deleted: the model can `recall`
  any of it.
- **It is safe to point at a repository you just cloned.** Hooks,
  instruction files, skills and plugins that a project brings stay off until
  you trust the project, and permission rules use Claude Code's syntax.

## Fusion: spend less on routine work

You pick one model for a conversation. With Fusion on, crab decides prompt
by prompt which models do the work, and you get one answer back.

Measured on all 87 Terminal-Bench 2.1 tasks that run in an hour or less, two
attempts each (174 trials per row), with Opus 5.5 as the conversation's model
(December 2026, list prices):

| What ran                       | Solved          | Cost   | Cost per solved task |
| ------------------------------ | --------------- | ------ | -------------------- |
| Opus alone (fusion `off`)      | 155 / 174 (89%) | $54.98 | $0.35                |
| Fusion `standard` (economy)    | 146 / 174 (84%) | $40.02 | $0.27                |

`standard` is the economy level: it solves about 6% fewer tasks for 27% less
money. It is not more accurate than Opus alone, and no mix of Claude models we
measured was; `high` and `max`, which keep your own model and add a review,
were within the noise of Opus alone. How it works:

- **A planner rates each prompt** on how hard it is, and a policy table turns
  the rating into a plan. The table is a plain JSON file you can replace per
  user or per project.
- **`standard` gives most work to a mid model**, keeps your own model for the
  hardest reasoning and debugging, and sends the trivial to a small one.
- **`high` and `max` keep your model and add review.** One critic, or two,
  read the diff, the commands that ran and the answer, and your model revises
  once when they find a blocking issue.
- **It follows the conversation, not the last message.** A follow-up, a
  question about the last answer or a complaint stays on the model doing the
  work, and a long conversation moves to another model only when that is
  cheaper than reading its warm prompt cache.
- **You see every decision.** Each turn reports the rule that fired, the
  models that played each role and how each leg ended.

Set Fusion per conversation with the `fusion` setting: `off` (the default),
`standard`, `high` or `max`. [Models and slots](docs/models-and-slots.md#fusion)
describes it in full.

## What the numbers do not show

The 94% is the build of 28 December, and its changes were made after reading
the failures of an earlier build on the same 89 tasks, so no part of the set
is held out. Between two passes of one build, 3 to 5 tasks change their
result. A later build with a rewritten, much shorter system prompt solved 81
(Sonnet) and 80 (Opus) in one pass each: no better, and inside that noise. The
leaderboard does not take community submissions, so these results are our
own, from the scripts in this repository. The agent has the internet; the
benchmark page records what a search of the logs found about it.

## What else it does

- **Tools:** reading, editing and searching code with outlines and
  syntax-aware search, `bash` with background runs you can watch for a pattern,
  web pages, web search, GitHub pull requests and issues, a debugger over the
  Debug Adapter Protocol, and JavaScript scripts that call the other tools in
  a sandbox.
- **Plans and goals:** a plan mode that only looks, with a second model
  reviewing the plan before you see it, and `/goal` to keep working toward an
  objective within a token budget.
- **Subagents:** parallel subagents, each optionally in a git worktree of its
  own, handing back results checked against a schema.
- **Memory** that lasts across conversations and is shared by every worktree
  of a repository.
- **Hooks** in Claude Code's format, skills, agent definitions and MCP tool
  servers.
- **Providers:** Claude, Codex, Kimi Code, OpenRouter, a dozen hosted APIs,
  local servers, and any Chat Completions endpoint you add.

## Install

```sh
make install
```

This installs `crab` under `~/.local/bin`. Set `PREFIX` to install elsewhere.

## Quick start

```sh
crab providers                 # which providers exist and how each signs in
crab exec "What does this project do?"   # one prompt in, the answer out
crab serve                     # hold a conversation over standard input and output
crab acp                       # act as an Agent Client Protocol agent for an editor
```

A client of `crab serve` sends `Open`, then `Prompt`, and reads events until
`Finished`. Here with Fusion on:

```json
{"Open":{"directory":"/path/to/project","provider":"claude","model":null,"yolo":false,"defaults":[["fusion","standard"]]}}
{"Prompt":{"text":"What does this project do?","files":[]}}
```

[Getting started](docs/getting-started.md) walks through signing in and a
first conversation.

## Documentation

The full documentation is in [docs/](docs/README.md):

- [Getting started](docs/getting-started.md) and [concepts](docs/concepts.md)
- [Commands](docs/usage.md), the [wire protocol](docs/wire-protocol.md) and
  [`crab acp`](docs/acp.md), the Agent Client Protocol agent
- [Tools](docs/tools/README.md)
- [Models, slots and Fusion](docs/models-and-slots.md) and the
  [benchmark](docs/benchmark.md)
- [Configuration](docs/configuration.md): every file and environment variable
- [Providers](docs/providers/overview.md)
- [Hooks](docs/extending/hooks.md) and [project trust](docs/extending/project-trust.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Development](docs/development.md)

## License

MIT, see [LICENSE](LICENSE).
