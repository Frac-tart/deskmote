"""Run the shared protocol-2 lab against the Windows debug host."""

import pathlib
import re
import socket
import subprocess
import sys
import tempfile
import time


def wait_for_listener(proc):
    for _ in range(100):
        if proc.poll() is not None:
            raise RuntimeError("Debug host stopped before the test")
        try:
            with socket.create_connection(("127.0.0.1", 47600), 0.2):
                return
        except OSError:
            time.sleep(0.1)
    raise TimeoutError("No loopback listener")


def main(exe):
    client = pathlib.Path(__file__).resolve().parents[1] / "lab" / "client.py"
    with tempfile.TemporaryDirectory() as folder:
        root = pathlib.Path(folder)
        pair_log = root / "pair.txt"
        # Keep the shared lab unchanged. In this run, inspect the Windows
        # feature advertisement without enabling its real system resources.
        lab = root / "client.py"
        source = client.read_text(encoding="utf-8")
        marker = "    seen, messages = [], {}"
        if source.count(marker) != 1:
            raise RuntimeError("Shared lab video checkpoint changed")
        lab.write_text(source.replace(marker, """
    assert e.recv() == ("features", {"_0": dict(audio=False, clipboard=False, files=False,
                                                 windows=False, virtualDisplay=False, maxFPS=120,
                                                 fast=False, targets=False, textEdit=False)})
""" + marker), encoding="utf-8")
        proc = subprocess.Popen([
            exe, "--test-source", "--loopback", "--ephemeral",
            "--pair-log", pair_log, "--pair-accept",
            "--input-log", root / "input.jsonl",
        ])
        try:
            wait_for_listener(proc)
            result = subprocess.run(
                [sys.executable, "-X", "utf8", lab, pair_log],
                timeout=60,
            )
            if result.returncode:
                return result.returncode
            if not re.fullmatch(r"[0-9]{6}\n", pair_log.read_text(encoding="ascii")):
                raise RuntimeError("Pair log must contain exactly one six-digit code")
            return 0
        finally:
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
