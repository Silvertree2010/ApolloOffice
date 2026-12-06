"""Pass through to real Git, with one fault at each public E2E boundary."""
import os
from pathlib import Path
import subprocess
import sys
import time
import uuid

args = sys.argv[1:]
root = Path(os.environ["FAKE_GH_DIR"])
fork = os.environ.get("FAKE_GH_FORK") == "1"
command = args[2] if len(args) > 2 and args[0] == "--git-dir" else ""
target = any(arg.endswith("/tester/r.git") for arg in args)
push = fork and target and command == "push"
observe = (fork and target and command == "ls-remote"
           and any(arg.startswith("refs/heads/fix/") for arg in args))
if push:
    dispatches = root / "push-dispatches"
    dispatches.mkdir(exist_ok=True)
    (dispatches / uuid.uuid4().hex).touch(exist_ok=False)
if observe and (root / "push-receipt-fault").is_file():
    fault = root / "push-observation-fault"
    if not fault.exists():
        fault.touch(exist_ok=False)
        sys.stderr.write("injected connection loss before push confirmation\n")
        sys.exit(1)

result = subprocess.call(["git", *args])
if result == 0 and push:
    marker = root / "push-receipt-fault"
    if not marker.exists():
        marker.touch(exist_ok=False)
        # Keep the original process inside the dispatch until the test has
        # killed the daemon and verified its durable pre-dispatch intent.
        # Bounded even if the test crashes; no process can hang indefinitely.
        deadline = time.monotonic() + 20
        while not (root / "push-receipt-released").exists():
            if time.monotonic() >= deadline:
                (root / "push-receipt-gate-timed-out").touch()
                break
            time.sleep(0.05)
        sys.stderr.write("injected connection loss after successful Git push\n")
        sys.exit(1)
if result == 0 and observe and (root / "push-observation-fault").is_file():
    (root / "push-recovery-observed").touch()
sys.exit(result)
