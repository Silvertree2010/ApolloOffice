"""Local Rust formatting preflight using the same explicit version as CI."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]


def pinned_version(root):
    # Match CI's Bash command substitution and single trailing CR removal.
    raw = (root / "quality" / "rust-version.txt").read_bytes().decode("ascii")
    version = raw.rstrip("\n").removesuffix("\r")
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("Invalid pinned Rust version")
    return version


FORMAT_PATHS = ("*.rs", "Cargo.toml", "rustfmt.toml", ".rustfmt.toml",
                "rust-toolchain", "rust-toolchain.toml", "quality/rust-version.txt")


def require_staged_format_snapshot(root):
    options = ["--name-only", "--no-renames", "-z", "--", *FORMAT_PATHS]
    staged = subprocess.run(
        ["git", "diff", "--cached", *options], cwd=root, check=True, capture_output=True,
    ).stdout
    if not staged:
        return
    # Git diff can hide worktree changes behind assume-unchanged or
    # skip-worktree. Such a snapshot cannot certify the staged inputs.
    entries = subprocess.run(
        ["git", "ls-files", "-v", "-z", "--", *FORMAT_PATHS],
        cwd=root, check=True, capture_output=True,
    ).stdout.split(b"\0")
    if any(entry[:1].islower() or entry.startswith(b"S ") for entry in entries):
        raise ValueError("Formatting inputs have hidden index flags; clear flags and review/restage explicitly")
    # An ignored file removed from the index can still affect local Rustfmt.
    tracked = {entry[2:] for entry in entries if entry}
    if any(path not in tracked and os.path.lexists(root / os.fsdecode(path))
           for path in staged.split(b"\0") if path):
        raise ValueError("Formatting input removed from the index still exists in the worktree; review and restage explicitly")
    unstaged = subprocess.run(
        ["git", "diff", *options], cwd=root, check=True, capture_output=True,
    ).stdout
    untracked = subprocess.run(
        ["git", "ls-files", "--others", "--exclude-standard", "-z", "--", *FORMAT_PATHS],
        cwd=root, check=True, capture_output=True,
    ).stdout
    if unstaged or untracked:
        raise ValueError("Staged formatting inputs differ from the checked worktree; review and restage explicitly")


def preflight(root, apply=False):
    version = pinned_version(root)
    prefix = ["rustup", "run", version]
    actual = subprocess.run(
        [*prefix, "rustc", "--version"], cwd=root, check=True,
        capture_output=True, text=True,
    ).stdout.split()
    if len(actual) < 2 or actual[:2] != ["rustc", version]:
        raise ValueError("Rust compiler version differs from CI pin")
    print(" ".join(actual), flush=True)
    subprocess.run([*prefix, "cargo", "fmt", "--version"], cwd=root, check=True)
    if apply:
        subprocess.run([*prefix, "cargo", "fmt", "--all"], cwd=root, check=True)
    subprocess.run(
        [*prefix, "cargo", "fmt", "--all", "--", "--check"], cwd=root, check=True,
    )
    for args in (["diff", "--check"], ["diff", "--cached", "--check"]):
        subprocess.run(["git", *args], cwd=root, check=True)
    require_staged_format_snapshot(root)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apply", action="store_true", help="Format files before checking")
    args = parser.parse_args()
    try:
        preflight(ROOT, args.apply)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"Rustfmt preflight failed: {error}", file=sys.stderr)
        print("Use the pinned Rust toolchain and installed rustfmt component; do not bypass the check.",
              file=sys.stderr)
        return 1
    print("Rustfmt preflight passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
