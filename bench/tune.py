"""Tunes the bounds of the standard level's rules against baseline runs of each model tier.

Usage: python3 bench/tune.py --small JOB... --mid JOB... --root JOB... [--out FILE]

The three jobs are baselines of the same tasks run with the policies `only-small`, `only-mid`
and `only-root`, the later ones possibly only on the tasks the earlier ones failed (a ladder).
For each task this gives the planner's scores and, per tier, whether it was solved and what it
cost. A task a tier was not run on because a weaker tier solved it is taken as solved by it, at
that tier's median cost.

The standard level sends a request to the conversation's model when a need's score reaches that
need's bound, to the small model when every score is at or under its cap, and to the mid model
otherwise. Every combination of bounds and caps is scored on the tasks without a model call: a
task counts as solved when the tier it is sent to solved it, at that tier's cost. The best
table solves the most tasks, then costs the least, then differs the least from the shipped one.

Printed: how always using one tier, the cheapest solving tier (the best any table could do),
the shipped table and the tuned table do on the tasks, and how the tuning does on tasks it did
not see (each task in turn left out, the table tuned on the rest). The tuned table is written
as a whole policy file, the shipped one with its standard level replaced, to `--out`, by
default `build/bench/tuned-policy.json`.
"""

from __future__ import annotations

import argparse
import itertools
import json
import statistics
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from results import REPOSITORY, WORK, of_job, rows, task_list  # noqa: E402

SHIPPED = REPOSITORY / "crates" / "omc-session" / "src" / "fusion" / "policy.json"
NEEDS = ("reasoning", "code_generation", "debugging", "tool_use")
TIERS = ("small", "mid", "root")
NEVER = 6
HARD_IDS = {
    "reasoning": "standard.hard-reasoning",
    "debugging": "standard.hard-debugging",
    "code_generation": "standard.hard-codegen",
    "tool_use": "standard.hard-tools",
}


def measured(jobs: dict[str, list[str]]) -> list[dict]:
    """Joins the baseline jobs into one record per task.

    Args:
        jobs: The job names of each tier; a task several of a tier's jobs ran is taken from the last.

    Returns:
        For each task of the task list that has scores and a result for every tier: its `task`,
        `scores` (the median of each need over the runs that rated it), and per tier `solved` and
        `cost`. Tasks without scores, or with a tier that broke, are left out and named on
        standard error.
    """
    all_rows = rows()
    by_tier = {tier: {task: item for job in names for task, item in of_job(all_rows, job).items()} for tier, names in jobs.items()}
    medians = {
        tier: statistics.median([item["cost"] for item in ran.values() if item["cost"] is not None] or [0.0])
        for tier, ran in by_tier.items()
    }
    tasks = []
    for task in task_list()[1]:
        rated = [ran[task]["scores"] for ran in by_tier.values() if task in ran and ran[task]["scores"]]
        record = {"task": task, "solved": {}, "cost": {}}
        weaker_solved = False
        broken = not rated
        for tier in TIERS:
            item = by_tier[tier].get(task)
            if item is None:
                broken = broken or not weaker_solved
                record["solved"][tier] = True
                record["cost"][tier] = medians[tier]
            elif item["solved"] is None:
                broken = True
            else:
                record["solved"][tier] = item["solved"]
                record["cost"][tier] = item["cost"] if item["cost"] is not None else medians[tier]
                weaker_solved = weaker_solved or item["solved"]
        if broken:
            print(f"left out, not measured on every tier: {task}", file=sys.stderr)
            continue
        record["scores"] = {need: round(statistics.median(scores[need] for scores in rated)) for need in NEEDS}
        tasks.append(record)
    return tasks


def tier_of(scores: dict, bounds: dict, caps: dict | None) -> str:
    """Gives the tier the standard level sends a request to.

    Args:
        scores: The request's score for each need.
        bounds: For each need, the score from which the conversation's model answers.
        caps: For each need, the highest score the small model still answers; None for no such rule.

    Returns:
        `root`, `small` or `mid`.
    """
    if any(scores[need] >= bounds[need] for need in NEEDS):
        return "root"
    if caps is not None and all(scores[need] <= caps[need] for need in NEEDS):
        return "small"
    return "mid"


def outcome(tasks: list[dict], tiers: list[str]) -> tuple[int, float]:
    """Sums up sending each task to a tier.

    Args:
        tasks: The measured tasks.
        tiers: The tier each task is sent to, in the same order.

    Returns:
        How many tasks are solved, and the total cost.
    """
    solved = sum(1 for task, tier in zip(tasks, tiers) if task["solved"][tier])
    cost = sum(task["cost"][tier] for task, tier in zip(tasks, tiers))
    return solved, cost


def shipped_table() -> tuple[dict, dict | None]:
    """Reads the bounds and caps of the shipped standard level.

    Returns:
        The bound of each need ([`NEVER`] for a need no rule sends to the conversation's model),
        and the small model's caps, or None when the level has no such rule.
    """
    bounds = dict.fromkeys(NEEDS, NEVER)
    caps = None
    for rule in json.loads(SHIPPED.read_text())["standard"]:
        tier = rule["drafter"]["tier"]
        if tier == "root":
            for need, least in rule.get("at_least", {}).items():
                bounds[need] = min(bounds[need], least)
        elif tier == "small" and rule.get("at_most"):
            caps = {need: rule["at_most"].get(need, 5) for need in NEEDS}
    return bounds, caps


def distance(table: tuple[dict, dict | None], other: tuple[dict, dict | None]) -> int:
    """Measures how far one table is from another.

    Args:
        table: Bounds and caps.
        other: Bounds and caps to compare with.

    Returns:
        The sum of the differences of every bound and cap, a missing small rule counting as caps of 0.
    """
    zero = dict.fromkeys(NEEDS, 0)
    return sum(
        abs(table[0][need] - other[0][need]) + abs((table[1] or zero)[need] - (other[1] or zero)[need])
        for need in NEEDS
    )


def tuned(tasks: list[dict], near: tuple[dict, dict | None]) -> tuple[dict, dict | None]:
    """Finds the best bounds and caps for the tasks.

    Args:
        tasks: The measured tasks to tune on.
        near: The table to stay close to among equally good ones.

    Returns:
        The bounds and caps that solve the most tasks, then cost the least, then are nearest `near`.
    """
    best = None
    best_key = None
    cap_choices = [None] + [dict(zip(NEEDS, caps)) for caps in itertools.product(range(1, 6), repeat=len(NEEDS))]
    seen: dict[tuple, tuple] = {}
    for values in itertools.product(range(2, NEVER + 1), repeat=len(NEEDS)):
        bounds = dict(zip(NEEDS, values))
        for caps in cap_choices:
            tiers = tuple(tier_of(task["scores"], bounds, caps) for task in tasks)
            if tiers not in seen:
                solved, cost = outcome(tasks, list(tiers))
                seen[tiers] = (-solved, round(cost, 6))
            key = (*seen[tiers], distance((bounds, caps), near))
            if best_key is None or key < best_key:
                best_key = key
                best = (bounds, caps)
    assert best is not None
    return best


def held_out(tasks: list[dict], near: tuple[dict, dict | None]) -> tuple[int, float]:
    """Estimates how the tuning does on tasks it has not seen.

    Each task in turn is left out, the table tuned on the others, and the left-out task sent
    where that table sends it.

    Args:
        tasks: The measured tasks.
        near: The table tuning stays close to.

    Returns:
        How many of the left-out tasks are solved, and their total cost.
    """
    tiers = []
    for index, task in enumerate(tasks):
        bounds, caps = tuned(tasks[:index] + tasks[index + 1 :], near)
        tiers.append(tier_of(task["scores"], bounds, caps))
    return outcome(tasks, tiers)


def policy(bounds: dict, caps: dict | None) -> dict:
    """Builds a whole policy from the shipped one with its standard level replaced.

    Args:
        bounds: For each need, the score from which the conversation's model answers.
        caps: The small model's caps, or None for no small rule.

    Returns:
        The policy, as the file holds it.
    """
    table = json.loads(SHIPPED.read_text())
    standard = [
        {"id": HARD_IDS[need], "at_least": {need: bounds[need]}, "pattern": "single", "drafter": {"tier": "root"}}
        for need in NEEDS
        if bounds[need] < NEVER
    ]
    if caps is not None:
        standard.append(
            {
                "id": "standard.trivial",
                "at_most": caps,
                "pattern": "single",
                "drafter": {"tier": "small", "effort": "low"},
            }
        )
    standard.append({"id": "standard.default", "pattern": "single", "drafter": {"tier": "mid", "effort": "medium"}})
    table["standard"] = standard
    return table


def main() -> None:
    """Tunes on the jobs named on the command line, prints the comparison and writes the tuned policy."""
    parser = argparse.ArgumentParser(description="Tune the standard level's bounds against baseline runs.")
    for tier in TIERS:
        parser.add_argument(f"--{tier}", required=True, nargs="+", help=f"the jobs run with only-{tier}")
    parser.add_argument("--out", default=str(WORK / "tuned-policy.json"))
    options = parser.parse_args()
    tasks = measured({tier: getattr(options, tier) for tier in TIERS})
    if not tasks:
        sys.exit("no task was measured on every tier")
    near = shipped_table()
    best = tuned(tasks, near)
    cheapest = [next((tier for tier in TIERS if task["solved"][tier]), "small") for task in tasks]
    lines = {f"always {tier}": outcome(tasks, [tier] * len(tasks)) for tier in TIERS}
    lines["cheapest solving tier"] = outcome(tasks, cheapest)
    lines["shipped table"] = outcome(tasks, [tier_of(task["scores"], *near) for task in tasks])
    lines["tuned table"] = outcome(tasks, [tier_of(task["scores"], *best) for task in tasks])
    lines["tuned, on unseen tasks"] = held_out(tasks, near)
    print(f"{len(tasks)} tasks")
    for name, (solved, cost) in lines.items():
        print(f"{name:24} solved {solved:3}  cost ${cost:7.2f}")
    print(f"shipped bounds {near[0]} caps {near[1]}")
    print(f"tuned   bounds {best[0]} caps {best[1]}")
    Path(options.out).write_text(json.dumps(policy(*best), indent=2) + "\n")
    print(f"wrote {options.out}")


if __name__ == "__main__":
    main()
