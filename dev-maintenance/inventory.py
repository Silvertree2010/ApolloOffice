"""Read-only inventory of Git worktrees and optional Docker storage."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess


def isolated_git_env():
    env = {key: value for key, value in os.environ.items()
           if not key.upper().startswith("GIT_")}
    env["GIT_OPTIONAL_LOCKS"] = "0"
    env["GIT_NO_REPLACE_OBJECTS"] = "1"
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    return env


def command(args, cwd, *, git=False):
    env = dict(os.environ)
    if git:
        env = isolated_git_env()
    try:
        result = subprocess.run(args, cwd=cwd, env=env, capture_output=True,
                                timeout=30, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return {"status": "unavailable", "reason": str(exc)}
    if result.returncode:
        return {"status": "unavailable", "exit_code": result.returncode}
    return {"status": "ok", "output": result.stdout}


def parse_worktrees(raw):
    if raw and not raw.endswith(b"\0\0"):
        raise ValueError("Incomplete worktree inventory")
    records = []
    seen_paths = set()
    for record in raw.split(b"\0\0"):
        if not record:
            continue
        fields = record.split(b"\0")
        if not fields[0].startswith(b"worktree "):
            raise ValueError("Missing worktree identity")
        item = {"path": os.fsdecode(fields[0][9:]), "flags": []}
        if not item["path"] or not os.path.isabs(item["path"]):
            raise ValueError("Invalid worktree path")
        normalized_path = os.path.normcase(os.path.abspath(item["path"]))
        if normalized_path in seen_paths:
            raise ValueError("Duplicate worktree path")
        seen_paths.add(normalized_path)
        for field in fields[1:]:
            key, _, value = field.partition(b" ")
            if key in (b"HEAD", b"branch"):
                name = key.decode("ascii")
                if name in item or not value:
                    raise ValueError("Duplicate or missing worktree metadata")
                item[name] = os.fsdecode(value)
            elif key in (b"detached", b"bare", b"locked", b"prunable"):
                flag = key.decode("ascii")
                if flag in item["flags"]:
                    raise ValueError("Duplicate worktree flag")
                item["flags"].append(flag)
            else:
                raise ValueError("Unknown worktree metadata")
        if not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", item.get("HEAD", "")):
            raise ValueError("Missing or invalid worktree HEAD")
        flags = item["flags"]
        if "branch" in item:
            if not item["branch"].startswith("refs/heads/") or "detached" in flags or "bare" in flags:
                raise ValueError("Invalid worktree branch metadata")
        elif "detached" not in flags and "bare" not in flags:
            raise ValueError("Missing worktree branch state")
        if "detached" in flags and "bare" in flags:
            raise ValueError("Conflicting worktree state")
        records.append(item)
    return records


def worktree_inventory(repo):
    result = command(["git", "worktree", "list", "--porcelain", "-z"], repo, git=True)
    if result["status"] != "ok":
        return result
    try:
        items = parse_worktrees(result["output"])
    except ValueError as exc:
        return {"status": "unavailable", "reason": str(exc)}
    for item in items:
        # Never inspect another checkout's files, infer inactivity, or delete it.
        item["disposal"] = "not_authorized_by_inventory"
    return {"status": "ok", "worktrees": items}


def docker_inventory(repo):
    context = command(["docker", "context", "show"], repo)
    if context["status"] != "ok":
        return context
    result = command(["docker", "system", "df", "--format", "{{json .}}"], repo)
    if result["status"] != "ok":
        return result
    try:
        rows = [json.loads(line) for line in result["output"].decode("utf-8").splitlines() if line.strip()]
        if not rows or any(not isinstance(row, dict) for row in rows):
            raise ValueError("Unexpected Docker inventory")
        name = context["output"].decode("utf-8").strip()
    except (UnicodeError, ValueError) as exc:
        return {"status": "unavailable", "reason": str(exc)}
    return {"status": "ok", "context": name, "rows": rows,
            "disposal": "not_authorized_by_inventory"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--docker", action="store_true", help="Query the configured Docker context (read-only)")
    args = parser.parse_args()
    repo = Path(__file__).resolve().parent.parent
    report = {"checkout": str(repo), "free_bytes": shutil.disk_usage(repo).free,
              "logical_cpus": os.cpu_count(), "worktrees": worktree_inventory(repo)}
    if args.docker:
        report["docker"] = docker_inventory(repo)
    print(json.dumps(report, indent=2, ensure_ascii=True))
    return int(any(report[key]["status"] != "ok" for key in ("worktrees", "docker") if key in report))


if __name__ == "__main__":
    raise SystemExit(main())
