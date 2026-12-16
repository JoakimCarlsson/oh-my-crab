# oh-my-crab

`crab` is a coding-agent harness: the agent loop, the tools and the model
providers for one conversation, with no interface of its own. It talks to the
program that started it with JSON lines on standard input and output, so any
front end can drive it, and it can send routine work to a cheaper model.

Inspired by [Pi](https://github.com/earendil-works/pi) and
[oh-my-pi](https://github.com/can1357/oh-my-pi).

It is primarily used by
[pandemonium](https://github.com/JoakimCarlsson/pandemonium), which starts it
for each agent session and draws the conversation itself. Any other front end,
such as a terminal UI, can use the same protocol, and `crab exec` runs one
prompt from a script or CI job.

## Fusion: spend less on routine work

You pick one model for a conversation. With Fusion on, crab decides prompt
by prompt which models do the work, and you get one answer back.

Measured on 87 [Terminal-Bench 2.1](https://www.tbench.ai/) tasks with Opus
5.5 as the conversation's model (December 2026, list prices, one attempt per
task):

| What ran                                | Tasks solved | Cost   |
| --------------------------------------- | ------------ | ------ |
| Opus alone                              | 78           | $28.44 |
| Fusion `standard`: Sonnet first         | 67           | $19.39 |
| Fusion `high`: Opus, one critic         | 73           | $27.48 |
| Fusion `max`: Opus, two critics         | 81           | $33.31 |

Read it plainly: runs of the same setup differ by about four tasks, so
`high` and `max` solve what Opus alone does and are not shown to solve more.
`standard` is the level with a measured effect: about a third cheaper, and
about a tenth fewer hard tasks solved. No mix of these models beat the
strongest one alone. How it works:

- **A planner rates each prompt** on reasoning, code generation, debugging
  and tool use, and a policy table turns the rating into a plan. The table is
  a plain JSON file you can replace per user or per project.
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

With or without Fusion, a refusal is not the end of a turn: when a model
declines to answer, the turn goes on with the provider's other models from
where it stood. Opus declined 9 of the 87 tasks outright, and this recovered
six of them.

Set Fusion per conversation with the `fusion` setting: `off` (the default),
`standard`, `high` or `max`. [Models and slots](docs/models-and-slots.md#fusion)
describes it in full, and [Benchmark](docs/benchmark.md) has every
measurement, what they do not show, and the scripts in `bench/` to run them
again yourself.

## What else it does

- **Tools:** reading, editing and searching code with outlines and
  syntax-aware search, `bash`, web pages, web search, GitHub pull requests and
  issues, a debugger over the Debug Adapter Protocol, and JavaScript scripts
  that call the other tools in a sandbox.
- **Subagents:** parallel subagents, each optionally in a git worktree of its
  own, handing back typed results.
- **Long conversations:** pruning, compaction and recall, with a prompt cache
  that stays stable across turns.
- **Memory** that lasts across conversations and is shared by every worktree
  of a repository.
- **Hooks** in Claude Code's format, and **project trust**, so a cloned
  repository cannot steer the agent until you trust it.
- **Providers:** Claude, Codex, Copilot, Kimi Code, OpenRouter, a dozen hosted
  APIs, local servers, and any Chat Completions endpoint you add.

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
- [Commands](docs/usage.md) and the [wire protocol](docs/wire-protocol.md)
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
