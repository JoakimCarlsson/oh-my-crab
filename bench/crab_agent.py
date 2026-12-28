"""Harbor agent that runs crab inside a benchmark task's container.

crab is driven through `crab serve`, its JSON-lines protocol, so that the conversation can be
opened with a `fusion` level. Every event crab sends is kept in the trial's agent log folder as
`events.jsonl`, every plan Fusion made as `fusion_trace.jsonl`, and a summary of the trial (cost
per model, requests, plans, how the turn ended) as `crab_summary.json`.

Agent options, given to Harbor with `--ak name=value`:
    fusion: `off`, `standard`, `high` or `max`; `off` when not given.
    policy: A Fusion policy file installed as the user's `fusion-policy.json` in the container,
        so a variant of the rules runs without rebuilding crab; the shipped rules when not given.
    limit_s: Seconds after which crab is killed inside the container; 14400 when not given, above
        every task's own limit, which Harbor enforces.
    handover: Seconds a weaker model's leg may run before the conversation's model goes on
        with it, given to crab as `OMC_FUSION_HANDOVER`; crab's own when not given, and `0`
        never hands a leg over.
    review: A model for the `review` slot, as `provider/model`, which Fusion asks first as a
        critic or judge; that provider's login is copied into the container too. None when not
        given.
    lead: A file of instructions added to the end of crab's system prompt, installed as the
        user's `APPEND_SYSTEM.md`, with the `fast` slot set to Haiku and the `routine` slot to
        Sonnet, so that the conversation's model leads and hands subtasks to cheaper subagents.
        None when not given.

The conversation's model is the one Harbor is given with `-m`, as `provider/model`;
`claude/claude-opus-5-5` when none is given.

Environment:
    CRAB_BENCH_BINARY: The static crab binary copied into containers; `build/bench/crab` in
        this repository, as `bench/build.sh` builds it, when unset. `login.py` keeps the login
        the containers are given fresh.
"""

from __future__ import annotations

import json
import shlex
import subprocess
import time
from pathlib import Path

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext, ModelUsage

from login import CRAB_BINARY, REPOSITORY, fresh_auth

DEFAULT_MODEL = "claude/claude-opus-5-5"
PLANNER_MODEL = "claude/claude-haiku-5-5"
WORKER_MODEL = "claude/claude-sonnet-5-5"
REMOTE = "/opt/crab"
LOGS = "/logs/agent"
KEPT_FILES = ("events.jsonl", "fusion_trace.jsonl")

DRIVER = """#!/bin/sh
D=/opt/crab
L=/logs/agent
E=$L/events.jsonl
export XDG_CONFIG_HOME=$D/config XDG_DATA_HOME=$D/data XDG_STATE_HOME=$D/state XDG_CACHE_HOME=$D/cache
export OMC_SLOTS_FILE=$D/slots.json OMC_FUSION_TRACE=$L/fusion_trace.jsonl
export HOME=${HOME:-/root} SSL_CERT_FILE=$D/certs.pem
if [ -n "$2" ]; then export OMC_FUSION_HANDOVER="$2"; fi
rm -f $D/in "$E" $L/fusion_trace.jsonl
mkfifo $D/in
timeout -s KILL "$1" $D/bin/crab serve < $D/in > "$E" 2> $L/crab.stderr &
pid=$!
exec 3> $D/in
cat $D/commands.jsonl >&3
while kill -0 $pid 2>/dev/null && ! grep -q '^{"Finished"\\|^{"SignedOut"' "$E"; do sleep 2; done
echo '"Close"' >&3 2>/dev/null
exec 3>&-
sleep 3
kill $pid 2>/dev/null
wait $pid 2>/dev/null
pkill -f "$D/bin/crab" 2>/dev/null
exit 0
"""


def json_lines(path: Path) -> list:
    """Reads a file of JSON lines, leaving out the lines that are not JSON.

    Args:
        path: The file; a missing one reads as empty.

    Returns:
        The decoded value of each line, in order.
    """
    if not path.exists():
        return []
    values = []
    for line in path.read_text(errors="replace").splitlines():
        try:
            values.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    return values


def summarize(logs: Path) -> dict:
    """Sums up a trial from the files crab left in its agent log folder.

    Args:
        logs: The trial's agent log folder on the host.

    Returns:
        A dict with the last `Spent`, each plan as the client was last told it (one per change of
        rule), the lines of the Fusion trace, the `Finished` reason, the count of requests and
        tool calls, and what failed.
    """
    summary: dict = {
        "spent": None,
        "plans": [],
        "trace": json_lines(logs / "fusion_trace.jsonl"),
        "finished": False,
        "finish_reason": None,
        "signed_out": None,
        "requests": 0,
        "tool_calls": 0,
        "failures": [],
    }
    tools: set[str] = set()
    for event in json_lines(logs / "events.jsonl"):
        if not isinstance(event, dict) or len(event) != 1:
            continue
        kind, body = next(iter(event.items()))
        if kind == "Spent":
            summary["spent"] = body
        elif kind == "Used":
            summary["requests"] += 1
        elif kind == "Tool" and isinstance(body, dict):
            tools.add(str(body.get("id")))
        elif kind == "Fusion":
            plans = summary["plans"]
            if plans and plans[-1].get("rule") == body.get("rule"):
                plans[-1] = body
            else:
                plans.append(body)
        elif kind == "Finished":
            summary["finished"] = True
            summary["finish_reason"] = body
        elif kind == "SignedOut":
            summary["signed_out"] = body
        elif kind == "Failed":
            summary["failures"].append(body)
    summary["tool_calls"] = len(tools)
    return summary


class CrabAgent(BaseAgent):
    """Runs one benchmark task with crab at a chosen Fusion level and policy."""

    def __init__(
        self,
        logs_dir: Path,
        fusion: str = "off",
        policy: str = "",
        limit_s: int = 14400,
        handover: str = "",
        review: str = "",
        lead: str = "",
        *args,
        **kwargs,
    ):
        """Keeps the Fusion level, the policy file and the hard time limit for crab.

        Args:
            logs_dir: The trial's agent log folder on the host.
            fusion: `off`, `standard`, `high` or `max`.
            policy: The path of a Fusion policy file to run with; empty for the shipped rules.
            limit_s: Seconds after which crab is killed inside the container.
            handover: Seconds before a weaker model's leg is handed over; empty for crab's own.
            review: The `review` slot's model as `provider/model`; empty for none.
            lead: A file of instructions appended to the system prompt, with worker slots set; empty for none.
            *args: Passed on to `BaseAgent`.
            **kwargs: Passed on to `BaseAgent`.
        """
        super().__init__(logs_dir, *args, **kwargs)
        self.fusion = fusion
        self.policy = Path(policy).expanduser() if policy else None
        self.limit_s = int(limit_s)
        self.handover = str(handover)
        self.review = str(review)
        self.lead = Path(lead).expanduser() if lead else None
        provider, _, model = (self.model_name or DEFAULT_MODEL).partition("/")
        self.provider = provider
        self.model = model

    @staticmethod
    def name() -> str:
        """Gives the agent's name as Harbor records it."""
        return "crab"

    def version(self) -> str | None:
        """Gives the version recorded with each trial: the commit this repository is at, or None when git cannot say."""
        try:
            asked = subprocess.run(
                ["git", "-C", str(REPOSITORY), "rev-parse", "--short", "HEAD"],
                capture_output=True,
                text=True,
                timeout=30,
            )
        except (OSError, subprocess.SubprocessError):
            return None
        return asked.stdout.strip() or None

    def files(self) -> dict[str, tuple[str, str]]:
        """Gives what is installed in the container besides the crab binary.

        Returns:
            For each local file name, its content and the path it is installed at: the logins of
            the conversation's provider and of the review model's, the slots (the planner's model
            and the review model while Fusion is on), the driver script, the host's certificates,
            and the policy file when one is given and Fusion is on.
        """
        slots = {}
        auth = fresh_auth(self.provider)
        if self.fusion != "off":
            slots["fast"] = {"providers": {self.provider: {"model": PLANNER_MODEL}}}
            if self.review:
                slots["review"] = {"providers": {self.provider: {"model": self.review}}}
                reviewer = self.review.partition("/")[0]
                auth["credentials"].update(fresh_auth(reviewer)["credentials"])
        config = f"{REMOTE}/config/oh-my-crab"
        files = {
            "auth.json": (json.dumps(auth), f"{config}/auth.json"),
            "slots.json": (json.dumps({"slots": slots}), f"{REMOTE}/slots.json"),
            "driver.sh": (DRIVER, f"{REMOTE}/driver.sh"),
            "certs.pem": (Path("/etc/ssl/certs/ca-certificates.crt").read_text(), f"{REMOTE}/certs.pem"),
        }
        if self.policy and self.fusion != "off":
            files["fusion-policy.json"] = (self.policy.read_text(), f"{config}/fusion-policy.json")
        if self.lead:
            files["APPEND_SYSTEM.md"] = (self.lead.read_text(), f"{config}/APPEND_SYSTEM.md")
            slots["fast"] = {"providers": {self.provider: {"model": PLANNER_MODEL}}}
            slots["routine"] = {"providers": {self.provider: {"model": WORKER_MODEL}}}
            files["slots.json"] = (json.dumps({"slots": slots}), f"{REMOTE}/slots.json")
        return files

    async def setup(self, environment: BaseEnvironment) -> None:
        """Copies crab, the login, the slots file, the policy and the driver script into the container.

        Args:
            environment: The task's container.

        Raises:
            FileNotFoundError: When the crab binary is missing.
        """
        if not CRAB_BINARY.is_file():
            raise FileNotFoundError(f"no crab binary at {CRAB_BINARY}; build it or set CRAB_BENCH_BINARY")
        await environment.exec(f"mkdir -p {REMOTE}/bin {REMOTE}/config/oh-my-crab {LOGS}", user="root")
        await environment.upload_file(CRAB_BINARY, f"{REMOTE}/bin/crab")
        staging = self.logs_dir.parent / "crab-staging"
        staging.mkdir(parents=True, exist_ok=True)
        try:
            for name, (content, remote) in self.files().items():
                local = staging / name
                local.write_text(content)
                await environment.upload_file(local, remote)
        finally:
            for item in staging.iterdir():
                item.unlink()
            staging.rmdir()
        user = environment.default_user
        owner = f"chown -R {shlex.quote(str(user))} {REMOTE} {LOGS} && " if user not in (None, "root", 0) else ""
        await environment.exec(
            f"{owner}chmod 755 {REMOTE}/bin/crab {REMOTE}/driver.sh && chmod 600 {REMOTE}/config/oh-my-crab/auth.json",
            user="root",
        )

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        """Runs one crab turn on the task's instruction in the container's working folder and records what it cost.

        Args:
            instruction: The task's instruction.
            environment: The task's container.
            context: Filled with tokens, cost per model and the trial summary.
        """
        cwd = (await environment.exec("pwd")).stdout.strip() or "/"
        opening = {
            "directory": cwd,
            "provider": self.provider,
            "model": self.model,
            "yolo": True,
            "denied": ["ask"],
            "defaults": [["fusion", self.fusion]],
        }
        prompt = {"text": instruction, "files": [], "turn": "t-1"}
        local = self.logs_dir / "commands.jsonl"
        local.write_text(json.dumps({"Open": opening}) + "\n" + json.dumps({"Prompt": prompt}) + "\n")
        await environment.upload_file(local, f"{REMOTE}/commands.jsonl")
        started = time.time()
        try:
            command = f"sh {REMOTE}/driver.sh {self.limit_s} {shlex.quote(self.handover)}"
            await environment.exec(command, timeout_sec=self.limit_s + 120)
        finally:
            for name in KEPT_FILES:
                if (self.logs_dir / name).exists():
                    continue
                try:
                    await environment.download_file(f"{LOGS}/{name}", self.logs_dir / name)
                except Exception as error:
                    self.logger.debug(f"could not fetch {name}: {error}")
            self.record(context, time.time() - started)

    def record(self, context: AgentContext, seconds: float) -> None:
        """Writes the trial summary to `crab_summary.json` and fills the context from it.

        Args:
            context: The trial's agent context.
            seconds: How long the crab run took.
        """
        summary = summarize(self.logs_dir)
        summary["fusion_level"] = self.fusion
        summary["policy"] = self.policy.name if self.policy else None
        summary["model"] = f"{self.provider}/{self.model}"
        summary["agent_seconds"] = round(seconds, 1)
        (self.logs_dir / "crab_summary.json").write_text(json.dumps(summary, indent=2))
        models = (summary.get("spent") or {}).get("models", [])
        usage = {}
        for model in models:
            usage[model["model"]] = ModelUsage(
                n_input_tokens=model["input"] + model["cache_read"] + model["cache_write"],
                n_cache_tokens=model["cache_read"],
                n_output_tokens=model["output"],
                cost_usd=(model.get("cost") or 0) / 1e6,
            )
        context.model_usage = usage or None
        context.cost_usd = sum(used.cost_usd for used in usage.values()) if usage else None
        context.n_input_tokens = sum(used.n_input_tokens for used in usage.values()) if usage else None
        context.n_cache_tokens = sum(used.n_cache_tokens for used in usage.values()) if usage else None
        context.n_output_tokens = sum(used.n_output_tokens for used in usage.values()) if usage else None
        context.metadata = {"crab": summary}
