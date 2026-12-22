#!/usr/bin/env python3
"""Run Rustkins from a bound directory and restart it when the binary changes."""

import os
import signal
import subprocess
import sys
import time

BIN = os.path.join(os.environ.get("RUSTKINS_BIN_DIR", "/opt/rustkins/bin"), "rustkins")
POLL_SECONDS = float(os.environ.get("RUSTKINS_WATCH_POLL", "2.0"))


def fingerprint():
    try:
        st = os.stat(BIN)
    except OSError:
        return None
    if not os.access(BIN, os.X_OK):
        return None
    return (st.st_ino, st.st_size, st.st_mtime_ns)


def main():
    args = sys.argv[1:]
    if not args:
        print("rustkins-watch: no command arguments", file=sys.stderr)
        return 2
    child = None
    stopping = False

    def stop(signum, frame):
        nonlocal stopping
        stopping = True
        if child is not None and child.poll() is None:
            child.terminate()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    waiting_logged = False
    while not stopping:
        if not os.access(BIN, os.X_OK):
            if not waiting_logged:
                print(f"rustkins-watch: waiting for executable {BIN}", file=sys.stderr, flush=True)
                waiting_logged = True
            time.sleep(POLL_SECONDS)
            continue
        waiting_logged = False
        before = fingerprint()
        child = subprocess.Popen([BIN, *args])
        restart_requested = False
        while not stopping and child.poll() is None:
            time.sleep(POLL_SECONDS)
            after = fingerprint()
            if after is not None and after != before:
                print("rustkins-watch: new binary detected, restarting", file=sys.stderr, flush=True)
                restart_requested = True
                child.terminate()
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
                break
        if stopping:
            if child is not None and child.poll() is None:
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
            return 0
        if restart_requested:
            continue
        if child is not None and child.poll() is not None:
            return child.returncode
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
