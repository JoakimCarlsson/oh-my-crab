"""Keeps the crab login that benchmark containers are given fresh.

A login that expires, such as a subscription login, is refreshed on the host, never in a
container, so that containers do not rotate the user's refresh token. Refreshing revokes the
access token trials already running hold, so a job refreshes once before it starts, for long
enough to outlast it, and a trial refreshes only when the token would not outlast the trial.

Environment:
    CRAB_BENCH_BINARY: The static crab binary; `build/bench/crab` in this repository, as
        `bench/build.sh` builds it, when unset.
"""

from __future__ import annotations

import fcntl
import json
import os
import subprocess
import time
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parents[1]
WORK = REPOSITORY / "build" / "bench"
CRAB_BINARY = Path(os.environ.get("CRAB_BENCH_BINARY") or WORK / "crab").expanduser()
HOST_AUTH = Path.home() / ".config" / "oh-my-crab" / "auth.json"
REFRESH_LOCK = WORK / "refresh.lock"
TRIAL_TOKEN_LIFE_S = 70 * 60
JOB_TOKEN_LIFE_S = 4 * 60 * 60
REFRESH_ATTEMPTS = 6
REFRESH_RETRY_S = 30


def token_life(credentials: dict, provider: str) -> float:
    """Gives the seconds until a provider's access token expires.

    Args:
        credentials: The `credentials` object of crab's auth.json.
        provider: The provider id, such as `claude`.

    Returns:
        Seconds left, negative when expired, or a negative number when no expiry is recorded.
    """
    entry = credentials.get(provider) or {}
    return entry.get("expires_at_ms", 0) / 1000 - time.time()


def expires(credentials: dict, provider: str) -> bool:
    """Says whether a provider's login is one that expires, such as a subscription login.

    Args:
        credentials: The `credentials` object of crab's auth.json.
        provider: The provider id.

    Returns:
        True when the login records an expiry time; False for one that does not, such as an API key.
    """
    return "expires_at_ms" in (credentials.get(provider) or {})


def mark_expired(auth: dict, provider: str) -> None:
    """Marks a provider's access token in the host auth.json as expired, so the next crab run refreshes it.

    Crab refreshes a token only once it is about to expire; marking it expired makes the refresh
    happen now. The file is replaced atomically.

    Args:
        auth: The parsed host auth.json, changed in place.
        provider: The provider id.
    """
    auth["credentials"][provider]["expires_at_ms"] = int(time.time() * 1000) - 1000
    staging = HOST_AUTH.with_suffix(".bench-tmp")
    staging.write_text(json.dumps(auth, indent=2))
    staging.chmod(HOST_AUTH.stat().st_mode & 0o777)
    staging.replace(HOST_AUTH)


def fresh_auth(provider: str, least: float = TRIAL_TOKEN_LIFE_S) -> dict:
    """Gives crab's auth.json reduced to one provider's login, refreshed on the host first when it expires soon.

    The refresh runs under a file lock so that concurrent trials refresh once.

    Args:
        provider: The provider id whose login is needed.
        least: The seconds the access token must still live; one that lives shorter is refreshed.

    Returns:
        The auth.json object to install in a container.

    Raises:
        RuntimeError: When the login still expires within the trial's time after refreshing.
    """
    WORK.mkdir(parents=True, exist_ok=True)
    REFRESH_LOCK.touch()
    with open(REFRESH_LOCK) as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        auth = json.loads(HOST_AUTH.read_text())
        credentials = auth["credentials"]
        if expires(credentials, provider) and token_life(credentials, provider) < least:
            mark_expired(auth, provider)
            for attempt in range(REFRESH_ATTEMPTS):
                if attempt:
                    time.sleep(REFRESH_RETRY_S)
                subprocess.run(
                    [str(CRAB_BINARY), "exec", "--provider", provider, "--timeout", "120", "Reply with the word ok."],
                    cwd=WORK,
                    capture_output=True,
                    timeout=180,
                )
                auth = json.loads(HOST_AUTH.read_text())
                if token_life(auth["credentials"], provider) >= TRIAL_TOKEN_LIFE_S:
                    break
            if token_life(auth["credentials"], provider) < TRIAL_TOKEN_LIFE_S:
                raise RuntimeError(f"the {provider} login expires too soon even after refreshing")
    return {"active": provider, "credentials": {provider: auth["credentials"][provider]}}
