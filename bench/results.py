"""Reads the trials of the benchmark's Harbor jobs, and prints how each job did.

Usage: python3 bench/results.py [JOB...]

Every trial under `build/bench/jobs` becomes one row, written to `build/bench/results.jsonl`;
with job names, only those jobs are printed. A row holds the job, the task, whether it was
solved, what it cost in US dollars at list prices, how long the agent ran, the planner's scores
and the rule answered with (when Fusion was on), the cost per model, and the error when the
trial broke: no reward was given, or the login was revoked under it.

A job named `NAME+SUFFIX` continues the job `NAME`: its trials count as that job's, which is
how broken trials are run again (`run.py NAME+again --skip NAME`). A broken trial is left out
once the task has a trial that is not.
"""

from __future__ import annotations

import json
import statistics
import sys
from datetime import datetime
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parents[1]
WORK = REPOSITORY / "build" / "bench"
JOBS = WORK / "jobs"
TASKS_FILE = Path(__file__).resolve().parent / "tasks.txt"
LOGIN_SIGNS = ("401 Unauthorized", "has been revoked", "authentication_error")


def task_list(path: Path = TASKS_FILE) -> tuple[str, list[str]]:
    """Reads the benchmark's task list.

    Args:
        path: The task list file, as `pick.py` writes it.

    Returns:
        The dataset's name and the task names, in the file's order.

    Raises:
        ValueError: When the file names no dataset.
    """
    dataset = ""
    tasks = []
    for line in path.read_text().splitlines():
        text = line.strip()
        if text.startswith("# dataset:"):
            dataset = text.split(":", 1)[1].strip()
        elif text and not text.startswith("#"):
            tasks.append(text.split("#", 1)[0].strip())
    if not dataset:
        raise ValueError(f"{path} names no dataset")
    return dataset, tasks


def seconds(span: dict | None) -> float | None:
    """Gives the length in seconds of a Harbor timing span.

    Args:
        span: A span with `started_at` and `finished_at`, or None.

    Returns:
        The length, or None when the span is missing or unfinished.
    """
    if not span or not span.get("started_at") or not span.get("finished_at"):
        return None
    start = datetime.fromisoformat(span["started_at"].replace("Z", "+00:00"))
    end = datetime.fromisoformat(span["finished_at"].replace("Z", "+00:00"))
    return (end - start).total_seconds()


def row(job: str, result: dict) -> dict:
    """Makes one row from a trial's Harbor result.

    Args:
        job: The job's name.
        result: The trial's parsed `result.json`.

    Returns:
        The row: `job`, `task`, `solved` (None when the trial broke), `cost`, `seconds`,
        `scores`, `rule`, `models` (cost per model) and `error`.
    """
    agent = result.get("agent_result") or {}
    summary = (agent.get("metadata") or {}).get("crab") or {}
    rewards = (result.get("verifier_result") or {}).get("rewards") or {}
    reward = rewards.get("reward")
    trace = summary.get("trace") or []
    plans = summary.get("plans") or []
    error = (result.get("exception_info") or {}).get("exception_type")
    ending = f"{summary.get('finish_reason')} {summary.get('signed_out')}"
    if summary.get("signed_out") or any(sign in ending for sign in LOGIN_SIGNS):
        error = "login"
    task = result.get("task_name") or ""
    source = result.get("source") or ""
    return {
        "job": job,
        "task": task if "/" in task or not source else f"{source}/{task}",
        "solved": None if reward is None or error == "login" else reward >= 1.0,
        "cost": agent.get("cost_usd"),
        "seconds": seconds(result.get("agent_execution")),
        "scores": trace[0].get("scores") if trace else None,
        "rule": plans[-1].get("rule") if plans else None,
        "models": {name: used.get("cost_usd") for name, used in (agent.get("model_usage") or {}).items()},
        "error": error,
    }


def rows(jobs: Path = JOBS) -> list[dict]:
    """Reads every finished trial of every job.

    Args:
        jobs: The folder holding one folder per job.

    Returns:
        One row per trial, sorted by job and task.
    """
    found = []
    for path in sorted(jobs.glob("*/*/result.json")):
        found.append(row(path.parent.parent.name, json.loads(path.read_text())))
    return sorted(found, key=lambda item: (item["job"], item["task"]))


def attempts(all_rows: list[dict], job: str) -> dict[str, list[dict]]:
    """Gives the trials of a job and the jobs that continue it, by task.

    Args:
        all_rows: Every row.
        job: The job's name, without a `+SUFFIX`.

    Returns:
        For each task the job ran, its trials that did not break, or its broken ones when all did.
    """
    by_task: dict[str, list[dict]] = {}
    for item in all_rows:
        if item["job"].split("+", 1)[0] == job:
            by_task.setdefault(item["task"], []).append(item)
    return {
        task: [item for item in trials if item["solved"] is not None] or trials for task, trials in by_task.items()
    }


def of_job(all_rows: list[dict], job: str) -> dict[str, dict]:
    """Gives one row per task of a job and the jobs that continue it, the last trial that did not break winning.

    Args:
        all_rows: Every row.
        job: The job's name, without a `+SUFFIX`.

    Returns:
        The job's row of each task it ran.
    """
    return {task: trials[-1] for task, trials in attempts(all_rows, job).items()}


def printed(all_rows: list[dict], only: list[str]) -> None:
    """Prints one line per job: trials, solved, broken, total and mean cost, mean and median agent minutes.

    Args:
        all_rows: Every row.
        only: The jobs to print; every job when empty.
    """
    names = sorted({item["job"].split("+", 1)[0] for item in all_rows})
    head = f"{'job':24} {'trials':>6} {'solved':>6} {'broken':>6} {'cost $':>8} {'$/task':>7} {'min/task':>8} {'median':>7}"
    print(head)
    for name in names:
        if only and name not in only:
            continue
        job = [item for trials in attempts(all_rows, name).values() for item in trials]
        costs = [item["cost"] for item in job if item["cost"] is not None and item["solved"] is not None]
        times = [item["seconds"] / 60 for item in job if item["seconds"] is not None and item["solved"] is not None]
        solved = sum(1 for item in job if item["solved"])
        broken = sum(1 for item in job if item["solved"] is None)
        mean_cost = statistics.mean(costs) if costs else 0.0
        mean_time = statistics.mean(times) if times else 0.0
        median = statistics.median(times) if times else 0.0
        line = f"{name:24} {len(job):6} {solved:6} {broken:6} {sum(costs):8.2f} {mean_cost:7.2f} {mean_time:8.1f} {median:7.1f}"
        print(line)


def main() -> None:
    """Writes every row to `results.jsonl` and prints the jobs named on the command line, or all."""
    all_rows = rows()
    WORK.mkdir(parents=True, exist_ok=True)
    (WORK / "results.jsonl").write_text("".join(json.dumps(item) + "\n" for item in all_rows))
    printed(all_rows, sys.argv[1:])


if __name__ == "__main__":
    main()
