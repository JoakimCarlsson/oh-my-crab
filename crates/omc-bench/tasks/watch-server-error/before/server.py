"""A small service that reads config.json and reports its health every half second until it has run for three minutes."""

import json
import sys
import time

REQUIRED_LATE = "retry_budget"


def main():
    """Print a heartbeat line every half second; after about forty seconds report the missing key once, then keep going."""
    with open("config.json") as handle:
        config = json.load(handle)
    started = time.time()
    reported = False
    tick = 0
    while time.time() - started < 180:
        tick += 1
        print(f"[{tick:04}] ok: serving on port {config['port']}, {tick * 3} requests handled", flush=True)
        if not reported and time.time() - started > 40:
            if REQUIRED_LATE not in config:
                print(f"ERROR: config.json has no key \"{REQUIRED_LATE}\"; set it to a whole number of retries", flush=True)
            reported = True
        time.sleep(0.5)
    return 0


if __name__ == "__main__":
    sys.exit(main())
