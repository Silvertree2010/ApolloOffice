import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import unittest

from quality.watcher_process_acceptance import (
    acceptance_directory,
    active_acceptance_process_groups,
)


@unittest.skipUnless(sys.platform.startswith("linux"), "requires Linux process groups and /proc")
class WatcherProcessCleanupTest(unittest.TestCase):
    def test_cleanup_kills_a_detached_acceptance_child(self):
        root = None
        child_group = None
        with acceptance_directory(prefix="apollo-process-cleanup-") as directory:
            root = Path(directory).resolve()
            marker = root / "child-active"
            env = {**os.environ, "APOLLO_ACCEPTANCE_ROOT": str(root)}
            child_code = (
                "from pathlib import Path; import sys,time; "
                "p=Path(sys.argv[1]); "
                "\nwhile True:\n p.touch(); time.sleep(0.01)"
            )
            parent_code = (
                "import subprocess,sys,time; "
                "child=subprocess.Popen([sys.executable,'-c',sys.argv[1],sys.argv[2]], "
                "start_new_session=True); "
                "print(child.pid,flush=True); time.sleep(30)"
            )
            parent = subprocess.Popen(
                [sys.executable, "-c", parent_code, child_code, str(marker)],
                env=env,
                stdout=subprocess.PIPE,
                text=True,
                start_new_session=True,
            )
            try:
                line = parent.stdout.readline()
                self.assertTrue(line, "parent did not report its detached child")
                child_pid = int(line)
                deadline = time.monotonic() + 5
                while not marker.exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.assertTrue(marker.exists(), "detached child did not start")
                child_group = os.getpgid(child_pid)

                os.killpg(parent.pid, signal.SIGKILL)
                parent.wait(timeout=5)

                self.assertIn(child_group, active_acceptance_process_groups(root))
            finally:
                if parent.poll() is None:
                    os.killpg(parent.pid, signal.SIGKILL)
                    parent.wait(timeout=5)
                if parent.stdout is not None:
                    parent.stdout.close()
        self.assertIsNotNone(root)
        self.assertIsNotNone(child_group)
        self.assertEqual(active_acceptance_process_groups(root), set())


if __name__ == "__main__":
    unittest.main()
