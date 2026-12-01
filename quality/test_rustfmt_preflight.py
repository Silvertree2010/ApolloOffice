"""Contract tests for local Rust formatting preflight; no toolchain installation."""
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from rustfmt_preflight import FORMAT_PATHS, pinned_version, preflight, require_staged_format_snapshot


class RustfmtPreflightTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        (self.root / "quality").mkdir()
        self.pin = self.root / "quality" / "rust-version.txt"
        self.pin.write_text("1.100.1\n", encoding="ascii")
        self.prefix = ["rustup", "run", "1.100.1"]

    @patch("rustfmt_preflight.subprocess.run")
    def test_default_checks_without_formatting(self, run):
        run.side_effect = lambda args, **_: subprocess.CompletedProcess(
            args, 0, stdout=b"" if "-z" in args else "rustc 1.100.1 (fixture)\n",
        )
        preflight(self.root)
        self.assertEqual([call.args[0] for call in run.call_args_list], [
            [*self.prefix, "rustc", "--version"],
            [*self.prefix, "cargo", "fmt", "--version"],
            [*self.prefix, "cargo", "fmt", "--all", "--", "--check"],
            ["git", "diff", "--check"],
            ["git", "diff", "--cached", "--check"],
            ["git", "diff", "--cached", "--name-only", "--no-renames", "-z", "--", *FORMAT_PATHS],
        ])
        self.assertTrue(all(call.kwargs["check"] and call.kwargs["cwd"] == self.root
                            for call in run.call_args_list))

    @patch("rustfmt_preflight.subprocess.run")
    def test_apply_formats_then_checks(self, run):
        run.side_effect = lambda args, **_: subprocess.CompletedProcess(
            args, 0, stdout=b"" if "-z" in args else "rustc 1.100.1 (fixture)",
        )
        preflight(self.root, apply=True)
        self.assertEqual(run.call_args_list[2].args[0],
                         [*self.prefix, "cargo", "fmt", "--all"])
        self.assertEqual(run.call_args_list[3].args[0],
                         [*self.prefix, "cargo", "fmt", "--all", "--", "--check"])

    @patch("rustfmt_preflight.subprocess.run")
    def test_version_mismatch_refuses_before_formatting(self, run):
        run.return_value.stdout = "rustc 1.100.0 (fixture)"
        with self.assertRaises(ValueError):
            preflight(self.root, apply=True)
        self.assertEqual(run.call_count, 1)

    @patch("rustfmt_preflight.subprocess.run")
    def test_missing_toolchain_stops(self, run):
        run.side_effect = FileNotFoundError("rustup")
        with self.assertRaises(FileNotFoundError):
            preflight(self.root, apply=True)
        self.assertEqual(run.call_count, 1)

    @patch("rustfmt_preflight.subprocess.run")
    def test_formatter_failure_stops(self, run):
        run.side_effect = [
            subprocess.CompletedProcess([], 0, stdout="rustc 1.100.1 (fixture)"),
            subprocess.CompletedProcess([], 0),
            subprocess.CalledProcessError(1, ["cargo", "fmt"]),
        ]
        with self.assertRaises(subprocess.CalledProcessError):
            preflight(self.root)
        self.assertEqual(run.call_count, 3)

    def test_partial_stage_refused_and_restage_accepted(self):
        def git(*args):
            return subprocess.run(
                ["git", *args], cwd=self.root, check=True, capture_output=True,
            )

        git("init", "-q")
        git("config", "user.email", "test@example.invalid")
        git("config", "user.name", "test")
        git("config", "commit.gpgsign", "false")
        git("config", "core.autocrlf", "false")
        path = self.root / "a.rs"
        path.write_text("fn main() {}\n", encoding="utf-8")
        git("add", "a.rs", "quality/rust-version.txt")
        git("commit", "-qm", "base")
        path.write_text('fn main(){println!("hello");}\n', encoding="utf-8")
        git("add", "a.rs")
        path.write_text('fn main() {\n    println!("hello");\n}\n', encoding="utf-8")
        git("diff", "--check")
        git("diff", "--cached", "--check")
        with self.assertRaisesRegex(ValueError, "restage explicitly"):
            require_staged_format_snapshot(self.root)
        git("add", "a.rs")
        require_staged_format_snapshot(self.root)
        self.assertEqual(git("diff", "--name-only").stdout, b"")
        config = self.root / "rustfmt.toml"
        config.write_text("max_width = 80\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "restage explicitly"):
            require_staged_format_snapshot(self.root)
        git("add", "rustfmt.toml")
        require_staged_format_snapshot(self.root)
        config.write_text("max_width = 100\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "restage explicitly"):
            require_staged_format_snapshot(self.root)
        git("add", "rustfmt.toml")
        require_staged_format_snapshot(self.root)
        git("reset", "-q", "HEAD", "--", "rustfmt.toml")
        config.unlink()
        path.write_text("fn main() {}\n", encoding="utf-8")
        git("reset", "-q", "HEAD", "--", "a.rs")
        require_staged_format_snapshot(self.root)

    def test_pin_rejects_channel_or_injection(self):
        for invalid in ("stable", "1.100", "1.100.1\nother", "1.100.1 --help"):
            with self.subTest(invalid=invalid):
                self.pin.write_text(invalid, encoding="ascii")
                with self.assertRaises(ValueError):
                    pinned_version(self.root)


if __name__ == "__main__":
    unittest.main()
