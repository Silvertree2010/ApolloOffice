"""Run the real Watcher inbox against isolated fake GitHub and model CLIs."""
from contextlib import closing
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import time

from watcher_process_acceptance import (
    HEAD,
    acceptance_directory,
    db_connection,
    fake_gh,
    isolated_network,
    running,
)


def github():
    root = Path(os.environ['WATCHER_FIXTURE'])
    args = sys.argv[2:]
    if args and args[0] == 'api' and args[-1].startswith(
            'repos/o/r/pulls?state=open&sort=created&direction=asc&per_page=100'):
        # This process fixture has no separately discovered PRs. Keep the
        # scheduled inventory poll successful without duplicating its tracked PR.
        print('[]')
        return 0
    if args[:2] == ['api', '--paginate']:
        endpoint = args[-1]
        if endpoint == 'repos/o/r/issues/1/comments?per_page=100':
            stage = (root / 'stage').read_text()
            if stage in ('base-inventory-failure', 'base-inventory-recovery'):
                (root / f'inventory-{stage}').touch()
                if stage == 'base-inventory-failure':
                    print('fixture: comment inventory unavailable', file=sys.stderr)
                    return 1
            rows = json.loads((root / 'remote.json').read_text())
            if stage in ('comment-page-failure', 'comment-page-duplicate',
                         'untrusted-author', 'untrusted-replay'):
                # Real gh --paginate emits consecutive arrays, not one
                # flattened array. Put the new human comment on page two.
                first = [dict(rows[0], id=1000 + i,
                              user={'login': 'fixture[bot]', 'id': 42})
                         for i in range(100)]
                (root / f'inventory-{stage}-page1').touch()
                print(json.dumps(first), flush=True)
                if stage == 'comment-page-failure':
                    print('fixture: comment page two unavailable', file=sys.stderr)
                    return 1
                if stage == 'comment-page-duplicate':
                    rows = [first[0], *rows]
                (root / f'inventory-{stage}-page2').touch()
            print(json.dumps(rows))
            return 0
        if endpoint in ('repos/o/r/pulls/1/reviews?per_page=100', 'repos/o/r/pulls/1/comments?per_page=100'):
            stage = (root / 'stage').read_text()
            kind = 'review' if '/reviews?' in endpoint else 'inline'
            if stage in (f'{kind}-page-failure', f'{kind}-page-duplicate',
                         'untrusted-author', 'untrusted-replay'):
                source = json.loads((root / 'remote.json').read_text())[0]
                first = [dict(source, id=3000 + i,
                              user={'login': 'fixture[bot]', 'id': 42},
                              state='COMMENTED', submitted_at=source['created_at'],
                              commit_id=HEAD, path='fixture.txt', line=1)
                         for i in range(100)]
                (root / f'inventory-{stage}-{kind}-page1').touch()
                print(json.dumps(first), flush=True)
                if stage == f'{kind}-page-failure':
                    print(f'fixture: {kind} page two unavailable', file=sys.stderr)
                    return 1
                second = [first[0] if stage == f'{kind}-page-duplicate'
                          else dict(first[0], id=3100)]
                (root / f'inventory-{stage}-{kind}-page2').touch()
                print(json.dumps(second))
                return 0
            print('[]')
            return 0
    stage = (root / 'stage').read_text()
    if stage == 'before-guard' and args[:5] == ['pr', 'view', '2', '-R', 'o/r']:
        # A separate PR becomes closed while the first review's Guard is blocked.
        pr = json.loads((root / 'fixture.json').read_text())['pr']
        print(json.dumps(dict(pr, number=2, state='CLOSED', url='https://github.com/o/r/pull/2')))
        return 0
    # Change only the final PR read, after the model has produced a verdict.
    # Keep the timestamp and HEAD unchanged to exercise independent identity.
    if (stage in ('changed-base', 'wrong-pr') and
            (root / f'{stage}-watcher').exists() and
            args[:5] == ['pr', 'view', '1', '-R', 'o/r'] and
            '--json' in args and
            'baseRefOid' in args[args.index('--json') + 1].split(',')):
        pr = json.loads((root / 'fixture.json').read_text())['pr']
        if stage == 'changed-base':
            pr['baseRefOid'] = 'c' * 40
        else:
            pr['number'] = 2
        print(json.dumps(pr))
        return 0
    return fake_gh()


def provider():
    root = Path(os.environ['WATCHER_FIXTURE'])
    stage = (root / 'stage').read_text()
    # Record invocation before any argument, prompt or message validation.
    (root / f'{stage}-invoked').touch()
    args = sys.argv[2:]
    prompt = Path(args[args.index('--system-prompt-file') + 1]).read_text()
    message = sys.stdin.read()
    if prompt.startswith('You are Guard'):
        role = 'guard'
        comment_id = 'i202' if stage == 'untrusted-author' else 'i201'
        if comment_id not in message:
            return 98
        result = {comment_id: {'inj': False, 'why': 'fixture'}}
    elif prompt.startswith('You are Watcher'):
        role = 'watcher'
        if 'Fixture requested change' not in message:
            return 98
        result = {'act': True, 'change': 'Correct fixture bug', 'draft': '',
                  'reply': 'Unauthorized fixture reply' if stage == 'untrusted-author' else ''}
    else:
        return 99
    if not (stage == 'before-guard' and role == 'guard'):
        (root / f'{stage}-{role}').touch()
    if stage == 'active-job-during-analysis' and role == 'watcher':
        with closing(db_connection(root)) as db, db:
            db.execute("insert into jobs(repo,num,pr,kind,st,title,url,why,d,t0,t1) values('o/r',1,1,'review','approve','Active fixture','url','fixture','{}',1,1)")
    usage = {'input_tokens': 10, 'cache_creation_input_tokens': 0,
             'cache_read_input_tokens': 0, 'output_tokens': 5}
    terminal = {'type': 'result', 'subtype': 'success', 'is_error': False,
                'result': json.dumps(result), 'usage': usage}
    if stage == 'provider-failure' and role == 'watcher':
        terminal.update({'subtype': 'error', 'is_error': True})
        print(json.dumps(terminal), flush=True)
        print('fixture provider failed', file=sys.stderr)
        return 1
    if role == 'watcher' and stage == 'failed-terminal':
        terminal['is_error'] = True
        terminal['subtype'] = 'error_max_turns'
    print(json.dumps(terminal), flush=True)
    if role == 'watcher' and stage == 'duplicate-terminal':
        print(json.dumps(terminal), flush=True)
    if stage == 'before-guard' and role == 'guard':
        # Report usage before holding this process. The parent kills the daemon
        # before finalization, leaving the reservation safely unresolved.
        (root / f'{stage}-{role}').touch()
        time.sleep(60)  # parent kills the process group at this checkpoint
    return 1 if role == 'watcher' and stage == 'failed-exit' else 0


def query(root, sql, args=()):
    with closing(db_connection(root)) as db:
        return db.execute(sql, args).fetchall()


def pending(root):
    return query(root, "select state from watcher_inbox where repo='o/r' and num=1 and head=? and comment_id='i201'", (HEAD,)) == [('received',)]


def run_stage(binary, root, env, stage, predicate):
    (root / 'stage').write_text(stage)
    with closing(db_connection(root)) as db, db:
        db.execute('update watcher_retry set next_attempt_at=0')
        db.execute('delete from ev')
    with running(binary, root, env) as process:
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            if process.poll() is not None:
                raise AssertionError(f'Process exited during {stage}: {process.returncode}')
            if predicate():
                break
            time.sleep(0.1)
        else:
            raise AssertionError(f'{stage} timed out: {query(root, "select w,m from ev order by id desc limit 8")}')
        if stage == 'before-guard':
            # The first actual server owns a live analysis reservation. A
            # second server on another ephemeral port must fail before recovery.
            receipt = query(root, 'select analysis_ticket,next_attempt_at from watcher_retry')
            assert len(receipt) == 1 and receipt[0][0]
            offset = (root / 'process.log').stat().st_size
            with running(binary, root, env) as contender:
                assert contender.wait(timeout=15) != 0
            diagnostic = (root / 'process.log').read_bytes()[offset:]
            assert b'data directory is already in use' in diagnostic, diagnostic
            assert process.poll() is None, 'first server exited during contention'
            assert query(root, 'select analysis_ticket,next_attempt_at from watcher_retry') == receipt
            assert query(root, 'select count(*) from jobs') == [(0,)]
            assert query(root, 'select count(*) from cm') == [(0,)]
            print('F02 inbox restart checkpoint: concurrent-server-rejected', flush=True)
            # Insert the second tracked PR only after the first Guard is known
            # to be blocked. A synchronous Watcher cannot observe this closure.
            with closing(db_connection(root)) as db, db:
                db.execute("insert into prs(repo,num,st,upd,d) values('o/r',2,'open',?,'{}')",
                           (datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),))
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                assert process.poll() is None
                if query(root, "select st from prs where repo='o/r' and num=2") == [('closed',)]:
                    break
                time.sleep(0.1)
            else:
                raise AssertionError('Watcher blocked behind Steward review analysis')
            assert query(root, 'select analysis_ticket,next_attempt_at from watcher_retry') == receipt
            assert not (root / 'before-guard-watcher').exists()
            assert query(root, 'select count(*) from jobs') == [(0,)]
            print('F03: Watcher observed another PR while Steward Guard remained blocked', flush=True)
            with closing(db_connection(root)) as db, db:
                db.execute("delete from prs where repo='o/r' and num=2")
    print(f'F02 inbox restart checkpoint: {stage}', flush=True)


def event(root, text):
    return any(text in row[0] for row in query(root, "select m from ev where w='watcher'"))


def scenario(source_binary):
    with acceptance_directory(prefix='apollo-inbox-') as directory:
        root = Path(directory)
        binary = root / 'apollo-office'
        shutil.copy2(source_binary, binary)
        (root / 'home').mkdir()
        for name, mode in [('gh', '--fake-gh'), ('claude', '--fake-provider')]:
            cli = root / name
            cli.write_text(f'#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(Path(__file__).resolve()))} {mode} "$@"\n')
            cli.chmod(0o700)
        env = {'PATH': '/usr/bin:/bin', 'HOME': str(root / 'home'), 'WATCHER_FIXTURE': str(root),
               'APOLLO_OFFICE_GH': str(root / 'gh'), 'APOLLO_OFFICE_CLAUDE': str(root / 'claude'),
               'APOLLO_OFFICE_CODEX': '/bin/false', 'APOLLO_OFFICE_OPENCODE': '/bin/false', 'APOLLO_OFFICE_FAST': '1'}
        # Negative control: an invocation rejected before role recognition
        # must still be visible to the no-provider assertions below.
        (root / 'stage').write_text('fixture-invalid-prompt')
        invalid_prompt = root / 'invalid-prompt.txt'
        invalid_prompt.write_text('Unrecognised role')
        rejected = subprocess.run(
            [str(root / 'claude'), '--system-prompt-file', str(invalid_prompt)],
            input='', text=True, capture_output=True, env=env, cwd=root, timeout=20)
        assert rejected.returncode == 99, rejected
        assert (root / 'fixture-invalid-prompt-invoked').exists()
        assert not (root / 'fixture-invalid-prompt-guard').exists()
        assert not (root / 'fixture-invalid-prompt-watcher').exists()
        timestamp = datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')
        pr = {'number': 1, 'baseRefOid': 'b' * 40, 'state': 'OPEN', 'mergedAt': None, 'updatedAt': timestamp, 'title': 'Fixture', 'url': 'https://github.com/o/r/pull/1',
              'mergeable': 'MERGEABLE', 'headRefName': 'fix', 'headRepositoryOwner': {'login': 'tester'}, 'headRepository': {'name': 'r'},
              'baseRefName': 'main', 'reviewDecision': 'APPROVED', 'headRefOid': HEAD, 'body': 'Fixture', 'files': [{'path': 'fixture.txt'}], 'changedFiles': 1}
        (root / 'fixture.json').write_text(json.dumps({'accepted': False, 'pr': pr}))
        (root / 'remote.json').write_text(json.dumps([{'id': 201, 'user': {'login': 'maintainer', 'id': 2}, 'author_association': 'MEMBER', 'body': 'Fixture requested change', 'created_at': timestamp, 'updated_at': timestamp}]))
        subprocess.run([str(binary), '--data', str(root / 'data'), 'status'], env=env, cwd=root, check=True, capture_output=True, timeout=20)
        with closing(db_connection(root)) as db, db:
            db.execute("insert into kv(k,v) values('hold',?)", (json.dumps({role: True for role in ('scout', 'vet', 'hunter', 'repro', 'fixer', 'ci', 'reviewer', 'submit')}),))
            db.execute('update hs set on_=0')
            db.execute("insert into rp(full,on_,hunt,auto_merge) values('o/r',1,0,0)")
            db.execute("insert into prs(repo,num,st,upd,d) values('o/r',1,'open',?,?)", (timestamp, json.dumps({'seen': True, 'comment_seen_at': 'previous', 'watcher_head': HEAD})))
        before_guard_snapshot = root / 'before-guard-snapshot'
        before_guard_snapshot.mkdir()
        shutil.copytree(root / 'data', before_guard_snapshot / 'data')
        for name in ('fixture.json', 'remote.json', 'gh', 'claude'):
            shutil.copy2(root / name, before_guard_snapshot / name)

        def assert_pending():
            assert pending(root)
            assert query(root, 'select count(*) from cm') == [(0,)]
            assert query(root, 'select count(*) from watcher_outbox') == [(0,)]
            assert query(root, 'select count(*) from watcher_retry') == [(1,)]

        # An UPDATE can report success even when an AFTER trigger clears the
        # reserved ticket. The real caller must fail before either model CLI.
        with closing(db_connection(root)) as db, db:
            db.execute("""create trigger fixture_clear_ticket after update of analysis_ticket on watcher_retry
                        when new.analysis_ticket is not null
                        begin update watcher_retry set analysis_ticket=null
                        where repo=new.repo and num=new.num; end""")
        run_stage(binary, root, env, 'ticket-not-persisted',
                  lambda: pending(root) and event(root, 'processing deferred')
                  and query(root, 'select count(*) from watcher_retry') == [(0,)])
        assert query(root, 'select count(*) from watcher_retry') == [(0,)]
        assert query(root, 'select count(*) from jobs') == [(0,)]
        assert query(root, 'select count(*) from cm') == [(0,)]
        assert query(root, 'select count(*) from watcher_outbox') == [(0,)]
        assert not list(root.glob('ticket-not-persisted-*'))
        assert not list(root.glob('post-*'))
        with closing(db_connection(root)) as db, db:
            db.execute('drop trigger fixture_clear_ticket')
        run_stage(binary, root, env, 'provider-failure', lambda: (root / 'provider-failure-watcher').exists() and event(root, 'processing deferred'))
        assert_pending()
        assert query(root, 'select analysis_ticket from watcher_retry') == [(None,)]
        # A valid JSON body cannot authorize work from a failed/ambiguous CLI run.
        def failed_verdict(stage):
            assert query(root, 'select count(*) from jobs') == [(0,)], f'{stage}: failed verdict admitted a job'
            assert query(root, 'select count(*) from cm') == [(0,)], f'{stage}: failed verdict acknowledged a comment'
            return (root / f'{stage}-watcher').exists() and event(root, 'claude did not complete successfully')

        for stage in ('failed-terminal', 'failed-exit'):
            run_stage(binary, root, env, stage, lambda: failed_verdict(stage))
            assert_pending()
            assert query(root, 'select analysis_ticket from watcher_retry') == [(None,)]
        for stage in ('changed-base', 'wrong-pr'):
            run_stage(binary, root, env, stage, lambda: (root / f'{stage}-watcher').exists()
                      and event(root, 'PR changed during review analysis')
                      and query(root, 'select analysis_ticket from watcher_retry') == [(None,)])
            assert_pending()
            assert query(root, 'select count(*) from jobs') == [(0,)]
            assert not list(root.glob('post-*'))
        # Expired retry window: an existing job must block before either
        # model CLI, preserving the retry counter and durable inbox.
        for kind in ('review', 'rebase', 'mergecheck'):
            stage = f'active-job-{kind}'
            with closing(db_connection(root)) as db, db:
                db.execute("insert into jobs(repo,num,pr,kind,st,title,url,why,d,t0,t1) values('o/r',1,1,?,'approve','Active fixture','url','fixture','{}',1,1)", (kind,))
                db.execute('update watcher_retry set next_attempt_at=0')
            before = query(root, 'select * from watcher_retry')
            assert len(before) == 1
            run_stage(binary, root, env, stage,
                      lambda: event(root, 'review analysis deferred by admission gate'))
            assert_pending()
            assert query(root, 'select * from watcher_retry') == before
            assert query(root, 'select kind,st from jobs') == [(kind, 'approve')]
            assert not list(root.glob(f'{stage}-*'))
            assert not list(root.glob('post-*'))
            with closing(db_connection(root)) as db, db:
                db.execute('delete from jobs')
        # Preserve the original late-admission protection: introduce a job
        # after the ticket is acquired, at the provider boundary.
        run_stage(binary, root, env, 'active-job-during-analysis',
                  lambda: event(root, 'new review deferred until active review finishes')
                  and query(root, 'select analysis_ticket from watcher_retry') == [(None,)])
        assert_pending()
        assert (root / 'active-job-during-analysis-watcher').exists()
        assert query(root, 'select count(*) from jobs') == [(1,)]
        assert not list(root.glob('post-*'))
        with closing(db_connection(root)) as db, db:
            db.execute('delete from jobs')
            db.execute("create trigger fixture_ack_failure before insert on cm begin select raise(abort,'fixture ack failure'); end")
        run_stage(binary, root, env, 'enqueue-failure', lambda: event(root, 'fixture ack failure'))
        assert_pending()
        assert query(root, 'select count(*) from jobs') == [(0,)]
        assert query(root, 'select analysis_ticket from watcher_retry') == [(None,)]
        with closing(db_connection(root)) as db, db:
            db.execute('drop trigger fixture_ack_failure')
        run_stage(binary, root, env, 'recovery', lambda: query(root, 'select state from watcher_inbox') == [('done',)])
        assert query(root, 'select id from cm') == [('o/r:i201',)]
        assert query(root, 'select count(*) from watcher_retry') == [(0,)]
        assert query(root, "select kind, json_extract(d,'$.source_head'), json_extract(d,'$.source_comments') from jobs") == [('review', HEAD, '["i201"]')]
        assert query(root, 'select count(*) from watcher_outbox') == [(0,)]
        assert not list(root.glob('post-*'))
        # Force a fresh inventory after restart, without changing the receipt or acknowledgement.
        with closing(db_connection(root)) as db, db:
            db.execute("delete from kv where k='ws:o/r#1'")
            db.execute("update prs set d=json_set(d,'$.comment_seen_at','previous') where repo='o/r' and num=1")
        run_stage(binary, root, env, 'replay', lambda: bool(query(root, "select v from kv where k='ws:o/r#1'")))
        assert query(root, 'select count(*) from jobs') == [(1,)]
        assert query(root, 'select state from watcher_inbox') == [('done',)]
        assert query(root, 'select count(*) from cm') == [(1,)]
        assert not list(root.glob('replay-*'))
        assert not list(root.glob('post-*'))
        # Only the base changes: HEAD, updatedAt and the completed comment remain
        # unchanged. A failed inventory must not let the old cursor become valid
        # against the newly persisted base on the next process.
        fixture = json.loads((root / 'fixture.json').read_text())
        fixture['pr']['baseRefOid'] = 'c' * 40
        (root / 'fixture.json').write_text(json.dumps(fixture))
        with closing(db_connection(root)) as db, db:
            db.execute("delete from kv where k='ws:o/r#1'")
        run_stage(binary, root, env, 'base-inventory-failure',
                  lambda: (root / 'inventory-base-inventory-failure').exists()
                  and event(root, 'fixture: comment inventory unavailable'))
        assert query(root, "select json_extract(d,'$.watcher_base_sha'), json_extract(d,'$.comment_seen_at') from prs where num=1") == [('c' * 40, None)]
        with closing(db_connection(root)) as db, db:
            db.execute("delete from kv where k='ws:o/r#1'")
        run_stage(binary, root, env, 'base-inventory-recovery',
                  lambda: (root / 'inventory-base-inventory-recovery').exists()
                  and query(root, "select json_extract(d,'$.comment_seen_at') from prs where num=1") == [(timestamp,)])
        assert query(root, 'select count(*) from jobs') == [(1,)]
        assert query(root, 'select count(*) from cm') == [(1,)]
        assert query(root, 'select state from watcher_inbox') == [('done',)]
        assert not list(root.glob('post-*'))


        # The real Steward must not let an ordinary comment authorize a
        # repair or outbound reply even with an actionable provider verdict.
        comments = json.loads((root / 'remote.json').read_text())
        comments.append({'id': 202, 'user': {'login': 'external', 'id': 3},
                         'author_association': 'NONE', 'body': 'Fixture requested change',
                         'created_at': timestamp, 'updated_at': timestamp})
        (root / 'remote.json').write_text(json.dumps(comments))
        with closing(db_connection(root)) as db, db:
            db.execute("update jobs set st='done'")
            db.execute("delete from kv where k='ws:o/r#1'")
            db.execute("update prs set d=json_set(d,'$.comment_seen_at','previous') where repo='o/r' and num=1")
        jobs_before = query(root, 'select * from jobs order by id')
        inbox_before = query(root, 'select * from watcher_inbox order by comment_id')
        # A partial page or duplicate ID must never become an accepted
        # inventory, even when the first page contains no actionable rows.
        for stage, reason in (
                ('comment-page-failure', 'fixture: comment page two unavailable'),
                ('comment-page-duplicate', 'duplicate paginated row ID'),
                ('review-page-failure', 'fixture: review page two unavailable'),
                ('review-page-duplicate', 'duplicate paginated row ID'),
                ('inline-page-failure', 'fixture: inline page two unavailable'),
                ('inline-page-duplicate', 'duplicate paginated row ID')):
            run_stage(binary, root, env, stage, lambda: event(root, reason))
            kind = stage.split('-')[0]
            prefix = f'inventory-{stage}' + (f'-{kind}' if kind != 'comment' else '')
            assert (root / f'{prefix}-page1').exists()
            assert (root / f'{prefix}-page2').exists() == stage.endswith('-duplicate')
            assert query(root, 'select * from watcher_inbox order by comment_id') == inbox_before
            assert query(root, 'select id from cm order by id') == [('o/r:i201',)]
            assert query(root, 'select * from jobs order by id') == jobs_before
            assert query(root, 'select count(*) from watcher_retry') == [(0,)]
            assert query(root, 'select count(*) from watcher_outbox') == [(0,)]
            assert not query(root, "select v from kv where k='ws:o/r#1'")
            assert not (root / f'{stage}-invoked').exists()
            assert not list(root.glob('post-*'))
        run_stage(binary, root, env, 'untrusted-author',
                  lambda: event(root, 'not a maintainer, not applied')
                  and query(root, "select state from watcher_inbox where comment_id='i202'") == [('done',)])
        assert (root / 'inventory-untrusted-author-page1').exists()
        assert (root / 'inventory-untrusted-author-page2').exists()
        for kind in ('review', 'inline'):
            assert (root / f'inventory-untrusted-author-{kind}-page1').exists()
            assert (root / f'inventory-untrusted-author-{kind}-page2').exists()
        assert (root / 'untrusted-author-guard').exists()
        assert (root / 'untrusted-author-watcher').exists()
        assert query(root, 'select id from cm order by id') == [('o/r:i201',), ('o/r:i202',)]
        assert query(root, 'select * from jobs order by id') == jobs_before
        assert query(root, 'select count(*) from watcher_retry') == [(0,)]
        assert query(root, 'select count(*) from watcher_outbox') == [(0,)]
        assert not list(root.glob('post-*'))
        with closing(db_connection(root)) as db, db:
            db.execute("delete from kv where k='ws:o/r#1'")
            db.execute("update prs set d=json_set(d,'$.comment_seen_at','previous') where repo='o/r' and num=1")
        run_stage(binary, root, env, 'untrusted-replay',
                  lambda: bool(query(root, "select v from kv where k='ws:o/r#1'")))
        assert query(root, 'select * from jobs order by id') == jobs_before
        assert query(root, 'select count(*) from cm') == [(2,)]
        assert query(root, 'select count(*) from watcher_outbox') == [(0,)]
        assert not list(root.glob('untrusted-replay-*'))
        assert not list(root.glob('post-*'))
        # A killed provider leaves its durable usage reservation unresolved, so
        # run this independent restart check from the initial database snapshot.
        before_guard_root = root / 'before-guard-isolated'
        before_guard_root.mkdir()
        shutil.copytree(before_guard_snapshot / 'data', before_guard_root / 'data')
        for name in ('fixture.json', 'remote.json', 'gh', 'claude'):
            shutil.copy2(before_guard_snapshot / name, before_guard_root / name)
        (before_guard_root / 'home').mkdir()
        (before_guard_root / 'stage').write_text('init')
        before_guard_env = dict(env)
        before_guard_env.update({
            'WATCHER_FIXTURE': str(before_guard_root),
            'HOME': str(before_guard_root / 'home'),
            'APOLLO_OFFICE_GH': str(before_guard_root / 'gh'),
            'APOLLO_OFFICE_CLAUDE': str(before_guard_root / 'claude'),
        })
        run_stage(binary, before_guard_root, before_guard_env, 'before-guard',
                  lambda: pending(before_guard_root) and (before_guard_root / 'before-guard-guard').exists())
        assert pending(before_guard_root)
        interrupted_usage = query(before_guard_root, "select w,md,state,usage_complete from cost")
        assert len(interrupted_usage) == 1 and interrupted_usage[0][2:] == ('reserved', 0), interrupted_usage
        assert query(before_guard_root, 'select count(*) from cm') == [(0,)]
        assert query(before_guard_root, 'select count(*) from watcher_outbox') == [(0,)]
        interrupted = query(before_guard_root, 'select analysis_ticket,next_attempt_at from watcher_retry')
        assert interrupted[0][0] and interrupted[0][1] > int(time.time() * 1000)
        # Restart without advancing the deadline: recovery clears ownership but
        # cannot launch the provider early. A read-only status command must not
        # perform startup recovery.
        subprocess.run([str(binary), '--data', str(before_guard_root / 'data'), 'status'],
                       env=before_guard_env, cwd=before_guard_root, check=True,
                       capture_output=True, timeout=20)
        assert query(before_guard_root, 'select analysis_ticket,next_attempt_at from watcher_retry') == interrupted
        (before_guard_root / 'stage').write_text('restart-wait')
        with running(binary, before_guard_root, before_guard_env) as process:
            deadline = time.monotonic() + 45
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    raise AssertionError('Process exited during retry recovery')
                if query(before_guard_root, 'select analysis_ticket,next_attempt_at from watcher_retry') == [(None, interrupted[0][1])]:
                    break
                time.sleep(0.1)
            else:
                raise AssertionError('Interrupted analysis ticket was not recovered')
        assert not list(before_guard_root.glob('restart-wait-*'))
        recovered_usage = query(before_guard_root, "select w,md,state,usage_complete from cost")
        assert recovered_usage == interrupted_usage, recovered_usage
        print('F02 inbox restart checkpoint: recovered-analysis-ticket', flush=True)


if __name__ == '__main__':
    if len(sys.argv) > 1 and sys.argv[1] == '--fake-gh':
        raise SystemExit(github())
    if len(sys.argv) > 1 and sys.argv[1] == '--fake-provider':
        raise SystemExit(provider())
    isolated_network()
    if len(sys.argv) != 2:
        raise SystemExit('usage: watcher_inbox_acceptance.py /path/to/apollo-office')
    scenario(Path(sys.argv[1]).resolve(strict=True))
