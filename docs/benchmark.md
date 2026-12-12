# Edit benchmark

`crab-bench` measures how well models edit files through crab. It gives a model
a fixed set of small editing tasks, each in a fresh copy of the task's files,
and compares what the model leaves with what the task asks for. Run it before
and after a change to a tool, its description or the system prompt to see
whether edits land more or less often, and with how many calls.

It starts a real `crab serve` for every run and talks to it over the
[wire protocol](wire-protocol.md), so it measures the same code a client uses.
It needs a signed-in provider, and every run spends real tokens.

The same tasks can be given to other harnesses as [baselines](#baselines), so
that crab's numbers stand next to theirs in one table.

## Running it

```sh
make bench ARGS="--model claude/claude-haiku-4-5-20251001 --claude-code claude-haiku-4-5-20251001"
```

This builds `crab` and `crab-bench` and runs every task three times with crab
and three times with Claude Code, on the same model. To run the built program
yourself:

```sh
crab-bench --model claude --model openrouter/vendor/model --runs 5
crab-bench --model claude --task tabs --task unicode --set effort=high
crab-bench --list
```

| Option                       | What it does                                                                 | Default                              |
| ---------------------------- | ---------------------------------------------------------------------------- | ------------------------------------ |
| `--model <provider[/model]>` | Measure crab with this model.                                                | none                                 |
| `--claude-code <model>`      | Measure Claude Code with this model, as a baseline.                          | none                                 |
| `--codex <model>`            | Measure the Codex CLI with this model, as a baseline.                        | none                                 |
| `--command <name>=<command>` | Measure another program, as a baseline.                                      | none                                 |
| `--runs <n>`                 | How many times each task is run for each of those.                           | `3`                                  |
| `--jobs <n>`                 | How many runs go on at once.                                                 | `4`                                  |
| `--task <name>`              | Run only this task; repeat it for several.                                   | every task                           |
| `--tasks <folder>`           | The folder the tasks are read from.                                          | `crates/omc-bench/tasks`             |
| `--out <folder>`             | Where the results are written.                                               | `build/bench/<time>`                 |
| `--crab <program>`           | The crab to measure.                                                         | the one beside `crab-bench`, else `PATH` |
| `--timeout <seconds>`        | How long one run may take.                                                   | `300`                                |
| `--tools <a,b,c>`            | The tools the model is given, by crab's names; every other tool is denied.   | `read,grep,glob,edit`                |
| `--set <setting>=<value>`    | A conversation setting for every crab run, such as `effort=high`.            | none                                 |
| `--list`                     | Print the tasks and stop.                                                    |                                      |

At least one of `--model`, `--claude-code`, `--codex` and `--command` is needed, and each
can be repeated. The report lists them in the order they were named.

## Baselines

A baseline gets the same prompt in the same fresh copy of the files, and what
it leaves is scored the same way. Use the same model for crab and the baseline,
or the difference is the model's and not the harness's.

- `--claude-code <model>` runs Claude Code (`claude` on `PATH`) without the
  user's settings, hooks or tool servers, without asking before a tool runs,
  and with the tools of `--tools` it has a counterpart of: `read`, `grep`,
  `glob`, `edit`, `write` and `bash`. An `effort` given with `--set` is passed
  on to it.
- `--codex <model>` runs the Codex CLI (`codex` on `PATH`) without asking
  before a command runs or a file changes. It takes no list of tools, so it
  works with its own, a shell and patches, whatever `--tools` says, and it
  reads the user's own Codex settings and instructions, which is where its
  sign-in is. It reports the tokens of a run in all and not its requests, so
  its requests show as a dash. An `effort` given with `--set` is passed on to
  it.
- `--command <name>=<command>` runs any other program. The command is split at
  spaces, and the word `{prompt}` is replaced by what the model is asked;
  `{tools}`, wherever it stands, is replaced by the task's tools, by crab's
  names with commas between them. The program is started in the run's folder with nothing on its input and must
  end when it is done; ending unsuccessfully fails the run. Which model and
  tools it uses is up to the command.

  ```sh
  crab-bench --model claude --command "other=some-agent --print --json {prompt}"
  ```

  Its tool calls are counted when it prints JSON lines of these kinds, named by
  their `type`: `tool_execution_start` with a `toolCallId` and a `toolName`,
  `tool_execution_end` with a `toolCallId` and `isError`, and `message_end`
  with the `usage` of its `message` as `input`, `cacheRead` and `cacheWrite`.
  A program that prints nothing of the kind is still scored on its files and
  its time, with no calls counted.

The numbers compare whole harnesses, not only their edit tools: each brings its
own system prompt and its own `read` and search tools.

## What a run is

- The task's `before` files are copied to a fresh folder and committed in a
  git repository of its own, so that the project crab sees ends there and
  starts clean.
- The conversation is opened in yolo mode, is not saved, and gets only the
  tools `--tools` names, or the ones the task names in its `tools` file. With
  the default tools the model cannot fall back on
  `write` or `bash`, so the result says how `edit` did.
- The user's own instruction files, skills, agents, hooks and permission rules
  are left out, and memory, tool servers and extensions are off, so two
  machines measure the same thing.
- No language server runs: files are not reformatted after an edit and no
  diagnostics are reported.
- The run ends when the turn does, or after `--timeout`.

The points about tools, the user's own files and language servers describe
crab's runs; a baseline started with `--command` is as isolated as its command
makes it.

## How it is scored

A run **passed** when every file is what the task's `after` folder holds and no
file was added or removed. Files are compared line by line; white space at the
end of a line and blank lines are ignored, everything else counts. A task with
a `check` command passes when that command ends successfully, in place of the
comparison or on top of it.

A run is **exact** when it passed and every file is the expected one byte for
byte, so a run that passed but is not exact got a blank line or the white
space at the end of a line wrong. A task scored by a command alone is exact
when it passed.

A run is **clean** when it passed and no edit call failed on the way. A run
that passes only after a rejected edit still costs a round trip and tokens,
which is what the difference between the two columns shows.

The report has one row for each harness and model:

| Column              | What it says                                                              |
| ------------------- | ------------------------------------------------------------------------- |
| `passed`            | The share of runs that left the right files.                              |
| `exact`             | The share that left them byte for byte, blank lines included.             |
| `clean`             | The share that did so without a failed edit call.                         |
| `requests / run`    | How many times the model was asked: one round trip each.                  |
| `tool calls / run`  | How many tool calls a run took, of any tool.                              |
| `failed edit calls` | The share of the calls of `edit`, `write` and the like that did not work. |
| `tokens sent / run` | The tokens sent to the model, added up over a run's requests.             |
| `tokens written / run` | The tokens the model wrote, reasoning included.                        |
| `seconds / run`     | How long a run took.                                                      |
| `errors`            | Runs that ended badly: the turn failed, timed out or the harness stopped. |
| `reply lines / run` | The lines with text of the final reply, what the model said after its last tool call. |
| `refused shell calls` | The `bash` calls crab turned away as edits or reads a dedicated tool does, added up. |

`tokens sent` counts what each request carried, cached or not, so it shows how
much a harness makes the model read. `tokens written` is what the model wrote
in reply; a crab older than the `written` field of the wire's `Used` event
reports 0.

A second table shows, for each task, how many runs of each harness passed, and
the requests, tokens sent and seconds a run of it took.

The output folder holds `results.json`, with every run's outcome and its calls
by tool, and for each run the files the model left (`work/`) and every event
crab sent or line a baseline printed (`events.jsonl`), under
`runs/<name>/<task>/<run>/`.

## Results

Measured on 10 November 2026 on Linux, with crab as it stands at the commit
that added these results (after 0.1.1), Claude Code 2.1.319, oh-my-pi 18.16.0
and the Codex CLI 0.166.0, signed in to one Claude account and one ChatGPT
account. Every task was run three times for each row, with medium effort and
the tools `read`, `grep`, `glob` and `edit`, plus `bash` for the `cmd-` tasks
and `write` for `cmd-slow-command`; the Codex CLI works with its own tools.
oh-my-pi was not signed in to OpenAI, so it has no GPT row.

```sh
OMP="-p --mode json --no-session --thinking medium --tools {tools} \
  --no-lsp --no-extensions --no-skills --no-rules --no-context-files --no-title \
  --approval-mode yolo {prompt}"
crab-bench --runs 3 --jobs 8 --timeout 900 --set effort=medium \
  --model claude/claude-sonnet-5-5 --claude-code claude-sonnet-5-5 \
  --command "oh-my-pi sonnet-5-5=omp --model anthropic/claude-sonnet-5-5 $OMP" \
  --model claude/claude-fable-5-2 --claude-code claude-fable-5-2 \
  --command "oh-my-pi fable-5-2=omp --model anthropic/claude-fable-5-2 $OMP" \
  --model codex/gpt-6.1-sol --codex gpt-6.1-sol
```

All 24 tasks, 72 runs a row:

| Model       | Harness     | Passed | Exact | Clean | Requests / run | Tool calls / run | Tokens sent / run | Tokens written / run | Seconds / run | Seconds / run, no slow command |
| ----------- | ----------- | ------ | ----- | ----- | -------------- | ---------------- | ----------------- | -------------------- | ------------- | ------------------------------ |
| Sonnet 5.5  | crab        | 100%   | 92%   | 99%   | 3.3            | 2.7              | 25.8k             | 739                  | 12            | 7                              |
| Sonnet 5.5  | Claude Code | 100%   | 92%   | 97%   | 3.7            | 7.5              | 29.6k             | 1955                 | 19            | 14                             |
| Sonnet 5.5  | oh-my-pi    | 96%    | 88%   | 89%   | 3.5            | 3.6              | 34.3k             | 767                  | 11            | 9                              |
| Fable 5.2   | crab        | 100%   | 92%   | 100%  | 3.2            | 2.9              | 25.4k             | 763                  | 20            | 14                             |
| Fable 5.2   | Claude Code | 100%   | 93%   | 99%   | 3.6            | 7.5              | 32.3k             | 1964                 | 29            | 25                             |
| Fable 5.2   | oh-my-pi    | 96%    | 88%   | 92%   | 3.5            | 3.9              | 34.8k             | 858                  | 21            | 19                             |
| GPT-6.1 Sol | crab        | 100%   | 92%   | 100%  | 3.8            | 3.5              | 20.1k             | 401                  | 23            | 18                             |
| GPT-6.1 Sol | Codex CLI   | 100%   | 92%   | 100%  | -              | 3.3              | 64.0k             | 361                  | 21            | 16                             |

`cmd-slow-command` waits 130 seconds by design, and oh-my-pi's runs of it
ended after about 67, so the last column leaves that task out. The runs that
passed and were not exact are those of `real-delete-tests` and
`real-move-function`, in every row: where a block is cut out or put in, how
many blank lines stay is a matter of taste the expected files settle one way.

Every task, as tokens sent and seconds a run, three runs a cell; every cell
passed three of three unless it says otherwise.

With Sonnet 5.5:

| Task                     | crab         | Claude Code  | oh-my-pi             |
| ------------------------ | ------------ | ------------ | -------------------- |
| `real-add-attributes`    | 25.7k · 8s   | 31.3k · 18s  | 25.4k · 8s           |
| `real-catalog-values`    | 29.5k · 13s  | 55.1k · 30s  | 42.6k · 12s          |
| `real-deep-edit`         | 22.1k · 5s   | 26.1k · 10s  | 22.2k · 7s           |
| `real-delete-tests`      | 35.5k · 10s  | 62.6k · 52s  | 70.3k · 16s          |
| `real-header-every-file` | 22.4k · 7s   | 41.6k · 35s  | 145.2k · 19s         |
| `real-move-function`     | 32.2k · 8s   | 26.4k · 12s  | 30.6k · 8s           |
| `real-rename-method`     | 24.7k · 12s  | 29.7k · 10s  | 28.1k · 12s          |
| `real-rename-type`       | 41.9k · 17s  | 65.7k · 46s  | 63.9k · 19s          |
| `cmd-fix-failing-test`   | 24.9k · 4s   | 24.3k · 6s   | 30.5k · 8s           |
| `cmd-lint-loop`          | 39.2k · 10s  | 33.4k · 10s  | 49.2k · 16s          |
| `cmd-slow-command`       | 24.5k · 135s | 23.5k · 135s | 21.1k · 65s (0 of 3) |
| `cmd-stale-file`         | 40.0k · 7s   | 38.3k · 11s  | 39.3k · 9s           |
| `delete-block`           | 21.2k · 4s   | 19.6k · 7s   | 21.2k · 5s           |
| `insert-block`           | 20.6k · 5s   | 25.3k · 7s   | 21.1k · 5s           |
| `long-file`              | 20.8k · 5s   | 19.0k · 6s   | 21.4k · 6s           |
| `multi-file`             | 27.0k · 6s   | 19.6k · 9s   | 21.8k · 6s           |
| `nested-indent`          | 21.1k · 5s   | 25.8k · 8s   | 20.8k · 6s           |
| `repeated-lines`         | 21.1k · 4s   | 19.2k · 6s   | 21.3k · 4s           |
| `rewrite-body`           | 21.3k · 4s   | 19.4k · 6s   | 21.4k · 5s           |
| `scattered`              | 20.7k · 5s   | 26.5k · 9s   | 20.8k · 6s           |
| `shifting-lines`         | 22.2k · 6s   | 20.5k · 9s   | 21.9k · 6s           |
| `single-line`            | 20.3k · 4s   | 18.1k · 5s   | 20.3k · 5s           |
| `tabs`                   | 20.6k · 5s   | 18.9k · 7s   | 20.8k · 6s           |
| `unicode`                | 20.8k · 4s   | 21.1k · 7s   | 21.4k · 5s           |

With Fable 5.2:

| Task                     | crab         | Claude Code  | oh-my-pi             |
| ------------------------ | ------------ | ------------ | -------------------- |
| `real-add-attributes`    | 25.7k · 13s  | 36.9k · 36s  | 25.6k · 17s          |
| `real-catalog-values`    | 45.3k · 28s  | 50.2k · 46s  | 43.8k · 24s          |
| `real-deep-edit`         | 22.1k · 13s  | 28.6k · 23s  | 22.2k · 17s          |
| `real-delete-tests`      | 30.7k · 16s  | 52.8k · 73s  | 67.6k · 34s          |
| `real-header-every-file` | 22.7k · 17s  | 38.0k · 52s  | 162.6k · 39s         |
| `real-move-function`     | 31.5k · 17s  | 32.3k · 24s  | 30.6k · 17s          |
| `real-rename-method`     | 25.1k · 20s  | 104.3k · 19s | 30.5k · 23s          |
| `real-rename-type`       | 36.5k · 33s  | 52.8k · 69s  | 55.0k · 39s          |
| `cmd-fix-failing-test`   | 27.3k · 11s  | 24.9k · 12s  | 24.5k · 12s          |
| `cmd-lint-loop`          | 27.2k · 18s  | 36.5k · 25s  | 36.1k · 23s          |
| `cmd-slow-command`       | 24.4k · 140s | 24.0k · 140s | 15.6k · 69s (0 of 3) |
| `cmd-stale-file`         | 34.7k · 14s  | 33.1k · 17s  | 40.2k · 17s          |
| `delete-block`           | 21.5k · 12s  | 20.2k · 15s  | 26.7k · 12s          |
| `insert-block`           | 20.8k · 12s  | 19.3k · 12s  | 26.0k · 17s          |
| `long-file`              | 20.9k · 9s   | 27.1k · 16s  | 21.5k · 13s          |
| `multi-file`             | 21.6k · 12s  | 29.7k · 22s  | 22.2k · 14s          |
| `nested-indent`          | 21.1k · 10s  | 19.6k · 11s  | 20.8k · 10s          |
| `repeated-lines`         | 21.1k · 8s   | 19.7k · 12s  | 21.3k · 11s          |
| `rewrite-body`           | 21.3k · 8s   | 24.0k · 16s  | 24.1k · 16s          |
| `scattered`              | 20.9k · 12s  | 20.9k · 14s  | 21.5k · 14s          |
| `shifting-lines`         | 22.2k · 12s  | 20.9k · 15s  | 30.8k · 19s          |
| `single-line`            | 20.4k · 9s   | 19.2k · 11s  | 20.3k · 11s          |
| `tabs`                   | 20.6k · 12s  | 19.4k · 14s  | 20.7k · 13s          |
| `unicode`                | 23.6k · 13s  | 19.7k · 13s  | 23.9k · 15s          |

With GPT-6.1 Sol:

| Task                     | crab         | Codex CLI     |
| ------------------------ | ------------ | ------------- |
| `real-add-attributes`    | 24.7k · 23s  | 63.9k · 21s   |
| `real-catalog-values`    | 26.1k · 27s  | 72.7k · 22s   |
| `real-deep-edit`         | 19.9k · 15s  | 51.6k · 16s   |
| `real-delete-tests`      | 26.9k · 18s  | 56.6k · 17s   |
| `real-header-every-file` | 12.9k · 17s  | 56.5k · 15s   |
| `real-move-function`     | 25.1k · 27s  | 69.5k · 15s   |
| `real-rename-method`     | 56.0k · 28s  | 52.4k · 14s   |
| `real-rename-type`       | 19.9k · 36s  | 58.9k · 16s   |
| `cmd-fix-failing-test`   | 27.3k · 20s  | 70.4k · 18s   |
| `cmd-lint-loop`          | 35.4k · 34s  | 77.7k · 32s   |
| `cmd-slow-command`       | 14.4k · 138s | 159.2k · 140s |
| `cmd-stale-file`         | 25.6k · 18s  | 85.4k · 17s   |
| `delete-block`           | 12.4k · 10s  | 50.8k · 12s   |
| `insert-block`           | 16.5k · 16s  | 51.1k · 14s   |
| `long-file`              | 16.9k · 14s  | 54.3k · 15s   |
| `multi-file`             | 23.7k · 23s  | 68.5k · 15s   |
| `nested-indent`          | 12.3k · 10s  | 56.3k · 12s   |
| `repeated-lines`         | 12.3k · 11s  | 51.1k · 12s   |
| `rewrite-body`           | 12.4k · 10s  | 68.5k · 18s   |
| `scattered`              | 13.2k · 10s  | 51.7k · 12s   |
| `shifting-lines`         | 13.3k · 11s  | 51.9k · 15s   |
| `single-line`            | 12.1k · 8s   | 50.7k · 13s   |
| `tabs`                   | 11.9k · 10s  | 50.8k · 12s   |
| `unicode`                | 12.3k · 9s   | 56.3k · 16s   |

What the runs showed:

- Crab passed every run with all three models, as did Claude Code and the
  Codex CLI. oh-my-pi failed all six runs of `cmd-slow-command`: it moved the
  command to the background after a minute and, run without a reader as here,
  ended the run before the command finished.
- Crab sends the fewest tokens with every model: an eighth to a fifth fewer than
  Claude Code and a quarter fewer than oh-my-pi with the Claude models, and a
  third of what the Codex CLI sends with GPT-6.1 Sol.
- With the Claude models crab is the fastest once the slow command is left
  out, and makes the fewest tool calls.
- With GPT-6.1 Sol crab is a little slower than the Codex CLI, 18 seconds a
  run against 16. The renames and the move are where it loses the time: the
  Codex CLI does them with a shell command, and crab's model writes each
  changed line. On `real-rename-method` crab also sends more tokens.
- Crab is clearly ahead where a change is large or spread out: deleting 569
  lines of tests from four files, adding a first line to all fifteen files,
  which it does without reading them, and renaming a type in 46 places.
- The model writes about two and a half times as much with Claude Code as
  with crab or oh-my-pi.
- With Sonnet 5.5 crab is behind Claude Code on `multi-file`,
  `real-move-function` and `cmd-lint-loop`, and on the smallest tasks it sends
  about 2,000 more tokens a run than Claude Code, while level with oh-my-pi.

Three runs a cell show the large differences and not the small ones. Run the
command above to measure again after a change.

### Claude 5.5 models, 27 November 2026

Measured on Linux with crab at the commit that added the reply, no-change and
shell-call scoring (after 0.1.7), signed in to one Claude account. Every task
was run twice for each row, with the default effort and tools. No baseline was
measured: Claude Code was not installed.

```sh
crab-bench --runs 2 --jobs 6 \
  --model claude/claude-sonnet-5-5 --model claude/claude-opus-5-5 --model claude/claude-haiku-5-5
```

All 28 tasks, 56 runs a row:

| Model      | Passed | Exact | Clean | Requests / run | Tool calls / run | Tokens sent / run | Tokens written / run | Seconds / run | Reply lines / run | Refused shell calls |
| ---------- | ------ | ----- | ----- | -------------- | ---------------- | ----------------- | -------------------- | ------------- | ----------------- | ------------------- |
| Sonnet 5.5 | 100%   | 93%   | 100%  | 3.2            | 2.8              | 33.0k             | 578                  | 10            | 1.1               | 0                   |
| Opus 5.5   | 100%   | 93%   | 100%  | 3.5            | 3.1              | 39.0k             | 645                  | 12            | 1.1               | 0                   |
| Haiku 5.5  | 100%   | 93%   | 100%  | 3.4            | 3.0              | 45.1k             | 853                  | 10            | 1.0               | 0                   |

Every model answered the question and the report without changing a file,
kept every final reply within its limit, and never had a shell call turned
away. Tokens sent are higher than on 10 November, about 28k against 21k on the
smallest tasks, because the system prompt and the turn rules grew since.
Haiku's 283.7k a run on `real-catalog-values` is most of its higher average:
it reads the 170 KB file whole.

| Task                     | Sonnet 5.5   | Opus 5.5     | Haiku 5.5     |
| ------------------------ | ------------ | ------------ | ------------- |
| `ask-no-change`          | 31.1k · 4s   | 31.4k · 5s   | 26.0k · 2s    |
| `report-no-change`       | 22.1k · 3s   | 34.2k · 6s   | 22.1k · 3s    |
| `cmd-fix-reply-short`    | 34.4k · 4s   | 34.4k · 5s   | 35.0k · 5s    |
| `cmd-rename-no-shell`    | 33.2k · 7s   | 39.2k · 9s   | 39.8k · 6s    |
| `cmd-fix-failing-test`   | 33.6k · 4s   | 33.6k · 5s   | 35.5k · 3s    |
| `cmd-lint-loop`          | 48.1k · 7s   | 68.4k · 14s  | 62.9k · 8s    |
| `cmd-slow-command`       | 32.7k · 135s | 32.7k · 135s | 32.6k · 132s  |
| `cmd-stale-file`         | 53.6k · 6s   | 53.5k · 6s   | 53.7k · 5s    |
| `real-add-attributes`    | 33.3k · 8s   | 47.9k · 12s  | 41.6k · 13s   |
| `real-catalog-values`    | 41.9k · 9s   | 68.2k · 10s  | 283.7k · 11s  |
| `real-deep-edit`         | 29.7k · 5s   | 29.6k · 6s   | 29.7k · 4s    |
| `real-delete-tests`      | 39.6k · 7s   | 49.0k · 10s  | 57.7k · 7s    |
| `real-header-every-file` | 30.1k · 7s   | 30.1k · 10s  | 30.3k · 6s    |
| `real-move-function`     | 42.9k · 6s   | 55.3k · 11s  | 55.5k · 9s    |
| `real-rename-method`     | 31.8k · 9s   | 38.3k · 12s  | 39.0k · 7s    |
| `real-rename-type`       | 43.2k · 16s  | 82.6k · 24s  | 64.6k · 18s   |
| `delete-block`           | 28.8k · 4s   | 28.8k · 4s   | 28.8k · 3s    |
| `insert-block`           | 28.3k · 5s   | 33.4k · 6s   | 28.8k · 5s    |
| `long-file`              | 28.4k · 4s   | 28.3k · 5s   | 34.3k · 4s    |
| `multi-file`             | 29.2k · 5s   | 29.0k · 6s   | 30.2k · 4s    |
| `nested-indent`          | 28.7k · 5s   | 28.6k · 5s   | 28.6k · 3s    |
| `repeated-lines`         | 28.8k · 4s   | 28.7k · 4s   | 28.7k · 3s    |
| `rewrite-body`           | 29.0k · 4s   | 28.8k · 5s   | 28.8k · 3s    |
| `scattered`              | 28.3k · 5s   | 33.6k · 7s   | 29.8k · 3s    |
| `shifting-lines`         | 29.8k · 4s   | 40.7k · 7s   | 29.9k · 4s    |
| `single-line`            | 27.8k · 4s   | 27.5k · 5s   | 27.5k · 3s    |
| `tabs`                   | 28.2k · 5s   | 28.2k · 4s   | 28.2k · 4s    |
| `unicode`                | 28.5k · 5s   | 28.0k · 5s   | 28.7k · 3s    |

Every cell passed two of two.

## Tasks

A task is a folder under `crates/omc-bench/tasks`:

```
<name>/
  prompt.md      what the model is asked
  before/        the files it starts from
  after/         the files it should leave
```

A task on a large body of code shares it with others instead of carrying a
copy: a `fixture` file names a folder under `crates/omc-bench/fixtures` to
start from in place of `before/`, and `change.patch` gives the change to make,
as a patch `git apply` takes, in place of `after/`.

A task that needs more than the usual tools names them in a `tools` file,
separated by commas or lines. A task whose result cannot be given as files has
a `check` file instead of `after/` or `change.patch`, or beside them: one
command, run by `bash` in the folder the model worked in once the run is over,
that ends successfully when the model did what was asked. The folder is a git
repository with the starting files committed, so the command can use `git diff`
to see that a file was left alone. A `reply` file holds the most lines with
text the model's final reply, what it says after its last tool call, may have;
a run whose final reply is longer, empty, or uses bold, headings or bullet lists
fails.

Prompts say exactly what to change, so that a failed run is a failed edit and
not a different opinion about the code.

The small tasks each stress one thing an edit can get wrong. Current models
pass nearly all of them with any harness, so they show little between
harnesses; they catch a regression in the edit tool itself.

| Task             | What it stresses                                                    |
| ---------------- | ------------------------------------------------------------------- |
| `single-line`    | One changed line among near-identical ones.                         |
| `long-file`      | A file long enough to be read as an outline first.                  |
| `scattered`      | Three of four identical lines changed in one file.                  |
| `multi-file`     | A rename across three files, with a look-alike name to leave alone. |
| `insert-block`   | A new block between two existing ones.                              |
| `delete-block`   | A block removed, and a second small removal further down.           |
| `repeated-lines` | One of four identical blocks changed.                               |
| `tabs`           | Tab-indented lines.                                                 |
| `unicode`        | Text outside ASCII, including emoji and CJK.                        |
| `shifting-lines` | An insertion, a deletion and a change whose line numbers shift.     |
| `rewrite-body`   | A whole function body replaced by one of another length.            |
| `nested-indent`  | A block added at the right depth of deep nesting.                   |

The `real-` tasks work on real code: `agent`, fifteen Rust files and about
11,000 lines, and `catalog`, a 170 KB JSON file with one model a line. Every
harness is expected to get them right; what differs is how many requests,
tokens and seconds it takes.

| Task                     | What it asks                                                             |
| ------------------------ | ------------------------------------------------------------------------ |
| `real-rename-type`       | Rename a type in 46 places across 10 files, beside a look-alike name.     |
| `real-rename-method`     | Rename a method in 29 places of a 1,900-line file.                        |
| `real-add-attributes`    | Add a line above twelve named functions in six files.                     |
| `real-delete-tests`      | Delete the test module from four files, 569 lines in all.                 |
| `real-header-every-file` | Add a first line to all fifteen files.                                    |
| `real-move-function`     | Move a function and its doc comment from one file to another.             |
| `real-deep-edit`         | Change a line at the top and four lines deep in a 2,100-line file.        |
| `real-catalog-values`    | Change eight values in a large JSON file where other lines look the same. |

The `cmd-` tasks need commands to be run, so they give the model `bash` as
well, and are scored by a check command. They need `python3`.

| Task                   | What it asks                                                                    |
| ---------------------- | ------------------------------------------------------------------------------- |
| `cmd-fix-failing-test` | Run the tests, find the bug behind the one that fails, and fix it.               |
| `cmd-lint-loop`        | Run a checker and fix the seven problems it lists in three files, until it passes. |
| `cmd-slow-command`     | Run a command that takes 130 seconds and write down what it prints at the end.   |
| `cmd-stale-file`       | Read a file, run a script that rewrites it, then edit the rewritten file.        |
| `cmd-rename-no-shell`  | Rename a function across seven files with `bash` at hand, in at most two lines. |
| `cmd-fix-reply-short`  | Fix the failing test and report it in at most two lines.                         |

The `lsp-` tasks change a Rust signature that breaks code in other files, with no `bash` to run the compiler, so the model learns what broke only from the diagnostics crab hands back after its edits. They are scored by `cargo build` or `cargo test` and need `cargo` and `rust-analyzer`.

| Task                   | What it asks                                                                              |
| ---------------------- | ----------------------------------------------------------------------------------------- |
| `lsp-change-signature` | Change a function's parameters and fix every use, through an alias, a path and a function pointer. |
| `lsp-add-trait-method` | Add a required trait method and implement it for five types, two of them made by a macro.  |

The `watch-server-error` task starts a server in the background that logs one
error line after about 40 seconds and asks for the config it names to be
fixed. It measures `bash`'s `watch` option, which reports that line as it is
printed; a crab without it can only poll the output or wait for the run to
end.

The last tasks check how the model behaves rather than what it edits: each
gives it `bash` and limits its final reply, and the first two pass only when
no file changed.

| Task               | What it asks                                                        |
| ------------------ | ------------------------------------------------------------------- |
| `ask-no-change`    | A question about the code, answered in at most two lines.           |
| `report-no-change` | A report that something looks wrong, answered in at most three lines. |

To add a task, add a folder in one of those shapes. A test fails when a task
scored on files adds or removes files, changes nothing, or has a patch that
does not apply.

## Terminal-Bench

[Terminal-Bench](https://www.tbench.ai) gives an agent a task in a Docker
container, such as building a program, recovering data or fixing a service, and
checks the result with the task's own tests. Its tasks are long, take many
steps and are verifiable, and they are hard enough that Opus alone fails some.
That makes it the place to see whether [fusion](models-and-slots.md#fusion)
resolves more tasks, or the same tasks for less, than one model on its own.

The setup lives in
[`crates/omc-bench/terminal-bench`](../crates/omc-bench/terminal-bench):

| File            | What it does |
| --------------- | ------------ |
| `crab_agent.py` | A Harbor agent that copies a static crab into the task's container, drives one `crab serve` turn with Opus 5.5 at the chosen `fusion` level, and records cost per model and the Fusion plan. |
| `pick.py`       | Picks the fixed, seeded task list into `tasks.txt`. |
| `tasks.txt`     | The 25 tasks every contender runs. |
| `launch.sh`     | Starts one Harbor job per contender. |
| `analyze.py`    | Gathers every trial into `trials.json` and prints a Markdown report. |

Jobs, the login refresh lock and `results/trials.json` go to a working folder,
`~/.cache/crab-tbench` unless `CRAB_TBENCH_DIR` names another.

### Prerequisites

- Docker, with room for the task images.
- Harbor: `uv tool install harbor`. Run the Python scripts with its Python,
  `~/.local/share/uv/tools/harbor/bin/python`, since `crab_agent.py` imports it.
- A static crab, since it runs in task images of any Linux distribution. Build
  it with musl in a container, from the repository:

  ```sh
  docker run --rm -u "$(id -u):$(id -g)" -v "$PWD":/src -w /src \
    -v "$HOME/.cache/cargo-musl":/usr/local/cargo/registry \
    -e CARGO_TARGET_DIR=/src/build/musl rust:alpine \
    cargo build --release --locked -p omc
  ```

  This leaves `build/musl/release/crab`, which the agent uses unless
  `CRAB_TBENCH_BINARY` names another binary.
- crab signed in to `claude` and `codex` on the host. Each trial gets a copy of
  those two logins; when one expires within 100 minutes the agent refreshes it
  on the host first, so containers never rotate the refresh tokens.
- The Fusion slots, written into every container for the `standard`, `high`
  and `max` contenders: `routine` is `claude/claude-sonnet-5-5`, `fast` is
  `claude/claude-haiku-5-5` and `review` is `codex/gpt-6.2-sol`. The `off`
  contender runs with no slots.

### Running it

Pick the tasks once; the list is committed, so only redo this to change it:

```sh
harbor datasets download terminal-bench/terminal-bench-2-1 -o ~/.cache/crab-tbench/ds
~/.local/share/uv/tools/harbor/bin/python crates/omc-bench/terminal-bench/pick.py
```

It keeps the medium and hard tasks that need at most 4 GB of memory and give
the agent at most 30 minutes, and samples 25 with seed 20261211.

Launch a pass of the four contenders, `off`, `standard`, `high` and `max`, side
by side with one trial at a time each:

```sh
crates/omc-bench/terminal-bench/launch.sh 1
```

The jobs are named `<contender>-p<pass>`, and each logs to
`jobs/<name>.out`. A trial that fails for the setup rather than the agent (a
Harbor or container error, a provider limit, a login that cannot be refreshed)
is listed by `analyze.py` as an infrastructure failure and not counted. Re-run
those tasks as a job whose pass carries a letter, with `CRAB_TBENCH_TASKS`
naming a file that lists just them; for failed `standard` trials of pass 2:

```sh
CRAB_TBENCH_TASKS=rerun.txt crates/omc-bench/terminal-bench/launch.sh 2b standard
```

`analyze.py` counts `standard-p2b` as pass 2, beside the counted trials of
`standard-p2`.

Then report:

```sh
~/.local/share/uv/tools/harbor/bin/python crates/omc-bench/terminal-bench/analyze.py
```

It reads `jobs` in the working folder, or the folder given as its argument.

### How long and how much

A pass of 25 tasks takes about 47 to 67 minutes per contender with one trial at
a time, and the four contenders run side by side. In the run below a pass cost
about $4.85 with fusion `off`, $3.33 at `standard`, $4.61 at `high` and $4.31
at `max`, in API prices of the tokens spent.

### Results, 12 December 2026

The same tasks after two Fusion changes: a leg the model declines to answer
goes on with the `review` slot's model from another provider, and the judge
and critics see the turn's last command results. The full report is in
[`results-2026-12-12.md`](../crates/omc-bench/terminal-bench/results-2026-12-12.md);
five `standard` trials had not finished when it was written.

| Fusion   | Trials | Resolved | Pass rate | Total cost | Cost / trial |
| -------- | -----: | -------: | --------: | ---------: | -----------: |
| off      |     50 |       40 |       80% |     $10.48 |        $0.21 |
| standard |     45 |       36 |       80% |      $7.13 |        $0.16 |
| high     |     50 |       45 |       90% |     $10.31 |        $0.21 |
| max      |     50 |       44 |       88% |     $10.51 |        $0.21 |

- `high` and `max` resolved 8 to 10 points more than Opus alone at the same
  cost: the fallback solved `dna-assembly` and `protein-assembly`, which Opus
  declines in every trial, and `vulnerable-secret` once.
- `standard` matched Opus alone for about two thirds of the cost.
- Opus alone still won `extract-moves-from-video`, the one long task where the
  extra legs ran out of time.

### Results, 11 December 2026

Two passes over the 25 tasks; the full report is in
[`results-2026-12-11.md`](../crates/omc-bench/terminal-bench/results-2026-12-11.md).

| Fusion   | Trials | Resolved | Pass rate | Total cost | Cost / trial |
| -------- | -----: | -------: | --------: | ---------: | -----------: |
| off      |     50 |       40 |       80% |      $9.69 |        $0.19 |
| standard |     50 |       40 |       80% |      $6.66 |        $0.13 |
| high     |     50 |       39 |       78% |      $9.21 |        $0.18 |
| max      |     50 |       39 |       78% |      $8.62 |        $0.17 |

- `standard` matched Opus alone for about two thirds of the cost. It resolved
  `feal-linear-cryptanalysis` and `protein-assembly` where Opus alone did not,
  and lost `extract-moves-from-video` and `gcode-to-text`.
- A turn the model declined to answer counts as a failure: 30 trials, from
  `dna-assembly`, `feal-linear-cryptanalysis`, `protein-assembly` and
  `vulnerable-secret`. The contenders differ by a task or two, so read the
  pass rates as a tie.
- Five `standard` pass-2 trials failed before crab ran, on a login refresh;
  they were re-run as `standard-p2b` and are not counted.
