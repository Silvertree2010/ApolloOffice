"""Local Rust formatting preflight using the same explicit version as CI."""
import argparse
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]


def pinned_version(root):
    version = (root / "quality" / "rust-version.txt").read_text(encoding="ascii").strip()
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("Invalid pinned Rust version")
    return version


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
