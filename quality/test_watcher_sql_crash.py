"""Crash/reopen acceptance of Watcher SQLite statements, not Rust orchestration.

Uses the SQL embedded in production db.rs; never calls GitHub or a provider.
The subprocess exits without closing SQLite, including with a live transaction.
"""
from contextlib import closing
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SOURCE = (ROOT / "src/db.rs").read_text(encoding="utf-8")
HEAD = "a" * 40
KEY = "fixture-reply"


def extract(prefix):
    matches = re.findall(r'"(' + re.escape(prefix) + r'[^"\\]*)"', SOURCE)
    if len(set(matches)) != 1:
        raise AssertionError(f"Expected unique production SQL: {prefix}")
    return matches[0]


def connect(path):
    db = sqlite3.connect(path, isolation_level=None, timeout=5)
    db.execute("PRAGMA journal_mode=WAL")
    return db


def seed(path):
    schema = re.search(r'const SCH: &str = "(.*?)";', SOURCE, re.S).group(1)
    with closing(connect(path)) as db:
        db.executescript(schema)
        if "source_head" not in {row[1] for row in db.execute("pragma table_info(watcher_outbox)")}:
            db.execute(extract("alter table watcher_outbox add column source_head"))
        db.execute("insert into rp(full) values('o/r')")
        db.execute("insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)", (json.dumps({"watcher_head": HEAD}),))
        db.execute(extract("insert into watcher_inbox(repo,num,head,comment_id,snapshot,state,received_at,updated_at)"), ("o/r", 1, HEAD, "r1", "t", 1, 1))
        db.execute(extract("insert into watcher_retry(repo,num,head,snapshot,attempts,next_attempt_at)"), ("o/r", 1, HEAD, "t", 1))


def enqueue(db, crash_at=None):
    def checkpoint(stage):
        if crash_at == stage:
            os._exit(73)

    db.execute("BEGIN IMMEDIATE")
    if db.execute(extract("select exists(select 1 from cm where id=? or id=?)"), ("o/r:r1", "r1")).fetchone()[0]:
        db.rollback()
        return False
    checkpoint("after-analysis")
    db.execute(extract("insert into jobs(repo,num,kind,title,url,st,why,d,pr,prio,t0,t1) values(?,?,'review'"), ("o/r", 1, "Fix", "url", "change", "{}", 1, 2, 2))
    checkpoint("after-job")
    db.execute(extract("insert or ignore into watcher_outbox(id,repo,num,author,body,state,created,updated,source_head)"), (KEY, "o/r", 1, "owner", "reply", 2, 2, HEAD, "o/r"))
    checkpoint("after-enqueue")
    db.execute(extract("insert or ignore into cm(id,t) values(?,?)"), ("o/r:r1", 2))
    db.execute(extract("update prs set d=json_set(d, '$.seen', json('true'), '$.comment_seen_at', ?)"), ("t", "o/r", 1))
    checkpoint("after-ack")
    db.execute(extract("update watcher_inbox set state='done',updated_at=? where repo=? and num=? and head=? and comment_id=?"), (2, "o/r", 1, HEAD, "r1"))
    if not db.execute(extract("select exists(select 1 from watcher_inbox where repo=? and num=? and head=? and state='received')"), ("o/r", 1, HEAD)).fetchone()[0]:
        db.execute(extract("delete from watcher_retry where repo=? and num=? and head=?"), ("o/r", 1, HEAD))
        if db.execute(extract("select exists(select 1 from watcher_retry where repo=? and num=? and head=?)"), ("o/r", 1, HEAD)).fetchone()[0]:
            db.rollback()
            raise sqlite3.IntegrityError("Retry cleanup did not persist")
    checkpoint("before-commit")
    db.commit()
    checkpoint("after-commit")
    return True


def claim(db):
    return db.execute(extract("update watcher_outbox set state='uncertain',updated=? where id=? and author=?"), (3, KEY, "owner")).rowcount


def finish(db, crash_at=None):
    # Model the production transaction with the exact SQL and the immutable
    # fixture payload. The Rust orchestration is covered by daemon/unit tests.
    identity = ("o/r", 1, "owner", "reply", HEAD, 2)
    match_sql = extract("select exists(select 1 from watcher_outbox where id=? and state=? and repo=?")
    update_sql = extract("update watcher_outbox set state=?,updated=? where id=? and state=?")
    db.execute("BEGIN IMMEDIATE")
    if not db.execute(match_sql, (KEY, "uncertain", *identity)).fetchone()[0]:
        db.rollback()
        return 0
    changed = db.execute(update_sql, ("sent", 4, KEY, "uncertain")).rowcount
    if changed != 1 or not db.execute(match_sql, (KEY, "sent", *identity)).fetchone()[0]:
        db.rollback()
        raise sqlite3.IntegrityError("Reply completion did not persist")
    if crash_at == "before-confirm-commit":
        os._exit(73)
    db.commit()
    return changed


def worker(path, stage):
    db = connect(path)
    if stage == "before-guard":
        os._exit(73)
    if stage == "after-claim":
        assert claim(db) == 1
        os._exit(73)
    if stage in ("before-confirm-commit", "after-confirm"):
        assert finish(db, stage) == 1
        os._exit(73)
    enqueue(db, stage)
    raise AssertionError(f"Crash checkpoint not reached: {stage}")


class WatcherSqlCrashTests(unittest.TestCase):
    def make_db(self, directory):
        path = Path(directory) / "state.db"
        seed(path)
        return path

    def crash(self, path, stage):
        result = subprocess.run([sys.executable, __file__, "--crash", str(path), stage], capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode, 73, result.stdout + result.stderr)

    def state(self, db):
        return tuple(db.execute(sql).fetchone()[0] for sql in (
            "select count(*) from jobs", "select count(*) from cm",
            "select count(*) from watcher_outbox", "select state from watcher_inbox",
            "select count(*) from watcher_retry", "select json_extract(d,'$.comment_seen_at') from prs"))

    def test_uncommitted_changes_rollback_after_abrupt_exit(self):
        for stage in ("before-guard", "after-analysis", "after-job", "after-enqueue", "after-ack", "before-commit"):
            with self.subTest(stage=stage), tempfile.TemporaryDirectory() as directory:
                path = self.make_db(directory)
                self.crash(path, stage)
                with closing(connect(path)) as db:
                    self.assertEqual(self.state(db), (0, 0, 0, "received", 1, None))
                    self.assertTrue(enqueue(db))
                    self.assertEqual(self.state(db), (1, 1, 1, "done", 0, "t"))
                    self.assertFalse(enqueue(db))

    def test_ignored_retry_cleanup_rolls_back_entire_transaction(self):
        with tempfile.TemporaryDirectory() as directory:
            path = self.make_db(directory)
            with closing(connect(path)) as db:
                db.execute("create trigger ignore_retry before delete on watcher_retry begin select raise(ignore); end")
                with self.assertRaises(sqlite3.IntegrityError):
                    enqueue(db)
                self.assertEqual(self.state(db), (0, 0, 0, "received", 1, None))
                db.execute("drop trigger ignore_retry")
                self.assertTrue(enqueue(db))
                self.assertEqual(self.state(db), (1, 1, 1, "done", 0, "t"))
                self.assertFalse(enqueue(db))

    def test_busy_writer_preserves_pending_work_until_reopen(self):
        with tempfile.TemporaryDirectory() as directory:
            path = self.make_db(directory)
            with closing(connect(path)) as holder, closing(connect(path)) as contender:
                holder.execute("BEGIN IMMEDIATE")
                contender.execute("PRAGMA busy_timeout=0")
                with self.assertRaises(sqlite3.OperationalError) as failure:
                    enqueue(contender)
                self.assertEqual(failure.exception.sqlite_errorcode, sqlite3.SQLITE_BUSY)
                self.assertFalse(contender.in_transaction)
                self.assertEqual(self.state(contender), (0, 0, 0, "received", 1, None))
                holder.rollback()
            with closing(connect(path)) as db:
                self.assertTrue(enqueue(db))
                self.assertEqual(self.state(db), (1, 1, 1, "done", 0, "t"))
                self.assertFalse(enqueue(db))

    def test_full_database_rolls_back_job_and_outbox_before_reopen(self):
        with tempfile.TemporaryDirectory() as directory:
            path = self.make_db(directory)
            with closing(connect(path)) as db:
                # Bound this disposable database, not the host filesystem.
                # Force allocation after job/outbox writes, during acknowledgement.
                db.execute("create table capacity_fixture(payload blob)")
                db.execute("""create trigger capacity_fault after insert on cm
                              begin insert into capacity_fixture values(zeroblob(4194304)); end""")
                pages = db.execute("PRAGMA page_count").fetchone()[0]
                limit = pages + 16
                self.assertEqual(db.execute(f"PRAGMA max_page_count={limit}").fetchone()[0], limit)
                with self.assertRaises(sqlite3.DatabaseError) as failure:
                    enqueue(db)
                self.assertEqual(failure.exception.sqlite_errorcode, sqlite3.SQLITE_FULL)
                # SQLite may roll back automatically on FULL; explicitly roll
                # back any still-open transaction before verifying persisted state.
                if db.in_transaction:
                    db.rollback()
                self.assertEqual(self.state(db), (0, 0, 0, "received", 1, None))
                self.assertEqual(db.execute("select count(*) from capacity_fixture").fetchone(), (0,))
            with closing(connect(path)) as db:
                self.assertEqual(self.state(db), (0, 0, 0, "received", 1, None))
                db.execute("drop trigger capacity_fault")
                self.assertTrue(enqueue(db))
                self.assertEqual(self.state(db), (1, 1, 1, "done", 0, "t"))
                self.assertFalse(enqueue(db))

    def test_commit_survives_exit_and_replay_does_not_enqueue(self):
        with tempfile.TemporaryDirectory() as directory:
            path = self.make_db(directory)
            self.crash(path, "after-commit")
            with closing(connect(path)) as db:
                self.assertEqual(self.state(db), (1, 1, 1, "done", 0, "t"))
                self.assertFalse(enqueue(db))
                self.assertEqual(self.state(db), (1, 1, 1, "done", 0, "t"))

    def test_uncertain_and_sent_replies_cannot_be_claimed_again(self):
        with tempfile.TemporaryDirectory() as directory:
            path = self.make_db(directory)
            with closing(connect(path)) as db:
                self.assertTrue(enqueue(db))
            self.crash(path, "after-claim")
            with closing(connect(path)) as db:
                self.assertEqual(db.execute("select state from watcher_outbox").fetchone()[0], "uncertain")
                self.assertEqual(claim(db), 0)
            self.crash(path, "before-confirm-commit")
            with closing(connect(path)) as db:
                self.assertEqual(db.execute("select state from watcher_outbox").fetchone()[0], "uncertain")
                self.assertEqual(claim(db), 0)
            self.crash(path, "after-confirm")
            with closing(connect(path)) as db:
                self.assertEqual(db.execute("select state from watcher_outbox").fetchone()[0], "sent")
                self.assertEqual(claim(db), 0)
                self.assertEqual(finish(db), 0)

    def test_completion_rejects_stale_payload_and_rolls_back_mutation(self):
        with tempfile.TemporaryDirectory() as directory:
            path = self.make_db(directory)
            with closing(connect(path)) as db:
                self.assertTrue(enqueue(db))
                self.assertEqual(claim(db), 1)
                db.execute("update watcher_outbox set body='replacement'")
                self.assertEqual(finish(db), 0)
                self.assertEqual(db.execute("select state,body from watcher_outbox").fetchone(), ("uncertain", "replacement"))
                db.execute("update watcher_outbox set body='reply'")
                db.execute("create trigger mutate_finish after update on watcher_outbox when new.state='sent' begin update watcher_outbox set body='replacement' where id=new.id; end")
                with self.assertRaises(sqlite3.IntegrityError):
                    finish(db)
                self.assertEqual(db.execute("select state,body from watcher_outbox").fetchone(), ("uncertain", "reply"))
                db.execute("drop trigger mutate_finish")
                self.assertEqual(finish(db), 1)
                self.assertEqual(claim(db), 0)
                self.assertEqual(finish(db), 0)


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "--crash":
        worker(sys.argv[2], sys.argv[3])
    else:
        unittest.main()
