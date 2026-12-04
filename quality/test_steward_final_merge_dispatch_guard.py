import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from steward_final_merge_acceptance import block_provider_dispatch


class StewardFinalMergeDispatchGuardTests(unittest.TestCase):
    def test_codex_quota_poll_is_not_mistaken_for_model_dispatch(self):
        with tempfile.TemporaryDirectory(prefix="apollo-dispatch-guard-") as temporary:
            root = Path(temporary)
            environment: dict[str, str] = {}
            block_provider_dispatch(root, environment)
            codex = environment["APOLLO_OFFICE_CODEX"]
            marker = root / "codex-dispatch"

            quota_poll = subprocess.run(
                [sys.executable, codex, "app-server"],
                check=False,
                capture_output=True,
            )
            self.assertEqual(quota_poll.returncode, 99)
            self.assertFalse(marker.exists())

            model_dispatch = subprocess.run(
                [sys.executable, codex, "exec"],
                check=False,
                capture_output=True,
            )
            self.assertEqual(model_dispatch.returncode, 1)
            self.assertTrue(marker.exists())


if __name__ == "__main__":
    unittest.main()
