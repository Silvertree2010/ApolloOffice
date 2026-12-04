import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from steward_final_merge_acceptance import (
    assert_no_provider_dispatch,
    block_provider_dispatch,
)


class StewardFinalMergeDispatchGuardTests(unittest.TestCase):
    def test_no_dispatch_assertion_requires_installed_sentinels(self):
        with tempfile.TemporaryDirectory(prefix="apollo-dispatch-guard-") as temporary:
            root = Path(temporary)
            environment = {
                "APOLLO_OFFICE_CLAUDE": "/bin/false",
                "APOLLO_OFFICE_CODEX": "/bin/false",
                "APOLLO_OFFICE_OPENCODE": "/bin/false",
            }

            with self.assertRaisesRegex(AssertionError, "sentinels are not installed"):
                assert_no_provider_dispatch(root, "stale-candidate", {}, environment)

            block_provider_dispatch(root, environment)
            assert_no_provider_dispatch(root, "stale-candidate", {}, environment)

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
