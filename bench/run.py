"""Runs the benchmark's tasks with crab as one Harbor job.

Usage: python3 bench/run.py NAME [--fusion LEVEL] [--policy FILE] [--model PROVIDER/MODEL]
                                 [--handover SECONDS] [--after JOB ...] [--skip JOB ...]
                                 [--tasks N] [--list FILE ...] [-n TRIALS_AT_ONCE] [-k ATTEMPTS]

The job is named NAME and kept under `build/bench/jobs`; a name `JOB+SUFFIX` continues the job
`JOB`. The tasks are those of `bench/tasks.txt`, or of the files `--list` names; with `--after`,
only the tasks none of the named earlier jobs solved, which is how a ladder of models is run:
the small one on everything, the next only where it failed. With `--skip`, the tasks the named
jobs already ran to a result are left out, which is how broken trials are run again
(`run.py JOB+again --skip JOB`). `--policy` names a Fusion policy file, by path or by the name
of one in `bench/policies`, and `--handover` sets after how many seconds a weaker model's leg
is handed to the conversation's model, `0` for never. The login is refreshed once before the
job starts, so that it outlasts the job, and the containers and networks an earlier job that
was stopped left behind are removed. Run one job at a time. Exits with Harbor's status, or 0 at
once when no task is left to run.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from login import JOB_TOKEN_LIFE_S, fresh_auth  # noqa: E402
from results import JOBS, TASKS_FILE, of_job, rows, task_list  # noqa: E402

HERE = Path(__file__).resolve().parent
POLICIES = HERE / "policies"


def policy_file(name: str) -> Path | None:
    """Finds the policy file a `--policy` value names.

    Args:
        name: A path, or the name of a file in `bench/policies` without `.json`; empty for none.

    Returns:
        The file's absolute path, or None when no policy was asked for.

    Raises:
        FileNotFoundError: When no such file exists.
    """
    if not name:
        return None
    for candidate in (Path(name).expanduser(), POLICIES / f"{name}.json"):
        if candidate.is_file():
            return candidate.resolve()
    raise FileNotFoundError(f"no policy file {name}")


def remaining(tasks: list[str], after: list[str], skip: list[str]) -> list[str]:
    """Leaves out the tasks earlier jobs already solved or already ran.

    Args:
        tasks: The task names to choose from.
        after: The names of jobs whose solved tasks are left out.
        skip: The names of jobs whose tasks are left out when they ended with a result, solved or not.

    Returns:
        The tasks left, in the given order.
    """
    all_rows = rows() if after or skip else []
    done = {task for job in after for task, item in of_job(all_rows, job).items() if item["solved"]}
    done |= {task for job in skip for task, item in of_job(all_rows, job).items() if item["solved"] is not None}
    return [task for task in tasks if task not in done]


def swept() -> int:
    """Removes the Docker containers and networks that trials of a stopped job left behind.

    Left alone they keep running their task, and their networks use up Docker's address pools
    until no trial can start. Only containers and networks named as Harbor names a trial's are
    removed, ending in `__env-main-1` and `__env_default`; since one job runs at a time, any that
    exist when a job starts are left over.

    Returns:
        How many containers and networks were removed.
    """
    removed = 0
    for kind, listing, ending in (
        ("container", ["docker", "ps", "-a", "--format", "{{.Names}}"], "__env-main-1"),
        ("network", ["docker", "network", "ls", "--format", "{{.Name}}"], "__env_default"),
    ):
        listed = subprocess.run(listing, capture_output=True, text=True)
        for name in listed.stdout.split():
            if name.endswith(ending):
                gone = subprocess.run(["docker", kind, "rm", "-f", name], capture_output=True)
                removed += gone.returncode == 0
    return removed


def command(options: argparse.Namespace, dataset: str, tasks: list[str], policy: Path | None) -> list[str]:
    """Builds the Harbor command line of the job.

    Args:
        options: The parsed command line.
        dataset: The dataset the tasks are of.
        tasks: The task names to run.
        policy: The policy file to run with, or None.

    Returns:
        The command and its arguments.
    """
    line = ["harbor", "run", "-d", dataset, "-a", "crab_agent:CrabAgent", "-m", options.model]
    line += ["--ak", f"fusion={options.fusion}"]
    if policy:
        line += ["--ak", f"policy={policy}"]
    if options.handover:
        line += ["--ak", f"handover={options.handover}"]
    if options.review:
        line += ["--ak", f"review={options.review}"]
    if options.lead:
        line += ["--ak", f"lead={Path(options.lead).resolve()}"]
    for task in tasks:
        line += ["-i", task]
    line += ["-o", str(JOBS), "--job-name", options.name]
    line += ["-n", str(options.concurrent), "-k", str(options.attempts), "-y", "-q"]
    return line


def main() -> int:
    """Runs the job the command line describes.

    Returns:
        Harbor's exit status, or 0 when no task was left to run.
    """
    parser = argparse.ArgumentParser(description="Run the benchmark's tasks with crab as one Harbor job.")
    parser.add_argument("name")
    parser.add_argument("--fusion", default="off", choices=["off", "standard", "high", "max"])
    parser.add_argument("--policy", default="")
    parser.add_argument("--model", default="claude/claude-opus-5-5")
    parser.add_argument("--handover", default="", help="seconds before a weaker model's leg is handed over")
    parser.add_argument("--review", default="", help="the review slot's model, as provider/model")
    parser.add_argument("--lead", default="", help="instructions appended to the system prompt, with worker slots set")
    parser.add_argument("--after", nargs="*", default=[])
    parser.add_argument("--skip", nargs="*", default=[])
    parser.add_argument("--tasks", type=int, default=0, help="run only the first N tasks left")
    parser.add_argument("--list", nargs="+", default=[str(TASKS_FILE)], help="the task list files, of one dataset")
    parser.add_argument("-n", "--concurrent", type=int, default=3)
    parser.add_argument("-k", "--attempts", type=int, default=1)
    options = parser.parse_args()
    lists = [task_list(Path(name)) for name in options.list]
    dataset = lists[0][0]
    tasks = [task for _, listed in lists for task in listed]
    tasks = remaining(tasks, options.after, options.skip)
    if options.tasks:
        tasks = tasks[: options.tasks]
    if not tasks:
        print("no task left to run")
        return 0
    JOBS.mkdir(parents=True, exist_ok=True)
    swept()
    fresh_auth(options.model.partition("/")[0], JOB_TOKEN_LIFE_S)
    environment = dict(os.environ)
    environment["PYTHONPATH"] = f"{HERE}{os.pathsep}{environment.get('PYTHONPATH', '')}".rstrip(os.pathsep)
    line = command(options, dataset, tasks, policy_file(options.policy))
    print(f"{options.name}: {len(tasks)} tasks", flush=True)
    return subprocess.run(line, env=environment, cwd=JOBS.parent).returncode


if __name__ == "__main__":
    sys.exit(main())
