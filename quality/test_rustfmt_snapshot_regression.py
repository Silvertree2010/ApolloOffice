import tempfile
import unittest
import subprocess
from pathlib import Path
from rustfmt_preflight import pinned_version, require_staged_format_snapshot

class Regression(unittest.TestCase):
    def test_pin_matches_ci_whitespace(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            (root / 'quality').mkdir()
            pin = root / 'quality' / 'rust-version.txt'
            for raw in (b'1.100.1', b'1.100.1\n', b'1.100.1\r\n', b'1.100.1\n\n'):
                with self.subTest(raw=raw):
                    pin.write_bytes(raw)
                    self.assertEqual(pinned_version(root), '1.100.1')
            for raw in (b' 1.100.1\n', b'1.100.1 \n', b'\n1.100.1\n', b'1.100.1\r\r\n'):
                with self.subTest(raw=raw):
                    pin.write_bytes(raw)
                    with self.assertRaises(ValueError):
                        pinned_version(root)

    def test_hidden_index_flags_refused(self):
        for flag, clear in (('--assume-unchanged', '--no-assume-unchanged'),
                            ('--skip-worktree', '--no-skip-worktree')):
            with self.subTest(flag=flag), tempfile.TemporaryDirectory() as d:
                root = Path(d)
                def git(*args):
                    return subprocess.run(['git', *args], cwd=root, check=True, capture_output=True).stdout
                git('init', '-q')
                git('config', 'user.email', 'test@example.invalid')
                git('config', 'user.name', 'test')
                git('config', 'commit.gpgsign', 'false')
                git('config', 'core.autocrlf', 'false')
                path = root / 'a.rs'
                path.write_text('fn main() {}\n', encoding='utf-8')
                git('add', 'a.rs')
                git('commit', '-qm', 'base')
                path.write_text('fn main(){println!("hello");}\n', encoding='utf-8')
                git('add', 'a.rs')
                git('update-index', flag, 'a.rs')
                path.write_text('fn main() {\n    println!("hello");\n}\n', encoding='utf-8')
                self.assertEqual(git('diff', '--name-only', '--', '*.rs'), b'')
                with self.assertRaisesRegex(ValueError, 'index flags'):
                    require_staged_format_snapshot(root)
                git('update-index', clear, 'a.rs')
                with self.assertRaisesRegex(ValueError, 'restage explicitly'):
                    require_staged_format_snapshot(root)
                git('add', 'a.rs')
                require_staged_format_snapshot(root)
