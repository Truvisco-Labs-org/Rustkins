#!/usr/bin/env python3
"""Tests for packaging/rustkins-watch-entrypoint.py."""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ENTRYPOINT = Path(__file__).resolve().parent.parent / "packaging" / "rustkins-watch-entrypoint.py"

FAKE_BINARY = '''#!/usr/bin/env python3
import os
import signal
import sys
import time

MARKER = "__MARKER__"
LOG = os.environ["FAKE_LOG"]


def record(text):
    with open(LOG, "a") as handle:
        handle.write(text + "\\n")


record("start {} {} {}".format(MARKER, os.getpid(), " ".join(sys.argv[1:])))


def stop(signum, frame):
    record("stop {} {}".format(MARKER, os.getpid()))
    raise SystemExit(0)


signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGINT, stop)

while True:
    time.sleep(0.05)
'''


class HotReloadTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.bin_dir = self.root / "bin"
        self.bin_dir.mkdir()
        self.log = self.root / "events.log"
        self.env = os.environ.copy()
        self.env["RUSTKINS_BIN_DIR"] = str(self.bin_dir)
        self.env["RUSTKINS_WATCH_POLL"] = "0.05"
        self.env["FAKE_LOG"] = str(self.log)

    def install(self, marker: str, *, atomic: bool = False) -> None:
        content = FAKE_BINARY.replace("__MARKER__", marker)
        target = self.bin_dir / "rustkins"
        if atomic:
            staged = self.bin_dir / "rustkins.new"
            staged.write_text(content)
            staged.chmod(0o755)
            os.replace(staged, target)
        else:
            target.write_text(content)
            target.chmod(0o755)

    def start(self) -> subprocess.Popen:
        proc = subprocess.Popen(
            [sys.executable, str(ENTRYPOINT), "serve", "--port", "18021"],
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        def cleanup() -> None:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)

        self.addCleanup(cleanup)
        return proc

    def events(self) -> list[str]:
        if not self.log.exists():
            return []
        return [line for line in self.log.read_text().splitlines() if line]

    def wait_for(self, predicate, timeout: float = 5.0) -> None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if predicate():
                return
            time.sleep(0.02)
        self.fail(f"timed out waiting for events: {self.events()}")

    def test_reload_keeps_wrapper_alive_and_forwards_arguments(self) -> None:
        self.install("v1")
        proc = self.start()
        self.wait_for(lambda: any(line.startswith("start v1 ") for line in self.events()))
        first = next(line for line in self.events() if line.startswith("start v1 "))
        self.assertIn("serve --port 18021", first)

        self.install("v2", atomic=True)
        self.wait_for(
            lambda: any(line.startswith("stop v1 ") for line in self.events())
            and any(line.startswith("start v2 ") for line in self.events())
        )
        self.assertIsNone(proc.poll())
        starts = [line for line in self.events() if line.startswith("start v2 ")]
        self.assertEqual(len(starts), 1)
        self.assertIn("serve --port 18021", starts[0])

        proc.terminate()
        self.assertEqual(proc.wait(timeout=5), 0)
        self.wait_for(lambda: any(line.startswith("stop v2 ") for line in self.events()))
        self.assertFalse(any(line.startswith("start v3 ") for line in self.events()))

    def test_waits_for_missing_binary_then_starts_it(self) -> None:
        proc = self.start()
        time.sleep(0.2)
        self.assertIsNone(proc.poll())
        self.assertEqual(self.events(), [])

        self.install("late")
        self.wait_for(lambda: any(line.startswith("start late ") for line in self.events()))
        self.assertIsNone(proc.poll())
        proc.terminate()
        self.assertEqual(proc.wait(timeout=5), 0)
        self.wait_for(lambda: any(line.startswith("stop late ") for line in self.events()))

    def test_child_exit_code_is_propagated(self) -> None:
        binary = self.bin_dir / "rustkins"
        binary.write_text("#!/bin/sh\nexit 7\n")
        binary.chmod(0o755)
        proc = self.start()
        self.assertEqual(proc.wait(timeout=5), 7)


if __name__ == "__main__":
    unittest.main()
