"""Gathers every crab trial of the Terminal-Bench jobs into trials.json and prints a Markdown report.

Usage: python3 analyze.py [jobs-folder]

The jobs folder defaults to `jobs` in the working folder (`CRAB_TBENCH_DIR`, else
`~/.cache/crab-tbench`), and `trials.json` is written to `results` there. Jobs are named
`<contender>-p<pass>`, with an optional letter after the pass for re-runs of
infrastructure failures, such as `standard-p2b`.
"""

import json
import re
import statistics
import sys
from collections import Counter, defaultdict
from datetime import datetime
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from crab_agent import WORK, summarize  # noqa: E402

CONTENDERS = ["off", "standard", "high", "max"]
JOB_NAME = re.compile(r"^(?P<contender>.+)-p(?P<pass>\d+)(?P<rerun>[a-z]*)$")
LIMIT_WORDS = ("rate limit", "rate_limit", "usage limit", "overloaded", "429", "quota", "too many requests", "signed out", "unauthorized", "401", "529")


def seconds(span: dict | None) -> float | None:
    """Gives the length in seconds of a Harbor timing span with `started_at` and `finished_at`, or None."""
    if not span or not span.get("started_at") or not span.get("finished_at"):
        return None
    start = datetime.fromisoformat(span["started_at"].replace("Z", "+00:00"))
    end = datetime.fromisoformat(span["finished_at"].replace("Z", "+00:00"))
    return (end - start).total_seconds()


def classify(result: dict, summary: dict) -> str | None:
    """Names why a trial is an infrastructure failure rather than the agent's, or gives None.

    Args:
        result: Harbor's trial result.json.
        summary: The crab event summary of the trial.

    Returns:
        `None` for a trial that counts, else a short reason: an environment or Harbor exception, a
        provider limit, a sign-in failure, or crab never getting a request answered.
    """
    exception = result.get("exception_info") or {}
    kind = exception.get("exception_type", "")
    if kind and "AgentTimeout" not in kind:
        return f"harbor: {kind}: {str(exception.get('exception_message', ''))[:120]}"
    text = " ".join(str(x) for x in [summary.get("finish_reason"), summary.get("signed_out"), *summary.get("failures", [])]).lower()
    if summary.get("signed_out"):
        return f"signed out: {summary['signed_out']}"
    if any(word in text for word in LIMIT_WORDS) and summary.get("finish_reason"):
        return f"provider: {str(summary.get('finish_reason'))[:160]}"
    if not summary.get("spent") and not kind and "declined" not in text:
        return "crab made no request"
    return None


def parse_job(name: str) -> tuple[str, int] | None:
    """Splits a job name such as `high-p1` or `standard-p2b` into its contender and pass number.

    Args:
        name: The job folder's name.

    Returns:
        The contender and the pass, or None when the name does not follow `<contender>-p<pass>[letters]`.
    """
    match = JOB_NAME.match(name)
    if not match:
        return None
    return match["contender"], int(match["pass"])


def collect(jobs: Path) -> list[dict]:
    """Reads every trial of every `<contender>-p<pass>` job under `jobs`, re-run jobs included.

    Args:
        jobs: The Harbor jobs folder.

    Returns:
        One record per trial: contender, pass, task, reward, infra reason, seconds, cost and requests per model, and the Fusion plan.
    """
    trials = []
    jobs_found = sorted((p, parse_job(p.name)) for p in jobs.iterdir() if p.is_dir())
    for job, parsed in jobs_found:
        if parsed is None:
            continue
        contender, run = parsed
        for trial in sorted(p for p in job.iterdir() if (p / "result.json").exists()):
            result = json.loads((trial / "result.json").read_text())
            summary = summarize(trial / "agent" / "events.jsonl")
            rewards = (result.get("verifier_result") or {}).get("rewards") or {}
            models = (summary.get("spent") or {}).get("models", [])
            plan = summary["fusion"][-1] if summary["fusion"] else None
            exception = result.get("exception_info") or {}
            trials.append(
                {
                    "contender": contender,
                    "pass": run,
                    "trial": trial.name,
                    "task": result["task_name"].split("/")[-1],
                    "reward": rewards.get("reward"),
                    "exception": exception.get("exception_type"),
                    "infra": classify(result, summary),
                    "agent_seconds": seconds(result.get("agent_execution")),
                    "cost_usd": sum((m.get("cost") or 0) for m in models) / 1e6,
                    "models": {m["model"]: {"requests": m["requests"], "cost_usd": (m.get("cost") or 0) / 1e6} for m in models},
                    "finish_reason": summary.get("finish_reason"),
                    "refused": "declined" in str(summary.get("finish_reason") or ""),
                    "fusion": plan,
                }
            )
    return trials


def plan_label(plan: dict | None) -> str:
    """Names a Fusion plan by pattern and outcome, such as `cascade (repaired)` or `critique (kept)`."""
    if not plan:
        return "none"
    failed = [leg["role"] for leg in plan["legs"] if leg["state"] == "failed"]
    if failed:
        return f"{plan['pattern']} ({failed[0]} failed)"
    last = plan["legs"][-1]
    if plan["pattern"] == "single":
        return "single:" + plan["legs"][0]["model"]
    outcome = {"skipped": "kept", "done": "revised", "running": "revising", "failed": "revise failed", "pending": "unfinished"}.get(last["state"], last["state"])
    return f"{plan['pattern']} ({outcome})"


def report(trials: list[dict]) -> str:
    """Writes the Markdown report: a table per contender, per-task wins and losses, and the infrastructure failures."""
    lines = []
    counted = [t for t in trials if not t["infra"]]
    by = defaultdict(list)
    for t in counted:
        by[t["contender"]].append(t)
    tasks = sorted({t["task"] for t in trials})
    lines.append("| Contender | Trials | Resolved | Pass rate | Total cost | Cost / trial | Median agent time | Requests per model | Fusion patterns |")
    lines.append("|---|---|---|---|---|---|---|---|---|")
    for c in CONTENDERS:
        ts = by.get(c, [])
        if not ts:
            continue
        passed = sum(1 for t in ts if (t["reward"] or 0) >= 1)
        cost = sum(t["cost_usd"] for t in ts)
        times = [t["agent_seconds"] for t in ts if t["agent_seconds"] is not None]
        requests = Counter()
        for t in ts:
            for m, v in t["models"].items():
                requests[m] += v["requests"]
        patterns = Counter(plan_label(t["fusion"]) for t in ts) if c != "off" else Counter()
        lines.append(
            f"| {c} | {len(ts)} | {passed} | {passed / len(ts):.0%} | ${cost:.2f} | ${cost / len(ts):.2f} | "
            f"{statistics.median(times) / 60:.1f} min | {', '.join(f'{m} {n}' for m, n in requests.most_common())} | "
            f"{', '.join(f'{p} ×{n}' for p, n in patterns.most_common()) or '-'} |"
        )
    lines.append("")
    lines.append("Per task: resolved/trials for each contender, mean cost per trial.")
    lines.append("")
    lines.append("| Task | " + " | ".join(CONTENDERS) + " |")
    lines.append("|---|" + "---|" * len(CONTENDERS))
    rates = {}
    for task in tasks:
        row = []
        for c in CONTENDERS:
            ts = [t for t in by.get(c, []) if t["task"] == task]
            if not ts:
                row.append("-")
                continue
            passed = sum(1 for t in ts if (t["reward"] or 0) >= 1)
            rates[(task, c)] = passed / len(ts)
            row.append(f"{passed}/{len(ts)} ${sum(t['cost_usd'] for t in ts) / len(ts):.2f}")
        lines.append(f"| {task} | " + " | ".join(row) + " |")
    lines.append("")
    for c in CONTENDERS[1:]:
        better = [t for t in tasks if (t, c) in rates and (t, "off") in rates and rates[(t, c)] > rates[(t, "off")]]
        worse = [t for t in tasks if (t, c) in rates and (t, "off") in rates and rates[(t, c)] < rates[(t, "off")]]
        lines.append(f"- Fusion {c} passed more often than Opus alone: {', '.join(better) or 'none'}")
        lines.append(f"- Opus alone passed more often than Fusion {c}: {', '.join(worse) or 'none'}")
    lines.append("")
    infra = [t for t in trials if t["infra"]]
    lines.append(f"Infrastructure failures, not counted ({len(infra)}):")
    for t in infra:
        lines.append(f"- {t['contender']} p{t['pass']} {t['task']} ({t['trial']}): {t['infra']}")
    lines.append("")
    refused = [t for t in counted if t["refused"]]
    lines.append(f"Turns the model declined to answer, counted as failures ({len(refused)}):")
    for t in refused:
        lines.append(f"- {t['contender']} p{t['pass']} {t['task']}")
    errored = [t for t in counted if t["finish_reason"] and not t["refused"]]
    lines.append("")
    lines.append(f"Turns that ended with another crab error, counted ({len(errored)}):")
    for t in errored:
        lines.append(f"- {t['contender']} p{t['pass']} {t['task']}: {str(t['finish_reason'])[:160]}")
    timeouts = [t for t in counted if t["exception"] and "Timeout" in t["exception"]]
    lines.append("")
    lines.append(f"Agent timeouts, counted as failures ({len(timeouts)}): " + ", ".join(f"{t['contender']} p{t['pass']} {t['task']}" for t in timeouts))
    return "\n".join(lines)


def main() -> None:
    """Collects the trials, saves them to `results/trials.json` in the working folder and prints the report."""
    jobs = Path(sys.argv[1]) if len(sys.argv) > 1 else WORK / "jobs"
    trials = collect(jobs)
    out = WORK / "results"
    out.mkdir(parents=True, exist_ok=True)
    (out / "trials.json").write_text(json.dumps(trials, indent=1))
    print(report(trials))


main()
