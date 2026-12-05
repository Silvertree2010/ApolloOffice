"""Steward protected/local merge: late gates, lost responses and receipt recovery."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import uuid

from steward_process_acceptance import BASE, HEAD, fake_gh, read_value, wait_for
from watcher_process_acceptance import (
    acceptance_directory,
    db_connection,
    isolated_network,
    running,
)

TRACKED_REBASE_VIEW_FIELDS = (
    "number,state,mergeable,title,url,isDraft,headRefOid,baseRefOid,baseRefName,"
    "updatedAt,headRepositoryOwner,headRepository,headRefName"
)


def revoke_fixture_merge_policy(root, record):
    """Publish the gate marker only after the revocation is durable."""
    with closing(db_connection(root)) as db, db:
        db.execute("begin immediate")
        policy = db.execute(
            "select auto_merge,merge_activation from rp where full='o/r'"
        ).fetchone()
        if policy is None or policy[0] not in (0, 1):
            raise AssertionError("fixture merge policy unavailable")
        if policy[0] == 1:
            changed = db.execute(
                "update rp set auto_merge=0 where full='o/r' and auto_merge=1"
            ).rowcount
            after = db.execute(
                "select auto_merge,merge_activation from rp where full='o/r'"
            ).fetchone()
            if changed != 1 or after is None or after[0] != 0 or after[1] == policy[1]:
                raise AssertionError("fixture failed to revoke an active merge policy")
        # A concurrent reader may have committed the same revocation already.
        # The database, not the marker, is the one-time source of truth.
    record("final-identity-gate")


def github():
    root = Path(os.environ["STEWARD_FIXTURE"])
    args = sys.argv[2:]
    stage = (root / "stage").read_text()
    fixture = json.loads((root / "fixture.json").read_text())

    def record(kind):
        (root / f"{stage}-{kind}-{uuid.uuid4().hex}").touch()

    def out(value):
        print(json.dumps(value))
        return 0

    mutation_methods = {"POST", "PUT", "PATCH", "DELETE"}
    requested_methods = {
        args[index + 1].upper()
        for index, value in enumerate(args[:-1])
        if value in ("-X", "--method")
    }
    requested_methods.update(
        value.split("=", 1)[1].upper()
        for value in args
        if value.startswith("--method=")
    )
    if "GET" not in requested_methods and "api" in args and any(
        value in ("-f", "--field", "-F", "--raw-field") for value in args
    ):
        requested_methods.add("POST")
    if args[:2] in (["pr", "review"], ["pr", "comment"], ["issue", "close"],
                    ["issue", "reopen"], ["issue", "comment"]):
        requested_methods.add("POST")
    if fixture.get("reject_mutations") and requested_methods & mutation_methods:
        record("mutation")
        record("unexpected-mutation")
        return 98

    if any(arg.endswith(("/merge", "/update-branch")) for arg in args):
        record("mutation")
        expected = ["api", "-X", "PUT", "repos/o/r/pulls/1/merge",
                    "-f", "merge_method=squash", "-f", f"sha={HEAD}"]
        if (stage not in ("positive", "lost-response", "receipt-failure", "not-applied")
                or args != expected or (root / "merged").exists()):
            record("unexpected-mutation")
            return 98
        reservation = read_value(root, "steward:merge_attempt:o/r#1")
        if not reservation or reservation["head"] != HEAD or reservation["base_sha"] != BASE:
            record("unexpected-mutation")
            return 98
        if fixture.get("parallel_candidate") or fixture.get("common_cause_group"):
            report = read_value(root, "steward:o/r") or {}
            plan = report.get("change_plan", {})
            if fixture.get("common_cause_group"):
                groups = plan.get("suggested_groups", [])
                if (not groups or groups[0].get("pull_requests") != [1, 2]
                        or groups[0].get("semantic_common_cause") != "cause_statement_match_candidate"
                        or groups[0].get("execution_revalidation", {}).get("status") != "verified"
                        or groups[0].get("observed_identities", [{}])[0].get("head_sha") != HEAD
                        or groups[0].get("observed_identities", [{}])[0].get("base_sha") != BASE
                        or groups[0].get("observed_identities", [{}])[0].get("base") != "main"
                        or groups[0].get("observed_identities", [{}])[0].get("updated_at") != fixture["detail"]["updatedAt"]
                        or groups[0].get("execution_revalidation", {}).get("checked_identities") != groups[0].get("observed_identities")
                        or groups[0].get("issues_auto_closed") is not False
                        or groups[0].get("execution_authorized") is not False
                        or report.get("summary", {}).get("plan_blocked_prs") != 0
                        or "A missing workspace scope lets another tenant write credentials." in json.dumps(report)):
                    record("unexpected-mutation")
                    return 98
            else:
                candidates = plan.get("parallel_candidates", [])
                if (not candidates
                        or candidates[0].get("base_revalidation", {}).get("status") != "verified"
                        or report.get("summary", {}).get("plan_blocked_prs") != 0):
                    record("unexpected-mutation")
                    return 98
        if stage == "not-applied":
            print("fixture: request outcome unknown; PR remains open", file=sys.stderr)
            return 1
        (root / "merged").touch()
        if stage == "lost-response":
            print("fixture: response lost after merge", file=sys.stderr)
            return 1
        return out({"merged": True, "sha": "e" * 40})
    if (args == ["api", "repos/o/r/pulls/1"] and stage == "not-applied"
            and list(root.glob(f"{stage}-mutation-*"))):
        record("open-observation")
        return out(fixture["rest"])
    if args == ["api", "repos/o/r/pulls/1"] and (root / "merged").exists():
        if stage == "lost-response" and not (root / "allow-reconciliation").exists():
            record("reconciliation-unavailable")
            print("fixture: confirmation unavailable before restart", file=sys.stderr)
            return 1
        return out(dict(fixture["rest"], state="closed", merged=True,
                        merge_commit_sha="e" * 40, merged_at="2026-01-01T00:00:00Z"))
    # Exercise the final REST read, after the independent check/review/branch
    # gates, not the initial discovery or the earlier inventory comparison.
    if args == ["api", "repos/o/r/pulls/1"] and stage in (
            "late-head", "late-base", "late-revocation"):
        record("detail")
        detail = fixture["rest"]
        # Other readers may fetch PR detail before the Steward final gate.
        # A global odd/even call count is not evidence that the final checks ran.
        final_reads = all(
            len(list(root.glob(f"{stage}-{kind}-*"))) >= 2
            for kind in ("files", "checks", "reviews", "threads", "branch",
                         "protection", "commit")
        )
        if final_reads:
            if stage == "late-head":
                detail["head"]["sha"] = "f" * 40
            elif stage == "late-base":
                detail["base"]["sha"] = "d" * 40
            else:
                revoke_fixture_merge_policy(root, record)
                return out(detail)
            record("final-identity-gate")
        return out(detail)
    if len(args) == 2 and args[0] == "api" and args[1].startswith("repos/o/r/pulls?state=open&") and (root / "merged").exists():
        return out([])
    recovery_fixture = fixture.get("auto_recovery_fixture")
    if args == ["api", "repos/o/r/issues/10003"] and recovery_fixture:
        record("recovery-issue")
        if (root / "plan-base-tip-advanced").exists():
            record("recovery-issue-after-plan-tip")
        return out({"number": 10003, "state": "open"})
    if (args == ["api", "repos/o/r/issues/10004"]
            and fixture.get("drop_recovery_case") in ("related-pr-race", "inventory-failure")):
        # This sentinel request can only happen after scan_with consumed the
        # preceding inventory response and advanced to the next dropped job.
        if fixture["drop_recovery_case"] == "related-pr-race":
            prior_responses = len(list(root.glob(
                f"{stage}-recovery-post-issue-inventory-response-*"
            )))
            if prior_responses < 2:
                record("recovery-followup-before-inventory")
                return 97
        elif not list(root.glob(
            f"{stage}-recovery-post-issue-inventory-failed-*"
        )):
            record("recovery-followup-before-inventory")
            return 97
        record("recovery-followup-issue")
        return out({"number": 10004, "state": "closed"})
    if args == ["api", "repos/o/r/commits/HEAD", "--jq", "{s: .sha}"] and recovery_fixture:
        record("recovery-head")
        return out({"s": HEAD})
    if (args[:2] == ["api", "--paginate"] and len(args) == 5
            and args[-1].startswith("repos/o/r/pulls?state=open&")
            and fixture.get("drop_recovery_case")):
        if list(root.glob(f"{stage}-recovery-issue-*")):
            record("recovery-post-issue-inventory")
            case = fixture["drop_recovery_case"]
            if case == "inventory-failure":
                record("recovery-post-issue-inventory-failed")
                print("fixture: complete PR inventory unavailable", file=sys.stderr)
                return 1
            rows = [fixture["rest"]]
            if case == "related-pr-race":
                rows.append({
                    "number": 3,
                    "state": "open",
                    "title": "PR created during issue lookup",
                    "body": "Fixes #10003",
                })
            result = out(rows)
            record("recovery-post-issue-inventory-response")
            return result
        record("recovery-initial-summary-inventory")
        result = out([fixture["rest"]])
        record("recovery-initial-summary-inventory-complete")
        return result
    if (len(args) == 2 and args[0] == "api"
            and args[1].startswith("repos/o/r/pulls?state=open&")
            and fixture.get("drop_recovery_case")):
        record("recovery-initial-snapshot")
        return out([fixture["rest"]])
    if (len(args) == 2 and args[0] == "api"
            and args[1].startswith("repos/o/r/pulls?state=open&")
            and (fixture.get("parallel_candidate") or fixture.get("common_cause_group"))):
        previous = len(list(root.glob(f"{stage}-parallel-inventory-*")))
        record("parallel-inventory")
        rows = [fixture["rest"], fixture["peer_rest"]]
        identity_drift = fixture.get("plan_identity_drift")
        if identity_drift and list(root.glob(f"{stage}-branch-*")):
            changed_peer = json.loads(json.dumps(fixture["peer_rest"]))
            field = identity_drift["field"]
            if field == "head_sha":
                changed_peer["head"]["sha"] = "e" * 40
            elif field == "base_sha":
                changed_peer["base"]["sha"] = "c" * 40
            elif field == "base_ref":
                changed_peer["base"]["ref"] = "release"
            elif field == "updated_at":
                changed_peer["updated_at"] = "2026-12-03T00:00:01Z"
            else:
                raise AssertionError(f"unknown plan identity field: {field}")
            rows[1] = changed_peer
            record("plan-identity-drift")
        if fixture.get("drift_during_revalidation") and previous >= 2:
            changed_peer = dict(fixture["peer_rest"])
            changed_base = dict(changed_peer["base"])
            changed_base["ref"] = "release"
            changed_peer["base"] = changed_base
            changed_peer["updated_at"] = "2026-12-03T00:00:01Z"
            rows[1] = changed_peer
        if fixture.get("new_pr_during_revalidation") and previous >= 2:
            rows.append(fixture["new_pr_rest"])
        return out(rows)
    if (args == ["pr", "view", "1", "-R", "o/r", "--json", TRACKED_REBASE_VIEW_FIELDS]
            and fixture.get("tracked_rebase_route")):
        record("tracked-rebase-route-detail")
        return out(fixture["tracked_rebase_detail"])
    if args[:4] == ["pr", "list", "-R", "o/r"] and fixture.get("parallel_candidate"):
        return out([fixture["detail"], fixture["peer_detail"]])
    if args == ["api", f"repos/o/r/git/commits/{HEAD}"]:
        previous = len(list(root.glob(f"{stage}-commit-*")))
        record("commit")
        commit = {"sha": HEAD, "tree": {"sha": "1" * 40}}
        if stage in ("local-late-tree-proof", "local-late-review-proof", "local-late-epoch"):
            # First read restores the valid fixture proof; second read occurs
            # after the initial local proof check. Change only local evidence,
            # not the remote commit/tree, so the final local gate must reject.
            with closing(db_connection(root)) as db, db:
                proof = json.loads((root / "local-proof.json").read_text())
                if previous % 2 == 1:
                    if stage == "local-late-tree-proof":
                        proof["ci_tree"] = "2" * 40
                    elif stage == "local-late-review-proof":
                        proof["last_review"]["model"] = proof["author"]
                    else:
                        proof["merge_activation"] = "f" * 32
                changed = db.execute(
                    "update jobs set d=? where repo='o/r' and pr=1 and kind='mergecheck' and st='done'",
                    (json.dumps(proof),)
                ).rowcount
                assert changed == 1
            if previous % 2 == 1:
                record("local-proof-invalidated")
        if previous % 2 == 1:
            if stage == "late-tree-drift":
                commit["tree"]["sha"] = "2" * 40
            elif stage == "late-tree-wrong-head":
                commit["sha"] = "f" * 40
            elif stage == "late-tree-missing":
                del commit["tree"]
        return out(commit)
    if args == ["api", "repos/o/r/branches/main"]:
        previous = len(list(root.glob(f"{stage}-branch-*")))
        record("branch")
        if fixture.get("plan_branch_unavailable"):
            print("fixture: base branch lookup unavailable", file=sys.stderr)
            return 1
        base_sha = "d" * 40 if fixture.get("stale_plan_base", False) else BASE
        late_branch_change = (
            fixture.get("plan_branch_late_drift")
            or fixture.get("plan_branch_final_unavailable")
        )
        advance_after_response = False
        advanced = root / "plan-base-tip-advanced"
        inventory_reads = len(list(root.glob(f"{stage}-parallel-inventory-*")))
        if late_branch_change and previous >= 1:
            if advanced.exists():
                if fixture.get("plan_branch_final_unavailable"):
                    print("fixture: final base branch lookup unavailable", file=sys.stderr)
                    return 1
                base_sha = "d" * 40
            elif inventory_reads >= 6:
                # The second-pass lookup sees the old tip; advance immediately
                # after serializing its response so only a refetch can catch it.
                base_sha = BASE
                advance_after_response = True
        branch = {"name": "main", "protected": not fixture.get("local_mode", False), "commit": {"sha": base_sha}}
        if fixture.get("plan_branch_malformed"):
            branch["commit"]["sha"] = "not-a-sha"
        if previous % 2 == 1:
            if stage == "late-protection-removed":
                branch["protected"] = False
            elif stage == "late-protection-missing":
                del branch["protected"]
        result = out(branch)
        if advance_after_response:
            advanced.touch()
        return result
    if args == ["api", "repos/o/r/branches/main/protection"]:
        previous = len(list(root.glob(f"{stage}-protection-*")))
        record("protection")
        contexts = ["test-suite"]
        if stage == "late-protection-rules" and previous % 2 == 1:
            contexts.append("new-required-test")
        return out({"required_status_checks": {"contexts": contexts}})
    if args == ["api", "repos/o/r/pulls/1/files?per_page=100"]:
        previous = len(list(root.glob(f"{stage}-files-*")))
        record("files")
        file = {"filename": "src/fixture.rs", "status": "modified"}
        if stage == "missing-file-status":
            del file["status"]
        elif stage == "late-file-drift" and previous % 2 == 1:
            file["filename"] = "src/other.rs"
        return out([file])
    if args[:2] == ["api", "--paginate"]:
        endpoint = args[-1]
        if endpoint == f"repos/o/r/commits/{HEAD}/check-runs?per_page=100":
            previous = list(root.glob(f"{stage}-checks-*"))
            record("checks")
            failed = stage == "late-ci" and bool(previous)
            if fixture.get("local_mode"):
                return out({"total_count": 0, "check_runs": []})
            return out({"total_count": 1, "check_runs": [{"id": 101, "name": "test-suite",
                        "status": "completed", "conclusion": "failure" if failed else "success",
                        "head_sha": HEAD, "app": {"slug": "github-actions"}}]})
        if endpoint == f"repos/o/r/commits/{HEAD}/status?per_page=100":
            return out({"sha": HEAD, "state": "success", "total_count": 0, "statuses": []})
        if endpoint == "repos/o/r/pulls/1/reviews?per_page=100":
            previous = list(root.glob(f"{stage}-reviews-*"))
            record("reviews")
            if fixture.get("local_mode"):
                return out([])
            review = {"id": 201, "state": "APPROVED", "commit_id": HEAD,
                      "user": {"login": "maintainer", "type": "User"}}
            if stage == "late-review" and previous:
                review["state"] = "CHANGES_REQUESTED"
            return out([review])
    if args[:2] == ["api", "graphql"] and any("reviewThreads" in arg for arg in args):
        previous = len(list(root.glob(f"{stage}-threads-*")))
        record("threads")
        threads = {"totalCount": 0, "nodes": [],
                   "pageInfo": {"hasNextPage": False, "endCursor": None}}
        if previous % 2 == 1:
            if stage == "late-unresolved-thread":
                threads.update(totalCount=1, nodes=[{"id": "T1", "isResolved": False}])
            elif stage == "late-incomplete-threads":
                threads["totalCount"] = 1
        return out({"data": {"repository": {"pullRequest": {"reviewThreads": threads}}}})
    return fake_gh()


def block_provider_dispatch(root, env):
    for role in ("CLAUDE", "CODEX", "OPENCODE"):
        dispatch_marker = root / f"{role.lower()}-dispatch"
        provider = root / f"fake-{role.lower()}"
        source = [f"#!{sys.executable}", "import sys", "from pathlib import Path"]
        if role == "CODEX":
            # The daemon also runs this read-only quota command in the background.
            source.extend(
                [
                    "if sys.argv[1:] == ['app-server']:",
                    "    raise SystemExit(99)",
                ]
            )
        source.extend(
            [
                f"Path({str(dispatch_marker)!r}).touch()",
                "raise SystemExit(1)",
            ]
        )
        provider.write_text("\n".join(source) + "\n")
        provider.chmod(0o700)
        env[f"APOLLO_OFFICE_{role}"] = str(provider)


def assert_no_provider_dispatch(root, stage, context, env):
    unguarded_roles = [
        role for role in ("claude", "codex", "opencode")
        if env.get(f"APOLLO_OFFICE_{role.upper()}") != str(root / f"fake-{role}")
        or not (root / f"fake-{role}").is_file()
    ]
    assert not unguarded_roles, (
        f"{stage}: provider dispatch sentinels are not installed; "
        f"roles={unguarded_roles}, context={context}"
    )
    dispatched_roles = [
        role for role in ("claude", "codex", "opencode")
        if (root / f"{role}-dispatch").exists()
    ]
    assert not dispatched_roles, (
        f"{stage}: unexpected provider dispatch; roles={dispatched_roles}, "
        f"context={context}"
    )


def scenario(source_binary, lost=False, revoke=False, failure=None, negative_group=None,
             parallel_candidate=False, stale_plan_base=False,
             drift_during_revalidation=False, plan_branch_late_drift=False,
             plan_branch_final_unavailable=False,
             common_cause_group=False,
             new_pr_during_revalidation=False, plan_branch_unavailable=False,
             plan_branch_malformed=False, tracked_rebase_route=False,
             plan_identity_drift=None, drop_recovery_case=None,
             cause_heading_alias=False, cause_plan_only=False):
    with acceptance_directory(prefix="apollo-final-merge-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        (root / "home").mkdir()
        gh = root / "gh"
        gh.write_text(f"#!{sys.executable}\nimport runpy,sys\nsys.path.insert(0, {str(Path(__file__).resolve().parent)!r})\nsys.argv.insert(1, '--fake-gh')\nrunpy.run_path({str(Path(__file__).resolve())!r}, run_name='__main__')\n")
        gh.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(root / "home"), "STEWARD_FIXTURE": str(root),
               "APOLLO_OFFICE_GH": str(gh), "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_CLAUDE": "/bin/false", "APOLLO_OFFICE_CODEX": "/bin/false",
               "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        timestamp = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        rest = {"number": 1, "state": "open", "draft": False, "updated_at": timestamp,
                "head": {"sha": HEAD, "ref": "fix", "repo": {"full_name": "o/r"}},
                "base": {"sha": BASE, "ref": "main", "repo": {"full_name": "o/r"}},
                "user": {"login": "tester"}, "mergeable": True, "mergeable_state": "clean",
                "changed_files": 1}
        detail = {"number": 1, "title": "Fixture", "body": "", "url": "https://github.com/o/r/pull/1",
                  "isDraft": False, "headRefOid": HEAD, "baseRefName": "main", "baseRefOid": BASE,
                  "createdAt": timestamp, "updatedAt": timestamp, "mergeStateStatus": "CLEAN",
                  "reviewDecision": "APPROVED", "statusCheckRollup": [{"name": "test-suite", "conclusion": "SUCCESS"}],
                  "files": [{"path": "src/fixture.rs"}]}
        local_mode = negative_group == "local"
        if local_mode:
            detail["statusCheckRollup"] = []
            detail["reviewDecision"] = "REVIEW_REQUIRED"
        fixture = {"rest": rest, "detail": detail, "local_mode": local_mode}
        if parallel_candidate or common_cause_group:
            detail["body"] = "Fixes #10001"
            if tracked_rebase_route:
                detail["mergeStateStatus"] = "DIRTY"
            if common_cause_group:
                detail["body"] = (
                    "Fixes #10001\n\n## Cause\n"
                    "A missing workspace scope lets another tenant write credentials.\n\n"
                    "## Fix\nReject writes outside the workspace."
                )
            peer_sha = "d" * 40
            peer_rest = {
                "number": 2, "state": "open", "draft": False, "updated_at": timestamp,
                "head": {"sha": peer_sha, "ref": "peer", "repo": {"full_name": "o/r"}},
                "base": {"sha": BASE, "ref": "main", "repo": {"full_name": "o/r"}},
                "user": {"login": "another-author"}, "mergeable": False,
                "mergeable_state": "blocked", "changed_files": 1,
            }
            peer_detail = {
                "number": 2, "title": "Independent fixture", "body": "Closes #10002",
                "url": "https://github.com/o/r/pull/2", "isDraft": False,
                "headRefOid": peer_sha, "baseRefName": "main", "baseRefOid": BASE,
                "createdAt": timestamp, "updatedAt": timestamp, "mergeStateStatus": "BLOCKED",
                "reviewDecision": "REVIEW_REQUIRED", "statusCheckRollup": [],
                "files": [{"path": "src/peer.rs"}],
            }
            if common_cause_group:
                cause_heading = "Root Cause" if cause_heading_alias else "Cause"
                peer_detail["body"] = (
                    f"Closes #10002\n\n## {cause_heading}\n"
                    "A MISSING workspace scope lets another tenant write\ncredentials.\n\n"
                    "## Fix\nReject writes outside the workspace."
                )
                peer_detail["reviewDecision"] = "APPROVED"
                peer_detail["statusCheckRollup"] = [
                    {"name": "test-suite", "conclusion": "SUCCESS"}
                ]
                peer_detail["mergeStateStatus"] = "CLEAN"
            fixture.update(parallel_candidate=True, common_cause_group=common_cause_group,
                           stale_plan_base=stale_plan_base,
                           drift_during_revalidation=drift_during_revalidation,
                           plan_branch_late_drift=plan_branch_late_drift,
                           plan_branch_final_unavailable=plan_branch_final_unavailable,
                           plan_branch_unavailable=plan_branch_unavailable,
                           plan_branch_malformed=plan_branch_malformed,
                           peer_rest=peer_rest, peer_detail=peer_detail)
            if common_cause_group and stale_plan_base:
                fixture["stale_common_cause_base"] = True
            if plan_identity_drift:
                fixture["plan_identity_drift"] = plan_identity_drift
            if tracked_rebase_route:
                fixture["tracked_rebase_route"] = True
                fixture["tracked_rebase_detail"] = {
                    "number": 1,
                    "state": "OPEN",
                    "mergeable": "CONFLICTING",
                    "headRefOid": HEAD,
                    "baseRefOid": BASE,
                    "baseRefName": "main",
                    "updatedAt": timestamp,
                    "isDraft": False,
                    "headRepositoryOwner": {"login": "tester"},
                    "headRepository": {"name": "r"},
                    "headRefName": "fix",
                    "title": "Fixture conflict",
                    "url": "https://github.com/o/r/pull/1",
                }
            if new_pr_during_revalidation:
                fixture["new_pr_during_revalidation"] = True
                fixture["new_pr_rest"] = {
                    "number": 3, "state": "open", "draft": False,
                    "updated_at": timestamp,
                    "head": {"sha": "e" * 40, "ref": "new-change",
                             "repo": {"full_name": "o/r"}},
                    "base": {"sha": BASE, "ref": "main",
                             "repo": {"full_name": "o/r"}},
                    "user": {"login": "third-author"}, "mergeable": False,
                    "mergeable_state": "blocked", "changed_files": 1,
                }
        if drop_recovery_case:
            fixture["drop_recovery_case"] = drop_recovery_case
            rest.update(title="Unrelated fixture PR", body="")
            fixture["reject_mutations"] = True
        if cause_plan_only:
            if not common_cause_group or not cause_heading_alias:
                raise AssertionError("cause plan-only acceptance requires the Root Cause alias")
            fixture["reject_mutations"] = True
            block_provider_dispatch(root, env)
        if (plan_identity_drift or fixture.get("stale_common_cause_base")
                or stale_plan_base or drift_during_revalidation
                or plan_branch_late_drift or plan_branch_final_unavailable
                or new_pr_during_revalidation
                or plan_branch_unavailable or plan_branch_malformed
                or drop_recovery_case):
            fixture["reject_mutations"] = True
            block_provider_dispatch(root, env)
        seed_auto_recovery = bool(
            plan_identity_drift or fixture.get("stale_common_cause_base")
            or (common_cause_group and (
                plan_branch_late_drift or plan_branch_final_unavailable
            ))
            or drop_recovery_case
        )
        if seed_auto_recovery:
            fixture["auto_recovery_fixture"] = True
        (root / "fixture.json").write_text(json.dumps(fixture))
        (root / "stage").write_text("init")
        subprocess.run([str(binary), "--data", str(root / "data"), "status"],
                       env=env, cwd=root, check=True, capture_output=True, timeout=20)
        with closing(db_connection(root)) as db, db:
            roles = ("scout", "guard", "vet", "hunter", "repro", "fixer", "ci", "reviewer", "submit")
            holds = dict.fromkeys(roles, True)
            # Keep providers idle, but explicitly allow the synchronous
            # Steward conflict route exercised by this fixture.
            holds["watcher"] = False
            db.execute("insert into kv(k,v) values('hold',?)", (json.dumps(holds),))
            db.execute("update hs set on_=0")
            db.execute(
                "insert into rp(full,on_,hunt,iss,auto_merge,local_merge) "
                "values('o/r',1,0,0,?,0)",
                (int(not cause_plan_only),),
            )
            db.execute("insert into prs(repo,num,st,upd,d) values('o/r',1,'open',?,?)", (timestamp, "{}"))
            if tracked_rebase_route:
                tracked_snapshot = {
                    "watcher_head": HEAD,
                    "watcher_base_sha": BASE,
                    "default_branch": "main",
                    "base": "main",
                    "test_cmd": "fixture-test",
                    "seen": True,
                    "comment_seen_at": timestamp,
                }
                db.execute("update prs set d=? where repo='o/r' and num=1",
                           (json.dumps(tracked_snapshot),))
            if seed_auto_recovery:
                db.execute("update rp set ci='fixture-ci',auto_recover_drops=1 where full='o/r'")
                recovery_now = int(datetime.now(timezone.utc).timestamp() * 1000)
                db.execute(
                    "insert into jobs(repo,num,kind,st,title,url,why,d,prio,t0,t1) "
                    "values('o/r',10003,'fix','drop','Recovery fixture','url',"
                    "'machine kept failing: timed out','{}',0,?,?)",
                    (recovery_now, recovery_now - 6 * 60 * 1000),
                )
                if drop_recovery_case in ("related-pr-race", "inventory-failure"):
                    db.execute(
                        "insert into jobs(repo,num,kind,st,title,url,why,d,prio,t0,t1) "
                        "values('o/r',10004,'fix','drop','Sentinel recovery fixture','url',"
                        "'machine kept failing: timed out','{}',0,?,?)",
                        (recovery_now, recovery_now - 6 * 60 * 1000 - 1000),
                    )
            if local_mode:
                # Explicit fixture opt-in only, not a production policy change.
                db.execute("update rp set local_merge=1,ci='fixture-ci' where full='o/r'")
                activation = db.execute("select merge_activation from rp where full='o/r'").fetchone()[0]
                proof = {"base": BASE, "published_sha": HEAD, "ci_tree": "1" * 40,
                         "publish_tree": "1" * 40, "author": "fixture:author",
                         "merge_activation": activation,
                         "ci_evidence": {"exit": 0, "command": "fixture-ci", "candidate": HEAD},
                         "ci_verified_at": 200,
                         "last_review": {"model": "fixture:independent", "t": 201, "verdict": {"ok": True}}}
                (root / "local-proof.json").write_text(json.dumps(proof))
                db.execute("insert into jobs(repo,num,pr,kind,st,title,url,why,d,t0,t1) "
                           "values('o/r',1,1,'mergecheck','done','Fixture','url','fixture',?,1,1)",
                           (json.dumps(proof),))

        if drop_recovery_case:
            stage = f"drop-recovery-{drop_recovery_case}"
            (root / "stage").write_text(stage)
            # fake-gh records before process exit. Negative cases also wait
            # for a later sentinel GET, proving the scan consumed this reply.
            def post_issue_inventory_responses():
                return len(list(root.glob(
                    f"{stage}-recovery-post-issue-inventory-response-*"
                )))

            def recovery_scenario_observed():
                if drop_recovery_case == "related-pr-race":
                    return (
                        post_issue_inventory_responses() >= 2
                        and bool(list(root.glob(
                            f"{stage}-recovery-followup-issue-*"
                        )))
                    )
                if drop_recovery_case == "inventory-failure":
                    return (
                        bool(list(root.glob(
                            f"{stage}-recovery-post-issue-inventory-failed-*"
                        )))
                        and bool(list(root.glob(
                            f"{stage}-recovery-followup-issue-*"
                        )))
                    )
                with closing(db_connection(root)) as db:
                    job = db.execute(
                        "select st,d from jobs where repo='o/r' and num=10003"
                    ).fetchone()
                return (
                    job is not None
                    and job[0] == "ready"
                    and json.loads(job[1]).get("recovery_attempts") == 1
                    and post_issue_inventory_responses() >= 2
                )

            with running(binary, root, env) as process:
                wait_for(root, process, recovery_scenario_observed,
                         f"automatic drop recovery {drop_recovery_case}")

            assert list(root.glob(f"{stage}-recovery-initial-snapshot-*"))
            assert list(root.glob(f"{stage}-recovery-issue-*"))
            if drop_recovery_case in ("related-pr-race", "inventory-failure"):
                assert len(list(root.glob(
                    f"{stage}-recovery-followup-issue-*"
                ))) >= 1
                assert not list(root.glob(
                    f"{stage}-recovery-followup-before-inventory-*"
                ))
            assert post_issue_inventory_responses() >= 2 or drop_recovery_case == "inventory-failure"
            assert not list(root.glob(f"{stage}-recovery-head-*"))
            assert not list(root.glob(f"{stage}-mutation-*"))
            assert not list(root.glob(f"{stage}-unexpected-mutation-*"))
            for role in ("claude", "codex", "opencode"):
                assert not (root / f"{role}-dispatch").exists()
            with closing(db_connection(root)) as db:
                job = db.execute(
                    "select num,st,d from jobs where repo='o/r' and num=10003"
                ).fetchone()
                jobs = db.execute(
                    "select num,st,d from jobs order by id"
                ).fetchall()
                assert db.execute(
                    "select count(*) from kv where k glob 'steward:merge_attempt:*' "
                    "or k glob 'steward:update:*'"
                ).fetchone() == (0,)
                assert db.execute(
                    "select count(*) from cost where state in ('reserved','uncertain')"
                ).fetchone() == (0,)
                assert db.execute(
                    "select count(*) from tok where tin<>0 or tout<>0"
                ).fetchone() == (0,)
                if drop_recovery_case == "stable-control":
                    assert len(jobs) == 1
                    assert job[0:2] == (10003, "ready")
                    data = json.loads(job[2])
                    assert data["recovery_attempts"] == 1
                    assert len(data["drop_history"]) == 1
                else:
                    assert job == (10003, "drop", "{}")
                    assert jobs == [
                        (10003, "drop", "{}"),
                        (10004, "drop", "{}"),
                    ]
            if drop_recovery_case == "related-pr-race":
                assert len(list(root.glob(
                    f"{stage}-recovery-post-issue-inventory-response-*"
                ))) >= 2
                print(
                    "F10: related PR appearing after issue GET prevented automatic requeue, reservation and dispatch",
                    flush=True,
                )
            elif drop_recovery_case == "inventory-failure":
                assert len(list(root.glob(
                    f"{stage}-recovery-post-issue-inventory-failed-*"
                ))) >= 1
                assert not list(root.glob(
                    f"{stage}-recovery-post-issue-inventory-response-*"
                ))
                print(
                    "F10: unavailable post-issue PR inventory failed closed before automatic requeue",
                    flush=True,
                )
            else:
                assert len(list(root.glob(
                    f"{stage}-recovery-post-issue-inventory-response-*"
                ))) >= 2
                print(
                    "F10: stable complete PR inventory allowed automatic drop recovery",
                    flush=True,
                )
            return

        if cause_plan_only:
            stage = "cause-alias-plan-only"
            (root / "stage").write_text(stage)

            def cause_group_revalidated():
                report = read_value(root, "steward:o/r") or {}
                groups = report.get("change_plan", {}).get("suggested_groups", [])
                return (
                    len(groups) == 1
                    and groups[0].get("pull_requests") == [1, 2]
                    and groups[0].get("semantic_common_cause")
                    == "cause_statement_match_candidate"
                    and groups[0].get("execution_revalidation", {}).get("status")
                    == "verified"
                    and report.get("summary", {}).get("plan_blocked_prs") == 0
                    and len(list(root.glob(f"{stage}-parallel-inventory-*"))) >= 4
                    and len(list(root.glob(f"{stage}-branch-*"))) >= 2
                )

            with running(binary, root, env) as process:
                wait_for(root, process, cause_group_revalidated,
                         "read-only common-cause alias plan")
                report = read_value(root, "steward:o/r")
                group = report["change_plan"]["suggested_groups"][0]
                identities = group["observed_identities"]
                evidence = group["common_cause_evidence"]
                assert group["suggestion"] == "review_together"
                assert len(evidence) == 1
                assert evidence[0]["pull_requests"] == [1, 2]
                assert evidence[0]["method"] == "normalized_markdown_cause_section_match"
                assert evidence[0]["fingerprint"].startswith("sha256:")
                assert (
                    group["evidence"][0]["matching_cause_statement_sha256"]
                    == evidence[0]["fingerprint"]
                )
                assert group["common_base_snapshot"] == {"branch": "main", "sha": BASE}
                assert group["execution_revalidation"]["checked_identities"] == identities
                assert group["issues_auto_closed"] is False
                assert group["execution_authorized"] is False
                assert report["read_only"] is True and report["merge_enabled"] is False
                assert report["summary"]["suggested_groups"] == 1
                assert report["summary"]["parallel_candidates"] == 0
                assert (
                    "A missing workspace scope lets another tenant write credentials."
                    not in json.dumps(report)
                )
                assert_no_provider_dispatch(root, stage, {"cause_heading_alias": "Root Cause"}, env)
                assert not list(root.glob(f"{stage}-mutation-*"))
                assert not list(root.glob(f"{stage}-unexpected-mutation-*"))
                assert not list(root.glob(f"{stage}-tracked-rebase-route-detail-*"))
                assert not (root / "merged").exists()
                assert read_value(root, "steward:merge_attempt:o/r#1") is None
                assert read_value(root, "steward:merged:o/r#1") is None
                with closing(db_connection(root)) as db:
                    assert db.execute("select count(*) from jobs").fetchone() == (0,)
                    assert db.execute(
                        "select st from prs where repo='o/r' and num=1"
                    ).fetchone() == ("open",)
                    assert db.execute(
                        "select count(*) from cost where state in ('reserved','uncertain')"
                    ).fetchone() == (0,)
                    assert db.execute(
                        "select count(*) from tok where tin<>0 or tout<>0"
                    ).fetchone() == (0,)
            print(
                "F10: explicit Root Cause alias produced a verified read-only group; no issue closure, job, provider dispatch or mutation",
                flush=True,
            )
            return

        if plan_identity_drift:
            field = plan_identity_drift["field"]
            stage = f"plan-identity-{field}"
            (root / "stage").write_text(stage)

            def identity_drift_blocked():
                report = read_value(root, "steward:o/r") or {}
                groups = report.get("change_plan", {}).get("suggested_groups", [])
                return (
                    bool(groups)
                    and groups[0].get("execution_revalidation", {}).get("status") == "stale"
                    and report.get("summary", {}).get("plan_blocked_prs") == 2
                    and len(list(root.glob(f"{stage}-plan-identity-drift-*"))) >= 1
                )

            with running(binary, root, env) as process:
                wait_for(root, process, identity_drift_blocked,
                         f"cause-group {field} identity revalidation")
            report = read_value(root, "steward:o/r")
            group = report["change_plan"]["suggested_groups"][0]
            expected_peer = {
                "number": 2,
                "head_sha": "d" * 40,
                "base_sha": BASE,
                "base": "main",
                "updated_at": fixture["peer_rest"]["updated_at"],
            }
            assert group["pull_requests"] == [1, 2]
            assert group["observed_identities"][1] == expected_peer
            checked_peer = next(
                identity for identity in group["execution_revalidation"]["checked_identities"]
                if identity["number"] == 2
            )
            changed_field = {
                "head_sha": "head_sha",
                "base_sha": "base_sha",
                "base_ref": "base",
                "updated_at": "updated_at",
            }[field]
            assert checked_peer[changed_field] != expected_peer[changed_field]
            assert group["execution_authorized"] is False
            assert report["summary"]["plan_blocked_prs"] == 2
            assert len(list(root.glob(f"{stage}-parallel-inventory-*"))) >= 5
            assert list(root.glob(f"{stage}-branch-*"))
            assert not list(root.glob(f"{stage}-tracked-rebase-route-detail-*"))
            assert not list(root.glob(f"{stage}-mutation-*"))
            assert not list(root.glob(f"{stage}-unexpected-mutation-*"))
            assert not list(root.glob(f"{stage}-recovery-issue-*"))
            assert not list(root.glob(f"{stage}-recovery-head-*"))
            for role in ("claude", "codex", "opencode"):
                assert not (root / f"{role}-dispatch").exists()
            assert read_value(root, "steward:merge_attempt:o/r#1") is None
            assert read_value(root, "steward:update:o/r#1") is None
            with closing(db_connection(root)) as db:
                assert db.execute(
                    "select num,st,d from jobs order by id"
                ).fetchall() == [(10003, "drop", "{}")]
                assert db.execute(
                    "select count(*) from kv where k glob 'steward:merge_attempt:*' "
                    "or k glob 'steward:update:*'"
                ).fetchone() == (0,)
                assert db.execute("select count(*) from coderabbit_requests").fetchone() == (0,)
                assert db.execute(
                    "select count(*) from cost where state in ('reserved','uncertain')"
                ).fetchone() == (0,)
                assert db.execute(
                    "select count(*) from tok where tin<>0 or tout<>0"
                ).fetchone() == (0,)
                assert db.execute(
                    "select st from prs where repo='o/r' and num=1"
                ).fetchone() == ("open",)
            print(
                f"F10: stale common-cause {field} identity blocked before route, reservation, dispatch or mutation",
                flush=True,
            )
            return

        if (stale_plan_base or drift_during_revalidation or plan_branch_late_drift
                or plan_branch_final_unavailable
                or new_pr_during_revalidation
                or plan_branch_unavailable or plan_branch_malformed):
            stage = ("plan-final-base-unavailable" if plan_branch_final_unavailable
                     else "plan-late-base-drift" if plan_branch_late_drift
                     else "plan-stale-pr-base" if drift_during_revalidation
                     else "plan-new-pr" if new_pr_during_revalidation
                     else "plan-base-unavailable" if plan_branch_unavailable
                     else "plan-base-malformed" if plan_branch_malformed
                     else "plan-stale-branch-tip")
            (root / "stage").write_text(stage)

            expected_status = "unavailable" if (
                plan_branch_unavailable or plan_branch_malformed
                or plan_branch_final_unavailable
            ) else "stale"

            def failed_candidate_recorded():
                report = read_value(root, "steward:o/r") or {}
                candidates = report.get("change_plan", {}).get("parallel_candidates", [])
                rejected = (bool(candidates)
                            and candidates[0].get("base_revalidation", {}).get("status") == expected_status)
                completed_scan = len(list(root.glob(f"{stage}-parallel-inventory-*"))) >= 4
                return rejected and completed_scan

            def failed_group_recorded():
                report = read_value(root, "steward:o/r") or {}
                groups = report.get("change_plan", {}).get("suggested_groups", [])
                rejected = (bool(groups)
                            and groups[0].get("execution_revalidation", {}).get("status")
                            == expected_status)
                completed_scan = len(list(root.glob(f"{stage}-parallel-inventory-*"))) >= 4
                return rejected and completed_scan

            with running(binary, root, env) as process:
                wait_for(
                    root,
                    process,
                    failed_group_recorded if common_cause_group else failed_candidate_recorded,
                    "common-cause group base revalidation failure"
                    if common_cause_group else "parallel plan base revalidation failure",
                )
            report = read_value(root, "steward:o/r")
            if common_cause_group:
                group = report["change_plan"]["suggested_groups"][0]
                assert group["execution_authorized"] is False
                assert group["execution_revalidation"]["status"] == expected_status
                if plan_branch_final_unavailable:
                    assert group["execution_revalidation"]["observed_base_sha"] is None
                else:
                    assert group["execution_revalidation"]["observed_base_sha"] == "d" * 40
                assert report["summary"]["plan_blocked_prs"] == 2
                assert len(list(root.glob(f"{stage}-parallel-inventory-*"))) >= 4
                assert list(root.glob(f"{stage}-branch-*"))
                if plan_branch_late_drift or plan_branch_final_unavailable:
                    assert len(list(root.glob(f"{stage}-branch-*"))) >= 4
                    assert (root / "plan-base-tip-advanced").exists()
                assert not list(root.glob(f"{stage}-tracked-rebase-route-detail-*"))
                if plan_branch_late_drift or plan_branch_final_unavailable:
                    assert not list(root.glob(
                        f"{stage}-recovery-issue-after-plan-tip-*"
                    ))
                else:
                    assert not list(root.glob(f"{stage}-recovery-issue-*"))
                assert not list(root.glob(f"{stage}-recovery-post-issue-inventory-*"))
                assert not list(root.glob(f"{stage}-mutation-*"))
                assert not list(root.glob(f"{stage}-unexpected-mutation-*"))
                assert_no_provider_dispatch(
                    root,
                    stage,
                    {
                        "late_drift": plan_branch_late_drift,
                        "final_unavailable": plan_branch_final_unavailable,
                        "tracked_rebase_route": tracked_rebase_route,
                    },
                    env,
                )
                assert read_value(root, "steward:merge_attempt:o/r#1") is None
                assert read_value(root, "steward:update:o/r#1") is None
                with closing(db_connection(root)) as db:
                    actual_jobs = db.execute(
                        "select num,st,d from jobs order by id"
                    ).fetchall()
                    assert actual_jobs == [(10003, "drop", "{}")], (
                        f"{stage}: unexpected automatic recovery state: {actual_jobs!r}"
                    )
                    assert db.execute(
                        "select count(*) from cost where state in ('reserved','uncertain')"
                    ).fetchone() == (0,)
                    assert db.execute(
                        "select count(*) from tok where tin<>0 or tout<>0"
                    ).fetchone() == (0,)
                print(
                    "F10: stale common-cause base tip blocked recovery, tracked route, reservation and dispatch",
                    flush=True,
                )
                return

            candidate = report["change_plan"]["parallel_candidates"][0]
            assert candidate["execution_authorized"] is False
            assert candidate["base_revalidation"]["status"] == expected_status
            if stale_plan_base or plan_branch_late_drift:
                assert candidate["base_revalidation"]["observed_branch_sha"] == "d" * 40
            elif plan_branch_final_unavailable:
                assert candidate["base_revalidation"]["observed_branch_sha"] is None
            else:
                assert candidate["base_revalidation"]["observed_branch_sha"] is None
            if plan_branch_late_drift or plan_branch_final_unavailable:
                assert len(list(root.glob(f"{stage}-branch-*"))) >= 4
                assert (root / "plan-base-tip-advanced").exists()
            assert report["summary"]["plan_blocked_prs"] == 2
            assert_no_provider_dispatch(
                root,
                stage,
                {
                    "stale_plan_base": stale_plan_base,
                    "late_drift": plan_branch_late_drift,
                    "final_unavailable": plan_branch_final_unavailable,
                    "malformed": plan_branch_malformed,
                },
                env,
            )
            if drift_during_revalidation or new_pr_during_revalidation:
                assert len(list(root.glob(f"{stage}-parallel-inventory-*"))) >= 3
            assert read_value(root, "steward:merge_attempt:o/r#1") is None
            assert read_value(root, "steward:merged:o/r#1") is None
            assert read_value(root, "steward:update:o/r#1") is None
            assert not (root / "merged").exists()
            assert not list(root.glob(f"{stage}-mutation-*"))
            assert not list(root.glob(f"{stage}-unexpected-mutation-*"))
            if tracked_rebase_route:
                assert not list(root.glob(f"{stage}-tracked-rebase-route-detail-*"))
            with closing(db_connection(root)) as db:
                assert db.execute("select count(*) from jobs").fetchone() == (0,)
                assert db.execute("select st from prs where repo='o/r' and num=1").fetchone() == ("open",)
            print("F10: changed parallel-plan base blocked before merge reservation or PUT", flush=True)
            return

        if tracked_rebase_route:
            stage = "plan-route-stable-control"
            (root / "stage").write_text(stage)

            def stable_route_admitted():
                report = read_value(root, "steward:o/r") or {}
                groups = report.get("change_plan", {}).get("suggested_groups", [])
                candidates = report.get("change_plan", {}).get("parallel_candidates", [])
                with closing(db_connection(root)) as db:
                    jobs = db.execute(
                        "select num,kind,st from jobs order by id"
                    ).fetchall()
                plan_verified = (
                    bool(candidates)
                    and candidates[0].get("base_revalidation", {}).get("status") == "verified"
                ) or (
                    bool(groups)
                    and groups[0].get("execution_revalidation", {}).get("status") == "verified"
                    and len(groups[0].get("observed_identities", [])) == 2
                    and len(groups[0].get("execution_revalidation", {}).get("checked_identities", [])) == 2
                )
                return (
                    plan_verified
                    and bool(list(root.glob(f"{stage}-tracked-rebase-route-detail-*")))
                    and jobs == [(1, "rebase", "ready")]
                )

            with running(binary, root, env) as process:
                wait_for(root, process, stable_route_admitted,
                         "stable parallel plan downstream route control")
            with closing(db_connection(root)) as db:
                assert db.execute(
                    "select num,kind,st from jobs order by id"
                ).fetchall() == [(1, "rebase", "ready")]
            assert list(root.glob(f"{stage}-tracked-rebase-route-detail-*"))
            assert not list(root.glob(f"{stage}-mutation-*"))
            assert not list(root.glob(f"{stage}-unexpected-mutation-*"))
            assert not (root / "merged").exists()
            if common_cause_group:
                report = read_value(root, "steward:o/r")
                group = report["change_plan"]["suggested_groups"][0]
                assert group["pull_requests"] == [1, 2]
                assert group["execution_revalidation"]["status"] == "verified"
                assert group["execution_revalidation"]["checked_identities"] == group["observed_identities"]
                assert group["execution_authorized"] is False
                assert report["summary"]["plan_blocked_prs"] == 0
            print("F10: verified plan allowed the existing tracked-rebase route", flush=True)
            return

        if local_mode:
            for stage in ("local-late-tree-proof", "local-late-review-proof", "local-late-epoch"):
                (root / "stage").write_text(stage)
                with running(binary, root, env) as process:
                    wait_for(root, process,
                             lambda: len(list(root.glob(f"{stage}-inventory-*"))) >= 3
                             and len(list(root.glob(f"{stage}-commit-*"))) >= 2
                             and len(list(root.glob(f"{stage}-checks-*"))) >= 2
                             and len(list(root.glob(f"{stage}-reviews-*"))) >= 2
                             and len(list(root.glob(f"{stage}-threads-*"))) >= 2
                             and bool(list(root.glob(f"{stage}-local-proof-invalidated-*"))),
                             stage)
                assert not list(root.glob(f"{stage}-mutation-*"))
                assert not (root / "merged").exists()
                assert read_value(root, "steward:merge_attempt:o/r#1") is None
                assert read_value(root, "steward:merged:o/r#1") is None
                assert not list(root.glob(f"{stage}-protection-*"))
                with closing(db_connection(root)) as db, db:
                    assert db.execute("select kind,st from jobs").fetchall() == [("mergecheck", "done")]
                    assert db.execute("select st,merged from prs where repo='o/r' and num=1").fetchone() == ("open", None)
                    assert db.execute("select auto_merge,local_merge,merge_activation from rp where full='o/r'").fetchone() == (1, 1, activation)
                    # Restore fixture evidence only after the daemon exits.
                    db.execute("update jobs set d=? where repo='o/r' and pr=1 and kind='mergecheck'",
                               ((root / "local-proof.json").read_text(),))
                print(f"F03 final local merge: {stage} rejected before reservation and PUT", flush=True)

        early = negative_group == "early"
        late = negative_group == "late"
        for stage in (("missing-file-status", "late-file-drift") if early else ()):
            (root / "stage").write_text(stage)
            with running(binary, root, env) as process:
                wait_for(root, process, lambda: len(list(root.glob(f"{stage}-inventory-*"))) >= 3
                         and len(list(root.glob(f"{stage}-files-*"))) >= (
                             1 if stage == "missing-file-status" else 2
                         ), stage)
            assert not list(root.glob(f"{stage}-mutation-*"))
            assert not (root / "merged").exists()
            assert read_value(root, "steward:merge_attempt:o/r#1") is None
            print(f"F03 final merge: {stage} rejected before reservation and PUT", flush=True)

        stages = ()
        if early:
            stages = ("late-ci", "late-review", "late-protection-rules")
        elif late:
            stages = ("late-protection-removed", "late-protection-missing",
                      "late-unresolved-thread", "late-incomplete-threads")
        for stage in stages:
            (root / "stage").write_text(stage)
            with running(binary, root, env) as process:
                # The third inventory begins only after the first complete
                # scan returns; the two check/review reads prove final gate reached.
                wait_for(root, process, lambda: len(list(root.glob(f"{stage}-inventory-*"))) >= 3
                         and len(list(root.glob(f"{stage}-checks-*"))) >= 2
                         and len(list(root.glob(f"{stage}-reviews-*"))) >= 2
                         and len(list(root.glob(f"{stage}-threads-*"))) >= 2
                         and len(list(root.glob(f"{stage}-branch-*"))) >= 2
                         and len(list(root.glob(f"{stage}-protection-*"))) >= (
                             1 if stage in ("late-protection-removed", "late-protection-missing") else 2
                         ), stage)
            assert not list(root.glob(f"{stage}-mutation-*"))
            assert not (root / "merged").exists()
            assert read_value(root, "steward:merge_attempt:o/r#1") is None
            with closing(db_connection(root)) as db:
                assert db.execute("select count(*) from jobs").fetchone() == (0,)
                assert db.execute("select st from prs where repo='o/r' and num=1").fetchone() == ("open",)
            print(f"F03 final merge: {stage} rejected before PUT", flush=True)
        if negative_group == "tree":
            for stage in ("late-tree-drift", "late-tree-wrong-head", "late-tree-missing"):
                (root / "stage").write_text(stage)
                with running(binary, root, env) as process:
                    # Two commit reads and a subsequent inventory prove the
                    # final gate ran and returned, not merely that the PR
                    # was rejected at some unrelated earlier gate.
                    wait_for(root, process,
                             lambda: len(list(root.glob(f"{stage}-inventory-*"))) >= 3
                             and len(list(root.glob(f"{stage}-commit-*"))) >= 2
                             and len(list(root.glob(f"{stage}-checks-*"))) >= 2
                             and len(list(root.glob(f"{stage}-reviews-*"))) >= 2
                             and len(list(root.glob(f"{stage}-threads-*"))) >= 2
                             and len(list(root.glob(f"{stage}-protection-*"))) >= 2
                             and (read_value(root, "steward:merge_error:o/r") or {}).get("reason")
                             == "PR commit tree unavailable or inconsistent before merge",
                             stage)
                assert not list(root.glob(f"{stage}-mutation-*"))
                assert not (root / "merged").exists()
                assert read_value(root, "steward:merge_attempt:o/r#1") is None
                assert read_value(root, "steward:merged:o/r#1") is None
                with closing(db_connection(root)) as db:
                    assert db.execute("select count(*) from jobs").fetchone() == (0,)
                    assert db.execute(
                        "select st,merged from prs where repo='o/r' and num=1"
                    ).fetchone() == ("open", None)
                print(f"F03 final merge: {stage} rejected before reservation and PUT",
                      flush=True)
        if negative_group == "identity":
            for stage in ("late-head", "late-base", "late-revocation"):
                (root / "stage").write_text(stage)
                with closing(db_connection(root)) as db:
                    before_policy = db.execute(
                        "select auto_merge,merge_activation from rp where full='o/r'"
                    ).fetchone()
                assert before_policy[0] == 1
                with running(binary, root, env) as process:
                    wait_for(root, process,
                             lambda: len(list(root.glob(f"{stage}-inventory-*"))) >= 3
                             and len(list(root.glob(f"{stage}-detail-*"))) >= 2
                             and len(list(root.glob(f"{stage}-checks-*"))) >= 2
                             and len(list(root.glob(f"{stage}-reviews-*"))) >= 2
                             and len(list(root.glob(f"{stage}-threads-*"))) >= 2
                             and len(list(root.glob(f"{stage}-branch-*"))) >= 2
                             and len(list(root.glob(f"{stage}-protection-*"))) >= 2
                             and bool(list(root.glob(f"{stage}-final-identity-gate-*"))),
                             stage)
                assert not list(root.glob(f"{stage}-mutation-*"))
                assert not (root / "merged").exists()
                assert read_value(root, "steward:merge_attempt:o/r#1") is None
                assert read_value(root, "steward:merged:o/r#1") is None
                with closing(db_connection(root)) as db, db:
                    assert db.execute("select count(*) from jobs").fetchone() == (0,)
                    assert db.execute(
                        "select st,merged from prs where repo='o/r' and num=1"
                    ).fetchone() == ("open", None)
                    after_policy = db.execute(
                        "select auto_merge,merge_activation from rp where full='o/r'"
                    ).fetchone()
                    if stage == "late-revocation":
                        assert after_policy[0] == 0
                        assert after_policy[1] != before_policy[1]
                        # Explicit fixture-only owner opt-in for the subsequent
                        # positive control, after the negative daemon exits.
                        db.execute("update rp set auto_merge=1 where full='o/r'")
                    else:
                        assert after_policy == before_policy
                print(f"F03 final merge: {stage} rejected before reservation and PUT",
                      flush=True)
        if late:
            # Even a fully green, reviewed PR cannot merge while a prior
            # branch update for that PR has an unresolved remote outcome.
            stage = "pending-branch-update"
            key = "steward:update:o/r#1"
            with closing(db_connection(root)) as db, db:
                activation = db.execute("select merge_activation from rp where full='o/r'").fetchone()[0]
                pending = {"head": HEAD, "base": BASE, "at": 100,
                           "status": "uncertain", "merge_activation": activation}
                db.execute("insert into kv(k,v) values(?,?)",
                           (key, json.dumps(pending, separators=(",", ":"), sort_keys=True)))
            (root / "stage").write_text(stage)
            with running(binary, root, env) as process:
                wait_for(root, process, lambda: len(list(root.glob(f"{stage}-inventory-*"))) >= 3
                         and len(list(root.glob(f"{stage}-checks-*"))) >= 2
                         and len(list(root.glob(f"{stage}-threads-*"))) >= 2
                         and len(list(root.glob(f"{stage}-files-*"))) >= 2,
                         stage)
            assert read_value(root, key) == pending
            assert read_value(root, "steward:merge_attempt:o/r#1") is None
            assert not list(root.glob(f"{stage}-mutation-*"))
            assert not (root / "merged").exists()
            with closing(db_connection(root)) as db, db:
                assert db.execute("select count(*) from jobs").fetchone() == (0,)
                assert db.execute("select st from prs where repo='o/r' and num=1").fetchone() == ("open",)
                # Remove the synthetic fixture only; not a production recovery path.
                db.execute("delete from kv where k=?", (key,))
            print("F03 final merge: pending branch update fences merge reservation and PUT", flush=True)
        stage = failure or ("lost-response" if lost else "positive")
        (root / "stage").write_text(stage)
        if failure == "receipt-failure":
            with closing(db_connection(root)) as db, db:
                db.execute("""create trigger fixture_receipt_failure before insert on kv
                              when new.k='steward:merged:o/r#1'
                              begin select raise(abort,'fixture receipt failure'); end""")

        def reconciliation_error():
            error = read_value(root, "steward:merge_error:o/r") or {}
            return error.get("phase") == "merge_reconciliation"

        if failure:
            with running(binary, root, env) as process:
                wait_for(root, process, reconciliation_error, failure)
                assert len(list(root.glob(f"{stage}-mutation-*"))) == 1
                assert read_value(root, "steward:merged:o/r#1") is None
                assert read_value(root, "steward:merge_attempt:o/r#1")["head"] == HEAD
                reason = read_value(root, "steward:merge_error:o/r")["reason"]
                if failure == "receipt-failure":
                    assert "fixture receipt failure" in reason
                    assert (root / "merged").exists()
                else:
                    assert "no automatic replay" in reason
                    assert not (root / "merged").exists()
                with closing(db_connection(root)) as db:
                    assert db.execute("select st,merged from prs where repo='o/r' and num=1").fetchone() == ("open", None)
            if failure == "not-applied":
                before = len(list(root.glob(f"{stage}-open-observation-*")))
                with running(binary, root, env) as process:
                    wait_for(root, process,
                             lambda: len(list(root.glob(f"{stage}-open-observation-*"))) > before
                             and reconciliation_error(), "open PR after restart")
                    assert read_value(root, "steward:merged:o/r#1") is None
                    assert read_value(root, "steward:merge_attempt:o/r#1")["head"] == HEAD
                assert len(list(root.glob(f"{stage}-mutation-*"))) == 1
                assert not list(root.glob("*-unexpected-mutation-*"))
                assert not (root / "merged").exists()
                print("F03/F04: uncertain open PR survives restart without replay", flush=True)
                return
            with closing(db_connection(root)) as db, db:
                db.execute("drop trigger fixture_receipt_failure")
        if lost:
            with running(binary, root, env) as process:
                wait_for(root, process, lambda: (root / "merged").exists()
                         and list(root.glob(f"{stage}-reconciliation-unavailable-*"))
                         and (read_value(root, "steward:merge_error:o/r") or {}).get("phase") == "merge_reconciliation",
                         "merge applied, confirmation unavailable")
                assert read_value(root, "steward:merged:o/r#1") is None
                assert len(list(root.glob(f"{stage}-mutation-*"))) == 1
            # Confirmation becomes available only after the original process exits.
            assert read_value(root, "steward:merge_attempt:o/r#1")["head"] == HEAD
            if revoke:
                with closing(db_connection(root)) as db, db:
                    db.execute("update rp set auto_merge=0 where full='o/r'")
            (root / "allow-reconciliation").touch()
        with running(binary, root, env) as process:
            def confirmed():
                with closing(db_connection(root)) as db:
                    return db.execute("select st from prs where repo='o/r' and num=1").fetchone() == ("merged",)
            wait_for(root, process, confirmed, "confirmed local merge" if local_mode else "confirmed protected merge")
        assert len(list(root.glob(f"{stage}-mutation-*"))) == 1
        assert not list(root.glob("*-unexpected-mutation-*"))
        assert len(list(root.glob(f"{stage}-commit-*"))) >= 2
        assert len(list(root.glob(f"{stage}-checks-*"))) >= 2
        assert len(list(root.glob(f"{stage}-reviews-*"))) >= 2
        assert len(list(root.glob(f"{stage}-branch-*"))) >= 2
        if local_mode:
            assert not list(root.glob(f"{stage}-protection-*"))
            assert list(root.glob(f"{stage}-base-compare-*"))
            with closing(db_connection(root)) as db:
                assert db.execute("select kind,st from jobs").fetchall() == [("mergecheck", "done")]
                assert db.execute("select auto_merge,local_merge,merge_activation from rp where full='o/r'").fetchone() == (1, 1, activation)
        else:
            assert len(list(root.glob(f"{stage}-protection-*"))) >= 2
        assert (root / "merged").exists()
        with closing(db_connection(root)) as db:
            assert db.execute("select merged from prs where repo='o/r' and num=1").fetchone() == (
                "2026-01-01T00:00:00Z",)
        receipt = read_value(root, "steward:merged:o/r#1")
        assert receipt["head"] == HEAD and receipt["merge_sha"] == "e" * 40
        assert receipt["merged_at"] == "2026-01-01T00:00:00Z"
        if not lost and not failure:
            assert read_value(root, "steward:merge_error:o/r") is None
        if failure == "receipt-failure":
            print("F03/F04: remote merge recovered after SQLite receipt failure and restart", flush=True)
        elif revoke:
            with closing(db_connection(root)) as db:
                assert db.execute("select auto_merge from rp where full='o/r'").fetchone() == (0,)
            print("F03 final merge: recovered after revocation without re-enabling merge", flush=True)
        elif lost:
            print("F03 final merge: lost response recovered after restart without replay", flush=True)
        else:
            mode = "local" if local_mode else "protected"
            print(f"F03 final merge: one SHA-bound {mode} PUT and confirmed receipt ({negative_group})", flush=True)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--fake-gh":
        raise SystemExit(github())
    isolated_network()
    if len(sys.argv) != 2:
        raise SystemExit("usage: steward_final_merge_acceptance.py /path/to/apollo-office")
    binary = Path(sys.argv[1]).resolve(strict=True)
    # Split the negative chains into independent fixtures. Each
    # retains its own positive merge control, DB, HOME, CLI and ephemeral
    # daemon port. Start both longest groups first; restart sequences stay
    # serial within a fixture. Keep the existing two-worker resource bound.
    with ThreadPoolExecutor(max_workers=2) as pool:
        futures = [
            pool.submit(scenario, binary, negative_group="early"),
            pool.submit(scenario, binary, negative_group="late"),
            pool.submit(scenario, binary, negative_group="identity"),
            pool.submit(scenario, binary, negative_group="tree"),
            pool.submit(scenario, binary, negative_group="local"),
            pool.submit(scenario, binary, parallel_candidate=True),
            pool.submit(scenario, binary, common_cause_group=True),
            pool.submit(scenario, binary, common_cause_group=True,
                        cause_heading_alias=True, cause_plan_only=True),
            pool.submit(scenario, binary, parallel_candidate=True, stale_plan_base=True),
            pool.submit(scenario, binary, parallel_candidate=True,
                        plan_branch_late_drift=True),
            pool.submit(scenario, binary, parallel_candidate=True,
                        plan_branch_final_unavailable=True, tracked_rebase_route=True),
            pool.submit(scenario, binary, parallel_candidate=True, stale_plan_base=True,
                        tracked_rebase_route=True),
            pool.submit(scenario, binary, parallel_candidate=True,
                        tracked_rebase_route=True),
            pool.submit(scenario, binary, common_cause_group=True,
                        tracked_rebase_route=True),
            pool.submit(scenario, binary, common_cause_group=True,
                        stale_plan_base=True, tracked_rebase_route=True),
            pool.submit(scenario, binary, common_cause_group=True,
                        plan_branch_late_drift=True, tracked_rebase_route=True),
            pool.submit(scenario, binary, common_cause_group=True,
                        plan_branch_final_unavailable=True, tracked_rebase_route=True),
            pool.submit(scenario, binary, common_cause_group=True,
                        tracked_rebase_route=True,
                        plan_identity_drift={"field": "head_sha"}),
            pool.submit(scenario, binary, common_cause_group=True,
                        tracked_rebase_route=True,
                        plan_identity_drift={"field": "base_sha"}),
            pool.submit(scenario, binary, common_cause_group=True,
                        tracked_rebase_route=True,
                        plan_identity_drift={"field": "base_ref"}),
            pool.submit(scenario, binary, common_cause_group=True,
                        tracked_rebase_route=True,
                        plan_identity_drift={"field": "updated_at"}),
            pool.submit(scenario, binary, parallel_candidate=True, drift_during_revalidation=True),
            pool.submit(scenario, binary, parallel_candidate=True, new_pr_during_revalidation=True),
            pool.submit(scenario, binary, parallel_candidate=True, plan_branch_unavailable=True),
            pool.submit(scenario, binary, parallel_candidate=True, plan_branch_malformed=True),
            pool.submit(scenario, binary, drop_recovery_case="related-pr-race"),
            pool.submit(scenario, binary, drop_recovery_case="inventory-failure"),
            pool.submit(scenario, binary, drop_recovery_case="stable-control"),
            pool.submit(scenario, binary, lost=True),
            pool.submit(scenario, binary, lost=True, revoke=True),
            pool.submit(scenario, binary, failure="receipt-failure"),
            pool.submit(scenario, binary, failure="not-applied"),
        ]
        for future in futures:
            future.result()
