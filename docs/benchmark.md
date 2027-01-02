# Benchmark

The scripts in `bench/` run crab on tasks of a public benchmark through
[Harbor](https://www.harborframework.com/) and tune the Fusion policy against
the results. They answer one question with measurements: which is the
cheapest model that still solves a task, and does the policy table send the
task there?

Each task runs in its own container and ends with the benchmark's own check,
so a result is solved or not solved, with what it cost at the models' list
prices.

## What is needed

- Docker, and Harbor on the `PATH` (`uv tool install harbor`).
- A crab login on the host for the provider used, `claude` by default. The
  login is copied into each task container. One that expires, such as a
  subscription login, is refreshed on the host, never in a container, once
  before a job starts (`bench/login.py`); refreshing revokes the token that
  running trials hold, so run one job at a time.
- The static crab binary, built in a container with `sh bench/build.sh`. It
  is written to `build/bench/crab`; build it again after changing crab.

Everything the benchmark writes goes under the git-ignored `build/bench/`.

## The tasks

`bench/tasks.txt` lists the tasks tuning is done on: 30 of the 89 tasks of
Terminal-Bench 2.1, sampled in proportion to the dataset's difficulties with
a fixed seed. `bench/tasks-more.txt` lists the 57 other tasks of the dataset
whose time limit is an hour or less, kept apart so that a table tuned on the
first list is checked on tasks it was not tuned on. `bench/tasks-long.txt`
lists the two tasks whose limit is longer, so the three lists together are
the whole dataset; `--list` gives `run.py` other lists than the first, one
or several of the same dataset. `python3 bench/pick.py` writes a list again:
`--dataset`, `--count` and `--seed` change what is sampled, `--out` where it
is written, and `--without` names a list whose tasks are left out.
Terminal-Bench 2.1 runs on a machine without a GPU, and its tasks are spread
from ones a small model solves to ones the strongest model fails, which is
what tuning a choice between models needs.

## Running a job

```sh
python3 bench/run.py NAME [--fusion LEVEL] [--policy FILE] [--model PROVIDER/MODEL] [--handover SECONDS] [--after JOB ...] [--skip JOB ...] [--list FILE] [-n 3] [-k 1]
```

One call runs the tasks as one Harbor job named `NAME`, kept in
`build/bench/jobs/NAME`.

| Option      | Meaning                                                                                                   |
| ----------- | --------------------------------------------------------------------------------------------------------- |
| `--fusion`  | `off` (the default), `standard`, `high` or `max`.                                                         |
| `--policy`  | A Fusion policy file to run with, by path or by the name of one in `bench/policies`.                      |
| `--model`   | The conversation's model, `claude/claude-opus-5-5` by default.                                            |
| `--handover` | Seconds after which a weaker model's leg is handed to the conversation's model (`OMC_FUSION_HANDOVER`); never, when left out. |
| `--review`  | A model for the `review` slot, as `provider/model`, asked first as a critic; that provider's login is copied into the container too. |
| `--list`    | The task lists to run, of one dataset, `bench/tasks.txt` by default.                                      |
| `--after`   | Earlier jobs: only the tasks none of them solved are run.                                                 |
| `--skip`    | Earlier jobs: the tasks they ran to a result, solved or not, are left out.                                |
| `--tasks`   | Run only the first N tasks left, to try something out.                                                    |
| `-n`, `-k`  | How many trials run at once, and how many attempts each task gets.                                        |

Each trial keeps, in its `agent` folder, every event crab sent
(`events.jsonl`), every plan Fusion made with the planner's scores
(`fusion_trace.jsonl`, see [Rule labels](models-and-slots.md#rule-labels))
and a summary (`crab_summary.json`).

`python3 bench/results.py [JOB...]` prints one line per job (trials, solved,
broken, cost, minutes per task) and writes one row per trial to
`build/bench/results.jsonl`.

## Baselines

A baseline shows what one model does alone. The policies `only-small`,
`only-mid` and `only-root` in `bench/policies` send every request to one
tier, with Fusion on, so that the planner still rates each task and the
rating is recorded beside the result:

```sh
python3 bench/run.py small --fusion standard --policy only-small
python3 bench/run.py mid   --fusion standard --policy only-mid  --after small
python3 bench/run.py root  --fusion standard --policy only-root --after small mid
```

`--after` makes this a ladder: the mid model runs only the tasks the small
one failed, and the conversation's model only those both failed. A task a
weaker model solved is taken as solved by the stronger ones. That is not
always true, and it is what keeps the baselines cheap. To measure every tier
on every task, leave `--after` out, or complete a ladder's job later with
`python3 bench/run.py mid+rest --fusion standard --policy only-mid --skip mid`.
A job named `NAME+SUFFIX` continues the job `NAME`: `results.py` and
`tune.py` count its trials as that job's, and a trial that broke is left out
once its task has one that did not. Broken trials are run again the same
way, with `python3 bench/run.py NAME+again --skip NAME`.

## Tuning

```sh
python3 bench/tune.py --small small --mid mid --root root
```

The standard level sends a request to the conversation's model when a need's
score reaches that need's bound, to the small model when every score is at or
under its cap, and to the mid model otherwise. `tune.py` tries every
combination of bounds and caps on the measured tasks, without a model call: a
task counts as solved when the tier a table sends it to solved it, at that
tier's cost. The best table solves the most tasks, then costs the least, then
differs the least from the shipped one.

It prints how always using one tier, the cheapest solving tier, the shipped
table and the tuned table do, and how the tuning does on tasks it did not see
(each task in turn left out and the table tuned on the rest). That last line
is the one to trust: with 30 tasks a table can fit them by luck. The tuned
table is written to `build/bench/tuned-policy.json` as a whole policy file.

Confirm it with a real run before shipping it, and compare with the
conversation's model alone:

```sh
python3 bench/run.py tuned --fusion standard --policy build/bench/tuned-policy.json
python3 bench/results.py tuned root
```

To ship it, copy its `standard` level into
`crates/omc-session/src/fusion/policy.json`.

## Results of 2026-12-28: Opus 5.6 and Sonnet 5.6

All 89 tasks of Terminal-Bench 2.1 (the three lists), fusion `off`, one
attempt per pass and two passes per build, three trials at a time, at list
prices. The baseline is the build of `main` before these changes; the other
is the build with them. Time is what the agent ran.

| What ran                       | Pass 1 | Pass 2 | Both             | Cost   | Mean min |
| ------------------------------ | ------ | ------ | ---------------- | ------ | -------- |
| Opus 5.6, baseline             | 78     | 81     | 159 / 178 (89%)  | $52.14 | 3.7      |
| Opus 5.6, this build           | 84     | 83     | 167 / 178 (94%)  | $52.06 | 3.4      |
| Sonnet 5.6, this build         | 82     |        | 82 / 89 (92%)    | $12.65 | 2.8      |

Sonnet 5.6 with this build solves two tasks fewer than Opus 5.6 in a pass
for half the cost, $0.14 a task against $0.29. Its baseline pass was cut
short at 33 tasks when the machine ran out of memory; on those 33 both
builds solved 31.

By list, pass 1 and 2: `tasks.txt` 28 and 28 for both builds,
`tasks-more.txt` 48 and 51 for the baseline, 54 and 53 for this build,
`tasks-long.txt` 2 and 2 for both.

What changed, each from failures read in the baseline's traces, none
naming a task:

- A model that declines a step no longer hands the rest of the task to the
  weaker models. The model that answers in its place plays for two minutes,
  then the conversation's model goes on; when it declines again, the other
  model plays twice as long. Before, a refusal by Opus 5.6 left the task to
  Opus 5.5, then Sonnet, then Haiku.
- The system prompt treats a program the work cannot be done without as part
  of the order (install it), and a conflict in a merge the request asked for
  as part of that work (resolve it). The baseline stopped to ask in both
  cases, with nobody to answer.
- Background runs die with the conversation, so the `bash` description says
  to start a server the request wants left running detached.
- Before ending, the model checks each requirement against what it saw.
- File tools refused outside their folders name those folders and point to
  `bash`; the shell's refusal of file writes follows `cd`, so writes outside
  the working directory run.
- The 5.6 models come before the 5.5 ones in the recommended pools.

What the passes show:

- Solved in both passes of this build and in neither of the baseline:
  `fix-git` (the baseline stopped at the merge conflict) and
  `crack-7z-hash`.
- Between two passes of one build, 3 to 5 tasks change their result, so the
  gap of 8 solved trials in 178 points to a gain but does not prove its size.
- Failed in all four passes: `dna-insert`, `filter-js-from-html`,
  `qemu-startup`, and `qemu-alpine-ssh`, whose check cannot install its own
  packages (apt answers 404).
- Cost and time did not change: the gain is in solved tasks, not price.
- The changes came from reading failures on all 89 tasks, so
  `tasks-more.txt` is not a held-out set for them.
- The agent has the internet. In one baseline trial (`protein-assembly`) the
  model listed the task's folder in the benchmark's public repository
  without opening a file. Web searches in `build-pov-ray` and
  `mteb-leaderboard` returned pages about the tasks themselves, which were
  not opened. In `break-filter-js-from-html` the model looked for `/tests`,
  which is not there while the agent runs. A text search of the logs found
  no trial that opened a published solution or saw a hidden test.

## Results of 2026-12-28, later: a check notice, tried and removed

The same 89 tasks with Sonnet 5.6, fusion `off`, one pass, against the
Sonnet pass above. The build tested had a notice, sent once when a turn that
changed code was about to end with nothing run since or with an answer that
said part of the work was not checked. It also had two fixes for failed calls
seen in everyday use: `edit` explains an empty `ops` list, and `read` takes a
line number doubled in front of a range, such as `a.rs:150:174`.

| What ran                   | Solved        | Cost   | Mean min |
| -------------------------- | ------------- | ------ | -------- |
| Sonnet 5.6, earlier build  | 82 / 89 (92%) | $12.65 | 2.8      |
| Sonnet 5.6, with the notice | 83 / 89 (93%) | $14.14 | 3.5      |

One task more is within the noise of a pass, so this shows no gain. Cost rose
12%; the logs do not show whether the notice was the cause. The notice was
removed and the two fixes kept; the build without the notice was not
measured. The pass ran in two jobs (`check-sonnet`, `check-sonnet-2`) after
the first was stopped at 12 tasks.

## Results of 2026-12-18

All 87 tasks of `bench/tasks.txt` and `bench/tasks-more.txt`, two attempts
each, 174 trials per row, run on one build, the two arms alternating, two
trials at a time. Opus 5.5 is the conversation's model, Sonnet 5.5 the mid
model and Haiku 5.5 the small one and the planner, at list prices. Time is
what the agent ran.

| What ran                  | Solved          | Cost   | Per solved task | Mean min | Median min |
| ------------------------- | --------------- | ------ | --------------- | -------- | ---------- |
| Opus alone (fusion `off`) | 155 / 174 (89%) | $54.98 | $0.35           | 4.0      | 0.9        |
| Fusion `standard`         | 146 / 174 (84%) | $40.02 | $0.27           | 3.8      | 0.9        |

- Standard answered 168 of the 174 prompts with Sonnet at high effort, 6
  with Opus (reasoning or debugging rated 5), and spent $37.22 on Sonnet,
  $2.67 on Opus and $0.13 on the planner.
- It solves 9 fewer tasks, about 6%, for 27% less money; each solved task
  costs 23% less. It is the economy level, not a way to beat Opus.
- Both arms play a refused turn again on another model, so neither loses
  the tasks Opus declines.
- With two attempts per task, a difference of three or four tasks between
  rows is within the noise; this one is not.

The sections below are how we got here. Their conclusions about Sonnet
solving as much as Opus, and about levels beating Opus alone, did not hold
up on repeated runs.

## Results of 2026-12-17: no regression, and a planner that rates difficulty

`bench/tasks-quick.txt` holds the 63 tasks no run took longer than seven
minutes on, cheap enough to run twice per arm. Each row is 126 trials, run
the same day, alternating arms:

| What ran                                          | Solved | Cost   | Min per task |
| ------------------------------------------------- | ------ | ------ | ------------ |
| Standard, build of 2026-12-14                     | 107    | $12.08 | 1.0          |
| Standard, build of 2026-12-16                     | 108    | $11.57 | 0.9          |
| Standard, planner rating difficulty               | 108    | $10.96 | 0.8          |
| Opus alone (fusion off)                           | 118    | $22.43 | 1.0          |

- Fusion standard did not get worse between the builds: the earlier,
  better-looking results were a lucky run and an Opus alone that still gave
  up on refusals.
- The planner now rates how hard a request is, not how much of it each
  capability is, so planning or discussing an ordinary feature goes to the
  mid model, not the conversation's: on these tasks it sent 1 of 126 to the
  conversation's model for reasoning, down from 7, at the same solve count
  and 5% less cost.
- Standard costs about half of Opus alone and solves 8% fewer of these tasks.


## Results of 2026-12-16: what Fusion is worth

These are the numbers to go by; the sections after this one are the history
that led to them, and some of what they concluded did not hold up.

All 87 tasks of both lists, one attempt each, run within two days on one
build, Opus 5.5 as the conversation's model, at list prices. Opus alone here
already plays a refused turn again on another model.

| What ran                                             | Solved | Cost   | Total min |
| ---------------------------------------------------- | ------ | ------ | --------- |
| Opus alone (fusion off)                              | 78     | $28.44 | 324       |
| Fusion standard: Sonnet first                        | 67     | $19.39 | 357       |
| Opus drafts, Sonnet critiques (shipped `high`)       | 73     | $27.48 | 312       |
| Opus drafts, Sonnet and Haiku critique (shipped `max`) | 81   | $33.31 | 417       |
| Opus drafts, GPT-6.2 Sol critiques (`--review`)      | 73     | $42.21 | 327       |

What they show:

- **Runs of the same thing differ by about four tasks.** The four rows with
  Opus drafting are the same process until the review: 78, 73, 81 and 73.
  Twelve of the failures in the `high` row were drafts Opus failed on its
  own, with no revision. No difference between these rows is beyond that
  noise.
- **Review is not shown to help.** Looking only at the trials a critic sent
  back for revision: with two critics, 27 were revised and one task was
  gained that Opus alone failed; with one Sonnet critic, 11 were revised and
  at least one was lost, when the revision ran into the time limit; with a
  critic of another family, 19 were revised, none was gained and two that
  every other run solved were lost. Review costs up to a fifth more, and half
  as much again with a critic of another provider.
- **Sonnet first is cheaper and solves less.** Standard cost 32% less than
  Opus alone and solved 11 fewer tasks here; a day earlier the same table
  solved 72.5. Over every run of both models on the 75 tasks they share,
  Sonnet solves about six fewer than Opus for under half the cost. The
  earlier finding that Sonnet solves as much as Opus was a lucky run.
- **What did help is not Fusion.** Playing a refused turn again on another
  model gained six tasks, and it now happens with fusion off too.

So on these tasks no mix of these models solves more than the strongest one
alone. Fusion standard is a way to spend a third less for about a tenth
fewer hard tasks solved; high and max are the conversation's model with a
review that is not shown to pay for itself.

## Results of 2026-12-14

Opus 5.5 as the conversation's model, Sonnet 5.5 as the mid model and Haiku
5.5 as the small one and the planner, at list prices. Time is what the agent
ran, in minutes.

All 87 tasks of both lists, the shipped tables against Opus alone (fusion
off). A task with two attempts counts as their mean. The last three columns
are over the tasks both the row and Opus alone solved, where time compares
like with like: Opus alone ends ten trials within seconds by declining to
answer, and a trial that goes on to the task's time limit costs half an
hour.

| What ran        | Solved | Cost   | Total min | Both solved | Min there, row / Opus | Median there, row / Opus |
| --------------- | ------ | ------ | --------- | ----------- | --------------------- | ------------------------ |
| Opus alone      | 69     | $27.12 | 266       |             |                       |                          |
| Fusion standard | 72.5   | $15.68 | 371       | 64          | 189 / 197             | 0.55 / 0.79              |
| Fusion high     | 70     | $16.26 | 307       | 59          | 194 / 183             | 0.79 / 0.82              |
| Fusion max      | 75     | $22.44 | 379       | 64          | 268 / 210             | 0.90 / 0.80              |

The 30 tasks of the first list, two attempts each, per 30 tasks:

| What ran                                        | Solved | Cost  | Mean min | Median min |
| ----------------------------------------------- | ------ | ----- | -------- | ---------- |
| Fusion standard, shipped table                  | 28.5   | $5.47 | 3.9      | 0.6        |
| Opus alone (fusion off, and `only-root`)        | 27     | $8.81 | 4.6      | 0.9        |
| Fusion standard, the table before this tuning   | 27     | $8.64 | 4.6      | 0.9        |

And one attempt each of what was tried on the way:

| What ran                                        | Solved | Cost  | Mean min |
| ----------------------------------------------- | ------ | ----- | -------- |
| Sonnet alone (`only-mid`)                       | 26     | $4.37 | 3.5      |
| Haiku alone (`only-small`)                      | 19     | $0.49 | 2.7      |
| Cascade: Sonnet drafts, Opus judges and repairs | 25     | $6.81 | 4.5      |
| Cascade: Haiku drafts, Opus judges and repairs  | 24     | $7.42 | 5.3      |
| Standard with the mid model at low effort       | 28     | $5.47 | 4.2      |

What they show, and what was changed for it:

- The planner's scores say little about which model a task needs: Haiku
  solved tasks rated 5 for reasoning and code generation and failed tasks
  rated 2 or lower, and searching the bounds with `tune.py` found no table
  that held up when run. The earlier table sent nearly every task to the
  conversation's model, so it did what Opus alone does at Opus's price.
- Sonnet alone solves about as many of these tasks as Opus for half the
  cost. Every level therefore now drafts with the mid model unless reasoning
  or debugging is rated 5.
- On eight of the 87 tasks Opus declines to answer, and on most of them
  another model of the provider answers. A refused leg is now played again
  by the provider's other models. This is where most of the tasks gained
  over Opus alone come from.
- Cascades did not pay: the judge accepted work the benchmark failed and
  rejected work it passed, so they cost more time and solved no more. The
  high and max levels therefore critique, with no judge's score.
- One frontier critic rarely finds a blocking issue, so high solves about
  what standard does. A second, smaller critic at max reports more, the
  drafter revises on about half the tasks, and more are solved, at the price
  of time.
- Standard is cheaper and solves more than Opus alone, and on the tasks both
  solve it is a little faster. It is not faster over all 87 tasks: it goes on
  working where Opus declines at once, and five of its trials ran to the
  time limit.
- High and max are cheaper and solve more than Opus alone, and are not
  faster: the review comes after the draft.
- Lower effort for the mid model made nothing faster: the time goes to the
  commands a task runs, not to the model.
- A difference of two or three tasks between rows is within the noise of one
  or two attempts per task.

## Results of 2026-12-15

Two changes made after the tables above, each measured on the tasks it is
about, one attempt each:

- **Refusals with fusion off.** A refused turn is now played again by the
  provider's other models with fusion off too. On the eight tasks Opus alone
  had declined, fusion off solved none before and six after, for $1.14.
- **Handing a long leg over.** With a ten-minute handover, three trials had
  their Sonnet leg handed to Opus (`extract-moves-from-video`,
  `install-windows-3.11`, `make-doom-for-mips`). Opus solved none of them,
  and one had been solved by Sonnet alone before. The handover is therefore
  off unless `--handover` or `OMC_FUSION_HANDOVER` sets it.

A job starts by removing the containers and networks a stopped job left
behind. Start long jobs detached from the terminal, and run heavy tasks one
at a time (`-n 1`) on a machine that is also used for other work.

## What it does not measure

- Follow-up prompts: every task is one prompt.
- Other kinds of work than long terminal tasks, where review may be worth
  more or less than here.
- Small effects: with one attempt per task, a level would have to gain five
  tasks or more of 87 to show. `-k 3` narrows that, at three times the cost.
