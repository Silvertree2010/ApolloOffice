"""Regression for the isolated Steward fixture's commit/marker ordering."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path
import tempfile
import unittest

from steward_final_merge_acceptance import revoke_fixture_merge_policy
from watcher_process_acceptance import db_connection


class MergeRevocationFixtureTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "data").mkdir()
        with closing(db_connection(self.root)) as db, db:
            db.executescript(
                "create table rp(full text primary key, auto_merge int, merge_activation int);"
                "insert into rp values('o/r',1,7);"
                "create trigger rotate after update of auto_merge on rp "
                "when new.auto_merge<>old.auto_merge begin "
                "update rp set merge_activation=old.merge_activation+1 where full=new.full; end;"
            )

    def policy(self):
        with closing(db_connection(self.root)) as db:
            return db.execute("select auto_merge,merge_activation from rp").fetchone()

    def test_marker_observes_committed_revocation_and_concurrent_readers(self):
        def record(kind):
            self.assertEqual(kind, "final-identity-gate")
            # Independent connection: a marker must never precede commit.
            self.assertEqual(self.policy(), (0, 8))
        with ThreadPoolExecutor(max_workers=2) as pool:
            futures = [pool.submit(revoke_fixture_merge_policy, self.root, record)
                       for _ in range(2)]
            for future in futures:
                future.result()
        self.assertEqual(self.policy(), (0, 8))

    def test_ignored_update_never_publishes_marker(self):
        with closing(db_connection(self.root)) as db, db:
            db.execute("create trigger ignore_revoke before update of auto_merge on rp "
                       "begin select raise(ignore); end;")
        markers = []
        with self.assertRaises(AssertionError):
            revoke_fixture_merge_policy(self.root, markers.append)
        self.assertEqual(markers, [])
        self.assertEqual(self.policy(), (1, 7))


if __name__ == "__main__":
    unittest.main()
