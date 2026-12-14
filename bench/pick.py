"""Picks the benchmark's tasks: a fixed sample of a Harbor dataset, spread over its difficulties.

Usage: python3 bench/pick.py [--dataset NAME] [--count N] [--seed TEXT] [--out FILE] [--without FILE]

The dataset is downloaded with `harbor dataset download` into `build/bench/datasets` when it is
not there yet. Tasks are sampled in proportion to how many the dataset has of each difficulty,
at least one of each, in an order fixed by the seed, and written to `bench/tasks.txt`, or the
file `--out` names, one task name per line under a header naming the dataset. Tasks whose agent
time limit is above an hour are left out, since one such task costs as much as many others, and
so are the tasks of the list `--without` names, which is how a second list of other tasks is
made.
"""

from __future__ import annotations

import argparse
import hashlib
import subprocess
import sys
import tomllib
from collections import defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from results import task_list  # noqa: E402

REPOSITORY = Path(__file__).resolve().parents[1]
DATASETS = REPOSITORY / "build" / "bench" / "datasets"
TASKS_FILE = Path(__file__).resolve().parent / "tasks.txt"
DEFAULT_DATASET = "terminal-bench/terminal-bench-2-1"
LONGEST_LIMIT_S = 3600


def downloaded(dataset: str) -> Path:
    """Gives the folder a dataset's tasks are in, downloading it first when it is missing.

    Args:
        dataset: The dataset's name in the Harbor registry.

    Returns:
        The folder holding one folder per task.

    Raises:
        subprocess.CalledProcessError: When Harbor cannot download the dataset.
    """
    folder = DATASETS / dataset.replace("/", "_").replace("@", "_")
    if not folder.exists():
        subprocess.run(["harbor", "dataset", "download", dataset, "-o", str(folder)], check=True)
    return folder


def described(folder: Path) -> list[dict]:
    """Reads what each task of a downloaded dataset says of itself.

    Args:
        folder: The folder the dataset was downloaded to.

    Returns:
        For each task, sorted by name: its `name`, `difficulty` and agent time `limit` in seconds.
    """
    tasks = []
    for path in sorted(folder.rglob("task.toml")):
        with open(path, "rb") as file:
            task = tomllib.load(file)
        tasks.append(
            {
                "name": task["task"]["name"],
                "difficulty": task.get("metadata", {}).get("difficulty") or "unknown",
                "limit": task.get("agent", {}).get("timeout_sec") or 0,
            }
        )
    return tasks


def sampled(tasks: list[dict], count: int, seed: str) -> list[dict]:
    """Samples tasks in proportion to each difficulty's share, at least one of each.

    Args:
        tasks: The tasks to sample from.
        count: How many to take in all; fewer are taken when there are not that many.
        seed: Text that fixes the order tasks are taken in within a difficulty.

    Returns:
        The sampled tasks, sorted by name.
    """
    groups: dict[str, list[dict]] = defaultdict(list)
    for task in tasks:
        groups[task["difficulty"]].append(task)
    taken: list[dict] = []
    for difficulty in sorted(groups):
        group = sorted(groups[difficulty], key=lambda task: hashlib.sha256(f"{seed}:{task['name']}".encode()).hexdigest())
        share = max(1, round(count * len(group) / len(tasks)))
        taken.extend(group[:share])
    return sorted(taken[:count] if len(taken) > count else taken, key=lambda task: task["name"])


def main() -> None:
    """Samples the dataset named on the command line and writes the task list."""
    parser = argparse.ArgumentParser(description="Pick the benchmark's tasks from a Harbor dataset.")
    parser.add_argument("--dataset", default=DEFAULT_DATASET)
    parser.add_argument("--count", type=int, default=30)
    parser.add_argument("--seed", default="crab")
    parser.add_argument("--out", default=str(TASKS_FILE))
    parser.add_argument("--without", default="", help="a task list whose tasks are left out")
    options = parser.parse_args()
    left_out = set(task_list(Path(options.without))[1]) if options.without else set()
    tasks = [
        task
        for task in described(downloaded(options.dataset))
        if task["limit"] <= LONGEST_LIMIT_S and task["name"] not in left_out
    ]
    picked = sampled(tasks, options.count, options.seed)
    lines = [f"# dataset: {options.dataset}", f"# seed: {options.seed}"]
    lines += [f"{task['name']}  # {task['difficulty']}" for task in picked]
    Path(options.out).write_text("\n".join(lines) + "\n")
    print(f"wrote {len(picked)} tasks to {options.out}")


if __name__ == "__main__":
    main()
