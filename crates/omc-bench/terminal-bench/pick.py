"""Picks the fixed, seeded list of 25 medium or hard Terminal-Bench 2.1 tasks and writes it to tasks.txt beside this script.

Usage: python3 pick.py [dataset-folder]

The dataset folder holds one folder per task with its `task.toml`, as
`harbor datasets download terminal-bench/terminal-bench-2-1 -o "$CRAB_TBENCH_DIR/ds"` leaves it;
it defaults to `ds/terminal-bench-2-1` in the working folder (`CRAB_TBENCH_DIR`, else
`~/.cache/crab-tbench`).
"""

import os
import random
import sys
import tomllib
from pathlib import Path

SEED = 20261211
COUNT = 25
MAX_MEMORY_MB = 4096
MAX_AGENT_TIMEOUT_S = 1800


def work_folder() -> Path:
    """Gives the working folder: `CRAB_TBENCH_DIR`, else `~/.cache/crab-tbench`."""
    return Path(os.environ.get("CRAB_TBENCH_DIR") or Path.home() / ".cache" / "crab-tbench").expanduser()


def eligible(dataset: Path) -> list[str]:
    """Lists the tasks of `dataset` that are medium or hard, need at most 4 GB of memory and give the agent at most 30 minutes.

    Args:
        dataset: The downloaded dataset folder.

    Returns:
        The eligible task names, sorted.

    Raises:
        FileNotFoundError: When `dataset` holds no tasks.
    """
    pool = []
    for toml in sorted(dataset.glob("*/task.toml")):
        task = tomllib.loads(toml.read_text())
        if (
            task["metadata"]["difficulty"] in ("medium", "hard")
            and task["environment"]["memory_mb"] <= MAX_MEMORY_MB
            and task["agent"]["timeout_sec"] <= MAX_AGENT_TIMEOUT_S
        ):
            pool.append(toml.parent.name)
    if not pool and not any(dataset.glob("*/task.toml")):
        raise FileNotFoundError(f"no tasks under {dataset}")
    return sorted(pool)


def main() -> None:
    """Samples COUNT eligible tasks with SEED, writes them to tasks.txt and prints them."""
    dataset = Path(sys.argv[1]) if len(sys.argv) > 1 else work_folder() / "ds" / "terminal-bench-2-1"
    pool = eligible(dataset)
    random.seed(SEED)
    pick = sorted(random.sample(pool, COUNT))
    out = Path(__file__).resolve().parent / "tasks.txt"
    with open(out, "w") as file:
        file.write(f"# seed {SEED}, sampled from {len(pool)} medium/hard tasks (mem<={MAX_MEMORY_MB}MB, agent timeout<={MAX_AGENT_TIMEOUT_S}s)\n")
        file.write("\n".join(pick) + "\n")
    print("\n".join(pick))


main()
