"""Harbor agent that runs the crab coding-agent harness inside a Terminal-Bench task container.

crab is driven through `crab serve`, its JSON-lines protocol, because `crab exec` takes no
conversation settings and the `fusion` setting is needed. Every event crab sends is kept in
`/logs/agent/events.jsonl`, which Harbor mounts on the host, and a summary of the trial
(cost per model, requests, Fusion plans, how the turn ended) is written beside it.

Environment:
    CRAB_TBENCH_DIR: The working folder for jobs, results and the login refresh lock;
        `~/.cache/crab-tbench` when unset.
    CRAB_TBENCH_BINARY: The static crab binary copied into containers; the musl release
        build at `build/musl/release/crab` in this repository when unset.
    CRAB_TBENCH_POLICY: A Fusion policy file copied into each container as the user's
        `fusion-policy.json`, so a variant of the rules runs without rebuilding crab; the
        shipped rules when unset.
"""

from __future__ import annotations

import fcntl
import json
import os
import shlex
import subprocess
import time
from pathlib import Path

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext, ModelUsage

REPOSITORY = Path(__file__).resolve().parents[3]
WORK = Path(os.environ.get("CRAB_TBENCH_DIR") or Path.home() / ".cache" / "crab-tbench").expanduser()
CRAB_BINARY = Path(os.environ.get("CRAB_TBENCH_BINARY") or REPOSITORY / "build" / "musl" / "release" / "crab").expanduser()
POLICY_FILE = os.environ.get("CRAB_TBENCH_POLICY")
HOST_AUTH = Path.home() / ".config" / "oh-my-crab" / "auth.json"
REFRESH_LOCK = WORK / "refresh.lock"
REMOTE = "/opt/crab"
EVENTS = "/logs/agent/events.jsonl"
FUSION_SLOTS = {
    "slots": {
        "routine": {"providers": {"claude": {"model": "claude/claude-sonnet-5-5"}}},
        "fast": {"providers": {"claude": {"model": "claude/claude-haiku-5-5"}}},
        "review": {"providers": {"claude": {"model": "codex/gpt-6.2-sol"}}},
    }
}
MIN_TOKEN_LIFE_S = 100 * 60
REFRESH_ATTEMPTS = 6
REFRESH_RETRY_S = 30

DRIVER = """#!/bin/sh
D=/opt/crab
E=/logs/agent/events.jsonl
export XDG_CONFIG_HOME=$D/config XDG_DATA_HOME=$D/data XDG_STATE_HOME=$D/state XDG_CACHE_HOME=$D/cache OMC_SLOTS_FILE=$D/slots.json HOME=${HOME:-/root} SSL_CERT_FILE=$D/certs.pem
rm -f $D/in "$E"
mkfifo $D/in
timeout -s KILL "$1" $D/bin/crab serve < $D/in > "$E" 2> /logs/agent/crab.stderr &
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


def token_life(credentials: dict, provider: str) -> float:
    """Gives the seconds until `provider`'s access token in `credentials` expires.

    Args:
        credentials: The `credentials` object of crab's auth.json.
        provider: The provider id, such as `claude` or `codex`.

    Returns:
        Seconds left, negative when expired, or 0 when the provider has no expiry recorded.
    """
    entry = credentials.get(provider) or {}
    return entry.get("expires_at_ms", 0) / 1000 - time.time()


def mark_expired(auth: dict, provider: str) -> None:
    """Marks `provider`'s access token in the host auth.json as expired, so the next crab run refreshes it.

    Crab refreshes a token only once it is about to expire; marking it expired makes the refresh happen now.
    The file is replaced atomically.

    Args:
        auth: The parsed host auth.json, changed in place.
        provider: The provider id, such as `claude` or `codex`.
    """
    auth["credentials"][provider]["expires_at_ms"] = int(time.time() * 1000) - 1000
    staging = HOST_AUTH.with_suffix(".bench-tmp")
    staging.write_text(json.dumps(auth, indent=2))
    staging.chmod(HOST_AUTH.stat().st_mode & 0o777)
    staging.replace(HOST_AUTH)


def fresh_auth() -> dict:
    """Gives crab's auth.json reduced to the claude and codex logins, refreshing them on the host first when they expire soon.

    The refresh runs under a file lock so that concurrent trials refresh once, and runs on the host so
    containers never rotate the user's refresh tokens themselves.

    Returns:
        The auth.json object to install in a container.

    Raises:
        RuntimeError: When a login still expires too soon after refreshing.
    """
    WORK.mkdir(parents=True, exist_ok=True)
    REFRESH_LOCK.touch()
    with open(REFRESH_LOCK) as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        auth = json.loads(HOST_AUTH.read_text())
        for provider, model in (("claude", "claude-haiku-5-5"), ("codex", "gpt-6.2-sol")):
            if token_life(auth["credentials"], provider) < MIN_TOKEN_LIFE_S:
                mark_expired(auth, provider)
                for attempt in range(REFRESH_ATTEMPTS):
                    if attempt:
                        time.sleep(REFRESH_RETRY_S)
                    subprocess.run(
                        [str(CRAB_BINARY), "exec", "--provider", provider, "--model", model, "--timeout", "120", "Reply with the word ok."],
                        cwd=WORK,
                        capture_output=True,
                        timeout=180,
                    )
                    auth = json.loads(HOST_AUTH.read_text())
                    if token_life(auth["credentials"], provider) >= MIN_TOKEN_LIFE_S:
                        break
                if token_life(auth["credentials"], provider) < MIN_TOKEN_LIFE_S:
                    raise RuntimeError(f"{provider} login expires too soon even after refreshing")
    return {
        "active": "claude",
        "credentials": {p: auth["credentials"][p] for p in ("claude", "codex")},
    }


def summarize(events_path: Path) -> dict:
    """Reads crab's events file and sums up the trial.

    Args:
        events_path: The host path of `events.jsonl`.

    Returns:
        A dict with the last `Spent`, every `Fusion` plan as last reported, the `Finished` reason,
        the count of `Used` events and tool calls, and whether the turn finished at all.
    """
    summary: dict = {
        "spent": None,
        "fusion": [],
        "finished": False,
        "finish_reason": None,
        "signed_out": None,
        "requests": 0,
        "tool_calls": 0,
        "failures": [],
        "fallbacks": [],
    }
    if not events_path.exists():
        return summary
    tools: set[str] = set()
    for line in events_path.read_text(errors="replace").splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(event, dict) or len(event) != 1:
            continue
        kind, body = next(iter(event.items()))
        if kind == "Spent":
            summary["spent"] = body
        elif kind == "Used":
            summary["requests"] += 1
        elif kind == "Tool" and isinstance(body, dict):
            tools.add(body.get("id"))
        elif kind == "Fusion":
            summary["fusion"] = [body]
        elif kind == "Finished":
            summary["finished"] = True
            summary["finish_reason"] = body
        elif kind == "SignedOut":
            summary["signed_out"] = body
        elif kind == "Failed":
            summary["failures"].append(body)
        elif kind == "ModelFallback":
            summary["fallbacks"].append(body)
    summary["tool_calls"] = len(tools)
    return summary


class CrabAgent(BaseAgent):
    """Runs one Terminal-Bench task with crab, Opus 5.5 as the conversation's model, at a chosen Fusion level."""

    def __init__(self, logs_dir: Path, fusion: str = "off", limit_s: int = 3600, *args, **kwargs):
        """Keeps the Fusion level and the hard time limit for crab.

        Args:
            logs_dir: The trial's agent log folder on the host, mounted at /logs/agent.
            fusion: `off`, `standard`, `high` or `max`; `off` also leaves every slot unset.
            limit_s: Seconds after which crab is killed inside the container.
            *args: Passed on to `BaseAgent`.
            **kwargs: Passed on to `BaseAgent`.
        """
        super().__init__(logs_dir, *args, **kwargs)
        self.fusion = fusion
        self.limit_s = int(limit_s)

    @staticmethod
    def name() -> str:
        """Gives the agent's name as Harbor records it."""
        return "crab"

    def version(self) -> str | None:
        """Gives the version recorded with each trial."""
        return "0.1-fusion"

    async def setup(self, environment: BaseEnvironment) -> None:
        """Copies crab, the logins, the slots file and the driver script into the container.

        Args:
            environment: The task's container.

        Raises:
            FileNotFoundError: When the crab binary is missing.
        """
        if not CRAB_BINARY.is_file():
            raise FileNotFoundError(f"no crab binary at {CRAB_BINARY}; build it or set CRAB_TBENCH_BINARY")
        await environment.exec(f"mkdir -p {REMOTE}/bin {REMOTE}/config/oh-my-crab", user="root")
        await environment.upload_file(CRAB_BINARY, f"{REMOTE}/bin/crab")
        staging = self.logs_dir.parent / "crab-staging"
        staging.mkdir(parents=True, exist_ok=True)
        try:
            files = {
                "auth.json": (json.dumps(fresh_auth()), f"{REMOTE}/config/oh-my-crab/auth.json"),
                "slots.json": (json.dumps(FUSION_SLOTS if self.fusion != "off" else {"slots": {}}), f"{REMOTE}/slots.json"),
                "driver.sh": (DRIVER, f"{REMOTE}/driver.sh"),
                "certs.pem": (Path("/etc/ssl/certs/ca-certificates.crt").read_text(), f"{REMOTE}/certs.pem"),
            }
            if POLICY_FILE and self.fusion != "off":
                files["fusion-policy.json"] = (Path(POLICY_FILE).expanduser().read_text(), f"{REMOTE}/config/oh-my-crab/fusion-policy.json")
            for name, (content, remote) in files.items():
                local = staging / name
                local.write_text(content)
                await environment.upload_file(local, remote)
        finally:
            for item in staging.iterdir():
                item.unlink()
            staging.rmdir()
        user = environment.default_user
        owner = f"chown -R {shlex.quote(str(user))} {REMOTE} && " if user not in (None, "root", 0) else ""
        await environment.exec(
            f"{owner}chmod 755 {REMOTE}/bin/crab {REMOTE}/driver.sh && chmod 600 {REMOTE}/config/oh-my-crab/auth.json",
            user="root",
        )

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        """Runs one crab turn on `instruction` in the container's working folder and records what it cost.

        Args:
            instruction: The task's instruction.
            environment: The task's container.
            context: Filled with tokens, cost per model and the trial summary.
        """
        cwd = (await environment.exec("pwd")).stdout.strip() or "/"
        opening = {
            "directory": cwd,
            "home": None,
            "provider": "claude",
            "model": "claude-opus-5-5",
            "yolo": True,
            "tools": [],
            "denied": ["ask"],
            "disabled": [],
            "conversation": None,
            "history": None,
            "keep": None,
            "defaults": [["fusion", self.fusion]],
            "before": None,
            "languages": False,
            "navigation": False,
            "exhibits": False,
        }
        prompt = {"text": instruction, "files": [], "turn": "t-1", "context": None}
        commands = json.dumps({"Open": opening}) + "\n" + json.dumps({"Prompt": prompt}) + "\n"
        local = self.logs_dir / "commands.jsonl"
        local.write_text(commands)
        await environment.upload_file(local, f"{REMOTE}/commands.jsonl")
        started = time.time()
        try:
            await environment.exec(f"sh {REMOTE}/driver.sh {self.limit_s}", timeout_sec=self.limit_s + 120)
        finally:
            try:
                await environment.download_file(EVENTS, self.logs_dir / "events.jsonl")
            except Exception as error:
                self.logger.warning(f"could not fetch crab events: {error}")
            self.record(context, time.time() - started)

    def record(self, context: AgentContext, seconds: float) -> None:
        """Writes the trial summary to `crab_summary.json` and fills `context` from it.

        Args:
            context: The trial's agent context.
            seconds: How long the crab run took.
        """
        summary = summarize(self.logs_dir / "events.jsonl")
        summary["fusion_level"] = self.fusion
        summary["agent_seconds"] = round(seconds, 1)
        (self.logs_dir / "crab_summary.json").write_text(json.dumps(summary, indent=2))
        models = (summary.get("spent") or {}).get("models", [])
        usage = {}
        total_cost = 0.0
        for model in models:
            cost = (model.get("cost") or 0) / 1e6
            total_cost += cost
            usage[model["model"]] = ModelUsage(
                n_input_tokens=model["input"] + model["cache_read"] + model["cache_write"],
                n_cache_tokens=model["cache_read"],
                n_output_tokens=model["output"],
                cost_usd=cost,
            )
        context.model_usage = usage or None
        context.cost_usd = total_cost if models else None
        context.n_input_tokens = sum(u.n_input_tokens for u in usage.values()) if usage else None
        context.n_cache_tokens = sum(u.n_cache_tokens for u in usage.values()) if usage else None
        context.n_output_tokens = sum(u.n_output_tokens for u in usage.values()) if usage else None
        context.metadata = {"crab": summary}
